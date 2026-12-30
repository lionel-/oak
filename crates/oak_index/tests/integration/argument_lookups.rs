//! The lookups the index records at each written name, for the occurrence
//! contract of declared function lookups. `^` marks each name under test.
//! Each row runs at file scope, in a function and in a nested function, with
//! the same expected answer.
//!
//! An occurrence has at most one expression use, which types the expression,
//! and at most one argument lookup, which the callee adds by declaration. A
//! bare `MatchFun` argument has both: its value read and a function lookup
//! that applies only if the value is not a function (a fallback). A string
//! on a `MatchFun` or `GetFunction` parameter has only the function lookup.
//! A lookup is possible when only some candidates for the callee declare it.

use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::TextSize;
use oak_index::semantic_index::ArgumentLookup;
use oak_index::semantic_index::OccurrenceUses;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::UseKind;

use self::Expression as E;
use self::Lookup as L;
use crate::common::build_with;
use crate::common::candidate_packages;
use crate::resolvers::TestImportsResolver;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expression {
    None,
    Value,
    Function,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    None,
    /// A function lookup every candidate declares.
    Function,
    /// A function lookup after a value read, which applies only when the
    /// value is not a function.
    Fallback,
    /// A function lookup that only some candidates declare.
    PossibleFunction,
    PossibleFallback,
}

type Occurrence = (Expression, Lookup);

struct Row {
    body: &'static str,
    expected: &'static [Occurrence],
}

fn row(body: &'static str, expected: &'static [Occurrence]) -> Row {
    Row { body, expected }
}

#[test]
fn declared_lookups_at_argument_occurrences() {
    let rows = [
        // Ordinary sites, which the declaration does not change. Only
        // syntax makes a use a call head, even for a string.
        row("x <- 1; ^x", &[(E::Value, L::None)]),
        row("f <- function() 1; ^f(); ^\"f\"(); (^f)()", &[
            (E::Function, L::None),
            (E::Function, L::None),
            (E::Value, L::None),
        ]),
        // `match.fun()` looks a symbol up as a function when its value is
        // not one: `t <- 5; lapply(xs, t)` calls base `t()`.
        row("t <- 5; lapply(xs, ^t)", &[(E::Value, L::Fallback)]),
        row("match.fun(^f)", &[(E::Value, L::Fallback)]),
        row("sapply(xs, ^f); Map(^g, xs); vapply(xs, ^h, '')", &[
            (E::Value, L::Fallback),
            (E::Value, L::Fallback),
            (E::Value, L::Fallback),
        ]),
        // Parentheses hide the symbol from `match.fun()`, and `do.call()`
        // and `Vectorize()` take the value of a symbol.
        row("lapply(xs, (^t))", &[(E::Value, L::None)]),
        row("do.call(^f, args)", &[(E::Value, L::None)]),
        row("Vectorize(^f); kronecker(xs, ys, ^g)", &[
            (E::Value, L::None),
            (E::Value, L::None),
        ]),
        // X is data, and an argument in the dots is passed on, not looked up.
        row("lapply(^xs, print, ^f)", &[
            (E::Value, L::None),
            (E::Value, L::None),
        ]),
        // A string on the function parameter names a function. Parentheses
        // keep a string's value.
        row("lapply(xs, ^\"f\")", &[(E::None, L::Function)]),
        row("do.call(^\"f\", args); do.call(^'g', args)", &[
            (E::None, L::Function),
            (E::None, L::Function),
        ]),
        row("lapply(xs, (^\"f\")); do.call((^\"g\"), args)", &[
            (E::None, L::Function),
            (E::None, L::Function),
        ]),
        row("do.call(^r\"(f)\", args)", &[(E::None, L::Function)]),
        // `Vectorize()` looks a string up from base's namespace, which Oak
        // doesn't walk, so the index records no lookup.
        row("match.fun(^\"f\"); Vectorize(^\"g\")", &[
            (E::None, L::Function),
            (E::None, L::None),
        ]),
        // R places each of these strings at `FUN`: by name, by a partial or
        // escaped name, and by position after an empty named argument.
        row("base::lapply(FUN = ^\"f\", X = xs)", &[(
            E::None,
            L::Function,
        )]),
        row(
            "lapply(xs, FU = ^\"f\"); lapply(xs, \"\\x46UN\" = ^\"g\"); lapply(FUN = , xs, ^\"h\")",
            &[
                (E::None, L::Function),
                (E::None, L::Function),
                (E::None, L::Function),
            ],
        ),
        // R gives `FUN` to `paste`, so the string is data.
        row("lapply(1, ^\"f\", FU = paste)", &[(E::None, L::None)]),
        // A native pipe supplies its input as an argument, before the
        // written ones or at the placeholder.
        row("files |> lapply(^\"f\")", &[(E::None, L::Function)]),
        row("xs |> lapply(attr, ^\"f\")", &[(E::None, L::None)]),
        row("xs |> lapply(^f)", &[(E::Value, L::Fallback)]),
        row("^\"f\" |> lapply(xs, FUN = _)", &[(E::None, L::Function)]),
        row("^f |> lapply(xs, FUN = _)", &[(E::Value, L::Fallback)]),
        row("^\"f\" |> do.call(args)", &[(E::None, L::Function)]),
        // An exact, nonempty argument keeps `FUN` for every expansion
        // of `...` that R accepts.
        row(
            "run <- function(...) { lapply(1, FUN = ^\"f\", ...); lapply(`...`, FUN = ^\"f\"); lapply(1, FUN = ^\"f\", `\\x2e..`) }",
            &[
                (E::None, L::Function),
                (E::None, L::Function),
                (E::None, L::Function),
            ],
        ),
        row(
            "run <- function(...) { lapply(1, FUN = ^f, ...); lapply(1, FUN = (^f), ...) }",
            &[(E::Value, L::Fallback), (E::Value, L::None)],
        ),
        row(
            "if (k) lapply <- function(X, FUN) NULL; run <- function(...) lapply(1, FUN = ^\"f\", ...)",
            &[(E::None, L::PossibleFunction)],
        ),
        // Placement is unproven: magrittr's pipe or forwarded dots can shift
        // the positions. The writer check stays cautious, but the index
        // records no added lookup, for a string or a symbol.
        row("run <- function(...) xs %>% lapply(FUN = ^\"f\", ...)", &[(
            E::None,
            L::None,
        )]),
        row("files %>% lapply(^\"f\")", &[(E::None, L::None)]),
        row("xs %>% lapply(attr, ^\"f\")", &[(E::None, L::None)]),
        row("xs %>% lapply(^f)", &[(E::Value, L::None)]),
        row("run <- function(...) lapply(xs, print, ^\"f\", ...)", &[(
            E::None,
            L::None,
        )]),
        row("run <- function(...) lapply(xs, ^f, ...)", &[(
            E::Value,
            L::None,
        )]),
        // R rejects the extra argument before looking anything up.
        row("do.call(^\"f\", list(), extra = 1)", &[(E::None, L::None)]),
        // A local `lapply()` declares nothing. A possible one makes the
        // lookup possible. A bare call skips a number and reaches base.
        row("lapply <- function(X, FUN) NULL; lapply(xs, ^\"f\")", &[(
            E::None,
            L::None,
        )]),
        row("lapply <- function(X, FUN) NULL; lapply(xs, ^f)", &[(
            E::Value,
            L::None,
        )]),
        row(
            "if (k) lapply <- function(X, FUN) NULL; lapply(xs, ^\"f\")",
            &[(E::None, L::PossibleFunction)],
        ),
        row("if (k) lapply <- function(X, FUN) NULL; lapply(xs, ^f)", &[
            (E::Value, L::PossibleFallback),
        ]),
        row("lapply <- 1; lapply(xs, ^\"f\")", &[(E::None, L::Function)]),
        // A later binding may replace `lapply()` before `run()` runs, so the
        // lookup is possible.
        row(
            "f <- function(x) \"outer\"; run <- function() { f <- 5; lapply(1, ^f) }; \
                if (flag) lapply <- function(X, FUN) FUN",
            &[(E::Value, L::PossibleFallback)],
        ),
        // In a loop whose body reassigns `f`, the lookup still directly
        // follows the read it pairs with. Known gap: nothing can rebind
        // `lapply` here, so each lookup should be `L::Fallback`. Today every
        // lookup in a loop body is possible, even without a write in the
        // loop, so the reader joins the value with the function instead of
        // preferring the function.
        row(
            "f <- function(x) x; for (i in 1:2) { lapply(xs, ^f); f <- 5 }",
            &[(E::Value, L::PossibleFallback)],
        ),
        row(
            "f <- function(x) x; repeat { lapply(xs, ^f); f <- 5; if (k) break }",
            &[(E::Value, L::PossibleFallback)],
        ),
        row(
            "f <- function(x) x; while (k) { f <- 5; lapply(xs, ^f) }",
            &[(E::Value, L::PossibleFallback)],
        ),
        // `Get` declarations stay gated: the index records nothing at the
        // string until item 3 settles the environment.
        row("get(^\"x\"); get0(^\"y\")", &[
            (E::None, L::None),
            (E::None, L::None),
        ]),
    ];
    for row in rows {
        for code in contexts(row.body) {
            let (text, marks) = strip_markers(&code);
            let index = build_with(&text, TestImportsResolver::with_attached(&["magrittr"]));
            let actual: Vec<_> = marks
                .iter()
                .map(|&mark| occurrence(&index, &text, mark))
                .collect();
            assert_eq!((&code, actual.as_slice()), (&code, row.expected));
        }
    }
}

/// `GetFunction()` looks up from its `envir`. The index records the lookup
/// only where that is the caller's frame: the default `parent.frame()`,
/// `environment()` supplied at the call, and `globalenv()` at file scope.
/// Inside a function `globalenv()` is another frame, and a namespace or an
/// environment Oak can't identify withholds the lookup everywhere.
#[test]
fn get_function_publishes_only_from_the_caller_frame() {
    let function = |body: &str| format!("run <- function() {{ {body} }}");
    for (body, at_file, in_function) in [
        ("do.call(^\"g\", list())", L::Function, L::Function),
        (
            "do.call(^\"g\", list(), envir = environment())",
            L::Function,
            L::Function,
        ),
        (
            "do.call(^\"g\", list(), envir = globalenv())",
            L::Function,
            L::None,
        ),
        ("do.call(^\"g\", list(), envir = e)", L::None, L::None),
        (
            "do.call(^\"g\", list(), envir = new.env())",
            L::None,
            L::None,
        ),
        ("base::kronecker(1, 2, ^\"g\")", L::None, L::None),
        ("base::Vectorize(^\"g\")", L::None, L::None),
    ] {
        for (code, expected) in [(body.to_string(), at_file), (function(body), in_function)] {
            let (text, marks) = strip_markers(&code);
            let index = build_with(&text, TestImportsResolver::with_attached(&["magrittr"]));
            assert_eq!(
                (&code, occurrence(&index, &text, marks[0])),
                (&code, (E::None, expected))
            );
        }
    }
}

/// In `do.call(what = "g", args = list(), ...)`, the dots can override
/// the default `envir`. Oak requires an exact `envir` argument that it
/// can identify as the caller's frame. Rebinding `environment()` prevents
/// Oak from identifying that frame, with or without `...`.
#[test]
fn get_function_beside_dots_needs_an_exact_environment() {
    for (setup, arguments, expected) in [
        ("", "what = ^\"g\", args = list(), ...", L::None),
        (
            "",
            "what = ^\"g\", args = list(), envir = environment(), ...",
            L::Function,
        ),
        (
            "e <- environment()",
            "what = ^\"g\", args = list(), envir = e, ...",
            L::Function,
        ),
        (
            "",
            "what = ^\"g\", args = list(), envir = globalenv(), ...",
            L::None,
        ),
        // R drops the name `envir` when it calls the getter `do.call()`,
        // so the dots can supply a different environment.
        (
            "e <- environment()",
            "envir = e, what = ^\"g\", args = list(), ...)[2] <- c(1",
            L::None,
        ),
        (
            "environment <- function() outer",
            "what = ^\"g\", args = list(), envir = environment()",
            L::None,
        ),
        (
            "environment <- function() outer",
            "what = ^\"g\", args = list(), envir = environment(), ...",
            L::None,
        ),
    ] {
        let code = format!("run <- function(...) {{ {setup}\ndo.call({arguments}) }}");
        let (text, marks) = strip_markers(&code);
        let index = build_with(&text, TestImportsResolver::with_base());
        assert_eq!(
            (&code, occurrence(&index, &text, marks[0])),
            (&code, (E::None, expected))
        );
    }
}

/// Where a lookup reads doesn't change what the writer check probes: a
/// string naming a writer can still reach it.
#[test]
fn lookup_environments_keep_the_writer_probe() {
    for code in [
        "do.call(\"source\", list(\"a.R\"))",
        "do.call(\"source\", list(\"a.R\"), envir = globalenv())",
        "do.call(\"source\", list(\"a.R\"), envir = e)",
        "base::Vectorize(\"source\")",
        "base::kronecker(1, 2, \"assign\")",
    ] {
        let index = build_with(code, TestImportsResolver::with_base());
        assert!(index.export_writes().has_dynamic_exports(), "{code}");
    }
}

/// `get()` and `get0()` publish no lookup in the index, but the writer
/// check still probes their strings: in R, `get("source")` returns the
/// writer, which the caller may call.
#[test]
fn get_publishes_nothing_and_keeps_its_writer_probe() {
    for (code, writer) in [
        ("get(\"source\")", true),
        ("get0(\"source\")", true),
        ("x <- 1; get(\"x\")", false),
    ] {
        let index = build_with(code, TestImportsResolver::with_base());
        assert_eq!(
            (code, index.export_writes().has_dynamic_exports()),
            (code, writer)
        );
        let Some(start) = code.find("get") else {
            panic!("Missing call in {code}")
        };
        let Some(open) = code[start..].find('"') else {
            panic!("Missing string in {code}")
        };
        let string = TextSize::from((start + open) as u32);
        assert_eq!(
            (code, occurrence(&index, code, string)),
            (code, (E::None, L::None))
        );
    }
}

/// Scanning an identifier records the attaches that reach it, but scanning a
/// string doesn't. The scan records them separately at a string that names a
/// function, and not at a string passed as data.
#[test]
fn attach_candidates_reach_a_string_that_names_a_function() {
    let (code, offsets) =
        strip_markers("if (flag) library(mask)\nlapply(xs, ^\"f\"); lapply(^\"f\", print)");
    let resolver = TestImportsResolver::with_base().with_exports("mask", &["f"]);
    let index = build_with(&code, resolver);
    let candidates: Vec<_> = offsets
        .iter()
        .map(|&offset| candidate_packages(&index, offset))
        .collect();
    assert_eq!(candidates, [vec!["mask"], vec![]]);
}

fn contexts(body: &str) -> [String; 3] {
    [
        body.to_string(),
        format!("outer <- function() {{ {body} }}"),
        format!("outer <- function() {{ inner <- function() {{ {body} }} }}"),
    ]
}

fn strip_markers(code: &str) -> (String, Vec<TextSize>) {
    let mut text = String::new();
    let mut marks = Vec::new();
    for ch in code.chars() {
        if ch == '^' {
            marks.push(TextSize::of(text.as_str()));
        } else {
            text.push(ch);
        }
    }
    (text, marks)
}

/// The occurrence of the identifier or string starting at `offset`, read
/// through [`SemanticIndex::occurrence_at()`]. A call head is told apart
/// from an argument by syntax only.
fn occurrence(index: &SemanticIndex, text: &str, offset: TextSize) -> Occurrence {
    let parsed = parse(text, RParserOptions::default());
    let root = parsed.tree().syntax().clone();
    let Some(token) = root.token_at_offset(offset).right_biased() else {
        panic!("No token at {offset:?} in {text}")
    };
    let Some(site) = token.parent() else {
        panic!("Token without a node in {text}")
    };
    let is_head = site
        .parent()
        .and_then(RCall::cast)
        .and_then(|call| call.function().ok())
        .is_some_and(|function| function.syntax() == &site);
    let Some(found) = index
        .occurrence_at(offset)
        .filter(|found| found.range() == site.text_trimmed_range())
    else {
        return (E::None, L::None);
    };
    let possible = |lookup: ArgumentLookup, definite: Lookup, possible: Lookup| {
        if lookup.is_possible() {
            possible
        } else {
            definite
        }
    };
    match found.uses() {
        OccurrenceUses::Expression {
            kind: UseKind::Value,
            ..
        } => (E::Value, L::None),
        OccurrenceUses::Expression {
            kind: UseKind::Function,
            ..
        } if is_head => (E::Function, L::None),
        OccurrenceUses::Expression { .. } => panic!("A function use outside a call head in {text}"),
        OccurrenceUses::Fallback { lookup, .. } => {
            (E::Value, possible(lookup, L::Fallback, L::PossibleFallback))
        },
        OccurrenceUses::Lookup(lookup) => {
            (E::None, possible(lookup, L::Function, L::PossibleFunction))
        },
    }
}
