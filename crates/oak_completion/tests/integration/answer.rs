use oak_completion::Candidates;
use oak_completion::CompletionAnswer;
use oak_completion::Exactness;
use oak_completion::Fit;
use oak_completion::NameShape;
use oak_completion::Origin;
use oak_completion::Reach;
use oak_completion::Relevance;
use oak_completion::Source;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;

use crate::support::labels;

fn item(label: &str, kind: CompletionItemKind) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        ..Default::default()
    }
}

fn detailed(label: &str, kind: CompletionItemKind, detail: &str) -> CompletionItem {
    CompletionItem {
        detail: Some(detail.to_string()),
        ..item(label, kind)
    }
}

fn relevance(origin: Origin) -> Relevance {
    Relevance {
        fit: Fit::General,
        exact: Exactness::Partial,
        reach: Reach::Visible,
        shape: NameShape::Word,
        origin,
    }
}

fn answer(candidates: Vec<(Relevance, CompletionItem)>) -> CompletionAnswer {
    let mut out = Candidates::default();
    for (relevance, item) in candidates {
        out.push(Source::Names, relevance, item);
    }
    CompletionAnswer::new(out)
}

fn details(answer: &CompletionAnswer) -> Vec<Option<&str>> {
    answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .map(|item| item.detail.as_deref())
        .collect()
}

#[test]
fn test_object_kinds_collide_and_relevance_wins() {
    // The same R object as a package export, a local variable and a
    // workspace name. The local one is the most relevant even though it
    // comes second.
    let answer = answer(vec![
        (
            relevance(Origin::Package),
            detailed("x", CompletionItemKind::STRUCT, "package"),
        ),
        (
            relevance(Origin::File),
            detailed("x", CompletionItemKind::VARIABLE, "file"),
        ),
        (
            relevance(Origin::Workspace),
            detailed("x", CompletionItemKind::VALUE, "workspace"),
        ),
    ]);
    assert_eq!(details(&answer), vec![Some("file")]);
    assert_eq!(
        answer.documented_items()[0].item.kind,
        Some(CompletionItemKind::VARIABLE)
    );
}

#[test]
fn test_equally_relevant_collision_keeps_the_first() {
    let answer = answer(vec![
        (
            relevance(Origin::File),
            detailed("x", CompletionItemKind::VARIABLE, "first"),
        ),
        (
            relevance(Origin::File),
            detailed("x", CompletionItemKind::STRUCT, "second"),
        ),
    ]);
    assert_eq!(details(&answer), vec![Some("first")]);
}

#[test]
fn test_objects_with_different_insert_text_are_kept() {
    // A quoted subset column and an unquoted object of the same name
    let quoted = CompletionItem {
        insert_text: Some("\"x\"".to_string()),
        ..item("x", CompletionItemKind::VARIABLE)
    };
    let answer = answer(vec![
        (relevance(Origin::File), quoted),
        (
            relevance(Origin::Package),
            item("x", CompletionItemKind::STRUCT),
        ),
    ]);
    assert_eq!(labels(&answer), vec!["x", "x"]);
    assert_eq!(
        answer.documented_items()[0].item.insert_text.as_deref(),
        Some("\"x\"")
    );
    assert_eq!(
        answer.documented_items()[1].item.kind,
        Some(CompletionItemKind::STRUCT)
    );
}

#[test]
fn test_same_label_with_other_kinds_is_kept() {
    let answer = answer(vec![
        (
            relevance(Origin::Keyword),
            item("for", CompletionItemKind::KEYWORD),
        ),
        (
            relevance(Origin::Keyword),
            item("for", CompletionItemKind::SNIPPET),
        ),
        (
            relevance(Origin::Package),
            item("glue", CompletionItemKind::MODULE),
        ),
        (
            relevance(Origin::Package),
            item("glue", CompletionItemKind::FUNCTION),
        ),
    ]);
    let kinds: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| entry.item.kind)
        .collect();
    assert_eq!(kinds, vec![
        Some(CompletionItemKind::KEYWORD),
        Some(CompletionItemKind::SNIPPET),
        Some(CompletionItemKind::MODULE),
        Some(CompletionItemKind::FUNCTION),
    ]);
}

#[test]
fn test_function_insert_text_is_not_part_of_the_key() {
    let called = CompletionItem {
        insert_text: Some("f($0)".to_string()),
        ..detailed("f", CompletionItemKind::FUNCTION, "package")
    };
    let answer = answer(vec![
        (relevance(Origin::Package), called),
        (
            relevance(Origin::File),
            detailed("f", CompletionItemKind::FUNCTION, "file"),
        ),
    ]);
    assert_eq!(details(&answer), vec![Some("file")]);
}

#[test]
fn test_sort_text_is_the_rank() {
    let specific = Relevance {
        fit: Fit::Specific,
        ..relevance(Origin::File)
    };

    let answer = answer(vec![
        (
            relevance(Origin::File),
            item("general", CompletionItemKind::VARIABLE),
        ),
        (specific, item("specific", CompletionItemKind::FIELD)),
    ]);

    assert_eq!(labels(&answer), vec!["specific", "general"]);
    let sort_texts: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .map(|item| item.sort_text.as_deref())
        .collect();
    assert_eq!(sort_texts, vec![Some("0"), Some("1")]);
}

#[test]
fn test_sort_text_is_padded_to_the_rank_width() {
    let candidates = (0..10)
        .map(|index| {
            (
                relevance(Origin::File),
                item(&format!("x{index}"), CompletionItemKind::VARIABLE),
            )
        })
        .collect();
    let answer = answer(candidates);
    assert_eq!(
        answer.documented_items()[0].item.sort_text.as_deref(),
        Some("00")
    );
    assert_eq!(
        answer.documented_items()[9].item.sort_text.as_deref(),
        Some("09")
    );
}
