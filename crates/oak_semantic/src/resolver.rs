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

/// The context of a `source()` call. [`ImportsResolver::resolve_source()`]
/// can use it to distinguish a deferred reload from a loading cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceContext {
    /// The scan treats the call as part of loading the file. It reached
    /// the call at file scope outside a lazy region or by evaluating
    /// helpers from there.
    Loading,
    /// The scan didn't reach the call as part of loading the file. R may
    /// still run it during the load, for example in an `on.exit()` handler
    /// or a default argument. R can also call functions the scan doesn't
    /// enter, such as a helper with `...` or a function literal passed to
    /// `lapply()` or called where it's defined.
    Deferred,
}

/// Why [`ImportsResolver::resolve_source()`] returned no resolution. The
/// scan acts differently on each: only a missing file falls back to a
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceMiss {
    /// No file is known at the path.
    NotFound,
    /// The path names the file being indexed, from a
    /// [`SourceContext::Deferred`]. Following it would require the
    /// exports the scan is computing, so the resolver doesn't.
    DeferredSelf,
}

/// The result of resolving a `source()` call. Returned by
/// [`ImportsResolver::resolve_source`].
#[derive(Clone)]
pub struct SourceResolution {
    /// The resolved URL of the sourced file.
    pub url: Url,

    /// [`ImportsResolver`] implementations must report each exported name's
    /// coverage at the end of the target file. Supply one entry per name,
    /// not one per write, even if several definitions reach the end.
    ///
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
    pub constants: FxHashMap<String, ExportFact<Value>>,
    /// Lookup-independent kinds when bound, including non-constant scalars.
    pub callees: FxHashMap<String, ExportFact<CalleeKind>>,
}

/// An exported constant or callee kind and the condition under which a
/// `source()` call can rely on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportFact<T> {
    // Read through `indexed()` or `holds_in()`, which say whose frame the
    // reader assumes.
    fact: T,
    /// If set, the fact depends on a global write also changing the file's
    /// own frame. Suppose `mid.R` sets `p <- "inner.R"`, runs
    /// `local(source("leaf.R"))`, then copies `p` to `q`. If `leaf.R`
    /// writes `p`, `q` gets that value when `mid.R` runs globally. With
    /// `local(source("mid.R", local = TRUE))`, the block's `p` still holds
    /// `"inner.R"`, so `q` gets that instead.
    pub requires_global_frame: bool,
}

impl<T> ExportFact<T> {
    pub fn new(fact: T, requires_global_frame: bool) -> Self {
        Self {
            fact,
            requires_global_frame,
        }
    }

    /// The fact as the file's own index established it. For readers of
    /// that index, and for a reader importing a fact whose
    /// [`Self::holds_in()`] check another step already made.
    pub fn indexed(&self) -> &T {
        &self.fact
    }

    /// Returns the fact if the destination meets its frame requirement.
    /// A caller importing the fact into another frame must check this.
    /// Pass `true` only when the file runs in the global environment.
    pub fn holds_in(&self, global_frame: bool) -> Option<&T> {
        (global_frame || !self.requires_global_frame).then_some(&self.fact)
    }
}

/// Writes other than exported bindings, reported by the sourced file's
/// index ([`SemanticIndex::export_writes()`]).
///
/// A name can have several [`WriteKinds`], even if the file also exports it.
/// [`Self::incomplete()`] records which kinds have unidentified targets.
///
/// [`SemanticIndex::export_writes()`]: crate::semantic_index::SemanticIndex::export_writes
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportWrites {
    // An empty entry would compare unequal to an absent one even though
    // `kinds()` would give the same answer.
    names: FxHashMap<String, WriteKinds>,
    incomplete: WriteKinds,
}

/// How sourcing a file may write a name. The flags can overlap. For example,
/// a delayed write in a globally sourced file can be both [`Self::LAZY`] and
/// [`Self::GLOBAL`] in the sourcing script's report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteKinds(u8);

impl WriteKinds {
    /// The file may write the name in its own frame but exports no binding
    /// for it. This includes writes from sourced files and writes the scan
    /// can't confine to one frame, such as `assign(..., inherits = TRUE)`
    /// inside `local()`.
    /// A binding known to be private to the block doesn't count. A dynamic
    /// name in `assign(nm, v)` makes this kind incomplete.
    pub const NON_EXPORTED: Self = Self(1 << 0);

    /// A closure defined in the file, or in a file it sources, may assign the
    /// name in an enclosing frame, with `<<-` or `assign(inherits = TRUE)`,
    /// whenever it runs, long after the `source()` call returns. Incomplete
    /// if a target cannot be decoded.
    ///
    /// Also covers delayed writes from sourced files when the scan can't
    /// track their global destination. Like `<<-`, these can affect later
    /// reads outside the calling frame.
    ///
    /// Also covers an `assign()` whose environment is not the caller's
    /// frame, as in `assign(nm, v, envir = globalenv())`, whether the name
    /// is literal or static.
    pub const SUPER: Self = Self(1 << 1);

    /// A write in the file's top-level code may assign the name after the
    /// file ends, in the frame the file runs in. In
    /// `delayedAssign("x", p <- v)`, forcing `x` later in that frame writes
    /// `p`. Incomplete after an unknown write in a call argument.
    pub const LAZY: Self = Self(1 << 2);

    /// A call such as `source("a.R")` or `assign("p", v, envir = globalenv())`
    /// may write the name globally even if the file runs in a private frame.
    /// A plain `p <- v` writes only to the frame it runs in, so it neither
    /// sets this flag nor cancels an earlier global write.
    ///
    /// The report includes calls in eager `local()` blocks but not function
    /// bodies. Even `source(local = TRUE)` forwards the sourced file's global
    /// writes. This kind is incomplete if the scan can't identify all global
    /// targets.
    pub const GLOBAL: Self = Self(1 << 3);

    /// A write in the file's top-level code may reach a frame other than
    /// the one the file runs in, its lexical parents or the global
    /// environment, because the scan can't place it. In `assign("p", v,
    /// envir = e)`, `evalq(p <- v, e)` or `eval(quote(p <- v), e)`, `e` can
    /// be any frame, including a block of a file that sources this one
    /// globally. So can a global environment that another argument may
    /// replace before the call reads it. The kind is independent of the
    /// others: a later binding of the name, a global write or forwarding
    /// through `source()` doesn't remove it.
    ///
    /// Like [`Self::GLOBAL`], the report includes calls in eager `local()`
    /// blocks but not function bodies, and forwards the kind from sourced
    /// files. It is incomplete if such a write has an unidentified target,
    /// or if any write target of the file depends on a lookup a sourcing
    /// file may resolve differently.
    pub const UNPLACED: Self = Self(1 << 4);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns `true` if `self` and `other` share at least one kind.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl ExportWrites {
    /// Writes of a file whose index can't tell what it writes.
    pub fn unknown() -> ExportWrites {
        ExportWrites {
            names: FxHashMap::default(),
            incomplete: WriteKinds::NON_EXPORTED
                .union(WriteKinds::LAZY)
                .union(WriteKinds::GLOBAL),
        }
    }

    /// Record that `kinds` may write each name of `targets`, and other names
    /// too if `targets` is incomplete.
    pub fn add_targets(&mut self, kinds: WriteKinds, targets: NameSet) {
        if kinds.is_empty() {
            return;
        }
        if targets.is_incomplete() {
            self.incomplete.insert(kinds);
        }
        for name in targets.into_names() {
            self.names.entry(name).or_default().insert(kinds);
        }
    }

    /// The kinds recorded for `name`. An empty result doesn't rule out a
    /// write with an unidentified target (see [`Self::incomplete()`]).
    pub fn kinds(&self, name: &str) -> WriteKinds {
        self.names.get(name).copied().unwrap_or_default()
    }

    /// Every named target with the kinds of write that may assign it, in no
    /// particular order.
    pub fn targets(&self) -> impl Iterator<Item = (&str, WriteKinds)> {
        self.names
            .iter()
            .map(|(name, kinds)| (name.as_str(), *kinds))
    }

    /// The kinds for which [`Self::targets()`] may omit names.
    pub fn incomplete(&self) -> WriteKinds {
        self.incomplete
    }

    /// Whether a closure or a forced promise may overwrite `name` after the
    /// file finishes, so callers can't rely on its value at file exit.
    pub fn may_write_after_exit(&self, name: &str) -> bool {
        self.kinds(name)
            .intersects(WriteKinds::SUPER.union(WriteKinds::LAZY))
    }

    /// Sourcing the file may bind a name that neither its exports nor these
    /// writes list. This does not invalidate values of unrelated named bindings.
    ///
    /// An incomplete [`WriteKinds::GLOBAL`] counts because the file may run
    /// in the global environment itself.
    pub fn has_dynamic_exports(&self) -> bool {
        !self.incomplete.is_empty()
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
        self.candidate_arc().map(AsRef::as_ref)
    }

    /// [`Self::candidate()`], shared rather than borrowed.
    pub(crate) fn candidate_arc(&self) -> Option<&Arc<Declaration>> {
        match self {
            Self::Settled(declaration) => declaration.as_ref(),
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
    /// Returns [`SourceMiss::NotFound`] when the target can't be located.
    ///
    /// In [`SourceContext::Deferred`], a resolver that knows the path
    /// names the file being indexed returns [`SourceMiss::DeferredSelf`].
    fn resolve_source(
        &mut self,
        path: &str,
        context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss>;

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

    /// Whether the scan can treat the file frame as the global environment.
    /// If so, a global `source()` inside a `local()` block can overwrite
    /// the script's bindings. Another script sourcing this file doesn't
    /// change how the scan indexes it.
    ///
    /// The answer makes the index depend on loader membership, so the scan
    /// asks only when a decision needs it. Repeated calls must be cheap.
    ///
    /// Defaults to `false`, which treats such writes as untracked.
    fn file_frame_is_global(&self) -> bool {
        false
    }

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
    fn resolve_source(
        &mut self,
        _path: &str,
        _context: SourceContext,
    ) -> Result<SourceResolution, SourceMiss> {
        Err(SourceMiss::NotFound)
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
        // Contract: `NoopImportsResolver` returns `SourceMiss::NotFound` for
        // every input.
        // The builder's behavior under this contract is exercised by
        // every builder test that uses the default `index()` helper
        // (see `tests/builder.rs`), but the contract itself is named
        // here so a change to the trait method's signature can't
        // silently break it.
        let mut resolver = NoopImportsResolver::new(bundled_declarations());
        let context = SourceContext::Loading;
        for path in ["", "relative.R", "/abs/path.R", "../../up.R"] {
            assert_eq!(
                resolver.resolve_source(path, context).err(),
                Some(SourceMiss::NotFound)
            );
        }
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
