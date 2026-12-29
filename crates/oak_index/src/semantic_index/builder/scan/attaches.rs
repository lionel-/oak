//! How the scan records package attaches, joins them across paths and ends
//! their effects. The attach state itself is
//! [`FlowAttaches`](crate::semantic_index::builder::attaches::FlowAttaches).

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use rustc_hash::FxHashSet;

use super::flow::ScanPredecessor;
use crate::effects::EffectSite;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::attaches::PossibleAttaches;
use crate::semantic_index::builder::control::LoopVisitor;
use crate::semantic_index::builder::control::Scan;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::AttachSite;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::SemanticDiagnostic;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// The range must start at the name token, where the walk records the use.
    pub(super) fn record_attach_candidates(&mut self, name: TextRange) {
        if let Some(attached) = self.attaches_at_use() {
            self.records
                .attach_candidates
                .insert(name.start(), attached);
        }
    }

    /// The possible attach sites reaching a live use in eager file flow.
    /// `None` outside that flow or when there are no candidates. The scan
    /// tracks the chosen package order separately.
    pub(super) fn attaches_at_use(&self) -> Option<PossibleAttaches> {
        if self.scan.cursor.dead || !self.in_eager_attach_flow() {
            return None;
        }
        self.scan.attached_so_far.possible()
    }

    /// Rejoin the two `if` arms' attaches. An attach in only one of the arms
    /// ends at that arm's close because it does not run on every path. When
    /// both arms attach a package, retain the `else` attach since every path
    /// has the package after its call.
    pub(super) fn join_attaches(
        &mut self,
        consequence: Vec<AttachSite>,
        consequence_end: Option<TextSize>,
        alternative: Vec<AttachSite>,
        alternative_end: Option<TextSize>,
        range: TextRange,
    ) {
        // The `else` arm is the `if`'s final child, so its attach reaches the
        // closing brace. End the consequence attach at its arm so it cannot reach
        // the `else` arm.
        let (rejoined, dropped) = self.rejoin_attaches(&consequence, alternative);

        self.record_attach_order_ambiguity(&consequence, &rejoined, range);

        self.end_attach_effects(consequence, consequence_end);
        self.end_attach_effects(dropped, alternative_end);

        for site in rejoined {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        }
    }

    /// Split `continuing`, the attaches of the predecessor whose intervals
    /// can stay open past a join, into those whose package `other` also
    /// attaches and those it doesn't. Only the first kind holds on every
    /// path after the join.
    fn rejoin_attaches(
        &mut self,
        other: &[AttachSite],
        continuing: Vec<AttachSite>,
    ) -> (Vec<AttachSite>, Vec<AttachSite>) {
        let (rejoined, dropped): (Vec<_>, Vec<_>) = continuing
            .into_iter()
            .partition(|site| other.iter().any(|other| other.package == site.package));

        // A lazy source on one arm and a direct attach on the other
        // cover the join, but only the direct attach can select a handler.
        // Keeping the continuing site for coverage must not promote it to a
        // supplier when the other predecessor only contributes a mask.
        if !self.scan.mask_only_attaches.is_empty() {
            for site in &rejoined {
                if !other.iter().any(|other| {
                    other.package == site.package &&
                        !self.scan.mask_only_attaches.contains(&other.occurrence)
                }) {
                    self.scan.mask_only_attaches.insert(site.occurrence);
                }
            }
        }
        (rejoined, dropped)
    }

    /// Join the states that left a function or evaluated body through
    /// `return()` with its end. As at an `if`, a package attached on both
    /// sides holds after the body even when different calls attached it,
    /// so the fallthrough site stays open. Unlike the consequence of an
    /// `if`, the returned sites aren't ended here: the branch or `resume()`
    /// that made the cursor live again after the `return()` ended them.
    ///
    /// Only a fallthrough site whose interval is still open can stay. A
    /// branch whose sibling exits closes the first arm's interval at that
    /// arm while its package stays in the flow, because an interval can't
    /// skip the sibling (`scan_branch()`). Keeping such a site would make
    /// the scan certain of a package that lookup after the body can't see.
    ///
    /// If the two sides attach their shared packages in different orders,
    /// keep none of them: each becomes possible, so a later call that one
    /// of them supplies stays ambiguous. An `if` instead keeps the `else`
    /// order and reports `AmbiguousAttachOrder`, which describes `if` arms.
    pub(super) fn join_returned_attaches(&mut self, mut returned: ScanPredecessor, end: TextSize) {
        // Without attaches past the shared prefix on both sides, nothing can
        // be rejoined, and the ordinary join already ends the fallthrough's
        // own sites.
        let prefix = self.scan.attached_so_far.common_prefix(&returned.attaches);
        if prefix == self.scan.attached_so_far.len() || prefix == returned.attaches.len() {
            return LoopVisitor::<Scan>::join_arm(self, Some(returned), end);
        }
        let fallthrough = std::mem::take(&mut self.scan.attached_so_far);
        self.scan.attached_so_far = fallthrough.prefix(prefix);
        let returning: Vec<_> = returned.attaches.sites_since(prefix).collect();
        let open: Vec<_> = fallthrough
            .sites_since(prefix)
            .filter(|site| !self.attach_effect_ended(site))
            .collect();
        let (rejoined, dropped) = if self.differing_search_orders(&returning, &open).is_none() {
            self.rejoin_attaches(&returning, open)
        } else {
            (Vec::new(), open)
        };
        self.end_attach_effects(dropped, Some(end));
        for site in rejoined {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        }
        self.scan.attached_so_far.join_candidates(prefix, [
            (&fallthrough, &self.scan.bound_so_far),
            (&returned.attaches, &returned.bindings),
        ]);
        returned.attaches = self.scan.attached_so_far.clone();
        LoopVisitor::<Scan>::join_arm(self, Some(returned), end);
    }

    fn attach_effect_ended(&self, site: &AttachSite) -> bool {
        self.records
            .attach_effect_ends
            .contains_key(&site.occurrence)
    }

    /// Record a diagnostic when packages attached on both `if` arms have different
    /// search orders. The scanner retains the `else` order, so masked names after
    /// the join may resolve differently on the consequence path.
    ///
    /// Compare only packages attached on every path through both arms. A package
    /// attached conditionally within an arm may still reorder another on some path,
    /// but this join cannot distinguish that from exclusive sibling arms.
    ///
    /// TODO(diagnostics): Resolution should detect and lint a use outside the
    /// package's effect region.
    fn record_attach_order_ambiguity(
        &mut self,
        consequence: &[AttachSite],
        rejoined: &[AttachSite],
        range: TextRange,
    ) {
        // `join_attaches()` adds `rejoined` to `attached_so_far` after this
        // check, so `attached_before_here()` holds only attaches before the
        // `if`.
        //
        // `File::diagnostics()` excludes packages attached before the file runs
        // to avoid an indexing cycle (see `SemanticDiagnostic::AmbiguousAttachOrder`).
        // Equal orders remain equal after that filtering, so returning early
        // here cannot suppress a diagnostic that would survive it.
        let Some((consequence, kept)) = self.differing_search_orders(consequence, rejoined) else {
            return;
        };

        self.records
            .diagnostics
            .push(SemanticDiagnostic::AmbiguousAttachOrder {
                packages: kept.into_iter().map(String::from).collect(),
                consequence_packages: consequence.into_iter().map(String::from).collect(),
                range,
            });
    }

    /// The orders in which `left` and `right` first attach the packages they
    /// share, if the orders differ. Packages attached before here keep their
    /// positions when `library()` repeats them, so they can't cause a
    /// disagreement. `attached_so_far` isn't that basis in a function body:
    /// it can hold attaches the enclosing unit makes after defining or
    /// calling the body, which would hide a disagreement.
    fn differing_search_orders<'a>(
        &self,
        left: &'a [AttachSite],
        right: &'a [AttachSite],
    ) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
        // Two orders can differ only if each side attaches two packages.
        if left.len() < 2 || right.len() < 2 {
            return None;
        }
        let before_here: FxHashSet<&str> =
            self.attached_before_here().map(String::as_str).collect();
        let packages: FxHashSet<&str> = right
            .iter()
            .map(|site| site.package.as_str())
            .filter(|package| left.iter().any(|site| site.package == *package))
            .filter(|package| !before_here.contains(package))
            .collect();
        if packages.len() < 2 {
            return None;
        }
        let left_order = search_order(left, &packages);
        let right_order = search_order(right, &packages);
        (left_order != right_order).then_some((left_order, right_order))
    }

    /// Packages that can supply declarations on every path so far:
    /// the unit's `attached_on_entry` and its own attaches. Earlier entries
    /// in `attached_so_far` can include attaches made after this body runs.
    fn attached_before_here(&self) -> impl Iterator<Item = &String> {
        let own = self.scan.lookup_packages_since(self.scan.attach_entry);
        self.scan
            .attached_on_entry
            .iter()
            .map(|site| &site.package)
            .chain(own)
    }

    /// End the effect of each attach in `sites` at `end`, the close of the
    /// branch arm or loop body that made it. `end` is `None` only for an absent
    /// arm, which attaches nothing.
    pub(super) fn end_attach_effects(&mut self, sites: Vec<AttachSite>, end: Option<TextSize>) {
        let Some(end) = end else {
            return;
        };
        for site in sites {
            self.records
                .attach_effect_ends
                .entry(site.occurrence)
                .or_insert(end);
        }
    }

    /// Flag a `library()`/`require()` attach whose package doesn't resolve.
    /// Its NSE annotations, if it has any, can't be looked up, so effect
    /// ambiguity diagnostics for calls it would have annotated go silent
    /// instead of firing; this stands in for that missing signal.
    pub(super) fn record_uninstalled_package(&mut self, package: String, call_range: TextRange) {
        self.records
            .diagnostics
            .push(SemanticDiagnostic::UninstalledPackage {
                package,
                range: call_range,
            });
    }

    /// Only fully covered attaches join the chosen order (see
    /// [`Self::helper_attach_region()`]). An unconfirmed
    /// attach can still mask a callee but cannot witness a diagnostic, and
    /// it may attach a package other than `package`. An attach of a package
    /// already attached on every path leaves it in place, so it cannot
    /// change which function a later call finds.
    ///
    /// The returned ID links this evaluation to its `Attach` slot if the
    /// walk emits one.
    pub(super) fn record_attach(
        &mut self,
        package: &str,
        range: TextRange,
        coverage: Option<PathCoverage>,
    ) -> AttachOccurrence {
        let status = if coverage.is_none() {
            AttachStatus::Unconfirmed
        } else if self
            .attached_before_here()
            .any(|attached| attached == package)
        {
            AttachStatus::Noop
        } else {
            AttachStatus::Confirmed
        };
        let occurrence = AttachOccurrence(self.scan.next_attach_occurrence);
        self.scan.next_attach_occurrence += 1;
        self.scan.attach_status.insert(occurrence, status);
        if !self.scopes[self.current_scope].kind.is_lazy() {
            self.scan.attached_anywhere.push(FileAttach {
                package: package.to_owned(),
                site: EffectSite::from_coverage(coverage, range),
                occurrence,
            });
        }
        let site = AttachSite {
            package: package.to_owned(),
            range,
            occurrence,
        };
        if coverage == Some(PathCoverage::Full) {
            self.scan
                .attached_so_far
                .push(site, &mut self.scan.chosen_chains);
        } else {
            self.scan.attached_so_far.unconfirmed(site);
        }
        occurrence
    }
}

/// Return the selected packages in reverse R lookup order after applying
/// `sites`. The first attach sets each package's position, with lower lookup
/// priority first. Repeated calls leave it there because `library()` returns
/// early for packages already on the search path.
fn search_order<'a>(sites: &'a [AttachSite], packages: &FxHashSet<&str>) -> Vec<&'a str> {
    let mut order: Vec<&str> = Vec::new();

    for site in sites {
        let package = site.package.as_str();
        if packages.contains(package) && !order.contains(&package) {
            order.push(package);
        }
    }

    order
}

/// An attach evaluated outside a lazy scope and tracked across the file.
/// The range in `site`, when present, tells diagnostics where to point.
/// Only `occurrence` identifies the evaluation.
pub(in crate::semantic_index::builder) struct FileAttach {
    pub(in crate::semantic_index::builder) package: String,
    pub(in crate::semantic_index::builder) site: EffectSite,
    pub(in crate::semantic_index::builder) occurrence: AttachOccurrence,
}

/// What one attach evaluation establishes about its package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic_index::builder) enum AttachStatus {
    /// The package was already attached on every path that reached the
    /// site, so the site cannot move it.
    Noop,
    /// The site attaches the package.
    Confirmed,
    /// The site may not attach the package, or may attach a package other
    /// than the one it names.
    Unconfirmed,
}
