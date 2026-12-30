use std::collections::HashMap;
use std::time::Duration;

use aether_path::FilePath;
use oak_db::DbInputs;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::SourceDb;
use salsa::Database;
use salsa::Setter;
use serde_json::json;
use serde_json::Value;
use tokio::io::duplex;
use tokio::io::split;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;
use tower_lsp_server::jsonrpc::ErrorCode;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::PrepareRenameResponse;
use tower_lsp_server::ls_types::RenameParams;
use tower_lsp_server::ls_types::TextDocumentPositionParams;
use tower_lsp_server::ls_types::TextEdit;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::WorkspaceEdit;
use url::Url;

use super::utils::insert_file;
use super::utils::make_state;
use super::utils::range;
use super::utils::test_path;
use super::utils::WireClient;
use crate::backend::serve;
use crate::backend::LspError;
use crate::backend::LspResponse;
use crate::backend::RequestResponse;
use crate::environments::RExecutable;
use crate::handlers::handle_rename;
use crate::harness::TestHandlers;
use crate::main_loop::respond;
use crate::rename::prepare_rename;
use crate::rename::rename;
use crate::state::WorldState;
use crate::traits::url::UriExt;

fn make_prepare_params(uri: &Uri, line: u32, character: u32) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
        position: lsp_types::Position::new(line, character),
    }
}

fn make_rename_params(uri: &Uri, line: u32, character: u32, new_name: &str) -> RenameParams {
    RenameParams {
        text_document_position: TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
            position: lsp_types::Position::new(line, character),
        },
        new_name: new_name.to_string(),
        work_done_progress_params: Default::default(),
    }
}

/// Use the same directory as `test_path()` for the workspace root so
/// `source("helpers.R")` resolves to the registered file.
fn place_in_workspace(state: &mut WorldState, uris: &[&Uri]) {
    let files = uris
        .iter()
        .map(|uri| {
            let path = FilePath::from_url(&uri.to_url().unwrap());
            state.db().file_by_path(&path).unwrap()
        })
        .collect();
    let root_path = FilePath::from_path_buf(std::env::temp_dir()).unwrap();
    let root = Root::new(
        state.db(),
        root_path,
        RootKind::Workspace,
        files,
        vec![],
        vec![],
    );
    state
        .db()
        .workspace_roots()
        .set_roots(state.db_mut())
        .to(vec![root]);
}

#[test]
fn test_prepare_rename_returns_range_and_placeholder() {
    let code = "foo <- 1\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_prepare_params(&uri, 0, 0);
    let result = prepare_rename(params, &state).unwrap().unwrap();

    let PrepareRenameResponse::RangeWithPlaceholder {
        range: r,
        placeholder,
    } = result
    else {
        panic!("expected RangeWithPlaceholder");
    };
    assert_eq!(r, range((0, 0), (0, 3)));
    assert_eq!(placeholder, "foo");
}

#[test]
fn test_prepare_rename_on_namespace_access_returns_none() {
    let code = "dplyr::mutate\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_prepare_params(&uri, 0, 7);
    assert!(prepare_rename(params, &state).unwrap().is_none());
}

#[test]
fn test_edits_keyed_by_verbatim_url() {
    // The `WorkspaceEdit` must key its changes on the buffer's verbatim URI,
    // not a normalised round-trip, or the editor won't match them to the file.
    // `FilePath` normalisation would collapse the doubled slash, decode and
    // re-encode the percent-escaped drive colon with different casing, and
    // leave the encoded brackets raw, so a `Url` round-trip changes all three
    // wire strings below.
    let code = "foo <- 1\nfoo\n";
    for wire in [
        "file:///C:/proj//file.R",
        "file:///c%3A/proj/file.R",
        "file:///C:/proj/f%5B1%5D.R",
    ] {
        let (state, uri) = make_state(wire, code);

        let params = make_rename_params(&uri, 0, 0, "bar");
        let edit = rename(params, &state).unwrap().unwrap();

        let changes = edit.changes.expect("changes map");
        assert!(changes.keys().any(|key| key.as_str() == wire));

        // Confirm the round-trip really would have differed, so the check
        // above bites.
        let url = Url::parse(wire).unwrap();
        assert_ne!(FilePath::from_url(&url).to_url(), url);
    }
}

#[test]
fn test_rename_emits_edits_for_def_and_uses() {
    let code = "foo <- 1\nfoo + foo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let changes = edit.changes.expect("changes map");
    assert_eq!(changes.len(), 1);
    let mut edits = changes.get(&uri).expect("edits for uri").clone();
    edits.sort_by_key(|e| e.range.start);
    let expected: Vec<TextEdit> = vec![
        TextEdit {
            range: range((0, 0), (0, 3)),
            new_text: "bar".to_string(),
        },
        TextEdit {
            range: range((1, 0), (1, 3)),
            new_text: "bar".to_string(),
        },
        TextEdit {
            range: range((1, 6), (1, 9)),
            new_text: "bar".to_string(),
        },
    ];
    assert_eq!(edits, expected);
}

#[test]
fn test_rename_excludes_independent_binding_in_other_file() {
    // file2 has its own separate `foo` -- rename of file1's `foo` should
    // NOT touch file2's independent binding.
    let code1 = "foo <- 1\nfoo\n";
    let (mut state, uri1) = make_state(test_path("a.R").as_str(), code1);

    // file2 has its own separate `foo` -- rename of file1's `foo` should
    // NOT touch file2's independent binding.
    let code2 = "foo <- 99\nfoo\n";
    let uri2 = insert_file(&mut state, test_path("b.R").as_str(), code2);

    let params = make_rename_params(&uri1, 0, 0, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let changes = edit.changes.expect("changes map");
    // Only file1 should be in the changes (file2 has a different binding).
    assert_eq!(changes.len(), 1);
    assert!(changes.contains_key(&uri1));
    assert!(!changes.contains_key(&uri2));
}

#[test]
fn test_rename_cross_file_via_source() {
    // helpers.R defines `helper`; script.R sources it and uses it.
    // After registering both in a workspace root, rename spans both files.
    let code1 = "helper <- function() 1\n";
    let (mut state, uri1) = make_state(test_path("helpers.R").as_str(), code1);

    let code2 = "source(\"helpers.R\")\nhelper\n";
    let uri2 = insert_file(&mut state, test_path("script.R").as_str(), code2);
    place_in_workspace(&mut state, &[&uri1, &uri2]);

    // Cursor on `helper` use in script.R (line 1, col 0).
    let params = make_rename_params(&uri2, 1, 0, "renamed");
    let edit = rename(params, &state).unwrap().unwrap();

    let changes = edit.changes.expect("changes map");
    assert_eq!(changes.len(), 2);

    let mut edits1 = changes[&uri1].clone();
    edits1.sort_by_key(|e| e.range.start);
    assert_eq!(edits1, vec![TextEdit {
        range: range((0, 0), (0, 6)),
        new_text: "renamed".to_string(),
    }]);

    let mut edits2 = changes[&uri2].clone();
    edits2.sort_by_key(|e| e.range.start);
    assert_eq!(edits2, vec![TextEdit {
        range: range((1, 0), (1, 6)),
        new_text: "renamed".to_string(),
    }]);
}

#[test]
fn test_rename_string_assignment_keeps_quotes() {
    // `"foo" <- 1` binds `foo` via a string. Renaming keeps it a string rather
    // than unquoting to `bar <- 1`, so the binding form is preserved.
    let code = "\"foo\" <- 1\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 1, 0, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
    edits.sort_by_key(|e| e.range.start);
    let expected: Vec<TextEdit> = vec![
        TextEdit {
            range: range((0, 0), (0, 5)),
            new_text: "\"bar\"".to_string(),
        },
        TextEdit {
            range: range((1, 0), (1, 3)),
            new_text: "bar".to_string(),
        },
    ];
    assert_eq!(edits, expected);
}

#[test]
fn test_rename_assign_call_keeps_quotes() {
    // `assign("foo", 1)` binds `foo` via a string argument. Unquoting it to
    // `assign(bar, 1)` would change the program, so the rename stays quoted.
    let code = "assign(\"foo\", 1)\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 1, 0, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
    edits.sort_by_key(|e| e.range.start);
    let expected: Vec<TextEdit> = vec![
        TextEdit {
            range: range((0, 7), (0, 12)),
            new_text: "\"bar\"".to_string(),
        },
        TextEdit {
            range: range((1, 0), (1, 3)),
            new_text: "bar".to_string(),
        },
    ];
    assert_eq!(edits, expected);
}

#[test]
fn test_rename_assign_call_from_definition_site() {
    // Rename invoked with the cursor ON the `assign()` name literal (not a later
    // use) works too. This is what the def's own range enables: `definition_at`
    // hit-tests the name token at the definition site.
    let code = "assign(\"foo\", 1)\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    // Cursor inside the `"foo"` literal.
    let params = make_rename_params(&uri, 0, 8, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
    edits.sort_by_key(|e| e.range.start);
    let expected: Vec<TextEdit> = vec![
        TextEdit {
            range: range((0, 7), (0, 12)),
            new_text: "\"bar\"".to_string(),
        },
        TextEdit {
            range: range((1, 0), (1, 3)),
            new_text: "bar".to_string(),
        },
    ];
    assert_eq!(edits, expected);

    // TODO!(nse-resolver): rename of a `%<>%`/`%<~%` binding can't be tested here
    // yet, from a use or from its definition site. `SalsaImportsResolver` only
    // resolves `base`, so the operators aren't recognized as assign effects at
    // this layer until the resolver walks the search path. Operator recognition
    // and its name range are covered in `oak_index`'s builder tests meanwhile.
}

#[test]
fn test_rename_assign_call_preserves_single_quote_delimiter() {
    let code = "assign('foo', 1)\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 1, 0, "bar");
    let edit = rename(params, &state).unwrap().unwrap();

    let def_edit = edit
        .changes
        .unwrap()
        .remove(&uri)
        .unwrap()
        .into_iter()
        .find(|e| e.range.start.line == 0)
        .unwrap();
    assert_eq!(def_edit.new_text, "'bar'");
}

#[test]
fn test_rename_string_bound_symbol_to_spaced_name_stays_a_string() {
    // A name needing backticks as an identifier is a plain string in the
    // string-form site: `"foo" <- 1` -> `"new name" <- 1`, use -> `` `new name` ``.
    let code = "\"foo\" <- 1\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 1, 0, "new name");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
    edits.sort_by_key(|e| e.range.start);
    assert_eq!(edits[0].new_text, "\"new name\"");
    assert_eq!(edits[1].new_text, "`new name`");
}

#[test]
fn test_rename_assign_call_to_non_syntactic_name_stays_a_string() {
    // A non-syntactic target lands verbatim inside the quotes,
    // `assign("non-syntactic", 1)`, with no backticks (a string holds any name).
    // The bare-identifier use of the same symbol still gets backticks.
    let code = "assign(\"foo\", 1)\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 1, 0, "non-syntactic");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
    edits.sort_by_key(|e| e.range.start);
    assert_eq!(edits[0].new_text, "\"non-syntactic\"");
    assert_eq!(edits[1].new_text, "`non-syntactic`");
}

#[test]
fn test_rename_to_reserved_word_errors() {
    let code = "foo <- 1\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "if");
    let err = rename(params, &state).unwrap_err();
    assert!(err.to_string().contains("reserved"));
}

#[test]
fn test_rename_to_name_with_space_wraps_in_backticks() {
    let code = "foo <- 1\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "new name");
    let edit = rename(params, &state).unwrap().unwrap();
    let edits = edit.changes.unwrap().remove(&uri).unwrap();
    assert!(edits.iter().all(|e| e.new_text == "`new name`"));
}

#[test]
fn test_rename_to_name_with_starting_digit_wraps_in_backticks() {
    let code = "foo <- 1\nfoo\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "1foo");
    let edit = rename(params, &state).unwrap().unwrap();
    let edits = edit.changes.unwrap().remove(&uri).unwrap();
    assert!(edits.iter().all(|e| e.new_text == "`1foo`"));
}

#[test]
fn test_rename_to_empty_name_errors() {
    let code = "foo <- 1\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "");
    let err = rename(params, &state).unwrap_err();
    assert!(err.to_string().contains("empty"));
}

#[test]
fn test_rename_to_name_with_backtick_errors() {
    let code = "foo <- 1\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 0, "foo`bar");
    let err = rename(params, &state).unwrap_err();
    assert!(err.to_string().contains("backtick"));
}

#[test]
fn test_rename_parameter_named_by_a_call_errors() {
    let code = "h <- function(width, ...) width\nh(1)\nh(size = 2)\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 26, "size");
    let err = rename(params, &state).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename `width` to `size`: `size =` at test.R:3:3 would supply the renamed parameter instead of `...`."
    );
}

#[test]
fn test_rename_parameter_edits_callers_in_two_files() {
    let code1 = "h <- function(width, ...) width\nh(w = 1)\n";
    let (mut state, uri1) = make_state(test_path("helpers.R").as_str(), code1);
    let code2 = "source(\"helpers.R\")\nh('width' = 1); h(2)\nh(3, colour = h(width = 4))\n";
    let uri2 = insert_file(&mut state, test_path("script.R").as_str(), code2);
    place_in_workspace(&mut state, &[&uri1, &uri2]);

    let params = make_rename_params(&uri1, 0, 26, "size");
    let edit = rename(params, &state).unwrap().unwrap();

    let text_edit = |start, end, new_text: &str| TextEdit {
        range: range(start, end),
        new_text: new_text.to_string(),
    };
    let changes = HashMap::from([
        (uri1, vec![
            text_edit((0, 14), (0, 19), "size"),
            text_edit((0, 26), (0, 31), "size"),
            text_edit((1, 2), (1, 3), "size"),
        ]),
        (uri2, vec![
            text_edit((1, 2), (1, 9), "'size'"),
            text_edit((2, 16), (2, 21), "size"),
        ]),
    ]);
    assert_eq!(edit, WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    });
}

/// The function, its wrapper and the callers are in three files. Only the
/// callers and the function change.
#[test]
fn test_rename_parameter_edits_callers_of_a_wrapper() {
    let code1 = "h <- function(width, ...) width\n";
    let (mut state, uri1) = make_state(test_path("helpers.R").as_str(), code1);
    let code2 = "source(\"helpers.R\")\nrelay <- function(...) h(...)\n";
    let uri2 = insert_file(&mut state, test_path("relay.R").as_str(), code2);
    let code3 = "source(\"relay.R\")\nrelay('width' = 1); relay(2)\nrelay(3, colour = h(w = 4))\n";
    let uri3 = insert_file(&mut state, test_path("script.R").as_str(), code3);
    place_in_workspace(&mut state, &[&uri1, &uri2, &uri3]);

    let params = make_rename_params(&uri1, 0, 26, "size");
    let edit = rename(params, &state).unwrap().unwrap();

    let text_edit = |start, end, new_text: &str| TextEdit {
        range: range(start, end),
        new_text: new_text.to_string(),
    };
    let changes = HashMap::from([
        (uri1, vec![
            text_edit((0, 14), (0, 19), "size"),
            text_edit((0, 26), (0, 31), "size"),
        ]),
        (uri3, vec![
            text_edit((1, 6), (1, 13), "'size'"),
            text_edit((2, 20), (2, 21), "size"),
        ]),
    ]);
    assert_eq!(edit, WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    });
}

#[test]
fn test_rename_parameter_with_unaffected_calls() {
    let code =
        "h <- function(width, ...) width\nh(1)\nh(1, colour = 2)\nf <- function(...) h(...)\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 26, "size");
    let edit = rename(params, &state).unwrap().unwrap();

    let mut changes = edit.changes.unwrap();
    let mut edits = changes.remove(&uri).unwrap();
    assert!(changes.is_empty());
    edits.sort_by_key(|e| e.range.start);
    let expected: Vec<TextEdit> = [((0, 14), (0, 19)), ((0, 26), (0, 31))]
        .map(|(start, end)| TextEdit {
            range: range(start, end),
            new_text: "size".to_string(),
        })
        .to_vec();
    assert_eq!(edits, expected);
}

#[test]
fn test_rename_parameter_named_beside_dots_errors() {
    let code = "h <- function(width, ...) width\nf <- function(...) h(width = 1, ...)\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);

    let params = make_rename_params(&uri, 0, 26, "size");
    let err = rename(params, &state).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename `width` to `size`: `width =` at test.R:2:22 could supply `...` instead of the renamed parameter."
    );
}

/// A refused rename must reach the client as an error without edits.
/// A successful rename must return edits without an error.
#[tokio::test]
async fn test_rename_that_captures_a_read_reaches_the_client_as_an_error() {
    with_rename_client(async |mut client| {
        client.open("h <- function(width) {\n  size <- 8\n  width\n}\n").await;
        let message = "Can't rename `width` to `size`: `width` at test.R:3:3 would refer to `size` at test.R:2:3.";
        for (line, character) in [(0, 14), (2, 2)] {
            client.assert_refused(line, character, message).await;
        }

        client.change("h <- function(width) {\n  size <- width\n  size\n}\n").await;
        client
            .assert_edited(0, 14, &[((0, 14), (0, 19)), ((1, 10), (1, 15))])
            .await;
    })
    .await;
}

/// A document change between `textDocument/prepareRename` and
/// `textDocument/rename` can introduce a capture.
#[tokio::test]
async fn test_rename_checks_an_edit_made_after_prepare_rename() {
    with_rename_client(async |mut client| {
        client.open("h <- function(width) width\n").await;
        let prepared = client.request("textDocument/prepareRename", 0, 14, json!({})).await;
        assert_eq!(prepared["result"]["placeholder"], "width");

        client.change("# note\nh <- function(width) width + size\n").await;
        client
            .assert_refused(1, 14, "Can't rename `width` to `size`: `size` at test.R:2:30 would refer to the renamed variable at test.R:2:15.")
            .await;
        // The first line is a comment, with no identifier to rename.
        client.assert_refused(0, 3, "Can't rename identifier at cursor.").await;
    })
    .await;
}

/// A parse error anywhere in the proposed file prevents the capture check
/// from reporting a conflict, even in a function that parses successfully.
#[tokio::test]
async fn test_rename_in_malformed_text() {
    with_rename_client(async |mut client| {
        let text = "h <- function(width) width + size\n";
        client.open(&format!("{text}x <- (\n")).await;
        client
            .assert_edited(0, 14, &[((0, 14), (0, 19)), ((0, 21), (0, 26))])
            .await;

        client.change(&format!("{text}x <- (1)\n")).await;
        client
            .assert_refused(0, 14, "Can't rename `width` to `size`: `size` at test.R:1:30 would refer to the renamed variable at test.R:1:15.")
            .await;
    })
    .await;
}

/// Find References includes `w` even when it may select either `width` or
/// `weight`. Rename refuses to change `width` in that case.
#[tokio::test]
async fn test_references_and_rename_of_a_parameter_with_callers() {
    with_rename_client(async |mut client| {
        let text = "h <- function(width = 0, ...) width\nh(w = 1)\n";
        let edited = [((0, 14), (0, 19)), ((0, 30), (0, 35)), ((1, 2), (1, 3))];
        client.open(text).await;
        client.assert_references(0, 14, &edited).await;
        client.assert_edited(0, 14, &edited).await;

        client
            .change(&format!(
                "{text}f <- if (flag) h else function(weight, ...) weight\nf(w = 2)\n"
            ))
            .await;
        let [formal, body, caller] = edited;
        client
            .assert_references(0, 14, &[formal, body, caller, ((3, 2), (3, 3))])
            .await;
        client.assert_refused(0, 14, "Can't rename `width` to `size`: `w =` at test.R:4:3 would supply `...` instead of the renamed parameter.").await;
    })
    .await;
}

/// The main loop handles `rename()` synchronously, so it can't process a
/// cancellation message during the request. Cancel the database directly
/// to check that `respond()` returns `ContentModified`.
#[test]
fn test_cancelled_rename_asks_the_client_to_retry() {
    let code = "h <- function(width) width + size\n";
    let (state, uri) = make_state(test_path("test.R").as_str(), code);
    state.db().cancellation_token().cancel();

    let (response_tx, mut response_rx) = unbounded_channel::<RequestResponse<TestHandlers>>();
    let params = make_rename_params(&uri, 0, 14, "size");
    respond(
        response_tx,
        || handle_rename(params, &state),
        LspResponse::Rename,
    );
    let response = response_rx.try_recv().unwrap();
    let RequestResponse::Result(Err(LspError::JsonRpc(error))) = response else {
        panic!("Expected a jsonrpc error response");
    };
    assert_eq!(error.code, ErrorCode::ContentModified);
}

/// A line and a character, both counted from zero.
type Point = (u32, u32);

/// A test client that sends requests about `test.R`. Renames use `size` as the
/// new name.
struct RenameClient {
    wire: WireClient,
    uri: Uri,
    version: u32,
}

impl RenameClient {
    async fn open(&mut self, text: &str) {
        let document =
            json!({"uri": self.uri, "languageId": "r", "version": self.version, "text": text});
        self.notify("textDocument/didOpen", json!({"textDocument": document}))
            .await;
    }

    async fn change(&mut self, text: &str) {
        self.version += 1;
        let document = json!({"uri": self.uri, "version": self.version});
        let params = json!({"textDocument": document, "contentChanges": [{"text": text}]});
        self.notify("textDocument/didChange", params).await;
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.wire
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    async fn request(
        &mut self,
        method: &str,
        line: u32,
        character: u32,
        mut params: Value,
    ) -> Value {
        params["textDocument"] = json!({"uri": self.uri});
        params["position"] = json!({"line": line, "character": character});
        self.wire
            .send(json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}))
            .await;
        let response = self.wire.response().await;
        assert_eq!(response["id"], 2);
        response
    }

    async fn rename(&mut self, line: u32, character: u32) -> Value {
        let params = json!({"newName": "size"});
        self.request("textDocument/rename", line, character, params)
            .await
    }

    async fn assert_references(&mut self, line: u32, character: u32, ranges: &[(Point, Point)]) {
        let params = json!({"context": {"includeDeclaration": true}});
        let response = self
            .request("textDocument/references", line, character, params)
            .await;
        let locations: Vec<Location> = ranges
            .iter()
            .map(|&(start, end)| Location::new(self.uri.clone(), range(start, end)))
            .collect();
        assert_eq!(response["result"], json!(locations));
        assert_eq!(response.get("error"), None);
    }

    async fn assert_refused(&mut self, line: u32, character: u32, message: &str) {
        let response = self.rename(line, character).await;
        assert_eq!(response["error"]["message"], message);
        assert_eq!(response.get("result"), None);
    }

    async fn assert_edited(&mut self, line: u32, character: u32, ranges: &[(Point, Point)]) {
        let response = self.rename(line, character).await;
        let edits: Vec<TextEdit> = ranges
            .iter()
            .map(|&(start, end)| TextEdit {
                range: range(start, end),
                new_text: "size".to_string(),
            })
            .collect();
        let mut changes = serde_json::Map::new();
        changes.insert(self.uri.to_string(), json!(edits));
        assert_eq!(response["result"], json!({"changes": changes}));
        assert_eq!(response.get("error"), None);
    }
}

async fn with_rename_client(run: impl AsyncFnOnce(RenameClient)) {
    let (client, server) = duplex(64 * 1024);
    let (read, write) = split(server);
    let server = serve(
        read,
        write,
        TestHandlers,
        RExecutable::NotFound,
        |_events| {},
        |builder| builder,
    );
    let client = async move {
        let mut wire = WireClient::new(client);
        wire.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})).await;
        assert_eq!(wire.response().await["id"], 1);
        let uri = test_path("test.R").as_str().parse().unwrap();
        run(RenameClient {
            wire,
            uri,
            version: 1,
        })
        .await;
    };
    let (served, ()) = timeout(Duration::from_secs(20), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
    assert!(served.is_ok());
}
