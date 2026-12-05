//! Tests that `Package::is_pending()` reflects demand, host capabilities,
//! and job outcomes at the package's current `DESCRIPTION` revision.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use aether_path::FilePath;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::SourceDb;
use oak_scan::DbScan;
use serde_json::json;
use tower_lsp_server::ls_types::Position;

use super::source_handler::gate;
use super::source_handler::wait_for_entries;
use super::source_handler::TestBehavior;
use super::source_handler::TestSourceHandler;
use super::utils::completion;
use super::utils::did_change_configuration;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialized;
use super::utils::source_scheduler_for_test;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_sources;
use super::utils::DescriptionWriter;
use super::utils::NamespaceWriter;
use super::utils::TestClient;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_SETTING;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::CoreEvent;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::sources::SourceCompleted;
use crate::sources::SourceResponse;
use crate::sources::SourceScheduler;
use crate::tests::utils::default_package;

fn library_db(lib: &Path, names: &[&str]) -> OakDatabase {
    for name in names {
        DescriptionWriter::new()
            .package(name)
            .version("0.0.0")
            .built("dummy")
            .write_installed(&lib.join(name));
    }
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.to_path_buf()]);
    db
}

fn state_with_library(
    lib: &Path,
    names: &[&str],
    behavior: HashMap<String, TestBehavior>,
) -> GlobalState<TestHandlers> {
    let handler = Arc::new(TestSourceHandler::new(behavior));
    GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(library_db(lib, names)),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler))
            .with_environment_scheduler(fixed_environments(&[lib])),
    )
}

/// A workspace package whose code uses `donor::foo()`, so `donor`'s sources
/// get fetched.
fn workspace_using_donor() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let myproj = workspace.path().join("myproj");
    DescriptionWriter::new()
        .package("myproj")
        .version("0.0.0")
        .write(&myproj);
    write_sources(&myproj.join("R"), &[("use.R", "donor::foo()\n")]);
    workspace
}

fn is_settled(state: &GlobalState<TestHandlers>, name: &str) -> bool {
    let db = state.world().db();
    !default_package(db, name).unwrap().is_pending(db)
}

/// The workspace uses `donor`, so it remains unsettled while its source fetch
/// is held and settles once the sources are ingested.
#[tokio::test]
async fn test_package_settles_once_its_sources_land() {
    let _aux = init_aux_for_test();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (donor_gate, release) = gate(entered_tx);

    let lib = tempfile::tempdir().unwrap();
    let mut state = state_with_library(
        lib.path(),
        &["donor"],
        HashMap::from([(
            String::from("donor"),
            TestBehavior::GatedSuccess(donor_gate, vec![("foo.R", "foo <- function() 1\n")]),
        )]),
    );
    let workspace = workspace_using_donor();

    state
        .handle_event_once(did_change_workspace_folders(workspace.path()))
        .await;
    state.pump_scans_to_quiescence().await;
    wait_for_entries(&entered_rx, 1);
    assert!(!is_settled(&state, "donor"));

    drop(release);
    state.pump_to_quiescence().await;
    assert!(is_settled(&state, "donor"));
}

#[tokio::test]
async fn test_failed_fetch_settles_package() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    let mut state = state_with_library(
        lib.path(),
        &["donor"],
        HashMap::from([(String::from("donor"), TestBehavior::Failure)]),
    );
    let workspace = workspace_using_donor();

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    let db = state.world().db();
    assert!(default_package(db, "donor").unwrap().files(db).is_empty());
    assert!(is_settled(&state, "donor"));
}

/// `donor`'s `DESCRIPTION` has no `Built:` field, so no source request can be
/// built for it. It is demanded but never fetched, and reads settled.
#[tokio::test]
async fn test_package_without_built_field_is_settled_without_fetching() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("donor")
        .version("0.0.0")
        .write_installed(&lib.path().join("donor"));
    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let handler = Arc::new(TestSourceHandler::new(HashMap::new()));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler.clone()))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );
    let workspace = workspace_using_donor();

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert!(handler.calls().lock().unwrap().is_empty());
    assert_eq!(donor.sources_failed_revision(db), None);
    assert!(is_settled(&state, "donor"));
}

/// With no demand for `idle`, it counts as settled without sources rather
/// than waiting for a fetch that will not be scheduled.
#[tokio::test]
async fn test_undemanded_package_without_sources_is_settled() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    let mut state = state_with_library(
        lib.path(),
        &["donor", "idle"],
        HashMap::from([(
            String::from("donor"),
            TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
        )]),
    );
    let workspace = workspace_using_donor();

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    let db = state.world().db();
    let idle = default_package(db, "idle").unwrap();
    assert_eq!(idle.sources_revision(db), None);
    assert!(idle.files(db).is_empty());
    assert!(is_settled(&state, "idle"));
}

/// `donor`'s `NAMESPACE` re-exports `bar` from `src`, so `src` is fetched even
/// though no workspace code names it. After `donor` settles, `src` remains
/// unsettled until its own sources are ingested.
#[tokio::test]
async fn test_reexport_source_is_fetched_and_settles() {
    let _aux = init_aux_for_test();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (src_gate, release) = gate(entered_tx);

    let lib = tempfile::tempdir().unwrap();
    NamespaceWriter::new()
        .export("foo")
        .export("bar")
        .import_from("src", "bar")
        .write(&lib.path().join("donor"));
    NamespaceWriter::new()
        .export("bar")
        .write(&lib.path().join("src"));
    let mut state = state_with_library(
        lib.path(),
        &["donor", "src"],
        HashMap::from([
            (
                String::from("donor"),
                TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
            ),
            (
                String::from("src"),
                TestBehavior::GatedSuccess(src_gate, vec![("bar.R", "bar <- function() 1\n")]),
            ),
        ]),
    );
    let workspace = workspace_using_donor();

    state
        .handle_event_once(did_change_workspace_folders(workspace.path()))
        .await;
    state.pump_scans_to_quiescence().await;
    wait_for_entries(&entered_rx, 1);
    assert!(!is_settled(&state, "src"));

    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    let event = state
        .take_event(|event| {
            matches!(
                event,
                Event::Core(CoreEvent::SourceCompleted(completed)) if completed.package == donor
            )
        })
        .await;
    state.handle_event_once(event).await;
    assert!(is_settled(&state, "donor"));
    assert!(!is_settled(&state, "src"));

    drop(release);
    state.pump_to_quiescence().await;
    assert!(is_settled(&state, "src"));
}

/// Queueing a fetch must not advance the Salsa revision: a write would cancel
/// the diagnostics `refresh_if_due()` dispatched at that revision.
#[tokio::test]
async fn test_queueing_a_fetch_writes_no_input() {
    let _aux = init_aux_for_test();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (donor_gate, release) = gate(entered_tx);

    let lib = tempfile::tempdir().unwrap();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Gated(donor_gate),
    )])));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(library_db(lib.path(), &["donor"])),
        LspState::new().with_source_scheduler(source_scheduler_for_test(handler.clone())),
    );

    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("use.R");
    state
        .handle_event_once(did_open(&path, "donor::foo()\n"))
        .await;
    let ready = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::FetchDemandReady(_))))
        .await;

    let revision = state.world().revision();
    state.handle_event_once(ready).await;
    assert!(state.has_pending_source_fetches());
    assert_eq!(state.world().revision(), revision);

    wait_for_entries(&entered_rx, 1);
    assert!(!is_settled(&state, "donor"));

    drop(release);
    state.pump_to_quiescence().await;
}

/// Reading `VisibleNames::incomplete` needs no request handler to schedule
/// work or update settlement. A queued event defers the refresh, so the
/// answer is read before `donor`'s fetch is queued.
#[tokio::test]
async fn test_visible_names_read_settlement_without_scheduling() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(library_db(lib.path(), &["donor"])),
        LspState::new().with_source_scheduler(source_scheduler_for_test(handler.clone())),
    );

    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("use.R");
    let contents = "library(donor)\n";
    state.queue_event(did_open(&scratch.path().join("other.R"), "\n"));
    state.handle_event_once(did_open(&path, contents)).await;
    assert!(handler.calls().lock().unwrap().is_empty());

    let incomplete = |state: &GlobalState<TestHandlers>| {
        let db = state.world().db();
        let file = db
            .file_by_path(&FilePath::from_path_buf(path.clone()).unwrap())
            .unwrap();
        let end = contents.len().try_into().unwrap();
        file.visible_names_at(db, end).incomplete
    };
    assert!(incomplete(&state));

    state.pump_to_quiescence().await;
    assert_eq!(handler.calls().lock().unwrap().len(), 1);
    assert!(!incomplete(&state));
}

/// While client configuration is unresolved, the startup gate prevents
/// fetches but the resolved setting can enable them. Demanded packages must
/// therefore report unsettled even with no fetch queued. Undemanded packages
/// remain settled.
#[tokio::test]
async fn test_demanded_packages_are_unsettled_before_configuration() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::Failure,
    )])));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(library_db(lib.path(), &["donor", "idle"])),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler.clone())))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = workspace_using_donor();
    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;
    let use_file = workspace.path().join("myproj").join("R").join("use.R");
    let (event, _response_rx) = completion(&use_file, Position::new(0, 0));
    state.handle_event_once(event).await;

    assert!(handler.calls().lock().unwrap().is_empty());
    assert!(!is_settled(&state, "donor"));
    assert!(is_settled(&state, "idle"));
}

/// Disabling fetching does not stop `donor`'s running fetch, so it stays
/// unsettled until its sources land. With fetching disabled, demand for `late`
/// leaves it settled. Enabling fetching makes it unsettled before scheduling.
#[tokio::test]
async fn test_source_fetching_setting_toggles_settlement() {
    let _aux = init_aux_for_test();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (donor_gate, donor_release) = gate(entered_tx.clone());
    let (late_gate, late_release) = gate(entered_tx);

    let lib = tempfile::tempdir().unwrap();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([
        (
            String::from("donor"),
            TestBehavior::GatedSuccess(donor_gate, vec![("foo.R", "foo <- function() 1\n")]),
        ),
        (String::from("late"), TestBehavior::Gated(late_gate)),
    ])));
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(library_db(lib.path(), &["donor", "late"])),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler)))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = workspace_using_donor();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.handle_event_once(initialized()).await;
    state.pump_scans_to_quiescence().await;
    wait_for_entries(&entered_rx, 1);
    assert!(!is_settled(&state, "donor"));

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state.handle_event_once(did_change_configuration()).await;
    assert!(!is_settled(&state, "donor"));

    drop(donor_release);
    state.pump_to_quiescence().await;
    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    assert!(!donor.files(db).is_empty());
    assert_eq!(donor.fetch_running_after_disable(db), None);
    assert!(is_settled(&state, "donor"));

    let scratch = tempfile::tempdir().unwrap();
    let late_file = scratch.path().join("late.R");
    state
        .handle_event_once(did_open(&late_file, "late::foo()\n"))
        .await;
    assert!(is_settled(&state, "late"));

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true));
    state.queue_event(did_open(&scratch.path().join("other.R"), "\n"));
    state.handle_event_once(did_change_configuration()).await;
    assert!(!is_settled(&state, "late"));

    drop(late_release);
    state.pump_to_quiescence().await;
    assert!(is_settled(&state, "late"));
}

/// A fetch for an older `DESCRIPTION` revision can return while the fetch for
/// the current revision still runs after fetching turned off. That stale
/// completion must leave the current fetch's marker in place, so `donor`
/// stays unsettled until its own fetch returns.
#[tokio::test]
async fn test_stale_completion_keeps_the_running_fetch_marker() {
    let _aux = init_aux_for_test();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (donor_gate, donor_release) = gate(entered_tx);

    let lib = tempfile::tempdir().unwrap();
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("donor"),
        TestBehavior::GatedSuccess(donor_gate, vec![("foo.R", "foo <- function() 1\n")]),
    )])));
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(true))]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(library_db(lib.path(), &["donor"])),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(handler)))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );

    let workspace = workspace_using_donor();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    state.handle_event_once(initialized()).await;
    state.pump_scans_to_quiescence().await;
    wait_for_entries(&entered_rx, 1);

    client.set_setting(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false));
    state.handle_event_once(did_change_configuration()).await;

    let db = state.world().db();
    let donor = default_package(db, "donor").unwrap();
    let current = donor.description_revision(db);
    assert_eq!(donor.fetch_running_after_disable(db), Some(current));

    let stale = FileRevision::zero();
    assert_ne!(stale, current);
    state
        .handle_event_once(Event::Core(CoreEvent::SourceCompleted(SourceCompleted {
            package: donor,
            description_revision: stale,
            build: donor.r_build(db).cloned(),
            response: SourceResponse::Skipped,
        })))
        .await;
    let db = state.world().db();
    assert_eq!(donor.fetch_running_after_disable(db), Some(current));
    assert!(!is_settled(&state, "donor"));

    drop(donor_release);
    state.pump_to_quiescence().await;
    assert!(is_settled(&state, "donor"));
}
