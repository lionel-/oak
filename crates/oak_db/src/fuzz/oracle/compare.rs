//! Compares each scheduled observed result with a freshly materialized database.
//!
//! Skip a checkpoint while the historical database may still hold a cycle fallback, or when the reference recovers. Salsa memoizes a cycle fallback, so later checkpoints can reuse it without another recovery handler firing. [`Fallbacks`] tracks which historical keys may hold one until each executes again, and comparisons resume in a revision that reads none of them. Panic and hang checks continue throughout.
//!
//! The reference database is materialized afresh for every checkpoint, so it never reuses a fallback from an earlier one. Its recovery only means that this checkpoint's workspace has a cycle in the queried closure, and skips only this checkpoint.
//!
//! The cold entry is the exception to both skips. Both databases are cold there and run the same first query on the same spec, so even under recovery their answers and their recovery-log entries must match.
//!
//! Attribute reference recovery from log boundaries captured immediately around its execution. Any other recovery-log growth belongs to the historical database.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::collections::HashSet;
use std::mem;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use salsa::plumbing::current_revision;
use salsa::EventKind;
use salsa::Revision;

use crate::fuzz::oracle::cycles::model_cyclic;
use crate::fuzz::oracle::cycles::reexport_cyclic;
use crate::fuzz::oracle::cycles::resolves_on_library_cycle;
use crate::fuzz::oracle::observe::observe;
use crate::fuzz::oracle::observe::Observation;
use crate::fuzz::run::Answer;
use crate::fuzz::run::Checkpoint;
use crate::fuzz::run::EventCallback;
use crate::fuzz::run::Observe;
use crate::fuzz::run::Observed;
use crate::fuzz::run::World;
use crate::fuzz::scenario::Op;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::spec::WorkspaceSpec;
use crate::recovery;
use crate::Db;

/// Observed checkpoint outcomes from a campaign run. Comparisons, cold-entry comparisons under recovery, and skips are disjoint and account for every reached checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) lazy_lookup: Variant,
    pub(crate) resolve_at: Variant,
    pub(crate) package_resolve: Variant,
    pub(crate) visible_names_at: Variant,
    pub(crate) suppliers_at: Variant,
    pub(crate) lazy_suppliers: Variant,
    pub(crate) variable_at: Variant,
    pub(crate) resolved_uses_of: Variant,
    pub(crate) export_values: Variant,
    /// Comparisons after an edit, where incremental evaluation can differ from a fresh database.
    pub(crate) compared_after_edit: usize,
    /// Comparisons after an earlier historical recovery, in a revision that reads no remaining fallback.
    pub(crate) resumed: usize,
    /// Resumed comparisons whose spec models a cycle (see
    /// `cycles::model_cyclic()`) at the latest historical firing and none
    /// now: an edit broke the cycle that recovered.
    pub(crate) resumed_after_break: usize,
    /// The part of `resumed_after_break` whose spec models a re-export cycle
    /// (see `cycles::reexport_cyclic()`) at the latest historical firing,
    /// apart from source and loader cycles, which edits to programs break.
    /// Only removing a re-export edge breaks a re-export cycle in the model.
    /// Counted only once a `Package::resolve_projected()` fallback that made an earlier
    /// checkpoint skip has executed again, so package resolution recovered
    /// rather than a source or loader cycle beside the re-export cycle.
    pub(crate) resumed_after_reexport_break: usize,
    /// Resumed comparisons whose spec still models a cycle, outside the
    /// queried closure since no fallback is read.
    pub(crate) resumed_model_cyclic: usize,
    /// Cold entries where either side recovered, compared on answers and
    /// recovery-log entries. Not counted in any `Variant::compared`.
    pub(crate) compared_cold_entry_recovery: usize,
    /// `PackageResolve` answers held to no definitions, on top of their
    /// comparison or skip, because the query lands on a library re-export
    /// cycle.
    pub(crate) checked_library_cycle: usize,
    pub(crate) skipped_historical: usize,
    pub(crate) skipped_reference: usize,
}

/// Separates never-reached query variants from variants reached but always skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Variant {
    pub(crate) reached: usize,
    pub(crate) compared: usize,
}

impl Counts {
    pub(crate) fn reached_total(&self) -> usize {
        self.variants()
            .iter()
            .map(|(_, variant)| variant.reached)
            .sum()
    }

    pub(crate) fn compared_total(&self) -> usize {
        self.variants()
            .iter()
            .map(|(_, variant)| variant.compared)
            .sum()
    }

    /// Every counter's counts, named. The destructuring lists every field
    /// without `..`, so a new counter field fails to compile until it is listed
    /// here, which puts it under the campaign's coverage assertion.
    pub(crate) fn variants(&self) -> [(&'static str, Variant); 9] {
        let Counts {
            lazy_lookup,
            resolve_at,
            package_resolve,
            visible_names_at,
            suppliers_at,
            lazy_suppliers,
            variable_at,
            resolved_uses_of,
            export_values,
            compared_after_edit: _,
            resumed: _,
            resumed_after_break: _,
            resumed_after_reexport_break: _,
            resumed_model_cyclic: _,
            compared_cold_entry_recovery: _,
            checked_library_cycle: _,
            skipped_historical: _,
            skipped_reference: _,
        } = self;
        [
            ("lazy_lookup", *lazy_lookup),
            ("resolve_at", *resolve_at),
            ("package_resolve", *package_resolve),
            ("visible_names_at", *visible_names_at),
            ("suppliers_at", *suppliers_at),
            ("lazy_suppliers", *lazy_suppliers),
            ("variable_at", *variable_at),
            ("resolved_uses_of", *resolved_uses_of),
            ("export_values", *export_values),
        ]
    }

    pub(crate) fn add(&mut self, other: &Counts) {
        self.lazy_lookup.add(&other.lazy_lookup);
        self.resolve_at.add(&other.resolve_at);
        self.package_resolve.add(&other.package_resolve);
        self.visible_names_at.add(&other.visible_names_at);
        self.suppliers_at.add(&other.suppliers_at);
        self.lazy_suppliers.add(&other.lazy_suppliers);
        self.variable_at.add(&other.variable_at);
        self.resolved_uses_of.add(&other.resolved_uses_of);
        self.export_values.add(&other.export_values);
        self.compared_after_edit += other.compared_after_edit;
        self.resumed += other.resumed;
        self.resumed_after_break += other.resumed_after_break;
        self.resumed_after_reexport_break += other.resumed_after_reexport_break;
        self.resumed_model_cyclic += other.resumed_model_cyclic;
        self.compared_cold_entry_recovery += other.compared_cold_entry_recovery;
        self.checked_library_cycle += other.checked_library_cycle;
        self.skipped_historical += other.skipped_historical;
        self.skipped_reference += other.skipped_reference;
    }

    /// The counter of a compared query, or `None` for a query that never calls
    /// `Observe::answered()`. The match has no wildcard, so a new `Query`
    /// variant must be classified here, and `Compare::answered()` panics on a
    /// query classified `None`. Nothing stops a new variant from sharing an
    /// existing counter, which would hide it from the coverage assertion.
    fn variant(&mut self, query: &Query) -> Option<&mut Variant> {
        match query {
            Query::LazyLookup(..) => Some(&mut self.lazy_lookup),
            Query::ResolveAt(..) => Some(&mut self.resolve_at),
            Query::PackageResolve(..) => Some(&mut self.package_resolve),
            Query::VisibleNamesAt(..) => Some(&mut self.visible_names_at),
            Query::SuppliersAt(..) => Some(&mut self.suppliers_at),
            Query::LazySuppliers(..) => Some(&mut self.lazy_suppliers),
            Query::VariableAt(..) => Some(&mut self.variable_at),
            Query::ResolvedUsesOf(..) => Some(&mut self.resolved_uses_of),
            Query::ExportValues(..) => Some(&mut self.export_values),
            Query::Diagnostics(..) |
            Query::Imports(..) |
            Query::ImportsAt(..) |
            Query::UsedPackages(..) |
            Query::SourcedBy(..) |
            Query::PackageNames(..) |
            Query::AllPackageDependencies |
            Query::PackageFetchDemand |
            Query::AllWorkspaceFileDependencies |
            Query::AllWorkspaceLoaderDependencies |
            Query::AllWorkspacePackageDependencies |
            Query::DefaultSearchPathPackages |
            Query::SemanticIndex(..) |
            Query::Exports(..) |
            Query::ExportWrites(..) |
            Query::AttachedPackages(..) |
            Query::AttachedPackagesAnywhere(..) |
            Query::InheritedLayers(..) |
            Query::SourcingEdges(..) |
            Query::CrossFileLayers(..) => None,
        }
    }
}

impl Variant {
    fn add(&mut self, other: &Variant) {
        self.reached += other.reached;
        self.compared += other.compared;
    }
}

/// A disagreement between the two executions at one checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mismatch {
    pub(crate) checkpoint: Checkpoint,
    pub(crate) query: Query,
    pub(crate) historical: Observation,
    pub(crate) reference: Observation,
    pub(crate) standard: Standard,
}

/// What the historical answer was held to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Standard {
    /// The reference's answer, with neither side reading a cycle fallback.
    Fresh,
    /// The reference's answer and recovery-log entries, at a cold entry
    /// where either side recovered.
    ColdEntryRecovery {
        historical_fired: Vec<String>,
        reference_fired: Vec<String>,
    },
    /// No definitions, with or without recovery, since the query lands on a
    /// re-export cycle among libraries (see
    /// `cycles::resolves_on_library_cycle()`). `reference` holds that answer.
    LibraryCycle,
}

impl Mismatch {
    pub(crate) fn render(&self) -> String {
        let fired = match &self.standard {
            Standard::Fresh => String::new(),
            Standard::LibraryCycle => {
                "\n  the reference is the answer a library re-export cycle implies".to_string()
            },
            Standard::ColdEntryRecovery {
                historical_fired,
                reference_fired,
            } => format!(
                "\n  historical fired: {historical_fired:?}\n  reference fired:  {reference_fired:?}"
            ),
        };
        format!(
            "{} at {}\n  historical: {:?}\n  reference:  {:?}{fired}",
            self.query.render(),
            self.checkpoint.render(),
            self.historical,
            self.reference,
        )
    }
}

/// Produces a comparison's reference answer. Test implementations model stale results and reference recovery without depending on Salsa cache timing.
pub(crate) trait Reference {
    /// Returns the reference observation and any recovery-log interval it appended.
    fn observe(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>);
}

/// Resolves the same query in a freshly materialized workspace.
pub(crate) struct Fresh;

impl Reference for Fresh {
    fn observe(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        let world = World::materialize(spec);
        let mut collect = Collect::default();

        let start = recovery::fired().len();
        world.query(query, &mut collect);
        let end = recovery::fired().len();

        let observation = match collect.observation {
            Some(observation) => observation,
            // The identical query variant must invoke `Collect::answered()`.
            None => panic!("harness bug: reference did not observe {}", query.render()),
        };
        (observation, (start < end).then_some(start..end))
    }
}

/// Simulates a stale reference by returning no definitions, so a comparison reaches a mismatch without a fault in either database.
pub(crate) struct EmptyReference;

impl Reference for EmptyReference {
    fn observe(
        &mut self,
        _spec: &WorkspaceSpec,
        _query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        (Observation::Definitions(vec![]), None)
    }
}

/// Captures a reference result without starting another comparison.
#[derive(Default)]
pub(crate) struct Collect {
    pub(crate) observation: Option<Observation>,
}

impl Observe for Collect {
    fn answered(
        &mut self,
        db: &dyn Db,
        _spec: &WorkspaceSpec,
        _query: &Query,
        answer: Answer<'_>,
    ) -> Observed {
        self.observation = Some(observe(db, answer));
        Observed::proceed(None)
    }
}

/// What one historical execution of a scenario observed, for comparing two
/// executions of the same scenario.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Recording {
    /// Every compared query's answer, in execution order.
    pub(crate) observations: Vec<Observation>,
    /// The historical database's recovery-log entries, without the
    /// reference's.
    pub(crate) fired: Vec<String>,
}

/// Records a historical execution without a reference.
#[derive(Default)]
pub(crate) struct Record {
    pub(crate) observations: Vec<Observation>,
}

impl Observe for Record {
    fn answered(
        &mut self,
        db: &dyn Db,
        _spec: &WorkspaceSpec,
        _query: &Query,
        answer: Answer<'_>,
    ) -> Observed {
        self.observations.push(observe(db, answer));
        Observed::proceed(None)
    }
}

/// How a `Package::resolve_projected()` key starts in [`recovery::Site::key`]: the
/// handler's ingredient name, see `recovery::ingredient()`.
const PACKAGE_RESOLVE_KEY: &str = "Package::resolve_projected_(";

pub(crate) struct Compare<'scenario, R: Reference> {
    scenario: &'scenario Scenario,
    reference: R,
    ledger: Ledger,
    /// Whether any historical recovery fired, even if its keys executed again since.
    historical_recovered: bool,
    /// Whether `spec` modeled a cycle (see `cycles::model_cyclic()`) when the
    /// latest historical firing was accounted.
    cyclic_at_firing: bool,
    /// Whether `spec` modeled a re-export cycle (see
    /// `cycles::reexport_cyclic()`) when the latest historical firing was
    /// accounted.
    reexport_cyclic_at_firing: bool,
    /// `Package::resolve_projected()` keys whose kept fallback made a historical
    /// checkpoint skip. A re-export break counts as resumed only once one of
    /// them cleared, so a resumption that a source or loader cycle's break
    /// produced while an unrelated re-export cycle existed does not count.
    blocking_resolves: HashSet<String>,
    /// The historical database's spec, which `entering()` updates before each
    /// edit applies. Firings from an unobserved query surface at the next
    /// `entering()` or `answered()`, so tracking the spec here classifies them
    /// against the state they ran in rather than a later edit's.
    spec: WorkspaceSpec,
    edited: bool,
    checkpoint: Checkpoint,
    counts: Counts,
    finding: Option<Mismatch>,
    /// Every historical answer, in execution order, compared or skipped.
    observations: Vec<Observation>,
    /// The recovery-log intervals of reference executions.
    reference_intervals: Vec<Range<usize>>,
}

impl<'scenario, R: Reference> Compare<'scenario, R> {
    pub(crate) fn new(scenario: &'scenario Scenario, reference: R) -> Compare<'scenario, R> {
        Compare {
            scenario,
            reference,
            ledger: Ledger::default(),
            historical_recovered: false,
            cyclic_at_firing: false,
            reexport_cyclic_at_firing: false,
            blocking_resolves: HashSet::new(),
            spec: scenario.initial.clone(),
            edited: false,
            checkpoint: Checkpoint::ColdEntry,
            counts: Counts::default(),
            finding: None,
            observations: Vec::new(),
            reference_intervals: Vec::new(),
        }
    }

    /// The historical execution's observations and firings. Read it before
    /// another run resets the recovery log.
    pub(crate) fn recording(&self) -> Recording {
        let fired = recovery::fired()
            .into_iter()
            .enumerate()
            .filter(|(index, _)| {
                !self
                    .reference_intervals
                    .iter()
                    .any(|interval| interval.contains(index))
            })
            .map(|(_, entry)| entry)
            .collect();
        Recording {
            observations: self.observations.clone(),
            fired,
        }
    }

    pub(crate) fn counts(&self) -> &Counts {
        &self.counts
    }

    /// Mismatch that stopped the scenario, if any. A mismatching checkpoint cannot also report a later panic.
    pub(crate) fn finding(&self) -> Option<&Mismatch> {
        self.finding.as_ref()
    }

    pub(crate) fn historical_recovered(&self) -> bool {
        self.historical_recovered
    }

    fn account_historical(&mut self) {
        if self.ledger.account_historical() {
            self.historical_recovered = true;
            self.cyclic_at_firing = model_cyclic(&self.spec);
            self.reexport_cyclic_at_firing = reexport_cyclic(&self.spec);
        }
    }
}

/// Attributes the process-global recovery log and the historical database's
/// memo touches, and decides from them whether a checkpoint may read a cycle
/// fallback (see [`Fallbacks`]).
///
/// [`Compare`] and the [`crate::fuzz::probe`] facade each keep one per
/// scenario, so readers in other crates skip and resume by the same rule.
#[derive(Default)]
pub(crate) struct Ledger {
    /// Log entries already attributed to one side or the other.
    accounted: usize,
    /// Each `WillExecute` and `DidValidateMemoizedValue` event of the
    /// historical database, appended by the callback of
    /// [`Ledger::event_callback()`] and drained into `fallbacks`.
    touches: Arc<Mutex<Vec<Touch>>>,
    fallbacks: Fallbacks,
}

impl Ledger {
    /// Attributes recovery-log growth since the last boundary to the historical
    /// execution, and records the historical memo touches since the last call.
    /// Returns whether any firing was attributed.
    pub(crate) fn account_historical(&mut self) -> bool {
        let touches = mem::take(&mut *self.touches.lock().unwrap_or_else(PoisonError::into_inner));
        for touch in touches {
            self.fallbacks.touched(touch);
        }

        let fired = recovery::fired().len();
        if fired <= self.accounted {
            return false;
        }
        for site in recovery::sites(self.accounted..fired) {
            self.fallbacks.recovered(site);
        }
        self.accounted = fired;
        true
    }

    /// Attributes the log entries of `interval` to a reference execution.
    pub(crate) fn account_reference(&mut self, interval: &Range<usize>) {
        self.accounted = self.accounted.max(interval.end);
    }

    /// Log entries attributed so far.
    pub(crate) fn accounted(&self) -> usize {
        self.accounted
    }

    /// Whether a historical checkpoint in revision `now` may have read a
    /// fallback. Account the checkpoint's work first.
    pub(crate) fn reads_fallback(&self, now: Revision) -> bool {
        self.fallbacks.read_in(now)
    }

    /// The named keys whose fallback a historical checkpoint in revision
    /// `now` may have read, see [`Ledger::reads_fallback()`].
    fn blocking_keys(&self, now: Revision) -> Vec<String> {
        self.fallbacks
            .blocking(now)
            .flatten()
            .map(str::to_string)
            .collect()
    }

    /// Whether the historical fallback memoized for `key` was replaced by a
    /// later execution.
    fn cleared(&self, key: &str) -> bool {
        self.fallbacks.cleared(key)
    }

    /// Records the historical database's memo touches, then passes each event
    /// on to `then`. Install it on that database only.
    pub(crate) fn event_callback(&self, then: Option<EventCallback>) -> EventCallback {
        let touches = Arc::clone(&self.touches);
        Box::new(move |event| {
            record_touch(&touches, &event);
            if let Some(then) = &then {
                then(event);
            }
        })
    }
}

fn record_touch(touches: &Mutex<Vec<Touch>>, event: &salsa::Event) {
    let (database_key, executed) = match event.kind {
        EventKind::WillExecute { database_key } => (database_key, true),
        EventKind::DidValidateMemoizedValue { database_key } => (database_key, false),
        _ => return,
    };
    // Salsa attaches the database while it runs a query, which `Debug` needs
    // to name the key like `recovery::Site` does.
    let Some(touch) = salsa::with_attached_database(|db| Touch {
        key: format!("{database_key:?}"),
        revision: current_revision(db),
        executed,
    }) else {
        panic!("harness bug: Salsa reported a memo touch without an attached database");
    };
    touches
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(touch);
}

/// Historical keys whose memo may hold a cycle fallback, and whether the
/// current revision reads one.
///
/// A handler's fallback becomes its key's memo, and Salsa reuses that memo in
/// later revisions whenever the key's inputs are unchanged, without firing
/// the handler again. The fallback leaves the database only when the key
/// executes again. So every key whose handler fired is kept with the latest
/// revision it fired in, and its fallback counts as gone once Salsa reports
/// `WillExecute` for it in a strictly later revision.
///
/// The later revision is what makes an execution a fresh one. While a cycle
/// head iterates, Salsa re-executes the participants in the same revision,
/// and each ends with the fallback again. An execution in a later revision
/// that runs into a cycle fires the handler during that execution, so the key
/// is recorded again in that revision and stays.
///
/// A fallback that is still memoized only matters to a checkpoint that reads
/// it. In the revision it fired in, any read may reuse it without an event,
/// so every checkpoint of that revision skips. In a later revision, Salsa must
/// verify the memo before any read returns it, and every path that verifies a
/// memo reports `DidValidateMemoizedValue`. This holds for readers too: a
/// memo without a handler that read the fallback earlier records the key as a
/// dependency, so verifying or re-executing that reader verifies the key in
/// this revision as well. A checkpoint therefore skips only while some kept
/// key was validated in the current revision without having executed since
/// it fired.
///
/// Verification can skip a dependency only when Salsa verifies the reader
/// shallowly, which needs no input of the reader's durability to have changed
/// since its last verification. Every input of this database has the default
/// low durability and every revision changes one, so shallow verification
/// never succeeds across revisions here. `test_no_input_sets_a_durability`
/// fails if code in this crate sets a durability.
///
/// A firing without a key, see [`recovery::Site`], never clears: every later
/// checkpoint of the scenario counts as `skipped_historical`, without a
/// failure. That happens for a key with interned arguments that Salsa holds
/// for verification, which has no stack frame to name it. Other keys are
/// parsed from Salsa's backtrace text, or rebuilt from their file for a
/// verified key, so a change to that text would quietly stop most
/// comparisons after recovery.
/// `test_recovery_site_parses_the_salsa_backtrace_of_a_source_cycle` fails
/// in that case, and `test_every_seed_corpus_firing_names_its_key` fails if
/// the seed corpora reach a keyless firing.
#[derive(Default)]
struct Fallbacks {
    recovered: HashMap<Option<String>, Revision>,
    executed: HashMap<String, Revision>,
    validated: HashMap<String, Revision>,
}

/// A historical memo that Salsa executed or validated, named like
/// [`recovery::Site`] names its key.
struct Touch {
    key: String,
    revision: Revision,
    executed: bool,
}

impl Fallbacks {
    fn recovered(&mut self, site: recovery::Site) {
        let latest = self.recovered.entry(site.key).or_insert(site.revision);
        *latest = (*latest).max(site.revision);
    }

    fn touched(&mut self, touch: Touch) {
        let touches = if touch.executed {
            &mut self.executed
        } else {
            &mut self.validated
        };
        let latest = touches.entry(touch.key).or_insert(touch.revision);
        *latest = (*latest).max(touch.revision);
    }

    /// Whether a checkpoint in revision `now` may have read a fallback.
    fn read_in(&self, now: Revision) -> bool {
        self.blocking(now).next().is_some()
    }

    /// Kept keys whose fallback a checkpoint in revision `now` may have read,
    /// with `None` for a keyless firing.
    fn blocking(&self, now: Revision) -> impl Iterator<Item = Option<&str>> {
        self.recovered
            .iter()
            .filter(move |(key, &recovered)| {
                let Some(key) = key else {
                    return true;
                };
                if self.executed_since(key, recovered) {
                    return false;
                }
                now == recovered || self.validated.get(key) == Some(&now)
            })
            .map(|(key, _)| key.as_deref())
    }

    /// Whether `key` fired and executed again in a later revision than its
    /// latest firing, which replaced its fallback memo.
    fn cleared(&self, key: &str) -> bool {
        self.recovered
            .get(&Some(key.to_string()))
            .is_some_and(|&recovered| self.executed_since(key, recovered))
    }

    fn executed_since(&self, key: &str, recovered: Revision) -> bool {
        self.executed
            .get(key)
            .is_some_and(|&executed| executed > recovered)
    }
}

impl<R: Reference> Observe for Compare<'_, R> {
    /// Attribute recovery after the last observed checkpoint, which no later `answered()` call can observe.
    fn finished(&mut self) {
        self.account_historical();
    }

    fn event_callback(&mut self) -> Option<EventCallback> {
        Some(self.ledger.event_callback(None))
    }

    fn entering(&mut self, checkpoint: Checkpoint) {
        self.checkpoint = checkpoint;

        // Edits run after `entering()` and never call `answered()`, so their next observed checkpoint is the first post-edit comparison.
        let Checkpoint::Op(index) = checkpoint else {
            return;
        };
        let Some(op) = self.scenario.ops.get(index) else {
            return;
        };
        if matches!(op, Op::Query(_)) {
            return;
        }
        self.edited = true;

        // Account firings of earlier unobserved queries before the edit
        // changes the spec they ran in.
        self.account_historical();
        match op {
            Op::Edit(edit) => self.spec.file_mut(edit.file).program = edit.program.clone(),
            Op::Facts(edit) => self.spec.facts.apply(edit),
            Op::Depends(edit) => edit.apply(&mut self.spec.depends),
            Op::RemoveReexport(removal) => removal.apply(&mut self.spec.packages),
            Op::Query(_) => {},
        }
    }

    fn answered(
        &mut self,
        db: &dyn Db,
        spec: &WorkspaceSpec,
        query: &Query,
        answer: Answer<'_>,
    ) -> Observed {
        let Some(variant) = self.counts.variant(query) else {
            panic!(
                "harness bug: {} reached a comparison without a counter",
                query.render()
            );
        };
        variant.reached += 1;

        // Capture the historical result before reference work can affect recovery state.
        let historical = observe(db, answer);
        self.observations.push(historical.clone());

        self.account_historical();
        if let Query::PackageResolve(package, name, _) = query {
            if resolves_on_library_cycle(&self.spec, *package, name) {
                self.counts.checked_library_cycle += 1;
                let expected = Observation::Definitions(Vec::new());
                if historical != expected {
                    self.finding = Some(Mismatch {
                        checkpoint: self.checkpoint,
                        query: query.clone(),
                        historical,
                        reference: expected,
                        standard: Standard::LibraryCycle,
                    });
                    return Observed::stop(None);
                }
            }
        }
        if self.checkpoint == Checkpoint::ColdEntry {
            return self.compare_cold_entry(spec, query, historical);
        }
        let now = current_revision(db);
        if self.ledger.reads_fallback(now) {
            self.counts.skipped_historical += 1;
            let resolves = self
                .ledger
                .blocking_keys(now)
                .into_iter()
                .filter(|key| key.starts_with(PACKAGE_RESOLVE_KEY));
            self.blocking_resolves.extend(resolves);
            return Observed::proceed(None);
        }

        let (reference, interval) = self.observe_reference(spec, query);
        self.conclude(query, historical, reference, interval)
    }
}

impl<R: Reference> Compare<'_, R> {
    fn observe_reference(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        let (reference, interval) = self.reference.observe(spec, query);
        if let Some(interval) = &interval {
            self.reference_intervals.push(interval.clone());
        }
        (reference, interval)
    }

    /// At the cold entry, both databases are cold, hold the same spec, and run
    /// the same first query, so they do identical work. Their answers and
    /// their recovery-log entries must then match even when a cycle recovers.
    fn compare_cold_entry(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
        historical: Observation,
    ) -> Observed {
        // `run()` resets the log before the cold entry, which is the first
        // query, so every entry accounted so far is the cold entry's.
        let historical_end = self.ledger.accounted();
        let (reference, interval) = self.observe_reference(spec, query);
        if !self.historical_recovered && interval.is_none() {
            return self.conclude(query, historical, reference, interval);
        }

        let fired = recovery::fired();
        let historical_fired = fired[..historical_end].to_vec();
        let reference_fired = match &interval {
            Some(interval) => {
                self.ledger.account_reference(interval);
                fired[interval.clone()].to_vec()
            },
            None => Vec::new(),
        };
        self.counts.compared_cold_entry_recovery += 1;

        if historical == reference && historical_fired == reference_fired {
            return Observed::proceed(interval);
        }
        self.finding = Some(Mismatch {
            checkpoint: self.checkpoint,
            query: query.clone(),
            historical,
            reference,
            standard: Standard::ColdEntryRecovery {
                historical_fired,
                reference_fired,
            },
        });
        Observed::stop(interval)
    }

    /// Compares `historical` with `reference` unless the reference recovered.
    fn conclude(
        &mut self,
        query: &Query,
        historical: Observation,
        reference: Observation,
        interval: Option<Range<usize>>,
    ) -> Observed {
        if let Some(interval) = interval {
            self.ledger.account_reference(&interval);
            self.counts.skipped_reference += 1;
            return Observed::proceed(Some(interval));
        }

        if let Some(variant) = self.counts.variant(query) {
            variant.compared += 1;
        }
        if self.edited {
            self.counts.compared_after_edit += 1;
        }
        if self.historical_recovered {
            self.counts.resumed += 1;
            if model_cyclic(&self.spec) {
                self.counts.resumed_model_cyclic += 1;
            } else if self.cyclic_at_firing {
                self.counts.resumed_after_break += 1;
                let resolve_cleared = self
                    .blocking_resolves
                    .iter()
                    .any(|key| self.ledger.cleared(key));
                if self.reexport_cyclic_at_firing && resolve_cleared {
                    self.counts.resumed_after_reexport_break += 1;
                }
            }
        }

        if historical == reference {
            return Observed::proceed(None);
        }

        self.finding = Some(Mismatch {
            checkpoint: self.checkpoint,
            query: query.clone(),
            historical,
            reference,
            standard: Standard::Fresh,
        });
        Observed::stop(None)
    }
}
