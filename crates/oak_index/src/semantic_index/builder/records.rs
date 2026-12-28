//! What the scan and walk record about written sites, as one set the builder
//! owns. See [`SiteRecords`].

use std::mem;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
pub(super) use call::consumes_effects;
pub(super) use call::replacement_root;
pub(super) use call::Actual;
pub(super) use call::ArgumentEffects;
pub(super) use call::AttachedPackage;
pub(super) use call::CallRecord;
pub(super) use call::PublishedLookup;
pub(super) use call::SourceDestination;
pub(super) use call::SourcedFile;
pub(super) use call::SourcedTarget;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::scan::BindingSites;
use super::scan::BodyScan;
use crate::effects::CalleeImport;
use crate::effects::FrameReads;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::AttachCandidates;
use crate::semantic_index::AttachOccurrence;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::CalleeSite;
use crate::semantic_index::CalleeUsage;
use crate::semantic_index::ScopedUseId;
use crate::semantic_index::SemanticDiagnostic;
#[cfg(feature = "testing")]
use crate::value::Value;

mod call;

/// What the scan and walk decided about written sites, for the walk, a later
/// scan of a written unit and `finish()` to consume: records keyed by a
/// site's range or offset, the diagnostics and the file's dynamic-effect
/// flags.
///
/// Some of the builder's `record_*` methods, such as `record_binding()` and
/// `record_attach()`, apply effects to `ScanState` rather than writing here.
/// Recording sites write to `self.records`, so installing another
/// `SiteRecords` there gives an evaluation its own copy of these records
/// without a check at each site. That does not isolate everything the walk
/// reads: `ScanState` still holds `bound_anywhere` and queued work that
/// records later (see its doc). Callee
/// dependency slots stay inside [`CalleeDependencies`], so none can index
/// another set's entries.
#[derive(Default)]
pub(super) struct SiteRecords {
    /// Per-call facts resolved by the scan in flow order, keyed by the call's
    /// range. See `CallRecord`.
    pub(super) call_records: FxHashMap<TextRange, CallRecord>,
    /// The definition-site seed of each lazy body, consumed by its scan.
    pub(super) body_scans: FxHashMap<TextRange, BodyScan>,
    /// In `local(function() x)` the eager argument and the lazy literal have
    /// the same range. The walk consumes their entries separately.
    pub(super) eager_bindings: FxHashMap<TextRange, BindingSites>,
    /// Where a conditional attach stops holding, keyed by the attach
    /// evaluation. A call can attach several packages at one range, and one
    /// range can attach the same package twice, as an attach and a source in
    /// one call or two targets of a directory source can. Written when a
    /// branch or loop join drops the attach from `attached_so_far`, and read
    /// by the walk onto the `SemanticCall` so an offset-based consumer
    /// narrows the same way the scan does. The first end recorded for an
    /// evaluation is kept.
    pub(super) attach_effect_ends: FxHashMap<AttachOccurrence, TextSize>,
    /// The package supplying the first search-path binding of each `<<-`
    /// target, keyed by the assigned name's range. Recorded by the scan because
    /// only the scan sees the attaches made before the site. By the time the
    /// walk reaches the site, `attached_so_far` also holds later attaches in the
    /// unit. Sites whose name no package binds have no entry.
    pub(super) super_binding_packages: FxHashMap<TextRange, String>,
    pub(super) independent_skips: FxHashMap<TextRange, CalleeKind>,
    /// Arguments where the scan found a jump, a possible or certain
    /// `return()`, or no fallthrough from a `repeat`. Even if another path
    /// continues, the walk needs the entry state for the unforced path.
    /// Outside loops it can skip that snapshot for all other arguments.
    pub(super) transferring_arguments: FxHashSet<TextRange>,
    /// The walk must replay each possible exit that `exit_if_competitor_forces()`
    /// recorded at a quoted or deferred argument. The selected callee alone
    /// doesn't tell the walk whether another callee might force it.
    pub(super) competitor_exits: FxHashSet<TextRange>,
    pub(super) attach_candidates: AttachCandidates,
    pub(super) has_dynamic_attach: bool,
    pub(super) has_dynamic_source: bool,
    dependencies: CalleeDependencies,
    /// Diagnostics collected during the build and logged on `finish()`. A
    /// minimal channel, with no user-facing surface.
    pub(super) diagnostics: Vec<SemanticDiagnostic>,
    ambiguous_calls: FxHashSet<TextRange>,
    /// See `SemanticIndex::static_reads()` for ordering and duplicate reads.
    #[cfg(feature = "testing")]
    pub(super) static_reads: Vec<(TextRange, Value)>,
    /// See `SemanticIndex::retained_exit_attaches()`.
    #[cfg(feature = "testing")]
    pub(super) retained_exit_attaches: usize,
}

impl SiteRecords {
    /// See [`CalleeDependencies::record_value_lookup()`].
    pub(super) fn record_value_lookup(&mut self, import: &CalleeImport) -> bool {
        self.dependencies.record_value_lookup(import)
    }

    /// The callee dependencies in source order, for `finish()`. Leaves this
    /// set without dependencies, so nothing can link a slot after the sort.
    pub(super) fn take_sorted_dependencies(&mut self) -> Vec<CalleeDependency> {
        mem::take(&mut self.dependencies).into_sorted()
    }

    /// Point the `Value` dependencies recorded at `call` to the head's use,
    /// then add the `Effects` and `Lookups` dependencies that the decisions in
    /// the call's record rely on.
    ///
    /// Link before looking up the record: a consulted call such as the
    /// `c("a.R")` in `source(c("a.R"))` usually has no `CallRecord`.
    pub(super) fn link_call_head(&mut self, call: TextRange, name: &str, head: ScopedUseId) {
        self.dependencies.link_values(call, head);
        let Some(record) = self.call_records.get(&call) else {
            return;
        };
        if record.consumes_effects() {
            self.dependencies.push(CalleeDependency {
                name: name.to_string(),
                site: CalleeSite::Indexed(head),
                continuation: record.continuation,
                range: call,
                usage: CalleeUsage::Effects,
                frame_reads: FrameReads::default(),
                evaluated_at: None,
            });
        }
        // The lookups recorded at the arguments rely on the callee's
        // declaration, which a sourcing context can shadow.
        if !record.lookups.is_empty() {
            self.dependencies.push(CalleeDependency {
                name: name.to_string(),
                site: CalleeSite::Indexed(head),
                continuation: record.continuation,
                range: call,
                usage: CalleeUsage::Lookups,
                frame_reads: record.frame_reads.clone(),
                evaluated_at: None,
            });
        }
    }

    /// Don't allocate `Value` slots for lookups evaluated at a helper call
    /// (see [`CalleeDependency::evaluated_at()`]). The walk would link them
    /// to heads indexed by the body's own scan, which may have selected
    /// different callees.
    ///
    /// Keep one dependency per call range, usage, continuation and
    /// evaluation point. Several consumers can read one evaluated value, and
    /// one evaluation can make a lookup at the same site more than once.
    /// Only argument lookups need frame reads in the key, and evaluations
    /// publish none.
    pub(super) fn record_evaluated_dependencies(
        &mut self,
        dependencies: impl IntoIterator<Item = CalleeDependency>,
    ) {
        for dependency in dependencies {
            stdext::soft_assert!(dependency.evaluated_at.is_some());
            self.dependencies.push_evaluated(dependency);
        }
    }

    /// Add an ambiguity diagnostic unless this set already has one for
    /// `call_range`. The first reason recorded wins.
    pub(super) fn add_first_ambiguity(
        &mut self,
        name: &str,
        call_range: TextRange,
        reason: AmbiguityReason,
    ) {
        if !self.ambiguous_calls.insert(call_range) {
            return;
        }
        self.diagnostics
            .push(SemanticDiagnostic::AmbiguousCalleeResolution {
                name: name.to_string(),
                call_range,
                reason,
            });
    }
}

/// The callee dependencies of one [`SiteRecords`]. It allocates entries,
/// deduplicates `Value` dependencies and links them to the walk's uses, so
/// a slot never leaves the set whose entries it indexes.
#[derive(Default)]
struct CalleeDependencies {
    entries: Vec<CalleeDependency>,
    /// The slots of the `Value` dependencies recorded at each call range, at
    /// most one per continuation. Slots stay listed after linking, so a later
    /// scan of the same call still deduplicates against them.
    value_slots: FxHashMap<TextRange, SmallVec<[usize; 1]>>,
    /// The keys of the dependencies recorded with an evaluation point (see
    /// [`SiteRecords::record_evaluated_dependencies()`]).
    evaluated: FxHashSet<EvaluatedKey>,
}

type EvaluatedKey = (
    TextRange,
    CalleeUsage,
    CalleeContinuation,
    Option<TextRange>,
);

impl CalleeDependencies {
    /// Record a `Value` dependency at a scan-only site, for the walk to link
    /// if it reaches the head. Several effects can read one binding's
    /// lookups, so return false without recording when this set already has
    /// a `Value` dependency for the import's call range and continuation.
    /// `Effects` and `Lookups` dependencies at the same range are not
    /// deduplicated.
    fn record_value_lookup(&mut self, import: &CalleeImport) -> bool {
        let slots = self.value_slots.entry(import.call_range).or_default();
        if slots
            .iter()
            .any(|&slot| self.entries[slot].continuation == import.continuation)
        {
            return false;
        }
        slots.push(self.entries.len());
        self.entries.push(CalleeDependency {
            frame_reads: FrameReads::default(),
            name: import.name.clone(),
            range: import.call_range,
            usage: CalleeUsage::Value,
            site: CalleeSite::ScanOnly {
                head: import.head,
                kind: import.kind,
            },
            continuation: import.continuation,
            evaluated_at: None,
        });
        true
    }

    /// A stable sort puts all entries in source order and keeps recording
    /// order at equal ranges. Consuming the set means no slot can be linked
    /// after the sort.
    fn into_sorted(mut self) -> Vec<CalleeDependency> {
        self.entries
            .sort_by_key(|dependency| (dependency.range.start(), dependency.range.end()));
        self.entries
    }

    fn link_values(&mut self, call: TextRange, head: ScopedUseId) {
        let Some(slots) = self.value_slots.get(&call) else {
            return;
        };
        for &slot in slots {
            self.entries[slot].site = CalleeSite::Indexed(head);
        }
    }

    fn push(&mut self, dependency: CalleeDependency) {
        self.entries.push(dependency);
    }

    fn push_evaluated(&mut self, dependency: CalleeDependency) {
        let key = (
            dependency.range,
            dependency.usage,
            dependency.continuation,
            dependency.evaluated_at,
        );
        if self.evaluated.insert(key) {
            self.entries.push(dependency);
        }
    }
}

#[cfg(test)]
mod tests {
    use biome_rowan::TextRange;
    use biome_rowan::TextSize;

    use super::CalleeDependencies;
    use crate::effects::CalleeImport;
    use crate::effects::FrameReads;
    use crate::semantic_index::CalleeContinuation;
    use crate::semantic_index::CalleeDependency;
    use crate::semantic_index::CalleeSite;
    use crate::semantic_index::CalleeUsage;
    use crate::semantic_index::FrameCoverage;
    use crate::semantic_index::ScopeId;
    use crate::semantic_index::ScopedUseId;
    use crate::semantic_index::UseId;
    use crate::semantic_index::UseKind;

    fn range(start: u32, end: u32) -> TextRange {
        TextRange::new(TextSize::from(start), TextSize::from(end))
    }

    fn open() -> CalleeContinuation {
        CalleeContinuation::default()
    }

    fn covered() -> CalleeContinuation {
        CalleeContinuation(FrameCoverage::default().advance(true, false))
    }

    fn import(name: &str, call: TextRange, continuation: CalleeContinuation) -> CalleeImport {
        CalleeImport {
            name: name.to_string(),
            call_range: call,
            head: TextRange::at(call.start(), TextSize::of(name)),
            kind: UseKind::Function,
            continuation,
            ambiguity: None,
            local_competitor: None,
            evaluation: None,
        }
    }

    fn head_use(use_id: u32) -> ScopedUseId {
        ScopedUseId {
            scope: ScopeId::from(0),
            use_id: UseId::from(use_id),
        }
    }

    fn sites(dependencies: &CalleeDependencies) -> Vec<CalleeSite> {
        dependencies
            .entries
            .iter()
            .map(|entry| entry.site)
            .collect()
    }

    fn scan_only(name: &str, call: TextRange) -> CalleeSite {
        CalleeSite::ScanOnly {
            head: TextRange::at(call.start(), TextSize::of(name)),
            kind: UseKind::Function,
        }
    }

    #[test]
    fn test_value_lookups_with_different_continuations_are_both_recorded() {
        let call = range(0, 8);
        let mut dependencies = CalleeDependencies::default();
        assert!(dependencies.record_value_lookup(&import("c", call, open())));
        assert!(dependencies.record_value_lookup(&import("c", call, covered())));
        let continuations: Vec<_> = dependencies
            .entries
            .iter()
            .map(|entry| entry.continuation)
            .collect();
        assert_eq!(continuations, [open(), covered()]);
    }

    #[test]
    fn test_repeated_value_lookup_is_rejected() {
        let call = range(0, 8);
        let mut dependencies = CalleeDependencies::default();
        assert!(dependencies.record_value_lookup(&import("c", call, open())));
        assert!(!dependencies.record_value_lookup(&import("c", call, open())));
        assert_eq!(dependencies.entries.len(), 1);
    }

    #[test]
    fn test_independent_sets_record_and_link_separately() {
        let call = range(0, 8);
        let mut written = CalleeDependencies::default();
        let mut scratch = CalleeDependencies::default();
        assert!(scratch.record_value_lookup(&import("c", call, open())));
        assert!(written.record_value_lookup(&import("c", call, open())));

        written.link_values(call, head_use(3));
        assert_eq!(sites(&written), [CalleeSite::Indexed(head_use(3))]);
        assert_eq!(sites(&scratch), [scan_only("c", call)]);
    }

    #[test]
    fn test_linked_slot_still_deduplicates() {
        let call = range(0, 8);
        let mut dependencies = CalleeDependencies::default();
        assert!(dependencies.record_value_lookup(&import("c", call, open())));
        dependencies.link_values(call, head_use(0));
        assert!(!dependencies.record_value_lookup(&import("c", call, open())));
        assert_eq!(sites(&dependencies), [CalleeSite::Indexed(head_use(0))]);
    }

    #[test]
    fn test_into_sorted_keeps_recording_order_at_equal_ranges() {
        let outer = range(0, 20);
        let inner = range(7, 15);
        let mut dependencies = CalleeDependencies::default();
        assert!(dependencies.record_value_lookup(&import("c", inner, open())));
        dependencies.push(CalleeDependency {
            name: String::from("source"),
            range: outer,
            frame_reads: FrameReads::default(),
            usage: CalleeUsage::Effects,
            site: CalleeSite::Indexed(head_use(0)),
            continuation: open(),
            evaluated_at: None,
        });
        assert!(dependencies.record_value_lookup(&import("paste", outer, open())));
        let sorted: Vec<_> = dependencies
            .into_sorted()
            .into_iter()
            .map(|entry| (entry.name, entry.range, entry.usage))
            .collect();
        assert_eq!(sorted, [
            (String::from("source"), outer, CalleeUsage::Effects),
            (String::from("paste"), outer, CalleeUsage::Value),
            (String::from("c"), inner, CalleeUsage::Value),
        ]);
    }
}
