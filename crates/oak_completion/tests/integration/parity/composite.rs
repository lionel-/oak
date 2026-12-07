//! Ports of the tests in `crates/ark/src/lsp/completions/sources/composite.rs`.
//! Each test keeps the name of the Ark test it ports.
//!
//! Ark merges static items and session replies by source order. These tests
//! build [Candidates] with [`Candidates::push_host()`], each named after the
//! source it stands for, since ranking reads only the relevance. Search path
//! candidates use [Reach::Visible] and [Origin::Package], and collisions keep
//! the most relevant candidate.

use oak_completion::ArgumentsStatus;
use oak_completion::Candidates;
use oak_completion::CompletionAnswer;
use oak_completion::Exactness;
use oak_completion::Fit;
use oak_completion::NameShape;
use oak_completion::Origin;
use oak_completion::Reach;
use oak_completion::Reference;
use oak_completion::Relevance;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;

use crate::support::complete;
use crate::support::context;
use crate::support::context_at;
use crate::support::general;
use crate::support::labels;
use crate::support::name;
use crate::support::no_name;
use crate::support::typed;

fn item(label: &str, kind: CompletionItemKind, detail: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        detail: Some(detail.to_string()),
        ..Default::default()
    }
}

fn relevance(reach: Reach, origin: Origin) -> Relevance {
    Relevance {
        fit: Fit::General,
        exact: Exactness::Partial,
        reach,
        shape: NameShape::Word,
        origin,
    }
}

fn search_path_relevance() -> Relevance {
    relevance(Reach::Visible, Origin::Package)
}

fn document_relevance() -> Relevance {
    relevance(Reach::Visible, Origin::File)
}

fn workspace_relevance() -> Relevance {
    relevance(Reach::Workspace, Origin::Workspace)
}

#[test]
fn test_completions_on_anonymous_node_keywords() {
    // A keyword can prefix a longer name, as `for` does in `forcats`.
    for keyword in ["if", "for", "while"] {
        let code = format!("{keyword}<|>");
        let end = keyword.len() as u32;
        assert_eq!(
            context_at(&code),
            context(
                general(None, None, None, true),
                end,
                typed(0, keyword),
                name(keyword, 0, Reference::Call, ArgumentsStatus::Absent, true)
            )
        );
        assert_eq!(labels(&complete(&code))[0], keyword);
    }
}

#[test]
fn test_get_completions_on_empty_document() {
    assert_eq!(
        context_at("<|>"),
        context(
            general(None, None, None, true),
            0,
            None,
            no_name(0, Reference::Call)
        )
    );
    assert!(!complete("<|>").documented_items().is_empty());
}

#[test]
fn test_get_completions_on_empty_line_in_non_empty_document() {
    let code = "x <- 1:3\n<|>\nrnorm(3)";
    assert_eq!(
        context_at(code),
        context(
            general(None, None, None, true),
            9,
            None,
            no_name(9, Reference::Call)
        )
    );
    assert!(!complete(code).documented_items().is_empty());
}

// Ark keeps a document variable at the search path duplicate's list position.
// Oak ranks the surviving variable by its own relevance, ahead of package names.
#[test]
fn test_session_search_path_item_is_replaced_by_document_variable() {
    let mut candidates = Candidates::default();
    candidates.push_host(
        "document",
        document_relevance(),
        item("outPath", CompletionItemKind::VARIABLE, "document"),
        None,
    );
    candidates.push_host(
        "search_path",
        search_path_relevance(),
        item("outPath", CompletionItemKind::STRUCT, "search path"),
        None,
    );
    candidates.push_host(
        "search_path",
        search_path_relevance(),
        item("outer", CompletionItemKind::FUNCTION, "search path"),
        None,
    );

    let answer = CompletionAnswer::new(candidates);
    assert_eq!(labels(&answer), vec!["outPath", "outer"]);
    assert_eq!(
        answer.documented_items()[0].item.kind,
        Some(CompletionItemKind::VARIABLE)
    );
}

#[test]
fn test_search_path_function_wins_over_workspace_function() {
    let mut candidates = Candidates::default();
    candidates.push_host(
        "workspace",
        workspace_relevance(),
        item("ark_fn", CompletionItemKind::FUNCTION, "workspace"),
        None,
    );
    candidates.push_host(
        "search_path",
        search_path_relevance(),
        item("ark_fn", CompletionItemKind::FUNCTION, "search path"),
        None,
    );

    let answer = CompletionAnswer::new(candidates);
    assert_eq!(answer.documented_items().len(), 1);
    assert_eq!(
        answer.documented_items()[0].item.detail.as_deref(),
        Some("search path")
    );
}

// Ark checks the surviving item's `4-` sort prefix. Oak uses its rank.
#[test]
fn test_object_without_variable_collision_keeps_own_sort_bin() {
    let mut candidates = Candidates::default();
    candidates.push_host(
        "search_path",
        search_path_relevance(),
        item("outPath", CompletionItemKind::STRUCT, "search path"),
        None,
    );
    candidates.push_host(
        "workspace",
        workspace_relevance(),
        item("outPath", CompletionItemKind::VALUE, "workspace"),
        None,
    );

    let answer = CompletionAnswer::new(candidates);
    assert_eq!(answer.documented_items().len(), 1);
    assert_eq!(
        answer.documented_items()[0].item.kind,
        Some(CompletionItemKind::STRUCT)
    );
    assert_eq!(
        answer.documented_items()[0].item.sort_text.as_deref(),
        Some("0")
    );
}
