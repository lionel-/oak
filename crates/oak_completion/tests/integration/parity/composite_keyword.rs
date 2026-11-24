//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/composite/keyword.rs`. Each test
//! keeps the name of the Ark test it ports. Expected keyword lists are
//! explicit here so changes to the source lists cannot alter the assertions.

use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionItemLabelDetails;

use crate::support::complete;

const BARE_KEYWORDS: &[&str] = &[
    "TRUE",
    "FALSE",
    "NULL",
    "Inf",
    "NaN",
    "NA",
    "NA_integer_",
    "NA_real_",
    "NA_complex_",
    "NA_character_",
    "if",
    "else",
    "repeat",
    "while",
    "function",
    "for",
    "in",
    "next",
    "break",
];

const SNIPPET_LABELS: &[&str] = &["if", "else", "repeat", "while", "fun", "for"];

#[test]
fn test_presence_bare_keywords() {
    let answer = complete("<|>");
    let keywords: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| item.kind == Some(CompletionItemKind::KEYWORD))
        .collect();

    let labels: Vec<&str> = keywords.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, BARE_KEYWORDS);

    for keyword in keywords {
        assert_eq!(
            keyword.label_details,
            Some(CompletionItemLabelDetails {
                detail: None,
                description: Some("[keyword]".to_string()),
            })
        );
    }
}

#[test]
fn test_presence_keyword_snippets() {
    let answer = complete("<|>");
    let labels: Vec<&str> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| item.kind == Some(CompletionItemKind::SNIPPET))
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, SNIPPET_LABELS);
}
