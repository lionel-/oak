//! Package attaches that reach each load-time `source()` operation.
//!
//! The scan chooses an order for packages attached on every path and tracks
//! possible attaches separately. Both refer to `Attach` slots in the index.
//! A dynamic candidate with no emitted slot contributes no entry here.
//!
//! The scan records the selection after the arguments, excluding imports and
//! attaches from the sourced files. The selection is keyed by the operation's
//! rank, not the call's offset: the head of `source(...)` is an ordinary
//! lookup, made before the arguments run, with its own reaching candidates.

use oak_index_vec::define_index;
use oak_index_vec::IndexVec;
use rustc_hash::FxHashMap;

use crate::semantic_index::SourceRank;

// Index of a `SelectedLink` shared by operations in one file.
define_index!(SelectedNode);

/// One selected attach. Its `parent` is the preceding attach in the scan's
/// chosen order. Operations with a common prefix share its links rather
/// than storing a copy for each `source()` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedLink {
    /// The slot of the occurrence's `Attach` call in
    /// [`SemanticIndex::semantic_calls()`](crate::semantic_index::SemanticIndex::semantic_calls).
    pub slot: usize,
    pub parent: Option<SelectedNode>,
}

/// The operation's rank and the target's zero-based position in load order.
/// All targets of one `sourceDir()` call share a rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceOperationLink {
    pub rank: SourceRank,
    pub position: usize,
}

/// The inputs of every load-time `source()` operation, by rank.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceOperations {
    links: IndexVec<SelectedNode, SelectedLink>,
    /// One sorted slot list per shared, nonempty possible set.
    possible: Vec<Box<[usize]>>,
    operations: IndexVec<SourceRank, OperationEntry>,
    #[cfg(feature = "testing")]
    construction: SelectionCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OperationEntry {
    first_source_slot: usize,
    selected: Option<SelectedNode>,
    possible: Option<usize>,
}

/// Counts selected links and possible entries, counting shared storage
/// once rather than once per operation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SelectionCounts {
    pub selected: usize,
    pub possible: usize,
}

impl SourceOperations {
    pub(crate) fn builder() -> SourceOperationsBuilder {
        SourceOperationsBuilder::default()
    }

    pub(crate) fn selection(&self, rank: SourceRank) -> Option<SourceSelection<'_>> {
        let entry = *self.operations.get(rank)?;
        Some(SourceSelection {
            operations: self,
            entry,
        })
    }

    pub(crate) fn links(&self) -> &IndexVec<SelectedNode, SelectedLink> {
        &self.links
    }

    pub(crate) fn has_possible(&self) -> bool {
        !self.possible.is_empty()
    }

    #[cfg(feature = "testing")]
    pub(crate) fn construction_counts(&self) -> SelectionCounts {
        self.construction
    }

    #[cfg(feature = "testing")]
    pub(crate) fn published_counts(&self) -> SelectionCounts {
        SelectionCounts {
            selected: self.links.len(),
            possible: self.possible.iter().map(|set| set.len()).sum(),
        }
    }
}

/// Selected and possible attaches at one load-time `source()` operation.
#[derive(Clone, Copy)]
pub struct SourceSelection<'a> {
    operations: &'a SourceOperations,
    entry: OperationEntry,
}

impl<'a> SourceSelection<'a> {
    /// The slot of the operation's first `Source` call. All selected and
    /// possible attaches have earlier slots. The remaining targets and all
    /// attaches forwarded by any target have later slots.
    pub fn first_source_slot(&self) -> usize {
        self.entry.first_source_slot
    }

    /// The last selected occurrence, whose chain of links holds the rest.
    pub fn selected(&self) -> Option<SelectedNode> {
        self.entry.selected
    }

    /// Selected slots, latest in flow order first.
    pub fn selected_slots(&self) -> impl Iterator<Item = usize> + 'a {
        let links = &self.operations.links;
        std::iter::successors(self.entry.selected, move |&node| links[node].parent)
            .map(move |node| links[node].slot)
    }

    /// Slots of occurrences that may have attached on some path to the
    /// operation, ascending. Can include selected slots.
    pub fn possible_slots(&self) -> &'a [usize] {
        self.entry
            .possible
            .map_or(&[][..], |set| &self.operations.possible[set])
    }

    /// Each selected or possible slot once, in ascending order. The flag is
    /// `true` for selected slots, even if they are also possible.
    pub fn occurrences(&self) -> Vec<(usize, bool)> {
        let mut occurrences: Vec<_> = self.selected_slots().map(|slot| (slot, true)).collect();
        occurrences.extend(self.possible_slots().iter().map(|&slot| (slot, false)));
        // `dedup_by_key()` keeps the first entry, so `true` must sort first.
        occurrences.sort_unstable_by_key(|&(slot, selected)| (slot, !selected));
        occurrences.dedup_by_key(|(slot, _)| *slot);
        occurrences
    }
}

/// Publishes the scan's selections once the walk has emitted every slot.
#[derive(Default)]
pub(crate) struct SourceOperationsBuilder {
    operations: SourceOperations,
    /// Published node of each scan node that a selection reaches.
    published: FxHashMap<u32, SelectedNode>,
    possible_by_set: FxHashMap<usize, usize>,
}

impl SourceOperationsBuilder {
    /// Publish the chain ending at `head`, reusing any published prefix.
    /// `node()` returns a scan node's `Attach` slot and parent. Each new
    /// link needs its parent's published ID, so publication starts with
    /// the oldest unpublished link.
    pub(crate) fn publish_chain(
        &mut self,
        head: Option<u32>,
        node: impl Fn(u32) -> (usize, Option<u32>),
    ) -> Option<SelectedNode> {
        let mut pending = Vec::new();
        let mut cursor = head;
        let mut base = None;
        while let Some(id) = cursor {
            if let Some(&published) = self.published.get(&id) {
                base = Some(published);
                break;
            }
            pending.push(id);
            cursor = node(id).1;
        }
        for id in pending.into_iter().rev() {
            let (slot, _) = node(id);
            let published = self
                .operations
                .links
                .push(SelectedLink { slot, parent: base });
            self.published.insert(id, published);
            base = Some(published);
        }
        base
    }

    /// Operations with the same `key` share one slot list. A set with no
    /// emitted slots has no entry in the index.
    pub(crate) fn publish_possible(
        &mut self,
        key: usize,
        slots: impl FnOnce() -> Vec<usize>,
    ) -> Option<usize> {
        if let Some(&set) = self.possible_by_set.get(&key) {
            return Some(set);
        }
        let mut slots = slots();
        if slots.is_empty() {
            return None;
        }
        slots.sort_unstable();
        slots.dedup();
        let set = self.operations.possible.len();
        self.operations.possible.push(slots.into_boxed_slice());
        self.possible_by_set.insert(key, set);
        Some(set)
    }

    pub(crate) fn push(
        &mut self,
        first_source_slot: usize,
        selected: Option<SelectedNode>,
        possible: Option<usize>,
    ) -> SourceRank {
        self.operations.operations.push(OperationEntry {
            first_source_slot,
            selected,
            possible,
        })
    }

    #[cfg(feature = "testing")]
    pub(crate) fn set_construction_counts(&mut self, counts: SelectionCounts) {
        self.operations.construction = counts;
    }

    pub(crate) fn finish(self) -> SourceOperations {
        self.operations
    }
}
