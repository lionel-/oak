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
//! eager bindings and is allowed to stay coarse: at an `if` join it only keeps
//! the names consistently bound on every path. It also tracks the exact value
//! a binding holds when static evaluation finds one, so effects such as
//! `source(p)` can read it. Values are kept only where the scan knows the
//! frame and order of evaluation, and any write the scan can't place ends the
//! values it may overwrite. The walk builds the precise structures, such as
//! the use-def map, where conditionality is recorded as `may_be_unbound`.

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
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenText;
use biome_rowan::WalkEvent;
use effects::is_misplaced;
use effects::writer_argument;
use effects::writes_names;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use scan::BindingSites;
use scan::BodyScan;
use scan::CallResolution;
use scan::DeferredBody;
use scan::EffectSite;
use scan::FileExit;
use scan::FlowAttaches;
use scan::FlowState;
use scan::OpenScope;
use scan::ValueTrust;
use smallvec::SmallVec;

use crate::effects::lookup;
use crate::effects::lookup_any;
use crate::effects::EnclosingWrite;
use crate::effects::FunctionHandlers;
use crate::name_set::NameSet;
use crate::resolver::ExportWrites;
use crate::resolver::ImportsResolver;
use crate::semantic_index::BindingTimelineBuilder;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::Definition;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::EnclosingSnapshotId;
use crate::semantic_index::EnclosingSnapshotKey;
use crate::semantic_index::NamespaceAccess;
use crate::semantic_index::Scope;
use crate::semantic_index::ScopeId;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::SemanticCall;
use crate::semantic_index::SemanticDiagnostic;
use crate::semantic_index::SemanticIndex;
use crate::semantic_index::SymbolFlags;
use crate::semantic_index::SymbolId;
use crate::semantic_index::SymbolTableBuilder;
use crate::semantic_index::Use;
use crate::semantic_index::UseId;
use crate::use_def_map::Bindings;
use crate::use_def_map::UseDefMapBuilder;
use crate::value::Value;

mod callee;
mod control;
mod effects;
mod scan;
mod walk;

/// Build a [`SemanticIndex`] from a parsed R file with cross-file
/// information supplied by `resolver`. See [`ImportsResolver`] for the
/// available impls.
///
/// See the module docs for the scan/walk split. The scan
/// ([`scan_expression`]) runs first over each scope, then the walk
/// ([`walk_expression`]) reuses its decisions and pushes NSE scopes inline.
///
/// [`scan_expression`]: SemanticIndexBuilder::scan_expression
/// [`walk_expression`]: SemanticIndexBuilder::walk_expression
pub fn build_index(root: &RRoot, resolver: impl ImportsResolver) -> SemanticIndex {
    let range = root.syntax().text_trimmed_range();

    let mut builder = SemanticIndexBuilder::new(range, resolver);
    builder.scan.super_targets = super_assignment_targets(root.syntax());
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
    // Diagnostics collected during the build and logged on `finish()`. A minimal
    // channel for now, no user-facing surface.
    diagnostics: Vec<SemanticDiagnostic>,
    // Both passes contribute: the scan records the callees static evaluation
    // consulted as soon as their handlers finish, and the walk records the
    // callees of the attach and source calls it emits. Sorted on `finish()`.
    callee_dependencies: Vec<CalleeDependency>,
    // Several effects can read one binding's lookups. Deduplicate their
    // `CalleeUsage::Value` dependencies by call range, but keep effect
    // dependencies at the same range separate.
    value_lookup_ranges: FxHashSet<TextRange>,
    scan: ScanState,
    walk: WalkState,
}

/// State owned by the scan pass.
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
    cursor: control::Cursor<FlowState>,
    // During one repeated expression, the common attach prefix at its jumps.
    jump_attaches: Option<Vec<TextSize>>,
    has_dynamic_attach: bool,
    has_dynamic_source: bool,
    bound_anywhere: IndexVec<ScopeId, BindingSites>,
    bound_so_far: FlowState,
    // Nested regions can restrict value reads and writes, never enable
    // ones their enclosing region forbids. The file, function bodies and
    // `Nested + Lazy` bodies start with `ValueTrust::FULL`. A `Current +
    // Lazy` body (`on_load()`) starts with the trust of its call site.
    trust: ValueTrust,
    // Possible writes in each active region, innermost last. After restoring
    // the outer state, `leave_region()` invalidates the names the region may
    // have overwritten.
    write_summaries: Vec<NameSet>,
    // Lazy bodies can run after closures defined later in the file. Collect
    // the names code may bind in an enclosing frame (`<<-` targets,
    // `assign(inherits = TRUE)` names) before scanning and withhold their
    // values file-wide. Targets from sourced files apply from the `source()`
    // call onward.
    super_targets: NameSet,
    // What the file's top-level scan leaves, for a file sourcing this one.
    file_exit: FileExit,
    // A source path or assigned name was computed through import lookups,
    // as in `nm <- c("q"); assign(nm, v)`. A sourcing file may resolve `c()`
    // differently and make the write hit another name, so `scan_file()`
    // reports an unknown write. Only writes in the file's own scan unit
    // count: function bodies are scanned after `file_exit` is saved.
    import_dependent_write: bool,
    // Unordered hooks in an ancestor may rebind a callee before
    // a lazy body runs. `begin_scan()` inherits this flag from every ancestor's
    // completed scan, not just from the definition-site snapshot.
    frames_with_unordered_hooks: FxHashSet<ScopeId>,
    // Scopes the scan has entered that are not yet allocated in the arena,
    // innermost last.
    open_scopes: Vec<OpenScope>,
    // What the scan prepared for each child body, keyed by the body's range.
    // See [`BodyScan`].
    body_scans: FxHashMap<TextRange, BodyScan>,
    // Packages attached on every path so far, the attach analog of
    // `bound_so_far` (file level and eager NSE descents, appended only when
    // `!is_lazy()`). A `library()` on only one branch, or in a loop body that
    // may not run, drops at the join. An eager callee reads the flow-precise
    // prefix during the file scan. A lazy callee reads the end-of-file value
    // during the walk, paired with `attached_inherited` for what was live where
    // that body was defined.
    attached_so_far: FlowAttaches,
    // Where a conditional attach stops holding, keyed by the attaching call's
    // offset, holding the (package, end) pairs recorded at that offset (almost
    // always one; a `source()` forwarding several packages can produce
    // several). Written when a branch or loop join drops the attach from
    // `attached_so_far`, and read by the walk onto the `SemanticCall` so an
    // offset-based consumer narrows the same way the scan does.
    attach_effect_ends: FxHashMap<TextSize, Vec<(String, TextSize)>>,
    // Attaches that were live where the current scan unit was defined, cleared
    // and reseeded by `begin_scan()`. A lazy body inherits them, e.g. in
    // `if (cond) { library(shiny); f <- function() reactive({ ... }) }`. Empty
    // for the file scope and for any unit defined outside a branch.
    attached_inherited: Vec<String>,
    // Length of `attached_so_far` when the current scan unit started, set by
    // `begin_scan()` and for each deferred body. A function body is scanned
    // after its enclosing unit's whole scan, so entries below this mark
    // include attaches the enclosing body makes after the function is
    // defined or called. Entries above it are the current unit's own.
    attach_entry: usize,
    // Packages certainly attached when the current scan unit starts running,
    // for the branch-order diagnostic: the enclosing unit's own entry state
    // plus its attaches above its `attach_entry`, up to this unit's
    // definition point. `attached_inherited` instead copies the enclosing
    // unit's whole `attached_so_far`, so NSE resolution in a body sees
    // attaches its ancestors make after defining it. Those must not count
    // here: an attach an ancestor makes after calling the body would hide a
    // disagreement, through any number of nested definitions.
    attached_on_entry: Vec<String>,
    // Possible eager attaches, including unconfirmed source effects. Unlike
    // `attached_so_far`, these survive joins. Any can prevent an exact lookup;
    // only a witnessed site can explain a competing effect to the user.
    attached_anywhere: Vec<(String, EffectSite)>,
    // Per-call facts resolved by the scanner in flow order, keyed by the call's
    // range. See `CallResolution`.
    call_resolutions: FxHashMap<TextRange, CallResolution>,
    // The package supplying the first search-path binding of each `<<-`
    // target, keyed by the assigned name's range. Recorded by the scan because
    // only the scan sees the attaches made before the site. By the time the
    // walk reaches the site, `attached_so_far` also holds later attaches in the
    // unit. Sites whose name no package binds have no entry.
    super_binding_packages: FxHashMap<TextRange, String>,
    // `Current + Lazy` bodies (e.g. `rlang::on_load()`) queued at their call
    // sites, scanned when their enclosing scan unit finishes.
    deferred_bodies: Vec<DeferredBody>,
}

/// State written by the walk pass: the per-scope arenas and the flat outputs
/// carried into the final [`SemanticIndex`]. Note that the scan reads some of
/// this data mid-flight, which is why we keep both states in a single builder.
struct WalkState {
    cursor: control::Cursor<crate::use_def_map::FlowSnapshot>,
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
    namespace_accesses: Vec<NamespaceAccess>,
    bindings_at_sources: BindingTimelineBuilder,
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
            diagnostics: Vec::new(),
            callee_dependencies: Vec::new(),
            value_lookup_ranges: FxHashSet::default(),
            resolver,
            scan: ScanState {
                cursor: Default::default(),
                jump_attaches: None,
                has_dynamic_attach: false,
                has_dynamic_source: false,
                bound_anywhere,
                call_resolutions: FxHashMap::default(),
                super_binding_packages: FxHashMap::default(),
                bound_so_far: FlowState::default(),
                trust: ValueTrust::FULL,
                write_summaries: Vec::new(),
                super_targets: NameSet::default(),
                file_exit: FileExit::default(),
                import_dependent_write: false,
                frames_with_unordered_hooks: FxHashSet::default(),
                body_scans: FxHashMap::default(),
                attached_so_far: FlowAttaches::default(),
                attach_effect_ends: FxHashMap::default(),
                attached_inherited: Vec::new(),
                attach_entry: 0,
                attached_on_entry: Vec::new(),
                attached_anywhere: Vec::new(),
                open_scopes: Vec::new(),
                deferred_bodies: Vec::new(),
            },
            walk: WalkState {
                cursor: Default::default(),
                symbol_tables,
                definitions,
                uses,
                use_def_maps,
                enclosing_snapshots: FxHashMap::default(),
                lazy_snapshots: FxHashMap::default(),
                semantic_calls: Vec::new(),
                namespace_accesses: Vec::new(),
                bindings_at_sources: BindingTimelineBuilder::default(),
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
    /// scope kind (`File`, `Function`, `Nse(Nested, _)`) owns its definitions
    /// and stops the climb.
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
    fn scope_binding_site(&self, scope: ScopeId, name: &str) -> Option<EffectSite> {
        if let Some(site) = self.scan.bound_anywhere[scope].site(name) {
            return Some(site);
        }

        // `IS_BOUND` always has a matching `Definition` row (see the invariant
        // in `resolve_symbol()`), so the find never misses when the flag is set.
        let sym_id = self.walked_binding(scope, name)?;
        self.walk.definitions[scope]
            .iter()
            .find(|(_id, def)| def.symbol == sym_id)
            .map(|(_id, def)| EffectSite::Witness(def.range))
    }

    /// The symbol `name` interns to in `scope`, if the walk has already recorded
    /// an `IS_BOUND` definition for it.
    fn walked_binding(&self, scope: ScopeId, name: &str) -> Option<SymbolId> {
        let sym_id = self.walk.symbol_tables[scope].id(name)?;
        self.walk.symbol_tables[scope]
            .symbol(sym_id)
            .flags()
            .contains(SymbolFlags::IS_BOUND)
            .then_some(sym_id)
    }

    fn finish(mut self) -> SemanticIndex {
        self.scopes[ScopeId::from(0)].descendants.end = self.scopes.next_id();

        // Add `on.exit()`/`on_load()` assignments to exports only after eager
        // uses and snapshots are complete, since these contexts are not live
        // during initial execution.
        self.walk.use_def_maps[ScopeId::from(0)].fold_lazy_defs();
        let file_final_bindings = self.walk.use_def_maps[ScopeId::from(0)]
            .final_bindings()
            .clone();
        let (export_writes, export_values) = self.sourced_report(&file_final_bindings);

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

        // Value entries arrive in scan order and effect entries in walk order.
        // Sort into source order so the output doesn't depend on which pass
        // produced an entry. `sort_by_key()` is stable, so entries sharing a
        // range keep their recording order.
        self.callee_dependencies
            .sort_by_key(|dependency| (dependency.range.start(), dependency.range.end()));

        SemanticIndex::new(
            self.scopes,
            symbol_tables,
            self.walk.definitions,
            self.walk.uses,
            use_def_maps,
            self.walk.enclosing_snapshots,
            self.walk.semantic_calls,
            self.scan.has_dynamic_attach,
            self.scan.has_dynamic_source,
            self.callee_dependencies,
            self.walk.namespace_accesses,
            self.diagnostics,
            file_final_bindings,
            export_writes,
            export_values,
            self.walk.bindings_at_sources,
        )
    }

    /// Report non-exported writes, closure `<<-` targets, delayed writes and
    /// exported constants to files that source this one.
    ///
    /// A constant is a value static evaluation established in flow order,
    /// without import lookups, for a name every path leaves bound. A file
    /// with import-dependent write targets reports none, since a sourcing context
    /// can select a different target. A `<<-` target or lazy write target has none, since a closure or a
    /// forced promise may reassign it after the file ends.
    fn sourced_report(
        &mut self,
        final_bindings: &IndexVec<SymbolId, Bindings>,
    ) -> (ExportWrites, FxHashMap<String, Value>) {
        let FileExit {
            writes: mut non_exported_targets,
            values,
            lazy_targets,
        } = std::mem::take(&mut self.scan.file_exit);
        let symbols = &self.walk.symbol_tables[ScopeId::from(0)];
        let final_binding = |name: &str| symbols.id(name).and_then(|id| final_bindings.get(id));

        non_exported_targets.retain(|name| {
            final_binding(name).is_none_or(|bindings| bindings.definitions().is_empty())
        });
        let writes = ExportWrites {
            non_exported_targets,
            super_targets: std::mem::take(&mut self.scan.super_targets),
            lazy_targets,
        };

        let export_values = values
            .into_iter()
            .filter(|(name, _)| {
                !writes.super_targets.has_named_target(name) &&
                    !writes.lazy_targets.has_named_target(name) &&
                    final_binding(name).is_some_and(|bindings| !bindings.may_be_unbound())
            })
            .filter_map(|(name, value)| Some((name, value.into_lookup_free_value()?)))
            .collect();
        (writes, export_values)
    }
}

fn is_assignment(bin: &RBinaryExpression) -> bool {
    let Ok(op) = bin.operator() else {
        return false;
    };
    matches!(
        op.kind(),
        RSyntaxKind::ASSIGN |
            RSyntaxKind::EQUAL |
            RSyntaxKind::ASSIGN_RIGHT |
            RSyntaxKind::SUPER_ASSIGN |
            RSyntaxKind::SUPER_ASSIGN_RIGHT
    )
}

fn is_right_assignment(bin: &RBinaryExpression) -> bool {
    let Ok(op) = bin.operator() else {
        return false;
    };
    matches!(
        op.kind(),
        RSyntaxKind::ASSIGN_RIGHT | RSyntaxKind::SUPER_ASSIGN_RIGHT
    )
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

/// Find the binding an assignment target modifies: the name itself for a
/// plain target, and the root for a complex one, such as `x` in `x$a` or
/// `names(x)[1]`. R evaluates `names(x) <- v` as
/// `` x <- `names<-`(x, value = v) ``, so a replacement call modifies the
/// root of its first argument.
///
/// Decode string targets as R does. Return `None` if no root can be found
/// or if it cannot be decoded. Backtick names with escapes are undecodable
/// here because `name_text()` strips their delimiters but does not decode
/// their escapes.
fn assignment_root(target: &AnyRExpression) -> Option<String> {
    match target {
        AnyRExpression::RSubset(subset) => assignment_root(&subset.function().ok()?),
        AnyRExpression::RSubset2(subset) => assignment_root(&subset.function().ok()?),
        AnyRExpression::RExtractExpression(extract) => assignment_root(&extract.left().ok()?),
        AnyRExpression::RCall(call) => assignment_root(&first_argument(call)?),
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

/// Collect file-wide value vetoes for the names code may bind in an
/// enclosing frame: `<<-` and `->>`, in operator form or as a direct call
/// to `` `<<-` `` in any spelling [`call_head()`] merges, and assign calls
/// that search enclosing frames, such as `assign("p", v, inherits = TRUE)`.
///
/// Complex targets reduce to their roots (`x` in `x$a <<- v`). If a target
/// has no root or cannot be decoded, mark the write set incomplete (see
/// [`assignment_root()`]). So does a call whose callee's spelling can't be
/// decoded, since it may be any of these writers.
fn super_assignment_targets(root: &RSyntaxNode) -> NameSet {
    let mut targets = NameSet::default();
    for node in root.descendants() {
        if let Some(bin) = RBinaryExpression::cast_ref(&node) {
            if !is_super_assignment(&bin) {
                continue;
            }
            let target = if is_right_assignment(&bin) {
                bin.right()
            } else {
                bin.left()
            };
            insert_target_root(&mut targets, target.ok().as_ref());
        } else if let Some(call) = RCall::cast_ref(&node) {
            insert_call_super_targets(&mut targets, &call);
        }
    }
    targets
}

/// Add the names `call` may bind in an enclosing frame to `targets`. A
/// bare callee counts the assign handlers of every package that registers
/// its name, since this prepass runs before any callee is resolved.
fn insert_call_super_targets(targets: &mut NameSet, call: &RCall) {
    let head = call_head(call);
    match &head {
        CallHead::Undecodable => targets.mark_incomplete(),
        CallHead::Dynamic => {},
        _ if head.assignment_operator() == Some(AssignmentOperator::Super) => {
            insert_target_root(targets, first_argument(call).as_ref());
        },
        CallHead::Bare(function) => {
            for handlers in lookup_any(function) {
                insert_enclosing_write(targets, handlers, call);
            }
        },
        CallHead::Qualified { package, function } => {
            if let Some(handlers) = lookup(package, function) {
                insert_enclosing_write(targets, handlers, call);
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

fn insert_enclosing_write(targets: &mut NameSet, handlers: &FunctionHandlers, call: &RCall) {
    let Some(assign) = handlers.effects.assign else {
        return;
    };
    match assign.enclosing_write(call) {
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
fn frame_writes(expr: &AnyRExpression) -> NameSet {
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
            insert_operator_writes(&mut writes, &bin);
        } else if let Some(call) = RCall::cast_ref(&node) {
            insert_call_writes(&mut writes, &call);
        }
    }
    writes
}

fn insert_operator_writes(writes: &mut NameSet, bin: &RBinaryExpression) {
    if is_assignment(bin) {
        let target = if is_right_assignment(bin) {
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
        lookup_any(op.text_trimmed()).any(|handlers| handlers.effects.assign.is_some());
    if binds {
        insert_target_root(writes, bin.left().ok().as_ref());
    }
}

fn insert_call_writes(writes: &mut NameSet, call: &RCall) {
    let head = call_head(call);
    if head.assignment_operator().is_some() {
        insert_target_root(writes, first_argument(call).as_ref());
        return;
    }
    let mut handler_write = |handlers: &FunctionHandlers| {
        if handlers.effects.source.is_some() || handlers.effects.eval.is_some() {
            writes.mark_incomplete();
        } else if let Some(assign) = handlers.effects.assign {
            match (!is_misplaced(call, &handlers.effects))
                .then(|| assign.literal_target(call))
                .flatten()
            {
                Some(name) => writes.insert(&name),
                None => writes.mark_incomplete(),
            }
        }
    };
    match &head {
        CallHead::Bare(name) => lookup_any(name)
            .chain(crate::effects::source_dir_idiom(name))
            .for_each(&mut handler_write),
        CallHead::Qualified { package, function } => lookup(package, function)
            .into_iter()
            .for_each(&mut handler_write),
        CallHead::Undecodable => writes.mark_incomplete(),
        CallHead::Dynamic => {},
    }
    if writer_argument(call, |head| match head {
        CallHead::Bare(name) => lookup_any(&name).any(writes_names),
        CallHead::Qualified { package, function } => {
            lookup(&package, &function).is_some_and(writes_names)
        },
        CallHead::Undecodable => true,
        CallHead::Dynamic => false,
    }) {
        writes.mark_incomplete();
    }
}

/// Recognize an assignment operator used as a callee, in any spelling
/// [`call_head()`] merges. For example, R evaluates `` `<<-`(x, v) `` as
/// `x <<- v`. Return `None` for any other callee, including one whose
/// spelling can't be decoded.
fn assignment_call_operator(call: &RCall) -> Option<AssignmentOperator> {
    call_head(call).assignment_operator()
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

/// The value of a call's first argument, which a replacement function or a
/// direct call to an assignment operator treats as its target.
fn first_argument(call: &RCall) -> Option<AnyRExpression> {
    call.arguments().ok()?.items().iter().next()?.ok()?.value()
}

/// The expression inside any number of parentheses, which R evaluates as
/// the expression itself. A parenthesized expression without a body is
/// returned as is.
fn strip_parentheses(mut expr: AnyRExpression) -> AnyRExpression {
    while let AnyRExpression::RParenthesizedExpression(paren) = &expr {
        let Ok(body) = paren.body() else {
            break;
        };
        expr = body;
    }
    expr
}

/// Whether `expr` is a string literal, possibly in parentheses.
pub(super) fn is_string_literal(expr: &AnyRExpression) -> bool {
    matches!(
        strip_parentheses(expr.clone()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))
    )
}

/// How a call names its callee, or an expression names a function (see
/// [`function_head()`]), with the spellings R treats alike merged. R calls
/// the function a string in call position names, and the function a
/// parenthesized name evaluates to, so `"assign"("p", v)`,
/// `(assign)("p", v)` and `assign("p", v)` all call `assign()`.
pub(super) enum CallHead {
    /// A bare name, written as an identifier or a string, possibly in
    /// parentheses.
    Bare(HeadName),
    /// `pkg::name` or `pkg:::name`, possibly in parentheses.
    Qualified {
        package: HeadName,
        function: HeadName,
    },
    /// A name whose spelling the scan can't decode, such as the escaped
    /// backtick name `` `\x61ssign` ``. It may name any function.
    Undecodable,
    /// Any other callee expression, such as `f()()` or `x$f`.
    Dynamic,
}

impl CallHead {
    fn assignment_operator(&self) -> Option<AssignmentOperator> {
        match self {
            CallHead::Bare(function) | CallHead::Qualified { function, .. } => {
                AssignmentOperator::from_name(function)
            },
            CallHead::Undecodable | CallHead::Dynamic => None,
        }
    }

    /// Whether the head is `base::name` or `base:::name`.
    pub(super) fn is_base_qualified(&self, name: &str) -> bool {
        matches!(
            self,
            CallHead::Qualified { package, function } if &**package == "base" && &**function == name
        )
    }
}

/// A decoded callee name. It borrows the token's text when the spelling
/// needs no decoding, so recognizing a call's head doesn't allocate.
pub(super) enum HeadName {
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

pub(super) fn call_head(call: &RCall) -> CallHead {
    match call.function() {
        Ok(func) => function_head(func),
        Err(_) => CallHead::Dynamic,
    }
}

/// How `expr` names a function, read as a callee would be. For a function
/// passed as a value, as in `lapply(files, source)`, a string is still read
/// as the name `match.fun()` and `do.call()` look up.
pub(super) fn function_head(expr: AnyRExpression) -> CallHead {
    let spelling = match strip_parentheses(expr) {
        AnyRExpression::RIdentifier(ident) => identifier_spelling(&ident),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => string_spelling(&s),
        AnyRExpression::RNamespaceExpression(ns_expr) => return qualified_head(&ns_expr),
        _ => None,
    };
    match spelling {
        Some(Spelling::Name(name)) => CallHead::Bare(name),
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
            CallHead::Qualified { package, function }
        },
        (Some(Spelling::Undecodable), _) | (_, Some(Spelling::Undecodable)) => {
            CallHead::Undecodable
        },
        _ => CallHead::Dynamic,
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
