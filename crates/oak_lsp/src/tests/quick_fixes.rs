//! Quick fixes for abbreviated argument names, as `textDocument/codeAction`
//! returns them.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;

use aether_lsp_utils::proto::PositionEncoding;
use aether_path::FilePath;
use biome_line_index::WideEncoding;
use oak_db::DbInputs;
use oak_db::Root;
use oak_db::RootKind;
use oak_scan::DbScan;
use salsa::Setter;
use serde_json::json;
use serde_json::Value;
use tower_lsp_server::ls_types::ClientCapabilities;
use tower_lsp_server::ls_types::CodeAction;
use tower_lsp_server::ls_types::CodeActionContext;
use tower_lsp_server::ls_types::CodeActionKind;
use tower_lsp_server::ls_types::CodeActionOptions;
use tower_lsp_server::ls_types::CodeActionOrCommand;
use tower_lsp_server::ls_types::CodeActionParams;
use tower_lsp_server::ls_types::CodeActionProviderCapability;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::DidChangeTextDocumentParams;
use tower_lsp_server::ls_types::DidOpenNotebookDocumentParams;
use tower_lsp_server::ls_types::DidOpenTextDocumentParams;
use tower_lsp_server::ls_types::DocumentChanges;
use tower_lsp_server::ls_types::NotebookCell;
use tower_lsp_server::ls_types::NotebookCellKind;
use tower_lsp_server::ls_types::NotebookDocument;
use tower_lsp_server::ls_types::NumberOrString;
use tower_lsp_server::ls_types::OneOf;
use tower_lsp_server::ls_types::OptionalVersionedTextDocumentIdentifier;
use tower_lsp_server::ls_types::Range;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::TextDocumentContentChangeEvent;
use tower_lsp_server::ls_types::TextDocumentEdit;
use tower_lsp_server::ls_types::TextDocumentIdentifier;
use tower_lsp_server::ls_types::TextDocumentItem;
use tower_lsp_server::ls_types::TextEdit;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::VersionedTextDocumentIdentifier;
use tower_lsp_server::ls_types::WorkspaceEdit;

use super::utils::fixed_environments;
use super::utils::insert_file;
use super::utils::make_state;
use super::utils::range;
use super::utils::test_path;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::backend::LspRequest;
use crate::backend::LspResponse;
use crate::backend::LspResult;
use crate::backend::RequestResponse;
use crate::capabilities::Capabilities;
use crate::config::OAK_DIAGNOSTICS_ENABLED_SETTING;
use crate::handlers::handle_code_action;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::RequestContext;
use crate::harness::editor::client::TestClient;
use crate::harness::editor::notifications::initialize_with_capabilities;
use crate::harness::editor::notifications::initialized;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;
use crate::traits::url::UriExt;

const CODE: &str = "h <- function(width) width\nh(w = 1)\n";
const UNTITLED: &str = "untitled:Untitled-1";

#[derive(Clone, Copy)]
struct Client {
    literals: bool,
    document_changes: bool,
}

const VERSIONED: Client = Client {
    literals: true,
    document_changes: true,
};

impl Client {
    fn capabilities(self) -> ClientCapabilities {
        let mut capabilities = json!({
            "workspace": {
                "configuration": true,
                "workspaceEdit": { "documentChanges": self.document_changes },
            },
            "textDocument": { "codeAction": {} },
        });
        if self.literals {
            // This client doesn't list `quickfix` among the kinds it knows.
            capabilities["textDocument"]["codeAction"] =
                json!({ "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [""] } } });
        }
        serde_json::from_value(capabilities).unwrap()
    }
}

/// The production main loop with the default code action handler.
struct Server<H: Handlers> {
    state: GlobalState<H>,
    _client: TestClient,
}

impl Server<TestHandlers> {
    async fn start(settings: &[(&str, Value)]) -> Self {
        Self::start_in(TestHandlers, vec![], settings).await
    }
}

impl<H: Handlers> Server<H> {
    async fn start_in(handlers: H, folders: Vec<Uri>, settings: &[(&str, Value)]) -> Self {
        let client = TestClient::new(settings).await;
        let lsp_state = LspState::new().with_environment_scheduler(fixed_environments(&[]));
        let mut state =
            GlobalState::from_parts(handlers, client.client(), WorldState::default(), lsp_state);
        let (event, _reply) = initialize_with_capabilities(folders, VERSIONED.capabilities(), None);
        state.handle_event_once(event).await;
        state.handle_event_once(initialized()).await;
        state.pump_to_quiescence().await;
        Self {
            state,
            _client: client,
        }
    }

    async fn notify(&mut self, notification: LspNotification) {
        let event = Event::Lsp(LspMessage::Notification(notification));
        self.state.handle_event_once(event).await;
    }

    async fn open(&mut self, uri: &str, text: &str) {
        self.notify(LspNotification::DidOpenTextDocument(
            DidOpenTextDocumentParams {
                text_document: item(uri, text),
            },
        ))
        .await;
    }

    async fn change(&mut self, uri: &str, text: &str, version: i32) {
        self.notify(LspNotification::DidChangeTextDocument(
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.parse().unwrap(),
                    version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            },
        ))
        .await;
    }

    async fn actions(
        &mut self,
        uri: &str,
        range: Range,
        context: CodeActionContext,
    ) -> Vec<CodeActionOrCommand> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let request = LspRequest::CodeAction(params(uri, range, context));
        self.state
            .handle_event_once(Event::Lsp(LspMessage::Request(request, tx)))
            .await;
        match rx.try_recv() {
            Ok(RequestResponse::Result(Ok(LspResponse::CodeAction(actions)))) => {
                actions.unwrap_or_default()
            },
            _ => panic!("Expected a code action response"),
        }
    }

    async fn second_line(&mut self, uri: &str) -> Vec<CodeActionOrCommand> {
        self.actions(uri, range((1, 0), (2, 0)), Default::default())
            .await
    }
}

fn item(uri: &str, text: &str) -> TextDocumentItem {
    TextDocumentItem {
        uri: uri.parse().unwrap(),
        language_id: String::from("r"),
        version: 0,
        text: text.to_string(),
    }
}

fn params(uri: &str, range: Range, context: CodeActionContext) -> CodeActionParams {
    CodeActionParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().unwrap(),
        },
        range,
        context,
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

fn only(kinds: &[CodeActionKind]) -> CodeActionContext {
    CodeActionContext {
        only: Some(kinds.to_vec()),
        ..Default::default()
    }
}

fn fix(uri: &str, version: i32, at: Range, new_text: &str) -> CodeActionOrCommand {
    fix_with(new_text, WorkspaceEdit {
        document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: uri.parse().unwrap(),
                version: Some(version),
            },
            edits: vec![OneOf::Left(TextEdit::new(at, new_text.to_string()))],
        }])),
        ..Default::default()
    })
}

fn fix_with(name: &str, edit: WorkspaceEdit) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title: format!("Use the full argument name `{name}`"),
        kind: Some(CodeActionKind::QUICKFIX),
        edit: Some(edit),
        ..Default::default()
    })
}

fn titles(actions: &[CodeActionOrCommand]) -> Vec<&str> {
    let titles = actions.iter().map(|action| match action {
        CodeActionOrCommand::CodeAction(action) => action.title.as_str(),
        CodeActionOrCommand::Command(command) => command.title.as_str(),
    });
    titles.collect()
}

fn file_uri(name: &str) -> String {
    match cfg!(windows) {
        true => format!("file:///C:/project/{name}"),
        false => format!("file:///project/{name}"),
    }
}

/// Only Positron's console prompts are exempt. A script named `repl-r-1.R`
/// and an in-memory Quarto document both get the fix.
#[tokio::test]
async fn test_scripts_get_a_fix_and_consoles_do_not() {
    let _aux = init_aux_for_test();
    let mut server = Server::start(&[]).await;
    let script = file_uri("repl-r-1.R");
    let cases = [
        (script.as_str(), true),
        (UNTITLED, true),
        ("inmemory:/quarto-input-boundaries/0f8a6bd8", true),
        ("inmemory:/repl-r-0f8a6bd8", false),
        ("inmemory:/notebook-repl-r-0f8a6bd8", false),
    ];
    for (uri, is_offered) in cases {
        server.open(uri, CODE).await;
        let expected = match is_offered {
            true => vec![fix(uri, 0, range((1, 2), (1, 3)), "width")],
            false => vec![],
        };
        assert_eq!((uri, server.second_line(uri).await), (uri, expected));
    }
}

/// The function is in another cell. Positron exposes Quarto documents as
/// notebooks too.
#[tokio::test]
async fn test_notebook_cells_get_a_fix() {
    let _aux = init_aux_for_test();
    for notebook_type in ["jupyter-notebook", "quarto-cells"] {
        let mut server = Server::start(&[]).await;
        let uris = [0, 1].map(|cell| format!("vscode-notebook-cell:/project/a.ipynb#W{cell}s"));
        let texts = ["h <- function(width) width\n", "\nh(w = 1)\n"];
        let cells = uris.iter().map(|uri| NotebookCell {
            kind: NotebookCellKind::CODE,
            document: uri.parse().unwrap(),
            metadata: None,
            execution_summary: None,
        });
        let documents = uris.iter().zip(texts).map(|(uri, text)| item(uri, text));
        server
            .notify(LspNotification::DidOpenNotebookDocument(
                DidOpenNotebookDocumentParams {
                    notebook_document: NotebookDocument {
                        uri: "file:///project/a.ipynb".parse().unwrap(),
                        notebook_type: notebook_type.to_string(),
                        version: 0,
                        metadata: None,
                        cells: cells.collect(),
                    },
                    cell_text_documents: documents.collect(),
                },
            ))
            .await;
        assert_eq!(server.second_line(&uris[1]).await, [fix(
            &uris[1],
            0,
            range((1, 2), (1, 3)),
            "width"
        )]);
    }
}

#[tokio::test]
async fn test_no_fix_without_diagnostics() {
    let _aux = init_aux_for_test();
    let settings = [(OAK_DIAGNOSTICS_ENABLED_SETTING, Value::Bool(false))];
    let mut server = Server::start(&settings).await;
    server.open(UNTITLED, CODE).await;
    assert_eq!(server.second_line(UNTITLED).await, []);

    // A top-level declaration can disable diagnostics for one file.
    let mut server = Server::start(&[]).await;
    let declared = format!("declare(ark(diagnostics(enable = FALSE)))\n{CODE}");
    server.open(UNTITLED, &declared).await;
    let line = range((2, 0), (3, 0));
    let actions = server.actions(UNTITLED, line, Default::default()).await;
    assert_eq!(actions, []);
}

/// Without resolved libraries, Oak skips semantic checks.
#[test]
fn test_no_fix_before_the_libraries_are_known() {
    let (mut state, uri) = make_state(test_path("test.R").as_str(), CODE);
    let capabilities = Capabilities::new(VERSIONED.capabilities());
    let offered = |state: &WorldState| {
        let params = params(uri.as_str(), range((1, 2), (1, 2)), Default::default());
        let actions = handle_code_action(params, &capabilities, state, |_| true).unwrap();
        actions.unwrap_or_default().len()
    };
    assert_eq!(offered(&state), 1);
    state.db_mut().mark_default_environment_unresolved();
    assert_eq!(offered(&state), 0);
}

/// Oak doesn't diagnose installed packages.
#[test]
fn test_no_fix_in_a_library_file() {
    let library = tempfile::tempdir().unwrap();
    let mut state = WorldState::default();
    let path = library.path().join("test.R");
    let uri = Uri::from_file_path(&path).unwrap();
    insert_file(&mut state, uri.as_str(), CODE);
    let capabilities = Capabilities::new(VERSIONED.capabilities());
    let offered = |state: &WorldState| {
        let params = params(uri.as_str(), range((1, 2), (1, 2)), Default::default());
        let actions = handle_code_action(params, &capabilities, state, |_| true).unwrap();
        actions.unwrap_or_default().len()
    };
    assert_eq!(offered(&state), 1);

    let file = FilePath::from_url(&uri.to_url().unwrap());
    let file = state.open_file(&file).unwrap().file();
    let root = Root::new(
        state.db(),
        FilePath::from_path_buf(library.path().to_path_buf()).unwrap(),
        RootKind::Library,
        vec![file],
        vec![],
        vec![],
    );
    let library_roots = state.db().library_roots();
    library_roots.set_roots(state.db_mut()).to(vec![root]);
    assert_eq!(offered(&state), 0);
}

/// When `a.R` and `b.R` source each other, the analysis limit suppresses
/// the fix even in the unrelated `test.R`.
#[tokio::test]
async fn test_no_fix_under_an_analysis_limit() {
    let _aux = init_aux_for_test();
    for (b, is_offered) in [("source('a.R')\n", false), ("x <- 1\n", true)] {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        fs::write(root.join("a.R"), "source('b.R')\n").unwrap();
        fs::write(root.join("b.R"), b).unwrap();
        fs::write(root.join("test.R"), CODE).unwrap();
        let folders = vec![Uri::from_file_path(root).unwrap()];
        let mut server = Server::start_in(TestHandlers, folders, &[]).await;
        let uri = Uri::from_file_path(root.join("test.R")).unwrap();
        server.open(uri.as_str(), CODE).await;
        let expected = match is_offered {
            true => vec![fix(uri.as_str(), 0, range((1, 2), (1, 3)), "width")],
            false => vec![],
        };
        assert_eq!(server.second_line(uri.as_str()).await, expected);
    }
}

/// A host that diagnoses only virtual documents, such as untitled scripts.
#[derive(Debug)]
struct UntitledHost;

impl Handlers for UntitledHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = Infallible;

    const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

    fn server_info(&self) -> ServerInfo {
        TestHandlers.server_info()
    }

    fn request(
        &self,
        request: Infallible,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: Infallible, _cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {}
    }

    fn should_diagnose(&self, path: &FilePath) -> bool {
        path.as_virtual().is_some()
    }
}

#[tokio::test]
async fn test_no_fix_where_the_host_shows_no_diagnostics() {
    let _aux = init_aux_for_test();
    let mut server = Server::start_in(UntitledHost, vec![], &[]).await;
    let script = file_uri("test.R");
    for (uri, count) in [(script.as_str(), 0), (UNTITLED, 1)] {
        server.open(uri, CODE).await;
        assert_eq!((uri, server.second_line(uri).await.len()), (uri, count));
    }
}

/// Oak checks the open document even when the client sends a stale or
/// invented warning.
#[tokio::test]
async fn test_ignores_the_diagnostics_of_the_client() {
    let _aux = init_aux_for_test();
    let mut server = Server::start(&[]).await;
    server.open(UNTITLED, CODE).await;

    let diagnostic = |range: Range| Diagnostic {
        range,
        code: Some(NumberOrString::String(String::from(
            "partial-argument-match",
        ))),
        message: String::from("Argument `w` partially matches `width` in `h()`."),
        ..Default::default()
    };
    let at = range((1, 2), (1, 3));
    let context = || CodeActionContext {
        diagnostics: vec![diagnostic(at)],
        ..Default::default()
    };

    let after_edits = [
        // `w` becomes a different abbreviation, an ambiguous one or an exact name.
        ("h <- function(weight) weight\nh(w = 1)\n", Some("weight")),
        ("h <- function(width, weight) width\nh(w = 1)\n", None),
        ("h <- function(w) w\nh(w = 1)\n", None),
        ("h <- function(width) width\nh(width = 1)\n", None),
        ("h <- function(width) width\nh(1)\n", None),
        ("h <- function(width) width\nother(w = 1)\n", None),
    ];
    for (version, (text, name)) in (1..).zip(after_edits) {
        server.change(UNTITLED, text, version).await;
        let expected: Vec<_> = name
            .iter()
            .map(|name| fix(UNTITLED, version, at, name))
            .collect();
        let actions = server.actions(UNTITLED, at, context()).await;
        assert_eq!((text, actions), (text, expected));
    }

    // The client made up a warning on another argument.
    let text = "h <- function(width) width\nh(w = 1); c(a = 1)\n";
    server.change(UNTITLED, text, 7).await;
    let invented = range((1, 12), (1, 13));
    let context = CodeActionContext {
        diagnostics: vec![diagnostic(invented)],
        ..Default::default()
    };
    assert_eq!(server.actions(UNTITLED, invented, context).await, []);
}

const ROXYGEN: &str = "Generate a roxygen template";
const FULL_NAME: &str = "Use the full argument name `width`";

/// `only` filters the fixes. The documentation action ignores it.
#[tokio::test]
async fn test_only_filters_the_fixes() {
    let _aux = init_aux_for_test();
    let mut server = Server::start(&[]).await;
    // Starting at `f` requests a roxygen template. Extending the selection
    // through `w` also requests the quick fix.
    let text = "h <- function(width) width\nf <- function(x) h(w = x)\n";
    server.open(UNTITLED, text).await;
    let selection = range((1, 0), (1, 25));
    let cases = [
        (CodeActionContext::default(), true),
        (only(&[CodeActionKind::QUICKFIX]), true),
        (only(&[CodeActionKind::EMPTY]), true),
        (
            only(&[CodeActionKind::REFACTOR, CodeActionKind::QUICKFIX]),
            true,
        ),
        (only(&[CodeActionKind::REFACTOR]), false),
        (only(&[]), false),
    ];
    let cursor = range((1, 0), (1, 0));
    for (context, is_offered) in cases {
        let alone = server.actions(UNTITLED, cursor, context.clone()).await;
        assert_eq!(titles(&alone), [ROXYGEN]);

        let both = server.actions(UNTITLED, selection, context).await;
        let expected = match is_offered {
            true => vec![ROXYGEN, FULL_NAME],
            false => vec![ROXYGEN],
        };
        assert_eq!(titles(&both), expected);
        assert_eq!(both[0], alone[0]);
    }
}

#[tokio::test]
async fn test_documentation_action_is_unchanged() {
    let _aux = init_aux_for_test();
    let mut server = Server::start(&[]).await;
    server.open(UNTITLED, &format!("\n{CODE}")).await;
    let cursor = range((1, 0), (1, 0));
    let text = "#' Title\n#'\n#' @param width\n#'\n#' @returns\n#'\n#' @export\n#' @examples\n";
    let edit = TextDocumentEdit {
        text_document: OptionalVersionedTextDocumentIdentifier {
            uri: UNTITLED.parse().unwrap(),
            version: Some(0),
        },
        edits: vec![OneOf::Left(TextEdit::new(cursor, text.to_string()))],
    };
    let expected = CodeActionOrCommand::CodeAction(CodeAction {
        title: ROXYGEN.to_string(),
        kind: Some(CodeActionKind::EMPTY),
        edit: Some(WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![edit])),
            ..Default::default()
        }),
        ..Default::default()
    });
    let actions = server.actions(UNTITLED, cursor, Default::default()).await;
    assert_eq!(actions, [expected]);
}

/// The two characters inside the string take six UTF-8 bytes but only
/// three UTF-16 code units, so the offset of `w` depends on the encoding.
#[test]
fn test_edit_follows_the_encoding_and_capabilities_of_the_client() {
    let code = "h <- function(width) width\n'é😀'; h(w = 1)\n";
    let encodings = [
        (PositionEncoding::Utf8, range((1, 12), (1, 13))),
        (
            PositionEncoding::Wide(WideEncoding::Utf16),
            range((1, 9), (1, 10)),
        ),
    ];
    let clients = [
        VERSIONED,
        Client {
            document_changes: false,
            ..VERSIONED
        },
        Client {
            literals: false,
            ..VERSIONED
        },
    ];
    for (encoding, at) in encodings {
        for client in clients {
            let (mut state, uri) = make_state(test_path("test.R").as_str(), code);
            state.config.position_encoding = encoding;
            let path = FilePath::from_url(&uri.to_url().unwrap());
            state.open_file_mut(&path).unwrap().set_version(Some(4));

            let params = params(uri.as_str(), at, Default::default());
            let capabilities = Capabilities::new(client.capabilities());
            let actions = handle_code_action(params, &capabilities, &state, |_| true).unwrap();
            let expected = match client {
                Client {
                    literals: false, ..
                } => None,
                Client {
                    document_changes: true,
                    ..
                } => Some(vec![fix(uri.as_str(), 4, at, "width")]),
                _ => Some(vec![fix_with("width", WorkspaceEdit {
                    changes: Some(HashMap::from([(uri, vec![TextEdit::new(
                        at,
                        "width".to_string(),
                    )])])),
                    ..Default::default()
                })]),
            };
            assert_eq!(actions, expected);
        }
    }
}

#[test]
fn test_advertises_quick_fixes() {
    let advertised =
        |client: Client| Capabilities::new(client.capabilities()).code_action_provider_capability();
    let expected = CodeActionProviderCapability::Options(CodeActionOptions {
        code_action_kinds: Some(vec![CodeActionKind::EMPTY, CodeActionKind::QUICKFIX]),
        work_done_progress_options: Default::default(),
        resolve_provider: Some(false),
    });
    assert_eq!(advertised(VERSIONED), Some(expected));
    let without_literals = Client {
        literals: false,
        ..VERSIONED
    };
    assert_eq!(advertised(without_literals), None);
}
