//! Tests that drive the source request pipeline through the real [`GlobalState`]
//! event loop.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use oak_db::BindingKind;
use oak_db::DbInputs;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::RBuild;
use oak_r_versions::Installation;
use oak_r_versions::Installations;
use oak_scan::DbScan;
use serde_json::json;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tower_lsp_server::ls_types::FileChangeType;

use super::environment_resolver::TestBehavior as EnvironmentBehavior;
use super::environment_resolver::TestEnvironmentResolver;
use super::source_handler::gate;
use super::source_handler::wait_for_entries;
use super::source_handler::TestBehavior;
use super::source_handler::TestSourceHandler;
use super::utils::did_change_configuration;
use super::utils::did_change_watched_file;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::find_r;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialize_with_options;
use super::utils::initialize_without_configuration;
use super::utils::initialized;
use super::utils::pinned_environments;
use super::utils::source_scheduler_for_test;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_renv_lock;
use super::utils::write_sources;
use super::utils::DescriptionWriter;
use super::utils::QueryExecutions;
use super::utils::TestClient;
use super::utils::R_4_3;
use super::utils::R_4_5;
use crate::backend::RequestResponse;
use crate::config::env_settings;
use crate::config::initialization_options;
use crate::config::LspSettings;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_ENV_VAR;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_SETTING;
use crate::environments::EnvironmentRequest;
use crate::environments::EnvironmentResolver;
use crate::environments::EnvironmentScheduler;
use crate::environments::FixedEnvironmentResolver;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::CoreEvent;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::main_loop::SOURCE_POOL_THREADS;
use crate::sources::source_fetching_disabled_by_ci;
use crate::sources::OakSourceHandler;
use crate::sources::SourceCompleted;
use crate::sources::SourceHandler;
use crate::sources::SourceRequest;
use crate::sources::SourceResponse;
use crate::sources::SourceScheduler;
use crate::state::WorldState;
use crate::tests::utils::default_package;

/// The package names passed to the handler, in call order.
fn dispatched_names(calls: &Mutex<Vec<SourceRequest>>) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.name().to_string())
        .collect()
}

/// The happy path end to end: a workspace uses an installed library package via
/// `::`, so the revision-advance check dispatches a source request, the handler
/// returns a directory, and the main loop ingests it into the library package.
#[tokio::test]
async fn test_source_pipeline_ingests_package_sources() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    // An installed library package with no `R/` sources of its own
    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    // A workspace package that uses `donor` via `::`.
    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    // The handler was asked exactly once, with the package's name, version, and
    // library path extracted from the db on the main loop.
    {
        let recorded = handler.calls().lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].name(), "donor");
        assert_eq!(recorded[0].version(), "0.0.0");
        assert_eq!(recorded[0].built(), "dummy");
        assert_eq!(recorded[0].library_path(), lib.path());
    }

    // `donor` now carries the ingested source file, readable from disk.
    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    let files = donor.files(db);
    assert_eq!(files.len(), 1);
    assert!(files[0].source_text(db).contains("foo <- function()"));
}

/// Ingested sources invalidate the names of the package they belong to.
/// Completion lists them on the main loop, so the refresh after the ingestion
/// must recompute them on the analysis pool for packages an open file
/// attaches: once the loop settles, reading them executes no query.
#[tokio::test]
async fn test_ingested_sources_warm_attached_package_names() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    fs::write(lib.path().join("donor").join("NAMESPACE"), "export(foo)\n").unwrap();
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    // Uses no name, so diagnostics never read `donor`'s bindings.
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(did_open(&scratch.path().join("use.R"), "library(donor)\n"))
        .await;
    settle(&mut state).await;
    assert_eq!(dispatched_names(handler.calls()), vec!["donor"]);

    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert_eq!(donor.files(db).len(), 1);

    let executions = QueryExecutions::default();
    let _subscriber = executions.set_default();

    let names = donor.names(db, NamespaceVisibility::Exported);
    // The kind comes from the ingested source.
    assert_eq!(names.bindings.get("foo"), Some(BindingKind::Function));
    assert_eq!(executions.take(), Vec::<String>::new());

    // Nothing has requested an outline, so this query is cold. Seeing it
    // execute shows the subscriber records queries on this thread, which the
    // empty list above depends on. It runs after the measured read because
    // it can warm queries that read shares, such as the semantic index.
    donor.files(db)[0].outline(db);
    let outline_runs = executions
        .take()
        .iter()
        .filter(|query| query.starts_with("File::outline"))
        .count();
    assert_eq!(outline_runs, 1);
}

/// Handle events until no scheduler, analysis task or queued event remains.
/// The pool can go idle without sending an event, so poll between events.
async fn settle(state: &mut GlobalState<TestHandlers>) {
    while !state.is_settled() {
        let event = tokio::select! {
            event = state.next_event() => Some(event),
            _ = tokio::time::sleep(Duration::from_millis(1)) => None,
        };
        if let Some(event) = event {
            state.handle_event_once(event).await;
        }
    }
}

/// A `false` startup `workspace/configuration` response leaves dependency
/// discovery intact but dispatches no source request.
#[tokio::test]
async fn test_disabled_source_fetching_dispatches_nothing() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false))]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    assert_eq!(client.answered_requests(), vec![
        Ok::<_, String>(String::from("client/registerCapability")),
        Ok::<_, String>(String::from("workspace/configuration"))
    ]);
    assert!(handler.calls().lock().unwrap().is_empty());

    // The dependency is indexed even though its sources were not fetched.
    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert!(donor.files(db).is_empty());
}

/// Without `workspace/configuration` support, source fetching uses its default
/// because the client is never queried.
#[tokio::test]
async fn test_configuration_not_pulled_without_capability() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    // Configuring `false` proves that the client is never queried.
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false))]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize_without_configuration(workspace.path(), None);
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    assert_eq!(client.answered_requests(), vec![Ok::<_, String>(
        String::from("client/registerCapability")
    )]);
    assert!(state.world().config.oak.source_fetching_enabled);
    assert_eq!(dispatched_names(handler.calls()), vec!["donor"]);
}

/// Without `workspace/configuration`, `initializationOptions = false` disables
/// source fetching before the startup gate opens.
#[tokio::test]
async fn test_initialization_options_disable_startup_fetching() {
    let options = json!({ "oak": { "sourceFetching": { "enabled": false } } });
    let handler = check_initialization_options(Some(options)).await;

    assert!(handler.calls().lock().unwrap().is_empty());
}

/// Without `initializationOptions`, the default keeps source fetching enabled.
#[tokio::test]
async fn test_initialize_without_options_fetches() {
    let handler = check_initialization_options(None).await;

    assert_eq!(dispatched_names(handler.calls()), vec!["donor"]);
}

async fn check_initialization_options(options: Option<Value>) -> Arc<TestSourceHandler> {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize_without_configuration(workspace.path(), options);
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    handler
}

/// An absent pulled value does not override `initializationOptions`.
#[tokio::test]
async fn test_initialization_options_survive_a_silent_pull() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let options = json!({ "oak": { "sourceFetching": { "enabled": false } } });
    let (event, _response_rx) = initialize_with_options(workspace.path(), options);
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    assert_eq!(client.answered_requests(), vec![
        Ok::<_, String>(String::from("client/registerCapability")),
        Ok::<_, String>(String::from("workspace/configuration"))
    ]);
    assert!(!state.world().config.oak.source_fetching_enabled);
    assert!(handler.calls().lock().unwrap().is_empty());
}

/// The environment layer overrides `initializationOptions`.
#[test]
fn test_env_var_beats_initialization_options() {
    let options =
        initialization_options(&json!({ "oak": { "sourceFetching": { "enabled": false } } }));
    let env = LspSettings {
        source_fetching_enabled: Some(true),
        ..Default::default()
    };

    assert!(!resolved_source_fetching(
        LspSettings::default(),
        options.clone(),
        LspSettings::default()
    ));
    assert!(resolved_source_fetching(
        env,
        options,
        LspSettings::default()
    ));
}

/// A pulled value overrides `initializationOptions` for the same setting.
#[test]
fn test_pulled_setting_beats_initialization_options() {
    let options = initialization_options(&json!({
        "oak": { "sourceFetching": { "enabled": false } }
    }));

    let pulled = LspSettings {
        source_fetching_enabled: Some(true),
        ..Default::default()
    };
    assert!(resolved_source_fetching(
        LspSettings::default(),
        options.clone(),
        pulled
    ));

    // An absent pulled value preserves the initialization option.
    assert!(!resolved_source_fetching(
        LspSettings::default(),
        options,
        LspSettings::default()
    ));
}

fn resolved_source_fetching(
    env: LspSettings,
    options: LspSettings,
    client_settings: LspSettings,
) -> bool {
    let mut state = WorldState::default();
    state.env_settings = env;
    state.initialization_options = options;
    state.resolve_config(client_settings);
    state.config.oak.source_fetching_enabled
}

/// Dotted setting names must be nested objects, not flat `initializationOptions` keys.
#[test]
fn test_initialization_options_read_nested_objects_only() {
    for options in [
        json!({}),
        json!({ "oak": {} }),
        json!({ "oak": { "sourceFetching": {} } }),
        json!({ "oak.sourceFetching.enabled": true }),
        json!({ "oak": { "sourceFetching": "not-an-object" } }),
    ] {
        assert_eq!(
            initialization_options(&options).source_fetching_enabled,
            None
        );
    }
}

/// Turning the setting back on fetches the packages Oak saw while it was off,
/// which is what `doc/oak/configuration.md` promises. This works because both
/// early returns in `schedule()` come before the loop that records a package,
/// so a declined package stays unseen rather than being marked `Finished`.
///
/// The client returns `false` at startup and `true` after
/// `didChangeConfiguration`. The configuration update advances the revision,
/// so re-enabling starts the fetch without another workspace event.
#[tokio::test]
async fn test_reenabling_fetches_packages_seen_while_off() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false))]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    // The startup response overrides `WorldState`'s default before source requests are released.
    assert!(!state.world().config.oak.source_fetching_enabled);
    assert!(handler.calls().lock().unwrap().is_empty());

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true));
    state
        .handle_event_to_quiescence(did_change_configuration())
        .await;

    // `donor` was declined while off, so it is still on offer and gets fetched
    // now, sources and all.
    assert_eq!(dispatched_names(handler.calls()), vec!["donor"]);
    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    let files = donor.files(db);
    assert_eq!(files.len(), 1);
    assert!(files[0].source_text(db).contains("foo <- function()"));

    // Each configuration pull consumes one client response.
    assert_eq!(client.answered_requests(), vec![
        Ok::<_, String>(String::from("client/registerCapability")),
        Ok::<_, String>(String::from("workspace/configuration")),
        Ok::<_, String>(String::from("workspace/configuration"))
    ]);
}

/// Turning the setting off mid-session stops fetching for a dependency that
/// turns up afterwards, without disturbing the one already fetched.
#[tokio::test]
async fn test_disabling_stops_fetching_new_packages() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([
        (
            String::from("donor1"),
            TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
        ),
        (
            String::from("donor2"),
            TestBehavior::Success(vec![("bar.R", "bar <- function() 2\n")]),
        ),
    ])));

    let lib = tempfile::tempdir().unwrap();
    for name in ["donor1", "donor2"] {
        DescriptionWriter::new()
            .package(name)
            .version("0.0.0")
            .built("dummy")
            .write_installed(&lib.path().join(name));
    }
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    // Two workspace folders, each depending on a different library package, so
    // the second dependency only appears once the second folder is added.
    let first = tempfile::tempdir().unwrap();
    let proj1 = first.path().join("proj1");
    DescriptionWriter::new()
        .package("proj1")
        .version("0.0.0")
        .write(&proj1);
    write_sources(&proj1.join("R"), &[("use.R", "donor1::foo()\n")]);

    let second = tempfile::tempdir().unwrap();
    let proj2 = second.path().join("proj2");
    DescriptionWriter::new()
        .package("proj2")
        .version("0.0.0")
        .write(&proj2);
    write_sources(&proj2.join("R"), &[("use.R", "donor2::bar()\n")]);

    let (event, _response_rx) = initialize(first.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;
    assert_eq!(dispatched_names(handler.calls()), vec!["donor1"]);

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state
        .handle_event_to_quiescence(did_change_configuration())
        .await;
    state
        .handle_event_to_quiescence(did_change_workspace_folders(second.path()))
        .await;

    // `donor2` was discovered by the second scan but never dispatched, and
    // `donor1` keeps the sources it already has.
    assert_eq!(dispatched_names(handler.calls()), vec!["donor1"]);
    let db = state.world().db();
    assert!(default_package(db, "donor2").unwrap().files(db).is_empty());
    assert_eq!(default_package(db, "donor1").unwrap().files(db).len(), 1);
}

/// Turning the setting off also stops the fetches still sitting in the pool's
/// queue. A fetch already inside the handler can't be interrupted, so what we
/// assert is that the queued one never reaches it, and that it stays on offer
/// for when fetching comes back on.
#[tokio::test]
async fn test_disabling_skips_queued_fetches() {
    let _aux = init_aux_for_test();
    let mut session = queued_fetch_session().await;

    // Let the parked fetches through and collect every response.
    drop(session.releases);
    session.state.pump_sources_to_quiescence().await;
    assert_eq!(
        session.handler.calls().lock().unwrap().len(),
        SOURCE_POOL_THREADS
    );

    session
        .client
        .set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true));
    session
        .state
        .handle_event_to_quiescence(did_change_configuration())
        .await;

    // The skipped package remains unrecorded and is queued after re-enabling. Completed jobs stay `Finished`.
    let mut names = dispatched_names(session.handler.calls());
    names.sort();
    assert_eq!(names, session.donors);
}

/// Re-enabling while a `Skipped` response is still in flight must not strand the
/// package. The scheduling pass on the re-enable can't pick it up, since the
/// package still looks `Pending` until its response lands, so handling the
/// response has to be what starts the fetch.
#[tokio::test]
async fn test_reenabling_before_a_skip_lands_still_fetches() {
    let _aux = init_aux_for_test();
    let mut session = queued_fetch_session().await;

    // The queued job now starts, reads the `false`, and answers `Skipped`. Hold
    // that response back so the re-enable lands in front of it.
    drop(session.releases);
    let skipped = session
        .state
        .take_event(|event| {
            matches!(
                event,
                Event::Core(CoreEvent::SourceCompleted(SourceCompleted {
                    response: SourceResponse::Skipped,
                    ..
                }))
            )
        })
        .await;

    session
        .client
        .set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true));
    session
        .state
        .handle_event_once(did_change_configuration())
        .await;

    session.state.handle_event_to_quiescence(skipped).await;

    let mut names = dispatched_names(session.handler.calls());
    names.sort();
    assert_eq!(names, session.donors);
}

/// A session with every source worker parked in a gated fetch, one more fetch
/// queued behind them, and fetching turned off through the client while that
/// last one waits. Dropping [`Self::releases`] lets the parked fetches return,
/// which is when the queued job starts and reads the setting.
struct QueuedFetchSession {
    state: GlobalState<TestHandlers>,
    client: TestClient,
    handler: Arc<TestSourceHandler>,
    donors: Vec<String>,
    releases: Vec<Sender<()>>,

    /// Held for the duration of the test. The sources live under the temporary
    /// directories, and dropping the response receiver early makes `respond()`
    /// fail.
    _lib: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    _response_rx: UnboundedReceiver<RequestResponse<TestHandlers>>,
    _entered_rx: Receiver<()>,
}

async fn queued_fetch_session() -> QueuedFetchSession {
    // One gated package per source worker, plus the one that has to wait in the
    // queue. They share an "entered" sender because which of them a worker picks
    // up is unpredictable.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let donors: Vec<String> = (0..SOURCE_POOL_THREADS + 1)
        .map(|i| format!("donor{i}"))
        .collect();

    let mut behavior = HashMap::new();
    let mut releases = Vec::new();
    for name in &donors {
        let (gate, release) = gate(entered_tx.clone());
        behavior.insert(name.clone(), TestBehavior::Gated(gate));
        releases.push(release);
    }
    let handler = Arc::new(TestSourceHandler::new(behavior));

    let lib = tempfile::tempdir().unwrap();
    for name in &donors {
        DescriptionWriter::new()
            .package(name)
            .version("0.0.0")
            .built("dummy")
            .write_installed(&lib.path().join(name));
    }
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;

    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    let uses: String = donors
        .iter()
        .map(|name| format!("{name}::foo()\n"))
        .collect();
    write_sources(&myproj.join("R"), &[("use.R", &uses)]);

    // Gated fetches never finish until `releases` drops, so waiting for quiescence would hang.
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.pump_scans_to_quiescence().await;
    state.handle_event_once(initialized()).await;
    state.pump_scans_to_quiescence().await;

    // Every worker is blocked in `handle()`, leaving the final fetch queued until `releases` drops.
    wait_for_entries(&entered_rx, SOURCE_POOL_THREADS);

    // The configuration pull publishes `false` before the queued job starts.
    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state.handle_event_once(did_change_configuration()).await;

    QueuedFetchSession {
        state,
        client,
        handler,
        donors,
        releases,
        _lib: lib,
        _workspace: workspace,
        _response_rx,
        _entered_rx: entered_rx,
    }
}

/// Source fetching waits for configuration resolution, but a failed request
/// releases the startup gate. `test_client()` simulates the failed request.
#[tokio::test]
async fn test_fetching_waits_for_initialized() {
    check_fetching_waits_for_initialized(initialize).await;
}

/// A client that doesn't support `workspace/configuration` is never asked for
/// settings, so the gate releases on the defaults instead of waiting forever.
#[tokio::test]
async fn test_fetching_waits_for_initialized_without_configuration() {
    check_fetching_waits_for_initialized(|path| initialize_without_configuration(path, None)).await;
}

/// Builds an `initialize` request event and the receiver for its answer.
type InitializeRequest = fn(
    &Path,
) -> (
    Event<TestHandlers>,
    UnboundedReceiver<RequestResponse<TestHandlers>>,
);

async fn check_fetching_waits_for_initialized(initialize: InitializeRequest) {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;

    // The initial scan discovered the dependency without fetching its sources.
    assert!(handler.calls().lock().unwrap().is_empty());
    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert!(donor.files(db).is_empty());

    state.handle_event_to_quiescence(initialized()).await;
    assert_eq!(dispatched_names(handler.calls()), vec!["donor"]);
}

/// CI holds fetching back unless the env var opts a job back in. Both
/// `source_handler()` and the output-channel report in `handle_initialized()`
/// read this, so they always agree on whether CI is the reason.
#[test]
fn test_ci_holds_source_fetching_back_unless_opted_in() {
    let name = OAK_SOURCE_FETCHING_ENABLED_ENV_VAR;

    unsafe { std::env::set_var("CI", "true") };

    unsafe { std::env::remove_var(name) };
    assert!(source_fetching_disabled_by_ci());

    unsafe { std::env::set_var(name, "1") };
    assert!(!source_fetching_disabled_by_ci());

    // An explicit `0` leaves CI's own suppression in place rather than fighting
    // it, since both point the same way.
    unsafe { std::env::set_var(name, "0") };
    assert!(source_fetching_disabled_by_ci());

    // Off CI the gate never applies, whatever the variable says.
    unsafe { std::env::remove_var("CI") };
    assert!(!source_fetching_disabled_by_ci());
    unsafe { std::env::remove_var(name) };
    assert!(!source_fetching_disabled_by_ci());
}

/// A recognized `OAK_SOURCE_FETCHING_ENABLED` value overrides `oak.sourceFetching.enabled`.
/// Unset or unrecognized values preserve the LSP setting.
#[test]
fn test_env_var_overrides_the_setting() {
    let name = OAK_SOURCE_FETCHING_ENABLED_ENV_VAR;

    let resolve = |client_says: bool| {
        let client_settings = LspSettings {
            source_fetching_enabled: Some(client_says),
            ..Default::default()
        };
        resolved_source_fetching(env_settings(), LspSettings::default(), client_settings)
    };

    unsafe { std::env::remove_var(name) };
    assert!(resolve(true));
    assert!(!resolve(false));

    unsafe { std::env::set_var(name, "1") };
    assert!(resolve(true));
    assert!(resolve(false));

    unsafe { std::env::set_var(name, "0") };
    assert!(!resolve(true));
    assert!(!resolve(false));

    unsafe { std::env::set_var(name, "yes") };
    assert!(resolve(true));
    assert!(!resolve(false));

    unsafe { std::env::remove_var(name) };
}

/// A `Failure` fetch is terminal! Here, a later edit advances the revision, but the
/// package is not dispatched again.
#[tokio::test]
async fn test_failed_source_is_not_retried() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Failure,
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    // Ensure that we got the request once
    assert_eq!(dispatched_names(handler.calls()), vec![String::from(
        "donor"
    )]);

    // A later edit advances the revision, but the package is not retried.
    state
        .handle_event_to_quiescence(did_open(&workspace.path().join("other.R"), "1 + 1\n"))
        .await;

    // Ensure that we haven't gotten a second request
    assert_eq!(dispatched_names(handler.calls()), vec![String::from(
        "donor"
    )]);
}

/// A fetch that panics settles as a failure instead of leaving its package
/// pending, so answers that depend on its sources can complete.
#[tokio::test]
async fn test_panicking_fetch_settles_as_failed() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Panic,
    )])));

    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    assert_eq!(dispatched_names(handler.calls()), vec![String::from(
        "donor"
    )]);
    assert!(!state.lsp_state().source_scheduler.has_pending());

    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert!(oak_db::package_fetch_demand(db).contains(&donor));
    assert_eq!(
        donor.sources_failed_revision(db),
        Some(donor.description_revision(db))
    );
    assert!(!donor.is_pending(db));
}

/// A late source result for a removed package must not replace the sources a
/// reinstall has already ingested at the same paths. The reinstall reuses the
/// `Package` by `DESCRIPTION` path, so the late result is told apart by its
/// older `DESCRIPTION` revision.
#[tokio::test]
async fn test_late_sources_for_removed_package_are_not_ingested() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    let donor_dir = lib.path().join("donor");
    write_donor(&donor_dir, "0.0.0", 1_000);
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let is_source_completed =
        |event: &Event<TestHandlers>| matches!(event, Event::Core(CoreEvent::SourceCompleted(_)));

    state
        .handle_event_once(did_change_workspace_folders(workspace.path()))
        .await;
    let late_completion = state.take_event(is_source_completed).await;
    let removed = default_package(state.world().db(), "donor").unwrap();

    fs::remove_dir_all(&donor_dir).unwrap();
    state
        .handle_event_once(did_change_watched_file(&donor_dir, FileChangeType::DELETED))
        .await;
    state.pump_scans_to_quiescence().await;
    assert!(default_package(state.world().db(), "donor").is_none());

    write_donor(&donor_dir, "0.0.0", 2_000);
    state
        .handle_event_once(did_change_watched_file(&donor_dir, FileChangeType::CREATED))
        .await;
    let completion = state.take_event(is_source_completed).await;
    state.handle_event_once(completion).await;

    let db = state.world().db();
    let reinstalled = default_package(db, "donor").unwrap();
    assert_eq!(reinstalled, removed);
    let files = reinstalled.files(db).to_vec();
    assert_eq!(files.len(), 1);

    state.handle_event_to_quiescence(late_completion).await;

    let db = state.world().db();
    assert_eq!(reinstalled.files(db), files.as_slice());
    assert_eq!(files[0].package(db), Some(reinstalled));
    assert_eq!(dispatched_names(handler.calls()), vec!["donor", "donor"]);
}

/// A reinstall with an unchanged `DESCRIPTION` revision revives the removed
/// `Package` through `IdentityMap`. Its sources were cleared on removal, so
/// they're fetched again even though a fetch for that revision succeeded.
#[tokio::test]
async fn test_reinstall_with_same_revision_refetches_sources() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    session
        .state
        .handle_event_to_quiescence(did_change_workspace_folders(session.workspace.path()))
        .await;
    let donor = default_package(session.state.world().db(), "donor").unwrap();
    let files = donor.files(session.state.world().db()).to_vec();
    assert_eq!(files.len(), 1);

    fs::remove_dir_all(session.donor_dir()).unwrap();
    session
        .state
        .handle_event_to_quiescence(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::DELETED,
        ))
        .await;
    assert!(default_package(session.state.world().db(), "donor").is_none());

    write_donor(&session.donor_dir(), "0.0.0", 1_000);
    session
        .state
        .handle_event_to_quiescence(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::CREATED,
        ))
        .await;

    let db = session.state.world().db();
    assert_eq!(default_package(db, "donor"), Some(donor));
    assert_eq!(donor.files(db), files.as_slice());
    assert_eq!(files[0].package(db), Some(donor));
    assert_eq!(dispatched_names(session.handler.calls()), vec![
        "donor", "donor"
    ]);
    assert!(!session.state.lsp_state().source_scheduler.has_pending());
}

/// An in-place upgrade refetches sources without replacing the `Package`
/// or the `File` entities at the same source paths.
#[tokio::test]
async fn test_in_place_upgrade_refetches_sources() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    session
        .state
        .handle_event_to_quiescence(did_change_workspace_folders(session.workspace.path()))
        .await;
    let donor = default_package(session.state.world().db(), "donor").unwrap();
    let files = donor.files(session.state.world().db()).to_vec();
    assert_eq!(files.len(), 1);

    session.upgrade_donor();
    session
        .state
        .handle_event_once(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::CREATED,
        ))
        .await;
    let new_completion = session
        .state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;

    let db = session.state.world().db();
    assert!(donor.files(db).is_empty());
    assert_eq!(files[0].package(db), None);

    session.state.handle_event_once(new_completion).await;

    let versions: Vec<String> = session
        .handler
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.version().to_string())
        .collect();
    assert_eq!(versions, vec!["0.0.0", "1.0.0"]);

    let db = session.state.world().db();
    assert_eq!(default_package(db, "donor"), Some(donor));
    assert_eq!(donor.version(db), &Some(String::from("1.0.0")));
    assert_eq!(donor.files(db), files.as_slice());
    assert_eq!(files[0].package(db), Some(donor));
    assert!(!session.state.lsp_state().source_scheduler.has_pending());
}

/// An older completion must neither ingest sources nor finish the pending
/// request for the upgraded package's `DESCRIPTION` revision.
#[tokio::test]
async fn test_completion_for_replaced_version_is_ignored() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    let is_source_completed =
        |event: &Event<TestHandlers>| matches!(event, Event::Core(CoreEvent::SourceCompleted(_)));

    session
        .state
        .handle_event_once(did_change_workspace_folders(session.workspace.path()))
        .await;
    let old_completion = session.state.take_event(is_source_completed).await;
    let donor = default_package(session.state.world().db(), "donor").unwrap();

    session.upgrade_donor();
    session
        .state
        .handle_event_once(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::CREATED,
        ))
        .await;
    session.state.pump_scans_to_quiescence().await;

    session.state.handle_event_once(old_completion).await;

    let db = session.state.world().db();
    assert!(donor.files(db).is_empty());
    assert!(session.state.lsp_state().source_scheduler.has_pending());

    session.state.pump_sources_to_quiescence().await;

    let db = session.state.world().db();
    assert_eq!(default_package(db, "donor"), Some(donor));
    assert_eq!(donor.files(db).len(), 1);
    assert!(!session.state.lsp_state().source_scheduler.has_pending());
    assert_eq!(dispatched_names(session.handler.calls()), vec![
        "donor", "donor"
    ]);
}

/// An older completion can be queued behind the scan that applies the upgrade.
/// `refresh_if_due()` then defers scheduling, so the completion arrives while
/// the scheduler still records the old revision. It must still be dropped.
#[tokio::test]
async fn test_completion_queued_behind_upgrade_is_ignored() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    session
        .state
        .handle_event_once(did_change_workspace_folders(session.workspace.path()))
        .await;
    let old_completion = session
        .state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;
    let donor = default_package(session.state.world().db(), "donor").unwrap();

    session.upgrade_donor();
    session
        .state
        .handle_event_once(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::CREATED,
        ))
        .await;
    let scan_completed = session
        .state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::OakScanCompleted(_))))
        .await;

    session.state.events_tx().send(old_completion).unwrap();
    session.state.handle_event_once(scan_completed).await;
    let old_completion = session
        .state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;
    session.state.handle_event_once(old_completion).await;

    assert!(donor.files(session.state.world().db()).is_empty());

    session.state.pump_sources_to_quiescence().await;

    let db = session.state.world().db();
    assert_eq!(donor.version(db), &Some(String::from("1.0.0")));
    assert_eq!(donor.files(db).len(), 1);
    assert!(!session.state.lsp_state().source_scheduler.has_pending());
    assert_eq!(dispatched_names(session.handler.calls()), vec![
        "donor", "donor"
    ]);
}

/// The workspace uses `donor` via `::` but is not registered until the test
/// adds it, allowing the test to control when the first fetch starts.
fn is_fetch_demand_ready(event: &Event<TestHandlers>) -> bool {
    matches!(event, Event::Core(CoreEvent::FetchDemandReady(_)))
}

/// The refresh doesn't evaluate fetch demand on the main loop. It queues the
/// evaluation on the analysis pool, and fetches are scheduled only once its
/// `FetchDemandReady` is handled.
#[tokio::test]
async fn test_refresh_schedules_fetches_after_demand_is_evaluated() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    let scratch = tempfile::tempdir().unwrap();
    session
        .state
        .handle_event_once(did_open(&scratch.path().join("use.R"), "donor::foo()\n"))
        .await;
    let scheduler = &session.state.lsp_state().source_scheduler;
    assert!(scheduler.awaits_demand());
    assert!(!scheduler.has_pending());

    let ready = session.state.take_event(is_fetch_demand_ready).await;
    session.state.handle_event_once(ready).await;
    assert!(session.state.lsp_state().source_scheduler.has_pending());

    session.state.pump_to_quiescence().await;
    assert_eq!(dispatched_names(session.handler.calls()), vec!["donor"]);
}

/// Fetching turned off between the demand evaluation and its handling: the
/// held `FetchDemandReady` must queue nothing.
#[tokio::test]
async fn test_demand_ready_after_disabling_fetches_nothing() {
    let _aux = init_aux_for_test();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    write_donor(&lib.path().join("donor"), "0.0.0", 1_000);
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.pump_scans_to_quiescence().await;
    state.handle_event_once(initialized()).await;
    let ready = state.take_event(is_fetch_demand_ready).await;

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state.handle_event_once(did_change_configuration()).await;
    state.handle_event_once(ready).await;
    assert!(!state.lsp_state().source_scheduler.has_pending());

    state.pump_to_quiescence().await;

    assert!(handler.calls().lock().unwrap().is_empty());
}

/// A `FetchDemandReady` held across a library upgrade is superseded by the one
/// the upgrade's refresh requests, so only the upgraded version is fetched.
/// Demand comes from an open file rather than a workspace scan, so the
/// upgrade's rescan is the only write between the two evaluations.
#[tokio::test]
async fn test_demand_ready_before_upgrade_is_ignored() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    let scratch = tempfile::tempdir().unwrap();
    session
        .state
        .handle_event_once(did_open(&scratch.path().join("use.R"), "donor::foo()\n"))
        .await;
    let stale = session.state.take_event(is_fetch_demand_ready).await;

    session.upgrade_donor();
    session
        .state
        .handle_event_once(did_change_watched_file(
            &session.donor_dir(),
            FileChangeType::CREATED,
        ))
        .await;
    let current = session.state.take_event(is_fetch_demand_ready).await;

    let db = session.state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert_eq!(donor.version(db), &Some(String::from("1.0.0")));

    session.state.handle_event_once(stale).await;
    assert!(!session.state.lsp_state().source_scheduler.has_pending());

    session.state.handle_event_once(current).await;
    session.state.pump_to_quiescence().await;

    let versions: Vec<String> = session
        .handler
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.version().to_string())
        .collect();
    assert_eq!(versions, vec!["1.0.0"]);
}

/// A write lands after the awaited evaluation but its refresh is deferred, so
/// the scheduler still awaits the held event's revision. That event is no
/// longer current and must not schedule: the demand read would not be a memo
/// hit. The deferred refresh requests a new evaluation, which schedules.
#[tokio::test]
async fn test_awaited_demand_ready_for_an_older_revision_is_ignored() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    let scratch = tempfile::tempdir().unwrap();
    session
        .state
        .handle_event_once(did_open(&scratch.path().join("use.R"), "donor::foo()\n"))
        .await;
    let ready = session.state.take_event(is_fetch_demand_ready).await;

    session
        .state
        .queue_event(did_open(&scratch.path().join("other.R"), "\n"));
    session
        .state
        .handle_event_once(did_open(&scratch.path().join("more.R"), "\n"))
        .await;
    assert!(session.state.refresh_owed());

    session.state.handle_event_once(ready).await;
    assert!(!session.state.lsp_state().source_scheduler.has_pending());

    session.state.pump_to_quiescence().await;
    assert_eq!(dispatched_names(session.handler.calls()), vec!["donor"]);
}

/// An evaluation that ends without a result stops the scheduler awaiting it
/// and schedules nothing, without needing a write to replace the request. A
/// later request evaluates demand again.
#[tokio::test]
async fn test_failed_demand_evaluation_releases_the_request() {
    let _aux = init_aux_for_test();
    let mut session = upgrade_session();

    let scratch = tempfile::tempdir().unwrap();
    session
        .state
        .handle_event_once(did_open(&scratch.path().join("use.R"), "donor::foo()\n"))
        .await;
    let Event::Core(CoreEvent::FetchDemandReady(revision)) =
        session.state.take_event(is_fetch_demand_ready).await
    else {
        unreachable!()
    };

    session
        .state
        .handle_event_once(Event::Core(CoreEvent::FetchDemandFailed(revision)))
        .await;
    let scheduler = &session.state.lsp_state().source_scheduler;
    assert!(!scheduler.awaits_demand());
    assert!(!scheduler.has_pending());
    assert_eq!(session.state.world().revision(), revision);

    session
        .state
        .handle_event_once(did_open(&scratch.path().join("other.R"), "\n"))
        .await;
    session.state.pump_to_quiescence().await;
    assert_eq!(dispatched_names(session.handler.calls()), vec!["donor"]);
}

struct UpgradeSession {
    state: GlobalState<TestHandlers>,
    handler: Arc<TestSourceHandler>,
    lib: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

fn upgrade_session() -> UpgradeSession {
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    let lib = tempfile::tempdir().unwrap();
    write_donor(&lib.path().join("donor"), "0.0.0", 1_000);
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);

    UpgradeSession {
        state,
        handler,
        lib,
        workspace,
    }
}

impl UpgradeSession {
    fn donor_dir(&self) -> PathBuf {
        self.lib.path().join("donor")
    }

    /// No rescan observes `donor`'s absence, so the upgrade reuses its entity.
    fn upgrade_donor(&self) {
        write_donor(&self.donor_dir(), "1.0.0", 2_000);
    }
}

/// Explicit mtimes ensure distinct `DESCRIPTION` revisions even when writes
/// occur within the filesystem's timestamp resolution.
fn write_donor(dir: &Path, version: &str, mtime_seconds: u64) {
    DescriptionWriter::new()
        .package("donor")
        .version(version)
        .built("dummy")
        .write_installed(dir);
    fs::File::options()
        .write(true)
        .open(dir.join("DESCRIPTION"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime_seconds))
        .unwrap();
}

/// End to end against real `srcref` recovery: install {generics} from source into a
/// temporary library, point a workspace at it via `::`, inject the real
/// [`OakSourceHandler`], and assert the recovered sources are ingested.
///
/// Requires R on the `PATH` and internet access. We use {generics} because it is small and
/// easy to install from source, the same package `oak_srcref`'s own extraction test uses.
///
/// Regardless of our efforts, this test has proved flaky in CI, so we ignore it.
/// Devs can run it locally as needed.
#[tokio::test]
#[ignore]
async fn test_source_pipeline_ingests_real_srcref_sources() {
    let _aux = init_aux_for_test();

    let r = find_r();

    // Temporary library, with {generics} installed from source so srcrefs are preserved
    let library = tempfile::tempdir().unwrap();

    // Use forward slashes so the path is safe inside R string literals on Windows
    let library_literal = library.path().display().to_string().replace('\\', "/");

    let output = aether_r_process::run_text(
        &r,
        &format!(
            r#"install.packages("generics", lib = "{library_literal}", repos = "https://cran.r-project.org", type = "source", INSTALL_opts = "--with-keep.source")"#,
        ),
        &aether_r_process::RunOptions::default(),
    )
    .expect("Failed to run install.packages()");
    assert!(output.status.success());

    // The real handler, with both caches rooted in a temp dir so the test doesn't touch
    // the shared on disk cache
    let cache = tempfile::tempdir().unwrap();
    let handler: Arc<dyn SourceHandler> = Arc::new(OakSourceHandler::new_in(cache.path()).unwrap());

    // The workspace environment lists the library and records `r` as its
    // build, which the srcref recovery runs.
    let installations =
        Installations::from_parts(Installation::fake(r.to_str().unwrap(), None, true), vec![]);
    let resolver: Arc<dyn EnvironmentResolver> =
        Arc::new(FixedEnvironmentResolver::new(vec![library
            .path()
            .to_path_buf()]));
    let environments = EnvironmentScheduler::with_installations(installations, resolver);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler))
            .with_environment_scheduler(environments),
    );

    // A workspace package that uses {generics} via `::`
    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "generics::as.factor()\n")]);

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    // {generics} now carries its recovered sources, readable from disk. {generics} is a
    // package of S3 generics, so every recovered file is full of `UseMethod()` calls.
    let db = state.world().db();
    let environment = db.workspace_environments().environments(db)[0];
    let generics = environment.package_by_name(db, "generics").unwrap();
    let files = generics.files(db);
    assert!(!files.is_empty());
    assert!(files
        .iter()
        .any(|file| file.source_text(db).contains("UseMethod")));
}

/// The root and nested environments resolve `donor` to different libraries.
/// Verify that both copies are fetched and each keeps its own sources.
#[tokio::test]
async fn test_each_environment_copy_of_a_package_is_fetched() {
    let _aux = init_aux_for_test();

    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));

    // Sibling libraries, so `libs/a`'s copy sorts first in demand.
    let libs = tempfile::tempdir().unwrap();
    let (lib_a, lib_b) = (libs.path().join("a"), libs.path().join("b"));
    for lib in [&lib_a, &lib_b] {
        DescriptionWriter::new()
            .package("donor")
            .version("0.0.0")
            .built("dummy")
            .write_installed(&lib.join("donor"));
    }

    let workspace = tempfile::tempdir().unwrap();
    let sub = workspace.path().join("sub");
    write_sources(workspace.path(), &[("a.R", "donor::foo()\n")]);
    write_sources(&sub, &[(".Rprofile", ""), ("b.R", "donor::foo()\n")]);

    let resolver = Arc::new(TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            EnvironmentBehavior::Success(Vec::new()),
        ),
        (
            EnvironmentRequest::Directory(workspace.path().to_path_buf()),
            EnvironmentBehavior::Success(vec![lib_a.clone()]),
        ),
        (
            EnvironmentRequest::Directory(sub.clone()),
            EnvironmentBehavior::Success(vec![lib_b.clone()]),
        ),
    ]));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(EnvironmentScheduler::with_resolver(resolver)),
    );

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    let db = state.world().db();
    let environments = db.workspace_environments().environments(db).clone();
    let [root_environment, sub_environment] = environments[..] else {
        panic!("Expected two workspace environments, got {environments:?}");
    };
    let copy_a = root_environment.package_by_name(db, "donor").unwrap();
    let copy_b = sub_environment.package_by_name(db, "donor").unwrap();
    assert_ne!(copy_a, copy_b);
    assert_eq!(oak_db::package_fetch_demand(db), &vec![copy_a, copy_b]);

    let mut fetched: Vec<PathBuf> = handler
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.library_path().to_path_buf())
        .collect();
    fetched.sort();
    assert_eq!(fetched, vec![lib_a, lib_b]);

    for copy in [copy_a, copy_b] {
        let files = copy.files(db);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].package(db), Some(copy));
        assert_eq!(files[0].source_text(db).as_str(), "foo <- function() 1\n");
        assert!(!copy.is_pending(db));
    }
    assert_ne!(copy_a.files(db), copy_b.files(db));
}

/// A pin edit that changes the home's build while a fetch runs makes the
/// fetch stale, even though the libraries are unchanged. Its sources are
/// dropped and fetched again for the new build.
#[tokio::test]
async fn test_completion_for_another_build_is_dropped_and_refetched() {
    let _aux = init_aux_for_test();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));
    let lib = tempfile::tempdir().unwrap();
    write_donor(&lib.path().join("donor"), "0.0.0", 1_000);
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    write_sources(workspace.path(), &[("a.R", "donor::foo()\n")]);

    let resolver = Arc::new(TestEnvironmentResolver::new([(
        EnvironmentRequest::Directory(workspace.path().to_path_buf()),
        EnvironmentBehavior::Success(vec![lib.path().to_path_buf()]),
    )]));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(pinned_environments(&resolver)),
    );

    state
        .handle_event_once(did_change_workspace_folders(workspace.path()))
        .await;
    let old_completion = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;
    let db = state.world().db();
    let environment = db.workspace_environments().environments(db)[0];
    let donor = environment.package_by_name(db, "donor").unwrap();
    assert_eq!(donor.r_build(db), Some(&RBuild::new(R_4_5)));

    write_renv_lock(workspace.path(), "4.3.3");
    state
        .handle_event_once(did_change_watched_file(
            &workspace.path().join("renv.lock"),
            FileChangeType::CHANGED,
        ))
        .await;
    let resolved = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::EnvironmentResolved(_))))
        .await;
    state.handle_event_once(resolved).await;
    let db = state.world().db();
    assert_eq!(environment.package_by_name(db, "donor"), Some(donor));
    assert_eq!(donor.r_build(db), Some(&RBuild::new(R_4_3)));

    state.handle_event_once(old_completion).await;
    assert!(donor.files(state.world().db()).is_empty());

    state.pump_to_quiescence().await;

    let db = state.world().db();
    assert_eq!(donor.files(db).len(), 1);
    let builds: Vec<Option<RBuild>> = handler
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.build().cloned())
        .collect();
    assert_eq!(builds, vec![
        Some(RBuild::new(R_4_5)),
        Some(RBuild::new(R_4_3))
    ]);
}

/// A failure recorded for one build doesn't stop a fetch with another. After a
/// pin edit changes the home's build at the same `DESCRIPTION` revision, the
/// package is fetched again with the new build.
#[tokio::test]
async fn test_failure_is_retried_after_the_build_changes() {
    let _aux = init_aux_for_test();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Failure,
    )])));
    let lib = tempfile::tempdir().unwrap();
    write_donor(&lib.path().join("donor"), "0.0.0", 1_000);
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    write_sources(workspace.path(), &[("a.R", "donor::foo()\n")]);

    let resolver = Arc::new(TestEnvironmentResolver::new([(
        EnvironmentRequest::Directory(workspace.path().to_path_buf()),
        EnvironmentBehavior::Success(vec![lib.path().to_path_buf()]),
    )]));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(pinned_environments(&resolver)),
    );

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;
    let db = state.world().db();
    let environment = db.workspace_environments().environments(db)[0];
    let donor = environment.package_by_name(db, "donor").unwrap();
    let revision = donor.description_revision(db);
    assert_eq!(donor.r_build(db), Some(&RBuild::new(R_4_5)));
    assert_eq!(donor.sources_failed_revision(db), Some(revision));

    write_renv_lock(workspace.path(), "4.3.3");
    state
        .handle_event_to_quiescence(did_change_watched_file(
            &workspace.path().join("renv.lock"),
            FileChangeType::CHANGED,
        ))
        .await;

    let db = state.world().db();
    assert_eq!(environment.package_by_name(db, "donor"), Some(donor));
    assert_eq!(donor.description_revision(db), revision);
    assert_eq!(donor.r_build(db), Some(&RBuild::new(R_4_3)));
    assert_eq!(donor.sources_failed_revision(db), Some(revision));
    let builds: Vec<Option<RBuild>> = handler
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.build().cloned())
        .collect();
    assert_eq!(builds, vec![
        Some(RBuild::new(R_4_5)),
        Some(RBuild::new(R_4_3))
    ]);
}

/// A pin edit at the same `DESCRIPTION` revision leaves fetches for both
/// builds outstanding, and fetching is then disabled. The completion for the
/// old build must leave the running fetch's marker in place, so `donor` stays
/// unsettled until the fetch for the new build returns.
#[tokio::test]
async fn test_completion_for_another_build_keeps_the_running_fetch_marker() {
    let _aux = init_aux_for_test();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));
    let lib = tempfile::tempdir().unwrap();
    write_donor(&lib.path().join("donor"), "0.0.0", 1_000);
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");
    write_sources(workspace.path(), &[("a.R", "donor::foo()\n")]);

    let resolver = Arc::new(TestEnvironmentResolver::new([(
        EnvironmentRequest::Directory(workspace.path().to_path_buf()),
        EnvironmentBehavior::Success(vec![lib.path().to_path_buf()]),
    )]));
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler)))
            .with_environment_scheduler(pinned_environments(&resolver)),
    );

    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.handle_event_once(initialized()).await;
    let old_completion = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;

    write_renv_lock(workspace.path(), "4.3.3");
    state
        .handle_event_once(did_change_watched_file(
            &workspace.path().join("renv.lock"),
            FileChangeType::CHANGED,
        ))
        .await;
    let new_completion = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SourceCompleted(_))))
        .await;

    let db = state.world().db();
    let environment = db.workspace_environments().environments(db)[0];
    let donor = environment.package_by_name(db, "donor").unwrap();
    let revision = donor.description_revision(db);
    assert_eq!(donor.r_build(db), Some(&RBuild::new(R_4_3)));

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state.handle_event_once(did_change_configuration()).await;
    assert_eq!(
        donor.fetch_running_after_disable(state.world().db()),
        Some(revision)
    );

    state.handle_event_once(old_completion).await;
    let db = state.world().db();
    assert_eq!(donor.fetch_running_after_disable(db), Some(revision));
    assert!(donor.is_pending(db));

    state.handle_event_once(new_completion).await;
    let db = state.world().db();
    assert_eq!(donor.fetch_running_after_disable(db), None);
    assert_eq!(donor.files(db).len(), 1);
}
