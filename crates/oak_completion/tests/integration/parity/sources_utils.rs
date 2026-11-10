//! Port of `test_call_node_position_type()` in
//! `crates/ark/src/lsp/completions/sources/utils.rs`.
//!
//! Ark's `CallNodePositionType::Outside` corresponds to no call site. `Name`
//! and `Value` retain their meanings. `Ambiguous`, where a typed name could
//! become an argument name or a value, maps to [ArgumentPosition::Name] and
//! allows both formals and names in scope.

use oak_ide::ArgumentPosition;

use super::general_at;

fn position_at(code: &str) -> Option<ArgumentPosition> {
    general_at(code).call.map(|call| call.position)
}

#[test]
fn test_call_node_position_type() {
    assert_eq!(position_at("fn <|>()"), None);

    assert_eq!(position_at("fn()<|>"), None);

    assert_eq!(position_at("fn(<|>)"), Some(ArgumentPosition::Name));

    // A lone name can become an argument name or a value.
    assert_eq!(position_at("fn(x<|>)"), Some(ArgumentPosition::Name));
    assert_eq!(position_at("fn(1, x<|>)"), Some(ArgumentPosition::Name));

    assert_eq!(position_at("fn(x,<|> )"), Some(ArgumentPosition::Name));

    assert_eq!(position_at("fn(x, <|>)"), Some(ArgumentPosition::Name));

    assert_eq!(position_at("fn(x =<|> )"), Some(ArgumentPosition::Value));

    assert_eq!(position_at("fn(1<|> + 1)"), Some(ArgumentPosition::Value));
    assert_eq!(position_at("fn(1 + 1<|>)"), Some(ArgumentPosition::Value));

    // Before an existing value, an argument name can still be inserted.
    assert_eq!(position_at("fn(1, <|>1 + 1)"), Some(ArgumentPosition::Name));

    assert_eq!(position_at("fn(x <|>)"), Some(ArgumentPosition::Value));

    // Whitespace after the cursor does not disambiguate a lone name.
    assert_eq!(position_at("fn(x<|> )"), Some(ArgumentPosition::Name));

    assert_eq!(position_at("fn(\n  <|>\n)"), Some(ArgumentPosition::Name));
}
