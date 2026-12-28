//! The global writes of one helper evaluation, in terms the walk can map
//! onto its own definitions at the helper call.
//!
//! The scan evaluates a known helper at its call, but the walk indexes the
//! body at its definition. At the call, the walk binds each write the
//! evaluation recorded to a definition: it creates one for each export of
//! each target of a global `source()`, and for each `<<-` it finds the
//! deferred write indexed at the helper's definition, if there is one. To
//! give the caller's flow the right definitions after the call and at each
//! ranked `source()` in the body, the scan tracks which writes may supply
//! each name, using the same
//! [`Bindings`] rules as the walk's own flow: a write on every path of a
//! sourced file replaces the earlier ones, any other write adds itself, and
//! `may_be_unbound` means the caller's binding from before the call may
//! still supply the name.
//!
//! Each write has a [`HelperWriteId`], carried by the effect that makes it. The
//! walk uses these IDs to bind definitions in any order, even when the helper
//! imports the same name from the same file twice.
//!
//! To update the caller's flow, [`WriteOrigins`] maps the write IDs in
//! the scan's bindings to the walk's definitions. A `<<-` with no matching
//! definition contributes nothing.

use std::rc::Rc;

use itertools::EitherOrBoth;
use itertools::Itertools;
use oak_index_vec::define_index;
use oak_index_vec::Idx;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use url::Url;

use super::merge_symbol_states;
use super::sorted_union;
use super::state_mut;
use super::Bindings;
use super::CallBindings;
use super::GlobalView;
use super::LoopCarry;
use super::UseDefMapBuilder;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::SourceRank;
use crate::semantic_index::SymbolId;
use crate::semantic_index::SymbolTable;

/// The writes of the active evaluation that reach one point of the scan.
///
/// `None` holds no write on any path, which is the same as a state where
/// every name may keep its binding from before the call. Outside an
/// evaluation every state is `None`, so joins there cost nothing. Clones
/// share the state until a write changes it.
///
/// If a name has no entry, the helper hasn't written it on any path to
/// this point. The caller's binding still applies.
#[derive(Clone, Default)]
pub(crate) struct WriteFlow(Option<Rc<IndexVec<SymbolId, Bindings<HelperWriteId>>>>);

impl WriteFlow {
    /// Join another path's writes. A name one path doesn't write keeps its
    /// binding from before the call on that path, so it may survive the
    /// join.
    pub(crate) fn merge(&mut self, other: Self) {
        let theirs = match (&self.0, other.0) {
            (None, None) => return,
            (Some(mine), Some(theirs)) if Rc::ptr_eq(mine, &theirs) => return,
            (_, theirs) => theirs,
        };
        merge_symbol_states(
            self.states_mut(),
            theirs.map(Rc::unwrap_or_clone).unwrap_or_default(),
        );
    }

    fn states_mut(&mut self) -> &mut IndexVec<SymbolId, Bindings<HelperWriteId>> {
        Rc::make_mut(self.0.get_or_insert_default())
    }

    fn get(&self, symbol: SymbolId) -> Option<&Bindings<HelperWriteId>> {
        self.0.as_ref()?.get(symbol)
    }
}

/// The index of the next write in one helper evaluation, counting both
/// imports and deferred writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WritePosition(usize);

/// Scan only the writes since `start` so each nested call avoids rescanning
/// earlier writes. See [`HelperWrites::imports_reaching()`].
fn imports_reaching<'a>(
    writes: &'a [HelperWrite],
    targets: &'a IndexVec<TargetId, Url>,
    names: &'a [String],
    flow: &'a WriteFlow,
    start: WritePosition,
) -> impl Iterator<Item = (&'a Url, &'a str)> {
    let suffix = writes.get(start.0..).unwrap_or_default();
    suffix
        .iter()
        .zip(start.0..)
        .filter_map(move |(write, index)| {
            let HelperWriteOrigin::Import(target) = write.origin else {
                return None;
            };
            // Each write's index is its ID, and `Bindings` keeps IDs sorted.
            let id = HelperWriteId::new(index);
            flow.get(write.symbol)?
                .definitions
                .binary_search(&id)
                .ok()?;
            Some((&targets[target], names[write.symbol.index()].as_str()))
        })
}

/// An opaque handle to a ranked `source()` of the evaluation, pairing it
/// with the operation the walk ranks at the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WriteRank(SourceRank);

/// Identifies one write during a helper evaluation. Sourcing a file twice
/// gives each export two IDs. Evaluating the same `<<-` twice also gives it
/// two IDs, even though both writes can refer to the same definition.
///
/// An ID is valid only for the [`HelperWrites`] that issued it and the
/// [`WriteOrigins`] returned by [`HelperWrites::finish()`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HelperWriteId(u32);

impl HelperWriteId {
    /// Live bindings and `source()` snapshots store copies of these IDs,
    /// so each ID takes only four bytes, like a [`DefinitionId`].
    fn new(index: usize) -> Self {
        assert!(index <= u32::MAX as usize);
        Self(index as u32)
    }

    fn index(self) -> usize {
        self.0 as usize
    }
}

define_index!(TargetId);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HelperWrite {
    symbol: SymbolId,
    origin: HelperWriteOrigin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HelperWriteOrigin {
    /// The target identifies the sourced file, and the write's symbol
    /// identifies the imported name.
    Import(TargetId),
    /// A `<<-` the walk may revive at the call.
    Deferred,
}

/// The exports of one file sourced into the global frame.
///
/// The recorder assigns consecutive write IDs in export order. Owning the
/// list preserves that order so [`Self::into_writes()`] can recover each ID
/// from the first ID and the export's position.
pub(crate) struct RecordedExports {
    exports: Vec<(String, Option<PathCoverage>)>,
    first: HelperWriteId,
}

impl RecordedExports {
    pub(crate) fn into_writes(self) -> impl Iterator<Item = (String, HelperWriteId)> {
        let first = self.first.index();
        self.exports
            .into_iter()
            .enumerate()
            .map(move |(position, (name, _))| (name, HelperWriteId::new(first + position)))
    }
}

/// Scratch state while the scan evaluates one helper. The live writes stay
/// in each path's [`WriteFlow`].
pub(crate) struct HelperWrites {
    /// The names written so far, indexed by their scratch `SymbolId`.
    names: Vec<String>,
    symbols: FxHashMap<String, SymbolId>,
    /// Indexed by [`HelperWriteId`].
    writes: Vec<HelperWrite>,
    /// Each load of the same file gets a distinct `TargetId`.
    targets: IndexVec<TargetId, Url>,
    /// The writes that reach each ranked `source()`, indexed by
    /// [`WriteRank`].
    rows: IndexVec<SourceRank, CallBindings<HelperWriteId>>,
    loops: Vec<OpenLoop>,
}

struct OpenLoop {
    entry: WriteFlow,
    /// Loop repair starts here because writes from a previous iteration
    /// can't reach calls before the loop.
    first_row: SourceRank,
}

/// Records all files sourced by one global `source()` or `sourceDir()` call.
/// If the call has a rank, all its files share that rank.
pub(crate) struct SourceRecorder<'a> {
    writes: &'a mut HelperWrites,
    flow: &'a mut WriteFlow,
    rank: Option<WriteRank>,
}

impl SourceRecorder<'_> {
    /// Record resolved files in load order so later imports can replace
    /// earlier ones.
    pub(crate) fn record_target(
        &mut self,
        file: Url,
        exports: Vec<(String, Option<PathCoverage>)>,
    ) -> RecordedExports {
        let target = self.writes.targets.push(file);
        let first = HelperWriteId::new(self.writes.writes.len());
        for (name, coverage) in &exports {
            let origin = HelperWriteOrigin::Import(target);
            self.writes.record_write(self.flow, name, origin, *coverage);
        }
        RecordedExports { exports, first }
    }

    pub(crate) fn rank(&self) -> Option<WriteRank> {
        self.rank
    }
}

impl HelperWrites {
    pub(crate) fn new() -> Self {
        Self {
            names: Vec::new(),
            symbols: FxHashMap::default(),
            writes: Vec::new(),
            targets: IndexVec::new(),
            rows: IndexVec::new(),
            loops: Vec::new(),
        }
    }

    pub(crate) fn in_loop(&self) -> bool {
        !self.loops.is_empty()
    }

    /// The position after the writes recorded so far.
    pub(crate) fn position(&self) -> WritePosition {
        WritePosition(self.writes.len())
    }

    /// Yield `(file, name)` in scan order for each import recorded since
    /// `start` that can still supply its name in `flow`. Two such imports
    /// of the same name from the same file yield the same pair twice.
    pub(crate) fn imports_reaching<'a>(
        &'a self,
        flow: &'a WriteFlow,
        start: WritePosition,
    ) -> impl Iterator<Item = (&'a Url, &'a str)> {
        imports_reaching(&self.writes, &self.targets, &self.names, flow, start)
    }

    /// Start recording a global `source()` call. For a ranked call, save
    /// the bindings that reach it before any of its files add their writes.
    pub(crate) fn start_source<'a>(
        &'a mut self,
        flow: &'a mut WriteFlow,
        ranked: bool,
    ) -> SourceRecorder<'a> {
        let rank = ranked.then(|| {
            let row = match &flow.0 {
                Some(states) => CallBindings::from_states(states),
                None => CallBindings(Vec::new()),
            };
            WriteRank(self.rows.push(row))
        });
        SourceRecorder {
            writes: self,
            flow,
            rank,
        }
    }

    /// Record a `<<-` the walk may revive at the call. It adds a candidate
    /// and never replaces one.
    pub(crate) fn record_deferred(&mut self, flow: &mut WriteFlow, name: &str) -> HelperWriteId {
        self.record_write(flow, name, HelperWriteOrigin::Deferred, None)
    }

    pub(crate) fn enter_loop(&mut self, flow: &WriteFlow) {
        self.loops.push(OpenLoop {
            entry: flow.clone(),
            first_row: self.rows.next_id(),
        });
    }

    /// Carry the writes that reach the loop's back edge, `header`, into the
    /// exits and the ranked calls recorded in the loop that still depend on
    /// the loop's entry (see [`UseDefMapBuilder::finish_loop_defs()`]).
    /// The scan's own joins with `header` must not reach these states.
    pub(crate) fn leave_loop(&mut self, header: Option<&WriteFlow>, exits: &mut [&mut WriteFlow]) {
        let Some(OpenLoop { entry, first_row }) = self.loops.pop() else {
            stdext::debug_panic!("An evaluation leaves a loop it didn't enter");
            return;
        };
        let Some(header) = header.and_then(|header| header.0.as_ref()) else {
            return;
        };
        let entry = entry.0.unwrap_or_default();
        for (symbol, carry) in LoopCarry::between(&entry, header) {
            for exit in exits.iter_mut() {
                carry.apply(state_mut(exit.states_mut(), symbol));
            }
            for row in first_row.index()..self.rows.len() {
                self.rows[SourceRank::new(row)].add_carried(symbol, &carry);
            }
        }
    }

    pub(crate) fn finish(self, exit: WriteFlow) -> WriteOrigins {
        stdext::soft_assert!(self.loops.is_empty());
        WriteOrigins {
            bindings: vec![WriteBinding::Unhandled; self.writes.len()],
            rows: self.rows,
            exit,
            names: self.names,
            writes: self.writes,
            targets: self.targets,
        }
    }

    fn record_write(
        &mut self,
        flow: &mut WriteFlow,
        name: &str,
        origin: HelperWriteOrigin,
        coverage: Option<PathCoverage>,
    ) -> HelperWriteId {
        let symbol = self.intern(name);
        let id = HelperWriteId::new(self.writes.len());
        self.writes.push(HelperWrite { symbol, origin });
        state_mut(flow.states_mut(), symbol).record_write(id, coverage);
        id
    }

    fn intern(&mut self, name: &str) -> SymbolId {
        if let Some(&symbol) = self.symbols.get(name) {
            return symbol;
        }
        let symbol = SymbolId::new(self.names.len());
        self.names.push(name.to_string());
        self.symbols.insert(name.to_string(), symbol);
        symbol
    }
}

/// The writes of one evaluation that may supply each name it writes, at
/// the helper's exit and at each ranked `source()`, kept from the scan for
/// the walk. The walk binds each write to the definition it creates for
/// it, then projects these writes onto the caller's flow.
pub(crate) struct WriteOrigins {
    /// The [`SymbolId`] values in `writes`, `exit` and `rows` index these
    /// names, not the caller's symbol table.
    names: Vec<String>,
    /// Indexed by [`HelperWriteId`].
    writes: Vec<HelperWrite>,
    targets: IndexVec<TargetId, Url>,
    exit: WriteFlow,
    /// Indexed by [`WriteRank`]. A name missing from a row isn't written on
    /// any path to that call.
    rows: IndexVec<SourceRank, CallBindings<HelperWriteId>>,
    /// Indexed by [`HelperWriteId`].
    bindings: Vec<WriteBinding>,
}

/// Tracks whether the walk has matched a write to a definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteBinding {
    /// Every write must leave this state before
    /// [`WriteOrigins::assert_complete()`] runs.
    Unhandled,
    /// No deferred write in the file frame matches this `<<-`, so it
    /// contributes no definition there.
    Unmatched,
    Bound(DefinitionId),
}

impl WriteOrigins {
    /// Yield `(file, name)` in scan order for each import that reaches the
    /// helper's exit, including imports made by nested calls.
    pub(crate) fn exit_imports(&self) -> impl Iterator<Item = (&Url, &str)> {
        let start = WritePosition(0);
        imports_reaching(&self.writes, &self.targets, &self.names, &self.exit, start)
    }

    /// Every import gets a definition because both the file scope and a
    /// body's global view own their bindings. Only imports can replace
    /// earlier writes, so [`Self::project()`] always has a definition for
    /// the replacement.
    pub(crate) fn bind_import(&mut self, id: HelperWriteId, definition: DefinitionId) {
        stdext::soft_assert!(
            matches!(self.origin(id), Some(HelperWriteOrigin::Import(_))),
            "The walk binds {} as an import",
            self.describe(id)
        );
        self.bind(id, WriteBinding::Bound(definition));
    }

    /// Bind a `<<-` to the deferred write that the walk indexed at the
    /// helper's definition, or to `None` if the file frame has none.
    pub(crate) fn bind_deferred(&mut self, id: HelperWriteId, definition: Option<DefinitionId>) {
        stdext::soft_assert!(
            self.origin(id) == Some(HelperWriteOrigin::Deferred),
            "The walk binds {} as a `<<-`",
            self.describe(id)
        );
        self.bind(
            id,
            definition.map_or(WriteBinding::Unmatched, WriteBinding::Bound),
        );
    }

    fn bind(&mut self, id: HelperWriteId, binding: WriteBinding) {
        if self.bindings.get(id.index()) != Some(&WriteBinding::Unhandled) {
            stdext::debug_panic!("The walk can't bind {} again", self.describe(id));
            return;
        }
        self.bindings[id.index()] = binding;
    }

    /// Check that the walk handled every write. A `<<-` with no matching
    /// deferred write counts as handled.
    pub(crate) fn assert_complete(&self) {
        for (index, binding) in self.bindings.iter().enumerate() {
            stdext::soft_assert!(
                *binding != WriteBinding::Unhandled,
                "The walk never handled {}",
                self.describe(HelperWriteId::new(index))
            );
        }
    }

    fn origin(&self, id: HelperWriteId) -> Option<HelperWriteOrigin> {
        self.writes.get(id.index()).map(|write| write.origin)
    }

    fn describe(&self, id: HelperWriteId) -> String {
        let index = id.index();
        let Some(write) = self.writes.get(index) else {
            return format!("write {index}, which the evaluation didn't make");
        };
        let name = &self.names[write.symbol.index()];
        match write.origin {
            HelperWriteOrigin::Import(target) => {
                let file = &self.targets[target];
                format!("write {index}, the import of `{name}` from {file}")
            },
            HelperWriteOrigin::Deferred => format!("write {index}, a `<<-` to `{name}`"),
        }
    }

    /// Update the file scope's bindings at each load-time `source()` and
    /// after the helper returns. For each `source()`, `ranks` pairs the
    /// walk's [`SourceRank`] with the helper evaluation's [`WriteRank`].
    ///
    /// The helper's writes only published their definitions, so `builder`'s
    /// flow and the rows it recorded at the ranked calls still hold the
    /// caller's bindings from before the call.
    pub(crate) fn project_into_flow(
        &self,
        builder: &mut UseDefMapBuilder,
        file_symbols: &SymbolTable,
        ranks: &[(SourceRank, WriteRank)],
    ) {
        let symbols = self.translate_names(file_symbols);
        for &(rank, WriteRank(write_rank)) in ranks {
            let Some(writes) = self.rows.get(write_rank) else {
                stdext::debug_panic!(
                    "The evaluation recorded no `source()` call at {write_rank:?}"
                );
                continue;
            };
            if rank.index() >= builder.source_calls.len() {
                stdext::debug_panic!("No recorded `source()` call at {rank:?}");
                continue;
            }
            self.project_row(&mut builder.source_calls[rank], writes, &symbols);
        }
        for (symbol, writes) in self.exit_writes(&symbols) {
            builder.ensure_symbol(symbol);
            let entry = &mut builder.symbol_states[symbol];
            if let Some(projected) = self.project(writes, entry) {
                *entry = projected;
            }
        }
    }

    /// The body's global view uses file-scope symbols, just like
    /// [`Self::project_into_flow()`]. Calls in the body have no load-time
    /// ranks, so only the writes that reach the helper's exit matter here.
    pub(crate) fn project_into_view(&self, view: &mut GlobalView, file_symbols: &SymbolTable) {
        let symbols = self.translate_names(file_symbols);
        for (symbol, writes) in self.exit_writes(&symbols) {
            // A name the walk made no definition for may have no entry.
            if !self.changes_entry(writes) {
                continue;
            }
            view.project_entry(symbol, |entry| self.project(writes, entry));
        }
    }

    /// Map the evaluation's symbols to file-scope symbols once for all rows.
    /// A `<<-` that targets a local in the helper may have no file-scope
    /// symbol. In that case the projection skips the name.
    fn translate_names(&self, file_symbols: &SymbolTable) -> Vec<Option<SymbolId>> {
        self.names
            .iter()
            .map(|name| file_symbols.id(name))
            .collect()
    }

    /// Pair each name's writes at the helper's exit with its file-scope
    /// symbol from [`Self::translate_names()`], if any.
    fn exit_writes<'a>(
        &'a self,
        symbols: &'a [Option<SymbolId>],
    ) -> impl Iterator<Item = (SymbolId, &'a Bindings<HelperWriteId>)> {
        symbols.iter().enumerate().filter_map(|(written, symbol)| {
            Some(((*symbol)?, self.exit.get(SymbolId::new(written))?))
        })
    }

    /// Merge the helper's writes into the caller's row, keeping the caller's
    /// bindings for names the helper didn't write. The caller and helper can
    /// assign different IDs to the same names, so the merge needs the
    /// helper's row sorted by file-scope ID.
    fn project_row(
        &self,
        row: &mut CallBindings,
        writes: &CallBindings<HelperWriteId>,
        symbols: &[Option<SymbolId>],
    ) {
        let mut overlay: Vec<(SymbolId, &Bindings<HelperWriteId>)> = writes
            .0
            .iter()
            .filter_map(|(written, bindings)| {
                Some((symbols.get(written.index()).copied()??, bindings))
            })
            .collect();
        if overlay.is_empty() {
            return;
        }
        overlay.sort_unstable_by_key(|(symbol, _)| *symbol);
        let unbound = Bindings::unbound();
        let caller = std::mem::take(&mut row.0);
        let mut projected = Vec::with_capacity(caller.len() + overlay.len());
        for pair in caller
            .into_iter()
            .merge_join_by(overlay, |(caller, _), (written, _)| caller.cmp(written))
        {
            let (symbol, bindings) = match pair {
                EitherOrBoth::Left(kept) => {
                    projected.push(kept);
                    continue;
                },
                EitherOrBoth::Right((symbol, writes)) => {
                    let Some(bindings) = self.project(writes, &unbound) else {
                        continue;
                    };
                    (symbol, bindings)
                },
                EitherOrBoth::Both((symbol, entry), (_, writes)) => {
                    let bindings = self.project(writes, &entry).unwrap_or(entry);
                    (symbol, bindings)
                },
            };
            // A row omits a name unbound on every path.
            if !bindings.definitions().is_empty() {
                projected.push((symbol, bindings));
            }
        }
        row.0 = projected;
    }

    /// Map write IDs to the walk's definitions. If any path keeps the
    /// caller's binding, include `entry`. Return `None` if no definition
    /// from the helper contributes and `entry` survives.
    ///
    /// If every path replaces `entry`, the name is definitely bound because
    /// each replacement has a definition (see [`Self::bind_import()`]).
    fn project(&self, writes: &Bindings<HelperWriteId>, entry: &Bindings) -> Option<Bindings> {
        // A revived `<<-` maps to a definition made before the call, so the
        // mapped definitions aren't in write-id order.
        let mut definitions: SmallVec<[DefinitionId; 2]> = writes
            .definitions
            .iter()
            .filter_map(|id| self.definition(*id))
            .collect();
        if writes.may_be_unbound && definitions.is_empty() {
            return None;
        }
        definitions.sort_unstable();
        definitions.dedup();
        if writes.may_be_unbound {
            return Some(Bindings {
                definitions: sorted_union(&entry.definitions, &definitions),
                may_be_unbound: entry.may_be_unbound,
            });
        }
        Some(Bindings {
            definitions,
            may_be_unbound: false,
        })
    }

    /// Whether [`Self::project()`] can change some entry for `writes`.
    fn changes_entry(&self, writes: &Bindings<HelperWriteId>) -> bool {
        !writes.may_be_unbound ||
            writes
                .definitions
                .iter()
                .any(|id| self.definition(*id).is_some())
    }

    fn definition(&self, id: HelperWriteId) -> Option<DefinitionId> {
        match self.bindings.get(id.index())? {
            WriteBinding::Bound(definition) => Some(*definition),
            WriteBinding::Unhandled | WriteBinding::Unmatched => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use oak_index_vec::Idx;
    use url::Url;

    use super::HelperWriteId;
    use super::HelperWrites;
    use super::WriteFlow;
    use super::WriteOrigins;
    use super::WritePosition;
    use super::WriteRank;
    use crate::semantic_index::DefinitionId;
    use crate::semantic_index::PathCoverage;
    use crate::semantic_index::SymbolFlags;
    use crate::semantic_index::SymbolId;
    use crate::semantic_index::SymbolTableBuilder;
    use crate::use_def_map::UseDefMapBuilder;
    use crate::use_def_map::Write;
    use crate::use_def_map::WriteTiming;

    const FULL: Option<PathCoverage> = Some(PathCoverage::Full);

    /// In [`answers()`], every name starts with this definition ID.
    const ENTRY: usize = 3;

    /// Records a helper body in a straight line.
    struct Evaluation {
        writes: HelperWrites,
        flow: WriteFlow,
        ranks: Vec<WriteRank>,
    }

    impl Evaluation {
        fn new() -> Self {
            Self {
                writes: HelperWrites::new(),
                flow: WriteFlow::default(),
                ranks: Vec::new(),
            }
        }

        /// Record one ranked `source()` call and return each export's write ID.
        fn source(
            &mut self,
            file: &str,
            exports: &[(&str, Option<PathCoverage>)],
        ) -> Vec<(String, HelperWriteId)> {
            let mut source = self.writes.start_source(&mut self.flow, true);
            self.ranks.extend(source.rank());
            source
                .record_target(url(file), owned(exports))
                .into_writes()
                .collect()
        }

        fn source_f(&mut self, file: &str) -> HelperWriteId {
            self.source(file, &[("f", FULL)])[0].1
        }

        fn deferred(&mut self, name: &str) -> HelperWriteId {
            self.writes.record_deferred(&mut self.flow, name)
        }

        /// Imports since `start` that reach the current point, as `file:name`.
        fn imports_since(&self, start: WritePosition) -> Vec<String> {
            self.writes
                .imports_reaching(&self.flow, start)
                .map(|(file, name)| format!("{}:{name}", file.path().trim_start_matches('/')))
                .collect()
        }

        fn finish(self) -> (WriteOrigins, Vec<WriteRank>) {
            (self.writes.finish(self.flow), self.ranks)
        }
    }

    fn url(file: &str) -> Url {
        Url::parse(&format!("file:///{file}")).unwrap()
    }

    fn owned(exports: &[(&str, Option<PathCoverage>)]) -> Vec<(String, Option<PathCoverage>)> {
        exports
            .iter()
            .map(|(name, coverage)| (name.to_string(), *coverage))
            .collect()
    }

    fn definition(id: usize) -> DefinitionId {
        DefinitionId::new(id)
    }

    /// One row per ranked `source()` call, then one for the helper's exit.
    /// Each row lists the reaching definition IDs for each name, in the order
    /// the helper first writes the names.
    fn answers(origins: &WriteOrigins, ranks: &[WriteRank]) -> Vec<Vec<Vec<usize>>> {
        origins.assert_complete();
        let mut caller = UseDefMapBuilder::new();
        let mut table = SymbolTableBuilder::new();
        let symbols: Vec<SymbolId> = origins
            .names
            .iter()
            .map(|name| table.intern(name, SymbolFlags::empty()))
            .collect();
        for &symbol in &symbols {
            caller.ensure_symbol(symbol);
            caller.record_definition(
                symbol,
                definition(ENTRY),
                Write::Immediate(FULL),
                WriteTiming::Ordered,
            );
        }
        let ranks: Vec<_> = ranks
            .iter()
            .map(|&rank| (caller.record_source_call(), rank))
            .collect();
        origins.project_into_flow(&mut caller, &table, &ranks);

        let indices =
            |definitions: &[DefinitionId]| definitions.iter().map(|id| id.index()).collect();
        let mut points: Vec<Vec<Vec<usize>>> = ranks
            .iter()
            .map(|(rank, _)| {
                caller.source_calls[*rank]
                    .0
                    .iter()
                    .map(|(_, bindings)| indices(bindings.definitions()))
                    .collect()
            })
            .collect();
        points.push(
            symbols
                .iter()
                .map(|&symbol| indices(caller.symbol_states[symbol].definitions()))
                .collect(),
        );
        points
    }

    /// Both files always define `f`, so neither the name nor the path
    /// coverage distinguishes the two writes.
    #[test]
    fn test_binding_order_does_not_change_which_write_reaches_a_point() {
        for reversed in [false, true] {
            let mut evaluation = Evaluation::new();
            let a = evaluation.source_f("a.R");
            evaluation.source("reader.R", &[]);
            let b = evaluation.source_f("b.R");
            let (mut origins, ranks) = evaluation.finish();
            let mut bindings = [(a, definition(14)), (b, definition(21))];
            if reversed {
                bindings.reverse();
            }
            for (write, definition) in bindings {
                origins.bind_import(write, definition);
            }
            assert_eq!(answers(&origins, &ranks), [[[ENTRY]], [[14]], [[14]], [[
                21
            ]]]);
        }
    }

    #[test]
    fn test_a_file_sourced_twice_makes_two_writes() {
        let mut evaluation = Evaluation::new();
        let first = evaluation.source_f("a.R");
        let b = evaluation.source_f("b.R");
        let second = evaluation.source_f("a.R");
        let (mut origins, ranks) = evaluation.finish();
        origins.bind_import(second, definition(30));
        origins.bind_import(first, definition(14));
        origins.bind_import(b, definition(21));
        assert_eq!(answers(&origins, &ranks), [[[ENTRY]], [[14]], [[21]], [[
            30
        ]]]);
    }

    /// As in `sourceDir()`, all three files share one row of bindings from
    /// before the call. The file without exports contributes no write IDs.
    #[test]
    fn test_each_target_hands_out_the_ids_of_its_own_exports() {
        let mut writes = HelperWrites::new();
        let mut flow = WriteFlow::default();
        let mut source = writes.start_source(&mut flow, true);
        let mut target = |file: &str, exports: &[(&str, Option<PathCoverage>)]| {
            let recorded = source.record_target(url(file), owned(exports));
            recorded.into_writes().collect::<Vec<_>>()
        };
        let a = target("a.R", &[("f", FULL), ("g", FULL)]);
        let empty = target("empty.R", &[]);
        let b = target("b.R", &[("g", None), ("f", FULL)]);
        let ranks: Vec<WriteRank> = source.rank().into_iter().collect();
        let mut origins = writes.finish(flow);

        assert_eq!(empty, []);
        let names = |writes: &[(String, HelperWriteId)]| -> Vec<String> {
            writes.iter().map(|(name, _)| name.clone()).collect()
        };
        assert_eq!(names(&a), ["f", "g"]);
        assert_eq!(names(&b), ["g", "f"]);
        origins.bind_import(b[1].1, definition(23));
        origins.bind_import(b[0].1, definition(22));
        origins.bind_import(a[1].1, definition(15));
        origins.bind_import(a[0].1, definition(14));
        assert_eq!(answers(&origins, &ranks), [
            vec![vec![ENTRY], vec![ENTRY]],
            vec![vec![23], vec![15, 22]]
        ]);
    }

    /// Both evaluations of `<<-` refer to definition `5`. It appears only
    /// once at exit, before `14` in definition order even though the second
    /// `<<-` runs after the import.
    #[test]
    fn test_two_evaluations_of_one_deferred_write_share_its_definition() {
        let mut evaluation = Evaluation::new();
        let first = evaluation.deferred("f");
        let a = evaluation.source("a.R", &[("f", None)])[0].1;
        let second = evaluation.deferred("f");
        let (mut origins, ranks) = evaluation.finish();
        assert_ne!(first, second);
        origins.bind_deferred(second, Some(definition(5)));
        origins.bind_import(a, definition(14));
        origins.bind_deferred(first, Some(definition(5)));
        assert_eq!(answers(&origins, &ranks), [vec![vec![ENTRY, 5]], vec![
            vec![ENTRY, 5, 14]
        ]]);
    }

    #[test]
    fn test_a_deferred_write_without_a_match_is_handled_and_changes_nothing() {
        let mut evaluation = Evaluation::new();
        let unmatched = evaluation.deferred("f");
        evaluation.source("reader.R", &[]);
        let (mut origins, ranks) = evaluation.finish();
        origins.bind_deferred(unmatched, None);
        assert_eq!(answers(&origins, &ranks), [[[ENTRY]], [[ENTRY]]]);
    }

    /// `a.R`'s `g` still reaches the end, but it was written before `start`.
    #[test]
    fn test_imports_reaching_sees_only_the_writes_after_the_start() {
        let mut evaluation = Evaluation::new();
        let beginning = evaluation.writes.position();
        evaluation.source("a.R", &[("f", FULL), ("g", FULL)]);
        let start = evaluation.writes.position();
        assert_eq!(evaluation.imports_since(start), Vec::<String>::new());

        evaluation.source("b.R", &[("f", FULL), ("h", FULL)]);
        assert_eq!(evaluation.imports_since(start), ["b.R:f", "b.R:h"]);
        assert_eq!(evaluation.imports_since(beginning), [
            "a.R:g", "b.R:f", "b.R:h"
        ]);
    }

    #[test]
    fn test_imports_reaching_leaves_out_a_replaced_write() {
        let mut evaluation = Evaluation::new();
        evaluation.source("a.R", &[("f", FULL)]);
        let start = evaluation.writes.position();
        evaluation.source("b.R", &[("f", FULL), ("g", FULL)]);
        evaluation.source("c.R", &[("f", FULL)]);
        assert_eq!(evaluation.imports_since(start), ["b.R:g", "c.R:f"]);
    }

    /// `b.R` always replaces `f` from `a.R`. Coverage for `c.R` is unknown,
    /// so `b.R` may still supply `f`.
    #[test]
    fn test_imports_reaching_keeps_a_write_that_may_be_replaced() {
        let mut evaluation = Evaluation::new();
        evaluation.source("a.R", &[("f", FULL)]);
        let start = evaluation.writes.position();
        evaluation.source("b.R", &[("f", FULL)]);
        evaluation.source("c.R", &[("f", None)]);
        assert_eq!(evaluation.imports_since(start), ["b.R:f", "c.R:f"]);
    }

    /// Both `<<-` assignments reach the end and have write IDs, but neither
    /// imports a name from a file.
    #[test]
    fn test_imports_reaching_never_reports_a_deferred_write() {
        let mut evaluation = Evaluation::new();
        evaluation.source("a.R", &[("f", FULL)]);
        let start = evaluation.writes.position();
        evaluation.deferred("g");
        evaluation.source("b.R", &[("f", FULL)]);
        evaluation.deferred("f");
        assert_eq!(evaluation.imports_since(start), ["b.R:f"]);
    }

    /// Both loads of `a.R` may supply `g`, but only the second one comes
    /// after `start`. Only `b.R` can supply `f` at the end.
    #[test]
    fn test_imports_reaching_tells_two_loads_of_a_file_apart() {
        let mut evaluation = Evaluation::new();
        let beginning = evaluation.writes.position();
        evaluation.source("a.R", &[("f", FULL), ("g", None)]);
        let start = evaluation.writes.position();
        evaluation.source("a.R", &[("f", FULL), ("g", None)]);
        evaluation.source("b.R", &[("f", FULL)]);
        assert_eq!(evaluation.imports_since(start), ["a.R:g", "b.R:f"]);
        assert_eq!(evaluation.imports_since(beginning), [
            "a.R:g", "a.R:g", "b.R:f"
        ]);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "can't bind write 0, the import of `f` from file:///a.R again")]
    fn test_binding_an_import_twice_is_detected() {
        let mut evaluation = Evaluation::new();
        let a = evaluation.source_f("a.R");
        evaluation.source_f("b.R");
        let (mut origins, _) = evaluation.finish();
        origins.bind_import(a, definition(14));
        origins.bind_import(a, definition(21));
    }

    /// Having no match counts as handling the write, so a second binding is
    /// still an error.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "can't bind write 0, a `<<-` to `f` again")]
    fn test_binding_an_unmatched_deferred_write_twice_is_detected() {
        let mut evaluation = Evaluation::new();
        let deferred = evaluation.deferred("f");
        let (mut origins, _) = evaluation.finish();
        origins.bind_deferred(deferred, None);
        origins.bind_deferred(deferred, Some(definition(5)));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "never handled write 0, the import of `f` from file:///a.R")]
    fn test_an_unbound_import_is_detected() {
        let mut evaluation = Evaluation::new();
        evaluation.source_f("a.R");
        let b = evaluation.source_f("b.R");
        let (mut origins, _) = evaluation.finish();
        origins.bind_import(b, definition(21));
        origins.assert_complete();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "never handled write 0, a `<<-` to `f`")]
    fn test_an_unhandled_deferred_write_is_detected() {
        let mut evaluation = Evaluation::new();
        evaluation.deferred("f");
        let (origins, _) = evaluation.finish();
        origins.assert_complete();
    }

    /// A path that wrote nothing keeps every name's binding from before the
    /// call, whichever side of the join it is on.
    #[test]
    fn test_joining_a_path_without_writes_keeps_the_entry_binding() {
        let mut writes = HelperWrites::new();
        let mut written = WriteFlow::default();
        writes
            .start_source(&mut written, false)
            .record_target(url("a.R"), owned(&[("p", FULL), ("q", FULL)]));
        for (mut left, right) in [
            (written.clone(), WriteFlow::default()),
            (WriteFlow::default(), written.clone()),
        ] {
            left.merge(right);
            for symbol in [SymbolId::new(0), SymbolId::new(1)] {
                let bindings = left.get(symbol).unwrap();
                assert!(bindings.may_be_unbound);
                assert_eq!(bindings.definitions.len(), 1);
            }
        }
    }
}
