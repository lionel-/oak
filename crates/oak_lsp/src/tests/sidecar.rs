//! Sidecar scheduling across package installs, upgrades, removals, and failed
//! requests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use oak_db::package_fetch_demand;
use oak_db::DbInputs;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::RBuild;
use oak_db::SourceDb;
use oak_package_metadata::namespace::Namespace;
use oak_scan::DbScan;
use oak_scan::SuppliedFacts;
use salsa::Setter;
use serde_json::json;
use tower_lsp_server::ls_types::FileChangeType;

use super::environment_resolver::TestBehavior as EnvironmentBehavior;
use super::environment_resolver::TestEnvironmentResolver;
use super::sidecar_handler::install_package;
use super::sidecar_handler::set_description_mtime;
use super::sidecar_handler::sidecar_state;
use super::sidecar_handler::TestSidecarHandler;
use super::source_handler::gate;
use super::source_handler::TestBehavior;
use super::source_handler::TestSourceHandler;
use super::utils::did_change_watched_file;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialized;
use super::utils::pinned_environments;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_renv_lock;
use super::utils::DescriptionWriter;
use super::utils::TestClient;
use super::utils::R_4_3;
use super::utils::R_4_5;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_SETTING;
use crate::environments::EnvironmentRequest;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::CoreEvent;
use crate::main_loop::CoreSender;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::sidecar::PackageFacts;
use crate::sidecar::SidecarHandler;
use crate::sidecar::SidecarPackage;
use crate::sidecar::SidecarRequest;
use crate::sidecar::SidecarResponse;
use crate::sidecar::SidecarScheduler;
use crate::sources::SourceScheduler;
use crate::tests::utils::default_package;

/// Install each package with `DESCRIPTION` mtime 1000 seconds after the Unix
/// epoch. The tuple's boolean controls whether `data/Rdata.rds` exists.
fn library(packages: &[(&str, bool)]) -> (tempfile::TempDir, OakDatabase) {
    library_with_patterns(packages, &[])
}

/// Like [`library()`], and give each package in `patterns` a `NAMESPACE` with
/// `exportPattern()`.
fn library_with_patterns(
    packages: &[(&str, bool)],
    patterns: &[&str],
) -> (tempfile::TempDir, OakDatabase) {
    let lib = tempfile::tempdir().unwrap();
    for (name, rdata) in packages {
        install_package(lib.path(), name, 1_000, *rdata);
    }
    for name in patterns {
        let namespace = lib.path().join(name).join("NAMESPACE");
        std::fs::write(namespace, "exportPattern(\"^[[:alpha:]]+\")\n").unwrap();
    }

    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);
    (lib, db)
}

#[test]
fn test_export_eligibility_uses_scan_without_parsing_namespace_query() {
    let (lib, db) = library_with_patterns(&[("patpkg", false)], &["patpkg"]);
    let pkg = default_package(&db, "patpkg").unwrap();
    let namespace = lib.path().join("patpkg/NAMESPACE");

    // Without a rescan, eligibility still comes from the listing. The first
    // semantic read of NAMESPACE sees what's on disk when the query runs.
    std::fs::write(&namespace, "export(after_scan)\n").unwrap();
    let request = SidecarRequest::from_db(&db);
    let [candidate] = request.packages() else {
        panic!("expected one export candidate");
    };
    assert_eq!(candidate.export_names_dir(), namespace.parent());

    std::fs::write(&namespace, "export(after_request)\n").unwrap();
    assert_eq!(pkg.namespace(&db).exports.to_vec(), ["after_request"]);
}

#[test]
fn test_export_eligibility_prefers_in_memory_namespace() {
    let (_lib, mut db) =
        library_with_patterns(&[("scanned", false), ("synthetic", false)], &["scanned"]);
    let scanned = default_package(&db, "scanned").unwrap();
    let synthetic = default_package(&db, "synthetic").unwrap();
    scanned
        .set_namespace_override(&mut db)
        .to(Some(Namespace::default()));
    synthetic
        .set_namespace_override(&mut db)
        .to(Some(Namespace::parse("exportPattern(foo)\n").unwrap()));

    let request = SidecarRequest::from_db(&db);
    let [candidate] = request.packages() else {
        panic!("expected one export candidate");
    };
    assert_eq!(candidate.package(), synthetic);
}

fn export_names(state: &GlobalState<TestHandlers>, name: &str) -> Option<Vec<String>> {
    let db = state.world().db();
    package(state, name)
        .export_names(db)
        .map(<[String]>::to_vec)
}

/// Each batch's packages with their requested `DESCRIPTION` revisions, in call
/// order.
fn batches(
    state: &GlobalState<TestHandlers>,
    sidecar: &TestSidecarHandler,
) -> Vec<Vec<(String, FileRevision)>> {
    let db = state.world().db();
    sidecar
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .packages()
                .iter()
                .map(|package| {
                    let name = package.package().name(db).clone();
                    (name, package.description_revision())
                })
                .collect()
        })
        .collect()
}

fn package(state: &GlobalState<TestHandlers>, name: &str) -> Package {
    default_package(state.world().db(), name).unwrap()
}

fn revision(state: &GlobalState<TestHandlers>, name: &str) -> FileRevision {
    package(state, name).description_revision(state.world().db())
}

/// Source fetching is off in these tests, so only the sidecar can leave a
/// package unsettled.
fn may_change(state: &GlobalState<TestHandlers>, name: &str) -> bool {
    let db = state.world().db();
    let package = default_package(db, name).unwrap();
    assert!(package.is_installed(db));
    package.is_pending(db)
}

fn wait_entered(entered_rx: &Receiver<()>) {
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
}

/// Open a new file so the tick ends with a refresh, which schedules a batch.
fn open_scratch(scratch: &Path, name: &str) -> Event<TestHandlers> {
    did_open(&scratch.join(name), "1\n")
}

/// Report a change to `dir`, a package directory, and apply the library
/// rescan it starts without handling a sidecar completion.
async fn rescan(state: &mut GlobalState<TestHandlers>, dir: &Path, typ: FileChangeType) {
    state
        .handle_event_once(did_change_watched_file(dir, typ))
        .await;
    state.pump_scans_to_quiescence().await;
}

/// Handle one sidecar completion without waiting for any batch it schedules.
async fn finish_batch(state: &mut GlobalState<TestHandlers>) {
    let completed = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::SidecarCompleted(_))))
        .await;
    state.handle_event_once(completed).await;
}

/// Packages that need facts while a batch runs wait for the next batch, which
/// the completion submits.
#[tokio::test]
async fn test_changes_during_batch_go_into_next_batch() {
    let _aux = init_aux_for_test();
    let (lib, db) = library(&[("base", false)]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar =
        Arc::new(TestSidecarHandler::gated(gate, vec![]).with_lazy_data("withdata", &["obj"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_once(open_scratch(scratch.path(), "a.R"))
        .await;
    wait_entered(&entered_rx);

    install_package(lib.path(), "withdata", 1_000, true);
    install_package(lib.path(), "nodata", 1_000, false);
    rescan(
        &mut state,
        &lib.path().join("withdata"),
        FileChangeType::CREATED,
    )
    .await;
    assert_eq!(batches(&state, &sidecar).len(), 1);

    // A package with no facts to compute is covered without waiting for the
    // batch in flight.
    let db = state.world().db();
    let nodata = package(&state, "nodata");
    assert_eq!(
        nodata.facts_revision(db),
        Some(nodata.description_revision(db))
    );
    assert!(!may_change(&state, "nodata"));
    assert!(may_change(&state, "withdata"));

    release.send(()).unwrap();
    finish_batch(&mut state).await;
    wait_entered(&entered_rx);

    assert_eq!(batches(&state, &sidecar), vec![
        vec![(String::from("base"), revision(&state, "base"))],
        vec![
            (String::from("base"), revision(&state, "base")),
            (String::from("withdata"), revision(&state, "withdata")),
        ],
    ]);

    drop(release);
    state.pump_sidecar_to_quiescence().await;

    let db = state.world().db();
    assert_eq!(package(&state, "withdata").lazy_data(db), ["obj"]);
    assert!(!may_change(&state, "base"));
    assert!(!may_change(&state, "withdata"));
}

/// An upgrade during the batch makes its result stale. The result is dropped
/// and the new revision is requested.
#[tokio::test]
async fn test_completion_for_upgraded_package_is_dropped_and_requested_again() {
    let _aux = init_aux_for_test();
    let (lib, db) = library(&[("withdata", true)]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar =
        Arc::new(TestSidecarHandler::gated(gate, vec![]).with_lazy_data("withdata", &["old"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    let old_revision = revision(&state, "withdata");

    state
        .handle_event_once(open_scratch(scratch.path(), "a.R"))
        .await;
    wait_entered(&entered_rx);

    install_package(lib.path(), "withdata", 2_000, true);
    sidecar.set_lazy_data("withdata", &["new"]);
    rescan(
        &mut state,
        &lib.path().join("withdata"),
        FileChangeType::CREATED,
    )
    .await;
    let new_revision = revision(&state, "withdata");
    assert_ne!(new_revision, old_revision);

    release.send(()).unwrap();
    finish_batch(&mut state).await;

    let withdata = package(&state, "withdata");
    let db = state.world().db();
    assert!(withdata.lazy_data(db).is_empty());
    assert_eq!(withdata.facts_revision(db), None);

    wait_entered(&entered_rx);
    assert_eq!(batches(&state, &sidecar), vec![
        vec![(String::from("withdata"), old_revision)],
        vec![(String::from("withdata"), new_revision)],
    ]);

    drop(release);
    state.pump_sidecar_to_quiescence().await;

    let db = state.world().db();
    assert_eq!(withdata.lazy_data(db), ["new"]);
    assert_eq!(withdata.facts_revision(db), Some(new_revision));
}

/// Removal and reinstall before the old response revive the `Package` at
/// the same `DESCRIPTION` revision. Only the new request can settle it.
#[tokio::test]
async fn test_completion_for_removed_package_is_dropped_and_requested_again() {
    let _aux = init_aux_for_test();
    let (lib, db) = library(&[("withdata", true)]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar =
        Arc::new(TestSidecarHandler::gated(gate, vec![]).with_lazy_data("withdata", &["old"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    let withdata = package(&state, "withdata");
    let withdata_revision = revision(&state, "withdata");

    state
        .handle_event_once(open_scratch(scratch.path(), "a.R"))
        .await;
    wait_entered(&entered_rx);

    let dir = lib.path().join("withdata");
    std::fs::remove_dir_all(&dir).unwrap();
    rescan(&mut state, &dir, FileChangeType::DELETED).await;
    assert!(default_package(state.world().db(), "withdata").is_none());

    install_package(lib.path(), "withdata", 1_000, true);
    rescan(&mut state, &dir, FileChangeType::CREATED).await;
    assert_eq!(package(&state, "withdata"), withdata);
    assert_eq!(revision(&state, "withdata"), withdata_revision);

    release.send(()).unwrap();
    finish_batch(&mut state).await;

    let db = state.world().db();
    assert!(withdata.lazy_data(db).is_empty());
    assert_eq!(withdata.facts_revision(db), None);
    assert!(may_change(&state, "withdata"));

    wait_entered(&entered_rx);

    assert_eq!(batches(&state, &sidecar), vec![
        vec![(String::from("withdata"), withdata_revision)],
        vec![(String::from("withdata"), withdata_revision)],
    ]);

    sidecar.set_lazy_data("withdata", &["new"]);
    drop(release);
    state.pump_sidecar_to_quiescence().await;

    let db = state.world().db();
    assert_eq!(withdata.lazy_data(db), ["new"]);
    assert_eq!(withdata.facts_revision(db), Some(withdata_revision));
}

/// A failed package settles without facts, isn't retried at the same
/// `DESCRIPTION` revision, and is retried after an upgrade.
#[tokio::test]
async fn test_failed_package_is_retried_only_at_new_revision() {
    let _aux = init_aux_for_test();
    let (lib, db) = library(&[("withdata", true)]);

    let sidecar = Arc::new(TestSidecarHandler::new(vec![]).with_failure("withdata"));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    let old_revision = revision(&state, "withdata");

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let withdata = package(&state, "withdata");
    assert_eq!(withdata.facts_revision(state.world().db()), None);
    assert!(!may_change(&state, "withdata"));

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "b.R"))
        .await;
    assert_eq!(batches(&state, &sidecar), vec![vec![(
        String::from("withdata"),
        old_revision
    )]]);

    install_package(lib.path(), "withdata", 2_000, true);
    state
        .handle_event_to_quiescence(did_change_watched_file(
            &lib.path().join("withdata"),
            FileChangeType::CREATED,
        ))
        .await;

    let new_revision = revision(&state, "withdata");
    assert_eq!(batches(&state, &sidecar), vec![
        vec![(String::from("withdata"), old_revision)],
        vec![(String::from("withdata"), new_revision)],
    ]);
    assert!(!may_change(&state, "withdata"));
}

/// A panicking handler sends no response. The pool's abort event reports the batch
/// as failed, so its packages settle instead of staying pending.
#[tokio::test]
async fn test_panicking_handler_is_reported_as_failed() {
    let _aux = init_aux_for_test();
    let (_lib, db) = library(&[("base", false), ("withdata", true)]);

    let sidecar = Arc::new(TestSidecarHandler::panicking());
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    assert!(!state.lsp_state().sidecar_scheduler.has_pending());
    assert!(!may_change(&state, "base"));
    assert!(!may_change(&state, "withdata"));

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "b.R"))
        .await;
    assert_eq!(batches(&state, &sidecar), vec![vec![
        (String::from("base"), revision(&state, "base")),
        (String::from("withdata"), revision(&state, "withdata")),
    ]]);
}

#[tokio::test]
async fn test_library_rescan_keeps_base_stubs_with_source_fetching_off() {
    const STUB_TEXT: &str = "`+` <- function(e1, e2) NULL\n";

    let _aux = init_aux_for_test();
    let (lib, db) = library(&[("base", false), ("withdata", true)]);
    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", STUB_TEXT)])
            .with_export_names("base", &["+"])
            .with_lazy_data("withdata", &["old"]),
    );
    let source_handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("withdata"),
        TestBehavior::Success(vec![("foo.R", "foo <- function() 1\n")]),
    )])));
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false))]).await;
    let source = Arc::clone(&source_handler);
    let facts = Arc::clone(&sidecar);
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new(Some(source)))
            .with_sidecar_scheduler(SidecarScheduler::new(Some(facts)))
            .with_environment_scheduler(fixed_environments(&[lib.path()])),
    );
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("a.R"),
        "base::requireNamespace('withdata')\n",
    )
    .unwrap();
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let db = state.world().db();
    let base = package(&state, "base");
    let withdata = package(&state, "withdata");
    assert!(withdata.can_request_sources(db));
    assert!(package_fetch_demand(db).contains(&withdata));
    let [stub] = base.files(db)[..] else {
        panic!("expected one generated base file");
    };
    let stub_path = stub.path(db).clone();
    assert_eq!(stub.source_text(db), STUB_TEXT);
    assert!(!db.package_jobs().sources_may_be_fetched(db));
    assert_eq!(base.sources_revision(db), None);
    assert_eq!(withdata.lazy_data(db), ["old"]);

    // Reinstall a different package. The library rescan refreshes its lazy
    // data and reruns the sidecar for the unchanged base install.
    install_package(lib.path(), "withdata", 2_000, true);
    sidecar.set_lazy_data("withdata", &["new"]);
    sidecar.set_export_names("base", &["+", "sum"]);
    state
        .handle_event_to_quiescence(did_change_watched_file(
            &lib.path().join("withdata"),
            FileChangeType::CHANGED,
        ))
        .await;

    let db = state.world().db();
    assert!(package_fetch_demand(db).contains(&withdata));
    assert_eq!(withdata.lazy_data(db), ["new"]);
    assert_eq!(
        export_names(&state, "base"),
        Some(vec!["+".into(), "sum".into()])
    );
    assert!(!may_change(&state, "base"));
    assert!(!may_change(&state, "withdata"));
    assert!(!db.package_jobs().sources_may_be_fetched(db));
    assert_eq!(base.sources_revision(db), None);
    assert_eq!(base.files(db), &[stub]);
    assert_eq!(db.file_by_path(&stub_path), Some(stub));
    assert_eq!(stub.source_text(db), STUB_TEXT);
    assert!(source_handler.calls().lock().unwrap().is_empty());
}

/// `base`'s stub generation can fail while another package's lazy data read
/// succeeds. `base` settles as failed at its revision, and the other package
/// is still ingested.
#[tokio::test]
async fn test_failed_stubs_do_not_block_lazy_data_in_same_batch() {
    let _aux = init_aux_for_test();
    let (_lib, db) = library(&[("base", false), ("withdata", true)]);

    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", "`+` <- function(e1, e2) NULL\n")])
            .with_lazy_data("withdata", &["obj"])
            .with_stub_failure(),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let db = state.world().db();
    let base = package(&state, "base");
    assert_eq!(base.facts_revision(db), None);
    assert!(base.files(db).is_empty());
    assert!(!may_change(&state, "base"));

    let withdata = package(&state, "withdata");
    assert_eq!(
        withdata.facts_revision(db),
        Some(withdata.description_revision(db))
    );
    assert_eq!(withdata.lazy_data(db), ["obj"]);
    assert!(!may_change(&state, "withdata"));

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "b.R"))
        .await;
    assert_eq!(batches(&state, &sidecar), vec![vec![
        (String::from("base"), revision(&state, "base")),
        (String::from("withdata"), revision(&state, "withdata")),
    ]]);
}

/// A `base` without a `Built:` field can't compute a primitive-stub cache key,
/// so its batch requests only export names.
#[tokio::test]
async fn test_base_without_built_field_requests_only_export_names() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("base")
        .version("0.0.0")
        .field("Priority", "base")
        .write_installed(&lib.path().join("base"));

    let mut db = OakDatabase::new();
    db.set_library_paths(&[lib.path().to_path_buf()]);

    let sidecar = Arc::new(TestSidecarHandler::new(vec![]).with_export_names("base", &["mean"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let requested = sidecar.calls().lock().unwrap()[0].packages()[0].clone();
    assert!(!requested.has_primitives());
    assert!(requested.export_names_dir().is_some());

    let base = package(&state, "base");
    let db = state.world().db();
    assert_eq!(base.built(db), None);
    assert_eq!(base.facts_revision(db), Some(base.description_revision(db)));
    assert!(base.files(db).is_empty());
    assert_eq!(
        export_names(&state, "base"),
        Some(vec![String::from("mean")])
    );
    assert!(!may_change(&state, "base"));
}

/// `base` and a package with `exportPattern()` request export names. A plain
/// package lists its exports with `export()` and requests none. Ingested names
/// land on `Package`, and the plain package's stay unknown.
#[tokio::test]
async fn test_export_names_are_requested_for_base_and_pattern_packages() {
    let _aux = init_aux_for_test();
    let (_lib, db) =
        library_with_patterns(&[("base", false), ("patpkg", false), ("plain", true)], &[
            "patpkg",
        ]);

    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", "`+` <- function(e1, e2) NULL\n")])
            .with_export_names("base", &["sum", "mean"])
            .with_export_names("patpkg", &["filter"])
            .with_export_names("plain", &["unused"]),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let requested: Vec<(String, bool)> = {
        let db = state.world().db();
        let calls = sidecar.calls().lock().unwrap();
        let [request] = &calls[..] else {
            panic!("expected one batch");
        };
        request
            .packages()
            .iter()
            .map(|package| {
                let name = package.package().name(db).clone();
                (name, package.export_names_dir().is_some())
            })
            .collect()
    };
    assert_eq!(requested, vec![
        (String::from("base"), true),
        (String::from("patpkg"), true),
        (String::from("plain"), false),
    ]);

    assert_eq!(
        export_names(&state, "base"),
        Some(vec![String::from("mean"), String::from("sum")])
    );
    assert_eq!(
        export_names(&state, "patpkg"),
        Some(vec![String::from("filter")])
    );
    assert_eq!(export_names(&state, "plain"), None);

    let db = state.world().db();
    let base = package(&state, "base");
    assert_eq!(base.facts_revision(db), Some(base.description_revision(db)));
    assert_eq!(base.files(db).len(), 1);
    for name in ["base", "patpkg", "plain"] {
        assert!(!may_change(&state, name));
    }
}

/// A failed export-names read leaves the names unknown without failing the
/// package's lazy data. A package that requested only export names settles
/// as failed.
#[tokio::test]
async fn test_failed_export_names_do_not_block_lazy_data() {
    let _aux = init_aux_for_test();
    let (_lib, db) = library_with_patterns(&[("patdata", true), ("patonly", false)], &[
        "patdata", "patonly",
    ]);

    let sidecar = Arc::new(TestSidecarHandler::new(vec![]).with_lazy_data("patdata", &["obj"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let db = state.world().db();
    let patdata = package(&state, "patdata");
    assert_eq!(
        patdata.facts_revision(db),
        Some(patdata.description_revision(db))
    );
    assert_eq!(patdata.lazy_data(db), ["obj"]);
    assert_eq!(patdata.export_names(db), None);
    assert!(!may_change(&state, "patdata"));

    let patonly = package(&state, "patonly");
    assert_eq!(patonly.facts_revision(db), None);
    assert_eq!(
        patonly.facts_failed_revision(db),
        Some(patonly.description_revision(db))
    );
    assert_eq!(patonly.export_names(db), None);
    assert!(!may_change(&state, "patonly"));
}

#[tokio::test]
async fn test_failed_lazy_data_does_not_discard_exports() {
    let _aux = init_aux_for_test();
    let (_lib, db) = library_with_patterns(&[("pkg", true)], &["pkg"]);
    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![])
            .with_failure("pkg")
            .with_export_names("pkg", &["exported"]),
    );
    let mut state = sidecar_state(db, sidecar);
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;
    assert_eq!(export_names(&state, "pkg"), Some(vec!["exported".into()]));
    assert!(!may_change(&state, "pkg"));
}

#[tokio::test]
async fn test_dependency_changes_refresh_cached_export_results() {
    let _aux = init_aux_for_test();
    let (lib, db) = library_with_patterns(&[("patpkg", false)], &["patpkg"]);
    let sidecar = Arc::new(TestSidecarHandler::new(vec![]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;
    assert_eq!(export_names(&state, "patpkg"), None);
    assert!(!may_change(&state, "patpkg"));

    rescan(
        &mut state,
        &lib.path().join("patpkg"),
        FileChangeType::CHANGED,
    )
    .await;
    state.pump_sidecar_to_quiescence().await;
    assert_eq!(batches(&state, &sidecar).len(), 1);

    let dependency = lib.path().join("dep");
    for (mtime, event, name) in [
        (1000, FileChangeType::CREATED, "first"),
        (2000, FileChangeType::CHANGED, "second"),
    ] {
        install_package(lib.path(), "dep", mtime, false);
        sidecar.set_export_names("patpkg", &[name]);
        rescan(&mut state, &dependency, event).await;
        state.pump_sidecar_to_quiescence().await;
        assert_eq!(export_names(&state, "patpkg"), Some(vec![name.to_string()]));
    }
    std::fs::remove_dir_all(&dependency).unwrap();
    sidecar.set_export_names("patpkg", &[]);
    rescan(&mut state, &dependency, FileChangeType::DELETED).await;
    state.pump_sidecar_to_quiescence().await;
    assert_eq!(export_names(&state, "patpkg"), Some(vec![]));
}

/// Removing a package forgets its export names, and a reinstall requests them
/// again.
#[tokio::test]
async fn test_export_names_are_cleared_on_removal() {
    let _aux = init_aux_for_test();
    let (lib, db) = library_with_patterns(&[("patpkg", false)], &["patpkg"]);

    let sidecar =
        Arc::new(TestSidecarHandler::new(vec![]).with_export_names("patpkg", &["filter"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();

    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let patpkg = package(&state, "patpkg");
    assert_eq!(
        export_names(&state, "patpkg"),
        Some(vec![String::from("filter")])
    );

    let dir = lib.path().join("patpkg");
    std::fs::remove_dir_all(&dir).unwrap();
    rescan(&mut state, &dir, FileChangeType::DELETED).await;
    assert!(default_package(state.world().db(), "patpkg").is_none());

    let db = state.world().db();
    assert_eq!(patpkg.export_names(db), None);
    assert_eq!(patpkg.facts_revision(db), None);
}

/// While a failed reply waits in the event queue, either evict and re-add the
/// library or reorder its home's paths and then restore them. Neither old
/// failure may settle the same DESCRIPTION revision in the restored context.
#[tokio::test]
async fn test_stale_failure_cannot_settle_restored_library_context() {
    let _aux = init_aux_for_test();
    for evict in [false, true] {
        let (lib, mut db) = library(&[("withdata", true)]);
        let dependency = tempfile::tempdir().unwrap();
        let paths = [lib.path().to_path_buf(), dependency.path().to_path_buf()];
        db.set_library_paths(&paths);
        db.set_facts_may_be_computed(true);
        let package = default_package(&db, "withdata").unwrap();
        let revision = package.description_revision(&db);

        let sidecar = Arc::new(TestSidecarHandler::new(vec![]).with_failure("withdata"));
        let mut scheduler = SidecarScheduler::new(Some(sidecar));
        let lsp = LspState::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event<TestHandlers>>();
        let core_tx = CoreSender::new(tx);
        assert!(scheduler
            .schedule(&db, &lsp.sidecar_pool, &core_tx)
            .is_empty());
        let Some(Event::Core(CoreEvent::SidecarCompleted(old))) =
            tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected sidecar completion");
        };

        if evict {
            db.set_library_paths(&paths[1..]);
            assert!(!package.is_installed(&db));
        } else {
            db.set_library_paths(&[paths[1].clone(), paths[0].clone()]);
        }
        db.set_library_paths(&paths);
        assert_eq!(default_package(&db, "withdata"), Some(package));
        assert_eq!(package.description_revision(&db), revision);

        assert!(scheduler.finish(&mut db, old).is_empty());
        assert_eq!(package.facts_failed_revision(&db), None);
        assert!(package.is_pending(&db));
        assert!(scheduler
            .schedule(&db, &lsp.sidecar_pool, &core_tx)
            .is_empty());
        let Some(Event::Core(CoreEvent::SidecarCompleted(current))) =
            tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected sidecar completion");
        };
        assert!(scheduler.finish(&mut db, current).is_empty());
        assert_eq!(package.facts_failed_revision(&db), Some(revision));
        assert!(!package.is_pending(&db));
        assert!(scheduler
            .schedule(&db, &lsp.sidecar_pool, &core_tx)
            .is_empty());
        assert!(!scheduler.has_pending());
    }
}

/// Library membership must not make an adopted workspace package eligible
/// for sidecar writes, even for `base` or an overridden export pattern.
#[test]
fn test_package_without_installed_index_requests_nothing() {
    let (_lib, mut db) = library_with_patterns(
        &[("base", false), ("patpkg", true), ("synthetic", false)],
        &["patpkg"],
    );
    let synthetic = default_package(&db, "synthetic").unwrap();
    synthetic
        .set_namespace_override(&mut db)
        .to(Some(Namespace::parse("exportPattern(foo)\n").unwrap()));
    assert_eq!(SidecarRequest::from_db(&db).packages().len(), 3);

    for name in ["base", "patpkg", "synthetic"] {
        let package = default_package(&db, name).unwrap();
        package.set_index_revision(&mut db).to(None);
        assert!(package.is_installed(&db));
    }
    assert!(SidecarRequest::from_db(&db).packages().is_empty());
}

/// Stored install facts are not requested again, including a successful
/// empty lazy data read. Eligible export names are requested even when
/// stored.
#[test]
fn test_selection_skips_stored_install_facts() {
    let (_lib, mut db) =
        library_with_patterns(&[("base", false), ("patpkg", true), ("withdata", true)], &[
            "patpkg",
        ]);
    let base = default_package(&db, "base").unwrap();
    let patpkg = default_package(&db, "patpkg").unwrap();
    let withdata = default_package(&db, "withdata").unwrap();

    let request = SidecarRequest::from_db(&db);
    let [base_request, patpkg_request, withdata_request] = request.packages() else {
        panic!("expected three candidates");
    };
    assert_eq!(base_request.package(), base);
    assert!(base_request.has_primitives());
    assert!(base_request.export_names_dir().is_some());
    assert_eq!(patpkg_request.package(), patpkg);
    assert!(patpkg_request.has_lazy_data());
    assert!(patpkg_request.export_names_dir().is_some());
    assert_eq!(withdata_request.package(), withdata);
    assert!(withdata_request.has_lazy_data());

    let stubs = tempfile::tempdir().unwrap();
    std::fs::write(
        stubs.path().join("primitives.R"),
        "sum <- function(...) NULL\n",
    )
    .unwrap();
    db.merge_package_facts(base, SuppliedFacts {
        generated: Some(stubs.path()),
        export_names: Some(vec![String::from("sum")]),
        ..Default::default()
    });
    db.merge_package_facts(patpkg, SuppliedFacts {
        lazy_data: Some(vec![String::from("obj")]),
        export_names: Some(vec![String::from("foo")]),
        ..Default::default()
    });
    db.merge_package_facts(withdata, SuppliedFacts {
        lazy_data: Some(Vec::new()),
        ..Default::default()
    });

    let request = SidecarRequest::from_db(&db);
    let [base_request, patpkg_request] = request.packages() else {
        panic!("expected two candidates");
    };
    assert_eq!(base_request.package(), base);
    assert!(!base_request.has_primitives());
    assert!(base_request.export_names_dir().is_some());
    assert_eq!(patpkg_request.package(), patpkg);
    assert!(!patpkg_request.has_lazy_data());
    assert!(patpkg_request.export_names_dir().is_some());
}

/// Allows `answer()` to return unrequested facts to test the classifier.
struct ScriptedSidecarHandler {
    directory: tempfile::TempDir,
    answer: fn(&SidecarPackage, &Path) -> PackageFacts,
}

impl SidecarHandler for ScriptedSidecarHandler {
    fn handle(&self, request: &SidecarRequest) -> SidecarResponse {
        let packages = request
            .packages()
            .iter()
            .map(|package| (self.answer)(package, self.directory.path()))
            .collect();
        SidecarResponse { packages }
    }
}

/// Run one batch whose handler answers with the facts returned by `answer()`,
/// and return the answers `finish()` classifies.
async fn classify(
    db: &mut OakDatabase,
    answer: fn(&SidecarPackage, &Path) -> PackageFacts,
) -> Vec<PackageFacts> {
    let handler = Arc::new(ScriptedSidecarHandler {
        directory: tempfile::tempdir().unwrap(),
        answer,
    });
    let mut scheduler = SidecarScheduler::new(Some(handler));
    let lsp = LspState::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event<TestHandlers>>();
    let core_tx = CoreSender::new(tx);
    assert!(scheduler
        .schedule(db, &lsp.sidecar_pool, &core_tx)
        .is_empty());
    let Some(Event::Core(CoreEvent::SidecarCompleted(completed))) =
        tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected sidecar completion");
    };
    let answers = scheduler.finish(db, completed);
    assert!(!scheduler.has_pending());
    answers
}

/// An unrequested stub directory cannot turn a failed export read into a
/// success. An empty requested export list still counts as success.
#[tokio::test]
async fn test_unrequested_stub_directory_is_ignored() {
    let _aux = init_aux_for_test();
    for with_exports in [false, true] {
        let (_lib, mut db) = library_with_patterns(&[("patpkg", false)], &["patpkg"]);
        db.set_facts_may_be_computed(true);
        let patpkg = default_package(&db, "patpkg").unwrap();
        let revision = patpkg.description_revision(&db);

        let answer: fn(&SidecarPackage, &Path) -> PackageFacts = if with_exports {
            |package: &SidecarPackage, directory: &Path| PackageFacts {
                package: package.package(),
                primitive_stubs: Some(directory.to_path_buf()),
                lazy_data: None,
                export_names: Some(Vec::new()),
            }
        } else {
            |package: &SidecarPackage, directory: &Path| PackageFacts {
                package: package.package(),
                primitive_stubs: Some(directory.to_path_buf()),
                lazy_data: None,
                export_names: None,
            }
        };
        let answers = classify(&mut db, answer).await;

        if with_exports {
            let [answer] = &answers[..] else {
                panic!("expected one answer");
            };
            assert_eq!(answer.package, patpkg);
            assert_eq!(answer.primitive_stubs, None);
            assert_eq!(answer.lazy_data, None);
            assert_eq!(answer.export_names, Some(Vec::new()));
            assert_eq!(patpkg.facts_failed_revision(&db), None);
        } else {
            assert!(answers.is_empty());
            assert_eq!(patpkg.facts_failed_revision(&db), Some(revision));
        }
    }
}

/// A successful read of an empty lazy data index is an answer even when the
/// requested exports failed.
#[tokio::test]
async fn test_empty_lazy_data_is_an_answer() {
    let _aux = init_aux_for_test();
    let (_lib, mut db) = library_with_patterns(&[("patpkg", true)], &["patpkg"]);
    db.set_facts_may_be_computed(true);
    let patpkg = default_package(&db, "patpkg").unwrap();

    let answers = classify(&mut db, |package, _| PackageFacts {
        package: package.package(),
        primitive_stubs: None,
        lazy_data: Some(Vec::new()),
        export_names: None,
    })
    .await;

    let [answer] = &answers[..] else {
        panic!("expected one answer");
    };
    assert_eq!(answer.package, patpkg);
    assert_eq!(answer.lazy_data, Some(Vec::new()));
    assert_eq!(answer.export_names, None);
    assert_eq!(patpkg.facts_failed_revision(&db), None);
}

const STUB_TEXT: &str = "`+` <- function(e1, e2) NULL\n";
const NEW_STUB_TEXT: &str = "`-` <- function(e1, e2) NULL\n";

/// List packages and requested fact kinds for each batch, in call order.
fn requested_facts(
    state: &GlobalState<TestHandlers>,
    sidecar: &TestSidecarHandler,
) -> Vec<Vec<(String, Vec<&'static str>)>> {
    let db = state.world().db();
    sidecar
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .packages()
                .iter()
                .map(|package| {
                    let name = package.package().name(db).clone();
                    let facts = [
                        (package.has_primitives(), "stubs"),
                        (package.has_lazy_data(), "lazy_data"),
                        (package.export_names_dir().is_some(), "exports"),
                    ]
                    .into_iter()
                    .filter_map(|(requested, fact)| requested.then_some(fact))
                    .collect();
                    (name, facts)
                })
                .collect()
        })
        .collect()
}

fn stub_directory() -> tempfile::TempDir {
    let stubs = tempfile::tempdir().unwrap();
    std::fs::write(stubs.path().join("primitives.R"), STUB_TEXT).unwrap();
    stubs
}

/// Seed facts with coverage at the package's current `DESCRIPTION` revision,
/// as a sidecar answer would.
fn seed_facts(db: &mut OakDatabase, name: &str, facts: SuppliedFacts) {
    let package = default_package(db, name).unwrap();
    db.merge_package_facts(package, facts);
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn install_base(library: &Path, version: &str, built: Option<&str>, mtime_seconds: u64) {
    let dir = library.join("base");
    let mut description = DescriptionWriter::new()
        .package("base")
        .version(version)
        .field("Priority", "base");
    if let Some(built) = built {
        description = description.built(built);
    }
    description.write_installed(&dir);
    set_description_mtime(&dir, mtime_seconds);
}

/// Adding a dependency invalidates context facts without changing existing
/// package installs.
async fn install_dependency(state: &mut GlobalState<TestHandlers>, library: &Path) {
    install_package(library, "dep", 1_000, false);
    state
        .handle_event_to_quiescence(did_change_watched_file(
            &library.join("dep"),
            FileChangeType::CREATED,
        ))
        .await;
}

/// After a context change, stored stubs and lazy data names are not requested
/// again, so failing reads can't remove them. Only export names are refreshed.
#[tokio::test]
async fn test_context_change_keeps_install_facts_when_their_reads_would_fail() {
    let _aux = init_aux_for_test();
    let (lib, mut db) =
        library_with_patterns(&[("base", false), ("patempty", true), ("patobj", true)], &[
            "patempty", "patobj",
        ]);
    let stubs = stub_directory();
    seed_facts(&mut db, "base", SuppliedFacts {
        generated: Some(stubs.path()),
        export_names: Some(names(&["+"])),
        ..Default::default()
    });
    seed_facts(&mut db, "patempty", SuppliedFacts {
        lazy_data: Some(Vec::new()),
        export_names: Some(names(&["old"])),
        ..Default::default()
    });
    seed_facts(&mut db, "patobj", SuppliedFacts {
        lazy_data: Some(names(&["obj"])),
        export_names: Some(names(&["old"])),
        ..Default::default()
    });
    let base = default_package(&db, "base").unwrap();
    let [stub] = base.files(&db)[..] else {
        panic!("expected one generated base file");
    };
    let stub_path = stub.path(&db).clone();

    // Any unexpected request for retained stubs or lazy data will fail.
    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", NEW_STUB_TEXT)])
            .with_stub_failure()
            .with_failure("patempty")
            .with_failure("patobj")
            .with_export_names("base", &["+", "sum"])
            .with_export_names("patempty", &["new"])
            .with_export_names("patobj", &["new"]),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;
    assert!(sidecar.calls().lock().unwrap().is_empty());

    install_dependency(&mut state, lib.path()).await;

    assert_eq!(requested_facts(&state, &sidecar), vec![vec![
        (String::from("base"), vec!["exports"]),
        (String::from("patempty"), vec!["exports"]),
        (String::from("patobj"), vec!["exports"]),
    ]]);

    let db = state.world().db();
    assert_eq!(base.files(db), &[stub]);
    assert_eq!(db.file_by_path(&stub_path), Some(stub));
    assert_eq!(stub.package(db), Some(base));
    assert_eq!(stub.source_text(db), STUB_TEXT);
    assert_eq!(export_names(&state, "base"), Some(names(&["+", "sum"])));

    let patempty = package(&state, "patempty");
    assert_eq!(patempty.stored_lazy_data(db), Some(&[][..]));
    assert_eq!(export_names(&state, "patempty"), Some(names(&["new"])));

    let patobj = package(&state, "patobj");
    assert_eq!(patobj.stored_lazy_data(db), Some(&names(&["obj"])[..]));
    assert_eq!(export_names(&state, "patobj"), Some(names(&["new"])));

    for name in ["base", "patempty", "patobj"] {
        let package = package(&state, name);
        assert_eq!(
            package.facts_revision(db),
            Some(package.description_revision(db))
        );
        assert_eq!(package.facts_failed_revision(db), None);
        assert!(!may_change(&state, name));
    }
}

/// A partial answer settles the attempt without retrying the failed reads
/// until the next context change, which requests the missing facts.
#[tokio::test]
async fn test_missing_install_facts_are_requested_at_next_context_change() {
    let _aux = init_aux_for_test();
    let (lib, db) = library_with_patterns(&[("base", false), ("patdata", true)], &["patdata"]);
    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", STUB_TEXT)])
            .with_stub_failure()
            .with_failure("patdata")
            .with_lazy_data("patdata", &["obj"])
            .with_export_names("base", &["+"])
            .with_export_names("patdata", &["f"]),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;

    let db = state.world().db();
    let base = package(&state, "base");
    let patdata = package(&state, "patdata");
    assert!(base.files(db).is_empty());
    assert_eq!(export_names(&state, "base"), Some(names(&["+"])));
    assert_eq!(patdata.stored_lazy_data(db), None);
    assert_eq!(export_names(&state, "patdata"), Some(names(&["f"])));
    for name in ["base", "patdata"] {
        let package = package(&state, name);
        assert_eq!(
            package.facts_revision(db),
            Some(package.description_revision(db))
        );
        assert!(!may_change(&state, name));
    }

    // Recovery alone doesn't trigger a retry.
    sidecar.set_stub_failure(false);
    sidecar.set_lazy_data_failure("patdata", false);
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "b.R"))
        .await;
    assert_eq!(requested_facts(&state, &sidecar).len(), 1);

    install_dependency(&mut state, lib.path()).await;

    let all = vec![
        (String::from("base"), vec!["stubs", "exports"]),
        (String::from("patdata"), vec!["lazy_data", "exports"]),
    ];
    assert_eq!(requested_facts(&state, &sidecar), vec![all.clone(), all]);

    let db = state.world().db();
    let [stub] = base.files(db)[..] else {
        panic!("expected one generated base file");
    };
    assert_eq!(stub.package(db), Some(base));
    assert_eq!(stub.source_text(db), STUB_TEXT);
    assert_eq!(patdata.stored_lazy_data(db), Some(&names(&["obj"])[..]));
    assert!(!may_change(&state, "base"));
    assert!(!may_change(&state, "patdata"));
}

/// An upgrade clears the old build's stubs and lazy data names when the
/// library listing observes it, before the sidecar answers. An open stub
/// stays visible, detached from `base`. An answer with only export names
/// settles both packages without install facts.
#[tokio::test]
async fn test_upgrade_clears_install_facts_before_batch_answers() {
    let _aux = init_aux_for_test();
    let (lib, mut db) = library_with_patterns(&[("base", false), ("patdata", true)], &["patdata"]);
    let stubs = stub_directory();
    seed_facts(&mut db, "base", SuppliedFacts {
        generated: Some(stubs.path()),
        export_names: Some(names(&["+"])),
        ..Default::default()
    });
    seed_facts(&mut db, "patdata", SuppliedFacts {
        lazy_data: Some(names(&["old"])),
        export_names: Some(names(&["old"])),
        ..Default::default()
    });
    let base = default_package(&db, "base").unwrap();
    let patdata = default_package(&db, "patdata").unwrap();
    let [stub] = base.files(&db)[..] else {
        panic!("expected one generated base file");
    };
    let stub_path = stub.path(&db).clone();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar = Arc::new(
        TestSidecarHandler::gated(gate, vec![("primitives.R", NEW_STUB_TEXT)])
            .with_stub_failure()
            .with_failure("patdata")
            .with_export_names("base", &["+", "sum"])
            .with_export_names("patdata", &["new"]),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let stub_std_path = stub_path.as_path().unwrap().as_std_path().to_path_buf();
    state
        .handle_event_to_quiescence(did_open(&stub_std_path, STUB_TEXT))
        .await;
    assert!(sidecar.calls().lock().unwrap().is_empty());

    install_base(lib.path(), "0.0.1", Some("new"), 2_000);
    install_package(lib.path(), "patdata", 2_000, true);
    std::fs::write(
        lib.path().join("patdata").join("NAMESPACE"),
        "exportPattern(\"^[[:alpha:]]+\")\n",
    )
    .unwrap();
    rescan(
        &mut state,
        &lib.path().join("base"),
        FileChangeType::CHANGED,
    )
    .await;
    wait_entered(&entered_rx);

    let db = state.world().db();
    assert!(base.files(db).is_empty());
    assert_eq!(stub.package(db), None);
    assert_eq!(db.file_by_path(&stub_path), Some(stub));
    assert!(db.orphan_root().files(db).contains(&stub));
    assert_eq!(stub.source_text(db), STUB_TEXT);
    assert_eq!(patdata.stored_lazy_data(db), None);
    assert!(may_change(&state, "base"));
    assert!(may_change(&state, "patdata"));

    drop(release);
    state.pump_sidecar_to_quiescence().await;

    assert_eq!(requested_facts(&state, &sidecar), vec![vec![
        (String::from("base"), vec!["stubs", "exports"]),
        (String::from("patdata"), vec!["lazy_data", "exports"]),
    ]]);
    let db = state.world().db();
    assert!(base.files(db).is_empty());
    assert!(db.orphan_root().files(db).contains(&stub));
    assert_eq!(export_names(&state, "base"), Some(names(&["+", "sum"])));
    assert_eq!(patdata.stored_lazy_data(db), None);
    assert_eq!(export_names(&state, "patdata"), Some(names(&["new"])));
    for package in [base, patdata] {
        assert_eq!(
            package.facts_revision(db),
            Some(package.description_revision(db))
        );
    }
    assert!(!may_change(&state, "base"));
    assert!(!may_change(&state, "patdata"));
}

#[derive(Clone, Copy, Debug)]
enum InstallChange {
    /// New `Version:` and `Built:`, and every requested read fails.
    TotalFailure,
    /// New `Version:` without `Built:`, so no stub cache key exists.
    MissingBuilt,
    /// New `Version:` and `Built:`, with no sidecar handler.
    NoHandler,
    /// Only the `DESCRIPTION` mtime changes. The listing can't tell this from
    /// a new build, so the stubs are cleared and requested again.
    Touch,
}

/// Install changes discard stored stubs and lazy data names even when
/// replacement facts cannot be obtained.
#[tokio::test]
async fn test_install_change_leaves_no_old_install_facts() {
    let _aux = init_aux_for_test();
    for change in [
        InstallChange::TotalFailure,
        InstallChange::MissingBuilt,
        InstallChange::NoHandler,
        InstallChange::Touch,
    ] {
        let (lib, mut db) = library(&[("base", false), ("withdata", true)]);
        let stubs = stub_directory();
        seed_facts(&mut db, "base", SuppliedFacts {
            generated: Some(stubs.path()),
            export_names: Some(names(&["+"])),
            ..Default::default()
        });
        seed_facts(&mut db, "withdata", SuppliedFacts {
            lazy_data: Some(names(&["old"])),
            ..Default::default()
        });
        let base = default_package(&db, "base").unwrap();
        let withdata = default_package(&db, "withdata").unwrap();
        let [stub] = base.files(&db)[..] else {
            panic!("expected one generated base file");
        };
        let old_revision = base.description_revision(&db);

        let mut sidecar = TestSidecarHandler::new(vec![("primitives.R", NEW_STUB_TEXT)])
            .with_stub_failure()
            .with_failure("withdata");
        if !matches!(change, InstallChange::TotalFailure) {
            sidecar = sidecar.with_export_names("base", &["+"]);
        }
        let sidecar = Arc::new(sidecar);
        let mut state = match change {
            InstallChange::NoHandler => GlobalState::from_parts(
                TestHandlers,
                test_client(),
                world_with_source_fetching(db),
                LspState::new()
                    .with_source_scheduler(SourceScheduler::new_with_config_resolved(None))
                    .with_sidecar_scheduler(SidecarScheduler::new(None)),
            ),
            _ => sidecar_state(db, Arc::clone(&sidecar)),
        };
        let scratch = tempfile::tempdir().unwrap();
        state
            .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
            .await;

        match change {
            InstallChange::TotalFailure | InstallChange::NoHandler => {
                install_base(lib.path(), "0.0.1", Some("new"), 2_000)
            },
            InstallChange::MissingBuilt => install_base(lib.path(), "0.0.1", None, 2_000),
            InstallChange::Touch => set_description_mtime(&lib.path().join("base"), 2_000),
        }
        install_package(lib.path(), "withdata", 2_000, true);
        state
            .handle_event_to_quiescence(did_change_watched_file(
                &lib.path().join("base"),
                FileChangeType::CHANGED,
            ))
            .await;

        let db = state.world().db();
        let new_revision = base.description_revision(db);
        assert_ne!(new_revision, old_revision);
        assert!(base.files(db).is_empty());
        assert_eq!(stub.package(db), None);
        assert_eq!(withdata.stored_lazy_data(db), None);
        assert!(!may_change(&state, "base"));
        assert!(!may_change(&state, "withdata"));

        let withdata_revision = withdata.description_revision(db);
        let requested = requested_facts(&state, &sidecar);
        match change {
            InstallChange::TotalFailure => {
                assert_eq!(requested, vec![vec![
                    (String::from("base"), vec!["stubs", "exports"]),
                    (String::from("withdata"), vec!["lazy_data"]),
                ]]);
                assert_eq!(base.facts_revision(db), None);
                assert_eq!(base.facts_failed_revision(db), Some(new_revision));
                assert_eq!(base.export_names(db), None);
            },
            InstallChange::MissingBuilt => {
                assert_eq!(base.built(db), None);
                assert_eq!(requested, vec![vec![
                    (String::from("base"), vec!["exports"]),
                    (String::from("withdata"), vec!["lazy_data"]),
                ]]);
                assert_eq!(base.facts_revision(db), Some(new_revision));
                assert_eq!(export_names(&state, "base"), Some(names(&["+"])));
            },
            InstallChange::NoHandler => {
                assert_eq!(base.facts_revision(db), None);
                assert_eq!(base.facts_failed_revision(db), None);
                assert_eq!(withdata.facts_revision(db), None);
                assert_eq!(withdata.facts_failed_revision(db), None);
                continue;
            },
            InstallChange::Touch => {
                assert_eq!(base.version(db).as_deref(), Some("0.0.0"));
                assert_eq!(base.built(db), Some(String::from("dummy")));
                assert_eq!(requested, vec![vec![
                    (String::from("base"), vec!["stubs", "exports"]),
                    (String::from("withdata"), vec!["lazy_data"]),
                ]]);
                assert_eq!(base.facts_revision(db), Some(new_revision));
                assert_eq!(export_names(&state, "base"), Some(names(&["+"])));
            },
        }
        assert_eq!(withdata.facts_failed_revision(db), Some(withdata_revision));
    }
}

/// `withdata` needs no sidecar request because its lazy data is known and it
/// has no export pattern. It settles and clears stale export names even
/// while another package's batch is in flight.
#[tokio::test]
async fn test_known_lazy_data_settles_without_request_during_batch() {
    let _aux = init_aux_for_test();
    let (lib, mut db) = library(&[("other", true), ("withdata", true)]);
    let withdata = default_package(&db, "withdata").unwrap();
    withdata.set_lazy_data(&mut db, names(&["obj"]));
    withdata.set_export_names(&mut db, Some(names(&["stale"])));
    assert_eq!(withdata.facts_revision(&db), None);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar =
        Arc::new(TestSidecarHandler::gated(gate, vec![]).with_lazy_data("other", &["thing"]));
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_once(open_scratch(scratch.path(), "a.R"))
        .await;
    wait_entered(&entered_rx);

    let assert_settled_without_request = |state: &GlobalState<TestHandlers>| {
        let db = state.world().db();
        assert_eq!(withdata.stored_lazy_data(db), Some(&names(&["obj"])[..]));
        assert_eq!(withdata.export_names(db), None);
        assert_eq!(
            withdata.facts_revision(db),
            Some(withdata.description_revision(db))
        );
        assert!(!may_change(state, "withdata"));
        assert!(may_change(state, "other"));
        assert!(state.lsp_state().sidecar_scheduler.has_pending());
        assert_eq!(requested_facts(state, &sidecar), vec![vec![(
            String::from("other"),
            vec!["lazy_data"]
        )]]);
    };
    assert_settled_without_request(&state);

    // A `NAMESPACE` change invalidates coverage but retains lazy data names,
    // so `withdata` can settle again without waiting for the gated batch.
    let generation = withdata.facts_generation(state.world().db());
    let dir = lib.path().join("withdata");
    std::fs::write(dir.join("NAMESPACE"), "export(obj)\n").unwrap();
    rescan(&mut state, &dir, FileChangeType::CHANGED).await;
    assert_eq!(
        withdata.facts_generation(state.world().db()),
        generation + 1
    );
    assert_settled_without_request(&state);

    drop(release);
    state.pump_sidecar_to_quiescence().await;
    assert_eq!(requested_facts(&state, &sidecar), vec![vec![(
        String::from("other"),
        vec!["lazy_data"]
    )]]);
    let db = state.world().db();
    assert_eq!(package(&state, "other").lazy_data(db), ["thing"]);
    assert_eq!(withdata.stored_lazy_data(db), Some(&names(&["obj"])[..]));
    assert!(!may_change(&state, "other"));
    assert!(!may_change(&state, "withdata"));
}

/// If the context changes while an upgraded install's batch is in flight,
/// discard both successful and failed answers from that batch. Only the
/// replacement batch may attach stubs or settle the package.
#[tokio::test]
async fn test_context_change_after_upgrade_drops_old_batch() {
    let _aux = init_aux_for_test();
    for fails in [false, true] {
        let (lib, mut db) = library(&[("base", false)]);
        let stubs = stub_directory();
        seed_facts(&mut db, "base", SuppliedFacts {
            generated: Some(stubs.path()),
            export_names: Some(names(&["+"])),
            ..Default::default()
        });
        let base = default_package(&db, "base").unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (gate, release) = gate(entered_tx);
        let mut sidecar = TestSidecarHandler::gated(gate, vec![("primitives.R", NEW_STUB_TEXT)]);
        if fails {
            sidecar = sidecar.with_stub_failure();
        } else {
            sidecar = sidecar.with_export_names("base", &["+"]);
        }
        let sidecar = Arc::new(sidecar);
        let mut state = sidecar_state(db, Arc::clone(&sidecar));

        install_base(lib.path(), "0.0.1", Some("new"), 2_000);
        rescan(
            &mut state,
            &lib.path().join("base"),
            FileChangeType::CHANGED,
        )
        .await;
        wait_entered(&entered_rx);
        let new_revision = revision(&state, "base");

        let generation = base.facts_generation(state.world().db());
        install_package(lib.path(), "dep", 1_000, false);
        rescan(&mut state, &lib.path().join("dep"), FileChangeType::CREATED).await;
        assert_eq!(base.facts_generation(state.world().db()), generation + 1);

        release.send(()).unwrap();
        finish_batch(&mut state).await;

        let db = state.world().db();
        assert!(base.files(db).is_empty());
        assert_eq!(base.facts_revision(db), None);
        assert_eq!(base.facts_failed_revision(db), None);
        assert!(may_change(&state, "base"));

        wait_entered(&entered_rx);
        assert_eq!(batches(&state, &sidecar), vec![
            vec![(String::from("base"), new_revision)],
            vec![(String::from("base"), new_revision)],
        ]);

        sidecar.set_stub_failure(false);
        sidecar.set_export_names("base", &["+", "sum"]);
        drop(release);
        state.pump_sidecar_to_quiescence().await;

        let db = state.world().db();
        let [stub] = base.files(db)[..] else {
            panic!("expected one generated base file");
        };
        assert_eq!(stub.source_text(db), NEW_STUB_TEXT);
        assert_eq!(export_names(&state, "base"), Some(names(&["+", "sum"])));
        assert_eq!(base.facts_revision(db), Some(new_revision));
        assert!(!may_change(&state, "base"));
    }
}

/// Reinstalling after removal at the same `DESCRIPTION` mtime reuses the same
/// `Package`, but its stored facts are gone and must be requested again.
#[tokio::test]
async fn test_revived_package_requests_install_facts_again() {
    let _aux = init_aux_for_test();
    let (lib, mut db) = library(&[("base", false)]);
    let stubs = stub_directory();
    seed_facts(&mut db, "base", SuppliedFacts {
        generated: Some(stubs.path()),
        export_names: Some(names(&["+"])),
        ..Default::default()
    });
    let base = default_package(&db, "base").unwrap();
    let old_revision = base.description_revision(&db);
    let [old_stub] = base.files(&db)[..] else {
        panic!("expected one generated base file");
    };

    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", NEW_STUB_TEXT)])
            .with_export_names("base", &["+", "sum"]),
    );
    let mut state = sidecar_state(db, Arc::clone(&sidecar));
    let scratch = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(open_scratch(scratch.path(), "a.R"))
        .await;
    assert!(sidecar.calls().lock().unwrap().is_empty());

    let dir = lib.path().join("base");
    std::fs::remove_dir_all(&dir).unwrap();
    state
        .handle_event_to_quiescence(did_change_watched_file(&dir, FileChangeType::DELETED))
        .await;
    assert!(default_package(state.world().db(), "base").is_none());

    install_package(lib.path(), "base", 1_000, false);
    state
        .handle_event_to_quiescence(did_change_watched_file(&dir, FileChangeType::CREATED))
        .await;
    assert_eq!(package(&state, "base"), base);
    assert_eq!(revision(&state, "base"), old_revision);

    assert_eq!(requested_facts(&state, &sidecar), vec![vec![(
        String::from("base"),
        vec!["stubs", "exports"]
    )]]);
    let db = state.world().db();
    let [stub] = base.files(db)[..] else {
        panic!("expected one generated base file");
    };
    assert_eq!(stub.source_text(db), NEW_STUB_TEXT);
    assert_eq!(old_stub.package(db), None);
    assert_eq!(export_names(&state, "base"), Some(names(&["+", "sum"])));
    assert_eq!(base.facts_revision(db), Some(old_revision));
}

/// Workspace-adopted packages have no installed `INDEX` revision, even while
/// a library still lists them. Neither the name `base` nor an export pattern
/// in `namespace_override` should trigger another sidecar request. Both
/// packages settle without one.
#[tokio::test]
async fn test_adopted_packages_settle_without_request_while_library_holds_them() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let lib = workspace.path().join("lib");
    install_package(&lib, "base", 1_000, false);
    install_package(&lib, "synthetic", 1_000, false);
    let mut db = OakDatabase::new();
    db.set_library_paths(std::slice::from_ref(&lib));
    let synthetic = default_package(&db, "synthetic").unwrap();
    synthetic
        .set_namespace_override(&mut db)
        .to(Some(Namespace::parse("exportPattern(foo)\n").unwrap()));

    let sidecar = Arc::new(
        TestSidecarHandler::new(vec![("primitives.R", STUB_TEXT)])
            .with_export_names("base", &["+"])
            .with_export_names("synthetic", &["foo"]),
    );
    let client = TestClient::new(&[(OAK_SOURCE_FETCHING_ENABLED_SETTING, json!(false))]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new_with_config_resolved(None))
            .with_sidecar_scheduler(SidecarScheduler::new(Some(
                Arc::clone(&sidecar) as Arc<dyn SidecarHandler>
            )))
            .with_environment_scheduler(fixed_environments(&[&lib])),
    );
    let (event, _response_rx) = initialize(workspace.path());
    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let base = package(&state, "base");
    let db = state.world().db();
    assert_eq!(base.files(db).len(), 1);
    assert_eq!(export_names(&state, "synthetic"), Some(names(&["foo"])));
    let requested = vec![vec![
        (String::from("base"), vec!["stubs", "exports"]),
        (String::from("synthetic"), vec!["exports"]),
    ]];
    assert_eq!(requested_facts(&state, &sidecar), requested);

    for name in ["base", "synthetic"] {
        let dir = lib.join(name);
        std::fs::remove_dir_all(dir.join("Meta")).unwrap();
        DescriptionWriter::new()
            .package(name)
            .version("0.0.0")
            .write(&dir);
        std::fs::create_dir_all(dir.join("R")).unwrap();
        std::fs::write(dir.join("R").join("a.R"), "a <- 1\n").unwrap();
    }
    // A `DESCRIPTION` event below a library entry rescans only the workspace,
    // so the library still lists both packages afterwards.
    state
        .handle_event_to_quiescence(did_change_watched_file(
            &lib.join("base").join("DESCRIPTION"),
            FileChangeType::CHANGED,
        ))
        .await;

    assert_eq!(requested_facts(&state, &sidecar), requested);
    assert!(!state.lsp_state().sidecar_scheduler.has_pending());
    let db = state.world().db();
    for package in [base, synthetic] {
        assert_eq!(package.index_revision(db), None);
        assert!(package.is_installed(db));
        assert!(package.generated_files(db).is_empty());
        assert_eq!(package.export_names(db), None);
        assert_eq!(
            package.facts_revision(db),
            Some(package.description_revision(db))
        );
        assert!(!package.is_pending(db));
    }
}

/// A pin edit that changes the home's build during a batch makes its result
/// stale, even though the libraries are unchanged. The facts are dropped and
/// requested again for the new build.
#[tokio::test]
async fn test_completion_for_another_build_is_dropped_and_requested_again() {
    let _aux = init_aux_for_test();
    let lib = tempfile::tempdir().unwrap();
    install_package(lib.path(), "patpkg", 1_000, false);
    std::fs::write(
        lib.path().join("patpkg").join("NAMESPACE"),
        "exportPattern(\"^[[:alpha:]]+\")\n",
    )
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    write_renv_lock(workspace.path(), "4.5.2");

    let resolver = Arc::new(TestEnvironmentResolver::new([(
        EnvironmentRequest::Directory(workspace.path().to_path_buf()),
        EnvironmentBehavior::Success(vec![lib.path().to_path_buf()]),
    )]));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate, release) = gate(entered_tx);
    let sidecar =
        Arc::new(TestSidecarHandler::gated(gate, vec![]).with_export_names("patpkg", &["old"]));
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new()
            .with_source_scheduler(SourceScheduler::new_with_config_resolved(None))
            .with_sidecar_scheduler(SidecarScheduler::new(Some(
                Arc::clone(&sidecar) as Arc<dyn SidecarHandler>
            )))
            .with_environment_scheduler(pinned_environments(&resolver)),
    );

    state
        .handle_event_once(did_change_workspace_folders(workspace.path()))
        .await;
    handle_environment_resolution(&mut state).await;
    wait_entered(&entered_rx);
    let db = state.world().db();
    let environment = db.workspace_environments().environments(db)[0];
    let patpkg = environment.package_by_name(db, "patpkg").unwrap();

    write_renv_lock(workspace.path(), "4.3.3");
    state
        .handle_event_once(did_change_watched_file(
            &workspace.path().join("renv.lock"),
            FileChangeType::CHANGED,
        ))
        .await;
    handle_environment_resolution(&mut state).await;
    assert_eq!(
        patpkg.r_build(state.world().db()),
        Some(&RBuild::new(R_4_3))
    );

    release.send(()).unwrap();
    finish_batch(&mut state).await;
    assert_eq!(patpkg.export_names(state.world().db()), None);

    wait_entered(&entered_rx);
    sidecar.set_export_names("patpkg", &["new"]);
    drop(release);
    state.pump_sidecar_to_quiescence().await;

    let db = state.world().db();
    assert_eq!(patpkg.export_names(db).unwrap(), ["new"]);
    let builds: Vec<Vec<Option<RBuild>>> = sidecar
        .calls()
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .packages()
                .iter()
                .map(|package| package.build().cloned())
                .collect()
        })
        .collect();
    assert_eq!(builds, vec![vec![Some(RBuild::new(R_4_5))], vec![Some(
        RBuild::new(R_4_3)
    )]]);
}

/// Handle events up to and including the next environment resolution, then
/// the refresh it makes due, without waiting for the sidecar batch.
async fn handle_environment_resolution(state: &mut GlobalState<TestHandlers>) {
    let resolved = state
        .take_event(|event| matches!(event, Event::Core(CoreEvent::EnvironmentResolved(_))))
        .await;
    state.handle_event_once(resolved).await;
    state.pump_scans_to_quiescence().await;
}
