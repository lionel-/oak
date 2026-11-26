use std::fs;
use std::path::Path;
use std::sync::Arc;

use oak_db::DbInputs;
use oak_db::OakDatabase;
use oak_lsp::backend::LspResponse;
use oak_lsp::backend::RequestResponse;
use oak_lsp::environments::EnvironmentRequest;
use oak_lsp::environments::EnvironmentScheduler;
use oak_lsp::environments::unresolved_database;
use oak_lsp::harness::LspHarness;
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
use tower_lsp_server::ls_types::CompletionResponse;
use tower_lsp_server::ls_types::Position;

use super::Oak;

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
        Oak,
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
#[ignore = "requires Oak's unknown-symbol diagnostic: the legacy check skips hosts without session scopes"]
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
    let mut session = LspHarness::new(db).start_with_handlers(Oak, &[]).await;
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

fn write_package(library: &Path, name: &str, export: &str) {
    let package = library.join(name);
    DescriptionWriter::new()
        .package(name)
        .version("1.0.0")
        .write_installed(&package);
    NamespaceWriter::new().export(export).write(&package);
}
