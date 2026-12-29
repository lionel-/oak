use std::borrow::Cow;
use std::ops::Range;

use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::TextRange;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index::build_index;
use oak_index::effects::CallContext;
use oak_index::effects::CalleeImport;
use oak_index::effects::CalleeOrigin;
use oak_index::effects::CalleeResolution;
use oak_index::effects::DeclarationTable;
use oak_index::effects::DirWalk;
use oak_index::effects::Lookups;
use oak_index::effects::ScopeContext;
use oak_index::effects::StaticValue;
use oak_index::name_set::NameSet;
use oak_index::resolver::AttachLookup;
use oak_index::resolver::ImportedEffects;
use oak_index::semantic_index::AmbiguityReason;
use oak_index::semantic_index::AttachRegion;
use oak_index::semantic_index::CalleeSite;
use oak_index::semantic_index::CalleeUsage;
use oak_index::semantic_index::DefinitionId;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::EvalEnv;
use oak_index::semantic_index::EvalTiming;
use oak_index::semantic_index::NamespaceAccessKind;
use oak_index::semantic_index::PathCoverage;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::ScopeKind;
use oak_index::semantic_index::SemanticCallKind;
use oak_index::semantic_index::SemanticDiagnostic;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::SymbolFlags;
use oak_index::semantic_index::UseId;
use oak_index::semantic_index::UseKind;
use oak_index::stubs;
use oak_index::stubs::bundled_declarations;
use oak_index::value::Double;
use oak_index::value::Value;
use oak_index::ExportFact;
use oak_index::ExportWrites;
use oak_index::ImportsResolver;
use oak_index::NoopImportsResolver;
use oak_index::SourceContext;
use oak_index::SourceMiss;
use oak_index::SourceResolution;
use oak_index::WriteKinds;
use url::Url;

use crate::common::index;
use crate::common::index_with_base;
use crate::common::index_with_base_exporting_local;
use crate::common::only_assign_def;
use crate::common::semantic_call_kinds;
use crate::common::shadow_sites;
use crate::common::test_declaration;
use crate::resolvers::source_report;
use crate::resolvers::TestImportsResolver;

/// Build with an arbitrary resolver, for cases that need a resolver shape the
/// shared `index`/`index_with_base` helpers don't cover.
fn build_with(source: &str, resolver: impl ImportsResolver) -> SemanticIndex {
    let parsed = parse(source, RParserOptions::default());

    if parsed.has_errors() {
        panic!("source has syntax errors: {source}");
    }

    build_index(&parsed.tree(), resolver)
}

fn build_test_index(source: &str, resolver: impl ImportsResolver) -> SemanticIndex {
    let parsed = parse(source, RParserOptions::default());
    if parsed.has_errors() {
        panic!("source has syntax errors: {source}");
    }
    build_index(&parsed.tree(), resolver)
}

fn helper_resolution() -> SourceResolution {
    SourceResolution {
        url: Url::parse("file:///test/helpers.R").unwrap(),
        exports: vec![("helper".into(), Some(PathCoverage::Full))],
        packages: vec![],
        writes: ExportWrites::default(),
        constants: Default::default(),
        callees: Default::default(),
    }
}

/// Returns the same resolution for any `source()` path.
struct ConstResolver(SourceResolution);

impl ImportsResolver for ConstResolver {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Ok(self.0.clone())
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
        // `source()` recognition runs on the resolve path, so a source-only
        // resolver still has to resolve base effects for `source` to be seen.
        ImportedEffects::Settled(bundled_declarations().lookup("base", name))
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

/// Returns per-path resolutions; unknown paths yield `None`.
struct MapResolver(std::collections::HashMap<String, SourceResolution>);

impl ImportsResolver for MapResolver {
    fn resolve_source(
        &mut self,
        path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.0.get(path).cloned().ok_or(SourceMiss::NotFound)
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
        ImportedEffects::Settled(bundled_declarations().lookup("base", name))
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

/// Expands any directory to `files`, standing in for the workspace listing.
/// Needs no `resolve_effects`: `sourceDir` is matched on its name.
struct DirResolver {
    files: Vec<SourceResolution>,
}

impl ImportsResolver for DirResolver {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
    }

    fn resolve_source_dir(&mut self, _path: &str, walk: DirWalk) -> Vec<SourceResolution> {
        // `sourceDir()` leaves `list.files()` at its `recursive = FALSE` default.
        assert_eq!(walk, DirWalk::Shallow);
        self.files.clone()
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

/// Resolves `source` to a function that sources each of several files, as
/// `targets::tar_source()` does, and maps the paths through `sources`.
struct MultiFileResolver {
    sources: std::collections::HashMap<String, SourceResolution>,
}

impl ImportsResolver for MultiFileResolver {
    fn resolve_source(
        &mut self,
        path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        self.sources.get(path).cloned().ok_or(SourceMiss::NotFound)
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
        if name == "source" {
            return ImportedEffects::Settled(Some(test_declaration(
                r#"source <- function(files) {
                    declare(oak({ Source(.(files), envir = .(parent.frame()), target = "file_or_dir") }))
                }"#,
            )));
        }
        ImportedEffects::Settled(bundled_declarations().lookup("base", name))
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

/// Provides a `source()` declaration whose `file` path formal is second.
struct PositionResolver;

impl ImportsResolver for PositionResolver {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
        if name == "source" {
            return ImportedEffects::Settled(Some(test_declaration(
                "source <- function(ignored, file) declare(oak({ Source(.(file), envir = .(globalenv())) }))",
            )));
        }
        ImportedEffects::Settled(None)
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

#[test]
fn test_quote_suppresses_uses() {
    // `quote()` captures its argument unevaluated, so the symbols inside are not
    // uses. Only the callee `quote` itself is a use.
    let index = index_with_base("quote(x + y)");
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("quote").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert!(index.symbols(file).get("x").is_none());
    assert!(index.symbols(file).get("y").is_none());
    assert_eq!(index.uses(file).len(), 1);
}

#[test]
fn test_quote_suppresses_assignment() {
    // The `x <- 1` inside `quote()` is captured unevaluated, so it binds
    // nothing.
    let index = index_with_base("quote(x <- 1)");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(index.definitions(file).len(), 0);
}

#[test]
fn test_bquote_suppresses_uses() {
    // `bquote()` quotes its argument the same as `quote()`.
    let index = index_with_base("bquote(x + y)");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("x").is_none());
    assert!(index.symbols(file).get("y").is_none());
    assert_eq!(index.uses(file).len(), 1);
}

#[test]
fn test_bquote_unquotes_hole() {
    // `bquote` quotes `x + .(y)`, but the `.()` hole escapes back to
    // evaluation, so `y` is a use while `x` stays quoted. `.` itself is the
    // unquote operator, not a call, so it's not a use either.
    let index = index_with_base("bquote(x + .(y))");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("x").is_none());
    assert!(index.symbols(file).get(".").is_none());
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_USED
    );
}

#[test]
fn test_bquote_hole_walks_nested_expression() {
    // The `.()` content is evaluated normally, so identifiers inside it are uses
    // however deeply nested; the surrounding `f(...)` stays quoted.
    let index = index_with_base("bquote(f(.(g(z))))");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("f").is_none());
    assert_eq!(
        index.symbols(file).get("g").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(
        index.symbols(file).get("z").unwrap().flags(),
        SymbolFlags::IS_USED
    );
}

#[test]
fn test_bquote_splice_true_unquotes() {
    // `..()` is bquote's splice unquote, active under `splice = TRUE`: `y` is a
    // use, `x` stays quoted.
    let index = index_with_base("bquote(x + ..(y), splice = TRUE)");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_USED
    );
}

#[test]
fn test_bquote_splice_off_by_default() {
    // `splice` defaults to FALSE, so `..()` is an ordinary quoted call and `y`
    // is not a use.
    let index = index_with_base("bquote(x + ..(y))");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("y").is_none());
}

#[test]
fn test_bquote_splice_false_leaves_quoted() {
    // Explicit `splice = FALSE` keeps `..()` quoted.
    let index = index_with_base("bquote(..(y), splice = FALSE)");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("y").is_none());
}

#[test]
fn test_bquote_multiple_holes() {
    // Every `.()` hole escapes, so both `a` and `b` are uses.
    let index = index_with_base("bquote(.(a) + .(b))");
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("a").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(
        index.symbols(file).get("b").unwrap().flags(),
        SymbolFlags::IS_USED
    );
}

#[test]
fn test_substitute_reports_parameter_use() {
    // `substitute(x)` in a function frame substitutes the parameter `x`, so `x`
    // is a use of that binding (the `deparse(substitute(x))` idiom).
    let index = index_with_base("f <- function(x) substitute(x)");
    let fun = ScopeId::from(1);

    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
}

#[test]
fn test_substitute_leaves_free_symbol_quoted() {
    // A symbol the frame doesn't bind stays quoted, so `y` is not a use while the
    // parameter `x` is.
    let index = index_with_base("f <- function(x) substitute(x + y)");
    let fun = ScopeId::from(1);

    assert!(index.symbols(fun).get("y").is_none());
    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
}

#[test]
fn test_substitute_repeated_named_argument_is_inert() {
    // R rejects the duplicate `expr` before evaluating either argument, so the
    // assignment never runs and `c` stays base `c()`.
    let source = "substitute(expr = { c <- identity }, expr = NULL)\nsource(c(\"helpers.R\"))";
    let index = index_with_base(source);
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("c").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_bquote_repeated_named_argument_is_inert() {
    let source = "bquote(expr = { c <- identity }, expr = NULL)\nsource(c(\"helpers.R\"))";
    let index = index_with_base(source);
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("c").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_local_repeated_named_argument_is_inert() {
    // Declared argument effects take the same fallback: no NSE scope is pushed
    // and nothing in the arguments binds.
    let source = "local(expr = { c <- identity }, expr = NULL)\nsource(c(\"helpers.R\"))";
    let index = index_with_base(source);
    let file = ScopeId::from(0);

    assert_eq!(index.scope_ids().count(), 1);
    assert_eq!(
        index.symbols(file).get("c").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_substitute_global_frame_quotes() {
    // R substitutes nothing in the global environment, so a top-level
    // `substitute` is a plain quote: `a` stays bound-only and `b` is absent. The
    // one use is the `substitute` callee itself.
    let index = index_with_base("a <- 1\nsubstitute(a + b)");
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("a").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.symbols(file).get("b").is_none());
    assert_eq!(index.uses(file).len(), 1);
}

#[test]
fn test_substitute_protects_argument_tag() {
    // The value `x` is substituted, but the `x =` tag is a name, not a symbol, so
    // it stays quoted. The two uses are the `substitute` callee and the value
    // `x`; without tag protection there would be a third for the tag.
    let index = index_with_base("f <- function(x) substitute(list(x = x))");
    let fun = ScopeId::from(1);

    assert!(index.symbols(fun).get("list").is_none());
    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
    assert_eq!(index.uses(fun).len(), 2);
}

#[test]
fn test_substitute_replaces_extraction_member() {
    // Unlike ordinary evaluation, `substitute` replaces the `$` member too, so
    // the parameter `v` in `d$v` is a use while `d` stays quoted.
    let index = index_with_base("f <- function(v) substitute(d$v)");
    let fun = ScopeId::from(1);

    assert!(index.symbols(fun).get("d").is_none());
    assert_eq!(
        index.symbols(fun).get("v").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
}

#[test]
fn test_substitute_explicit_caller_env_substitutes() {
    // `environment()` written at the call names the caller's frame, the one
    // `substitute()` queries by default, so the bound `x` is a use.
    let index = index_with_base("f <- function(x) substitute(x, environment())");
    let fun = ScopeId::from(1);

    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
}

#[test]
fn test_substitute_non_default_env_quotes() {
    // An explicit `env` we can't see into falls back to a plain quote, so the
    // parameter `x` is not reported as a use.
    let index = index_with_base("f <- function(x) substitute(x, list())");
    let fun = ScopeId::from(1);

    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND.union(SymbolFlags::IS_PARAMETER)
    );
}

#[test]
fn test_substitute_local_frame() {
    // Inside `local()`, the frame is the local body, so a name the body binds is
    // substituted and reported as a use.
    let index = index_with_base("local({\n  y <- 1\n  substitute(y)\n})");
    let local = ScopeId::from(1);

    assert_eq!(
        index.symbols(local).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND.union(SymbolFlags::IS_USED)
    );
}

#[test]
fn test_substitute_quotes_nested_function_inertly() {
    // A nested function in the argument is inert language data. The frame binds
    // nothing, so no symbol inside is a use, and the function is not itself a
    // scope. It would only become a scope once the result is evaluated.
    let index = index_with_base("f <- function() substitute(function(x) x + 1)");
    let fun = ScopeId::from(1);

    assert!(index.symbols(fun).get("x").is_none());
    assert_eq!(index.child_scope_ids(fun).count(), 0);
}

#[test]
fn test_substitute_replaces_symbol_in_nested_function() {
    // `substitute` replaces symbols syntactically, ignoring the nested function's
    // own scope, so the body `x` (bound by the outer frame) is a use of the outer
    // parameter. The inner formal `x` is a tag and stays quoted, and the nested
    // function is not itself a scope. The two uses are the `substitute` callee
    // and the body `x`.
    let index = index_with_base("g <- function(x) substitute(function(x) x + 1)");
    let fun = ScopeId::from(1);

    assert_eq!(
        index.symbols(fun).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
            .union(SymbolFlags::IS_USED)
            .union(SymbolFlags::IS_PARAMETER)
    );
    assert_eq!(index.child_scope_ids(fun).count(), 0);
    assert_eq!(index.uses(fun).len(), 2);
}

#[test]
fn test_local_quote_definition_shadows() {
    // A local `quote` shadows base's, so `quote(y)` is an ordinary call and `y`
    // is a use again.
    let index = index_with_base("quote <- function(a) a\nquote(y)");
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_USED
    );
}

#[test]
fn test_quote_suppresses_attach_effect() {
    // A `library()` inside `quote()` is captured unevaluated, so it attaches
    // nothing to the search path.
    let index = index_with_base("quote(library(dplyr))");
    assert!(semantic_call_kinds(&index).is_empty());
}

#[test]
fn test_quote_suppresses_source_effect() {
    // A `source()` inside `quote()` is captured unevaluated, so it injects no
    // names and records no source call.
    let index = index_with_base("quote(source(\"helpers.R\"))");
    assert!(semantic_call_kinds(&index).is_empty());
}

#[test]
fn test_quote_suppresses_assign_effect() {
    // An `assign()` inside `quote()` is captured unevaluated, so it binds
    // nothing.
    let index = index_with_base("quote(assign(\"x\", 1))");
    let file = ScopeId::from(0);

    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(index.definitions(file).len(), 0);
}

// --- File directives ---

#[test]
fn test_directive_library_identifier() {
    let index = index_with_base("library(dplyr)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

/// Known gap. With `character.only` omitted or `FALSE`, R never evaluates
/// the package argument, and the attach reads the written name. The right
/// answer is no use of `dplyr` at the argument, so `dplyr <- "grid"` reaches
/// nothing there. Today the scan still visits the argument as an ordinary
/// expression and records a value read that reaches the binding. With
/// `character.only = TRUE` the read is right.
#[test]
fn test_library_bare_package_is_still_a_value_read() {
    let code = "dplyr <- 'grid'\nlibrary(dplyr)\nlibrary(dplyr, character.only = TRUE)";
    let index = index_with_base(code);
    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Attach {
            package: "dplyr".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Attach {
            package: "grid".into(),
            region: AttachRegion::Unconditional,
        },
    ]);
    // Each use with the start offsets of the definitions that reach it.
    let uses: Vec<(Range<usize>, UseKind, Vec<usize>)> = index
        .uses_of("dplyr")
        .into_iter()
        .map(|(scope, use_id, site)| {
            let reaching = index
                .reaching_definitions(scope, use_id)
                .map(|(scope, def)| usize::from(index.definitions(scope)[def].range().start()))
                .collect();
            (Range::from(site.range()), site.kind(), reaching)
        })
        .collect();
    assert_eq!(uses, [
        (24..29, UseKind::Value, vec![0]),
        (39..44, UseKind::Value, vec![0]),
    ]);
}

#[test]
fn test_directive_library_string() {
    let index = index_with_base("library(\"tidyr\")");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "tidyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_library_single_quoted_string() {
    let index = index_with_base("library('ggplot2')");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "ggplot2".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_require() {
    let index = index_with_base("require(data.table)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "data.table".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_multiple_libraries() {
    let index = index_with_base("library(dplyr)\nlibrary(tidyr)\nrequire(ggplot2)");
    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Attach {
            package: "dplyr".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Attach {
            package: "tidyr".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Attach {
            package: "ggplot2".into(),
            region: AttachRegion::Unconditional,
        },
    ]);
}

#[test]
fn test_directive_named_argument() {
    // The package binds the `package` formal by name.
    let index = index_with_base("library(package = dplyr)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_multiple_arguments() {
    // The package binds `package` positionally; the extra named argument binds
    // no formal we track.
    let index = index_with_base("library(dplyr, warn.conflicts = FALSE)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_character_only_string() {
    // `character.only = TRUE` reads the package argument with the standard rule.
    // A string literal resolves to its text.
    let index = index_with_base("library(\"dplyr\", character.only = TRUE)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_repeated_named_argument_not_attached() {
    // R errors when several named arguments match the same formal.
    let index = index_with_base("library(dplyr, character.only = FALSE, character.only = FALSE)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_character_only_identifier_not_attached() {
    // With `character.only = TRUE` the package argument is a variable to resolve,
    // not a symbol. We can't chase it statically, so nothing is attached, rather
    // than wrongly attaching a package literally named `x`.
    let index = index_with_base("library(x, character.only = TRUE)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_character_only_false_is_quoted() {
    // `character.only = FALSE` leaves the package argument quoted, so the symbol
    // text is the package name.
    let index = index_with_base("library(dplyr, character.only = FALSE)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_require_binds_positions_with_its_own_formals() {
    // `require()`'s second to fourth formals are `lib.loc`, `quietly` and
    // `warn.conflicts`, so with `quietly` named, the fourth positional value
    // binds `character.only` and `x` is evaluated. `library()` binds it to
    // `lib.loc` and attaches `x`.
    let attaches_x = [&SemanticCallKind::Attach {
        package: "x".into(),
        region: AttachRegion::Unconditional,
    }];
    let nothing = Vec::<&SemanticCallKind>::new();

    let index = index_with_base("require(x, NULL, NULL, TRUE, quietly = TRUE)");
    assert_eq!(semantic_call_kinds(&index), nothing);
    let index = index_with_base("library(x, NULL, NULL, TRUE, quietly = TRUE)");
    assert_eq!(semantic_call_kinds(&index), attaches_x);

    let index = index_with_base("require(x, NULL, FALSE, TRUE, TRUE)");
    assert_eq!(semantic_call_kinds(&index), nothing);
    let index = index_with_base("require(x, NULL)");
    assert_eq!(semantic_call_kinds(&index), attaches_x);
}

#[test]
fn test_directive_no_arguments_ignored() {
    let index = index_with_base("library()");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_library_in_function_scope() {
    // library() in a function body now records a scoped directive
    let index = index_with_base("f <- function() { library(dplyr) }");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
    let semantic_calls = index.semantic_calls();
    assert_ne!(semantic_calls[0].scope(), ScopeId::from(0));
}

#[test]
fn test_directive_non_static_argument_ignored() {
    let index = index_with_base("library(get_pkg())");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_preserves_offset() {
    let index = index_with_base("x <- 1\nlibrary(dplyr)");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].offset(), biome_rowan::TextSize::from(7));
}

// --- source() semantic calls ---
//
// The no-resolver `semantic_index` (used by `oak_db`) always records
// a `Source` semantic call for every `source(...)` site, even when
// the path can't be resolved cross-file. Downstream queries in
// `oak_db` translate the path to a `Script` and inject the target's
// exports.

#[test]
fn test_source_call_records_path() {
    let index = index_with_base("source(\"helpers.R\")");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_single_quoted_string() {
    let index = index_with_base("source('helpers.R')");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_preserves_offset() {
    let index = index_with_base("x <- 1\nsource(\"helpers.R\")");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].offset(), biome_rowan::TextSize::from(7));
}

#[test]
fn test_source_call_records_file_scope() {
    let index = index_with_base("source(\"helpers.R\")");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].scope(), ScopeId::from(0));
}

#[test]
fn test_source_call_in_function_body_records_inner_scope() {
    let index = index_with_base("f <- function() { source(\"helpers.R\") }");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].kind(), &SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    });
    assert_ne!(semantic_calls[0].scope(), ScopeId::from(0));
}

#[test]
fn test_source_call_non_static_path_ignored() {
    let index = index_with_base("source(get_path())");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_non_static_local_ignored() {
    // `local = some_env()` isn't statically resolvable; we bail rather
    // than record the call.
    let index = index_with_base("source(\"helpers.R\", local = some_env())");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_local_true_recorded() {
    let index = index_with_base("source(\"helpers.R\", local = TRUE)");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_shadowed_by_local_binding_not_recognized() {
    // A user-defined `source` shadows base `source`, so the call isn't a source
    // directive and injects nothing. Recognition runs on the resolve path, which
    // sees the local binding first.
    let index = index_with_base("source <- function(...) {}\nsource(\"helpers.R\")");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_path_records_path() {
    let index = index_with_base("source(c(\"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_qualified_c_path_records_path() {
    let index = index_with_base("source(base::c(\"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_c_concatenates_nested_and_null_elements() {
    let index = index_with_base("source(c(NULL, c(c(\"helpers.R\")), c()))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_c_options_are_not_elements() {
    let index = index_with_base("source(c(\"helpers.R\", use.names = FALSE, recursive = TRUE))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_repeated_named_argument_ignored() {
    // R errors when several named arguments match the same formal.
    let index = index_with_base("source(\"helpers.R\", local = FALSE, local = FALSE)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_repeated_element_names_ignored() {
    // Repeated names are valid in `...`, but their attribute is not
    // representable by static values.
    let index = index_with_base("source(c(a = \"helpers.R\", a = NULL))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_unnamed_options_are_elements() {
    // `recursive` and `use.names` follow `...`, so positional arguments never
    // fill them. `TRUE` is an element here, and not a character one.
    let index = index_with_base("source(c(\"helpers.R\", TRUE))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_repeated_option_ignored() {
    // R errors when a formal is matched by several arguments.
    let index = index_with_base("source(c(\"helpers.R\", recursive = TRUE, recursive = FALSE))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());

    let index = index_with_base("source(c(\"helpers.R\", use.names = TRUE, use.names = TRUE))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_missing_option_value_ignored() {
    let index = index_with_base("source(c(\"helpers.R\", recursive = ))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());

    let index = index_with_base("source(c(\"helpers.R\", use.names = ))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_dynamic_option_value_ignored() {
    let index = index_with_base("source(c(\"helpers.R\", recursive = flag))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());

    let index = index_with_base("source(c(\"helpers.R\", use.names = NA))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_options_named_by_strings_are_options() {
    let index =
        index_with_base("source(c(\"helpers.R\", \"recursive\" = TRUE, `use.names` = FALSE))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_c_named_element_ignored() {
    // R returns `"helpers.R"` with a `names` attribute, which static values
    // don't represent.
    let index = index_with_base("source(c(file = \"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_of_several_paths_ignored() {
    // `source()` errors when its path is a character vector with multiple values.
    let index = index_with_base("source(c(\"a.R\", \"b.R\"))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_null_ignored() {
    let index = index_with_base("source(c())");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_dynamic_element_ignored() {
    let index = index_with_base("source(c(path))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_c_coerced_to_several_paths_ignored() {
    // Coercion produces two paths, but `source()` requires exactly one.
    let index = index_with_base("source(c(\"helpers.R\", 1))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    let index = index_with_base("source(c(1, \"a.R\"))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_non_character_path_ignored() {
    for source in [
        "source(1)",
        "source(1L)",
        "source(TRUE)",
        "source(c(NULL, 1L))",
    ] {
        let index = index_with_base(source);
        assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    }
}

#[test]
fn test_source_call_na_path_ignored() {
    for source in [
        "source(NA)",
        "source(NA_character_)",
        "source(c(NA, \"a.R\"))",
        "p <- c(\"a.R\", NA)\nsource(p)",
    ] {
        let index = index_with_base(source);
        assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    }
}

#[test]
fn test_source_call_na_local_ignored() {
    let index = index_with_base("source(\"helpers.R\", local = NA)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_character_only_with_na() {
    let index = index_with_base("library(NA_character_, character.only = TRUE)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    let index = index_with_base("p <- NA_character_\nlibrary(p, character.only = TRUE)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());

    // A `character.only` flag that isn't a known logical may read `dplyr`
    // as a variable, so the call attaches no known package.
    let index = index_with_base("library(dplyr, character.only = NA)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    let index = index_with_base("library(dplyr, character.only = flag)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_attach_unknown_character_only_flag() {
    // Either reading of a string literal names the same package.
    for code in [
        "library(\"dplyr\", character.only = flag)",
        "require(\"dplyr\", character.only = flag)",
    ] {
        assert_eq!(semantic_call_kinds(&index_with_base(code)), [
            &SemanticCallKind::Attach {
                package: "dplyr".into(),
                region: AttachRegion::Unconditional,
            }
        ]);
    }

    // A symbol names `dplyr` quoted, and the package its value names
    // evaluated, even when the value is known. The attach is dynamic, which
    // blocks absence checks.
    for code in [
        "library(dplyr, character.only = flag)",
        "dplyr <- \"grid\"\nlibrary(dplyr, character.only = flag)",
    ] {
        let index = index_with_base(code);
        assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
        assert!(index.has_dynamic_attach());
    }
    let index = index_with_base("library(\"dplyr\", character.only = flag)");
    assert!(!index.has_dynamic_attach());
}

#[test]
fn test_assign_na_name_binds_nothing() {
    // R assigns to the name `"NA"` for `NA_character_`, but static evaluation
    // rejects missing character elements and records no assignment.
    let index = index_with_base("nm <- NA_character_\nassign(nm, 1)\n");
    let file = ScopeId::from(0);
    assert!(index.symbols(file).get("NA").is_none());
}

#[test]
fn test_assign_non_character_name_binds_nothing() {
    let index = index_with_base("assign(1L, 1)\n");
    let file = ScopeId::from(0);
    assert!(index.symbols(file).get("1").is_none());
}

#[test]
fn test_source_call_c_shadowed_by_local_binding_ignored() {
    let index = index_with_base("c <- function(...) \"other.R\"\nsource(c(\"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_c_lazily_shadowed_in_source_path_is_linted() {
    let source = "f <- function() source(c(\"helpers.R\"))\nc <- identity\n";
    let index = index_with_base(source);

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::LazyShadow { overwrite_range },
        } => {
            assert_eq!(name, "c");

            let call_start = u32::from(call_range.start()) as usize;
            let call_end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[call_start..call_end], "c(\"helpers.R\")");

            let overwrite_start = u32::from(overwrite_range.start()) as usize;
            let overwrite_end = u32::from(overwrite_range.end()) as usize;
            assert_eq!(&source[overwrite_start..overwrite_end], "c");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_c_lazily_shadowed_in_unresolvable_source_path_is_linted() {
    let index = index_with_base("f <- function() source(c(path))\nc <- identity\n");
    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert!(
        matches!(diagnostics[0], SemanticDiagnostic::AmbiguousCalleeResolution {
        ref name,
        reason: AmbiguityReason::LazyShadow { .. },
        ..
    } if name == "c")
    );
}

#[test]
fn test_c_lazily_shadowed_outside_effect_is_not_linted() {
    let index = index_with_base("f <- function() c(\"helpers.R\")\nc <- identity\n");
    assert_eq!(index.diagnostics(), []);
}

// --- Values of names ---
//
// Candidate files ensure a stale path resolves to the wrong file rather
// than going unnoticed because the file is missing.

/// Record sourced paths with all candidate files present and require each
/// recorded path to resolve.
fn sourced_paths(source: &str) -> Vec<String> {
    sourced_paths_with(source, TestImportsResolver::with_base())
}

/// `sourced_paths()` with a base resolver configured by the caller.
fn sourced_paths_with(source: &str, resolver: TestImportsResolver) -> Vec<String> {
    let index = build_with(source, with_candidate_files(resolver));
    recorded_source_paths(&index)
}

fn with_candidate_files(resolver: TestImportsResolver) -> TestImportsResolver {
    ["a.R", "b.R", "x.R", "y.R", "helpers.R", "set.R"]
        .into_iter()
        .fold(resolver, |resolver, path| resolver.with_source(path, &[]))
}

fn recorded_source_paths(index: &SemanticIndex) -> Vec<String> {
    index
        .semantic_calls()
        .iter()
        .filter_map(|call| match call.kind() {
            SemanticCallKind::Source { path, resolved } => {
                assert!(resolved.is_some());
                Some(path.clone())
            },
            SemanticCallKind::Attach { .. } => None,
        })
        .collect()
}

#[test]
fn test_value_source_reads_assigned_path() {
    assert_eq!(sourced_paths("a <- \"helpers.R\"\nsource(a)\n"), [
        "helpers.R"
    ]);
    assert_eq!(sourced_paths("\"helpers.R\" -> a\nsource(a)\n"), [
        "helpers.R"
    ]);
    assert_eq!(sourced_paths("a = \"helpers.R\"\nsource(a)\n"), [
        "helpers.R"
    ]);
}

#[test]
fn test_value_library_character_only_reads_assigned_package() {
    let index = index_with_base("p <- \"dplyr\"\nlibrary(p, character.only = TRUE)\n");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_value_c_of_assigned_path() {
    assert_eq!(sourced_paths("files <- c(\"a.R\")\nsource(files)\n"), [
        "a.R"
    ]);
    assert_eq!(sourced_paths("a <- \"a.R\"\nsource(c(a))\n"), ["a.R"]);
}

#[test]
fn test_value_c_of_coerced_assigned_paths() {
    // A known character vector still cannot name multiple files for `source()`.
    assert_eq!(
        sourced_paths("files <- c(1, \"a.R\")\nsource(files)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_identifier_copies_value() {
    assert_eq!(sourced_paths("a <- \"x.R\"\nb <- a\nsource(b)\n"), ["x.R"]);
    assert_eq!(sourced_paths("b <- a <- \"x.R\"\nsource(b)\n"), ["x.R"]);
}

#[test]
fn test_value_assign_reads_assigned_name() {
    let index = index_with_base("nm <- \"f\"\nassign(nm, 1)\n");
    let file = ScopeId::from(0);
    assert!(index
        .symbols(file)
        .get("f")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));
}

#[test]
fn test_value_source_local_reads_assigned_flag() {
    // An unknown `local` flag prevents recognition of the `source()` call.
    assert_eq!(
        sourced_paths("loc <- TRUE\nsource(\"a.R\", local = loc)\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("loc <- \"no\"\nsource(\"a.R\", local = loc)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_function_body_own_assignment() {
    assert_eq!(
        sourced_paths("f <- function() {\n  p <- \"x.R\"\n  source(p)\n}\n"),
        ["x.R"]
    );
}

#[test]
fn test_value_read_inside_argument() {
    assert_eq!(
        sourced_paths("p <- \"x.R\"\nsuppressMessages(source(p))\n"),
        ["x.R"]
    );
}

#[test]
fn test_value_decoded_escape() {
    let source = "p <- \"\\u0061.R\"\nsource(p)\n";
    assert_eq!(source.as_bytes()[6..12], *b"\\u0061");
    assert_eq!(sourced_paths(source), ["a.R"]);
}

#[test]
fn test_value_callee_resolves_at_assignment() {
    assert_eq!(
        sourced_paths("p <- c(\"a.R\")\nc <- function(...) NULL\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_branch_join_keeps_equal_values() {
    assert_eq!(
        sourced_paths("if (k) a <- \"x.R\" else a <- \"x.R\"\nsource(a)\n"),
        ["x.R"]
    );
}

#[test]
fn test_value_branch_join_drops_different_values() {
    assert_eq!(
        sourced_paths("if (k) a <- \"x.R\" else a <- \"y.R\"\nsource(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_branch_join_drops_one_sided_binding() {
    assert_eq!(
        sourced_paths("if (k) a <- \"x.R\"\nsource(a)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nif (k) a <- f()\nsource(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_not_inherited_by_function_body() {
    // The body runs later, when `a` may have been rebound.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nf <- function() source(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_not_inherited_by_deferred_body() {
    assert_eq!(
        sourced_paths("f <- function() {\n  p <- \"a.R\"\n  on.exit(source(p))\n}\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("f <- function() on.exit({\n  p <- \"a.R\"\n  source(p)\n})\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_complex_assignment_ends_value() {
    for target in ["p[1]", "p[[1]]", "p$x", "p@x", "names(p)", "names(p)[1]"] {
        let source = format!("p <- \"a.R\"\n{target} <- \"b.R\"\nsource(p)\n");
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }
}

#[test]
fn test_value_super_assignment_ends_value() {
    // At top level, `<<-` can overwrite the existing global binding.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\na <<- \"y.R\"\nsource(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_escaped_target_keeps_known_values() {
    // `"\x70"` binds `p`, which the scan can't tell from the undecoded target.
    let source = "p <- \"a.R\"\n\"\\x70\" <- \"b.R\"\nsource(p)\n";
    assert_eq!(source.as_bytes()[12..16], *b"\\x70");
    assert_eq!(sourced_paths(source), ["a.R"]);
}

#[test]
fn test_value_escaped_target_stores_no_value() {
    // `` `\x70` `` writes and reads `p`, so the last write is `b.R`.
    let source = "`\\x70` <- \"a.R\"\np <- \"b.R\"\nsource(`\\x70`)\n";
    assert_eq!(source.as_bytes()[1..5], *b"\\x70");
    assert_eq!(sourced_paths(source), Vec::<String>::new());

    // An escaped read finds no value even right after the escaped write.
    let source = "`\\x70` <- \"a.R\"\nsource(`\\x70`)\n";
    assert_eq!(sourced_paths(source), Vec::<String>::new());

    // Backtick names without escapes hold values.
    assert_eq!(sourced_paths("`p` <- \"a.R\"\nsource(`p`)\n"), ["a.R"]);
}

#[test]
fn test_value_unrecognized_complex_target_is_unknown_write() {
    // A user-defined `` `+<-` `` makes `p + 1 <- v` write `p`, and the scan
    // doesn't take `p` as the target's root.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\np + 1 <- \"b.R\"\nsource(p)\n"),
        ["a.R"]
    );
    // A recognized root ends only its own value.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nq[1] <- \"b.R\"\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_direct_assignment_call_ends_target_value() {
    assert_eq!(
        sourced_paths("p <- \"a.R\"\n`<-`(p, \"b.R\")\nsource(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\n`=`(p[1], \"b.R\")\nsource(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\n`<-`(q, \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_call_head_use_and_capture() {
    for (head, expected) in [
        ("quote", Some((UseKind::Function, 0..5))),
        (r#""quote""#, Some((UseKind::Function, 0..7))),
        (r#""\x71uote""#, Some((UseKind::Function, 0..10))),
        ("((quote))", Some((UseKind::Value, 2..7))),
        (r#"("quote")"#, None),
    ] {
        let index = index_with_base(&format!("{head}(y <- 1)"));
        let uses: Vec<_> = index
            .uses_of("quote")
            .into_iter()
            .map(|(_, _, site)| {
                (
                    site.kind(),
                    usize::from(site.range().start())..usize::from(site.range().end()),
                )
            })
            .collect();
        assert_eq!(uses, expected.as_slice());
        assert_eq!(
            index.symbols(ScopeId::from(0)).get("y").is_some(),
            expected.is_none()
        );
    }

    for (head, kind) in [
        ("(base::quote)", NamespaceAccessKind::Export),
        ("(base:::quote)", NamespaceAccessKind::Internal),
    ] {
        let index = index_with_base(&format!("quote <- identity; {head}(y <- 1)"));
        assert!(index.symbols(ScopeId::from(0)).get("y").is_none());
        assert!(index.uses_of("quote").is_empty());
        let [access] = index.namespace_accesses() else {
            panic!("Expected one access")
        };
        assert_eq!(
            (access.package(), access.symbol(), access.kind()),
            ("base", Some("quote"), kind)
        );
    }
}

#[test]
fn test_value_alternate_writer_spellings_write() {
    // R calls the function a string or a parenthesized name refers to.
    for call in [
        "\"assign\"(\"p\", \"b.R\")",
        "(assign)(\"p\", \"b.R\")",
        "((base::assign))(\"p\", \"b.R\")",
        "base::\"assign\"(\"p\", \"b.R\")",
        "\"<-\"(p, \"b.R\")",
        "(`<-`)(p, \"b.R\")",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }
    // The same spellings source.
    assert_eq!(sourced_paths("p <- \"a.R\"\n\"source\"(p)\n"), ["a.R"]);
    assert_eq!(sourced_paths("p <- \"a.R\"\n(base::source)(p)\n"), ["a.R"]);

    // Another name keeps its value.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\n\"assign\"(\"q\", \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_undecodable_callee_is_unknown_write() {
    // `` `\x3c-` `` is `<-` and `` `\x61ssign` `` is `assign`, which the
    // scan can't tell from the escaped spellings.
    for call in [
        "`\\x3c-`(p, \"b.R\")",
        "`\\x61ssign`(\"p\", \"b.R\")",
        "base::`\\x61ssign`(\"p\", \"b.R\")",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert!(source.contains(r"\x"));
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }
    // A plain call to an unannotated function writes only its own frame.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\ng(\"p\", \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_named_c_is_unknown() {
    assert_eq!(
        sourced_paths("p <- c(a = \"x.R\")\nsource(p)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_call_without_value_handler_is_unknown() {
    assert_eq!(
        sourced_paths("p <- paste0(\"R/\", f)\nsource(p)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_argument_assignment_establishes_no_value() {
    // `g()` may not force its argument, or may force it later.
    assert_eq!(
        sourced_paths("g(a <- \"y.R\")\nsource(a)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("k && (a <- \"y.R\")\nsource(a)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("a <- \"x.R\"\ng((a <- \"y.R\"))\nsource(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_parenthesized_statement_is_a_statement() {
    assert_eq!(sourced_paths("(a <- \"y.R\")\nsource(a)\n"), ["y.R"]);
    assert_eq!(
        sourced_paths("a <- \"x.R\"\n((a <- \"y.R\"))\nsource(a)\n"),
        ["y.R"]
    );
    // A chained assignment looks through the parentheses too.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nb <- (a <- \"y.R\")\nsource(a)\nsource(b)\n"),
        ["y.R", "y.R"]
    );
}

#[test]
fn test_value_loop_reads_no_value() {
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nfor (i in 1:2) {\n  source(a)\n  a <- \"y.R\"\n}\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nwhile (k) source(a)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_loop_establishes_no_value() {
    assert_eq!(
        sourced_paths("repeat {\n  p <- \"a.R\"\n  break\n  p <- \"b.R\"\n}\nsource(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nfor (i in 1:2) p <- \"b.R\"\nsource(p)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_lazily_shadowed_callee_establishes_no_value() {
    // `c` may be rebound before `f()` runs. Preserve the failed evaluation's
    // lookup until an effect reads `p`, and report its ambiguity only once.
    let source =
        "f <- function() {\n  p <- c(\"a.R\")\n  source(p)\n  source(p)\n}\nc <- identity\n";
    let index = build_with(
        source,
        TestImportsResolver::with_base().with_source("a.R", &[]),
    );
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::LazyShadow { .. },
        } => {
            assert_eq!(name, "c");
            let start = u32::from(call_range.start()) as usize;
            let end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[start..end], "c(\"a.R\")");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_value_lookups_not_recorded_without_a_read() {
    // No effect reads these local bindings, and they are not exported.
    let index = index_with_base("f <- function() {\n  p <- c(\"a.R\")\n  q <- p\n}\n");
    assert_eq!(index.callee_dependencies(), []);

    // A binding that ends without a constant exports none.
    let index = index_with_base("p <- c(\"a.R\")\np <- NA\n");
    assert_eq!(index.callee_dependencies(), []);
}

#[test]
fn test_value_constants_computed_through_imports_are_not_exported() {
    // A sourcing file may resolve `c()` differently, so only `r` has an
    // exported constant. No effect reads `p` or `q`, so their lookups create
    // no dependencies.
    let source = "p <- c(\"a.R\")\nq <- p\nr <- \"a.R\"\n";
    let index = index_with_base(source);
    assert_eq!(export_value(&index, "p"), None);
    assert_eq!(export_value(&index, "q"), None);
    assert_eq!(export_value(&index, "r"), Some(&path_value("a.R")));
    assert_eq!(callee_dependencies(&index, source), []);
}

#[test]
fn test_value_lookups_recorded_once_for_several_reads() {
    // `assign()` reads `p` without overwriting it. `source()` reads the same
    // binding before its unknown write invalidates the value.
    let source = "p <- c(\"a.R\")\nassign(p, 1)\nsource(p)\n";
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [
        ("c", "c(\"a.R\")", CalleeUsage::Value),
        ("source", "source(p)", CalleeUsage::Effects),
    ]);
}

#[test]
fn test_value_lookups_of_both_join_sides_recorded() {
    let source = "if (k) p <- c(\"a.R\") else p <- c(\"a.R\")\nsource(p)\n";
    assert_eq!(sourced_paths(source), ["a.R"]);
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [
        ("c", "c(\"a.R\")", CalleeUsage::Value),
        ("c", "c(\"a.R\")", CalleeUsage::Value),
        ("source", "source(p)", CalleeUsage::Effects),
    ]);
}

#[test]
fn test_value_lookups_survive_join_with_one_sided_rewrite() {
    // The arm that rewrites `p` leaves it without a value or lookups. `p`
    // stays bound on every path, loses its constant, and keeps the lookups
    // of the path that didn't rewrite it.
    let source = "p <- c(\"a.R\")\nif (k) p <- x\nsource(p)\n";
    assert_eq!(sourced_paths(source), Vec::<String>::new());
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [(
        "c",
        "c(\"a.R\")",
        CalleeUsage::Value
    )]);
}

#[test]
fn test_value_lookups_of_failed_evaluation_recorded_through_alias() {
    // A failed evaluation must retain the same lookup as `source(c(unknown))`.
    let source = "p <- c(unknown)\nq <- p\nsource(q)\n";
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [(
        "c",
        "c(unknown)",
        CalleeUsage::Value
    ),]);
}

#[test]
fn test_value_lookup_linked_to_walked_head() {
    // The walk links the `Value` dependency of the consulted `c("a.R")`
    // to the use of its head, as it adds the `Effects` dependency of
    // `source`.
    let source = "source(c(\"a.R\"))\n";
    let index = index_with_base(source);
    assert_eq!(linked_callee_dependencies(&index, source), [
        (
            "source",
            "source(c(\"a.R\"))",
            CalleeUsage::Effects,
            Some("source")
        ),
        ("c", "c(\"a.R\")", CalleeUsage::Value, Some("c")),
    ]);
}

// --- Where values are trusted ---

#[test]
fn test_value_local_body_continues_frame() {
    assert_eq!(
        sourced_paths("p <- \"x.R\"\nlocal({\n  q <- p\n  source(q)\n})\n"),
        ["x.R"]
    );
    assert_eq!(
        sourced_paths("local({\n  p <- \"x.R\"\n  source(p)\n})\n"),
        ["x.R"]
    );
}

#[test]
fn test_value_evalq_body_continues_frame() {
    // `evalq(expr)` runs in the current frame, so its writes outlive the
    // call, unlike those of `local()`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nevalq(p <- \"b.R\")\nsource(p)\n"),
        ["b.R"]
    );
    assert_eq!(
        sourced_paths("evalq(expr = {\n  p <- \"x.R\"\n  source(p)\n})\n"),
        ["x.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_eval_of_quote_continues_frame() {
    // `eval(quote(expr))` evaluates `expr` as `evalq(expr)` does.
    for call in [
        "eval(quote(p <- \"b.R\"))",
        "base::eval(expr = base::quote(p <- \"b.R\"))",
        "eval((quote(p <- \"b.R\")))",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert_eq!(sourced_paths(&source), ["b.R"]);
    }
    assert_eq!(
        sourced_paths("eval(quote({\n  p <- \"x.R\"\n  source(p)\n}))\n"),
        ["x.R"]
    );

    // `quote` may be `identity`, which writes `p` as an argument would.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) quote <- identity\neval(quote(p <- \"b.R\"))\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    // `eval` may be rebound to `identity` before `f()` runs, so R may or
    // may not write `p`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  eval(quote(p <- \"b.R\"))\n  source(p)\n}\neval <- identity\n"
        ),
        Vec::<String>::new()
    );
    // So may a conditional binding.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) eval <- identity\neval(quote(p <- \"b.R\"))\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    // A name the quoted code doesn't write keeps its value.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) eval <- identity\neval(quote(q <- \"b.R\"))\nbase::source(p)\n"
        ),
        ["a.R"]
    );
    // A writer in the quoted code may write any name.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) eval <- identity\neval(quote(assign(nm, \"b.R\")))\nbase::source(p)\n"
        ),
        ["a.R"]
    );
    // A local `eval` is a plain call, and `quote()` keeps its argument
    // from running.
    assert_eq!(
        sourced_paths(
            "eval <- function(x) NULL\np <- \"a.R\"\neval(quote(p <- \"b.R\"))\nsource(p)\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_inexact_argument_names_withhold_values() {
    for code in [
        // R matches `ex` to `expr` and `da` to `data` partially.
        "p <- \"a.R\"\nwith(list(p = \"b.R\"), ex = source(p))\n",
        "p <- \"a.R\"\nwith(da = list(p = \"b.R\"), source(p))\n",
    ] {
        assert_eq!(sourced_paths(code), Vec::<String>::new());
    }

    // R matches `env` to `envir` partially, so the block runs in the
    // caller's frame and sets `p`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(p <- \"b.R\", env = environment())\nsource(p)\n"),
        ["b.R"]
    );

    // R matches `loc` to `local` partially. At top level, the caller's frame
    // is the global environment, so the file is sourced there either way.
    assert_eq!(sourced_paths("source(\"a.R\", loc = TRUE)\n"), ["a.R"]);

    // Exact option names keep the call's effects and values.
    assert_eq!(sourced_paths("p <- \"a.R\"\nsource(p, echo = TRUE)\n"), [
        "a.R"
    ]);
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nassign(value = \"b.R\", x = \"q\")\nsource(p)\n"),
        ["a.R"]
    );
    // R matches `env` to `envir` partially. The environment `e` may be the
    // caller's frame, so the named target loses its value, as with `envir = e`.
    for envir in ["env", "envir"] {
        assert_eq!(
            sourced_paths(&format!(
                "p <- \"a.R\"\nassign(\"p\", \"b.R\", {envir} = e)\nsource(p)\n"
            )),
            Vec::<String>::new()
        );
    }
}

#[test]
fn test_value_pipe_placement() {
    // R evaluates `lhs |> f(args)` as `f(lhs, args)`. Oak can't place the
    // left side of `%>%`, so it withholds the values.
    for pipe in ["|>", "%>%"] {
        for code in [
            format!("p <- \"a.R\"\nlist(p = \"b.R\") {pipe} with(source(p))\n"),
            format!("x {pipe} source(\"a.R\")\n"),
        ] {
            assert_eq!(sourced_paths(&code), Vec::<String>::new());
        }
    }

    // With `%>%`, Oak can't tell which argument names the variable.
    // Treating `assign("b.R")` as the whole call would bind `b.R`.
    let index = index_with_base("\"p\" %>% assign(\"b.R\")");
    assert!(only_assign_def(&index).is_none());
    let index = index_with_base("\"p\" |> assign(\"b.R\")");
    assert!(only_assign_def(&index).is_some());
    assert_eq!(index.export("p").count(), 1);
    // Only with `|>` can Oak identify the write to `p` and discard
    // its earlier value. With `%>%`, `source(p)` still resolves to `a.R`.
    for (pipe, sourced) in [("|>", &[][..]), ("%>%", &["a.R"])] {
        assert_eq!(
            sourced_paths(&format!(
                "p <- \"a.R\"\n\"p\" {pipe} assign(\"b.R\")\nsource(p)\n"
            )),
            sourced
        );
    }
}

#[test]
fn test_value_pipe_attach() {
    // R evaluates `library("grid", pkg, character.only = TRUE)`, which
    // attaches grid, not the package `pkg` holds. Oak can't place the left
    // side of `%>%`, so that attach is dynamic.
    for (setup, call) in [
        (
            "pkg <- \"splines\"\n",
            "library(pkg, character.only = TRUE)",
        ),
        ("", "library(splines)"),
    ] {
        let index = index_with_base(&format!("{setup}\"grid\" |> {call}\n"));
        assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
            package: "grid".into(),
            region: AttachRegion::Unconditional,
        }]);
        assert!(!index.has_dynamic_attach());

        let index = index_with_base(&format!("{setup}\"grid\" %>% {call}\n"));
        assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
        assert!(index.has_dynamic_attach());
    }

    // Without the pipe, the package is read from the call.
    let index = index_with_base("pkg <- \"splines\"\nlibrary(pkg, character.only = TRUE)\n");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "splines".into(),
        region: AttachRegion::Unconditional,
    }]);
    assert!(!index.has_dynamic_attach());
}

#[test]
fn test_value_supplied_environment_reads_no_value() {
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(.(base::source(p)), where = e)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\ndelayedAssign(\"x\", base::source(p), eval.env = e)\nx\n"),
        Vec::<String>::new()
    );

    // Holes evaluated in the caller's frame read its values.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(.(base::source(p)))\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_unknown_bquote_splice_may_write() {
    // `splice = flag` may splice, so the `..()` hole may write `p`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(..(p <- \"b.R\"), splice = flag)\nsource(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nbquote(..(p <- \"b.R\"), splice = FALSE)\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_local_writes_end_outer_value() {
    // Plain assignments in a `local()` body write its own frame, which ends
    // with it, so the outer value survives.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(if (k) p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
    // `assign(inherits = TRUE)` writes the outer `p`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nlocal(assign(\"p\", \"b.R\", inherits = TRUE))\nsource(p)\n"),
        Vec::<String>::new()
    );
}

/// Record sourced paths with `set.R` configured to report exported `names`,
/// other possible `writes`, and exported `constants`.
fn sourced_paths_with_set(
    source: &str,
    names: &[&str],
    writes: ExportWrites,
    constants: &[(&str, Value)],
) -> Vec<String> {
    let resolver = with_candidate_files(TestImportsResolver::with_base())
        .with_source_report("set.R", names, writes, constants);
    recorded_source_paths(&build_with(source, resolver))
}

fn writes_of(kinds: WriteKinds, targets: NameSet) -> ExportWrites {
    let mut writes = ExportWrites::default();
    writes.add_targets(kinds, targets);
    writes
}

fn modifying(names: &[&str]) -> ExportWrites {
    writes_of(WriteKinds::NON_EXPORTED, names.iter().copied().collect())
}

fn super_assigning(names: &[&str]) -> ExportWrites {
    writes_of(WriteKinds::SUPER, names.iter().copied().collect())
}

fn vetoing(names: &[&str]) -> ExportWrites {
    writes_of(WriteKinds::LAZY, names.iter().copied().collect())
}

/// The constant `index` exports for `name`, which these tests expect not to
/// require a global frame.
fn export_value<'index>(index: &'index SemanticIndex, name: &str) -> Option<&'index Value> {
    let constant = index.export_values().get(name)?;
    assert!(!constant.requires_global_frame);
    Some(constant.indexed())
}

fn path_value(path: &str) -> Value {
    character_value(&[Some(path)])
}

fn character_value(elements: &[Option<&str>]) -> Value {
    Value::Character(
        elements
            .iter()
            .map(|element| element.map(str::to_string))
            .collect(),
    )
}

fn logical_value(elements: &[Option<bool>]) -> Value {
    Value::Logical(elements.to_vec())
}

fn integer_value(elements: &[Option<i32>]) -> Value {
    Value::Integer(elements.to_vec())
}

fn double_value(elements: &[Option<f64>]) -> Value {
    Value::Double(
        elements
            .iter()
            .map(|element| element.map(Double::new))
            .collect(),
    )
}

fn modified_names(index: &SemanticIndex) -> Vec<&str> {
    let mut names: Vec<&str> = index
        .export_writes()
        .targets()
        .filter(|(_, kinds)| kinds.contains(WriteKinds::NON_EXPORTED))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

#[test]
fn test_sourced_report_na_and_number_constants() {
    // Qualified calls such as `base::c()` do not depend on imports, so their
    // known results can be exported to sourcing files.
    let source = "\
na <- NA
na_chr <- base::c(\"a\", NA)
int <- 1L
dbl <- base::c(1, 2)
neg <- -1
coerced <- base::c(TRUE, 2L)
chr <- base::c(1L, \"a\")
inexact <- base::c(0.1, \"a\")
";
    let index = index_with_base(source);
    let value = |name: &str| export_value(&index, name);
    assert_eq!(value("na"), Some(&logical_value(&[None])));
    assert_eq!(value("na_chr"), Some(&character_value(&[Some("a"), None])));
    assert_eq!(value("int"), Some(&integer_value(&[Some(1)])));
    assert_eq!(value("dbl"), Some(&double_value(&[Some(1.0), Some(2.0)])));
    assert_eq!(value("neg"), Some(&double_value(&[Some(-1.0)])));
    assert_eq!(value("coerced"), Some(&integer_value(&[Some(1), Some(2)])));
    assert_eq!(
        value("chr"),
        Some(&character_value(&[Some("1"), Some("a")]))
    );
    assert_eq!(value("inexact"), None);
}

#[test]
fn test_sourced_report_constants() {
    let index = index_with_base("data_file <- \"x.R\"\nlocal <- TRUE\nnothing <- NULL\n");
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));
    assert_eq!(
        export_value(&index, "local"),
        Some(&logical_value(&[Some(true)]))
    );
    assert_eq!(export_value(&index, "nothing"), Some(&Value::Null));
    assert!(!index.export_writes().has_dynamic_exports());

    let index = index_with_base("if (k) data_file <- \"x.R\"\n");
    assert_eq!(export_value(&index, "data_file"), None);
    // Bound on every path with different values.
    let index = index_with_base("if (k) data_file <- \"x.R\" else data_file <- \"y.R\"\n");
    assert_eq!(export_value(&index, "data_file"), None);
    // Bound on every path with the same value.
    let index = index_with_base("if (k) data_file <- \"x.R\" else data_file <- \"x.R\"\n");
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));
    // Rebound without a constant.
    let index = index_with_base("data_file <- \"x.R\"\ndata_file <- read()\n");
    assert_eq!(export_value(&index, "data_file"), None);
    // A function-local binding isn't exported.
    let index = index_with_base("f <- function() data_file <- \"x.R\"\n");
    assert_eq!(export_value(&index, "data_file"), None);
}

#[test]
fn test_sourced_report_super_assignment_targets() {
    // A closure may reassign `data_file` after the file ends.
    let index = index_with_base("data_file <- \"x.R\"\nset <- function() data_file <<- \"y.R\"\n");
    assert_eq!(export_value(&index, "data_file"), None);
    assert!(index
        .export_writes()
        .kinds("data_file")
        .contains(WriteKinds::SUPER));
    assert!(!index
        .export_writes()
        .kinds("set")
        .contains(WriteKinds::SUPER));
    assert!(!index.export_writes().has_dynamic_exports());

    // A target the scan can't decode may be any name.
    let index = index_with_base("data_file <- \"x.R\"\nset <- function() `\\x70` <<- 1\n");
    assert!(index.export_writes().has_dynamic_exports());
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));
}

#[test]
fn test_sourced_report_modified_names() {
    // Replacement writes export names even when their values are unknown.
    // `tmp` stays in the frame of the `local()` body, so the file writes no
    // name without exporting it.
    let index = index_with_base("p[1] <- \"b.R\"\nlocal({\n  tmp <- 1\n})\nx <- 1\n");
    assert_eq!(modified_names(&index), Vec::<&str>::new());
    assert_eq!(index.export("p").count(), 1);
    assert_eq!(export_value(&index, "p"), None);
    assert!(!index.export_writes().has_dynamic_exports());
}

#[test]
fn test_sourced_report_dynamic_exports() {
    // `assign()` with a dynamic name may bind any name, but does not
    // invalidate any known export.
    let index = index_with_base("data_file <- \"x.R\"\nassign(nm, f)\n");
    assert!(index.export_writes().has_dynamic_exports());
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));

    // An unresolved `source()` may also bind any name.
    let index = index_with_base("data_file <- \"x.R\"\nsource(which_file)\n");
    assert!(index.export_writes().has_dynamic_exports());

    // An unidentified environment may be the current frame.
    let index = index_with_base("data_file <- \"x.R\"\nevalq(x <- 1, e)\n");
    assert!(index.export_writes().has_dynamic_exports());

    // A function body's unknown write runs in its own frame.
    let index = index_with_base("data_file <- \"x.R\"\nf <- function() assign(nm, 1)\n");
    assert!(!index.export_writes().has_dynamic_exports());
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));
}

#[test]
fn test_sourced_report_includes_sourced_files() {
    // `set.R`'s `<<-` targets and non-exported targets become this file's.
    let resolver = TestImportsResolver::with_base().with_source_report(
        "set.R",
        &["data_file"],
        {
            let mut writes = modifying(&["p"]);
            writes.add_targets(WriteKinds::SUPER, ["q"].into_iter().collect());
            writes
        },
        &[("data_file", path_value("x.R"))],
    );
    let index = build_with("source(\"set.R\")\n", resolver);
    assert_eq!(modified_names(&index), ["p", "q"]);
    assert!(index.export_writes().kinds("q").contains(WriteKinds::SUPER));
    assert!(!index.export_writes().kinds("p").contains(WriteKinds::SUPER));
    // `source()` writes `data_file` globally, so this file can re-export
    // the constant only with a global frame requirement.
    assert_eq!(
        index.export_values().get("data_file"),
        Some(&ExportFact::new(path_value("x.R"), true))
    );

    // A file sourced from a function body adds its `<<-` targets too.
    let resolver = TestImportsResolver::with_base().with_source_report(
        "set.R",
        &[],
        super_assigning(&["q"]),
        &[],
    );
    let index = build_with("f <- function() source(\"set.R\")\n", resolver);
    assert!(index.export_writes().kinds("q").contains(WriteKinds::SUPER));
    assert_eq!(modified_names(&index), Vec::<&str>::new());

    // A sourced file with dynamic exports makes this file's exports dynamic.
    let resolver = TestImportsResolver::with_base().with_source_report(
        "set.R",
        &[],
        ExportWrites::unknown(),
        &[],
    );
    let index = build_with("data_file <- \"x.R\"\nsource(\"set.R\")\n", resolver);
    assert!(index.export_writes().has_dynamic_exports());
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));
}

fn global_names(index: &SemanticIndex) -> Vec<&str> {
    let mut names: Vec<&str> = index
        .export_writes()
        .targets()
        .filter(|(_, kinds)| kinds.contains(WriteKinds::GLOBAL))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

fn global_resolver() -> TestImportsResolver {
    let mut writes = modifying(&["p"]);
    writes.add_targets(WriteKinds::GLOBAL, ["g"].into_iter().collect());
    TestImportsResolver::with_base().with_source_report("set.R", &["data_file"], writes, &[])
}

#[test]
fn test_sourced_report_global_writes_from_calls_that_select_it() {
    // Unlike `x <- 1`, these calls target the global environment even if
    // the file runs in a private frame. Qualifying `base::globalenv()`
    // keeps the destination independent of imports.
    let index = build_with(
        "x <- 1\nsource(\"set.R\")\nassign(\"q\", 1, envir = base::globalenv())\nlocal(assign(\"r\", 1, envir = base::globalenv()))\n",
        global_resolver(),
    );
    assert_eq!(global_names(&index), ["data_file", "g", "p", "q", "r"]);
    assert!(!index
        .export_writes()
        .incomplete()
        .contains(WriteKinds::GLOBAL));

    // `data_file` has a new export value but still counts as a global write.
    let index = build_with(
        "source(\"set.R\")\ndata_file <- \"x.R\"\n",
        global_resolver(),
    );
    assert_eq!(global_names(&index), ["data_file", "g", "p"]);
    assert_eq!(export_value(&index, "data_file"), Some(&path_value("x.R")));

    // Defining `f` doesn't run the calls in its body.
    let index = build_with(
        "f <- function() {\n  source(\"set.R\")\n  assign(\"q\", 1, envir = globalenv())\n}\n",
        global_resolver(),
    );
    assert_eq!(global_names(&index), Vec::<&str>::new());
}

#[test]
fn test_sourced_report_forwards_global_writes_of_local_sources() {
    // Sourcing into the caller's frame forwards only the names the sourced
    // file itself writes to the global environment.
    for source in [
        "source(\"set.R\", local = TRUE)\n",
        "local(source(\"set.R\", local = TRUE))\n",
    ] {
        let index = build_with(source, global_resolver());
        assert_eq!(global_names(&index), ["g"]);
    }
}

#[test]
fn test_sourced_report_global_writes_are_incomplete_independently() {
    // A global write the scan can't name leaves the named ones in place.
    let index = build_with(
        "assign(\"q\", 1, envir = globalenv())\nassign(nm, 1, envir = globalenv())\n",
        global_resolver(),
    );
    assert_eq!(global_names(&index), ["q"]);
    assert!(index
        .export_writes()
        .incomplete()
        .contains(WriteKinds::GLOBAL));

    // Even with `local = TRUE`, an unresolved file may itself write globally.
    let index = build_with("source(which_file, local = TRUE)\n", global_resolver());
    assert!(index
        .export_writes()
        .incomplete()
        .contains(WriteKinds::GLOBAL));

    // An unknown name alone doesn't make `assign()` select the global
    // environment.
    let index = build_with("assign(nm, 1)\n", global_resolver());
    assert!(index.export_writes().has_dynamic_exports());
    assert!(!index
        .export_writes()
        .incomplete()
        .contains(WriteKinds::GLOBAL));
}

#[test]
fn test_value_global_writes_of_a_local_source_end_values() {
    // A file sourced into a function's frame writes `g` to the global
    // environment, and the report doesn't say whether it also writes `g`
    // in its own frame. Its other exports keep their values.
    let resolver = || {
        let mut writes = ExportWrites::default();
        writes.add_targets(WriteKinds::GLOBAL, ["g"].into_iter().collect());
        with_candidate_files(TestImportsResolver::with_base()).with_source_report(
            "set.R",
            &["g", "data_file"],
            writes,
            &[("g", path_value("a.R")), ("data_file", path_value("b.R"))],
        )
    };
    let index = build_with(
        "f <- function() {\n  source(\"set.R\", local = TRUE)\n  source(g)\n  source(data_file)\n}\n",
        resolver(),
    );
    assert_eq!(recorded_source_paths(&index), ["set.R", "b.R"]);

    // A later local assignment establishes a new exact path for `g`.
    let index = build_with(
        "f <- function() {\n  source(\"set.R\", local = TRUE)\n  g <- \"x.R\"\n  source(g)\n}\n",
        resolver(),
    );
    assert_eq!(recorded_source_paths(&index), ["set.R", "x.R"]);

    // With both writes in the global environment, the exported value of
    // `g` is the one the script reads.
    let index = build_with("source(\"set.R\")\nsource(g)\n", resolver());
    assert_eq!(recorded_source_paths(&index), ["set.R", "a.R"]);
}

#[test]
fn test_value_source_ends_values_of_the_names_it_writes() {
    let source = "p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n";
    // A file that writes neither `p` nor unknown names leaves its value.
    assert_eq!(
        sourced_paths_with_set(source, &["q"], modifying(&["r"]), &[]),
        ["set.R", "a.R"]
    );
    // `p[1] <- "b.R"` in `set.R` modifies `p` without exporting it.
    assert_eq!(
        sourced_paths_with_set(source, &[], modifying(&["p"]), &[]),
        ["set.R"]
    );
    // An export without a constant.
    assert_eq!(
        sourced_paths_with_set(source, &["p"], ExportWrites::default(), &[]),
        ["set.R"]
    );
    // A sourced file can overwrite the outer `p` from inside `local()`.
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nlocal(source(\"set.R\"))\nsource(p)\n",
            &[],
            modifying(&["p"]),
            &[]
        ),
        ["set.R"]
    );
    // An unknown source path can also overwrite `p`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nlocal({\n  source(which_file, local = TRUE)\n  source(p)\n})\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_source_with_dynamic_exports_is_an_unknown_write() {
    // `set.R` runs `assign(nm, f)`, which may rebind `c`.
    let source = "source(\"set.R\")\np <- c(\"a.R\")\nsource(p)\n";
    assert_eq!(
        sourced_paths_with_set(source, &[], ExportWrites::unknown(), &[]),
        ["set.R", "a.R"]
    );
    assert_eq!(
        sourced_paths_with_set(source, &[], ExportWrites::default(), &[]),
        ["set.R", "a.R"]
    );

    // Unknown targets do not invalidate existing values or reported constants.
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n",
            &[],
            ExportWrites::unknown(),
            &[]
        ),
        ["set.R", "a.R"]
    );
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\nsource(p)\n",
            &["p"],
            ExportWrites::unknown(),
            &[("p", path_value("a.R"))]
        ),
        ["set.R", "a.R"]
    );

    // A `<<-` target the sourced file can't decode may be any name.
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n",
            &[],
            writes_of(WriteKinds::SUPER, NameSet::incomplete()),
            &[]
        ),
        ["set.R", "a.R"]
    );
}

#[test]
fn test_value_source_vetoes_delayed_write_targets() {
    // `set.R` runs `delayedAssign("x", p <- "b.R")`. Forcing `x` in this
    // frame writes `p` after the plain assignment, so R sources `b.R`.
    let source = "source(\"set.R\")\np <- \"a.R\"\nx\nsource(p)\n";
    assert_eq!(
        sourced_paths_with_set(source, &["x"], vetoing(&["p"]), &[]),
        ["set.R"]
    );
    assert_eq!(
        sourced_paths_with_set(source, &["x"], vetoing(&["q"]), &[]),
        ["set.R", "a.R"]
    );
    // `x` may be forced right after `source()`.
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nsource(\"set.R\")\nx\nsource(p)\n",
            &["x"],
            vetoing(&["p"]),
            &[]
        ),
        ["set.R"]
    );
    // From `local()`, `x` and its write land in the global environment,
    // where a later top-level read forces it.
    assert_eq!(
        sourced_paths_with_set(
            "local(source(\"set.R\"))\np <- \"a.R\"\nx\nsource(p)\n",
            &["x"],
            vetoing(&["p"]),
            &[]
        ),
        ["set.R"]
    );
}

#[test]
fn test_sourced_report_vetoed_names() {
    let index = index_with_base("delayedAssign(\"x\", p <- \"b.R\")\np <- \"a.R\"\n");
    assert!(index.export_writes().kinds("p").contains(WriteKinds::LAZY));
    assert!(!index.export_writes().kinds("x").contains(WriteKinds::LAZY));
    assert_eq!(export_value(&index, "p"), None);
    assert!(!index.export_writes().has_dynamic_exports());

    // A delayed write in a function body runs in the function's frame.
    let index = index_with_base("f <- function() delayedAssign(\"x\", p <- \"b.R\")\n");
    assert!(!index.export_writes().kinds("p").contains(WriteKinds::LAZY));
}

#[test]
fn test_sourced_report_write_targets_computed_through_imports() {
    // A sourcing file that defines `c <- function(...) "p"` makes the
    // `assign()` write `p`, so the report counts an unknown write.
    let source = "p <- \"a.R\"\nnm <- c(\"q\")\nassign(nm, \"b.R\")\n";
    let index = index_with_base(source);
    assert!(index.export_writes().has_dynamic_exports());
    assert_eq!(export_value(&index, "p"), None);
    // Standalone, `c()` is base's and `p` keeps its value.
    assert_eq!(sourced_paths(&format!("{source}source(p)\n")), ["a.R"]);

    let index = index_with_base("p <- \"a.R\"\nsource(c(\"set.R\"))\n");
    assert!(index.export_writes().has_dynamic_exports());

    // A literal target, or a lookup in a function body, keeps the report.
    let index = index_with_base("p <- \"a.R\"\nassign(\"q\", \"b.R\")\n");
    assert!(!index.export_writes().has_dynamic_exports());
    let index = index_with_base("p <- \"a.R\"\nf <- function() assign(c(\"q\"), 1)\n");
    assert!(!index.export_writes().has_dynamic_exports());
}

#[test]
fn test_value_source_establishes_exported_constants() {
    let source = "source(\"set.R\")\nsource(data_file)\n";
    let constants = [("data_file", path_value("x.R"))];
    assert_eq!(
        sourced_paths_with_set(source, &["data_file"], ExportWrites::default(), &constants),
        ["set.R", "x.R"]
    );
    // An export the file doesn't report a constant for.
    assert_eq!(
        sourced_paths_with_set(source, &["data_file"], ExportWrites::default(), &[]),
        ["set.R"]
    );
    // A later assignment replaces the constant.
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\ndata_file <- \"a.R\"\nsource(data_file)\n",
            &["data_file"],
            ExportWrites::default(),
            &constants
        ),
        ["set.R", "a.R"]
    );
    // A `source()` in an argument can't establish values.
    assert_eq!(
        sourced_paths_with_set(
            "suppressMessages(source(\"set.R\"))\nsource(data_file)\n",
            &["data_file"],
            ExportWrites::default(),
            &constants
        ),
        ["set.R"]
    );
    // Forcing the earlier argument could overwrite the imported `data_file`.
    assert_eq!(
        sourced_paths_with_set(
            "ignore(data_file <- \"b.R\")\nsource(\"set.R\")\nsource(data_file)\n",
            &["data_file"],
            ExportWrites::default(),
            &constants
        ),
        ["set.R"]
    );
}

#[test]
fn test_value_global_source_from_a_child_frame_establishes_no_constant() {
    // `set.R` assigns `p <- "b.R"`. A global `source()` writes that `p` in
    // the global environment, so the child frame's `p` stays `"a.R"` in R.
    let set_p = |source: &str| {
        sourced_paths_with_set(source, &["p"], ExportWrites::default(), &[(
            "p",
            path_value("b.R"),
        )])
    };
    assert_eq!(
        set_p("f <- function() {\n  p <- \"a.R\"\n  source(\"set.R\")\n  source(p)\n}\n"),
        ["set.R"]
    );
    assert_eq!(
        set_p(
            "f <- function() {\n  p <- \"a.R\"\n  source(\"set.R\", local = FALSE)\n  source(p)\n}\n"
        ),
        ["set.R"]
    );
    assert_eq!(
        set_p("local({\n  p <- \"a.R\"\n  source(\"set.R\")\n  source(p)\n})\n"),
        ["set.R"]
    );

    // `local = TRUE` runs `set.R` in the child frame.
    assert_eq!(
        set_p(
            "f <- function() {\n  p <- \"a.R\"\n  source(\"set.R\", local = TRUE)\n  source(p)\n}\n"
        ),
        ["set.R", "b.R"]
    );
    // At the top level, the global environment is the current frame.
    assert_eq!(set_p("p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n"), [
        "set.R", "b.R"
    ]);
}

#[test]
fn test_value_source_through_an_uncertain_callee_establishes_no_constant() {
    let constants = [("p", path_value("b.R"))];
    let paths = |code| sourced_paths_with_set(code, &["p"], ExportWrites::default(), &constants);
    // The destination is the caller in both cases. Only the known callee
    // establishes the constant; the possible source is still recorded.
    assert_eq!(
        paths(r#"source("set.R", local = TRUE); base::source(p)"#),
        ["set.R", "b.R"]
    );
    assert_eq!(
        paths(
            r#"if (flag) source <- function(...) NULL; source("set.R", local = TRUE); base::source(p)"#
        ),
        ["set.R"]
    );
    // What the target modifies still loses its value.
    assert_eq!(
        sourced_paths_with_set(
            "q <- \"a.R\"\nif (flag) source <- function(...) NULL\nsource(\"set.R\")\nbase::source(q)\n",
            &[],
            modifying(&["q"]),
            &[]
        ),
        ["set.R"]
    );
}

#[test]
fn test_source_environment_default_requires_an_omitted_argument() {
    let build = |code| build_with(code, with_candidate_files(TestImportsResolver::with_base()));
    let omitted = build(r#"source("set.R")"#);
    assert_eq!(recorded_source_paths(&omitted), ["set.R"]);
    assert!(!omitted.has_dynamic_source());
    let unknown = build(r#"source("set.R", local = flag)"#);
    assert!(recorded_source_paths(&unknown).is_empty());
    assert!(unknown.has_dynamic_source());
}

#[test]
fn test_value_tar_source_defaults_to_global_unless_an_environment_is_supplied() {
    let resolver = || {
        with_candidate_files(TestImportsResolver::with_attached(&["targets"])).with_source_report(
            "set.R",
            &["p"],
            ExportWrites::default(),
            &[("p", path_value("b.R"))],
        )
    };
    let index = build_with(
        "p <- \"a.R\"\ntar_source(\"set.R\", envir = e)\nsource(p)\n",
        resolver(),
    );
    assert_eq!(recorded_source_paths(&index), ["a.R"]);
    assert!(index.has_dynamic_source());

    let index = build_with(
        "f <- function() {\n  p <- \"a.R\"\n  tar_source(\"set.R\")\n  source(p)\n}\n",
        resolver(),
    );
    // A global source can't establish `b.R` in the function's frame.
    assert_eq!(recorded_source_paths(&index), ["set.R"]);

    let index = build_with("tar_source(\"set.R\")\nsource(p)\n", resolver());
    assert_eq!(recorded_source_paths(&index), ["set.R", "b.R"]);
}

#[test]
fn test_value_source_vetoes_super_assignment_targets() {
    // A closure of `set.R` may assign `p` with `<<-` whenever it's called,
    // so `p` holds no value for the rest of the file.
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\np <- \"a.R\"\nsource(p)\n",
            &["f"],
            super_assigning(&["p"]),
            &[]
        ),
        ["set.R"]
    );
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n",
            &["f"],
            super_assigning(&["p"]),
            &[]
        ),
        ["set.R"]
    );
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\np <- \"a.R\"\nsource(p)\n",
            &["f"],
            super_assigning(&["q"]),
            &[]
        ),
        ["set.R", "a.R"]
    );
    // A closure may rebind `c`, so the call has no value.
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\nsource(c(\"a.R\"))\n",
            &["f"],
            super_assigning(&["c"]),
            &[]
        ),
        ["set.R"]
    );
    // Function bodies scanned later see the target too.
    assert_eq!(
        sourced_paths_with_set(
            "source(\"set.R\")\ng <- function() {\n  p <- \"a.R\"\n  source(p)\n}\n",
            &["f"],
            super_assigning(&["p"]),
            &[]
        ),
        ["set.R"]
    );
}

#[test]
fn test_value_source_dir_combines_each_file_report() {
    // Files run in load order. The second file establishes a constant after
    // the first file's unknown write. A write to `p` in the third invalidates it.
    let resolver = |third: ExportWrites| {
        let unknown_write = writes_of(WriteKinds::NON_EXPORTED, NameSet::incomplete());
        with_candidate_files(TestImportsResolver::with_base()).with_source_dir_reports(
            "R",
            DirWalk::Shallow,
            vec![
                source_report("R/a.R", &[], unknown_write, &[]),
                source_report("R/b.R", &["p"], ExportWrites::default(), &[(
                    "p",
                    path_value("x.R"),
                )]),
                source_report("R/c.R", &[], third, &[]),
            ],
        )
    };
    let source = "sourceDir(\"R\")\nsource(p)\n";
    assert_eq!(
        recorded_source_paths(&build_with(source, resolver(ExportWrites::default()))),
        ["R", "R", "R", "x.R"]
    );
    assert_eq!(
        recorded_source_paths(&build_with(source, resolver(modifying(&["p"])))),
        ["R", "R", "R"]
    );
}

#[test]
fn test_value_resolved_source_keeps_callees_trusted() {
    // The sourced file's exports are recorded as bindings, so a resolved
    // `source()` doesn't make every callee uncertain.
    let source = "source(\"set.R\")\nsource(c(\"a.R\"))\n";
    let index = build_with(
        source,
        with_candidate_files(TestImportsResolver::with_base()),
    );
    assert_eq!(recorded_source_paths(&index), ["set.R", "a.R"]);
    assert!(!index.has_dynamic_source());

    let index = build_with(
        "source(\"set.R\")\nlibrary(c(\"dplyr\"), character.only = TRUE)\n",
        with_candidate_files(TestImportsResolver::with_base()),
    );
    assert!(!index.has_dynamic_attach());

    // A value established after the `source()` holds.
    assert_eq!(
        sourced_paths("source(\"set.R\")\np <- c(\"a.R\")\nsource(p)\n"),
        ["set.R", "a.R"]
    );

    // An exported `c` shadows base `c()`.
    let resolver = TestImportsResolver::with_base().with_source("defs.R", &["c"]);
    assert_eq!(
        sourced_paths_with("source(\"defs.R\")\nsource(c(\"a.R\"))\n", resolver),
        ["defs.R"]
    );
}

#[test]
fn test_value_unresolved_source_preserves_known_callees() {
    // The missing file may bind any name, including `c`.
    let index = build_with(
        "source(\"missing.R\")\nsource(c(\"a.R\"))\n",
        with_candidate_files(TestImportsResolver::with_base()),
    );
    assert!(!index.has_dynamic_source());
    let index = build_with(
        "source(which_file)\nsource(c(\"a.R\"))\n",
        with_candidate_files(TestImportsResolver::with_base()),
    );
    assert_eq!(recorded_source_paths(&index), ["a.R"]);
}

#[test]
fn test_value_unidentified_environment_reads_no_value() {
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nwith(list(p = \"b.R\"), source(p))\n"),
        Vec::<String>::new()
    );
    // `local()` cannot restore value reads forbidden by the enclosing mask.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nwith(list(p = \"b.R\"), local(source(p)))\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_unidentified_environment_invalidates_named_targets() {
    for call in [
        "evalq(p <- \"b.R\", e)",
        "evalq(p <- \"b.R\", envir = e)",
        "eval(quote(p <- \"b.R\"), e)",
        "base::eval(quote(p <- \"b.R\"), envir = e)",
        // `env` matches `envir` partially.
        "local(p <- \"b.R\", env = e)",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }
    // The caller's frame, written at the call, is identified.
    for call in [
        "local(p <- \"b.R\", envir = environment())",
        "eval(quote(p <- \"b.R\"), environment())",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert_eq!(sourced_paths(&source), ["b.R"]);
    }
    for call in ["with(d, q <- 1)", "within(d, q <- 1)"] {
        assert_eq!(sourced_paths(&format!("p <- 'a.R'\n{call}\nsource(p)")), [
            "a.R"
        ]);
    }
}

#[test]
fn test_value_forwarded_dots_body_is_untrusted() {
    assert_eq!(
        sourced_paths("f <- function(...) {\n  p <- \"a.R\"\n  local(...)\n  source(p)\n}\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_forwarded_dots_misplace_arguments() {
    // `f(x = "p")` makes `assign()` write `p`.
    let source = "f <- function(...) {\n  p <- \"a.R\"\n  assign(\"b.R\", ...)\n  base::source(p)\n}\nf(x = \"p\")\n";
    assert_eq!(sourced_paths(source), ["a.R"]);
    // The scan would otherwise bind a variable called `b.R`.
    assert!(only_assign_def(&index_with_base(source)).is_none());

    // `f(file = "b.R")` makes `p` the `local` argument.
    assert_eq!(
        sourced_paths("f <- function(...) {\n  p <- \"a.R\"\n  source(p, ...)\n}\n"),
        Vec::<String>::new()
    );
    // `f(data = list(p = "b.R"))` makes `source(p)` the body of `with()`,
    // evaluated in the data mask.
    assert_eq!(
        sourced_paths("f <- function(...) {\n  p <- \"a.R\"\n  with(source(p), ...)\n}\n"),
        Vec::<String>::new()
    );

    // `f(character.only = TRUE)` makes `splines` a variable.
    let index = index_with_base("f <- function(...) library(splines, ...)\n");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    assert!(index.has_dynamic_attach());

    // A plain call forwarding `...` writes only its own frame.
    assert_eq!(
        sourced_paths("f <- function(...) {\n  p <- \"a.R\"\n  g(...)\n  source(p)\n}\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_argument_write_vetoes_name_for_rest_of_frame() {
    // Braces do not let an argument establish values as a statement would.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nignore({p <- \"b.R\"})\nsource(p)\n"),
        Vec::<String>::new()
    );
    // `x` forces the promise after the plain assignment.
    assert_eq!(
        sourced_paths("delayedAssign(\"x\", p <- \"b.R\")\np <- \"a.R\"\nx\nsource(p)\n"),
        Vec::<String>::new()
    );
    // `evalq()` cannot enable value writes forbidden by the enclosing argument.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nignore(evalq(p <- \"b.R\"))\nsource(p)\n"),
        Vec::<String>::new()
    );
    // The veto outlives the branch that made it.
    assert_eq!(
        sourced_paths("if (k) g(p <- \"b.R\")\np <- \"a.R\"\nsource(p)\n"),
        Vec::<String>::new()
    );
    // Other names keep their values.
    assert_eq!(
        sourced_paths("g(q <- \"b.R\")\np <- \"a.R\"\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_unknown_write_in_argument_preserves_values() {
    assert_eq!(
        sourced_paths("g(assign(nm, \"b.R\"))\np <- \"a.R\"\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_unknown_assign_target_respects_argument_evaluation() {
    assert_eq!(
        sourced_paths("p <- 'a.R'\nassign(nm, base::quote(p <- 'b.R'))\nbase::source(p)"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- 'a.R'\nassign(nm, p <- 'b.R')\nbase::source(p)"),
        Vec::<String>::new()
    );
}

#[test]
fn test_unknown_targets_preserve_bindings_but_report_incomplete_writes() {
    for effect in ["source(which_file)", "assign(nm, replacement)"] {
        let source = format!("p <- 'a.R'\n{effect}\nsource(c(p))");
        let index = build_with(
            &source,
            with_candidate_files(TestImportsResolver::with_base()),
        );
        assert_eq!(recorded_source_paths(&index), ["a.R"]);
        assert!(index.export_writes().has_dynamic_exports());
    }
}

#[test]
fn test_value_unplaced_assign_is_unknown_write() {
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nassign(nm, v, envir = e)\nsource(a)\n"),
        ["x.R"]
    );
    assert_eq!(sourced_paths("a <- \"x.R\"\nassign(nm, v)\nsource(a)\n"), [
        "x.R"
    ]);
    // Writes after the unknown one establish values again.
    assert_eq!(sourced_paths("assign(nm, v)\na <- \"x.R\"\nsource(a)\n"), [
        "x.R"
    ]);
}

#[test]
fn test_value_loop_assign_on_back_edge() {
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nfor (i in 1:2) {\n  source(p)\n  assign(\"p\", \"b.R\")\n}\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_for_sequence_scanned_before_variable() {
    // The sequence calls base `source()` before the loop variable shadows it.
    assert_eq!(sourced_paths("for (source in source(\"a.R\")) NULL\n"), [
        "a.R"
    ]);
}

#[test]
fn test_value_default_write_vetoes_name_in_body() {
    assert_eq!(
        sourced_paths("f <- function(x = (p <- \"b.R\")) {\n  p <- \"a.R\"\n  x\n  source(p)\n}\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths(
            "f <- function(nm, x = assign(nm, \"b.R\")) {\n  p <- \"a.R\"\n  x\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
    // Another name keeps its value.
    assert_eq!(
        sourced_paths("f <- function(x = (q <- \"b.R\")) {\n  p <- \"a.R\"\n  x\n  source(p)\n}\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_function_frame_ignores_caller_argument_vetoes() {
    // The veto on `p` concerns the file frame, where the promise could be
    // forced later. `f()` binds its own `p`.
    assert_eq!(
        sourced_paths(
            "g <- function(arg) NULL\ng(p <- \"b.R\")\nf <- function() {\n  p <- \"a.R\"\n  source(p)\n}\nf()\n"
        ),
        ["a.R"]
    );
    // An unknown target leaves callees in the body unchanged.
    assert_eq!(
        sourced_paths(
            "g(assign(nm, function(...) \"b.R\"))\nf <- function() {\n  p <- c(\"a.R\")\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
    // A conditional binding of the callee still makes it uncertain.
    assert_eq!(
        sourced_paths(
            "if (k) c <- function(...) \"b.R\"\nf <- function() {\n  p <- c(\"a.R\")\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
    // The file-wide `<<-` veto still applies.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  source(p)\n}\ng <- function() p <<- \"b.R\"\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_super_assignment_target_vetoed_file_wide() {
    assert_eq!(
        sourced_paths("a <- \"x.R\"\ng <- function() a <<- \"y.R\"\ng()\nsource(a)\n"),
        Vec::<String>::new()
    );
    // Defined after the read, and in the other direction.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nsource(a)\ng <- function() \"y.R\" ->> a\n"),
        Vec::<String>::new()
    );
    // A complex target vetoes its root.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nsource(a)\ng <- function() a$x <<- 1\n"),
        Vec::<String>::new()
    );
    // Inside a function body too.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  a <- \"x.R\"\n  g()\n  source(a)\n}\ng <- function() a <<- 1\n"
        ),
        Vec::<String>::new()
    );
    // Other names keep their values.
    assert_eq!(
        sourced_paths("a <- \"x.R\"\nsource(a)\ng <- function() b <<- 1\n"),
        ["x.R"]
    );
}

#[test]
fn test_value_super_assignment_target_decoded() {
    // `"\x61"` targets `a`.
    let source = "a <- \"x.R\"\nsource(a)\ng <- function() \"\\x61\" <<- 1\n";
    assert!(source.contains(r"\x61"));
    assert_eq!(sourced_paths(source), Vec::<String>::new());

    let source = "b <- \"x.R\"\nsource(b)\ng <- function() \"\\x61\" <<- 1\n";
    assert_eq!(sourced_paths(source), ["x.R"]);
}

#[test]
fn test_value_undecodable_super_assignment_target_preserves_values() {
    let source = "a <- \"x.R\"\nsource(a)\ng <- function() `\\x61` <<- 1\n";
    assert!(source.contains(r"\x61"));
    assert_eq!(sourced_paths(source), ["x.R"]);
}

#[test]
fn test_value_assign_inherits_target_vetoed_file_wide() {
    // R binds `p` in the nearest frame that has one, the file's.
    for call in [
        "assign(\"p\", \"b.R\", inherits = TRUE)",
        "base::assign(\"p\", \"b.R\", inherits = TRUE)",
        "\"assign\"(\"p\", \"b.R\", inherits = TRUE)",
        "assign(\"\\x70\", \"b.R\", inherits = TRUE)",
        // A value other than a literal `FALSE` may be `TRUE`.
        "assign(\"p\", \"b.R\", inherits = k)",
        "assign(\"p\", \"b.R\", inherits = T)",
    ] {
        let source = format!("p <- \"a.R\"\nf <- function() {call}\nf()\nsource(p)\n");
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }

    // Without `inherits`, `assign()` binds in its own frame.
    for call in [
        "assign(\"p\", \"b.R\")",
        "assign(\"p\", \"b.R\", inherits = FALSE)",
        "assign(\"q\", \"b.R\", inherits = TRUE)",
        "assign(nm, \"b.R\", inherits = TRUE)",
        "assign(\"q\", \"b.R\", inh = TRUE)",
    ] {
        let source = format!("p <- \"a.R\"\nf <- function() {call}\nf()\nsource(p)\n");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }
}

#[test]
fn test_value_super_assignment_call_target_vetoed_file_wide() {
    // `h()` is never called, and the read precedes its definition, so only
    // the collector can withhold the value.
    for call in [
        "`<<-`(p, \"b.R\")",
        "\"<<-\"(p, \"b.R\")",
        "base::`<<-`(p, \"b.R\")",
        "(`<<-`)(p, \"b.R\")",
        "(base::\"<<-\")(p, \"b.R\")",
    ] {
        let source = format!("p <- \"a.R\"\nsource(p)\nh <- function() {call}\n");
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }
    // An escaped spelling may be `<<-` with any target.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nsource(p)\nh <- function() `\\x3c\\x3c-`(q, \"b.R\")\n"),
        ["a.R"]
    );
    // A complex target vetoes its root.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nsource(p)\nh <- function() `<<-`(p[1], \"b.R\")\n"),
        Vec::<String>::new()
    );
    // Other names keep their values.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nsource(p)\nh <- function() `<<-`(q, \"b.R\")\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nsource(p)\nh <- function() `<-`(p, \"b.R\")\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_repeated_self_concatenation() {
    // Each binding carries the lookups of every earlier `c()` call. Unioning
    // them must stay linear per assignment for this to finish quickly.
    let mut source = String::from("p <- \"a.R\"\n");
    for _ in 0..2000 {
        source.push_str("p <- c(p)\n");
    }
    source.push_str("source(p)\n");
    assert_eq!(sourced_paths(&source), ["a.R"]);
}

#[test]
fn test_value_conditionally_bound_callee_gives_no_value() {
    assert_eq!(
        sourced_paths("if (k) c <- function(...) \"b.R\"\np <- c(\"a.R\")\nsource(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("if (k) c <- function(...) \"b.R\"\nsource(c(\"a.R\"))\n"),
        Vec::<String>::new()
    );
    // Qualified calls aren't affected.
    assert_eq!(
        sourced_paths("if (k) c <- function(...) \"b.R\"\nsource(base::c(\"a.R\"))\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_callee_after_unknown_write_gives_no_value() {
    assert_eq!(
        sourced_paths(
            "assign(\"c\", function(...) \"b.R\", envir = environment())\np <- c(\"a.R\")\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    // An ancestor's unknown write may run before the body, even if it
    // follows the function definition.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- c(\"a.R\")\n  source(p)\n}\nassign(\"c\", function(...) \"b.R\", envir = environment())\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_super_assignment_target_callee_gives_no_value() {
    assert_eq!(
        sourced_paths("p <- c(\"a.R\")\nsource(p)\ng <- function() c <<- function(...) \"b.R\"\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_suppressing_handler_through_uncertain_callee_is_unknown_write() {
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) quote <- identity\nquote(p <- \"b.R\")\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nif (k) bquote <- identity\nbquote(p <- \"b.R\")\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    // A certain `quote()` skips the write.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nquote(p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_uncertain_default_vetoes_only_possible_writes() {
    for (expr, keeps_path) in [
        ("deparse(substitute(x))", true),
        ("quote(p <- 1)", false),
        ("quote(assign('q', 1))", true),
        ("quote(assign('p', 1))", false),
        ("quote(assign(nm, 1))", true),
        ("quote(eval(x))", true),
        ("quote(for (p in xs) NULL)", false),
        ("quote(lapply(xs, source))", true),
    ] {
        let code =
            format!("f <- function(x, label = {expr}) {{ p <- 'a.R'; label; base::source(p) }}");
        let expected = if keeps_path { vec!["a.R"] } else { vec![] };
        assert_eq!(sourced_paths(&code), expected, "{expr}");
    }
}

#[test]
fn test_value_eager_body_through_uncertain_callee_is_argument() {
    assert_eq!(
        sourced_paths("if (k) evalq <- function(x) NULL\nevalq(p <- \"b.R\")\nbase::source(p)\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_lazily_shadowed_suppressing_handler_is_unknown_write() {
    // `quote` may be rebound to `identity` before `f()` runs, so forcing its
    // argument may write `p`. The scan must account for this whether or not
    // the file contains a call to `f()`.
    for call in ["f()\n", ""] {
        let source = format!(
            "f <- function() {{\n  p <- \"a.R\"\n  quote(p <- \"b.R\")\n  base::source(p)\n}}\nquote <- identity\n{call}"
        );
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }

    // The ambiguity is still reported.
    let index = index_with_base(
        "f <- function() {\n  p <- \"a.R\"\n  quote(p <- \"b.R\")\n  base::source(p)\n}\nquote <- identity\n",
    );
    assert!(matches!(
        index.diagnostics(),
        [SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            reason: AmbiguityReason::LazyShadow { .. },
            ..
        }] if name == "quote"
    ));

    // Without the shadow, `quote()` skips the write.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  quote(p <- \"b.R\")\n  base::source(p)\n}\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_lazily_shadowed_value_callee_in_effect_argument_gives_no_value() {
    for call in ["f()\n", ""] {
        let source = format!(
            "f <- function() {{\n  p <- \"a.R\"\n  base::source(c(p))\n}}\nc <- function(...) \"b.R\"\n{call}"
        );
        assert_eq!(sourced_paths(&source), Vec::<String>::new());
    }

    // The ambiguity is still reported.
    let index = index_with_base(
        "f <- function() {\n  p <- \"a.R\"\n  base::source(c(p))\n}\nc <- function(...) \"b.R\"\n",
    );
    assert!(matches!(
        index.diagnostics(),
        [SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            reason: AmbiguityReason::LazyShadow { .. },
            ..
        }] if name == "c"
    ));

    assert_eq!(
        sourced_paths("f <- function() {\n  p <- \"a.R\"\n  base::source(c(p))\n}\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_writer_passed_as_function_value_is_unknown_write() {
    // The callee may call the writer, which may write `p`.
    for call in [
        "lapply(files, source)",
        "sapply(x, source)",
        "purrr::walk(files, source)",
        "lapply(files, base::source)",
        "lapply(files, (source))",
        "do.call(\"assign\", list(\"p\", \"b.R\"))",
        "do.call((\"assign\"), list(\"p\", \"b.R\"))",
        "do.call(source, list(\"x.R\"))",
        "Map(assign, nms, values)",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nbase::source(p)\n");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }

    // A function that writes no names leaves values.
    for call in [
        "lapply(x, print)",
        "do.call(\"paste\", list(\"a\", \"b\"))",
        "lapply(x, function(path) source(path))",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nbase::source(p)\n");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }

    // Outside `do.call()` and `match.fun()`, a string is data.
    for call in ["message(\"source\")", "print((\"assign\"))"] {
        let source = format!("p <- \"a.R\"\n{call}\nbase::source(p)\n");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nf <- match.fun(\"source\")\nbase::source(p)\n"),
        ["a.R"]
    );

    // A call whose handlers model the argument doesn't call it.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nassign(\"q\", source)\nbase::source(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_dropped_attach_binding_operator_ends_target_value() {
    // When `k` is true, magrittr's `%<>%` rebinds `p`.
    assert_eq!(
        sourced_paths(
            "if (k) library(magrittr)\np <- \"a.R\"\np %<>% sub(\"a\", \"b\", .)\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
    // A target without a root may be any name.
    assert_eq!(
        sourced_paths("if (k) library(magrittr)\np <- \"a.R\"\n(q + 1) %<>% f()\nsource(p)\n"),
        ["a.R"]
    );

    // Another target leaves `p`'s value.
    assert_eq!(
        sourced_paths("if (k) library(magrittr)\np <- \"a.R\"\nq %<>% f()\nsource(p)\n"),
        ["a.R"]
    );
    // Without magrittr, `%<>%` binds nothing.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\np %<>% sub(\"a\", \"b\", .)\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_dropped_attach_masking_value_callee_gives_no_value() {
    // When `k` is true, `maskc`'s `c()` masks base `c()`.
    let masking = || TestImportsResolver::with_base().with_exports("maskc", &["c"]);
    assert_eq!(
        sourced_paths_with(
            "if (k) library(maskc)\np <- c(\"a.R\")\nbase::source(p)\n",
            masking()
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths_with(
            "if (k) library(maskc)\nbase::source(c(\"a.R\"))\n",
            masking()
        ),
        Vec::<String>::new()
    );

    // When `k` is true, `tar_source()` sources files that may write `p`.
    assert_eq!(
        sourced_paths("if (k) library(targets)\np <- \"a.R\"\ntar_source(\"set.R\")\nsource(p)\n"),
        ["a.R"]
    );

    // A dropped attach that doesn't bind `c` leaves base `c()` certain.
    let other = TestImportsResolver::with_base().with_exports("maskc", &["d"]);
    assert_eq!(
        sourced_paths_with(
            "if (k) library(maskc)\np <- c(\"a.R\")\nbase::source(p)\n",
            other
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_locally_bound_annotated_callee_is_unknown_write() {
    // A binding made in an argument may not have happened, and R skips a
    // non-function binding in call position, so base `assign()` may run.
    assert_eq!(
        sourced_paths(
            "ignore <- function(x) NULL\nignore(assign <- identity)\np <- \"a.R\"\nassign(\"p\", \"b.R\")\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("assign <- FALSE\np <- \"a.R\"\nassign(\"p\", \"b.R\")\nbase::source(p)\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("assign <- FALSE\np <- \"a.R\"\nbase::source(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_suppressing_handler_in_repeated_region_is_unknown_write() {
    // The second iteration calls `identity()`, which writes `p`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nfor (i in 1:2) {\n  quote(p <- \"b.R\")\n  quote <- identity\n}\nbase::source(p)\n"
        ),
        Vec::<String>::new()
    );
    // `x` forces the default after the body rebinds `quote`.
    assert_eq!(
        sourced_paths(
            "f <- function(x = quote(p <- \"b.R\")) {\n  p <- \"a.R\"\n  quote <- identity\n  x\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );

    // Qualified calls aren't affected.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nfor (i in 1:2) base::quote(p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths(
            "f <- function(x = base::quote(p <- \"b.R\")) {\n  p <- \"a.R\"\n  x\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_local_function_call_writes_only_its_frame() {
    // The scan assumes unannotated functions write only their own frames.
    // It records `source("set.R")` in the body but does not apply its effects
    // at the call to `init()`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\ninit <- function() source(\"set.R\")\ninit()\nsource(p)\n"),
        ["set.R", "a.R"]
    );
    // An alias of `source()` is a call to a local binding, not a `source()`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nf <- source\nf(\"b.R\")\nsource(p)\n"),
        ["a.R"]
    );

    // A local function call doesn't make later callees uncertain, so `c()`
    // still gives a value. The control writes an unknown name instead.
    assert_eq!(
        sourced_paths("f <- function() NULL\nf()\np <- c(\"a.R\")\nsource(p)\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("assign(nm, NULL)\np <- c(\"a.R\")\nsource(p)\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_unannotated_frame_writer_writes_only_its_frame() {
    // The scan does not inspect parsed code or infer writes through
    // environment arguments. These calls leave `p`'s tracked value intact.
    for call in [
        "eval(parse(text = code))",
        "sys.source(\"set.R\", envir = environment())",
        "list2env(list(p = \"b.R\"), environment())",
        "identity(quote(p <- \"b.R\"))",
    ] {
        let source = format!("p <- \"a.R\"\n{call}\nsource(p)\n");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }
}

// --- Hooks ---
//
// A deferred body runs when its hook fires, after the owner's statements,
// and reads names as they are then.

#[test]
fn test_value_hook_writes_dont_reach_owner() {
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  on.exit(p <- \"b.R\")\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("local({\n  p <- \"a.R\"\n  on.exit(p <- \"b.R\")\n  source(p)\n})\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nrlang::on_load(p <- \"b.R\")\nsource(p)\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("local({\n  p <- \"a.R\"\n  rlang::on_load(p <- \"b.R\")\n  source(p)\n})\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_hook_writes_dont_reach_sibling_hooks() {
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit(p <- \"a.R\")\n  on.exit(source(p), add = TRUE)\n}\n"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("rlang::on_load(p <- \"a.R\")\nrlang::on_load(source(p))\n"),
        Vec::<String>::new()
    );
    // A hook's own statements run in order.
    assert_eq!(
        sourced_paths("rlang::on_load({\n  p <- \"a.R\"\n  source(p)\n})\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_hook_in_local_writes_before_local_returns() {
    // `on.exit()` fires when `local()` returns, and the sourced file can
    // write the outer `p`.
    assert_eq!(
        sourced_paths_with_set(
            "p <- \"a.R\"\nlocal(on.exit(source(\"set.R\")))\nsource(p)\n",
            &[],
            modifying(&["p"]),
            &[]
        ),
        ["set.R"]
    );
}

#[test]
fn test_value_hook_starts_with_owner_final_vetoes() {
    // Forcing `x` inside the hook writes `p` after the hook's own assignment.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit({\n    p <- \"a.R\"\n    x\n    source(p)\n  })\n  delayedAssign(\"x\", p <- \"b.R\")\n}\n"
        ),
        Vec::<String>::new()
    );
    // A veto on another name leaves the hook's value.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit({\n    p <- \"a.R\"\n    x\n    source(p)\n  })\n  delayedAssign(\"x\", q <- \"b.R\")\n}\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_sibling_hooks_make_callees_uncertain() {
    // `after = FALSE` runs the second hook first, rebinding `c`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit({\n    p <- c(\"a.R\")\n    source(p)\n  })\n  on.exit(c <- function(...) \"b.R\", add = TRUE, after = FALSE)\n}\n"
        ),
        Vec::<String>::new()
    );
    // A single hook keeps certain callees.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit({\n    p <- c(\"a.R\")\n    source(p)\n  })\n}\n"
        ),
        ["a.R"]
    );
    // Sibling hooks still establish plain values.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  on.exit({\n    p <- \"a.R\"\n    source(p)\n  })\n  on.exit(NULL, add = TRUE)\n}\n"
        ),
        ["a.R"]
    );
}

// --- Early returns ---
//
// `return()` leaves the nearest function or evaluated body. Its state joins
// the end of that body, and the code after the call doesn't run on that
// path. A script's top level is not a target.

#[test]
fn test_value_returned_path_does_not_reach_later_read() {
    // Even with no operand, `return()` keeps the write to `p` on the
    // returning path from reaching `source(p)`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  if (k) {\n    p <- \"b.R\"\n    return()\n  }\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
    // The operand's write happens before control leaves.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  if (k) return(p <- \"b.R\")\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_return_ignores_its_argument_tag() {
    // With one argument, R ignores its tag and returns from `evalq()`
    // before `p <- "x.R"`. With two, R raises an error before evaluating
    // either. An empty argument alone is an error when R evaluates it, not
    // the omitted operand of `return()`. Oak applies no early return to a
    // rejected call, so the scan still reaches `p <- "x.R"`.
    let code = |call: &str| {
        format!(
            "p <- \"a.R\"\nevalq({{\n  p <- \"b.R\"\n  {call}\n  p <- \"x.R\"\n}})\nsource(p)\n"
        )
    };
    for (call, expected) in [
        ("return(result = p)", "b.R"),
        ("return(\"label\" = p)", "b.R"),
        ("base::return(x = p)", "b.R"),
        ("return()", "b.R"),
        ("return(value = , p)", "x.R"),
        ("return(p, extra = 1)", "x.R"),
        ("return(result = )", "x.R"),
        ("return(, )", "x.R"),
    ] {
        assert_eq!(
            (call, sourced_paths(&code(call))),
            (call, vec![expected.to_string()])
        );
    }
}

#[test]
fn test_value_return_counts_written_dots_as_a_slot() {
    // R counts `...` as one slot and rejects the call before forcing
    // `source("b.R")`, even when the dots are empty. Oak doesn't model
    // the error as an exit, so it still indexes `source("a.R")`.
    assert_eq!(
        sourced_paths(
            "f <- function(...) {\n  return(..., source(\"b.R\"))\n  source(\"a.R\")\n}\n"
        ),
        ["a.R"]
    );
    // R evaluates the symbol `...` as the operand of a lone `return(...)`,
    // which is an error even when the dots hold one value. Oak keeps
    // `p <- "b.R"` reachable here too.
    assert_eq!(
        sourced_paths(
            "f <- function(...) {\n  p <- \"a.R\"\n  return(...)\n  p <- \"b.R\"\n  source(p)\n}\n"
        ),
        ["b.R"]
    );
}

#[test]
fn test_value_rebound_return_is_an_ordinary_call() {
    // The closure doesn't accept `params`, but Oak treats the call as
    // ordinary and keeps the following assignment reachable.
    assert_eq!(
        sourced_paths(
            "return <- function(value) value\np <- \"a.R\"\nevalq({\n  p <- \"b.R\"\n  return(params = p)\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        ["x.R"]
    );
}

#[test]
fn test_value_return_leaves_loop_and_target() {
    // `return()` leaves `evalq()` with `p` set to `b.R`. Only `break`
    // reaches `p <- "x.R"`, so neither path is certain.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  repeat {\n    if (k) {\n      p <- \"b.R\"\n      return(NULL)\n    }\n    break\n  }\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
    // Without the `return()`, only `x.R` reaches `source(p)`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  repeat {\n    if (k) {\n      p <- \"b.R\"\n    }\n    break\n  }\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        ["x.R"]
    );
}

#[test]
fn test_value_evaluated_body_catches_return() {
    // `return()` skips `p <- "x.R"` but not the `source(p)` after `evalq()`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  p <- \"b.R\"\n  return(NULL)\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        ["b.R"]
    );
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    return(NULL)\n    p <- \"x.R\"\n  })\n  source(p)\n}\n"
        ),
        ["b.R"]
    );
    // The code after the block runs whether or not the block returned.
    assert_eq!(
        sourced_paths("f <- function() {\n  local(return(1))\n  p <- \"a.R\"\n  source(p)\n}\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  if (k) return(NULL)\n  p <- \"b.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_bquote_hole_catches_its_return() {
    // `bquote()` evaluates each hole with `eval()`, which catches the
    // `return()`, so `p <- "b.R"` still runs after the call.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  bquote(.(return(1)))\n  p <- \"b.R\"\n})\nsource(p)\n"
        ),
        ["b.R"]
    );
    // R returns 2 from `function() { bquote(.(return(1))); 2 }`. The body
    // continues after the call.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  bquote(.(return(1)))\n  p <- \"b.R\"\n  source(p)\n}\n"
        ),
        ["b.R"]
    );
    // A return in one hole leaves the next hole live, with or without
    // splicing.
    for call in [
        "bquote(.(return(1)) + .(p <- \"b.R\"))",
        "bquote(list(..(return(list(1, 2))), .(p <- \"b.R\")), splice = TRUE)",
        "bquote(list(..(return(list(1, 2))), ..(p <- \"b.R\")), splice = TRUE)",
    ] {
        assert_eq!(
            (
                call,
                sourced_paths(&format!(
                    "f <- function() {{\n  p <- \"a.R\"\n  {call}\n  source(p)\n}}\n"
                ))
            ),
            (call, vec![String::from("b.R")])
        );
    }
    // With an unknown `splice`, the second hole may be skipped, whether or
    // not the first returns.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  bquote(list(..(return(1)), ..(p <- \"b.R\")), splice = s)\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_return_in_possible_argument() {
    // Only the path where `g()` never forces its argument reaches `source(p)`.
    assert_eq!(
        sourced_paths("f <- function() {\n  p <- \"a.R\"\n  g(return(2))\n  source(p)\n}\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  g({\n    p <- \"b.R\"\n    return(NULL)\n  })\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
    // Even though the `if` can fall through to `p <- "b.R"`, its other
    // arm returns. Oak must keep `a.R` for the path where `h()` never
    // forces the argument.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  g(h({\n    if (k) return(NULL)\n    p <- \"b.R\"\n  }))\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_return_in_parameter_default() {
    // A default may never be forced, so neither a `return()` nor a `repeat`
    // in it makes the body unreachable.
    assert_eq!(
        sourced_paths("f <- function(x = return(1)) {\n  p <- \"a.R\"\n  source(p)\n}\n"),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths("f <- function(x = repeat NULL) {\n  p <- \"a.R\"\n  source(p)\n}\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_rebound_and_disputed_return() {
    // A local `return()` has no declaration, so it doesn't transfer control.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  return <- function(x) x\n  p <- \"a.R\"\n  return(NULL)\n  p <- \"b.R\"\n  source(p)\n}\n"
        ),
        ["b.R"]
    );
    // Only the call to `identity()` reaches `source(p)`, and that path
    // overwrites `p` with `b.R`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  if (k) return <- identity\n  p <- \"a.R\"\n  return(NULL)\n  p <- \"b.R\"\n  source(p)\n}\n"
        ),
        ["b.R"]
    );
    // The state at the disputed `return()` reaches the end of `evalq()`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  if (k) return <- identity\n  return(NULL)\n  p <- \"b.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_disputed_return_reports_shadow_only_with_a_target() {
    let source = "f <- function() {\n  if (k) return <- identity\n  return(NULL)\n}\n";
    let index = build_with(source, TestImportsResolver::with_base());
    let call = source.rfind("return(NULL)").map(|start| start..start + 12);
    let binding = source.find("return <-").map(|start| start..start + 6);
    assert_eq!(shadow_sites(&index).into_iter().next(), call.zip(binding));
    assert_eq!(shadow_sites(&index).len(), 1);

    // At the top level of a script, `return()` changes nothing either way.
    let index = build_with(
        "if (k) return <- identity\nreturn(NULL)\n",
        TestImportsResolver::with_base(),
    );
    assert_eq!(shadow_sites(&index), []);

    // `base::return(1, 2)` fails before it can exit the function, and
    // `base::return(result = )` fails when it evaluates the empty argument.
    // Resolving either call to `identity()` doesn't remove an early exit.
    for call in ["return(1, 2)", "return(result = )"] {
        let index = build_with(
            &format!("f <- function() {{\n  if (k) return <- identity\n  {call}\n}}\n"),
            TestImportsResolver::with_base(),
        );
        assert_eq!((call, shadow_sites(&index)), (call, vec![]));
    }
}

#[test]
fn test_return_reports_lazy_shadow_only_when_it_transfers() {
    let lazy_shadows = |source: &str| -> Vec<(String, String)> {
        let index = build_with(source, TestImportsResolver::with_base());
        index
            .diagnostics()
            .iter()
            .map(|diagnostic| {
                let SemanticDiagnostic::AmbiguousCalleeResolution {
                    call_range,
                    reason: AmbiguityReason::LazyShadow { overwrite_range },
                    ..
                } = diagnostic
                else {
                    panic!("Expected a lazy shadow: {diagnostic:?}")
                };
                (
                    source[Range::<usize>::from(*call_range)].to_string(),
                    source[Range::<usize>::from(*overwrite_range)].to_string(),
                )
            })
            .collect()
    };
    // The later binding may run before `f()` and turn its `return()` into
    // an ordinary call.
    assert_eq!(
        lazy_shadows("f <- function() { return(1) }; return <- identity"),
        [(String::from("return(1)"), String::from("return"))]
    );
    // Even before the rebinding, `base::return()` rejects two arguments.
    // The later binding can't change whether the call returns early.
    assert_eq!(
        lazy_shadows("f <- function() { return(1, 2) }; return <- identity"),
        []
    );
}

#[test]
fn test_value_stop_keeps_later_code_reachable() {
    // `stop()` only declares a `Never` result, which the scan doesn't read.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  if (k) {\n    p <- \"b.R\"\n    stop(\"x\")\n  }\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_disputed_block_forwards_return() {
    // If `identity()` forces the block, `return()` leaves `evalq()` with
    // `p` set to `b.R`. If `base::local()` catches it, `p <- "x.R"` runs.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  p <- \"b.R\"\n  if (k) local <- identity\n  local({\n    return(1)\n  })\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
    // Without the `return()`, only `x.R` reaches `source(p)`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  p <- \"b.R\"\n  if (k) local <- identity\n  local({\n    NULL\n  })\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        ["x.R"]
    );
    // Under `identity()`, the block writes `b.R` in the caller's frame
    // before returning. Under `base::local()`, R sources `x.R`. Oak loses
    // the exact value of `p` on a disputed write even without `return()`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  if (k) local <- identity\n  local({\n    p <- \"b.R\"\n    return(1)\n  })\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_named_return_operand_returns() {
    // The tag `z` doesn't invalidate the call, so only the path that
    // skips `return()` reaches `source(p)`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  p <- \"a.R\"\n  if (k) {\n    p <- \"b.R\"\n    return(z = 3)\n  }\n  source(p)\n}\n"
        ),
        ["a.R"]
    );
}

#[test]
fn test_value_ordinary_competitor_of_evalq_keeps_both_returns() {
    // In R 4.5.2, `identity()` forces the argument and `return()` leaves
    // `f()` before `source(p)`. A function that ignores the argument leaves
    // `p` at `a.R`. With `base::evalq()`, `f()` sources `b.R`. No path
    // reaches `p <- "x.R"`.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  if (k) evalq <- identity\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    return(NULL)\n    p <- \"x.R\"\n  })\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  if (k) evalq <- function(x) NULL\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    return(NULL)\n    p <- \"x.R\"\n  })\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
    // Without the `return()`, the block is still an ordinary argument, whose
    // writes may happen later.
    assert_eq!(
        sourced_paths(
            "f <- function() {\n  if (k) evalq <- identity\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    p <- \"x.R\"\n  })\n  source(p)\n}\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_ordinary_competitor_of_unplaced_evalq_passes_return_on() {
    // The local function forces the block as an ordinary argument, so
    // `return()` leaves the outer `evalq()` with `q` still set to `a.R`.
    // If the inner call is `base::evalq()`, it catches `return()` and
    // `q <- "x.R"` runs.
    assert_eq!(
        sourced_paths(
            "q <- \"a.R\"\nevalq({\n  if (k) evalq <- function(expr, envir) expr\n  evalq({\n    p <- \"b.R\"\n    return(1)\n  }, e)\n  q <- \"x.R\"\n})\nsource(q)\n"
        ),
        Vec::<String>::new()
    );
    // Even when Oak can't identify `e`, the inner `evalq()` still catches
    // `return()` if no other callee competes.
    assert_eq!(
        sourced_paths(
            "q <- \"a.R\"\nevalq({\n  evalq({\n    p <- \"b.R\"\n    return(1)\n  }, e)\n  q <- \"x.R\"\n})\nsource(q)\n"
        ),
        ["x.R"]
    );
    // Without the `return()`, only `x.R` reaches `source(q)`.
    assert_eq!(
        sourced_paths(
            "q <- \"a.R\"\nevalq({\n  if (k) evalq <- function(expr, envir) expr\n  evalq({\n    p <- \"b.R\"\n  }, e)\n  q <- \"x.R\"\n})\nsource(q)\n"
        ),
        ["x.R"]
    );
}

#[test]
fn test_value_hook_of_disputed_block_reaches_passed_on_return() {
    // Only the `identity()` path skips the endless `repeat`. Its hook
    // sets `p` to `b.R` as `return()` leaves the outer `evalq()`, so Oak
    // can't use the earlier `a.R` at `source(p)`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  if (k) local <- identity\n  local({\n    on.exit(p <- \"b.R\")\n    return(1)\n  })\n  repeat NULL\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
    // Again, only the `identity()` path reaches `source(p)`. Oak saves
    // that path before scanning the hook, but the hook's import of `p`
    // from `h.R` into the global environment must still reach the read.
    let resolver = TestImportsResolver::with_base().with_source("h.R", &["p"]);
    assert_eq!(
        sourced_paths_with(
            "p <- \"a.R\"\nlocal({\n  if (k) local <- identity\n  local({\n    on.exit(source(\"h.R\"))\n    return(1)\n  })\n  repeat NULL\n})\nsource(p)\n",
            resolver
        ),
        ["h.R"]
    );
}

/// The assignments that reach the last read of `p`, in source order.
fn reaching_p(source: &str) -> Vec<String> {
    let Some(last) = reaching_reads(source, "p").pop() else {
        panic!("Missing read of `p`")
    };
    last
}

/// List reads and their reaching definitions in source order. The fixtures
/// use simple assignments that end at a semicolon, `)` or newline.
fn reaching_reads(source: &str, name: &str) -> Vec<Vec<String>> {
    let index = build_with(
        source,
        with_candidate_files(TestImportsResolver::with_base()),
    );
    let mut uses = index.uses_of(name);
    uses.sort_by_key(|(_, _, site)| site.range().start());
    uses.into_iter()
        .map(|(scope, use_id, _)| {
            let mut starts: Vec<usize> = index
                .reaching_definitions(scope, use_id)
                .map(|(scope, id)| usize::from(index.definitions(scope)[id].range().start()))
                .collect();
            starts.sort();
            starts
                .into_iter()
                .map(|start| {
                    let text = source[start..].split([';', ')', '\n']).next();
                    text.unwrap_or_default().to_string()
                })
                .collect()
        })
        .collect()
}

#[test]
#[ignore = "known gap: the definitions of a handler registered in a same-frame evaluated body don't reach the reads after the body"]
fn test_value_same_frame_exit_handler_reaches_later_read() {
    // R runs the handler when `evalq()` ends, with or without `return()`,
    // and sources `b.R` in both. The scan leaves the path unknown. The
    // handler's write should also reach the read, but the walk doesn't put
    // the handler's definitions on the paths that leave the body.
    for call in ["return()\n", ""] {
        let code =
            format!("p <- \"a.R\"\nevalq({{\n  on.exit(p <- \"b.R\")\n  {call}}})\nsource(p)\n");
        assert_eq!(sourced_paths(&code), Vec::<String>::new());
        assert!(reaching_p(&code).contains(&String::from("p <- \"b.R\"")));
    }
}

#[test]
#[ignore = "At file scope, a disputed `evalq()` loses the path where an ignoring competitor never runs the body"]
fn test_value_ignoring_competitor_of_evalq_at_file_scope() {
    // Both assignments should reach `source(p)`. The local function ignores
    // its argument, leaving `p` at `a.R`, while `base::evalq()` sets it to
    // `b.R`. At file scope the body catches `return()` without forwarding
    // it, so Oak sees no transfer out of the argument and drops the path
    // where it wasn't forced.
    let code = "if (k) evalq <- function(x) NULL\np <- \"a.R\"\nevalq({\n  p <- \"b.R\"\n  return()\n})\nsource(p)\n";
    assert_eq!(reaching_p(code), ["p <- \"a.R\"", "p <- \"b.R\""]);
}

#[test]
fn test_value_ignoring_competitor_of_evalq_in_function() {
    // Inside a function, Oak can forward the return to the function, so
    // it also keeps the path where the argument wasn't forced.
    let code = "f <- function() {\n  if (k) evalq <- function(x) NULL\n  p <- \"a.R\"\n  evalq({\n    p <- \"b.R\"\n    return()\n  })\n  source(p)\n}\n";
    assert_eq!(reaching_p(code), ["p <- \"a.R\"", "p <- \"b.R\""]);
}

fn evalq_around(call: &str) -> String {
    format!("p <- \"a.R\"\nevalq({{\n  {call}\n  p <- \"x.R\"\n}})\nsource(p)\n")
}

#[test]
fn test_value_competitor_may_force_unvisited_argument() {
    // In R 4.5.2, `identity()` forces the argument and `return()` leaves
    // `evalq()` with `p` still set to `a.R`. Neither `base::quote()` nor
    // `base::on.exit()` runs the argument at the call, so R sources `x.R`.
    // Oak must keep both paths even though it indexes the argument as
    // quoted or deferred.
    for call in [
        "if (k) on.exit <- identity\n  on.exit(return(1))",
        "if (k) quote <- identity\n  quote(return(1))",
    ] {
        let code = evalq_around(call);
        assert_eq!((call, sourced_paths(&code)), (call, vec![]));
        assert_eq!(
            (call, reaching_p(&code)),
            (call, vec![
                String::from("p <- \"a.R\""),
                String::from("p <- \"x.R\"")
            ])
        );
    }
}

#[test]
fn test_value_unvisited_argument_without_competitor_or_transfer() {
    // Without a competitor, the argument doesn't run at the call.
    // Even with a competitor, Oak can rule out an early exit for `y`
    // because it contains neither a call nor a `repeat`.
    for call in [
        "on.exit(return(1))",
        "quote(return(1))",
        "if (k) on.exit <- identity\n  on.exit(y)",
        "if (k) quote <- identity\n  quote(y)",
    ] {
        let code = evalq_around(call);
        assert_eq!(
            (call, sourced_paths(&code)),
            (call, vec![String::from("x.R")])
        );
        assert_eq!(
            (call, reaching_p(&code)),
            (call, vec![String::from("p <- \"x.R\"")])
        );
    }
}

#[test]
fn test_value_competitor_may_force_unvisited_call() {
    // Oak doesn't resolve `g()` in the quote, so it can't rule out an alias
    // for `return()`. The possible exit makes the source path uncertain.
    let code = evalq_around("if (k) quote <- identity\n  quote(g())");
    assert_eq!(sourced_paths(&code), Vec::<String>::new());
    assert_eq!(reaching_p(&code), ["p <- \"a.R\"", "p <- \"x.R\""]);
}

#[test]
fn test_value_competitor_may_force_unvisited_argument_in_function() {
    // In a function, the possible exit still leaves only `evalq()`. The
    // file's own `p` is unaffected.
    let code = "p <- \"y.R\"\nf <- function() {\n  p <- \"a.R\"\n  evalq({\n    if (k) quote <- identity\n    quote(return(1))\n    p <- \"x.R\"\n  })\n  source(p)\n}\nsource(p)\n";
    assert_eq!(reaching_reads(code, "p"), [
        vec![String::from("p <- \"a.R\""), String::from("p <- \"x.R\"")],
        vec![String::from("p <- \"y.R\"")],
    ]);
    assert_eq!(sourced_paths(code), ["y.R"]);
    // Without `evalq()`, the possible exit leaves the function and skips
    // `source(p)`, so only `x.R` reaches it.
    let code = "f <- function() {\n  p <- \"a.R\"\n  if (k) on.exit <- identity\n  on.exit(return(1))\n  p <- \"x.R\"\n  source(p)\n}\n";
    assert_eq!(sourced_paths(code), ["x.R"]);
    assert_eq!(reaching_p(code), ["p <- \"x.R\""]);
}

#[test]
fn test_value_competitor_may_force_unvisited_argument_without_target() {
    // Oak gives scripts no return target, so even forcing `return(1)`
    // can't skip the next top-level assignment.
    for call in [
        "if (k) on.exit <- identity\non.exit(return(1))",
        "if (k) quote <- identity\nquote(return(1))",
    ] {
        let code = format!("p <- \"a.R\"\n{call}\np <- \"x.R\"\nsource(p)\n");
        assert_eq!(
            (call, sourced_paths(&code)),
            (call, vec![String::from("x.R")])
        );
        assert_eq!(
            (call, reaching_p(&code)),
            (call, vec![String::from("p <- \"x.R\"")])
        );
    }
}

#[test]
#[ignore = "known gap: a forwarded return doesn't carry the block's writes to the caller"]
fn test_value_forwarded_block_return_carries_caller_writes() {
    // Under `identity()`, the block sets the caller's `p` to `b.R` before
    // `return()` leaves `evalq()`. Under `base::local()`, R sources `x.R`
    // in the first program and never leaves the `repeat` in the second.
    //
    // Oak should keep `b.R` alongside the caller's earlier `a.R` on the
    // forwarded path. Instead it drops the block's definitions when it
    // forwards the return. In the second program this leaves only `a.R`,
    // which R never sources.
    //
    // Nested lookups must see the copy as a binding of the caller, but
    // references and rename must treat it and the block's definition as
    // one binding so that starting from either finds the same sites.
    let block = "  if (k) local <- identity\n  local({\n    p <- \"b.R\"\n    return(1)\n  })\n";
    let code = format!("p <- \"a.R\"\nevalq({{\n{block}  p <- \"x.R\"\n}})\nsource(p)\n");
    assert_eq!(sourced_paths(&code), Vec::<String>::new());
    assert_eq!(reaching_p(&code), [
        "p <- \"a.R\"",
        "p <- \"b.R\"",
        "p <- \"x.R\""
    ]);
    let code = format!("p <- \"a.R\"\nevalq({{\n{block}  repeat NULL\n}})\nsource(p)\n");
    assert_eq!(sourced_paths(&code), Vec::<String>::new());
    assert_eq!(reaching_p(&code), ["p <- \"a.R\"", "p <- \"b.R\""]);
}

#[test]
fn test_value_competitor_exit_from_a_capture_withholds_the_path() {
    // Under `identity()`, the block sets `p` to `b.R` before `return()`
    // leaves `evalq()`. Under `base::quote()`, `p <- "x.R"` runs. Neither
    // value is certain at `source(p)`. The type of `p` should include
    // `b.R` too: see `a_competitor_exit_from_a_capture_carries_its_writes()`
    // in `oak_semantic`.
    assert_eq!(
        sourced_paths(
            "p <- \"a.R\"\nevalq({\n  if (k) quote <- identity\n  quote({\n    p <- \"b.R\"\n    return(1)\n  })\n  p <- \"x.R\"\n})\nsource(p)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_forwarded_block_return_leaves_selected_scope() {
    // Oak uses the scope of `base::local()` for the paths that continue.
    // The read inside the block sees `b.R`, but the read after it sees
    // only the caller's `a.R`.
    let code = "p <- \"a.R\"\nevalq({\n  if (k) local <- identity\n  local({\n    p <- \"b.R\"\n    if (j) return(1)\n    p\n  })\n  p\n  p <- \"x.R\"\n})\nsource(p)\n";
    assert_eq!(reaching_reads(code, "p")[..2], [
        vec![String::from("p <- \"b.R\"")],
        vec![String::from("p <- \"a.R\"")],
    ]);
}

#[test]
fn test_value_unidentified_block_return_publishes_one_copy() {
    // A block in an unidentified environment already publishes its
    // definitions to the caller. The forwarded path adds no second copy.
    let file = ScopeId::from(0);
    let code = "p <- \"a.R\"\nevalq({\n  if (k) local <- function(expr, envir) expr\n  local({\n    p <- \"b.R\"\n    return(1)\n  }, e)\n  repeat NULL\n})\nsource(p)\n";
    let index = build_with(code, TestImportsResolver::with_base());
    let start = code.find("p <- \"b.R\"").unwrap();
    let copies = index
        .definitions(file)
        .iter()
        .filter(|(_, definition)| usize::from(definition.range().start()) == start)
        .count();
    assert_eq!(copies, 1);
    assert_eq!(reaching_p(code), ["p <- \"a.R\"", "p <- \"b.R\""]);
}

#[test]
fn test_attach_after_top_level_return_contrasts_with_a_target() {
    // The contrasting case for where a return resumes, not a parity row.
    // `source()` evaluates each top-level expression separately, so
    // `return()` ends only the first expression and R runs `library(mask)`.
    // Oak gives the script no return target and marks the attach as
    // certain. In a function, `return()` leaves the function and can skip
    // the attach, making it conditional. Parity allows this difference
    // because wrapping the code in a function changes where execution
    // resumes after the return.
    let resolver = || TestImportsResolver::with_base().with_exports("mask", &["x"]);
    let file = build_with("if (k) return(NULL)\nlibrary(mask)\n", resolver());
    assert_eq!(semantic_call_kinds(&file), [&SemanticCallKind::Attach {
        package: "mask".into(),
        region: AttachRegion::Unconditional,
    }]);
    let function = build_with(
        "f <- function() {\n  if (k) return(NULL)\n  library(mask)\n}\n",
        resolver(),
    );
    let [SemanticCallKind::Attach { package, region }] = &semantic_call_kinds(&function)[..] else {
        panic!("Expected one attach")
    };
    assert_eq!(package, "mask");
    assert!(matches!(region, AttachRegion::Conditional { .. }));
}

// --- Accepted wrong values ---

#[test]
fn test_value_accepted_wrong_delayed_read() {
    // The scan reads `p` at `later()`. If `later()` captures its argument
    // for `run()` to force, R instead reads `p` then and sources `b.R`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\nrun <- later(source(p))\np <- \"b.R\"\nrun()\n"),
        ["a.R"]
    );
}

#[test]
fn test_value_explicit_environment_vetoes_named_target() {
    // The explicit environment may be the caller. The target is named,
    // so the scan does not rely on the caller’s earlier assignment.
    assert_eq!(
        sourced_paths(
            "h <- function() assign(\"a\", \"y.R\", envir = parent.frame())\na <- \"x.R\"\nh()\nsource(a)\n"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn test_value_accepted_wrong_braced_top_level_return() {
    // Oak gives a script no return target, so the scan reaches `p <- "b.R"`.
    // R's `source()` evaluates each top-level expression separately, so
    // `return()` ends the evaluation of the braced expression before that
    // assignment and R sources `a.R`.
    assert_eq!(
        sourced_paths("p <- \"a.R\"\n{\n  return(1)\n  p <- \"b.R\"\n}\nsource(p)\n"),
        ["b.R"]
    );
}

#[test]
fn test_value_accepted_wrong_environment_alias() {
    // Accepted approximation. The scan treats `e` as separate from the
    // current frame, but in R this alias lets `e$p` overwrite `p`.
    assert_eq!(
        sourced_paths("e <- environment()\np <- \"a.R\"\ne$p <- \"b.R\"\nsource(p)\n"),
        ["a.R"]
    );
}

struct ConditionalValueResolver;

impl ImportsResolver for ConditionalValueResolver {
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
    }

    fn attach_lookup(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        changed: Range<usize>,
    ) -> AttachLookup {
        if name == "c" && changed.end == attached.len() && !changed.is_empty() {
            let ImportedEffects::Settled(declaration) = self.resolve_effects(name, kind, attached)
            else {
                panic!("Expected a settled lookup")
            };
            AttachLookup::Supplier {
                site: changed.end - 1,
                declaration,
            }
        } else {
            AttachLookup::NotSupplier
        }
    }

    fn resolve_effects(&mut self, name: &str, _: UseKind, attached: &[String]) -> ImportedEffects {
        if name == "c" {
            return ImportedEffects::Settled(match attached.last().map(String::as_str) {
                Some("testthat") => Some(test_declaration("c <- function(...) declare(oak())")),
                Some("shiny") => bundled_declarations().lookup("base", "c"),
                _ => None,
            });
        }
        ImportedEffects::Settled(bundled_declarations().lookup("base", name))
    }

    fn declarations(&self) -> &DeclarationTable {
        bundled_declarations()
    }
}

#[test]
fn test_conditional_value_attach_skips_newer_candidate_without_value() {
    let source = "if (a) library(shiny)\nif (b) library(testthat)\nsource(c(\"helpers.R\"))\n";
    let index = build_with(source, ConditionalValueResolver);
    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            reason:
                AmbiguityReason::ConditionalAttach {
                    package,
                    attach_range,
                },
            ..
        } => {
            assert_eq!(name, "c");
            assert_eq!(package, "shiny");
            let start = u32::from(attach_range.start()) as usize;
            let end = u32::from(attach_range.end()) as usize;
            assert_eq!(&source[start..end], "library(shiny)");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_assign_c_name_records_binding() {
    let index = index_with_base("assign(c(\"x\"), 1)");
    let file = ScopeId::from(0);
    assert!(index
        .symbols(file)
        .get("x")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));
}

/// A context outside the scan, resolving every bare callee through base.
struct BaseOnlyScope;

impl ScopeContext for BaseOnlyScope {
    fn is_bound(&self, _name: &str, _inherits: bool) -> bool {
        false
    }

    fn is_global(&self) -> bool {
        true
    }

    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        let declaration = match call.function() {
            Ok(AnyRExpression::RIdentifier(ident)) => {
                bundled_declarations().lookup("base", &ident.name_text())
            },
            _ => None,
        };
        CalleeResolution::settled(CalleeOrigin::Import, declaration)
    }

    fn static_value(&self, _name: &str) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        None
    }
}

#[test]
fn test_static_value_with_explicit_scope_context() {
    let parsed = parse("c(\"a\", c(NULL, \"b\"))", RParserOptions::default());
    let statement = parsed.tree().statements().iter().next().unwrap();
    let expr = statement.expression().unwrap();
    let mut scope = BaseOnlyScope;
    let mut ctx = CallContext::new(&mut scope);
    assert_eq!(
        ctx.resolve_static_value(&expr),
        Some(character_value(&[Some("a"), Some("b")]))
    );
}

#[test]
fn test_static_value_records_callee_imports() {
    let source = "c(\"a\", paste0(\"b\"))";
    let parsed = parse(source, RParserOptions::default());
    let statement = parsed.tree().statements().iter().next().unwrap();
    let expr = statement.expression().unwrap();
    let mut scope = BaseOnlyScope;
    let mut ctx = CallContext::new(&mut scope);

    // The fold fails. Only c has a value rule, so only its lookup can
    // change the path an effect obtains from this expression.
    assert_eq!(ctx.resolve_static_value(&expr), None);

    let callee_imports = ctx.into_callee_imports();
    assert_eq!(consulted_calls(&callee_imports, source), [(
        "c",
        "c(\"a\", paste0(\"b\"))"
    ),]);
}

#[test]
fn test_static_value_records_each_call_site_once() {
    let source = "c(\"a\", c(\"b\"))";
    let parsed = parse(source, RParserOptions::default());
    let statement = parsed.tree().statements().iter().next().unwrap();
    let expr = statement.expression().unwrap();
    let mut scope = BaseOnlyScope;
    let mut ctx = CallContext::new(&mut scope);

    // As when several handlers evaluate the same argument
    ctx.resolve_static_value(&expr);
    ctx.resolve_static_value(&expr);

    let callee_imports = ctx.into_callee_imports();
    assert_eq!(consulted_calls(&callee_imports, source), [
        ("c", "c(\"a\", c(\"b\"))"),
        ("c", "c(\"b\")")
    ]);
}

#[test]
fn test_static_value_logical_literals() {
    assert_eq!(static_value("TRUE"), Some(logical_value(&[Some(true)])));
    assert_eq!(static_value("FALSE"), Some(logical_value(&[Some(false)])));
}

#[test]
fn test_static_value_na_literals() {
    assert_eq!(static_value("NA"), Some(logical_value(&[None])));
    assert_eq!(static_value("NA_integer_"), Some(integer_value(&[None])));
    assert_eq!(static_value("NA_real_"), Some(double_value(&[None])));
    assert_eq!(
        static_value("NA_character_"),
        Some(character_value(&[None]))
    );
    assert_eq!(static_value("NA_complex_"), None);
}

#[test]
fn test_static_value_number_literals() {
    assert_eq!(static_value("1L"), Some(integer_value(&[Some(1)])));
    assert_eq!(static_value("1e3L"), Some(integer_value(&[Some(1000)])));
    assert_eq!(static_value("1"), Some(double_value(&[Some(1.0)])));
    assert_eq!(static_value("1.5"), Some(double_value(&[Some(1.5)])));
    assert_eq!(static_value(".5"), Some(double_value(&[Some(0.5)])));
    assert_eq!(static_value("2."), Some(double_value(&[Some(2.0)])));
    assert_eq!(static_value("1e-3"), Some(double_value(&[Some(0.001)])));
    assert_eq!(static_value("0.1"), Some(double_value(&[Some(0.1)])));
    assert_eq!(
        static_value("Inf"),
        Some(double_value(&[Some(f64::INFINITY)]))
    );
    assert_eq!(static_value("NaN"), Some(double_value(&[Some(f64::NAN)])));

    // R reads these as doubles, with a warning.
    assert_eq!(static_value("1.5L"), Some(double_value(&[Some(1.5)])));
    assert_eq!(
        static_value("3000000000L"),
        Some(double_value(&[Some(3e9)]))
    );

    // These decimals are rejected because R and Rust round them differently.
    // Hexadecimal and complex literals are unsupported.
    assert_eq!(static_value("0x10"), None);
    assert_eq!(static_value("0x10L"), None);
    assert_eq!(static_value("1i"), None);
    assert_eq!(static_value("0.1234567890123456789"), None);
    assert_eq!(static_value("1e-300"), None);
    assert_eq!(static_value("1.7976931348623157e308"), None);
}

#[test]
fn test_static_value_negative_number_literals() {
    assert_eq!(static_value("-1L"), Some(integer_value(&[Some(-1)])));
    assert_eq!(static_value("-1.5"), Some(double_value(&[Some(-1.5)])));
    assert_eq!(
        static_value("-Inf"),
        Some(double_value(&[Some(f64::NEG_INFINITY)]))
    );
    assert_eq!(
        static_value("c(-1, 2)"),
        Some(double_value(&[Some(-1.0), Some(2.0)]))
    );
    // Unary `+` and negation of anything but a supported number are unsupported.
    assert_eq!(static_value("+1"), None);
    assert_eq!(static_value("-NA"), None);
    assert_eq!(static_value("-TRUE"), None);
    assert_eq!(static_value("-(1)"), None);
    assert_eq!(static_value("--1"), None);
}

#[test]
fn test_static_value_double_equality_compares_bits() {
    assert_eq!(static_value("NaN"), static_value("c(NaN)"));
    assert_ne!(static_value("NaN"), static_value("NA_real_"));
    assert_ne!(static_value("0"), static_value("-0"));
}

#[test]
fn test_static_value_c_of_logicals() {
    assert_eq!(
        static_value("c(TRUE, NULL, c(FALSE, TRUE))"),
        Some(logical_value(&[Some(true), Some(false), Some(true)]))
    );
    assert_eq!(
        static_value("c(TRUE, NA)"),
        Some(logical_value(&[Some(true), None]))
    );
}

#[test]
fn test_static_value_c_of_numbers() {
    assert_eq!(
        static_value("c(1, 2)"),
        Some(double_value(&[Some(1.0), Some(2.0)]))
    );
    assert_eq!(
        static_value("c(1L, NA_integer_)"),
        Some(integer_value(&[Some(1), None]))
    );
}

#[test]
fn test_static_value_c_with_na_character() {
    assert_eq!(
        static_value("c(\"a\", NA)"),
        Some(character_value(&[Some("a"), None]))
    );
    assert_eq!(
        static_value("c(NA_character_, \"a\")"),
        Some(character_value(&[None, Some("a")]))
    );
}

#[test]
fn test_static_value_c_coerces_up_the_ladder() {
    assert_eq!(
        static_value("c(TRUE, 2L)"),
        Some(integer_value(&[Some(1), Some(2)]))
    );
    assert_eq!(
        static_value("c(FALSE, 2L, 3)"),
        Some(double_value(&[Some(0.0), Some(2.0), Some(3.0)]))
    );
    assert_eq!(
        static_value("c(1L, \"a\")"),
        Some(character_value(&[Some("1"), Some("a")]))
    );
    assert_eq!(
        static_value("c(\"a\", TRUE)"),
        Some(character_value(&[Some("a"), Some("TRUE")]))
    );
    assert_eq!(
        static_value("c(NULL, \"a\", c(FALSE))"),
        Some(character_value(&[Some("a"), Some("FALSE")]))
    );
    assert_eq!(
        static_value("c(-2L, \"a\")"),
        Some(character_value(&[Some("-2"), Some("a")]))
    );
    assert_eq!(
        static_value("c(c(TRUE, 2L), 0.5)"),
        Some(double_value(&[Some(1.0), Some(2.0), Some(0.5)]))
    );
}

#[test]
fn test_static_value_c_coerces_each_argument_to_the_result_type() {
    // R converts `100000L` straight to `"100000"`, without passing through
    // the double `1e5`, whatever the argument order.
    let expected = Some(character_value(&[Some("1"), Some("100000"), Some("a")]));
    assert_eq!(static_value("c(1, 100000L, \"a\")"), expected);
    assert_eq!(
        static_value("c(\"a\", 1, 100000L)"),
        Some(character_value(&[Some("a"), Some("1"), Some("100000")]))
    );
    assert_eq!(
        static_value("c(TRUE, 2L, \"a\")"),
        Some(character_value(&[Some("TRUE"), Some("2"), Some("a")]))
    );
}

#[test]
fn test_static_value_c_coerces_na_to_the_result_type() {
    assert_eq!(
        static_value("c(NA, 1L)"),
        Some(integer_value(&[None, Some(1)]))
    );
    assert_eq!(
        static_value("c(NA_integer_, 1)"),
        Some(double_value(&[None, Some(1.0)]))
    );
    assert_eq!(
        static_value("c(NA_real_, \"a\")"),
        Some(character_value(&[None, Some("a")]))
    );
}

#[test]
fn test_static_value_c_coerces_exact_doubles_to_character() {
    assert_eq!(
        static_value("c(1, \"a\")"),
        Some(character_value(&[Some("1"), Some("a")]))
    );
    // With default formatting options, R drops `.0` and the sign of zero.
    assert_eq!(
        static_value("c(1.0, -0, -3, 99999, \"a\")"),
        Some(character_value(&[
            Some("1"),
            Some("0"),
            Some("-3"),
            Some("99999"),
            Some("a")
        ]))
    );
    assert_eq!(
        static_value("c(Inf, -Inf, NaN, \"a\")"),
        Some(character_value(&[
            Some("Inf"),
            Some("-Inf"),
            Some("NaN"),
            Some("a")
        ]))
    );
}

#[test]
fn test_static_value_c_declines_inexact_doubles_to_character() {
    // Division is not evaluated, so this is unknown before coercion.
    assert_eq!(static_value("c(1/3, \"a\")"), None);
    assert_eq!(static_value("c(0.1, \"a\")"), None);
    assert_eq!(static_value("c(\"a\", 1.5)"), None);
    // R's `as.character(1e5)` is `"1e+05"` by default, but `"100000"` with
    // positive `scipen`.
    assert_eq!(static_value("c(1e5, \"a\")"), None);
    assert_eq!(static_value("c(c(1, 0.5), \"a\")"), None);
}

#[test]
fn test_static_value_c_with_named_element_is_unknown() {
    assert_eq!(static_value("c(a = \"x.R\")"), None);
    assert_eq!(static_value("c(\"a\" = \"x.R\")"), None);
    assert_eq!(static_value("c(\"y.R\", a = TRUE)"), None);
    assert_eq!(static_value("c(1L, a = 2)"), None);
    // Even when a named `NULL` leaves no attribute, reject it conservatively.
    assert_eq!(static_value("c(\"y.R\", a = NULL)"), None);
    // Options are not elements, so their names don't count.
    assert_eq!(
        static_value("c(\"y.R\", use.names = TRUE)"),
        Some(path_value("y.R"))
    );
    assert_eq!(static_value("c(\"y.R\", use.names = NA)"), None);
}

#[test]
fn test_static_value_string_escapes_are_decoded() {
    let character = |text: &str| Some(path_value(text));
    assert_eq!(static_value(r#""\u0061.R""#), character("a.R"));
    assert_eq!(static_value(r#""dir\\file.R""#), character(r"dir\file.R"));
    assert_eq!(static_value(r#"'it\'s.R'"#), character("it's.R"));
    assert_eq!(
        static_value(r#"c("a.R", "\x62.R")"#),
        Some(character_value(&[Some("a.R"), Some("b.R")]))
    );
}

#[test]
fn test_static_value_undecodable_string_is_unknown() {
    // The parser accepts these literals, but R rejects the escape in the
    // first, and the second's value isn't valid UTF-8.
    assert_eq!(static_value(r#""\q.R""#), None);
    assert_eq!(static_value(r#""\xff.R""#), None);
}

#[test]
fn test_static_value_raw_string_keeps_contents() {
    assert_eq!(
        static_value(r#"r"(dir\file.R)""#),
        Some(path_value(r"dir\file.R"))
    );
    assert_eq!(static_value(r#"R"-[a"b]-""#), Some(path_value(r#"a"b"#)));
}

#[test]
fn test_static_value_folding_budget_on_elements() {
    let elements = |n: usize| vec!["\"a\""; n].join(", ");
    assert_eq!(
        static_value(&format!("c({})", elements(1024))),
        Some(character_value(&[Some("a"); 1024]))
    );
    assert_eq!(static_value(&format!("c({})", elements(1025))), None);
    assert_eq!(
        static_value(&format!("c(c({}), \"a\")", elements(1024))),
        None
    );

    let logicals = vec!["TRUE"; 1025].join(", ");
    assert_eq!(static_value(&format!("c({logicals})")), None);
    let numbers = vec!["1"; 1025].join(", ");
    assert_eq!(static_value(&format!("c({numbers})")), None);
}

#[test]
fn test_static_value_folding_budget_on_bytes() {
    let half = "a".repeat(32 * 1024);
    assert_eq!(
        static_value(&format!("c(\"{half}\", \"{half}\")")),
        Some(character_value(&[Some(&half), Some(&half)]))
    );
    assert_eq!(
        static_value(&format!("c(\"{half}\", \"{half}\", \"a\")")),
        None
    );

    let large = "a".repeat(64 * 1024 + 1);
    assert_eq!(static_value(&format!("\"{large}\"")), None);
}

#[test]
fn test_source_call_local_resolves_through_c() {
    let index = index_with_base("source(\"helpers.R\", local = c(TRUE))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);

    // `local` must be a length-one logical vector.
    let index = index_with_base("source(\"helpers.R\", local = c(TRUE, FALSE))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    let index = index_with_base("source(\"helpers.R\", local = c())");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_escaped_path_records_decoded_path() {
    let index = index_with_base(r#"source("\u0061.R")"#);
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "a.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_raw_string_path_records_path() {
    let index = index_with_base(r#"source(r"(dir\helpers.R)")"#);
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: r"dir\helpers.R".into(),
        resolved: None,
    }]);
}

/// Evaluate the first statement of `source` with every bare callee resolved
/// through base.
fn static_value(source: &str) -> Option<Value> {
    let parsed = parse(source, RParserOptions::default());
    assert!(!parsed.has_errors());
    let statement = parsed.tree().statements().iter().next().unwrap();
    let expr = statement.expression().unwrap();
    let mut scope = BaseOnlyScope;
    let mut ctx = CallContext::new(&mut scope);
    ctx.resolve_static_value(&expr)
}

/// Each imported callee's name and call text.
fn consulted_calls<'a>(
    callee_imports: &'a [CalleeImport],
    source: &'a str,
) -> Vec<(&'a str, &'a str)> {
    callee_imports
        .iter()
        .map(|import| {
            let start = u32::from(import.call_range.start()) as usize;
            let end = u32::from(import.call_range.end()) as usize;
            (import.name.as_str(), &source[start..end])
        })
        .collect()
}

#[test]
fn test_callee_dependencies_keep_value_callees_whatever_the_effect() {
    // `source(c(path))` resolves no path and `assign()` emits no semantic call,
    // but both consulted `c`. The `source("a.R")` site is an effect dependency,
    // and `base::source()` can't be shadowed so it records nothing.
    let source = "source(c(path))\nassign(c(\"x\"), 1)\nsource(\"a.R\")\nbase::source(\"b.R\")\n";
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [
        ("c", "c(path)", CalleeUsage::Value),
        ("c", "c(\"x\")", CalleeUsage::Value),
        ("source", "source(\"a.R\")", CalleeUsage::Effects),
    ]);
}

#[test]
fn test_callee_dependencies_are_in_source_order() {
    // The scan records the nested `c` before the walk records the enclosing
    // `source`, but the enclosing call starts first.
    let source = "source(c(\"a.R\"))\n";
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [
        ("source", "source(c(\"a.R\"))", CalleeUsage::Effects),
        ("c", "c(\"a.R\")", CalleeUsage::Value),
    ]);
}

#[test]
fn test_callee_dependencies_keep_value_callees_of_deferred_parameter_defaults() {
    // Deferring `source()` through `on.exit()` must not hide its effect
    // dependency or the nested `c()` value dependency. The body may rebind
    // `c` before the default is forced, so the second path is unknown and
    // that `source()` records no effect dependency, but the lookup of `c`
    // is still recorded.
    let source = "f <- function(x = on.exit({ source(\"a.R\"); source(c(\"more.R\")) })) x\n";
    let index = index_with_base(source);
    assert_eq!(callee_dependencies(&index, source), [
        ("source", "source(\"a.R\")", CalleeUsage::Effects),
        ("c", "c(\"more.R\")", CalleeUsage::Value),
    ]);
}

/// Each dependency's callee name, call text, and usage.
fn callee_dependencies<'a>(
    index: &'a SemanticIndex,
    source: &'a str,
) -> Vec<(&'a str, &'a str, CalleeUsage)> {
    index
        .callee_dependencies()
        .iter()
        .map(|dependency| {
            let start = u32::from(dependency.range().start()) as usize;
            let end = u32::from(dependency.range().end()) as usize;
            (dependency.name(), &source[start..end], dependency.usage())
        })
        .collect()
}

/// Like [`callee_dependencies()`], with the text of the head use that an
/// `Indexed` site points to. `None` for a scan-only site.
fn linked_callee_dependencies<'a>(
    index: &'a SemanticIndex,
    source: &'a str,
) -> Vec<(&'a str, &'a str, CalleeUsage, Option<&'a str>)> {
    let text = |range: TextRange| &source[Range::<usize>::from(range)];
    index
        .callee_dependencies()
        .iter()
        .map(|dependency| {
            let head = match dependency.site() {
                CalleeSite::Indexed(head) => {
                    Some(text(index.uses(head.scope)[head.use_id].range()))
                },
                CalleeSite::ScanOnly { .. } => None,
            };
            (
                dependency.name(),
                text(dependency.range()),
                dependency.usage(),
                head,
            )
        })
        .collect()
}

/// A context outside the scan where every bare callee is a local binding
/// without handlers, as with a function-local `c <- ...`.
struct LocalOnlyScope;

impl ScopeContext for LocalOnlyScope {
    fn is_bound(&self, _name: &str, _inherits: bool) -> bool {
        true
    }

    fn is_global(&self) -> bool {
        false
    }

    fn resolve_callee(&mut self, _call: &RCall) -> CalleeResolution {
        CalleeResolution::settled(CalleeOrigin::Local, None)
    }

    fn static_value(&self, _name: &str) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        None
    }
}

#[test]
fn test_static_value_skips_local_callees() {
    let parsed = parse("c(\"a\")", RParserOptions::default());
    let statement = parsed.tree().statements().iter().next().unwrap();
    let expr = statement.expression().unwrap();
    let mut scope = LocalOnlyScope;
    let mut ctx = CallContext::new(&mut scope);
    assert_eq!(ctx.resolve_static_value(&expr), None);
    assert!(ctx.into_callee_imports().is_empty());
}

#[test]
fn test_source_and_library_calls_coexist() {
    let index = index_with_base("library(dplyr)\nsource(\"helpers.R\")\nrequire(tidyr)");
    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Attach {
            package: "dplyr".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Source {
            path: "helpers.R".into(),
            resolved: None,
        },
        &SemanticCallKind::Attach {
            package: "tidyr".into(),
            region: AttachRegion::Unconditional,
        },
    ]);
}

#[test]
fn test_source_call_recognized_under_base_resolver() {
    // Recognition runs on the resolve path now, so `source()` needs a resolver
    // that resolves base. With base attached but no registered source, the
    // resolver's `resolve_source` returns `None`: no `DefinitionKind::Import` is
    // injected for sourced names, but the `Source` semantic call IS recorded, so
    // downstream queries in `oak_db` can still chase the forwarding chain.
    let index = index_with_base("source(\"helpers.R\")");
    let file_scope = ScopeId::from(0);
    assert_eq!(index.definitions(file_scope).iter().count(), 0);
    assert_eq!(index.semantic_calls().len(), 1);
}

// --- assign() ---

#[test]
fn test_assign_records_definition() {
    // `assign("x", 1)` binds `x` in the current scope, and the later use of `x`
    // resolves to that definition.
    let index = index_with_base("assign(\"x\", 1)\nx");
    let file = ScopeId::from(0);

    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));

    // Uses: assign(0), x(1). The `x` use binds to the assign-created def.
    let map = index.use_def_map(file);
    let bindings = map.bindings_at_use(UseId::from(1));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(file)[bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Assign { .. }));
}

#[test]
fn test_assign_qualified_base_call_recognized() {
    // The namespaced form resolves through `resolve_qualified_effects`.
    let index = index_with_base("base::assign(\"x\", 1)");
    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));
}

#[test]
fn test_delayed_assign_records_definition() {
    let index = index_with_base("delayedAssign(\"x\", expensive())");
    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));
}

#[test]
fn test_assign_non_literal_name_not_recorded() {
    // A dynamic name can't be pinned, so the effect is recognized but nothing
    // is recorded (same spirit as a dynamic `source()` path).
    let index = index_with_base("assign(nm, 1)");
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_assign_explicit_envir_not_recorded() {
    // An explicit target environment binds outside the current scope, so we
    // skip it rather than record a def in the wrong place.
    let index = index_with_base("assign(\"x\", 1, envir = e)");
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_assign_shadowed_by_local_binding_not_recognized() {
    // A user-defined `assign` shadows base `assign`, so the call binds nothing.
    let index = index_with_base("assign <- function(...) {}\nassign(\"x\", 1)");
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_assign_value_handle_points_at_value_expression() {
    // The stored `value` handle resolves to the value argument, which is what a
    // type checker infers the binding's type from.
    let parsed = parse("assign(\"x\", 1 + 2)", RParserOptions::default());
    assert!(!parsed.has_errors());
    let root = parsed.tree().syntax().clone();
    let index = build_index(&parsed.tree(), TestImportsResolver::with_base());

    let kind = only_assign_def(&index).expect("assign def");
    let DefinitionKind::Assign {
        value: Some(value), ..
    } = kind
    else {
        panic!("expected a value handle");
    };
    assert_eq!(
        value.to_node(&root).syntax().text_trimmed().to_string(),
        "1 + 2"
    );
}

#[test]
fn test_assign_without_value_has_no_value_handle() {
    // The name still binds, but there's no value argument to infer from.
    let index = index_with_base("assign(\"x\")");
    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { value: None, .. })
    ));
}

#[test]
fn test_assign_named_arguments_record_definition() {
    let index = index_with_base("assign(value = 1, x = \"foo\")\nfoo");
    let file = ScopeId::from(0);

    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));

    let map = index.use_def_map(file);
    let bindings = map.bindings_at_use(UseId::from(1));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(file)[bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Assign { .. }));
}

#[test]
fn test_assign_named_value_handle_points_at_value_expression() {
    let parsed = parse(
        "assign(value = 1 + 2, x = \"x\")",
        RParserOptions::default(),
    );
    assert!(!parsed.has_errors());
    let root = parsed.tree().syntax().clone();
    let index = build_index(&parsed.tree(), TestImportsResolver::with_base());

    let kind = only_assign_def(&index).expect("assign def");
    let DefinitionKind::Assign {
        value: Some(value), ..
    } = kind
    else {
        panic!("expected a value handle");
    };
    assert_eq!(
        value.to_node(&root).syntax().text_trimmed().to_string(),
        "1 + 2"
    );
}

#[test]
fn test_assign_positional_envir_not_recorded() {
    // `pos` and `envir` move the binding out of the current scope whether they
    // arrive named or positionally.
    let index = index_with_base("assign(\"x\", 1, 1, e)");
    assert!(only_assign_def(&index).is_none());
}

#[test]
fn test_delayed_assign_eval_env_recorded() {
    // `eval.env` says where the promise's expression runs, so the binding still
    // lands here. Only `assign.env` moves it.
    let index = index_with_base("delayedAssign(\"x\", expensive(), eval.env = e)");
    assert!(matches!(
        only_assign_def(&index),
        Some(DefinitionKind::Assign { .. })
    ));
}

#[test]
fn test_delayed_assign_explicit_assign_env_not_recorded() {
    let index = index_with_base("delayedAssign(\"x\", expensive(), assign.env = e)");
    assert!(only_assign_def(&index).is_none());
}

// --- source() semantic calls: bail paths ---
//
// Cases where the builder can't extract a statically-resolvable
// path, so no `Source` semantic call is emitted. The valid-path
// cases live above ("source() semantic calls").

#[test]
fn test_source_call_identifier_path_ignored() {
    let index = index("source(my_file)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_paste0_argument_ignored() {
    let index = index("source(paste0(\"path/\", name))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_named_file_argument_ignored() {
    let index = index("source(file = \"helpers.R\")");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_source_call_no_arguments_ignored() {
    let index = index("source()");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

// --- declare() directives ---

#[test]
fn test_directive_declare_source_no_resolver() {
    let index = index_with_base("declare(source(\"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_directive_declare_source_single_quotes_no_resolver() {
    let index = index_with_base("declare(source('utils.R'))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "utils.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_directive_tilde_declare_source_no_resolver() {
    let index = index_with_base("~declare(source(\"helpers.R\"))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_fixme_directive_declare_library_transparent() {
    // `declare()` is transparent: the inner `library(dplyr)` is still
    // picked up as a directive.
    // FIXME: We should declare `declare()` as a quoting function.
    let index = index_with_base("declare(library(dplyr))");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_directive_declare_not_at_file_scope() {
    // declare()'s argument is walked into regardless of position, so a
    // nested source() inside a function body is still recorded.
    let index = index_with_base("f <- function() { declare(source(\"helpers.R\")) }");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_directive_tilde_declare_not_at_file_scope() {
    let index = index_with_base("f <- function() { ~declare(source(\"helpers.R\")) }");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_directive_declare_mixed_with_bare() {
    let index =
        index_with_base("library(dplyr)\ndeclare(source(\"helpers.R\"))\nsource(\"utils.R\")");
    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Attach {
            package: "dplyr".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Source {
            path: "helpers.R".into(),
            resolved: None,
        },
        &SemanticCallKind::Source {
            path: "utils.R".into(),
            resolved: None,
        },
    ]);
}

#[test]
fn test_directive_declare_source_no_resolver_records_call() {
    let index = index_with_base("x <- 1\ndeclare(source(\"helpers.R\"))");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].kind(), &SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    });
}

#[test]
fn test_directive_tilde_declare_source_no_resolver_records_call() {
    let index = index_with_base("x <- 1\n~declare(source(\"helpers.R\"))");
    let semantic_calls = index.semantic_calls();
    assert_eq!(semantic_calls.len(), 1);
    assert_eq!(semantic_calls[0].kind(), &SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    });
}

#[test]
fn test_directive_declare_non_call_arg_ignored() {
    let index = index("declare(42)");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

#[test]
fn test_directive_declare_identifier_source_arg_ignored() {
    let index = index("declare(source(my_file))");
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
}

// --- source() with resolver ---

#[test]
fn test_source_resolver_injects_definitions() {
    // At file scope, source() injects Import definitions into the use-def map.
    let code = "source(\"helpers.R\")\nhelper\n";
    let index = build_test_index(code, ConstResolver(helper_resolution()));
    let file = ScopeId::from(0);

    // Use 0 is `source`, use 1 is `helper`
    let map = index.use_def_map(file);
    let bindings = map.bindings_at_use(UseId::from(1));
    assert!(!bindings.definitions().is_empty());

    let def_id = bindings.definitions()[0];
    let def = &index.definitions(file)[def_id];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
    match def.kind() {
        DefinitionKind::Import { file, name, .. } => {
            assert_eq!(file.as_str(), "file:///test/helpers.R");
            assert_eq!(name, "helper");
        },
        _ => panic!("expected Import kind"),
    }

    // file_exports() includes Import-kind definitions
    let exports = index.exports();
    assert!(exports.iter().any(|(name, _)| *name == "helper"));
}

#[test]
fn test_source_resolver_offset_visibility() {
    let code = "helper\nsource(\"helpers.R\")\nhelper\n";
    let index = build_test_index(code, ConstResolver(helper_resolution()));
    let file = ScopeId::from(0);
    let map = index.use_def_map(file);

    // First `helper` (before source call) is unbound
    let first = map.bindings_at_use(UseId::from(0));
    assert!(first.may_be_unbound());

    // Second `helper` (after source call) resolves to the sourced definition
    // Uses: helper(0), source(1), helper(2)
    let second = map.bindings_at_use(UseId::from(2));
    assert!(!second.definitions().is_empty());
    let def_id = second.definitions()[0];
    let def = &index.definitions(file)[def_id];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
}

#[test]
fn test_source_resolver_in_function_scope() {
    // source() in a function scope injects Import-kind defs into
    // the function scope's use-def map.
    let code = "f <- function() {\n  source(\"helpers.R\")\n  helper\n}\nhelper\n";
    let index = build_test_index(code, ConstResolver(helper_resolution()));
    let fun = ScopeId::from(1);
    let file = ScopeId::from(0);

    // Function scope: source(0), helper(1)
    let fun_map = index.use_def_map(fun);
    let inner_bindings = fun_map.bindings_at_use(UseId::from(1));
    assert_eq!(inner_bindings.definitions().len(), 1);
    let def = &index.definitions(fun)[inner_bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));

    // File scope: `helper` does not resolve
    let file_map = index.use_def_map(file);
    let outer_bindings = file_map.bindings_at_use(UseId::from(0));
    assert!(outer_bindings.definitions().is_empty());
    assert!(outer_bindings.may_be_unbound());
}

#[test]
fn test_source_resolver_packages_become_attach_calls() {
    // The source() call is always recorded as a `Source` semantic call.
    // With a resolver, packages attached transitively by the sourced
    // file are *additionally* recorded as `Attach` semantic calls (the
    // legacy "library() in a sourced file propagates to caller" path).
    let code = "source(\"helpers.R\")\n";
    let index = build_test_index(
        code,
        ConstResolver(SourceResolution {
            url: Url::parse("file:///test/helpers.R").unwrap(),
            exports: vec![],
            packages: vec!["dplyr".into()],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        }),
    );

    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Source {
            path: "helpers.R".into(),
            resolved: Some(Url::parse("file:///test/helpers.R").unwrap()),
        },
        &SemanticCallKind::Attach {
            package: "dplyr".into(),
            region: AttachRegion::Unconditional,
        },
    ]);
}

#[test]
fn test_source_resolver_later_shadows_earlier() {
    // At file scope, both source() calls inject Import definitions
    // into the use-def map. The later one shadows the earlier.
    let code = "source(\"a.R\")\nsource(\"b.R\")\nfoo\n";

    let a_url = Url::parse("file:///test/a.R").unwrap();
    let b_url = Url::parse("file:///test/b.R").unwrap();

    let mut resolutions = std::collections::HashMap::new();
    resolutions.insert("a.R".to_string(), SourceResolution {
        url: a_url.clone(),
        exports: vec![("foo".into(), Some(PathCoverage::Full))],
        packages: Vec::new(),
        writes: ExportWrites::default(),
        constants: Default::default(),
        callees: Default::default(),
    });
    resolutions.insert("b.R".to_string(), SourceResolution {
        url: b_url.clone(),
        exports: vec![("foo".into(), Some(PathCoverage::Full))],
        packages: Vec::new(),
        writes: ExportWrites::default(),
        constants: Default::default(),
        callees: Default::default(),
    });

    let index = build_test_index(code, MapResolver(resolutions));

    let file = ScopeId::from(0);
    let map = index.use_def_map(file);

    // Uses: source(0), source(1), foo(2)
    let bindings = map.bindings_at_use(UseId::from(2));
    assert_eq!(bindings.definitions().len(), 1);

    let def_id = bindings.definitions()[0];
    let def = &index.definitions(file)[def_id];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
    match def.kind() {
        DefinitionKind::Import { file, .. } => assert_eq!(*file, b_url),
        _ => panic!("expected Import kind"),
    }
}

#[test]
fn test_source_resolver_local_true_in_function_scope() {
    // `local = TRUE` injects Import definitions into the function
    // scope's use-def map.
    let code = "f <- function() {\n  source(\"helpers.R\", local = TRUE)\n  helper\n}\nhelper\n";
    let index = build_test_index(code, ConstResolver(helper_resolution()));
    let fun = ScopeId::from(1);
    let file = ScopeId::from(0);

    let fun_map = index.use_def_map(fun);
    // Function scope uses: source(0), helper(1)
    let inner_bindings = fun_map.bindings_at_use(UseId::from(1));
    assert_eq!(inner_bindings.definitions().len(), 1);
    let def = &index.definitions(fun)[inner_bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));

    // File scope: `helper` does not resolve
    let file_map = index.use_def_map(file);
    let outer_bindings = file_map.bindings_at_use(UseId::from(0));
    assert!(outer_bindings.definitions().is_empty());
}

#[test]
fn test_source_resolver_local_true_shadows_local_def() {
    // `source(local = TRUE)` injects into the use-def map and
    // shadows a prior local binding.
    let code = "f <- function() {\n  foo <- 1\n  source(\"helpers.R\", local = TRUE)\n  foo\n}\n";
    let index = build_test_index(
        code,
        ConstResolver(SourceResolution {
            url: Url::parse("file:///test/helpers.R").unwrap(),
            exports: vec![("foo".into(), Some(PathCoverage::Full))],
            packages: vec![],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        }),
    );
    let fun = ScopeId::from(1);

    let fun_map = index.use_def_map(fun);
    // Function scope uses: source(0), foo(1)
    let bindings = fun_map.bindings_at_use(UseId::from(1));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(fun)[bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
}

#[test]
fn test_source_resolver_local_false_does_not_shadow_local_def() {
    // source() without `local = TRUE` in a function scope now also
    // injects Import definitions, shadowing the local binding.
    let code = "f <- function() {\n  foo <- 1\n  source(\"helpers.R\")\n  foo\n}\n";
    let index = build_test_index(
        code,
        ConstResolver(SourceResolution {
            url: Url::parse("file:///test/helpers.R").unwrap(),
            exports: vec![("foo".into(), Some(PathCoverage::Full))],
            packages: vec![],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        }),
    );
    let fun = ScopeId::from(1);

    let fun_map = index.use_def_map(fun);
    // Function scope uses: source(0), foo(1)
    let bindings = fun_map.bindings_at_use(UseId::from(1));
    assert_eq!(bindings.definitions().len(), 1);
    let def = &index.definitions(fun)[bindings.definitions()[0]];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
}

#[test]
fn test_source_resolver_local_def_shadowed_by_source() {
    // A local definition followed by source() at file scope:
    // the source() shadows the local def.
    let code = "helper <- 1\nsource(\"helpers.R\")\nhelper\n";
    let index = build_test_index(code, ConstResolver(helper_resolution()));
    let file = ScopeId::from(0);
    let map = index.use_def_map(file);

    // Uses: source(0), helper(1)
    let bindings = map.bindings_at_use(UseId::from(1));
    assert_eq!(bindings.definitions().len(), 1);
    let def_id = bindings.definitions()[0];
    let def = &index.definitions(file)[def_id];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
}

#[test]
fn test_source_resolver_multiple_files_each_emitted_and_injected() {
    // A `Source` path can name several files. Each file becomes its own
    // `Source` semantic call and injects its own names, in file order, with
    // each file's forwarded packages after it.
    let sources = std::collections::HashMap::from([
        ("a.R".to_string(), SourceResolution {
            url: Url::parse("file:///a.R").unwrap(),
            exports: vec![("a_name".into(), Some(PathCoverage::Full))],
            packages: vec!["pkgA".into()],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        }),
        ("b.R".to_string(), SourceResolution {
            url: Url::parse("file:///b.R").unwrap(),
            exports: vec![("b_name".into(), Some(PathCoverage::Full))],
            packages: vec![],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        }),
    ]);
    let code = "source(c(\"a.R\", \"b.R\"))\na_name\nb_name\n";
    let index = build_test_index(code, MultiFileResolver { sources });

    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Source {
            path: "a.R".into(),
            resolved: Some(Url::parse("file:///a.R").unwrap()),
        },
        &SemanticCallKind::Attach {
            package: "pkgA".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Source {
            path: "b.R".into(),
            resolved: Some(Url::parse("file:///b.R").unwrap()),
        },
    ]);

    // Both files' names are injected and resolve at their uses.
    // Uses: source(0), c(1), a_name(2), b_name(3)
    let file = ScopeId::from(0);
    let map = index.use_def_map(file);
    for use_index in [2, 3] {
        let bindings = map.bindings_at_use(UseId::from(use_index));
        assert_eq!(bindings.definitions().len(), 1);
        let def = &index.definitions(file)[bindings.definitions()[0]];
        assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
    }
}

#[test]
fn test_source_dir_expands_to_one_call_per_file() {
    // A `SourceTarget::Dir` path routes to `resolve_source_dir` and expands to
    // one `Source` call per file, in the order the resolver lists them, each
    // followed by its own forwarded packages. Every call keeps the directory
    // path as written, since no per-file path appears in the source text.
    let files = vec![
        SourceResolution {
            url: Url::parse("file:///R/a.R").unwrap(),
            exports: vec![("a_name".into(), Some(PathCoverage::Full))],
            packages: vec!["pkgA".into()],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        },
        SourceResolution {
            url: Url::parse("file:///R/b.R").unwrap(),
            exports: vec![("b_name".into(), Some(PathCoverage::Full))],
            packages: vec![],
            writes: ExportWrites::default(),
            constants: Default::default(),
            callees: Default::default(),
        },
    ];
    let code = "sourceDir(\"R\")\na_name\nb_name\n";
    let index = build_test_index(code, DirResolver { files });

    assert_eq!(semantic_call_kinds(&index), [
        &SemanticCallKind::Source {
            path: "R".into(),
            resolved: Some(Url::parse("file:///R/a.R").unwrap()),
        },
        &SemanticCallKind::Attach {
            package: "pkgA".into(),
            region: AttachRegion::Unconditional,
        },
        &SemanticCallKind::Source {
            path: "R".into(),
            resolved: Some(Url::parse("file:///R/b.R").unwrap()),
        },
    ]);

    // Both files' names are injected and resolve at their uses.
    // Uses: sourceDir(0), a_name(1), b_name(2)
    let file = ScopeId::from(0);
    let map = index.use_def_map(file);
    for use_index in [1, 2] {
        let bindings = map.bindings_at_use(UseId::from(use_index));
        assert_eq!(bindings.definitions().len(), 1);
        let def = &index.definitions(file)[bindings.definitions()[0]];
        assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
    }
}

#[test]
fn test_source_dir_recognized_despite_a_local_definition() {
    // `sourceDir` is the worked example in `?source`, so the caller has pasted
    // the definition into their own file. Ordinary resolution reads that as a
    // shadowing local binding and drops the effect, which is why the name is
    // matched syntactically.
    let files = vec![SourceResolution {
        url: Url::parse("file:///R/a.R").unwrap(),
        exports: vec![("a_name".into(), Some(PathCoverage::Full))],
        packages: vec![],
        writes: ExportWrites::default(),
        constants: Default::default(),
        callees: Default::default(),
    }];
    let code = "sourceDir <- function(path) NULL\nsourceDir(\"R\")\na_name\n";
    let index = build_test_index(code, DirResolver { files });

    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "R".into(),
        resolved: Some(Url::parse("file:///R/a.R").unwrap()),
    }]);
}

#[test]
fn test_source_dir_with_no_files_records_the_path_unresolved() {
    // A directory the resolver expands to nothing still records the path the
    // user wrote, so a consumer can report it. Same shape as a file path that
    // didn't resolve.
    let index = build_test_index("sourceDir(\"R\")\n", DirResolver { files: vec![] });

    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_resolver_finds_path_formal_not_first() {
    let index = build_test_index("source(\"ignored\", \"real.R\")", PositionResolver);
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "real.R".into(),
        resolved: None,
    }]);
}

#[test]
fn test_source_call_leading_named_arg_still_finds_path() {
    // A named argument before the path doesn't consume the positional slot, so
    // the path is still recognized (unlike full call-position matching).
    let index = index_with_base("source(echo = TRUE, \"helpers.R\")");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "helpers.R".into(),
        resolved: None,
    }]);
}

// --- NSE scopes ---

#[test]
fn test_nse_local_creates_nested_eager_scope() {
    let index = index_with_base(
        "\
local({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    // `local` is used at file scope
    assert_eq!(index.symbols(file).len(), 1);
    assert_eq!(
        index.symbols(file).get("local").unwrap().flags(),
        SymbolFlags::IS_USED
    );

    // `x` is defined inside the NSE scope, not at file level
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(file));
    assert_eq!(index.symbols(local_scope).len(), 1);
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_local_definition_not_in_parent() {
    // Definitions inside `local()` should NOT leak to the file scope.
    let index = index_with_base(
        "\
local({
    x <- 1
})
x
",
    );
    let file = ScopeId::from(0);

    // `x` at file scope is only IS_USED (from the bare `x` on the last line),
    // not IS_BOUND (from the assignment inside local).
    let x = index.symbols(file).get("x").unwrap();
    assert_eq!(x.flags(), SymbolFlags::IS_USED);
}

#[test]
fn test_nse_evalq_no_scope_push() {
    // `evalq` is Current + Eager: no scope push, walk body in place.
    let index = index_with_base(
        "\
evalq({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);

    // Only the file scope exists (plus no child scopes)
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    // evalq is used, x is bound
    assert_eq!(index.symbols(file).len(), 2);
}

#[test]
fn test_nse_eval_of_quote_walks_body_in_place() {
    // `eval(quote(expr))` binds what `expr` binds, as `evalq(expr)` does.
    let index = index_with_base("eval(quote(x <- 1))\n");
    let file = ScopeId::from(0);

    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    // `eval`, `quote` and `x`
    assert_eq!(index.symbols(file).len(), 3);
}

#[test]
fn test_nse_shadowed_name_no_scope() {
    // If `local` is locally defined (shadowed), it's not recognized as NSE.
    let index = index_with_base(
        "\
local <- identity
local({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);

    // `local` is defined at file scope, shadowing the base function.
    // No NSE scope should be created. `x` is defined at file scope.
    assert_eq!(
        index.symbols(file).get("local").unwrap().flags(),
        SymbolFlags::IS_BOUND.union(SymbolFlags::IS_USED)
    );
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_conditionally_shadowed_name_builds_scope_and_lints() {
    // Eager linear view: a conditional shadow (`local` bound on only one path)
    // drops out of `bound_so_far` at the branch join, so the scan resolves the
    // effect and builds the NSE scope with `y` scoped inside. We settle on that
    // reading (no mirror) and record an ambiguity diagnostic, because a local
    // binding could have suppressed the effect on the `cond` path.
    let source = "\
if (cond) local <- identity
local({
    y <- 1
})
y
";
    let index = index_with_base(source);
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(local_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // Not mirrored: `y` at file scope is only the trailing use, and it resolves
    // to nothing (the binding lives in the NSE scope in the chosen reading).
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_USED
    );
    let (_, use_id, _) = index
        .uses_of("y")
        .into_iter()
        .find(|(scope, _, _)| *scope == file)
        .unwrap();
    let bindings = index.use_def_map(file).bindings_at_use(use_id);
    assert!(bindings.may_be_unbound());
    assert!(bindings.definitions().is_empty());

    // The conditional shadow of `local` is flagged.
    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::ConditionalShadow { .. },
        } => {
            assert_eq!(name, "local");
            let start = u32::from(call_range.start()) as usize;
            let end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[start..end], "local({\n    y <- 1\n})");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_nse_ancestor_shadowed_name_no_scope() {
    // A `local` binding in an ENCLOSING scope shadows the base function too,
    // even when the call site sits in a nested scope where `local` is free.
    let index = index_with_base(
        "\
local <- function(x) x
f <- function() {
    local({
        y <- 1
    })
}
",
    );
    let file = ScopeId::from(0);
    let identity_fn = ScopeId::from(1);
    let f_scope = ScopeId::from(2);

    // Only three scopes: no NSE scope is pushed for the shadowed `local()`.
    assert_eq!(index.scope_ids().count(), 3);
    assert_eq!(index.scope(file).kind(), ScopeKind::File);
    assert_eq!(index.scope(identity_fn).kind(), ScopeKind::Function);
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);

    // `local` is bound at file scope.
    assert!(index
        .symbols(file)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));

    // `y` is defined flat in `f`, not moved into an NSE child scope.
    assert_eq!(
        index.symbols(f_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_conditional_shadow_ancestor_lazy_is_lint_covered() {
    // A conditional shadow of `local` in an ENCLOSING scope, with the NSE call
    // inside a lazy nested scope (a function body). The conditional-shadow
    // diagnostic is same-scope only and doesn't fire, but the file isn't silent:
    // the lazy-shadow diagnostic catches it, because inside a lazy body `local`
    // resolves against the ancestor union where the conditional binding lives.
    let source = "\
if (cond) local <- identity
f <- function() local({
    y <- 1
})
";
    let index = index_with_base(source);

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::LazyShadow { overwrite_range },
        } => {
            assert_eq!(name, "local");
            let call_start = u32::from(call_range.start()) as usize;
            let call_end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[call_start..call_end], "local({\n    y <- 1\n})");
            let ov_start = u32::from(overwrite_range.start()) as usize;
            let ov_end = u32::from(overwrite_range.end()) as usize;
            assert_eq!(&source[ov_start..ov_end], "local");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_conditional_shadow_same_scope_in_eager_nse() {
    // The conditional-shadow diagnostic works one level down too. Here the
    // conditional binding and the shadowed call sit in the SAME eager NSE scope
    // (the outer `local` body), so the inner `local({...})` is flagged just as
    // it would be at file scope.
    let source = "\
local({
    if (cond) local <- identity
    local({
        y <- 1
    })
})
";
    let index = index_with_base(source);

    let outer = ScopeId::from(1);
    let inner = ScopeId::from(2);
    assert_eq!(
        index.scope(outer).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.scope(inner).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(inner).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::ConditionalShadow { .. },
        } => {
            assert_eq!(name, "local");
            let start = u32::from(call_range.start()) as usize;
            let end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[start..end], "local({\n        y <- 1\n    })");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_conditional_shadow_in_eager_ancestor() {
    let source = "\
if (cond) local <- identity
with(d, {
    local({
        y <- 1
    })
})
";
    let index = index_with_base(source);

    let inner = ScopeId::from(2);
    assert_eq!(
        index.scope(inner).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(inner).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::ConditionalShadow { binding_range },
        } => {
            assert_eq!(name, "local");
            assert_eq!(Range::<usize>::from(*binding_range), 10..15);
            let start = u32::from(call_range.start()) as usize;
            let end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[start..end], "local({\n        y <- 1\n    })");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_nse_forward_def_visible_to_nested_function() {
    // A function defined inside an eager NSE body that references a name bound
    // LATER in that same body must still resolve to the NSE scope. This relies
    // on the NSE scope's own pre-scan seeing the forward definition, which the
    // pre-scan must collect despite the body range being a Nested NSE range.
    let index = index_with_base(
        "\
local({
    f <- function() x
    x <- 1
})
",
    );
    let local_scope = ScopeId::from(1);
    let f_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);

    // `x` inside `f` resolves to the `local` scope (not the file scope), and
    // its lazy snapshot picks up `x <- 1` (DefinitionId 1 in the local scope:
    // `f` is DefinitionId 0, `x` is DefinitionId 1).
    let (enclosing_scope, bindings) = index.enclosing_bindings(f_scope, UseId::from(0)).unwrap();
    assert_eq!(enclosing_scope, local_scope);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(1)]);
}

#[test]
fn test_nse_moves_definitions_into_nested_scope() {
    // Definitions inside an NSE body land in the NSE child scope, not the
    // parent, even with sibling definitions on either side at file level.
    let index = index_with_base(
        "\
x <- 0
local({
    y <- 1
})
z <- 2
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    // File scope: x, z are bound; local is used; y is NOT in file scope
    assert!(index.symbols(file).get("x").is_some());
    assert!(index.symbols(file).get("z").is_some());
    assert!(index.symbols(file).get("local").is_some());
    assert!(index.symbols(file).get("y").is_none());

    // local scope: y is bound
    assert_eq!(
        index.symbols(local_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_nested_function_inside_local() {
    // A function defined inside `local()` creates a nested Function scope.
    let index = index_with_base(
        "\
local({
    f <- function(x) x
})
",
    );
    let local_scope = ScopeId::from(1);
    let fun_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(fun_scope).kind(), ScopeKind::Function);
    assert_eq!(index.scope(fun_scope).parent(), Some(local_scope));
}

#[test]
fn test_nse_prescan_skips_nested_bodies() {
    // The file scope's bound names must NOT include definitions from inside
    // `local()` bodies. This means a function defined AFTER the local() call
    // should not see `x` from inside local via the bound names.
    let index = index_with_base(
        "\
local({
    x <- 1
})
f <- function() x
",
    );
    let file = ScopeId::from(0);
    let fun_scope = ScopeId::from(2);

    // `x` should NOT be in the file scope
    assert!(index.symbols(file).get("x").is_none());

    // In `f`, `x` is free and unbound -- no enclosing snapshot should find it
    // in the file scope.
    assert_eq!(index.enclosing_bindings(fun_scope, UseId::from(0)), None);
}

#[test]
fn test_nse_eager_snapshot_precise() {
    // Eager NSE scope at file level should see a point-in-time snapshot:
    // only definitions that precede the call site, not later ones.
    let index = index_with_base(
        "\
x <- 1
local({
    x
})
x <- 2
",
    );
    let local_scope = ScopeId::from(1);

    // `x` inside local is free. Its enclosing snapshot should be eager
    // (point-in-time). At the call site, only `x <- 1` (DefinitionId 0) is
    // live. `x <- 2` (DefinitionId 2) comes after and should NOT be included.
    let (enclosing_scope, bindings) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, ScopeId::from(0));
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
    assert!(!bindings.may_be_unbound());
}

#[test]
fn test_nse_unmasked_call_via_nested_scope() {
    // Redefining `local` inside a `local()` body doesn't shadow a later
    // `local()` call: the rebind lands in the first body's NSE scope, so it
    // never enters the file's bound names. The scan walks the first `local()`
    // inline, so the second call sees `local` still unbound in the same pass.
    let index = index_with_base(
        "\
local({
    local <- identity
})
local({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);
    let first_local = ScopeId::from(1);
    let second_local = ScopeId::from(2);

    // Both calls create Nested + Eager scopes
    assert_eq!(
        index.scope(first_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.scope(second_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );

    // `local <- identity` is in the first scope, not at file level
    assert!(index
        .symbols(file)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_USED));
    assert!(!index
        .symbols(file)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));

    // `x <- 1` is in the second scope, not at file level
    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(
        index.symbols(second_local).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_ancestor_unmask_across_function() {
    // The `local <- identity` rebind lives inside the outer `local()` body, so
    // it never enters the file's bound names. The scan of `f`'s body therefore
    // sees base `local` unbound and marks the inner `local()` NSE, cutting its
    // body out of `f`'s bound names in the same pass. So `x <- 1` lands in the
    // inner NSE scope and `g`'s free `x` stays unresolved (the sibling
    // `local()` binds `x` in its own env, invisible to `g`). The old re-walk
    // needed a second iteration to reach this; the scan gets it in one.
    let index = index_with_base(
        "\
local({
    local <- identity
})
f <- function() {
    g <- function() x
    local({
        x <- 1
    })
}
",
    );
    let file = ScopeId::from(0);
    let outer_local = ScopeId::from(1);
    let f_scope = ScopeId::from(2);
    let g_scope = ScopeId::from(3);
    let inner_local = ScopeId::from(4);

    assert_eq!(index.scope_ids().count(), 5);
    assert_eq!(
        index.scope(outer_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(outer_local).parent(), Some(file));
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(index.scope(g_scope).kind(), ScopeKind::Function);
    assert_eq!(index.scope(g_scope).parent(), Some(f_scope));
    assert_eq!(
        index.scope(inner_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(inner_local).parent(), Some(f_scope));

    // `x <- 1` lands in the inner local scope, not in `f`.
    assert!(index.symbols(f_scope).get("x").is_none());
    assert_eq!(
        index.symbols(inner_local).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // `g`'s free `x` resolves to nothing: the sibling `local()` binds `x` in
    // its own scope, not in `f`. Flow-insensitive bound names would wrongly
    // point it at a stray `x` in `f`.
    assert_eq!(index.enclosing_bindings(g_scope, UseId::from(0)), None);
}

#[test]
fn test_nse_sibling_branch_flow_precise() {
    // Flow-precise scan across `if`/`else`. `local` is bound only on the
    // consequence path, so on the else path base `local` is still unbound and
    // `local({...})` is NSE. Flow-insensitive bound names would see `local`
    // bound (from the consequence) and miss the NSE call, leaking `y` into the
    // file scope.
    let index = index_with_base(
        "\
if (c) local <- identity else local({
    y <- 1
})
",
    );
    let file = ScopeId::from(0);
    let nse_scope = ScopeId::from(1);

    // Only the file scope and the else branch's NSE scope exist.
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(nse_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(nse_scope).parent(), Some(file));

    // `y` lands in the NSE scope, not the file scope.
    assert!(index.symbols(file).get("y").is_none());
    assert_eq!(
        index.symbols(nse_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // `local` is bound at file scope (from the consequence branch).
    assert!(index
        .symbols(file)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));
}

#[test]
fn test_nse_eager_lazy_split_on_later_binding() {
    // A later file-level `local <- identity` does NOT shadow `local()` inside the
    // function `f`. `f`'s body is lazy, so its run time relative to the binding
    // is unknown, and `is_locally_bound` reads only `f`'s eager predecessors (the
    // predecessor snapshot, empty here). So the lazy `local()` is optimistically
    // NSE and `x` moves into its own scope. The genuine ambiguity (does `f` run
    // before or after the binding?) is the overturn lint's job, not a shadow.
    //
    // The eager `local()` at file scope is NSE too, but for a determined reason:
    // it runs before the binding, so its flow-precise state has `local` unbound.
    let index = index_with_base(
        "\
f <- function() {
    local({
        x <- 1
    })
}
local({
    y <- 1
})
local <- identity
",
    );
    let file = ScopeId::from(0);
    let f_scope = ScopeId::from(1);
    let f_local = ScopeId::from(2);
    let eager_local = ScopeId::from(3);

    // Four scopes: file, `f`, the NSE `local()` in `f`, and the eager `local()`.
    assert_eq!(index.scope_ids().count(), 4);
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);

    // Lazy `local()` in `f` is NSE (later binding is not a predecessor), so `x`
    // moves into its own scope.
    assert_eq!(
        index.scope(f_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(f_local).parent(), Some(f_scope));
    assert!(index.symbols(f_scope).get("x").is_none());
    assert_eq!(
        index.symbols(f_local).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // Eager file-level `local()` runs before the binding, so it is NSE and `y`
    // lands in its own scope.
    assert_eq!(
        index.scope(eager_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(eager_local).parent(), Some(file));
    assert!(index.symbols(f_scope).get("y").is_none());
    assert_eq!(
        index.symbols(eager_local).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_local_inside_function() {
    // `local()` inside a function: the function boundary is lazy, so the
    // eager snapshot precision of `local` is bounded by the function's
    // laziness. Free variables in `local` resolve through the function's
    // lazy snapshot.
    let index = index_with_base(
        "\
x <- 1
f <- function() {
    local({
        x
    })
}
x <- 2
",
    );
    let fun_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(index.scope(fun_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(fun_scope));

    // `x` is free in the local scope, resolves through to the function scope,
    // then to the file scope. The function scope is lazy, so both defs are
    // visible despite `local` being eager.
    let (enclosing_scope, bindings) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, ScopeId::from(0));
    assert_eq!(bindings.definitions(), &[
        DefinitionId::from(0),
        DefinitionId::from(2)
    ]);
}

#[test]
fn test_nse_nested_local_scopes() {
    // Nested `local()` inside `local()`: both create child scopes.
    let index = index_with_base(
        "\
local({
    x <- 1
    local({
        y <- 2
    })
})
",
    );
    let file = ScopeId::from(0);
    let outer_local = ScopeId::from(1);
    let inner_local = ScopeId::from(2);

    assert_eq!(
        index.scope(outer_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(outer_local).parent(), Some(file));
    assert_eq!(
        index.scope(inner_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(inner_local).parent(), Some(outer_local));

    // Definitions land in their respective scopes
    assert!(index.symbols(file).get("x").is_none());
    assert!(index.symbols(file).get("y").is_none());
    assert_eq!(
        index.symbols(outer_local).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.symbols(outer_local).get("y").is_none());
    assert_eq!(
        index.symbols(inner_local).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_super_assignment_inside_local() {
    // `<<-` inside `local()` should target the grandparent (file scope),
    // not the local scope itself.
    let index = index_with_base(
        "\
x <- 1
local({
    x <<- 2
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    // `x` is bound at file scope (from `x <- 1` and the `<<-`)
    assert!(index
        .symbols(file)
        .get("x")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));

    // `x` in the local scope is IS_SUPER_BOUND (the `<<-` site)
    assert!(index
        .symbols(local_scope)
        .get("x")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_SUPER_BOUND));
}

#[test]
fn test_nse_eager_super_assignment_visible_to_later_use() {
    // A `<<-` inside an eager NSE body mutates the enclosing binding mid-run.
    // Each use captures its own point-in-time snapshot, so the use before the
    // `<<-` sees only `x <- 1` while the use after it also sees the `<<-`.
    let index = index_with_base(
        "\
x <- 1
local({
    x
    x <<- 2
    x
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    // Use 0 is before the `<<-`: only `x <- 1` (DefinitionId 0).
    let (before_scope, before) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(before_scope, file);
    assert_eq!(before.definitions(), &[DefinitionId::from(0)]);

    // Use 1 is after the `<<-`: `x <- 1` (0) and the `<<-` target (1).
    let (after_scope, after) = index
        .enclosing_bindings(local_scope, UseId::from(1))
        .unwrap();
    assert_eq!(after_scope, file);
    assert_eq!(after.definitions(), &[
        DefinitionId::from(0),
        DefinitionId::from(1)
    ]);
}

#[test]
fn test_nse_eager_snapshot_excludes_unrelated_super_assignment() {
    // The eager snapshot is point-in-time with no watcher, so a `<<-` in a
    // function defined after the `local()` call can't fold into it. `f`'s body
    // runs at an unknown later time and can't reach the already-run eager body.
    let index = index_with_base(
        "\
x <- 1
local({
    x
})
f <- function() {
    x <<- 2
}
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    // Only `x <- 1` (DefinitionId 0). The `<<-` target recorded later while f's
    // body is walked is excluded, since the eager snapshot took no watcher.
    let (enclosing_scope, bindings) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, file);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
}

#[test]
fn test_nse_eager_snapshot_excludes_unrelated_routed_definition() {
    // An eager `local()` snapshot excludes `on_load()` assignments because
    // namespace loading follows the already-completed body.
    let index = index_with_base(
        "\
x <- 1
local({
    x
})
rlang::on_load({
    x <- 2
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    let (enclosing_scope, bindings) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, file);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
}

#[test]
fn test_nse_eager_snapshot_after_on_load_excludes_routed_definition() {
    // Source order does not make an `on_load()` assignment visible to an eager
    // `local()` snapshot, because namespace loading follows file execution.
    let index = index_with_base(
        "\
x <- 1
rlang::on_load({
    x <- 2
})
local({
    x
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(2);

    let (enclosing_scope, bindings) = index
        .enclosing_bindings(local_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, file);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
}

// --- Resolver-driven recognition ---

#[test]
fn test_nse_noop_resolver_bare_local_stays_flat() {
    // Under Noop, `resolve_effects` returns `None`, so a bare `local` isn't
    // recognized as NSE: no scope is pushed and `x` stays at file scope.
    let index = build_with(
        "\
local({
    x <- 1
})
",
        NoopImportsResolver::new(bundled_declarations()),
    );
    let file = ScopeId::from(0);

    assert_eq!(index.scope_ids().count(), 1);
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_noop_resolver_namespaced_local_pushes_scope() {
    // `pkg::fn` resolves through the resolver's default `resolve_qualified_effects`,
    // which reads the resolver's declarations. `::` names the package, so
    // there's no shadowing and no cross-file context needed, hence
    // `base::local` is recognized as NSE even under Noop.
    let index = build_with(
        "\
base::local({
    x <- 1
})
",
        NoopImportsResolver::new(bundled_declarations()),
    );
    let local_scope = ScopeId::from(1);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_package_lookup_skips_undeclared_name() {
    let resolver = TestImportsResolver::with_base();
    let consultations = resolver.consultations();

    build_with("frobnicate({ x <- 1 })", resolver);

    assert_eq!(consultations.get(), 0);
}

#[test]
fn test_package_lookup_checks_declared_name() {
    let resolver = TestImportsResolver::with_base();
    let consultations = resolver.consultations();

    build_with("local({ x <- 1 })", resolver);

    assert!(consultations.get() > 0);
}

// --- source() bindings visible to the scan ---

#[test]
fn test_nse_sourced_name_shadows_base_callee() {
    // A `source()`-injected `local` shadows base `local`, so the later
    // `local({...})` is NOT NSE. The scan binds the sourced names eagerly
    // (source() runs at its position), so the later callee sees the shadow in
    // the same pass, even though the walk injects the Import def later.
    let index = build_with(
        "\
source(\"utils.R\")
local({
    x <- 1
})
",
        TestImportsResolver::with_base().with_source("utils.R", &["local"]),
    );
    let file = ScopeId::from(0);

    // No NSE scope: the sourced `local` shadows base, so `x` stays flat.
    assert_eq!(index.scope_ids().count(), 1);
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_sourced_file_without_name_leaves_callee_nse() {
    // Same shape, but the sourced file does not define `local`, so base
    // `local` is unshadowed and `local({...})` IS NSE.
    let index = build_with(
        "\
source(\"utils.R\")
local({
    x <- 1
})
",
        TestImportsResolver::with_base().with_source("utils.R", &["other"]),
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(file));
    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_assign_shadows_base_callee_eager() {
    // `assign("local", identity)` binds `local`, so the later `local({...})` is
    // NOT NSE. The scan records the assign-created binding in flow order, so the
    // later callee sees the shadow in the same pass.
    let index = index_with_base(
        "\
assign(\"local\", identity)
local({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);

    // No NSE scope: `local` is shadowed, so `x` lands at file scope.
    assert_eq!(index.scope_ids().count(), 1);
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_assign_is_too_late_for_its_own_arguments() {
    // The argument's `local()` still resolves to base `local()` because
    // `assign()` has not yet created the binding that would shadow it.
    let index = index_with_base(
        "\
assign(\"local\", local({
    x <- 1
}))
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);

    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_assign_shadows_base_callee_in_lazy_body() {
    // The file-scope `assign("local", ...)` must be visible to the lazy shadow
    // check when `f`'s deferred body resolves `local`. The file scan completes
    // before the walk enters `f`, so `bound_names[file]` already carries
    // `local` and the callee is correctly treated as shadowed (not NSE).
    let index = index_with_base(
        "\
assign(\"local\", identity)
f <- function() local({
    x <- 1
})
",
    );

    // Scopes: file(0) and f(1) only. A phantom NSE scope inside `f` would be a
    // third.
    assert_eq!(index.scope_ids().count(), 2);
    let f_scope = ScopeId::from(1);
    assert_eq!(
        index.symbols(f_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

// --- Inherited boundness in nested lazy bodies ---
//
// A lazy body inherits the boundness of the names it and the bodies nested
// in it mention. In each case only the innermost body mentions the name,
// and the file binds enough other names that the outer function's seed
// keeps only the names it uses rather than copying the file's.

fn with_many_file_bindings(source: &str) -> String {
    let bindings: String = (0..50).map(|i| format!("d{i} <- {i}\n")).collect();
    format!("{bindings}{source}")
}

#[test]
fn test_on_load_inherits_decoded_heads() {
    for mask in ["", "quote <- identity;"] {
        let source = format!(r#"{mask} rlang::on_load({{ function() "\x71uote"(y <- 1) }})"#);
        for program in [&source, &with_many_file_bindings(&source)] {
            let index = check_lazy_quote(program, 2, mask.is_empty());
            assert_eq!(
                index.scope(ScopeId::from(1)).kind(),
                ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy)
            );
        }
    }
}

#[test]
fn test_lazy_writer_argument_strings_do_not_depend_on_seed_size() {
    // The hook inherits a restricted seed in the padded program. Its write
    // summary reaches the file even when the writer's target is unknown.
    for (call, writer) in [
        ("do.call('assign', args)", true),
        ("match.fun('assign')", true),
        ("do.call('print', args)", false),
        ("match.fun('print')", false),
    ] {
        let source = format!("assign <- identity; rlang::on_load({call})");
        for program in [&source, &with_many_file_bindings(&source)] {
            let index = index_with_base(program);
            assert_eq!(index.export_writes().has_dynamic_exports(), writer);
        }
    }
}

#[test]
fn test_lazy_head_inherits_mask_in_restricted_seed() {
    check_lazy_quote(
        &with_many_file_bindings(r#"quote <- identity; f <- function(x = "quote"(y <- 1)) x"#),
        1,
        false,
    );
    for head in ["quote", r#""quote""#, r#""\x71uote""#] {
        for (prefix, depth) in [("function() ", 1), ("function() function() ", 2)] {
            for mask in ["", "quote <- identity; "] {
                let source = format!("{mask}f <- {prefix}{head}(y <- 1)");
                for program in [&source, &with_many_file_bindings(&source)] {
                    check_lazy_quote(program, depth, mask.is_empty());
                }
            }
        }
    }
}

#[test]
fn test_lazy_head_inherits_mask_in_eager_argument() {
    for argument in ["{ function() quote(y <- 1) }", "function() quote(y <- 1)"] {
        let source = format!("quote <- identity; local({argument})");
        let index = check_lazy_quote(&source, 2, false);
        assert_eq!(
            index.scope(ScopeId::from(1)).kind(),
            ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
        );
    }
}

fn check_lazy_quote(source: &str, depth: u32, captured: bool) -> SemanticIndex {
    let index = index_with_base(source);
    let function = ScopeId::from(depth);
    assert_eq!(index.scope_ids().count(), depth as usize + 1);
    assert_eq!(index.scope(function).kind(), ScopeKind::Function);
    for level in 1..=depth {
        assert_eq!(
            index.scope(ScopeId::from(level)).parent(),
            Some(ScopeId::from(level - 1))
        );
    }
    let bindings: Vec<_> = index
        .scope_ids()
        .filter(|&scope| index.symbols(scope).get("y").is_some())
        .collect();
    let scope = index.scope(function);
    let offset = source
        .find("y <- 1")
        .unwrap_or_else(|| panic!("Missing assignment"));
    let skipped = scope
        .captured_regions()
        .analysis_range_at(scope.range(), (offset as u32).into())
        .is_none();
    let expected = (!captured).then_some(function);
    assert_eq!(
        (bindings.as_slice(), skipped, index.diagnostics().len()),
        (expected.as_slice(), captured, 0)
    );
    index
}

#[test]
fn test_nested_body_inherits_binding_named_by_string() {
    for binding in ["assign(\"local\", identity)", "\"local\" <- identity"] {
        let source = with_many_file_bindings(&format!(
            "{binding}\nf <- function() {{\n  g <- function() local({{ x <- 1 }})\n}}\n"
        ));
        let index = index_with_base(&source);

        // File, `f` and `g`. `local` is bound, so `local()` has no scope.
        assert_eq!(index.scope_ids().count(), 3);
    }
}

#[test]
fn test_nested_body_inherits_callee_boundness() {
    let body = "f <- function() function() {\n  p <- c(\"a.R\")\n  source(p)\n}\n";

    assert_eq!(sourced_paths(&with_many_file_bindings(body)), ["a.R"]);
    assert_eq!(
        sourced_paths(&with_many_file_bindings(&format!(
            "if (k) c <- function(...) \"b.R\"\n{body}"
        ))),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths(&with_many_file_bindings(&format!(
            "c <- function(...) \"b.R\"\n{body}"
        ))),
        Vec::<String>::new()
    );
}

#[test]
fn test_nested_hook_inherits_callee_boundness() {
    let index = index_with_base(&with_many_file_bindings(
        "local <- identity\nf <- function() function() on.exit(local({ x <- 1 }))\n",
    ));
    // File, `f`, the inner function and the hook. `local` is bound, so
    // `local()` has no scope.
    assert_eq!(index.scope_ids().count(), 4);

    let hook = "on.exit({\n    p <- c(\"a.R\")\n    source(p)\n  })";
    assert_eq!(
        sourced_paths(&with_many_file_bindings(&format!(
            "f <- function() function() {hook}\n"
        ))),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths(&with_many_file_bindings(&format!(
            "if (k) c <- function(...) \"b.R\"\nf <- function() function() {hook}\n"
        ))),
        Vec::<String>::new()
    );
    // The hook runs after the owner's code, which may bind `c`.
    assert_eq!(
        sourced_paths(&with_many_file_bindings(&format!(
            "f <- function() function() {{\n  {hook}\n  if (k) c <- function(...) \"b.R\"\n}}\n"
        ))),
        Vec::<String>::new()
    );
}

// --- NSE calls in parameter defaults ---

#[test]
fn test_nse_parameter_default_pushes_scope() {
    // An NSE call in a parameter default is recognized and pushes its scope.
    let index = index_with_base("f <- function(a = local({ x <- 1 })) a\n");
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(f_scope));

    // `x` lands in the default's NSE scope, not the function scope.
    assert!(index.symbols(f_scope).get("x").is_none());
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_parameter_default_shadowed_by_param() {
    // All formals bind at once, so a `local` parameter shadows base `local` in
    // a later default, regardless of order: `local({...})` is NOT NSE and `x`
    // stays flat in the function scope.
    let index = index_with_base("f <- function(local, a = local({ x <- 1 })) a\n");
    let f_scope = ScopeId::from(1);

    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.symbols(f_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

// --- Lazy shadow ambiguity diagnostics ---

#[test]
fn test_diagnostic_lazy_shadow_later_eager_binding() {
    // `f`'s `local()` is optimistically NSE, but a later file-level `local`
    // binding could shadow it depending on when `f` runs. Flagged.
    let source = "\
f <- function() local({ x <- 1 })
local <- identity
";
    let index = index_with_base(source);

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::LazyShadow { overwrite_range },
        } => {
            assert_eq!(name, "local");

            let call_start = u32::from(call_range.start()) as usize;
            let call_end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[call_start..call_end], "local({ x <- 1 })");

            let overwrite_start = u32::from(overwrite_range.start()) as usize;
            let overwrite_end = u32::from(overwrite_range.end()) as usize;
            assert_eq!(&source[overwrite_start..overwrite_end], "local");
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_diagnostic_none_when_callee_unbound_everywhere() {
    // `local` is never bound anywhere, so the NSE decision is certain and
    // nothing competes with it. No diagnostic.
    let index = index_with_base(
        "\
x <- 1
f <- function() local({ x })
",
    );
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_diagnostic_none_with_eager_predecessor() {
    // `local` is bound before `f` is defined, a sure shadow, so `f`'s `local()`
    // is not NSE at all. No diagnostic.
    let index = index_with_base(
        "\
local <- identity
f <- function() local({ x })
",
    );
    assert!(index.diagnostics().is_empty());
}

// --- Eager linear scan: descent and pending names ---

#[test]
fn test_nse_descent_consults_each_call_once() {
    // The inner `local` sits inside the outer `local`'s eager body. The descent
    // scans it once and the walk installs the pending names instead of
    // re-scanning, so each of the two calls reaches the resolver exactly once.
    let resolver = TestImportsResolver::with_base();
    let consultations = resolver.consultations();

    build_with("local({ local({ x <- 1 }) })", resolver);

    assert_eq!(consultations.get(), 2);
}

#[test]
fn test_nse_descent_snapshot_through_pending_scope() {
    // The descent records `y` as pending for `local`'s scope; the walk installs
    // it before walking `f`, so `f`'s use of `y` resolves to the enclosing
    // snapshot in `local`.
    let index = index_with_base(
        "\
local({
    y <- 1
    f <- function() y
})
",
    );
    let file = ScopeId::from(0);
    let local_scope = ScopeId::from(1);
    let f_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(file));
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(index.scope(f_scope).parent(), Some(local_scope));

    // `y` lands in local's scope.
    assert_eq!(
        index.symbols(local_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // `f`'s use of `y` resolves to local's snapshot. In local, `y` is
    // DefinitionId 0 (`f` is DefinitionId 1).
    let (enclosing_scope, bindings) = index.enclosing_bindings(f_scope, UseId::from(0)).unwrap();
    assert_eq!(enclosing_scope, local_scope);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
}

#[test]
fn test_nse_descent_eager_under_lazy() {
    // `local` resolves during `f`'s walk-time scan (unit = `f`), which descends
    // into the body and records its names as pending. `x` lands in local's
    // Nested+Eager scope, not in `f`.
    let index = index_with_base(
        "\
f <- function() {
    local({
        x <- 1
    })
}
",
    );
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(local_scope).parent(), Some(f_scope));

    assert!(index.symbols(f_scope).get("x").is_none());
    assert_eq!(
        index.symbols(local_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_descent_nested_eager_in_eager() {
    // `local({ local({ y <- 1 }) })`: descent stack depth 2, each body's names
    // pending under its own range. `y` lands in the inner scope.
    let index = index_with_base(
        "\
local({
    local({
        y <- 1
    })
})
",
    );
    let file = ScopeId::from(0);
    let outer_local = ScopeId::from(1);
    let inner_local = ScopeId::from(2);

    assert_eq!(index.scope_ids().count(), 3);
    assert_eq!(
        index.scope(outer_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(outer_local).parent(), Some(file));
    assert_eq!(
        index.scope(inner_local).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(index.scope(inner_local).parent(), Some(outer_local));

    assert!(index.symbols(outer_local).get("y").is_none());
    assert_eq!(
        index.symbols(inner_local).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

// --- Attach tracking ---

#[test]
fn test_attach_order_ambiguity_flagged_when_arms_disagree() {
    let source = "\
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
";
    let index = index_with_base(source);

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder {
            packages,
            consequence_packages,
            range,
        } => {
            assert_eq!(packages, &vec!["rlang".to_string(), "cli".to_string()]);
            assert_eq!(consequence_packages, &vec![
                "cli".to_string(),
                "rlang".to_string()
            ]);
            let start = u32::from(range.start()) as usize;
            let end = u32::from(range.end()) as usize;
            assert!(source[start..end].starts_with("if (cond) {"));
            assert!(source[start..end].ends_with("library(cli)\n}"));
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_not_flagged_when_arms_agree() {
    let index = index_with_base(
        "\
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(cli)
    library(rlang)
}
",
    );

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_attach_order_ambiguity_flagged_when_a_repeat_hides_the_disagreement() {
    // The repeated `library(cli)` is a no-op, so the `if` arm searches
    // `rlang` before `cli`, while the `else` arm searches `cli` first.
    let index = index_with_base(
        "\
if (cond) {
    library(cli)
    library(rlang)
    library(cli)
} else {
    library(rlang)
    library(cli)
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["rlang".to_string(), "cli".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_not_flagged_for_a_repeat_that_keeps_the_order() {
    let index = index_with_base(
        "\
if (cond) {
    library(cli)
    library(rlang)
    library(cli)
} else {
    library(cli)
    library(rlang)
}
",
    );

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_attach_order_ambiguity_not_flagged_for_a_package_attached_before_the_if() {
    // `cli` is already attached, so both arms search `rlang` before `cli`.
    let index = index_with_base(
        "\
library(cli)
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
",
    );

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_attach_order_ambiguity_ignores_enclosing_attaches_after_the_call() {
    // `g()` attaches MASS only after `h()` has run, so the arms disagree when
    // `h()` runs. `h()`'s body is scanned after `g()`'s whole body, which
    // must not count as attached on entry.
    let index = index_with_base(
        "\
g <- function() {
    h <- function() {
        if (c) {
            library(MASS)
            library(dplyr)
        } else {
            library(dplyr)
            library(MASS)
        }
    }
    result <- h()
    library(MASS)
    result
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["dplyr".to_string(), "MASS".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_ignores_enclosing_attaches_after_the_call_two_levels_up() {
    // As above, with `h()` one definition further down. `middle()`'s scan
    // starts after `g()`'s whole scan, so MASS sits in its attach state when
    // it defines `h()`, but `g()` attaches MASS only after `middle()` has run.
    let index = index_with_base(
        "\
g <- function() {
    middle <- function() {
        h <- function() {
            if (c) {
                library(MASS)
                library(dplyr)
            } else {
                library(dplyr)
                library(MASS)
            }
        }
        h()
    }
    result <- middle()
    library(MASS)
    result
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["dplyr".to_string(), "MASS".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_ignores_repeats_of_attaches_two_levels_up() {
    // `g()` attaches MASS before defining `middle()`, so MASS is on the search
    // path whenever `h()` runs and both arms leave it in place.
    let index = index_with_base(
        "\
g <- function() {
    library(MASS)
    middle <- function() {
        h <- function() {
            if (c) {
                library(MASS)
                library(dplyr)
            } else {
                library(dplyr)
                library(MASS)
            }
        }
        h()
    }
    middle()
}
",
    );

    assert_eq!(index.diagnostics().len(), 0);
}

#[test]
fn test_attach_order_ambiguity_ignores_a_deferred_attach_before_the_if() {
    // The deferred `library(MASS)` runs only when the hook fires, after the
    // `if`, so MASS isn't attached on entry to the arms and they disagree.
    let index = index_with_base(
        "\
f <- function() {
    local(withr::defer(library(MASS), envir = globalenv()))
    if (c) {
        library(MASS)
        library(dplyr)
    } else {
        library(dplyr)
        library(MASS)
    }
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["dplyr".to_string(), "MASS".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_keeps_the_owners_entry_state_after_a_deferred_body() {
    // Scanning the deferred body in the middle of `f()`'s scan must leave
    // `f()`'s own `library(MASS)` counted as attached before the `if`.
    let index = index_with_base(
        "\
f <- function() {
    library(MASS)
    local(withr::defer(library(cli)))
    if (c) {
        library(MASS)
        library(dplyr)
    } else {
        library(dplyr)
        library(MASS)
    }
}
",
    );

    assert_eq!(index.diagnostics().len(), 0);
}

#[test]
fn test_attach_order_ambiguity_drops_a_deferred_bodys_entry_state_after_it() {
    // The deferred body is queued where MASS is attached, but MASS drops at
    // the first `if`'s join, so the second `if`'s arms disagree.
    let index = index_with_base(
        "\
f <- function() {
    if (a) {
        library(MASS)
        local(withr::defer(library(cli)))
    }
    if (c) {
        library(MASS)
        library(dplyr)
    } else {
        library(dplyr)
        library(MASS)
    }
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["dplyr".to_string(), "MASS".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_sees_an_attach_rejoined_by_a_nested_if() {
    // cli reaches the outer join on the inner `if`'s `else` call, so it competes
    // with rlang there as if it had been attached directly in the arm.
    let index = index_with_base(
        "\
if (a) {
    if (b) library(cli) else library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
",
    );

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousAttachOrder { packages, .. } => {
            assert_eq!(packages, &vec!["rlang".to_string(), "cli".to_string()]);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_attach_order_ambiguity_silent_across_a_conditional_attach() {
    // Nothing fires, though the paths that attach both disagree: `a && b` puts
    // cli below rlang, `!a` puts it above. cli doesn't survive the consequence
    // arm's own join, so it isn't among the packages this join compares.
    //
    // The join is the wrong place to catch it. Comparing every package attached
    // anywhere in an arm would flag this one, but also `if (b) library(cli) else
    // library(rlang)`, where no single path attaches both. A use that resolves to
    // a conditionally attached package from outside that package's region is the
    // signal that separates them, and it lives in resolution, not here.
    let index = index_with_base(
        "\
if (a) {
    if (b) library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
",
    );

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_attach_order_ambiguity_ignores_a_package_only_one_arm_attaches() {
    let index = index_with_base(
        "\
if (cond) {
    library(rlang)
    library(cli)
} else {
    library(cli)
}
",
    );

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_nse_attach_eager_body_inside_lazy_body_is_deferred() {
    // `local` is eager, but it sits inside `f`'s function body, so reaching
    // its `library(shiny)` waits on `f()` being called. The attach is recorded
    // (at `local`'s eager scope) but does not run at the file's top level: the
    // eager `attached_packages()` must exclude it, only `_anywhere()` sees it.
    // Guards against a one-scope `is_lazy()` check that misses the lazy
    // ancestor.
    let index = index_with_base(
        "\
f <- function() {
    local({
        library(shiny)
    })
}
",
    );
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert!(index.attached_packages().is_empty());
    assert_eq!(index.attached_packages_anywhere(), vec!["shiny"]);
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
}

#[test]
fn test_nse_attach_recognition_respects_shadowing() {
    // `library` is rebound before the attach call, so `library(shiny)` isn't an
    // attach: shiny never attaches and the later `reactive` is not NSE. The bug
    // this fixes: a syntactic `fn_name == "library"` match recorded a bogus
    // attach here.
    let index = index_with_base(
        "\
library <- quote
library(shiny)
reactive({
    y <- 1
})
",
    );
    let file = ScopeId::from(0);

    assert!(index.attached_packages().is_empty());
    assert_eq!(index.scope_ids().count(), 1);
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_attach_shadow_confined_to_nse_scope() {
    // The `library` rebind is confined to `local`'s scope, so the top-level
    // `library(shiny)` sees the unshadowed `library` and attaches. The descent
    // keeps the rebind from leaking, so `reactive` is NSE.
    let index = index_with_base(
        "\
local({
    library <- quote
})
library(shiny)
reactive({
    y <- 1
})
",
    );
    let reactive_scope = ScopeId::from(2);

    assert_eq!(index.attached_packages(), vec!["shiny"]);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_nse_attach_in_body_verb_shadow_determined() {
    // Inside `local`, `library` is rebound before `library(shiny)`, so the
    // descent resolves the rebind first and the attach call is not an attach.
    // shiny never attaches and `reactive` is not NSE. Neither the rebind nor a
    // (non-)attach leaks out of `local`.
    let index = index_with_base(
        "\
local({
    library <- quote
    library(shiny)
})
reactive({
    y <- 1
})
",
    );
    let file = ScopeId::from(0);

    assert!(index.attached_packages().is_empty());
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_nse_attach_within_lazy_body_applies_to_later_calls() {
    // The attach precedes `reactive()` whenever `f()` runs, so shiny's
    // annotation makes `reactive()` NSE.
    let index = index_with_base(
        "\
f <- function() {
    library(shiny)
    reactive({
        x <- 1
    })
}
",
    );
    let f_scope = ScopeId::from(1);
    let reactive_scope = ScopeId::from(2);

    assert_eq!(index.scope_ids().count(), 3);
    assert_eq!(index.scope(f_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
    assert_eq!(index.scope(reactive_scope).parent(), Some(f_scope));
    assert!(index.symbols(f_scope).get("x").is_none());
    assert_eq!(
        index.symbols(reactive_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // The nested-body history includes shiny, but the file's final search path
    // does not.
    assert_eq!(index.attached_packages_anywhere(), vec!["shiny"]);
    assert!(index.attached_packages().is_empty());
}

#[test]
fn test_nse_attach_within_lazy_body_does_not_escape_it() {
    // `g()` cannot change the search path used by `h()` or the file scope.
    let index = index_with_base(
        "\
g <- function() {
    library(shiny)
}
h <- function() {
    reactive({
        x <- 1
    })
}
reactive({
    y <- 1
})
",
    );
    let file = ScopeId::from(0);
    let h_scope = ScopeId::from(2);

    assert_eq!(index.scope_ids().count(), 3);
    assert_eq!(index.scope(h_scope).kind(), ScopeKind::Function);
    assert_eq!(
        index.symbols(h_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert_eq!(
        index.symbols(file).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_effects_of_a_called_function_are_applied() {
    // `g()` attaches `shiny` before `reactive()` runs. Oak recognizes
    // `reactive()` as NSE, so `x` binds in its scope just as it does
    // after a top-level `library(shiny)`.
    let index = index_with_base(
        "\
g <- function() library(shiny)
g()
reactive({
    x <- 1
})
",
    );
    let file = ScopeId::from(0);
    let reactive = ScopeId::from(2);

    assert_eq!(index.attached_packages_anywhere(), vec!["shiny", "shiny"]);
    assert_eq!(index.attached_packages(), vec!["shiny"]);
    let calls: Vec<_> = index
        .semantic_calls()
        .iter()
        .map(|call| (call.range(), call.scope()))
        .collect();
    assert_eq!(calls, vec![
        (TextRange::new(16.into(), 30.into()), ScopeId::from(1)),
        (TextRange::new(31.into(), 34.into()), file),
    ]);

    assert_eq!(index.scope_ids().count(), 3);
    assert!(index.symbols(file).get("x").is_none());
    assert_eq!(
        index.symbols(reactive).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );

    // Without the call, `reactive()` is an ordinary call.
    let index = index_with_base(
        "\
g <- function() library(shiny)
reactive({
    x <- 1
})
",
    );
    assert!(index.attached_packages().is_empty());
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.symbols(file).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

/// An unidentified environment can supply a function that writes any name,
/// in any frame. Even `with(w, 1)` therefore leaves exports and unplaced
/// writes incomplete when evaluated, and a write inside `with()` is
/// unplaced. A called helper reports the same writes as `local()`. An
/// uncalled helper contributes only the writes its lazy scan reports to
/// the file. In all forms, escaping writes with known targets keep their
/// names.
///
/// A bare `globalenv()` is a lookup that a sourcing file may resolve
/// differently, so the destination of `assign()` depends on it. That makes
/// every kind of the report incomplete, including `GLOBAL` and `UNPLACED`,
/// without adding `UNPLACED` to the named target `y`. `base::globalenv()`
/// depends on no such lookup.
#[test]
fn test_a_called_helper_reports_the_exports_of_the_same_local_block() {
    const NON_EXPORTED: WriteKinds = WriteKinds::NON_EXPORTED;
    const SUPER: WriteKinds = WriteKinds::SUPER;
    const GLOBAL: WriteKinds = WriteKinds::GLOBAL;
    const UNPLACED: WriteKinds = WriteKinds::UNPLACED;
    const NONE: WriteKinds = WriteKinds::empty();
    let unknown_frame = NON_EXPORTED.union(UNPLACED);
    let escaping = SUPER.union(GLOBAL);
    // Each row gives the body and three export answers, in order, for
    // direct evaluation, `local()` or a called helper, and an uncalled helper.
    let rows: Vec<(&str, ExportAnswer, ExportAnswer, ExportAnswer)> = vec![
        (
            "with(w, 1)",
            (unknown_frame, vec![]),
            (unknown_frame, vec![]),
            (NONE, vec![]),
        ),
        (
            "with(w, y <- 1)",
            (unknown_frame, vec![("y", UNPLACED)]),
            (unknown_frame, vec![("y", unknown_frame)]),
            (NONE, vec![]),
        ),
        (
            "with(w, y <<- 1)",
            (unknown_frame, vec![("y", SUPER.union(UNPLACED))]),
            (unknown_frame, vec![("y", SUPER.union(UNPLACED))]),
            (NONE, vec![("y", SUPER)]),
        ),
        (
            "with(w, assign('y', 1, envir = globalenv()))",
            (unknown_frame, vec![("y", unknown_frame.union(SUPER))]),
            (unknown_frame, vec![("y", unknown_frame.union(SUPER))]),
            (NONE, vec![("y", SUPER)]),
        ),
        (
            "y <<- 1",
            (NONE, vec![("y", SUPER)]),
            (NONE, vec![("y", SUPER)]),
            (NONE, vec![("y", SUPER)]),
        ),
        (
            "assign('y', 1, envir = globalenv())",
            (unknown_frame.union(GLOBAL), vec![("y", escaping)]),
            (unknown_frame.union(GLOBAL), vec![(
                "y",
                escaping.union(NON_EXPORTED),
            )]),
            (NONE, vec![("y", SUPER)]),
        ),
        (
            "assign('y', 1, envir = base::globalenv())",
            (NONE, vec![("y", escaping)]),
            (NON_EXPORTED, vec![("y", escaping.union(NON_EXPORTED))]),
            (NONE, vec![("y", SUPER)]),
        ),
    ];
    for (body, direct, block, uncalled) in rows {
        for (code, expected) in [
            (body.to_string(), direct),
            (format!("local({{ {body} }})"), block.clone()),
            (format!("f <- function() {{ {body} }}; f()"), block),
            (format!("f <- function() {{ {body} }}"), uncalled),
        ] {
            let index = index_with_base(&code);
            let writes = index.export_writes();
            let mut targets: Vec<_> = writes
                .targets()
                .map(|(name, kinds)| (name.to_string(), kinds))
                .collect();
            targets.sort_by(|left, right| left.0.cmp(&right.0));
            let expected = (
                expected.0,
                expected
                    .1
                    .into_iter()
                    .map(|(name, kinds)| (name.to_string(), kinds))
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                (&code, writes.incomplete(), targets),
                (&code, expected.0, expected.1)
            );
            assert_eq!(writes.has_dynamic_exports(), !expected.0.is_empty());
        }
    }
}

/// Incomplete export kinds and named targets with their kinds.
type ExportAnswer = (WriteKinds, Vec<(&'static str, WriteKinds)>);

// --- `on.exit` (Current + Lazy) ---

#[test]
fn test_nse_on_exit_routes_defs_to_function() {
    // `on.exit` is Current + Lazy, like `on_load`, but its owner is the
    // enclosing function rather than the file: a binding inside the body runs in
    // the function's frame at exit, so it routes there.
    let index = index_with_base(
        "\
f <- function() {
    on.exit({
        x <- 1
    })
}
",
    );
    let f_scope = ScopeId::from(1);
    let on_exit_scope = ScopeId::from(2);

    // `x` routes to the function scope, not the `on.exit` body.
    assert_eq!(
        index.symbols(f_scope).get("x").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.symbols(on_exit_scope).get("x").is_none());

    assert_eq!(
        index.scope(on_exit_scope).kind(),
        ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy)
    );
    assert_eq!(index.scope(on_exit_scope).parent(), Some(f_scope));
}

#[test]
fn test_nse_on_exit_body_reads_function_frame_lazily() {
    // `on.exit(x)` runs at function exit, so its read of `x` sees the whole
    // function frame (lazy view): both `x <- 1` and the later `x <- 2` reach it.
    // An eager read would capture only `x <- 1`.
    let index = index_with_base(
        "\
f <- function() {
    x <- 1
    on.exit(x)
    x <- 2
}
",
    );
    let f_scope = ScopeId::from(1);
    let on_exit_scope = ScopeId::from(2);

    let (enclosing_scope, bindings) = index
        .enclosing_bindings(on_exit_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, f_scope);
    assert_eq!(bindings.definitions(), &[
        DefinitionId::from(0),
        DefinitionId::from(1)
    ]);
}

#[test]
fn test_nse_on_exit_write_invisible_to_eager_read() {
    // Eager reads cannot see `on.exit()` assignments, which run only at frame exit.
    let index = index_with_base(
        "\
f <- function() {
    on.exit(x <- 1)
    x
}
",
    );
    let f_scope = ScopeId::from(1);

    let bindings = index.use_def_map(f_scope).bindings_at_use(UseId::from(0));
    assert!(bindings.definitions().is_empty());
    assert!(bindings.may_be_unbound());

    assert!(index.enclosing_bindings(f_scope, UseId::from(0)).is_none());
}

#[test]
fn test_nse_on_exit_write_invisible_to_earlier_eager_read() {
    // `on.exit()` assignments do not retroactively reach earlier eager reads.
    let index = index_with_base(
        "\
f <- function() {
    x
    on.exit(x <- 1)
}
",
    );
    let f_scope = ScopeId::from(1);

    let bindings = index.use_def_map(f_scope).bindings_at_use(UseId::from(0));
    assert!(bindings.definitions().is_empty());
    assert!(bindings.may_be_unbound());
    assert!(index.enclosing_bindings(f_scope, UseId::from(0)).is_none());
}

#[test]
fn test_nse_on_exit_write_reaches_sibling_handler() {
    // Later handlers use lazy snapshots, so they include earlier `on.exit()` assignments.
    let index = index_with_base(
        "\
f <- function() {
    on.exit(x <- 1)
    on.exit(x, add = TRUE)
}
",
    );
    let f_scope = ScopeId::from(1);
    let second_handler_scope = ScopeId::from(3);

    let (enclosing_scope, bindings) = index
        .enclosing_bindings(second_handler_scope, UseId::from(0))
        .unwrap();
    assert_eq!(enclosing_scope, f_scope);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
}

#[test]
fn test_nse_on_exit_write_reaches_closure() {
    // Closure snapshots include `on.exit()` assignments, but execution can precede frame exit.
    let index = index_with_base(
        "\
f <- function() {
    on.exit(x <- 1)
    g <- function() x
    g
}
",
    );
    let f_scope = ScopeId::from(1);
    let g_scope = ScopeId::from(3);

    let (enclosing_scope, bindings) = index.enclosing_bindings(g_scope, UseId::from(0)).unwrap();
    assert_eq!(enclosing_scope, f_scope);
    assert_eq!(bindings.definitions(), &[DefinitionId::from(0)]);
    assert!(bindings.may_be_unbound());
}

#[test]
fn test_nse_on_exit_in_parameter_default_records_attach() {
    let index = index_with_base("f <- function(x = on.exit(library(dplyr))) x\n");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "dplyr".into(),
        region: AttachRegion::Unconditional,
    }]);
}

#[test]
fn test_nse_on_exit_in_parameter_default_records_source() {
    let index = index_with_base("f <- function(x = on.exit(source(\"a.R\"))) x\n");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "a.R".into(),
        resolved: None,
    }]);
}

// These tests assert where `scan_parameter_defaults()` differs from R's lazy
// default forcing without reporting a diagnostic. The scan assumes defaults
// are forced at entry in declaration order. R forces them on first use,
// possibly in another order or not at all.

#[test]
fn test_approximation_default_binding_shadows_body_callee() {
    // The scan resolves `local()` to `identity()` and creates no NSE scope
    // because it treats `x`'s default as forced at entry. R never forces `x`
    // in this body, so `local()` retains base NSE semantics.
    let source = "\
f <- function(x = (local <- identity)) {
    local({
        y <- 1
    })
}
";
    let index = index_with_base(source);
    let f_scope = ScopeId::from(1);

    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.symbols(f_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_approximation_default_attach_is_visible_to_body() {
    // The scan gives `reactive()` shiny's NSE semantics because it treats
    // `x`'s default as forced at entry. R never forces `x` in this body, so
    // the default does not attach `shiny`. Runtime resolution of `reactive()`
    // depends on the existing environment.
    let source = "\
f <- function(x = library(shiny)) {
    reactive({
        y <- 1
    })
}
";
    let index = index_with_base(source);
    let reactive_scope = ScopeId::from(2);

    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
        package: "shiny".into(),
        region: AttachRegion::Unconditional,
    }]);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
    assert_eq!(
        index.symbols(reactive_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_approximation_default_callee_resolves_before_body_bindings() {
    // The scan gives the default's `local()` base NSE semantics because it
    // resolves the call before the body binding. At runtime, the body binds
    // `local` to `identity()` before forcing `x`.
    let source = "\
f <- function(x = local({ y <- 1 })) {
    local <- identity
    x
}
";
    let index = index_with_base(source);
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(local_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    // `local` also has `IS_USED` because the default calls it before the scan
    // reaches the body binding.
    assert!(index
        .symbols(f_scope)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_approximation_defaults_scan_in_declaration_order() {
    // The scan gives `x`'s `local()` base NSE semantics because declaration
    // order puts it before `z`'s binding. At runtime, the body forces `z`
    // before `x`, so the call resolves to `identity()`.
    let source = "\
f <- function(x = local({ y <- 1 }), z = (local <- identity)) {
    z
    x
}
";
    let index = index_with_base(source);
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    // `local` also has `IS_USED` because the scan reaches `x`'s call before
    // the binding in `z`'s default.
    assert!(index
        .symbols(f_scope)
        .get("local")
        .unwrap()
        .flags()
        .contains(SymbolFlags::IS_BOUND));
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_parameter_default_conditional_binding_stays_conditional_in_body() {
    // The body's `local()` retains base NSE semantics but gets an ambiguity
    // diagnostic because the default binds `local` only when `cond` is true.
    let source = "\
f <- function(x = if (cond) local <- identity) {
    local({
        y <- 1
    })
}
";
    let index = index_with_base(source);
    let f_scope = ScopeId::from(1);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(
        index.symbols(local_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
    assert!(index.symbols(f_scope).get("y").is_none());

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason: AmbiguityReason::ConditionalShadow { binding_range },
        } => {
            assert_eq!(name, "local");
            let start = u32::from(call_range.start()) as usize;
            let end = u32::from(call_range.end()) as usize;
            assert_eq!(&source[start..end], "local({\n        y <- 1\n    })");

            let start = u32::from(binding_range.start()) as usize;
            assert_eq!(start, source.find("local").unwrap());
            assert_eq!(u32::from(binding_range.len()), 5);
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

// `<<-` to a name that only base binds targets base's locked binding: R
// signals "cannot change value of locked binding" and binds nothing, so the
// later call still reaches base `local()`. These tests pin that reading: NSE,
// with a locked-binding diagnostic at the assignment.

#[test]
fn test_super_assignment_to_locked_base_name_in_default_keeps_callee() {
    let source = "\
f <- function(x = (local <<- identity)) {
    x
    local({
        y <- 1
    })
}
";
    let index = index_with_base_exporting_local(source);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_locked_local_diagnostic(&index);
}

#[test]
fn test_super_assignment_to_locked_base_name_in_body_keeps_callee() {
    let source = "\
f <- function() {
    local <<- identity
    local({
        y <- 1
    })
}
";
    let index = index_with_base_exporting_local(source);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_locked_local_diagnostic(&index);
}

#[test]
fn test_super_assignment_to_locked_name_from_earlier_sibling_keeps_callee() {
    // Keep base NSE semantics without a shadow diagnostic. With `local`
    // bound only in base, calling `g()` fails on its locked binding rather
    // than creating a global binding that could shadow `f()`'s callee.
    let source = "\
g <- function() local <<- identity
f <- function() local({ y <- 1 })
";
    let index = index_with_base_exporting_local(source);
    let local_scope = ScopeId::from(3);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_locked_local_diagnostic(&index);
}

#[test]
fn test_super_assignment_to_locked_name_from_later_sibling_keeps_callee() {
    let source = "\
f <- function() local({ y <- 1 })
g <- function() local <<- identity
";
    let index = index_with_base_exporting_local(source);
    let local_scope = ScopeId::from(2);

    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_locked_local_diagnostic(&index);
}

fn assert_locked_local_diagnostic(index: &SemanticIndex) {
    assert_eq!(index.diagnostics().len(), 1);
    assert!(matches!(
        &index.diagnostics()[0],
        SemanticDiagnostic::LockedSuperAssignment { name, package, .. }
            if name == "local" && package == "base"
    ));
}

#[test]
fn test_super_assignment_in_eager_nse_body_uses_the_linear_view() {
    // Update global `x` because the eager `local()` block runs before
    // `x <- 2` creates a binding in `g()`'s frame.
    let source = "\
x <- 0
g <- function() {
    local({ x <<- 1 })
    x <- 2
}
";
    let index = index_with_base(source);
    let file = ScopeId::from(0);
    let g = ScopeId::from(1);

    // The `<<-` targets the file scope's `x`.
    let x_file_defs: Vec<_> = index
        .definitions(file)
        .iter()
        .filter(|(_, d)| index.symbols(file).symbol(d.symbol()).name() == "x")
        .collect();
    assert_eq!(x_file_defs.len(), 2);
    assert!(matches!(
        x_file_defs[0].1.kind(),
        DefinitionKind::Assignment(_)
    ));
    assert!(matches!(
        x_file_defs[1].1.kind(),
        DefinitionKind::SuperAssignment(_)
    ));

    // `g`'s own `x` is untouched by the `<<-`.
    let x_g_defs: Vec<_> = index
        .definitions(g)
        .iter()
        .filter(|(_, d)| index.symbols(g).symbol(d.symbol()).name() == "x")
        .collect();
    assert_eq!(x_g_defs.len(), 1);
    assert!(matches!(
        x_g_defs[0].1.kind(),
        DefinitionKind::Assignment(_)
    ));

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_in_on_exit_starts_outside_the_owner_frame() {
    // Update global `x` even though `g()` has its own binding by exit time.
    // The `on.exit()` handler runs in `g()`'s frame, and `<<-` starts its
    // search outside that frame.
    let source = "\
x <- 0
g <- function() {
    on.exit(x <<- 1)
    x <- 2
}
";
    let index = index_with_base(source);
    let file = ScopeId::from(0);
    let g = ScopeId::from(1);

    // The `<<-` targets the file scope's `x`.
    let x_file_defs: Vec<_> = index
        .definitions(file)
        .iter()
        .filter(|(_, d)| index.symbols(file).symbol(d.symbol()).name() == "x")
        .collect();
    assert_eq!(x_file_defs.len(), 2);
    assert!(matches!(
        x_file_defs[0].1.kind(),
        DefinitionKind::Assignment(_)
    ));
    assert!(matches!(
        x_file_defs[1].1.kind(),
        DefinitionKind::SuperAssignment(_)
    ));

    // `g`'s own `x` is untouched by the `<<-`.
    let x_g_defs: Vec<_> = index
        .definitions(g)
        .iter()
        .filter(|(_, d)| index.symbols(g).symbol(d.symbol()).name() == "x")
        .collect();
    assert_eq!(x_g_defs.len(), 1);
    assert!(matches!(
        x_g_defs[0].1.kind(),
        DefinitionKind::Assignment(_)
    ));

    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_in_on_exit_lints_binding_after_the_definition() {
    // Report that the selected file-scope binding may not exist when the
    // exit handler runs. `x <- 0` follows `g()`'s definition, and the index
    // does not establish when `g()` is called.
    let source = "\
g <- function() {
    on.exit(x <<- 1)
}
x <- 0
";
    let index = index_with_base(source);

    let diagnostics = index.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    match &diagnostics[0] {
        SemanticDiagnostic::AmbiguousSuperAssignment {
            name,
            binding_range,
            ..
        } => {
            assert_eq!(name, "x");
            let start = u32::from(binding_range.start()) as usize;
            assert_eq!(start, source.find("x <- 0").unwrap());
        },
        other => panic!("unexpected diagnostic: {other:?}"),
    }
}

#[test]
fn test_parameter_shadows_body_callee() {
    let index = index_with_base("f <- function(local) local({ y <- 1 })\n");
    let f_scope = ScopeId::from(1);

    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.symbols(f_scope).get("y").unwrap().flags(),
        SymbolFlags::IS_BOUND
    );
}

#[test]
fn test_domain_only_entries_are_hidden_from_semantic_lookup() {
    for function in ["requireNamespace", "loadNamespace"] {
        assert!(bundled_declarations().lookup("base", function).is_none());
        assert!(bundled_declarations()
            .lookup_domains("base", function)
            .is_some());
        assert!(stubs::packages()
            .all(|package| bundled_declarations().lookup(package, function).is_none()));
    }
}

#[test]
fn test_domain_only_callee_has_no_effects_or_ambiguity() {
    // A lazily shadowed function with semantic handlers can cause an ambiguity
    // diagnostic. Domain-only entries produce no semantic calls, ambiguity
    // diagnostics, or callee dependencies.
    let index = index_with_base(
        "\
requireNamespace(\"a\")
f <- function() {
    requireNamespace(\"b\")
    loadNamespace(\"c\")
}
requireNamespace <- function(...) NULL
loadNamespace <- identity
",
    );
    assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
    assert_eq!(index.diagnostics(), Vec::<SemanticDiagnostic>::new());
    assert_eq!(index.callee_dependencies(), &[]);
}

/// A `BareName` tag alone adds no handler, argument lookup or package
/// domain. In `debug(mean)`, the index records only the value read of
/// `mean`. In `lapply(xs, mean)`, it also records a function lookup.
#[test]
fn test_bare_name_declarations_leave_the_index_alone() {
    let table = bundled_declarations();
    for (package, function) in [
        ("base", "args"),
        ("base", "debug"),
        ("base", "debugonce"),
        ("base", "formals"),
        ("base", "trace"),
        ("utils", "help"),
    ] {
        assert!(table.lookup_declaration(package, function).is_some());
        assert!(table.lookup(package, function).is_none());
        assert!(table.lookup_domains(package, function).is_none());

        let index = index_with_base(&format!(
            "{function}(mean)\nf <- function() {function}(source)\n{function} <- identity\n"
        ));
        assert_eq!(semantic_call_kinds(&index), Vec::<&SemanticCallKind>::new());
        assert_eq!(index.diagnostics(), Vec::<SemanticDiagnostic>::new());
        assert_eq!(index.callee_dependencies(), &[]);
        // The value read only, without a function lookup
        assert_eq!(index.uses_of("mean").len(), 1);
    }
    assert_eq!(index_with_base("lapply(xs, mean)").uses_of("mean").len(), 2);
}

#[test]
fn test_parenthesized_string_is_not_a_writer() {
    for head in ["('<-')", "('assign')"] {
        let first = if head == "('<-')" { "p" } else { "'p'" };
        let source = format!("p <- 'a.R'; {head}({first}, 'b.R'); source(p)");
        assert_eq!(sourced_paths(&source), ["a.R"]);
    }
}

#[test]
fn test_source_dir_head_kinds() {
    let counts = ["sourceDir", "(sourceDir)", "'sourceDir'", "('sourceDir')"].map(|head| {
        let source = format!("sourceDir <- identity; {head}('R')");
        let index = build_test_index(&source, DirResolver {
            files: vec![helper_resolution()],
        });
        recorded_source_paths(&index).len()
    });
    assert_eq!(counts, [1, 1, 1, 0]);
}

#[test]
fn test_only_decoded_heads_have_attach_candidates() {
    let prefix = "if (flag) library(shiny); ";
    let answers = [r#""\z""#, r#""reactive""#].map(|head| {
        let source = format!("{prefix}{head}(1)");
        let index = index_with_base(&source);
        let start = (prefix.len() as u32).into();
        (
            index.attach_candidates_at_start(start).len(),
            index.uses_of("reactive").len(),
        )
    });
    assert_eq!(answers, [(0, 0), (1, 1)]);
}

#[test]
fn test_masked_heads() {
    for mask in [false, true] {
        let prefix = if mask {
            "quote <- 1; local <- 1; c <- 1;"
        } else {
            ""
        };
        let outcomes = [
            "NAME",
            r#""NAME""#,
            "(NAME)",
            r#"("NAME")"#,
            "base::NAME",
            "(base::NAME)",
        ]
        .map(|form| {
            let quote = form.replace("NAME", "quote");
            let local = form.replace("NAME", "local");
            let combine = form.replace("NAME", "c");
            let index = index_with_base(&format!("{prefix} {quote}(x <- 1); {local}(y <- 1)"));
            let caller = index.symbols(ScopeId::from(0));
            let nested = index
                .scope_ids()
                .nth(1)
                .is_some_and(|scope| index.symbols(scope).get("y").is_some());
            assert_eq!(caller.get("y").is_none(), nested);
            let paths = sourced_paths(&format!("{prefix} source({combine}('a.R'))"));
            (caller.get("x").is_none(), nested, paths)
        });
        let base = || (true, true, vec![String::from("a.R")]);
        let ordinary = || (false, false, vec![]);
        assert_eq!(outcomes, [
            base(),
            base(),
            if mask { ordinary() } else { base() },
            ordinary(),
            base(),
            base()
        ]);
    }
}

#[test]
fn test_reaching_members() {
    let masks = [
        "",
        "quote <- function(x) x;",
        "quote <- 1;",
        "quote <- g();",
        "if (k) quote <- function(x) x;",
        "if (k) quote <- 1;",
        "quote <- if (k) 1 else function(x) x;",
        "quote <- if (k) 1 else g();",
        "quote <- if (k) function(x) x else g();",
        "quote <- stop();",
        "quote <- function(x) x; quote <- 1;",
        "quote <- if (k) 1 else 2;",
        "if (k) quote <- 1 else quote <- 2;",
        "quote <- if (k) {a <- 1; a} else {a <- 2; a};",
        "if (k) quote <- 1 else quote <- identity;",
        "if (k) quote <- identity;",
        "quote <- function(x) x; if (k) quote <- 1;",
    ];
    let results = masks.map(|prefix| {
        let index = index_with_base(&format!("{prefix} quote(y <- 1)"));
        (
            index.symbols(ScopeId::from(0)).get("y").is_none(),
            shadow_sites(&index).len(),
        )
    });
    let capture = (true, 0);
    let disputed = (true, 1);
    let ordinary = (false, 0);
    assert_eq!(results, [
        capture, ordinary, capture, ordinary, disputed, capture, disputed, disputed, ordinary,
        ordinary, capture, capture, capture, capture, disputed, disputed, disputed
    ]);
}

#[test]
fn test_competitor_site() {
    for prefix in [
        "if (k) quote <- 1; if (j) quote <- identity",
        "if (k) quote <- 1 else quote <- identity",
        "quote <- identity; if (k) quote <- 1",
    ] {
        let code = format!("{prefix}; quote(y <- 1)");
        let index = index_with_base(&code);
        let [SemanticDiagnostic::AmbiguousCalleeResolution {
            call_range,
            reason: AmbiguityReason::ConditionalShadow { binding_range },
            ..
        }] = index.diagnostics()
        else {
            panic!("Expected one conditional shadow")
        };
        assert_eq!(&code[Range::<usize>::from(*call_range)], "quote(y <- 1)");
        assert_eq!(
            usize::from(binding_range.start()),
            prefix.find("quote <- identity").unwrap_or_default()
        );
        assert_eq!(u32::from(binding_range.len()), 5);
    }
}

#[test]
fn test_c_path_certainty() {
    let paths = [
        "c <- 1",
        "if (k) c <- 1",
        "c <- if (k) 1 else 2",
        "if (k) c <- 1 else c <- identity",
        "if (k) c <- identity",
        "c <- identity; if (k) c <- 1",
        "c <- g()",
        "c <- stop()",
        "c <- if (k) 1 else g()",
        "c <- if (k) function(x) x else g()",
    ]
    .map(|prefix| sourced_paths(&format!("{prefix}; source(c('a.R'))")));
    let exact = || vec![String::from("a.R")];
    assert_eq!(paths, [
        exact(),
        exact(),
        exact(),
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![]
    ]);
}

#[test]
fn test_only_in_the_owning_frame() {
    let outcomes = [
        "quote <- function(x) x; local({ quote <- 1; quote(y <- 1) })",
        "quote <- 1; local({ quote <- 1; quote(y <- 1) })",
        "quote <- function(x) x; function() { quote <- 1; quote(y <- 1) }",
        "function(quote) { quote <- 1; quote(y <- 1) }",
        "function(quote) quote(y <- 1)",
        "quote <- 1; f <- function() quote(y <- 1); quote <- identity",
        "quote <- 1; f <- function(arg = quote(y <- 1)) NULL",
    ]
    .map(|code| {
        let index = index_with_base(code);
        let owners = index
            .scope_ids()
            .filter(|scope| index.symbols(*scope).get("y").is_some())
            .collect::<Vec<_>>();
        (owners, index.diagnostics().len())
    });
    let inner = |id| (vec![ScopeId::from(id)], 0);
    let absent = || (vec![], 0);
    assert_eq!(outcomes, [
        inner(2),
        absent(),
        inner(2),
        absent(),
        inner(1),
        inner(1),
        inner(1)
    ]);
}

#[test]
fn test_requires_stable_evidence() {
    let paths = [
        "quote <- 1",
        "quote <- environment()",
        "quote <- if (k) environment() else globalenv()",
        "quote <- g()",
        "quote <- 1; f <- function() quote <<- identity",
        "quote <- 1; if (k) quote <- identity",
        "if (k) quote <- 1 else quote <- identity",
    ]
    .map(|prefix| {
        sourced_paths(&format!(
            "{prefix}; p <- 'a.R'; quote(p <- 'b.R'); source(p)"
        ))
    });
    let exact = || vec![String::from("a.R")];
    assert_eq!(paths, [
        exact(),
        exact(),
        exact(),
        vec![],
        vec![],
        vec![],
        vec![]
    ]);
    assert_eq!(
        sourced_paths("p <- 'a.R'; assign <- g(); assign('p', v); source(p)"),
        Vec::<String>::new()
    );
    assert_eq!(
        sourced_paths("c <- 1; for (i in xs) {source(c('a.R')); c <- identity}"),
        Vec::<String>::new()
    );
}

#[test]
fn test_environment_without_usable_frame_is_skipped() {
    assert_eq!(sourced_paths("source <- base::new.env(); source('a.R')"), [
        "a.R"
    ]);
    assert_eq!(
        sourced_paths("if (k) new.env <- function() identity; source <- new.env(); source('a.R')"),
        Vec::<String>::new()
    );
    let paths = |prefix: &str| {
        sourced_paths(&format!(
            "{prefix}; p <- 'a.R'; quote(p <- 'b.R'); source(p)"
        ))
    };
    for prefix in [
        "quote <- new.env()",
        "quote <- base::new.env()",
        "quote <- new.env(parent = globalenv())",
        "quote <- new.env(parent = g())",
        "quote <- parent.frame(1)",
        "quote <- if (k) new.env() else 1",
        "quote <- if (k) new.env(parent = g()) else environment()",
        "e <- new.env(); quote <- e",
        // Both paths reach base `quote()`: one skips the environment and
        // the other has no local binding.
        "if (k) quote <- new.env()",
    ] {
        assert_eq!(paths(prefix), ["a.R"]);
    }
    // A direct `Environment` result needs no argument placement.
    assert_eq!(
        sourced_paths(
            "f <- function(...) { quote <- new.env(...); p <- 'a.R'; quote(p <- 'b.R'); source(p) }"
        ),
        ["a.R"]
    );
    assert_eq!(
        sourced_paths(
            "local({ quote <- new.env(parent = g()); p <- 'a.R'; quote(p <- 'b.R'); source(p) })"
        ),
        ["a.R"]
    );
    // The producer may be disputed, the match rejected, or the selected
    // branch missing. None establishes a non-function.
    for prefix in [
        "if (k) new.env <- function() identity; quote <- new.env()",
        "quote <- new.env(bad = 1)",
        "quote <- environment(sum)",
        // Another write or branch can supply a callable even when the
        // producer itself is settled.
        "quote <- if (k) new.env() else g()",
        "quote <- new.env(); f <- function() quote <<- identity",
    ] {
        assert_eq!(paths(prefix), Vec::<String>::new());
    }
}

#[test]
fn test_later_binding_can_mask_an_environment_producer_in_a_function() {
    let code = "f <- function() { p <- 'a.R'; quote <- new.env(); quote(p <- 'b.R'); source(p) }; new.env <- function() identity; f()";
    assert_eq!(sourced_paths(code), Vec::<String>::new());
}

#[test]
fn test_conditional_attach_can_mask_an_environment_producer() {
    let paths = |code: &str| {
        sourced_paths_with(
            code,
            TestImportsResolver::with_base().with_exports("mask", &["new.env"]),
        )
    };
    let code = "if (k) library(mask); p <- 'a.R'; quote <- new.env(); quote(p <- 'b.R'); source(p)";
    assert_eq!(paths(code), Vec::<String>::new());
    assert_eq!(
        paths(&format!("f <- function() {{ {code} }}; f()")),
        Vec::<String>::new()
    );
}

#[test]
fn test_environment_skip_on_a_loop_back_edge() {
    // The first iteration skips the environment. Only the write on the
    // back edge can supply a function to a later iteration.
    let index =
        index_with_base("quote <- new.env(); while (k) { quote(y <- 1); quote <- identity }");
    assert_eq!(index.export("y").count(), 0);
    assert_eq!(shadow_sites(&index), [(32..45, 47..52)]);
}

#[test]
fn test_eager_and_lazy_competitors() {
    for (name, call) in [
        ("local", "local({ y <- 1 })"),
        ("quote", "quote(y <- 1)"),
        ("c", "c('a.R')"),
    ] {
        let expression = if name == "c" {
            format!("source({call})")
        } else {
            call.to_string()
        };
        for (outer, lazy) in [
            ("with(d, { BODY })", false),
            ("base::local({ BODY })", false),
            ("f <- function() { BODY }", true),
        ] {
            let code = format!(
                "if (cond) {name} <- identity; {}",
                outer.replace("BODY", &expression)
            );
            let index = index_with_base(&code);
            let [SemanticDiagnostic::AmbiguousCalleeResolution {
                name: found,
                call_range,
                reason,
            }] = index.diagnostics()
            else {
                panic!("Expected a single competitor for {code}")
            };
            assert_eq!(found, name);
            assert_eq!(&code[Range::<usize>::from(*call_range)], call);
            let witness = match reason {
                AmbiguityReason::ConditionalShadow { binding_range } if !lazy => binding_range,
                AmbiguityReason::LazyShadow { overwrite_range } if lazy => overwrite_range,
                _ => panic!("Unexpected witness: {reason:?}"),
            };
            assert_eq!(Range::<usize>::from(*witness), 10..10 + name.len());
            assert!(index.semantic_calls().is_empty());
        }
        for (prefix, ordinary) in [
            (format!("{name} <- identity"), true),
            (format!("if (k) {name} <- 1"), false),
            (format!("{name} <- 1"), false),
        ] {
            let index = index_with_base(&format!("{prefix}; with(d, {{ {expression} }})"));
            assert_eq!(index.diagnostics(), []);
            if name != "c" {
                assert_eq!(index.symbols(ScopeId::from(1)).get("y").is_some(), ordinary);
            }
        }
    }
}

#[test]
fn test_disputed_writers_have_possible_coverage() {
    for head in ["assign", "'assign'", "base::assign", "(base::assign)"] {
        let index = index_with_base(&format!("assign <- 1; {head}('x', 1)"));
        assert!(index.export_is_bound("x"));
    }
    for head in ["(assign)", "('assign')"] {
        let index = index_with_base(&format!("assign <- 1; {head}('x', 1)"));
        assert_eq!(index.export("x").count(), 0);
    }
    let index = index_with_base("if (k) assign <- 1 else assign <- identity; p <- 'a.R'; assign('p', v); assign('x', v); source(p)");
    assert_eq!(index.export("p").count(), 2);
    assert_eq!(index.export("x").count(), 1);
    assert!(!index.export_is_bound("x"));
    assert!(index.semantic_calls().is_empty());
    let index = index_with_base("if (k) library <- 1 else library <- identity; library(shiny)");
    assert_eq!(index.attached_packages_anywhere(), ["shiny"]);
    assert!(index.attached_packages().is_empty());
}

#[test]
fn test_nested_disputed_local() {
    let source = "if (cond) local <- identity; local({ local({ y <- 1 }) })";
    let index = index_with_base(source);
    let sites = index
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            let SemanticDiagnostic::AmbiguousCalleeResolution {
                call_range,
                reason: AmbiguityReason::ConditionalShadow { binding_range },
                ..
            } = diagnostic
            else {
                panic!("Expected a conditional shadow")
            };
            assert_eq!(Range::<usize>::from(*binding_range), 10..15);
            &source[Range::<usize>::from(*call_range)]
        })
        .collect::<Vec<_>>();
    assert_eq!(sites, ["local({ local({ y <- 1 }) })", "local({ y <- 1 })"]);
    assert!(index.symbols(ScopeId::from(2)).get("y").is_some());
}

#[test]
fn test_local_helpers_keep_exports() {
    // `helper('a.R')` returns `'a.R'`, so the source is resolved and depends
    // on the lookup of `source`, as `source('a.R')` would.
    for (use_site, dependencies) in [
        ("source(helper('a.R'))", vec![(
            "source",
            "source(helper('a.R'))",
            CalleeUsage::Effects,
        )]),
        ("assign(helper('q'), v)", vec![]),
        ("evalq(x <- 1, helper_env())", vec![]),
    ] {
        let name = if use_site.starts_with("evalq") {
            "helper_env"
        } else {
            "helper"
        };
        let source = format!("root <- 'x'; {name} <- function(p) p; {use_site}");
        let index = index_with_base(&source);
        assert_eq!(
            (
                export_value(&index, "root"),
                callee_dependencies(&index, &source)
            ),
            (Some(&path_value("x")), dependencies)
        );
    }
}

#[test]
fn test_loop_carries_a_competitor() {
    let source = "quote <- 1; for (i in xs) { quote(y <- 1); quote <- identity }";
    let index = index_with_base(source);
    assert_eq!(
        (index.export("y").count(), shadow_sites(&index)),
        (0, vec![(28..41, 43..48)])
    );
}

#[test]
fn test_disputed_attach() {
    for (code, sites) in [
        ("if (k) library <- identity; library(shiny)", vec![(
            28..42,
            7..14,
        )]),
        ("if (k) library <- identity; 'shiny' |> library()", vec![(
            39..48,
            7..14,
        )]),
        (
            "if (k) library <- 1 else library <- identity; library(shiny)",
            vec![(46..60, 25..32)],
        ),
        (
            "for (i in xs) { library(shiny); library <- identity }",
            vec![(16..30, 32..39)],
        ),
        (
            "for (i in xs) { library(shiny); library <- identity; break }",
            vec![],
        ),
        ("assign('library', f(), envir = e); library(shiny)", vec![]),
        (
            "if (k) library <- identity; local({ library(shiny) })",
            vec![(36..50, 7..14)],
        ),
        (
            "f <- function() { if (k) library <- identity; library(shiny) }",
            vec![(46..60, 25..32)],
        ),
    ] {
        let index = index_with_base(code);
        assert_eq!(index.attached_packages_anywhere(), ["shiny"]);
        assert!(index.attached_packages().is_empty());
        assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Attach {
            package: "shiny".into(),
            region: AttachRegion::Unknown,
        }]);
        assert_eq!(shadow_sites(&index), sites);
    }

    let index =
        index_with_base("if (k) library <- identity; library(shiny, character.only = flag)");
    assert!(index.has_dynamic_attach());
    assert!(index.semantic_calls().is_empty());
    assert_eq!(shadow_sites(&index), [(28..65, 7..14)]);
}

#[test]
fn test_disputed_attach_without_candidates() {
    for code in [
        "if (k) library <- identity; 'shiny' %>% library()",
        "f <- function(...) { if (k) library <- identity; library(...) }",
        "if (k) library <- identity; library(pkg, character.only = TRUE)",
    ] {
        let index = index_with_base(code);
        assert!(index.has_dynamic_attach());
        assert!(index.semantic_calls().is_empty());
        assert_eq!(index.diagnostics(), []);
    }
}

#[test]
fn test_disputed_attach_in_lazy_body() {
    let index = index_with_base("if (k) library <- identity; f <- function() library(shiny)");
    assert_eq!(index.attached_packages_anywhere(), ["shiny"]);
    assert!(index.attached_packages().is_empty());
    assert_eq!(index.diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "library".into(),
            call_range: TextRange::new(44.into(), 58.into()),
            reason: AmbiguityReason::LazyShadow {
                overwrite_range: TextRange::new(7.into(), 14.into())
            },
        }
    ]);
}

#[test]
fn test_lazy_shadow_wins_over_local_competitor_in_lazy_body() {
    let index = index_with_base(
        "if (k) library <- identity; f <- function() { if (b) library <- identity; library(shiny) }",
    );
    assert_eq!(index.attached_packages_anywhere(), ["shiny"]);
    assert!(index.attached_packages().is_empty());
    assert_eq!(index.diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "library".into(),
            call_range: TextRange::new(74.into(), 88.into()),
            reason: AmbiguityReason::LazyShadow {
                overwrite_range: TextRange::new(7.into(), 14.into())
            },
        }
    ]);
}

#[test]
fn test_local_competitor_cannot_dispute_qualified_attach() {
    let index = index_with_base("if (k) library <- identity; base::library(shiny)");
    assert_eq!(index.attached_packages(), ["shiny"]);
    assert_eq!(index.diagnostics(), []);
}

#[test]
fn test_disputed_source() {
    for (code, sites) in [
        ("if (k) source <- identity; source('a.R')", vec![(
            27..40,
            7..13,
        )]),
        (
            "if (k) source <- 1 else source <- identity; source('a.R')",
            vec![(44..57, 24..30)],
        ),
        ("for (i in xs) { source('a.R'); source <- identity }", vec![
            (16..29, 31..37),
        ]),
        (
            "for (i in xs) { source('a.R'); source <- identity; break }",
            vec![],
        ),
        ("if (k) source <- 1; (source)('a.R')", vec![(20..35, 7..13)]),
        ("if (k) source <- identity; (source)('a.R')", vec![(
            27..42,
            7..13,
        )]),
    ] {
        let index = build_test_index(code, ConstResolver(helper_resolution()));
        assert_eq!(recorded_source_paths(&index), ["a.R"]);
        assert_eq!(index.export("helper").count(), 1);
        assert!(!index.export_is_bound("helper"));
        assert_eq!(shadow_sites(&index), sites);
    }

    let index = index_with_base("if (k) source <- read_config(); source('missing.R')");
    assert_eq!(semantic_call_kinds(&index), [&SemanticCallKind::Source {
        path: "missing.R".into(),
        resolved: None,
    }]);
    assert_eq!(shadow_sites(&index), [(32..51, 7..13)]);
}

#[test]
fn test_disputed_source_without_a_site() {
    let index = index_with_base("if (k) source <- identity; source('a.R', local = e)");
    assert!(index.has_dynamic_source());
    assert!(index.semantic_calls().is_empty());
    assert_eq!(index.diagnostics(), []);
}

#[test]
fn test_disputed_parenthesized_head_on_back_edge() {
    for (code, sites) in [
        ("for (i in xs) { (quote)(y <- 1); quote <- 1 }", vec![(
            16..31,
            33..38,
        )]),
        (
            "for (i in xs) { (quote)(y <- 1); quote <- 1; break }",
            vec![],
        ),
        ("for (i in xs) { quote(y <- 1); quote <- 1 }", vec![]),
    ] {
        let index = index_with_base(code);
        assert_eq!(index.export("y").count(), 0);
        assert_eq!(shadow_sites(&index), sites);
    }
}

#[test]
fn test_disputed_consumed_value_on_back_edge() {
    for (code, sites) in [
        ("for (i in xs) { source(c('a.R')); c <- identity }", vec![(
            23..31,
            34..35,
        )]),
        (
            "for (i in xs) { source(c('a.R')); c <- identity; break }",
            vec![],
        ),
        ("for (i in xs) { source((c)('a.R')); c <- 1 }", vec![(
            23..33,
            36..37,
        )]),
    ] {
        let index = index_with_base(code);
        assert!(index.has_dynamic_source());
        assert!(index.semantic_calls().is_empty());
        assert_eq!(shadow_sites(&index), sites);
    }
}

#[test]
fn test_disputed_assign() {
    for (code, sites) in [
        ("if (k) assign <- function(...) NULL; assign('x', 1)", vec![
            (37..51, 7..13),
        ]),
        (
            "if (k) assign <- 1 else assign <- function(...) NULL; assign('x', 1)",
            vec![(54..68, 24..30)],
        ),
        (
            "for (i in xs) { assign('x', 1); assign <- function(...) NULL }",
            vec![(16..30, 32..38)],
        ),
        (
            "for (i in xs) { assign('x', 1); assign <- function(...) NULL; break }",
            vec![],
        ),
    ] {
        let index = index_with_base(code);
        assert_eq!(index.export("x").count(), 1);
        assert!(!index.export_is_bound("x"));
        assert_eq!(shadow_sites(&index), sites);
    }

    let index = index_with_base(
        "if (k) assign <- identity; p <- 'a.R'; assign('p', 1, envir = e); source(p)",
    );
    assert_eq!(index.export("p").count(), 1);
    assert!(index.export_is_bound("p"));
    assert!(index.has_dynamic_source());
    assert_eq!(shadow_sites(&index), [(39..64, 7..13)]);
}

#[test]
fn test_disputed_eval() {
    let index =
        index_with_base("if (k) eval <- identity; y <- 'a.R'; eval(quote(y <- 1)); source(y)");
    assert_eq!(index.export("y").count(), 1);
    assert!(index.export_is_bound("y"));
    assert!(index.has_dynamic_source());
    assert_eq!(shadow_sites(&index), [(37..56, 7..11)]);

    for (code, sites) in [
        (
            "if (k) eval <- 1 else eval <- identity; eval(quote(y <- 1))",
            vec![(40..59, 22..26)],
        ),
        // The write summary of the nested `eval()` names `y`.
        (
            "if (k) eval <- identity; eval(quote(eval(quote(y <- 1))))",
            vec![(25..57, 7..11)],
        ),
        // A loop body is scanned without a lookup point, so a bare `quote()`
        // may be rebound. `base::quote()` lets `eval()` recover the write.
        (
            "for (i in xs) { eval(quote(y <- 1)); eval <- identity }",
            vec![],
        ),
        (
            "for (i in xs) { eval(base::quote(y <- 1)); eval <- identity }",
            vec![(16..41, 43..47)],
        ),
        (
            "for (i in xs) { eval(base::quote(y <- 1)); eval <- identity; break }",
            vec![],
        ),
    ] {
        let index = index_with_base(code);
        assert_eq!(index.export("y").count(), 0);
        assert_eq!(shadow_sites(&index), sites);
    }
}

#[test]
fn test_disputed_eval_without_a_named_write() {
    for code in [
        "if (k) eval <- identity; eval(quote(source('a.R')))",
        "if (k) eval <- identity; eval(quote(assign(nm, 1)))",
    ] {
        let index = index_with_base(code);
        assert!(index.export_writes().has_dynamic_exports());
        assert!(index.semantic_calls().is_empty());
        assert_eq!(index.diagnostics(), []);
    }
}

#[test]
fn test_disputed_rejected_assign() {
    let index = index_with_base("if (k) assign <- identity; assign('x', 1, nope = y <- 2)");
    assert_eq!(index.export("x").count(), 0);
    // Known gap: R writes nothing because identity also rejects these
    // arguments. Oak has no signature for the alias, so it counts the
    // ordinary argument's write as possible.
    assert_eq!(index.export("y").count(), 1);
    assert!(!index.export_is_bound("y"));
    assert!(!index.export_writes().has_dynamic_exports());
    assert_eq!(index.diagnostics(), []);
}

#[test]
fn test_disputed_calls_without_a_resolved_effect() {
    for (code, writes) in [
        ("if (k) library <- identity; library()", 0),
        ("if (k) source <- identity; source(path)", 0),
        ("if (k) assign <- identity; assign(nm, 1)", 0),
        // Known gap: R writes nothing because identity also rejects the
        // extra argument. The alias has no signature to rule out the write.
        ("if (k) quote <- identity; quote(y <- 1, 2)", 1),
        ("if (k) eval <- identity; eval(expr)", 0),
        ("if (k) eval <- identity; eval(quote(y))", 0),
    ] {
        let index = index_with_base(code);
        assert!(index.semantic_calls().is_empty());
        assert!(!index.has_dynamic_attach());
        assert_eq!(index.export("y").count(), writes);
        assert!(!index.export_is_bound("y"));
        assert_eq!(index.diagnostics(), []);
    }
}

#[test]
fn test_disputed_source_with_conditional_attach() {
    let code = "if (a) library(mask); if (k) source <- identity; source('a.R')";
    let index = build_with(
        code,
        TestImportsResolver::with_base()
            .with_exports("mask", &["source"])
            .with_source("a.R", &["helper"]),
    );
    assert_eq!(recorded_source_paths(&index), ["a.R"]);
    assert_eq!(index.attached_packages_anywhere(), ["mask"]);
    assert_eq!(
        Range::<usize>::from(index.semantic_calls()[0].range()),
        7..20
    );
    assert_eq!(index.export("helper").count(), 1);
    assert!(!index.export_is_bound("helper"));
    assert_eq!(shadow_sites(&index), [(49..62, 29..35)]);
}

#[test]
fn test_conditional_attach_wins_over_local_argument_placement() {
    let code = "if (a) library(mask); if (k) quote <- identity; quote(y <- 1)";
    let index = build_with(
        code,
        TestImportsResolver::with_base().with_exports("mask", &["quote"]),
    );
    assert_eq!(index.export("y").count(), 0);
    let [SemanticDiagnostic::AmbiguousCalleeResolution {
        name,
        call_range,
        reason:
            AmbiguityReason::ConditionalAttach {
                package,
                attach_range,
            },
    }] = index.diagnostics()
    else {
        panic!("Expected one conditional attach: {:?}", index.diagnostics())
    };
    assert_eq!(name, "quote");
    assert_eq!(Range::<usize>::from(*call_range), 48..61);
    assert_eq!(package, "mask");
    assert_eq!(Range::<usize>::from(*attach_range), 7..20);
}

#[test]
fn test_lazy_scalar_is_not_a_witness() {
    let index = index_with_base("f <- function() quote(y <- 1); quote <- 1");
    assert_eq!(index.diagnostics(), []);
    let index = index_with_base("f <- function() quote(y <- 1); quote <- identity");
    assert!(matches!(index.diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            reason: AmbiguityReason::LazyShadow { .. },
            ..
        }
    ]));
}

#[test]
fn test_private_writes_preserve_outer_scalar() {
    let results = [
        "local({ quote <- 2 })",
        "local({ quote <- identity })",
        "with(d, { quote <- 2 })",
    ]
    .map(|block| {
        let index = index_with_base(&format!("quote <- 1; {block}; quote(y <- 1)"));
        (index.export("y").count(), shadow_sites(&index))
    });
    assert_eq!(results, [(0, vec![]), (0, vec![]), (0, vec![])]);
}

#[test]
fn test_unidentified_scalar_is_not_a_witness() {
    let results = [
        "local({ quote <- 1 }, envir = e)",
        "evalq({ quote <- 1 }, unknown_env)",
    ]
    .map(|block| {
        let index = index_with_base(&format!("{block}; quote(y <- 1)"));
        (index.export("y").count(), shadow_sites(&index))
    });
    assert_eq!(results, [(0, vec![]), (0, vec![])]);
}

#[test]
fn test_unidentified_scalar_keeps_real_witness() {
    let source = "if (k) quote <- identity; evalq({ quote <- 1 }, unknown_env); quote(y <- 1)";
    let index = index_with_base(source);
    assert_eq!(shadow_sites(&index), [(
        source.len() - 13..source.len(),
        7..12
    )]);
}

#[test]
fn test_unconfirmed_inner_does_not_hide_witness() {
    let source = r#"if (k) local <- identity; with(d, { assign("local", f(), envir = e); local({ y <- 1 }) })"#;
    let index = index_with_base(source);
    assert_eq!(shadow_sites(&index), [(69..86, 7..12)]);
}

#[test]
fn test_current_evalq_same_and_enclosing_frame() {
    let results = ["evalq(y <- 1); y", "with(d, { evalq(y <- 1); y })"].map(|body| {
        let index = index_with_base(&format!("if (cond) evalq <- identity; {body}"));
        let [(scope, site, _)] = index.uses_of("y")[..] else {
            panic!("Expected a read of y")
        };
        (index.use_is_bound(scope, site), shadow_sites(&index))
    });
    assert_eq!(results, [(true, vec![]), (true, vec![])]);
}

#[test]
fn test_conditional_shadow_argument_treatment() {
    for (name, call, warn) in [
        ("quote", "quote(x)", false),
        ("quote", "quote(y <- 1)", true),
        ("local", "local({ y <- 1 })", true),
        ("evalq", "evalq(y <- 1)", false),
        ("evalq", "evalq(y <- 1, new.env())", true),
    ] {
        for prefix in [
            format!("if (k) {name} <- identity"),
            format!("if (k) {name} <- 1 else {name} <- identity"),
        ] {
            let Some(witness) = prefix.find(&format!("{name} <- identity")) else {
                panic!("Missing callable")
            };
            let columns = [call.to_string(), format!("with(d, {{ {call} }})")].map(|body| {
                let code = format!("{prefix}; {body}");
                let index = index_with_base(&code);
                let sites = shadow_sites(&index);
                for (range, binding) in &sites {
                    assert_eq!(&code[range.clone()], call);
                    assert_eq!(*binding, witness..witness + name.len());
                }
                sites.len()
            });
            assert_eq!((call, columns), (call, [usize::from(warn); 2]));
        }
    }
}

#[test]
fn test_omitted_else_supplies_null() {
    let index = index_with_base("quote <- if (k) 1; quote(y <- 1)");
    assert_eq!(
        (index.export("y").count(), shadow_sites(&index)),
        (0, vec![])
    );
}

#[test]
fn test_restricted_string_writer() {
    let source = "assign <- identity; f <- function() {p <- 'a.R'; do.call('assign', list('p', 'b.R')); source(p)}";
    let padded = with_many_file_bindings(source);
    assert_eq!([sourced_paths(source), sourced_paths(&padded)], [
        vec![String::from("a.R")],
        vec![String::from("a.R")]
    ]);
}

#[test]
fn test_source_dir_scalar() {
    let index = build_test_index("sourceDir <- 1; sourceDir('R')", DirResolver {
        files: vec![helper_resolution()],
    });
    assert_eq!(recorded_source_paths(&index).len(), 1);
}

#[test]
fn test_loop_witness_requires_a_reaching_callable() {
    let index = index_with_base("for (i in xs) { quote <- 1; quote(y <- 1); quote <- identity }");
    assert_eq!(index.diagnostics(), []);

    for suffix in [
        "quote <- 2",
        "quote <- identity; break",
        "quote <- identity; quote <- 2",
    ] {
        let index = index_with_base(&format!(
            "quote <- 1; for (i in xs) {{ quote(y <- 1); {suffix} }}"
        ));
        assert_eq!(index.diagnostics(), []);
    }
    let index =
        index_with_base("assign <- 1; for (i in xs) { assign('x', 1); x; assign <- identity }");
    let [(scope, site, _)] = index.uses_of("x")[..] else {
        panic!("Missing read")
    };
    let bindings = index.use_def_map(scope).bindings_at_use(site);
    assert_eq!(
        (bindings.definition_count(), bindings.may_be_unbound()),
        (1, true)
    );
}

#[test]
fn test_loop_back_edge_survives_either_conditional_arm() {
    let results = ["if (k) quote <- 2", "if (k) NULL else quote <- 2"].map(|branch| {
        let code = format!(
            "quote <- 1\nfor (i in xs) {{\n  {branch}\n  quote(y <- 1)\n  quote <- identity\n}}"
        );
        let index = index_with_base(&code);
        (index.export("y").count(), shadow_sites(&index))
    });
    assert_eq!(results, [
        (0, vec![(49..62, 65..70)]),
        (0, vec![(59..72, 75..80)]),
    ]);
}
