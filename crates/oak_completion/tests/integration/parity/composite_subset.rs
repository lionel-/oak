//! Port of `test_recognize_subset()` in
//! `crates/ark/src/lsp/completions/sources/composite/subset.rs`.

use oak_completion::SubsetOperator;
use oak_completion::SubsetSite;

use super::general_at;

fn subset_at(code: &str) -> Option<SubsetSite> {
    general_at(code).subset
}

fn site(object: &str, operator: SubsetOperator) -> Option<SubsetSite> {
    Some(SubsetSite {
        object: object.to_string(),
        operator,
    })
}

#[test]
fn test_recognize_subset() {
    assert_eq!(subset_at("foo[<|>]"), site("foo", SubsetOperator::Single));
    assert_eq!(subset_at("foo<|>[]"), None);
    assert_eq!(subset_at("foo[]<|>"), None);
    assert_eq!(subset_at("x[, c(<|>)]"), site("x", SubsetOperator::Single));
    assert_eq!(subset_at("x[[<|>]]"), site("x", SubsetOperator::Double));
}
