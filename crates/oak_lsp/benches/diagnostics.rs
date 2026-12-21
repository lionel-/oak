//! Diagnostics latency over a package corpus and generated workspaces.
//!
//! Run `just bench` for unretained measurements or `just bench-compare` with
//! Criterion baseline arguments for comparisons. All cases use the optimised
//! `bench` profile without debug assertions. Both recipes first populate the
//! fixtures through `just bench-fixtures`, in a separate process that only
//! uses the network for fixtures that are missing.
//!
//! `support/corpus.rs` describes the dplyr corpus and its fixtures.
//!
//! Most cases are end to end. They send editor notifications to an
//! `LspSession` and time until the main loop accepts the resulting
//! diagnostics, so they cover event handling, scheduling, the analysis pool,
//! and generation filtering. Timing stops at acceptance rather than at
//! settlement, which is only detected on a poll tick. Each iteration settles
//! afterwards, outside the measurement, so leftover work can't overlap the
//! next one.
//!
//! The `ctl.*` cases are controls. They call `generate_diagnostics()` on the
//! bench thread with no main loop or pool. When `one.cold` or `one.warm` moves
//! and its `ctl.*` counterpart doesn't, the change came from scheduling or
//! synchronisation rather than from diagnostics compute.
//!
//! The `ctl.*` and `one.*` cases target `R/mutate.R`, with the remaining dplyr
//! files as workspace context. The `all.*` cases cover every `.R` file under
//! `R/`. `burst` replays a burst of document churn over a small temporary
//! fixture instead of the corpus, with 1000 temporary documents.
//!
//! Case IDs are limited to 11 characters. Criterion wraps `id` onto its own
//! line when `"diagnostics/".len() + id.len()` exceeds 23, breaking the
//! one-line-per-case output from `just bench`.
//!
//! `OAK_MAX_ANALYSIS_THREADS` pins the analysis pool's worker count for the
//! end-to-end cases. The `ctl.*` cases run on the bench thread and ignore it.
//!
//! Diagnostics resolve base symbols through the session scopes, which an
//! embedding host like Ark reads from its R session at each `ReadConsole`.
//! The benchmark reads the same scopes once from an R subprocess, while
//! package resolution remains pinned to the fixture library.
//!
//! The `fact.*` and `sess.*` cases are controls over a generated script of
//! about 3000 lines in its own workspace, which attaches the fixture imports
//! and calls their exports and base functions. `fact.*` checks unknown names
//! against Oak's package facts, as hosts without an R session do; `sess.*`
//! checks them against the session scopes. The fact-based check asks Oak's
//! resolver once per checked name, so the pair measures that cost. Fact mode
//! needs the default search path's packages with known exports: stubs of
//! them are written beside the fixture library, and their export names are
//! the names R's attached package environments bind.
//!
//! The `later.*` cases are a regression bench for the whole fact-based pass
//! over a generated testthat helper, `tests/testthat/helper-early.R`, which
//! loads before 50 other helpers that each attach packages. Every open use in
//! a function body of the early helper rewalks the later helpers' attaches.
//! The `later3.*` cases diagnose the same helper before only three later
//! helpers, which attach the same packages, so the gap between the two pairs
//! is the cost of having 47 more later helpers: rewalking their attaches, but
//! also searching their definition layers for each unresolved use and
//! checking their effects in the unknown-names gate. In the cold cases it
//! also includes indexing them. Neither pair is comparable with `fact.*`,
//! whose script and workspace differ.
//!
//! The `g*` controls diagnose one script in a generated `source()` graph.
//! `.cold` times the first pass after scanning and opening the target; `.warm`
//! repeats the pass in the same revision. Both use package facts, not session
//! scopes. Each gap measures the extra graph elements with the same lookup
//! workload (fan-out also adds `source()` statements to the target):
//!
//! - `gin50.*` vs `gin3.*`: 47 more scripts attach packages and source the target.
//! - `grep50.*` vs `grep3.*`: 47 more calls from one script, with writes between calls.
//! - `gdep20.*` vs `gdep3.*`: 17 more sourcing ancestors in a chain.
//! - `glat4.*` vs `glat2.*`: two more three-file levels, all-to-all between levels.
//! - `gout50.*` vs `gout3.*`: the target sources 47 more scripts before using their names.
//!
//! The `lookup.*` cases are a mixed workload, not a general control. They
//! diagnose a generated script of about 900 lines in its own workspace, with
//! package facts and base resolved as for the `g*` cases. The script passes
//! local functions, and a few local numbers, to `lapply()` and base's other
//! mappers (`sapply()`, `vapply()`, `Map()`, `Reduce()`, `Filter()`) and
//! names local functions in strings to `do.call()`, at file scope, in
//! functions and in a nested function. No argument names a writer. Each of
//! these calls looks its callee up in the packages, because the declaration
//! looks a function up at an argument and the index records that lookup,
//! which the other cases hardly exercise. `.cold` times the first pass after
//! scanning and opening the script; `.warm` repeats the pass in the same
//! revision.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use aether_path::FilePath;
use aether_r_process::find_r_home;
use aether_r_process::r_executable;
use aether_r_process::run_text;
use aether_r_process::RunOptions;
use anyhow::anyhow;
use biome_rowan::TextSize;
use corpus::corpus_db;
use corpus::corpus_harness;
use corpus::document_versions;
use corpus::end_session;
use corpus::measure;
use corpus::missing_fixture;
use corpus::read_source;
use corpus::register_fixture_imports;
use corpus::scan_workspace;
use corpus::session_runtime;
use corpus::Fixtures;
use criterion::measurement::WallTime;
use criterion::BatchSize;
use criterion::BenchmarkGroup;
use criterion::Criterion;
use criterion::SamplingMode;
use oak_core::is_r_file;
use oak_db::connected_deferred_reload;
use oak_db::workspace_analysis_limit;
use oak_db::workspace_files;
use oak_db::DbInputs;
use oak_db::Name;
use oak_db::OakDatabase;
use oak_db::SourceDb;
use oak_ide::rename;
use oak_lsp::harness::LspHarness;
use oak_lsp::harness::LspSession;
use oak_scan::DbScan;
use oak_semantic::semantic_index::OccurrenceUses;
use oak_source::SourceCache;
use tokio::runtime::Runtime;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::DiagnosticSeverity;
use walkdir::WalkDir;

#[path = "../tests/support/burst_replay.rs"]
mod burst_replay;
#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/source_graph.rs"]
mod source_graph;

/// Representative diagnostics target with nested functions and tidy-eval that
/// clone `DiagnosticContext`.
const TARGET: &str = "R/mutate.R";

/// A file changed by cases that must not edit the diagnostic target.
const UNRELATED: &str = "R/across.R";

/// At `BurstConfig::DEFAULT` size the replay finishes in a few milliseconds,
/// too little backlog for refresh scheduling to dominate the timing. 1000
/// temporaries queue 3000 revision-advancing events ahead of the main loop.
const BURST: burst_replay::BurstConfig = burst_replay::BurstConfig {
    temporaries: 1000,
    ..burst_replay::BurstConfig::DEFAULT
};

/// The generated script of the `fact.*` and `sess.*` cases, in its own
/// workspace under the fixtures root.
const SCRIPT: &str = "script.R";

/// Six lines each, so the script runs to about 3000 lines.
const SCRIPT_BLOCKS: usize = 500;

/// The workspace of the `lookup.*` cases under the fixtures root. Its script
/// is [`SCRIPT`].
const LOOKUP_WORKSPACE: &str = "lookup";

/// 22 lines and 14 mapper or `do.call()` calls each.
const LOOKUP_BLOCKS: usize = 40;

/// Fixture imports the script attaches. Its blocks call one export of each.
const SCRIPT_ATTACHES: [&str; 5] = ["cli", "glue", "rlang", "tibble", "vctrs"];

/// The diagnosed helper of the `later.*` cases. testthat sources support
/// files in byte-wise basename order, so it loads before every
/// `helper-later-NNN.R`.
const EARLY_HELPER: &str = "tests/testthat/helper-early.R";

/// Function definitions in [`EARLY_HELPER`].
const EARLY_HELPER_BLOCKS: usize = 300;

/// Lines of [`EARLY_HELPER`] before its first block.
const EARLY_HELPER_HEADER: [&str; 2] = ["library(R6)", "library(magrittr)"];

/// Fixture imports the later helpers attach, three per helper in rotation.
const LATER_HELPER_ATTACHES: [&str; 9] = [
    "cli",
    "glue",
    "rlang",
    "tibble",
    "vctrs",
    "pillar",
    "lifecycle",
    "generics",
    "tidyselect",
];

/// How many helpers load after [`EARLY_HELPER`].
#[derive(Clone, Copy)]
enum LaterHelpers {
    /// The `later.*` cases.
    Many,
    /// The `later3.*` baseline. Three helpers attach every package of
    /// [`LATER_HELPER_ATTACHES`], so [`EARLY_HELPER`] has the same
    /// diagnostics as with [`Self::Many`].
    Few,
}

impl LaterHelpers {
    fn count(self) -> usize {
        match self {
            LaterHelpers::Many => 50,
            LaterHelpers::Few => 3,
        }
    }
}

/// Exports of the `testthat` stub, which testthat's loader attaches for
/// files under `tests/testthat/`.
const TESTTHAT_EXPORTS: [&str; 3] = ["expect_equal", "expect_true", "test_that"];

/// How diagnostics decide whether a name is defined.
#[derive(Clone, Copy)]
enum NameCheck {
    /// Against the R session's scopes.
    Session,
    /// Against Oak's package facts, which apply while no session scopes are
    /// set.
    Facts,
}

type KeyDiagnosticFields<'a> = (&'a str, Option<DiagnosticSeverity>, (u32, u32), (u32, u32));

const WARN: Option<DiagnosticSeverity> = Some(DiagnosticSeverity::WARNING);

/// Expected diagnostics for `R/mutate.R`. The session resolves the base
/// symbols dplyr relies on, so a correct pass over this file reports nothing
/// and any entry here means symbol resolution regressed.
const EXPECTED_TARGET_DIAGNOSTICS: &[KeyDiagnosticFields<'static>] = &[];

/// Counts used by [`bench_all_cold()`] and [`bench_all_warm()`]. Full
/// diagnostic tuples would add about 200 lines after `rustfmt`. These counts
/// detect additions, removals, path changes, and severity changes, but not
/// message or range changes.
type DiagnosticCountByPath<'a> = (&'a str, Option<DiagnosticSeverity>, usize);

/// Expected diagnostics for the pinned corpus, grouped by path and severity.
/// They are known resolution gaps: `vec_order_radix` is not exported by vctrs
/// 0.6.5, and the other missing names belong to `base`, `utils`, or packages
/// listed only in dplyr's `Suggests`.
const EXPECTED_ALL_DIAGNOSTIC_COUNTS: &[DiagnosticCountByPath<'static>] = &[
    ("arrange.R", None, 2),
    ("arrange.R", WARN, 1),
    ("colwise.R", None, 2),
    ("compat-dbplyr.R", None, 4),
    ("conditions.R", None, 1),
    ("deprec-dbi.R", None, 10),
    ("deprec-src-local.R", None, 1),
    ("doc-methods.R", None, 2),
    ("nth-value.R", WARN, 1),
    ("order-by.R", WARN, 2),
    ("progress.R", None, 1),
    ("src-dbi.R", None, 2),
];

/// The scan includes R files under `archive/`, not just package sources.
const CORPUS_R_FILES: usize = 219;

fn main() {
    let fixtures = Fixtures::new();

    if std::env::args().any(|arg| arg == "--populate") {
        if let Err(err) = fixtures
            .populate()
            .and_then(|()| source_graph::populate(&fixtures))
        {
            eprintln!("Failed to populate bench fixtures: {err:?}");
            std::process::exit(1);
        }
        return;
    }

    let cache = fixtures.open_source_cache();
    let runtime = session_runtime();

    // Prime Salsa's ingredient-index lookup before collecting measurements.
    let (mut world, target) = setup(&fixtures, &cache);
    assert_diagnostics(&world.diagnose(&target, world.snapshot()).unwrap());
    assert_undefined_symbol_reported(&mut world, &fixtures);
    drop(world);
    assert_session_reports_undefined_symbol(&runtime, &fixtures, &cache);
    assert_archived_reloads_stay_local(&fixtures, &cache);

    if let Err(err) = fixtures.write_script_fixtures() {
        panic!("Failed to write the script fixtures: {err:?}");
    }
    let script = script_source();
    assert_script_cases_report_nothing(&fixtures, &cache, &script);
    assert_fact_check_reports_unknown_name(&fixtures, &cache, &script);

    if let Err(err) = fixtures.write_helper_fixtures() {
        panic!("Failed to write the helper fixtures: {err:?}");
    }
    let helper = early_helper_source();
    let helper_expected = early_helper_expected_diagnostics();
    for later in [LaterHelpers::Many, LaterHelpers::Few] {
        let (world, target) = helper_setup(&fixtures, &cache, &helper, later);
        assert_helper_diagnostics(
            &world.diagnose(&target, world.snapshot()).unwrap(),
            &helper_expected,
        );
    }

    if let Err(err) = fixtures.write_lookup_fixture() {
        panic!("Failed to write the lookup fixture: {err:?}");
    }
    let lookup = lookup_script_source();
    assert_lookup_diagnostics(&fixtures, &cache, &lookup);
    assert_published_lookups(&fixtures, &cache, &lookup);

    let files = match fixtures.r_files() {
        Ok(files) => files,
        Err(err) => panic!("Failed to discover the corpus R files: {err:?}"),
    };
    let relative_paths = fixtures.relative_r_paths(&files);

    // Corpus iterations are expensive. `--sample-size` overrides ten samples.
    let mut criterion = Criterion::default().sample_size(10).configure_from_args();

    // Each group starts from Criterion's configuration. Isolate the longer
    // `all.*` window so it does not extend the single-target cases.

    let mut group = criterion.benchmark_group("diagnostics");
    // Starting sessions and rebuilding corpus databases prevents triangular
    // sampling from fitting the measurement window.
    group.sampling_mode(SamplingMode::Flat);
    bench_control_snapshot(&mut group, &fixtures, &cache);
    bench_control_cold(&mut group, &fixtures, &cache);
    bench_control_warm(&mut group, &fixtures, &cache);
    bench_one_cold(&mut group, &runtime, &fixtures, &cache);
    bench_one_warm(&mut group, &runtime, &fixtures, &cache);
    bench_edit(&mut group, &runtime, &fixtures, &cache);
    bench_open(&mut group, &runtime, &fixtures, &cache);
    bench_symbol(&mut group, &runtime, &fixtures, &cache);
    bench_burst(&mut group, &runtime);
    bench_script_cold(&mut group, &fixtures, &cache, &script, NameCheck::Session);
    bench_script_warm(&mut group, &fixtures, &cache, &script, NameCheck::Session);
    bench_script_cold(&mut group, &fixtures, &cache, &script, NameCheck::Facts);
    bench_script_warm(&mut group, &fixtures, &cache, &script, NameCheck::Facts);
    bench_helper_cold(&mut group, &fixtures, &cache, &helper, LaterHelpers::Many);
    bench_helper_warm(&mut group, &fixtures, &cache, &helper, LaterHelpers::Many);
    bench_helper_cold(&mut group, &fixtures, &cache, &helper, LaterHelpers::Few);
    bench_helper_warm(&mut group, &fixtures, &cache, &helper, LaterHelpers::Few);
    source_graph::bench(&mut group, &fixtures, &cache);
    bench_lookup(&mut group, &fixtures, &cache, &lookup);
    group.finish();

    let mut group = criterion.benchmark_group("diagnostics");
    group.sampling_mode(SamplingMode::Flat);
    // At about 300 ms per full-corpus iteration, ten samples do not fit the
    // default 3 s.
    group.measurement_time(Duration::from_secs(6));
    bench_all_cold(
        &mut group,
        &runtime,
        &fixtures,
        &cache,
        &files,
        &relative_paths,
    );
    bench_all_warm(
        &mut group,
        &runtime,
        &fixtures,
        &cache,
        &files,
        &relative_paths,
    );
    group.finish();

    criterion.final_summary();
}

/// Control: the per-task clone the main loop pays before a pass even starts.
fn bench_control_snapshot(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    group.bench_function("ctl.snap", |bencher| {
        let (world, target) = setup(fixtures, cache);
        assert_diagnostics(&world.diagnose(&target, world.snapshot()).unwrap());

        bencher.iter(|| world.snapshot());
    });
}

/// Control: the first pass on a prepared database, on the bench thread: parse,
/// index, and the pass itself.
fn bench_control_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    group.bench_function("ctl.cold", |bencher| {
        bencher.iter_batched_ref(
            || setup(fixtures, cache),
            |(world, target)| {
                let diagnostics = world.diagnose(target, world.snapshot()).unwrap();
                assert_diagnostics(&diagnostics);
            },
            // Each prepared corpus database is too large to batch.
            BatchSize::PerIteration,
        );
    });
}

/// Control: the target again in the same revision, against warm memos, on the
/// bench thread.
fn bench_control_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    group.bench_function("ctl.warm", |bencher| {
        let (world, target) = setup(fixtures, cache);
        assert_diagnostics(&world.diagnose(&target, world.snapshot()).unwrap());

        bencher.iter(|| {
            let diagnostics = world.diagnose(&target, world.snapshot()).unwrap();
            assert_diagnostics(&diagnostics);
        });
    });
}

/// The target's first diagnostics after startup: the `didOpen` handler, the
/// scheduler, and a pass on a pool thread. Startup has already scanned and
/// warmed the workspace index, as it has by the time a user opens a file.
fn bench_one_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let target = fixtures.dplyr().join(TARGET);
    let contents = read_source(&target);

    group.bench_function("one.cold", |bencher| {
        bencher.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let mut session = start_session(runtime, fixtures, cache);
                let (diagnostics, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_open(&target, &contents);
                    session.wait_for_accepted_diagnostics(&target, 0).await
                });
                assert_diagnostics(&diagnostics);
                total += elapsed;
                end_session(runtime, session);
            }
            total
        });
    });
}

/// Change the target without altering its text. The revision advances, so the
/// target re-parses and its pass reruns against otherwise warm memos. This is
/// the single-file counterpart of `all.warm`.
fn bench_one_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let target = fixtures.dplyr().join(TARGET);
    let contents = read_source(&target);

    group.bench_function("one.warm", |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session_with_target(runtime, fixtures, cache);
            let mut total = Duration::ZERO;
            for version in document_versions(iters) {
                let (diagnostics, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_change(&target, &contents, version);
                    session
                        .wait_for_accepted_diagnostics(&target, version)
                        .await
                });
                assert_diagnostics(&diagnostics);
                total += elapsed;
            }
            end_session(runtime, session);
            total
        });
    });
}

/// Edit the target and wait for its refresh. The edit alternates between
/// appending a comment and restoring the original, so every iteration changes
/// the text while one session serves every iteration of a sample.
fn bench_edit(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let target = fixtures.dplyr().join(TARGET);
    let original = read_source(&target);
    let edited = format!("{original}\n# A comment\n");

    group.bench_function("one.edit", |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session_with_target(runtime, fixtures, cache);
            let mut total = Duration::ZERO;
            for version in document_versions(iters) {
                let contents = if version % 2 == 1 { &edited } else { &original };
                let (diagnostics, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_change(&target, contents, version);
                    session
                        .wait_for_accepted_diagnostics(&target, version)
                        .await
                });
                assert_diagnostics(&diagnostics);
                total += elapsed;
            }
            end_session(runtime, session);
            total
        });
    });
}

/// An unrelated file opens with its on-disk contents. No symbol changes, but
/// the revision advances, so the target is refreshed along with the new
/// buffer. The close that resets the next iteration is not measured.
fn bench_open(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let target = fixtures.dplyr().join(TARGET);
    let unrelated = fixtures.dplyr().join(UNRELATED);
    let contents = read_source(&unrelated);

    group.bench_function("one.open", |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session_with_target(runtime, fixtures, cache);
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let (accepted, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_open(&unrelated, &contents);
                    session
                        .wait_for_all_accepted_diagnostics(&[(&target, 0), (&unrelated, 0)])
                        .await
                });
                assert_diagnostics(&accepted[0]);
                total += elapsed;
                close_document(runtime, &mut session, &unrelated);
            }
            end_session(runtime, session);
            total
        });
    });
}

/// Open a new file that defines a top-level symbol, invalidating the
/// workspace symbols the target pass reads. Each iteration opens a fresh
/// path, so none resurrects a buffer closed by an earlier iteration.
fn bench_symbol(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let target = fixtures.dplyr().join(TARGET);

    group.bench_function("one.symbol", |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session_with_target(runtime, fixtures, cache);
            let mut total = Duration::ZERO;
            for iteration in 0..iters {
                let path = fixtures
                    .dplyr()
                    .join(format!("R/zzz-bench-new-symbol-{iteration}.R"));
                let (accepted, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_open(&path, "bench_new_symbol <- function() NULL\n");
                    session
                        .wait_for_all_accepted_diagnostics(&[(&target, 0), (&path, 0)])
                        .await
                });
                assert_diagnostics(&accepted[0]);
                total += elapsed;
                close_document(runtime, &mut session, &path);
            }
            end_session(runtime, session);
            total
        });
    });
}

/// Measure final recurring-document diagnostics and probe completion, not full
/// settlement. Concurrent workspace scans and source ingestion may outlast
/// this endpoint. The `burst` integration test reports settlement time as well
/// so work outside the measured interval remains visible.
fn bench_burst(group: &mut BenchmarkGroup<'_, WallTime>, runtime: &Runtime) {
    group.bench_function("burst", |bencher| {
        bencher.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let fixture = burst_replay::Fixture::new();
                let mut replay = runtime.block_on(burst_replay::Replay::start(&fixture, BURST));
                replay.enqueue_burst(&fixture);

                let start = Instant::now();
                runtime.block_on(replay.drive_to_endpoint(&fixture));
                total += start.elapsed();

                runtime.block_on(replay.settle());
                replay.assert_final_state(&fixture);
                end_session(runtime, replay.session);
            }
            total
        });
    });
}

/// Control: the script's first pass on a prepared database, on the bench
/// thread: parse, index, and the pass itself.
fn bench_script_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
    script: &str,
    check: NameCheck,
) {
    let id = match check {
        NameCheck::Session => "sess.cold",
        NameCheck::Facts => "fact.cold",
    };
    group.bench_function(id, |bencher| {
        bencher.iter_batched_ref(
            || script_setup(fixtures, cache, script, check),
            |(world, target)| {
                let diagnostics = world.diagnose(target, world.snapshot()).unwrap();
                assert_eq!(key_fields(&diagnostics), []);
            },
            BatchSize::PerIteration,
        );
    });
}

/// Control: the script again in the same revision, on the bench thread. Salsa
/// memos are warm, but the diagnostics pass itself, including each name check,
/// runs again.
fn bench_script_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
    script: &str,
    check: NameCheck,
) {
    let id = match check {
        NameCheck::Session => "sess.warm",
        NameCheck::Facts => "fact.warm",
    };
    group.bench_function(id, |bencher| {
        let (world, target) = script_setup(fixtures, cache, script, check);
        world.diagnose(&target, world.snapshot()).unwrap();

        bencher.iter(|| {
            let diagnostics = world.diagnose(&target, world.snapshot()).unwrap();
            assert_eq!(key_fields(&diagnostics), []);
        });
    });
}

/// The early helper's first pass on a prepared database, on the bench thread.
/// Includes indexing the later helpers whose attaches it walks. `main()`
/// checks the pass's diagnostics once at startup.
fn bench_helper_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
    helper: &str,
    later: LaterHelpers,
) {
    let id = match later {
        LaterHelpers::Many => "later.cold",
        LaterHelpers::Few => "later3.cold",
    };
    group.bench_function(id, |bencher| {
        bencher.iter_batched_ref(
            || helper_setup(fixtures, cache, helper, later),
            |(world, target)| world.diagnose(target, world.snapshot()).unwrap(),
            BatchSize::PerIteration,
        );
    });
}

/// The early helper again in the same revision, on the bench thread. The
/// per-use walks are untracked, so each pass reruns them. `main()` checks the
/// pass's diagnostics once at startup.
fn bench_helper_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
    helper: &str,
    later: LaterHelpers,
) {
    let id = match later {
        LaterHelpers::Many => "later.warm",
        LaterHelpers::Few => "later3.warm",
    };
    group.bench_function(id, |bencher| {
        let (world, target) = helper_setup(fixtures, cache, helper, later);
        world.diagnose(&target, world.snapshot()).unwrap();

        bencher.iter(|| world.diagnose(&target, world.snapshot()).unwrap());
    });
}

/// Open every corpus file at once, as when an editor restores a session, and
/// wait until each has published. Every `didOpen` advances the revision and
/// refreshes all files opened so far, so this includes keyed replacement in
/// the pool under a burst.
fn bench_all_cold(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
    files: &[PathBuf],
    relative_paths: &[String],
) {
    let contents: Vec<String> = files.iter().map(|file| read_source(file)).collect();
    let targets: Vec<(&Path, i32)> = files.iter().map(|file| (file.as_path(), 0)).collect();

    group.bench_function("all.cold", |bencher| {
        bencher.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let mut session = start_session(runtime, fixtures, cache);
                let (accepted, elapsed) = measure(runtime, &mut session, async |session| {
                    for (file, contents) in files.iter().zip(&contents) {
                        session.send_did_open(file, contents);
                    }
                    session.wait_for_all_accepted_diagnostics(&targets).await
                });
                assert_all_accepted(relative_paths, &accepted);
                total += elapsed;
                end_session(runtime, session);
            }
            total
        });
    });
}

/// With every corpus file open and diagnosed, change `UNRELATED` without
/// altering its text. The revision advances and every open file refreshes:
/// that one re-parses and the rest revalidate warm memos.
fn bench_all_warm(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
    files: &[PathBuf],
    relative_paths: &[String],
) {
    let contents: Vec<String> = files.iter().map(|file| read_source(file)).collect();
    let unrelated = fixtures.dplyr().join(UNRELATED);
    let unrelated_contents = read_source(&unrelated);

    group.bench_function("all.warm", |bencher| {
        bencher.iter_custom(|iters| {
            let mut session = start_session(runtime, fixtures, cache);
            runtime.block_on(async {
                for (file, contents) in files.iter().zip(&contents) {
                    session.send_did_open(file, contents);
                }
                session.settle().await;
            });

            let mut total = Duration::ZERO;
            for version in document_versions(iters) {
                let targets: Vec<(&Path, i32)> = files
                    .iter()
                    .map(|file| (file.as_path(), if *file == unrelated { version } else { 0 }))
                    .collect();
                let (accepted, elapsed) = measure(runtime, &mut session, async |session| {
                    session.send_did_change(&unrelated, &unrelated_contents, version);
                    session.wait_for_all_accepted_diagnostics(&targets).await
                });
                assert_all_accepted(relative_paths, &accepted);
                total += elapsed;
            }
            end_session(runtime, session);
            total
        });
    });
}

fn close_document(runtime: &Runtime, session: &mut LspSession, path: &Path) {
    session.send_did_close(path);
    runtime.block_on(session.settle());
}

/// A database over the fixture corpus with the target open, before any pass.
fn setup(fixtures: &Fixtures, cache: &SourceCache) -> (LspHarness, FilePath) {
    match build_world(fixtures, cache) {
        Ok(world) => world,
        Err(err) => panic!("Failed to build the bench world: {err:?}"),
    }
}

/// A settled session over the fixture corpus with no document open.
fn start_session(runtime: &Runtime, fixtures: &Fixtures, cache: &SourceCache) -> LspSession {
    let harness = match build_world_base(fixtures, cache) {
        Ok(harness) => harness,
        Err(err) => panic!("Failed to build the bench world: {err:?}"),
    };
    runtime.block_on(harness.start(&[]))
}

/// A settled session with the target open and diagnosed once.
fn start_session_with_target(
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) -> LspSession {
    let mut session = start_session(runtime, fixtures, cache);
    let target = fixtures.dplyr().join(TARGET);

    runtime.block_on(async {
        session.send_did_open(&target, &read_source(&target));
        assert_diagnostics(&session.wait_for_accepted_diagnostics(&target, 0).await);
        session.settle().await;
    });

    session
}

fn build_world(fixtures: &Fixtures, cache: &SourceCache) -> anyhow::Result<(LspHarness, FilePath)> {
    let mut world = build_world_base(fixtures, cache)?;

    let target = fixtures.workspace_path(TARGET);
    world.prepare_document(&target, read_source(&fixtures.dplyr().join(TARGET)))?;

    Ok((world, target))
}

/// Initialize shared scan, package, and console-scope state without opening
/// editor buffers, which each case controls.
fn build_world_base(fixtures: &Fixtures, cache: &SourceCache) -> anyhow::Result<LspHarness> {
    let mut world = corpus_harness(fixtures, cache)?;
    world.set_session_scopes(session_scopes().clone());
    Ok(world)
}

/// A database over the script workspace with the script open as `source`,
/// before any pass. Both checks get the same database, including the default
/// packages' export names, so the cases differ only in how names are checked.
fn script_setup(
    fixtures: &Fixtures,
    cache: &SourceCache,
    source: &str,
    check: NameCheck,
) -> (LspHarness, FilePath) {
    match build_script_world(fixtures, cache, fixtures.script_workspace(), source, check) {
        Ok(world) => world,
        Err(err) => panic!("Failed to build the script bench world: {err:?}"),
    }
}

fn build_script_world(
    fixtures: &Fixtures,
    cache: &SourceCache,
    workspace: PathBuf,
    source: &str,
    check: NameCheck,
) -> anyhow::Result<(LspHarness, FilePath)> {
    let db = script_db(fixtures, cache, &workspace)?;
    let mut world = LspHarness::new(db);
    let target = fixtures.file_path(workspace.join(SCRIPT));
    world.set_workspace_folders(vec![fixtures.absolute_dir(workspace)]);
    if let NameCheck::Session = check {
        world.set_session_scopes(session_scopes().clone());
    }

    world.prepare_document(&target, source.to_string())?;

    Ok((world, target))
}

/// A database with the fixture packages, the default attached names and the
/// scanned `workspace`.
fn script_db(
    fixtures: &Fixtures,
    cache: &SourceCache,
    workspace: &Path,
) -> anyhow::Result<OakDatabase> {
    let mut db = OakDatabase::new();
    db.set_library_paths(&[fixtures.library(), fixtures.default_library()]);
    register_fixture_imports(&mut db, cache)?;
    for (name, names) in attached_package_names() {
        let package = db
            .default_environment()
            .package_by_name(&db, name)
            .ok_or_else(|| missing_fixture(&format!("default library entry for {name}")))?;
        package.set_export_names(&mut db, Some(names.clone()));
    }
    scan_workspace(&mut db, workspace.to_path_buf());
    Ok(db)
}

/// Each block defines a function that mixes locals, base functions and the
/// exports of [`SCRIPT_ATTACHES`], then calls it at top level.
fn script_source() -> String {
    let mut source: String = SCRIPT_ATTACHES
        .iter()
        .map(|package| format!("library({package})\n"))
        .collect();
    for i in 0..SCRIPT_BLOCKS {
        source.push_str(&format!(
            "fn_{i} <- function(x, y = {i}) {{\n\
             \x20 z <- vec_c(x, y) + abs(y) * length(x)\n\
             \x20 out <- tibble(value = z, label = glue(\"item\"))\n\
             \x20 if (is_null(out)) cli_abort(\"empty\") else paste0(names(out), collapse = \",\")\n\
             }}\n\
             res_{i} <- fn_{i}(seq_len(3))\n"
        ));
    }
    source
}

/// Mixed workload: the first pass and a repeated pass over a script that
/// passes functions to base's mappers and names them to `do.call()`.
fn bench_lookup(
    group: &mut BenchmarkGroup<'_, WallTime>,
    fixtures: &Fixtures,
    cache: &SourceCache,
    source: &str,
) {
    let setup = || lookup_setup(fixtures, cache, source);
    group.bench_function("lookup.cold", |bencher| {
        bencher.iter_batched_ref(
            setup,
            |(world, target)| world.diagnose(target, world.snapshot()).unwrap(),
            BatchSize::PerIteration,
        );
    });
    group.bench_function("lookup.warm", |bencher| {
        let (world, target) = setup();
        bencher.iter(|| world.diagnose(&target, world.snapshot()).unwrap());
    });
}

fn lookup_setup(fixtures: &Fixtures, cache: &SourceCache, source: &str) -> (LspHarness, FilePath) {
    let workspace = fixtures.root.join(LOOKUP_WORKSPACE);
    match build_script_world(fixtures, cache, workspace, source, NameCheck::Facts) {
        Ok(world) => world,
        Err(err) => panic!("Failed to build the lookup bench world: {err:?}"),
    }
}

/// Each block defines a function and a number, passes them to the mappers
/// at file scope, in a function and in a nested function, and names the
/// function in strings to `do.call()`. A final probe reads an unbound name,
/// so the case shows that the fact-based check runs.
fn lookup_script_source() -> String {
    let mut source = String::from(
        "lookup_xs <- seq_len(3)
",
    );
    for i in 0..LOOKUP_BLOCKS {
        source.push_str(&format!(
            "lookup_fn_{i} <- function(x) x + {i}L
             lookup_num_{i} <- {i}L
             lapply(lookup_xs, lookup_fn_{i})
             sapply(lookup_xs, lookup_fn_{i})
             vapply(lookup_xs, lookup_fn_{i}, integer(1))
             Map(lookup_fn_{i}, lookup_xs)
             Reduce(lookup_fn_{i}, lookup_xs)
             Filter(lookup_fn_{i}, lookup_xs)
             do.call(\"lookup_fn_{i}\", list(1L))
             lapply(lookup_xs, lookup_num_{i})
             lookup_run_{i} <- function(ys) {{
             \x20 lapply(ys, lookup_fn_{i})
             \x20 sapply(ys, lookup_num_{i})
             \x20 do.call(\"lookup_fn_{i}\", list(ys))
             \x20 inner <- function(zs) {{
             \x20   Map(lookup_fn_{i}, zs)
             \x20   Filter(lookup_fn_{i}, zs)
             \x20   do.call(\"lookup_fn_{i}\", list(zs))
             \x20 }}
             \x20 inner(ys)
             }}
             lookup_run_{i}(lookup_xs)
"
        ));
    }
    source.push_str(
        "lookup_probe <- function() lookup_unbound
",
    );
    source
}

/// The only diagnostic is the probe's unbound name.
#[track_caller]
fn assert_lookup_diagnostics(fixtures: &Fixtures, cache: &SourceCache, source: &str) {
    let line = source.lines().count() as u32 - 1;
    let (world, target) = lookup_setup(fixtures, cache, source);
    let diagnostics = world.diagnose(&target, world.snapshot()).unwrap();
    assert_eq!(key_fields(&diagnostics), [(
        "No symbol named 'lookup_unbound' in scope.",
        WARN,
        (line, 27),
        (line, 41)
    )]);
}

/// The index records a function lookup at each of the script's 560 mapper
/// and `do.call()` arguments, so the cases measure that work.
#[track_caller]
fn assert_published_lookups(fixtures: &Fixtures, cache: &SourceCache, source: &str) {
    let workspace = fixtures.root.join(LOOKUP_WORKSPACE);
    let db = match script_db(fixtures, cache, &workspace) {
        Ok(db) => db,
        Err(err) => panic!("Failed to build the lookup bench database: {err:?}"),
    };
    let Some(file) = db.file_by_path(&fixtures.file_path(workspace.join(SCRIPT))) else {
        panic!("The lookup script is not in the database")
    };
    assert_eq!(file.source_text(&db), source);
    // Every word of the script, so that no occurrence is missed.
    let words: BTreeSet<_> = source
        .split(|char: char| !(char.is_alphanumeric() || char == '_' || char == '.'))
        .filter(|word| !word.is_empty())
        .collect();
    let lookups = words
        .into_iter()
        .flat_map(|word| file.occurrences_with_replacements(&db, Name::new(&db, word)))
        .filter(|(occurrence, _)| !matches!(occurrence.uses(), OccurrenceUses::Expression { .. }))
        .count();
    assert_eq!(lookups, 560);
}

/// A database over the helper package with `later` helpers, with
/// [`EARLY_HELPER`] open as `source`, before any pass, checking names against
/// package facts.
fn helper_setup(
    fixtures: &Fixtures,
    cache: &SourceCache,
    source: &str,
    later: LaterHelpers,
) -> (LspHarness, FilePath) {
    match build_helper_world(fixtures, cache, source, later) {
        Ok(world) => world,
        Err(err) => panic!("Failed to build the helper bench world: {err:?}"),
    }
}

fn build_helper_world(
    fixtures: &Fixtures,
    cache: &SourceCache,
    source: &str,
    later: LaterHelpers,
) -> anyhow::Result<(LspHarness, FilePath)> {
    let mut db = OakDatabase::new();
    db.set_library_paths(&[
        fixtures.library(),
        fixtures.default_library(),
        fixtures.testthat_library(),
    ]);
    register_fixture_imports(&mut db, cache)?;
    let default_names = attached_package_names()
        .iter()
        .map(|(name, names)| (name.as_str(), names.clone()));
    let testthat_names = ("testthat", TESTTHAT_EXPORTS.map(String::from).to_vec());
    for (name, names) in default_names.chain([testthat_names]) {
        let package = db
            .default_environment()
            .package_by_name(&db, name)
            .ok_or_else(|| missing_fixture(&format!("library entry for {name}")))?;
        package.set_export_names(&mut db, Some(names));
    }
    let workspace = fixtures.helper_workspace(later);
    scan_workspace(&mut db, workspace.clone());

    let mut world = LspHarness::new(db);
    world.set_workspace_folders(vec![fixtures.absolute_dir(workspace.clone())]);

    let target = fixtures.file_path(workspace.join(EARLY_HELPER));
    world.prepare_document(&target, source.to_string())?;

    Ok((world, target))
}

/// Each block defines a function whose body calls the exports of packages
/// that only later helpers attach, base functions, `testthat` and the
/// package's own function, then names a symbol nothing defines. Names in call
/// arguments aren't checked, so each of those calls is a statement or an
/// assignment value rather than an argument of another call.
fn early_helper_source() -> String {
    let mut source: String = EARLY_HELPER_HEADER
        .iter()
        .map(|line| format!("{line}\n"))
        .collect();
    for i in 0..EARLY_HELPER_BLOCKS {
        source.push_str(&format!(
            "helper_fn_{i} <- function(x, y = {i}) {{\n\
             \x20 z <- vec_c(x, y) + abs(y) * length(x)\n\
             \x20 label <- glue(\"item\")\n\
             \x20 out <- tibble(value = z, label = label)\n\
             \x20 if (is_null(out)) cli_abort(\"empty\") else paste0(names(out), collapse = \",\")\n\
             \x20 value <- pkg_value(z)\n\
             \x20 expect_equal(value, z)\n\
             \x20 cls <- R6Class\n\
             \x20 {unknown}\n\
             }}\n",
            unknown = early_helper_unknown(i),
        ));
    }
    source
}

/// One unknown-name warning per block of [`early_helper_source()`], as
/// sorted messages and severities. They show that the fact-based check ran,
/// since it stays silent for a whole file while any package its lookup reads
/// has unknown exports. Any other warning, such as one on a name only later
/// helpers attach, makes the list differ.
fn early_helper_expected_diagnostics() -> Vec<(String, Option<DiagnosticSeverity>)> {
    let mut expected: Vec<_> = (0..EARLY_HELPER_BLOCKS)
        .map(|i| {
            let unknown = early_helper_unknown(i);
            (format!("No symbol named '{unknown}' in scope."), WARN)
        })
        .collect();
    expected.sort();
    expected
}

fn early_helper_unknown(block: usize) -> String {
    format!("zzz_unknown_{block}")
}

/// A later helper attaches three of [`LATER_HELPER_ATTACHES`] in rotation, so
/// most of its names repeat earlier attaches.
fn later_helper_source(helper: usize) -> String {
    let mut source = String::new();
    for offset in 0..3 {
        let package = LATER_HELPER_ATTACHES[(helper * 3 + offset) % LATER_HELPER_ATTACHES.len()];
        source.push_str(&format!("library({package})\n"));
    }
    source.push_str(&format!("later_fn_{helper} <- function() NULL\n"));
    source
}

/// The names each environment from the global environment down to `base`
/// binds, as a fresh R session's `ReadConsole` scopes.
fn session_scopes() -> &'static Vec<Vec<String>> {
    static SCOPES: OnceLock<Vec<Vec<String>>> = OnceLock::new();
    SCOPES.get_or_init(|| {
        search_path()
            .iter()
            .map(|(_, names)| names.clone())
            .collect()
    })
}

/// Each package on the default search path with the names its attached
/// environment binds, `base` included. Fact mode uses them as the export
/// names of the default packages.
fn attached_package_names() -> &'static Vec<(String, Vec<String>)> {
    static NAMES: OnceLock<Vec<(String, Vec<String>)>> = OnceLock::new();
    NAMES.get_or_init(|| {
        search_path()
            .iter()
            .filter_map(|(env, names)| {
                let package = match env.strip_prefix("package:") {
                    Some(package) => package,
                    None if env == "base" => env,
                    None => return None,
                };
                Some((package.to_string(), names.clone()))
            })
            .collect()
    })
}

/// Read once from a vanilla R subprocess and shared by every case, because
/// starting R costs more than the passes being measured. Each entry pairs an
/// `environmentName()` with the environment's sorted names.
fn search_path() -> &'static Vec<(String, Vec<String>)> {
    static SEARCH_PATH: OnceLock<Vec<(String, Vec<String>)>> = OnceLock::new();
    SEARCH_PATH.get_or_init(|| match read_search_path() {
        Ok(search_path) => search_path,
        Err(err) => panic!("Failed to read the search path from R: {err:?}"),
    })
}

/// Each environment is written as a header line, `SEARCH_PATH_HEADER`
/// followed by its name, then one line per bound name. No name on the
/// default search path starts with the control character.
fn read_search_path() -> anyhow::Result<Vec<(String, Vec<String>)>> {
    const SEARCH_PATH_HEADER: char = '\u{1}';
    const CODE: &str = r#"
env <- globalenv()
while (!identical(env, emptyenv())) {
    writeLines(c(paste0("\001", environmentName(env)), ls(env, all.names = TRUE)))
    env <- parent.env(env)
}
"#;

    let r_home = find_r_home()?;
    let Some(r) = r_executable(&r_home) else {
        return Err(anyhow!(
            "Can't find the R executable in {}",
            r_home.display()
        ));
    };
    let output = run_text(&r, CODE, &RunOptions::default())?;
    if !output.status.success() {
        return Err(anyhow!(
            "R exited with {status}: {stderr}",
            status = output.status,
            stderr = String::from_utf8_lossy(&output.stderr)
        ));
    }

    let mut search_path: Vec<(String, Vec<String>)> = Vec::new();
    for line in String::from_utf8(output.stdout)?.lines() {
        if let Some(env) = line.strip_prefix(SEARCH_PATH_HEADER) {
            search_path.push((env.to_string(), Vec::new()));
            continue;
        }
        let Some((_, names)) = search_path.last_mut() else {
            return Err(anyhow!(
                "Unexpected R output before the first environment: {line}"
            ));
        };
        names.push(line.to_string());
    }
    for (_, names) in &mut search_path {
        names.sort();
    }

    Ok(search_path)
}

#[track_caller]
fn assert_diagnostics(diagnostics: &[Diagnostic]) {
    assert_eq!(key_fields(diagnostics), EXPECTED_TARGET_DIAGNOSTICS);
}

#[track_caller]
fn assert_all_accepted(relative_paths: &[String], accepted: &[Vec<Diagnostic>]) {
    let per_file: Vec<(&str, Vec<Diagnostic>)> = relative_paths
        .iter()
        .map(String::as_str)
        .zip(accepted.iter().cloned())
        .collect();
    assert_eq!(
        diagnostic_counts_by_path(&per_file),
        EXPECTED_ALL_DIAGNOSTIC_COUNTS
    );
}

/// In twelve archived projects, an RStudio hook reloads `packrat/init.R`.
/// No known `source()` calls connect those files to the package sources,
/// so the reloads don't block renaming `mutate_cols()` in `R/`.
#[track_caller]
fn assert_archived_reloads_stay_local(fixtures: &Fixtures, cache: &SourceCache) {
    let db = match corpus_db(fixtures, cache) {
        Ok(db) => db,
        Err(err) => panic!("Failed to build the corpus database: {err:?}"),
    };
    assert_eq!(workspace_analysis_limit(&db), None);

    let root = fixtures.dplyr();
    let mut r_files = 0;
    let mut reloading = Vec::new();
    for &file in workspace_files(&db) {
        let Some(path) = file
            .path(&db)
            .as_path()
            .and_then(|path| path.as_std_path().strip_prefix(&root).ok())
        else {
            panic!("{:?} is outside the corpus", file.path(&db))
        };
        r_files += usize::from(is_r_file(path));
        if connected_deferred_reload(&db, file).is_some() {
            reloading.push(path);
        }
    }
    assert_eq!(r_files, CORPUS_R_FILES);
    assert_eq!(reloading.len(), 12);
    assert!(reloading
        .iter()
        .all(|path| path.starts_with("archive") && path.ends_with("packrat/init.R")));

    let Some(target) = db.file_by_path(&fixtures.workspace_path(TARGET)) else {
        panic!("Missing {TARGET}")
    };
    let Some(offset) = target.source_text(&db).find("mutate_cols <- function") else {
        panic!("Missing `mutate_cols()`")
    };
    let edits = match rename(&db, target, TextSize::from(offset as u32), "renamed_cols") {
        Ok(edits) => edits,
        Err(err) => panic!("Failed to rename `mutate_cols()`: {err:?}"),
    };
    assert_eq!(edits.len(), 4);
}

/// The session counterpart of [`assert_undefined_symbol_reported()`]. It
/// checks that the settings the session pulls leave diagnostics enabled.
#[track_caller]
fn assert_session_reports_undefined_symbol(
    runtime: &Runtime,
    fixtures: &Fixtures,
    cache: &SourceCache,
) {
    let mut session = start_session(runtime, fixtures, cache);
    let path = fixtures.dplyr().join("R/zzz-bench-undefined.R");

    let diagnostics = runtime.block_on(async {
        session.send_did_open(&path, "zzz_bench_undefined\n");
        session.wait_for_accepted_diagnostics(&path, 0).await
    });
    assert_eq!(key_fields(&diagnostics), [(
        "No symbol named 'zzz_bench_undefined' in scope.",
        WARN,
        (0, 0),
        (0, 19)
    )]);

    end_session(runtime, session);
}

/// Verify that diagnostics are enabled, since a clean target also produces no
/// diagnostics when the pass is unconfigured or disabled.
#[track_caller]
fn assert_undefined_symbol_reported(world: &mut LspHarness, fixtures: &Fixtures) {
    let path = fixtures.workspace_path("R/zzz-bench-undefined.R");
    world
        .prepare_document(&path, String::from("zzz_bench_undefined\n"))
        .unwrap();

    let diagnostics = world.diagnose(&path, world.snapshot()).unwrap();
    assert_eq!(key_fields(&diagnostics), [(
        "No symbol named 'zzz_bench_undefined' in scope.",
        WARN,
        (0, 0),
        (0, 19)
    )]);

    world.close_document(&path);
}

/// A diagnostic in the script would mean the generated code or the default
/// packages' names drifted, and the cases would time a different pass.
#[track_caller]
fn assert_script_cases_report_nothing(fixtures: &Fixtures, cache: &SourceCache, script: &str) {
    for check in [NameCheck::Session, NameCheck::Facts] {
        let (world, target) = script_setup(fixtures, cache, script, check);
        let diagnostics = world.diagnose(&target, world.snapshot()).unwrap();
        assert_eq!(key_fields(&diagnostics), []);
    }
}

/// The fact-based check stays silent for a whole file while any package its
/// lookup reads has unknown exports, so a clean script alone doesn't show
/// that the `fact.*` cases check names at all.
#[track_caller]
fn assert_fact_check_reports_unknown_name(fixtures: &Fixtures, cache: &SourceCache, script: &str) {
    let line = script.lines().count() as u32;
    let source = format!("{script}zzz_bench_undefined\n");
    let (world, target) = script_setup(fixtures, cache, &source, NameCheck::Facts);
    let diagnostics = world.diagnose(&target, world.snapshot()).unwrap();
    assert_eq!(key_fields(&diagnostics), [(
        "No symbol named 'zzz_bench_undefined' in scope.",
        WARN,
        (line, 0),
        (line, 19)
    )]);
}

#[track_caller]
fn assert_helper_diagnostics(
    diagnostics: &[Diagnostic],
    expected: &[(String, Option<DiagnosticSeverity>)],
) {
    let mut actual: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.message.clone(), diagnostic.severity))
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
}

fn key_fields(diagnostics: &[Diagnostic]) -> Vec<KeyDiagnosticFields<'_>> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.message.as_str(),
                diagnostic.severity,
                (
                    diagnostic.range.start.line,
                    diagnostic.range.start.character,
                ),
                (diagnostic.range.end.line, diagnostic.range.end.character),
            )
        })
        .collect()
}

/// `BTreeMap` orders `None` before `Some`, matching the severity order in
/// [`EXPECTED_ALL_DIAGNOSTIC_COUNTS`] within each path.
fn diagnostic_counts_by_path<'a>(
    per_file: &[(&'a str, Vec<Diagnostic>)],
) -> Vec<DiagnosticCountByPath<'a>> {
    per_file
        .iter()
        .flat_map(|(path, diagnostics)| {
            let mut by_severity = BTreeMap::new();
            for diagnostic in diagnostics {
                *by_severity.entry(diagnostic.severity).or_insert(0usize) += 1;
            }
            by_severity
                .into_iter()
                .map(move |(severity, count)| (*path, severity, count))
        })
        .collect()
}

/// The diagnostics benchmark's own fixtures, beside the shared corpus.
impl Fixtures {
    /// Stubs of the packages R attaches at startup, so the script cases have a
    /// default search path. Their export names are set on the database.
    fn default_library(&self) -> PathBuf {
        self.root.join("default-library")
    }

    fn script_workspace(&self) -> PathBuf {
        self.root.join("script")
    }

    /// The `lookup.*` script is generated, so every run rewrites it.
    fn write_lookup_fixture(&self) -> anyhow::Result<()> {
        let workspace = self.root.join(LOOKUP_WORKSPACE);
        std::fs::create_dir_all(&workspace)?;
        std::fs::write(workspace.join(SCRIPT), lookup_script_source())?;
        Ok(())
    }

    /// The package whose testthat helpers the `later.*` or `later3.*` cases
    /// diagnose.
    fn helper_workspace(&self, later: LaterHelpers) -> PathBuf {
        self.root.join(format!("helper-package-{}", later.count()))
    }

    /// A `testthat` stub. Its export names are set on the database.
    fn testthat_library(&self) -> PathBuf {
        self.root.join("testthat-library")
    }

    fn workspace_path(&self, relative: &str) -> FilePath {
        self.file_path(self.dplyr().join(relative))
    }

    fn file_path(&self, absolute: PathBuf) -> FilePath {
        match FilePath::from_path_buf(absolute) {
            Some(path) => path,
            None => panic!("The dplyr fixture is not an absolute path"),
        }
    }

    /// Include nested source files and sort them for deterministic case order.
    fn r_files(&self) -> anyhow::Result<Vec<PathBuf>> {
        let r_dir = self.dplyr().join("R");

        let mut files: Vec<PathBuf> = WalkDir::new(&r_dir)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(|path| is_r_file(path))
            .collect();

        if files.is_empty() {
            return Err(anyhow!("No R files found under {}", r_dir.display()));
        }

        files.sort();
        Ok(files)
    }

    /// Strips the fixture's `R/` prefix so diagnostic keys do not depend on the
    /// corpus's absolute path.
    fn relative_r_paths(&self, files: &[PathBuf]) -> Vec<String> {
        let r_dir = self.dplyr().join("R");
        files
            .iter()
            .map(|file| {
                file.strip_prefix(&r_dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// Write the script and the default package stubs. They're generated from
    /// this file and the R session rather than downloaded, so every run
    /// rewrites them instead of `populate()` caching them.
    fn write_script_fixtures(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(self.script_workspace())?;
        std::fs::write(self.script_workspace().join(SCRIPT), script_source())?;

        for (name, _) in attached_package_names() {
            let package = self.default_library().join(name);
            std::fs::create_dir_all(package.join("Meta"))?;
            std::fs::write(
                package.join("DESCRIPTION"),
                format!("Package: {name}\nVersion: 1.0\n"),
            )?;
            std::fs::write(package.join("NAMESPACE"), "")?;
            std::fs::write(package.join("Meta").join("package.rds"), "")?;
        }

        Ok(())
    }

    /// Write the helper packages of the `later.*` and `later3.*` cases and the
    /// `testthat` stub. Like the script fixtures they're generated, so every
    /// run rewrites them.
    fn write_helper_fixtures(&self) -> anyhow::Result<()> {
        for later in [LaterHelpers::Many, LaterHelpers::Few] {
            self.write_helper_package(later)?;
        }

        let testthat = self.testthat_library().join("testthat");
        std::fs::create_dir_all(testthat.join("Meta"))?;
        std::fs::write(
            testthat.join("DESCRIPTION"),
            "Package: testthat\nVersion: 1.0\n",
        )?;
        std::fs::write(testthat.join("NAMESPACE"), "")?;
        std::fs::write(testthat.join("Meta").join("package.rds"), "")?;

        Ok(())
    }

    /// The package is removed first so files an earlier version of this
    /// bench wrote there don't linger.
    fn write_helper_package(&self, later: LaterHelpers) -> anyhow::Result<()> {
        let package = self.helper_workspace(later);
        if package.exists() {
            std::fs::remove_dir_all(&package)?;
        }
        let testthat_dir = package.join("tests").join("testthat");
        std::fs::create_dir_all(&testthat_dir)?;
        std::fs::create_dir_all(package.join("R"))?;
        std::fs::write(
            package.join("DESCRIPTION"),
            "Package: benchhelpers\nVersion: 1.0\n",
        )?;
        std::fs::write(package.join("NAMESPACE"), "export(pkg_value)\n")?;
        std::fs::write(
            package.join("R").join("value.R"),
            "pkg_value <- function(x) x\n",
        )?;
        std::fs::write(package.join(EARLY_HELPER), early_helper_source())?;
        for helper in 0..later.count() {
            std::fs::write(
                testthat_dir.join(format!("helper-later-{helper:03}.R")),
                later_helper_source(helper),
            )?;
        }
        Ok(())
    }
}
