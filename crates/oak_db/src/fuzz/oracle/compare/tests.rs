//! Tests comparison boundaries around recovery.

use std::fs;
use std::ops::Range;
use std::path::Path;

use biome_rowan::TextRange;
use oak_semantic::fuzz::Program;
use oak_semantic::fuzz::Stmt;
use oak_semantic::value::Double;
use oak_semantic::value::Value;
use oak_semantic::ExportFact;

use super::*;
use crate::fuzz::build::binding;
use crate::fuzz::build::function_def;
use crate::fuzz::build::library;
use crate::fuzz::build::reader;
use crate::fuzz::build::source;
use crate::fuzz::corpus;
use crate::fuzz::oracle::observe::KindTag;
use crate::fuzz::oracle::observe::ObservedBinding;
use crate::fuzz::oracle::observe::ObservedEvidence;
use crate::fuzz::oracle::observe::ObservedPath;
use crate::fuzz::oracle::observe::ObservedReport;
use crate::fuzz::oracle::observe::ObservedSupplier;
use crate::fuzz::oracle::observe::ObservedUse;
use crate::fuzz::oracle::observe::ObservedVariable;
use crate::fuzz::oracle::observe::Resolved;
use crate::fuzz::scenario::Edit;
use crate::fuzz::scenario::Site;
use crate::fuzz::seed_corpus;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::FileSpec;
use crate::fuzz::spec::Owner;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::PackageKind;
use crate::fuzz::spec::PackageSpec;
use crate::fuzz::spec::Reexport;
use crate::fuzz::spec::ReexportRemoval;
use crate::fuzz::Runner;
use crate::BindingKind;
use crate::NamespaceVisibility;

fn script(path: &str, statements: Vec<Stmt>) -> FileSpec {
    FileSpec {
        owner: Owner::Script,
        path: path.to_string(),
        program: Program { statements },
    }
}

fn workspace(files: Vec<FileSpec>) -> WorkspaceSpec {
    WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: Vec::new(),
        files,
        facts: Default::default(),
        depends: Default::default(),
    }
}

/// An acyclic source graph for comparisons without recovery.
fn acyclic_pair() -> WorkspaceSpec {
    workspace(vec![
        script("a.R", vec![binding("val_0")]),
        script("b.R", vec![
            source("a.R"),
            binding("val_1"),
            reader(&["val_0", "val_2", "absent"]),
        ]),
    ])
}

/// A source cycle that makes resolution re-enter its own key.
fn mutual_pair() -> WorkspaceSpec {
    workspace(vec![
        script("a.R", vec![
            source("b.R"),
            binding("val_0"),
            reader(&["val_0", "val_1"]),
        ]),
        script("b.R", vec![
            source("a.R"),
            binding("val_1"),
            reader(&["val_0"]),
        ]),
    ])
}

fn lazy_lookup(file: usize, name: &str) -> Query {
    Query::LazyLookup(FileId(file), name.to_string())
}

fn lazy_suppliers(file: usize, name: &str) -> Query {
    Query::LazySuppliers(FileId(file), name.to_string())
}

fn resolve_uses_of(file: usize, name: &str) -> Query {
    Query::ResolvedUsesOf(FileId(file), name.to_string())
}

fn resolved(path: &str, name: &str, range: Range<u32>) -> Resolved {
    Resolved {
        path: path.to_string(),
        name: name.to_string(),
        kind: KindTag::Assignment,
        range: TextRange::new(range.start.into(), range.end.into()),
        forward: None,
    }
}

fn edit(file: usize, statements: Vec<Stmt>) -> Op {
    Op::Edit(Edit {
        file: FileId(file),
        program: Program { statements },
    })
}

fn run<R: Reference>(scenario: &Scenario, reference: R) -> Compare<'_, R> {
    let runner = Runner::open();
    let mut observer = Compare::new(scenario, reference);
    let outcome = runner.check_observed(scenario, &mut observer);

    assert_eq!(outcome, Ok(()));
    observer
}

/// Simulates recovery on its first execution without depending on Salsa cache
/// state, then answers like [`Fresh`].
#[derive(Default)]
struct RecoveringReference {
    executions: usize,
}

impl Reference for RecoveringReference {
    fn observe(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        self.executions += 1;
        if self.executions > 1 {
            return Fresh.observe(spec, query);
        }
        (Observation::Definitions(vec![]), Some(0..0))
    }
}

/// Produces real reference recovery-log entries from a cyclic workspace while the historical database remains acyclic.
struct CyclicReference;

impl Reference for CyclicReference {
    fn observe(
        &mut self,
        _spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        Fresh.observe(&mutual_pair(), query)
    }
}

#[test]
fn test_compares_a_resolution_cold_entry() {
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "val_0"), vec![]);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().lazy_lookup.reached, 1);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().skipped_historical, 0);
    assert_eq!(observer.counts().skipped_reference, 0);
    assert!(observer.finding().is_none());
    assert!(!observer.historical_recovered());
}

/// Empty resolution results are compared rather than skipped.
#[test]
fn test_compares_empty_results() {
    let ops = vec![Op::Query(lazy_lookup(1, "absent"))];
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "absent"), ops);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().lazy_lookup.reached, 2);
    assert_eq!(observer.counts().compared_total(), 2);
    assert!(observer.finding().is_none());
}

/// `a.R` has no lazy use of `val_0`, so the lookup has no offset to run at.
#[test]
fn test_a_lookup_without_a_lazy_use_reaches_no_checkpoint() {
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(0, "val_0"), vec![]);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().reached_total(), 0);
    assert!(observer.finding().is_none());
}

#[test]
fn test_counts_a_comparison_after_an_edit() {
    let ops = vec![
        edit(0, vec![binding("val_2")]),
        Op::Query(lazy_lookup(1, "val_2")),
    ];
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "val_0"), ops);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().compared_total(), 2);
    assert_eq!(observer.counts().compared_after_edit, 1);
}

/// Recovery in a non-resolution cold entry is attributed at the next resolution checkpoint.
#[test]
fn test_recovery_in_another_query_skips_a_later_comparison() {
    let ops = vec![Op::Query(lazy_lookup(0, "val_0"))];
    let scenario = Scenario::cold(mutual_pair(), Query::Diagnostics(FileId(0)), ops);

    let observer = run(&scenario, Fresh);

    assert!(observer.historical_recovered());
    assert_eq!(observer.counts().lazy_lookup.reached, 1);
    assert_eq!(observer.counts().compared_total(), 0);
    assert_eq!(observer.counts().skipped_historical, 1);
}

#[test]
fn test_recovery_during_the_query_skips_its_own_comparison() {
    let ops = vec![Op::Query(lazy_lookup(0, "val_1"))];
    let scenario = Scenario::cold(mutual_pair(), Query::Diagnostics(FileId(1)), ops);

    let observer = run(&scenario, Fresh);

    assert!(observer.historical_recovered());
    assert_eq!(observer.counts().lazy_lookup.reached, 1);
    assert_eq!(observer.counts().compared_total(), 0);
    assert_eq!(observer.counts().skipped_historical, 1);
}

/// Both databases do identical work at the cold entry, so it compares under
/// recovery, on answers and recovery-log entries.
#[test]
fn test_the_cold_entry_compares_under_recovery() {
    let scenario = Scenario::cold(mutual_pair(), lazy_lookup(0, "val_1"), vec![]);

    let observer = run(&scenario, Fresh);

    assert!(observer.historical_recovered());
    assert_eq!(observer.counts().lazy_lookup.reached, 1);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().compared_total(), 0);
    assert_eq!(observer.counts().skipped_historical, 0);
    assert_eq!(observer.counts().skipped_reference, 0);
    assert!(observer.finding().is_none());
}

/// A reference that recovers where the historical database did not is a
/// finding at the cold entry, even with equal answers.
#[test]
fn test_cold_entry_recovery_on_one_side_is_a_finding() {
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "val_0"), vec![]);
    let runner = Runner::open();
    let mut observer = Compare::new(&scenario, CyclicReference);

    assert_eq!(runner.check_observed(&scenario, &mut observer), Ok(()));

    let Some(finding) = observer.finding() else {
        panic!("expected a finding");
    };
    let Standard::ColdEntryRecovery {
        historical_fired,
        reference_fired,
    } = &finding.standard
    else {
        panic!("expected a cold entry finding, got {:?}", finding.standard);
    };
    assert_eq!(historical_fired, &Vec::<String>::new());
    assert!(!reference_fired.is_empty());
}

/// Every checkpoint materializes a new reference database, which cannot reuse
/// an earlier checkpoint's fallback, so reference recovery skips only its own
/// checkpoint.
#[test]
fn test_reference_recovery_skips_only_its_own_checkpoint() {
    let ops = vec![
        Op::Query(lazy_lookup(1, "val_0")),
        Op::Query(lazy_lookup(1, "val_0")),
    ];
    // A cold entry without a comparison, since the cold entry compares even
    // under recovery.
    let scenario = Scenario::cold(acyclic_pair(), Query::Diagnostics(FileId(1)), ops);

    let observer = run(&scenario, RecoveringReference::default());

    assert_eq!(observer.counts().lazy_lookup.reached, 2);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().skipped_reference, 1);
    assert_eq!(observer.counts().resumed, 0);
    assert_eq!(observer.reference.executions, 2);
    assert!(observer.finding().is_none());
}

/// Once an edit breaks the cycle, the query executes the recovered keys it
/// reads again. The other recovered keys, such as the exports of `a.R`, keep
/// their fallback but go unread in that revision, so comparisons resume.
#[test]
fn test_comparisons_resume_once_a_broken_cycle_executes_again() {
    let ops = vec![
        Op::Query(lazy_lookup(0, "val_1")),
        edit(1, vec![binding("val_1"), reader(&["val_0"])]),
        Op::Query(lazy_lookup(0, "val_1")),
    ];
    let scenario = Scenario::cold(mutual_pair(), lazy_lookup(0, "val_1"), ops);

    let observer = run(&scenario, Fresh);

    assert!(observer.historical_recovered());
    assert_eq!(observer.counts().lazy_lookup.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().resumed, 1);
    assert_eq!(observer.counts().resumed_after_break, 1);
    assert_eq!(observer.counts().resumed_model_cyclic, 0);
    assert!(observer.finding().is_none());
}

/// `R/a.R` sources the later collation member `R/b.R`, whose
/// `cross_file_layers()` reads `R/a.R` through the collation loader, a cycle
/// without a `source()` cycle, as `Motif::LoaderCycle` builds. Dropping the
/// `source()` call breaks it, and the lookup in `R/b.R` compares again.
#[test]
fn test_comparisons_resume_once_a_loader_cycle_breaks() {
    let initial = WorkspaceSpec {
        installed: vec!["base".to_string(), "pkga".to_string()],
        packages: vec![package_spec("mypkg", PackageKind::Workspace, &[], &[])],
        files: vec![
            member("R/a.R", vec![
                library("pkga"),
                source("R/b.R"),
                binding("val_0"),
            ]),
            member("R/b.R", vec![
                library("pkga"),
                binding("val_1"),
                reader(&["val_0"]),
            ]),
        ],
        facts: Default::default(),
        depends: Default::default(),
    };
    let ops = vec![
        Op::Query(lazy_lookup(1, "val_0")),
        edit(0, vec![library("pkga"), binding("val_0")]),
        Op::Query(lazy_lookup(1, "val_0")),
    ];
    let scenario = Scenario::cold(initial, lazy_lookup(1, "val_0"), ops);

    let observer = run(&scenario, Fresh);

    assert!(recovery::fired()
        .iter()
        .any(|entry| entry.starts_with("cross_file_layers(")));
    assert_eq!(observer.counts().lazy_lookup.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().resumed, 1);
    assert_eq!(observer.counts().resumed_after_break, 1);
    assert_eq!(observer.counts().resumed_model_cyclic, 0);
    assert!(observer.finding().is_none());
}

/// `mypkg` and `lib0` re-export `exp_a` from each other, so
/// `Package::resolve()` re-enters its key. Giving `mypkg` its own definition
/// stops resolution before it follows the re-export. The fallback of `lib0`
/// stays memoized but unread, and the comparison resumes.
///
/// The re-export edges remain, so `model_cyclic()` still models a cycle and
/// counts the comparison under `resumed_model_cyclic` rather than
/// `resumed_after_break`.
#[test]
fn test_comparisons_resume_once_a_local_definition_breaks_a_reexport_cycle() {
    let resolve = Query::PackageResolve(
        PackageId(0),
        "exp_a".to_string(),
        NamespaceVisibility::Exported,
    );
    let ops = vec![
        Op::Query(resolve.clone()),
        edit(0, vec![binding("val_0"), function_def("exp_a", vec![])]),
        Op::Query(resolve.clone()),
    ];
    let scenario = Scenario::cold(reexport_cycle_pair(), resolve, ops);

    let observer = run(&scenario, Fresh);

    assert!(recovery::fired()
        .iter()
        .any(|entry| entry.starts_with("Package::resolve(")));
    assert_eq!(observer.counts().package_resolve.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().resumed, 1);
    assert_eq!(observer.counts().resumed_after_break, 0);
    assert_eq!(observer.counts().resumed_after_reexport_break, 0);
    assert_eq!(observer.counts().resumed_model_cyclic, 1);
    assert!(observer.finding().is_none());
}

/// Removing the library `lib0`'s re-export breaks the cycle in the package
/// metadata itself. The edited database must re-execute `lib0`'s resolution,
/// whose `NAMESPACE` changed, rather than keep its memoized fallback, and
/// `mypkg`'s chain now dead-ends at `lib0`, which binds nothing.
///
/// No cycle is left in the model, so the comparison counts as resumed after a
/// re-export cycle broke.
#[test]
fn test_comparisons_resume_once_a_removed_reexport_breaks_a_reexport_cycle() {
    let resolve = Query::PackageResolve(
        PackageId(0),
        "exp_a".to_string(),
        NamespaceVisibility::Exported,
    );
    let ops = vec![
        Op::Query(resolve.clone()),
        Op::RemoveReexport(ReexportRemoval {
            package: PackageId(1),
            name: "exp_a".to_string(),
        }),
        Op::Query(resolve.clone()),
    ];
    let scenario = Scenario::cold(reexport_cycle_pair(), resolve, ops);

    let observer = run(&scenario, Fresh);

    assert!(recovery::fired()
        .iter()
        .any(|entry| entry.starts_with("Package::resolve(")));
    assert_eq!(observer.counts().package_resolve.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().compared_total(), 1);
    assert_eq!(observer.counts().compared_after_edit, 1);
    assert_eq!(observer.counts().resumed, 1);
    assert_eq!(observer.counts().resumed_after_break, 1);
    assert_eq!(observer.counts().resumed_after_reexport_break, 1);
    assert_eq!(observer.counts().resumed_model_cyclic, 0);
    assert!(observer.finding().is_none());
}

/// A source cycle recovers while an unrelated re-export cycle exists, and
/// both break before the next query. Package resolution never recovered, so
/// the resumption is the source cycle's break and not a re-export break.
#[test]
fn test_a_source_break_beside_a_reexport_cycle_is_not_a_reexport_resumption() {
    let mut initial = reexport_cycle_pair();
    initial.files.extend(mutual_pair().files);
    let ops = vec![
        Op::Query(lazy_lookup(1, "val_1")),
        Op::RemoveReexport(ReexportRemoval {
            package: PackageId(1),
            name: "exp_a".to_string(),
        }),
        edit(2, vec![binding("val_1"), reader(&["val_0"])]),
        Op::Query(lazy_lookup(1, "val_1")),
    ];
    let scenario = Scenario::cold(initial, lazy_lookup(1, "val_1"), ops);

    let observer = run(&scenario, Fresh);

    assert!(!recovery::fired()
        .iter()
        .any(|entry| entry.starts_with("Package::resolve(")));
    assert_eq!(observer.counts().lazy_lookup.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().resumed, 1);
    assert_eq!(observer.counts().resumed_after_break, 1);
    assert_eq!(observer.counts().resumed_after_reexport_break, 0);
    assert!(observer.finding().is_none());
}

/// `mypkg` and `lib0` re-export `exp_a` from each other, and `mypkg`'s one
/// file binds something else.
fn reexport_cycle_pair() -> WorkspaceSpec {
    WorkspaceSpec {
        installed: vec!["base".to_string()],
        packages: vec![
            package_spec("mypkg", PackageKind::Workspace, &["exp_a"], &[(
                "exp_a", "lib0",
            )]),
            package_spec("lib0", PackageKind::Library, &["exp_a"], &[(
                "exp_a", "mypkg",
            )]),
        ],
        files: vec![member("R/a.R", vec![binding("val_0")])],
        facts: Default::default(),
        depends: Default::default(),
    }
}

fn member(path: &str, statements: Vec<Stmt>) -> FileSpec {
    FileSpec {
        owner: Owner::Package(PackageId(0)),
        path: path.to_string(),
        program: Program { statements },
    }
}

fn package_spec(
    name: &str,
    kind: PackageKind,
    exports: &[&str],
    reexports: &[(&str, &str)],
) -> PackageSpec {
    PackageSpec {
        name: name.to_string(),
        kind,
        exports: exports.iter().map(|export| export.to_string()).collect(),
        reexports: reexports
            .iter()
            .map(|(name, from)| Reexport {
                name: name.to_string(),
                from: from.to_string(),
            })
            .collect(),
        collate: None,
        export_patterns: Vec::new(),
    }
}

/// Editing a file outside the cycle leaves the fallbacks memoized: Salsa
/// validates and reuses them in the new revision without firing a handler, so
/// comparisons stay skipped.
#[test]
fn test_a_memoized_fallback_keeps_comparisons_skipped() {
    let mut workspace = mutual_pair();
    workspace
        .files
        .push(script("c.R", vec![binding("val_2"), reader(&["val_2"])]));
    let ops = vec![
        edit(2, vec![
            binding("val_2"),
            binding("val_3"),
            reader(&["val_2"]),
        ]),
        Op::Query(lazy_lookup(0, "val_1")),
        Op::Query(lazy_lookup(2, "val_2")),
    ];
    let scenario = Scenario::cold(workspace, lazy_lookup(0, "val_1"), ops);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().lazy_lookup.reached, 3);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 2);
    assert_eq!(observer.counts().compared_total(), 0);
}

/// An edit that keeps the cycle makes its keys execute in a later revision,
/// but those executions recover again in that revision, so the keys stay.
#[test]
fn test_executing_into_the_cycle_again_keeps_comparisons_skipped() {
    let ops = vec![
        edit(1, vec![
            source("a.R"),
            binding("val_1"),
            binding("val_2"),
            reader(&["val_0"]),
        ]),
        Op::Query(lazy_lookup(0, "val_1")),
    ];
    let scenario = Scenario::cold(mutual_pair(), lazy_lookup(0, "val_1"), ops);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().lazy_lookup.reached, 2);
    assert_eq!(observer.counts().compared_cold_entry_recovery, 1);
    assert_eq!(observer.counts().skipped_historical, 1);
    assert_eq!(observer.counts().compared_total(), 0);
}

/// Every firing in the generated seed corpora names its Salsa key, so
/// `Fallbacks` can clear it. A firing without one would keep comparisons
/// skipped for the rest of its scenario.
#[test]
fn test_every_seed_corpus_firing_names_its_key() {
    let runner = Runner::open();
    for seed in 0..6 {
        for scenario in seed_corpus(seed) {
            assert_eq!(runner.check(&scenario), Ok(()));
            let fired = recovery::fired().len();
            let unnamed: Vec<recovery::Site> = recovery::sites(0..fired)
                .into_iter()
                .filter(|site| site.key.is_none())
                .collect();
            assert!(
                unnamed.is_empty(),
                "`recovery::site()` found no key for these firings, which keeps the rest of the scenario's comparisons skipped: {unnamed:?}"
            );
        }
    }
}

/// `recovery::site()` parses each firing's key out of `salsa::Backtrace`'s
/// text. A Salsa upgrade that changes that text makes every key `None`, which
/// `Fallbacks` never clears, so comparisons would stay skipped without any
/// failure. This test is the alarm for that.
#[test]
fn test_recovery_site_parses_the_salsa_backtrace_of_a_source_cycle() {
    let scenario = Scenario::cold(mutual_pair(), lazy_lookup(0, "val_1"), vec![]);

    run(&scenario, Fresh);

    let sites = recovery::sites(0..recovery::fired().len());
    assert!(
        sites.iter().any(|site| site.from_stack &&
            site.key
                .as_deref()
                .is_some_and(|key| key.starts_with("File::semantic_index_(Id("))),
        "`recovery::site()` found no `File::semantic_index_` key in the Salsa backtrace of a source cycle. If the backtrace format changed, update the parser in `recovery::site()`: keyless firings keep fuzz comparisons skipped. Sites: {sites:?}"
    );
}

/// Querying `export_values(a.R)` after the edit verifies its old memo, which
/// executes the new cycle `a.R -> b.R -> a.R`. The cycle reaches
/// `export_values(a.R)` while Salsa holds it for that verification, which
/// pushes no frame on the active query stack, so its handler fires without
/// its key in `salsa::Backtrace`.
#[test]
fn test_recovery_site_names_a_key_held_for_verification() {
    let initial = workspace(vec![
        script("a.R", vec![binding("val_0")]),
        script("b.R", vec![source("a.R"), binding("val_1")]),
    ]);
    let ops = vec![
        edit(0, vec![source("b.R"), binding("val_0")]),
        Op::Query(Query::ExportValues(FileId(0))),
    ];
    let scenario = Scenario::cold(initial, Query::ExportValues(FileId(0)), ops);
    let runner = Runner::open();

    assert_eq!(runner.check(&scenario), Ok(()));

    let sites = recovery::sites(0..recovery::fired().len());
    let unnamed: Vec<&recovery::Site> = sites.iter().filter(|site| site.key.is_none()).collect();
    assert_eq!(unnamed, Vec::<&recovery::Site>::new());
    // The later cycle-head execution names the same key from the stack, so
    // the rebuilt key matches the text Salsa events carry.
    let rebuilt: Vec<&str> = sites
        .iter()
        .filter(|site| !site.from_stack)
        .filter_map(|site| site.key.as_deref())
        .collect();
    assert_eq!(rebuilt.len(), 1);
    assert!(rebuilt[0].starts_with("File::export_values_("));
    assert!(sites
        .iter()
        .any(|site| site.from_stack && site.key.as_deref() == Some(rebuilt[0])));
}

/// The resume rule in the `Fallbacks` doc relies on every cross-revision read
/// of a memo emitting `DidValidateMemoizedValue`. Salsa skips that event when
/// it verifies a reader shallowly, which a non-LOW input durability allows, so
/// no production code in this crate may set one.
#[test]
fn test_no_input_sets_a_durability() {
    let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    collect_durability_writes(&source_dir, &mut offenders);
    assert!(
        offenders.is_empty(),
        "These lines set a Salsa durability. The fuzz oracle resumes comparisons after cycle recovery only because every cross-revision read of a memo emits `DidValidateMemoizedValue`, and shallow verification under a non-LOW durability skips that event, which would let a comparison read a memoized cycle fallback unnoticed. See the `Fallbacks` doc in `fuzz/oracle/compare.rs` before relaxing this test: {offenders:#?}"
    );
}

/// Skips test files and `tests` directories, whose databases never run the
/// fuzz oracle.
fn collect_durability_writes(dir: &Path, offenders: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => panic!("Can't read {}: {err:?}", dir.display()),
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(err) => panic!("Can't read an entry of {}: {err:?}", dir.display()),
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if name != "tests" {
                collect_durability_writes(&path, offenders);
            }
            continue;
        }
        if name == "tests.rs" || !name.ends_with(".rs") {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => panic!("Can't read {}: {err:?}", path.display()),
        };
        for (index, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            let non_low = code.contains("Durability::") && !code.contains("Durability::LOW");
            if non_low || code.contains("durability(") {
                offenders.push(format!("{}:{}: {code}", path.display(), index + 1));
            }
        }
    }
}

/// `finished()` must attribute recovery after the last resolution checkpoint.
#[test]
fn test_recovery_in_the_last_operation_is_attributed() {
    let ops = vec![
        edit(0, vec![source("b.R"), binding("val_0")]),
        Op::Query(Query::Diagnostics(FileId(0))),
    ];
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "val_0"), ops);

    let observer = run(&scenario, Fresh);

    assert!(observer.historical_recovered());
    // The comparison before the cycle closed remains valid.
    assert_eq!(observer.counts().compared_total(), 1);
    assert!(observer.finding().is_none());
}

#[test]
fn test_the_rename_fixture_compares_every_checkpoint_without_recovery() {
    let scenario = corpus::scenario("rename_and_undo_across_files");

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().lazy_lookup.reached, 6);
    assert_eq!(observer.counts().compared_total(), 6);
    assert_eq!(observer.counts().compared_after_edit, 4);
    assert_eq!(observer.counts().skipped_historical, 0);
    assert_eq!(observer.counts().skipped_reference, 0);
    assert!(!observer.historical_recovered());
    assert!(observer.finding().is_none());
}

/// Reference and historical firings share one log. Reference intervals must not mark history, while later historical growth must.
#[test]
fn test_reference_firings_are_not_charged_to_history() {
    let runner = Runner::open();

    // Only the reference recovers. The cold entries are not compared queries,
    // since a one-sided recovery there is a finding.
    let ops = vec![Op::Query(lazy_lookup(1, "val_0"))];
    let reference_only = Scenario::cold(acyclic_pair(), Query::Diagnostics(FileId(1)), ops);
    let mut observer = Compare::new(&reference_only, CyclicReference);
    assert_eq!(
        runner.check_observed(&reference_only, &mut observer),
        Ok(())
    );

    assert!(!recovery::fired().is_empty());
    assert!(!observer.historical_recovered());
    assert_eq!(observer.counts().skipped_reference, 1);
    assert_eq!(observer.counts().compared_total(), 0);

    // Historical recovery must register after existing reference entries.
    let ops = vec![
        Op::Query(lazy_lookup(1, "val_0")),
        edit(0, vec![source("b.R"), binding("val_0")]),
        Op::Query(Query::Diagnostics(FileId(0))),
    ];
    let scenario = Scenario::cold(acyclic_pair(), Query::Diagnostics(FileId(1)), ops);
    let mut observer = Compare::new(&scenario, CyclicReference);
    assert_eq!(runner.check_observed(&scenario, &mut observer), Ok(()));

    assert!(observer.historical_recovered());
    assert_eq!(observer.counts().skipped_reference, 1);
}

/// Stopping at the mismatch prevents a later cycle-closing edit from obscuring the finding.
#[test]
fn test_a_mismatch_stops_the_scenario() {
    let ops = vec![
        edit(0, vec![source("b.R"), binding("val_0"), reader(&["val_1"])]),
        Op::Query(lazy_lookup(0, "val_1")),
    ];
    let scenario = Scenario::cold(acyclic_pair(), lazy_lookup(1, "val_0"), ops);

    let observer = run(&scenario, EmptyReference);

    let finding = match observer.finding() {
        Some(finding) => finding,
        None => panic!("expected a mismatch"),
    };
    assert_eq!(finding.checkpoint, Checkpoint::ColdEntry);
    assert_eq!(finding.query, lazy_lookup(1, "val_0"));
    let Observation::Definitions(definitions) = &finding.historical else {
        panic!("expected definitions");
    };
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name, "val_0");
    assert_eq!(finding.reference, Observation::Definitions(vec![]));

    // The count confirms the cycle-closing edit did not run.
    assert_eq!(observer.counts().lazy_lookup.reached, 1);
    assert!(!observer.historical_recovered());
}

#[derive(Default)]
struct RecordingFresh(Vec<Observation>);

impl Reference for RecordingFresh {
    fn observe(
        &mut self,
        spec: &WorkspaceSpec,
        query: &Query,
    ) -> (Observation, Option<Range<usize>>) {
        let result = Fresh.observe(spec, query);
        self.0.push(result.0.clone());
        result
    }
}

#[test]
fn test_replayed_export_facts_change_settlement_and_visible_bindings() -> anyhow::Result<()> {
    let original = corpus::scenario("export_name_facts_change_visible_names");
    let json = original.to_json()?;
    let scenario = Scenario::from_json(json.as_bytes())?;
    assert_eq!(scenario.to_json()?, json);

    let observer = run(&scenario, RecordingFresh::default());
    assert!(observer.finding().is_none());
    let counts = observer.counts();
    assert_eq!(counts.visible_names_at, Variant {
        reached: 7,
        compared: 7
    });
    assert_eq!(counts.compared_after_edit, 6);

    let exports = |binding: &ObservedBinding| match binding {
        ObservedBinding::PackageExport {
            description_path,
            kind,
        } => {
            assert_eq!(*kind, BindingKind::Unknown);
            description_path.clone()
        },
        other => panic!("expected a package export, got {other:?}"),
    };
    let base = "libs/base/DESCRIPTION";
    let pattern = "libs/patternpkg/DESCRIPTION";
    let states = [
        (false, true, false),  // No handler, names unknown.
        (true, true, false),   // Handler enabled, pattern package pending.
        (true, true, false),   // Only the pattern package remains pending.
        (false, true, false),  // Failure settles it and preserves the blocker.
        (false, false, false), // Known empty list removes the blocker.
        (false, false, true),  // Known names show both package bindings in lookup order.
        (false, true, false),  // Replacing names with None restores the blocker.
    ];
    assert_eq!(observer.reference.0.len(), states.len());
    for (answer, (pending, blocked, has_pattern_exports)) in observer.reference.0.iter().zip(states)
    {
        let Observation::VisibleNames {
            entries,
            incomplete,
        } = answer
        else {
            panic!("expected visible names, got {answer:?}");
        };
        assert_eq!(*incomplete, pending);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let shared = &entries[0];
        assert_eq!(shared.export_blocked, blocked);
        let ObservedBinding::Definition { definition, kind } = &shared.bindings[0] else {
            panic!("expected a local binding");
        };
        assert_eq!(definition.path, "w/a.R");
        assert_eq!(definition.name, "shared");
        assert_eq!(definition.kind, KindTag::Assignment);
        assert_eq!(*kind, BindingKind::Function);
        let providers: Vec<String> = shared.bindings[1..].iter().map(exports).collect();
        if has_pattern_exports {
            assert_eq!(names, ["shared", "pattern_only", "library"]);
            assert_eq!(providers, [pattern, base]);
            assert_eq!(entries[1].bindings.len(), 1);
            assert_eq!(exports(&entries[1].bindings[0]), pattern);
            assert!(!entries[1].export_blocked);
        } else {
            assert_eq!(names, ["shared", "library"]);
            assert_eq!(providers, [base]);
        }
    }
    Ok(())
}

/// The `source()` import of `val_0` ends `b.R`'s own path with the sourced
/// file's definition.
#[test]
fn test_compares_lazy_suppliers_through_a_sourced_file() {
    let scenario = Scenario::cold(acyclic_pair(), lazy_suppliers(1, "val_0"), vec![]);

    let observer = run(&scenario, RecordingFresh::default());

    assert!(observer.finding().is_none());
    assert_eq!(observer.counts().lazy_suppliers, Variant {
        reached: 1,
        compared: 1
    });
    let supplier = ObservedSupplier {
        declared_by: None,
        evidence: ObservedEvidence::Definitions {
            definitions: vec![resolved("w/a.R", "val_0", 0..10)],
            route: vec![],
        },
        definite: true,
    };
    assert_eq!(observer.reference.0, [Observation::Suppliers(Some(
        ObservedReport {
            paths: vec![ObservedPath {
                sourcing_file: None,
                suppliers: vec![supplier],
            }],
            uncertain_attach: false,
            packages: vec![],
        }
    ))]);
}

#[test]
fn test_lazy_suppliers_without_a_lazy_use_reach_no_checkpoint() {
    let scenario = Scenario::cold(acyclic_pair(), lazy_suppliers(0, "val_0"), vec![]);

    let observer = run(&scenario, Fresh);

    assert_eq!(observer.counts().reached_total(), 0);
    assert!(observer.finding().is_none());
}

/// `absent` has no definition, so the only evidence is `base`, whose exports
/// the workspace leaves unknown. At the end of the file, no name is under the
/// cursor.
#[test]
fn test_compares_supplier_evidence_without_a_definition() {
    let ops = vec![Op::Query(Query::SuppliersAt(FileId(1), Site::Eof))];
    let scenario = Scenario::cold(
        acyclic_pair(),
        Query::SuppliersAt(FileId(1), Site::LastIdentifier),
        ops,
    );

    let observer = run(&scenario, RecordingFresh::default());

    assert!(observer.finding().is_none());
    assert_eq!(observer.counts().suppliers_at, Variant {
        reached: 2,
        compared: 2
    });
    let base = "libs/base/DESCRIPTION".to_string();
    let supplier = ObservedSupplier {
        declared_by: None,
        evidence: ObservedEvidence::Unindexed {
            package: base.clone(),
        },
        definite: false,
    };
    assert_eq!(observer.reference.0, [
        Observation::Suppliers(Some(ObservedReport {
            paths: vec![ObservedPath {
                sourcing_file: None,
                suppliers: vec![supplier],
            }],
            uncertain_attach: false,
            packages: vec![base],
        })),
        Observation::Suppliers(None),
    ]);
}

/// Renaming the sourced definition leaves the use of `val_0` in `b.R`
/// unresolved, in both the variable lookup and the per-file uses.
#[test]
fn test_compares_the_variable_and_its_uses_after_an_edit() {
    let ops = vec![
        Op::Query(resolve_uses_of(1, "val_0")),
        edit(0, vec![binding("val_2")]),
        Op::Query(Query::VariableAt(FileId(1), Site::LastIdentifier)),
        Op::Query(resolve_uses_of(1, "val_0")),
    ];
    let scenario = Scenario::cold(acyclic_pair(), Query::VariableAt(FileId(1), Site::Eof), ops);

    let observer = run(&scenario, RecordingFresh::default());

    assert!(observer.finding().is_none());
    let counts = observer.counts();
    assert_eq!(counts.variable_at, Variant {
        reached: 2,
        compared: 2
    });
    assert_eq!(counts.resolve_uses_of, Variant {
        reached: 2,
        compared: 2
    });
    assert_eq!(counts.compared_after_edit, 2);
    let use_of_val_0 = |definitions| {
        Observation::ResolvedUses(vec![ObservedUse {
            range: TextRange::new(57.into(), 62.into()),
            definitions,
            replacement: None,
        }])
    };
    assert_eq!(observer.reference.0, [
        Observation::Variable(None),
        use_of_val_0(vec![resolved("w/a.R", "val_0", 0..10)]),
        Observation::Variable(Some(ObservedVariable {
            name: "absent".to_string(),
            range: TextRange::new(73.into(), 79.into()),
            definitions: vec![],
        })),
        use_of_val_0(vec![]),
    ]);
}

/// `b.R` re-exports the constant it sources from `a.R` and reads it into
/// `val_1`. A value change in `a.R` flows through both, branches that
/// disagree drop `val_2`, and a `names()` write on `a.R`'s binding drops
/// every value that reads it. The `base::c()` fold in `val_4` follows the
/// constant as a vector, coerced to character when the constant is a string.
/// `b.R` sources `a.R` globally, so every value that reads the constant
/// requires `b.R`'s frame to be global.
#[test]
fn test_compares_export_values_across_value_edits() {
    let scenario = corpus::scenario("script_values_follow_a_constant_across_files");

    let observer = run(&scenario, RecordingFresh::default());

    assert!(observer.finding().is_none());
    assert_eq!(observer.counts().export_values, Variant {
        reached: 7,
        compared: 7
    });
    let one = || Value::Double(vec![Some(Double::new(1.0))]);
    let say = || Value::Character(vec![Some("say".to_string())]);
    let a = || Value::Character(vec![Some("a".to_string())]);
    let one_two = || Value::Double(vec![Some(Double::new(1.0)), Some(Double::new(2.0))]);
    let say_two = || Value::Character(vec![Some("say".to_string()), Some("2".to_string())]);
    let observed: Vec<&Observation> = observer
        .reference
        .0
        .iter()
        .filter(|observation| matches!(observation, Observation::Values(_)))
        .collect();
    assert_eq!(observed, [
        &values(vec![
            ("val_0", one(), true),
            ("val_1", one(), true),
            ("val_2", a(), false),
            ("val_4", one_two(), true),
        ]),
        &values(vec![("val_0", one(), false)]),
        &values(vec![
            ("val_0", say(), true),
            ("val_1", say(), true),
            ("val_2", a(), false),
            ("val_4", say_two(), true),
        ]),
        &values(vec![
            ("val_0", say(), true),
            ("val_1", say(), true),
            ("val_4", say_two(), true),
        ]),
        &values(vec![]),
        &values(vec![]),
        &values(vec![
            ("val_0", one(), true),
            ("val_1", one(), true),
            ("val_4", one_two(), true),
        ]),
    ]);
}

/// Each entry is a name, its constant and whether the constant requires a
/// global frame.
fn values(entries: Vec<(&str, Value, bool)>) -> Observation {
    Observation::Values(
        entries
            .into_iter()
            .map(|(name, value, requires_global_frame)| {
                (
                    name.to_string(),
                    ExportFact::new(value, requires_global_frame),
                )
            })
            .collect(),
    )
}
