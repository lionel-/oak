//! What a function body's own analysis sees of the global frame, for the
//! names its global `source()` calls may write.
//!
//! In a script, `run <- function() { source("set.R"); p }` reads the `p`
//! that `set.R` binds globally. The file's flow can't hold that import: the
//! body may never run, or run after the rest of the file. The body's
//! [`GlobalView`] holds it instead, as an overlay on the file scope's
//! bindings, and lookups from the body take it in through the file scope's
//! enclosing snapshot (see [`GlobalProjections`]). The definitions live in
//! the file scope's arena so that those snapshots can name them, but no
//! file flow state ever contains them.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::Bindings;
use super::EnclosingSnapshotId;
use super::LoopCarry;
use super::UseDefMapBuilder;
use super::Write;
use crate::semantic_index::DefinitionId;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SymbolId;

/// The global bindings of the names a body's global imports may write, at
/// the current point of the body's walk.
///
/// `may_be_unbound` in an entry's bindings means that a path reaches this
/// point without writing the name in this body, so the lookup also takes
/// what the file scope holds.
///
/// A bare call can skip a local scalar, so `actual` joins the global
/// bindings from every path. A value read reaches the global frame only
/// where the local may be absent. At a join where only one predecessor
/// definitely binds the local, `fallback` takes only the other predecessor's
/// global bindings. Even an unbound global on the locally bound path must
/// not let the read fall through to the script's earlier binding:
///
/// ```r
/// p <- "x.R"
/// run <- function(k) {
///     if (k) p <- "c.R" else source("set.R")
///     p  # "c.R" or set.R's `p`, never "x.R"
/// }
/// ```
///
/// Only the body's own locals take part. A local in an eager block of the
/// body, such as `local()`, doesn't filter the fallback.
#[derive(Clone, Debug, Default)]
pub(crate) struct GlobalView {
    /// Sorted by `file_symbol`. Every name the body's imports may write has
    /// an entry from the start of the body, so that a join can tell whether
    /// each predecessor binds the local.
    entries: Vec<GlobalEntry>,
}

/// The global bindings for one name in a [`GlobalView`]. When the fallback
/// equals `actual`, both share the same storage. A direct write to `actual`
/// would then change the fallback too. Use [`Self::update_both()`],
/// [`Self::carry()`] or [`Self::join()`] to keep the two in sync.
#[derive(Clone, Debug)]
struct GlobalEntry {
    file_symbol: SymbolId,
    local_symbol: SymbolId,
    actual: Bindings,
    /// `None` means [`Self::fallback()`] returns `actual`.
    separate_fallback: Option<Bindings>,
    /// Whether the body binds the name on every path reaching the snapshot.
    /// Only meaningful in a snapshot (see [`GlobalView::snapshot()`]).
    local_bound: bool,
}

impl GlobalEntry {
    fn new(file_symbol: SymbolId, local_symbol: SymbolId) -> Self {
        Self {
            file_symbol,
            local_symbol,
            actual: Bindings::unbound(),
            separate_fallback: None,
            local_bound: false,
        }
    }

    fn fallback(&self) -> &Bindings {
        self.separate_fallback.as_ref().unwrap_or(&self.actual)
    }

    /// Compute the fallback before changing `actual`, while the two may
    /// still share storage. Store it afterwards so the comparison uses
    /// the new `actual`.
    fn set_fallback(&mut self, fallback: Bindings) {
        self.separate_fallback = (fallback != self.actual).then_some(fallback);
    }

    /// When both sets of bindings share storage, one update covers both.
    fn update_both(&mut self, update: impl Fn(&mut Bindings)) {
        update(&mut self.actual);
        if let Some(mut fallback) = self.separate_fallback.take() {
            update(&mut fallback);
            self.set_fallback(fallback);
        }
    }

    /// Apply the loop's back edge separately to each set of bindings, even
    /// if they start out equal. A local can hide a write from a value read
    /// on the next iteration without hiding it from a bare call.
    fn carry(&mut self, actual: Option<&LoopCarry>, fallback: Option<&LoopCarry>) {
        let mut carried = self.fallback().clone();
        if let Some(carry) = fallback {
            carry.apply(&mut carried);
        }
        if let Some(carry) = actual {
            carry.apply(&mut self.actual);
        }
        self.set_fallback(carried);
    }

    /// `actual` includes both paths. If only one path definitely binds the
    /// name locally, a value read can reach the global frame only on the
    /// other path, so only that path contributes to the fallback.
    fn join(&mut self, other: Self) {
        let fallback = match (self.local_bound, other.local_bound) {
            (true, false) => other.fallback().clone(),
            (false, true) => self.fallback().clone(),
            (true, true) | (false, false) => {
                let mut fallback = self.fallback().clone();
                fallback.merge(other.fallback().clone());
                fallback
            },
        };
        self.actual.merge(other.actual);
        self.set_fallback(fallback);
        self.local_bound &= other.local_bound;
    }
}

impl GlobalView {
    /// `symbols` pairs each name's symbol in the file scope with its symbol
    /// in the body's scope.
    pub(crate) fn new(symbols: impl IntoIterator<Item = (SymbolId, SymbolId)>) -> Self {
        let mut entries: Vec<GlobalEntry> = symbols
            .into_iter()
            .map(|(file_symbol, local_symbol)| GlobalEntry::new(file_symbol, local_symbol))
            .collect();
        entries.sort_by_key(|entry| entry.file_symbol);
        entries.dedup_by_key(|entry| entry.file_symbol);
        Self { entries }
    }

    fn entry(&self, file_symbol: SymbolId) -> Option<&GlobalEntry> {
        let index = self
            .entries
            .binary_search_by_key(&file_symbol, |entry| entry.file_symbol)
            .ok()?;
        self.entries.get(index)
    }

    /// An unconditional write replaces both the actual bindings and the
    /// fallback. Returns `false` if `file_symbol` has no entry.
    pub(crate) fn record_definition(
        &mut self,
        file_symbol: SymbolId,
        def_id: DefinitionId,
        write: Write,
    ) -> bool {
        let Ok(index) = self
            .entries
            .binary_search_by_key(&file_symbol, |entry| entry.file_symbol)
        else {
            return false;
        };
        let Write::Immediate(coverage) = write else {
            return true;
        };
        self.entries[index].update_both(|bindings| bindings.record_write(def_id, coverage));
        true
    }

    /// Apply `project` to the actual bindings and to the fallback of
    /// `file_symbol` separately, as writes recorded here would change both.
    /// `project` returns `None` to leave a binding as it is. A helper call
    /// sets the view's flow after it this way (see [`super::WriteOrigins`]).
    pub(crate) fn project_entry(
        &mut self,
        file_symbol: SymbolId,
        project: impl Fn(&Bindings) -> Option<Bindings>,
    ) {
        let Ok(index) = self
            .entries
            .binary_search_by_key(&file_symbol, |entry| entry.file_symbol)
        else {
            stdext::debug_panic!("A global view has no entry for {file_symbol:?}");
            return;
        };
        self.entries[index].update_both(|bindings| {
            if let Some(projected) = project(bindings) {
                *bindings = projected;
            }
        });
    }

    /// The bindings a lookup takes from this view: the fallback for a value
    /// read in the body or one of its eager blocks, otherwise the actual
    /// bindings.
    pub(crate) fn bindings(&self, file_symbol: SymbolId, value_read: bool) -> Option<&Bindings> {
        let entry = self.entry(file_symbol)?;
        Some(if value_read {
            entry.fallback()
        } else {
            &entry.actual
        })
    }

    /// A copy for a flow snapshot, recording for each name whether `body`,
    /// the body's builder, binds it on every path reaching this point.
    pub(crate) fn snapshot(&self, body: &UseDefMapBuilder) -> Self {
        let mut view = self.clone();
        for entry in &mut view.entries {
            entry.local_bound = body
                .symbol_states
                .get(entry.local_symbol)
                .is_some_and(|bindings| !bindings.may_be_unbound());
        }
        view
    }

    /// Join another path's view at a branch or loop join. Both views
    /// belong to the same body, so both hold the entries that `new()` made
    /// for it, in the same order: a write only changes an entry.
    pub(crate) fn join(&mut self, other: Self) {
        stdext::soft_assert!(self.entries.len() == other.entries.len());
        for (entry, other) in self.entries.iter_mut().zip(other.entries) {
            stdext::soft_assert!(entry.file_symbol == other.file_symbol);
            entry.join(other);
        }
    }
}

/// The global-view snapshots taken for lookups that reach the file scope
/// from a body with a [`GlobalView`], and the file scope's enclosing
/// snapshots they overlay.
#[derive(Debug, Default)]
pub(crate) struct GlobalProjections {
    snapshots: Vec<GlobalSnapshot>,
    /// Snapshots of an outer body's view, taken where a nested lazy body is
    /// defined. Later writes in the outer body may run before the nested
    /// body does, so each one is added (see [`Self::notify()`]).
    watchers: FxHashMap<(ScopeId, SymbolId), SmallVec<[usize; 1]>>,
    /// Each target in the file scope's builder with the snapshots of the
    /// views overlaying it, innermost body first.
    targets: Vec<(EnclosingSnapshotId, SmallVec<[usize; 1]>)>,
}

#[derive(Debug)]
struct GlobalSnapshot {
    body: ScopeId,
    file_symbol: SymbolId,
    value_read: bool,
    /// Whether `body` encloses the lookup's own lazy body. Its imports add
    /// to the script's bindings rather than replacing them because the
    /// nested body may run after later writes in the script.
    outer: bool,
    bindings: Bindings,
}

/// Where a loop body starts in the view of the body that contains it, for
/// [`GlobalProjections::finish_loop()`].
#[derive(Debug)]
pub(crate) struct GlobalLoopEntry {
    body: ScopeId,
    view: GlobalView,
    first_snapshot: usize,
}

impl GlobalProjections {
    /// Snapshot `body`'s global bindings for a lookup. Set `outer` for an
    /// enclosing body whose later writes may precede the lookup.
    pub(crate) fn snapshot(
        &mut self,
        body: ScopeId,
        view: &GlobalView,
        file_symbol: SymbolId,
        value_read: bool,
        outer: bool,
    ) -> Option<usize> {
        let bindings = view.bindings(file_symbol, value_read)?.clone();
        let id = self.snapshots.len();
        self.snapshots.push(GlobalSnapshot {
            body,
            file_symbol,
            value_read,
            outer,
            bindings,
        });
        if outer {
            self.watchers
                .entry((body, file_symbol))
                .or_default()
                .push(id);
        }
        Some(id)
    }

    pub(crate) fn add_target(&mut self, target: EnclosingSnapshotId, layers: SmallVec<[usize; 1]>) {
        self.targets.push((target, layers));
    }

    /// Add a write of `file_symbol` in `body` to the snapshots of `body`'s
    /// view that nested lazy bodies took earlier.
    pub(crate) fn notify(&mut self, body: ScopeId, file_symbol: SymbolId, def_id: DefinitionId) {
        let Some(ids) = self.watchers.get(&(body, file_symbol)) else {
            return;
        };
        for &id in ids {
            self.snapshots[id].bindings.add_definition(def_id);
        }
    }

    pub(crate) fn enter_loop(&self, body: ScopeId, view: &GlobalView) -> GlobalLoopEntry {
        GlobalLoopEntry {
            body,
            view: view.clone(),
            first_snapshot: self.snapshots.len(),
        }
    }

    /// A write that reaches the back edge can precede a read or exit on
    /// the next iteration. Add those writes from `header` only to snapshots
    /// and exit views that still depend on the loop entry, as
    /// [`UseDefMapBuilder::finish_loop_defs()`] does for a scope's own flow.
    pub(crate) fn finish_loop(
        &mut self,
        entry: &GlobalLoopEntry,
        header: &GlobalView,
        exits: &mut [&mut GlobalView],
    ) {
        for pre in &entry.view.entries {
            let Some(post) = header.entry(pre.file_symbol) else {
                continue;
            };
            let actual_carry = LoopCarry::new(pre.actual.definitions(), post.actual.definitions());
            let fallback_carry =
                LoopCarry::new(pre.fallback().definitions(), post.fallback().definitions());
            if actual_carry.is_none() && fallback_carry.is_none() {
                continue;
            }

            for exit in exits.iter_mut() {
                let Ok(index) = exit
                    .entries
                    .binary_search_by_key(&pre.file_symbol, |entry| entry.file_symbol)
                else {
                    continue;
                };
                exit.entries[index].carry(actual_carry.as_ref(), fallback_carry.as_ref());
            }

            for snapshot in &mut self.snapshots[entry.first_snapshot..] {
                if snapshot.body != entry.body || snapshot.file_symbol != pre.file_symbol {
                    continue;
                }
                let carry = if snapshot.value_read {
                    &fallback_carry
                } else {
                    &actual_carry
                };
                if let Some(carry) = carry {
                    carry.apply(&mut snapshot.bindings);
                }
            }
        }
    }

    /// Apply views outermost first. Outer views add alternatives. Only the
    /// lookup's own body can replace ordered definitions, and only if it
    /// writes the name on every path reaching that lookup in the global
    /// frame (see [`UseDefMapBuilder::overlay_snapshot()`]). Wait until the
    /// walk finishes so all snapshots and targets include later writes.
    pub(crate) fn apply(self, file: &mut UseDefMapBuilder) {
        for (target, layers) in self.targets {
            for &id in layers.iter().rev() {
                let snapshot = &self.snapshots[id];
                file.overlay_snapshot(
                    target,
                    snapshot.file_symbol,
                    &snapshot.bindings,
                    !snapshot.outer,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use oak_index_vec::Idx;

    use super::Bindings;
    use super::GlobalProjections;
    use super::GlobalView;
    use crate::semantic_index::DefinitionId;
    use crate::semantic_index::PathCoverage;
    use crate::semantic_index::ScopeId;
    use crate::semantic_index::SymbolId;
    use crate::use_def_map::UseDefMapBuilder;
    use crate::use_def_map::Write;
    use crate::use_def_map::WriteTiming;

    const FULL: Write = Write::Immediate(Some(PathCoverage::Full));

    fn symbol() -> SymbolId {
        SymbolId::new(0)
    }

    fn write(view: &mut GlobalView, id: usize) {
        assert!(view.record_definition(symbol(), DefinitionId::new(id), FULL));
    }

    fn path(view: &GlobalView, local_bound: bool) -> GlobalView {
        let mut body = UseDefMapBuilder::new();
        body.ensure_symbol(symbol());
        if local_bound {
            body.record_definition(symbol(), DefinitionId::new(0), FULL, WriteTiming::Ordered);
        }
        view.snapshot(&body)
    }

    /// A local binding hides global definition `1` from a value read.
    /// Only the path with global definition `2` has no local binding.
    fn split_view() -> GlobalView {
        let mut bound = GlobalView::new([(symbol(), symbol())]);
        let mut unbound = bound.clone();
        write(&mut bound, 1);
        write(&mut unbound, 2);
        let mut view = path(&bound, true);
        view.join(path(&unbound, false));
        view
    }

    fn ids(bindings: &Bindings) -> Vec<usize> {
        assert!(!bindings.may_be_unbound());
        bindings.definitions().iter().map(|id| id.index()).collect()
    }

    /// What a bare call sees, then what a value read sees.
    fn answers(view: &GlobalView) -> [Vec<usize>; 2] {
        [false, true].map(|value_read| ids(view.bindings(symbol(), value_read).unwrap()))
    }

    #[test]
    fn test_a_write_on_every_path_replaces_the_fallback_too() {
        let mut view = split_view();
        assert_eq!(answers(&view), [vec![1, 2], vec![2]]);
        write(&mut view, 3);
        assert_eq!(answers(&view), [[3], [3]]);
    }

    /// Lookup results can't reveal a redundant copy of the fallback, but
    /// every snapshot of the view would copy it too.
    #[test]
    fn test_a_fallback_equal_to_the_actual_bindings_is_not_stored() {
        let stored = |view: &GlobalView| view.entries[0].separate_fallback.is_some();
        let mut view = split_view();
        assert!(stored(&view));
        write(&mut view, 3);
        assert!(!stored(&view));

        let mut joined = path(&view, false);
        write(&mut view, 4);
        joined.join(path(&view, false));
        assert_eq!(answers(&joined), [[3, 4], [3, 4]]);
        assert!(!stored(&joined));
    }

    /// A bare call can skip a local binding, so both global definitions `4`
    /// and `5` can reach the next iteration. A value read sees only `5` of
    /// the two because the path that writes `4` binds the name locally.
    ///
    /// In `replaced`, `3` replaces both definitions. In `joined`, the only
    /// path that preserves them binds the name locally, so a bare call can
    /// still see both, but a value read sees only `3` in the global frame.
    #[test]
    fn test_a_loop_carries_to_the_actual_bindings_and_the_fallback_separately() {
        let body = ScopeId::new(1);
        let entry_view = split_view();
        let mut replaced = entry_view.clone();
        write(&mut replaced, 3);
        let mut joined = path(&entry_view, true);
        joined.join(path(&replaced, false));
        let mut hidden = joined.clone();
        write(&mut hidden, 4);
        let mut visible = joined.clone();
        write(&mut visible, 5);
        let mut header = path(&hidden, true);
        header.join(path(&visible, false));

        let mut projections = GlobalProjections::default();
        let entry = projections.enter_loop(body, &entry_view);
        let mut exits = [entry_view, replaced, joined];
        for view in &exits {
            for value_read in [false, true] {
                projections.snapshot(body, view, symbol(), value_read, false);
            }
        }
        let [first, second, third] = &mut exits;
        projections.finish_loop(&entry, &header, &mut [first, second, third]);

        let expected = [[vec![1, 2, 4, 5], vec![2, 5]], [vec![3], vec![3]], [
            vec![1, 2, 3, 4, 5],
            vec![3],
        ]];
        assert_eq!(exits.each_ref().map(answers), expected);
        let snapshots: Vec<Vec<usize>> = projections
            .snapshots
            .iter()
            .map(|snapshot| ids(&snapshot.bindings))
            .collect();
        assert_eq!(snapshots, expected.concat());
    }
}
