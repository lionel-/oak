//! What a file's `source()` calls give the files they source.

use std::iter;

use oak_index_vec::Idx;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::source_operation::SelectedNode;
use rustc_hash::FxHashMap;

use super::AttachView;
use super::CollationView;
use super::LazySourceCalls;
use super::OwnAttaches;
use super::SourceCallView;
use crate::Db;
use crate::File;

/// What `file`'s `source()` calls give the files they source, in either
/// collation view, read through [`File::sourcing_edge_to()`].
///
/// Holds no offsets: call ranks, file identities, attach names and relative
/// order only. An edit that keeps these, such as a comment above a call or a
/// change inside a function body that attaches nothing, leaves the value
/// equal, so the inherited layers built from it don't rerun. The bindings at
/// each call are not here: they stay behind [`File::binding_at_source_call()`]
/// and [`File::listing_at_source_calls()`].
#[derive(Debug, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct SourcingEdges {
    file: File,
    /// The file's `library()` and `require()` names in runtime order.
    /// Names rather than packages, so that an attach that doesn't resolve
    /// still counts in the walks that lower them.
    attaches: Vec<AttachOccurrence>,
    /// The attaches [`AttachView::Eof`] sees.
    at_end_of_file: AttachSet,
    /// Calls share prefixes of these chains. Each call stores only the
    /// [`SelectedNode`] at the end of its chain.
    selected: Vec<SelectedLink>,
    has_dropped: bool,
    /// Each eager `source()` call with a resolved workspace target, in call
    /// order. Lazy calls are only a flag in [`TargetCalls`].
    calls: Vec<SourceCall>,
    /// For each target, the calls that source it. Read by key only, so the
    /// map's iteration order reaches no result.
    by_target: FxHashMap<File, TargetCalls>,
}

#[derive(Debug, PartialEq, Eq)]
struct AttachOccurrence {
    name: String,
    in_body: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct AttachIndex(usize);

/// Ascending, so iterating gives runtime order.
#[derive(Debug, PartialEq, Eq)]
struct AttachSet(Vec<AttachIndex>);

#[derive(Debug, PartialEq, Eq)]
struct SelectedLink {
    attach: AttachIndex,
    parent: Option<SelectedNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CallIndex(usize);

/// An eager call: one outside every lazy scope, which runs while the file
/// loads. "Eager" is about the scope the call sits in, in the sense of
/// `SemanticIndex::scope_is_eager()`. It is not the collation view, which
/// [`CollationView::Eager`] names on another axis. A call in a lazy scope,
/// such as a function body, may run at any time or never.
#[derive(Debug, PartialEq, Eq)]
struct SourceCall {
    /// The call's place among the load-time calls whose bindings the index
    /// records. Every eager call has one.
    rank: SourceRank,
    direct: bool,
    /// The last link in [`SourcingEdges::selected`] for the packages that
    /// reach this call on every path.
    sees: Option<SelectedNode>,
    /// The call's resolved workspace targets in load order: one for
    /// `source()`, the directory's files for `sourceDir()`.
    targets: Vec<File>,
}

#[derive(Debug, PartialEq, Eq)]
struct PinnedEntry {
    call: CallIndex,
    /// The target's first position in the call's `targets`.
    position: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TargetCalls {
    /// Eager calls only, in call order, one entry per call.
    eager: Vec<PinnedEntry>,
    /// A lazy call sources the target.
    lazy: bool,
}

#[salsa::tracked]
impl File {
    /// See [`SourcingEdges`].
    ///
    /// Reads only this file's semantic index and [`File::source_sites()`].
    /// No cycle handler: building a semantic index never reads inherited
    /// layers, which supply caller views to finished lookups.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn sourcing_edges(self, db: &dyn Db) -> SourcingEdges {
        let index = self.semantic_index(db);

        // Keep ascending slot order for the binary search below. This is
        // the walk's evaluation order, not search path lookup order.
        let occurrences: Vec<_> = if index.has_attaches() {
            index
                .attach_calls()
                .filter_map(|(slot, call)| match call.kind() {
                    SemanticCallKind::Attach { package, region } => {
                        Some((slot, call, package, region))
                    },
                    SemanticCallKind::Source { .. } => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        let attach_set = |view: AttachView| {
            let indices = occurrences
                .iter()
                .enumerate()
                .filter(|(_, (_, call, _, region))| view.sees(index, call, region))
                .map(|(position, _)| AttachIndex(position))
                .collect();
            AttachSet(indices)
        };
        let at_end_of_file = attach_set(AttachView::Eof);
        let has_dropped = occurrences.iter().any(|(_, call, _, region)| {
            index.scope_is_eager(call.scope()) && !index.attach_is_certain(call.scope(), region)
        });
        // Calls and parent links keep their original `SelectedNode` IDs,
        // so positions must stay aligned with those IDs. Each link must
        // name an `Attach` slot in this file's semantic index.
        let selected = index
            .selected_links()
            .map(|(_, link)| {
                let position =
                    match occurrences.binary_search_by_key(&link.slot, |(slot, ..)| *slot) {
                        Ok(position) => position,
                        Err(_) => panic!("Selected slot {} is not an attach", link.slot),
                    };
                SelectedLink {
                    attach: AttachIndex(position),
                    parent: link.parent,
                }
            })
            .collect();
        let mut calls: Vec<SourceCall> = Vec::new();
        let mut by_target: FxHashMap<File, TargetCalls> = FxHashMap::default();
        // One operation's sites are consecutive, so only the current rank
        // can repeat. Calls in lazy scopes can run at any time and have no rank.
        let mut current: Option<(SourceRank, CallIndex)> = None;
        for site in self.source_sites(db) {
            let Some(target) = site.target() else {
                continue;
            };
            let entry = by_target.entry(target).or_default();
            let Some(operation) = site.operation() else {
                entry.lazy = true;
                continue;
            };
            let call_index = match current {
                Some((rank, call_index)) if rank == operation.rank => call_index,
                _ => {
                    let rank = operation.rank;
                    calls.push(SourceCall {
                        rank,
                        direct: index.direct_source(rank),
                        sees: index
                            .source_selection(rank)
                            .and_then(|selection| selection.selected()),
                        targets: Vec::new(),
                    });
                    let call_index = CallIndex(calls.len() - 1);
                    current = Some((rank, call_index));
                    call_index
                },
            };
            let call = &mut calls[call_index.0];
            let position = call.targets.len();
            call.targets.push(target);
            // Only the target's first position in the call's group counts.
            if entry.eager.last().map(|pinned| pinned.call) != Some(call_index) {
                entry.eager.push(PinnedEntry {
                    call: call_index,
                    position,
                });
            }
        }

        let attaches = occurrences
            .iter()
            .map(|(_, call, package, _)| AttachOccurrence {
                name: (*package).clone(),
                in_body: !index.scope_is_eager(call.scope()),
            })
            .collect();

        SourcingEdges {
            file: self,
            attaches,
            at_end_of_file,
            selected,
            has_dropped,
            calls,
            by_target,
        }
    }
}

impl File {
    /// What `self` gives `target`, which it sources, in `view`. A target
    /// `self` doesn't source gets an edge with no calls, which lowers to the
    /// whole file.
    pub(crate) fn sourcing_edge_to<'db>(
        self,
        db: &'db dyn Db,
        target: File,
        view: CollationView,
    ) -> SourcingEdge<'db> {
        let edges = self.sourcing_edges(db);
        SourcingEdge {
            edges,
            view,
            calls: edges.by_target.get(&target),
        }
    }
}

/// What one file gives one target it sources, in one collation view.
pub(crate) struct SourcingEdge<'a> {
    edges: &'a SourcingEdges,
    view: CollationView,
    calls: Option<&'a TargetCalls>,
}

impl<'a> SourcingEdge<'a> {
    pub(super) fn needs_replay(&self) -> bool {
        self.edges.has_dropped
    }

    pub(super) fn first_rank(&self) -> Option<SourceRank> {
        let first = self.calls?.eager.first()?;
        Some(self.edges.call(first.call).rank)
    }

    /// Every eager call of the target together. `None` in the deferred view,
    /// which reads the end-of-file state, or when no eager call sources the
    /// target.
    pub(crate) fn all_pinned(&self) -> Option<PinnedCalls<'a>> {
        let (first, rest) = self.eager_entries().split_first()?;
        Some(PinnedCalls {
            edges: self.edges,
            first,
            rest,
        })
    }

    /// Each eager call of the target alone, in call order. Empty in the
    /// deferred view.
    pub(crate) fn each_pinned(&self) -> impl Iterator<Item = PinnedCalls<'a>> + use<'a> {
        let edges = self.edges;
        self.eager_entries().iter().map(move |first| PinnedCalls {
            edges,
            first,
            rest: &[],
        })
    }

    /// Whether a call in a lazy scope sources the target. Always false in the
    /// deferred view.
    pub(crate) fn has_lazy_call(&self) -> bool {
        self.view == CollationView::Eager && self.calls.is_some_and(|calls| calls.lazy)
    }

    /// The contribution that no pinned call stands for: the whole file in
    /// the eager view, the end-of-file state in the deferred view.
    pub(crate) fn unpinned(&self) -> Unpinned<'a> {
        match self.view {
            CollationView::Eager => Unpinned::WholeFile(self.edges),
            CollationView::Deferred => Unpinned::EndOfFile(self.edges),
        }
    }

    fn eager_entries(&self) -> &'a [PinnedEntry] {
        match (self.view, self.calls) {
            (CollationView::Eager, Some(calls)) => &calls.eager,
            _ => &[],
        }
    }
}

/// A non-empty set of one target's eager calls on one edge. Its earlier
/// targets, call view and attaches are all for the same set.
pub(crate) struct PinnedCalls<'a> {
    edges: &'a SourcingEdges,
    first: &'a PinnedEntry,
    rest: &'a [PinnedEntry],
}

impl<'a> PinnedCalls<'a> {
    pub(super) fn first_rank(&self) -> SourceRank {
        self.edges.call(self.first.call).rank
    }

    /// The calls in call order.
    fn entries(&self) -> impl DoubleEndedIterator<Item = &'a PinnedEntry> + use<'a> {
        iter::once(self.first).chain(self.rest)
    }

    /// The files these calls load before the target, in reverse load order:
    /// the latest call first, and within a call's group (`sourceDir()`) the
    /// targets ahead of this one, nearest first, each file once.
    pub(crate) fn loaded_before(&self) -> Vec<File> {
        let mut loaded = Vec::new();
        for entry in self.entries().rev() {
            let targets = &self.edges.call(entry.call).targets;
            for &target in targets[..entry.position].iter().rev() {
                if !loaded.contains(&target) {
                    loaded.push(target);
                }
            }
        }
        loaded
    }

    /// The file's bindings at these calls.
    pub(crate) fn call_view(&self) -> SourceCallView {
        let rank = |entry: &PinnedEntry| self.edges.call(entry.call).rank;
        SourceCallView::at_calls(
            self.edges.file,
            rank(self.first),
            self.rest.iter().map(rank),
        )
    }

    /// The file's attaches visible at any of these calls.
    pub(crate) fn attaches(&self) -> OwnAttaches<'a> {
        let mut indices: Vec<AttachIndex> = self
            .entries()
            .flat_map(|entry| self.edges.selected_since(self.edges.call(entry.call).sees))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        self.edges.own_attaches(indices)
    }
}

/// The contribution of a sourcing file that no pinned call stands for.
pub(crate) enum Unpinned<'a> {
    /// The whole file, for the eager view of a target sourced from a lazy
    /// scope or from no recorded eager call. A lazy call may run after any
    /// attach and before any definition.
    WholeFile(&'a SourcingEdges),
    /// The file's end-of-file state, for the deferred view.
    EndOfFile(&'a SourcingEdges),
}

impl<'a> Unpinned<'a> {
    /// Every attach for the whole file ([`AttachView::Anywhere`]), the
    /// unconditional eager ones at end of file ([`AttachView::Eof`]).
    pub(crate) fn attaches(&self) -> OwnAttaches<'a> {
        match *self {
            Unpinned::WholeFile(edges) => {
                edges.own_attaches((0..edges.attaches.len()).map(AttachIndex))
            },
            Unpinned::EndOfFile(edges) => {
                edges.own_attaches(edges.at_end_of_file.0.iter().copied())
            },
        }
    }
}

impl SourcingEdges {
    /// Classify only the entries grouped under this target. The per-child
    /// query backdates when another target's calls or attaches change.
    pub(super) fn lazy_calls(&self, child: File) -> LazySourceCalls {
        let Some(calls) = self.by_target.get(&child) else {
            return LazySourceCalls::EndOfFile;
        };
        let mut direct = calls.eager.iter().filter_map(|entry| {
            let call = self.call(entry.call);
            call.direct.then_some(call.rank)
        });
        let Some(first) = direct.next() else {
            return LazySourceCalls::EndOfFile;
        };
        let view = SourceCallView::at_calls(self.file, first, direct);
        if calls.lazy || view.ranks().count() != calls.eager.len() {
            LazySourceCalls::Both(view)
        } else {
            LazySourceCalls::Direct(view)
        }
    }

    pub(super) fn has_attaches(&self) -> bool {
        !self.attaches.is_empty()
    }
    fn call(&self, call: CallIndex) -> &SourceCall {
        &self.calls[call.0]
    }

    /// The selected attaches of the chain ending at `head`, latest first.
    fn selected_since(
        &self,
        head: Option<SelectedNode>,
    ) -> impl Iterator<Item = AttachIndex> + use<'_> {
        iter::successors(head, |node| self.selected[node.index()].parent)
            .map(|node| self.selected[node.index()].attach)
    }

    /// The attaches at `indices`, which ascend, as the names
    /// [`OwnAttaches`] walks.
    fn own_attaches(&self, indices: impl IntoIterator<Item = AttachIndex>) -> OwnAttaches<'_> {
        let mut top_level = Vec::new();
        let mut in_bodies = Vec::new();
        for AttachIndex(index) in indices {
            let occurrence = &self.attaches[index];
            match occurrence.in_body {
                false => top_level.push(occurrence.name.as_str()),
                true => in_bodies.push(occurrence.name.as_str()),
            }
        }
        OwnAttaches::new(self.file, top_level, in_bodies)
    }
}
