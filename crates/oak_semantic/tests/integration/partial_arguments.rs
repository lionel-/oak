//! Argument names that abbreviate a parameter name.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_semantic::SemanticModel;

use crate::support::install_package;
use crate::support::upsert;

const SETUP: &str = "h <- function(width) width
plain <- function(width = 0, ...) width
other <- function(width) -width
k <- function(w) w
";

/// One line per match, with the written text, the name R reads, the parameter
/// and the function's name, or `-` if it has none to show.
fn found(db: &OakDatabase, file: File) -> Vec<String> {
    let text = file.source_text(db);
    SemanticModel::new(db, file)
        .partial_argument_matches()
        .into_iter()
        .map(|matched| {
            let written = &text[matched.range];
            let name = matched.function_name.unwrap_or("-");
            format!(
                "{written} {} {} {name}",
                matched.argument, matched.parameter
            )
        })
        .collect()
}

fn check(cases: &[(&str, &[&str])]) {
    for (source, expected) in cases {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &format!("{SETUP}{source}\n"));
        let actual = found(&db, file);
        let actual: Vec<_> = actual.iter().map(String::as_str).collect();
        assert_eq!((source, actual.as_slice()), (source, *expected));
    }
}

#[test]
fn reports_a_proven_abbreviation() {
    check(&[
        ("h(w = 10)", &["w w width h"]),
        ("h(w = )", &["w w width h"]),
        ("1 |> plain(2, w = _)", &["w w width plain"]),
        ("1 |> plain(w = 2)", &["w w width plain"]),
        ("h(\"w\" = 1)", &["\"w\" w width h"]),
        ("h(\"\\x77\" = 1)", &["\"\\x77\" w width h"]),
        ("h(`w` = 1)", &["`w` w width h"]),
        ("f <- function(`été`) 1; f(ét = 1)", &["ét ét été f"]),
        ("x[h(w = 1)] <- 2", &["w w width h"]),
        ("relay <- function(...) h(...); relay(w = 1)", &[
            "w w width h",
        ]),
        (
            "intercept <- function(..., width = 99) h(...); intercept(w = 10)",
            &["w w width h"],
        ),
        // The wrapper keeps `w`, whatever it does with its `...`.
        (
            "relay <- function(width, ...) { if (u) unknown(...); x[...] }; relay(w = 1)",
            &["w w width relay"],
        ),
    ]);
}

/// Nested calls can put a name between two names of the outer call.
/// A forwarded name can precede one that the wrapper keeps.
#[test]
fn reports_each_name_once_in_source_order() {
    check(&[
        (
            "f <- function(xx, width) 1; f(x = h(w = 1), w = h(w = 2))",
            &["x x xx f", "w w width h", "w w width f", "w w width h"],
        ),
        (
            "relay <- function(size, ...) h(...); relay(w = 1, s = 2)",
            &["w w width h", "s s size relay"],
        ),
    ]);
}

#[test]
fn stays_quiet_without_proof() {
    let quiet: &[&str] = &[
        "h(width = 1)",
        "h(1)",
        // Both names go to `...`. A parameter after `...` needs its full name.
        "plain(1, size = 2)",
        "f <- function(..., width) 1; f(w = 1)",
        // R rejects the call.
        "h(w = 1, size = 2)",
        "h(w = 1, width = 2)",
        "f <- function(width, weight) 1; f(w = 1)",
        // Oak needs one source function, even if the candidates agree on `width`.
        "f <- if (u) h else other; f(w = 1)",
        "f <- if (u) h else k; f(w = 1)",
        "f <- if (u) h else unknown; f(w = 1)",
        "f <- if (u) h else other; relay <- function(...) f(...); relay(w = 1)",
        "unknown(w = 1)",
        // Oak has only its own declaration of this function.
        "lapply(1, FU = h)",
        // `quote()` captures the call instead of evaluating it.
        "quote(h(w = 1))",
        // An assignment changes which function receives the arguments.
        // With `%>%`, Oak can't place the pipe input.
        "h(w = x) <- 1",
        "h(w = x)[1] <- 1",
        "1 %>% plain(w = 2)",
        // The caller's `...` can supply `width`.
        "g <- function(...) plain(w = 1, ...)",
        // In both nested functions, `plain()` receives the inner `...`,
        // not the arguments of `outer()`.
        "outer <- function(...) function(x = plain(...), ...) x; outer(w = 1)()",
        "outer <- function(...) function(`\\x2e..`) plain(...); outer(w = 1)()",
        "either <- function(..., flag = FALSE) if (flag) h(...) else k(...); either(w = 1)",
        "relay <- function(...) { stopifnot(TRUE); h(...) }; relay(w = 1)",
        // Oak follows `relay()` to `inner()` but not `inner()` to `h()`.
        "inner <- function(...) h(...); relay <- function(...) inner(...); relay(w = 1)",
        // Oak doesn't decode escapes in backticks.
        "f <- function(`\\x77idth`) 1; f(w = 1)",
        "h(`\\x77` = 1)",
        "h(w = 1",
    ];
    let cases: Vec<(&str, &[&str])> = quiet
        .iter()
        .map(|source| (*source, [].as_slice()))
        .collect();
    check(&cases);
}

/// `intercept()` would keep `width` instead of forwarding it. `UseMethod()`
/// doesn't affect the match at `f()`, so the semantic model includes `w`.
#[test]
fn finds_names_to_write_in_full() {
    let rows: &[(&str, &[&str])] = &[
        ("h(w = 10)", &["w"]),
        ("relay <- function(...) h(...); relay(w = 1)", &["w"]),
        (
            "intercept <- function(..., width = 99) h(...); intercept(w = 10)",
            &[],
        ),
        ("f <- function(x, width) UseMethod('f'); f(1, w = 2)", &[
            "w",
        ]),
        ("f <- function(xx, width) 1; f(wi = 1, x = 2)", &["wi", "x"]),
    ];
    for (source, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &format!("{SETUP}{source}\n"));
        let text = file.source_text(&db);
        let model = SemanticModel::new(&db, file);
        let whole = TextRange::up_to(TextSize::of(text.as_str()));
        let found = model.expandable_argument_names(whole);
        let names: Vec<_> = found.iter().map(|matched| &text[matched.range]).collect();
        assert_eq!((source, names.as_slice()), (source, *expected));
        let reported = model.partial_argument_matches();
        assert!(found.iter().all(|name| reported.iter().any(|matched| {
            (matched.range, matched.parameter, matched.function) ==
                (name.range, name.parameter, name.function)
        })));
    }
}

/// Report the name assigned to the function literal, not an alias.
#[test]
fn names_a_function_after_its_definition() {
    check(&[
        ("g <- h; g(w = 1)", &["w w width h"]),
        ("a <- b <- function(width) 1; a(w = 1)", &["w w width b"]),
        ("(function(width) width) -> f; f(w = 1)", &["w w width f"]),
        ("assign(\"f\", function(width) width); f(w = 1)", &[
            "w w width f",
        ]),
        ("`my fun` <- function(width) 1; `my fun`(w = 1)", &[
            "w w width my fun",
        ]),
        ("(function(width) width)(w = 1)", &["w w width -"]),
        ("f <- if (TRUE) function(width) width; f(w = 1)", &[
            "w w width -",
        ]),
        ("`f\\x31` <- function(width) 1; `f\\x31`(w = 1)", &[
            "w w width -",
        ]),
        ("f <- function() g <<- function(width) 1; g(w = 1)", &[
            "w w width g",
        ]),
        ("f <- function() { g <- function(width) 1; g(w = 1) }", &[
            "w w width g",
        ]),
        // Another definition in the same scope rules out the name, even
        // when the assignment is inside a function that never runs.
        ("k <- h; h <- function(x) 2; k(w = 1)", &["w w width -"]),
        ("k <- h; f <- function() h <<- 1; k(w = 1)", &[
            "w w width -",
        ]),
        ("a <- b <- function(width) 1; b <- 2; a(w = 1)", &[
            "w w width -",
        ]),
        // The other `h` is in another scope.
        ("k <- h; f <- function(h) h; k(w = 1)", &["w w width h"]),
    ]);
}

#[test]
fn reads_the_source_of_installed_functions() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "pkg", Some(&["config"]), &[(
        "config.R",
        "config <- function(configs) configs\n",
    )]);
    let file = upsert(
        &mut db,
        "test.R",
        "pkg::config(conf = 1)\nlibrary(pkg)\nconfig(conf = 1)\n",
    );
    assert_eq!(found(&db, file), ["conf conf configs config"; 2]);
}

/// `seq()` passes its arguments to a method. Oak doesn't look for the method,
/// even with the source of both functions.
#[test]
fn stays_quiet_for_a_generic_that_only_dispatches() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[(
        "seq.R",
        "seq <- function(...) UseMethod(\"seq\")
seq.default <- function(from = 1, to = 1, by = 1, length.out = NULL, ...) from
seq_len2 <- function(length.out) length.out
",
    )]);
    let file = upsert(
        &mut db,
        "test.R",
        "seq(1, 10, len = 5)\nseq_len2(len = 5)\n",
    );
    assert_eq!(found(&db, file), ["len len length.out seq_len2"]);
}
