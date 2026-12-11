use aether_parser::parse;
use aether_parser::RParserOptions;

use super::*;

fn parse_text(text: &str) -> ParsedStub {
    let parsed = parse(text, RParserOptions::default());
    assert!(!parsed.has_errors());
    parse_stub(&parsed.tree())
}

fn messages(text: &str) -> Vec<String> {
    parse_text(text)
        .diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

fn names(stub: &ParsedStub) -> Vec<&str> {
    stub.declarations().map(|(name, _)| name).collect()
}

#[test]
fn test_every_bundled_stub_parses_without_diagnostics() {
    for package in packages() {
        let Some(text) = text(package) else {
            panic!("no text for `{package}`");
        };
        let stub = parse_text(text);
        assert_eq!(stub.diagnostics(), &[]);
        assert!(stub.declarations().next().is_some());
    }
}

#[test]
fn test_text_by_package_name() {
    assert!(text("base").is_some());
    assert!(text("S7").is_some());
    assert_eq!(text("s7"), None);
    assert_eq!(text("dplyr"), None);
}

#[test]
fn test_declarations_by_function_name() {
    let stub = parse_text(
        "# header\n\nquote <- function(expr) {\n  declare(oak(expr = Quote))\n}\n\n`%<>%` <- function(lhs, rhs) declare(oak(BindingOperator(read = TRUE)))\n",
    );
    assert_eq!(stub.diagnostics(), &[]);
    assert_eq!(names(&stub), vec!["%<>%", "quote"]);
    let Some(quote) = stub.declaration("quote") else {
        panic!("no declaration for `quote`");
    };
    assert_eq!(quote.signature().formals()[0].name(), "expr");
    assert_eq!(stub.declaration("bquote"), None);
}

#[test]
fn test_statement_that_binds_no_function_is_a_diagnostic() {
    assert_eq!(messages("x <- 1\nf = function(x) declare(oak(x = Quote))\nlibrary(rlang)"), vec![
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
    ]);
}

#[test]
fn test_second_binding_is_a_diagnostic_and_the_first_is_kept() {
    let stub = parse_text(
        "f <- function(x) declare(oak(x = Quote))\nf <- function(y) declare(oak(y = Quote))",
    );
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec!["`f` is bound more than once."]
    );
    let Some(f) = stub.declaration("f") else {
        panic!("no declaration for `f`");
    };
    assert_eq!(f.signature().formals()[0].name(), "x");
}

#[test]
fn test_function_without_declaration_is_a_diagnostic() {
    let stub = parse_text("f <- function(x) x");
    assert_eq!(names(&stub), Vec::<&str>::new());
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec!["`f` has no `declare(oak(...))` as the first statement of its body."]
    );
}

#[test]
fn test_declaration_diagnostics_name_their_function() {
    let stub = parse_text("f <- function(x) declare(oak(x = Quote, Mutate(.(x))))");
    assert_eq!(names(&stub), vec!["f"]);
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec![
            "In `f`: Unknown word `Mutate`. A word outside Oak's core vocabulary is written with its package, as in `pkg::Mutate`."
        ]
    );
}
