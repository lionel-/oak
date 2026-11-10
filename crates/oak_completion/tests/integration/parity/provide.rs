//! Ports of the tests in `crates/ark/src/lsp/completions/provide.rs`. Each
//! test keeps the name of the Ark test it ports.
//!
//! Ark's tests check which session slots the static pass requests. Oak
//! records [ContextKind::Extract] and `StringSite::Subset` without static
//! items, and retains the enclosing call for custom callbacks.

use oak_completion::ContextKind;
use oak_completion::ExtractOperator;
use oak_ide::ArgumentPosition;
use tower_lsp_server::ls_types::CompletionItemKind;

use super::general_at;
use super::kind_at;
use crate::support::complete;
use crate::support::item;
use crate::support::labels;

fn extract(object: &str, operator: ExtractOperator) -> Option<ContextKind> {
    Some(ContextKind::Extract {
        object: object.to_string(),
        operator,
        call: None,
    })
}

#[test]
fn test_dollar_is_empty_without_session() {
    assert_eq!(kind_at("foo$<|>"), extract("foo", ExtractOperator::Dollar));
    assert_eq!(labels(&complete("foo$<|>")), Vec::<&str>::new());
}

#[test]
fn test_at_is_empty_without_session() {
    assert_eq!(kind_at("foo@<|>"), extract("foo", ExtractOperator::At));
    assert_eq!(labels(&complete("foo@<|>")), Vec::<&str>::new());
}

#[test]
fn test_call_argument_reaches_composite_sources_without_session() {
    let code = "arg_value <- 1\nf(arg<|>)";

    // Recording a possible custom callback must not suppress ordinary names.
    let general = general_at(code);
    let Some(call) = &general.call else {
        panic!("no call");
    };
    assert_eq!(call.callee, "f");
    assert_eq!(call.position, ArgumentPosition::Name);
    assert!(general.names);

    let answer = complete(code);
    assert_eq!(
        item(&answer, "arg_value").kind,
        Some(CompletionItemKind::VARIABLE)
    );
}

#[test]
fn test_composite_without_session() {
    let general = general_at("<|>");
    assert_eq!(general.call, None);
    assert_eq!(general.pipe, None);
    assert_eq!(general.subset, None);
    assert!(general.names);

    let answer = complete("<|>");
    assert_eq!(
        item(&answer, "NULL").kind,
        Some(CompletionItemKind::KEYWORD)
    );
}

#[test]
fn test_static_answers_have_no_session_slots() {
    assert!(matches!(
        kind_at("#' @<|>"),
        Some(ContextKind::Roxygen { .. })
    ));
    assert!(matches!(
        kind_at("foo$<|>"),
        Some(ContextKind::Extract { .. })
    ));
    assert!(matches!(
        kind_at("foo::<|>"),
        Some(ContextKind::Namespace { .. })
    ));
}

/// See Ark's `test_custom_overrides_dollar()` for the session's answer.
#[test]
fn test_dollar_answers_when_custom_declines() {
    let Some(ContextKind::Extract {
        object,
        operator,
        call: Some(call),
    }) = kind_at("Sys.getenv(foo$<|>)")
    else {
        panic!("expected an extraction inside a call");
    };
    assert_eq!(object, "foo");
    assert_eq!(operator, ExtractOperator::Dollar);
    assert_eq!(call.callee, "Sys.getenv");

    assert_eq!(labels(&complete("Sys.getenv(foo$<|>)")), Vec::<&str>::new());
}
