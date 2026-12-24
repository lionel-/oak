use std::iter;
use std::ops::Range;
use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RForStatement;
use aether_syntax::RParameter;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::range::Ranged;
use oak_index_vec::define_index;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use url::Url;

use crate::effects::FrameReads;
use crate::resolver::ExportFact;
use crate::resolver::ExportWrites;
use crate::source_operation::SelectedLink;
use crate::source_operation::SelectedNode;
#[cfg(feature = "testing")]
use crate::source_operation::SelectionCounts;
use crate::source_operation::SourceOperationLink;
use crate::source_operation::SourceOperations;
use crate::source_operation::SourceSelection;
use crate::use_def_map::Bindings;
use crate::use_def_map::SourceCallBindings;
use crate::use_def_map::UseDefMap;
use crate::value::Value;

pub(super) mod builder;

// File-local scope identifier
define_index!(ScopeId);

// Scope-local symbol identifier
define_index!(SymbolId);

// Scope-local definition site identifier
define_index!(DefinitionId);

// Scope-local use site identifier
define_index!(UseId);

/// A use site identified across the file: [`UseId`]s are scope-local, so
/// a use stored apart from its scope needs both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopedUseId {
    pub scope: ScopeId,
    pub use_id: UseId,
}

// Scope-local enclosing snapshot identifier
define_index!(EnclosingSnapshotId);

// Zero-based walk-order position of a load-time `source()` call. Import layers
// store ranks rather than offsets so edits that only move a call's text leave
// the layers equal and let Salsa backdate them.
define_index!(SourceRank);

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
    // `export_writes()` and `export_values()`.
    export_writes: ExportWrites,
    export_values: FxHashMap<String, ExportFact<Value>>,
    export_callees: FxHashMap<String, ExportFact<CalleeKind>>,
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
    pub(crate) fn new(
        scopes: IndexVec<ScopeId, Scope>,
        symbol_tables: IndexVec<ScopeId, Arc<SymbolTable>>,
        definitions: IndexVec<ScopeId, IndexVec<DefinitionId, Definition>>,
        uses: IndexVec<ScopeId, IndexVec<UseId, Use>>,
        use_def_maps: IndexVec<ScopeId, Arc<UseDefMap>>,
        enclosing_snapshots: FxHashMap<
            EnclosingSnapshotKey,
            SmallVec<[(ScopeId, EnclosingSnapshotId); 1]>,
        >,
        semantic_calls: Vec<SemanticCall>,
        attach_candidates: CandidateSlots,
        has_dynamic_attach: bool,
        has_dynamic_source: bool,
        callee_dependencies: Vec<CalleeDependency>,
        namespace_accesses: Vec<NamespaceAccess>,
        diagnostics: Vec<SemanticDiagnostic>,
        final_bindings: IndexVec<SymbolId, Bindings>,
        export_writes: ExportWrites,
        export_values: FxHashMap<String, ExportFact<Value>>,
        export_callees: FxHashMap<String, ExportFact<CalleeKind>>,
        independent_skips: FxHashMap<(ScopeId, DefinitionId), CalleeKind>,
        source_calls: SourceCallBindings,
        source_operations: SourceOperations,
    ) -> Self {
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
        Self {
            has_attaches,
            partial_attach_slots,
            scopes,
            symbol_tables,
            definitions,
            uses: uses.into_iter().map(Arc::new).collect(),
            use_def_maps,
            enclosing_snapshots,
            semantic_calls,
            attach_candidates,
            has_dynamic_attach,
            has_dynamic_source,
            callee_dependencies,
            namespace_accesses,
            diagnostics,
            final_bindings,
            export_writes,
            export_values,
            export_callees,
            independent_skips,
            source_calls,
            source_operations,
            also_captured: Box::default(),
            body_global_imports: Box::default(),
            observed_skips: Box::default(),
            observed_private_sources: Box::default(),
            resource_denial: None,
            deferred_self_reload: None,
            #[cfg(feature = "testing")]
            static_reads: Vec::new(),
            #[cfg(feature = "testing")]
            retained_exit_attaches: 0,
        }
    }

    pub(crate) fn with_also_captured(mut self, mut ranges: Vec<TextRange>) -> Self {
        ranges.sort_unstable_by_key(|range| (range.start(), range.end()));
        ranges.dedup();
        self.also_captured = ranges.into();
        self
    }

    pub(crate) fn with_body_global_imports(
        mut self,
        mut imports: Vec<(DefinitionId, ScopeId)>,
    ) -> Self {
        imports.sort_unstable();
        self.body_global_imports = imports.into();
        self
    }

    pub(crate) fn with_observed_skips(
        mut self,
        mut skips: Vec<((ScopeId, UseId), ScopeId)>,
    ) -> Self {
        skips.sort_unstable();
        self.observed_skips = skips.into();
        self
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

    pub(crate) fn with_observed_private_sources(mut self, mut sources: Vec<Url>) -> Self {
        sources.sort();
        sources.dedup();
        self.observed_private_sources = sources.into();
        self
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

    pub(crate) fn with_resource_denial(mut self, denial: Option<ResourceDenial>) -> Self {
        self.resource_denial = denial;
        self
    }

    pub(crate) fn with_deferred_self_reload(mut self, call: Option<TextRange>) -> Self {
        self.deferred_self_reload = call;
        self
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

    #[cfg(feature = "testing")]
    pub(crate) fn with_retained_exit_attaches(mut self, count: usize) -> Self {
        self.retained_exit_attaches = count;
        self
    }

    /// The attach occurrences that helper evaluations kept for replay, summed
    /// over the evaluations whose effects the walk replays.
    #[cfg(feature = "testing")]
    pub fn retained_exit_attaches(&self) -> usize {
        self.retained_exit_attaches
    }

    #[cfg(feature = "testing")]
    pub(crate) fn with_static_reads(mut self, static_reads: Vec<(TextRange, Value)>) -> Self {
        self.static_reads = static_reads;
        self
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
        index.export_writes = ExportWrites::unknown();
        index.export_values = FxHashMap::default();
        index.export_callees.clear();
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
        &self.export_writes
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
        &self.export_values
    }

    /// What `name` can supply as a callee at the end of the file. If the
    /// value depends on a lookup that the sourcing file can change, the kind
    /// is [`CalleeKind::Unknown`], so a bare call in the sourcing file does
    /// not skip the binding. As for [`Self::export_values()`], the kind may
    /// hold only when the file's frame is global.
    pub fn export_callee(&self, name: &str) -> ExportFact<CalleeKind> {
        self.export_callees.get(name).copied().unwrap_or_default()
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

    /// Iterate over every scope in the file (source order, file scope first).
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

    /// Resolve a name starting from `scope`, walking up the scope chain.
    /// Returns the scope that owns the binding, the `DefinitionId` of the
    /// first matching [`Definition`] in that scope (source-order first),
    /// and a borrow of the definition itself.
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
                    Definition: oak_semantic builder invariant violated"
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

/// A helper call the scan refused because of a work limit. See
/// [`SemanticIndex::resource_denial()`].
///
/// A nested call can exceed the remaining allowance even if it fits the
/// full allowance. Omitting the cost and remaining allowance lets the same
/// refusal compare equal across edits that change either amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceDenial {
    /// The range of the refused call, not the helper's definition.
    pub call: TextRange,
    pub limit: ResourceLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceLimit {
    /// The byte limit for an outer call and all helper bodies it enters,
    /// including those in its arguments.
    BodyBytes,
    /// The file-wide allowance for `source()` operations generated by helpers.
    Expansion,
    /// The number of helper bodies one outer call may evaluate at once.
    /// Recursion is refused without a denial.
    Depth,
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

// --- Scope ---

// A lexical scope within a file. Each scope has its own symbol table,
// definitions, and uses. The scope chain (via `parent`) is always bounded
// by the file: walking `parent` from any scope eventually reaches the
// `File` scope which itself has `parent: None`.
//
// `function()` creates `Function` scopes. NSE constructs like `local()`,
// `with()`, `test_that()` create scopes according to the argument effects
// the scan resolved at each call.
#[derive(Debug, PartialEq, Eq)]
pub struct Scope {
    pub(crate) parent: Option<ScopeId>,
    pub(crate) kind: ScopeKind,
    pub(crate) captures: CapturedRegions,
    pub(crate) range: TextRange,
    // Scopes are allocated in preorder, so a scope's descendants always
    // occupy a contiguous range of IDs. This lets `child_scopes` and
    // `scope_at` work by range arithmetic instead of pointer chasing.
    pub(crate) descendants: Range<ScopeId>,
}

/// Arguments skipped by the walk, in source order. Holes run in the
/// capturing scope.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CapturedRegions(Box<[CapturedRegion]>);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CapturedRegion {
    argument: AstPtr<AnyRExpression>,
    range: TextRange,
    holes: Box<[CaptureHole]>,
}

#[derive(Debug, PartialEq, Eq)]
struct CaptureHole {
    expression: AstPtr<AnyRExpression>,
    range: TextRange,
}

impl CapturedRegion {
    pub(crate) fn new<'a>(
        argument: &AnyRExpression,
        holes: impl Iterator<Item = &'a AnyRExpression>,
    ) -> Self {
        Self {
            argument: AstPtr::new(argument),
            range: argument.syntax().text_trimmed_range(),
            holes: holes
                .map(|expression| CaptureHole {
                    expression: AstPtr::new(expression),
                    range: expression.syntax().text_trimmed_range(),
                })
                .collect(),
        }
    }
}

impl CapturedRegions {
    pub(crate) fn new(mut regions: Vec<CapturedRegion>) -> Self {
        // Assignment walks the right side before the left.
        regions.sort_unstable_by_key(|region| region.range.start());
        Self(regions.into())
    }

    /// `None` means visit the argument itself. A captured argument can be
    /// its own hole, as in `function(x) substitute(x)`. Resolve all holes
    /// against the argument from the indexed revision or visit none.
    pub fn captured_holes(
        &self,
        argument: &AnyRExpression,
    ) -> Option<impl Iterator<Item = AnyRExpression>> {
        if self.0.is_empty() {
            return None;
        }
        let start = argument.syntax().text_trimmed_range().start();
        let first = self
            .0
            .partition_point(|region| region.range.start() < start);
        let pointer = AstPtr::new(argument);
        let capture = self.0[first..]
            .iter()
            .take_while(|region| region.range.start() == start)
            .find(|region| region.argument == pointer)?;
        let holes = capture
            .holes
            .iter()
            .map(|hole| {
                let node = hole
                    .expression
                    .syntax_node_ptr()
                    .as_node_near(argument.syntax())?;
                AnyRExpression::cast(node)
                    .filter(|expression| expression.syntax().text_trimmed_range() == hole.range)
            })
            .collect::<Option<SmallVec<[_; 2]>>>();
        let holes = holes.unwrap_or_else(|| {
            log::error!(
                "Capture at {:?} does not match the indexed syntax tree",
                capture.range
            );
            SmallVec::new()
        });
        Some(holes.into_iter())
    }

    /// Every enclosing capture must admit the token through a hole. The
    /// intersection of those holes and the scope limits ancestor lookup.
    pub fn analysis_range_at(&self, mut range: TextRange, offset: TextSize) -> Option<TextRange> {
        for capture in self.0.iter() {
            if capture.range.start() > offset {
                break;
            }
            if capture.range.contains(offset) {
                let hole = capture
                    .holes
                    .iter()
                    .find(|hole| hole.range.contains(offset))?;
                range = range.intersect(hole.range)?;
            }
        }
        Some(range)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    // The file's top-level scope. Every file has exactly one, always at
    // `ScopeId(0)`. Unresolved names fall through to this scope, where
    // cross-file resolution (package namespace, session, etc.) takes over.
    File,
    Function,
    Nse(EvalEnv, EvalTiming),
    /// A nested NSE scope whose existing bindings Oak cannot identify.
    /// Its writes may also reach the caller.
    UnidentifiedNested(EvalTiming),
}

/// Where definitions in an NSE scope land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EvalEnv {
    /// Definitions go to the current (parent) environment.
    /// e.g. `rlang::on_load()`
    Current,
    /// Definitions go to a nested environment.
    /// e.g. `local()`, `test_that()`, `with()`
    Nested,
}

/// Whether an NSE scope evaluates eagerly (at the call site) or lazily
/// (at an unknown later time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EvalTiming {
    /// Expression that runs at the call site. Free variables resolve against
    /// the bindings visible at that point. E.g. `local()`, `evalq()`, `test_that()`.
    Eager,
    /// Expression that runs at an unknown later time, so free variables resolve
    /// against the accumulated union of enclosing definitions. E.g.
    /// `shiny::reactive()`, `rlang::on_load()`.
    Lazy,
}

impl ScopeKind {
    pub fn is_nse(self) -> bool {
        matches!(self, Self::Nse(..) | Self::UnidentifiedNested(_))
    }

    pub fn unidentified_environment(self) -> bool {
        matches!(self, Self::UnidentifiedNested(_))
    }

    /// Whether free variables in this scope resolve against the union of all
    /// enclosing definitions (lazy) or against a point-in-time snapshot at the
    /// call site (eager). `Function` bodies run at an unknown later time, so
    /// they're always lazy.
    pub fn is_lazy(self) -> bool {
        match self {
            ScopeKind::File => false,
            ScopeKind::Function => true,
            ScopeKind::Nse(_, timing) | ScopeKind::UnidentifiedNested(timing) => {
                timing == EvalTiming::Lazy
            },
        }
    }

    /// Whether this scope is its own evaluation environment, holding its own
    /// bindings. `Current` NSE scopes (`evalq()`, `rlang::on_load()`) share
    /// their bindings with a parent scope. All other scopes are owners.
    ///
    /// Orthogonal to [`is_lazy`](Self::is_lazy), which is about timing:
    /// `shiny::reactive()` owns its bindings and is lazy, `base::local()` owns
    /// its bindings and is eager.
    pub fn owns_bindings(self) -> bool {
        !matches!(self, ScopeKind::Nse(EvalEnv::Current, _))
    }
}

impl Scope {
    pub fn captured_regions(&self) -> &CapturedRegions {
        &self.captures
    }

    pub fn parent(&self) -> Option<ScopeId> {
        self.parent
    }

    pub fn kind(&self) -> ScopeKind {
        self.kind
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Scope {
    fn range(&self) -> TextRange {
        self.range()
    }
}

// --- Symbol table (per scope) ---

// Read-only after construction. The builder uses `SymbolTableBuilder`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SymbolTable {
    symbols: IndexVec<SymbolId, Symbol>,

    // Note that ty uses `hashbrown::HashTable` to provide lookup by name
    // without storing the name twice
    by_name: FxHashMap<String, SymbolId>,
}

impl SymbolTable {
    pub fn get(&self, name: &str) -> Option<&Symbol> {
        self.by_name.get(name).map(|&id| &self.symbols[id])
    }

    pub fn id(&self, name: &str) -> Option<SymbolId> {
        self.by_name.get(name).copied()
    }

    pub fn symbol(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id]
    }

    pub fn iter(&self) -> impl Iterator<Item = (SymbolId, &Symbol)> {
        self.symbols.iter()
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }
}

#[derive(Debug, Default)]
pub(crate) struct SymbolTableBuilder {
    table: SymbolTable,
}

impl SymbolTableBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn intern(&mut self, name: &str, flags: SymbolFlags) -> SymbolId {
        if let Some(&id) = self.table.by_name.get(name) {
            self.table.symbols[id].flags.insert(flags);
            return id;
        }
        let id = self.table.symbols.push(Symbol {
            name: name.to_owned(),
            flags,
        });
        self.table.by_name.insert(name.to_owned(), id);
        id
    }

    pub(crate) fn build(self) -> SymbolTable {
        self.table
    }
}

impl std::ops::Deref for SymbolTableBuilder {
    type Target = SymbolTable;

    fn deref(&self) -> &SymbolTable {
        &self.table
    }
}

// --- Symbol ---

// The unique identity of a name within a scope. A symbol is created the first
// time a name is encountered (as a binding or a use), and subsequent
// occurrences of the same name in that scope merge their flags into the
// existing symbol.
//
// Definitions and uses reference symbols via `SymbolId`. The symbol itself
// doesn't track where it's defined or used, that's the job of the `Definition`
// and `Use` lists. The symbol just records the name and summary flags (bound?
// used? parameter?).
//
// In ty, symbols live in a `PlaceTable` (which generalizes to include member
// access like `x.y`). `resolve_symbol()` walks the scope chain looking for a
// symbol with `IS_BOUND`. Future type inference will look up the symbol's
// definitions and infer a type from them.
#[derive(Debug, PartialEq, Eq)]
pub struct Symbol {
    pub(crate) name: String,
    pub(crate) flags: SymbolFlags,
}

impl Symbol {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn flags(&self) -> SymbolFlags {
        self.flags
    }
}

// Summary bits accumulated during the tree walk, so queries like "is this
// symbol bound in this scope?" are O(1) without scanning binding/use lists.
// Bitflags rather than a struct of bools for compact storage and composability.
//
// These flags are scope-level summaries, not fine-grained enough to
// implement LSP features directly. For example, `IS_BOUND` says "x is
// bound somewhere in this scope" but can't answer "which definition of x
// reaches this point?" or "is x defined before this use?". Use-def maps
// provide that precision. The flags remain useful for scope-level queries
// like `resolve_symbol` (which walks the scope chain checking
// `IS_BOUND`). They can also be useful as filters for
// short-circuiting unneeded expensive operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolFlags(u8);

impl SymbolFlags {
    // Referenced by name in this scope.
    pub const IS_USED: Self = Self(1 << 0);
    // Given a value: assignment (`<-`, `=`, `->`) or parameter definition.
    pub const IS_BOUND: Self = Self(1 << 1);
    // Appears in a function's formal parameter list.
    pub const IS_PARAMETER: Self = Self(1 << 2);
    // Target of a super-assignment (`<<-`, `->>`). Recorded in the scope
    // where the expression lexically appears, not in the target ancestor
    // scope. Not visible to `resolve_symbol` (which checks `IS_BOUND`).
    pub const IS_SUPER_BOUND: Self = Self(1 << 3);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns `true` if `self` and `other` share at least one flag.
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

// --- Definition and Use sites ---

// A site where a symbol is bound (given a value) or declared (given a type
// constraint). Bridges the scope/symbol layer (which symbol, which scope)
// and the syntax layer (what construct created it, via `DefinitionKind`).
//
// A symbol can have multiple definitions in the same scope (e.g. `x <- 1`
// then `x <- 2`). In ty, `DefinitionKind` classifies the construct
// (assignment, parameter, for-variable) and carries a reference to the
// syntax node. This split matters for salsa: the kind is marked `#[no_eq]`
// so that editing the RHS of an assignment re-runs type inference for that
// definition without invalidating the definition's identity (file + scope +
// place) or the UseDefMap.
//
// Type inference will eventually take a definition as input and inspect
// the syntax node (via the kind) to determine the type.
//
// ty also classifies definitions into categories: `Binding` (gives a value),
// `Declaration` (constrains a type), or `DeclarationAndBinding` (both).
// For R, most definitions are bindings today, but function definitions are
// implicitly declarations (they declare a name as a function with a specific
// signature). Future `declare()` annotations will also produce pure
// declarations.
#[derive(Debug, PartialEq, Eq)]
pub struct Definition {
    pub(crate) kind: DefinitionKind,
    // TODO(salsa): Should become a PlaceId (like ty's `ScopedPlaceId`).
    pub(crate) symbol: SymbolId,
    pub(crate) range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionKind {
    Assignment(AstPtr<RBinaryExpression>),
    SuperAssignment(AstPtr<RBinaryExpression>),
    /// A replacement write such as `x$a <- v`, `x[i] <- v` or `names(x)[2] <- v`.
    /// R rebinds the root name using its previous value. For example,
    /// `x$a <- v` becomes `` x <- `$<-`(x, "a", v) ``. `node` covers the whole
    /// assignment. A `<<-` form records no definition: its root stays a plain
    /// use.
    ///
    /// The definition's range is the root identifier. `root_use` is the root's
    /// use, recorded while the walk evaluates the target, before the write.
    /// Its reaching definitions are the bindings the write modifies, so
    /// consumers follow it to find them. The use carries its own scope,
    /// which differs from the definition's scope when the write is routed to
    /// an owner scope, as in `on.exit(x$a <- v)`.
    Replacement {
        node: AstPtr<RBinaryExpression>,
        root_use: ScopedUseId,
    },
    Parameter(AstPtr<RParameter>),
    ForVariable(AstPtr<RForStatement>),
    /// A forwarding binding that resolves to a definition in another file.
    /// Consumers must chase the `file`/`name` chain to reach the actual origin.
    Import {
        call: AstPtr<RCall>,
        file: Url,
        name: String,
    },
    /// A binding created by a call (e.g. `assign("x", value)`) or a binding
    /// operator (`x %<>% f()`) rather than a syntactic `<-`. `node` is the whole
    /// binding expression (for its range and provenance), `name` the name
    /// argument or left operand (goto, rename), and `value` the expression
    /// whose value is bound (`None` when absent or implicit as in `%<>%`).
    Assign {
        node: AstPtr<AnyRExpression>,
        name: AstPtr<AnyRExpression>,
        value: Option<AstPtr<AnyRExpression>>,
    },
}

impl Definition {
    pub fn symbol(&self) -> SymbolId {
        self.symbol
    }

    pub fn kind(&self) -> &DefinitionKind {
        &self.kind
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Definition {
    fn range(&self) -> TextRange {
        self.range()
    }
}

/// How R looks up the name. Only a direct name or string call head skips
/// non-functions. The name in `(f)()` is a value use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UseKind {
    Value,
    Function,
}

/// What a binding can supply when present. An unknown value remains a
/// candidate, but only evidence of a non-function permits a skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalleeKind {
    #[default]
    Unknown,
    NonFunction,
    Mixed,
}

impl CalleeKind {
    pub fn skips(self, kind: UseKind) -> bool {
        kind == UseKind::Function && matches!(self, Self::NonFunction | Self::Mixed)
    }

    pub fn competes(self, kind: UseKind) -> bool {
        kind == UseKind::Value || self != Self::NonFunction
    }

    pub fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else if self.skips(UseKind::Function) || other.skips(UseKind::Function) {
            Self::Mixed
        } else {
            Self::Unknown
        }
    }
}

/// A definite step hides older writes in this frame. For a callee, a
/// non-function in any reaching step leaves the enclosing frame reachable.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameCoverage {
    covered: bool,
    skipped: bool,
}

impl FrameCoverage {
    #[must_use]
    pub fn advance(self, definite: bool, skipped: bool) -> Self {
        stdext::soft_assert!(!self.covered);
        Self {
            covered: self.covered || definite,
            skipped: self.skipped || skipped,
        }
    }

    /// Append the separately recorded own step after later loader members.
    #[must_use]
    pub fn combine(self, own: Self) -> Self {
        self.advance(own.covered, own.skipped)
    }

    pub fn covered(self) -> bool {
        self.covered
    }

    pub fn ends_path(self) -> bool {
        self.covered && !self.skipped
    }
}

// A site where a symbol is referenced by name. In ty, use sites are tracked
// via `ScopedUseId` indices in a per-scope `AstIds` structure (mapping AST
// node positions to use IDs). Our flat list serves the same purpose: the
// `UseDefMap` will reference `UseId` indices into this list to connect each
// use to its reaching definitions.
//
// One written name can carry two uses: the expression use, which types the
// expression, and a lookup its callee adds by declaration. `occurrence_at()`
// and `occurrences_of()` pair them.
#[derive(Debug, PartialEq, Eq)]
pub struct Use {
    pub(crate) kind: UseKind,
    pub(crate) role: UseRole,
    pub(crate) symbol: SymbolId,
    pub(crate) range: TextRange,
}

/// Whether a use types its expression or is a lookup the callee adds. It
/// fits in the padding of `Use`, which stays 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UseRole {
    Expression,
    /// `possible` when only some candidates for the callee declare it.
    Lookup {
        possible: bool,
    },
}

impl Use {
    pub fn kind(&self) -> UseKind {
        self.kind
    }

    /// Whether this use types the expression at its range: a value read or
    /// a call head. A lookup that a callee adds at an argument is not.
    pub fn is_expression(&self) -> bool {
        self.role == UseRole::Expression
    }

    pub fn symbol(&self) -> SymbolId {
        self.symbol
    }

    pub fn range(&self) -> TextRange {
        self.range
    }
}

impl Ranged for Use {
    fn range(&self) -> TextRange {
        self.range()
    }
}

/// A written name with the uses recorded at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occurrence {
    scope: ScopeId,
    range: TextRange,
    uses: OccurrenceUses,
}

/// The uses at one written name. Only these three shapes occur: a lookup a
/// callee adds is recorded only at a bare argument, after its value read,
/// or at a string, which has no expression use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OccurrenceUses {
    /// A value read, or a call head with kind [`UseKind::Function`].
    Expression { id: UseId, kind: UseKind },
    /// A bare argument of a `MatchFun` parameter: the value read, and the
    /// function lookup that applies only when the value is not a function.
    Fallback { read: UseId, lookup: ArgumentLookup },
    /// A string on a `MatchFun` or `GetFunction` parameter, which only the
    /// function lookup reads.
    Lookup(ArgumentLookup),
}

/// A function lookup a callee adds at an argument, as declared by
/// `MatchFun` or `GetFunction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgumentLookup {
    id: UseId,
    possible: bool,
}

impl Occurrence {
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn uses(&self) -> OccurrenceUses {
        self.uses
    }

    /// The use that types the expression, if any. A string argument has
    /// none.
    pub fn expression(&self) -> Option<UseId> {
        match self.uses {
            OccurrenceUses::Expression { id, .. } => Some(id),
            OccurrenceUses::Fallback { read, .. } => Some(read),
            OccurrenceUses::Lookup(_) => None,
        }
    }

    /// Every use recorded here, the expression use first.
    pub fn use_ids(&self) -> impl Iterator<Item = UseId> {
        let (first, second) = match self.uses {
            OccurrenceUses::Expression { id, .. } => (id, None),
            OccurrenceUses::Fallback { read, lookup } => (read, Some(lookup.id)),
            OccurrenceUses::Lookup(lookup) => (lookup.id, None),
        };
        iter::once(first).chain(second)
    }
}

impl ArgumentLookup {
    pub fn id(&self) -> UseId {
        self.id
    }

    /// Only some candidates for the callee declare this lookup.
    pub fn is_possible(&self) -> bool {
        self.possible
    }
}

/// A cross-file call site recorded at parse time (`library()`,
/// `source()`, ...). Different kinds carry different downstream
/// semantics, see [`SemanticCallKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticCall {
    pub(crate) kind: SemanticCallKind,
    pub(crate) range: TextRange,
    pub(crate) scope: ScopeId,
    pub(crate) operation: Option<SourceOperationLink>,
}

/// Coverage established by flow. Lack of evidence for full coverage does not
/// establish partial coverage; consumers represent unknown coverage separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCoverage {
    Partial,
    Full,
}

/// A literal attach, or one forwarded from `source()` at this range.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct AttachSite {
    pub(crate) package: String,
    pub(crate) range: TextRange,
    pub(crate) occurrence: AttachOccurrence,
}

/// Identifies one attach evaluation in the scan. A package and range alone
/// cannot distinguish two files that forward the same package through one
/// `sourceDir()` call. The walk maps each emitted occurrence to its own
/// `Attach` slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct AttachOccurrence(pub(crate) u32);

/// Consecutive uses share a single reaching set until attach flow changes.
pub(crate) type AttachCandidates = FxHashMap<TextSize, Arc<FxHashSet<AttachSite>>>;

/// Each set in [`AttachCandidates`] maps to one slice of `Attach` slots
/// in ascending order. All uses of that set share the slice.
pub(crate) type CandidateSlots = FxHashMap<TextSize, Arc<[usize]>>;

/// Where an attach is known to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachRegion {
    /// A possible attach with no offset where it is known to hold.
    Unknown,
    /// From the call to its scope's end when every path to a later offset has the
    /// package attached. This includes calls that run on every path and the `else`
    /// call when both `if` arms attach the package.
    Unconditional,
    /// From the call to `end` only, the close of the arm or loop body that
    /// made it. Nothing outside is known, in either direction.
    ///
    /// The start isn't a field: it's always the call's own offset, so
    /// [`contains`](Self::contains) takes the `call` rather than storing a
    /// redundant start that could disagree with it.
    Conditional { end: TextSize },
}

impl AttachRegion {
    fn coverage(&self) -> Option<PathCoverage> {
        match self {
            Self::Unknown => None,
            Self::Conditional { .. } => Some(PathCoverage::Partial),
            Self::Unconditional => Some(PathCoverage::Full),
        }
    }

    /// Whether the attach from `call` holds at `offset`.
    ///
    /// The package attaches after the call returns, so the region starts at
    /// `call.range().end()` and excludes every offset in `library(foo)`.
    pub fn contains(&self, call: &SemanticCall, offset: TextSize) -> bool {
        call.range().end() <= offset &&
            match self {
                AttachRegion::Unknown => false,
                AttachRegion::Unconditional => true,
                AttachRegion::Conditional { end } => offset <= *end,
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticCallKind {
    /// `library(pkg)` or `require(pkg)`: attaches a package to the
    /// search path. Contributes a fallback layer for unbound symbols.
    Attach {
        package: String,
        region: AttachRegion,
    },
    /// `source("path")`: injects the sourced file's top-level
    /// bindings into the scope that owns them, [`SemanticCall::scope()`].
    /// That is the calling scope, or the file scope for a global
    /// `source()` in an eager block of a standalone script. Local-scope
    /// semantics, not search-path semantics.
    ///
    /// `resolved` is the canonical URL the resolver mapped `path` to,
    /// or `None` if no resolver was provided, the resolver couldn't
    /// resolve the path, or the call is a deferred reload of the file
    /// being indexed, which the scan doesn't follow.
    Source { path: String, resolved: Option<Url> },
}

impl SemanticCall {
    pub fn kind(&self) -> &SemanticCallKind {
        &self.kind
    }

    /// The whole call's trimmed range, for diagnostics that want to point at it.
    pub fn range(&self) -> TextRange {
        self.range
    }

    /// Where the call starts, which is what flow ordering compares.
    pub fn offset(&self) -> TextSize {
        self.range.start()
    }

    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    /// The rank for [`SemanticIndex::source_selection()`] and this target's
    /// position in load order. Returns `None` for an attach or a `source()`
    /// call in a lazy scope.
    pub fn source_operation(&self) -> Option<SourceOperationLink> {
        self.operation
    }
}

/// An imported bare callee whose resolution informed an indexing decision.
/// Sourcing files can supply different imports, so inherited-shadow checks
/// resolve `name` in each sourcing context and compare the handlers used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalleeDependency {
    pub(crate) name: String,
    pub(crate) range: TextRange,
    /// For [`CalleeUsage::Lookups`], the environment arguments the scan
    /// read at the call `range` to decide where its lookups read. Empty for
    /// the other usages.
    pub(crate) frame_reads: FrameReads,
    pub(crate) usage: CalleeUsage,
    pub(crate) site: CalleeSite,
    pub(crate) continuation: CalleeContinuation,
    /// See [`CalleeDependency::evaluated_at()`].
    pub(crate) evaluated_at: Option<TextRange>,
}

/// The exact lookup occurrence. A scan-only head selects the enclosing
/// scope and attach snapshot in the finished index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalleeSite {
    Indexed(ScopedUseId),
    ScanOnly { head: TextRange, kind: UseKind },
}

/// What remains after the file's own step, before any loader siblings.
/// Even an open shared frame can already have an outward path. This is
/// coverage, not a list of own competitors: a path won by a local binding
/// agrees in both contexts. The lint compares the remaining paths only;
/// it cannot describe every standalone alternative from this summary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CalleeContinuation(pub(crate) FrameCoverage);

impl CalleeContinuation {
    pub fn shared(self) -> FrameCoverage {
        self.0
    }
}

/// Which part of the callee's handlers the indexing decision used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalleeUsage {
    /// The call's own effects, for an attach or source call, or for a
    /// `return()` that transfers control out of a function or evaluated
    /// body.
    Effects,
    /// The callee's value handler, consulted to statically evaluate an
    /// argument of an effect call (`c()` in `source(c("a.R"))`).
    Value,
    /// The callee's declaration, whose lookups the index records at the
    /// arguments (`"f"` in `lapply(xs, "f")`).
    Lookups,
}

impl CalleeDependency {
    pub fn site(&self) -> CalleeSite {
        self.site
    }

    pub fn frame_reads(&self) -> &FrameReads {
        &self.frame_reads
    }
    pub fn continuation(&self) -> CalleeContinuation {
        self.continuation
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The whole call's trimmed range.
    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn usage(&self) -> CalleeUsage {
        self.usage
    }

    /// The helper call that consumed a lookup in its body. For example,
    /// in `f <- function() source(p); f()`, the lookup site is inside
    /// `source(p)` but the evaluation point is `f()`.
    ///
    /// Compare sourcing contexts, file bindings and attaches at the helper
    /// call. Oak records a body lookup here only if the call's attaches
    /// still apply. The continuation describes which paths remain open
    /// after searching the helper's frame and the bindings at the call.
    ///
    /// `None` for a lookup consumed where it is written, including the
    /// separate lookup made by the body's own scan.
    pub fn evaluated_at(&self) -> Option<TextRange> {
        self.evaluated_at
    }
}

/// An indexed `package::symbol` or `package:::symbol` access. Bare `package::`
/// and `package:::` accesses also identify a package dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceAccess {
    pub(crate) package: String,
    pub(crate) symbol: Option<String>,
    pub(crate) kind: NamespaceAccessKind,
    pub(crate) offset: TextSize,
}

impl NamespaceAccess {
    pub(crate) fn new(
        package: String,
        symbol: Option<String>,
        kind: NamespaceAccessKind,
        offset: TextSize,
    ) -> Self {
        Self {
            package,
            symbol,
            kind,
            offset,
        }
    }

    pub fn package(&self) -> &str {
        &self.package
    }

    pub fn symbol(&self) -> Option<&str> {
        self.symbol.as_deref()
    }

    pub fn kind(&self) -> NamespaceAccessKind {
        self.kind
    }

    pub fn offset(&self) -> TextSize {
        self.offset
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceAccessKind {
    /// `::`
    Export,
    /// `:::`
    Internal,
}

/// A diagnostic surfaced while building the semantic index, for downstream
/// consumers to turn into user-facing diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticDiagnostic {
    /// Another binding or attach could change a call's effects or its static value,
    /// as for the nested `c()` in `source(c("a.R"))`. `call_range` points
    /// at the call even if evaluation failed. `reason` identifies the
    /// competing site.
    AmbiguousCalleeResolution {
        name: String,
        call_range: TextRange,
        reason: AmbiguityReason,
    },
    /// The selected `<<-` target may not exist when the assignment runs. It
    /// belongs to an ancestor in another execution unit and has not been
    /// walked at the assignment site. Earlier invocation may search farther
    /// up the environment chain instead.
    /// `range` points at the assigned name, and `binding_range` at the selected
    /// target binding.
    AmbiguousSuperAssignment {
        name: String,
        range: TextRange,
        binding_range: TextRange,
    },
    /// A `<<-` found no lexical target and its name is bound in a locked
    /// package environment, so R errors with "cannot change value of locked
    /// binding" instead of assigning. `package` supplies the binding, and
    /// `range` points at the assigned name.
    LockedSuperAssignment {
        name: String,
        package: String,
        range: TextRange,
    },
    /// Both `if` arms attach the same packages in different orders. The scanner
    /// retains the `else` arm's order in `packages`, but R searches the most recent
    /// attach first, so masked names after the `if` depend on the selected arm.
    /// `consequence_packages` lists the same packages for the `if` arm. Both
    /// lists use first-attach order, which is the reverse of R lookup order.
    ///
    /// Packages attached before the `if` within the file are excluded. Packages
    /// attached before the file runs may remain, even though repeated `library()`
    /// calls leave them in place. Reading `cross_file_layers()` while indexing
    /// a file with only qualified attaches can re-enter `File::semantic_index()`
    /// for a file that sources it. To avoid that cycle, `File::diagnostics()`
    /// excludes these packages from both lists after indexing and discards the
    /// diagnostic if fewer than two remain or the orders agree.
    ///
    /// Emit this even without a current name collision. A later package upgrade
    /// could introduce one without a source change. The `range` covers the `if`.
    AmbiguousAttachOrder {
        packages: Vec<String>,
        consequence_packages: Vec<String>,
        range: TextRange,
    },
    /// A `library()`/`require()` attach whose package doesn't resolve. `range`
    /// points at the attach call.
    UninstalledPackage { package: String, range: TextRange },

    /// This file takes part in a cycle of `source()` calls, so it was indexed
    /// with [`NoopImportsResolver`](crate::NoopImportsResolver) and sees nothing
    /// from the files it sources. Carries no range: under that resolver a bare
    /// `source()` isn't recognized as effectful, so there's no recorded call to
    /// point at.
    SourceCycle,
}

/// Why an [`AmbiguousCalleeResolution`](SemanticDiagnostic::AmbiguousCalleeResolution)
/// could have read the other way, and where the competing site is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmbiguityReason {
    /// The callee is bound by a lazy-crossed ancestor with undetermined
    /// timing: a later assignment in parent code, or one from another
    /// deferred body that could run before or after us. `overwrite_range`
    /// points at that ancestor binding.
    LazyShadow { overwrite_range: TextRange },
    /// A local binding can replace the annotated function on some paths.
    /// In function lookup, `binding_range` points at a reaching callable or
    /// unknown, never at a non-function the call skips. A parenthesized head
    /// reads a value, so any reaching binding can be the witness.
    ConditionalShadow { binding_range: TextRange },
    /// A reachable attach could change the callee and the analysis of this
    /// call. `attach_range` identifies the attach site, including when a
    /// dependency of that package supplies the function.
    ConditionalAttach {
        package: String,
        attach_range: TextRange,
    },
    /// Known evaluations of the helper whose body contains the call
    /// disagree about an argument: one captures it as code, whole or with
    /// holes, and another evaluates it. The call itself is the evidence,
    /// so there is no competing site.
    ConflictingArgumentTreatment,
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
