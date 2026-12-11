//! Runs comparisons for every seed and round-robin mutated descendants.
//!
//! Mismatches and caught panics save the scenario as JSON for `just
//! fuzz-replay-semantic` before failing. Aborts and hangs never reach
//! reporting, so they rely on the text artifact written before each operation.
//! Each scenario then runs again to check that its execution is deterministic.
//! The campaign neither shrinks failures nor maintains its own corpus. Report
//! descendant counts separately because seed coverage cannot show whether
//! mutations reach comparisons.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use mutatis::Session;

use crate::fuzz::corpus;
use crate::fuzz::oracle::compare::Compare;
use crate::fuzz::oracle::compare::Counts;
use crate::fuzz::oracle::compare::Fresh;
use crate::fuzz::oracle::compare::Mismatch;
use crate::fuzz::oracle::compare::Record;
use crate::fuzz::oracle::compare::Recording;
use crate::fuzz::oracle::compare::Reference;
use crate::fuzz::oracle::reduce;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::seed_corpus;
use crate::fuzz::Runner;
use crate::fuzz::ScenarioMutator;
use crate::recovery;

/// The result of one scenario comparison. Reporting stays separate so callers can inspect findings without panicking.
#[derive(Debug)]
pub(crate) enum Outcome {
    Clean(Counts),
    Mismatch(Mismatch),
    Panicked(String),
}

/// Coverage and execution totals from one campaign run.
#[derive(Debug, Default)]
pub(crate) struct Summary {
    pub(crate) scenarios: usize,
    pub(crate) seeds: Counts,
    /// Separate mutation coverage, which confirms that descendants reach comparisons.
    pub(crate) descendants: Counts,
    pub(crate) descendant_scenarios: usize,
    pub(crate) exhausted: usize,
    pub(crate) elapsed: Duration,
    pub(crate) seed_firings: Firings,
    pub(crate) descendant_firings: Firings,
    /// Firings whose `recovery::Site` has no key, seeds and descendants
    /// together. `Fallbacks` never clears such a firing, so each one skips
    /// every later comparison of its scenario without a failure.
    pub(crate) keyless_firings: Firings,
    /// Scenarios, seeds and descendants, run twice to the same observations
    /// and firings.
    pub(crate) deterministic: usize,
}

impl Summary {
    pub(crate) fn render(&self) -> String {
        format!(
            "scenarios {} seeds + {} descendants ({} mutations exhausted, {} replayed deterministically) in {:?}\n\
             seeds:       {}\n\
             descendants: {}\n\
             seed firings:       {}\n\
             descendant firings: {}\n\
             keyless firings:    {}",
            self.scenarios,
            self.descendant_scenarios,
            self.exhausted,
            self.deterministic,
            self.elapsed,
            render_counts(&self.seeds),
            render_counts(&self.descendants),
            self.seed_firings.render(),
            self.descendant_firings.render(),
            self.keyless_firings.render(),
        )
    }

    pub(crate) fn add(&mut self, other: &Summary) {
        self.scenarios += other.scenarios;
        self.seeds.add(&other.seeds);
        self.descendants.add(&other.descendants);
        self.descendant_scenarios += other.descendant_scenarios;
        self.exhausted += other.exhausted;
        self.elapsed += other.elapsed;
        self.seed_firings.add(&other.seed_firings);
        self.descendant_firings.add(&other.descendant_firings);
        self.keyless_firings.add(&other.keyless_firings);
        self.deterministic += other.deterministic;
    }
}

/// Cycle-handler firings per handler, historical and reference together.
/// Handlers are named as in `recovery::fired()` entries, the text before the
/// key's parenthesis: `semantic_index` or `Package::resolve`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Firings(BTreeMap<String, usize>);

impl Firings {
    /// Adds the firings of the scenario that ran last, which are all of
    /// `recovery::fired()` because each run resets the log first.
    fn add_last_scenario(&mut self) {
        for entry in recovery::fired() {
            self.record(&entry);
        }
    }

    /// Like [`Firings::add_last_scenario()`], counting only the firings whose
    /// `recovery::Site` has no key.
    fn add_last_scenario_keyless(&mut self) {
        let fired = recovery::fired();
        let sites = recovery::sites(0..fired.len());
        for (entry, site) in fired.iter().zip(sites) {
            if site.key.is_none() {
                self.record(entry);
            }
        }
    }

    fn record(&mut self, entry: &str) {
        let handler = match entry.split_once('(') {
            Some((handler, _)) => handler,
            None => entry,
        };
        *self.0.entry(handler.to_string()).or_default() += 1;
    }

    pub(crate) fn add(&mut self, other: &Firings) {
        for (handler, count) in &other.0 {
            *self.0.entry(handler.clone()).or_default() += count;
        }
    }

    pub(crate) fn count(&self, handler: &str) -> usize {
        self.0.get(handler).copied().unwrap_or(0)
    }

    pub(crate) fn handlers(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub(crate) fn render(&self) -> String {
        let handlers: Vec<String> = self
            .0
            .iter()
            .map(|(handler, count)| format!("{handler} {count}"))
            .collect();
        handlers.join(", ")
    }
}

pub(crate) fn render_counts(counts: &Counts) -> String {
    let variants: Vec<String> = counts
        .variants()
        .iter()
        .map(|(name, variant)| format!("{name} {}/{}", variant.compared, variant.reached))
        .collect();
    format!(
        "reached {} ({}), compared {} (after edit {}, resumed {}: {} after a cycle break ({} of a re-export cycle), {} with a cycle left), cold entry under recovery {}, library cycle resolutions {}, skipped {} historical + {} reference",
        counts.reached_total(),
        variants.join(", "),
        counts.compared_total(),
        counts.compared_after_edit,
        counts.resumed,
        counts.resumed_after_break,
        counts.resumed_after_reexport_break,
        counts.resumed_model_cyclic,
        counts.compared_cold_entry_recovery,
        counts.checked_library_cycle,
        counts.skipped_historical,
        counts.skipped_reference,
    )
}

/// Runs the campaign over the generated seed corpus for `seed`, where about
/// half of the scenarios start with source, loader or re-export cycles.
pub(crate) fn run(seed: u64, mutations: usize) -> Summary {
    run_corpus(seed_corpus(seed), seed, mutations)
}

/// Runs the campaign over [`corpus::recovery_free()`], whose seeds compare
/// every checkpoint, so descendants that stay acyclic compare theirs too.
pub(crate) fn run_recovery_free(seed: u64, mutations: usize) -> Summary {
    run_corpus(corpus::recovery_free(), seed, mutations)
}

/// Compares every seed, then mutates entries round-robin so one seed cannot consume the budget. Mutations update corpus entries in place.
fn run_corpus(mut corpus: Vec<Scenario>, seed: u64, mutations: usize) -> Summary {
    let runner = Runner::open();
    let started = Instant::now();
    let mut summary = Summary::default();

    for scenario in &corpus {
        let (outcome, recording) = compare_recorded(&runner, scenario, Fresh);
        summary.seeds.add(&report(&runner, scenario, outcome));
        // Count before the replay resets the recovery log.
        summary.seed_firings.add_last_scenario();
        summary.keyless_firings.add_last_scenario_keyless();
        check_deterministic(&runner, scenario, &recording);
        summary.deterministic += 1;
        summary.scenarios += 1;
    }

    let mut session = Session::new().seed(seed);
    for round in 0..mutations {
        let entry = round % corpus.len();
        if session
            .mutate_with(&mut ScenarioMutator, &mut corpus[entry])
            .is_err()
        {
            summary.exhausted += 1;
            continue;
        }

        let (outcome, recording) = compare_recorded(&runner, &corpus[entry], Fresh);
        summary
            .descendants
            .add(&report(&runner, &corpus[entry], outcome));
        summary.descendant_firings.add_last_scenario();
        summary.keyless_firings.add_last_scenario_keyless();
        check_deterministic(&runner, &corpus[entry], &recording);
        summary.deterministic += 1;
        summary.descendant_scenarios += 1;
    }

    summary.elapsed = started.elapsed();
    summary
}

/// Runs `scenario` again in a fresh historical database, with the same query
/// order, and panics unless every observation and firing repeats `recording`.
/// Recovery legitimately depends on which key a query order repeats, so only
/// the same order must agree. This catches nondeterminism from hash order or
/// threads, not wrong answers.
fn check_deterministic(runner: &Runner, scenario: &Scenario, recording: &Recording) {
    let mut record = Record::default();
    let outcome = runner.check_observed(scenario, &mut record);
    if let Err(panic) = outcome {
        panic!(
            "panicked when replayed, not when first run\n{panic}\n{}",
            save_replay_input(runner, scenario)
        );
    }
    let replayed = Recording {
        observations: record.observations,
        fired: recovery::fired(),
    };
    if replayed == *recording {
        return;
    }

    let divergence = match recording
        .observations
        .iter()
        .zip(&replayed.observations)
        .position(|(first, second)| first != second)
    {
        Some(index) => format!(
            "observation {index}\n  first run: {:?}\n  replay:    {:?}",
            recording.observations[index], replayed.observations[index]
        ),
        None => format!(
            "observations {} and {}, firings\n  first run: {:?}\n  replay:    {:?}",
            recording.observations.len(),
            replayed.observations.len(),
            recording.fired,
            replayed.fired
        ),
    };
    panic!(
        "nondeterministic replay\n{}\n{divergence}\n{}{}",
        scenario.header(),
        scenario.render(),
        save_replay_input(runner, scenario),
    );
}

#[derive(Debug, Default)]
pub(crate) struct SweepSummary {
    files: usize,
    checked: usize,
    rejected: usize,
    counts: Counts,
}

impl SweepSummary {
    pub(crate) fn render(&self) -> String {
        format!(
            "sweep: {} files, {} checked, {} rejected\n{}",
            self.files,
            self.checked,
            self.rejected,
            render_counts(&self.counts),
        )
    }
}

/// Compares corpus scenarios against [`Fresh`] in sorted path order.
///
/// libFuzzer saves extensionless hash-named inputs. Decode and validation
/// failures are rejected just as in `execute_json()`, while read errors and
/// valid scenarios with mismatches or panics fail the sweep.
pub(crate) fn sweep(dir: &Path) -> SweepSummary {
    let runner = Runner::open();
    let paths = scenario_paths(dir);
    let mut summary = SweepSummary {
        files: paths.len(),
        ..SweepSummary::default()
    };

    for path in paths {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => panic!("cannot read {}: {err}", path.display()),
        };
        let scenario = match Scenario::from_json(&bytes) {
            Ok(scenario) => scenario,
            Err(err) => {
                summary.rejected += 1;
                eprintln!("rejected {}: {err:?}", path.display());
                continue;
            },
        };
        let outcome = compare(&runner, &scenario, Fresh);
        summary.counts.add(&report(&runner, &scenario, outcome));
        summary.checked += 1;
    }

    if summary.checked == 0 {
        panic!(
            "no valid scenarios in {}\n{}",
            dir.display(),
            summary.render()
        );
    }
    summary
}

fn scenario_paths(dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => panic!("cannot read {}: {err}", dir.display()),
    };

    let mut paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => panic!("cannot read an entry in {}: {err}", dir.display()),
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => panic!("cannot inspect {}: {err}", entry.path().display()),
        };
        if file_type.is_file() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    paths
}

/// Replays a saved scenario against `reference`, failing on a mismatch or
/// panic. Accepting a reference lets tests replay an injected mismatch. Prints
/// the comparison counts on a clean result, since "no mismatch" can mean
/// agreement or a recovery skip on every comparison.
pub(crate) fn replay<R: Reference>(scenario: &Scenario, reference: R) {
    let runner = Runner::open();
    let outcome = compare(&runner, scenario, reference);
    let counts = report(&runner, scenario, outcome);
    eprintln!("{}", render_counts(&counts));
}

/// Reduces a saved scenario that already mismatches under `Fresh`, then reports
/// the reduced mismatch and writes replayable JSON.
pub(crate) fn reduce_and_report(scenario: Scenario, seed: u64, shrink_iters: usize) {
    let runner = Runner::open();
    let reduction = reduce::reduce(&runner, scenario, seed, shrink_iters);
    if !reduction.shrink_panics.is_empty() {
        eprintln!(
            "reduction rejected {} shrink-time panic(s) rather than let them replace the mismatch:\n{}",
            reduction.shrink_panics.len(),
            reduction.shrink_panics.join("\n")
        );
    }
    report(
        &runner,
        &reduction.scenario,
        Outcome::Mismatch(reduction.finding),
    );
}

/// Return a mismatch before a later panic because the mismatch stops the comparison.
pub(super) fn compare<R: Reference>(runner: &Runner, scenario: &Scenario, reference: R) -> Outcome {
    let (outcome, _) = compare_recorded(runner, scenario, reference);
    outcome
}

/// Like [`compare()`], also returning what the historical execution observed.
fn compare_recorded<R: Reference>(
    runner: &Runner,
    scenario: &Scenario,
    reference: R,
) -> (Outcome, Recording) {
    let mut observer = Compare::new(scenario, reference);
    let outcome = runner.check_observed(scenario, &mut observer);
    let recording = observer.recording();

    if let Some(finding) = observer.finding() {
        return (Outcome::Mismatch(finding.clone()), recording);
    }
    let outcome = match outcome {
        Ok(()) => Outcome::Clean(observer.counts().clone()),
        Err(panic) => Outcome::Panicked(panic),
    };
    (outcome, recording)
}

/// Panics for a mismatch or execution panic after saving the scenario as replayable JSON.
fn report(runner: &Runner, scenario: &Scenario, outcome: Outcome) -> Counts {
    match outcome {
        Outcome::Clean(counts) => counts,
        Outcome::Mismatch(finding) => panic!(
            "semantic mismatch\n{}\n{}\n{}{}",
            scenario.header(),
            finding.render(),
            scenario.render(),
            save_replay_input(runner, scenario),
        ),
        Outcome::Panicked(panic) => panic!(
            "panicked during comparison\n{panic}\n{}",
            save_replay_input(runner, scenario)
        ),
    }
}

/// Writes replay JSON beside the runner's non-JSON text artifact. A write
/// failure stays in the failure message so it does not replace the finding.
fn save_replay_input(runner: &Runner, scenario: &Scenario) -> String {
    let path = runner.artifact_path().with_extension("json");
    match write_json(&path, scenario) {
        Ok(()) => format!("replay: just fuzz-replay-semantic {}", shell_quote(&path)),
        Err(err) => format!("no replay input: {err:?}"),
    }
}

fn write_json(path: &Path, scenario: &Scenario) -> anyhow::Result<()> {
    let json = scenario.to_json()?;
    std::fs::write(path, json).with_context(|| format!("failed to write {}", path.display()))
}

/// Quotes `path` for a POSIX shell so spaces and apostrophes remain part of one
/// argument.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::panic::AssertUnwindSafe;

    use stdext::result::ResultExt;

    use super::*;
    use crate::fuzz::oracle::compare::EmptyReference;
    use crate::fuzz::oracle::handlers::Gaps;
    use crate::fuzz::oracle::handlers::Handlers;
    use crate::fuzz::oracle::observe::Observation;
    use crate::fuzz::panics::catch_quietly;
    use crate::fuzz::run::Checkpoint;

    const CAMPAIGN_SEEDS: Range<u64> = 0..5;

    const MUTATIONS_PER_SEED: usize = 200;

    /// Mutation makes exact counts unstable. Print coverage so a reached-but-uncompared variant exposes recovery, not scheduling, as the limit.
    ///
    /// Per-variant counts follow one seed's mutation walk chaotically, and a
    /// single walk can leave a variant in the tens. Several seeds with fewer
    /// mutations each make the sums steady enough to assert a floor of one
    /// comparison per variant and one firing per reachable cycle handler on
    /// generated descendants. The floor is one because counts move with every
    /// mutator change, while the failure being caught is a drop to zero.
    ///
    /// The recovery-free seeds compare every checkpoint, so they also fail
    /// the test when mutation stops comparing some query on their descendants.
    #[test]
    fn test_campaign_compares_seeds_and_descendants() {
        let mut summary = Summary::default();
        for seed in CAMPAIGN_SEEDS {
            let seed_summary = run(seed, MUTATIONS_PER_SEED);
            eprintln!("seed {seed}:\n{}", seed_summary.render());
            summary.add(&seed_summary);
        }
        eprintln!("all seeds:\n{}", summary.render());

        assert!(summary.seeds.compared_total() > 0);
        assert!(summary.descendants.compared_after_edit > 0);
        // A recovery only on the fresh side means the edited database missed
        // a cycle that a fresh one sees, which signals a stale dependency.
        assert_eq!(summary.seeds.skipped_reference, 0);
        assert_eq!(summary.descendants.skipped_reference, 0);
        assert_eq!(summary.keyless_firings, Firings::default());
        // Comparing again after a cycle is broken is what the resume rule in
        // `Fallbacks` exists for. A drop to zero means it skips them all.
        assert!(summary.descendants.resumed_after_break > 0);
        // Only a removed re-export edge breaks a re-export cycle, so this
        // floor fails when histories stop removing them or the edited
        // database keeps reading a `Package::resolve()` fallback after one.
        assert!(summary.seeds.resumed_after_reexport_break > 0);
        assert!(summary.descendants.resumed_after_reexport_break > 0);
        assert!(summary.descendants.compared_cold_entry_recovery > 0);
        assert!(summary.seeds.checked_library_cycle > 0);
        assert!(summary.descendants.checked_library_cycle > 0);
        assert_eq!(uncompared(&summary.descendants), Vec::<&str>::new());
        assert_eq!(
            Handlers::load().gaps(&summary.descendant_firings),
            Gaps::default()
        );

        let recovery_free = run_recovery_free(0, 200);
        eprintln!("recovery-free:\n{}", recovery_free.render());

        assert_eq!(recovery_free.seeds.skipped_historical, 0);
        assert_eq!(recovery_free.seeds.skipped_reference, 0);
        assert_eq!(recovery_free.descendants.skipped_reference, 0);
        assert_eq!(recovery_free.keyless_firings, Firings::default());
        assert!(recovery_free.descendants.resumed_after_break > 0);
        assert_eq!(uncompared(&recovery_free.seeds), Vec::<&str>::new());
        assert_eq!(uncompared(&recovery_free.descendants), Vec::<&str>::new());
    }

    /// Every seed corpus pairs its re-export cycle and its loader cycle with
    /// a matching cold entry, so each fires every reachable handler on its
    /// own, before any mutation.
    #[test]
    fn test_every_seed_corpus_fires_every_reachable_cycle_handler() {
        let handlers = Handlers::load();
        let gaps: Vec<(u64, Gaps)> = (0..20)
            .map(|seed| (seed, handlers.gaps(&run(seed, 0).seed_firings)))
            .filter(|(_, gaps)| *gaps != Gaps::default())
            .collect();

        assert_eq!(gaps, Vec::new());
    }

    /// A replay that observes something else than the first run is reported,
    /// and an identical one is not.
    #[test]
    fn test_a_replay_that_differs_from_the_first_run_is_reported() {
        let scenario = corpus::scenario("rename_and_undo_across_files");
        let runner = Runner::open();
        let (outcome, mut recording) = compare_recorded(&runner, &scenario, Fresh);
        assert!(matches!(outcome, Outcome::Clean(_)));

        check_deterministic(&runner, &scenario, &recording);

        recording.fired.push("semantic_index(a.R)".to_string());
        // Not `catch_quietly()`, which the replay's own `catch_quietly()`
        // disarms on return.
        let reported = std::panic::catch_unwind(AssertUnwindSafe(|| {
            check_deterministic(&runner, &scenario, &recording)
        }));
        let message = match reported {
            Err(payload) => match payload.downcast::<String>() {
                Ok(message) => *message,
                Err(_) => panic!("expected a formatted panic message"),
            },
            Ok(()) => panic!("expected the divergence to be reported"),
        };
        assert!(message.contains("nondeterministic replay"));
        assert!(message.contains("just fuzz-replay-semantic"));
    }

    fn uncompared(counts: &Counts) -> Vec<&'static str> {
        counts
            .variants()
            .into_iter()
            .filter(|(_, variant)| variant.compared == 0)
            .map(|(name, _)| name)
            .collect()
    }

    #[test]
    fn test_sweep_aggregates_counts_across_saved_scenarios() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let scenario = corpus::scenario("rename_and_undo_across_files");
        for name in ["rename.json", "90dab84cdfffdbfc9fcf0a6165df0324b85094f6"] {
            std::fs::write(dir.path().join(name), scenario.to_json()?)?;
        }
        std::fs::write(dir.path().join("README.md"), "not a scenario")?;
        let mut invalid = scenario.clone();
        invalid.initial.files.clear();
        std::fs::write(dir.path().join("invalid"), invalid.to_json()?)?;
        std::fs::create_dir(dir.path().join("nested.json"))?;

        let summary = sweep(dir.path());

        assert_eq!(summary.files, 4);
        assert_eq!(summary.checked, 2);
        assert_eq!(summary.rejected, 2);
        assert_eq!(summary.counts.lazy_lookup.reached, 12);
        assert_eq!(summary.counts.lazy_lookup.compared, 12);
        assert_eq!(summary.counts.compared_after_edit, 8);
        assert_eq!(summary.counts.resolve_at.reached, 0);
        assert_eq!(summary.counts.package_resolve.reached, 0);
        assert_eq!(summary.counts.skipped_historical, 0);
        assert_eq!(summary.counts.skipped_reference, 0);
        Ok(())
    }

    #[test]
    #[should_panic(expected = "no valid scenarios")]
    fn test_sweep_rejects_an_empty_directory() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("cannot create a temp dir: {err}"),
        };
        sweep(dir.path());
    }

    #[test]
    #[should_panic(expected = "no valid scenarios")]
    fn test_sweep_rejects_a_wholly_invalid_corpus() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("cannot create a temp dir: {err}"),
        };
        if let Err(err) = std::fs::write(dir.path().join("invalid"), "not a scenario") {
            panic!("cannot write input: {err}");
        }
        sweep(dir.path());
    }

    /// `EmptyReference` supplies a mismatch because fresh databases are expected to agree. This verifies that JSON preserves every comparison input and produces a deterministic finding, not that a real scenario mismatches.
    #[test]
    fn test_a_scenario_restored_from_json_reports_the_same_finding() {
        let scenario = corpus::scenario("rename_and_undo_across_files");
        let restored = from_json(&json(&scenario));

        let runner = Runner::open();
        let direct = finding(compare(&runner, &scenario, EmptyReference));
        let replayed = finding(compare(&runner, &restored, EmptyReference));

        assert_eq!(direct.checkpoint, Checkpoint::ColdEntry);
        assert_eq!(direct.query, scenario.cold_entry);
        let Observation::Definitions(definitions) = &direct.historical else {
            panic!("expected definitions");
        };
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name, "val_0");
        assert_eq!(direct.reference, Observation::Definitions(vec![]));

        assert_eq!(direct, replayed);
    }

    /// A reported finding must save replayable JSON because the text artifact cannot be loaded by the replay entry point.
    #[test]
    fn test_a_reported_finding_saves_a_replayable_scenario() {
        let scenario = corpus::scenario("rename_and_undo_across_files");
        let runner = Runner::open();
        let outcome = compare(&runner, &scenario, EmptyReference);

        let path = runner.artifact_path().with_extension("json");
        // Overwrite any earlier artifact so it cannot satisfy the assertions.
        if let Err(err) = std::fs::write(&path, "not a scenario") {
            panic!("failed to prepare {}: {err}", path.display());
        }

        let reported = catch_quietly(|| {
            report(&runner, &scenario, outcome);
        });

        let message = match reported {
            Err(message) => message,
            Ok(()) => panic!("expected the mismatch to be reported"),
        };
        assert!(message.contains("semantic mismatch"));
        assert!(message.contains(&format!("just fuzz-replay-semantic {}", shell_quote(&path))));

        let saved = match std::fs::read_to_string(&path) {
            Ok(saved) => saved,
            Err(err) => panic!("cannot read {}: {err}", path.display()),
        };
        assert_eq!(saved, json(&scenario));
        // `from_json()` runs the validation required by the replay entry point.
        assert_eq!(from_json(&saved).render(), scenario.render());
    }

    /// `Outcome::Panicked` must reach the same save-and-report path as a
    /// mismatch, not a separate one that could skip the JSON.
    #[test]
    fn test_a_panic_saves_a_replayable_scenario() {
        let scenario = corpus::scenario("rename_and_undo_across_files");
        let runner = Runner::open();
        let path = runner.artifact_path().with_extension("json");
        // Overwrite any earlier artifact so it cannot satisfy the assertions.
        if let Err(err) = std::fs::write(&path, "not a scenario") {
            panic!("failed to prepare {}: {err}", path.display());
        }

        let reported = catch_quietly(|| {
            report(&runner, &scenario, Outcome::Panicked("boom".to_string()));
        });

        let message = match reported {
            Err(message) => message,
            Ok(()) => panic!("expected the panic to be reported"),
        };
        assert!(message.contains("panicked during comparison"));
        assert!(message.contains("boom"));
        assert!(message.contains(&format!("just fuzz-replay-semantic {}", shell_quote(&path))));

        let saved = match std::fs::read_to_string(&path) {
            Ok(saved) => saved,
            Err(err) => panic!("cannot read {}: {err}", path.display()),
        };
        assert_eq!(saved, json(&scenario));
    }

    /// A write failure must still report the finding, naming the failure
    /// instead of a replay command that would not work.
    #[test]
    fn test_a_write_failure_is_reported_without_a_replay_hint() {
        let scenario = corpus::scenario("rename_and_undo_across_files");
        let runner = Runner::open();
        let outcome = compare(&runner, &scenario, EmptyReference);

        let path = runner.artifact_path().with_extension("json");
        // A directory at the JSON path makes `std::fs::write()` fail without touching the filesystem's permission bits.
        if let Err(err) = std::fs::remove_file(&path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                panic!("failed to clear {}: {err}", path.display());
            }
        }
        if let Err(err) = std::fs::create_dir(&path) {
            panic!("failed to create {}: {err}", path.display());
        }

        let reported = catch_quietly(|| {
            report(&runner, &scenario, outcome);
        });
        std::fs::remove_dir(&path).log_err();

        let message = match reported {
            Err(message) => message,
            Ok(()) => panic!("expected the mismatch to be reported"),
        };
        assert!(message.contains("semantic mismatch"));
        assert!(message.contains("no replay input:"));
        assert!(!message.contains("just fuzz-replay-semantic"));
    }

    fn finding(outcome: Outcome) -> Mismatch {
        match outcome {
            Outcome::Mismatch(finding) => finding,
            other => panic!("expected a mismatch, got {other:?}"),
        }
    }

    fn json(scenario: &Scenario) -> String {
        match scenario.to_json() {
            Ok(json) => json,
            Err(err) => panic!("{err:?}"),
        }
    }

    fn from_json(json: &str) -> Scenario {
        match Scenario::from_json(json.as_bytes()) {
            Ok(scenario) => scenario,
            Err(err) => panic!("{err:?}"),
        }
    }
}
