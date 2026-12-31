//! Main-loop integration tests for environment resolution and library watcher
//! replacement. The merge and eviction writers are unit tested in `oak_scan`.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use aether_path::FilePath;
use legacy_ide::diagnostics::generate_diagnostics;
use legacy_ide::diagnostics::workspace_environment_fixes;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_db::EnvironmentFailureKind;
use oak_db::EnvironmentStatus;
use oak_db::RBuild;
use oak_db::SourceDb;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use tower_lsp_server::ls_types::ClientCapabilities;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::DiagnosticSeverity;
use tower_lsp_server::ls_types::DidChangeWatchedFilesClientCapabilities;
use tower_lsp_server::ls_types::DidChangeWatchedFilesParams;
use tower_lsp_server::ls_types::DidChangeWatchedFilesRegistrationOptions;
use tower_lsp_server::ls_types::DidChangeWorkspaceFoldersParams;
use tower_lsp_server::ls_types::FileChangeType;
use tower_lsp_server::ls_types::FileEvent;
use tower_lsp_server::ls_types::GlobPattern;
use tower_lsp_server::ls_types::InitializeParams;
use tower_lsp_server::ls_types::MessageType;
use tower_lsp_server::ls_types::OneOf;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::RegistrationParams;
use tower_lsp_server::ls_types::UnregistrationParams;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::WorkspaceClientCapabilities;
use tower_lsp_server::ls_types::WorkspaceFolder;
use tower_lsp_server::ls_types::WorkspaceFoldersChangeEvent;

use super::environment_resolver::TestBehavior;
use super::environment_resolver::TestEnvironmentResolver;
use super::source_handler::gate;
use super::source_handler::wait_for_entries;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::find_r;
use super::utils::initialize;
use super::utils::initialize_without_configuration;
use super::utils::initialized;
use super::utils::pinned_environments;
use super::utils::test_client;
use super::utils::write_renv_lock;
use super::utils::DescriptionWriter;
use super::utils::TestClient;
use super::utils::R_4_3;
use super::utils::R_4_5;
use super::utils::SERVER_R;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::backend::LspRequest;
use crate::backend::RequestResponse;
use crate::environments::unresolved_database;
use crate::environments::EnvironmentRequest;
use crate::environments::EnvironmentResolver;
use crate::environments::EnvironmentScheduler;
use crate::environments::RExecutable;
use crate::environments::RProcessResolver;
use crate::handlers::Handlers;
use crate::harness::TestEvent;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::AuxiliaryEvent;
use crate::main_loop::CoreEvent;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;

/// The production constructor starts the default unresolved, so a failed
/// first run reads as a first failure rather than a failed rerun. No R
/// executable is needed, since construction runs nothing.
#[tokio::test]
async fn test_global_state_starts_with_default_unresolved() {
    let _aux = init_aux_for_test();

    let state = GlobalState::new(TestHandlers, test_client(), RExecutable::NotFound);

    let db = state.world().db();
    assert_eq!(
        db.default_environment().status(db),
        &EnvironmentStatus::Unresolved
    );
}

/// Initial resolution requests the default before the root, and the merged
/// list puts workspace environments first, listing a shared library once.
#[tokio::test]
async fn test_initial_resolution_merges_root_and_default_libraries() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [root_lib, shared_lib, default_lib] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Success(vec![path(&default_lib), path(&shared_lib)]),
        ),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&root_lib), path(&shared_lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    assert_eq!(resolver.calls(), vec![
        EnvironmentRequest::Default,
        directory(workspace.path())
    ]);
    assert_eq!(library_paths(&state), vec![
        path(&root_lib),
        path(&shared_lib),
        path(&default_lib)
    ]);
    assert_eq!(workspace_environment_dirs(&state), vec![workspace
        .path()
        .to_path_buf()]);

    let default = state.world().db().default_environment();
    assert_eq!(
        resolved_paths(&state, default),
        Some(vec![path(&default_lib), path(&shared_lib)])
    );
}

/// A scan that discovers a nested `.Rprofile` adds an environment for its
/// directory and resolves it after the root.
#[tokio::test]
async fn test_scan_discovering_nested_rprofile_resolves_its_environment() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join(".Rprofile"), "").unwrap();
    let [root_lib, sub_lib, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&root_lib)]),
        ),
        (directory(&sub), TestBehavior::Success(vec![path(&sub_lib)])),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    assert_eq!(resolver.calls(), vec![
        EnvironmentRequest::Default,
        directory(workspace.path()),
        directory(&sub)
    ]);
    assert_eq!(workspace_environment_dirs(&state), vec![
        workspace.path().to_path_buf(),
        sub.clone()
    ]);
    assert_eq!(library_paths(&state), vec![path(&root_lib), path(&sub_lib)]);
}

#[tokio::test]
async fn test_removing_folder_drops_environment_and_its_libraries() {
    let _aux = init_aux_for_test();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let [first_lib, second_lib, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(first.path()),
            TestBehavior::Success(vec![path(&first_lib)]),
        ),
        (
            directory(second.path()),
            TestBehavior::Success(vec![path(&second_lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(first.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_change_workspace_folders(second.path()))
        .await;
    assert_eq!(library_paths(&state), vec![
        path(&first_lib),
        path(&second_lib)
    ]);

    state
        .handle_event_to_quiescence(folder_removed(second.path()))
        .await;

    assert_eq!(workspace_environment_dirs(&state), vec![first
        .path()
        .to_path_buf()]);
    assert_eq!(library_paths(&state), vec![path(&first_lib)]);
}

/// A completion for an environment removed while its job ran is dropped, and
/// a re-run queued by a sentinel edit during the job is not started.
#[tokio::test]
async fn test_late_completion_for_removed_environment_is_dropped() {
    let _aux = init_aux_for_test();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    fs::write(second.path().join(".Rprofile"), "").unwrap();
    let [first_lib, second_lib, _] = libraries();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (second_gate, release) = gate(entered_tx);
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(first.path()),
            TestBehavior::Success(vec![path(&first_lib)]),
        ),
        (
            directory(second.path()),
            TestBehavior::Gated(Arc::new(second_gate), vec![path(&second_lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(first.path());
    state.handle_event_to_quiescence(event).await;

    state
        .handle_event_once(did_change_workspace_folders(second.path()))
        .await;
    wait_for_entries(&entered_rx, 1);
    let second_environment = workspace_environment(&state, second.path());
    assert!(is_pending(&state, second_environment));

    state
        .handle_event_once(sentinel_changed(&[&second.path().join(".Rprofile")]))
        .await;
    state.handle_event_once(folder_removed(second.path())).await;

    // No result will be applied to the removed environment, so removal must
    // clear `pending` even while its job is blocked at the gate.
    assert!(!is_pending(&state, second_environment));

    drop(release);
    state.pump_to_quiescence().await;

    assert!(!is_pending(&state, second_environment));
    assert_eq!(resolver.call_count(&directory(second.path())), 1);
    assert_eq!(workspace_environment_dirs(&state), vec![first
        .path()
        .to_path_buf()]);
    assert_eq!(library_paths(&state), vec![path(&first_lib)]);
}

/// A sentinel edit re-runs only the environment whose directory holds it. The
/// previous libraries stay in place until the new result lands.
#[tokio::test]
async fn test_sentinel_edit_reruns_its_environment_and_keeps_libraries_until_result() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join(".Rprofile"), "").unwrap();
    let [root_lib, old_lib, new_lib] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&root_lib)]),
        ),
        (directory(&sub), TestBehavior::Success(vec![path(&old_lib)])),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    assert_eq!(library_paths(&state), vec![path(&root_lib), path(&old_lib)]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (sub_gate, release) = gate(entered_tx);
    resolver.set(
        directory(&sub),
        TestBehavior::Gated(Arc::new(sub_gate), vec![path(&new_lib)]),
    );

    // An R file in the root is in the same batch but re-runs nothing.
    state
        .handle_event_once(sentinel_changed(&[
            &sub.join(".Rprofile"),
            &workspace.path().join("a.R"),
        ]))
        .await;
    wait_for_entries(&entered_rx, 1);

    let sub_environment = workspace_environment(&state, &sub);
    let root_environment = workspace_environment(&state, workspace.path());
    assert_eq!(
        resolved_paths(&state, sub_environment),
        Some(vec![path(&old_lib)])
    );
    assert_eq!(library_paths(&state), vec![path(&root_lib), path(&old_lib)]);
    assert!(is_pending(&state, sub_environment));
    assert!(!is_pending(&state, root_environment));

    drop(release);
    state.pump_to_quiescence().await;

    assert_eq!(resolver.call_count(&directory(workspace.path())), 1);
    assert_eq!(resolver.call_count(&directory(&sub)), 2);
    assert_eq!(library_paths(&state), vec![path(&root_lib), path(&new_lib)]);
    assert!(!is_pending(&state, sub_environment));
}

#[tokio::test]
async fn test_project_activation_and_settings_watchers_refresh_owning_environment() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    fs::create_dir_all(sub.join("renv")).unwrap();
    fs::create_dir_all(sub.join("rv/scripts")).unwrap();
    fs::write(sub.join(".Rprofile"), "").unwrap();
    let files = [
        "renv/activate.R",
        "renv/settings.json",
        "rproject.toml",
        "rv/scripts/activate.R",
    ];
    for file in files {
        fs::write(sub.join(file), "").unwrap();
    }
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
        (directory(&sub), TestBehavior::Success(vec![])),
    ]));
    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        WorldState::new(unresolved_database()),
        lsp_state(Some(resolver.clone())),
    );
    let (event, _response_rx) = initialize_without_configuration(workspace.path(), None);
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let requests = client.request_params();
    let (_, params) = requests
        .into_iter()
        .find(|(method, _)| method == "client/registerCapability")
        .unwrap();
    let params: RegistrationParams = serde_json::from_value(params).unwrap();
    let registration = params
        .registrations
        .into_iter()
        .find(|registration| registration.method == "workspace/didChangeWatchedFiles")
        .unwrap();
    let options: DidChangeWatchedFilesRegistrationOptions =
        serde_json::from_value(registration.register_options.unwrap()).unwrap();
    for (index, file) in files.into_iter().enumerate() {
        assert!(options
            .watchers
            .iter()
            .any(|watcher| { watcher.glob_pattern == GlobPattern::String(format!("**/{file}")) }));
        state
            .handle_event_to_quiescence(sentinel_changed(&[&sub.join(file)]))
            .await;
        assert_eq!(resolver.call_count(&directory(&sub)), index + 2);
    }

    // A matching file outside a discovered environment and an unrelated
    // script inside one must not re-run any environment.
    fs::create_dir_all(sub.join("other/renv")).unwrap();
    fs::write(sub.join("other/renv/settings.json"), "{}").unwrap();
    state
        .handle_event_to_quiescence(sentinel_changed(&[
            &sub.join("other/renv/settings.json"),
            &sub.join("activate.R"),
        ]))
        .await;
    assert_eq!(resolver.call_count(&directory(&sub)), 5);
    assert_eq!(resolver.call_count(&directory(workspace.path())), 1);
    assert_eq!(resolver.call_count(&EnvironmentRequest::Default), 1);
    let db = state.world().db();
    assert_eq!(db.workspace_environments().environments(db).len(), 2);
}

/// Two edits while a job runs lead to exactly one more run, and the result of
/// the superseded run is never applied.
#[tokio::test]
async fn test_edits_during_job_rerun_once_and_drop_superseded_result() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let [first_lib, superseded_lib, final_lib] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&first_lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (workspace_gate, release) = gate(entered_tx);
    resolver.set(
        directory(workspace.path()),
        TestBehavior::Gated(Arc::new(workspace_gate), vec![path(&superseded_lib)]),
    );
    let environment = workspace_environment(&state, workspace.path());
    assert!(!is_pending(&state, environment));

    state
        .handle_event_once(sentinel_changed(&[&rprofile]))
        .await;
    wait_for_entries(&entered_rx, 1);
    assert!(is_pending(&state, environment));

    resolver.set(
        directory(workspace.path()),
        TestBehavior::Success(vec![path(&final_lib)]),
    );
    state
        .handle_event_once(sentinel_changed(&[&rprofile]))
        .await;
    state
        .handle_event_once(sentinel_changed(&[&rprofile]))
        .await;

    drop(release);
    let superseded = state.take_event(is_environment_resolved).await;
    state.handle_event_once(superseded).await;
    assert_eq!(library_paths(&state), vec![path(&first_lib)]);
    assert!(is_pending(&state, environment));

    state.pump_to_quiescence().await;

    assert_eq!(resolver.call_count(&directory(workspace.path())), 3);
    assert_eq!(library_paths(&state), vec![path(&final_lib)]);
    assert!(!is_pending(&state, environment));
}

#[tokio::test]
async fn test_first_failure_leaves_environment_unresolved() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [default_lib, _, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Success(vec![path(&default_lib)]),
        ),
        (
            directory(workspace.path()),
            TestBehavior::Failure("R exited with status 1"),
        ),
    ]));
    let mut state = global_state(Some(resolver));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let environment = workspace_environment(&state, workspace.path());
    assert_eq!(resolved_paths(&state, environment), None);
    assert_eq!(
        failure_message(&state, environment),
        Some(String::from("R exited with status 1"))
    );
    assert_eq!(
        failure_kind(&state, environment),
        Some(EnvironmentFailureKind::Startup)
    );
    assert!(!is_pending(&state, environment));
    assert_eq!(library_paths(&state), vec![path(&default_lib)]);
}

#[tokio::test]
async fn test_failed_rerun_keeps_previous_libraries() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let [lib, _, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    resolver.set(
        directory(workspace.path()),
        TestBehavior::Failure("R exited with status 1"),
    );
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;

    let environment = workspace_environment(&state, workspace.path());
    assert_eq!(resolved_paths(&state, environment), Some(vec![path(&lib)]));
    assert_eq!(
        failure_message(&state, environment),
        Some(String::from("R exited with status 1"))
    );
    assert!(!is_pending(&state, environment));
    assert_eq!(library_paths(&state), vec![path(&lib)]);
}

/// The production database starts with the default unresolved
/// (`unresolved_database()`), and `initialize` only requests its run, so a
/// failed first run leaves it without libraries rather than resolved to none.
#[tokio::test]
async fn test_failed_default_stays_unresolved() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [lib, _, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Failure("R exited with status 1"),
        ),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&lib)]),
        ),
    ]));
    let mut state = global_state(Some(resolver));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let default = state.world().db().default_environment();
    assert_eq!(resolved_paths(&state, default), None);
    assert_eq!(
        failure_message(&state, default),
        Some(String::from("R exited with status 1"))
    );
    assert_eq!(library_paths(&state), vec![path(&lib)]);
}

/// Jobs without a resolver report the same failure for every environment
/// without starting R, and open files get the missing-R diagnostic.
#[tokio::test]
async fn test_missing_r_fails_every_environment() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let script = workspace.path().join("a.R");
    let code = "foo\n";
    fs::write(&script, code).unwrap();
    let mut state = global_state(None);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_open(&script, code))
        .await;

    let default = state.world().db().default_environment();
    let root = workspace_environment(&state, workspace.path());
    for environment in [default, root] {
        assert_eq!(resolved_paths(&state, environment), None);
        assert_eq!(
            failure_message(&state, environment),
            Some(String::from("no R executable was found"))
        );
        assert_eq!(
            failure_kind(&state, environment),
            Some(EnvironmentFailureKind::NoRExecutable)
        );
        assert!(!is_pending(&state, environment));
    }
    assert_eq!(library_paths(&state), Vec::<PathBuf>::new());

    // `legacy_ide` builds the full wording and its tests pin it.
    let messages = open_file_diagnostic_messages(&state, &script);
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("no R executable was found"));
}

/// With R disabled by the host, every environment fails with `RDisabled` and
/// open files get no environment failure diagnostic.
#[tokio::test]
async fn test_disabled_r_fails_every_environment_without_diagnostic() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let script = workspace.path().join("a.R");
    let code = "foo\n";
    fs::write(&script, code).unwrap();
    let mut state = GlobalState::new(TestHandlers, test_client(), RExecutable::Disabled);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_open(&script, code))
        .await;

    let default = state.world().db().default_environment();
    let root = workspace_environment(&state, workspace.path());
    for environment in [default, root] {
        assert_eq!(resolved_paths(&state, environment), None);
        assert_eq!(
            failure_kind(&state, environment),
            Some(EnvironmentFailureKind::RDisabled)
        );
        assert!(!is_pending(&state, environment));
    }
    assert_eq!(
        open_file_diagnostic_messages(&state, &script),
        Vec::<String>::new()
    );
}

/// Host paths list libraries without R, so they resolve the default even when
/// no R executable was found, and their success clears the `NoRExecutable`
/// failure that the default's job at `initialize` recorded.
#[tokio::test]
async fn test_host_default_paths_resolve_default_without_r() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [lib, _, _] = libraries();
    let mut state = global_state(None);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    let default = state.world().db().default_environment();
    assert_eq!(
        failure_kind(&state, default),
        Some(EnvironmentFailureKind::NoRExecutable)
    );

    state
        .handle_event_to_quiescence(default_library_paths(&[&lib]))
        .await;

    assert_eq!(resolved_paths(&state, default), Some(vec![path(&lib)]));
    assert_eq!(failure_message(&state, default), None);
    assert!(!is_pending(&state, default));
    assert_eq!(library_paths(&state), vec![path(&lib)]);
}

/// Host paths that arrive while the default's subprocess runs supersede it:
/// its result is never applied, and the rerun lists the host paths.
#[tokio::test]
async fn test_host_default_paths_supersede_running_subprocess() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [subprocess_lib, host_lib, _] = libraries();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (default_gate, release) = gate(entered_tx);
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Gated(Arc::new(default_gate), vec![path(&subprocess_lib)]),
        ),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    wait_for_entries(&entered_rx, 1);

    state
        .handle_event_once(default_library_paths(&[&host_lib]))
        .await;

    drop(release);
    let superseded = state.take_event(is_environment_resolved).await;
    state.handle_event_once(superseded).await;
    let default = state.world().db().default_environment();
    assert_eq!(resolved_paths(&state, default), None);
    assert!(is_pending(&state, default));

    state.pump_to_quiescence().await;

    assert_eq!(resolver.call_count(&EnvironmentRequest::Default), 1);
    assert_eq!(resolved_paths(&state, default), Some(vec![path(&host_lib)]));
    assert!(!is_pending(&state, default));
}

/// Host paths supplied before `initialize` keep it from starting the
/// default's subprocess, and repeating the same paths schedules no job.
#[tokio::test]
async fn test_host_default_paths_before_initialize_and_repeated() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [lib, _, _] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = global_state(Some(resolver.clone()));

    state
        .handle_event_to_quiescence(default_library_paths(&[&lib]))
        .await;
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    assert_eq!(resolver.call_count(&EnvironmentRequest::Default), 0);
    let default = state.world().db().default_environment();
    assert_eq!(resolved_paths(&state, default), Some(vec![path(&lib)]));

    state
        .handle_event_once(default_library_paths(&[&lib]))
        .await;
    assert!(!is_pending(&state, default));
}

/// The pool's abort event reports a generic failure after a resolver panic, allowing
/// the scheduler to settle.
#[tokio::test]
async fn test_resolver_panic_records_failure() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Panic),
    ]));
    let mut state = global_state(Some(resolver));

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let environment = workspace_environment(&state, workspace.path());
    assert_eq!(resolved_paths(&state, environment), None);
    assert_eq!(
        failure_message(&state, environment),
        Some(String::from(
            "the library resolution job stopped before reporting a result"
        ))
    );
    assert!(!is_pending(&state, environment));
}

/// A result that changes the merged list after `initialized` registers the
/// new list, then unregisters the stored library watcher registration.
#[tokio::test]
async fn test_library_change_replaces_watcher_registration() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let [old_lib, new_lib, default_lib] = libraries();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Success(vec![path(&default_lib)]),
        ),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&old_lib)]),
        ),
    ]));
    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        WorldState::new(unresolved_database()),
        lsp_state(Some(resolver.clone())),
    );

    let (event, _response_rx) = initialize_with_relative_patterns(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let requests = client.request_params();
    let [(method, params)] = requests.as_slice() else {
        panic!("Expected one request at `initialized`, got {requests:?}");
    };
    assert_eq!(method, "client/registerCapability");
    let [(initial_id, initial_watched)] = library_registrations(params).try_into().unwrap();
    assert_eq!(initial_watched, vec![uri(&old_lib), uri(&default_lib)]);

    resolver.set(
        directory(workspace.path()),
        TestBehavior::Success(vec![path(&new_lib)]),
    );
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;

    let requests = client.request_params();
    let [_, (register_method, register_params), (unregister_method, unregister_params)] =
        requests.as_slice()
    else {
        panic!("Expected a registration and an unregistration, got {requests:?}");
    };

    assert_eq!(unregister_method, "client/unregisterCapability");
    let unregistrations: UnregistrationParams =
        serde_json::from_value(unregister_params.clone()).unwrap();
    let ids: Vec<&str> = unregistrations
        .unregisterations
        .iter()
        .map(|unregistration| unregistration.id.as_str())
        .collect();
    assert_eq!(ids, vec![initial_id.as_str()]);

    assert_eq!(register_method, "client/registerCapability");
    let [(new_id, new_watched)] = library_registrations(register_params).try_into().unwrap();
    assert_ne!(new_id, initial_id);
    assert_eq!(new_watched, vec![uri(&new_lib), uri(&default_lib)]);
}

/// Clients send `initialized` while R is still starting, so `initialized`
/// registers no library watchers. The first library registration comes from a
/// later result, with nothing to unregister, and an empty list only
/// unregisters.
#[tokio::test]
async fn test_library_watchers_follow_results_after_initialized() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let [root_lib, _, _] = libraries();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (default_gate, release) = gate(entered_tx);
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Gated(Arc::new(default_gate), vec![]),
        ),
        (
            directory(workspace.path()),
            TestBehavior::Success(vec![path(&root_lib)]),
        ),
    ]));
    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        WorldState::new(unresolved_database()),
        lsp_state(Some(resolver.clone())),
    );

    let (event, _response_rx) = initialize_with_relative_patterns(workspace.path());
    state.handle_event_once(event).await;
    wait_for_entries(&entered_rx, 1);
    state.handle_event_once(initialized()).await;

    let requests = client.request_params();
    let [(method, params)] = requests.as_slice() else {
        panic!("Expected one request at `initialized`, got {requests:?}");
    };
    assert_eq!(method, "client/registerCapability");
    assert_eq!(library_registrations(params), Vec::new());

    drop(release);
    state.pump_to_quiescence().await;

    let requests = client.request_params();
    let [_, (register_method, register_params)] = requests.as_slice() else {
        panic!("Expected one registration after resolution, got {requests:?}");
    };
    assert_eq!(register_method, "client/registerCapability");
    let [(id, watched)] = library_registrations(register_params).try_into().unwrap();
    assert_eq!(watched, vec![uri(&root_lib)]);

    resolver.set(directory(workspace.path()), TestBehavior::Success(vec![]));
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;

    let requests = client.request_params();
    let [_, _, (unregister_method, unregister_params)] = requests.as_slice() else {
        panic!("Expected one unregistration after the list emptied, got {requests:?}");
    };
    assert_eq!(unregister_method, "client/unregisterCapability");
    let unregistrations: UnregistrationParams =
        serde_json::from_value(unregister_params.clone()).unwrap();
    let ids: Vec<&str> = unregistrations
        .unregisterations
        .iter()
        .map(|unregistration| unregistration.id.as_str())
        .collect();
    assert_eq!(ids, vec![id.as_str()]);
}

/// A first startup failure suppresses semantic diagnostics. After a success,
/// another failure retains semantic diagnostics and adds a warning. Success
/// clears either failure diagnostic.
#[tokio::test]
async fn test_open_file_diagnostics_follow_environment_failures() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let script = workspace.path().join("a.R");
    let code = "foo\n1 }\n";
    fs::write(&script, code).unwrap();

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Failure("R exited with status 1"),
        ),
    ]));
    let mut state = global_state_with_scopes(Some(resolver.clone()), vec![Vec::new()]);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_open(&script, code))
        .await;

    let dir = workspace.path().display();
    let rprofile_shown = rprofile.display();
    let diagnostics = open_file_diagnostics(&state, &script);
    let [failure, syntax] = diagnostics.as_slice() else {
        panic!("Expected two diagnostics, got {diagnostics:?}");
    };
    assert_eq!(failure.severity, Some(DiagnosticSeverity::INFORMATION));
    assert_eq!(
        failure.message,
        format!(
            "R startup failed in {dir}, so only syntax is checked. See {rprofile_shown}.\n\
             \n\
             R exited with status 1\n\
             \n\
             {fixes}",
            fixes = workspace_fixes()
        )
    );
    let full = vec![
        syntax.message.clone(),
        String::from("No symbol named 'foo' in scope."),
    ];

    resolver.set(directory(workspace.path()), TestBehavior::Success(vec![]));
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;
    assert_eq!(open_file_diagnostic_messages(&state, &script), full);

    resolver.set(
        directory(workspace.path()),
        TestBehavior::Failure("R exited with status 1"),
    );
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;

    let diagnostics = open_file_diagnostics(&state, &script);
    let [failure, rest @ ..] = diagnostics.as_slice() else {
        panic!("Expected diagnostics");
    };
    assert_eq!(failure.severity, Some(DiagnosticSeverity::WARNING));
    assert_eq!(
        failure.message,
        format!(
            "R startup failed in {dir}, so libraries come from the last successful startup. \
             See {rprofile_shown}.\n\
             \n\
             R exited with status 1\n\
             \n\
             {fixes}",
            fixes = workspace_fixes()
        )
    );
    let rest: Vec<String> = rest
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    assert_eq!(rest, full);

    resolver.set(directory(workspace.path()), TestBehavior::Success(vec![]));
    state
        .handle_event_to_quiescence(sentinel_changed(&[&rprofile]))
        .await;
    assert_eq!(open_file_diagnostic_messages(&state, &script), full);
}

/// What the main loop publishes for an open file follows its environment
/// without a document edit: syntax only while the first run is in flight, the
/// startup failure once it fails, and full diagnostics once a rerun succeeds.
#[tokio::test]
async fn test_published_diagnostics_follow_environment_resolution() {
    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "").unwrap();
    let script = workspace.path().join("a.R");
    let code = "foo\n1 }\n";
    fs::write(&script, code).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (workspace_gate, release) = gate(entered_tx);
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::GatedFailure(Arc::new(workspace_gate), "R exited with status 1"),
        ),
    ]));
    let mut state = global_state_with_scopes(Some(resolver.clone()), vec![Vec::new()]);
    let mut aux_rx = state.install_auxiliary().unwrap();

    // Scanning places `a.R` in the workspace root, so it uses the workspace
    // environment, whose run is then held at the gate.
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.pump_scans_to_quiescence().await;
    wait_for_entries(&entered_rx, 1);

    state.handle_event_once(did_open(&script, code)).await;
    let published = pump_publications(&mut state, &mut aux_rx, &script, |_state, published| {
        !published.is_empty()
    })
    .await;
    let [syntax] = published[0].as_slice() else {
        panic!("Expected one diagnostic, got {published:?}");
    };
    // The syntax error at the unmatched `}`.
    assert_eq!(syntax.range.start, Position::new(1, 2));

    drop(release);
    let published = pump_publications(&mut state, &mut aux_rx, &script, |state, _published| {
        state.is_settled()
    })
    .await;
    let Some(last) = published.last() else {
        panic!("Expected a publication after the failed run");
    };
    let [failure, after] = last.as_slice() else {
        panic!("Expected two diagnostics, got {last:?}");
    };
    assert_eq!(failure.severity, Some(DiagnosticSeverity::INFORMATION));
    assert_eq!(
        failure.message,
        format!(
            "R startup failed in {dir}, so only syntax is checked. See {rprofile}.\n\
             \n\
             R exited with status 1\n\
             \n\
             {fixes}",
            fixes = workspace_fixes(),
            dir = workspace.path().display(),
            rprofile = rprofile.display(),
        )
    );
    assert_eq!(after, syntax);

    resolver.set(directory(workspace.path()), TestBehavior::Success(vec![]));
    state
        .handle_event_once(sentinel_changed(&[&rprofile]))
        .await;
    let published = pump_publications(&mut state, &mut aux_rx, &script, |state, _published| {
        state.is_settled()
    })
    .await;
    let Some(last) = published.last() else {
        panic!("Expected a publication after the successful run");
    };
    let messages: Vec<&str> = last
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert_eq!(messages, vec![
        syntax.message.as_str(),
        "No symbol named 'foo' in scope."
    ]);
}

/// The production resolver starts R in the workspace, whose `.Rprofile` prints
/// to both streams and prepends a fixture library. The noise doesn't reach the
/// result file, and the default environment doesn't run the workspace profile.
#[tokio::test]
async fn test_r_process_resolver_follows_workspace_rprofile() {
    let home = tempfile::tempdir().unwrap();
    isolate_r_startup(home.path());
    let _aux = init_aux_for_test();

    let library = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("envfixture")
        .version("1.0.0")
        .write_installed(&library.path().join("envfixture"));

    let workspace = tempfile::tempdir().unwrap();
    let library_literal = r_string_path(library.path());
    fs::write(
        workspace.path().join(".Rprofile"),
        format!(
            "cat('stdout noise\\n')\n\
             message('stderr noise')\n\
             .libPaths(c('{library_literal}', .libPaths()))\n"
        ),
    )
    .unwrap();

    let mut state = r_process_global_state();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let db = state.world().db();
    let environment = workspace_environment(&state, workspace.path());
    let EnvironmentStatus::Resolved(roots) = environment.status(db) else {
        panic!("Expected the workspace environment to resolve");
    };
    let fixture_root = roots[0];
    assert_eq!(
        canonical(fixture_root.path(db).as_path().unwrap().as_std_path()),
        canonical(library.path())
    );

    let package = environment.package_by_name(db, "envfixture").unwrap();
    assert_eq!(db.root_by_package(package), Some(fixture_root));

    // Both processes inherit the same isolated startup environment, so the
    // workspace profile's prepended library is the only difference.
    let default = db.default_environment();
    let default_paths = resolved_paths(&state, default).unwrap();
    assert!(!default_paths.is_empty());
    let workspace_paths = resolved_paths(&state, environment).unwrap();
    assert_eq!(workspace_paths[1..], default_paths[..]);
}

/// The production resolver reports a failing `.Rprofile` with R's error from
/// `stderr`, and the open file gets syntax diagnostics only.
#[tokio::test]
async fn test_r_process_resolver_reports_failing_rprofile() {
    let home = tempfile::tempdir().unwrap();
    isolate_r_startup(home.path());
    let _aux = init_aux_for_test();

    let workspace = tempfile::tempdir().unwrap();
    let rprofile = workspace.path().join(".Rprofile");
    fs::write(&rprofile, "stop('boom')\n").unwrap();

    // Unresolved symbols are reported by semantic diagnostics, which the gate
    // skips.
    let script = workspace.path().join("a.R");
    let code = "foo\n";
    fs::write(&script, code).unwrap();

    let mut state = r_process_global_state();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_open(&script, code))
        .await;

    let diagnostics = open_file_diagnostics(&state, &script);
    let [failure] = diagnostics.as_slice() else {
        panic!("Expected one diagnostic, got {diagnostics:?}");
    };
    assert_eq!(failure.severity, Some(DiagnosticSeverity::INFORMATION));
    assert_eq!(
        failure.message,
        format!(
            "R startup failed in {dir}, so only syntax is checked. See {rprofile}.\n\
             \n\
             R exited with status 1:\n\
             Error: boom\n\
             Execution halted\n\
             \n\
             {fixes}",
            fixes = workspace_fixes(),
            dir = workspace.path().display(),
            rprofile = rprofile.display(),
        )
    );
}

/// A `.Rprofile` that quits R exits with status 0 before the script runs. The
/// missing result file makes it a failure, not an environment with no
/// libraries.
#[tokio::test]
async fn test_r_process_resolver_reports_rprofile_that_quits() {
    let home = tempfile::tempdir().unwrap();
    isolate_r_startup(home.path());
    let _aux = init_aux_for_test();

    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join(".Rprofile"), "q('no')\n").unwrap();

    let mut state = r_process_global_state();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let environment = workspace_environment(&state, workspace.path());
    assert_eq!(resolved_paths(&state, environment), None);
    assert_eq!(
        failure_message(&state, environment),
        Some(String::from(
            "R exited before reporting its library paths, a startup file may have quit R"
        ))
    );
}

/// A workspace folder deleted on disk while open fails with its directory
/// named, not as a missing R executable. Needs no R, since the check comes
/// before spawning.
#[test]
fn test_r_process_resolver_reports_missing_directory() {
    let parent = tempfile::tempdir().unwrap();
    let missing = parent.path().join("deleted");
    let Err(err) = RProcessResolver.resolve(Path::new("R"), &directory(&missing)) else {
        panic!("Expected a failure for a missing directory");
    };
    assert_eq!(
        format!("{err:#}"),
        format!("the directory {} doesn't exist", missing.display())
    );
}

/// A matching workspace pin selects its installation, while the default
/// keeps the server's R. Neither produces a pin warning.
#[tokio::test]
async fn test_pinned_environment_resolves_with_matching_build() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_5)),
    ]);
    assert_eq!(shown_warnings(&mut aux_rx), Vec::<String>::new());
}

/// A pin no installation matches falls back to the server's R with one
/// warning. Rerunning with the same outcome shows nothing, and changing the
/// pinned version shows a new warning.
#[tokio::test]
async fn test_unmatched_pin_repeated_warning_is_shown_once() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let lock = workspace.path().join("renv.lock");
    write_renv_lock(workspace.path(), "4.2.0");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.2.0", &lock
    )]);

    state
        .handle_event_to_quiescence(sentinel_changed(&[&lock]))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), Vec::<String>::new());

    write_renv_lock(workspace.path(), "4.1.0");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&lock]))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.1.0", &lock
    )]);

    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(SERVER_R)),
    ]);
    let root = workspace_environment(&state, workspace.path());
    assert_eq!(failure_message(&state, root), None);
}

/// This ignored test specifies a console-R mismatch warning. It needs a way
/// to identify the session's environment before the core can decide whether
/// that environment's pin conflicts with the console's R.
#[ignore = "open: the core can't tell which environment a session runs in; see the r-versions plan"]
#[tokio::test]
async fn test_session_r_not_matching_pin_warns_once() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let [lib, _, _] = libraries();
    write_renv_lock(workspace.path(), "4.5.2");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(default_library_paths(&[&lib]))
        .await;

    let warnings = shown_warnings(&mut aux_rx);
    let mismatches: Vec<_> = warnings
        .iter()
        .filter(|warning| warning.contains("console") || warning.contains("session"))
        .collect();
    assert_eq!(mismatches.len(), 1, "warnings: {warnings:?}");
}

/// Pins from several tools that disagree warn once, naming the pin used.
#[tokio::test]
async fn test_disagreeing_pins_warn_and_use_higher_ranked_tool() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let manifest = workspace.path().join("rproject.toml");
    write_renv_lock(workspace.path(), "4.5.2");
    fs::write(&manifest, "[project]\nr_version = \"4.3\"\n").unwrap();
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(sentinel_changed(&[&manifest]))
        .await;

    assert_eq!(shown_warnings(&mut aux_rx), vec![format!(
        "R version pins disagree: rv pins 4.3 in `{manifest}` and renv pins 4.5.2 in \
         `{lock}`. Using the rv pin.",
        manifest = manifest.display(),
        lock = workspace.path().join("renv.lock").display(),
    )]);
    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_3)),
        (directory(workspace.path()), PathBuf::from(R_4_3)),
    ]);
}

/// A nested environment without a pin inherits its parent's, while a nested
/// environment with its own pin overrides it.
#[tokio::test]
async fn test_nested_environments_inherit_or_override_pin() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let inherit = workspace.path().join("inherit");
    let own = workspace.path().join("own");
    fs::create_dir(&inherit).unwrap();
    fs::create_dir(&own).unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    fs::write(inherit.join(".Rprofile"), "").unwrap();
    fs::write(own.join(".Renviron"), "").unwrap();
    fs::write(
        own.join("rproject.toml"),
        "[project]\nr_version = \"4.3\"\n",
    )
    .unwrap();
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
        (directory(&inherit), TestBehavior::Success(vec![])),
        (directory(&own), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_5)),
        (directory(&inherit), PathBuf::from(R_4_5)),
        (directory(&own), PathBuf::from(R_4_3)),
    ]);
}

/// Editing a pin reruns its environment and the nested environments that
/// inherit it, each with the newly chosen build.
#[tokio::test]
async fn test_pin_edit_reruns_environments_that_inherit_it() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    fs::create_dir(&sub).unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    fs::write(sub.join(".Rprofile"), "").unwrap();
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
        (directory(&sub), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    write_renv_lock(workspace.path(), "4.3.3");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&workspace.path().join("renv.lock")]))
        .await;

    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_5)),
        (directory(&sub), PathBuf::from(R_4_5)),
        (directory(workspace.path()), PathBuf::from(R_4_3)),
        (directory(&sub), PathBuf::from(R_4_3)),
    ]);
}

/// A nested directory holding only a lock file is not an environment, whether
/// the lock exists at startup or is created later. Its lock doesn't override
/// the pin of the enclosing environment, which resolves once with the root's
/// pinned build.
#[tokio::test]
async fn test_lock_only_directories_are_not_environments() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let locked = workspace.path().join("locked");
    let fresh = workspace.path().join("fresh");
    fs::create_dir(&locked).unwrap();
    fs::create_dir(&fresh).unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    write_renv_lock(&locked, "4.3.3");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    assert_eq!(workspace_environment_dirs(&state), vec![workspace
        .path()
        .to_path_buf()]);

    write_renv_lock(&fresh, "4.3.3");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&fresh.join("renv.lock")]))
        .await;

    assert_eq!(workspace_environment_dirs(&state), vec![workspace
        .path()
        .to_path_buf()]);
    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_5)),
    ]);
}

/// A directory without a startup file is not an environment even when it
/// holds a pin, but an environment below it uses that pin. Editing the pin
/// reruns that environment and not the enclosing one.
#[tokio::test]
async fn test_pin_in_intermediate_directory_applies_to_nested_environment() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let intermediate = workspace.path().join("intermediate");
    let child = intermediate.join("child");
    fs::create_dir_all(&child).unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    write_renv_lock(&intermediate, "4.3.3");
    fs::write(child.join(".Rprofile"), "").unwrap();
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
        (directory(&child), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    assert_eq!(workspace_environment_dirs(&state), vec![
        workspace.path().to_path_buf(),
        child.clone()
    ]);

    write_renv_lock(&intermediate, "4.5.2");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&intermediate.join("renv.lock")]))
        .await;

    assert_eq!(resolver.builds(), vec![
        (EnvironmentRequest::Default, PathBuf::from(SERVER_R)),
        (directory(workspace.path()), PathBuf::from(R_4_5)),
        (directory(&child), PathBuf::from(R_4_3)),
        (directory(&child), PathBuf::from(R_4_5)),
    ]);
}

/// Nested environments inheriting an unmatched pin produce the same warning,
/// which is shown once. A pin edit shows the new pin's warning once, and
/// editing the pin back shows the first warning again, since no environment
/// produced it in between.
#[tokio::test]
async fn test_unmatched_pin_inherited_by_nested_environments_warns_once() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let lock = workspace.path().join("renv.lock");
    let a = workspace.path().join("a");
    let b = workspace.path().join("b");
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(".Renviron"), "").unwrap();
    }
    write_renv_lock(workspace.path(), "4.2.0");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
        (directory(&a), TestBehavior::Success(vec![])),
        (directory(&b), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    assert_eq!(workspace_environment_dirs(&state), vec![
        workspace.path().to_path_buf(),
        a.clone(),
        b.clone()
    ]);
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.2.0", &lock
    )]);

    write_renv_lock(workspace.path(), "4.1.0");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&lock]))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.1.0", &lock
    )]);

    write_renv_lock(workspace.path(), "4.2.0");
    state
        .handle_event_to_quiescence(sentinel_changed(&[&lock]))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.2.0", &lock
    )]);
    let environment_runs = [directory(workspace.path()), directory(&a), directory(&b)]
        .into_iter()
        .map(|request| (request, PathBuf::from(SERVER_R)));
    let expected: Vec<_> = [(EnvironmentRequest::Default, PathBuf::from(SERVER_R))]
        .into_iter()
        .chain(environment_runs.clone().cycle().take(9))
        .collect();
    assert_eq!(resolver.builds(), expected);
}

/// Removing the folder whose environment produced a warning drops that
/// warning, so adding the folder back shows it again.
#[tokio::test]
async fn test_unmatched_pin_warns_again_after_folder_is_removed_and_added() {
    let _aux = init_aux_for_test();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let lock = second.path().join("renv.lock");
    write_renv_lock(second.path(), "4.2.0");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(first.path()), TestBehavior::Success(vec![])),
        (directory(second.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(first.path());
    state.handle_event_to_quiescence(event).await;
    state
        .handle_event_to_quiescence(did_change_workspace_folders(second.path()))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.2.0", &lock
    )]);

    state
        .handle_event_to_quiescence(folder_removed(second.path()))
        .await;
    state
        .handle_event_to_quiescence(did_change_workspace_folders(second.path()))
        .await;
    assert_eq!(shown_warnings(&mut aux_rx), vec![unmatched_warning(
        "4.2.0", &lock
    )]);
}

/// With R disabled, pins do not enable it. Environment resolutions fail
/// with `RDisabled` and produce no pin warnings.
#[tokio::test]
async fn test_disabled_r_ignores_pins() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    let mut state = GlobalState::new(TestHandlers, test_client(), RExecutable::Disabled);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let default = state.world().db().default_environment();
    let root = workspace_environment(&state, workspace.path());
    for environment in [default, root] {
        assert_eq!(resolved_paths(&state, environment), None);
        assert_eq!(
            failure_kind(&state, environment),
            Some(EnvironmentFailureKind::RDisabled)
        );
    }
    assert_eq!(shown_warnings(&mut aux_rx), Vec::<String>::new());
}

/// A workspace records its pinned build, while the default records the
/// server's R even when the host supplies paths without running resolution.
#[tokio::test]
async fn test_environments_record_their_build() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.3.3");
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (directory(workspace.path()), TestBehavior::Success(vec![])),
    ]));
    let mut state = pinned_global_state(&resolver);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let default = state.world().db().default_environment();
    let root = workspace_environment(&state, workspace.path());
    let db = state.world().db();
    assert_eq!(default.build(db), &Some(RBuild::new(SERVER_R)));
    assert_eq!(root.build(db), &Some(RBuild::new(R_4_3)));

    let lib = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(default_library_paths(&[&lib]))
        .await;
    let db = state.world().db();
    assert_eq!(resolved_paths(&state, default), Some(vec![path(&lib)]));
    assert_eq!(default.build(db), &Some(RBuild::new(SERVER_R)));
}

/// Environments with different builds share the same package identity for a
/// shared library. The package reports its home's build. Sharing is logged
/// once per library and set of builds, not on every rerun.
#[tokio::test]
async fn test_library_shared_across_builds_reports_home_build_and_logs_once() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    fs::create_dir(&sub).unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    fs::write(sub.join(".Rprofile"), "").unwrap();
    write_renv_lock(&sub, "4.3.3");
    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("shared")
        .version("1.0.0")
        .write_installed(&lib.path().join("shared"));
    let libraries = vec![lib.path().to_path_buf()];
    let resolver = Arc::new(TestEnvironmentResolver::new([
        (EnvironmentRequest::Default, TestBehavior::Success(vec![])),
        (
            directory(workspace.path()),
            TestBehavior::Success(libraries.clone()),
        ),
        (directory(&sub), TestBehavior::Success(libraries)),
    ]));
    let mut state = pinned_global_state(&resolver);
    let mut aux_rx = state.install_auxiliary().unwrap();

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    let root = workspace_environment(&state, workspace.path());
    let nested = workspace_environment(&state, &sub);
    let db = state.world().db();
    let package = root.package_by_name(db, "shared").unwrap();
    assert_eq!(nested.package_by_name(db, "shared"), Some(package));
    assert_eq!(package.environment(db), root);
    assert_eq!(package.r_build(db), Some(&RBuild::new(R_4_5)));
    assert_eq!(shared_library_logs(&mut aux_rx), vec![format!(
        "R library {lib} is listed by environments running different R builds \
         ({R_4_3}, {R_4_5}). Its packages are analysed for {root_dir}, and their jobs run \
         R at {R_4_5}.",
        lib = FilePath::from_path_buf(lib.path().to_path_buf()).unwrap(),
        root_dir = FilePath::from_path_buf(workspace.path().to_path_buf()).unwrap(),
    )]);

    state
        .handle_event_to_quiescence(sentinel_changed(&[&sub.join("renv.lock")]))
        .await;
    assert_eq!(shared_library_logs(&mut aux_rx), Vec::<String>::new());
}

/// Make the R subprocesses started by [`RProcessResolver`] read only the
/// fixture's user startup files, whatever the machine or CI configures.
///
/// When `R_PROFILE_USER` or `R_ENVIRON_USER` is set, R reads that file instead
/// of `.Rprofile` or `.Renviron` in the working directory, so both are removed.
/// R then falls back to `~/.Rprofile` and `~/.Renviron` in directories without
/// their own, including the default environment's empty working directory, so
/// `HOME` and `R_USER` (the home directory of R on Windows) point at the empty
/// `home`. `LANGUAGE` keeps R's messages untranslated, since tests compare the
/// `stderr` R reports for a failing startup.
///
/// The resolver passes no environment of its own, so its R processes inherit
/// these settings. Call this before the test starts any thread, since
/// `set_var()` races with concurrent environment reads. nextest runs each test
/// in its own process, so the changes don't reach other tests.
fn isolate_r_startup(home: &Path) {
    unsafe {
        std::env::remove_var("R_PROFILE_USER");
        std::env::remove_var("R_ENVIRON_USER");
        std::env::set_var("HOME", home);
        std::env::set_var("R_USER", home);
        std::env::set_var("LANGUAGE", "en");
    }
}

fn r_process_global_state() -> GlobalState<TestHandlers> {
    GlobalState::from_parts(
        TestHandlers,
        test_client(),
        WorldState::new(unresolved_database()),
        LspState::new()
            .with_environment_scheduler(EnvironmentScheduler::new(RExecutable::Found(find_r()))),
    )
}

/// Escape the path for the inside of a single-quoted R string literal. Windows
/// paths contain backslashes, and a temporary directory can contain an
/// apostrophe (`O'Brien`), either of which would otherwise break the literal.
fn r_string_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
}

/// R normalizes the paths given to `.libPaths()`, which resolves symlinks such
/// as macOS's `/tmp` and `/var`. Compare canonical paths on both sides.
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap()
}

/// Generate diagnostics for the open buffer directly, without waiting for
/// background publication.
fn open_file_diagnostics(state: &GlobalState<TestHandlers>, path: &Path) -> Vec<Diagnostic> {
    let world = state.world();
    let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
    let open_file = world.open_file(&file_path).unwrap();
    generate_diagnostics(
        world.db(),
        open_file.file(),
        open_file.wire_uri(),
        &world.config.diagnostics,
        TestHandlers::HOST_PROFILE.diagnostics.restart,
        TestHandlers::HOST_PROFILE.diagnostics.source,
        world.config.position_encoding,
        world.session_scopes(),
        false,
        false,
    )
}

fn open_file_diagnostic_messages(state: &GlobalState<TestHandlers>, path: &Path) -> Vec<String> {
    open_file_diagnostics(state, path)
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

/// Pump the main loop until `done` holds, returning the diagnostics published
/// for `path` meanwhile, oldest first. Publications come from the auxiliary
/// channel, so they have passed refresh scheduling and generation filtering.
///
/// The analysis pool can go idle without sending an event, so `done` is
/// re-checked every millisecond rather than only after events.
async fn pump_publications(
    state: &mut GlobalState<TestHandlers>,
    aux_rx: &mut UnboundedReceiver<AuxiliaryEvent>,
    path: &Path,
    done: impl Fn(&GlobalState<TestHandlers>, &[Vec<Diagnostic>]) -> bool,
) -> Vec<Vec<Diagnostic>> {
    const POLL: Duration = Duration::from_millis(1);
    const TIMEOUT: Duration = Duration::from_secs(30);

    let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let mut published = Vec::new();
    loop {
        while let Ok(event) = aux_rx.try_recv() {
            let AuxiliaryEvent::PublishDiagnostics(publication) = event else {
                continue;
            };
            if publication.path == file_path {
                published.push(publication.diagnostics);
            }
        }
        if done(state, &published) {
            return published;
        }
        if Instant::now() > deadline {
            panic!(
                "No expected diagnostics for {path} within {TIMEOUT:?}, got {published:?}",
                path = path.display()
            );
        }
        if let Ok(event) = tokio::time::timeout(POLL, state.next_event()).await {
            state.handle_event_once(event).await;
        }
    }
}

fn global_state(resolver: Option<Arc<TestEnvironmentResolver>>) -> GlobalState<TestHandlers> {
    global_state_with_scopes(resolver, Vec::new())
}

/// Tests that expect "No symbol named" diagnostics need non-empty `scopes`,
/// since empty session scopes skip the unknown-symbol check.
fn global_state_with_scopes(
    resolver: Option<Arc<TestEnvironmentResolver>>,
    scopes: Vec<Vec<String>>,
) -> GlobalState<TestHandlers> {
    let mut world = WorldState::new(unresolved_database());
    world.set_session_scopes(scopes);
    GlobalState::from_parts(TestHandlers, test_client(), world, lsp_state(resolver))
}

fn lsp_state(resolver: Option<Arc<TestEnvironmentResolver>>) -> LspState {
    let scheduler = match resolver {
        Some(resolver) => EnvironmentScheduler::with_resolver(resolver),
        None => EnvironmentScheduler::new(RExecutable::NotFound),
    };
    LspState::new().with_environment_scheduler(scheduler)
}

/// The server's R is 4.4.1, with 4.5.2 and 4.3.3 also installed.
fn pinned_global_state(resolver: &Arc<TestEnvironmentResolver>) -> GlobalState<TestHandlers> {
    GlobalState::from_parts(
        TestHandlers,
        test_client(),
        WorldState::new(unresolved_database()),
        LspState::new().with_environment_scheduler(pinned_environments(resolver)),
    )
}

fn unmatched_warning(version: &str, lock: &Path) -> String {
    format!(
        "No installed R matches version {version} pinned by renv in `{lock}`. \
         Using R 4.4.1 at `{SERVER_R}` instead. \
         Restart the language server after installing a matching R.",
        lock = lock.display()
    )
}

/// Drain the log messages about libraries shared across builds so far.
fn shared_library_logs(aux_rx: &mut UnboundedReceiver<AuxiliaryEvent>) -> Vec<String> {
    let mut logs = Vec::new();
    while let Ok(event) = aux_rx.try_recv() {
        if let AuxiliaryEvent::Log(_level, message) = event {
            if message.contains("different R builds") {
                logs.push(message);
            }
        }
    }
    logs
}

/// Drain the warnings shown with `window/showMessage` so far.
fn shown_warnings(aux_rx: &mut UnboundedReceiver<AuxiliaryEvent>) -> Vec<String> {
    let mut warnings = Vec::new();
    while let Ok(event) = aux_rx.try_recv() {
        if let AuxiliaryEvent::ShowMessage(typ, message) = event {
            assert_eq!(typ, MessageType::WARNING);
            warnings.push(message);
        }
    }
    warnings
}

/// Empty directories suffice because these tests check library paths, not
/// installed packages.
fn libraries() -> [TempDir; 3] {
    [(); 3].map(|()| tempfile::tempdir().unwrap())
}

fn path(dir: &TempDir) -> PathBuf {
    dir.path().to_path_buf()
}

fn uri(dir: &TempDir) -> Uri {
    Uri::from_file_path(dir.path()).unwrap()
}

fn directory(dir: &Path) -> EnvironmentRequest {
    EnvironmentRequest::Directory(dir.to_path_buf())
}

fn library_paths(state: &GlobalState<TestHandlers>) -> Vec<PathBuf> {
    let db = state.world().db();
    db.library_roots()
        .roots(db)
        .iter()
        .map(|root| root.path(db).as_path().unwrap().as_std_path().to_path_buf())
        .collect()
}

fn workspace_environment_dirs(state: &GlobalState<TestHandlers>) -> Vec<PathBuf> {
    let db = state.world().db();
    db.workspace_environments()
        .environments(db)
        .iter()
        .map(|environment| {
            let dir = environment.dir(db).as_ref().unwrap();
            dir.as_path().unwrap().as_std_path().to_path_buf()
        })
        .collect()
}

fn workspace_environment(state: &GlobalState<TestHandlers>, dir: &Path) -> Environment {
    let db = state.world().db();
    let found = db
        .workspace_environments()
        .environments(db)
        .iter()
        .copied()
        .find(|environment| {
            environment
                .dir(db)
                .as_ref()
                .and_then(|env_dir| env_dir.as_path())
                .is_some_and(|env_dir| env_dir.as_std_path() == dir)
        });
    match found {
        Some(environment) => environment,
        None => panic!("No live environment for {}", dir.display()),
    }
}

fn resolved_paths(
    state: &GlobalState<TestHandlers>,
    environment: Environment,
) -> Option<Vec<PathBuf>> {
    let db = state.world().db();
    match environment.status(db) {
        EnvironmentStatus::Unresolved => None,
        EnvironmentStatus::Resolved(roots) => Some(
            roots
                .iter()
                .map(|root| root.path(db).as_path().unwrap().as_std_path().to_path_buf())
                .collect(),
        ),
    }
}

fn failure_message(state: &GlobalState<TestHandlers>, environment: Environment) -> Option<String> {
    let db = state.world().db();
    environment
        .failure(db)
        .as_ref()
        .map(|failure| failure.message.clone())
}

fn failure_kind(
    state: &GlobalState<TestHandlers>,
    environment: Environment,
) -> Option<EnvironmentFailureKind> {
    let db = state.world().db();
    environment.failure(db).as_ref().map(|failure| failure.kind)
}

fn is_pending(state: &GlobalState<TestHandlers>, environment: Environment) -> bool {
    environment.libraries_pending(state.world().db())
}

fn is_environment_resolved(event: &Event<TestHandlers>) -> bool {
    matches!(event, Event::Core(CoreEvent::EnvironmentResolved(_)))
}

fn sentinel_changed(paths: &[&Path]) -> Event<TestHandlers> {
    let changes = paths
        .iter()
        .map(|path| FileEvent {
            uri: Uri::from_file_path(path).unwrap(),
            typ: FileChangeType::CHANGED,
        })
        .collect();
    Event::Lsp(LspMessage::Notification(
        LspNotification::DidChangeWatchedFiles(DidChangeWatchedFilesParams { changes }),
    ))
}

fn folder_removed(path: &Path) -> Event<TestHandlers> {
    Event::Lsp(LspMessage::Notification(
        LspNotification::DidChangeWorkspaceFolders(DidChangeWorkspaceFoldersParams {
            event: WorkspaceFoldersChangeEvent {
                added: vec![],
                removed: vec![WorkspaceFolder {
                    uri: Uri::from_file_path(path).unwrap(),
                    name: String::new(),
                }],
            },
        }),
    ))
}

/// An `initialize` request from a client that can watch libraries outside the
/// workspace through relative patterns.
fn initialize_with_relative_patterns(
    path: &Path,
) -> (
    Event<TestHandlers>,
    UnboundedReceiver<RequestResponse<TestHandlers>>,
) {
    let params = InitializeParams {
        capabilities: ClientCapabilities {
            workspace: Some(WorkspaceClientCapabilities {
                did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                    relative_pattern_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        workspace_folders: Some(vec![WorkspaceFolder {
            uri: Uri::from_file_path(path).unwrap(),
            name: String::new(),
        }]),
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let event = Event::Lsp(LspMessage::Request(LspRequest::Initialize(params), tx));
    (event, rx)
}

/// The id and watched base URIs of each library watcher registration in a
/// `client/registerCapability` request. Library watchers are the ones with
/// relative patterns.
fn library_registrations(params: &Value) -> Vec<(String, Vec<Uri>)> {
    let params: RegistrationParams = serde_json::from_value(params.clone()).unwrap();
    params
        .registrations
        .into_iter()
        .filter_map(|registration| {
            let options: DidChangeWatchedFilesRegistrationOptions =
                serde_json::from_value(registration.register_options?).ok()?;
            let watched: Vec<Uri> = options
                .watchers
                .into_iter()
                .filter_map(|watcher| match watcher.glob_pattern {
                    GlobPattern::Relative(pattern) => match pattern.base_uri {
                        OneOf::Right(uri) => Some(uri),
                        OneOf::Left(folder) => Some(folder.uri),
                    },
                    GlobPattern::String(_) => None,
                })
                .collect();
            if watched.is_empty() {
                return None;
            }
            Some((registration.id, watched))
        })
        .collect()
}

fn default_library_paths(libs: &[&TempDir]) -> Event<TestHandlers> {
    let paths = libs.iter().map(|lib| path(lib)).collect();
    Event::Host(TestEvent::DefaultLibraryPaths(paths))
}

/// The fix text the test host's environment diagnostics end with.
fn workspace_fixes() -> String {
    workspace_environment_fixes(TestHandlers::HOST_PROFILE.diagnostics.restart)
}
