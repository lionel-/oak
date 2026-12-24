//! A call in a known helper's body can select a different function on each
//! evaluation of the helper. The evaluations' choices direct how the written
//! body matches the call's arguments. When one evaluation captures an
//! argument whole and another evaluates it, the body's scan visits the
//! argument on a possible path and marks its syntax as also captured.

use biome_rowan::TextRange;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::ScopeId;

use crate::common::build_with;
use crate::common::index_with_base;
use crate::resolvers::TestImportsResolver;

/// The value reads of a name as (bound on every path, reaching definitions),
/// the syntax that may also be captured, and each ambiguity diagnostic as
/// its reason and the text and offset of its cause. A conflicting argument
/// treatment has no separate cause, so it gives the call's text and offset.
#[derive(Debug, PartialEq)]
pub(crate) struct Answer<'a> {
    pub(crate) reads: Vec<(bool, usize)>,
    pub(crate) also_captured: Vec<&'a str>,
    pub(crate) diagnostics: Vec<(&'static str, &'a str, u32)>,
}

fn answer<'a>(code: &'a str, name: &str) -> Answer<'a> {
    let index = index_with_base(code);
    answer_of(&index, code, name)
}

pub(crate) fn answer_of<'a>(index: &SemanticIndex, code: &'a str, name: &str) -> Answer<'a> {
    let reads = index
        .uses_of(name)
        .iter()
        .filter(|(_, _, use_)| use_.kind() == UseKind::Value)
        .map(|(scope, site, _)| {
            (
                index.use_is_bound(*scope, *site),
                index.reaching_definitions(*scope, *site).count(),
            )
        })
        .collect();
    let also_captured = index
        .also_captured()
        .iter()
        .map(|range| text(code, *range))
        .collect();
    let diagnostics = index
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            SemanticDiagnostic::AmbiguousCalleeResolution {
                reason, call_range, ..
            } => Some(match reason {
                AmbiguityReason::LazyShadow { overwrite_range } => (
                    "LazyShadow",
                    text(code, *overwrite_range),
                    u32::from(overwrite_range.start()),
                ),
                AmbiguityReason::ConditionalShadow { binding_range } => (
                    "ConditionalShadow",
                    text(code, *binding_range),
                    u32::from(binding_range.start()),
                ),
                AmbiguityReason::ConditionalAttach { attach_range, .. } => (
                    "ConditionalAttach",
                    text(code, *attach_range),
                    u32::from(attach_range.start()),
                ),
                AmbiguityReason::ConflictingArgumentTreatment => (
                    "ConflictingArgumentTreatment",
                    text(code, *call_range),
                    u32::from(call_range.start()),
                ),
            }),
            _ => None,
        })
        .collect();
    Answer {
        reads,
        also_captured,
        diagnostics,
    }
}

fn text(code: &str, range: TextRange) -> &str {
    &code[usize::from(range.start())..usize::from(range.end())]
}

/// The offset of the `nth` occurrence of `needle`, counted from 0.
fn nth(code: &str, needle: &str, nth: usize) -> u32 {
    let Some((offset, _)) = code.match_indices(needle).nth(nth) else {
        panic!("Missing occurrence {nth} of {needle}")
    };
    offset as u32
}

#[test]
fn test_capture_then_evaluation_visits_the_argument_on_a_possible_path() {
    // R returns the symbol `y` from the first `f()` and `42L` from the second.
    let code = "y <- 42L; f <- function() quote(y); f(); quote <- identity; f()";
    assert_eq!(answer(code, "y"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec!["y"],
        diagnostics: vec![("LazyShadow", "quote", nth(code, "quote", 1))],
    });
}

/// The conflicting treatment reported at the first occurrence of `call`.
fn conflict<'a>(code: &str, call: &'a str) -> (&'static str, &'a str, u32) {
    ("ConflictingArgumentTreatment", call, nth(code, call, 0))
}

/// The written lookup in the body has no ambiguity to report, so the
/// disagreement between the evaluations is reported at the call itself.
#[test]
fn test_evaluation_then_capture_after_a_scalar_reset() {
    // R returns `42L` from the first `f()`. The second skips the scalar and
    // calls base `quote()`, which returns the symbol `y`.
    let code = "y <- 42L; quote <- identity; f <- function() quote(y); f(); quote <- 1L; f()";
    assert_eq!(answer(code, "y"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec!["y"],
        diagnostics: vec![conflict(code, "quote(y)")],
    });
}

#[test]
fn test_capture_after_a_scalar_reset_then_evaluation() {
    let code = "y <- 42L; quote <- 1L; f <- function() quote(y); f(); quote <- identity; f()";
    assert_eq!(answer(code, "y"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec!["y"],
        diagnostics: vec![conflict(code, "quote(y)")],
    });
}

/// The same local binding is selected in one evaluation and skipped in the
/// other: `quote <- q` holds a function and then a scalar, or the reverse.
/// The disagreement is reported at the call in either order.
#[test]
fn test_a_binding_selected_once_and_skipped_once_conflicts_at_the_call() {
    let body = "f <- function() { quote <- q; quote(y) }";
    for code in [
        format!("y <- 42L; q <- identity; {body}; f(); q <- 1L; f()"),
        format!("y <- 42L; q <- 1L; {body}; f(); q <- identity; f()"),
    ] {
        assert_eq!(
            (code.as_str(), answer(&code, "y")),
            (code.as_str(), Answer {
                reads: vec![(true, 1)],
                also_captured: vec!["y"],
                diagnostics: vec![conflict(&code, "quote(y)")],
            })
        );
    }
}

#[test]
fn test_a_repeated_choice_adds_no_second_explanation() {
    // The third evaluation selects base `quote()` again.
    let code = "y <- 42L; f <- function() quote(y); f(); quote <- identity; f(); quote <- 1L; f()";
    assert_eq!(answer(code, "y"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec!["y"],
        diagnostics: vec![("LazyShadow", "quote", nth(code, "quote", 1))],
    });
}

#[test]
fn test_a_single_evaluation_keeps_the_written_answers() {
    for (code, diagnostics) in [
        ("y <- 42L; f <- function() quote(y); f()", vec![]),
        (
            "y <- 42L; f <- function() quote(y); f(); quote <- identity",
            vec![("LazyShadow", "quote", 41)],
        ),
        (
            "y <- 42L; f <- function() quote(y); quote <- identity",
            vec![("LazyShadow", "quote", 36)],
        ),
    ] {
        assert_eq!(
            (code, answer(code, "y")),
            (code, Answer {
                reads: vec![],
                also_captured: vec![],
                diagnostics,
            })
        );
    }
}

/// In either order, the write in the captured argument is possible after
/// the call: one visit of the argument and a path that skips it.
#[test]
fn test_a_captured_write_is_possible_after_an_evaluation() {
    let code = "f <- function() { quote(p <- 'a.R'); p }; f(); quote <- identity; f()";
    assert_eq!(answer(code, "p"), Answer {
        reads: vec![(false, 1)],
        also_captured: vec!["p <- 'a.R'"],
        diagnostics: vec![("LazyShadow", "quote", nth(code, "quote", 1))],
    });

    let code = "quote <- identity; f <- function() { quote(p <- 'a.R'); p }; f(); quote <- 1L; f()";
    assert_eq!(answer(code, "p"), Answer {
        reads: vec![(false, 1)],
        also_captured: vec!["p <- 'a.R'"],
        diagnostics: vec![conflict(code, "quote(p <- 'a.R')")],
    });
}

/// Oak treats the arguments to `function(...) 1` as ordinary expressions.
/// In `h(1)`, lookup skips the scalar and finds `base::quote()`, which
/// rejects the two arguments. With both calls, Oak treats `p <- 'b.R'` as
/// a possible write, so both assignments reach the final read of `p`.
#[test]
fn test_a_write_is_possible_if_an_evaluation_rejects_the_call() {
    let body = "h <- function(quote) { p <- 'a.R'; quote(p <- 'b.R', 1); p }";
    for (calls, count) in [
        ("h(function(...) 1)", 1),
        ("h(function(...) 1); h(1)", 2),
        ("h(1); h(function(...) 1)", 2),
    ] {
        let code = format!("{body}; {calls}");
        assert_eq!(
            (calls, answer(&code, "p").reads),
            (calls, vec![(true, count)])
        );
    }
}

#[test]
fn test_a_captured_attach_is_conditional_after_an_evaluation() {
    let code =
        "f <- function() { quote(library(grid)); grid.newpage }; f(); quote <- identity; f()";
    let index = index_with_base(code);
    let attaches: Vec<_> = index
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Attach { package, region } => {
                Some((package.as_str(), format!("{region:?}")))
            },
            SemanticCallKind::Source { .. } => None,
        })
        .collect();
    assert_eq!(attaches, vec![
        ("grid", String::from("Conditional { end: 37 }")),
        ("grid", String::from("Unconditional")),
    ]);
    assert_eq!(answer_of(&index, code, "grid.newpage").also_captured, vec![
        "library(grid)"
    ]);
}

#[test]
fn test_a_captured_exit_is_possible_after_an_evaluation() {
    // The evaluated `return(1)` leaves `f()` on one path only.
    let code = "f <- function() { quote(return(1)); x <- 2; x }; f(); quote <- identity; f()";
    assert_eq!(answer(code, "x"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec!["return(1)"],
        diagnostics: vec![("LazyShadow", "quote", nth(code, "quote", 1))],
    });
}

#[test]
fn test_evaluations_that_disagree_on_scope_keep_the_written_join() {
    // Base `local()` and `identity()` both evaluate the block, in
    // different frames. Only capture against evaluation adds a possible
    // visit, so `x` keeps the written answer: no definition reaches it.
    let code = "f <- function() { local({ x <- 1 }); x }; f(); local <- identity; f()";
    assert_eq!(answer(code, "x"), Answer {
        reads: vec![(false, 0)],
        also_captured: vec![],
        diagnostics: vec![("LazyShadow", "local", nth(code, "local", 1))],
    });
}

#[test]
fn test_a_capture_with_holes_keeps_the_written_join() {
    // `bquote()` evaluates the hole `.(y)` while capturing the rest. Only a
    // whole capture against evaluation adds a possible visit.
    let code = "y <- 1; f <- function() bquote(.(y) + z); f(); bquote <- identity; f()";
    assert_eq!(answer(code, "y"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec![],
        diagnostics: vec![("LazyShadow", "bquote", nth(code, "bquote", 1))],
    });
}

#[test]
fn test_observations_leave_value_and_writer_decisions_to_the_written_lookup() {
    // Both evaluations of `c()` treat the argument as ordinary, so no
    // capture is in question. The written lookup still decides that `p`
    // has no static path.
    let code = "f <- function() { p <- c('a.R'); source(p) }; f(); c <- function(...) 'b.R'; f()";
    let index = index_with_base(code);
    assert_eq!(answer_of(&index, code, "p"), Answer {
        reads: vec![(true, 1)],
        also_captured: vec![],
        diagnostics: vec![("LazyShadow", "c", nth(code, "c <-", 0))],
    });
    assert!(index.has_dynamic_source());

    let code = "f <- function() { source('a.R'); x }; f(); source <- identity; f()";
    let index = index_with_base(code);
    assert_eq!(answer_of(&index, code, "x"), Answer {
        reads: vec![(false, 0)],
        also_captured: vec![],
        diagnostics: vec![("LazyShadow", "source", nth(code, "source", 1))],
    });
    assert!(!index.has_dynamic_source());
}

/// Each `source()` record as the first three characters of its call and
/// its path.
fn sources<'a>(index: &SemanticIndex, code: &'a str) -> Vec<(&'a str, String)> {
    index
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Source { path, .. } => {
                let start = usize::from(call.range().start());
                Some((&code[start..start + 3], path.clone()))
            },
            SemanticCallKind::Attach { .. } => None,
        })
        .collect()
}

/// The kinds of the uses of `source` that start at a quote.
fn string_uses(index: &SemanticIndex, code: &str) -> Vec<UseKind> {
    index
        .uses_of("source")
        .iter()
        .filter(|(_, _, use_)| code[usize::from(use_.range().start())..].starts_with('\''))
        .map(|(_, _, use_)| use_.kind())
        .collect()
}

#[test]
fn test_a_writer_string_that_only_an_evaluation_looks_up_is_a_possible_writer() {
    // The second `f()` skips the scalar and calls base `lapply()`, which
    // looks up `source()`. The body publishes that lookup and treats the
    // call as passing a writer. As for `lapply(1, 'source')` called
    // directly, the writer's targets are unknown, so `p` keeps its value.
    let body = "f <- function() { p <- 'a.R'; lapply(1, 'source'); source(p) }";
    let code = format!("lapply <- function(X, FUN) NULL; {body}; f(); lapply <- 1L; f()");
    let index = index_with_base(&code);
    assert_eq!(string_uses(&index, &code), vec![UseKind::Function]);
    assert_eq!(sources(&index, &code), vec![("sou", String::from("a.R"))]);

    let direct = "p <- 'a.R'; lapply(1, 'source'); source(p)";
    let index = index_with_base(direct);
    assert_eq!(string_uses(&index, direct), vec![UseKind::Function]);
    assert_eq!(sources(&index, direct), vec![("sou", String::from("a.R"))]);

    // Control: every evaluation calls the local `lapply()`.
    let code = format!("lapply <- function(X, FUN) NULL; {body}; f(); f()");
    let index = index_with_base(&code);
    assert_eq!(string_uses(&index, &code), vec![]);
    assert_eq!(sources(&index, &code), vec![("sou", String::from("a.R"))]);
}

#[test]
fn test_observations_keep_argument_lookups_and_the_caller_bypass() {
    let code = "target <- function(x) x; run <- function() lapply(1, target); run(); lapply <- identity; run()";
    let index = index_with_base(code);
    let kinds: Vec<_> = index
        .uses_of("target")
        .iter()
        .map(|(_, _, use_)| use_.kind())
        .collect();
    assert_eq!(kinds, vec![UseKind::Value, UseKind::Function]);
    assert!(index.also_captured().is_empty());

    // The written lookup sees the later `eval` binding, so it does not
    // evaluate the quoted block in the caller. The first `run()` evaluated
    // the block and the second captured it, so the assignment is possible.
    let code = "run <- function() { eval(quote(x <- 1)); x }; run(); eval <- identity; run()";
    assert_eq!(answer(code, "x"), Answer {
        reads: vec![(false, 1)],
        also_captured: vec!["x <- 1"],
        diagnostics: vec![("LazyShadow", "eval", nth(code, "eval", 1))],
    });
}

/// `eval(quote(y))` evaluates `y` in the caller without calling `quote()`
/// as an ordinary callee. Against an evaluation that captures `y`, in
/// either order, that counts as evaluating the argument. Evaluations that
/// agree keep the written answers.
///
/// The shortcut doesn't make `quote()` a second callee: both calls still
/// call `quote()`, and the outer `eval()` decides whether `y` runs. So the
/// conflict at `quote(y)` reports nothing for it.
///
/// Known gap: when only a rebinding of `eval` between the calls changes
/// that decision, Oak reports nothing. In R, the second and third rows
/// return the symbol `y` then `42L`, and `42L` then the symbol `y`. The
/// calls disagree, so Oak should report the ambiguity of the outer
/// `eval()` lookup.
#[test]
fn test_an_eval_of_a_quote_counts_as_evaluating_the_argument() {
    let body = "f <- function() eval(quote(y))";
    let lazy_shadow = |code: &str| vec![("LazyShadow", "eval", nth(code, "eval <-", 0))];
    let rows = [
        // R evaluates `y` in the first `f()` and returns the symbol in the second.
        {
            let code = format!("y <- 42L; {body}; f(); eval <- identity; f()");
            let diagnostics = lazy_shadow(&code);
            (code, vec![(true, 1)], vec!["y"], diagnostics)
        },
        // Known gap: the second `f()` skips the scalar and calls base
        // `eval()`, so the first `f()` returns the symbol, the second `42L`.
        (
            format!("y <- 42L; eval <- identity; {body}; f(); eval <- 1L; f()"),
            vec![(true, 1)],
            vec!["y"],
            vec![],
        ),
        // Known gap: the first `f()` returns `42L`, the second the symbol.
        (
            format!("y <- 42L; eval <- 1L; {body}; f(); eval <- identity; f()"),
            vec![(true, 1)],
            vec!["y"],
            vec![],
        ),
        (
            format!("y <- 42L; {body}; f()"),
            vec![(true, 1)],
            vec![],
            vec![],
        ),
        (
            format!("y <- 42L; {body}; f(); f()"),
            vec![(true, 1)],
            vec![],
            vec![],
        ),
    ];
    for (code, reads, also_captured, diagnostics) in rows {
        let actual = answer(&code, "y");
        assert_eq!(
            (
                code.as_str(),
                actual.reads,
                actual.also_captured,
                actual.diagnostics
            ),
            (code.as_str(), reads, also_captured, diagnostics)
        );
    }
}

/// Evaluations keep each distinct callee without searching attaches to
/// explain why a later evaluation selected a different one.
#[test]
fn test_evaluations_search_no_attaches_to_explain_a_new_choice() {
    let rows = [
        "library(pkg); f <- function() foo(1); f(); f(); f()",
        "f <- function() foo(1); f(); library(pkg); f(); f()",
        "library(pkg); foo(1); foo(1)",
        "f <- function() on_load(y); f(); library(rlang); f(); f()",
    ];
    for code in rows {
        let resolver = TestImportsResolver::with_base().with_exports("pkg", &["foo"]);
        let attach_lookups = resolver.attach_lookups();
        build_with(code, resolver);
        assert_eq!((code, attach_lookups.get()), (code, 0));
    }
}

/// One evaluation calls base `bquote()`, which captures its argument with
/// holes, and another calls `identity()`, which evaluates it. Either order
/// reports one ambiguity at the call. Where the written lookup reports the
/// later `bquote <- identity`, that cause stays. Otherwise the call itself
/// reports the conflicting treatment. A single treatment reports nothing.
/// The same holds when the call sits in a helper `h()` that `f()` calls.
#[test]
fn test_a_partial_capture_against_an_evaluation_is_ambiguous_in_either_order() {
    let head = ". <- identity; y <- 1L; z <- 2L; ";
    let body = "bquote(.(y) + z)";
    let nested = "{ h <- function() bquote(.(y) + z); h() }";
    let lazy_shadow = |code: &str| ("LazyShadow", "bquote", nth(code, "bquote", 1));
    let mut rows = Vec::new();
    for helper in [body, nested] {
        let code = format!("{head}f <- function() {helper}; f(); bquote <- identity; f()");
        rows.push((code.clone(), vec![lazy_shadow(&code)]));
        let code =
            format!("{head}bquote <- identity; f <- function() {helper}; f(); bquote <- 1L; f()");
        rows.push((code.clone(), vec![conflict(&code, body)]));
        rows.push((format!("{head}f <- function() {helper}; f()"), vec![]));
        rows.push((
            format!("{head}bquote <- identity; f <- function() {helper}; f()"),
            vec![],
        ));
    }
    for (code, expected) in &rows {
        let index = index_with_base(code);
        let actual = answer_of(&index, code, "z").diagnostics;
        assert_eq!((code.as_str(), &actual), (code.as_str(), expected));
        assert_eq!(index.diagnostics().len(), expected.len());
    }
}

/// Even when the scan visits `42` in place, lookup for `quote()` skips
/// the same scalar binding as in a direct call.
#[test]
fn test_the_quote_head_of_an_evaluated_expression_records_its_skip() {
    let skips = |code: &str| {
        let index = index_with_base(code);
        index
            .uses_of("quote")
            .iter()
            .filter(|(_, _, use_)| use_.kind() == UseKind::Function)
            .map(|(scope, site, _)| index.observed_skip(*scope, *site))
            .collect::<Vec<_>>()
    };
    let direct = skips("value <- function() 1; quote <- value(); quote(42)");
    let evaluated = skips("value <- function() 1; quote <- value(); eval(quote(42))");
    assert_eq!(direct.len(), 1);
    assert!(direct[0].is_some());
    assert_eq!(evaluated, direct);
}

/// The index records each call's own scope as its skip. The walk adds these
/// records from the innermost function outwards, but `observed_skip()` needs
/// them in scope order.
#[test]
fn test_calls_in_nested_functions_keep_their_skips() {
    let index = index_with_base(
        "c <- 1; f <- function() { c <- 1; g <- function() { c <- 1; c(1) }; c(2) }; c(3)",
    );
    let skips: Vec<_> = index
        .uses_of("c")
        .into_iter()
        .map(|(scope, site, _)| (scope, index.observed_skip(scope, site)))
        .collect();
    let own = [0, 1, 2].map(|id| (ScopeId::from(id), Some(ScopeId::from(id))));
    assert_eq!(skips, own);
}
