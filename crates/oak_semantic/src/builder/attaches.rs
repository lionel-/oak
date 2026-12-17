//! Package lookup at direct joins. Preserve the scanner's one indexing
//! order, and keep may-sites separately from evidence for a different winner.

use std::ops::Range;
use std::sync::Arc;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use rustc_hash::FxHashSet;

use super::scan::FlowState;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AttachCandidates;
use crate::semantic_index::AttachSite;
use crate::semantic_index::UseKind;

pub(super) type PossibleAttaches = Arc<FxHashSet<AttachSite>>;

#[derive(Clone, Default)]
pub(super) struct FlowAttaches {
    // Parallel so the imports resolver can borrow the chosen package order.
    packages: Vec<String>,
    ranges: Vec<TextRange>,
    possible: PossibleAttaches,
    // The possible sites at entry to this scan unit. Only sites added
    // since then belong to this unit for diagnostic purposes.
    inherited: Option<PossibleAttaches>,
    arms: Vec<Arc<DirectArm>>,
    // An intersection need not be either arm's order. It can still index a
    // call, but cannot be used as the known prefix of a new witness.
    chosen_unwitnessed: bool,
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
        self.ranges.truncate(parent.len);
        self.possible = parent.possible;
        self.inherited = parent.inherited;
        self.arms = parent.arms;
        self.chosen_unwitnessed = parent.chosen_unwitnessed;
    }

    pub(super) fn packages(&self) -> &[String] {
        &self.packages
    }

    pub(super) fn packages_since(&self, mark: usize) -> impl Iterator<Item = (&String, TextRange)> {
        self.packages
            .iter()
            .zip(self.ranges.iter().copied())
            .skip(mark)
    }

    pub(super) fn len(&self) -> usize {
        self.packages.len()
    }

    pub(super) fn push(&mut self, package: String, range: TextRange) {
        self.packages.push(package);
        self.ranges.push(range);
    }

    pub(super) fn common_prefix(&self, other: &Self) -> usize {
        self.ranges
            .iter()
            .zip(&other.ranges)
            .zip(self.packages.iter().zip(&other.packages))
            .take_while(|((a, b), (p, q))| a == b && p == q)
            .count()
    }

    pub(super) fn prefix(&self, end: usize) -> Self {
        Self {
            packages: self.packages[..end].to_vec(),
            ranges: self.ranges[..end].to_vec(),
            inherited: self.inherited.as_ref().map(Arc::clone),
            ..Default::default()
        }
    }

    pub(super) fn truncate(&mut self, watermark: usize) {
        self.packages.truncate(watermark);
        self.ranges.truncate(watermark);
        self.arms.retain(|arm| arm.replaced.end <= watermark);
    }

    pub(super) fn sites_since(&self, mark: usize) -> impl Iterator<Item = AttachSite> + '_ {
        self.packages[mark..]
            .iter()
            .cloned()
            .zip(self.ranges[mark..].iter().copied())
            .map(|(package, range)| AttachSite { package, range })
    }

    pub(super) fn split_off(&mut self, mark: usize) -> Vec<AttachSite> {
        self.arms.retain(|arm| arm.replaced.end <= mark);
        self.packages
            .split_off(mark)
            .into_iter()
            .zip(self.ranges.split_off(mark))
            .map(|(package, range)| AttachSite { package, range })
            .collect()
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

    /// Sites for which a complete comparison needs a supplier lookup.
    pub(super) fn possible_suppliers(
        &self,
        resolver: &mut impl ImportsResolver,
        name: &str,
        kind: UseKind,
        exclude: &[String],
    ) -> Vec<&AttachSite> {
        self.possible
            .iter()
            .filter(|site| {
                !exclude.contains(&site.package) &&
                    resolver.attach_may_bind(&site.package, name, kind)
            })
            .collect()
    }

    /// File hooks also record their own sites in the file-wide list. A
    /// branch that cannot witness a warning here cannot do so via that list.
    pub(super) fn is_local_mask(&self, range: TextRange) -> bool {
        self.possible.iter().any(|site| {
            site.range == range &&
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
                UseKind::Callee => !arm.competitors.has_named_target(name),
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

    pub(super) fn unconfirmed(&mut self, package: &str, range: TextRange) {
        self.include(AttachSite {
            package: package.to_owned(),
            range,
        });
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
