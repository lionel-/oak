//! Stale positions in the handlers backed by `legacy_ide`, which converts
//! positions without checking them. A request racing an edit can carry a
//! deleted line or a column past its line's end, and answers no result.

use assert_matches::assert_matches;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::CodeActionParams;
use tower_lsp_server::ls_types::SelectionRangeParams;
use tower_lsp_server::ls_types::Uri;

use super::utils::make_state;
use super::utils::range;
use super::utils::test_path;
use crate::capabilities::Capabilities;
use crate::handlers::handle_code_action;
use crate::handlers::handle_selection_range;

fn selection_range_params(uri: &Uri, positions: &[(u32, u32)]) -> SelectionRangeParams {
    SelectionRangeParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
        positions: positions
            .iter()
            .map(|(line, character)| lsp_types::Position::new(*line, *character))
            .collect(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

fn code_action_params(uri: &Uri, range: lsp_types::Range) -> CodeActionParams {
    CodeActionParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
        range,
        context: Default::default(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

/// Capabilities of a client that accepts `CodeAction` literals, without which
/// no code actions are offered.
fn code_action_capabilities() -> Capabilities {
    Capabilities::new(lsp_types::ClientCapabilities {
        text_document: Some(lsp_types::TextDocumentClientCapabilities {
            code_action: Some(lsp_types::CodeActionClientCapabilities {
                code_action_literal_support: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[test]
fn test_selection_range_deleted_line_returns_none() {
    let (state, uri) = make_state(test_path("file.R").as_str(), "foo(bar)\n");

    let params = selection_range_params(&uri, &[(0, 5)]);
    assert_matches!(handle_selection_range(params, &state).unwrap(), Some(ranges) => {
        assert_eq!(ranges.len(), 1);
    });

    // One stale position among valid ones answers no result for all of them.
    let params = selection_range_params(&uri, &[(0, 5), (3, 0)]);
    assert_eq!(handle_selection_range(params, &state).unwrap(), None);
}

#[test]
fn test_selection_range_past_end_of_line_returns_none() {
    let (state, uri) = make_state(test_path("file.R").as_str(), "foo(bar)\nbaz\n");

    let params = selection_range_params(&uri, &[(0, 20)]);
    assert_eq!(handle_selection_range(params, &state).unwrap(), None);
}

#[test]
fn test_code_action_deleted_line_returns_none() {
    let (state, uri) = make_state(
        test_path("file.R").as_str(),
        "fun <- function(x) {\n  x\n}\n",
    );
    let capabilities = code_action_capabilities();

    let params = code_action_params(&uri, range((0, 1), (0, 1)));
    assert_matches!(
        handle_code_action(params, &capabilities, &state, |_| true).unwrap(),
        Some(actions) => {
            assert_eq!(actions.len(), 1);
        }
    );

    let params = code_action_params(&uri, range((0, 0), (8, 0)));
    assert_eq!(
        handle_code_action(params, &capabilities, &state, |_| true).unwrap(),
        None
    );

    let params = code_action_params(&uri, range((8, 0), (8, 0)));
    assert_eq!(
        handle_code_action(params, &capabilities, &state, |_| true).unwrap(),
        None
    );
}

#[test]
fn test_code_action_past_end_of_line_returns_none() {
    let (state, uri) = make_state(
        test_path("file.R").as_str(),
        "fun <- function(x) {\n  x\n}\n",
    );
    let capabilities = code_action_capabilities();

    let params = code_action_params(&uri, range((0, 1), (1, 10)));
    assert_eq!(
        handle_code_action(params, &capabilities, &state, |_| true).unwrap(),
        None
    );
}
