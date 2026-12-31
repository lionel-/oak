//! Which documents get a warning about abbreviated argument names when the main
//! loop publishes their diagnostics.

use oak_db::OakDatabase;
use serde_json::Value;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::DiagnosticSeverity;
use tower_lsp_server::ls_types::DidOpenNotebookDocumentParams;
use tower_lsp_server::ls_types::DidOpenTextDocumentParams;
use tower_lsp_server::ls_types::NotebookCell;
use tower_lsp_server::ls_types::NotebookCellKind;
use tower_lsp_server::ls_types::NotebookDocument;
use tower_lsp_server::ls_types::NumberOrString;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::Range;
use tower_lsp_server::ls_types::TextDocumentItem;
use tower_lsp_server::ls_types::Uri;

use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::config::OAK_DIAGNOSTICS_ENABLED_SETTING;
use crate::harness::LspHarness;
use crate::main_loop::Event;

/// The unmatched `)` lets us check that console input still gets other
/// diagnostics.
const CODE: &str = "h <- function(width) width\nh(w = 1)\n)\n";

fn document(uri: &str, text: &str) -> TextDocumentItem {
    TextDocumentItem {
        uri: uri.parse().unwrap(),
        language_id: String::from("r"),
        version: 0,
        text: text.to_string(),
    }
}

/// The last publication for `uri` after opening the document, split into
/// partial argument warnings and all other diagnostics.
async fn published(
    notification: LspNotification,
    uri: &str,
    settings: &[(&str, Value)],
) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
    let mut session = LspHarness::new(OakDatabase::new()).start(settings).await;
    session.enqueue(Event::Lsp(LspMessage::Notification(notification)));
    session.settle().await;

    let uri: Uri = uri.parse().unwrap();
    let publication = session
        .publications()
        .rfind(|publication| *publication.uri() == uri);
    let code = NumberOrString::String(String::from("partial-argument-match"));
    let diagnostics = publication.unwrap().diagnostics().iter().cloned();
    diagnostics.partition(|diagnostic| diagnostic.code == Some(code.clone()))
}

fn did_open(uri: &str) -> LspNotification {
    LspNotification::DidOpenTextDocument(DidOpenTextDocumentParams {
        text_document: document(uri, CODE),
    })
}

fn warning(line: u32) -> Diagnostic {
    Diagnostic {
        range: Range::new(Position::new(line, 2), Position::new(line, 3)),
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(String::from("partial-argument-match"))),
        source: Some(String::from("ark")),
        message: String::from(
            "Argument `w` partially matches `width` in `h()`. A new parameter could make this ambiguous.",
        ),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_scripts_report_and_consoles_do_not() {
    let script = if cfg!(windows) {
        "file:///C:/project/repl-r-1.R"
    } else {
        "file:///project/repl-r-1.R"
    };
    let cases = [
        (script, true),
        ("untitled:Untitled-1", true),
        (
            "inmemory:/quarto-input-boundaries/0f8a6bd8-4b5e-4d9b-8a53-6f2a4e2f7a01",
            true,
        ),
        (
            "inmemory:/repl-r-0f8a6bd8-4b5e-4d9b-8a53-6f2a4e2f7a01",
            false,
        ),
        (
            "inmemory:/notebook-repl-r-0f8a6bd8-4b5e-4d9b-8a53-6f2a4e2f7a01",
            false,
        ),
    ];
    for (uri, is_reported) in cases {
        let (partial, rest) = published(did_open(uri), uri, &[]).await;
        let expected = if is_reported {
            vec![warning(1)]
        } else {
            vec![]
        };
        assert_eq!((uri, partial), (uri, expected));
        assert!(!rest.is_empty());
    }
}

#[tokio::test]
async fn test_notebook_cells_report() {
    let uris = [0, 1].map(|cell| format!("vscode-notebook-cell:/project/a.ipynb#W{cell}s"));
    let texts = ["h <- function(width) width\n", "h(w = 1)\n"];
    let notification = LspNotification::DidOpenNotebookDocument(DidOpenNotebookDocumentParams {
        notebook_document: NotebookDocument {
            uri: "file:///project/a.ipynb".parse().unwrap(),
            notebook_type: String::from("jupyter-notebook"),
            version: 0,
            metadata: None,
            cells: uris
                .iter()
                .map(|uri| NotebookCell {
                    kind: NotebookCellKind::CODE,
                    document: uri.parse().unwrap(),
                    metadata: None,
                    execution_summary: None,
                })
                .collect(),
        },
        cell_text_documents: uris
            .iter()
            .zip(texts)
            .map(|(uri, text)| document(uri, text))
            .collect(),
    });
    let (partial, _) = published(notification, &uris[1], &[]).await;
    assert_eq!(partial, [warning(0)]);
}

#[tokio::test]
async fn test_disabled_diagnostics_report_nothing() {
    let settings = [(OAK_DIAGNOSTICS_ENABLED_SETTING, Value::Bool(false))];
    let uri = "untitled:Untitled-1";
    let reports = published(did_open(uri), uri, &settings).await;
    assert_eq!(reports, (vec![], vec![]));
}
