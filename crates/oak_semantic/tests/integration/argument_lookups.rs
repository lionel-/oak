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
//!
//! A row with a `KnownGap` pins today's answer and states the right one.

use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::UseKind;

use self::Expression as E;
use self::KnownGap::DeclaredLookup;
use self::Lookup as L;
use crate::common::build_with;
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
    Value,
}

type Occurrence = (Expression, Lookup);

#[derive(Clone, Copy, Debug)]
enum KnownGap {
    /// Item 2 of the declared function lookup plan: the index records the
    /// function lookups a `MatchFun` or `GetFunction` declaration adds at an
    /// argument with proven placement. Today the walk records only the
    /// ordinary reading of the argument.
    DeclaredLookup,
}

struct Row {
    body: &'static str,
    expected: &'static [Occurrence],
    gap: Option<(KnownGap, &'static [Occurrence])>,
}

fn row(body: &'static str, expected: &'static [Occurrence]) -> Row {
    Row {
        body,
        expected,
        gap: None,
    }
}

impl Row {
    fn known_gap(mut self, gap: KnownGap, today: &'static [Occurrence]) -> Self {
        self.gap = Some((gap, today));
        self
    }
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
        row("t <- 5; lapply(xs, ^t)", &[(E::Value, L::Fallback)])
            .known_gap(DeclaredLookup, &[(E::Value, L::None)]),
        row("match.fun(^f)", &[(E::Value, L::Fallback)])
            .known_gap(DeclaredLookup, &[(E::Value, L::None)]),
        row("sapply(xs, ^f); Map(^g, xs); vapply(xs, ^h, '')", &[
            (E::Value, L::Fallback),
            (E::Value, L::Fallback),
            (E::Value, L::Fallback),
        ])
        .known_gap(DeclaredLookup, &[
            (E::Value, L::None),
            (E::Value, L::None),
            (E::Value, L::None),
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
        row("lapply(xs, ^\"f\")", &[(E::None, L::Function)])
            .known_gap(DeclaredLookup, &[(E::None, L::None)]),
        row("do.call(^\"f\", args); do.call(^'g', args)", &[
            (E::None, L::Function),
            (E::None, L::Function),
        ])
        .known_gap(DeclaredLookup, &[(E::None, L::None), (E::None, L::None)]),
        row("lapply(xs, (^\"f\")); do.call((^\"g\"), args)", &[
            (E::None, L::Function),
            (E::None, L::Function),
        ])
        .known_gap(DeclaredLookup, &[(E::None, L::None), (E::None, L::None)]),
        row("do.call(^r\"(f)\", args)", &[(E::None, L::Function)])
            .known_gap(DeclaredLookup, &[(E::None, L::None)]),
        row("match.fun(^\"f\"); Vectorize(^\"g\")", &[
            (E::None, L::Function),
            (E::None, L::Function),
        ])
        .known_gap(DeclaredLookup, &[(E::None, L::None), (E::None, L::None)]),
        // R places each of these strings at `FUN`: by name, by a partial or
        // escaped name, and by position after an empty named argument.
        row("base::lapply(FUN = ^\"f\", X = xs)", &[(
            E::None,
            L::Function,
        )])
        .known_gap(DeclaredLookup, &[(E::None, L::None)]),
        row(
            "lapply(xs, FU = ^\"f\"); lapply(xs, \"\\x46UN\" = ^\"g\"); lapply(FUN = , xs, ^\"h\")",
            &[
                (E::None, L::Function),
                (E::None, L::Function),
                (E::None, L::Function),
            ],
        )
        .known_gap(DeclaredLookup, &[
            (E::None, L::None),
            (E::None, L::None),
            (E::None, L::None),
        ]),
        // R gives `FUN` to `paste`, so the string is data.
        row("lapply(1, ^\"f\", FU = paste)", &[(E::None, L::None)]),
        // Placement is unproven: a pipe or forwarded dots can shift the
        // positions. The writer check stays cautious, but the index records
        // no added lookup, for a string or a symbol.
        row("files |> lapply(^\"f\")", &[(E::None, L::None)]),
        row("xs |> lapply(attr, ^\"f\")", &[(E::None, L::None)]),
        row("xs %>% lapply(attr, ^\"f\")", &[(E::None, L::None)]),
        row("xs |> lapply(^f)", &[(E::Value, L::None)]),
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
        )
        .known_gap(DeclaredLookup, &[(E::None, L::None)]),
        row("if (k) lapply <- function(X, FUN) NULL; lapply(xs, ^f)", &[
            (E::Value, L::PossibleFallback),
        ])
        .known_gap(DeclaredLookup, &[(E::Value, L::None)]),
        row("lapply <- 1; lapply(xs, ^\"f\")", &[(E::None, L::Function)])
            .known_gap(DeclaredLookup, &[(E::None, L::None)]),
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
            let pinned = match row.gap {
                Some((_, today)) => {
                    assert_ne!((row.body, today), (row.body, row.expected));
                    today
                },
                None => row.expected,
            };
            assert_eq!((&code, actual.as_slice()), (&code, pinned));
        }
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
/// from the uses recorded at exactly its range. A call head is told apart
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
    let range = site.text_trimmed_range();
    let is_string = token.kind() != RSyntaxKind::IDENT;
    let is_head = site
        .parent()
        .and_then(RCall::cast)
        .and_then(|call| call.function().ok())
        .is_some_and(|function| function.syntax() == &site);
    let kinds = uses_at(index, range);
    match (is_head, is_string, kinds.as_slice()) {
        (true, _, [UseKind::Callee]) => (E::Function, L::None),
        (false, _, []) => (E::None, L::None),
        (false, false, [UseKind::Value]) => (E::Value, L::None),
        (false, false, [UseKind::Value, UseKind::Callee]) => (E::Value, L::Fallback),
        (false, true, [UseKind::Callee]) => (E::None, L::Function),
        (false, true, [UseKind::Value]) => (E::None, L::Value),
        _ => panic!("Unexpected uses {kinds:?} at {range:?} in {text}"),
    }
}

fn uses_at(index: &SemanticIndex, range: TextRange) -> Vec<UseKind> {
    let mut kinds = Vec::new();
    for scope in index.scope_ids() {
        for (_, site) in index.uses(scope).iter() {
            if site.range() == range {
                kinds.push(site.kind());
            }
        }
    }
    kinds
}
