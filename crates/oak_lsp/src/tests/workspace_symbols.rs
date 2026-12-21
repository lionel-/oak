use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use aether_path::FilePath;
use assert_matches::assert_matches;
use oak_db::OakDatabase;
use oak_scan::DbScan;
use oak_scan::ScanScheduler;
use serde_json::json;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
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
use super::utils::did_change_configuration;
use super::utils::did_change_workspace_folders;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialized;
use super::utils::range;
use super::utils::source_scheduler_for_test;
use super::utils::test_client;
use super::utils::world_with_source_fetching;
use super::utils::write_sources;
use super::utils::DescriptionWriter;
use super::utils::NamespaceWriter;
use super::utils::TestClient;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::backend::RequestResponse;
use crate::config::OAK_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING;
use crate::config::WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_ALIAS;
use crate::goto_definition::goto_definition;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::Workspace;
use crate::state::WorldState;
use crate::tests::fixtures;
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

/// A server with workspace files from `sources` and a client that answers
/// `workspace/configuration` requests from `settings`.
struct SettingsSession {
    state: GlobalState<TestHandlers>,
    client: TestClient,
    workspace: TempDir,
    _response_rx: UnboundedReceiver<RequestResponse<TestHandlers>>,
}

impl SettingsSession {
    async fn start(settings: &[(&str, Value)], sources: &[(&str, &str)]) -> Self {
        let client = TestClient::new(settings).await;
        let mut state = GlobalState::from_parts(
            TestHandlers,
            client.client(),
            world_with_source_fetching(OakDatabase::new()),
            LspState::new().with_environment_scheduler(fixed_environments(&[])),
        );

        let workspace = tempfile::tempdir().unwrap();
        write_sources(workspace.path(), sources);

        let (event, response_rx) = initialize(workspace.path());
        state.handle_event_to_quiescence(event).await;
        state.handle_event_to_quiescence(initialized()).await;

        Self {
            state,
            client,
            workspace,
            _response_rx: response_rx,
        }
    }

    fn uri(&self, name: &str) -> Uri {
        file_uri(&self.workspace.path().join(name))
    }
}

const SECTIONS_SOURCE: &str = "\
# Setup ----
f <- function() {
  # Inside ----
  1
}
## ----chunk-name----
####
# Caf\u{e9} ====
";

#[tokio::test]
async fn test_comment_sections_follow_setting() {
    let _aux = init_aux_for_test();
    let mut session = SettingsSession::start(&[], &[("a.R", SECTIONS_SOURCE)]).await;
    let uri = session.uri("a.R");
    let f = symbol("f", SymbolKind::FUNCTION, &uri, range((1, 0), (1, 1)));

    assert_eq!(search(session.state.world(), ""), vec![f.clone()]);

    session.client.set_setting(
        OAK_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING,
        json!(true),
    );
    session
        .state
        .handle_event_to_quiescence(did_change_configuration())
        .await;

    // Headings inside the function body, knitr chunk headers and untitled
    // headings are excluded.
    let setup = symbol("Setup", SymbolKind::STRING, &uri, range((0, 0), (0, 12)));
    // U+00E9 takes two UTF-8 bytes but one UTF-16 unit, so the heading's
    // range ends at column 11.
    let cafe = symbol(
        "Caf\u{e9}",
        SymbolKind::STRING,
        &uri,
        range((7, 0), (7, 11)),
    );
    assert_eq!(search(session.state.world(), ""), vec![
        f.clone(),
        setup.clone(),
        cafe.clone()
    ]);
    assert_eq!(search(session.state.world(), "CAF"), vec![cafe]);

    session.client.set_setting(
        OAK_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING,
        json!(false),
    );
    session
        .state
        .handle_event_to_quiescence(did_change_configuration())
        .await;
    assert_eq!(search(session.state.world(), ""), vec![f]);
}

#[tokio::test]
async fn test_comment_sections_alias() {
    let _aux = init_aux_for_test();
    let session = SettingsSession::start(
        &[
            (
                OAK_WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_SETTING,
                json!(false),
            ),
            (
                WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_ALIAS,
                json!(true),
            ),
        ],
        &[("a.R", "# Setup ----\nx <- 1\n")],
    )
    .await;
    let uri = session.uri("a.R");

    // The alias overrides its `oak.*` key.
    assert_eq!(search(session.state.world(), ""), vec![
        symbol("x", SymbolKind::VARIABLE, &uri, range((1, 0), (1, 1))),
        symbol("Setup", SymbolKind::STRING, &uri, range((0, 0), (0, 12))),
    ]);
}

#[tokio::test]
async fn test_non_syntactic_names_display_backticked() {
    let _aux = init_aux_for_test();
    let session = SettingsSession::start(&[], &[(
        "a.R",
        "\"my fun\" <- function() 1\n`if` <- 2\n\"plain\" <- 3\n",
    )])
    .await;
    let uri = session.uri("a.R");
    let my_fun = symbol(
        "`my fun`",
        SymbolKind::FUNCTION,
        &uri,
        range((0, 0), (0, 8)),
    );

    assert_eq!(search(session.state.world(), ""), vec![
        my_fun.clone(),
        symbol("`if`", SymbolKind::VARIABLE, &uri, range((1, 0), (1, 4))),
        symbol("plain", SymbolKind::VARIABLE, &uri, range((2, 0), (2, 7))),
    ]);

    // Display backticks are not part of the name matched by the query.
    assert_eq!(search(session.state.world(), "my fun"), vec![my_fun]);
    assert_eq!(search(session.state.world(), "`"), vec![]);
}

/// Pins the symbol count of the pinned dplyr corpus, per top-level folder,
/// so that a change in what the scan or the search includes points at the
/// folders it affects. The `workspace_symbols` bench asserts the total.
#[test]
fn test_workspace_symbol_counts_on_dplyr() {
    let Some(dplyr) = fixtures::dplyr_for_test() else {
        return;
    };

    let mut db = OakDatabase::new();
    let mut scheduler = ScanScheduler::new();
    for request in scheduler.set_workspace_paths(&mut db, std::slice::from_ref(&dplyr)) {
        let completed = request.run();
        scheduler.apply_scan_completed(&mut db, completed);
    }
    let mut world = WorldState::new(db);
    let Some(folder) =
        FilePath::from_path_buf(dplyr.clone()).and_then(|path| path.as_file().cloned())
    else {
        panic!("The dplyr checkout is not under an absolute path");
    };
    world.workspace = Workspace {
        folders: vec![folder],
    };

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for symbol in search(&world, "") {
        let path = symbol.location.uri.to_file_path().unwrap();
        let Ok(relative) = path.strip_prefix(&dplyr) else {
            panic!("Symbol outside the corpus: {}", path.display());
        };
        let folder = relative.components().next().unwrap();
        *counts
            .entry(folder.as_os_str().to_string_lossy().into_owned())
            .or_default() += 1;
    }

    // Each `archive/<version>/` holds an old project snapshot with its own
    // `.Rprofile` and `packrat/init.R`. The `local()` block in `init.R`
    // keeps its definitions out of the workspace symbol list.
    assert_eq!(
        counts,
        BTreeMap::from([
            ("R".to_string(), 874),
            ("data-raw".to_string(), 25),
            ("inst".to_string(), 10),
            ("revdep".to_string(), 33),
            ("tests".to_string(), 696),
        ])
    );
}
