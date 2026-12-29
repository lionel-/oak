//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/unique/custom.rs`. Each test keeps
//! the name of the Ark test it ports.
//!
//! Ark's custom request carries argument names, the unnamed-argument count,
//! the active name and a string-context flag. Oak retains the call and its
//! arguments on the context, from which a host can derive those inputs.

use oak_ide::ArgumentPosition;
use oak_ide::CallSite;
use oak_ide::PipePlacement;

use super::general_at;
use crate::support::argument;
use crate::support::bare_topic;
use crate::support::range;

#[test]
fn test_custom_request() {
    let general = general_at("Sys.setenv(AAA = <|>)");
    assert_eq!(
        general.call,
        Some(CallSite {
            callee: String::from("Sys.setenv"),
            callee_range: range(0, 10),
            topic: bare_topic("Sys.setenv"),
            arguments: vec![argument(Some("AAA"), None, 11, 16)],
            active: 0,
            position: ArgumentPosition::Value,
            pipe: PipePlacement::None,
        })
    );
}

#[test]
fn test_no_custom_request_outside_call() {
    assert_eq!(general_at("foo<|>").call, None);
    assert_eq!(general_at("Sys.getenv()<|>").call, None);
}
