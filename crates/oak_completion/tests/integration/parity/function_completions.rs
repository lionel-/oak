//! Ports of `crates/ark/src/lsp/completions/tests/function_completions.rs`.
//! Each test keeps the name of the Ark test it ports.
//!
//! Ark's session-backed tests complete base R functions from the search
//! path. Oak has no session, so these tests attach a synthetic `pkg` with
//! `library(pkg)` before the snippet. Fetched sources identify its names as
//! functions.

use oak_completion::CompletionAnswer;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::InsertTextFormat;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::item;
use crate::support::labels;

const PKG_NAMESPACE: &str = "export(adist, aspell, abbreviate, any, dir, toupper)\n";
const PKG_SOURCES: &[(&str, &str)] = &[(
    "pkg.R",
    "adist <- function(x, y = NULL) NULL\n\
     aspell <- function(files) NULL\n\
     abbreviate <- function(names.arg, minlength = 4L) NULL\n\
     any <- function(..., na.rm = FALSE) NULL\n\
     dir <- function(path = \".\") NULL\n\
     toupper <- function(x) NULL\n",
)];

/// The answer at the cursor of `code`, with `pkg` installed and its sources
/// fetched, as Ark's `static_items_with_test_package()`.
fn complete_with_pkg(code: &str) -> CompletionAnswer {
    complete_with_pkg_sources(code, PKG_SOURCES)
}

fn complete_with_pkg_sources(code: &str, sources: &[(&str, &str)]) -> CompletionAnswer {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: PKG_NAMESPACE,
        sources,
        ..Default::default()
    }]);
    fixture.complete("test.R", code)
}

/// The answer at the cursor of `code` with `pkg` attached on the line
/// before, standing in for a session's search path.
fn complete_attached(code: &str) -> CompletionAnswer {
    complete_with_pkg(&format!("library(pkg)\n{code}"))
}

fn assert_text_edit(item: &CompletionItem, expected_text: &str) {
    assert!(item.insert_text.is_none());
    match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => assert_eq!(edit.new_text, expected_text),
        edit => panic!("expected a text edit, got {edit:?}"),
    }
}

fn assert_has_parameter_hints(item: &CompletionItem) {
    assert_eq!(
        item.command
            .as_ref()
            .map(|command| command.command.as_str()),
        Some("editor.action.triggerParameterHints")
    );
}

fn assert_called(item: &CompletionItem, insert_text: &str) {
    assert_eq!(item.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(item.insert_text.as_deref(), Some(insert_text));
    assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_has_parameter_hints(item);
}

fn assert_referenced(item: &CompletionItem, insert_text: &str) {
    assert_eq!(item.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(item.insert_text.as_deref(), Some(insert_text));
    assert_eq!(item.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
    assert_eq!(item.command, None);
}

/// Ark's `assert_sort_text_has_priority_prefix()` checks a `0-` sort prefix
/// for an item that consumes an existing name. Oak ranks that exact match
/// first and uses the rank as `sort_text`.
fn assert_ranked_first(answer: &CompletionAnswer, label: &str) {
    assert_eq!(labels(answer)[0], label);
    assert_eq!(item(answer, label).sort_text.as_deref(), Some("0"));
}

// function_call_tests

#[test]
fn test_basic_call() {
    let answer = complete_attached("a<|>");
    assert_called(item(&answer, "abbreviate"), "abbreviate($0)");
}

#[test]
fn test_call_with_namespace() {
    let answer = complete_with_pkg("pkg::a<|>");
    assert_called(item(&answer, "adist"), "adist($0)");
}

#[test]
fn test_call_inside_call() {
    let answer = complete_attached("rev(tou<|>");
    assert_called(item(&answer, "toupper"), "toupper($0)");
}

#[test]
fn test_call_exact_match() {
    let answer = complete_attached("dir<|>");
    assert_called(item(&answer, "dir"), "dir($0)");
}

// function_reference_tests

#[test]
fn test_basic_reference() {
    let answer = complete_attached("debug(a<|>)");
    assert_referenced(item(&answer, "any"), "any");
}

#[test]
fn test_unary_help() {
    let answer = complete_attached("?a<|>");
    assert_referenced(item(&answer, "any"), "any");
}

#[test]
fn test_reference_with_namespace() {
    let answer = complete_with_pkg("debug(pkg::a<|>)");
    assert_referenced(item(&answer, "adist"), "adist");
}

#[test]
fn test_reference_text_match() {
    let answer = complete_attached("debug(any<|>)");
    assert_referenced(item(&answer, "any"), "any");
}

// namespace_post_hoc_tests

#[test]
fn test_function_call_with_post_hoc_namespace() {
    let answer = complete_with_pkg("pkg::<|>adist");

    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist");
    assert_ranked_first(&answer, "adist");
    assert_eq!(adist.preselect, Some(true));

    assert_called(item(&answer, "aspell"), "aspell($0)");
}

#[test]
fn test_function_call_with_post_hoc_namespace_empty_arguments() {
    let answer = complete_with_pkg("pkg::<|>adist()");
    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist(");
    assert_has_parameter_hints(adist);
}

// Ark's test uses empty arguments despite its name. Preserve that snippet.
#[test]
fn test_function_call_with_post_hoc_namespace_nonempty_arguments() {
    let answer = complete_with_pkg("pkg::<|>adist()");
    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist(");
    assert_has_parameter_hints(adist);
}

#[test]
fn test_reference_with_post_hoc_namespace() {
    let answer = complete_with_pkg("debug(pkg::<|>adist)");
    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist");
}

// Without fetched sources the kind is unknown, but accepting the item must
// still consume the existing name rather than insert a second copy.
#[test]
fn test_post_hoc_namespace_before_sources_are_fetched() {
    for code in ["pkg::<|>adist", "pkg::<|>adist()", "debug(pkg::<|>adist)"] {
        let answer = complete_with_pkg_sources(code, &[]);
        let adist = item(&answer, "adist");
        assert_eq!(adist.kind, Some(CompletionItemKind::STRUCT));
        assert_text_edit(adist, "adist");
        assert_ranked_first(&answer, "adist");
        assert_eq!(adist.preselect, Some(true));
    }
}

// empty_args_tests

// At `|()`, Ark offers nothing because `(` is not identifier-like. Oak
// treats the position before `(` as a name position. Air parses the `()` as
// a parenthesized expression, but a function typed there takes it as its
// arguments, so accepting a function edits its `(` as at `a|()`.
#[test]
fn test_empty_parentheses_no_function() {
    let answer = complete_attached("<|>()");
    let abbreviate = item(&answer, "abbreviate");
    assert_eq!(abbreviate.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(abbreviate, "abbreviate(");
    assert_has_parameter_hints(abbreviate);
}

#[test]
fn test_function_name_with_empty_parentheses() {
    let answer = complete_attached("a<|>()");
    let abbreviate = item(&answer, "abbreviate");
    assert_eq!(abbreviate.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(abbreviate, "abbreviate(");
    assert_has_parameter_hints(abbreviate);
}

#[test]
fn test_namespace_function_with_empty_parentheses() {
    let answer = complete_with_pkg("pkg::<|>adist()");
    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist(");
}

// nonempty_args_tests

#[test]
fn test_function_name_with_nonempty_parentheses() {
    let answer = complete_attached("a<|>(\"hello\", width=10)");
    let abbreviate = item(&answer, "abbreviate");
    assert_eq!(abbreviate.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(abbreviate, "abbreviate(");
    assert_eq!(abbreviate.command, None);
}

#[test]
fn test_namespace_function_with_nonempty_parentheses() {
    let answer = complete_with_pkg("pkg::a<|>(\"hi\", \"bye\")");
    let adist = item(&answer, "adist");
    assert_eq!(adist.kind, Some(CompletionItemKind::FUNCTION));
    assert_text_edit(adist, "adist(");
    assert_eq!(adist.command, None);
}
