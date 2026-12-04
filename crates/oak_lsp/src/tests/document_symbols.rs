//! Tests `textDocument/documentSymbol` through the main loop, covering
//! response shapes, position encoding, `includeAssignmentsInBlocks` and
//! caching. Outline contents are covered by `oak_db`'s `File::outline()`
//! tests and the comparison tests in `document_symbols_parity`.

use std::path::Path;
use std::path::PathBuf;

use oak_db::OakDatabase;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::DocumentSymbol;
use tower_lsp_server::ls_types::DocumentSymbolResponse;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::SymbolInformation;
use tower_lsp_server::ls_types::SymbolKind;
use tower_lsp_server::ls_types::Uri;

use super::utils::did_change_configuration;
use super::utils::did_open;
use super::utils::document_symbol;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialize_with_hierarchical_document_symbols;
use super::utils::initialized;
use super::utils::range;
use super::utils::world_with_source_fetching;
use super::utils::QueryExecutions;
use super::utils::TestClient;
use crate::backend::LspResponse;
use crate::backend::RequestResponse;
use crate::config::OAK_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;

/// U+00E9 takes two UTF-8 bytes but one UTF-16 unit. With zero-based offsets,
/// `g` starts at byte 11 but UTF-16 column 10 on line 1, and the heading on
/// line 0 ends at UTF-16 column 11.
const SOURCE: &str = "\
# Caf\u{e9} ----
s <- \"\u{e9}\"; g <- function(x) {
  inner <- 1
}
";

/// A server with one open document, `SOURCE`, and a client that answers
/// `workspace/configuration` requests.
struct Session {
    state: GlobalState<TestHandlers>,
    client: TestClient,
    path: PathBuf,
    _workspace: TempDir,
    _response_rx: UnboundedReceiver<RequestResponse<TestHandlers>>,
}

impl Session {
    async fn start(
        initialize: impl FnOnce(
            &Path,
        ) -> (
            Event<TestHandlers>,
            UnboundedReceiver<RequestResponse<TestHandlers>>,
        ),
    ) -> Self {
        let client = TestClient::new(&[]).await;
        let mut state = GlobalState::from_parts(
            TestHandlers,
            client.client(),
            world_with_source_fetching(OakDatabase::new()),
            LspState::new().with_environment_scheduler(fixed_environments(&[])),
        );

        let workspace = tempfile::tempdir().unwrap();
        let (event, response_rx) = initialize(workspace.path());
        state.handle_event_to_quiescence(event).await;
        state.handle_event_to_quiescence(initialized()).await;

        let path = workspace.path().join("a.R");
        state
            .handle_event_to_quiescence(did_open(&path, SOURCE))
            .await;

        Self {
            state,
            client,
            path,
            _workspace: workspace,
            _response_rx: response_rx,
        }
    }

    fn uri(&self) -> Uri {
        Uri::from_file_path(&self.path).unwrap()
    }

    async fn document_symbols(&mut self, path: &Path) -> Option<DocumentSymbolResponse> {
        let (event, mut response_rx) = document_symbol(path);
        self.state.handle_event_to_quiescence(event).await;
        match response_rx.try_recv() {
            Ok(RequestResponse::Result(Ok(LspResponse::DocumentSymbol(response)))) => response,
            _ => panic!("Expected a document symbol response"),
        }
    }

    async fn set_include_assignments_in_blocks(&mut self, value: bool) {
        self.client.set_setting(
            OAK_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING,
            json!(value),
        );
        self.state
            .handle_event_to_quiescence(did_change_configuration())
            .await;
    }
}

fn symbol(
    name: &str,
    kind: SymbolKind,
    detail: Option<&str>,
    range: lsp_types::Range,
    selection_range: lsp_types::Range,
    children: Vec<DocumentSymbol>,
) -> DocumentSymbol {
    // `DocumentSymbol` has no `Default`, so constructing it requires the
    // deprecated field.
    #[allow(deprecated)]
    DocumentSymbol {
        name: name.to_string(),
        detail: detail.map(String::from),
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range,
        children: Some(children),
    }
}

fn outline(inner: Vec<DocumentSymbol>) -> DocumentSymbolResponse {
    let s = symbol(
        "s",
        SymbolKind::VARIABLE,
        None,
        range((1, 0), (1, 8)),
        range((1, 0), (1, 1)),
        vec![],
    );
    let g = symbol(
        "g",
        SymbolKind::FUNCTION,
        Some("function(x)"),
        range((1, 10), (3, 1)),
        range((1, 10), (1, 11)),
        inner,
    );
    let section = symbol(
        "Caf\u{e9}",
        SymbolKind::STRING,
        None,
        range((0, 0), (3, 1)),
        range((0, 0), (0, 11)),
        vec![s, g],
    );
    DocumentSymbolResponse::Nested(vec![section])
}

fn inner() -> DocumentSymbol {
    symbol(
        "inner",
        SymbolKind::VARIABLE,
        None,
        range((2, 2), (2, 12)),
        range((2, 2), (2, 7)),
        vec![],
    )
}

#[tokio::test]
async fn test_document_symbols_nested_follow_setting() {
    let _aux = init_aux_for_test();
    let mut session = Session::start(initialize_with_hierarchical_document_symbols).await;
    let path = session.path.clone();

    assert_eq!(session.document_symbols(&path).await, Some(outline(vec![])));

    session.set_include_assignments_in_blocks(true).await;
    assert_eq!(
        session.document_symbols(&path).await,
        Some(outline(vec![inner()]))
    );

    session.set_include_assignments_in_blocks(false).await;
    assert_eq!(session.document_symbols(&path).await, Some(outline(vec![])));
}

#[tokio::test]
async fn test_document_symbols_flat_without_hierarchical_support() {
    let _aux = init_aux_for_test();
    let mut session = Session::start(initialize).await;
    let path = session.path.clone();
    let uri = session.uri();

    let information = |name: &str, kind, range, container_name: Option<&str>| {
        #[allow(deprecated)]
        SymbolInformation {
            name: name.to_string(),
            kind,
            tags: None,
            deprecated: None,
            location: Location::new(uri.clone(), range),
            container_name: container_name.map(String::from),
        }
    };

    session.set_include_assignments_in_blocks(true).await;
    assert_eq!(
        session.document_symbols(&path).await,
        Some(DocumentSymbolResponse::Flat(vec![
            information("Caf\u{e9}", SymbolKind::STRING, range((0, 0), (3, 1)), None),
            information(
                "s",
                SymbolKind::VARIABLE,
                range((1, 0), (1, 8)),
                Some("Caf\u{e9}")
            ),
            information(
                "g",
                SymbolKind::FUNCTION,
                range((1, 10), (3, 1)),
                Some("Caf\u{e9}")
            ),
            information(
                "inner",
                SymbolKind::VARIABLE,
                range((2, 2), (2, 12)),
                Some("g")
            ),
        ]))
    );
}

#[tokio::test]
async fn test_document_symbols_unknown_document_answers_nothing() {
    let _aux = init_aux_for_test();
    let mut session = Session::start(initialize_with_hierarchical_document_symbols).await;
    let path = session.path.with_file_name("not_open.R");

    assert_eq!(session.document_symbols(&path).await, None);
}

/// Repeated requests reuse the cached `File::outline()`. Changing
/// `includeAssignmentsInBlocks` filters the cached records without rerunning
/// the query.
#[tokio::test]
async fn test_document_symbols_repeated_request_reuses_outline() {
    let _aux = init_aux_for_test();
    let mut session = Session::start(initialize_with_hierarchical_document_symbols).await;
    let path = session.path.clone();

    let executions = QueryExecutions::default();
    let _subscriber = executions.set_default();
    let outline_runs = |executions: &QueryExecutions| {
        executions
            .take()
            .iter()
            .filter(|query| query.starts_with("File::outline"))
            .count()
    };

    session.document_symbols(&path).await;
    assert_eq!(outline_runs(&executions), 1);

    session.document_symbols(&path).await;
    assert_eq!(outline_runs(&executions), 0);

    session.set_include_assignments_in_blocks(true).await;
    session.document_symbols(&path).await;
    assert_eq!(outline_runs(&executions), 0);
}
