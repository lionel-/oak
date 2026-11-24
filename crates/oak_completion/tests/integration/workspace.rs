use oak_completion::CompletionAnswer;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::item;

const OTHER: &str = "workspace_fun <- function() 1\nwsvar <- 1\nWideName <- 2\n";

/// The answer at the cursor of `code` with `OTHER` open as another editor
/// file, which makes it a workspace file outside `code`'s reach.
fn complete_beside_other(code: &str) -> CompletionAnswer {
    let mut fixture = Fixture::new();
    fixture.open("other.R", OTHER);
    fixture.complete("test.R", code)
}

/// The workspace tier's labels: the answer's `VALUE` items, and its
/// functions from `OTHER`.
fn tier(answer: &CompletionAnswer) -> Vec<&str> {
    answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| {
            item.kind == Some(CompletionItemKind::VALUE) || item.label == "workspace_fun"
        })
        .map(|item| item.label.as_str())
        .collect()
}

#[test]
fn test_gated_without_typed_text() {
    let answer = complete_beside_other("<|>");
    assert_eq!(tier(&answer), Vec::<&str>::new());
    assert!(answer.incompleteness.workspace_tier);
}

#[test]
fn test_prefix_match_under_three_characters() {
    let answer = complete_beside_other("w<|>");
    assert_eq!(tier(&answer), vec!["WideName", "workspace_fun", "wsvar"]);
    assert!(answer.incompleteness.workspace_tier);

    let answer = complete_beside_other("ws<|>");
    assert_eq!(tier(&answer), vec!["wsvar"]);

    // A subsequence isn't enough under three characters
    let answer = complete_beside_other("wf<|>");
    assert_eq!(tier(&answer), Vec::<&str>::new());
}

#[test]
fn test_fuzzy_match_from_three_characters() {
    let answer = complete_beside_other("wfn<|>");
    assert_eq!(tier(&answer), vec!["workspace_fun"]);
    assert!(answer.incompleteness.workspace_tier);
}

#[test]
fn test_uppercase_typed_text_matches_case() {
    let answer = complete_beside_other("W<|>");
    assert_eq!(tier(&answer), vec!["WideName"]);

    let answer = complete_beside_other("wid<|>");
    assert_eq!(tier(&answer), vec!["WideName"]);
}

#[test]
fn test_backquoted_typed_text_matches_without_its_backquotes() {
    let offered = |code: &str| {
        let mut fixture = Fixture::new();
        fixture.open("other.R", "`my fun` <- function(x) x\n");
        let answer = fixture.complete("test.R", code);
        answer
            .documented_items()
            .iter()
            .any(|entry| entry.item.label == "my fun")
    };

    assert!(offered("my<|>"));
    assert!(offered("`my<|>"));
    assert!(offered("`my f<|>"));
    assert!(offered("`my f<|>un`"));
    assert!(!offered("`mf<|>"));
}

#[test]
fn test_workspace_items() {
    let answer = complete_beside_other("w<|>");

    let function = item(&answer, "workspace_fun");
    assert_eq!(function.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(function.insert_text.as_deref(), Some("workspace_fun($0)"));
    let Some(Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    })) = &function.documentation
    else {
        panic!("expected Markdown documentation");
    };
    assert!(value.starts_with("Defined in `"));
    assert!(value.ends_with("other.R`."));

    assert_eq!(item(&answer, "wsvar").kind, Some(CompletionItemKind::VALUE));
}

#[test]
fn test_names_in_scope_are_left_out() {
    // `wsvar` comes once, as the local variable
    let answer = complete_beside_other("wsvar <- 2\nw<|>");
    let kinds: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| item.label == "wsvar")
        .map(|item| item.kind)
        .collect();
    assert_eq!(kinds, vec![Some(CompletionItemKind::VARIABLE)]);
}

#[test]
fn test_request_file_is_left_out() {
    // A top-level name below the cursor is out of scope, and stays out
    let answer = complete_beside_other("w<|>\nwlater <- 1");
    assert!(
        !answer
            .documented_items()
            .iter()
            .any(|entry| entry.item.label == "wlater")
    );
}

#[test]
fn test_only_at_plain_name_positions() {
    let answer = complete_beside_other("f <- function(x) 1\nf(<|>)");
    assert!(!answer.incompleteness.workspace_tier);

    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(wsvar)\n",
        ..Default::default()
    }]);
    fixture.open("other.R", OTHER);
    let answer = fixture.complete("test.R", "pkg::w<|>");
    assert!(!answer.incompleteness.workspace_tier);
    assert_eq!(tier(&answer), Vec::<&str>::new());

    let answer = complete_beside_other("foo$w<|>");
    assert!(!answer.incompleteness.workspace_tier);

    let answer = complete_beside_other("\"w<|>\"");
    assert!(!answer.incompleteness.workspace_tier);
}
