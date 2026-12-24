//! Builds the [`SemanticIndex`] for one R file.
//!
//! The builder splits work by "scan unit": the file or a lazy body (a function,
//! a lazy NSE body like `reactive()`). A unit is coarser than a scope. An eager
//! scope nested inside it, like `local({ ... })`, is part of the same scan unit,
//! while a lazy body starts a new one.
//!
//! Each scan unit is built in two passes: a scan, then a walk. The walk is the
//! pass that writes the arenas (scopes, symbols, definitions, uses, use-def
//! maps). It can only write them correctly if it already knows two things about
//! the scope it's in, and neither is knowable at its own cursor:
//!
//! - Which calls are NSE, so it can push the scope for `local({ ... })` inline
//!   as it reaches the call. That turns on whether the callee is shadowed at
//!   that point in the flow.
//!
//! - The complete set of names the scope binds, so it can resolve a nested
//!   scope's free variable to an ancestor binding. A lazy body (a function, a
//!   `reactive()`) can reference a definition the ancestor's own walk hasn't
//!   reached yet. That ancestor lookup is what the walk records as an enclosing
//!   snapshot.
//!
//! The two passes therefore need different flow states. The scan tracks
//! eager bindings per frame. At an `if` join, a frame definitely binds a name
//! only if it binds it on every path. The scan joins values only from paths
//! where the frame binds the name. On other paths, lookup continues in the
//! enclosing frame. This lets `source(p)` use an exact path even if different
//! frames supply the same value of `p`.
//!
//! The scan keeps exact values only when it knows the frame and order of
//! evaluation. A write it can't place invalidates each value it may overwrite.
//! The walk builds more precise structures, such as
//! the use-def map, where conditionality is recorded as `may_be_unbound`.

use std::borrow::Cow;
use std::iter;
use std::ops::Deref;
use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRForVariable;
use aether_syntax::AnyRSelector;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIdentifier;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RRoot;
use aether_syntax::RStringValue;
use aether_syntax::RSyntaxKind;
use attaches::ChosenChains;
use attaches::FlowAttaches;
use attaches::OperationInput;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenText;
use biome_rowan::WalkEvent;
pub(crate) use callee::resolve_qualified_effects;
use effects::writer_argument;
use effects::writes_names;
use invocation::initial_expansion_allowance;
#[cfg(feature = "testing")]
pub use invocation::limit_expansion_allowance;
use invocation::ActiveInvocation;
use invocation::CallObservations;
#[cfg(feature = "testing")]
pub use invocation::ExpansionAllowanceGuard;
use invocation::HELPER_ALLOWANCE;
use oak_core::string::decode_string;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use records::SiteRecords;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use scan::ArgumentEffects;
use scan::AttachStatus;
use scan::BindingSites;
use scan::CallRecord;
use scan::DeferredBody;
use scan::FileAttach;
use scan::FileExit;
use scan::FlowState;
pub(crate) use scan::KnownFunction;
use scan::OpenScope;
pub(crate) use scan::WrittenScope;
use smallvec::SmallVec;
use url::Url;

use crate::declaration::Declaration;
use crate::effects::source_dir_idiom;
use crate::effects::ArgumentUse;
use crate::effects::CallMatch;
use crate::effects::DeclarationTable;
use crate::effects::EffectSite;
use crate::effects::EnclosingWrite;
use crate::effects::JoinedUses;
use crate::effects::LookupFrames;
use crate::effects::ResolvedArgumentEffect;
use crate::name_set::NameSet;
use crate::resolver::ExportWrites;
use crate::resolver::ImportsResolver;
use crate::resolver::WriteKinds;
use crate::semantic_index::AttachCandidates;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachSite;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::CandidateSlots;
use crate::semantic_index::CapturedRegion;
use crate::semantic_index::CapturedRegions;
use crate::semantic_index::Definition;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::EnclosingSnapshotId;
use crate::semantic_index::EnclosingSnapshotKey;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::NamespaceAccess;
use crate::semantic_index::NamespaceAccessKind;
use crate::semantic_index::ResourceDenial;
use crate::semantic_index::Scope;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::SemanticCall;
use crate::semantic_index::SemanticCallKind;
use crate::semantic_index::SemanticIndex;
use crate::semantic_index::SourcedReport;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::SymbolId;
use crate::semantic_index::SymbolTableBuilder;
use crate::semantic_index::Use;
use crate::semantic_index::UseId;
use crate::semantic_index::UseKind;
#[cfg(feature = "testing")]
use crate::source_operation::SelectionCounts;
use crate::source_operation::SourceOperations;
use crate::use_def_map::Bindings;
use crate::use_def_map::GlobalProjections;
use crate::use_def_map::GlobalView;
use crate::use_def_map::UseDefMapBuilder;

mod attaches;
mod body_names;
mod callee;
mod control;
mod effects;
mod invocation;
mod records;
mod scan;
mod super_targets;
mod walk;

/// Build a [`SemanticIndex`] from a parsed R file with cross-file
/// information supplied by `resolver`. See [`ImportsResolver`] for the
/// available impls.
///
/// The private `semantic_index::builder` module documents the scan/walk split.
/// The scan ([`scan_expression`]) runs first over each scope, then the walk
/// ([`walk_expression`]) reuses its decisions and pushes NSE scopes inline.
///
/// [`scan_expression`]: SemanticIndexBuilder::scan_expression
/// [`walk_expression`]: SemanticIndexBuilder::walk_expression
pub fn build_index(root: &RRoot, resolver: impl ImportsResolver) -> SemanticIndex {
    let range = root.syntax().text_trimmed_range();

    let mut builder = SemanticIndexBuilder::new(range, resolver);
    builder.scan.super_targets = super_targets::collect(root, &builder.resolver);
    builder.scan_file(&root.statements());
    builder.walk_statement_list(&root.statements());
    builder.finish()
}

// Maintains the preorder allocation invariant on `Scope::descendants`. The
// parallel arrays are pushed in lockstep so they stay indexed by the same
// `ScopeId`.
struct SemanticIndexBuilder<R: ImportsResolver> {
    resolver: R,
    scopes: IndexVec<ScopeId, Scope>,
    current_scope: ScopeId,
    // Both passes write records: the scan its decisions about written sites
    // and the callees static evaluation consulted, the walk the dependencies
    // of the heads it indexes and its own diagnostics.
    records: SiteRecords,
    scan: ScanState,
    walk: WalkState,
}

/// The scan's evaluation state and the facts the whole file shares.
///
/// A record of a written site that the walk or `finish()` consumes belongs in
/// [`SiteRecords`], not here. Some state here still refers to written sites:
///
/// - `bound_anywhere` holds each arena scope's binding sites, which the walk
///   also reads.
/// - `back_edges`, the sites in `attached_so_far` and `deferred_bodies` queue
///   work that records later (in `flush_loop_disputes()`, at a join that ends
///   an attach, in `scan_deferred_bodies()`). That work writes to the
///   `SiteRecords` installed when it runs, not the one installed when it was
///   queued.
///
/// Binding state comes in two views, because eager and lazy code ask
/// different questions.
///
/// - An eager callee is shadowed only by bindings that already ran.
///   `bound_so_far` reflects this view. It rewinds at branch joins and is
///   reseeded for each scan unit. Forward bindings (defined later) and
///   deferred bindings (`on.exit()`) don't enter `bound_so_far`. A `<<-`
///   target enters it as possibly bound, which is enough to make a callee
///   of that name uncertain but never shadows it.
/// - A lazy body runs after its scope has finished and resolves symbols
///   in the whole scope. `bound_anywhere` reflects this view.
///
/// Both views are written together by `record_binding()`. They diverge on
/// two rules. Names inherited from enclosing scopes seed `bound_so_far` only,
/// via `begin_scan()`. Names bound by a deferred body reach the owner's
/// `bound_anywhere` only, because the deferred scan restores `bound_so_far`
/// afterwards, so the name is visible to lazy readers without shadowing an
/// eager callee after the call.
struct ScanState {
    cursor: control::Cursor<scan::ScanPredecessor>,
    frames: scan::FrameIds,
    bound_anywhere: IndexVec<ScopeId, BindingSites>,
    // For each function body of a script, the names its global `source()`
    // calls may import into the global frame, with their binding sites. The
    // walk gives the body a `GlobalView` of these names, and the scans of
    // functions defined in the body check them for lazy shadows (see
    // `lazy_shadow_in_arena()`). Absent for most bodies.
    body_globals: FxHashMap<ScopeId, scan::BindingSites>,
    bound_so_far: FlowState,
    visit: scan::Visit,
    // Possible writes in each active region, innermost last. For hooks and
    // blocks that may share the caller's frame, `leave_shared_frame()`
    // invalidates any caller values the region may have overwritten.
    // `leave_block()` discards private writes but passes on untracked writes
    // and uncertainty about unnamed targets. Writes recorded for the file
    // frame go straight to the first summary so they survive a block exit.
    write_summaries: Vec<NameSet>,
    // Lazy bodies can run after closures defined later in the file. Collect
    // the names code may bind in an enclosing frame (`<<-` targets,
    // `assign(inherits = TRUE)` names) before scanning and withhold their
    // values file-wide. Targets from sourced files apply from the `source()`
    // call onward.
    super_targets: NameSet,
    // Calls that select the global environment can write there even when
    // the file is sourced into a private frame (see `WriteKinds::GLOBAL`).
    global_writes: NameSet,
    // Top-level writes the scan can't place, which may land in any frame,
    // including one of a file sourcing this one (see `WriteKinds::UNPLACED`).
    unplaced_writes: NameSet,
    // What the file's top-level scan leaves, for a file sourcing this one.
    file_exit: FileExit,
    // A source path, assigned name or evaluation frame depends on imports,
    // as in `nm <- c("q"); assign(nm, v)` or `evalq(x <- 1, environment())`.
    // A sourcing file may resolve the call differently and make the write
    // hit another name or frame, so `scan_file()` reports an unknown write.
    // Only writes in the file's own scan unit
    // count: function bodies are scanned after `file_exit` is saved.
    import_dependent_write: bool,
    // Unordered hooks in an ancestor may rebind a callee before
    // a lazy body runs. `begin_scan()` inherits this flag from every ancestor's
    // completed scan, not just from the definition-site snapshot.
    frames_with_unordered_hooks: FxHashSet<ScopeId>,
    // Scopes the scan has entered that are not yet allocated in the arena,
    // innermost last.
    open_scopes: Vec<OpenScope>,
    // Package order on every path so far, possible sites and direct branch
    // witnesses. A lazy body inherits masks but not the parent's witnesses.
    attached_so_far: FlowAttaches,
    // `attached_so_far` and its copies share the links of their chosen orders.
    chosen_chains: ChosenChains,
    next_attach_occurrence: u32,
    // Candidates of a dynamic attach that names no package. The walk emits
    // no `Attach` call for them, so they are the only occurrences without
    // a slot.
    slotless_candidates: FxHashSet<AttachOccurrence>,
    // Attach sites from the hooks of the current scan unit, the file or a
    // lazy owner. Each hook scanned later starts with them as possible
    // sites, and `end_scan()` merges them for the walk of the unit's lazy
    // bodies, which may run after the hooks. This misses an `on.exit()`
    // that runs when an eager `local()` returns.
    hook_masks: FxHashSet<AttachSite>,
    // Attaches forwarded from a file sourced in a lazy scope can mask a
    // callee but cannot supply its declaration. A direct attach kept at a
    // join is also mask-only if every attach of that package on the other
    // arm is mask-only.
    // Occurrences are unique across the file, so these marks need no
    // restoration on scope exit.
    mask_only_attaches: FxHashSet<AttachOccurrence>,
    back_edges: Vec<scan::BackEdge>,
    // The parent's lookup path at the definition. It includes packages
    // attached in a guarding branch, but can also include later attaches
    // from earlier scans of ancestors. Empty for the file scope.
    attached_inherited: Vec<String>,
    // Length of `attached_so_far` when the current scan unit started, set by
    // `begin_scan()` and for each deferred body. A function body is scanned
    // after its enclosing unit's whole scan, so entries below this mark
    // include attaches the enclosing body makes after the function is
    // defined or called. Entries above it are the current unit's own.
    attach_entry: usize,
    // Packages certainly attached when the current scan unit starts running,
    // for lookup and branch-order diagnostics: the enclosing unit's entry state
    // plus its attaches above its `attach_entry`, up to this unit's
    // definition point. `attached_inherited` instead copies the enclosing
    // unit's whole lookup path, so NSE resolution in a body sees
    // attaches its ancestors make after defining it. Those must not count
    // here: an attach an ancestor makes after calling the body would hide a
    // disagreement, through any number of nested definitions.
    attached_on_entry: Vec<AttachSite>,
    // File-wide sites, including deferred hooks and unconfirmed source
    // effects. These survive even when the hook's flow is restored. Only
    // a witnessed site can explain a competing effect to the user.
    attached_anywhere: Vec<FileAttach>,
    // One call can attach the same package directly and through a sourced
    // file. The first attach can establish the package's position and the
    // second can be a no-op, even though both have the same range.
    attach_status: FxHashMap<AttachOccurrence, AttachStatus>,
    // `Current + Lazy` bodies (e.g. `rlang::on_load()`) queued at their call
    // sites, scanned when their enclosing scan unit finishes.
    deferred_bodies: Vec<DeferredBody>,
    // The operations of the helper the scan is evaluating at its call, if
    // any. The writes that reach each path live in `bound_so_far`, so every
    // snapshot and join carries them.
    invocation: Option<ActiveInvocation>,
    // Callees and imports observed at each call in a helper's body, keyed
    // by that inner call's range. The enclosing scan evaluates the helper
    // before the walk reaches its definition, so the body's own scan can
    // use observations from calls written after the definition.
    observed_calls: FxHashMap<TextRange, CallObservations>,
    // The outermost scope skipped at each bare call head, keyed by the
    // head's range. Keep this outside `SiteRecords` because helper evaluation
    // discards its scratch records before the walk indexes the body.
    skipped_heads: FxHashMap<TextRange, WrittenScope>,
    // Byte limit for the outer helper's trimmed body plus all trimmed
    // bodies entered in its arguments or body. Tests can raise
    // `HELPER_ALLOWANCE` to exercise replay on larger bodies.
    helper_allowance: u32,
    // Values returned to the innermost helper. A nested return target
    // sets them aside until the helper's target is active again.
    returned_values: Option<scan::ReturnedValues>,
    // One set of possible writes per suspended caller, outermost first.
    // A write to an unidentified environment may reach any of them, so
    // each caller applies it on resuming (see `resume_caller()`).
    suspended_writes: Vec<NameSet>,
    // Bytes left for the outer call, from planning until its body ends.
    // Helpers in its arguments and body share the allowance, but only those
    // in the body share its invocation record. In `h(h(x))`, the outer body
    // isn't active yet, so the inner call isn't recursive. The walk replays
    // the inner call's record at its own call site.
    helper_bytes: Option<u32>,
    // Count refusals during evaluations and while planned entries scan
    // their arguments. Each call saves the count at planning time. An
    // increase before the body ends means the scan may have missed effects,
    // so the result is unknown. The count never rolls back, but a call
    // planned after a refusal can still have an exact result.
    // Refusing the call that opened the allowance also counts. Any enclosing
    // helper then has a body too large to enter anyway.
    helper_refusals: u32,
    // What remains of the file's expansion allowance for the whole build
    // (see `EXPANSION_ALLOWANCE`). Nothing refunds it.
    expansion_remaining: u32,
    // The first call refused by a work limit (see
    // `SemanticIndex::resource_denial()`). Branch joins and loop exits
    // restore only bindings and attaches, so neither this field nor
    // `expansion_remaining` is rolled back.
    resource_denial: Option<ResourceDenial>,
    // The first deferred reload of this file that the resolver didn't
    // follow (see `SemanticIndex::deferred_self_reload()`). Never rolled
    // back, as for `resource_denial`.
    deferred_self_reload: Option<TextRange>,
    // Files that `source()` loads into its caller's frame or an untracked
    // frame during helper evaluation, keyed by the `source()` call's range.
    // Branch joins and loop exits must keep files seen on any path.
    private_sources: FxHashMap<TextRange, FxHashSet<Url>>,
    // When lookup skips a non-function to reach a helper,
    // `consume_entry_skip()` checks whether this count changed while the
    // body ran. A change means the choice of helper may affect bindings
    // outside its frame. One effect can count more than once.
    escaping_effects: u32,
}

/// State written by the walk pass: the per-scope arenas and the flat outputs
/// carried into the final [`SemanticIndex`]. Note that the scan reads some of
/// this data mid-flight, which is why we keep both states in a single builder.
struct WalkState {
    in_delayed_value: bool,
    // A loop around an eager block can repeat a `source()` inside it.
    // `cursor.in_loop` ignores that loop because `break` can't leave the block.
    loops: usize,
    independent_skips: FxHashMap<(ScopeId, DefinitionId), CalleeKind>,
    captures: FxHashMap<ScopeId, Vec<CapturedRegion>>,
    /// See `SemanticIndex::also_captured()`.
    also_captured: Vec<TextRange>,
    cursor: control::Cursor<walk::OwnerSnapshot>,
    symbol_tables: IndexVec<ScopeId, SymbolTableBuilder>,
    definitions: IndexVec<ScopeId, IndexVec<DefinitionId, Definition>>,
    uses: IndexVec<ScopeId, IndexVec<UseId, Use>>,
    use_def_maps: IndexVec<ScopeId, UseDefMapBuilder>,
    // The chain of binding ancestors for a use, innermost first.
    enclosing_snapshots:
        FxHashMap<EnclosingSnapshotKey, SmallVec<[(ScopeId, EnclosingSnapshotId); 1]>>,
    // Lazy uses share a growing snapshot per `(use scope, nested symbol,
    // ancestor scope)`.
    lazy_snapshots: FxHashMap<(ScopeId, SymbolId, ScopeId), EnclosingSnapshotId>,
    semantic_calls: Vec<SemanticCall>,
    // Only occurrences in `ScanState::slotless_candidates` may lack a slot.
    attach_slots: FxHashMap<AttachOccurrence, usize>,
    // Each operation's first `Source` slot and scan input, indexed by `SourceRank`.
    source_operations: Vec<(usize, OperationInput)>,
    namespace_accesses: Vec<NamespaceAccess>,
    // The view of the global frame of each function body being walked
    // whose global `source()` calls import names (see `GlobalView`).
    global_views: FxHashMap<ScopeId, GlobalView>,
    global_projections: GlobalProjections,
    // The file scope's definitions that only a `GlobalView` holds, each
    // with the body whose view holds it.
    body_global_imports: Vec<(DefinitionId, ScopeId)>,
    // `ScanState::skipped_heads` with ranges resolved to scope and use IDs.
    observed_skips: Vec<((ScopeId, UseId), ScopeId)>,
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    fn new(range: TextRange, resolver: R) -> Self {
        let mut scopes = IndexVec::new();
        let mut symbol_tables = IndexVec::new();
        let mut definitions = IndexVec::new();
        let mut uses = IndexVec::new();
        let mut use_def_maps = IndexVec::new();
        let mut bound_anywhere = IndexVec::new();

        // The descendants range starts empty (`n+1..n+1`). `pop_scope` later
        // fills in `descendants.end` with the current arena length. Everything
        // allocated between push and pop is a descendant.
        let file_scope = scopes.push(Scope {
            parent: None,
            kind: ScopeKind::File,
            range,
            captures: Default::default(),
            descendants: ScopeId::from(1)..ScopeId::from(1),
        });

        // All `ScopeId`-indexed vecs must be pushed in lockstep so they stay
        // the same length. The `push_scope()` method is in charge of
        // guaranteeing that invariant after construction.
        symbol_tables.push(SymbolTableBuilder::new());
        definitions.push(IndexVec::new());
        uses.push(IndexVec::new());
        use_def_maps.push(UseDefMapBuilder::new());
        bound_anywhere.push(BindingSites::new());

        Self {
            scopes,
            current_scope: file_scope,
            records: SiteRecords::default(),
            resolver,
            scan: ScanState {
                cursor: Default::default(),
                frames: Default::default(),
                bound_anywhere,
                body_globals: FxHashMap::default(),
                bound_so_far: FlowState::default(),
                visit: scan::Visit::unit(),
                write_summaries: Vec::new(),
                super_targets: NameSet::default(),
                global_writes: NameSet::default(),
                unplaced_writes: NameSet::default(),
                file_exit: FileExit::default(),
                import_dependent_write: false,
                frames_with_unordered_hooks: FxHashSet::default(),
                attached_so_far: FlowAttaches::default(),
                chosen_chains: ChosenChains::default(),
                next_attach_occurrence: 0,
                slotless_candidates: FxHashSet::default(),
                hook_masks: FxHashSet::default(),
                mask_only_attaches: FxHashSet::default(),
                back_edges: Vec::new(),
                attached_inherited: Vec::new(),
                attach_entry: 0,
                attached_on_entry: Vec::new(),
                attached_anywhere: Vec::new(),
                attach_status: FxHashMap::default(),
                open_scopes: Vec::new(),
                deferred_bodies: Vec::new(),
                invocation: None,
                observed_calls: FxHashMap::default(),
                skipped_heads: FxHashMap::default(),
                helper_allowance: HELPER_ALLOWANCE,
                returned_values: None,
                suspended_writes: Vec::new(),
                helper_bytes: None,
                helper_refusals: 0,
                expansion_remaining: initial_expansion_allowance(),
                resource_denial: None,
                deferred_self_reload: None,
                private_sources: FxHashMap::default(),
                escaping_effects: 0,
            },
            walk: WalkState {
                in_delayed_value: false,
                loops: 0,
                independent_skips: FxHashMap::default(),
                captures: FxHashMap::default(),
                also_captured: Vec::new(),
                cursor: Default::default(),
                symbol_tables,
                definitions,
                uses,
                use_def_maps,
                enclosing_snapshots: FxHashMap::default(),
                lazy_snapshots: FxHashMap::default(),
                semantic_calls: Vec::new(),
                attach_slots: FxHashMap::default(),
                source_operations: Vec::new(),
                namespace_accesses: Vec::new(),
                global_views: FxHashMap::default(),
                global_projections: GlobalProjections::default(),
                body_global_imports: Vec::new(),
                observed_skips: Vec::new(),
            },
        }
    }

    fn push_scope(&mut self, kind: ScopeKind, range: TextRange) -> ScopeId {
        let parent = Some(self.current_scope);
        let next_raw = self.scopes.next_id().index() as u32;

        // Descendants start right after this scope. `end` is later filled in by
        // `pop_scope`.
        let descendants = ScopeId::from(next_raw + 1)..ScopeId::from(next_raw + 1);

        let id = self.scopes.push(Scope {
            parent,
            kind,
            range,
            captures: Default::default(),
            descendants,
        });
        self.current_scope = id;

        self.walk.symbol_tables.push(SymbolTableBuilder::new());
        self.walk.definitions.push(IndexVec::new());
        self.walk.uses.push(IndexVec::new());
        self.walk.use_def_maps.push(UseDefMapBuilder::new());
        self.scan.bound_anywhere.push(BindingSites::new());

        id
    }

    fn pop_scope(&mut self, id: ScopeId) {
        // Close the descendants range: everything allocated from `push_scope()`
        // to here is a descendant.
        self.scopes[id].descendants.end = self.scopes.next_id();
        self.current_scope = match self.scopes[id].parent {
            Some(parent) => parent,
            None => panic!("`pop_scope()` called on the file scope"),
        };
    }

    /// The scope that owns definitions of a `Current + Lazy` NSE scope. The
    /// climb is iterative to handle e.g. `on_load(on_load(...))`. Every other
    /// scope kind (`File`, `Function`, `Nse(Nested, _)`, `UnidentifiedNested`)
    /// owns its definitions and stops the climb.
    fn enclosing_owner(&self) -> Option<ScopeId> {
        let parent = self.scopes[self.current_scope].parent?;
        self.ancestor_scope_ids(parent)
            .find(|&scope| self.scopes[scope].kind.owns_bindings())
    }

    /// The scan unit that controls when code in `scope` runs: that scope itself
    /// when lazy, otherwise its nearest lazy ancestor. `None` means the code
    /// runs while the file loads.
    ///
    /// Mid-build twin of [`SemanticIndex::enclosing_lazy_scope`], reading the
    /// arena the walk is still filling in.
    fn enclosing_lazy_scope(&self, scope: ScopeId) -> Option<ScopeId> {
        self.ancestor_scope_ids(scope)
            .find(|&scope| self.scopes[scope].kind.is_lazy())
    }

    /// Returns `scope` and its ancestors, innermost first. Mirrors
    /// [`SemanticIndex::ancestor_scope_ids`] while the index is still being built.
    fn ancestor_scope_ids(&self, scope: ScopeId) -> impl Iterator<Item = ScopeId> + '_ {
        iter::successors(Some(scope), |&scope| self.scopes[scope].parent)
    }

    /// Whether `scope` binds `name` anywhere, regardless of flow position.
    /// `bound_anywhere` records syntactic bindings, including parameters,
    /// before the walk reaches them. `walked_binding()` adds `<<-` targets
    /// after their binding scope has been resolved.
    fn scope_binds_anywhere(&self, scope: ScopeId, name: &str) -> bool {
        self.walked_binding(scope, name).is_some() || self.scan.bound_anywhere[scope].binds(name)
    }

    /// Locate the overwrite for a lazy-shadow diagnostic. For names counted
    /// by [`scope_binds_anywhere()`](Self::scope_binds_anywhere), prefer the
    /// scan-collected site in `bound_anywhere`, falling back to a `<<-` target
    /// whose scope the walk has resolved.
    fn scope_binding_site(&self, scope: ScopeId, name: &str, kind: UseKind) -> Option<EffectSite> {
        if self.scan.bound_anywhere[scope].binds(name) {
            return self.scan.bound_anywhere[scope].site(name, kind);
        }

        let def = self.walked_binding(scope, name)?;
        Some(EffectSite::Witness(self.walk.definitions[scope][def].range))
    }

    /// A binding the walk has published, not merely a definition-site marker.
    fn walked_binding(&self, scope: ScopeId, name: &str) -> Option<DefinitionId> {
        let symbol = self.walk.symbol_tables[scope].id(name)?;
        if !self.walk.symbol_tables[scope]
            .symbol(symbol)
            .flags()
            .contains(SymbolFlags::IS_BOUND)
        {
            return None;
        }
        self.walk.use_def_maps[scope].first_published(symbol)
    }

    fn finish(mut self) -> SemanticIndex {
        self.scopes[ScopeId::from(0)].descendants.end = self.scopes.next_id();

        // The file scope's lazy snapshots have taken in every later
        // definition, so the global views can now overlay them.
        std::mem::take(&mut self.walk.global_projections)
            .apply(&mut self.walk.use_def_maps[ScopeId::from(0)]);

        // Add `on.exit()`/`on_load()` assignments to exports only after eager
        // uses and snapshots are complete, since these contexts are not live
        // during initial execution.
        self.walk.use_def_maps[ScopeId::from(0)].fold_lazy_defs();
        let source_calls = self.walk.use_def_maps[ScopeId::from(0)].take_source_calls();
        let file_final_bindings = self.walk.use_def_maps[ScopeId::from(0)]
            .final_bindings()
            .clone();
        let sourced_report = self.sourced_report(&file_final_bindings);
        let source_operations = self.publish_source_operations();
        let attach_candidates = publish_attach_candidates(
            std::mem::take(&mut self.records.attach_candidates),
            &self.walk.attach_slots,
            &self.scan.slotless_candidates,
        );

        let symbol_tables = self
            .walk
            .symbol_tables
            .into_iter()
            .map(|b| Arc::new(b.build()))
            .collect();

        let use_def_maps: IndexVec<ScopeId, _> = self
            .walk
            .use_def_maps
            .into_iter()
            .map(|b| Arc::new(b.finish()))
            .collect();

        let mut records = self.records;
        let dependencies = records.take_sorted_dependencies();

        let private_sources =
            unrecorded_private_sources(self.scan.private_sources, &self.walk.semantic_calls);

        for (scope, regions) in self.walk.captures {
            self.scopes[scope].captures = CapturedRegions::new(regions);
        }

        let (has_attaches, partial_attach_slots) = SemanticIndex::index_attaches(
            &self.walk.semantic_calls,
            &attach_candidates,
            &source_operations,
        );

        SemanticIndex {
            scopes: self.scopes,
            symbol_tables,
            definitions: self.walk.definitions,
            uses: self.walk.uses.into_iter().map(Arc::new).collect(),
            use_def_maps,
            enclosing_snapshots: self.walk.enclosing_snapshots,
            semantic_calls: self.walk.semantic_calls,
            has_attaches,
            partial_attach_slots,
            attach_candidates,
            has_dynamic_attach: records.has_dynamic_attach,
            has_dynamic_source: records.has_dynamic_source,
            callee_dependencies: dependencies,
            namespace_accesses: self.walk.namespace_accesses,
            diagnostics: records.diagnostics,
            final_bindings: file_final_bindings,
            sourced_report,
            independent_skips: self.walk.independent_skips,
            source_calls,
            source_operations,
            also_captured: SemanticIndex::normalize_also_captured(self.walk.also_captured),
            body_global_imports: SemanticIndex::normalize_body_global_imports(
                self.walk.body_global_imports,
            ),
            observed_skips: SemanticIndex::normalize_observed_skips(self.walk.observed_skips),
            observed_private_sources: SemanticIndex::normalize_observed_private_sources(
                private_sources,
            ),
            resource_denial: self.scan.resource_denial,
            deferred_self_reload: self.scan.deferred_self_reload,
            #[cfg(feature = "testing")]
            static_reads: records.static_reads,
            #[cfg(feature = "testing")]
            retained_exit_attaches: records.retained_exit_attaches,
        }
    }

    /// Only attaches the walk emits enter the chosen order, so every selected
    /// occurrence must have a slot. Of the possible occurrences, only those
    /// in `slotless_candidates` may lack a slot and be omitted.
    fn publish_source_operations(&mut self) -> SourceOperations {
        // `operations` owns every input until publication ends. No two
        // possible sets can reuse the same `Arc` address during that time,
        // so the address identifies a shared set.
        let operations = std::mem::take(&mut self.walk.source_operations);
        let chains = &self.scan.chosen_chains;
        let slots = &self.walk.attach_slots;
        let slotless = &self.scan.slotless_candidates;
        let mut builder = SourceOperations::builder();
        #[cfg(feature = "testing")]
        let mut counts = SelectionCounts {
            selected: chains.len(),
            possible: 0,
        };
        #[cfg(feature = "testing")]
        let mut counted = FxHashSet::default();
        for (first_source_slot, input) in &operations {
            let selected = builder.publish_chain(input.selected, |node| {
                let (occurrence, parent) = chains.link(node);
                match slots.get(&occurrence) {
                    Some(&slot) => (slot, parent),
                    None => panic!("Selected attach occurrence {occurrence:?} has no slot"),
                }
            });
            let possible = input.possible.as_ref().and_then(|possible| {
                let key = Arc::as_ptr(possible) as usize;
                #[cfg(feature = "testing")]
                if counted.insert(key) {
                    counts.possible += possible.len();
                }
                builder.publish_possible(key, || emitted_slots(possible, slots, slotless))
            });
            builder.push(*first_source_slot, selected, possible);
        }
        #[cfg(feature = "testing")]
        builder.set_construction_counts(counts);
        builder.finish()
    }

    /// Report non-exported writes, closure `<<-` targets, delayed writes and
    /// exported constants to files that source this one.
    ///
    /// A constant is a value static evaluation established in flow order,
    /// without import lookups, for a name every path leaves bound. A file
    /// with import-dependent write targets reports none, since a sourcing context
    /// can select a different target. A `<<-` target or lazy write target has none, since a closure or a
    /// forced promise may reassign it after the file ends.
    ///
    /// Constants and callee kinds keep whether they require the file's frame
    /// to be global (see [`ExportFact::requires_global_frame`]).
    ///
    /// [`ExportFact::requires_global_frame`]: crate::resolver::ExportFact::requires_global_frame
    fn sourced_report(&mut self, final_bindings: &IndexVec<SymbolId, Bindings>) -> SourcedReport {
        let FileExit {
            writes: mut non_exported_targets,
            values,
            mut callees,
            lazy_targets,
            global_writes,
            unplaced_writes,
        } = std::mem::take(&mut self.scan.file_exit);
        let symbols = &self.walk.symbol_tables[ScopeId::from(0)];
        let final_binding = |name: &str| symbols.id(name).and_then(|id| final_bindings.get(id));

        non_exported_targets.retain(|name| {
            final_binding(name).is_none_or(|bindings| bindings.definitions().is_empty())
        });
        // The working sets are moved into a fresh map, so the published
        // report doesn't keep the capacity of `non_exported_targets` from
        // before filtering.
        let mut writes = ExportWrites::default();
        writes.add_targets(WriteKinds::NON_EXPORTED, non_exported_targets);
        writes.add_targets(
            WriteKinds::SUPER,
            std::mem::take(&mut self.scan.super_targets),
        );
        writes.add_targets(WriteKinds::LAZY, lazy_targets);
        writes.add_targets(WriteKinds::GLOBAL, global_writes);
        writes.add_targets(WriteKinds::UNPLACED, unplaced_writes);

        let values = values
            .into_iter()
            .filter(|(name, _)| {
                !writes.may_write_after_exit(name) &&
                    final_binding(name).is_some_and(|bindings| !bindings.may_be_unbound())
            })
            .filter_map(|(name, value)| Some((name, value.into_export_fact()?)))
            .collect();
        callees.retain(|name, _| !writes.may_write_after_exit(name));
        SourcedReport {
            writes,
            values,
            callees,
        }
    }
}

/// One call can attach the same package twice at the same range, yet only
/// one evaluation may be a candidate at a given use. Its `Attach` slot
/// identifies which one. Uses that share a candidate set share one slice
/// of slots in ascending order.
fn publish_attach_candidates(
    candidates: AttachCandidates,
    slots: &FxHashMap<AttachOccurrence, usize>,
    slotless: &FxHashSet<AttachOccurrence>,
) -> CandidateSlots {
    // `candidates` owns every set until publication ends, so no address is
    // freed and reused by another set while the keys are compared.
    let mut by_set: FxHashMap<usize, Arc<[usize]>> = FxHashMap::default();
    candidates
        .iter()
        .map(|(&offset, sites)| {
            let published = by_set
                .entry(Arc::as_ptr(sites) as usize)
                .or_insert_with(|| {
                    let mut published = emitted_slots(sites, slots, slotless);
                    published.sort_unstable();
                    published.dedup();
                    published.into()
                });
            (offset, Arc::clone(published))
        })
        .collect()
}

/// Returns the `Attach` slots of `sites` in no particular order.
/// When a dynamic attach names no definite package, the walk emits no
/// `Attach` call for its candidates. Only these occurrences, recorded in
/// `slotless`, may lack a slot.
fn emitted_slots(
    sites: &FxHashSet<AttachSite>,
    slots: &FxHashMap<AttachOccurrence, usize>,
    slotless: &FxHashSet<AttachOccurrence>,
) -> Vec<usize> {
    sites
        .iter()
        .filter_map(|site| match slots.get(&site.occurrence) {
            Some(&slot) => Some(slot),
            None if slotless.contains(&site.occurrence) => None,
            None => panic!(
                "Possible attach occurrence {:?} has no slot",
                site.occurrence
            ),
        })
        .collect()
}

/// Extract the binding name and range from an assignment target expression.
/// Returns `None` for complex targets (`x$foo`, `x[1]`, etc.) that don't
/// represent simple name bindings.
fn assignment_name(target: &AnyRExpression) -> Option<(String, TextRange)> {
    match target {
        AnyRExpression::RIdentifier(ident) => {
            let name = ident.name_text();
            let range = ident.syntax().text_trimmed_range();
            Some((name, range))
        },
        // `"x" <- 1` is equivalent to `x <- 1` in R
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            let name = s.inner_string_text().ok()?.to_string();
            let range = s.syntax().text_trimmed_range();
            Some((name, range))
        },
        _ => None,
    }
}

/// Decode the binding name from [`assignment_target_root()`], including
/// string targets. Returns `None` if the root is missing, is not a name, or
/// cannot be decoded. Backtick names with escapes are undecodable here
/// because `name_text()` strips their delimiters but does not decode escapes.
fn assignment_root(target: &AnyRExpression) -> Option<String> {
    match assignment_target_root(target)? {
        AnyRExpression::RIdentifier(ident) => {
            let name = ident.name_text();
            (!name.contains('\\')).then_some(name)
        },
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            decode_string(s.value().ok()?.text_trimmed())
        },
        _ => None,
    }
}

/// Return the identifier bound by a replacement write, or `None` if the
/// index records no binding. For `x$a <- v` and `names(x)[2] <- v`, the root
/// is `x`. The scan and walk share this rule so their bindings agree. Callers
/// exclude `<<-` forms, which record no binding.
///
/// Consumers resolve preceding bindings through the root's use, so the
/// walk must record that use while evaluating the target and store it, with
/// its scope, in the definition. String roots such as `"x"[1] <- v` are
/// errors in R. Each call on the path to the root must
/// evaluate its first argument in the current frame, either as an ordinary
/// argument or through eager `evalq()`. `quote(x)[1] <- v` hides the root,
/// while `local(x)[1] <- v` evaluates it in a child scope.
///
/// Inspect `target` after the scan records its argument effects and before
/// the walk consumes them in `take_call_record()`.
fn replacement_root(
    target: &AnyRExpression,
    call_records: &FxHashMap<TextRange, CallRecord>,
) -> Option<RIdentifier> {
    let AnyRExpression::RIdentifier(root) = assignment_target_root(target)? else {
        return None;
    };
    for node in root.syntax().ancestors() {
        if let Some(call) = RCall::cast_ref(&node) {
            if !evaluates_first_argument_here(&call, call_records) {
                return None;
            }
        }
        if &node == target.syntax() {
            break;
        }
    }
    Some(root)
}

fn evaluates_first_argument_here(
    call: &RCall,
    call_records: &FxHashMap<TextRange, CallRecord>,
) -> bool {
    let effect = call_records
        .get(&call.syntax().text_trimmed_range())
        .and_then(|record| match &record.arguments {
            ArgumentEffects::Ordinary => None,
            ArgumentEffects::Scanned(actuals) => actuals.first(),
            ArgumentEffects::Walked => {
                stdext::debug_panic!("Replacement target inspected after the walk");
                None
            },
        })
        .and_then(|actual| actual.effect.as_ref());
    matches!(
        effect,
        None | Some(ResolvedArgumentEffect::EvalQ {
            env: EvalEnv::Current,
            timing: EvalTiming::Eager,
        })
    )
}

/// Add the names `call` may bind in an enclosing frame to `targets`. A
/// bare callee counts the assign declarations of every package that
/// declares its name, since this prepass runs before any callee is resolved.
fn insert_call_super_targets(targets: &mut NameSet, call: &RCall, resolver: &dyn ImportsResolver) {
    let head = call_head(call);
    match &head {
        CallHead::Undecodable => targets.mark_incomplete(),
        CallHead::Dynamic => {},
        _ if head.assignment_operator() == Some(AssignmentOperator::Super) => {
            insert_target_root(targets, call.argument_value(0).as_ref());
        },
        CallHead::Bare { name: function, .. } => {
            for declaration in resolver.declarations().lookup_any(function) {
                insert_enclosing_write(targets, declaration, call, resolver);
            }
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => {
            if let Some(declaration) = resolve_qualified_effects(
                resolver,
                package,
                function,
                *access,
                Declaration::has_assign,
            )
            .candidate()
            {
                insert_enclosing_write(targets, declaration, call, resolver);
            }
        },
    }
}

fn insert_target_root(targets: &mut NameSet, target: Option<&AnyRExpression>) {
    match target.and_then(assignment_root) {
        Some(name) => targets.insert(&name),
        None => targets.mark_incomplete(),
    }
}

fn insert_enclosing_write(
    targets: &mut NameSet,
    declaration: &Declaration,
    call: &RCall,
    resolver: &dyn ImportsResolver,
) {
    if !declaration.has_assign() {
        return;
    }
    match CallMatch::new(declaration, call).enclosing_write(resolver) {
        EnclosingWrite::None => {},
        EnclosingWrite::Name(name) => targets.insert(&name),
        EnclosingWrite::Unknown => targets.mark_incomplete(),
    }
}

/// The names evaluating `expr` in a frame may bind there, read from its
/// syntax alone: the roots of its assignment targets, including those of
/// direct calls to assignment operators and of binding operators such as
/// `%<>%`), loop variables and literal targets of annotated writers. A
/// write without a known target covers every name.
/// Function bodies run in frames of their own and are skipped.
fn frame_writes(expr: &AnyRExpression, resolver: &dyn ImportsResolver) -> NameSet {
    let mut writes = NameSet::default();
    let mut preorder = expr.syntax().preorder();
    while let Some(event) = preorder.next() {
        let WalkEvent::Enter(node) = event else {
            continue;
        };
        if RFunctionDefinition::can_cast(node.kind()) {
            preorder.skip_subtree();
        } else if let Some(stmt) = aether_syntax::RForStatement::cast_ref(&node) {
            match stmt.variable().ok().as_ref().and_then(for_variable_name) {
                Some(name) => writes.insert(&name),
                None => writes.mark_incomplete(),
            }
        } else if let Some(bin) = RBinaryExpression::cast_ref(&node) {
            insert_operator_writes(&mut writes, &bin, resolver.declarations());
        } else if let Some(call) = RCall::cast_ref(&node) {
            insert_call_writes(&mut writes, &call, resolver);
        }
    }
    writes
}

fn insert_operator_writes(
    writes: &mut NameSet,
    bin: &RBinaryExpression,
    declarations: &DeclarationTable,
) {
    if bin.is_assignment() {
        let target = if bin.is_right_assignment() {
            bin.right()
        } else {
            bin.left()
        };
        insert_target_root(writes, target.ok().as_ref());
        return;
    }
    let Ok(op) = bin.operator() else {
        return;
    };
    let binds = matches!(op.kind(), RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS) &&
        declarations
            .lookup_any(op.text_trimmed())
            .any(Declaration::has_assign);
    if binds {
        insert_target_root(writes, bin.left().ok().as_ref());
    }
}

fn insert_call_writes(writes: &mut NameSet, call: &RCall, resolver: &dyn ImportsResolver) {
    let head = call_head(call);
    if head.assignment_operator().is_some() {
        insert_target_root(writes, call.argument_value(0).as_ref());
        return;
    }
    let mut declared_write = |declaration: &Declaration| {
        if declaration.has_source() || declaration.has_eval() {
            writes.mark_incomplete();
        } else if declaration.has_assign() {
            match CallMatch::new(declaration, call).literal_target() {
                Some(name) => writes.insert(&name),
                None => writes.mark_incomplete(),
            }
        }
    };
    match &head {
        CallHead::Bare { name, .. } => {
            for declaration in bare_declarations(resolver, name) {
                declared_write(&declaration);
            }
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => {
            if let Some(declaration) =
                resolve_qualified_effects(resolver, package, function, *access, |declaration| {
                    declaration.writes_names() || declaration.has_eval()
                })
                .candidate()
            {
                declared_write(declaration);
            }
        },
        CallHead::Undecodable => writes.mark_incomplete(),
        CallHead::Dynamic => {},
    }
    let declarations = head.argument_declarations(resolver.declarations());
    // The writer check reads only the probed uses, whatever their frame.
    let uses = JoinedUses::new(
        call,
        declarations.into_iter().map(Some),
        &mut LookupFrames::unknown(),
    );
    if writer_argument(call, uses.probed(), |head| match head {
        CallHead::Bare { name, .. } => {
            bare_declarations(resolver, &name).any(|declaration| writes_names(&declaration))
        },
        CallHead::Qualified {
            package,
            function,
            access,
        } => resolve_qualified_effects(resolver, &package, &function, access, writes_names)
            .candidate()
            .is_some_and(writes_names),
        CallHead::Undecodable => true,
        CallHead::Dynamic => false,
    }) {
        writes.mark_incomplete();
    }
}

/// Without a resolved binding, consider every package's handler for this
/// name and the `sourceDir()` idiom.
fn bare_declarations<'a>(
    resolver: &'a dyn ImportsResolver,
    name: &str,
) -> impl Iterator<Item = Cow<'a, Declaration>> {
    let idiom = source_dir_idiom(name).map(|idiom| Cow::Owned(Declaration::clone(&idiom)));
    resolver
        .declarations()
        .lookup_any(name)
        .map(Cow::Borrowed)
        .chain(idiom)
}

/// An assignment operator called directly as a function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AssignmentOperator {
    /// `<-` or `=`.
    Local,
    /// `<<-`.
    Super,
}

impl AssignmentOperator {
    fn from_name(name: &str) -> Option<AssignmentOperator> {
        match name {
            "<-" | "=" => Some(AssignmentOperator::Local),
            "<<-" => Some(AssignmentOperator::Super),
            _ => None,
        }
    }
}

/// How a call or function-valued argument names a function.
pub(crate) enum CallHead {
    /// `f()` and `"f"()` look for a function. `(f)()` reads the value of
    /// `f` at the inner identifier.
    Bare {
        name: HeadName,
        range: TextRange,
        kind: UseKind,
    },
    /// `pkg::name` or `pkg:::name`, possibly in parentheses.
    Qualified {
        package: HeadName,
        function: HeadName,
        access: NamespaceAccessKind,
    },
    /// A name whose spelling the scan can't decode, such as the escaped
    /// backtick name `` `\x61ssign` ``. It may name any function.
    Undecodable,
    /// Any other callee expression, such as `f()()` or `x$f`.
    Dynamic,
}

impl CallHead {
    /// The syntax-only writer check has no search path, so it considers all
    /// packages for a bare name. For a qualified name it checks only the
    /// named package's declarations, without following re-exports.
    fn argument_declarations<'a>(
        &self,
        table: &'a DeclarationTable,
    ) -> SmallVec<[&'a Declaration; 1]> {
        let (function, package) = match self {
            Self::Bare { name, .. } => (name, None),
            Self::Qualified {
                package, function, ..
            } => (function, Some(&**package)),
            Self::Undecodable | Self::Dynamic => return SmallVec::new(),
        };
        table
            .lookup_argument_uses(function)
            .filter(|(owner, _)| package.is_none_or(|package| package == *owner))
            .map(|(_, declaration)| declaration.as_ref())
            .collect()
    }

    /// R evaluates `` `<<-`(x, v) `` as `x <<- v`.
    fn assignment_operator(&self) -> Option<AssignmentOperator> {
        match self {
            CallHead::Bare { name: function, .. } | CallHead::Qualified { function, .. } => {
                AssignmentOperator::from_name(function)
            },
            CallHead::Undecodable | CallHead::Dynamic => None,
        }
    }
}

/// A decoded callee name. It borrows the token's text when the spelling
/// needs no decoding, so recognizing a call's head doesn't allocate.
pub(crate) enum HeadName {
    Token(TokenText),
    Decoded(String),
}

impl Deref for HeadName {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            HeadName::Token(text) => text,
            HeadName::Decoded(name) => name,
        }
    }
}

/// What a name's spelling decodes to.
enum Spelling {
    Name(HeadName),
    Undecodable,
}

pub(crate) fn call_head(call: &RCall) -> CallHead {
    match call.function() {
        Ok(func) => function_head(func),
        Err(_) => CallHead::Dynamic,
    }
}

/// Only a direct identifier or string names a callee. Parentheses turn
/// an identifier into a value read and a string into data.
pub(super) fn function_head(expr: AnyRExpression) -> CallHead {
    if matches!(expr, AnyRExpression::RParenthesizedExpression(_)) {
        return named_head(strip_parentheses(expr), UseKind::Value);
    }
    named_head(expr, UseKind::Function)
}

fn named_head(expr: AnyRExpression, kind: UseKind) -> CallHead {
    match &expr {
        AnyRExpression::RNamespaceExpression(namespace) => qualified_head(namespace),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(_)) if kind == UseKind::Value => {
            CallHead::Dynamic
        },
        _ => bare_head(&expr, kind),
    }
}

impl From<ArgumentUse> for CallHead {
    fn from(usage: ArgumentUse) -> Self {
        // Unlike an ordinary value read, `Get` reads the name in a string.
        bare_head(&usage.site, usage.kind)
    }
}

fn bare_head(expr: &AnyRExpression, kind: UseKind) -> CallHead {
    let spelling = match expr {
        AnyRExpression::RIdentifier(ident) => identifier_spelling(ident),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => string_spelling(string),
        _ => None,
    };
    match spelling {
        Some(Spelling::Name(name)) => CallHead::Bare {
            name,
            range: expr.syntax().text_trimmed_range(),
            kind,
        },
        Some(Spelling::Undecodable) => CallHead::Undecodable,
        None => CallHead::Dynamic,
    }
}

fn qualified_head(ns_expr: &RNamespaceExpression) -> CallHead {
    let package = ns_expr
        .left()
        .ok()
        .and_then(|left| selector_spelling(&left));
    let function = ns_expr
        .right()
        .ok()
        .and_then(|right| selector_spelling(&right));
    match (package, function) {
        (Some(Spelling::Name(package)), Some(Spelling::Name(function))) => {
            let Some(access) = namespace_access_kind(ns_expr) else {
                return CallHead::Dynamic;
            };
            CallHead::Qualified {
                package,
                function,
                access,
            }
        },
        (Some(Spelling::Undecodable), _) | (_, Some(Spelling::Undecodable)) => {
            CallHead::Undecodable
        },
        _ => CallHead::Dynamic,
    }
}

fn namespace_access_kind(expr: &RNamespaceExpression) -> Option<NamespaceAccessKind> {
    match expr.operator().ok()?.kind() {
        RSyntaxKind::COLON2 => Some(NamespaceAccessKind::Export),
        RSyntaxKind::COLON3 => Some(NamespaceAccessKind::Internal),
        _ => None,
    }
}

fn selector_spelling(selector: &AnyRSelector) -> Option<Spelling> {
    match selector {
        AnyRSelector::RIdentifier(ident) => identifier_spelling(ident),
        AnyRSelector::RStringValue(s) => string_spelling(s),
        AnyRSelector::RDots(_) | AnyRSelector::RDotDotI(_) | AnyRSelector::RBogusSelector(_) => {
            None
        },
    }
}

/// The identifier's text without the backticks that quote it. A name with
/// an escape is undecodable, as in [`assignment_root()`].
fn identifier_spelling(ident: &RIdentifier) -> Option<Spelling> {
    let text = ident.name_token().ok()?.token_text_trimmed();
    let quoted = text.len() >= TextSize::from(2) && text.starts_with('`') && text.ends_with('`');
    let text = if quoted {
        let inner = TextRange::new(TextSize::from(1), text.len() - TextSize::from(1));
        text.slice(inner)
    } else {
        text
    };
    if text.contains('\\') {
        return Some(Spelling::Undecodable);
    }
    Some(Spelling::Name(HeadName::Token(text)))
}

fn string_spelling(s: &RStringValue) -> Option<Spelling> {
    let token = s.value().ok()?;
    Some(match decode_string(token.text_trimmed()) {
        Some(name) => Spelling::Name(HeadName::Decoded(name)),
        None => Spelling::Undecodable,
    })
}

fn for_variable_name(variable: &AnyRForVariable) -> Option<String> {
    match variable {
        AnyRForVariable::RIdentifier(ident) => Some(ident.name_text()),
        AnyRForVariable::RDots(_) => Some(String::from("...")),
        AnyRForVariable::RDotDotI(ddi) => Some(ddi.syntax().text_trimmed().to_string()),
        AnyRForVariable::RBogusForVariable(_) => None,
    }
}

fn is_super_assignment(bin: &RBinaryExpression) -> bool {
    let Ok(op) = bin.operator() else {
        return false;
    };
    matches!(
        op.kind(),
        RSyntaxKind::SUPER_ASSIGN | RSyntaxKind::SUPER_ASSIGN_RIGHT
    )
}

/// A [`SemanticCallKind::Source`] record must match both the file and the
/// call. One call can source several files, and two calls can source the
/// same file into different frames.
fn unrecorded_private_sources(
    mut observed: FxHashMap<TextRange, FxHashSet<Url>>,
    calls: &[SemanticCall],
) -> Vec<Url> {
    if observed.is_empty() {
        return Vec::new();
    }
    for call in calls {
        let SemanticCallKind::Source {
            resolved: Some(url),
            ..
        } = call.kind()
        else {
            continue;
        };
        if let Some(urls) = observed.get_mut(&call.range()) {
            urls.remove(url);
        }
    }
    observed.into_values().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::AnyRExpression;
    use aether_syntax::RCall;
    use aether_syntax::RFunctionDefinition;
    use biome_rowan::AstNode;
    use biome_rowan::TextRange;
    use biome_rowan::TextSize;
    use url::Url;

    use super::call_head;
    use super::control::LoopVisitor;
    use super::control::ReturnBoundary;
    use super::control::Scan;
    use super::control::Walk;
    use super::frame_writes;
    use super::invocation::EffectOpKind;
    use super::super_targets;
    use super::writer_argument;
    use super::CallHead;
    use super::SemanticIndexBuilder;
    use crate::effects::CalleeOrigin;
    use crate::effects::DeclarationTable;
    use crate::effects::JoinedUses;
    use crate::effects::LookupFrames;
    use crate::resolver::ImportedEffects;
    use crate::resolver::SourceContext;
    use crate::resolver::SourceMiss;
    use crate::semantic_index::CalleeSite;
    use crate::semantic_index::CalleeUsage;
    use crate::semantic_index::ResourceLimit;
    use crate::semantic_index::ScopeId;
    use crate::semantic_index::SemanticCallKind;
    use crate::semantic_index::SemanticDiagnostic;
    use crate::semantic_index::UseKind;
    use crate::stubs::bundled_declarations;
    use crate::stubs::parse_stub;
    use crate::ExportWrites;
    use crate::ImportsResolver;
    use crate::NoopImportsResolver;
    use crate::SourceResolution;

    #[test]
    fn writer_probe_visits_each_use_once() {
        let stub = |statements: &str| {
            let code = format!("probe <- function(x, y, z) declare(oak({{ {statements} }}))");
            let stub = parse_stub(&parse(&code, RParserOptions::default()).tree());
            assert!(stub.diagnostics().is_empty());
            stub
        };
        let first = stub("Get(.(x)); MatchFun(.(y))");
        let second = stub("if (.(is.character(x))) GetFunction(.(x)); MatchFun(.(y)); Get(.(z))");
        let table = DeclarationTable::new([("a", &first), ("b", &second)]);
        let parsed = parse(
            r#"probe(z = "last", y = sym, x = "first")"#,
            RParserOptions::default(),
        );
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let mut probes = Vec::new();
        let declarations = call_head(&call).argument_declarations(&table);
        let uses = JoinedUses::new(
            &call,
            declarations.into_iter().map(Some),
            &mut LookupFrames::unknown(),
        );
        assert!(!writer_argument(&call, uses.probed(), |head| {
            let CallHead::Bare { name, kind, .. } = head else {
                panic!("Expected a bare name")
            };
            probes.push((name.to_string(), kind));
            false
        }));
        probes.sort_by_key(|(name, kind)| (name.clone(), *kind == UseKind::Function));
        assert_eq!(probes, [
            (String::from("first"), UseKind::Value),
            (String::from("first"), UseKind::Function),
            (String::from("last"), UseKind::Value),
            (String::from("sym"), UseKind::Value),
            (String::from("sym"), UseKind::Function),
        ]);
    }

    #[test]
    fn test_undeclared_local_lookup() {
        // R skips `1` in `identity(2)` and calls `base::identity()`,
        // but `(identity)(2)` tries to call `1`.
        let tree = parse("identity <- 1", RParserOptions::default()).tree();
        let mut builder =
            SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), BaseImports);
        builder.scan_file(&tree.statements());
        let origins = [UseKind::Function, UseKind::Value]
            .map(|kind| builder.resolve_symbol("identity", kind, None).origin);
        assert_eq!(origins, [CalleeOrigin::Import, CalleeOrigin::Local]);
    }

    #[test]
    fn test_scan_only_site() {
        // Finish without a walk to exercise an evaluation for which the
        // builder never receives a use. The path depends on base::c.
        let source = "base::source((c)('a.R')); c <- identity";
        let tree = parse(source, RParserOptions::default()).tree();
        let mut builder =
            SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), BaseImports);
        builder.scan_file(&tree.statements());
        let index = builder.finish();
        let [value] = index.callee_dependencies() else {
            panic!("Expected a lookup")
        };
        let CalleeSite::ScanOnly { head, kind } = value.site() else {
            panic!("Expected a scan-only site")
        };
        assert_eq!(index.scope_at(head.start()).0, ScopeId::from(0));
        assert_eq!(kind, UseKind::Value);
        assert_eq!(Range::<usize>::from(head), 14..15);
        assert_eq!(&source[Range::<usize>::from(value.range())], "(c)('a.R')");
        assert_eq!(value.name(), "c");
        assert!(!value.continuation().shared().covered());
    }

    #[test]
    fn test_frame_writes_suspect_the_source_dir_idiom_as_an_argument() {
        for call in ["lapply(dirs, sourceDir)", r#"lapply(dirs, "sourceDir")"#] {
            let tree = parse(call, RParserOptions::default()).tree();
            let Some(node) = tree.syntax().descendants().find_map(RCall::cast) else {
                panic!("Missing call")
            };
            let expr = AnyRExpression::RCall(node);
            let resolver = NoopImportsResolver::new(bundled_declarations());
            assert!(frame_writes(&expr, &resolver).is_incomplete(), "{call}");
        }
    }

    #[test]
    fn test_helper_import_flag() {
        // A failed fold depends on import lookup only if a candidate has a
        // value rule. Base::c does; neither definition of helper does.
        for (head, expected) in [("c", [false, true]), ("helper", [false, false])] {
            let flags = [format!("{head} <- function(p) p; "), String::new()].map(|prefix| {
                let code = format!("root <- 'x'; {prefix}base::source({head}('a.R'))");
                let tree = parse(&code, RParserOptions::default()).tree();
                let mut builder =
                    SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), BaseImports);
                builder.scan_file(&tree.statements());
                builder.scan.import_dependent_write
            });
            assert_eq!(flags, expected);
        }
    }

    /// The file scan evaluates `f()` before the walk indexes the body. It
    /// keeps observations and dependencies evaluated at `f()`, but leaves
    /// nested body seeds, eager binding sites, skips, call records,
    /// diagnostics and the body's own dependencies to the body's scan.
    /// Locals stay out of file scope and the ambiguity is reported once.
    #[test]
    fn test_an_invocation_leaves_the_records_of_the_body_alone() {
        for early in ["", "if (k) return(NULL)\n    "] {
            let source = format!(
                "if (flag) library(pkg)\nf <- function() {{\n    {early}if (flag) c <- identity\n    n <- 1\n    local({{ y <- 1 }})\n    g <- function() 1\n    source(c(\"a.R\"))\n}}\nf()\n"
            );
            let text_range = |text: &str| {
                let Some(start) = source.find(text) else {
                    panic!("Missing `{text}`")
                };
                TextRange::at(TextSize::from(start as u32), TextSize::of(text))
            };
            let tree = parse(&source, RParserOptions::default()).tree();
            let Some(function) = tree
                .syntax()
                .descendants()
                .find_map(RFunctionDefinition::cast)
            else {
                panic!("Missing function")
            };
            let function_range = function.syntax().text_trimmed_range();
            let outside = |range: &TextRange| !function_range.contains_range(*range);

            let mut builder =
                SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), BaseImports);
            builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
            builder.scan_file(&tree.statements());

            let mut observed: Vec<TextRange> =
                builder.scan.observed_calls.keys().copied().collect();
            observed.sort_by_key(|range| range.start());
            let mut expected = vec![
                text_range("local({ y <- 1 })"),
                text_range(r#"source(c("a.R"))"#),
                text_range(r#"c("a.R")"#),
            ];
            if !early.is_empty() {
                expected.insert(0, text_range("return(NULL)"));
            }
            assert_eq!(observed, expected);

            let records = &mut builder.records;
            assert_eq!(records.body_scans.keys().collect::<Vec<_>>(), [
                &function_range
            ]);
            assert!(records.eager_bindings.is_empty());
            assert!(records.independent_skips.keys().all(outside));
            assert!(records.call_records.keys().all(outside));
            assert!(records.diagnostics.iter().all(|diagnostic| {
                !matches!(
                    diagnostic,
                    SemanticDiagnostic::AmbiguousCalleeResolution { call_range, .. }
                        if !outside(call_range)
                )
            }));
            let evaluated: Vec<_> = records
                .take_sorted_dependencies()
                .iter()
                .filter(|dependency| !outside(&dependency.range()))
                .map(|dependency| {
                    (
                        dependency.name().to_string(),
                        dependency.usage(),
                        dependency.evaluated_at(),
                    )
                })
                .collect();
            // `c` may be `identity`, so the scan doesn't follow `source()`
            // and consumes no effects there. The early `return()` exits the
            // evaluation.
            let call = Some(text_range("f()"));
            let mut expected = vec![("c".to_string(), CalleeUsage::Value, call)];
            if !early.is_empty() {
                expected.insert(0, ("return".to_string(), CalleeUsage::Effects, call));
            }
            assert_eq!(evaluated, expected);
            let file = &builder.scan.bound_anywhere[ScopeId::from(0)];
            assert!(["c", "n", "y", "g"].iter().all(|name| !file.binds(name)));

            builder.walk_statement_list(&tree.statements());
            let index = builder.finish();
            let [diagnostic] = index.diagnostics() else {
                panic!("Expected one diagnostic")
            };
            assert!(matches!(
                diagnostic,
                SemanticDiagnostic::AmbiguousCalleeResolution { name, call_range, .. }
                    if name == "c" && *call_range == text_range(r#"c("a.R")"#)
            ));
        }
    }

    /// The scan checks a helper's body against the allowance before it
    /// enters the body. This body is longer than the default allowance, so
    /// the call isn't entered and the scan records no observations of the
    /// body's calls. With a raised allowance the call enters the body and
    /// issues exactly one load-time `source()` operation at the call for
    /// each `source('a.R')` in the body, even though every one of them
    /// follows a possible early return.
    #[test]
    fn test_a_helper_with_many_early_returns_replays_at_the_call() {
        const STEPS: usize = 3000;
        let body = "if (k) return(NULL); source('a.R'); ".repeat(STEPS);
        let source = format!("f <- function() {{ {body} }}; f()");
        let Some(call_start) = source.rfind("f()") else {
            panic!("Missing call")
        };
        let call = TextRange::at(TextSize::from(call_start as u32), TextSize::of("f()"));
        let tree = parse(&source, RParserOptions::default()).tree();

        for allowance in [None, Some(u32::MAX)] {
            let mut builder =
                SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), EmptySources);
            if let Some(allowance) = allowance {
                builder.scan.helper_allowance = allowance;
            }
            builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
            builder.scan_file(&tree.statements());
            let entered = builder
                .records
                .call_records
                .get(&call)
                .is_some_and(|record| record.invocation.is_some());
            assert_eq!(entered, allowance.is_some());
            assert_eq!(builder.scan.observed_calls.is_empty(), allowance.is_none());

            builder.walk_statement_list(&tree.statements());
            let index = builder.finish();
            let at_call = index
                .semantic_calls()
                .iter()
                .filter(|semantic_call| {
                    matches!(semantic_call.kind(), SemanticCallKind::Source { .. }) &&
                        semantic_call.offset() == call.start() &&
                        semantic_call.source_operation().is_some()
                })
                .count();
            assert_eq!(at_call, if allowance.is_some() { STEPS } else { 0 });
        }
    }

    /// With `EmptySources`, each `h()` costs two units for one operation
    /// and one target with no exports. Six units admit three calls. The
    /// walk must not assign source ranks to the two calls the scan refused.
    #[test]
    fn test_the_walk_publishes_only_the_operations_the_scan_admitted() {
        const CALLS: usize = 5;
        let source = format!(
            "h <- function() if (flag) source('a.R'){}",
            "; h()".repeat(CALLS)
        );
        let calls: Vec<TextRange> = source
            .match_indices("h()")
            .map(|(start, _)| TextRange::at(TextSize::from(start as u32), TextSize::of("h()")))
            .collect();
        let tree = parse(&source, RParserOptions::default()).tree();

        for (allowance, expected) in [(None, [1; CALLS]), (Some(6), [1, 1, 1, 0, 0])] {
            let mut builder =
                SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), EmptySources);
            if let Some(allowance) = allowance {
                builder.scan.expansion_remaining = allowance;
            }
            builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
            builder.scan_file(&tree.statements());
            let recorded: Vec<usize> = calls
                .iter()
                .map(|call| {
                    builder
                        .records
                        .call_records
                        .get(call)
                        .and_then(|record| record.invocation.as_ref())
                        .map_or(0, |invocation| {
                            invocation
                                .ops
                                .iter()
                                .filter(|op| matches!(op, EffectOpKind::Source { .. }))
                                .count()
                        })
                })
                .collect();
            assert_eq!((allowance, recorded.as_slice()), (allowance, &expected[..]));

            builder.walk_statement_list(&tree.statements());
            let index = builder.finish();
            let published: Vec<usize> = calls
                .iter()
                .map(|call| {
                    index
                        .semantic_calls()
                        .iter()
                        .filter(|semantic_call| {
                            matches!(semantic_call.kind(), SemanticCallKind::Source { .. }) &&
                                semantic_call.offset() == call.start() &&
                                semantic_call.source_operation().is_some()
                        })
                        .count()
                })
                .collect();
            assert_eq!(published, recorded);
        }
    }

    /// Return the first refused call's text and the limit it hit. `None`
    /// for either allowance keeps that limit at its default.
    fn resource_denial(
        source: &str,
        bytes: Option<u32>,
        expansion: Option<u32>,
    ) -> Option<(&str, ResourceLimit)> {
        let tree = parse(source, RParserOptions::default()).tree();
        let mut builder =
            SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), EmptySources);
        if let Some(bytes) = bytes {
            builder.scan.helper_allowance = bytes;
        }
        if let Some(expansion) = expansion {
            builder.scan.expansion_remaining = expansion;
        }
        builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
        builder.scan_file(&tree.statements());
        builder.walk_statement_list(&tree.statements());
        let denial = builder.finish().resource_denial()?;
        Some((&source[denial.call], denial.limit))
    }

    /// Each body here is `{ source('a.R') }` (17 bytes) or `{ x }` and
    /// `{ g() }` (5 and 7 bytes). An oversized owner is refused for its own
    /// body, a shared entry by what the owner's arguments have left and
    /// a nested entry by what its evaluation has left.
    #[test]
    fn test_a_byte_limit_records_the_refused_call() {
        let g = "g <- function() { source('a.R') }";
        assert_eq!(
            resource_denial(&format!("{g}; g()"), Some(16), None),
            Some(("g()", ResourceLimit::BodyBytes))
        );
        assert_eq!(resource_denial(&format!("{g}; g()"), Some(17), None), None);
        assert_eq!(
            resource_denial(
                &format!("{g}; f <- function(x) {{ x }}; f(g())"),
                Some(20),
                None
            ),
            Some(("g()", ResourceLimit::BodyBytes))
        );
        assert_eq!(
            resource_denial(
                &format!("{g}; f <- function() {{ g() }}; f()"),
                Some(20),
                None
            ),
            Some(("g()", ResourceLimit::BodyBytes))
        );
    }

    /// The 20-byte allowance fits either `g()` (17 bytes) or `f()` (5 bytes),
    /// but not both. Only `g()` records an operation. The space in `g( )`
    /// distinguishes the second call from the first.
    #[test]
    fn test_an_outer_call_opens_and_closes_its_own_allowance() {
        let helpers = "g <- function() { source('a.R') }; f <- function(x) { x }; \
                       big <- function(x, y) { x; y; 'a longer body' }; ";
        type Case<'a> = (&'a str, &'a [&'a str], Option<(&'a str, ResourceLimit)>);
        let cases: [Case; 6] = [
            // The body of `big()` alone exceeds the limit, so its arguments
            // get separate allowances. In `f(g())`, the two calls share one.
            (
                "big(g(), g( ))",
                &["g()", "g( )"],
                Some(("big(g(), g( ))", ResourceLimit::BodyBytes)),
            ),
            (
                "big(f(g()), g( ))",
                &["g( )"],
                Some(("g()", ResourceLimit::BodyBytes)),
            ),
            // The next outer call gets all 20 bytes, even after a refusal.
            ("f(1); g()", &["g()"], None),
            (
                "f(g()); g( )",
                &["g( )"],
                Some(("g()", ResourceLimit::BodyBytes)),
            ),
            (
                "big(1, 2); g()",
                &["g()"],
                Some(("big(1, 2)", ResourceLimit::BodyBytes)),
            ),
            // The missing argument rules out `f()` before it reserves bytes.
            ("f(); g()", &["g()"], None),
        ];
        for (calls, recorded, denied) in cases {
            let source = format!("{helpers}{calls}");
            let tree = parse(&source, RParserOptions::default()).tree();
            let mut builder =
                SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), EmptySources);
            builder.scan.helper_allowance = 20;
            builder.scan.super_targets = super_targets::collect(&tree, &builder.resolver);
            builder.scan_file(&tree.statements());
            let mut ranges: Vec<_> = builder
                .records
                .call_records
                .iter()
                .filter(|(_, record)| record.invocation.is_some())
                .map(|(range, _)| *range)
                .collect();
            ranges.sort_by_key(|range| range.start());
            let actual: Vec<_> = ranges.into_iter().map(|range| &source[range]).collect();
            assert_eq!((calls, actual.as_slice()), (calls, recorded));
            assert_eq!(
                (calls, resource_denial(&source, Some(20), None)),
                (calls, denied)
            );
        }
    }

    /// `h(1)` spends the last two units. The first refusal is `h(2)`,
    /// whether it appears at top level, in an argument or in a helper body.
    #[test]
    fn test_a_spent_expansion_allowance_records_the_refused_call() {
        let h = "h <- function(n) source('a.R')";
        assert_eq!(resource_denial(&format!("{h}; h(1)"), None, Some(2)), None);
        assert_eq!(
            resource_denial(&format!("{h}; h(1); h(2)"), None, Some(2)),
            Some(("h(2)", ResourceLimit::Expansion))
        );
        assert_eq!(
            resource_denial(
                &format!("{h}; f <- function(x, y) x; f(h(1), h(2))"),
                None,
                Some(2)
            ),
            Some(("h(2)", ResourceLimit::Expansion))
        );
        assert_eq!(
            resource_denial(
                &format!("{h}; f <- function() {{ h(1); h(2) }}; f()"),
                None,
                Some(2)
            ),
            Some(("h(2)", ResourceLimit::Expansion))
        );
    }

    /// Oak checks bytes first for an outer call and expansion first for a
    /// nested call. In the last two rows, `g()` spends two expansion units
    /// and `f()` leaves 15 bytes for `g( )`, which needs 17. Oak reports
    /// the byte limit for `g( )` only if an expansion unit remains.
    #[test]
    fn test_a_call_over_two_limits_records_the_one_checked_first() {
        let helpers = "g <- function() { source('a.R') }; f <- function(x) { x }; ";
        let rows = [
            ("g()", 16, 0, Some(("g()", ResourceLimit::BodyBytes))),
            ("f(g())", 20, 0, Some(("g()", ResourceLimit::Expansion))),
            ("g()", 20, 2, None),
            (
                "g(); f(g( ))",
                20,
                2,
                Some(("g( )", ResourceLimit::Expansion)),
            ),
            (
                "g(); f(g( ))",
                20,
                3,
                Some(("g( )", ResourceLimit::BodyBytes)),
            ),
        ];
        for (calls, bytes, expansion, expected) in rows {
            let source = format!("{helpers}{calls}");
            let denial = resource_denial(&source, Some(bytes), Some(expansion));
            assert_eq!(
                (calls, bytes, expansion, denial),
                (calls, bytes, expansion, expected)
            );
        }
    }

    /// Recursion stops evaluation without a resource denial. Calls with
    /// unmatched arguments or an unknown callee never request expansion
    /// units, even when none remain.
    #[test]
    fn test_refusals_that_are_not_about_work_record_nothing() {
        let cases = [
            ("f <- function(n) f(n); f(1)".to_string(), None),
            ("f <- function(x) source(x); f()".to_string(), Some(0)),
            (
                "f <- function(x) source(x); f('a.R', 'b.R')".to_string(),
                Some(0),
            ),
            ("g(1)".to_string(), Some(0)),
        ];
        for (source, expansion) in cases {
            let denial = resource_denial(&source, None, expansion);
            assert_eq!((source.as_str(), denial), (source.as_str(), None));
        }
    }

    /// `h1()` through `h8()` are active when `h8()` calls `h9()`, so the
    /// ninth entry is refused once it has matched its formals and its
    /// arguments have run. An entry that can't match its formals, or a
    /// call that can't be reached, is never refused for depth. In
    /// `h9(h10())` the argument runs first, so `h10()` is the refused call.
    #[test]
    fn test_the_depth_limit_records_the_refused_call() {
        let chain = |last: &str| -> String {
            let calls: String = (1..=7)
                .map(|level| format!("h{level} <- function() h{}(); ", level + 1))
                .collect();
            format!("{calls}h8 <- function() {last}; ")
        };
        let cases = [
            (chain("source('a.R')") + "h1()", None),
            (
                chain("h9()") + "h9 <- function() source('a.R'); h1()",
                Some(("h9()", ResourceLimit::Depth)),
            ),
            (
                chain("h9(1)") + "h9 <- function() source('a.R'); h1()",
                None,
            ),
            (
                chain("{ return(NULL); h9() }") + "h9 <- function() source('a.R'); h1()",
                None,
            ),
            (
                chain("h9(h10())") + "h9 <- function(x) x; h10 <- function() 1; h1()",
                Some(("h10()", ResourceLimit::Depth)),
            ),
        ];
        for (source, expected) in cases {
            let denial = resource_denial(&source, None, None);
            assert_eq!((source.as_str(), denial), (source.as_str(), expected));
        }
    }

    #[test]
    fn test_the_first_denial_in_scan_order_wins() {
        let helpers = "big <- function(n) { source('a.R') }; h <- function(n) source('a.R')";
        assert_eq!(
            resource_denial(&format!("{helpers}; big(1); h(1); h(2)"), Some(15), Some(2)),
            Some(("big(1)", ResourceLimit::BodyBytes))
        );
        assert_eq!(
            resource_denial(&format!("{helpers}; h(1); h(2); big(1)"), Some(15), Some(2)),
            Some(("h(2)", ResourceLimit::Expansion))
        );
    }

    /// The scan and walk must agree on whether a disputed return can leave
    /// the argument, even at script level where there is no enclosing target.
    #[test]
    fn test_disputed_boundary_forwards_only_to_a_target() {
        let tree = parse("NULL", RParserOptions::default()).tree();
        let mut builder =
            SemanticIndexBuilder::new(tree.syntax().text_trimmed_range(), BaseImports);
        let end = tree.syntax().text_trimmed_range().end();
        let mut boundaries = Vec::new();
        boundaries.push(LoopVisitor::<Scan>::boundary_at_call(
            &mut builder,
            ReturnBoundary::Disputed,
        ));
        boundaries.push(LoopVisitor::<Walk>::boundary_at_call(
            &mut builder,
            ReturnBoundary::Disputed,
        ));
        LoopVisitor::<Scan>::in_return_target(&mut builder, end, |builder| {
            boundaries.push(LoopVisitor::<Scan>::boundary_at_call(
                builder,
                ReturnBoundary::Disputed,
            ));
        });
        LoopVisitor::<Walk>::in_return_target(&mut builder, end, |builder| {
            boundaries.push(LoopVisitor::<Walk>::boundary_at_call(
                builder,
                ReturnBoundary::Disputed,
            ));
        });
        assert_eq!(boundaries, [
            ReturnBoundary::Catches,
            ReturnBoundary::Catches,
            ReturnBoundary::Disputed,
            ReturnBoundary::Disputed
        ]);
    }

    struct BaseImports;

    impl ImportsResolver for BaseImports {
        fn resolve_source(
            &mut self,
            _path: &str,
            _context: SourceContext,
        ) -> Result<SourceResolution, SourceMiss> {
            Err(SourceMiss::NotFound)
        }

        fn resolve_effects(&mut self, name: &str, _: UseKind, _: &[String]) -> ImportedEffects {
            ImportedEffects::Settled(self.declarations().lookup("base", name))
        }

        fn declarations(&self) -> &DeclarationTable {
            bundled_declarations()
        }
    }

    /// Like [`BaseImports`], but every path names an empty file, and the
    /// file's frame is global, as a script's is, so a `source()` in a helper
    /// body sources into it.
    struct EmptySources;

    impl ImportsResolver for EmptySources {
        fn resolve_source(
            &mut self,
            path: &str,
            _context: SourceContext,
        ) -> Result<SourceResolution, SourceMiss> {
            let url = Url::parse(&format!("file:///{path}")).map_err(|_| SourceMiss::NotFound)?;
            Ok(SourceResolution {
                url,
                exports: Vec::new(),
                packages: Vec::new(),
                writes: ExportWrites::default(),
                constants: Default::default(),
                callees: Default::default(),
            })
        }

        fn resolve_effects(
            &mut self,
            name: &str,
            kind: UseKind,
            attached: &[String],
        ) -> ImportedEffects {
            BaseImports.resolve_effects(name, kind, attached)
        }

        fn declarations(&self) -> &DeclarationTable {
            bundled_declarations()
        }

        fn file_frame_is_global(&self) -> bool {
            true
        }
    }
}
