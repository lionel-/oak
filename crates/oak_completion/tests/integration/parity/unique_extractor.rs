//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/unique/extractor.rs`. Each test
//! keeps the name of the Ark test it ports.

use oak_completion::ContextKind;
use oak_completion::ExtractOperator;

use super::kind_at;

fn extract(object: &str) -> Option<ContextKind> {
    Some(ContextKind::Extract {
        object: object.to_string(),
        operator: ExtractOperator::Dollar,
        call: None,
    })
}

#[test]
fn test_dollar_slot() {
    assert_eq!(kind_at("foo$<|>"), extract("foo"));

    // Oak records the call expression. Ark's session evaluator rejects
    // function calls in extractor objects.
    assert_eq!(
        kind_at("list(a = 1, b = 2)$<|>"),
        extract("list(a = 1, b = 2)")
    );

    // Typed member text does not change the object to evaluate.
    assert_eq!(kind_at("foo$abc<|>"), extract("foo"));
    assert_eq!(kind_at("foo$a<|>bc"), extract("foo"));
}

#[test]
fn test_dollar_slot_before_the_dollar() {
    // The object position before `$` remains eligible for ordinary names.
    assert!(matches!(
        kind_at("foo<|>$"),
        Some(ContextKind::General(general)) if general.names
    ));
}
