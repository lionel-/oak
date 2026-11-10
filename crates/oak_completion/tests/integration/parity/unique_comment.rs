//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/unique/comment.rs`. Each test
//! keeps the name of the Ark test it ports.

use oak_completion::ContextKind;

use super::kind_at;
use crate::support::Fixture;
use crate::support::labels;

#[test]
fn test_comment() {
    assert!(matches!(
        kind_at("m<|>ean()"),
        Some(ContextKind::General(_))
    ));

    assert_eq!(kind_at("#<|> mean"), None);
}

#[test]
fn test_roxygen_comment_while_working_on_roxygen2() {
    // A workspace roxygen2 uses `inst/roxygen2-tags.yml`. Installation puts
    // the tags file beside `DESCRIPTION`.
    let mut fixture = Fixture::new();
    fixture.write("DESCRIPTION", "Package: roxygen2\nVersion: 1.0.0\n");
    fixture.write(
        "inst/roxygen2-tags.yml",
        "\n- name: aliases\n  description: Add additional aliases to the topic.\n",
    );
    fixture.scan_workspace();

    let answer = fixture.complete("test.R", "#' @<|>");
    assert_eq!(labels(&answer), vec!["aliases"]);
}
