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
use oak_db::SourceDb;
use oak_package_metadata::namespace::Namespace;
use oak_scan::DbScan;
use oak_scan::SuppliedFacts;
use salsa::Setter;
use serde_json::json;
use tower_lsp_server::ls_types::FileChangeType;

use super::sidecar_handler::install_package;
use super::sidecar_handler::sidecar_state;
use super::sidecar_handler::TestSidecarHandler;
use super::source_handler::gate;
use super::source_handler::TestBehavior;
use super::source_handler::TestSourceHandler;
use super::utils::did_change_watched_file;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialized;
use super::utils::world_with_source_fetching;
use super::utils::DescriptionWriter;
use super::utils::TestClient;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_SETTING;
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
