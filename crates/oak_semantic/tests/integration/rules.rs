//! One test per inference rule, read through `SemanticModel::type_at()`.

use std::thread;

use oak_db::OakDatabase;

use crate::support::install_package;
use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;

#[test]
fn test_literals_read_as_the_evaluator_reads_them() {
    assert_eq!(
        type_in("x <- \"helpers.R\"\nx\n", "x"),
        shown("\"helpers.R\"")
    );
    assert_eq!(type_in("x <- TRUE\nx\n", "x"), shown("TRUE"));
    assert_eq!(type_in("x <- 1L\nx\n", "x"), shown("1L"));
    assert_eq!(type_in("x <- 1\nx\n", "x"), shown("1"));
    assert_eq!(type_in("x <- -2.5\nx\n", "x"), shown("-2.5"));
    assert_eq!(type_in("x <- NA\nx\n", "x"), shown("NA"));
    assert_eq!(
        type_in("x <- NA_character_\nx\n", "x"),
        shown("NA_character_")
    );
    assert_eq!(type_in("x <- Inf\nx\n", "x"), shown("Inf"));
}

#[test]
fn test_literal_the_evaluator_declines_is_unknown() {
    assert_eq!(
        type_in("x <- 0.1234567890123456789\nx\n", "x"),
        shown("Unknown")
    );
}

#[test]
fn test_null() {
    assert_eq!(type_in("x <- NULL\nx\n", "x"), shown("NULL"));
}

#[test]
fn test_attached_type_only_environment_result() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "rlang", Some(&["env"]), &[]);
    let file = upsert(&mut db, "test.R", "library(rlang); e <- env(x = 1); e");
    assert_eq!(type_at(&db, file, "e"), shown("environment"));
}

#[test]
fn test_declared_environment_results() {
    for call in [
        "environment()",
        "globalenv()",
        "new.env(hash = FALSE)",
        "parent.frame()",
        "parent.frame(1)",
        "rlang::current_env()",
        "rlang::global_env()",
        "rlang::caller_env(2)",
        "rlang::env(x = 1)",
    ] {
        assert_eq!(
            type_in(&format!("e <- {call}\ne\n"), "e\n"),
            shown("environment")
        );
    }
    for call in [
        "environment(NULL)",
        "environment(sum)",
        "globalenv(1)",
        "new.env(bad = 1)",
    ] {
        assert_eq!(
            type_in(&format!("e <- {call}\ne\n"), "e\n"),
            shown("Unknown")
        );
    }
    assert_eq!(
        type_in(
            "if (flag) environment <- identity; e <- environment(); e",
            "e"
        ),
        shown("Unknown | environment")
    );
    assert_eq!(
        type_in("evalq(environment(), e)", "()"),
        shown("Unknown | environment")
    );
    assert_eq!(
        type_in("e <- if (flag) environment() else globalenv(); e", "e"),
        shown("environment")
    );
    assert_eq!(
        type_in("e <- if (flag) environment() else 1; e", "e"),
        shown("environment | 1")
    );
}

/// A skipped producer result must have environment type here. The call
/// head then names base `quote()`, and the scan records no write to `p`.
#[test]
fn test_environment_binding_is_skipped_by_scan_and_types() {
    let code = |call: &str| format!("p <- 'a.R'\nquote <- {call}\nquote\nquote(p <- 'b.R')\np\n");
    for code in [
        code("environment()"),
        code("globalenv()"),
        code("new.env()"),
        code("new.env(hash = FALSE)"),
        code("new.env(parent = g())"),
        code("parent.frame()"),
        code("parent.frame(1)"),
        code("rlang::current_env()"),
        code("rlang::caller_env(2)"),
        format!("f <- function(...) {{\n{}}}", code("new.env(...)")),
    ] {
        assert_eq!(type_in(&code, "quote\n"), shown("environment"));
        assert_eq!(
            type_in(&code, "quote("),
            shown("function(expr) -> .(substitute(expr))")
        );
        assert_eq!(type_in(&code, "p\n"), shown("\"a.R\""));
    }
    for call in ["environment(sum)", "new.env(bad = 1)"] {
        let code = code(call);
        assert_eq!(type_in(&code, "quote("), shown("Unknown"));
        assert_eq!(type_in(&code, "p\n"), shown("\"b.R\""));
    }
}

#[test]
fn test_environment_argument_precedes_the_block() {
    for call in [
        "evalq(e <- 3, e)",
        "local(e <- 3, e)",
        "eval(quote(e <- 3), e)",
    ] {
        let code = format!("e <- environment()\n{call}\ne\n");
        assert_eq!(type_in(&code, "e)"), shown("environment"));
        assert_eq!(type_in(&code, "e\n"), shown("3"));
    }
}

#[test]
fn test_c_of_known_values_folds() {
    assert_eq!(
        type_in("x <- c(\"a\", \"b\")\nx\n", "x"),
        shown("c(\"a\", \"b\")")
    );
    assert_eq!(
        type_in("x <- c(c(\"a\"), \"b\")\nx\n", "x"),
        shown("c(\"a\", \"b\")")
    );
    assert_eq!(type_in("x <- c(1, 2)\nx\n", "x"), shown("c(1, 2)"));
    assert_eq!(
        type_in("x <- c(\"a\", NA)\nx\n", "x"),
        shown("c(\"a\", NA)")
    );
    assert_eq!(type_in("x <- c()\nx\n", "x"), shown("NULL"));
}

#[test]
fn test_c_coerces_along_the_ladder() {
    assert_eq!(type_in("x <- c(TRUE, 2L)\nx\n", "x"), shown("c(1L, 2L)"));
    assert_eq!(
        type_in("x <- c(1L, \"a\")\nx\n", "x"),
        shown("c(\"1\", \"a\")")
    );
}

#[test]
fn test_c_reads_known_values_of_names() {
    assert_eq!(
        type_in("y <- \"a\"\nx <- c(y, \"b\")\nx\n", "x"),
        shown("c(\"a\", \"b\")")
    );
}

#[test]
fn test_c_of_a_name_whose_value_changes_inside_the_call_is_not_folded() {
    // The second `y` reads the reassigned, unknown value.
    assert_eq!(
        type_in("y <- \"a\"\nx <- c(y, {\n  y <- f()\n  y\n})\nx\n", "x\n"),
        shown("Unknown")
    );
}

#[test]
fn test_c_without_a_value_computes_on_widened_types() {
    // `1/3` has no arithmetic rule. The evaluator also declines nonintegral
    // double-to-character conversion, so `0.5` uses the widened type rule.
    assert_eq!(type_in("x <- c(1/3, \"a\")\nx\n", "x"), shown("Unknown"));
    assert_eq!(
        type_in("x <- c(0.5, \"a\")\nx\n", "x"),
        shown("character[2]")
    );
    assert_eq!(
        type_in("y <- if (k) c(1, 2) else 3\nx <- c(y, NA)\nx\n", "x"),
        shown("double[?, NA?]")
    );
    assert_eq!(
        type_in(
            "y <- if (k) \"a\" else \"b\"\nx <- c(y, \"c\", NULL)\nx\n",
            "x"
        ),
        shown("character[2]")
    );
}

#[test]
fn test_c_of_arguments_that_may_all_be_null_may_be_null() {
    // `c(NULL)` is `NULL`, so the result is `NULL` when every argument is.
    assert_eq!(
        type_in("y <- if (k) NULL else \"a\"\nx <- c(y)\nx\n", "x"),
        shown("NULL | character[?]")
    );
    assert_eq!(
        type_in("y <- if (k) NULL else \"a\"\nx <- c(y, NULL, y)\nx\n", "x"),
        shown("NULL | character[?]")
    );
    assert_eq!(
        type_in("y <- if (k) NULL else \"a\"\nx <- c(y, \"b\")\nx\n", "x"),
        shown("character[?]")
    );
}

#[test]
fn test_c_whose_storage_depends_on_null_arguments_is_unknown() {
    // When `y` is `NULL`, the result is `1L`.
    assert_eq!(
        type_in("y <- if (k) \"a\" else NULL\nx <- c(y, 1L)\nx\n", "x"),
        shown("Unknown")
    );
    assert_eq!(
        type_in(
            "y <- if (k) \"a\" else NULL\nz <- if (k) 1L else NULL\nx <- c(y, z)\nx\n",
            "x"
        ),
        shown("Unknown")
    );
    // The definite argument already has the highest storage.
    assert_eq!(
        type_in("y <- if (k) 1L else NULL\nx <- c(y, \"a\")\nx\n", "x"),
        shown("character[?]")
    );
}

#[test]
fn test_c_of_nan_may_be_na() {
    // `is.na(NaN)` is `TRUE`.
    assert_eq!(
        type_in("y <- if (k) NaN else 1\nx <- c(y, 2)\nx\n", "x"),
        shown("double[2, NA?]")
    );
}

#[test]
fn test_c_of_several_storages_in_one_argument_is_unknown() {
    assert_eq!(
        type_in("y <- if (k) 1L else 2\nx <- c(y, 3)\nx\n", "x"),
        shown("Unknown")
    );
}

#[test]
fn test_c_of_an_argument_with_an_unknown_member_keeps_the_known_result() {
    assert_eq!(
        type_in("y <- if (k) \"a\" else f()\nx <- c(y, \"b\")\nx\n", "x"),
        shown("character[2] | Unknown")
    );
    assert_eq!(
        type_in("y <- if (k) NULL else f()\nx <- c(y)\nx\n", "x"),
        shown("NULL | Unknown")
    );
    // `z` has two storage kinds, which this rule does not support.
    assert_eq!(
        type_in(
            "y <- if (k) \"a\" else f()\nz <- if (k) 1L else 2\nx <- c(y, z)\nx\n",
            "x"
        ),
        shown("Unknown")
    );
    // A bare `Unknown` argument has no known alternatives.
    assert_eq!(
        type_in("y <- if (k) \"a\" else f()\nx <- c(y, f())\nx\n", "x"),
        shown("Unknown")
    );
    // Here `stop()` makes the call `Never`, so only the `"z"` arm contributes.
    assert_eq!(
        type_in(
            "y <- if (k) \"a\" else f()\nx <- if (k) \"z\" else c(y, stop())\nx\n",
            "x"
        ),
        shown("\"z\"")
    );
}

#[test]
fn test_c_with_named_arguments_is_unknown() {
    assert_eq!(type_in("x <- c(a = 1)\nx\n", "x"), shown("Unknown"));
}

#[test]
fn test_qualified_c_folds() {
    assert_eq!(type_in("x <- base::c(1, 2)\nx\n", "x"), shown("c(1, 2)"));
}

#[test]
fn test_local_c_shadows_base() {
    assert_eq!(
        type_in("c <- function(...) NULL\nx <- c(1, 2)\nx\n", "x"),
        shown("Unknown")
    );
}

#[test]
fn test_if_is_the_union_of_its_arms() {
    assert_eq!(
        type_in("x <- if (k) \"a\" else \"b\"\nx\n", "x"),
        shown("\"a\" | \"b\"")
    );
    assert_eq!(
        type_in("x <- if (k) c(1, 2) else 3\nx\n", "x"),
        shown("c(1, 2) | 3")
    );
}

#[test]
fn test_if_with_an_unknown_arm_keeps_the_known_arm() {
    assert_eq!(
        type_in("x <- if (k) \"a\" else f()\nx\n", "x"),
        shown("\"a\" | Unknown")
    );
    assert_eq!(
        type_in("x <- if (k) f() else \"a\"\nx\n", "x"),
        shown("Unknown | \"a\"")
    );
}

#[test]
fn test_if_without_else_may_be_null() {
    assert_eq!(
        type_in("x <- if (k) \"a\"\nx\n", "x"),
        shown("\"a\" | NULL")
    );
}

#[test]
fn test_arm_ending_in_stop_is_never() {
    assert_eq!(
        type_in("x <- if (k) \"a\" else stop()\nx\n", "x"),
        shown("\"a\"")
    );
    assert_eq!(
        type_in(
            "x <- if (k) \"a\" else { message(\"no\"); stop(\"no\") }\nx\n",
            "x"
        ),
        shown("\"a\"")
    );
}

#[test]
fn test_braces_are_their_last_expression() {
    assert_eq!(type_in("x <- { 1; \"a\" }\nx\n", "x"), shown("\"a\""));
    assert_eq!(type_in("x <- {}\nx\n", "x"), shown("NULL"));
}

#[test]
fn test_parentheses_are_their_body() {
    assert_eq!(type_in("x <- (\"a\")\nx\n", "x"), shown("\"a\""));
}

#[test]
fn test_other_expressions_are_unknown() {
    assert_eq!(type_in("x <- 1 + 2\nx\n", "x"), shown("Unknown"));
    assert_eq!(type_in("x <- foo(1)\nx\n", "x"), shown("Unknown"));
}

#[test]
fn test_bound_name_has_the_bound_type() {
    assert_eq!(type_in("x <- \"a\"\n", "x"), shown("\"a\""));
    assert_eq!(type_in("\"a\" -> x\n", "x"), shown("\"a\""));
}

#[test]
fn test_subexpressions_have_types() {
    assert_eq!(type_in("x <- c(\"a\", NA)\n", "\"a\""), shown("\"a\""));
    assert_eq!(type_in("f(\"a\")\n", "\"a\""), shown("\"a\""));
    assert_eq!(type_in("x <- \"a\"\nf(x)\n", "x"), shown("\"a\""));
}

#[test]
fn test_offset_off_a_token_has_no_type() {
    assert_eq!(type_in("x <- 1\n\n# comment\n", "comment"), None);
}

#[test]
fn test_native_pipe_has_the_type_of_its_call() {
    // R parses `x |> f(y)` as `f(x, y)`.
    for (setup, piped, ordinary, ty) in [
        (
            "",
            "\"a\" |> c(\"b\")",
            "c(\"a\", \"b\")",
            "c(\"a\", \"b\")",
        ),
        ("", "1 |> c()", "c(1)", "1"),
        ("", "1 |> base::c(2)", "base::c(1, 2)", "c(1, 2)"),
        (
            "",
            "FALSE |> c(\"a\", recursive = _)",
            "c(\"a\", recursive = FALSE)",
            "\"a\"",
        ),
        ("", "1 |> c(2) |> c(3)", "c(c(1, 2), 3)", "c(1, 2, 3)"),
        (
            "if (k) c <- function(...) 1\n",
            "1 |> c(2)",
            "c(1, 2)",
            "Unknown | c(1, 2)",
        ),
        ("c <- function(...) 1\n", "1 |> c(2)", "c(1, 2)", "Unknown"),
        ("", "sum |> stop()", "stop(sum)", "Never"),
        ("", "1 |> globalenv()", "globalenv(1)", "Unknown"),
    ] {
        for call in [piped, ordinary] {
            let code = format!("{setup}x <- {call}\n");
            assert_eq!((&code, type_in(&code, "x <-")), (&code, shown(ty)));
        }
    }
    // The call on the right has the type of the pipe, and each written
    // argument its own.
    assert_eq!(type_in("1 |> c(\"b\")\n", "("), shown("c(\"1\", \"b\")"));
    assert_eq!(type_in("1 |> c(\"b\")\n", "\"b\""), shown("\"b\""));
    // Oak can't place the left side of `%>%`.
    assert_eq!(type_in("x <- 1 %>% c(2)\n", "x"), shown("Unknown"));
}

/// A long chain and pipes nested inside arguments both recurse through
/// `infer_call()`, even when the chain has no nested parentheses.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "`join()` carries a panic to the test"
)]
fn test_deep_native_pipes_fit_a_small_stack() {
    let stages = format!("x <- 1{}\n", " |> c()".repeat(600));
    let nested = format!("x <- {}1{}\n", "NULL |> c(".repeat(400), ")".repeat(400));
    for code in [stages, nested] {
        let worker = thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || type_in(&code, "x <-"));
        assert_eq!(worker.unwrap().join().unwrap(), shown("1"));
    }
}

#[test]
fn test_callee_name_skips_a_non_function() {
    // R skips non-function bindings when it looks up a callee.
    let contents = "c <- 1\nx <- c(2)\ny <- c\n";
    assert_eq!(
        type_in(contents, "c(2)"),
        shown("function(..., recursive = FALSE, use.names = TRUE)")
    );
    assert_eq!(type_in(contents, "c\n"), shown("1"));
}

#[test]
fn test_braces_with_a_statement_that_never_returns_are_never() {
    assert_eq!(
        type_in("x <- if (k) \"a\" else { stop(\"e\"); \"b\" }\nx\n", "x\n"),
        shown("\"a\"")
    );
    // Statements after the exit are still inferred.
    assert_eq!(
        type_in("x <- if (k) \"a\" else { stop(\"e\"); \"b\" }\n", "\"b\""),
        shown("\"b\"")
    );
}

#[test]
fn test_if_whose_condition_never_returns_is_never() {
    assert_eq!(
        type_in(
            "x <- if (k) \"a\" else if (stop(\"e\")) \"b\" else \"c\"\nx\n",
            "x\n"
        ),
        shown("\"a\"")
    );
}

#[test]
fn test_c_options_are_not_elements() {
    assert_eq!(
        type_in("x <- c(TRUE, \"a\", recursive = FALSE)\nx\n", "x\n"),
        shown("c(\"TRUE\", \"a\")")
    );
    assert_eq!(
        type_in("x <- c(0.5, \"a\", use.names = FALSE)\nx\n", "x\n"),
        shown("character[2]")
    );
    // The `Combine` value accepts either flag value, since neither changes
    // unnamed atomic elements.
    assert_eq!(
        type_in("x <- c(0.5, \"a\", recursive = TRUE)\nx\n", "x\n"),
        shown("character[2]")
    );
    assert_eq!(
        type_in("x <- c(0.5, \"a\", recursive = NA)\nx\n", "x\n"),
        shown("Unknown")
    );
    assert_eq!(
        type_in("x <- c(0.5, a = \"a\")\nx\n", "x\n"),
        shown("Unknown")
    );
}

#[test]
fn test_quoted_arguments_are_not_inferred() {
    assert_eq!(type_in("q <- quote(base::c(1, 2))\n", "base::c"), None);
    assert_eq!(type_in("q <- quote(x <- 1)\n", "x"), None);
    assert_eq!(type_in("q <- quote(\"a\")\n", "\"a\""), None);
    let contents = "q <- bquote(f(.(\"a\"), \"b\"))\n";
    assert_eq!(type_in(contents, "\"a\""), shown("\"a\""));
    assert_eq!(type_in(contents, "\"b\""), None);
    // A quoted call is not evaluated, so it doesn't stop.
    assert_eq!(
        type_in("x <- if (k) \"a\" else quote(stop())\nx\n", "x\n"),
        shown("\"a\" | Unknown")
    );
}

#[test]
fn test_arguments_of_a_rejected_call_are_not_inferred() {
    // R rejects the call before evaluating any argument, whether the
    // declaration has argument rules or not.
    for contents in [
        "base::source(\"a.R\", nonexistent = TRUE)\n",
        "base::local(\"a.R\", e, nonexistent = TRUE)\n",
    ] {
        assert_eq!(type_in(contents, "\"a.R\""), None);
    }
    // `c()` evaluates its arguments before it checks its options.
    assert_eq!(
        type_in("c(\"a\", recursive = TRUE, recursive = FALSE)\n", "\"a\""),
        shown("\"a\"")
    );
}

#[test]
fn test_argument_name_has_no_type() {
    let contents = "x <- c(1, recursive = TRUE)\n";
    assert_eq!(type_in(contents, "recursive"), None);
    assert_eq!(type_in("f(\"a\" = 1)\n", "\"a\""), None);
}

#[test]
#[ignore = "callee resolution falls back to `base` without evidence, so a dynamic attach can't veto it"]
fn test_attached_stop_is_not_known_to_exit() {
    assert_eq!(
        type_in(
            "attach(list(stop = function(...) 42))\nx <- if (FALSE) \"ok\" else stop()\nx\n",
            "x\n"
        ),
        shown("\"ok\" | Unknown")
    );
}

#[test]
fn test_nested_captures_limit_hover() {
    let contents = "bquote(f(.(quote(42)), .(7), 8))";
    assert_eq!(
        type_in(contents, "quote(42)"),
        shown("function(expr) -> .(substitute(expr))")
    );
    assert_eq!(type_in(contents, "42"), None);
    assert_eq!(type_in(contents, "7"), shown("7"));
    assert_eq!(type_in(contents, "8"), None);
    assert_eq!(type_in(contents, "f("), None);
}

#[test]
fn test_substituted_argument_is_its_own_hole() {
    assert_eq!(
        type_in("function() { x <- 2; substitute(x) }", "x)"),
        shown("2")
    );
    assert_eq!(
        type_in("function() { x <- 2; substitute(a$x) }", "x)"),
        shown("2")
    );
    assert_eq!(
        type_in("function() { x <- 2; substitute(x(1)) }", "x(1"),
        shown("2")
    );
    assert_eq!(type_in("function(x) substitute(x)", "x)"), shown("Unknown"));
    assert_eq!(type_in("substitute(x)", "x)"), None);
}

#[test]
fn evaluated_quotes_expose_only_the_code_the_walk_visits() {
    let nested = r#"eval(quote(bquote(f(.(c(TRUE, "a")), c(1L, "c")))))"#;
    assert_eq!(type_in(nested, "TRUE"), shown("TRUE"));
    assert_eq!(type_in(nested, "1L"), None);
    assert_eq!(
        type_in(r#"eval(quote(c(TRUE, "a")))"#, "TRUE"),
        shown("TRUE")
    );
}

#[test]
fn captures_follow_the_scan_even_in_pipes() {
    for (source, needle) in [
        (
            r#"s <- FALSE; bquote(f(..(c(TRUE, "a"))), splice = s)"#,
            "TRUE",
        ),
        (
            r#"if (flag) quote <- identity; quote(c(TRUE, "a"))"#,
            "TRUE",
        ),
        ("x %>% quote(1)", "1"),
        ("x |> base::source(nonexistent = TRUE)", "TRUE"),
        ("function(x) substitute(x, env = new.env())", "x,"),
    ] {
        assert_eq!(type_in(source, needle), None);
    }
    for splice in ["TRUE", "flag"] {
        let source = format!("bquote(f(..(42)), splice = {splice})");
        assert_eq!(type_in(&source, "42"), shown("42"));
    }
}
