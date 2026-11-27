use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_lsp::backend::LspMessage;
use oak_lsp::backend::LspRequest;
use oak_lsp::backend::LspResponse;
use oak_lsp::backend::RequestResponse;
use oak_lsp::environments::EnvironmentRequest;
use oak_lsp::environments::EnvironmentScheduler;
use oak_lsp::environments::unresolved_database;
use oak_lsp::harness::LspHarness;
use oak_lsp::main_loop::Event;
use oak_lsp::main_loop::GlobalState;
use oak_lsp::main_loop::LspState;
use oak_lsp::main_loop::init_aux_for_test;
use oak_lsp::state::WorldState;
use oak_lsp::tests::environment_resolver::TestBehavior;
use oak_lsp::tests::environment_resolver::TestEnvironmentResolver;
use oak_lsp::tests::utils::DescriptionWriter;
use oak_lsp::tests::utils::NamespaceWriter;
use oak_lsp::tests::utils::completion;
use oak_lsp::tests::utils::did_open;
use oak_lsp::tests::utils::initialize_without_configuration;
use oak_lsp::tests::utils::test_client;
use oak_scan::DbScan;
use serde_json::json;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::watch;
use tokio::time::timeout;
use tower_lsp_server::ls_types::CompletionResponse;
use tower_lsp_server::ls_types::Position;

use super::Oak;
use super::help::HelpHost;
use super::help_jobs::HelpEvent;

#[tokio::test]
async fn test_namespace_completion_uses_documents_environment() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let default_lib = tempfile::tempdir().unwrap();
    let project_lib = tempfile::tempdir().unwrap();
    write_package(default_lib.path(), "envfixture", "default_export");
    write_package(project_lib.path(), "envfixture", "project_export");
    let resolver = TestEnvironmentResolver::new([
        (
            EnvironmentRequest::Default,
            TestBehavior::Success(vec![default_lib.path().into()]),
        ),
        (
            EnvironmentRequest::Directory(workspace.path().into()),
            TestBehavior::Success(vec![project_lib.path().into()]),
        ),
    ]);
    let mut state = GlobalState::from_parts(
        Oak::default(),
        test_client(),
        WorldState::with_db(unresolved_database()),
        LspState::new()
            .with_environment_scheduler(EnvironmentScheduler::with_resolver(Arc::new(resolver))),
    );
    let code = "envfixture::";
    let project_script = workspace.path().join("script.R");
    fs::write(&project_script, code).unwrap();
    let (event, _response) = initialize_without_configuration(workspace.path(), None);
    state.handle_event_to_quiescence(event).await;
    for (path, expected) in [
        (project_script, "project_export"),
        (outside.path().join("script.R"), "default_export"),
    ] {
        state
            .handle_event_to_quiescence(did_open(&path, code))
            .await;
        let (event, mut reply) = completion(&path, Position::new(0, code.len() as u32));
        state.handle_event_to_quiescence(event).await;
        let Some(RequestResponse::Result(Ok(LspResponse::Completion(Some(
            CompletionResponse::List(list),
        ))))) = reply.recv().await
        else {
            panic!("Expected a completion list")
        };
        let labels: Vec<_> = list.items.into_iter().map(|item| item.label).collect();
        assert_eq!(labels, [expected]);
        assert!(!list.is_incomplete);
    }
}

#[tokio::test]
async fn test_resolved_library_enables_semantic_diagnostics() {
    let library = tempfile::tempdir().unwrap();
    write_package(library.path(), "envfixture", "known");
    write_package(library.path(), "base", "mean");
    let mut db = OakDatabase::new();
    db.set_library_paths(&[library.path().to_owned()]);
    let base = db
        .default_environment()
        .package_by_name(&db, "base")
        .unwrap();
    base.set_export_names(&mut db, Some(vec![String::from("mean")]));
    let mut session = LspHarness::new(db)
        .start_with_handlers(Oak::default(), &[])
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script.R");
    session.send_did_open(&path, "x <- 1\nmean(x)\nenvfixture::known\nunknown_name\n");
    let diagnostics = session.wait_for_accepted_diagnostics(&path, 0).await;
    let messages: Vec<_> = diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect();
    assert_eq!(messages, ["No symbol named 'unknown_name' in scope."]);
    session.settle().await;
}

#[tokio::test]
async fn test_hover_before_prefetch_admission_gets_the_last_slot() {
    const BUILT: &str = "R 4.5.0";
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    for package in ["busy", "speculative", "wanted"] {
        let package_dir = library.join(package);
        DescriptionWriter::new()
            .package(package)
            .version("1.0.0")
            .built(BUILT)
            .write_installed(&package_dir);
        NamespaceWriter::new().export("topic").write(&package_dir);
        fs::create_dir_all(package_dir.join("help")).unwrap();
        fs::write(package_dir.join("help/AnIndex"), "topic\ttopic\n").unwrap();
    }
    let job_id = |name: &str| {
        HelpJob::new(
            InstalledPackage::new(library.clone(), name.into(), "1.0.0".into(), BUILT.into())
                .unwrap(),
            vec![library.clone()],
        )
        .id()
    };
    let mut db = OakDatabase::new();
    db.set_library_paths(std::slice::from_ref(&library));
    let cache = HelpCache::open_in(dir.path().join("cache")).unwrap();
    let help = HelpHost::new(cache, Some(dir.path().join("missing-r")));
    let workers = help.workers().unwrap();
    let mut session = LspHarness::new(db)
        .start_with_handlers(Oak { help }, &[])
        .await;
    let (events, mut receiver) = unbounded_channel();
    let (_stop, stopping) = watch::channel(false);
    workers.connect(&events, stopping);
    let busy = dir.path().join("busy.R");
    let wanted = dir.path().join("wanted.R");
    session.send_did_open(&busy, "busy::topic()\n");
    session.send_did_open(&wanted, "wanted::topic()\n");
    session.settle().await;
    let hover = |path: &Path, character| {
        let params = serde_json::from_value(json!({
            "textDocument": { "uri": url::Url::from_file_path(path).unwrap().as_str() },
            "position": { "line": 0, "character": character }
        }))
        .unwrap();
        let (send, reply) = unbounded_channel();
        (
            Event::Lsp(LspMessage::Request(LspRequest::Hover(params), send)),
            reply,
        )
    };
    let (busy_hover, _busy_reply) = hover(&busy, 7);
    session.enqueue(busy_hover);
    session.settle().await;
    // Keep the completion out of the main-loop queue so this job holds its slot.
    let finished = timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap();
    assert!(
        matches!(finished, Some(Event::Host(HelpEvent::Finished(id, false))) if id == job_id("busy"))
    );

    session.send_did_open(&dir.path().join("speculative.R"), "library(speculative)\n");
    session.settle().await;
    let admit = receiver.try_recv().unwrap();
    assert!(matches!(admit, Event::Host(HelpEvent::AdmitPrefetch)));
    let (wanted_hover, _wanted_reply) = hover(&wanted, 9);
    session.enqueue(wanted_hover);
    session.enqueue(admit);
    session.settle().await;

    // Hover posted its demand behind admission; admission yielded to it.
    assert!(matches!(
        receiver.try_recv(),
        Ok(Event::Host(HelpEvent::AdmitPrefetch))
    ));
    let finished = timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap();
    assert!(
        matches!(finished, Some(Event::Host(HelpEvent::Finished(id, false))) if id == job_id("wanted"))
    );
    workers.shutdown().await;
    assert!(receiver.try_recv().is_err());
}

fn write_package(library: &Path, name: &str, export: &str) {
    let package = library.join(name);
    DescriptionWriter::new()
        .package(name)
        .version("1.0.0")
        .write_installed(&package);
    NamespaceWriter::new().export(export).write(&package);
}
