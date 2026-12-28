//! Package lookup at direct joins. Preserve the scanner's one indexing
//! order, and keep may-sites separately from evidence for a different winner.

use std::ops::Range;
use std::sync::Arc;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use rustc_hash::FxHashSet;

use super::scan::FlowState;
use crate::name_set::NameSet;
use crate::semantic_index::AttachCandidates;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachSite;
use crate::semantic_index::UseKind;

pub(super) type PossibleAttaches = Arc<FxHashSet<AttachSite>>;

#[derive(Clone, Default)]
pub(super) struct FlowAttaches {
    // Parallel so the imports resolver can borrow the chosen package order.
    packages: Vec<String>,
    chosen: Vec<Chosen>,
    possible: PossibleAttaches,
    // The possible sites at entry to this scan unit. Only sites added
    // since then belong to this unit for diagnostic purposes.
    inherited: Option<PossibleAttaches>,
    arms: Vec<Arc<DirectArm>>,
    // An intersection need not be either arm's order. It can still index a
    // call, but cannot be used as the known prefix of a new witness.
    chosen_unwitnessed: bool,
}

/// One entry in the chosen package order. Its `node` in [`ChosenChains`]
/// links back to the preceding entry.
#[derive(Clone, Copy)]
struct Chosen {
    range: TextRange,
    occurrence: AttachOccurrence,
    node: u32,
}

/// Truncating a chosen order leaves its links intact so earlier `source()`
/// calls keep their selections. At a join, the scan reuses the common
/// prefix and adds links only for entries it keeps beyond that prefix.
#[derive(Default)]
pub(super) struct ChosenChains {
    links: Vec<(AttachOccurrence, Option<u32>)>,
}

impl ChosenChains {
    fn push(&mut self, occurrence: AttachOccurrence, parent: Option<u32>) -> u32 {
        let node = self.links.len() as u32;
        self.links.push((occurrence, parent));
        node
    }

    pub(super) fn link(&self, node: u32) -> (AttachOccurrence, Option<u32>) {
        self.links[node as usize]
    }

    #[cfg(feature = "testing")]
    pub(super) fn len(&self) -> usize {
        self.links.len()
    }
}

/// The attaches reaching a `source()` operation. Until the walk assigns a
/// rank, the scan keeps this input in the call's `CallRecord` or, for a call
/// in a helper evaluation, in its `HelperEffect::Source`.
#[derive(Default)]
pub(super) struct OperationInput {
    /// The last entry of the chosen order, in [`ChosenChains`].
    pub(super) selected: Option<u32>,
    pub(super) possible: Option<PossibleAttaches>,
}

/// The end of a chosen order: its length and its last link. A later
/// order extends it if it has the same entry at that position, since a
/// link identifies its whole chain.
pub(super) struct ChainEnd {
    pub(super) len: usize,
    node: Option<u32>,
}

/// See [`FlowAttaches::changed_since()`].
pub(super) struct AttachViewChange {
    pub(super) chosen: bool,
    pub(super) possible: bool,
}

/// A child can append packages but cannot change the parent's prefix.
/// Save the rest of the flow state, not a copy of the package order.
pub(super) struct LazyParent {
    len: usize,
    possible: PossibleAttaches,
    inherited: Option<PossibleAttaches>,
    arms: Vec<Arc<DirectArm>>,
    chosen_unwitnessed: bool,
}

/// One direct predecessor as a replacement in the chosen order. Later
/// straight-line attaches apply to both, at the end. Never combine arm choices.
#[derive(Clone)]
struct DirectArm {
    replaced: Range<usize>,
    sites: Vec<AttachSite>,
    bindings: NameSet,
    competitors: NameSet,
}

impl FlowAttaches {
    /// A possible attach in the parent can mask a callee in the body, but
    /// the parent's branches don't tell us when the body runs. Only joins
    /// in the body itself can witness a different lookup order there.
    /// An unwitnessed parent order still cannot prove a winner in the body.
    #[must_use]
    pub(super) fn enter_lazy(&mut self) -> LazyParent {
        LazyParent {
            len: self.len(),
            possible: Arc::clone(&self.possible),
            inherited: self.inherited.take(),
            arms: std::mem::take(&mut self.arms),
            chosen_unwitnessed: self.chosen_unwitnessed,
        }
    }

    /// Return the hook's final masks only if they can add to the owner's.
    /// A site inherited at registration may have left the owner's flow.
    pub(super) fn changed_masks(&self, parent: &LazyParent) -> Option<&PossibleAttaches> {
        (!self.possible.is_empty() && !Arc::ptr_eq(&self.possible, &parent.possible))
            .then_some(&self.possible)
    }

    pub(super) fn inherit_on_entry(&mut self, possible: Option<&PossibleAttaches>) {
        if let Some(possible) = possible {
            self.inherit_possible(possible);
        }
        self.inherited = self.possible();
    }

    pub(super) fn leave_lazy(&mut self, parent: LazyParent) {
        stdext::soft_assert!(self.len() >= parent.len);
        self.packages.truncate(parent.len);
        self.chosen.truncate(parent.len);
        self.possible = parent.possible;
        self.inherited = parent.inherited;
        self.arms = parent.arms;
        self.chosen_unwitnessed = parent.chosen_unwitnessed;
    }

    pub(super) fn packages(&self) -> &[String] {
        &self.packages
    }

    pub(super) fn packages_since(
        &self,
        mark: usize,
    ) -> impl Iterator<Item = (&String, AttachOccurrence)> {
        self.packages
            .iter()
            .zip(self.chosen.iter().map(|chosen| chosen.occurrence))
            .skip(mark)
    }

    pub(super) fn len(&self) -> usize {
        self.packages.len()
    }

    pub(super) fn chain_end(&self) -> ChainEnd {
        ChainEnd {
            len: self.len(),
            node: self.chosen.last().map(|chosen| chosen.node),
        }
    }

    /// Whether this chosen order starts with the order that ended at `end`.
    pub(super) fn extends(&self, end: &ChainEnd) -> bool {
        match end.len.checked_sub(1) {
            None => true,
            Some(last) => self.chosen.get(last).map(|chosen| chosen.node) == end.node,
        }
    }

    pub(super) fn push(&mut self, site: AttachSite, chains: &mut ChosenChains) {
        let parent = self.chosen.last().map(|chosen| chosen.node);
        self.chosen.push(Chosen {
            range: site.range,
            occurrence: site.occurrence,
            node: chains.push(site.occurrence, parent),
        });
        self.packages.push(site.package);
    }

    /// The shared prefix ends at the first distinct evaluation, even if
    /// both paths attach the same package at the same range.
    pub(super) fn common_prefix(&self, other: &Self) -> usize {
        self.chosen
            .iter()
            .zip(&other.chosen)
            .take_while(|(a, b)| a.occurrence == b.occurrence)
            .count()
    }

    pub(super) fn prefix(&self, end: usize) -> Self {
        Self {
            packages: self.packages[..end].to_vec(),
            chosen: self.chosen[..end].to_vec(),
            inherited: self.inherited.as_ref().map(Arc::clone),
            ..Default::default()
        }
    }

    pub(super) fn truncate(&mut self, watermark: usize) {
        self.packages.truncate(watermark);
        self.chosen.truncate(watermark);
        self.arms.retain(|arm| arm.replaced.end <= watermark);
    }

    pub(super) fn sites_since(&self, mark: usize) -> impl Iterator<Item = AttachSite> + '_ {
        self.packages[mark..]
            .iter()
            .cloned()
            .zip(&self.chosen[mark..])
            .map(|(package, chosen)| AttachSite {
                package,
                range: chosen.range,
                occurrence: chosen.occurrence,
            })
    }

    pub(super) fn split_off(&mut self, mark: usize) -> Vec<AttachSite> {
        self.arms.retain(|arm| arm.replaced.end <= mark);
        self.packages
            .split_off(mark)
            .into_iter()
            .zip(self.chosen.split_off(mark))
            .map(|(package, chosen)| AttachSite {
                package,
                range: chosen.range,
                occurrence: chosen.occurrence,
            })
            .collect()
    }

    /// Each operation shares both the chosen chain and the possible set
    /// with the scan, even if many calls see the same attaches.
    pub(super) fn operation_input(&self) -> OperationInput {
        OperationInput {
            selected: self.chosen.last().map(|chosen| chosen.node),
            possible: self.possible(),
        }
    }

    /// Compare with `entry` from earlier in the same flow. The last node
    /// identifies the whole chosen chain. Compare nonempty possible sets
    /// by allocation, so replacing a set counts as a change even if the
    /// sites are identical.
    pub(super) fn changed_since(&self, entry: &OperationInput) -> AttachViewChange {
        let possible = match (&entry.possible, self.possible()) {
            (None, None) => false,
            (Some(entry), Some(current)) => !Arc::ptr_eq(entry, &current),
            _ => true,
        };
        AttachViewChange {
            chosen: entry.selected != self.chosen.last().map(|chosen| chosen.node),
            possible,
        }
    }

    pub(super) fn possible(&self) -> Option<PossibleAttaches> {
        (!self.possible.is_empty()).then(|| Arc::clone(&self.possible))
    }

    pub(super) fn inherit_possible(&mut self, possible: &PossibleAttaches) {
        if Arc::ptr_eq(&self.possible, possible) || possible.is_empty() {
            return;
        }
        if self.possible.is_empty() {
            self.possible = Arc::clone(possible);
        } else {
            for site in possible.iter() {
                if !self.possible.contains(site) {
                    Arc::make_mut(&mut self.possible).insert(site.clone());
                }
            }
        }
    }

    /// Sites that may have attached a package on some path so far,
    /// including sites inherited by a lazy body.
    pub(super) fn possible_sites(&self) -> impl Iterator<Item = &AttachSite> {
        self.possible.iter()
    }

    /// File hooks also record their own sites in the file-wide list. A
    /// branch that cannot witness a warning here cannot do so via that list.
    pub(super) fn is_local_mask(&self, occurrence: AttachOccurrence) -> bool {
        self.possible.iter().any(|site| {
            site.occurrence == occurrence &&
                !self
                    .inherited
                    .as_ref()
                    .is_some_and(|sites| sites.contains(site))
        })
    }

    pub(super) fn alternatives<'a>(
        &'a self,
        name: &'a str,
        kind: UseKind,
    ) -> impl Iterator<Item = (Vec<String>, usize, &'a [AttachSite], bool)> + 'a {
        self.arms
            .iter()
            .filter(move |arm| match kind {
                UseKind::Function => !arm.competitors.has_named_target(name),
                UseKind::Value => !arm.bindings.has_named_target(name),
            })
            .map(|arm| {
                let names = self.packages[..arm.replaced.start]
                    .iter()
                    .chain(arm.sites.iter().map(|site| &site.package))
                    .chain(&self.packages[arm.replaced.end..])
                    .cloned()
                    .collect();
                let single_insertion =
                    !self.chosen_unwitnessed && arm.replaced.is_empty() && arm.sites.len() == 1;
                (
                    names,
                    arm.replaced.start,
                    arm.sites.as_slice(),
                    single_insertion,
                )
            })
    }

    pub(super) fn record_candidates(&self, offset: TextSize, uses: &mut AttachCandidates) {
        if let Some(possible) = self.possible() {
            uses.insert(offset, possible);
        }
    }

    pub(super) fn include(&mut self, site: AttachSite) {
        if !self.possible.contains(&site) {
            Arc::make_mut(&mut self.possible).insert(site);
        }
    }

    pub(super) fn unconfirmed(&mut self, site: AttachSite) {
        self.include(site);
        self.invalidate_order();
    }

    pub(super) fn invalidate_order(&mut self) {
        self.arms.clear();
        self.chosen_unwitnessed = true;
    }

    pub(super) fn include_unordered(&mut self, other: &Self, prefix: usize) {
        self.inherit_possible(&other.possible);
        if other.len() != prefix || self.len() != prefix {
            for site in other.sites_since(prefix) {
                self.include(site);
            }
            // No proof of the order on a later iteration.
            self.arms.clear();
            self.chosen_unwitnessed = true;
        }
    }

    pub(super) fn same_evidence(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.possible, &other.possible) &&
            self.chosen_unwitnessed == other.chosen_unwitnessed &&
            self.arms.len() == other.arms.len() &&
            self.arms
                .iter()
                .zip(&other.arms)
                .all(|(left, right)| Arc::ptr_eq(left, right))
    }

    /// Keep a predecessor as a witness only when its chosen order itself
    /// occurs on that predecessor. Earlier alternatives survive unchanged
    /// only through an arm that agrees with this join's chosen order.
    pub(super) fn join_candidates(&mut self, prefix: usize, arms: [(&Self, &FlowState); 2]) {
        self.arms.clear();
        self.chosen_unwitnessed = true;
        let [(first, _), (second, _)] = arms;
        self.possible = Arc::clone(if first.possible.len() >= second.possible.len() {
            &first.possible
        } else {
            &second.possible
        });
        for (arm, bindings) in arms {
            self.inherit_possible(&arm.possible);
            if arm.packages[prefix..] == self.packages[prefix..] {
                self.chosen_unwitnessed &= arm.chosen_unwitnessed;
                for witness in &arm.arms {
                    self.retain_witness(witness, bindings);
                }
                continue;
            }
            let sites: Vec<_> = arm.sites_since(prefix).collect();
            for site in &sites {
                self.include(site.clone());
            }
            if !arm.chosen_unwitnessed && !sites.is_empty() {
                self.arms.push(Arc::new(DirectArm {
                    replaced: prefix..self.packages.len(),
                    sites,
                    bindings: bindings.possible_binding_names(),
                    competitors: bindings.possible_competitors(),
                }));
            }
        }
    }

    fn retain_witness(&mut self, witness: &Arc<DirectArm>, bindings: &FlowState) {
        let mut path = Arc::clone(witness);
        if !bindings.names_covered_by(&path.bindings) {
            Arc::make_mut(&mut path)
                .bindings
                .extend(bindings.possible_binding_names());
        }
        let competitors = bindings.possible_competitors();
        if competitors
            .names()
            .any(|name| !path.competitors.has_named_target(name))
        {
            Arc::make_mut(&mut path).competitors.extend(competitors);
        }
        // Both predecessors can carry the same attach order. A name masks
        // that witness only if neither predecessor can supply it unshadowed.
        for existing in &mut self.arms {
            if Arc::ptr_eq(existing, &path) {
                return;
            }
            if existing.replaced == path.replaced && existing.sites == path.sites {
                Arc::make_mut(existing)
                    .bindings
                    .retain(|name| path.bindings.has_named_target(name));
                Arc::make_mut(existing)
                    .competitors
                    .retain(|name| path.competitors.has_named_target(name));
                return;
            }
        }
        self.arms.push(path);
    }
}
