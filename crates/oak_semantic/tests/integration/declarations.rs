//! Calls whose effects the scan reads from a stub declaration's operands:
//! explicit environment arguments, and arguments matched to the complete
//! signature as R matches them.

use std::sync::Arc;

use aether_parser::parse;
use aether_parser::RParserOptions;
use biome_rowan::TextSize;
use oak_semantic::effects::DeclarationTable;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::EvalEnv;
use oak_semantic::semantic_index::EvalTiming;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SymbolFlags;
use oak_semantic::stubs;
use oak_semantic::stubs::bundled_declarations;
use oak_semantic::stubs::parse_stub;
use oak_semantic::stubs::ParsedStub;
use oak_semantic::Declaration;
use oak_semantic::ImportsResolver;
use oak_semantic::SourceResolution;

use crate::common::build_with;
use crate::common::index_with_base;
use crate::common::semantic_call_kinds;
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
        region: oak_semantic::semantic_index::AttachRegion::Unconditional,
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
    fn resolve_source(&mut self, _path: &str) -> Option<SourceResolution> {
        None
    }

    fn resolve_effects(&mut self, name: &str, attached: &[String]) -> Option<Arc<Declaration>> {
        attached
            .iter()
            .rev()
            .map(String::as_str)
            .chain(["base"])
            .find_map(|package| self.0.lookup(package, name))
    }

    fn declarations(&self) -> &DeclarationTable {
        self.0
    }
}

/// The lines of the definitions that reach the use at the last occurrence of
/// `needle` in `code`, sorted and trimmed.
fn reaching_lines(code: &str, needle: &str) -> Vec<String> {
    let index = build_with(code, candidate_files());
    let Some(offset) = code.rfind(needle) else {
        return Vec::new();
    };
    let Some((scope, use_id, _)) = index.use_at(TextSize::from(offset as u32)) else {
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
    build_with(code, candidate_files())
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Source { path, .. } => Some(path.clone()),
            SemanticCallKind::Attach { .. } => None,
        })
        .collect()
}
