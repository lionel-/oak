use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use assert_matches::assert_matches;
use oak_db::OakDatabase;
use oak_scan::DbScan;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::DidOpenTextDocumentParams;
use tower_lsp_server::ls_types::GotoDefinitionParams;
use tower_lsp_server::ls_types::GotoDefinitionResponse;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::SymbolInformation;
use tower_lsp_server::ls_types::SymbolKind;
use tower_lsp_server::ls_types::TextDocumentItem;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::WorkspaceSymbolParams;

use super::source_handler::TestBehavior;
use super::source_handler::TestSourceHandler;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::range;
use super::utils::source_scheduler_for_test;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_sources;
use super::utils::DescriptionWriter;
use super::utils::NamespaceWriter;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::goto_definition::goto_definition;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;
use crate::tests::utils::default_package;
use crate::workspace_symbols::workspace_symbols;

fn search(world: &WorldState, query: &str) -> Vec<SymbolInformation> {
    let params = WorkspaceSymbolParams {
        query: query.to_string(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    workspace_symbols(params, world)
}

fn symbol(name: &str, kind: SymbolKind, uri: &Uri, range: lsp_types::Range) -> SymbolInformation {
    #[allow(deprecated)]
    SymbolInformation {
        name: name.to_string(),
        kind,
        tags: None,
        deprecated: None,
        location: Location::new(uri.clone(), range),
        container_name: None,
    }
}

/// A `didOpen` sent with `wire` verbatim, for URIs `did_open()` can't produce
/// from a path.
fn did_open_wire(wire: &str, contents: &str) -> Event<TestHandlers> {
    Event::Lsp(LspMessage::Notification(
        LspNotification::DidOpenTextDocument(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: wire.parse().unwrap(),
                language_id: String::from("r"),
                version: 0,
                text: contents.to_string(),
            },
        }),
    ))
}

fn file_uri(path: &Path) -> Uri {
    Uri::from_file_path(path).unwrap()
}

#[tokio::test]
async fn test_workspace_symbols_search_workspace_root_files() {
    let _aux = init_aux_for_test();

    let pkg_source = "pkg_main <- function() pkg_helper()\n";
    let handler = Arc::new(TestSourceHandler::new(HashMap::from([(
        String::from("pkg"),
        TestBehavior::Success(vec![
            ("helper.R", "pkg_helper <- function() 1\n"),
            ("main.R", pkg_source),
        ]),
    )])));

    let library = tempfile::tempdir().unwrap();
    DescriptionWriter::new()
        .package("pkg")
        .version("0.0.0")
        .built("dummy")
        .write_installed(&library.path().join("pkg"));
    NamespaceWriter::new()
        .export("pkg_main")
        .write(&library.path().join("pkg"));

    let mut db = OakDatabase::new();
    db.set_library_paths(&[library.path().to_path_buf()]);

    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        world_with_source_fetching(db),
        LspState::new()
            .with_source_scheduler(source_scheduler_for_test(handler))
            .with_environment_scheduler(fixed_environments(&[library.path()])),
    );

    let workspace = tempfile::tempdir().unwrap();
    write_sources(workspace.path(), &[
        ("a.R", "alpha <- function() 1\n"),
        ("b.R", "beta <- 1\npkg::pkg_main()\n"),
    ]);
    let a_path = workspace.path().join("a.R");
    let b_uri = file_uri(&workspace.path().join("b.R"));

    state
        .handle_event_to_quiescence(did_change_workspace_folders(workspace.path()))
        .await;

    // Neither file is open, so result URIs must come from their paths.
    assert_eq!(search(state.world(), ""), vec![
        symbol(
            "alpha",
            SymbolKind::FUNCTION,
            &file_uri(&a_path),
            range((0, 0), (0, 5))
        ),
        symbol("beta", SymbolKind::VARIABLE, &b_uri, range((0, 0), (0, 4))),
    ]);

    // The editor identifies its buffer by the original URI bytes, so results
    // must preserve the percent-encoded `a`. U+00E9 takes two UTF-8 bytes but
    // one UTF-16 unit, so `gamma` starts at byte 11 but column 10 on its line.
    // The non-ASCII text on the preceding line must not shift line numbers.
    let a_wire = format!("{}/%61.R", file_uri(workspace.path()).as_str());
    state
        .handle_event_to_quiescence(did_open_wire(
            &a_wire,
            "# é\ns <- \"é\"; gamma <- function() 2\n",
        ))
        .await;
    let a_uri: Uri = a_wire.parse().unwrap();
    assert_ne!(a_uri, file_uri(&a_path));

    state
        .handle_event_to_quiescence(did_open_wire("untitled:Untitled-1", "untitled_sym <- 1\n"))
        .await;
    let outside = tempfile::tempdir().unwrap();
    state
        .handle_event_to_quiescence(did_open(
            &outside.path().join("outside.R"),
            "outside_sym <- 1\n",
        ))
        .await;

    // Opening fetched package source must not make it a workspace file.
    let pkg_files = default_package(state.world().db(), "pkg")
        .unwrap()
        .files(state.world().db());
    let pkg_file_path = |name: &str| {
        pkg_files
            .iter()
            .map(|file| {
                file.path(state.world().db())
                    .as_path()
                    .unwrap()
                    .as_std_path()
                    .to_path_buf()
            })
            .find(|path| path.ends_with(name))
            .unwrap()
    };
    let pkg_path = pkg_file_path("main.R");
    let helper_path = pkg_file_path("helper.R");
    state
        .handle_event_to_quiescence(did_open(&pkg_path, pkg_source))
        .await;

    let world = state.world();
    assert_eq!(search(world, ""), vec![
        symbol("s", SymbolKind::VARIABLE, &a_uri, range((1, 0), (1, 1))),
        symbol(
            "gamma",
            SymbolKind::FUNCTION,
            &a_uri,
            range((1, 10), (1, 15))
        ),
        symbol("beta", SymbolKind::VARIABLE, &b_uri, range((0, 0), (0, 4))),
    ]);
    assert_eq!(search(world, "GM"), vec![symbol(
        "gamma",
        SymbolKind::FUNCTION,
        &a_uri,
        range((1, 10), (1, 15))
    )]);

    // The opened package source must also retain its package context, so
    // `pkg_helper()` still resolves to its definition in the package's other
    // file. An orphan buffer would see no definition at all.
    let params = GotoDefinitionParams {
        text_document_position_params: lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: file_uri(&pkg_path),
            },
            position: lsp_types::Position::new(0, 25),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    assert_matches!(
        goto_definition(params, world).unwrap(),
        Some(GotoDefinitionResponse::Link(ref links)) => {
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].target_uri, file_uri(&helper_path));
            assert_eq!(links[0].target_selection_range, range((0, 0), (0, 10)));
        }
    );
}
