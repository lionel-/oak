//! Calls whose effects the scan reads from a stub declaration's operands:
//! explicit environment arguments, and arguments matched to the complete
//! signature as R matches them.

use std::ops::Range;

use aether_parser::parse;
use aether_parser::RParserOptions;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index::effects::DeclarationTable;
use oak_index::resolver::AttachBinder;
use oak_index::resolver::AttachLookup;
use oak_index::resolver::BinderDeclaration;
use oak_index::resolver::ImportedEffects;
use oak_index::semantic_index::AmbiguityReason;
use oak_index::semantic_index::AttachRegion;
use oak_index::semantic_index::CalleeKind;
use oak_index::semantic_index::CalleeUsage;
use oak_index::semantic_index::EvalEnv;
use oak_index::semantic_index::EvalTiming;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::ScopeKind;
use oak_index::semantic_index::SemanticCallKind;
use oak_index::semantic_index::SemanticDiagnostic;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::SymbolFlags;
use oak_index::semantic_index::UseKind;
use oak_index::stubs;
use oak_index::stubs::bundled_declarations;
use oak_index::stubs::parse_stub;
use oak_index::stubs::ParsedStub;
use oak_index::value::Value;
use oak_index::ExportFact;
use oak_index::ImportsResolver;
use oak_index::SourceContext;
use oak_index::SourceMiss;
use oak_index::SourceResolution;

use crate::common::build_with;
use crate::common::candidate_packages;
use crate::common::index_with_base;
use crate::common::semantic_call_kinds;
use crate::common::shadow_sites;
use crate::resolvers::MissingPackageResolver;
use crate::resolvers::TestImportsResolver;

const NESTED_EAGER: ScopeKind = ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager);
const UNIDENTIFIED_EAGER: ScopeKind = ScopeKind::UnidentifiedNested(EvalTiming::Eager);
const UNIDENTIFIED_LAZY: ScopeKind = ScopeKind::UnidentifiedNested(EvalTiming::Lazy);
const CURRENT_LAZY: ScopeKind = ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy);

#[test]
fn test_eval_block_runs_in_an_identified_environment() {
    // The caller's frame, written at the call or, at the top level of a
    // file, as the global environment.
    for code in [
        "evalq(x <- 1, environment())",
        "evalq(x <- 1, globalenv())",
        "local(x <- 1, envir = environment())",
        "local(x <- 1, globalenv())",
    ] {
        let index = index_with_base(code);
        assert_eq!(nse_scopes(&index), []);
        assert!(bound_in(&index, ScopeId::from(0), "x"));
    }

    // A new environment under the caller's frame.
    for code in [
        "evalq(x <- 1, new.env())",
        "local(x <- 1, envir = new.env())",
    ] {
        let index = index_with_base(code);
        assert_eq!(nse_scopes(&index), [NESTED_EAGER]);
        assert!(!bound_in(&index, ScopeId::from(0), "x"));
    }

    // Lazy blocks follow their environment too.
    for code in [
        "withr::defer(x <- 1, envir = environment())",
        "rlang::on_load(x <- 1, env = globalenv())",
    ] {
        let index = index_with_base(code);
        assert_eq!(nse_scopes(&index), [CURRENT_LAZY]);
        assert!(bound_in(&index, ScopeId::from(0), "x"));
    }
}

#[test]
fn test_frame_producers_come_from_the_resolved_declaration() {
    let source = "\
frame <- function() declare(oak({ Returns(Environment(.(parent.frame()))) }))
environment <- function() declare(oak({ Returns(Environment) }))
evalq <- function(expr, envir) declare(oak({ Eval(.(substitute(expr)), envir = .(envir)) }))
";
    let stub = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(stub.diagnostics(), []);
    let table = DeclarationTable::new([("base", &stub)]);
    let index = build_with("e <- frame(); evalq(x <- 1, e)", TableResolver(&table));
    assert_eq!(nse_scopes(&index), []);
    assert!(bound_in(&index, ScopeId::from(0), "x"));
    let index = build_with("evalq(x <- 1, environment())", TableResolver(&table));
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
}

#[test]
fn test_frame_identity_follows_assignments_and_agreeing_paths() {
    for setup in [
        "e <- environment()",
        "e <- base::environment()",
        "e <- rlang::current_env()",
        "first <- environment(); e <- first",
        "e <- other <- environment()",
        "other <- e <- environment()",
        "if (flag) e <- environment() else e <- rlang::current_env()",
    ] {
        for call in [
            "evalq(p <- 'b.R', e)",
            "eval(quote(p <- 'b.R'), e)",
            "local(p <- 'b.R', e)",
            "with(e, p <- 'b.R')",
        ] {
            let code = format!("f <- function() {{ {setup}; {call}; source(p) }}");
            assert_eq!(sourced_paths(&code), ["b.R"]);
            assert_eq!(nse_scopes(&index_with_base(&code)), []);
        }
    }
    let index = index_with_base("local({ e <- environment(); evalq(x <- 1, e) })");
    assert_eq!(nse_scopes(&index), [NESTED_EAGER]);
    assert!(bound_in(&index, ScopeId::from(1), "x"));
    let index =
        index_with_base("f <- function() on.exit({ e <- environment(); evalq(x <- 1, e) })");
    assert_eq!(nse_scopes(&index), [CURRENT_LAZY]);
    assert!(bound_in(&index, ScopeId::from(1), "x"));
}

#[test]
fn test_global_and_file_identities_only_agree_at_the_reader() {
    for producer in ["globalenv()", "rlang::global_env()"] {
        let code = format!("e <- {producer}; evalq(p <- 'b.R', e); source(p)");
        assert_eq!(sourced_paths(&code), ["b.R"]);
        let code = format!("f <- function() {{ {code} }}");
        assert_eq!(nse_scopes(&index_with_base(&code)), [UNIDENTIFIED_EAGER]);
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
    }
    let index =
        index_with_base("if (flag) e <- environment() else e <- globalenv(); evalq(x <- 1, e)");
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
}

#[test]
fn test_environment_identities_that_cannot_place_a_block() {
    for producer in [
        "parent.frame()",
        "parent.frame(1)",
        "parent.frame(2)",
        "rlang::caller_env()",
        "new.env()",
        "rlang::env()",
        "make_env()",
        "environment(NULL)",
        "environment(f)",
        "list2env(x)",
        "as.environment(x)",
        "asNamespace('base')",
        "emptyenv()",
        "baseenv()",
        "topenv()",
        "parent.env(e)",
        "Class$new()",
        "data.frame(x = 1)",
    ] {
        let code = format!("e <- {producer}; evalq(x <- 1, e)");
        assert_eq!(nse_scopes(&index_with_base(&code)), [UNIDENTIFIED_EAGER]);
    }
    for code in [
        "e <- environment(); e$x <- 1; evalq(x <- 1, e)",
        "e <- environment(); f <- function() evalq(x <- 1, e)",
        "f <- function(e) evalq(x <- 1, e); f(environment())",
        "e <- environment(); while (flag) evalq(x <- 1, e)",
        "while (flag) { e <- base::environment(); evalq(x <- 1, e) }",
        "evalq(x <- 1, environment(NULL))",
        "evalq(x <- 1, parent.frame(1))",
        "evalq(x <- 1, rlang::env())",
    ] {
        assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    }
    let index = index_with_base("e <- environment(); local(evalq(x <- 1, e))");
    assert_eq!(nse_scopes(&index), [NESTED_EAGER, UNIDENTIFIED_EAGER]);
}

#[test]
fn test_frame_mutation_and_timing_limits() {
    // The default for `x` prevents Oak from entering `g()`, so it misses
    // the write through `e` and keeps `"a.R"`. R sources `b.R`.
    let code = "f <- function() { p <- 'a.R'; e <- environment(); g <- function(x = 1) evalq(p <- 'b.R', e); g(); source(p) }";
    assert_eq!(sourced_paths(code), ["a.R"]);
    assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    // Without a default, Oak enters `g()` and sees a possible write to
    // `p` through `e`, so it can't resolve `source(p)`. R sources `b.R`.
    for code in [
        "f <- function() { p <- 'a.R'; e <- environment(); g <- function() evalq(p <- 'b.R', e); g(); source(p) }",
        "f <- function() { p <- 'a.R'; e <- environment(); g <- function(x) evalq(p <- 'b.R', e); g(1); source(p) }",
    ] {
        assert!(sourced_paths(code).is_empty());
        assert!(index_with_base(code).has_dynamic_source());
        assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    }
    // A replacement loses the root's identity but not its aliases'.
    let index = index_with_base(
        "f <- function() { e <- environment(); a <- e; a$e <- globalenv(); evalq(x <- 1, e) }",
    );
    assert_eq!(nse_scopes(&index), []);
    // Delayed values read the frame at registration, not forcing.
    let code = "e <- environment(); p <- 'a.R'; delayedAssign('x', source(p), eval.env = e); p <- 'b.R'; x";
    assert_eq!(sourced_paths(code), ["a.R"]);
}

#[test]
fn test_candidate_argument_treatments() {
    let parse_declaration = |source| {
        let stub = parse_stub(&parse(source, RParserOptions::default()).tree());
        assert_eq!(stub.diagnostics(), []);
        stub
    };
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_declaration(base);
    let first = parse_declaration("f <- function(x, y) declare(oak({ .(substitute(y)) }))");
    let second = parse_declaration("f <- function(y, x) declare(oak({ .(substitute(y)) }))");
    let table = DeclarationTable::new([("base", &base), ("base", &first), ("mask", &second)]);
    // In R both callees force x. Only the local function forces y. Test
    // the captured write by asking whether the old path is still exact.
    let local = "if (k) f <- function(x, y) x + y";
    let attach = "if (k) library(mask)";
    for (guard, call, bound, dynamic) in [
        (local, "f(a <- 1, b <- 2)", true, true),
        (local, "f(y = b <- 2, x = a <- 1)", true, true),
        ("NULL", "f(a <- 1, b <- 2)", true, false),
        // Both package functions quote y. They disagree on which actual
        // that is unless R can match the arguments by name.
        (attach, "f(a <- 1, b <- 2)", false, true),
        (attach, "f(y = b <- 2, x = a <- 1)", true, false),
    ] {
        let body = format!("{guard}; b <- 'keep.R'; {call}; source(b); a");
        for code in call_contexts(&body) {
            let index = build_with(&code, TableResolver(&table));
            assert_eq!(read_binding(&index, "a"), (bound, true));
            assert_eq!(index.has_dynamic_source(), dynamic);
        }
    }

    // In R the local function accepts extra and forces x. Both package
    // functions reject the call before forcing any argument.
    for (guard, possible) in [("if (k) f <- function(x, extra) x", true), (attach, false)] {
        let body = format!("{guard}; f(a <- 1, extra = 2); a");
        for code in call_contexts(&body) {
            let index = build_with(&code, TableResolver(&table));
            assert_eq!(read_binding(&index, "a"), (false, possible));
        }
    }
}

#[test]
fn test_candidate_caller_evaluation() {
    // In R both evalq and identity bind a in the caller. An ordinary
    // argument establishes a definition but not an exact source path.
    for (guard, dynamic) in [("if (k) evalq <- identity; ", true), ("", false)] {
        let body = format!("{guard}evalq(a <- 'a.R'); source(a)");
        for code in call_contexts(&body) {
            let index = index_with_base(&code);
            assert_eq!(read_binding(&index, "a"), (true, true));
            assert_eq!(index.has_dynamic_source(), dynamic);
        }
    }
}

#[test]
fn test_candidate_explicit_caller_first() {
    let body = "if (k) evalq <- function(expr, envir) expr; evalq(envir = base::environment(), expr = a <- 1); a";
    for code in call_contexts(body) {
        assert_eq!(read_binding(&index_with_base(&code), "a"), (true, true));
    }
}

#[test]
fn test_candidate_loop_rebinding() {
    // Both callees evaluate y <- 1 in the caller on every iteration.
    for code in call_contexts("for (i in 1:2) { evalq(y <- 1); y; evalq <- identity }") {
        assert_eq!(read_binding(&index_with_base(&code), "y"), (true, true));
    }
    // Known gap: 1:2 is nonempty, so y is bound after the loop in R.
    // Oak keeps a zero-iteration path for every for loop.
    for code in call_contexts("for (i in 1:2) { evalq(y <- 1); evalq <- identity }; y") {
        assert_eq!(read_binding(&index_with_base(&code), "y"), (false, true));
    }
}

#[test]
fn test_candidate_quoted_write() {
    // Known gap: R binds y on the path where quote is identity. Oak
    // indexes the quoted argument without the possible definition that
    // navigation needs, including when identity wins on a later iteration.
    for body in [
        "if (k) quote <- identity; quote(y <- 1); y",
        "for (i in 1:2) { quote(y <- 1); quote <- identity }; y",
    ] {
        for code in call_contexts(body) {
            assert_eq!(read_binding(&index_with_base(&code), "y"), (false, false));
        }
    }
}

#[test]
fn test_candidate_rejection_with_quoted_argument() {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "quote <- function(x) declare(oak({ .(substitute(x)) }))";
    let mask = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(mask.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("mask", &mask)]);

    // Known gap: R sources a.R on both paths. Base quotes the assignment
    // and mask rejects the unmatched expr before evaluating it. Oak treats
    // the argument as uncertain when only one candidate rejects the call.
    let body = "if (k) library(mask); p <- 'a.R'; tryCatch(quote(expr = p <- 'b.R'), error = function(e) NULL); source(p)";
    for code in call_contexts(body) {
        let index = build_with(&code, TableResolver(&table));
        assert!(index.has_dynamic_source());
        assert!(!index
            .semantic_calls()
            .iter()
            .any(|call| matches!(call.kind(), SemanticCallKind::Source { .. })));
    }
}

#[test]
fn test_candidate_undeclared_export() {
    for code in call_contexts("if (k) library(mask); evalq(y <- 1); y") {
        let resolver = TestImportsResolver::with_base().with_exports("mask", &["evalq"]);
        assert_eq!(
            read_binding(&build_with(&code, resolver), "y"),
            (true, true)
        );
    }
}

/// `Eval(.(substitute(expr)), envir = .(envir))` evaluates the expression
/// the caller wrote, as `evalq()` does, so a function declared with it gets
/// `evalq()`'s answers: the block runs in place in `envir`, `p` is "b.R"
/// when `source(p)` reads it, and `new.env()` gives the block a nested scope.
/// It is not an indirect evaluation of unknown code.
#[test]
fn test_substituted_eval_operand_runs_in_place_as_evalq() {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "eval_sub <- function(expr, envir = parent.frame()) {
                      declare(oak({ Eval(.(substitute(expr)), envir = .(envir)) }))
                  }";
    let evaltest = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(evaltest.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("evaltest", &evaltest)]);
    let check = |call: &str| {
        let code = format!("library(evaltest)\np <- 'a.R'\n{call}\nsource(p)");
        let index = build_with(&code, TableResolver(&table));
        (
            nse_scopes(&index),
            sourced_paths_in(&index),
            index.has_dynamic_source(),
            index.export_writes().has_dynamic_exports(),
        )
    };
    for arguments in ["p <- 'b.R'", "p <- 'b.R', environment()"] {
        let evalq = check(&format!("evalq({arguments})"));
        assert_eq!(
            (&evalq.0, &evalq.1, evalq.2),
            (&vec![], &vec![String::from("b.R")], false)
        );
        assert_eq!(check(&format!("eval_sub({arguments})")), evalq);
    }
    let evalq = check("evalq(p <- 'b.R', new.env())");
    assert_eq!(evalq.0, [NESTED_EAGER]);
    assert_eq!(check("eval_sub(p <- 'b.R', new.env())"), evalq);
}

/// Retaining the written expression in a result never replaces an
/// evaluation of it: `delayedAssign()`-style values keep their delayed visit,
/// and an evaluation in place still runs. Retained in every branch of a
/// result, the expression is captured: the call reads nothing.
#[test]
fn test_retained_syntax_keeps_evaluations_and_captures_in_result_branches() {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "
        delay_a <- function(x, value, e) declare(oak({
            Assign(.(x), .(substitute(value)), envir = .(e), value_envir = .(e))
        }))
        delay_r <- function(x, value, e) declare(oak({
            Assign(.(x), .(substitute(value)), envir = .(e), value_envir = .(e))
            Returns(.(substitute(value)))
        }))
        place_a <- function(x) declare(oak({ Eval(.(substitute(x))) }))
        place_r <- function(x) declare(oak({ Eval(.(substitute(x))); Returns(.(substitute(x))) }))
        place_s <- function(x) declare(oak({ .(substitute(x)); Eval(.(substitute(x))) }))
        retain_s <- function(x, flag = TRUE) declare(oak({
            Returns(if (.(flag)) .(substitute(x)) else .(substitute(x)))
        }))
        retain_v <- function(x, flag = TRUE) declare(oak({
            Returns(if (.(flag)) .(x) else .(substitute(x)))
        }))";
    let retaining = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(retaining.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("retaining", &retaining)]);
    let index = |call: &str| {
        build_with(
            &format!("library(retaining)\n{call}"),
            TableResolver(&table),
        )
    };

    let delayed = definitions_of(&index("delay_a('p', y <- 1, environment())"), "y");
    assert!(!delayed.is_empty());
    assert_eq!(
        definitions_of(&index("delay_r('p', y <- 1, environment())"), "y"),
        delayed
    );

    let in_place = definitions_of(&index("place_a(y <- 1)"), "y");
    assert_eq!(
        in_place.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        [ScopeKind::File]
    );
    for call in ["place_r(y <- 1)", "place_s(y <- 1)"] {
        assert_eq!(definitions_of(&index(call), "y"), in_place, "{call}");
    }

    assert_eq!(index("retain_s(missing_name)").uses_of("missing_name"), []);
    assert_eq!(
        index("retain_v(missing_name)")
            .uses_of("missing_name")
            .len(),
        1
    );
}

/// Each definition of `name` in the index, with the kind of its scope.
fn definitions_of(index: &SemanticIndex, name: &str) -> Vec<(ScopeKind, Range<usize>)> {
    index
        .scope_ids()
        .flat_map(|scope| {
            let symbols = index.symbols(scope);
            index
                .definitions(scope)
                .iter()
                .filter(|(_, definition)| symbols.symbol(definition.symbol()).name() == name)
                .map(|(_, definition)| (index.scope(scope).kind(), Range::from(definition.range())))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn evalq_table() -> DeclarationTable {
    candidate_table("")
}

fn candidate_table(unattached: &str) -> DeclarationTable {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "evalq <- function(expr) declare(oak({ .(substitute(expr)) }))
                  f <- function(x, y) declare(oak({ .(substitute(x)) }))";
    let quoter = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(quoter.diagnostics(), []);
    let source = "evalq <- function(expr) declare(oak({ Eval(.(substitute(expr)), envir = .(parent.frame())) }))
                  f <- function(x, y) declare(oak({ Eval(.(substitute(x)), envir = .(parent.frame())) }))";
    let same = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(same.diagnostics(), []);
    let third = parse_stub(&parse(unattached, RParserOptions::default()).tree());
    assert_eq!(third.diagnostics(), []);
    DeclarationTable::new([
        ("base", &base),
        ("quoter", &quoter),
        ("same", &same),
        ("third", &third),
    ])
}

#[test]
fn test_candidate_reattach_order() {
    let table = evalq_table();
    let mut resolver = TableResolver(&table);
    let attached = ["same".into(), "quoter".into(), "same".into()];
    let quoter = table.lookup("quoter", "evalq");
    assert_eq!(
        resolver.resolve_effects("evalq", UseKind::Function, &attached),
        ImportedEffects::Settled(quoter.clone())
    );
    let AttachLookup::Supplier { site, declaration } =
        resolver.attach_lookup("evalq", UseKind::Function, &attached, 0..3)
    else {
        panic!("Missing evalq supplier")
    };
    assert_eq!((site, declaration), (1, quoter));
}

const REATTACH_BODY: &str = "library(quoter); library(same); f(a <- 'a.R', b <- 1); source(a); b";

#[test]
fn test_candidate_reattach_scan() {
    let table = evalq_table();
    // The first attach fixes same's position. Attaching it again cannot
    // move it ahead of quoter, so only the first program assigns a.
    for (prefix, a, path) in [
        ("", (true, true), Some("a.R")),
        ("library(same); ", (false, false), None),
    ] {
        let code = format!("{prefix}{REATTACH_BODY}");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!(read_binding(&index, "a"), a);
        assert_eq!(read_binding(&index, "b"), (true, true));
        assert_source_path(&index, path);
        assert!(index.diagnostics().is_empty());
    }
}

const QUOTES_Y: &str = "f <- function(x, y) declare(oak({ .(substitute(y)) }))";

#[test]
fn test_candidate_reattach_precision() {
    // Only the unattached third package quotes y. Even a real choice
    // between same and quoter should leave b definitely bound.
    let table = candidate_table(QUOTES_Y);
    let bound = (true, true);
    let possible = (false, true);
    for (prefix, a, b, path, quiet) in [
        (
            "library(same); if (k) library(other)",
            bound,
            bound,
            Some("a.R"),
            true,
        ),
        (
            "library(same); while (k) library(other)",
            bound,
            bound,
            Some("a.R"),
            true,
        ),
        (
            "library(same); if (k) library(quoter)",
            possible,
            bound,
            None,
            false,
        ),
        (
            "library(same); while (k) library(quoter)",
            possible,
            bound,
            None,
            true,
        ),
        // These repeats cannot move an already attached package, so the
        // answers are those of the program without them.
        (
            "library(same); if (k) library(same)",
            bound,
            bound,
            Some("a.R"),
            true,
        ),
        (
            "library(quoter); library(same); if (k) library(quoter)",
            bound,
            bound,
            Some("a.R"),
            true,
        ),
        (
            "library(quoter); library(same); while (k) library(quoter)",
            bound,
            bound,
            Some("a.R"),
            true,
        ),
    ] {
        let code = format!("{prefix}; f(a <- 'a.R', b <- 1); source(a); b");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((prefix, read_binding(&index, "a")), (prefix, a));
        assert_eq!((prefix, read_binding(&index, "b")), (prefix, b));
        assert_source_path(&index, path);
        assert_eq!((prefix, index.diagnostics().is_empty()), (prefix, quiet));
    }
}

#[test]
fn test_candidate_conditional_reattach() {
    // The unattached third package quotes y. Losing the order must not
    // bring in its declaration.
    let table = candidate_table(QUOTES_Y);
    for (prefix, witness) in [
        ("if (k) library(same); ", true),
        ("if (k) { library(same); library(other) }; ", false),
        ("if (k) library(other) else library(same); ", false),
        ("while (k) library(same); ", false),
        ("while (k) { library(other); library(same) }; ", false),
    ] {
        let code = format!("{prefix}{REATTACH_BODY}");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((prefix, read_binding(&index, "a")), (prefix, (false, true)));
        assert_source_path(&index, None);
        // Both functions evaluate y in the caller.
        assert_eq!((prefix, read_binding(&index, "b")), (prefix, (true, true)));

        if !witness {
            assert!(index.diagnostics().is_empty());
            continue;
        }
        // The first attach changes the winner even though quoter supplies f.
        assert_eq!(index.diagnostics(), [
            SemanticDiagnostic::AmbiguousCalleeResolution {
                name: "f".into(),
                call_range: TextRange::new(54.into(), 75.into()),
                reason: AmbiguityReason::ConditionalAttach {
                    package: "same".into(),
                    attach_range: TextRange::new(7.into(), 20.into()),
                },
            }
        ]);
    }
}

#[test]
fn test_candidate_reattach_in_lazy_body() {
    let table = evalq_table();
    for (suffix, a, path) in [
        ("run()", (true, true), Some("a.R")),
        ("library(same); run()", (false, false), None),
        // `run()` first attaches `same` after `quoter`, so lookup finds
        // `same::f()` first and evaluates `a`. Reattaching `same` at file
        // scope doesn't move it.
        ("run(); library(same)", (true, true), Some("a.R")),
        // Without the call, the body reads the file's final search path,
        // where `same` is already attached.
        ("library(same)", (false, false), None),
        // When k is true, quoter wins: the body's second attach does not
        // move same. The file attach has no witness in the body.
        ("if (k) library(same); run()", (false, true), None),
        ("while (k) library(same); run()", (false, true), None),
    ] {
        let code = format!("run <- function() {{ {REATTACH_BODY} }}; {suffix}");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((suffix, read_binding(&index, "a")), (suffix, a));
        assert_eq!((suffix, read_binding(&index, "b")), (suffix, (true, true)));
        assert_source_path(&index, path);
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn test_candidate_observed_in_a_helper_directs_argument_matching() {
    // The attach at the end of `run()` changes which `f()` a later call
    // selects. The body's scan starts with the first observed choice and
    // also considers the final search path. When the two disagree, `a`
    // isn't an exact input. Without a call, `same::f()` alone can bind `a`.
    let table = evalq_table();
    let same_first =
        "library(same); run <- function() { f(a <- 'a.R', b <- 1); source(a); library(quoter) }";
    let quoter_first =
        "library(quoter); run <- function() { f(a <- 'a.R', b <- 1); source(a); library(same) }";
    for (code, a, also_captured, expected_diagnostics) in [
        // `same::f()` evaluates `a` at `run()`, but the final search path
        // selects `quoter::f()`.
        (
            format!("{same_first}; run()"),
            (false, true),
            vec![],
            vec![],
        ),
        // The second evaluation selects `quoter::f()`, which captures `a`.
        (
            format!("{same_first}; run(); run()"),
            (false, true),
            vec!["a <- 'a.R'"],
            vec![("ConflictingArgumentTreatment", "f(a <- 'a.R', b <- 1)")],
        ),
        (same_first.to_string(), (true, true), vec![], vec![]),
        // The only evaluation captures `a`. Under that capture, the written
        // evaluation through `same::f()` is a possible alternative that
        // adds no definition.
        (
            format!("{quoter_first}; run()"),
            (false, false),
            vec![],
            vec![],
        ),
        (
            format!("{quoter_first}; run(); run()"),
            (false, true),
            vec!["a <- 'a.R'"],
            vec![("ConflictingArgumentTreatment", "f(a <- 'a.R', b <- 1)")],
        ),
    ] {
        let index = build_with(&code, TableResolver(&table));
        let answer = crate::helper_observations::answer_of(&index, &code, "a");
        let diagnostics: Vec<_> = answer
            .diagnostics
            .iter()
            .map(|(reason, cause, _)| (*reason, *cause))
            .collect();
        assert_eq!(
            (
                code.as_str(),
                read_binding(&index, "a"),
                answer.also_captured,
                diagnostics
            ),
            (code.as_str(), a, also_captured, expected_diagnostics)
        );
        let expected_path = (a == (true, true)).then_some("a.R");
        assert_source_path(&index, expected_path);
    }
}

#[test]
fn test_candidate_inherited_reattach() {
    // The body inherits the conditional site with the file's order. When k
    // is true, quoter wins, although same is attached on entry.
    let table = candidate_table(QUOTES_Y);
    let body = "f(a <- 'a.R', b <- 1); source(a); b";
    for (prefix, a, path) in [
        (
            "library(quoter); library(same); ",
            (true, true),
            Some("a.R"),
        ),
        (
            "if (k) library(same); library(quoter); library(same); ",
            (false, true),
            None,
        ),
        (
            "library(same); library(quoter); if (k) library(same); ",
            (false, false),
            None,
        ),
    ] {
        let code = format!("{prefix}run <- function() {{ {body} }}; run()");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((prefix, read_binding(&index, "a")), (prefix, a));
        assert_eq!((prefix, read_binding(&index, "b")), (prefix, (true, true)));
        assert_source_path(&index, path);
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn test_candidate_earlier_hook() {
    // When k is true, the hook attaches same before quoter, and the later
    // library(same) does not move it, so quoter wins. The site of same that
    // the body requires on entry cannot rule out that earlier attach.
    let table = candidate_table(QUOTES_Y);
    let body = "f(a <- 'a.R', b <- 1); source(a); b";
    let hook = "if (k) local({ on.exit(library(same)) }); ";
    let attaches = "library(quoter); library(same); ";
    let possible = (false, true);
    let bound = (true, true);
    let earlier = format!("{hook}{attaches}run <- function() {{ {body} }}; run()");
    for (code, a, path) in [
        (
            format!("{attaches}run <- function() {{ {body} }}; run()"),
            bound,
            Some("a.R"),
        ),
        // The body requires same on entry, yet the hook's earlier site
        // still reaches it.
        (earlier.clone(), possible, None),
        (
            format!("outer <- function() {{ {earlier} }}"),
            possible,
            None,
        ),
        (
            format!("{hook}run <- function() {{ {attaches}{body} }}; run()"),
            possible,
            None,
        ),
        // After the required site, the hook's attach is a proven no-op.
        (
            format!("{attaches}{hook}run <- function() {{ {body} }}; run()"),
            bound,
            Some("a.R"),
        ),
        (
            format!(
                "outer <- function() {{ {attaches}{hook}run <- function() {{ {body} }}; run() }}"
            ),
            bound,
            Some("a.R"),
        ),
    ] {
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((&code, read_binding(&index, "a")), (&code, a));
        assert_eq!((&code, read_binding(&index, "b")), (&code, bound));
        assert_source_path(&index, path);
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn test_candidate_unconfirmed_attach() {
    // With flag true, the call attaches the package named by the value of
    // the variable. When a reading Oak can name may supply evalq, the
    // callee may be any function the table declares for the name. There is
    // no site to cite for the other reading.
    let table = evalq_table();
    let possible = (false, true);
    let bound = (true, true);
    let dynamic = "same <- paste0('quo', 'ter'); library(same, character.only = flag)";
    for (prefix, a, path) in [
        (dynamic.to_string(), possible, None),
        // Attaching same again proves nothing about the other reading.
        (format!("library(same); {dynamic}"), possible, None),
        // Both readings are named, and quoter may supply evalq even though
        // other cannot.
        (
            "other <- 'quoter'; library(other, character.only = flag)".to_string(),
            possible,
            None,
        ),
        // Known limitation, from before: with flag true, the call attaches
        // quoter, so a should be possible and the source dynamic. Oak cannot
        // read the value of paste0(), so it names only other, which cannot
        // supply evalq. An unnamed reading counts for no name.
        (
            "other <- paste0('quo', 'ter'); library(other, character.only = flag)".to_string(),
            bound,
            Some("a.R"),
        ),
    ] {
        for code in call_contexts(&format!("{prefix}; evalq(a <- 'a.R'); source(a)")) {
            let index = build_with(&code, TableResolver(&table));
            assert_eq!((&code, read_binding(&index, "a")), (&code, a));
            assert_source_path(&index, path);
            assert!(index.diagnostics().is_empty());
        }
    }
    // The filter lets other through, but its lookup finds no evalq. That
    // miss on the named reading adds nothing.
    for code in call_contexts("library(other, character.only = flag); evalq(a <- 'a.R'); source(a)")
    {
        let index = build_with(&code, LooseFilter(TableResolver(&table)));
        assert_eq!((&code, read_binding(&index, "a")), (&code, bound));
        assert_source_path(&index, Some("a.R"));
    }
    // third quotes y. Only the reading Oak cannot name can supply it.
    let table = candidate_table(QUOTES_Y);
    for code in call_contexts(
        "library(same); library(quoter, character.only = flag); \
            f(a <- 'a.R', b <- 1); source(a); b",
    ) {
        let index = build_with(&code, TableResolver(&table));
        assert_eq!((&code, read_binding(&index, "a")), (&code, possible));
        assert_eq!((&code, read_binding(&index, "b")), (&code, possible));
        assert_source_path(&index, None);
    }
}

#[test]
fn test_candidate_singleton_witness_reuses_the_lookup() {
    // The lookup of quoter on its own already finds the winner of the path
    // the arm adds, so the witness needs no second package walk.
    let table = evalq_table();
    let code = "if (k) library(quoter); f(a <- 'a.R', b <- 1); source(a); b";
    let index = build_with(code, WithoutAttachLookup(TableResolver(&table)));
    assert_eq!(read_binding(&index, "a"), (false, true));
    assert_eq!(read_binding(&index, "b"), (true, true));
    assert_source_path(&index, None);
    let [SemanticDiagnostic::AmbiguousCalleeResolution {
        reason: AmbiguityReason::ConditionalAttach { attach_range, .. },
        ..
    }] = index.diagnostics()
    else {
        panic!("Expected one attach warning")
    };
    assert_eq!(
        &code[Range::<usize>::from(*attach_range)],
        "library(quoter)"
    );
}

#[test]
fn test_candidate_equal_declarations_keep_fold_caution() {
    // third declares c as base does. A possible attach of third rules out
    // folding the call, even when every path then calls third's c, as in
    // the second program: only a proven no-op reattach has no competitor.
    let table = candidate_table(
        "c <- function(..., recursive = FALSE, use.names = TRUE) {
            declare(oak({ Returns(Combine(..., recursive = .(recursive), use.names = .(use.names))) }))
        }",
    );
    for (prefix, path) in [
        ("if (k) library(third)", None),
        ("if (k) library(third); library(third)", None),
        ("library(third); if (k) library(third)", Some("a.R")),
    ] {
        let code = format!("{prefix}; source(c('a.R'))");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!(
            (prefix, sourced_paths_in(&index)),
            (prefix, Vec::from_iter(path.map(String::from)))
        );
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn test_candidate_noop_witness() {
    // Only the first attach can change the winner, even when the lazy
    // body searches the file's sites most recent first.
    let table = evalq_table();
    let body = "f(a <- 'a.R', b <- 1); source(a); b";
    let attaches = "if (j) { library(quoter); library(quoter) }";
    for code in [
        format!("{attaches}; {body}"),
        format!("run <- function() {{ {body} }}; {attaches}; run()"),
    ] {
        let index = build_with(&code, TableResolver(&table));
        assert_eq!(read_binding(&index, "a"), (false, true));
        assert_eq!(read_binding(&index, "b"), (true, true));
        assert_source_path(&index, None);
        let [SemanticDiagnostic::AmbiguousCalleeResolution {
            reason: AmbiguityReason::ConditionalAttach { attach_range, .. },
            ..
        }] = index.diagnostics()
        else {
            panic!("Expected one attach warning for {code}")
        };
        assert_eq!(
            &code[Range::<usize>::from(*attach_range)],
            "library(quoter)"
        );
        assert_eq!(
            Some(usize::from(attach_range.start())),
            code.find("library(quoter)")
        );
    }
}

#[test]
fn test_candidate_precise_miss() {
    // The filter says that other may bind f, but its lookup finds no
    // binder. The call keeps the answers of the program without it.
    let table = candidate_table(QUOTES_Y);
    for prefix in [
        "library(same); if (k) library(other)",
        "library(same); while (k) library(other)",
    ] {
        let code = format!("{prefix}; f(a <- 'a.R', b <- 1); source(a); b");
        let index = build_with(&code, LooseFilter(TableResolver(&table)));
        assert_eq!(read_binding(&index, "a"), (true, true));
        assert_eq!(read_binding(&index, "b"), (true, true));
        assert_source_path(&index, Some("a.R"));
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn test_candidate_incomplete_attach_lookup() {
    // Without a lookup, the possible function is one of the table's
    // declarations for the name or an ordinary function.
    let code = "if (k) library(missing); evalq(a <- 1); a";
    // The bundled table declares only base's evalq, which evaluates in
    // the caller like an ordinary function.
    let declaring: Vec<_> = stubs::packages()
        .filter(|package| bundled_declarations().lookup(package, "evalq").is_some())
        .collect();
    assert_eq!(declaring, ["base"]);
    for code in call_contexts(code) {
        let index = build_with(&code, MissingPackageResolver);
        assert_eq!(read_binding(&index, "a"), (true, true));
    }
    // A table that also holds a quoting declaration makes it possible.
    let table = evalq_table();
    for code in call_contexts(code) {
        let index = build_with(&code, IncompleteResolver(TableResolver(&table)));
        assert_eq!(read_binding(&index, "a"), (false, true));
    }
    // Arguments that all of the table's declarations treat alike stay
    // definite. The unattached third package's declaration enters only here.
    for (table, b) in [
        (evalq_table(), (true, true)),
        (candidate_table(QUOTES_Y), (false, true)),
    ] {
        let code = "library(same); if (k) library(missing); f(a <- 'a.R', b <- 1); source(a); b";
        let index = build_with(code, IncompleteResolver(TableResolver(&table)));
        assert_eq!(read_binding(&index, "a"), (false, true));
        assert_eq!(read_binding(&index, "b"), b);
        assert_source_path(&index, None);
    }
}

fn assert_source_path(index: &SemanticIndex, path: Option<&str>) {
    assert_eq!(sourced_paths_in(index), path.as_slice());
    assert_eq!(index.has_dynamic_source(), path.is_none());
}

#[test]
fn test_candidate_attach_suppliers() {
    let table = evalq_table();
    // An agreeing winner on one branch cannot rule out a quoting
    // supplier from outside the body or from a loop.
    for (before, inside, after) in [
        ("if (k) library(quoter); ", "if (j) library(same); ", ""),
        (
            "",
            "while (k) if (m) library(quoter); if (j) library(same); ",
            "",
        ),
        ("if (k) library(quoter); ", "", ""),
        ("", "", "if (k) library(quoter); "),
    ] {
        let code = format!(
            "{before}run <- function() {{ {inside}evalq(a <- 'a.R'); source(a); a }}; {after}run()"
        );
        let index = build_with(&code, TableResolver(&table));
        let reads: Vec<_> = index
            .uses_of("a")
            .iter()
            .map(|&(scope, site, _)| {
                (
                    index.use_is_bound(scope, site),
                    index.reaching_definitions(scope, site).next().is_some(),
                )
            })
            .collect();
        assert_eq!(reads, [(false, true); 2]);
        assert!(index.has_dynamic_source());
    }
}

#[test]
fn test_candidate_later_attach_in_lazy_body() {
    let table = evalq_table();
    for (guard, bound, dynamic) in [
        ("", true, false),
        ("if (k) library(quoter); ", false, true),
        // In R the hook attaches quoter before run() when k is true. Its
        // evalq quotes expr, so a is only possibly bound.
        ("if (k) local({ on.exit(library(quoter)) }); ", false, true),
    ] {
        let code = format!("run <- function() {{ evalq(a <- 'a.R'); source(a) }}; {guard}run()");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!(read_binding(&index, "a"), (bound, true));
        assert_eq!(index.has_dynamic_source(), dynamic);
    }
}

#[test]
fn test_candidate_effect_warnings() {
    // The body's attach is listed in the body. The known call `run()` adds
    // it again at the call, also unconditional, since both callees evaluate
    // the argument.
    let attach = SemanticCallKind::Attach {
        package: "grid".into(),
        region: AttachRegion::Unconditional,
    };
    for (call, attaches) in [
        ("; run()", vec![
            (TextRange::new(24.into(), 43.into()), ScopeId::from(1)),
            (TextRange::new(72.into(), 77.into()), ScopeId::from(0)),
        ]),
        ("", vec![(
            TextRange::new(24.into(), 43.into()),
            ScopeId::from(1),
        )]),
    ] {
        let code =
            format!("run <- function() evalq(base::library(grid)); if (k) evalq <- identity{call}");
        let index = index_with_base(&code);
        let calls: Vec<_> = index
            .semantic_calls()
            .iter()
            .map(|semantic_call| {
                assert_eq!(semantic_call.kind(), &attach);
                (semantic_call.range(), semantic_call.scope())
            })
            .collect();
        assert_eq!((call, calls), (call, attaches));
        // Known gap: neither callee warrants a warning because both evaluate
        // the argument in the caller. Closing this gap needs a single rule
        // for when to warn about an ambiguous callee. That rule is still
        // open. Evaluating the call reports nothing more.
        assert_eq!(index.diagnostics(), [
            SemanticDiagnostic::AmbiguousCalleeResolution {
                name: "evalq".into(),
                call_range: TextRange::new(18.into(), 44.into()),
                reason: AmbiguityReason::LazyShadow {
                    overwrite_range: TextRange::new(53.into(), 58.into()),
                },
            }
        ]);
    }
}

#[test]
fn test_candidate_default_hook() {
    // Forcing x registers the hook in R. The time of forcing alone does
    // not dispute the attach. A competing on.exit can skip the body.
    for (guard, region) in [
        ("", AttachRegion::Unconditional),
        (
            "if (k) on.exit <- function(expr) NULL; ",
            AttachRegion::Unknown,
        ),
    ] {
        let body = format!("f <- function(x = {{ {guard}on.exit(library(dplyr)) }}) x");
        let expected = SemanticCallKind::Attach {
            package: "dplyr".into(),
            region,
        };
        for code in call_contexts(&body) {
            let index = index_with_base(&code);
            assert_eq!(semantic_call_kinds(&index), [&expected]);
        }
    }
}

fn read_binding(index: &SemanticIndex, name: &str) -> (bool, bool) {
    let [(scope, site, _)] = index.uses_of(name)[..] else {
        panic!("Expected one read of {name}")
    };
    (
        index.use_is_bound(scope, site),
        index.reaching_definitions(scope, site).next().is_some(),
    )
}

#[test]
fn test_candidate_unconfirmed_fold_dependency() {
    // Base evalq has no value rule. A known undeclared export has none
    // either. An incomplete lookup can supply only what the table declares
    // for the name, and no declaration of evalq has a value rule.
    let dependencies = |index: &SemanticIndex| {
        index
            .callee_dependencies()
            .iter()
            .filter(|dependency| dependency.usage() == CalleeUsage::Value)
            .map(|dependency| dependency.name().to_owned())
            .collect::<Vec<_>>()
    };
    for code in call_contexts("if (k) library(mask); source(evalq('a.R'))") {
        let incomplete = build_with(&code, MissingPackageResolver);
        assert_eq!(dependencies(&incomplete), Vec::<String>::new());
        let resolver = TestImportsResolver::with_base().with_exports("mask", &["evalq"]);
        assert_eq!(
            dependencies(&build_with(&code, resolver)),
            Vec::<String>::new()
        );
    }
    // Base c has a value rule, so the unidentified supplier may have one.
    for code in call_contexts("if (k) library(mask); source(c('a.R'))") {
        let incomplete = build_with(&code, MissingPackageResolver);
        assert_eq!(dependencies(&incomplete), ["c"]);
        assert!(incomplete.has_dynamic_source());
    }
}

#[test]
fn test_candidate_fold_dependencies() {
    // R uses base::c unless mine masks it. A user function may return a
    // path too, but without a value rule Oak cannot fold that call.
    for (body, expected) in [
        ("source(c('a.R'))", &["c"][..]),
        ("if (k) c <- mine; source(c('a.R'))", &["c"][..]),
        ("source(my_path('a.R'))", &[][..]),
        // A bare call skips the scalar in R. The parenthesized call tries
        // to call it and fails. Neither changes root before sourcing.
        (
            "root <- 'keep.R'; identity <- 1; base::source(identity('a.R'))",
            &[][..],
        ),
        (
            "root <- 'keep.R'; identity <- 1; base::source((identity)('a.R'))",
            &[][..],
        ),
    ] {
        for code in call_contexts(body) {
            let index = index_with_base(&code);
            let values: Vec<_> = index
                .callee_dependencies()
                .iter()
                .filter(|dependency| dependency.usage() == CalleeUsage::Value)
                .map(|dependency| dependency.name())
                .collect();
            assert_eq!(values, expected);
            if code == body && body.starts_with("root") {
                assert_eq!(
                    index.export_values().get("root"),
                    Some(&ExportFact::new(
                        Value::Character(vec![Some("keep.R".to_string())]),
                        false
                    ))
                );
            }
        }
    }
}

#[test]
fn test_undeclared_export_kind() {
    let index = index_with_base("identity <- 1");
    assert_eq!(
        index.export_callee("identity"),
        ExportFact::new(CalleeKind::NonFunction, false)
    );
}

#[test]
fn test_undeclared_local_kind() {
    // Both uses see the same local binding. Only `identity(2)` skips it.
    let kinds = call_contexts("identity <- 1; identity(2); (identity)(2)").map(|code| {
        let index = index_with_base(&code);
        let [(scope, bare, _), (_, value, _)] = index.uses_of("identity")[..] else {
            panic!("Expected two uses of identity")
        };
        [bare, value]
            .map(|site| index.binding_kind(scope, index.use_def_map(scope).bindings_at_use(site)))
    });
    assert_eq!(kinds, [[CalleeKind::NonFunction; 2]; 3]);
}

#[test]
fn test_package_lookup_includes_non_handlers() {
    // No argument names a writer, so the scan can skip the search for
    // `get()` and `get0()`, whose `Get` lookups only the writer check reads.
    // It still searches for `lapply()` and `sapply()`: the index records
    // their function lookups at the arguments. The shortcut does not apply
    // to a domain alone (`loadNamespace()`) or a return type alone
    // (`stop()`).
    for (body, expected) in [
        ("loadNamespace('base'); stop('bad')", 2),
        ("get('x'); get0('y')", 0),
        ("lapply(xs, function(x) x + 1)", 1),
        ("lapply(xs, identity); sapply(xs, 'print')", 2),
        ("lapply <- function(X, FUN) NULL; lapply(xs, print)", 0),
    ] {
        for code in call_contexts(body) {
            let resolver = TestImportsResolver::with_base();
            let consultations = resolver.consultations();
            build_with(&code, resolver);
            assert_eq!((body, consultations.get()), (body, expected));
        }
    }
}

#[test]
fn test_possible_attach_without_a_handler() {
    // `identity()` has no declaration. `loadNamespace()` has only an
    // argument domain. Neither name has a handler that could quote the
    // assignment, so `y` is definitely bound even if `mask` supplies the function.
    let reads = ["identity", "loadNamespace"].map(|name| {
        let body = format!("if (k) library(mask); {name}(y <- 'p'); y");
        call_contexts(&body)
            .map(|code| read_binding(&build_with(&code, MissingPackageResolver), "y"))
    });
    assert_eq!(reads, [[(true, true); 3]; 2]);
}

#[test]
fn test_domain_only_lazy_shadow() {
    // After the assignment, `run()` calls `identity()`. Since the stub for
    // `loadNamespace()` declares only an argument domain, the rebinding
    // changes no indexing decision.
    for code in call_contexts("run <- function() loadNamespace('p'); loadNamespace <- identity") {
        let index = index_with_base(&code);
        assert!(index.diagnostics().is_empty());
        assert!(index.callee_dependencies().is_empty());
    }
}

fn call_contexts(body: &str) -> [String; 3] {
    [
        body.to_string(),
        format!("outer <- function() {{ {body} }}"),
        format!("outer <- function() {{ inner <- function() {{ {body} }} }}"),
    ]
}

#[test]
fn test_call_head_precedes_its_argument_writes() {
    // In R each producer returns an environment despite the rebinding.
    // The bare call skips it and base::quote leaves `x` unbound.
    for code in [
        "e <- new.env(size = { new.env <- identity; 29L }); quote <- e; quote(x <- 1)",
        "quote <- { new.env(size = { new.env <- identity; 29L }) }; quote(x <- 1)",
        "e <- new.env(parent = { source('n.R'); globalenv() }); quote <- e; quote(x <- 1)",
        "g <- function(arg) { force(arg); environment() }; quote <- new.env(parent = g(new.env <- identity)); quote(x <- 1)",
        "f <- function() { quote <- parent.frame(n = { parent.frame <- identity; 1L }); quote(x <- 1) }; f()",
    ] {
        let resolver = TestImportsResolver::with_base().with_source("n.R", &["new.env"]);
        let index = build_with(code, resolver);
        assert!(!index.scope_ids().any(|scope| bound_in(&index, scope, "x")));
    }
}

#[test]
fn test_call_head_result_skipped_by_nested_readers() {
    // In R the environment bound to each name is skipped in call position.
    // base::c, base::environment and base::quote all lead to x = 1.
    for (name, read) in [
        ("c", "p <- c('x')"),
        ("environment", "evalq(p <- 'x', environment())"),
        ("quote", "eval(quote(p <- 'x'))"),
    ] {
        let code = format!(
            "{name} <- new.env(size = {{ new.env <- identity; 29L }}); {read}; assign(p, 1)"
        );
        assert!(bound_in(&index_with_base(&code), ScopeId::from(0), "x"));
    }
}

#[test]
fn test_call_head_of_failed_fold_precedes_its_argument_write() {
    // R calls base::c, gets "x" and assigns x = 1. Known gap: the fold
    // cannot evaluate a block. Its own write is not a competing callee.
    for code in [
        "p <- c({ c <- identity; 'x' }); assign(p, 1)",
        "p <- c({ if (k) c <- identity; 'x' }); assign(p, 1)",
    ] {
        let index = index_with_base(code);
        assert!(!bound_in(&index, ScopeId::from(0), "x"));
        assert_eq!(index.diagnostics(), []);
        let dependencies: Vec<_> = index
            .callee_dependencies()
            .iter()
            .map(|call| call.name())
            .collect();
        assert_eq!(dependencies, ["c"]);
    }
}

#[test]
fn test_call_head_consultations() {
    // One lookup for c and one for assign. R binds x = 1.
    let resolver = TestImportsResolver::with_base();
    let consultations = resolver.consultations();
    let index = build_with("p <- c('x'); assign(p, 1)", resolver);
    assert!(bound_in(&index, ScopeId::from(0), "x"));
    assert_eq!(consultations.get(), 2);
}

#[test]
fn test_call_head_discarded_result() {
    // R attaches grid and replaces x[1] with "a". Visit both calls to c
    // and the attach, but don't probe the inner c again after the attach.
    let resolver = TestImportsResolver::with_base();
    let consultations = resolver.consultations();
    let code = "x <- 'old'; x[1] <- c(c('a'), { library(grid); 'b' })";
    let index = build_with(code, resolver);
    assert_eq!(index.attached_packages(), ["grid"]);
    assert_eq!(consultations.get(), 3);
}

#[test]
fn test_call_head_discarded_result_does_not_read_operands() {
    for code in [
        "x$a <- c(p)",
        "x <<- c(p)",
        r#""\x78" <- c(p)"#,
        "g <- function() x <<- 1; x <- c(p)",
        "f(x <- c(p))",
        "repeat { break; x <- c(p) }",
        "for (i in 1:2) x <- c(p)",
        "x <- c(p, { x <- 1; 'b' })",
        "x$a <- { c(p) }",
        "x <<- if (TRUE) c(p) else 1",
        "x <- if (TRUE) { c(p, { x <- 1; 'b' }) } else 'c'",
    ] {
        let index = index_with_base(&format!("p <- 'a'; {code}"));
        assert_eq!(index.static_reads(), []);
    }
}

#[test]
fn test_call_head_after_a_sibling_write() {
    // R forces `value` before `inherits`, so the local function runs and
    // grid is not attached.
    let code = "assign('p', { library <- function(...) FALSE; 1 }, inherits = library(grid))";
    let index = index_with_base(code);
    assert_eq!(index.semantic_calls(), []);
}

#[test]
fn test_call_head_of_fold_after_a_sibling_write() {
    // R forces `value` first. The new `c` returns TRUE, so assign updates
    // the outer p to 1 without creating a local p. Known gap: the scan
    // folds inherits against base::c before visiting the write in value.
    let code = "p <- 0; f <- function() { assign('p', { c <- function(...) TRUE; 1 }, envir = environment(), inherits = c(FALSE)); exists('p', inherits = FALSE) }; f()";
    let index = index_with_base(code);
    assert!(bound_in(&index, ScopeId::from(1), "p"));
}

#[test]
fn test_inherits_after_a_sibling_write() {
    // R reads k after forcing value, so f() returns FALSE and outer p is 1.
    // Known gap: the scan reads the old FALSE and records a local p.
    let code = "p <- 0; f <- function() { k <- FALSE; assign('p', { k <- TRUE; 1 }, envir = environment(), inherits = k); exists('p', inherits = FALSE) }; f()";
    let index = index_with_base(code);
    assert!(bound_in(&index, ScopeId::from(1), "p"));
}

#[test]
fn test_call_head_before_a_sibling_write() {
    // R calls base::c for both heads, gets c("a", "b") and assigns a = 1
    // with a warning. The fold reads the inner c from its visit, before
    // the second argument's write, so no shadow can reach it.
    let code = "p <- c(c('a'), { if (k) c <- identity; 'b' }); assign(p, 1)";
    let index = index_with_base(code);
    assert_eq!(shadow_sites(&index), []);
}

#[test]
fn test_new_environment_uses_the_matched_parent() {
    for producer in [
        "new.env(hash = FALSE)",
        "new.env(size = 10L)",
        "new.env(FALSE)",
        "new.env(FALSE, environment(), 10L)",
        "new.env(, e)",
        "new.env(parent = e)",
        "new.env(parent = rlang::current_env())",
    ] {
        let code = format!("e <- environment(); p <- 'a.R'; evalq(source(p), {producer})");
        assert_eq!(nse_scopes(&index_with_base(&code)), [NESTED_EAGER]);
        assert_eq!(sourced_paths(&code), ["a.R"]);
    }
    for producer in [
        "new.env(FALSE, other)",
        "new.env(parent = g())",
        "new.env(parent = parent.frame())",
        "new.env(size = { p <- 'b.R'; 10L })",
    ] {
        let code = format!("evalq(x <- 1, {producer})");
        assert_eq!(nse_scopes(&index_with_base(&code)), [UNIDENTIFIED_EAGER]);
    }
    for call in [
        "new.env(size = { p <- 'b.R'; 10L })",
        "globalenv(p <- 'b.R')",
        "rlang::global_env(p <- 'b.R')",
    ] {
        assert!(bound_in(&index_with_base(call), ScopeId::from(0), "p"));
    }
    assert!(!bound_in(
        &index_with_base("environment(bad = p <- 1)"),
        ScopeId::from(0),
        "p"
    ));
}

#[test]
fn test_environment_and_logical_source_destinations() {
    for local in ["environment()", "globalenv()", "TRUE", "FALSE"] {
        let code =
            format!("f <- function() {{ e <- {local}; source('a.R', local = e); source(p) }}");
        let resolver =
            candidate_files().with_source_report("a.R", &["p"], Default::default(), &[(
                "p",
                Value::Character(vec![Some("b.R".to_string())]),
            )]);
        let index = build_with(&code, resolver);
        let current = matches!(local, "environment()" | "TRUE");
        assert_eq!(index.semantic_calls().len(), if current { 2 } else { 1 });
        assert_eq!(index.has_dynamic_source(), !current);
        assert!(bound_in(&index, ScopeId::from(1), "p"));
        assert_eq!(sourced_paths(&format!("source('a.R', local = {local})")), [
            "a.R"
        ]);
    }
    let index = index_with_base("source('a.R', local = new.env(parent = g()))");
    assert!(index.has_dynamic_source());
    assert_eq!(index.semantic_calls(), []);
    for local in [
        "new.env()",
        "unknown",
        "parent.frame()",
        "make_env()",
        "NULL",
        "'not logical'",
    ] {
        let index = index_with_base(&format!("e <- {local}; source('a.R', local = e)"));
        assert!(index.has_dynamic_source());
        assert_eq!(index.semantic_calls(), []);
    }
    for producer in ["environment()", "globalenv()"] {
        assert_eq!(
            sourced_paths(&format!(
                "e <- {producer}; targets::tar_source('a.R', envir = e)"
            )),
            ["a.R"]
        );
    }
    assert_eq!(
        sourced_paths("e <- new.env(); targets::tar_source('a.R', envir = e)"),
        Vec::<String>::new()
    );
}

#[test]
fn test_named_environment_readers() {
    for call in [
        "assign('x', 1, envir = e)",
        "delayedAssign('x', 1, assign.env = e)",
    ] {
        let index = index_with_base(&format!("f <- function() {{ e <- environment(); {call} }}"));
        assert!(bound_in(&index, ScopeId::from(1), "x"));
        let index = index_with_base(&format!("f <- function() {{ e <- globalenv(); {call} }}"));
        assert!(!bound_in(&index, ScopeId::from(1), "x"));
    }
    for call in [
        "bquote(.(source(p)), where = e)",
        "delayedAssign('x', source(p), eval.env = e, assign.env = e)",
    ] {
        let code = format!("p <- 'a.R'; e <- environment(); {call}");
        assert_eq!(sourced_paths(&code), ["a.R"]);
        for other in ["new.env()", "unknown"] {
            let code = format!("p <- 'a.R'; e <- {other}; {call}");
            assert_eq!(sourced_paths(&code), Vec::<String>::new());
            assert_eq!(nse_scopes(&index_with_base(&code)), []);
        }
    }
    let index = index_with_base("f <- function(x) { e <- environment(); substitute(x, e) }");
    assert_eq!(index.uses_of("x").len(), 1);
    for code in [
        "x <- 1; e <- environment(); substitute(x, e)",
        "f <- function(x) { e <- globalenv(); substitute(x, e) }",
    ] {
        assert_eq!(index_with_base(code).uses_of("x").len(), 0);
    }
    let index = index_with_base("e <- environment(); withr::defer(x <- 1, envir = e)");
    assert_eq!(nse_scopes(&index), [CURRENT_LAZY]);
}

#[test]
fn test_environment_use_precedes_the_code_it_places() {
    for call in [
        "evalq(e <- 3, e)",
        "local(e <- 3, e)",
        "eval(quote(e <- 3), e)",
        "bquote(.(e <- 3), where = e)",
        "delayedAssign('x', e <- 3, eval.env = e)",
    ] {
        let code = format!("e <- environment()\n{call}\n");
        assert_eq!(reaching_lines(&code, "e)"), ["e <- environment()"]);
    }
    for call in [
        "evalq(environment <- identity, environment())",
        "eval(quote(environment <- identity), environment())",
    ] {
        assert_eq!(reaching_lines(call, "environment()"), Vec::<String>::new());
    }
    let code = "e <- environment()\nevalq(e <- 3, { e })";
    assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    assert_eq!(reaching_lines(code, "e }"), [
        "e <- environment()",
        "evalq(e <- 3, { e })"
    ]);
}

const CAPTURED_WRITES: [(&str, &str); 2] = [
    ("delayedAssign", "delayedAssign('x', e <- 3, eval.env = e)"),
    ("bquote", "bquote(.(e <- 3), where = e)"),
];

#[test]
fn test_conditional_reader_keeps_written_order() {
    for (name, call) in CAPTURED_WRITES {
        let code = format!("g <- function() {{ {name} <<- h }}\ne <- environment()\n{call}");
        assert_eq!(reaching_lines(&code, "e)"), [call, "e <- environment()"]);
    }
    for implementation in ["expr", "{ expr; envir }"] {
        let body = format!("\ne <- environment()\nif (flag) evalq <- function(expr, envir) {implementation}\nevalq(e <- 3, e)\n");
        for code in call_contexts(&body) {
            assert_eq!(reaching_lines(&code, "e)"), [
                "e <- environment()",
                "evalq(e <- 3, e)"
            ]);
        }
    }
}

#[test]
fn test_lazily_shadowed_reader_keeps_written_order() {
    for (name, call) in CAPTURED_WRITES {
        let code = format!(
            "f <- function() {{\ne <- environment()\n{call}\n}}\n{name} <- function(...) NULL"
        );
        assert_eq!(reaching_lines(&code, "e)"), [call, "e <- environment()"]);
    }
    let code = "f <- function() {\ne <- environment()\nevalq(e <- 3, e)\n}\nevalq <- function(expr, envir) { expr; envir }";
    assert_eq!(reaching_lines(code, "e)"), [
        "e <- environment()",
        "evalq(e <- 3, e)"
    ]);
}

#[test]
fn test_incomplete_sibling_writes_decline_the_environment() {
    for sibling in [
        "source('missing.R', local = TRUE)",
        "assign(nm, globalenv())",
        "eval(expr)",
    ] {
        let code = format!(
            "f <- function() {{ e <- environment(); assign('x', {{ {sibling}; 1 }}, envir = e) }}"
        );
        assert!(!bound_in(&index_with_base(&code), ScopeId::from(1), "x"));
    }
}

#[test]
fn lookup_words_alone_do_not_select_handlers_or_report_shadows() {
    let table = bundled_declarations();
    for name in [
        "do.call",
        "match.fun",
        "lapply",
        "sapply",
        "Map",
        "Reduce",
        "Filter",
        "get",
        "get0",
    ] {
        let Some(declaration) = table.lookup_declaration("base", name) else {
            panic!("Missing declaration for {name}")
        };
        assert!(!declaration.is_semantic());
        assert_eq!(table.lookup("base", name).as_deref(), Some(declaration));
    }
    // The function lookup at `print` relies on the declaration of
    // `lapply()`, so the index records that dependency for the
    // inherited-shadow check, but no shadow.
    for code in [
        "lapply(xs, print)",
        "if (flag) lapply <- mine; lapply(xs, print)",
    ] {
        let index = index_with_base(code);
        assert!(index.semantic_calls().is_empty());
        let dependencies: Vec<_> = index
            .callee_dependencies()
            .iter()
            .map(|dependency| (dependency.name(), dependency.usage()))
            .collect();
        assert_eq!(dependencies, [("lapply", CalleeUsage::Lookups)]);
        assert!(index.diagnostics().is_empty());
        assert!(!index.export_writes().has_dynamic_exports());
    }
}

/// The callee lookup continues outside the file in both programs. A local
/// `lapply` that isn't a function covers the name, but R skips it, so it
/// doesn't end the path.
#[test]
fn test_argument_lookups_record_where_the_callee_lookup_continues() {
    for (code, covered) in [
        ("lapply <- 1; lapply(y, 't')", true),
        ("lapply(y, 't')", false),
    ] {
        let index = index_with_base(code);
        let dependencies: Vec<_> = index
            .callee_dependencies()
            .iter()
            .map(|dependency| {
                let frame = dependency.continuation().shared();
                (
                    dependency.name(),
                    dependency.usage(),
                    frame.covered(),
                    frame.ends_path(),
                )
            })
            .collect();
        assert_eq!(dependencies, [(
            "lapply",
            CalleeUsage::Lookups,
            covered,
            false
        )]);
    }
}

#[test]
fn lookup_operations_follow_the_resolved_callee() {
    // These calls affect the file's write summary only at top level. Inside
    // functions, the lookup count tells us whether the scan checked `source()`
    // as well as `lapply()`.
    for (body, writer, bare_lookups) in [
        // The local `lapply()` has no lookup operation for `FUN`.
        (
            r#"lapply <- function(X, FUN) NULL; lapply(files, "source")"#,
            false,
            0,
        ),
        // Only the path where `k` is false reaches `base::lapply()`.
        (
            r#"if (k) lapply <- function(X, FUN) NULL; lapply(files, "source")"#,
            true,
            2,
        ),
        // A bare call skips the number and reaches `base::lapply()`.
        (r#"lapply <- 1; lapply(files, "source")"#, true, 2),
        // R matches `FUN` by name and finds `assign()` even though calling
        // it on an element of `xs` would fail without a `value` argument.
        (r#"base::lapply(FUN = "assign", X = xs)"#, true, 1),
        // `source` reaches `cb` through `...`, so the ordinary value check
        // must still run even though `FUN` has a lookup operation.
        (r#"lapply(1, function(x, cb) cb("a.R"), source)"#, true, 2),
        // The parenthesized string still decodes to `"source"`.
        (r#"lapply(files, ("\x73ource"))"#, true, 2),
        // R calls the `sourceDir()` function named by the string. Oak
        // recognizes that idiom without a package lookup.
        (r#"lapply(dirs, "sourceDir")"#, true, 1),
    ] {
        for (depth, code) in call_contexts(body).into_iter().enumerate() {
            let resolver = TestImportsResolver::with_base();
            let consultations = resolver.consultations();
            let index = build_with(&code, resolver);
            assert_eq!((body, consultations.get()), (body, bare_lookups));
            assert!(index.diagnostics().is_empty());
            if depth == 0 {
                assert_eq!(
                    (body, index.export_writes().has_dynamic_exports()),
                    (body, writer)
                );
            }
        }
    }
}

#[test]
fn lookup_operations_do_not_dispute_argument_evaluation() {
    // Only `base::lapply()` looks up `source()`, but both functions force
    // `X` and bind `y`.
    let body = r#"if (k) lapply <- function(X, FUN) X; lapply(y <- files, "source"); y"#;
    for code in call_contexts(body) {
        let index = index_with_base(&code);
        assert_eq!(read_binding(&index, "y"), (true, true));
        assert!(index.diagnostics().is_empty());
    }
}

#[test]
fn both_write_checks_follow_lookup_operations() {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let custom =
        "dispatch <- function(data, callback, ...) declare(oak({ MatchFun(.(callback)) }))";
    let custom = parse_stub(&parse(custom, RParserOptions::default()).tree());
    assert_eq!(custom.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("other", &custom)]);
    for (call, writer, syntax_writer) in [
        (r#"base::lapply(FUN = "assign", X = xs)"#, true, true),
        (r#"base::lapply(FUN = print, X = "assign")"#, false, false),
        // The scan can rule out `other::dispatch()` before `other` is
        // attached. The syntax-only check has no search path, so it cannot.
        (r#"dispatch(xs, "assign")"#, false, true),
        (r#"library(other); dispatch(xs, "assign")"#, true, true),
        // In R the other package supplies dispatch only when k is true.
        (
            r#"if (k) library(other); dispatch(xs, "assign")"#,
            true,
            true,
        ),
        (r#"library(other); dispatch("assign", print)"#, false, false),
        (
            r#"other::dispatch(cb = print, callback = "assign")"#,
            true,
            true,
        ),
        (r#"other:::dispatch(xs, "assign")"#, true, true),
        (r#"base::dispatch(xs, "assign")"#, false, false),
        (r#"other::lapply(xs, "assign")"#, false, false),
    ] {
        let index = build_with(call, TableResolver(&table));
        assert_eq!(
            (call, index.export_writes().has_dynamic_exports()),
            (call, writer)
        );

        // The syntax-only check withholds e as the target environment if a
        // sibling might write an unknown name.
        let code =
            format!("function() {{ e <- environment(); assign('x', {{ {call}; 1 }}, envir = e) }}");
        let index = build_with(&code, TableResolver(&table));
        assert_eq!(
            (call, bound_in(&index, ScopeId::from(1), "x")),
            (call, !syntax_writer)
        );
    }
}

#[test]
fn test_assign_value_may_change_the_environment_but_captured_code_cannot() {
    for call in [
        "assign('x', { e <- b; 1 }, envir = e)",
        "assign('x', { environment <- globalenv; 1 }, envir = environment())",
        "assign('x', { environment <- globalenv; 1 }, envir = (environment)())",
        "assign('x', 1, envir = e, inherits = TRUE)",
    ] {
        let index = index_with_base(&format!("e <- environment(); {call}"));
        assert!(!bound_in(&index, ScopeId::from(0), "x"));
    }
    for call in [
        "assign('x', { other <- b; 1 }, envir = e)",
        "assign('x', { environment <- globalenv; 1 }, envir = base::environment())",
        "delayedAssign('x', e <- other, assign.env = e)",
    ] {
        let index = index_with_base(&format!("e <- environment(); {call}"));
        assert!(bound_in(&index, ScopeId::from(0), "x"));
    }
    for enclos in [
        "parent.frame()",
        "rlang::caller_env()",
        "parent.frame(1)",
        "other",
        "new.env(parent = parent.frame())",
    ] {
        let code = format!(
            "f <- function() {{ evalq(p <- 'b.R', environment(), enclos = {enclos}); source(p) }}"
        );
        assert_eq!(sourced_paths(&code), ["b.R"]);
    }
}

#[test]
fn test_prepass_needs_a_qualified_producer_or_a_default() {
    for target in [
        "",
        ", envir = base::environment()",
        ", envir = rlang::current_env()",
    ] {
        let code = format!("p <- 'a.R'; f <- function() assign('p', 'b.R'{target}); source(p)");
        assert_eq!(sourced_paths(&code), ["a.R"]);
    }
    for target in ["environment()", "e", "base::globalenv()"] {
        let code =
            format!("p <- 'a.R'; f <- function() assign('p', 'b.R', envir = {target}); source(p)");
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
    }
}

#[test]
fn test_import_dependent_environment_withholds_sourced_constants() {
    for code in [
        "assign('p', 'b.R', envir = environment())",
        "assign('x', 1, envir = globalenv())",
        "delayedAssign('x', 1, assign.env = environment())",
        "e <- environment(); assign('p', 'b.R', envir = e)",
    ] {
        let index = index_with_base(&format!("q <- 'a.R'; {code}"));
        assert!(index.export_values().is_empty());
        assert!(index.export_writes().has_dynamic_exports());
    }
    let index = index_with_base("q <- 'a.R'; assign('p', 'b.R', envir = base::environment())");
    assert_eq!(index.export_values().len(), 1);
    assert_eq!(
        index.export_values().get("q"),
        Some(&ExportFact::new(
            Value::Character(vec![Some("a.R".to_string())]),
            false
        ))
    );
}

/// `h(c(1))` skips the parameter `g` to reach the helper `g()`. A file that
/// sources this one could define `c()` so that the parameter is a function,
/// and the helper wouldn't run. Oak therefore withholds exported values if
/// the helper may have effects outside its frame. A global `source()` counts
/// as such an effect in a package file as in a script. Withholding `q`
/// follows from that rule: `empty.R` itself doesn't change `q`.
#[test]
fn test_a_global_source_after_a_skip_withholds_exported_values() {
    let q_is_exported = |load: &str, resolver: TestImportsResolver| {
        let code =
            format!("q <- 'a.R'; g <- function() {{ {load}; 1 }}; h <- function(g) g(); h(c(1))");
        let index = build_with(&code, resolver.with_source("empty.R", &[]));
        index.export_values().contains_key("q")
    };
    let package = TestImportsResolver::with_base;
    let script = || package().with_global_file_frame();
    for resolver in [package(), script()] {
        assert!(!q_is_exported("source('empty.R')", resolver));
    }
    for resolver in [package(), script()] {
        assert!(q_is_exported("source('empty.R', local = TRUE)", resolver));
    }
}

#[test]
fn test_eval_block_in_an_unidentified_environment_is_nested() {
    // The block's definitions belong to its scope. R may run it in the
    // caller's frame, so they are possible definitions of the caller too.
    for (code, kind) in [
        ("evalq(x <- 1, e)", UNIDENTIFIED_EAGER),
        ("local(x <- 1, e)", UNIDENTIFIED_EAGER),
        ("withr::defer(x <- 1, envir = e)", UNIDENTIFIED_LAZY),
        ("rlang::on_load(x <- 1, env = e)", UNIDENTIFIED_LAZY),
    ] {
        let index = index_with_base(code);
        assert_eq!(nse_scopes(&index), [kind]);
        assert!(bound_in(&index, ScopeId::from(1), "x"));
        assert!(bound_in(&index, ScopeId::from(0), "x"));
    }

    // The global environment is not the frame of a function.
    let index = index_with_base("f <- function() evalq(x <- 1, globalenv())");
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
    assert!(!bound_in(&index, ScopeId::from(0), "x"));
    assert!(bound_in(&index, ScopeId::from(1), "x"));
    assert!(bound_in(&index, ScopeId::from(2), "x"));
}

#[test]
fn test_eval_block_in_an_unidentified_environment_drops_caller_values() {
    // The environment may be the caller's frame, so the caller's value of
    // each name the block assigns is dropped, whether the block runs now or
    // later. Other names keep their values.
    for call in [
        "evalq(p <- \"b.R\", e)",
        "withr::defer(p <- \"b.R\", envir = e)",
        "rlang::on_load(p <- \"b.R\", env = e)",
    ] {
        let code = format!("p <- \"a.R\"\nq <- \"x.R\"\n{call}\nsource(p)\nsource(q)\n");
        assert_eq!(sourced_paths(&code), ["x.R"]);
    }

    // An eager block reads no tracked value, since it may run elsewhere.
    // In the caller's frame, it reads the caller's.
    for block in ["evalq(source(p), e)", "local(source(p), e)"] {
        let code = format!("p <- \"a.R\"\n{block}\n");
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
    }
    for block in [
        "evalq(source(p), environment())",
        "local(source(p), environment())",
    ] {
        let code = format!("p <- \"a.R\"\n{block}\n");
        assert_eq!(sourced_paths(&code), ["a.R"]);
    }
}

#[test]
fn test_assign_follows_an_identified_environment() {
    for code in [
        "assign(\"p\", 1, envir = environment())\n",
        "assign(\"p\", 1, envir = globalenv())\n",
        "delayedAssign(\"p\", 1, assign.env = environment())\n",
    ] {
        let index = index_with_base(code);
        assert!(bound_in(&index, ScopeId::from(0), "p"));
    }
    let index = index_with_base("f <- function() assign(\"p\", 1, envir = environment())\n");
    assert!(bound_in(&index, ScopeId::from(1), "p"));

    // In a function, the global environment is not the caller's frame, so
    // the binding is dropped.
    let index = index_with_base("f <- function() assign(\"p\", 1, envir = globalenv())\n");
    assert!(!bound_in(&index, ScopeId::from(0), "p"));
    assert!(!bound_in(&index, ScopeId::from(1), "p"));
}

#[test]
fn test_captures_follow_an_identified_environment() {
    // `bquote()` evaluates its holes in `where`, and `environment()` written
    // at the call is the caller's frame, whose values the holes read.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(.(source(p)), where = environment())\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(.(source(p)), where = e)\n"),
        Vec::<String>::new()
    );

    // `delayedAssign()` evaluates `value` in `eval.env` when `x` is first
    // read. The scan doesn't model that timing: it reads `value` at the call,
    // with the values of `eval.env` when that is the caller's frame, and
    // with none otherwise.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\ndelayedAssign(\"x\", source(p), eval.env = environment())\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\ndelayedAssign(\"x\", source(p), eval.env = e)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_partial_argument_names_match_as_in_r() {
    // `env` matches `envir`, so the block runs in the caller's frame. Were
    // `env` ignored, the block would run in a new environment.
    let index = index_with_base("local(x <- 1, env = environment())");
    assert_eq!(nse_scopes(&index), []);
    assert!(bound_in(&index, ScopeId::from(0), "x"));

    // `char` matches `character.only`.
    let index = index_with_base("p <- \"grid\"\nlibrary(p, char = TRUE)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "grid".into(),
        region: oak_index::semantic_index::AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_string_argument_names_match_as_in_r() {
    // R decodes a string name, so `"\x78"` supplies `x`.
    let index = index_with_base(r#"assign("\x78" = "p", "v\x61lue" = 1)"#);
    assert!(bound_in(&index, ScopeId::from(0), "p"));
}

#[test]
fn test_call_r_rejects_has_no_effect() {
    // An argument no formal takes makes R reject the call before it runs.
    assert_eq!(
        semantic_call_kinds(&index_with_base("library(grid, nonexistent = TRUE)")),
        Vec::<&SemanticCallKind>::new()
    );
    assert_eq!(
        sourced_paths("source(\"a.R\", nonexistent = TRUE)\n"),
        Vec::<String>::new()
    );
    let index = index_with_base("assign(\"p\", 1, nonexistent = TRUE)\n");
    assert!(!bound_in(&index, ScopeId::from(0), "p"));
    // The rejected call evaluates no argument as a block.
    let index = index_with_base("local(x <- 1, e, extra)");
    assert_eq!(nse_scopes(&index), []);
}

#[test]
fn test_supplied_environment_operation_is_recognized_through_its_callee() {
    // A local `environment()` may return any environment, so the assignment
    // may write the caller's `p`, and binds nothing in `f`, scope 2.
    let code = "p <- \"a.R\"\nenvironment <- function() globalenv()\nf <- function() assign(\"p\", \"b.R\", envir = environment())\nf()\nsource(p)\n";
    assert_eq!(sourced_paths(code), Vec::<String>::new());
    let index = index_with_base(code);
    assert_eq!(index.scope(ScopeId::from(2)).kind(), ScopeKind::Function);
    assert!(!bound_in(&index, ScopeId::from(2), "p"));

    // `f` runs after the file binds `environment`, so the call reaches that
    // binding, although it follows `f`'s definition.
    let code = "f <- function() {\n  p <- \"a.R\"\n  evalq(p <- \"b.R\", environment())\n  source(p)\n}\nenvironment <- function() globalenv()\nf()\n";
    assert_eq!(sourced_paths(code), Vec::<String>::new());
    assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);

    // A possible binding is enough.
    let index = index_with_base(
        "if (k) environment <- function() globalenv()\nevalq(x <- 1, environment())\n",
    );
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
    let index = index_with_base("if (k) globalenv <- environment\nevalq(x <- 1, globalenv())\n");
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);

    // The qualified base function is the caller's frame.
    let index = index_with_base("evalq(x <- 1, base::environment())\n");
    assert_eq!(nse_scopes(&index), []);
    assert!(bound_in(&index, ScopeId::from(0), "x"));
}

#[test]
fn test_frame_producers_skip_scalars_but_not_callable_competitors() {
    let index =
        index_with_base("if (is_dev) environment <- 'dev'; e <- environment(); evalq(x <- 1, e)");
    assert_eq!(nse_scopes(&index), []);
    assert!(bound_in(&index, ScopeId::from(0), "x"));
    assert_eq!(index.diagnostics(), []);
    let index =
        index_with_base("f <- function() evalq(x <- 1, environment()); environment <- 'prod'");
    assert_eq!(nse_scopes(&index), []);
    assert!(bound_in(&index, ScopeId::from(1), "x"));
    assert_eq!(index.diagnostics(), []);
    for code in [
        "f <- function() { e <- environment(); a <- e; local(x <- 1, a) }; environment <- function() globalenv()",
        "if (flag) environment <- identity; e <- environment(); a <- e; source('a.R', local = e); evalq(x <- 1, a)",
    ] {
        let index = index_with_base(code);
        assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
        assert_eq!(index.diagnostics(), []);
    }
    for reader in [
        "assign('x', 1, envir = e)",
        "eval(quote(x <- 1), e)",
        "delayedAssign('x', source(p), eval.env = e, assign.env = e)",
    ] {
        let index = index_with_base(&format!(
            "f <- function() {{ e <- environment(); {reader} }}; environment <- 'prod'"
        ));
        assert!(bound_in(&index, ScopeId::from(1), "x"));
        assert_eq!(index.diagnostics(), []);
    }
}

#[test]
fn test_disputed_parent_of_fresh_environment_is_quiet() {
    for reader in [
        "assign('x', 1, envir = new.env(parent = environment()))",
        "source('a.R', local = new.env(parent = environment()))",
        "bquote(.(x), where = new.env(parent = environment()))",
        "substitute(x, new.env(parent = environment()))",
        "eval(quote(x <- 1), new.env(parent = environment()))",
        "evalq(x <- 1, new.env(parent = new.env(parent = environment())))",
    ] {
        let index = index_with_base(&format!("f <- function(x) {reader}; environment <- my_env"));
        assert_eq!(index.diagnostics(), []);
        assert_eq!(index.has_dynamic_source(), reader.starts_with("source("));
        if reader.starts_with("evalq(") {
            assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
        }
    }
}

#[test]
fn test_disputed_frames_across_scopes_and_joins_are_quiet() {
    let index = index_with_base(
        "if (flag) environment <- my_env; e <- environment(); local({ evalq(x <- 1, e) })",
    );
    assert_eq!(nse_scopes(&index), [NESTED_EAGER, UNIDENTIFIED_EAGER]);
    assert_eq!(index.diagnostics(), []);
    let index = index_with_base("if (flag) { environment <- my_env; globalenv <- my_global }; if (cond) e <- environment() else e <- globalenv(); evalq(x <- 1, e)");
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
    assert_eq!(index.diagnostics(), []);
}

#[test]
fn test_disputed_frames_without_a_placement_are_quiet() {
    for code in [
        "f <- function(expr) { e <- environment(); eval(expr, e) }; environment <- my_env",
        "if (flag) environment <- my_env; e <- environment(); source({ e <- FALSE; 'a.R' }, local = e)",
        "f <- function() { e <- environment(); delayedAssign('x', 1, eval.env = e) }; environment <- my_env",
    ] {
        assert_eq!(index_with_base(code).diagnostics(), []);
    }
}

#[test]
fn test_competing_attach_declines_a_frame_lookup_silently() {
    let resolver = || candidate_files().with_exports("mask", &["environment"]);
    for reader in ["evalq(x <- 1, environment())", "evalq(x <- 1, e)"] {
        let code = format!("if (flag) library(mask)\ne <- environment()\n{reader}");
        let index = build_with(&code, resolver());
        assert_eq!(index.diagnostics(), []);
        assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
    }
    let index = build_with(
        "library(mask, character.only = flag); evalq(x <- 1, environment())",
        resolver(),
    );
    assert_eq!(index.diagnostics(), []);
    assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
}

#[test]
fn test_a_disputed_producer_that_cannot_place_code_is_quiet() {
    for (name, body) in [
        ("new.env", "e <- new.env(); evalq(x <- 1, e)"),
        (
            "environment",
            "e <- new.env(parent = environment()); evalq(x <- 1, e)",
        ),
        ("parent.frame", "e <- parent.frame(); evalq(x <- 1, e)"),
        ("globalenv", "evalq(x <- 1, globalenv())"),
        ("globalenv", "e <- globalenv(); evalq(x <- 1, e)"),
        ("environment", "e <- environment(); substitute(unbound, e)"),
        ("environment", "e <- environment(); source(path, local = e)"),
    ] {
        let code = format!("f <- function() {{ {body} }}\n{name} <- identity");
        assert_eq!(index_with_base(&code).diagnostics(), []);
    }
}

#[test]
fn test_unused_environment_lookup_is_quiet() {
    for body in [
        "e <- environment()",
        "e <- environment(); f(e)",
        "f(environment())",
        "e <- environment(); e <- other; evalq(x <- 1, e)",
        "e <- environment(); evalq(x <- 1, e, enclos = f())",
        "evalq(x <- 1, base::environment())",
        "e <- environment(); bquote(x, where = e)",
        "e <- environment(); assign('x', 1, envir = e, inherits = TRUE)",
    ] {
        let code = format!("g <- function() {{ {body} }}\nenvironment <- identity");
        assert_eq!(index_with_base(&code).diagnostics(), []);
        let code = format!("if (flag) library(mask)\n{body}");
        let index = build_with(
            &code,
            candidate_files().with_exports("mask", &["environment"]),
        );
        assert_eq!(index.diagnostics(), []);
    }
}

#[test]
fn test_dynamic_attach_keeps_its_package_as_a_possible_supplier() {
    // The package is not attached, but magrittr's `%<>%` may rebind `p`.
    assert_eq!(
        sourced_paths(
            "library(magrittr, character.only = flag)\np <- \"a.R\"\np %<>% sub(\"a\", \"b\", .)\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
    let index = index_with_base("library(magrittr, character.only = flag)\n");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    assert!(index.has_dynamic_attach());
}

#[test]
fn test_eval_block_in_an_unidentified_environment_keeps_possible_caller_definitions() {
    // The caller's earlier definition and the block's are both possible.
    let code = "p <- 1\nevalq(p <- 2, e)\np\n";
    assert_eq!(reaching_lines(code, "p\n"), ["evalq(p <- 2, e)", "p <- 1"]);

    // Only the definitions that reach the end of the block are possible
    // after it.
    let code = "x <- 1\nevalq({\n  x <- 2\n  x <- 3\n}, e)\nx\n";
    assert_eq!(reaching_lines(code, "x\n"), ["x <- 1", "x <- 3"]);

    // A lazy block's definition is possible in a closure defined before it.
    let code = "x <- 1\ng <- function() {\n  e <- environment()\n  f <- function() x\n  withr::defer(x <- 2, envir = e)\n  f\n}\n";
    assert_eq!(reaching_lines(code, "x\n"), [
        "withr::defer(x <- 2, envir = e)",
        "x <- 1"
    ]);

    // A possible local binding disputes a later callee lookup, so the attach
    // is not certain.
    let index = index_with_base("evalq(library <- function(...) NULL, e)\nlibrary(shiny)\n");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "shiny".into(),
        region: AttachRegion::Unknown,
    }]);

    // The assignment explains the competing interpretation of `local()`.
    let index = index_with_base("evalq(local <- identity, e)\nlocal(x <- 1)\n");
    assert!(index.diagnostics().iter().any(|diagnostic| matches!(
        diagnostic,
        SemanticDiagnostic::AmbiguousCalleeResolution {
            reason: AmbiguityReason::ConditionalShadow { .. },
            ..
        }
    )));
}

#[test]
fn test_returned_expression_is_matched_by_formal() {
    for quoted in ["quote(ex = p <- \"b.R\")", "quote(\"expr\" = p <- \"b.R\")"] {
        let code = format!("p <- \"a.R\"\neval({quoted})\nsource(p)\n");
        assert_eq!(sourced_paths(&code), ["b.R"]);
    }

    // A partially named block runs in the caller's frame.
    assert_eq!(
        sourced_paths("evalq(ex = { p <- \"a.R\"; source(p) })\n"),
        ["a.R"]
    );
}

#[test]
fn test_forwarded_dots_do_not_reject_a_call() {
    // With empty dots, R accepts the call and the block writes `p`. A name
    // on the dots doesn't change their expansion.
    for dots in ["...", "junk = ..."] {
        let code = format!(
            "f <- function(...) {{\n  p <- \"a.R\"\n  local(p <- \"b.R\", environment(), {dots})\n  source(p)\n}}\n"
        );
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
    }

    // An unused argument is rejected whatever the dots hold.
    let index = index_with_base("f <- function(...) local(x <- 1, e, extra, ...)\n");
    assert_eq!(nse_scopes(&index), []);

    // So is a duplicate exact name.
    let code = "f <- function(...) {\n  library(package = base::source(\"a.R\"), package = \"grid\", ...)\n}\n";
    assert_eq!(sourced_paths(code), Vec::<String>::new());
    assert!(!index_with_base(code).has_dynamic_attach());
}

#[test]
fn test_rejected_call_has_no_effect_through_its_arguments() {
    // R evaluates no argument of a call it rejects.
    assert_eq!(
        sourced_paths("library(base::source(\"a.R\"), nonexistent = TRUE)\n"),
        Vec::<String>::new()
    );
    let index = index_with_base("library(base::source(q), nonexistent = TRUE)\n");
    assert!(!index.has_dynamic_source());

    // A rejected `source()` doesn't make the file's sources dynamic.
    let index = index_with_base("source(\"b.R\", nonexistent = TRUE)\n");
    assert!(!index.has_dynamic_source());

    // `c()` is a primitive that checks its options after evaluating its
    // arguments, so the assignment runs. As in any argument of a call, it
    // is a possible write.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\ntry(c(p <- \"b.R\", recursive = FALSE, recursive = TRUE))\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_source_dir_option_it_does_not_model_leaves_the_source_dynamic() {
    let index = index_with_base("sourceDir(\"R\", local = TRUE)\n");
    assert!(index.has_dynamic_source());
}

#[test]
fn test_uncertain_frame_producer_is_not_inert() {
    for target in [
        "base::environment(), enclos = parent.frame()",
        "new.env(parent = environment(), size = parent.frame())",
    ] {
        let call = format!("evalq(source(p), {target})");
        let code = format!("p <- 'a.R'; if (flag) parent.frame <- function() {{ evalq(p <- 'b.R', base::parent.frame()); base::parent.frame() }}; {call}");
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
        let code = format!("if (flag) library(mask); {call}");
        let index = build_with(
            &code,
            candidate_files().with_exports("mask", &["parent.frame"]),
        );
        assert_eq!(nse_scopes(&index), [UNIDENTIFIED_EAGER]);
        assert_eq!(index.diagnostics(), []);
        let code = format!("f <- function() {{ p <- 'a.R'; {call} }}; parent.frame <- other");
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
    }
}

#[test]
fn test_non_inert_siblings_keep_environment_uses_in_written_order() {
    for call in [
        "delayedAssign({ e <- new.env(); 'x' }, 1, assign.env = e)",
        "evalq(x <- 1, { e <- new.env(); environment() }, enclos = e)",
    ] {
        let code = format!("e <- environment()\n{call}");
        assert_eq!(reaching_lines(&code, "e)"), [call]);
    }
}

#[test]
fn test_misplaced_environment_use_stays_in_written_order() {
    let code = "e <- environment()\nx %>% evalq(e <- 3, e)";
    assert_eq!(reaching_lines(code, "e)"), [
        "e <- environment()",
        "x %>% evalq(e <- 3, e)"
    ]);
    assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    // R gives `envir` to `e <- 3` and `enclos` to `e`.
    for call in ["x |> evalq(e <- 3, e)", "evalq(x, e <- 3, e)"] {
        let code = format!("e <- environment()\n{call}");
        assert_eq!(reaching_lines(&code, "e)"), [call]);
    }
}

#[test]
fn test_environment_lookup_precedes_block_attaches() {
    for code in [
        "evalq({ if (flag) library(mask); x <- 1 }, environment())",
        "eval(quote({ if (flag) library(mask); x <- 1 }), environment())",
    ] {
        let index = build_with(
            code,
            candidate_files().with_exports("mask", &["environment"]),
        );
        let offset = TextSize::from((code.len() - "environment())".len()) as u32);
        assert!(index.occurrence_at(offset).is_some());
        assert!(index.attach_candidates_at_start(offset).is_empty());
    }
}

#[test]
fn test_environment_lookup_precedes_dead_code() {
    let code = "if (flag) library(mask); evalq(repeat {}, environment())";
    let index = build_with(code, candidate_files().with_exports("mask", &["other"]));
    let offset = TextSize::from((code.len() - "environment())".len()) as u32);
    assert_eq!(candidate_packages(&index, offset), ["mask"]);
}

#[test]
fn test_declared_lazy_environments_ignore_non_inert_siblings() {
    for call in [
        "reactive({ x <- 1 }, label = paste0('r', i))",
        "renderPlot({ x <- 1 }, height = function() 400)",
        "renderTable(df, striped = input$s)",
        "observe({ x <- 1 }, priority = input$p)",
    ] {
        let index = index_with_base(&format!("library(shiny); {call}"));
        assert_eq!(nse_scopes(&index), [ScopeKind::Nse(
            EvalEnv::Nested,
            EvalTiming::Lazy
        )]);
        assert!(!bound_in(&index, ScopeId::from(0), "x"));
    }
    for call in [
        "rlang::on_load(expr, ns = topenv(env))",
        "withr::defer(x <- 1, priority = get_priority())",
    ] {
        assert_eq!(nse_scopes(&index_with_base(call)), [CURRENT_LAZY]);
    }
    assert_eq!(
        nse_scopes(&index_with_base(
            "e <- environment(); withr::defer(x <- 1, envir = e, priority = get_priority())"
        )),
        [UNIDENTIFIED_LAZY]
    );
}

#[test]
fn test_default_bquote_environment_ignores_splice_effects() {
    assert_eq!(
        sourced_paths("p <- 'a.R'; bquote(.(source(p)), splice = isTRUE(flag))"),
        ["a.R"]
    );
}

fn assert_unrelated_export(call: &str) {
    let index = index_with_base(&format!("q <- 'a.R'; {call}"));
    assert_eq!(
        index.export_values().get("q"),
        Some(&ExportFact::new(
            Value::Character(vec![Some("a.R".to_string())]),
            false
        ))
    );
}

#[test]
fn test_fresh_environment_keeps_unrelated_exports() {
    for call in [
        "evalq(x <- 1, new.env())",
        "evalq(x <- 1, new.env(parent = environment()))",
    ] {
        assert_unrelated_export(call);
    }
}

#[test]
fn test_unused_evaluation_frame_keeps_unrelated_exports() {
    for call in [
        "delayedAssign('x', 1, eval.env = environment())",
        "e <- environment(); delayedAssign('x', 'a', eval.env = e)",
        "eval(expr, environment())",
        "e <- environment(); bquote(x, splice = e)",
    ] {
        assert_unrelated_export(call);
    }
}

#[test]
fn test_declined_frame_keeps_unrelated_exports() {
    for call in [
        "if (flag) environment <- identity; evalq(x <- 1, environment())",
        "evalq(x <- 1, parent.frame())",
        "assign('x', 1, envir = new.env())",
    ] {
        assert_unrelated_export(call);
    }
}

#[test]
fn test_declined_source_frame_keeps_unrelated_exports() {
    for call in [
        "source('b.R', local = parent.frame())",
        "source('b.R', local = new.env())",
        "if (flag) environment <- identity; source('b.R', local = environment())",
    ] {
        assert_unrelated_export(call);
    }
}

#[test]
fn test_frame_placement_withholds_lookup_dependent_exports() {
    for reader in [
        "evalq(p <- 'b.R', e)",
        "local(p <- 'b.R', e)",
        "eval(quote(p <- 'b.R'), e)",
        "evalq(p <- 'b.R', environment())",
        "local(p <- 'b.R', environment())",
        "eval(quote(p <- 'b.R'), environment())",
    ] {
        let index = index_with_base(&format!("e <- environment(); {reader}"));
        assert!(index.export_values().is_empty());
        assert!(index.export_writes().has_dynamic_exports());
        let index = index_with_base(&format!(
            "e <- base::environment(); {}",
            reader.replace("environment()", "base::environment()")
        ));
        assert_eq!(
            index.export_values().get("p"),
            Some(&ExportFact::new(
                Value::Character(vec![Some("b.R".to_string())]),
                false
            ))
        );
    }
}

#[test]
fn test_mixed_frame_join_preserves_value_lookup() {
    let code = "f <- function() { if (flag) p <- c('a.R') else p <- environment(); source(p) }; c <- identity";
    let index = index_with_base(code);
    let [SemanticDiagnostic::AmbiguousCalleeResolution {
        name,
        call_range,
        reason: AmbiguityReason::LazyShadow { overwrite_range },
    }] = index.diagnostics()
    else {
        panic!("{:?}", index.diagnostics())
    };
    assert_eq!(name, "c");
    assert_eq!(&code[*call_range], "c('a.R')");
    assert_eq!(&code[*overwrite_range], "c");
}

#[test]
fn test_replaced_delayed_and_piped_frames_are_unidentified() {
    for code in [
        "e <- environment(); e <- other; evalq(x <- 1, e)",
        "e <- environment(); delayedAssign('e', other); evalq(x <- 1, e)",
        "e <- x |> environment(); evalq(x <- 1, e)",
    ] {
        assert_eq!(nse_scopes(&index_with_base(code)), [UNIDENTIFIED_EAGER]);
    }
    let index = index_with_base("source('a.R', local = new.env())");
    assert!(index.has_dynamic_source());
    assert_eq!(index.semantic_calls(), []);
}

#[test]
fn test_environment_is_identified_only_when_other_arguments_are_inert() {
    // R evaluates `enclos` before the block, so a write there may change
    // what the block reads, and the frame is not trusted.
    let code =
        "p <- \"a.R\"\nevalq(source(p), environment(), {\n  p <- \"b.R\"\n  environment()\n})\n";
    assert_eq!(sourced_paths(code), Vec::<String>::new());

    let code = "p <- \"a.R\"\neval(quote(p <- \"b.R\"), environment(), {\n  source(p)\n  environment()\n})\n";
    assert_eq!(sourced_paths(code), ["a.R"]);
    assert_eq!(reaching_lines(code, "p)\n"), ["p <- \"a.R\""]);

    let code = "p <- \"a.R\"\neval(quote(p <- \"b.R\"), environment(), {\n  p <- \"c.R\"\n  environment()\n})\nsource(p)\n";
    assert_eq!(sourced_paths(code), Vec::<String>::new());

    // An environment operation or a literal is inert.
    for enclos in ["globalenv()", "NULL"] {
        let code =
            format!("p <- \"a.R\"\nevalq(p <- \"b.R\", environment(), {enclos})\nsource(p)\n");
        assert_eq!(sourced_paths(&code), ["b.R"]);
    }
}

#[test]
fn test_assign_that_inherits_drops_the_value_of_its_known_name() {
    for name in ["nm", "base::c(\"p\")"] {
        let code = format!(
            "p <- \"a.R\"\nq <- \"x.R\"\nnm <- \"p\"\nassign({name}, \"b.R\", envir = environment(), inherits = TRUE)\nsource(p)\nsource(q)\n"
        );
        assert_eq!(sourced_paths(&code), ["x.R"]);
    }
}

#[test]
fn test_identified_caller_environment_is_the_implicit_one() {
    let index = index_with_base("eval(quote(x <- 1), environment())\nx\n");
    assert!(bound_in(&index, ScopeId::from(0), "x"));
    assert_eq!(
        sourced_paths("p <- \"a.R\"\neval(quote(source(p)), environment())\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nevalq(source(p), environment())\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(source(p), environment())\n"),
        ["a.R"]
    );
}

#[test]
fn test_assign_that_inherits_publishes_no_local_definition() {
    for inherits in ["TRUE", "flag"] {
        let code = format!(
            "x <- 1\nf <- function() {{\n  assign(\"x\", 2, envir = environment(), inherits = {inherits})\n  x\n}}\n"
        );
        let index = index_with_base(&code);
        assert!(!bound_in(&index, ScopeId::from(1), "x"));
    }
    let index = index_with_base(
        "x <- 1\nf <- function() {\n  assign(\"x\", 2, envir = environment(), inherits = FALSE)\n  x\n}\n",
    );
    assert!(bound_in(&index, ScopeId::from(1), "x"));
}

#[test]
fn test_package_readings_decode_escapes_alike() {
    let index = index_with_base(r#"library("gr\x69d", character.only = flag)"#);
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "grid".into(),
        region: AttachRegion::Unconditional,
    }]);
}

/// R before 4.4 has no `declare()`, so a stub may write its declarations as
/// `~declare(oak(...))`. A file indexed against the bundled stubs rewritten
/// that way gets the same index.
#[test]
fn test_tilde_stubs_produce_the_same_effects() {
    let stubs: Vec<(&str, ParsedStub)> = stubs::packages()
        .map(|package| (package, tilde_stub(package)))
        .collect();
    let tilde = DeclarationTable::new(stubs.iter().map(|(package, stub)| (*package, stub)));
    assert_eq!(&tilde, bundled_declarations());

    let code = "\
library(magrittr)
local({ x <- 1 })
assign(\"y\", 2)
z %<>% sort()
f <- function() w <<- 1
withr::defer(v <- 1)
quote(u <- 1)
evalq(t <- 1, new.env())
";
    let index = build_with(code, TableResolver(&tilde));
    assert_eq!(nse_scopes(&index), [
        NESTED_EAGER,
        CURRENT_LAZY,
        NESTED_EAGER
    ]);
    assert_eq!(
        index,
        build_with(code, TableResolver(bundled_declarations()))
    );
}

#[test]
fn test_returned_path_reaches_the_end_of_its_target_only() {
    let code = "f <- function() {\n  p <- 1\n  if (k) {\n    p <- 2\n    return(p)\n  }\n  p\n  return(p)\n  q <- 3\n  q\n}\n";
    assert_eq!(reaching_lines(code, "p\n  return"), ["p <- 1"]);
    // The code after a certain `return()` is still indexed for navigation.
    assert_eq!(reaching_lines(code, "q\n}"), ["q <- 3"]);
}

#[test]
fn test_tagged_return_reads_its_operand() {
    // R ignores the tag but evaluates the expression to its right.
    let code = "f <- function() {\n  result <- 1\n  alpha <- 2\n  if (k) return(result = result)\n  return(params = c(alpha))\n}\n";
    assert_eq!(reaching_lines(code, "result)\n"), ["result <- 1"]);
    assert_eq!(reaching_lines(code, "alpha))"), ["alpha <- 2"]);
}

#[test]
fn test_return_operand_write_reaches_the_end_of_its_target() {
    // The write in the operand reaches the end of `evalq()` with or without
    // a tag, and `p <- "x.R"` never runs. A write in a call argument is not
    // an exact input to an effect, so the path stays unresolved.
    for call in ["return(p <- \"b.R\")", "return(result = p <- \"b.R\")"] {
        let code = format!("p <- \"a.R\"\nevalq({{\n  {call}\n  p <- \"x.R\"\n}})\nsource(p)\n");
        assert_eq!(
            (call, reaching_lines(&code, "p)\n")),
            (call, vec![call.to_string()])
        );
        assert_eq!((call, sourced_paths(&code)), (call, Vec::<String>::new()));
    }
}

/// `leave()` binds `p` itself and then returns early, so the end of
/// `evalq()` sees its write but not the one after it.
#[test]
fn test_a_call_that_returns_early_makes_its_own_write_first() {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "leave <- function(x, value) declare(oak({
        Assign(.(x), .(value), envir = .(parent.frame()))
        ReturnEarly(.(value))
    }))";
    let leaving = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(leaving.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("leaving", &leaving)]);

    let code = "library(leaving); p <- 1; evalq({ leave('p', 2); p <- 3 }); p";
    let index = build_with(code, TableResolver(&table));
    let [(scope, site, _)] = index.uses_of("p")[..] else {
        panic!("Expected one read of `p`")
    };
    let reaching: Vec<&str> = index
        .reaching_definitions(scope, site)
        .map(|(scope, id)| &code[Range::from(index.definitions(scope)[id].range())])
        .collect();
    assert_eq!(reaching, ["'p'"]);
}

/// `leave()` evaluates `repeat {}`, which ends the path before `leave()`
/// can return early. The scan still matched the call as a live transfer, so
/// a sourcing file that masks `leave()` can change what runs.
#[test]
fn test_a_transfer_counts_when_the_arguments_end_the_path() {
    let index = index_with_leave("library(leaving); evalq({ leave(repeat {}, 1) })");
    let dependencies: Vec<_> = index
        .callee_dependencies()
        .iter()
        .map(|dependency| (dependency.name(), dependency.usage()))
        .collect();
    assert_eq!(dependencies, [
        ("library", CalleeUsage::Effects),
        ("leave", CalleeUsage::Effects),
    ]);
}

/// The index records `leave()` twice: once as evaluated at `h()`, where a
/// sourcing file may mask it, and once for the scan of the body itself.
#[test]
fn test_a_transfer_in_a_helper_counts_when_the_arguments_end_the_path() {
    let code = "library(leaving); h <- function() leave(repeat {}, 1); h()";
    let index = index_with_leave(code);
    let dependencies: Vec<_> = index
        .callee_dependencies()
        .iter()
        .map(|dependency| {
            let evaluated_at = dependency
                .evaluated_at()
                .map(|range| &code[Range::from(range)]);
            (dependency.name(), dependency.usage(), evaluated_at)
        })
        .collect();
    assert_eq!(dependencies, [
        ("library", CalleeUsage::Effects, None),
        ("leave", CalleeUsage::Effects, Some("h()")),
        ("leave", CalleeUsage::Effects, None),
    ]);
}

/// Index `code` with a package `leaving`, whose `leave()` evaluates its
/// first argument in the caller's frame and then makes the enclosing
/// function or evaluated body return early.
fn index_with_leave(code: &str) -> SemanticIndex {
    let Some(base) = stubs::text("base") else {
        panic!("Missing base stub")
    };
    let base = parse_stub(&parse(base, RParserOptions::default()).tree());
    let source = "leave <- function(expr, value) declare(oak({
        Eval(.(substitute(expr)), envir = .(parent.frame()))
        ReturnEarly(.(value))
    }))";
    let leaving = parse_stub(&parse(source, RParserOptions::default()).tree());
    assert_eq!(leaving.diagnostics(), []);
    let table = DeclarationTable::new([("base", &base), ("leaving", &leaving)]);
    build_with(code, TableResolver(&table))
}

/// A sourcing file that masks `return()` changes what runs only if the call
/// is live and has a function or evaluated body to leave.
#[test]
fn test_only_a_live_return_with_a_target_is_a_dependency() {
    for (code, expected) in [
        (
            "f <- function() { return(1); return(2) }",
            &["return(1)"][..],
        ),
        ("return(1)", &[][..]),
    ] {
        let index = index_with_base(code);
        let dependencies: Vec<_> = index
            .callee_dependencies()
            .iter()
            .map(|dependency| (&code[Range::from(dependency.range())], dependency.usage()))
            .collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|call| (*call, CalleeUsage::Effects))
            .collect();
        assert_eq!(dependencies, expected);
    }
}

#[test]
fn test_ordinary_competitor_of_evalq_keeps_both_return_definitions() {
    // `base::evalq()` catches `return()` with `p` set to `b.R`. Forcing
    // the argument under `identity()` exits `f()` before `source(p)`. Oak
    // also keeps `a.R` because it doesn't assume an ordinary argument is
    // forced. No path reaches `p <- "x.R"`.
    let code = "f <- function() {\n  if (k) evalq <- identity\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    return(NULL)\n    p <- \"x.R\"\n  })\n  source(p)\n}\n";
    assert_eq!(reaching_lines(code, "p)\n"), [
        "p <- \"a.R\"",
        "p <- \"b.R\""
    ]);
}

#[test]
fn test_return_passed_on_from_unplaced_block_keeps_its_caller_definitions() {
    // The local function forces the block in the global environment, so
    // `q <- "b.R"` reaches the outer return. With `base::evalq()`, the
    // outer body continues to `q <- "x.R"`. Oak also keeps `a.R` on the
    // return path because it can't prove the write in `e` binds global `q`.
    let code = "q <- \"a.R\"\nevalq({\n  if (k) evalq <- function(expr, envir) expr\n  evalq({\n    q <- \"b.R\"\n    return(1)\n  }, e)\n  q <- \"x.R\"\n})\nsource(q)\n";
    assert_eq!(reaching_lines(code, "q)\n"), [
        "q <- \"a.R\"",
        "q <- \"b.R\"",
        "q <- \"x.R\""
    ]);
}

#[test]
fn test_default_that_may_return_keeps_the_unforced_path() {
    // The default may never be forced, so the body also reads the file's
    // `p`. A callee in a default has no fixed lookup point, so `return()`
    // there is only a possible transfer and `p <- 3` may run.
    let code = "p <- 0\nf <- function(x = {\n  p <- 1\n  return(2)\n  p <- 3\n}) {\n  p\n}\n";
    assert_eq!(reaching_lines(code, "p\n}"), ["p <- 0", "p <- 3"]);

    // Without a transfer, the default counts as forced before the body.
    let code = "p <- 0\nf <- function(x = {\n  p <- 1\n}) {\n  p\n}\n";
    assert_eq!(reaching_lines(code, "p\n}"), ["p <- 1"]);
}

/// `package`'s bundled stub with each `declare(oak(...))` written as
/// `~declare(oak(...))`.
fn tilde_stub(package: &str) -> ParsedStub {
    let Some(text) = stubs::text(package) else {
        panic!("no stub for `{package}`");
    };
    let tilde = text.replace("declare(oak(", "~declare(oak(");
    assert_ne!(tilde, text);
    let parsed = parse(&tilde, RParserOptions::default());
    assert!(!parsed.has_errors());
    let stub = parse_stub(&parsed.tree());
    assert_eq!(stub.diagnostics(), &[]);
    stub
}

/// Resolves a bare callee against the attached packages, then base, in a
/// given table.
struct TableResolver<'a>(&'a DeclarationTable);

impl ImportsResolver for TableResolver<'_> {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, attached: &[String]) -> ImportedEffects {
        ImportedEffects::Settled(
            attach_order(attached)
                .map(|(_, package)| package)
                .chain(["base"])
                .find_map(|package| self.0.lookup(package, name)),
        )
    }

    fn attach_may_bind(&mut self, package: &str, name: &str, _: UseKind) -> bool {
        self.0.lookup(package, name).is_some()
    }

    fn attach_lookup(
        &mut self,
        name: &str,
        _: UseKind,
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        for (site, package) in attach_order(attached) {
            if let Some(declaration) = self.0.lookup(package, name) {
                if changed.contains(&site) {
                    return AttachLookup::Supplier {
                        site,
                        declaration: Some(declaration),
                    };
                }
                break;
            }
        }
        AttachLookup::NotSupplier
    }

    fn attach_binders(
        &mut self,
        name: &str,
        _: UseKind,
        attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        Some(
            attach_order(attached)
                .filter_map(|(_, package)| {
                    Some(AttachBinder {
                        package: package.to_string(),
                        declaration: BinderDeclaration::Declared(self.0.lookup(package, name)?),
                    })
                })
                .collect(),
        )
    }

    fn declarations(&self) -> &DeclarationTable {
        self.0
    }
}

/// A [`TableResolver`] whose filter lets every package through, so the
/// precise lookups alone decide which packages supply a name.
struct LooseFilter<'a>(TableResolver<'a>);

impl ImportsResolver for LooseFilter<'_> {
    fn resolve_source(
        &mut self,
        path: &str,
        context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.0.resolve_source(path, context)
    }

    fn resolve_effects(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> ImportedEffects {
        self.0.resolve_effects(name, kind, attached)
    }

    fn attach_lookup(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        self.0.attach_lookup(name, kind, attached, changed)
    }

    fn attach_binders(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        self.0.attach_binders(name, kind, attached)
    }

    fn declarations(&self) -> &DeclarationTable {
        self.0.declarations()
    }
}

/// A [`TableResolver`] that finds no witness through a lookup of the
/// changed path, so a witness must reuse a package's own lookup.
struct WithoutAttachLookup<'a>(TableResolver<'a>);

impl ImportsResolver for WithoutAttachLookup<'_> {
    fn resolve_source(
        &mut self,
        path: &str,
        context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.0.resolve_source(path, context)
    }

    fn resolve_effects(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> ImportedEffects {
        self.0.resolve_effects(name, kind, attached)
    }

    fn attach_may_bind(&mut self, package: &str, name: &str, kind: UseKind) -> bool {
        self.0.attach_may_bind(package, name, kind)
    }

    fn attach_binders(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        self.0.attach_binders(name, kind, attached)
    }

    fn declarations(&self) -> &DeclarationTable {
        self.0.declarations()
    }
}

/// A [`TableResolver`] that selects handlers but cannot look up which
/// package an attach supplies.
struct IncompleteResolver<'a>(TableResolver<'a>);

impl ImportsResolver for IncompleteResolver<'_> {
    fn resolve_source(
        &mut self,
        path: &str,
        context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.0.resolve_source(path, context)
    }

    fn resolve_effects(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
    ) -> ImportedEffects {
        self.0.resolve_effects(name, kind, attached)
    }

    fn declarations(&self) -> &DeclarationTable {
        self.0.declarations()
    }
}

// A re-attach doesn't move a package up the search path. The first
// library() both fixes its position and supplies its diagnostic site.
fn attach_order(attached: &[String]) -> impl Iterator<Item = (usize, &str)> {
    attached
        .iter()
        .enumerate()
        .rev()
        .filter(|(site, package)| !attached[..*site].contains(package))
        .map(|(site, package)| (site, package.as_str()))
}

/// The lines of the definitions that reach the use at the last occurrence of
/// `needle` in `code`, sorted and trimmed.
fn reaching_lines(code: &str, needle: &str) -> Vec<String> {
    let index = build_with(code, candidate_files());
    let Some(offset) = code.rfind(needle) else {
        return Vec::new();
    };
    let Some((scope, use_id)) = index
        .occurrence_at(TextSize::from(offset as u32))
        .and_then(|occurrence| Some((occurrence.scope(), occurrence.expression()?)))
    else {
        return Vec::new();
    };
    let mut lines: Vec<String> = index
        .reaching_definitions(scope, use_id)
        .map(|(scope, definition)| {
            let start = usize::from(index.definitions(scope)[definition].range().start());
            let line_start = code[..start].rfind('\n').map_or(0, |newline| newline + 1);
            let line_end = code[start..]
                .find('\n')
                .map_or(code.len(), |newline| start + newline);
            code[line_start..line_end].trim().to_string()
        })
        .collect();
    lines.sort();
    lines
}

fn nse_scopes(index: &SemanticIndex) -> Vec<ScopeKind> {
    index
        .scope_ids()
        .map(|scope| index.scope(scope).kind())
        .filter(|kind| kind.is_nse())
        .collect()
}

fn bound_in(index: &SemanticIndex, scope: ScopeId, name: &str) -> bool {
    index
        .symbols(scope)
        .get(name)
        .is_some_and(|symbol| symbol.flags().contains(SymbolFlags::IS_BOUND))
}

fn candidate_files() -> TestImportsResolver {
    ["a.R", "b.R", "x.R"]
        .into_iter()
        .fold(TestImportsResolver::with_base(), |resolver, path| {
            resolver.with_source(path, &[])
        })
}

fn sourced_paths(code: &str) -> Vec<String> {
    sourced_paths_in(&build_with(code, candidate_files()))
}

fn sourced_paths_in(index: &SemanticIndex) -> Vec<String> {
    index
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Source { path, .. } => Some(path.clone()),
            SemanticCallKind::Attach { .. } => None,
        })
        .collect()
}
