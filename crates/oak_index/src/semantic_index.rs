use std::iter;
use std::sync::Arc;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
pub(crate) use cross_file::AttachCandidates;
pub(crate) use cross_file::AttachOccurrence;
pub use cross_file::AttachRegion;
pub(crate) use cross_file::AttachSite;
pub use cross_file::CalleeContinuation;
pub use cross_file::CalleeDependency;
pub use cross_file::CalleeSite;
pub use cross_file::CalleeUsage;
pub(crate) use cross_file::CandidateSlots;
pub use cross_file::FrameCoverage;
pub use cross_file::NamespaceAccess;
pub use cross_file::NamespaceAccessKind;
pub use cross_file::PathCoverage;
pub use cross_file::SemanticCall;
pub use cross_file::SemanticCallKind;
pub use cross_file::SourceRank;
pub use diagnostic::AmbiguityReason;
pub use diagnostic::ResourceDenial;
pub use diagnostic::ResourceLimit;
pub use diagnostic::SemanticDiagnostic;
use oak_index_vec::define_index;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
pub(crate) use scope::CapturedRegion;
pub use scope::CapturedRegions;
pub use scope::EvalEnv;
pub use scope::EvalTiming;
pub use scope::Scope;
pub use scope::ScopeId;
pub use scope::ScopeKind;
use smallvec::SmallVec;
pub use symbol::ArgumentLookup;
pub use symbol::CalleeKind;
pub use symbol::Definition;
pub use symbol::DefinitionId;
pub use symbol::DefinitionKind;
pub use symbol::Occurrence;
pub use symbol::OccurrenceUses;
pub use symbol::ScopedUseId;
pub use symbol::Symbol;
pub use symbol::SymbolFlags;
pub use symbol::SymbolId;
pub use symbol::SymbolTable;
pub(crate) use symbol::SymbolTableBuilder;
pub use symbol::Use;
pub use symbol::UseId;
pub use symbol::UseKind;
pub(crate) use symbol::UseRole;
use url::Url;

use crate::resolver::ExportFact;
use crate::resolver::ExportWrites;
use crate::source_operation::SelectedLink;
use crate::source_operation::SelectedNode;
#[cfg(feature = "testing")]
use crate::source_operation::SelectionCounts;
use crate::source_operation::SourceOperations;
use crate::source_operation::SourceSelection;
use crate::use_def_map::Bindings;
use crate::use_def_map::SourceCallBindings;
use crate::use_def_map::UseDefMap;
use crate::value::Value;

pub(super) mod builder;
mod cross_file;
mod diagnostic;
mod scope;
mod symbol;

// Scope-local enclosing snapshot identifier
define_index!(EnclosingSnapshotId);

// One `SemanticIndex` per R source file. This reflects the physical reality of
// a single file. Cross-file resolution (e.g. package namespaces, sourced
// scripts) is a separate concern handled by layers above this.
// Consequently, `ScopeId(0)` is always the top-level scope of a file.
//
// Scopes, symbol tables, definitions, and uses are stored in parallel arrays
// (all indexed by `ScopeId`) rather than bundled into a single struct, so
// that each can be cached and invalidated independently (when salsa is
// introduced).
#[derive(Debug)]
#[cfg_attr(feature = "salsa", derive(salsa::SalsaValue))]
#[cfg_attr(feature = "testing", derive(PartialEq, Eq))]
pub struct SemanticIndex {
    scopes: IndexVec<ScopeId, Scope>,

    // `Arc` lets `oak_db`'s per-scope queries, such as `Scope::symbol_table()`,
    // return these tables without copying them. Salsa can compare shared
    // tables by pointer before comparing their contents.
    symbol_tables: IndexVec<ScopeId, Arc<SymbolTable>>,

    // Flat per-scope lists of definition and use sites. These support rename
    // and go-to-definition by letting us find all sites for a given symbol
    // without control-flow analysis.
    //
    // In ty, definitions are salsa-tracked `Definition<'db>` structs (stored
    // in `definitions_by_node`), and use sites are tracked via `AstIds`
    // (a per-scope map from AST node positions to `ScopedUseId`). When we
    // introduce salsa, these lists may be restructured to match.
    //
    // Use-def maps layer on top of these lists. A use-def map tracks which
    // definitions reach each use through control flow, referencing
    // `DefinitionId` and `UseId` indices into these arenas.
    definitions: IndexVec<ScopeId, IndexVec<DefinitionId, Definition>>,
    uses: IndexVec<ScopeId, Arc<IndexVec<UseId, Use>>>,

    // Per-scope flow-sensitive map from each use site to the set of
    // definitions that can reach it. Built alongside the other arrays
    // during the tree walk. `Arc`-wrapped for fast Salsa comparisons.
    use_def_maps: IndexVec<ScopeId, Arc<UseDefMap>>,

    // For each free variable in a nested scope, the chain of ancestor scopes
    // that bind it, innermost first, each paired with its snapshot.
    enclosing_snapshots:
        FxHashMap<EnclosingSnapshotKey, SmallVec<[(ScopeId, EnclosingSnapshotId); 1]>>,

    // Cross-file call sites recorded during indexing, such as `library()`
    // attachments or `source()` injections.
    semantic_calls: Vec<SemanticCall>,
    has_attaches: bool,
    partial_attach_slots: Option<Vec<usize>>,
    attach_candidates: CandidateSlots,
    has_dynamic_attach: bool,
    has_dynamic_source: bool,

    // Imported callees whose resolution influenced effect recognition or
    // static evaluation, including lookups that found no applicable handler.
    callee_dependencies: Vec<CalleeDependency>,

    // Namespace accesses recorded during indexing, i.e. `package::symbol` or
    // `package:::symbol`
    namespace_accesses: Vec<NamespaceAccess>,

    // Diagnostics surfaced during indexing, for downstream consumers to turn
    // into user-facing diagnostics.
    diagnostics: Vec<SemanticDiagnostic>,

    // The file scope's exit flow state: for each top-level symbol, the
    // definitions still in effect once the file has run top to bottom. This is
    // the file's exports (see `exports()`). Only the file scope's exit state is
    // ever needed, so we keep this one copy rather than per-scope state.
    final_bindings: IndexVec<SymbolId, Bindings>,

    // What a file sourcing this one learns besides the exported names. See
    // `export_writes()`, `export_values()` and `export_callee()`.
    sourced_report: SourcedReport,
    independent_skips: FxHashMap<(ScopeId, DefinitionId), CalleeKind>,

    source_calls: SourceCallBindings,
    source_operations: SourceOperations,

    // See `SemanticIndex::also_captured()`.
    also_captured: Box<[TextRange]>,

    // See `SemanticIndex::body_global_import_owner()`. Each import with the
    // body that owns it, sorted by definition.
    body_global_imports: Box<[(DefinitionId, ScopeId)]>,

    // Sorted by call head for binary search in `observed_skip()`.
    // Storing skips separately keeps `Use` at 16 bytes.
    observed_skips: Box<[((ScopeId, UseId), ScopeId)]>,

    // See `SemanticIndex::observed_private_sources()`.
    observed_private_sources: Box<[Url]>,

    // See `SemanticIndex::resource_denial()`.
    resource_denial: Option<ResourceDenial>,

    // See `SemanticIndex::deferred_self_reload()`.
    deferred_self_reload: Option<TextRange>,

    // See `SemanticIndex::static_reads()`.
    #[cfg(feature = "testing")]
    static_reads: Vec<(TextRange, Value)>,

    // See `SemanticIndex::retained_exit_attaches()`.
    #[cfg(feature = "testing")]
    retained_exit_attaches: usize,
}

impl SemanticIndex {
    fn normalize_also_captured(mut ranges: Vec<TextRange>) -> Box<[TextRange]> {
        ranges.sort_unstable_by_key(|range| (range.start(), range.end()));
        ranges.dedup();
        ranges.into()
    }

    fn normalize_body_global_imports(
        mut imports: Vec<(DefinitionId, ScopeId)>,
    ) -> Box<[(DefinitionId, ScopeId)]> {
        imports.sort_unstable();
        imports.into()
    }

    fn normalize_observed_skips(
        mut skips: Vec<((ScopeId, UseId), ScopeId)>,
    ) -> Box<[((ScopeId, UseId), ScopeId)]> {
        skips.sort_unstable();
        skips.into()
    }

    /// The outermost scope where the scan skipped a non-function at this
    /// call head, or `None` if the index records no skip for this use.
    /// Lookup continues past that scope and all intervening scopes.
    ///
    /// In `h <- function(p) p(); h(1)`, `p()` skips the parameter and
    /// looks for an outer function. Another call to `h()` can pass a
    /// function, so the parameter remains a candidate for `p()`.
    pub fn observed_skip(&self, scope: ScopeId, use_id: UseId) -> Option<ScopeId> {
        if self.observed_skips.is_empty() {
            return None;
        }
        let position = self
            .observed_skips
            .binary_search_by_key(&(scope, use_id), |(head, _)| *head)
            .ok()?;
        Some(self.observed_skips[position].1)
    }

    fn normalize_observed_private_sources(mut sources: Vec<Url>) -> Box<[Url]> {
        sources.sort();
        sources.dedup();
        sources.into()
    }

    /// Files that `source()` loads into its caller's frame or an untracked
    /// frame during helper evaluation. A file appears here if at least one
    /// such call has no [`SemanticCallKind::Source`] record for that file.
    /// URLs are sorted and unique.
    ///
    /// For example, in `f <- function(p) source(p, local = TRUE); f("a.R")`,
    /// `a.R` runs in the frame of `f()`. The body scan doesn't know the
    /// value of `p`, so only evaluating `f("a.R")` reveals the path.
    ///
    /// The URLs connect files for rename and unknown-name checks. Never use
    /// them for lookup. They don't say which frame supplies a name in the
    /// sourced file. For example, if `local()` might be `identity()`, Oak
    /// can't tell whether the block has its own frame.
    pub fn observed_private_sources(&self) -> &[Url] {
        &self.observed_private_sources
    }

    /// The first helper call the scan refused because of a work limit.
    /// The scan visits top-level code first, then each lazy body as the
    /// walk reaches it. Imports that only evaluation would reveal may be
    /// missing here and in files that use this file's exports.
    ///
    /// Lookup, type inference and [`Self::diagnostics()`] use the facts the
    /// scan collected, not this marker. `oak_db` uses the marker to report
    /// the refused call and flag the limit for the workspace.
    pub fn resource_denial(&self) -> Option<ResourceDenial> {
        self.resource_denial
    }

    /// The first `source()` call, in scan order, that reloads this file
    /// from deferred code and that the resolver didn't follow (see
    /// [`SourceMiss::DeferredSelf`]). When it runs, the reload can restore
    /// the file's own bindings, which no lookup links to the reads after
    /// it, and the reloaded code can read definitions made since the first
    /// load, which no lookup links to its reads. As for
    /// [`Self::resource_denial()`], the rest of the index doesn't depend on
    /// this marker. Rename uses it to reject edits in this file and in
    /// files connected to it by known `source()` calls in either direction.
    ///
    /// [`SourceMiss::DeferredSelf`]: crate::SourceMiss::DeferredSelf
    pub fn deferred_self_reload(&self) -> Option<TextRange> {
        self.deferred_self_reload
    }

    /// Whether [`Self::recovered_from_source_cycle()`] marked this index,
    /// which it does through [`SemanticDiagnostic::SourceCycle`]. Such an
    /// index was built without cross-file resolution: it follows no
    /// `source()` call and reads no package, so it can miss definitions
    /// and package attaches. It still recognizes declared calls such as
    /// `base::library()`.
    pub fn rebuilt_without_imports(&self) -> bool {
        self.diagnostics.contains(&SemanticDiagnostic::SourceCycle)
    }

    /// For a file-scope definition, return the function body whose global
    /// view owns the import, if any. The file scope stores these definitions
    /// for enclosing snapshots, but they don't bind names in the file's flow.
    fn body_global_import_owner(&self, def_id: DefinitionId) -> Option<ScopeId> {
        let position = self
            .body_global_imports
            .binary_search_by_key(&def_id, |(import, _)| *import)
            .ok()?;
        Some(self.body_global_imports[position].1)
    }

    /// Arguments, in source order, that one evaluation of a call in a known
    /// helper captures whole and another evaluates. The index analyzes each
    /// as evaluated on a possible path, but R may also return its syntax as
    /// code.
    pub fn also_captured(&self) -> &[TextRange] {
        &self.also_captured
    }

    /// Whether `range` overlaps an argument in [`Self::also_captured()`].
    pub fn overlaps_also_captured(&self, range: TextRange) -> bool {
        self.also_captured
            .iter()
            .any(|captured| captured.intersect(range).is_some())
    }

    /// Only assignment proofs independent of imports can be reused at a
    /// caller snapshot. Other reaching definitions remain competitors.
    pub fn binding_kind(&self, scope: ScopeId, bindings: &Bindings) -> CalleeKind {
        bindings
            .definitions()
            .iter()
            .map(|id| {
                self.independent_skips
                    .get(&(scope, *id))
                    .copied()
                    .unwrap_or_default()
            })
            .reduce(CalleeKind::join)
            .unwrap_or_default()
    }

    /// The attach occurrences that helper evaluations kept for the walk, summed
    /// over the evaluations whose effects the walk applies.
    #[cfg(feature = "testing")]
    pub fn retained_exit_attaches(&self) -> usize {
        self.retained_exit_attaches
    }

    /// Identifier ranges and values read by the scan's static evaluator, in
    /// scan order. Repeated evaluations of an identifier produce repeated
    /// entries. The type layer's agreement test checks that each inferred
    /// type contains the recorded value.
    #[cfg(feature = "testing")]
    pub fn static_reads(&self) -> &[(TextRange, Value)] {
        &self.static_reads
    }

    /// Attach a diagnostic the builder couldn't have known about, for the
    /// caller that drove the build. [`crate::NoopImportsResolver`] users report
    /// why they fell back this way.
    pub fn with_diagnostic(mut self, diagnostic: SemanticDiagnostic) -> Self {
        self.diagnostics.push(diagnostic);
        self
    }

    /// Mark an index rebuilt with [`crate::NoopImportsResolver`] to break a
    /// `source()` cycle, and report [`SemanticDiagnostic::SourceCycle`]. The
    /// rebuild doesn't see what the files it sources write, so it reports
    /// unknown writes and no constants to files that source this one.
    pub fn recovered_from_source_cycle(self) -> Self {
        let mut index = self.with_diagnostic(SemanticDiagnostic::SourceCycle);
        index.sourced_report = SourcedReport::unknown();
        index.independent_skips.clear();
        index
    }

    /// A recognized attach in this file has no definite static target.
    pub fn has_dynamic_attach(&self) -> bool {
        self.has_dynamic_attach
    }

    /// A recognized source call in this file has no static path (or a
    /// dynamic `local`), so the index records no source site for it.
    pub fn has_dynamic_source(&self) -> bool {
        self.has_dynamic_source
    }

    pub fn scope(&self, id: ScopeId) -> &Scope {
        &self.scopes[id]
    }

    pub fn symbols(&self, scope: ScopeId) -> &Arc<SymbolTable> {
        &self.symbol_tables[scope]
    }

    pub fn definitions(&self, scope: ScopeId) -> &IndexVec<DefinitionId, Definition> {
        &self.definitions[scope]
    }

    /// The definitions that bind a name in `scope_id`, in definition order.
    ///
    /// Leaves out the site marker that `<<-` records in the scope where it is
    /// written, since the assignment binds in an ancestor. The file scope has
    /// no ancestor, so there the marker is the binding, unless a locked package
    /// binding prevents the assignment.
    ///
    /// Also leaves out the file scope's imports from global `source()` calls
    /// in function bodies (see `body_global_import_owner()`), which
    /// [`Self::visible_bindings()`] lists for scopes inside those bodies.
    pub fn scope_bindings(
        &self,
        scope_id: ScopeId,
    ) -> impl Iterator<Item = (DefinitionId, &Definition)> + '_ {
        self.bindings_seen_from(scope_id, None)
    }

    /// Like [`Self::scope_bindings()`], in definition order. For file scope,
    /// also include global imports from each function body that contains
    /// `from`, including `from` itself if it is a function body.
    ///
    /// This filters by scope, not position. An import is listed throughout
    /// its body, even before the `source()` call, but never outside it.
    pub fn visible_bindings(
        &self,
        scope_id: ScopeId,
        from: ScopeId,
    ) -> impl Iterator<Item = (DefinitionId, &Definition)> + '_ {
        self.bindings_seen_from(scope_id, Some(from))
    }

    fn bindings_seen_from(
        &self,
        scope_id: ScopeId,
        from: Option<ScopeId>,
    ) -> impl Iterator<Item = (DefinitionId, &Definition)> + '_ {
        let symbols = &self.symbol_tables[scope_id];
        let nested = self.scopes[scope_id].parent.is_some();
        let encloses_from = move |body: ScopeId| {
            from.is_some_and(|from| self.ancestor_scope_ids(from).any(|scope| scope == body))
        };

        self.definitions[scope_id]
            .iter()
            .filter(move |(def_id, def)| {
                if !nested {
                    if let Some(owner) = self.body_global_import_owner(*def_id) {
                        return encloses_from(owner);
                    }
                }
                if !symbols
                    .symbol(def.symbol)
                    .flags()
                    .contains(SymbolFlags::IS_BOUND)
                {
                    return false;
                }
                // A marker sits in the scope's own code, while a binding received
                // from a nested `<<-` sits in a nested scope.
                let is_marker = nested &&
                    matches!(def.kind, DefinitionKind::SuperAssignment(_)) &&
                    self.scope_at(def.range.start()).0 == scope_id;
                !is_marker
            })
    }

    pub fn uses(&self, scope: ScopeId) -> &Arc<IndexVec<UseId, Use>> {
        &self.uses[scope]
    }

    pub fn use_def_map(&self, scope: ScopeId) -> &Arc<UseDefMap> {
        &self.use_def_maps[scope]
    }

    /// Top-level definitions exported by this file (definitions in the file scope).
    /// Includes `Import`-kind forwarding definitions from `source()` calls.
    ///
    /// For each name, the definitions still in effect once the file has run top
    /// to bottom, which is what another file sees after `source()`-ing this one.
    /// A name rebound in sequence keeps only the last def (the earlier one was
    /// overwritten), so `x <- 1; x <- 2` exports just the second. A name bound
    /// on both arms of an `if`/`else` (`if (cond) x <- 1 else x <- 2`) keeps
    /// both, since either could be the one that ran. Definitions come back in
    /// definition order.
    pub fn exports(&self) -> FxHashMap<&str, Vec<(DefinitionId, &Definition)>> {
        let file_scope = ScopeId::from(0);
        let symbols = &self.symbol_tables[file_scope];
        let defs = &self.definitions[file_scope];

        let mut exports: FxHashMap<&str, Vec<(DefinitionId, &Definition)>> = FxHashMap::default();
        for (symbol_id, bindings) in self.final_bindings.iter() {
            if bindings.definitions().is_empty() {
                continue;
            }
            let name = symbols.symbol(symbol_id).name();
            let list = exports.entry(name).or_default();
            for &def_id in bindings.definitions() {
                list.push((def_id, &defs[def_id]));
            }
        }

        exports
    }

    /// Whether every path through the file leaves `name` bound at top level.
    pub fn export_is_bound(&self, name: &str) -> bool {
        self.symbol_tables[ScopeId::from(0)]
            .id(name)
            .and_then(|symbol_id| self.final_bindings.get(symbol_id))
            .is_some_and(|bindings| !bindings.may_be_unbound())
    }

    /// Possible writes this file reports to its caller in addition to its exported definitions.
    pub fn export_writes(&self) -> &ExportWrites {
        &self.sourced_report.writes
    }

    /// The constants exports hold at the end of the file, for use by a file
    /// sourcing this one. A name has a constant only if static evaluation
    /// established its value in flow order without import lookups and every
    /// path leaves it bound ([`Self::export_is_bound()`]).
    ///
    /// Files with dynamic exports report no constants
    /// ([`ExportWrites::has_dynamic_exports()`]). A `<<-` target or vetoed
    /// name also has no constant, since a closure or a forced promise may
    /// reassign it after the file ends.
    ///
    /// A constant may hold only when the file's frame is global (see
    /// [`ExportFact::requires_global_frame`]).
    pub fn export_values(&self) -> &FxHashMap<String, ExportFact<Value>> {
        &self.sourced_report.values
    }

    /// What `name` can supply as a callee at the end of the file. If the
    /// value depends on a lookup that the sourcing file can change, the kind
    /// is [`CalleeKind::Unknown`], so a bare call in the sourcing file does
    /// not skip the binding. As for [`Self::export_values()`], the kind may
    /// hold only when the file's frame is global.
    pub fn export_callee(&self, name: &str) -> ExportFact<CalleeKind> {
        self.sourced_report
            .callees
            .get(name)
            .copied()
            .unwrap_or_default()
    }

    /// Returns file-scope definitions bound to `name` without building
    /// [`Self::exports()`].
    pub fn export(&self, name: &str) -> impl Iterator<Item = (DefinitionId, &Definition)> {
        let file_scope = ScopeId::from(0);
        let defs = &self.definitions[file_scope];

        self.symbol_tables[file_scope]
            .id(name)
            // A use can intern a name without creating an entry in
            // `final_bindings`.
            .and_then(|symbol_id| self.final_bindings.get(symbol_id))
            .map(Bindings::definitions)
            .unwrap_or_default()
            .iter()
            .map(move |&def_id| (def_id, &defs[def_id]))
    }

    /// Package names from unconditional `library()` / `require()` attaches in
    /// eager scopes (see [`Self::scope_is_eager()`]).
    ///
    /// A `library()` reached only by running a lazy body attaches only if that
    /// body runs, which may be never, so it does not count here. That covers a
    /// function body, a lazy NSE argument, and an eager `local()` *nested*
    /// inside one (see [`Self::scope_is_eager()`]). A conditional attach such as
    /// `if (flag) library(p)` is excluded because its arm may not run.
    /// In an eager scope, the `require(p)` in `if (!require(p))` counts
    /// because it runs before either arm is selected.
    ///
    /// Cross-file search-path resolution uses this list. Dependency discovery
    /// also needs attaches that may not run, so it uses
    /// [`Self::attached_packages_anywhere()`].
    pub fn attached_packages(&self) -> Vec<&str> {
        self.semantic_calls
            .iter()
            .filter_map(|call| match &call.kind {
                SemanticCallKind::Attach { package, region }
                    if self.attach_is_certain(call.scope, region) =>
                {
                    Some(package.as_str())
                },
                SemanticCallKind::Attach { .. } | SemanticCallKind::Source { .. } => None,
            })
            .collect()
    }

    /// Whether [`Self::attached_packages()`] counts an attach in `scope` with
    /// `region` as certain. It must be in an eager scope with an unconditional
    /// region.
    pub fn attach_is_certain(&self, scope: ScopeId, region: &AttachRegion) -> bool {
        self.scope_is_eager(scope) && region.coverage() == Some(PathCoverage::Full)
    }

    /// Package names from every recorded `library()` / `require()` attach,
    /// including guarded attaches and those in lazy scopes.
    ///
    /// For dependency discovery, an attach counts even if its guarded arm or
    /// lazy body never runs. For unconditional attaches in eager scopes, see
    /// [`Self::attached_packages()`].
    pub fn attached_packages_anywhere(&self) -> Vec<&str> {
        self.semantic_calls
            .iter()
            .filter_map(|call| match &call.kind {
                SemanticCallKind::Attach { package, .. } => Some(package.as_str()),
                SemanticCallKind::Source { .. } => None,
            })
            .collect()
    }

    /// Whether `scope` runs during the file's own top-level execution, i.e. no
    /// enclosing scope is lazy. Wider than "is the file scope", since a
    /// `local()` or `test_that()` body runs at its call site.
    pub fn scope_is_eager(&self, scope_id: ScopeId) -> bool {
        self.enclosing_lazy_scope(scope_id).is_none()
    }

    /// The scan unit that controls when code in `scope_id` runs.
    ///
    /// Returns `scope_id` when it is lazy, otherwise its nearest lazy ancestor.
    /// `None` means the code runs while the file loads. An eager `local()` block
    /// remains in its enclosing lazy scan unit.
    pub fn enclosing_lazy_scope(&self, scope_id: ScopeId) -> Option<ScopeId> {
        self.ancestor_scope_ids(scope_id)
            .find(|&id| self.scope(id).kind.is_lazy())
    }

    /// Whether this file records any attach, including forwards and lazy bodies.
    pub fn has_attaches(&self) -> bool {
        self.has_attaches
    }

    /// Whether a position-specific lookup can need more than the visible attaches.
    pub fn has_partial_attaches(&self) -> bool {
        self.partial_attach_slots.is_some()
    }

    /// Whether `semantic_calls` has any `Attach` call, and the slots of all of
    /// them in ascending order. The slots are `None` if no lookup needs more
    /// than the visible attaches (see [`Self::has_partial_attaches()`]), as in
    /// a file without `Attach` calls.
    fn index_attaches(
        semantic_calls: &[SemanticCall],
        attach_candidates: &CandidateSlots,
        source_operations: &SourceOperations,
    ) -> (bool, Option<Vec<usize>>) {
        let has_attaches = semantic_calls
            .iter()
            .any(|call| matches!(call.kind, SemanticCallKind::Attach { .. }));
        let partial_attach_slots = (has_attaches &&
            (!attach_candidates.is_empty() ||
                source_operations.has_possible() ||
                semantic_calls.iter().any(|call| {
                    matches!(call.kind, SemanticCallKind::Attach {
                        region: AttachRegion::Unknown | AttachRegion::Conditional { .. },
                        ..
                    })
                })))
        .then(|| {
            semantic_calls
                .iter()
                .enumerate()
                .filter_map(|(slot, call)| {
                    matches!(call.kind, SemanticCallKind::Attach { .. }).then_some(slot)
                })
                .collect()
        });
        (has_attaches, partial_attach_slots)
    }

    /// Replaying many pinned views must not scan all the source calls for
    /// each rank. Only files with partial attaches need the sparse index.
    pub fn attach_calls(&self) -> impl Iterator<Item = (usize, &SemanticCall)> {
        let sparse = self.partial_attach_slots.as_deref();
        let calls = if sparse.is_some() {
            &[][..]
        } else {
            self.semantic_calls()
        };
        sparse
            .into_iter()
            .flatten()
            .map(|&slot| (slot, &self.semantic_calls[slot]))
            .chain(
                calls
                    .iter()
                    .enumerate()
                    .filter(|(_, call)| matches!(call.kind, SemanticCallKind::Attach { .. })),
            )
    }

    /// Candidates reaching this use, excluding attaches in a sibling arm
    /// even if they occur earlier in the text. At the head of `source()`,
    /// this excludes argument effects. See [`Self::source_selection()`]
    /// for the attaches that reach the sourced files.
    ///
    /// Returns the indices of the candidates' `Attach` calls in
    /// [`Self::semantic_calls()`], in ascending order. Distinct slots can
    /// refer to the same package at the same range.
    pub fn attach_candidates_at_start(&self, start: TextSize) -> &[usize] {
        self.attach_candidates
            .get(&start)
            .map_or(&[][..], |slots| &slots[..])
    }

    /// Cross-file call sites (`library()`, `source()`, …) recorded
    /// during indexing.
    pub fn semantic_calls(&self) -> &[SemanticCall] {
        &self.semantic_calls
    }

    /// Imported callees whose resolution influenced effect recognition or
    /// static evaluation, in source order: by range start, then range end. A
    /// call site can appear more than once.
    pub fn callee_dependencies(&self) -> &[CalleeDependency] {
        &self.callee_dependencies
    }

    /// Namespace accesses recorded during indexing, i.e. `package::symbol` or
    /// `package:::symbol`
    pub fn namespace_accesses(&self) -> &[NamespaceAccess] {
        &self.namespace_accesses
    }

    /// Diagnostics surfaced during indexing, for downstream consumers to turn
    /// into user-facing diagnostics.
    pub fn diagnostics(&self) -> &[SemanticDiagnostic] {
        &self.diagnostics
    }

    /// Whether `rank` identifies a resolved single-file call into file
    /// scope outside loops and dead code. [`SemanticCall::source_operation()`]
    /// supplies `rank` only for load-time `Source` sites.
    pub fn direct_source(&self, rank: SourceRank) -> bool {
        self.source_calls.direct_target(rank).is_some()
    }

    /// The attaches reaching load-time `source()` operation `rank`, including
    /// those from its arguments but excluding those forwarded by its targets.
    /// Returns `None` for an unrecorded rank.
    pub fn source_selection(&self, rank: SourceRank) -> Option<SourceSelection<'_>> {
        self.source_operations.selection(rank)
    }

    /// All links reachable from [`SourceSelection::selected()`], in node
    /// order. Each parent precedes its children.
    pub fn selected_links(&self) -> impl Iterator<Item = (SelectedNode, &SelectedLink)> {
        self.source_operations.links().iter()
    }

    /// Counts for the scan and the published index, respectively. The scan
    /// counts all chosen links, even those no operation uses, and the
    /// possible sets referenced by operations.
    #[cfg(feature = "testing")]
    pub fn selection_counts(&self) -> (SelectionCounts, SelectionCounts) {
        (
            self.source_operations.construction_counts(),
            self.source_operations.published_counts(),
        )
    }

    /// Possible file-scope writes after a direct call, ordered writes
    /// first, then deferred writes in registration order. Repeating the
    /// same import adds nothing to the child's own snapshot.
    pub fn writes_after_source(
        &self,
        rank: SourceRank,
        name: &str,
    ) -> impl Iterator<Item = DefinitionId> + '_ {
        let scope = ScopeId::from(0);
        let target = self.source_calls.direct_target(rank);
        self.symbol_tables[scope]
            .id(name)
            .filter(move |_| target.is_some())
            .into_iter()
            .flat_map(move |symbol| self.source_calls.writes_after(rank, symbol))
            .filter(move |&id| {
                !matches!(
                    self.definitions[scope][id].kind(),
                    DefinitionKind::Import { file, .. } if Some(file) == target
                )
            })
    }

    /// Definitions of `name` that reach load-time `source()` call `rank`, and
    /// whether `name` may be unbound there. Includes loop-carried definitions.
    ///
    /// Imports from this execution of the call are excluded. Earlier `<<-`
    /// assignments are candidates, but `Current + Lazy` assignments, such as
    /// those in `on_load()` bodies, are not.
    ///
    /// Returns `None` if no file-scope definition reaches the call, or if
    /// `rank` is not a recorded call.
    pub fn bindings_at_source(&self, rank: SourceRank, name: &str) -> Option<&Bindings> {
        let symbol_id = self.symbol_tables[ScopeId::from(0)].id(name)?;
        self.source_calls.bindings(rank, symbol_id)
    }

    /// File-scope names bound on at least one path to load-time `source()` call
    /// `rank`. Returns an empty iterator if `rank` is not a recorded call.
    pub fn names_at_source(&self, rank: SourceRank) -> impl Iterator<Item = &str> {
        let symbols = &self.symbol_tables[ScopeId::from(0)];
        self.source_calls
            .bound_symbols(rank)
            .map(|symbol_id| symbols.symbol(symbol_id).name())
    }

    /// Find the innermost scope containing `offset`.
    pub fn scope_at(&self, offset: biome_rowan::TextSize) -> (ScopeId, &Scope) {
        // Start at the file scope
        let mut current = ScopeId::from(0);
        'outer: loop {
            for child_id in self.child_scope_ids(current) {
                if self.scopes[child_id].range.contains(offset) {
                    current = child_id;
                    continue 'outer;
                }
            }
            return (current, &self.scopes[current]);
        }
    }

    /// Find the definition site at `offset`, if any.
    pub fn definition_at(&self, offset: TextSize) -> Option<(ScopeId, DefinitionId, &Definition)> {
        let (scope, _) = self.scope_at(offset);

        // Definitions with empty ranges (e.g. imports) are naturally excluded
        // here since they can't contain the offset
        let local = self.definitions(scope).contains(offset);
        // A super-assignment can have a marker in the body or, in a
        // delayed handler, no marker at all. Start references at the
        // binding in the owner when there is one.
        if local.is_none_or(|(_, def)| matches!(def.kind(), DefinitionKind::SuperAssignment(_))) {
            for owner in self.ancestor_scope_ids(scope).skip(1) {
                let Some((id, def)) = self.definitions(owner).contains(offset) else {
                    continue;
                };
                if matches!(def.kind(), DefinitionKind::SuperAssignment(_)) {
                    return Some((owner, id, def));
                }
            }
        }
        local.map(|(id, def)| (scope, id, def))
    }

    /// The written name at `offset` with the uses recorded at it.
    pub fn occurrence_at(&self, offset: TextSize) -> Option<Occurrence> {
        let (scope, _) = self.scope_at(offset);
        let (id, _) = self.uses(scope).contains(offset)?;
        Some(self.occurrence(scope, id))
    }

    /// The occurrences of `name`, across every scope, in scope order.
    pub fn occurrences_of(&self, name: &str) -> Vec<Occurrence> {
        let mut occurrences = Vec::new();
        for scope_id in self.scope_ids() {
            let Some(symbol_id) = self.symbols(scope_id).id(name) else {
                continue;
            };
            let mut uses = self.uses(scope_id).iter().peekable();
            while let Some((use_id, site)) = uses.next() {
                if site.symbol() != symbol_id {
                    continue;
                }
                if site.is_expression() &&
                    uses.peek().is_some_and(|(_, next)| pairs_with(site, next))
                {
                    uses.next();
                }
                occurrences.push(self.occurrence(scope_id, use_id));
            }
        }
        occurrences
    }

    /// The occurrence starting at `first`, the first use recorded at its
    /// range. The builder records a lookup right after the value read it
    /// pairs with, at the same flow position.
    fn occurrence(&self, scope: ScopeId, first: UseId) -> Occurrence {
        let uses = self.uses(scope);
        let site = &uses[first];
        let lookup_of = |id: UseId, possible: bool| ArgumentLookup { id, possible };
        let uses = match site.role {
            UseRole::Lookup { possible } => OccurrenceUses::Lookup(lookup_of(first, possible)),
            UseRole::Expression => {
                let next = UseId::new(first.index() + 1);
                match uses
                    .get(next)
                    .filter(|next_site| pairs_with(site, next_site))
                {
                    Some(Use {
                        role: UseRole::Lookup { possible },
                        ..
                    }) => OccurrenceUses::Fallback {
                        read: first,
                        lookup: lookup_of(next, *possible),
                    },
                    _ => OccurrenceUses::Expression {
                        id: first,
                        kind: site.kind,
                    },
                }
            },
        };
        Occurrence {
            scope,
            range: site.range,
            uses,
        }
    }

    /// Compare the reaching attach sets of two known uses. Looking each
    /// use up again by offset would scan the scope for every call head.
    pub fn same_eager_attach_candidates(&self, left: &Use, right: &Use) -> bool {
        self.attach_candidates.get(&left.range().start()) ==
            self.attach_candidates.get(&right.range().start())
    }

    /// All use sites for `name`, across every scope in the file, including
    /// both uses of an occurrence that has two. Readers that answer per
    /// written name use [`Self::occurrences_of()`].
    pub fn uses_of(&self, name: &str) -> Vec<(ScopeId, UseId, &Use)> {
        let mut uses = Vec::new();
        for scope_id in self.scope_ids() {
            let Some(symbol_id) = self.symbols(scope_id).id(name) else {
                continue;
            };
            for (use_id, use_site) in self.uses(scope_id).iter() {
                if use_site.symbol() == symbol_id {
                    uses.push((scope_id, use_id, use_site));
                }
            }
        }
        uses
    }

    /// Iterate direct child scopes of `scope`.
    pub fn child_scope_ids(&self, scope_id: ScopeId) -> ChildScopeIdsIter<'_> {
        let descendants = &self.scopes[scope_id].descendants;
        ChildScopeIdsIter {
            index: self,
            current: descendants.start,
            end: descendants.end,
        }
    }

    /// Iterate over every scope in the file, in the order of the index walk. The
    /// file scope comes first and each scope before its descendants. Siblings
    /// can differ from source order: in `(\(x) x) |> f(\(y) y, g = _)`, the
    /// scope of `\(y) y` comes first.
    pub fn scope_ids(&self) -> impl Iterator<Item = ScopeId> + '_ {
        self.scopes.iter().map(|(id, _)| id)
    }

    /// Walk from `scope` up through ancestors to the file root. Note that
    /// `scope` itself is included in the ancestors.
    pub fn ancestor_scope_ids(&self, scope_id: ScopeId) -> AncestorScopeIdsIter<'_> {
        AncestorScopeIdsIter {
            index: self,
            current: Some(scope_id),
        }
    }

    /// The scope that owns the frame where code in `scope` runs. This is
    /// `scope` itself unless it shares the bindings of an ancestor, as the
    /// argument of `on.exit()` does (see [`ScopeKind::owns_bindings()`]).
    pub fn frame_scope_id(&self, scope: ScopeId) -> ScopeId {
        self.ancestor_scope_ids(scope)
            .find(|&ancestor| self.scope(ancestor).kind().owns_bindings())
            .unwrap_or(scope)
    }

    /// Resolve a name starting from `scope`, walking up the scope chain.
    /// Returns the scope that owns the binding, the `DefinitionId` of the
    /// first matching [`Definition`] in that scope (in the order of the index
    /// walk), and a borrow of the definition itself.
    pub fn resolve(
        &self,
        name: &str,
        scope: ScopeId,
    ) -> Option<(ScopeId, DefinitionId, &Definition)> {
        for ancestor in self.ancestor_scope_ids(scope) {
            let Some(symbol_id) = self.symbol_tables[ancestor].id(name) else {
                continue;
            };
            if !self.symbol_tables[ancestor]
                .symbol(symbol_id)
                .flags()
                .contains(SymbolFlags::IS_BOUND)
            {
                continue;
            }

            // `IS_BOUND` iff at least one `Definition` was recorded for
            // this symbol. The builder maintains this in lockstep, so the
            // panic below is unreachable.
            let (def_id, def) = match self.definitions[ancestor]
                .iter()
                .find(|(_id, d)| d.symbol() == symbol_id)
            {
                Some(pair) => pair,
                None => unreachable!(
                    "IS_BOUND symbol {name:?} in scope {ancestor:?} has no \
                    Definition: oak_index builder invariant violated"
                ),
            };
            return Some((ancestor, def_id, def));
        }

        None
    }

    /// All definitions that could reach the use at `(scope, use_id)`.
    ///
    /// Local use-def bindings always count. If they may be unbound, add
    /// ancestor snapshots innermost first and stop at the first definitely
    /// bound ancestor, which shadows all outer scopes.
    pub fn reaching_definitions(
        &self,
        scope_id: ScopeId,
        use_id: UseId,
    ) -> impl Iterator<Item = (ScopeId, DefinitionId)> + '_ {
        self.reaching_bindings(scope_id, use_id)
            .flat_map(|(scope, bindings)| {
                bindings.definitions().iter().map(move |&def| (scope, def))
            })
    }

    /// Whether every path reaching the use at `use_id` is bound by something in
    /// this index. A `source()`-forwarded `Import` also counts because
    /// resolution continues through the sourced file's exports, not the search
    /// path. When false, some path falls outside this index, so the caller has
    /// to consult other files (collation siblings, attached packages) to finish
    /// resolving, even if [`Self::reaching_definitions`] already yielded
    /// candidates.
    ///
    /// Conditional locals and `<<-` writes can produce candidates while still
    /// leaving some paths unbound. An eager use never sees a lazy handler write
    /// such as `on.exit(x <- 1)`, so resolution continues outside this index.
    /// A definitely-bound enclosing scope prevents cross-file resolution even
    /// when nearer scopes bind only conditionally.
    pub fn use_is_bound(&self, scope: ScopeId, use_id: UseId) -> bool {
        self.reaching_bindings(scope, use_id)
            .any(|(_, bindings)| !bindings.may_be_unbound())
    }

    /// Yields bindings for the use at `(scope, use_id)`, from the local scope
    /// outward while each closer scope may be unbound. Stops after the first
    /// definitely-bound scope, which shadows every outer scope. The first item
    /// is always the local bindings in `scope`.
    pub fn reaching_bindings(
        &self,
        scope: ScopeId,
        use_id: UseId,
    ) -> impl Iterator<Item = (ScopeId, &Bindings)> {
        let mut snapshots = self.binding_snapshots(scope, use_id);
        let mut bound = false;
        iter::from_fn(move || {
            if bound {
                return None;
            }
            let (scope, bindings) = snapshots.next()?;
            bound = !bindings.may_be_unbound();
            Some((scope, bindings))
        })
    }

    /// Local bindings followed by every recorded enclosing snapshot. A
    /// callee can skip a definitely bound scope when its value is not a
    /// function. Readers that stop at any binding use `reaching_bindings()`.
    pub fn binding_snapshots(
        &self,
        scope: ScopeId,
        use_id: UseId,
    ) -> impl Iterator<Item = (ScopeId, &Bindings)> {
        let local = self.use_def_map(scope).bindings_at_use(use_id);
        iter::once((scope, local)).chain(self.enclosing_bindings_chain(scope, use_id))
    }

    /// Returns the nearest enclosing snapshot for a free variable or callee.
    ///
    /// [`Self::reaching_definitions`] and [`Self::use_is_bound`] consult all
    /// binding ancestors. Returns `None` when no lexical ancestor binds the
    /// name, so resolution must continue across files.
    pub fn enclosing_bindings(
        &self,
        scope: ScopeId,
        use_id: UseId,
    ) -> Option<(ScopeId, &Bindings)> {
        self.enclosing_bindings_chain(scope, use_id).next()
    }

    /// Binding ancestor snapshots for a use, innermost first.
    fn enclosing_bindings_chain(
        &self,
        scope: ScopeId,
        use_id: UseId,
    ) -> impl Iterator<Item = (ScopeId, &Bindings)> {
        let key = EnclosingSnapshotKey {
            nested_scope: scope,
            nested_use: use_id,
        };
        self.enclosing_snapshots
            .get(&key)
            .into_iter()
            .flat_map(|chain| {
                chain.iter().map(|&(ancestor_scope, snapshot_id)| {
                    let bindings =
                        self.use_def_maps[ancestor_scope].enclosing_snapshot(snapshot_id);
                    (ancestor_scope, bindings)
                })
            })
    }
}

/// The possible writes, constants and callee kinds this file reports to a
/// file sourcing it. The constants and callee kinds leave out names that
/// `writes` says may change after the file ends.
///
/// An index rebuilt to break a `source()` cycle doesn't see what the files it
/// sources write. Its constants and callee kinds could describe values those
/// files overwrite, so recovery must replace all three fields together.
#[derive(Debug)]
#[cfg_attr(feature = "testing", derive(PartialEq, Eq))]
struct SourcedReport {
    writes: ExportWrites,
    values: FxHashMap<String, ExportFact<Value>>,
    callees: FxHashMap<String, ExportFact<CalleeKind>>,
}

impl SourcedReport {
    /// The report of a file whose index can't tell what it writes.
    fn unknown() -> Self {
        Self {
            writes: ExportWrites::unknown(),
            values: FxHashMap::default(),
            callees: FxHashMap::default(),
        }
    }
}

/// Key for looking up an enclosing snapshot. Keyed by the nested scope and the
/// `UseId` of the free variable in that scope, so consumers do an O(1) lookup
/// straight from a use without re-walking the ancestor chain. The lookup
/// yields the chain of binding ancestors, innermost first.
///
/// Keyed per use, not per symbol, because eager snapshots (e.g. `local()`) are
/// point-in-time: two uses of the same free variable at different points in an
/// eager body can see different enclosing states, so each gets its own
/// snapshot. Lazy uses of one symbol still share a single snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnclosingSnapshotKey {
    pub nested_scope: ScopeId,
    pub nested_use: UseId,
}

// --- Iterators ---

pub struct ChildScopeIdsIter<'a> {
    index: &'a SemanticIndex,
    current: ScopeId,
    end: ScopeId,
}

impl<'a> Iterator for ChildScopeIdsIter<'a> {
    type Item = ScopeId;

    fn next(&mut self) -> Option<ScopeId> {
        if self.current >= self.end {
            return None;
        }
        let id = self.current;
        // Skip over this child's descendants to get to the next sibling
        self.current = self.index.scopes[id].descendants.end;
        Some(id)
    }
}

pub struct AncestorScopeIdsIter<'a> {
    index: &'a SemanticIndex,
    current: Option<ScopeId>,
}

impl<'a> Iterator for AncestorScopeIdsIter<'a> {
    type Item = ScopeId;

    fn next(&mut self) -> Option<ScopeId> {
        let id = self.current?;
        self.current = self.index.scopes[id].parent;
        Some(id)
    }
}

/// Whether `next` is the lookup recorded with the value read `site`.
fn pairs_with(site: &Use, next: &Use) -> bool {
    site.kind == UseKind::Value &&
        !next.is_expression() &&
        next.range == site.range &&
        next.symbol == site.symbol
}
