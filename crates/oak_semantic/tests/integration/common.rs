use std::ops::Range;
use std::sync::Arc;

use aether_parser::parse;
use aether_parser::RParserOptions;
use biome_rowan::TextSize;
use oak_semantic::build_index;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::stubs::bundled_declarations;
use oak_semantic::stubs::parse_stub;
use oak_semantic::Declaration;
use oak_semantic::ImportsResolver;
use oak_semantic::NoopImportsResolver;

use crate::resolvers::TestImportsResolver;

pub(crate) fn index(source: &str) -> SemanticIndex {
    build_with(source, NoopImportsResolver::new(bundled_declarations()))
}

/// The packages of the attach candidates reaching the use at `start`, in
/// slot order.
pub(crate) fn candidate_packages(index: &SemanticIndex, start: TextSize) -> Vec<String> {
    index
        .attach_candidates_at_start(start)
        .iter()
        .map(|&slot| match index.semantic_calls()[slot].kind() {
            SemanticCallKind::Attach { package, .. } => package.clone(),
            SemanticCallKind::Source { .. } => panic!("Candidate slot {slot} is not an attach"),
        })
        .collect()
}

/// Require syntax errors and index the source, as for an incomplete editor buffer.
pub(crate) fn index_with_errors(source: &str) -> SemanticIndex {
    let parsed = parse(source, RParserOptions::default());
    assert!(parsed.has_errors());
    build_index(
        &parsed.tree(),
        NoopImportsResolver::new(bundled_declarations()),
    )
}

/// Build with base attached. Attach recognition (`library()`/`require()`) runs
/// on the resolve path now, so it needs a resolver that resolves base, unlike
/// the resolver-independent `source()` recognition the `index()` helper covers.
pub(crate) fn index_with_base(source: &str) -> SemanticIndex {
    build_with(source, TestImportsResolver::with_base())
}

/// Build with `packages` attached (plus base), for package-contributed effects
/// like magrittr's `%<>%` operator.
pub(crate) fn index_with_attached(source: &str, packages: &[&str]) -> SemanticIndex {
    build_with(source, TestImportsResolver::with_attached(packages))
}

pub(crate) fn index_with_base_exporting_local(source: &str) -> SemanticIndex {
    build_with(
        source,
        TestImportsResolver::with_base().with_exports("base", &["local"]),
    )
}

/// Build with an arbitrary resolver, for cases the helpers above don't cover.
pub(crate) fn build_with(source: &str, resolver: impl ImportsResolver) -> SemanticIndex {
    let parsed = parse(source, RParserOptions::default());

    if parsed.has_errors() {
        panic!("source has syntax errors: {source}");
    }

    build_index(&parsed.tree(), resolver)
}

pub(crate) fn semantic_call_kinds(index: &SemanticIndex) -> Vec<&SemanticCallKind> {
    index.semantic_calls().iter().map(|c| c.kind()).collect()
}

pub(crate) fn shadow_sites(index: &SemanticIndex) -> Vec<(Range<usize>, Range<usize>)> {
    index
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            let SemanticDiagnostic::AmbiguousCalleeResolution {
                call_range,
                reason: AmbiguityReason::ConditionalShadow { binding_range },
                ..
            } = diagnostic
            else {
                panic!("Expected a conditional shadow: {diagnostic:?}")
            };
            (Range::from(*call_range), Range::from(*binding_range))
        })
        .collect()
}

/// The single `DefinitionKind::Assign` def in a file, or `None`.
pub(crate) fn only_assign_def(index: &SemanticIndex) -> Option<&DefinitionKind> {
    let file = ScopeId::from(0);
    let mut defs = index
        .definitions(file)
        .iter()
        .map(|(_, def)| def.kind())
        .filter(|kind| matches!(kind, DefinitionKind::Assign { .. }));
    let first = defs.next();
    assert!(defs.next().is_none());
    first
}

/// The declaration of the one function `text` binds, written as a stub
/// statement, for resolvers that stand in another callee.
pub(crate) fn test_declaration(text: &str) -> Arc<Declaration> {
    let parsed = parse(text, RParserOptions::default());
    assert!(!parsed.has_errors());
    let stub = parse_stub(&parsed.tree());
    assert_eq!(stub.diagnostics(), &[]);
    let mut declarations = stub.declarations();
    let Some((_, declaration)) = declarations.next() else {
        panic!("no declaration in {text}");
    };
    assert!(declarations.next().is_none());
    Arc::clone(declaration)
}
