use itertools::EitherOrBoth;
use itertools::Itertools;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use url::Url;

use crate::semantic_index::DefinitionId;
use crate::semantic_index::EnclosingSnapshotId;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::SourceRank;
use crate::semantic_index::SymbolId;
use crate::semantic_index::Use;
use crate::semantic_index::UseId;

mod global_view;
mod helper_writes;

pub(crate) use global_view::GlobalLoopEntry;
pub(crate) use global_view::GlobalProjections;
pub(crate) use global_view::GlobalView;
pub(crate) use helper_writes::HelperWriteId;
pub(crate) use helper_writes::HelperWrites;
pub(crate) use helper_writes::RecordedExports;
pub(crate) use helper_writes::WriteFlow;
pub(crate) use helper_writes::WriteOrigins;
pub(crate) use helper_writes::WritePosition;
pub(crate) use helper_writes::WriteRank;

// Use-def tracking answers: "at this use of `x`, which specific definitions
// could have run?" In straight-line code it's trivial: each definition shadows
// the previous one, and a use sees whatever definition came last. The
// complexity comes from branching.
//
// For each symbol in the current scope, we track a `Bindings`: the set of
// `DefinitionId`s that are "live". A fresh scope starts with every symbol in
// the "unbound" state: empty definition set, `may_be_unbound: true`.
// The "may_be_unbound" flag tracks whether there exists some control flow path
// where no definition was reached. It's a rudimentary version of the
// reachability constraints that you can find in ty, which record under what
// condition a variable use is bound or unbound.
//
// ```r
// if (cond) {
//     x <- 1  # def A
// }
// print(x) # may_be_unbound: true, definitions: {A}
// ```
//
// - `record_definition()`: A definition like `x <- 1` kills all previous live
//   definitions for that symbol and replaces them with a singleton.
//   `may_be_unbound` becomes false.
//
// - `record_use()`: A use like `print(x)` freezes the current live state for
//   that symbol. We clone the current `Bindings` and store it keyed by `use_id`.
//   This operation doesn't change any state.
//
// The other operations (`snapshot()`, `restore()`, `merge()`) help dealing with
// control flow complications.
//
// ```r
// x <- 1     # def A
// if (cond) {
//     x <- 2 # def B
// } else {
//     x <- 3 # def C
// }
// print(x)   # which defs reach this use?
// ```
//
// 1. `snapshot()`: Clone the entire symbol state (all symbols' live
//    definitions). This captures the state *before* either branch runs. Call
//    this `pre_if`.
// 2. Visit the if-body: `x <- 2` shadows, so `x`'s state becomes `{B}`.
// 3. `snapshot()` again: capture the post-if-body state. Call this `post_if`.
// 4. `restore(pre_if)`: Reset to the state before the if-body ran. Now `x`'s
//    state is back to `{A}`.
// 5. Visit the else-body. `x <- 3` shadows, so `x`'s state becomes `{C}`.
// 6. `merge(post_if)`: For each symbol, union the current state (post-else:
//    `{C}`) with the snapshot (post-if: `{B}`). Result: `x` has `{B, C}`.
//
// After this, `print(x)` records a use that sees `{B, C}`. Def A is gone
// because both branches shadowed it.
//
// If there's no else clause, step 5 is skipped. The current state after
// restore is still `pre_if` (`{A}`). Merge unions `{A}` with `{B}` → `{A, B}`.
// The pre-if definition stays live because there's a path (the no-else path)
// where it wasn't shadowed.
//
// The same primitives handle other control flow: a `while` body may not
// execute, so we snapshot before, visit the body, then merge (like an
// if-without-else). `for` is similar, except the loop variable is always
// bound before the snapshot.
//
// ## Retroactive fixups
//
// The snapshot/restore/merge model is forward-only: a use sees definitions
// recorded before it. One situation needs the opposite: a definition that
// is recorded *after* a use must retroactively reach it. Without this,
// features like rename and jump-to-definition would miss connections.
//
// ### Loop-carried definitions (`finish_loop_defs()`)
//
// ```r
// x <- 0       # def A
// while (cond) {
//     print(x) # should see def A (pre-loop) AND def B (previous iteration)
//     x <- 1   # def B
// }
// ```
//
// When visiting the body top-to-bottom, `print(x)` is recorded before
// `x <- 1`, so it only sees `{A}`. But in a second iteration, `x <- 1`
// from the first iteration should reach `print(x)`. After the body,
// `finish_loop_defs()` diffs the entry and back-edge symbol states.
// A new definition (here, B) is added only where entry bindings could
// still reach the use. Result: `print(x)` sees `{A, B}`.
//
// ### Bindings at `source()` calls (`record_source_call()`)
//
// A load-time `source()` call runs the sourced file's top level at that point,
// so the builder records the live file-scope bindings at each such call, like
// a use of every name at once. In a loop, a call can see a later write from
// the previous iteration.
//
// ```r
// while (cond) {
//     source("h.R") # can see def A from the previous iteration
//     x <- 2        # def A
// }
// ```
//
// `finish_loop_defs()` adds loop-carried definitions only where the call's
// bindings still depend on loop entry, just as it does for uses.
//
// ## Non-shadowing definitions
//
// Two recording modes add to a symbol's candidate set without killing what's
// already live, because the write's runtime timing is not pinned to its source
// position. Neither is a retroactive fixup: uses recorded before them never
// see them.
//
// ### Super-assignment definitions (`record_super_definition()`)
//
// `<<-` modifies a symbol that should already be bound in an ancestor scope (if
// there is no existing definition, R stores in the global environment, but
// we'll lint about it). For this reason, `<<-` _adds_ to the set of potential
// definitions reaching uses of that symbol, it doesn't overwrite like `<-`
// would.
//
// ```r
// x <- 0           # def A
// f <- function() {
//     x <<- 1      # def B (targets file scope)
// }
// f()
// print(x)         # sees def A AND def B
// ```
//
// `record_super_definition()` adds the `<<-` assignment when the builder reaches
// `f <- function() ...`, without shadowing existing definitions. A preceding use
// cannot reach it because `f()` cannot run before `f` is defined. In a loop, a
// later iteration can call `f()` before the next iteration reaches that use, so
// `finish_loop_defs()` adds the assignment to loop-carried uses.
//
// ### Lazy-only definitions (`record_lazy_definition()`)
//
// `Current + Lazy` assignments run after the owner's eager execution. They
// reach lazy snapshots and final bindings, but never eager use bindings.
//
// ## Interpreting `Bindings`
//
// Callers examine the two fields of `Bindings` at a use site to determine
// what happened along control flow:
//
//   definitions | may_be_unbound | meaning
//   ------------|----------------|--------
//   {A}         | false          | one definition, straight-line
//   {B, C}      | false          | paths converge (e.g. both if/else branches)
//   {A, B}      | false          | prior def + conditional redefinition
//   {A}         | true           | conditional definition (e.g. if without else)
//   {}          | true           | no local def, parent scope reference
//   {A, B}      | true           | some paths define, some don't
//
// ## Enclosing snapshots
//
// Use-def maps are per-scope, so a free variable in a nested function
// gets `{ definitions: [], may_be_unbound: true }` locally. To resolve
// it, we need the enclosing scope's bindings. Enclosing snapshots
// bridge this gap.
//
// A snapshot is registered when `add_use` detects `may_be_unbound` in
// the nested scope. The builder walks up the scope chain to find the
// ancestor where the symbol is bound and records a snapshot in that
// ancestor's `UseDefMapBuilder`. The snapshot captures what's live at
// the nested scope's definition point, then a watcher accumulates
// subsequent definitions. We take the union of all subsequent definitions
// because we can't tractably know exactly when the function is called. In the
// following example, `x`'s use sees both B and C even though from this
// particular snippet it can only see B.
//
// Providing more accurate answers in the general case would require whole
// program analysis (e.g. `f` may be passed down to other functions). For now we
// accept the over-approximation of taking the union of subsequent definitions,
// although we could improve on that for simple cases in the future (tracking
// simple calls, and falling back to over-approximation in the other cases).
//
// ```r
// x <- 0              # def A
// x <- 1              # def B (shadows A)
// f <- function() x   # snapshot initialized: {B}
// f()
// x <- 2              # watcher fires → snapshot: {B, C}
// ```
//
// Note that the snapshot is {B, C}, not {A, B, C}, because def A was already
// shadowed when `f` was first defined. The rule: what was live at the
// definition point (prior shadowing applied) plus every definition added after.
//
// When `may_be_unbound` is true due to a conditional local definition, the
// snapshot is also consulted (unlike Python, R has no name-binding rule, so
// conditional local definitions don't prevent fallthrough):
//
// ```r
// x <- 1
// f <- function(cond) {
//     if (cond) x <- 2
//     x                  # local: {x <- 2, may_be_unbound: true}
// }                      # enclosing snapshot: {x <- 1}
// ```
//
// The consumer combines both: the local bindings and the enclosing
// snapshot give the full picture of what `x` could be.
//
// For eager NSE scopes (e.g. `local()`), the snapshot is more precise: the body
// executes at the call site, so the snapshot excludes later definitions in
// the enclosing scope. Each use in the body captures its own snapshot, so a use
// after a `<<-` in the body sees the mutated binding while an earlier use does
// not. Eager snapshots take no watcher: they never fold in a later definition
// (see `register_eager_snapshot()`).

/// The immutable use-def map for a single scope. For each use site, stores the
/// set of definitions that can reach it through control flow.
///
/// Also stores enclosing snapshots: the bindings that lazy nested scopes
/// (i.e. nested functions) see when they reference a symbol defined in this
/// scope. Looked up via `SemanticIndex::enclosing_bindings()`.
#[derive(Debug, PartialEq, Eq)]
pub struct UseDefMap {
    bindings_by_use: IndexVec<UseId, Bindings>,

    /// Bindings visible to nested scopes that reference symbols defined here.
    /// Initialized from the flow state at the nested scope's definition point
    /// (prior shadowing applied), then conservatively extended with every
    /// subsequent definition (because we can't know staticaly when the nested
    /// scope is called). Consulted when a use in the nested scope has
    /// `may_be_unbound: true`.
    enclosing_snapshots: IndexVec<EnclosingSnapshotId, Bindings>,
}

impl UseDefMap {
    pub fn bindings_at_use(&self, use_id: UseId) -> &Bindings {
        &self.bindings_by_use[use_id]
    }

    pub fn enclosing_snapshot(&self, id: EnclosingSnapshotId) -> &Bindings {
        &self.enclosing_snapshots[id]
    }
}

/// The set of definitions that can reach a particular point in control flow,
/// plus whether the symbol may be unbound (no definition on some path).
///
/// Definitions are stored sorted by ID so that merge is a linear merge-join. The
/// `SmallVec<[Id; 2]>` avoids heap allocation for the common case of 1-2 live
/// definitions.
///
/// When evaluating a helper, the scan uses `HelperWriteId` because the
/// walk hasn't yet matched the helper's writes to [`DefinitionId`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bindings<Id = DefinitionId> {
    definitions: SmallVec<[Id; 2]>,
    may_be_unbound: bool,
}

impl Bindings {
    pub fn definitions(&self) -> &[DefinitionId] {
        &self.definitions
    }

    pub fn contains_definition(&self, id: DefinitionId) -> bool {
        self.definitions.contains(&id)
    }

    pub fn definition_count(&self) -> usize {
        self.definitions.len()
    }

    pub fn may_be_unbound(&self) -> bool {
        self.may_be_unbound
    }
}

impl<Id: Copy + Ord> Bindings<Id> {
    fn unbound() -> Self {
        Self {
            definitions: SmallVec::new(),
            may_be_unbound: true,
        }
    }

    /// Only a write on every path replaces previous definitions. Adding a
    /// candidate leaves the prior boundness of the symbol intact.
    fn record_write(&mut self, def_id: Id, coverage: Option<PathCoverage>) {
        match coverage {
            Some(PathCoverage::Full) => self.record_definition(def_id),
            Some(PathCoverage::Partial) | None => self.add_definition(def_id),
        }
    }

    /// Replace all live definitions with a single new one, marking the
    /// symbol as definitely bound.
    fn record_definition(&mut self, def_id: Id) {
        self.definitions.clear();
        self.definitions.push(def_id);
        self.may_be_unbound = false;
    }

    /// Add a definition to the live set without clearing existing ones and
    /// without changing `may_be_unbound`.
    fn add_definition(&mut self, def_id: Id) {
        let pos = self.definitions.partition_point(|&id| id < def_id);
        if pos >= self.definitions.len() || self.definitions[pos] != def_id {
            self.definitions.insert(pos, def_id);
        }
    }

    /// Union definitions from `other` into `self`, OR the `may_be_unbound`
    /// flags. Both sides are sorted by ID, so this is a linear merge-join.
    fn merge(&mut self, other: Self) {
        self.definitions = sorted_union(&self.definitions, &other.definitions);
        self.may_be_unbound |= other.may_be_unbound;
    }
}

/// Merge two sorted slices into a sorted `SmallVec` with no duplicates.
fn sorted_union<Id: Copy + Ord>(a: &[Id], b: &[Id]) -> SmallVec<[Id; 2]> {
    a.iter()
        .merge_join_by(b.iter(), |a, b| a.cmp(b))
        .map(|either| match either {
            EitherOrBoth::Left(&id) | EitherOrBoth::Right(&id) | EitherOrBoth::Both(&id, _) => id,
        })
        .collect()
}

/// The file scope's bindings at each load-time `source()` call, stored per
/// symbol as runs of consecutive [`SourceRank`]s that share one [`Bindings`],
/// and the writes that may follow each direct call.
///
/// Per-call tables repeat unchanged bindings at every later call and can take
/// quadratic space as both names and calls increase. Runs store each symbol's
/// unchanged bindings once for a consecutive group of calls. Calls where the
/// symbol is unbound on every path have no run.
///
/// Built by [`Self::from_calls()`] after loop repair patches the per-call tables.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceCallBindings {
    /// Symbols bound at one or more calls, sorted by [`SymbolId`]. A symbol's
    /// runs are `runs[start..next_start]`, where `next_start` is the next
    /// symbol's `start` or `runs.len()` for the last symbol.
    symbols: Vec<SymbolRuns>,
    /// Grouped by symbol, then ordered by rank. Runs of one symbol don't
    /// overlap.
    runs: Vec<BindingsRun>,
    later: LaterWrites,
}

/// A body can run after any call, including calls after its definition.
/// Only ordered writes have a cut in the sequence of direct calls.
/// Deferred writes and exit handlers share a bucket: both can run after
/// every direct call.
#[derive(Clone, Copy)]
pub(crate) enum WriteTiming {
    Ordered,
    Deferred,
    AtExit,
}

/// How a recorded definition changes the flow at the point of the walk.
#[derive(Clone, Copy)]
pub(crate) enum Write {
    /// The definition reaches the flow here. Only a write on every path,
    /// `Some(PathCoverage::Full)`, replaces the earlier definitions.
    Immediate(Option<PathCoverage>),
    /// The definition is published (first publication, later writes, lazy
    /// watchers, a body's global imports) but the flow is left alone. A
    /// helper call publishes its writes this way and then sets the flow
    /// from the writes its evaluation tracked (see [`WriteOrigins`]).
    PublishOnly,
}

/// Store each write once. Ordered writes form a suffix per call; writes
/// without a known execution point belong to every suffix.
#[derive(Debug, Default, PartialEq, Eq)]
struct LaterWrites {
    targets: FxHashMap<SourceRank, Url>,
    last: Option<SourceRank>,
    ordered: FxHashMap<SymbolId, Vec<(SourceRank, DefinitionId)>>,
    deferred: FxHashMap<SymbolId, Vec<DefinitionId>>,
}

impl LaterWrites {
    fn publish(&mut self, symbol: SymbolId, definition: DefinitionId, timing: WriteTiming) {
        match timing {
            WriteTiming::Ordered => {
                if let Some(rank) = self.last {
                    self.ordered
                        .entry(symbol)
                        .or_default()
                        .push((rank, definition));
                }
            },
            WriteTiming::Deferred | WriteTiming::AtExit => {
                self.deferred.entry(symbol).or_default().push(definition);
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SymbolRuns {
    symbol_id: SymbolId,
    start: usize,
}

/// The bindings of one symbol at the calls `first..=last`.
#[derive(Debug, PartialEq, Eq)]
struct BindingsRun {
    first: SourceRank,
    last: SourceRank,
    bindings: Bindings,
}

impl SourceCallBindings {
    /// Consumes tables one call at a time so their storage is freed as the
    /// runs are built.
    fn from_calls(calls: IndexVec<SourceRank, CallBindings>) -> Self {
        let mut by_symbol: Vec<Vec<BindingsRun>> = Vec::new();

        for (i, call) in calls.into_iter().enumerate() {
            let rank = SourceRank::new(i);
            for (symbol_id, bindings) in call.0 {
                if by_symbol.len() <= symbol_id.index() {
                    by_symbol.resize_with(symbol_id.index() + 1, Vec::new);
                }
                let runs = &mut by_symbol[symbol_id.index()];
                if let Some(run) = runs.last_mut() {
                    if run.last.index() + 1 == i && run.bindings == bindings {
                        run.last = rank;
                        continue;
                    }
                }
                runs.push(BindingsRun {
                    first: rank,
                    last: rank,
                    bindings,
                });
            }
        }

        let mut symbols =
            Vec::with_capacity(by_symbol.iter().filter(|runs| !runs.is_empty()).count());
        let mut runs = Vec::with_capacity(by_symbol.iter().map(Vec::len).sum());
        for (i, symbol_runs) in by_symbol.into_iter().enumerate() {
            if symbol_runs.is_empty() {
                continue;
            }
            symbols.push(SymbolRuns {
                symbol_id: SymbolId::new(i),
                start: runs.len(),
            });
            runs.extend(symbol_runs);
        }

        Self {
            symbols,
            runs,
            later: LaterWrites::default(),
        }
    }

    pub(crate) fn direct_target(&self, rank: SourceRank) -> Option<&Url> {
        self.later.targets.get(&rank)
    }

    pub(crate) fn writes_after(
        &self,
        rank: SourceRank,
        symbol: SymbolId,
    ) -> impl Iterator<Item = DefinitionId> + '_ {
        let writes = self
            .later
            .ordered
            .get(&symbol)
            .map_or(&[][..], Vec::as_slice);
        let start = writes.partition_point(|&(call, _)| call < rank);
        let deferred = self
            .later
            .deferred
            .get(&symbol)
            .into_iter()
            .flatten()
            .copied();
        writes[start..]
            .iter()
            .map(|&(_, definition)| definition)
            .chain(deferred)
    }

    /// Returns `None` if `symbol_id` is unbound on every path to the call, or
    /// if `rank` is not a recorded call.
    pub(crate) fn bindings(&self, rank: SourceRank, symbol_id: SymbolId) -> Option<&Bindings> {
        let pos = self
            .symbols
            .binary_search_by_key(&symbol_id, |symbol| symbol.symbol_id)
            .ok()?;
        self.bindings_in(pos, rank)
    }

    /// Symbols bound on at least one path to the call, in [`SymbolId`] order.
    /// Returns an empty iterator if `rank` is not a recorded call.
    ///
    /// Requires a binary search through each symbol's runs, including symbols
    /// bound only at other calls.
    pub(crate) fn bound_symbols(&self, rank: SourceRank) -> impl Iterator<Item = SymbolId> + '_ {
        self.symbols
            .iter()
            .enumerate()
            .filter(move |(pos, _)| self.bindings_in(*pos, rank).is_some())
            .map(|(_, symbol)| symbol.symbol_id)
    }

    fn bindings_in(&self, pos: usize, rank: SourceRank) -> Option<&Bindings> {
        let start = self.symbols[pos].start;
        let end = self
            .symbols
            .get(pos + 1)
            .map_or(self.runs.len(), |next| next.start);
        let runs = &self.runs[start..end];

        // Runs do not overlap, so only the first run ending at or after
        // `rank` can cover it.
        let run = runs.get(runs.partition_point(|run| run.last < rank))?;
        (run.first <= rank).then_some(&run.bindings)
    }
}

/// Live bindings at one `source()` call, sorted by [`SymbolId`]. A missing
/// entry means the symbol is unbound on every path to the call.
///
/// Per-call tables let loop repair patch each call independently. After
/// repair, these tables are merged into [`SourceCallBindings`] runs.
#[derive(Debug, PartialEq, Eq)]
struct CallBindings<Id = DefinitionId>(Vec<(SymbolId, Bindings<Id>)>);

impl<Id: Copy + Ord> CallBindings<Id> {
    fn from_states(states: &IndexVec<SymbolId, Bindings<Id>>) -> Self {
        let bindings = states
            .iter()
            .filter(|(_, bindings)| !bindings.definitions.is_empty())
            .map(|(symbol_id, bindings)| (symbol_id, bindings.clone()))
            .collect();
        Self(bindings)
    }

    /// A missing symbol is unbound, so it depends on the loop entry.
    fn add_carried(&mut self, symbol_id: SymbolId, carry: &LoopCarry<Id>) {
        let pos = match self.0.binary_search_by_key(&symbol_id, |(id, _)| *id) {
            Ok(pos) => pos,
            Err(pos) => {
                self.0.insert(pos, (symbol_id, Bindings::unbound()));
                pos
            },
        };
        carry.apply(&mut self.0[pos].1);
    }
}

/// Definitions of one symbol that can reach the next iteration of a loop.
struct LoopCarry<'a, Id = DefinitionId> {
    /// Definitions that reach the back edge but not the loop entry. Never
    /// empty.
    new_defs: SmallVec<[Id; 2]>,
    /// Definitions that reach the loop entry.
    pre_defs: &'a [Id],
}

impl<'a, Id: Copy + Ord> LoopCarry<'a, Id> {
    /// Returns `None` if every definition at the back edge already reaches
    /// the loop entry.
    fn new(pre_defs: &'a [Id], post_defs: &[Id]) -> Option<Self> {
        let new_defs: SmallVec<[Id; 2]> = post_defs
            .iter()
            .filter(|id| !pre_defs.contains(id))
            .copied()
            .collect();
        (!new_defs.is_empty()).then_some(Self { new_defs, pre_defs })
    }

    /// `header` joins the paths that start another iteration. Only symbols
    /// with new definitions on those paths contribute.
    fn between(
        pre_loop: &'a IndexVec<SymbolId, Bindings<Id>>,
        header: &'a IndexVec<SymbolId, Bindings<Id>>,
    ) -> impl Iterator<Item = (SymbolId, Self)> {
        header.iter().filter_map(|(symbol_id, post)| {
            // A symbol first interned during the body had no definitions
            // before the loop.
            let pre_defs = pre_loop
                .get(symbol_id)
                .map_or(&[][..], |pre| pre.definitions.as_slice());
            Some((symbol_id, Self::new(pre_defs, &post.definitions)?))
        })
    }

    /// A definition from the previous iteration can reach this point only
    /// if some path through the current iteration preserves the incoming
    /// binding.
    fn apply(&self, bindings: &mut Bindings<Id>) {
        let depends_on_entry = bindings.may_be_unbound ||
            self.pre_defs
                .iter()
                .any(|id| bindings.definitions.contains(id));
        if depends_on_entry {
            for &def_id in &self.new_defs {
                bindings.add_definition(def_id);
            }
        }
    }
}

/// Mutable builder for constructing a [`UseDefMap`] during the tree walk.
/// One builder exists per scope. When entering a nested scope the current
/// builder is pushed onto a stack and a fresh one takes over.
#[derive(Debug)]
pub(crate) struct UseDefMapBuilder {
    symbol_states: IndexVec<SymbolId, Bindings>,
    // Dead syntax records uses against these sequential definitions. They do
    // not contribute to a reachable predecessor, notify watchers, or supply exports.
    index_only: FxHashMap<SymbolId, Bindings>,
    // A definition-site marker alone is not evidence that a name can bind.
    first_published: IndexVec<SymbolId, Option<DefinitionId>>,
    bindings_by_use: IndexVec<UseId, Bindings>,
    // Only the file scope's builder records calls.
    source_calls: IndexVec<SourceRank, CallBindings>,
    later: LaterWrites,
    /// `Current + Lazy` assignments. They reach lazy snapshots and final
    /// bindings, but not the eager `symbol_states` or `bindings_by_use`.
    lazy_defs: FxHashMap<SymbolId, SmallVec<[DefinitionId; 2]>>,
    enclosing_snapshots: IndexVec<EnclosingSnapshotId, Bindings>,
    /// The symbol each enclosing snapshot was taken for, so that loop repair
    /// can extend the snapshots taken in a loop body.
    snapshot_symbols: IndexVec<EnclosingSnapshotId, SymbolId>,
    // Lazy snapshots (e.g. `reactive()`), notified of every definition of a
    // symbol so they fold in the whole union. Eager snapshots (e.g. `local()`)
    // are point-in-time and subscribe to nothing.
    lazy_watchers: FxHashMap<SymbolId, SmallVec<[EnclosingSnapshotId; 1]>>,
}

impl UseDefMapBuilder {
    pub(crate) fn new() -> Self {
        Self {
            symbol_states: IndexVec::new(),
            index_only: FxHashMap::default(),
            first_published: IndexVec::new(),
            bindings_by_use: IndexVec::new(),
            source_calls: IndexVec::new(),
            later: LaterWrites::default(),
            lazy_defs: FxHashMap::default(),
            enclosing_snapshots: IndexVec::new(),
            snapshot_symbols: IndexVec::new(),
            lazy_watchers: FxHashMap::default(),
        }
    }

    /// Ensure that `symbol_id` has an entry in `symbol_states`, growing the
    /// vec with "unbound" entries as needed. Called after interning a symbol
    /// so the use-def state stays in sync with the symbol table.
    pub(crate) fn ensure_symbol(&mut self, symbol_id: SymbolId) {
        // In practice this adds at most one entry (IDs are sequential), the
        // `while` is defensive.
        while self.symbol_states.len() <= symbol_id.index() {
            self.symbol_states.push(Bindings::unbound());
            self.first_published.push(None);
        }
    }

    pub(crate) fn record_definition(
        &mut self,
        symbol_id: SymbolId,
        def_id: DefinitionId,
        write: Write,
        timing: WriteTiming,
    ) {
        self.first_published[symbol_id].get_or_insert(def_id);
        self.later.publish(symbol_id, def_id, timing);
        match write {
            Write::Immediate(coverage) => {
                self.symbol_states[symbol_id].record_write(def_id, coverage);
            },
            Write::PublishOnly => {},
        }
        // A plain def reaches lazy snapshots only. Eager snapshots are
        // point-in-time and ignore defs that land after the call.
        Self::notify_watchers(
            &mut self.enclosing_snapshots,
            &self.lazy_watchers,
            symbol_id,
            def_id,
        );
    }

    pub(crate) fn first_published(&self, symbol: SymbolId) -> Option<DefinitionId> {
        self.first_published.get(symbol).copied().flatten()
    }

    /// The definitions of `symbol` that reach the current point of the
    /// walk.
    pub(crate) fn live_definitions(&self, symbol: SymbolId) -> &[DefinitionId] {
        match self.symbol_states.get(symbol) {
            Some(bindings) => bindings.definitions(),
            None => &[],
        }
    }

    pub(crate) fn record_index_only_definition(&mut self, symbol: SymbolId, def: DefinitionId) {
        self.index_only
            .entry(symbol)
            .or_insert_with(Bindings::unbound)
            .record_definition(def);
    }

    pub(crate) fn has_index_only_definition(&self, symbol: SymbolId) -> bool {
        self.index_only.contains_key(&symbol)
    }

    fn local_bindings(&self, symbol: SymbolId) -> &Bindings {
        self.index_only
            .get(&symbol)
            .unwrap_or(&self.symbol_states[symbol])
    }

    /// Only uses, source calls and snapshots recorded from this point on
    /// can see definitions carried over from a previous iteration.
    pub(crate) fn enter_loop(&self, first_use: UseId) -> LoopEntry {
        LoopEntry {
            state: self.snapshot(),
            first_use,
            first_source_call: self.source_calls.next_id(),
            first_snapshot: self.enclosing_snapshots.next_id(),
        }
    }

    /// After visiting a loop body, retroactively patch uses so that
    /// definitions from the bottom of the body reach uses at the top
    /// (simulating a previous iteration).
    ///
    /// Compare entry with the joined back edges, not with the last syntax
    /// visited: `break` and dead writes never supply another iteration.
    /// The repeated part includes a `while` condition but not a `for` sequence.
    ///
    /// A read in an eager block uses a snapshot of this scope, so updating
    /// direct uses alone would miss it. Carry definitions to snapshots,
    /// source calls and loop exits only where the binding still depends on
    /// the loop entry. `exits` keeps paths that continue after the loop
    /// separate from those that leave the enclosing body via `return()`.
    pub(crate) fn finish_loop_defs(
        &mut self,
        entry: &LoopEntry,
        header: &FlowSnapshot,
        exits: &mut [&mut FlowSnapshot],
        uses: &IndexVec<UseId, Use>,
    ) {
        let LoopEntry {
            state: pre_loop,
            first_use,
            first_source_call,
            first_snapshot,
        } = entry;
        for (symbol_id, carry) in LoopCarry::between(&pre_loop.symbol_states, &header.symbol_states)
        {
            // A back-edge definition reaches the exit only where the first
            // iteration's exit still depends on the header for this symbol.
            for exit in exits.iter_mut() {
                carry.apply(state_mut(&mut exit.symbol_states, symbol_id));
            }

            // Now retroactively patch loop-carried definitions into uses inside
            // the loop
            for j in first_use.index()..self.bindings_by_use.len() {
                let use_id = UseId::new(j);
                if uses[use_id].symbol() == symbol_id {
                    carry.apply(&mut self.bindings_by_use[use_id]);
                }
            }

            for j in first_source_call.index()..self.source_calls.len() {
                self.source_calls[SourceRank::new(j)].add_carried(symbol_id, &carry);
            }

            for j in first_snapshot.index()..self.enclosing_snapshots.len() {
                let snapshot_id = EnclosingSnapshotId::new(j);
                if self.snapshot_symbols[snapshot_id] == symbol_id {
                    carry.apply(&mut self.enclosing_snapshots[snapshot_id]);
                }
            }
        }
    }

    /// Add a `<<-` assignment without shadowing existing definitions. It can
    /// affect only uses after the function containing it is defined.
    ///
    /// ```r
    /// x # Can't see the assignment below
    /// f <- function() x <<- 1
    /// ```
    ///
    /// Also used for an assignment in a block that may run in this frame, as
    /// `evalq(x <- 1, e)` does when `e` is this frame.
    pub(crate) fn record_super_definition(
        &mut self,
        symbol_id: SymbolId,
        def_id: DefinitionId,
        timing: WriteTiming,
    ) {
        self.first_published[symbol_id].get_or_insert(def_id);
        self.later.publish(symbol_id, def_id, timing);
        self.symbol_states[symbol_id].add_definition(def_id);
        // The watcher adds `<<-` assignments to lazy snapshots. Eager snapshots
        // see only assignments that precede their point-in-time capture.
        Self::notify_watchers(
            &mut self.enclosing_snapshots,
            &self.lazy_watchers,
            symbol_id,
            def_id,
        );
    }

    /// The writes of `symbol` recorded so far that have no point in this
    /// frame's execution: deferred writes such as a `<<-` in a function
    /// body, and writes by exit handlers.
    pub(crate) fn deferred_writes(&self, symbol_id: SymbolId) -> &[DefinitionId] {
        self.later
            .deferred
            .get(&symbol_id)
            .map_or(&[][..], Vec::as_slice)
    }

    /// Keep a `Current + Lazy` assignment out of eager flow state because its
    /// handler runs after the owner. Add it to lazy snapshots and final bindings.
    pub(crate) fn record_lazy_definition(&mut self, symbol_id: SymbolId, def_id: DefinitionId) {
        self.first_published[symbol_id].get_or_insert(def_id);
        Self::notify_watchers(
            &mut self.enclosing_snapshots,
            &self.lazy_watchers,
            symbol_id,
            def_id,
        );
        self.later.publish(symbol_id, def_id, WriteTiming::AtExit);
        self.lazy_defs.entry(symbol_id).or_default().push(def_id);
    }

    /// Record a use of `symbol_id`. Clones the current live bindings for that
    /// symbol and associates them with `use_id`.
    pub(crate) fn record_use(&mut self, symbol_id: SymbolId, use_id: UseId) {
        let bindings = self.local_bindings(symbol_id).clone();
        let pushed_id = self.bindings_by_use.push(bindings);
        stdext::soft_assert!(use_id == pushed_id);
    }

    /// Record the live bindings at a load-time `source()` operation under
    /// the next rank. Ranks count operations in walk order.
    ///
    /// Reads the eager flow state, so `<<-` assignments recorded so far are
    /// included and `Current + Lazy` assignments are not (see
    /// [`Self::fold_lazy_defs()`]).
    pub(crate) fn record_source_call(&mut self) -> SourceRank {
        self.source_calls
            .push(CallBindings::from_states(&self.symbol_states))
    }

    pub(crate) fn finish_direct_source(&mut self, rank: SourceRank, target: Url) {
        self.later.targets.insert(rank, target);
        self.later.last = Some(rank);
    }

    /// Call after the walk so the stored bindings include all loop repairs.
    pub(crate) fn take_source_calls(&mut self) -> SourceCallBindings {
        let mut calls = SourceCallBindings::from_calls(std::mem::take(&mut self.source_calls));
        calls.later = std::mem::take(&mut self.later);
        calls
    }

    /// Take a snapshot of the current symbol states.
    pub(crate) fn snapshot(&self) -> FlowSnapshot {
        FlowSnapshot {
            symbol_states: self.symbol_states.clone(),
            index_only: self.index_only.clone(),
        }
    }

    /// Restore state to a previously taken snapshot.
    pub(crate) fn restore(&mut self, snapshot: FlowSnapshot) {
        let num_symbols = self.symbol_states.len();
        self.symbol_states = snapshot.symbol_states;
        self.index_only = snapshot.index_only;

        // New symbols may have been interned between snapshot and restore.
        // Fill them in as "unbound" so IDs stay aligned.
        while self.symbol_states.len() < num_symbols {
            self.symbol_states.push(Bindings::unbound());
        }
    }

    /// Returns `true` if `symbol_id` may be unbound at this point,
    /// meaning some control-flow path falls through to an enclosing scope.
    /// This covers both purely-free variables (no local definitions) and
    /// conditionally-defined variables (local definitions exist but don't
    /// cover all paths).
    pub(crate) fn is_may_be_unbound(&self, symbol_id: SymbolId) -> bool {
        self.local_bindings(symbol_id).may_be_unbound()
    }

    /// Register an enclosing snapshot for `symbol_id`. The snapshot starts from
    /// the current flow state (prior shadowing applied). A watcher is
    /// registered so that each subsequent definition of this symbol we
    /// encounter is conservatively merged in, because we can't know statically
    /// when the nested scope will be called.
    pub(crate) fn register_lazy_snapshot(&mut self, symbol_id: SymbolId) -> EnclosingSnapshotId {
        let mut bindings = self.symbol_states[symbol_id].clone();
        // Include assignments recorded before registration. The watcher adds later ones.
        if let Some(defs) = self.lazy_defs.get(&symbol_id) {
            for &def_id in defs {
                bindings.add_definition(def_id);
            }
        }
        let id = self.enclosing_snapshots.push(bindings);
        self.snapshot_symbols.push(symbol_id);
        self.lazy_watchers.entry(symbol_id).or_default().push(id);
        id
    }

    /// Register a point-in-time enclosing snapshot for `symbol_id`. Used for
    /// eager NSE scopes like `local()`: the body runs at the call site, so the
    /// snapshot excludes later definitions in the enclosing scope.
    ///
    /// Unlike [`register_lazy_snapshot`](Self::register_lazy_snapshot), this
    /// takes no watcher. Later definitions in the same pass don't join the
    /// clone. Only loop repair adds to it: [`Self::finish_loop_defs()`]
    /// carries definitions from the end of a loop body into snapshots taken
    /// since loop entry, as a previous iteration would. Each use in the eager
    /// body registers its own snapshot, so it captures the enclosing state at
    /// that exact point in the flow. A `<<-` inside the body is already live in
    /// `symbol_states` by the time a later use clones, so that use sees it while
    /// an earlier one does not:
    ///
    /// ```r
    /// x <- 1
    /// local({
    ///     x        # {1}: cloned before the `<<-`
    ///     x <<- 2  # super def, now live in the enclosing state
    ///     x        # {1, 2}: cloned after the `<<-`
    /// })
    /// ```
    ///
    /// And since nothing fires later, a definition recorded after the body has
    /// run never folds in, which is correct: the eager body is already done.
    ///
    /// ```r
    /// x <- 1
    /// local({ x })                 # {1}
    /// f <- function() { x <<- 2 }  # f's `<<-` can't reach the finished body
    /// rlang::on_load({ x <- 3 })   # routed def can't reach it either
    /// x <- 4                       # plain `<-` after the call, out of the snapshot
    /// ```
    pub(crate) fn register_eager_snapshot(&mut self, symbol_id: SymbolId) -> EnclosingSnapshotId {
        let bindings = self.local_bindings(symbol_id).clone();
        self.snapshot_symbols.push(symbol_id);
        self.enclosing_snapshots.push(bindings)
    }

    /// Overlay the enclosing snapshot `id` of `symbol_id` with `layer`, the
    /// bindings a function body's [`GlobalView`] supplies.
    ///
    /// With `replace`, a layer that writes the name on every path replaces
    /// the snapshot's ordered definitions. Deferred definitions, such as a
    /// `<<-` in a function body, have no point in the script's execution
    /// that the layer's write follows, so they stay. Otherwise the layer
    /// adds its definitions.
    pub(crate) fn overlay_snapshot(
        &mut self,
        id: EnclosingSnapshotId,
        symbol_id: SymbolId,
        layer: &Bindings,
        replace: bool,
    ) {
        let snapshot = &mut self.enclosing_snapshots[id];
        if replace && !layer.may_be_unbound() {
            let deferred = self
                .later
                .deferred
                .get(&symbol_id)
                .map_or(&[][..], Vec::as_slice);
            let kept: SmallVec<[DefinitionId; 2]> = snapshot
                .definitions()
                .iter()
                .filter(|def_id| deferred.contains(def_id))
                .copied()
                .collect();
            *snapshot = layer.clone();
            for def_id in kept {
                snapshot.add_definition(def_id);
            }
        } else {
            for &def_id in layer.definitions() {
                snapshot.add_definition(def_id);
            }
        }
    }

    fn notify_watchers(
        enclosing_snapshots: &mut IndexVec<EnclosingSnapshotId, Bindings>,
        watchers: &FxHashMap<SymbolId, SmallVec<[EnclosingSnapshotId; 1]>>,
        symbol_id: SymbolId,
        def_id: DefinitionId,
    ) {
        if let Some(ids) = watchers.get(&symbol_id) {
            for &snapshot_id in ids {
                enclosing_snapshots[snapshot_id].add_definition(def_id);
            }
        }
    }

    /// Add lazy-only definitions to final bindings after eager uses and
    /// mid-walk snapshots are complete.
    pub(crate) fn fold_lazy_defs(&mut self) {
        let lazy_defs = std::mem::take(&mut self.lazy_defs);
        for (symbol_id, defs) in lazy_defs {
            for def_id in defs {
                self.symbol_states[symbol_id].add_definition(def_id);
            }
        }
    }

    /// The scope's exit flow state: for each symbol, the definitions still in
    /// effect once the last statement has run
    pub(crate) fn final_bindings(&self) -> &IndexVec<SymbolId, Bindings> {
        &self.symbol_states
    }

    /// Finalize into an immutable [`UseDefMap`].
    pub(crate) fn finish(self) -> UseDefMap {
        UseDefMap {
            bindings_by_use: self.bindings_by_use,
            enclosing_snapshots: self.enclosing_snapshots,
        }
    }
}

/// The state of one scope's builder where a loop body starts, for
/// [`UseDefMapBuilder::finish_loop_defs()`].
#[derive(Debug)]
pub(crate) struct LoopEntry {
    state: FlowSnapshot,
    first_use: UseId,
    first_source_call: SourceRank,
    first_snapshot: EnclosingSnapshotId,
}

/// A snapshot of all symbol states at a particular point in control flow.
#[derive(Clone, Debug, Default)]
pub(crate) struct FlowSnapshot {
    index_only: FxHashMap<SymbolId, Bindings>,
    symbol_states: IndexVec<SymbolId, Bindings>,
}

impl FlowSnapshot {
    pub(crate) fn merge(&mut self, other: Self) {
        merge_symbol_states(&mut self.symbol_states, other.symbol_states);
    }

    /// The definitions of `symbol` that reach this point.
    pub(crate) fn definitions(&self, symbol: SymbolId) -> &[DefinitionId] {
        self.symbol_states
            .get(symbol)
            .map_or(&[], |bindings| bindings.definitions())
    }

    /// Add a possible definition of `symbol` at this point, without
    /// shadowing the others, as `UseDefMapBuilder::record_super_definition()`
    /// does for the live state.
    pub(crate) fn add_definition(&mut self, symbol: SymbolId, def_id: DefinitionId) {
        state_mut(&mut self.symbol_states, symbol).add_definition(def_id);
    }
}

/// A symbol first seen after `states` was taken is unbound there.
fn state_mut<Id: Copy + Ord>(
    states: &mut IndexVec<SymbolId, Bindings<Id>>,
    symbol: SymbolId,
) -> &mut Bindings<Id> {
    while states.len() <= symbol.index() {
        states.push(Bindings::unbound());
    }
    &mut states[symbol]
}

/// A symbol missing from either path is unbound on that path, so it may
/// be unbound after the join.
fn merge_symbol_states<Id: Copy + Ord>(
    states: &mut IndexVec<SymbolId, Bindings<Id>>,
    other: IndexVec<SymbolId, Bindings<Id>>,
) {
    while states.len() < other.len() {
        states.push(Bindings::unbound());
    }
    let mut other_iter = other.into_iter();

    for i in 0..states.len() {
        let id = SymbolId::new(i);
        if let Some(other_bindings) = other_iter.next() {
            states[id].merge(other_bindings);
        } else {
            states[id].merge(Bindings::unbound());
        }
    }
}

#[cfg(test)]
mod tests {
    use oak_index_vec::Idx;
    use oak_index_vec::IndexVec;

    use super::Bindings;
    use super::CallBindings;
    use super::SourceCallBindings;
    use crate::semantic_index::DefinitionId;
    use crate::semantic_index::SourceRank;
    use crate::semantic_index::SymbolId;

    fn defined(def: usize) -> Bindings {
        let mut bindings = Bindings::unbound();
        bindings.record_definition(DefinitionId::new(def));
        bindings
    }

    fn call(entries: &[(usize, usize)]) -> CallBindings {
        CallBindings(
            entries
                .iter()
                .map(|&(symbol, def)| (SymbolId::new(symbol), defined(def)))
                .collect(),
        )
    }

    fn bound_at(source_calls: &SourceCallBindings, rank: usize) -> Vec<usize> {
        source_calls
            .bound_symbols(SourceRank::new(rank))
            .map(|symbol_id| symbol_id.index())
            .collect()
    }

    fn def_at(source_calls: &SourceCallBindings, rank: usize, symbol: usize) -> Option<Vec<usize>> {
        let bindings = source_calls.bindings(SourceRank::new(rank), SymbolId::new(symbol))?;
        Some(
            bindings
                .definitions()
                .iter()
                .map(|def| def.index())
                .collect(),
        )
    }

    #[test]
    fn test_source_call_runs() {
        let calls: IndexVec<SourceRank, CallBindings> = [
            call(&[(0, 0), (1, 10)]),
            call(&[(0, 0), (1, 11), (2, 20)]),
            call(&[(1, 12), (2, 20)]),
            call(&[(0, 0), (1, 13), (2, 20)]),
        ]
        .into_iter()
        .collect();
        let source_calls = SourceCallBindings::from_calls(calls);

        // Symbol 0 has two runs, symbol 1 four and symbol 2 one. The per-call
        // tables hold eleven entries.
        assert_eq!(source_calls.runs.len(), 7);

        assert_eq!(bound_at(&source_calls, 0), vec![0, 1]);
        assert_eq!(bound_at(&source_calls, 1), vec![0, 1, 2]);
        assert_eq!(bound_at(&source_calls, 2), vec![1, 2]);
        assert_eq!(bound_at(&source_calls, 3), vec![0, 1, 2]);
        assert_eq!(bound_at(&source_calls, 4), Vec::<usize>::new());

        assert_eq!(def_at(&source_calls, 1, 0), Some(vec![0]));
        assert_eq!(def_at(&source_calls, 2, 0), None);
        assert_eq!(def_at(&source_calls, 3, 0), Some(vec![0]));
        assert_eq!(def_at(&source_calls, 2, 1), Some(vec![12]));
        assert_eq!(def_at(&source_calls, 0, 2), None);
        assert_eq!(def_at(&source_calls, 3, 2), Some(vec![20]));
        assert_eq!(def_at(&source_calls, 4, 1), None);
        assert_eq!(def_at(&source_calls, 0, 3), None);
    }
}
