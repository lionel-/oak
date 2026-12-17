use std::ops::Range;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use url::Url;

use crate::declaration::Declaration;
use crate::effects::DeclarationTable;
use crate::effects::DirWalk;
use crate::name_set::NameSet;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::FrameCoverage;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::UseKind;
use crate::value::Value;

/// The result of resolving a `source()` call. Returned by
/// [`ImportsResolver::resolve_source`].
#[derive(Clone)]
pub struct SourceResolution {
    /// The resolved URL of the sourced file.
    pub url: Url,

    /// The resolver reports each binding's coverage within the target file.
    /// The scan combines it with call coverage and caches the result relative
    /// to the caller for the definition walk.
    pub exports: Vec<(String, Option<PathCoverage>)>,

    /// Package names from `library()` directives in the sourced file
    /// (and transitively from files it sources).
    pub packages: Vec<String>,

    /// What sourcing the file may write besides binding `exports`.
    pub writes: ExportWrites,

    /// Constants held by exported names when the file ends (see
    /// [`SemanticIndex::export_values()`](crate::semantic_index::SemanticIndex::export_values)).
    /// Values computed through import lookups are excluded because callees
    /// may resolve differently in the sourcing file.
    pub constants: FxHashMap<String, Value>,
    /// Lookup-independent kinds when bound, including non-constant scalars.
    pub callees: FxHashMap<String, CalleeKind>,
}

/// Writes other than exported bindings, reported by the sourced file's
/// index ([`SemanticIndex::export_writes()`]).
///
/// [`SemanticIndex::export_writes()`]: crate::semantic_index::SemanticIndex::export_writes
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportWrites {
    /// Names the file's top-level code may write without exporting them.
    /// Includes names bound inside `local()` bodies and names reported as
    /// writes by sourced files. The set is incomplete when the scan cannot
    /// identify a target, as in `assign(nm, v)` with a dynamic `nm`.
    pub non_exported_targets: NameSet,

    /// Names that closures defined in the file, or in the files it sources,
    /// may assign in an enclosing frame, with `<<-` or
    /// `assign(inherits = TRUE)`, whenever they run, long after the
    /// `source()` call returns. The set is incomplete if a target cannot be
    /// decoded.
    ///
    /// Also holds the lazy write targets of files sourced into the global
    /// environment from a child frame, since their delayed writes land in
    /// a frame the child's scan doesn't track.
    pub super_targets: NameSet,

    /// Names a write in the file's top-level code may assign after the file
    /// ends, in the frame the file runs in. In `delayedAssign("x", p <- v)`,
    /// forcing `x` later in that frame writes `p`. The set is incomplete after an
    /// unknown write in a call argument.
    pub lazy_targets: NameSet,
}

impl ExportWrites {
    /// Writes of a file whose index can't tell what it writes.
    pub fn unknown() -> ExportWrites {
        ExportWrites {
            non_exported_targets: NameSet::incomplete(),
            super_targets: NameSet::default(),
            lazy_targets: NameSet::incomplete(),
        }
    }

    /// Sourcing the file may bind a name that neither its exports nor these
    /// writes list. This does not invalidate values of unrelated named bindings.
    pub fn has_dynamic_exports(&self) -> bool {
        self.non_exported_targets.is_incomplete() ||
            self.super_targets.is_incomplete() ||
            self.lazy_targets.is_incomplete()
    }
}

/// What one attach site contributes to lookup on a realizable path.
/// Only a known winning supplier is evidence for a diagnostic. Its
/// declaration may be absent: an undeclared export uses ordinary argument
/// evaluation.
#[derive(Debug)]
pub enum AttachLookup {
    Supplier {
        site: usize,
        declaration: Option<Arc<Declaration>>,
    },
    NotSupplier,
    Incomplete,
}

/// A package that an attach brings onto the search path and that may bind
/// a name.
#[derive(Debug, Clone)]
pub struct AttachBinder {
    pub package: String,
    pub declaration: BinderDeclaration,
}

/// What the metadata establishes about the function an [`AttachBinder`]
/// binds.
#[derive(Debug, Clone)]
pub enum BinderDeclaration {
    /// Oak cannot establish that the package binds the name, or cannot
    /// settle its declaration.
    Unsettled,
    /// A binding without a declaration, which evaluates its arguments as
    /// usual.
    Ordinary,
    Declared(Arc<Declaration>),
}

/// A package can re-export a declared function or supply its own binding.
/// Only a settled lookup authorizes an exact value. A disputed handler
/// still determines argument scopes. A possible writer contributes possible
/// writes, including those found by resolving a source path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportedEffects {
    Settled(Option<Arc<Declaration>>),
    Disputed(Arc<Declaration>),
    PossibleWriter(Arc<Declaration>),
}

impl ImportedEffects {
    pub(crate) fn candidate(&self) -> Option<&Declaration> {
        match self {
            Self::Settled(declaration) => declaration.as_deref(),
            Self::Disputed(handler) | Self::PossibleWriter(handler) => Some(handler),
        }
    }

    /// Only a selected handler determines the treatment of arguments.
    pub(crate) fn handler(&self) -> Option<&Declaration> {
        if matches!(self, Self::PossibleWriter(_)) {
            return None;
        }
        self.candidate()
            .filter(|declaration| declaration.is_semantic())
    }
}

/// Resolves the imports of the file currently being indexed.
///
/// The builder owns local definitions (it's building them as it walks).
/// Anything visible to the file from outside (`source()` injections,
/// `library()` attaches, NAMESPACE imports, the default search path) is
/// an import, and the builder consults this trait whenever it needs to
/// know about one. Concrete impls live in their host crate:
///
/// - [`NoopImportsResolver`]: no imports. The builder records local definitions
///   and `source()` call sites but injects no cross-file bindings. Suitable
///   for isolated indexing (CLI tools, unit tests).
/// - `oak_db::SalsaImportsResolver`: salsa-backed lookup against the source graph.
///
/// The builder uses these queries:
///
/// - [`resolve_source`](ImportsResolver::resolve_source) is the bulk
///   query, "enumerate every name this `source("path")` brings in," used
///   to inject `DefinitionKind::Import` entries at each source() offset.
/// - [`resolve_effects`](ImportsResolver::resolve_effects) resolves a name
///   against imports, distinguishing a direct call from a value read.
/// - [`resolve_qualified_effects`](ImportsResolver::resolve_qualified_effects)
///   resolves the declaration of a `pkg::fn` or `pkg:::fn` callee against a
///   named package.
/// - [`binding_package()`](ImportsResolver::binding_package) names the
///   package supplying the first cross-file binding of a name on the search
///   path.
/// - [`package_exists`](ImportsResolver::package_exists) tells whether a
///   `library()`/`require()` target resolves to an installed package.
/// - [`declarations()`](ImportsResolver::declarations) gives the table of
///   package declarations the builder consults by function name.
pub trait ImportsResolver {
    /// Resolve a `source("path")` call to the target file's exported names
    /// and transitive `library()` attachments. The path is the decoded
    /// string found by static evaluation, whether written as a literal or
    /// read from a binding. The resolver is responsible for anchoring it
    /// (workspace root, calling file's directory, ...).
    /// Returns `None` when the target can't be located.
    fn resolve_source(&mut self, path: &str) -> Option<SourceResolution>;

    /// Resolve a directory path to one resolution per R file in load order.
    /// `path` uses the same anchor as [`resolve_source`]. `walk` determines
    /// whether nested directories are included.
    ///
    /// [`resolve_source`]: ImportsResolver::resolve_source
    fn resolve_source_dir(&mut self, path: &str, walk: DirWalk) -> Vec<SourceResolution> {
        let _ = (path, walk);
        Vec::new()
    }

    /// Look up `name` as a callee or value. `attached` lists
    /// packages in attach order, not lookup priority order. The builder
    /// supplies it because querying the file's semantic index while building
    /// that same index would create a cycle.
    fn resolve_effects(
        &mut self,
        _name: &str,
        _kind: UseKind,
        _attached: &[String],
    ) -> ImportedEffects {
        ImportedEffects::Settled(None)
    }

    /// Continue after the file's own contribution. A resolver with no
    /// loader siblings starts in the enclosing frame.
    fn resolve_after_local(
        &mut self,
        name: &str,
        kind: UseKind,
        attached: &[String],
        _coverage: FrameCoverage,
    ) -> ImportedEffects {
        self.resolve_effects(name, kind, attached)
    }

    /// Resolve an exported callee `pkg::fn` to its declaration.
    fn resolve_qualified_effects(&self, package: &str, name: &str) -> ImportedEffects {
        ImportedEffects::Settled(self.declarations().lookup(package, name))
    }

    /// Resolve `pkg:::fn`. A resolver with export metadata can bypass the
    /// export list here without changing which package owns the declaration.
    fn resolve_internal_effects(&self, package: &str, name: &str) -> ImportedEffects {
        self.resolve_qualified_effects(package, name)
    }

    /// The declarations of every package the host knows, by function name.
    ///
    /// The table must contain every declaration that
    /// [`resolve_effects()`](ImportsResolver::resolve_effects),
    /// [`resolve_qualified_effects()`](ImportsResolver::resolve_qualified_effects) and
    /// [`resolve_internal_effects()`](ImportsResolver::resolve_internal_effects)
    /// can return, under the callee name it is returned for. The builder
    /// relies on this in two ways:
    ///
    /// - The scan skips package lookup if no package declares the name.
    ///   If every declaration adds argument lookups and has no effect entries,
    ///   the scan searches only when an argument might name a writer.
    ///   If the scan cannot tell which package an attach supplies, it takes
    ///   every declaration of the name and an ordinary function as the
    ///   possible callees.
    /// - The write prepasses check bare names against every declaration
    ///   of that name. For qualified calls they first check whether any
    ///   declaration has the relevant effect, then ask the resolver about
    ///   that package. A missing table entry can let a writer escape both
    ///   the file-wide and the argument write checks.
    fn declarations(&self) -> &DeclarationTable;

    /// The package supplying the first cross-file binding of `name` on the
    /// search path. For a name imported through NAMESPACE `importFrom`, this
    /// is the package it's imported from. `None` when a file binding comes
    /// first or nothing binds `name`. `attached` is as for
    /// [`resolve_effects`](ImportsResolver::resolve_effects).
    ///
    /// Defaults to `None`, making no claim without export data.
    fn binding_package(&mut self, name: &str, attached: &[String]) -> Option<String> {
        let _ = (name, attached);
        None
    }

    /// Look up `name` on the ordered `attached` path and identify whether
    /// a site in `changed` introduced the winner (directly or through Depends).
    /// A supplier identifies its site by absolute index into `attached`.
    fn attach_lookup(
        &mut self,
        _name: &str,
        _kind: UseKind,
        _attached: &[String],
        _changed: Range<usize>,
    ) -> AttachLookup {
        AttachLookup::Incomplete
    }

    /// Every package that attaching `attached` in order brings in, including
    /// dependencies, and that may bind `name`, in lookup order. Packages
    /// attached before the file are not brought in. Unlike
    /// [`attach_lookup()`](ImportsResolver::attach_lookup), this continues
    /// past the first binder, and a binder Oak cannot establish keeps its
    /// place. `None` if the walk cannot list the packages.
    fn attach_binders(
        &mut self,
        _name: &str,
        _kind: UseKind,
        _attached: &[String],
    ) -> Option<Vec<AttachBinder>> {
        None
    }

    /// Can an optional attach introduce a binding of `name`, including through
    /// dependencies? A missing answer cannot establish that lookup is unchanged.
    /// This is a veto on exactness, not evidence for a diagnostic.
    fn attach_may_bind(&mut self, _package: &str, _name: &str, _kind: UseKind) -> bool {
        true
    }

    /// Whether `package` resolves to an installed package. Defaults to
    /// `true`: a resolver that can't answer this must not produce false
    /// "not installed" diagnostics.
    fn package_exists(&mut self, package: &str) -> bool {
        let _ = package;
        true
    }
}

/// Resolver with no imports. The builder skips all cross-file injection,
/// which is the desired behavior when callers don't have or don't want
/// cross-file context. Qualified callees and the builder's spelling-only
/// questions still read `declarations`.
pub struct NoopImportsResolver<'a> {
    declarations: &'a DeclarationTable,
}

impl<'a> NoopImportsResolver<'a> {
    pub fn new(declarations: &'a DeclarationTable) -> Self {
        Self { declarations }
    }
}

impl ImportsResolver for NoopImportsResolver<'_> {
    fn resolve_source(&mut self, _path: &str) -> Option<SourceResolution> {
        None
    }

    fn declarations(&self) -> &DeclarationTable {
        self.declarations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::bundled_declarations;

    #[test]
    fn test_noop_imports_resolver_returns_none() {
        // Contract: `NoopImportsResolver` returns `None` for every input.
        // The builder's behavior under this contract is exercised by
        // every builder test that uses the default `index()` helper
        // (see `tests/builder.rs`), but the contract itself is named
        // here so a change to the trait method's signature can't
        // silently break it.
        let mut resolver = NoopImportsResolver::new(bundled_declarations());
        assert!(resolver.resolve_source("").is_none());
        assert!(resolver.resolve_source("relative.R").is_none());
        assert!(resolver.resolve_source("/abs/path.R").is_none());
        assert!(resolver.resolve_source("../../up.R").is_none());
    }

    #[test]
    fn test_noop_imports_resolver_has_no_binding_package() {
        // Without export data, no `<<-` target is reported as locked, even for
        // base names.
        let mut resolver = NoopImportsResolver::new(bundled_declarations());
        assert!(resolver.binding_package("local", &[]).is_none());
        assert!(resolver
            .binding_package("runApp", &["shiny".to_string()])
            .is_none());
    }
}
