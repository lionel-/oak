//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/composite/call.rs`. Each test
//! keeps the name of the Ark test it ports.
//!
//! Ark requests session formals in argument-name positions. Oak records the
//! call in `GeneralContext::call`, including value positions for custom
//! callbacks, but offers formals only at [ArgumentPosition::Name].

use oak_completion::Dispatch;
use oak_ide::ArgumentPosition;
use tower_lsp_server::ls_types::CompletionItemKind;

use super::general_at;
use crate::support::complete;

#[test]
fn test_call_request() {
    let general = general_at("match(1, tab<|>)");
    assert_eq!(general.call.as_ref().unwrap().callee, "match");
    assert_eq!(general.dispatch(), Dispatch::FirstArgument("1"));

    // The pipe root comes before an explicit first argument, unless `_` puts it
    // elsewhere. Ark's test has only the first case.
    let general = general_at("x |> match(1, tab<|>)");
    assert_eq!(general.dispatch(), Dispatch::PipeRoot("x"));
    let general = general_at("x |> match(1, tab<|>, table = _)");
    assert_eq!(general.dispatch(), Dispatch::FirstArgument("1"));

    let general = general_at("match(x = 1, tab<|>)");
    assert_eq!(general.dispatch(), Dispatch::None);
}

#[test]
fn test_no_call_request_in_value_position() {
    for code in [
        "match(x = <|>)",
        "match(x =<|>)",
        "match(\n  x = <|>\n)",
        "match(\n  x =<|>\n)",
    ] {
        let general = general_at(code);
        assert_eq!(
            general.call.map(|call| call.position),
            Some(ArgumentPosition::Value)
        );

        let answer = complete(&format!("match <- function(x, table) NULL\n{code}"));
        assert!(
            answer
                .documented_items()
                .iter()
                .map(|entry| &entry.item)
                .all(|item| item.kind != Some(CompletionItemKind::FIELD))
        );
    }
}
