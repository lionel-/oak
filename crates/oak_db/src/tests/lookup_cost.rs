//! The work goto ([`File::resolve_at()`]), navigation ([`navigation_targets()`]
//! over goto's definitions) and the supplier report ([`File::suppliers_at()`])
//! do per query, cold on a fresh database and warm on repeated queries.

use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::lookup_counts;
use crate::navigation_targets;
use crate::reset_lookup_counts;
use crate::test_path::file_path;
use crate::tests::lookup_readers::install_library;
use crate::tests::lookup_readers::workspace_scripts;
use crate::tests::lookup_readers::Library;
use crate::tests::lookup_readers::P;
use crate::tests::lookup_readers::Q;
use crate::tests::lookup_readers::STATS;
use crate::tests::notebook::open_notebook;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::LookupCounts;
use crate::Package;
use crate::PackageFiles;

/// The work of one query: the untracked lookup work from [`LookupCounts`] and
/// the executions of tracked queries that lookup reads.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Cost {
    pub(super) work: LookupCounts,
    pub(super) cross_file_layers: usize,
    pub(super) inherited_layers: usize,
    pub(super) binding_at_source_call: usize,
    pub(super) resolve_export: usize,
}

#[derive(Clone, Copy)]
pub(super) enum Reader {
    Goto,
    Navigation,
    Report,
}

/// Goto's and the report's costs for the reads of `fixture`, in order, each
/// reader on its own fresh database.
fn reader_costs(fixture: fn(&mut TestDb) -> (File, Vec<TextSize>)) -> (Vec<Cost>, Vec<Cost>) {
    let mut db = TestDb::new();
    let (file, reads) = fixture(&mut db);
    let goto = costs(&db, file, Reader::Goto, &reads);
    let mut db = TestDb::new();
    let (file, reads) = fixture(&mut db);
    let report = costs(&db, file, Reader::Report, &reads);
    (goto, report)
}

/// Navigation's costs for the reads of `fixture`, in order, on a fresh
/// database.
fn navigation_costs(fixture: fn(&mut TestDb) -> (File, Vec<TextSize>)) -> Vec<Cost> {
    let mut db = TestDb::new();
    let (file, reads) = fixture(&mut db);
    costs(&db, file, Reader::Navigation, &reads)
}

/// The cost of each query at `offsets`, in order, on one database.
fn costs(db: &TestDb, file: File, reader: Reader, offsets: &[TextSize]) -> Vec<Cost> {
    offsets
        .iter()
        .map(|&offset| {
            let mut cost = measure(db, file, reader, offset);
            // `load_contexts` counts the loader environments that tracked
            // queries rebuild cold, which these expectations don't pin.
            // `test_warm_package_read_shadowed_by_a_later_sibling()` reads it.
            cost.work.load_contexts = 0;
            cost
        })
        .collect()
}

pub(super) fn measure(db: &TestDb, file: File, reader: Reader, offset: TextSize) -> Cost {
    let before = Executions::read(db);
    reset_lookup_counts();
    match reader {
        Reader::Goto => {
            file.resolve_at(db, offset);
        },
        Reader::Navigation => {
            navigation_targets(db, file.resolve_at(db, offset));
        },
        Reader::Report => {
            file.suppliers_at(db, offset).unwrap();
        },
    }
    let after = Executions::read(db);
    Cost {
        work: lookup_counts(),
        cross_file_layers: after.cross_file_layers - before.cross_file_layers,
        inherited_layers: after.inherited_layers - before.inherited_layers,
        binding_at_source_call: after.binding_at_source_call - before.binding_at_source_call,
        resolve_export: after.resolve_export - before.resolve_export,
    }
}

struct Executions {
    cross_file_layers: usize,
    inherited_layers: usize,
    binding_at_source_call: usize,
    resolve_export: usize,
}

impl Executions {
    fn read(db: &TestDb) -> Self {
        Self {
            cross_file_layers: db.executions("cross_file_layers"),
            inherited_layers: db.executions("inherited_layers"),
            binding_at_source_call: db.executions("binding_at_source_call"),
            resolve_export: db.executions("resolve_export"),
        }
    }
}

/// `relay` re-exports `f` from `p`, which defines it, and `h` from `q`, which
/// doesn't export it.
const RELAY: Library = (
    "relay",
    "export(f)\nexport(h)\nimportFrom(p, f)\nimportFrom(q, h)\n",
    None,
    "",
);

/// Install `stats`, `p`, `q` and `relay`, each with a minimal `DESCRIPTION`.
fn install(db: &mut TestDb) {
    install_library(db, &[STATS, P, Q, RELAY]);
}

/// A workspace package `mypkg` with a minimal `DESCRIPTION`, an empty
/// `NAMESPACE` and these `R/` files in collation order.
fn workspace_package(db: &mut TestDb, sources: &[(&str, &str)]) -> Vec<File> {
    let description = file_path("w/mypkg/DESCRIPTION");
    db.insert_file(
        description.as_path().unwrap().to_path_buf(),
        String::from("Package: mypkg\nVersion: 1.0.0\n"),
    );
    let package = Package::new(
        &*db,
        description,
        String::from("mypkg"),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = sources
        .iter()
        .map(|(path, source)| {
            File::new(
                &*db,
                file_path(&format!("w/mypkg/R/{path}")),
                FileRevision::zero(),
                Some(source.to_string()),
                Some(package),
            )
        })
        .collect();
    package.set_source_files(db, files.clone());
    let root = workspace_root(db, "w/mypkg");
    root.set_packages(db).to(vec![package]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// The offsets of every occurrence of `needle` in `file`.
fn offsets(db: &TestDb, file: File, needle: &str) -> Vec<TextSize> {
    file.source_text(db)
        .match_indices(needle)
        .map(|(offset, _)| TextSize::from(offset as u32))
        .collect()
}

/// `helper.R`, sourced by two files that attach packages first, reads
/// `filter` twice in a function body that binds it.
fn lexical_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_scripts(db, &[
        ("main.R", "library(p)\nsource(\"helper.R\")\n"),
        ("other.R", "library(relay)\nsource(\"helper.R\")\n"),
        (
            "helper.R",
            "library(q)\nf <- function() {\n  filter <- 1\n  filter\n}\n",
        ),
    ]);
    let helper = files[2];
    let read = *offsets(db, helper, "filter").last().unwrap();
    (helper, vec![read, read])
}

#[test]
fn test_definite_lexical_use() {
    assert_eq!(
        reader_costs(lexical_fixture),
        (
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        tail_expansions: 1,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 1,
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ],
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        tail_expansions: 1,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 1,
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ]
        )
    );
}

/// A function body nested in another reads `filter`, which it binds
/// conditionally and the outer body binds definitely.
fn nested_lexical_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_scripts(db, &[(
        "main.R",
        "f <- function() {\n  filter <- 1\n  g <- function() {\n    if (cond) filter <- 2\n    filter\n  }\n}\n",
    )]);
    let read = *offsets(db, files[0], "filter").last().unwrap();
    (files[0], vec![read, read])
}

#[test]
fn test_nested_conditional_lexical_use() {
    let cost = || Cost {
        work: LookupCounts {
            step_evaluations: 2,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    assert_eq!(
        reader_costs(nested_lexical_fixture),
        (vec![cost(), cost()], vec![cost(), cost()])
    );
}

/// `a.R` reads `x` three times from function bodies, which see the end of
/// the collation, where the later sibling `b.R` binds it.
fn sibling_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_package(db, &[
        (
            "a.R",
            "f <- function() x\ng <- function() x\nh <- function() x\n",
        ),
        ("b.R", "x <- 1\n"),
    ]);
    let mut reads = offsets(db, files[0], "x\n");
    reads.insert(1, reads[0]);
    (files[0], reads)
}

#[test]
fn test_repeated_end_of_file_sibling_reads() {
    let work = LookupCounts {
        step_evaluations: 2,
        alternative_builds: 1,
        file_layer_bindings: 1,
        ..LookupCounts::default()
    };
    let cold = || Cost {
        work,
        cross_file_layers: 1,
        inherited_layers: 1,
        resolve_export: 1,
        ..Cost::default()
    };
    let warm = || Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(
        reader_costs(sibling_fixture),
        (vec![cold(), warm(), warm(), warm()], vec![
            cold(),
            warm(),
            warm(),
            warm()
        ])
    );
}

/// `a.R` binds `x` at its top level and reads it from a function body, which
/// sees the end of the collation, where the later sibling `b.R` shadows it.
fn shadowed_own_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_package(db, &[
        ("a.R", "x <- 1\nf <- function() x\n"),
        ("b.R", "x <- 2\n"),
        ("c.R", "y <- 1\n"),
    ]);
    let read = *offsets(db, files[0], "x\n").last().unwrap();
    (files[0], vec![read, read])
}

#[test]
fn test_warm_package_read_shadowed_by_a_later_sibling() {
    // The own path ends at `b.R` before `a.R`'s top level, so the walk asks
    // whether a sourcing path applies. The package fixes the load order, and
    // a warm query learns that without rebuilding `a.R`'s loader
    // environments.
    for reader in [Reader::Goto, Reader::Report, Reader::Navigation] {
        let mut db = TestDb::new();
        let (file, reads) = shadowed_own_fixture(&mut db);
        // `costs()` resets the counts before each query, so they hold the
        // warm query's work afterwards.
        costs(&db, file, reader, &reads);
        assert_eq!(lookup_counts().load_contexts, 0);
    }
}

/// `main.R` attaches `relay`, then reads `f`, which `relay` re-exports from
/// `p`, and `h`, which `relay` re-exports from `q` without a definition.
fn routed_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_scripts(db, &[("main.R", "library(relay)\nf()\nh()\n")]);
    let main = files[0];
    let f = offsets(db, main, "f()")[0];
    let h = offsets(db, main, "h()")[0];
    (main, vec![f, f, h, h])
}

#[test]
fn test_routed_package_hit_and_miss() {
    assert_eq!(
        reader_costs(routed_fixture),
        (
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 2,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 1,
                    inherited_layers: 1,
                    resolve_export: 1,
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ],
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 2,
                        reexport_chains: 1,
                        reexport_hops: 1,
                        defining_routes: 1,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 1,
                    inherited_layers: 1,
                    resolve_export: 1,
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        reexport_chains: 1,
                        reexport_hops: 1,
                        defining_routes: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        reexport_chains: 1,
                        reexport_hops: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 2,
                        alternative_builds: 1,
                        alternative_chains: 1,
                        tail_expansions: 1,
                        reexport_chains: 1,
                        reexport_hops: 1,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ]
        )
    );
}

/// `helper.R` is sourced twice by `main.R`, between two attaches, and once by
/// `other.R`, so its sourcing contexts have three calls. It reads `f`, which
/// it doesn't bind, `y`, which it binds conditionally, and `x`, which its own
/// top level binds.
fn sourced_fixture(db: &mut TestDb) -> (File, [TextSize; 3]) {
    install(db);
    let files = workspace_scripts(db, &[
        (
            "main.R",
            "library(p)\nsource(\"helper.R\")\nlibrary(q)\nsource(\"helper.R\")\n",
        ),
        ("other.R", "y <- 2\nsource(\"helper.R\")\n"),
        ("helper.R", "if (cond) y <- 1\nf()\ny\nx <- 1\nx\n"),
    ]);
    let helper = files[2];
    let f = offsets(db, helper, "f()")[0];
    let y = *offsets(db, helper, "y\n").last().unwrap();
    let x = *offsets(db, helper, "x\n").last().unwrap();
    (helper, [f, y, x])
}

fn sourced_unbound_read(db: &mut TestDb) -> (File, Vec<TextSize>) {
    let (file, reads) = sourced_fixture(db);
    (file, vec![reads[0], reads[0]])
}

fn sourced_conditional_read(db: &mut TestDb) -> (File, Vec<TextSize>) {
    let (file, reads) = sourced_fixture(db);
    (file, vec![reads[1], reads[1]])
}

fn sourced_own_read(db: &mut TestDb) -> (File, Vec<TextSize>) {
    let (file, reads) = sourced_fixture(db);
    (file, vec![reads[2], reads[2]])
}

#[test]
fn test_sourced_file_unbound_read() {
    assert_eq!(
        reader_costs(sourced_unbound_read),
        (
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 10,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 8,
                        source_call_views: 4,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 3,
                    inherited_layers: 3,
                    binding_at_source_call: 3,
                    resolve_export: 2,
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 10,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 3,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ],
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 10,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 8,
                        source_call_views: 4,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        reexport_chains: 4,
                        defining_routes: 2,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 3,
                    inherited_layers: 3,
                    binding_at_source_call: 3,
                    resolve_export: 2,
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 10,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 3,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        reexport_chains: 4,
                        defining_routes: 2,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ]
        )
    );
}

#[test]
fn test_sourced_file_conditionally_bound_read() {
    assert_eq!(
        reader_costs(sourced_conditional_read),
        (
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 13,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 8,
                        source_call_views: 4,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 3,
                    inherited_layers: 3,
                    binding_at_source_call: 3,
                    resolve_export: 1,
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 13,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 3,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ],
            vec![
                Cost {
                    work: LookupCounts {
                        step_evaluations: 13,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 8,
                        source_call_views: 4,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        reexport_chains: 6,
                        ..LookupCounts::default()
                    },
                    cross_file_layers: 3,
                    inherited_layers: 3,
                    binding_at_source_call: 3,
                    resolve_export: 1,
                },
                Cost {
                    work: LookupCounts {
                        step_evaluations: 13,
                        alternative_builds: 1,
                        alternative_chains: 4,
                        tail_expansions: 3,
                        source_call_bindings: 3,
                        source_call_candidates: 3,
                        file_layer_bindings: 3,
                        reexport_chains: 6,
                        ..LookupCounts::default()
                    },
                    ..Cost::default()
                },
            ]
        )
    );
}

#[test]
fn test_sourced_file_read_bound_by_its_own_top_level() {
    let work = LookupCounts {
        step_evaluations: 1,
        ..LookupCounts::default()
    };
    let cold = || Cost {
        work,
        cross_file_layers: 1,
        ..Cost::default()
    };
    let warm = || Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(
        reader_costs(sourced_own_read),
        (vec![cold(), warm()], vec![cold(), warm()])
    );
}

/// A function body reads `x` after two replacement writes, so navigation
/// follows `x$b` to `x$a` and `x$a` to `x <- list()`, resolving each root
/// use through `File::resolve_use()`.
fn function_replacement_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_scripts(db, &[(
        "main.R",
        "f <- function() {\n  x <- list()\n  x$a <- 1\n  x$b <- 2\n  x\n}\n",
    )]);
    let read = *offsets(db, files[0], "x\n").last().unwrap();
    (files[0], vec![read, read])
}

#[test]
fn test_navigation_through_function_replacements() {
    // One lexical step for goto's read and one for each root use.
    let cost = || Cost {
        work: LookupCounts {
            step_evaluations: 3,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    assert_eq!(navigation_costs(function_replacement_fixture), vec![
        cost(),
        cost()
    ]);
}

/// As [`function_replacement_fixture()`], at the top level of the script.
fn top_level_replacement_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install(db);
    let files = workspace_scripts(db, &[("main.R", "x <- list()\nx$a <- 1\nx$b <- 2\nx\n")]);
    let read = *offsets(db, files[0], "x\n").last().unwrap();
    (files[0], vec![read, read])
}

#[test]
fn test_navigation_through_top_level_replacements() {
    // One step of the file's own top level for goto's read and for each root
    // use.
    let work = LookupCounts {
        step_evaluations: 3,
        ..LookupCounts::default()
    };
    let cold = Cost {
        work,
        cross_file_layers: 1,
        ..Cost::default()
    };
    let warm = Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(navigation_costs(top_level_replacement_fixture), vec![
        cold, warm
    ]);
}

/// A Shiny app whose `app.R` sources `R/a.R`, which the app also autoloads
/// before `R/b.R`. A function body in `a.R` reads `x` twice. `b.R` binds `x`,
/// and `a.R` binds it with `a_x`.
fn shiny_fixture(db: &mut TestDb, a_x: &str) -> (File, Vec<TextSize>) {
    let files = workspace_scripts(db, &[
        ("app.R", "source(\"R/a.R\")\nf()\nshinyApp(ui, server)\n"),
        ("R/a.R", &format!("{a_x}\nf <- function() x\n")),
        ("R/b.R", "x <- \"b\"\n"),
    ]);
    let read = *offsets(db, files[1], "x\n").last().unwrap();
    (files[1], vec![read, read])
}

fn shiny_definite_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    shiny_fixture(db, "x <- 1L")
}

fn shiny_possible_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    shiny_fixture(db, "if (c) x <- 1L")
}

#[test]
fn test_shiny_sourcing_path_that_ends_at_the_caller_end_of_file() {
    // The loader path ends at `b.R` before `a.R`'s top level, which is one
    // more step. The sourcing files come from `File::sourced_by()`, which
    // cold indexes `app.R` (its `cross_file_layers()` and tail). `app.R`
    // sources `a.R` at its top level, so its path starts with `app.R`'s
    // end-of-file `x`, one more step and file layer binding, which ends it.
    // No chain is built.
    let cold = Cost {
        work: LookupCounts {
            step_evaluations: 4,
            tail_expansions: 1,
            file_layer_bindings: 2,
            ..LookupCounts::default()
        },
        cross_file_layers: 2,
        resolve_export: 2,
        ..Cost::default()
    };
    let warm = Cost {
        work: LookupCounts {
            step_evaluations: 4,
            file_layer_bindings: 2,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    let expected = vec![cold, warm];
    let (goto, report) = reader_costs(shiny_definite_fixture);
    assert_eq!(goto, expected);
    assert_eq!(report, expected);
    assert_eq!(navigation_costs(shiny_definite_fixture), expected);
}

#[test]
fn test_shiny_sourcing_path_past_a_possible_own_top_level() {
    // As above, but `a.R` binds `x` conditionally, so the sourcing path
    // continues into `app.R`'s chain after the extra step.
    let cold = Cost {
        work: LookupCounts {
            step_evaluations: 5,
            alternative_builds: 1,
            alternative_chains: 1,
            tail_expansions: 2,
            file_layer_bindings: 3,
            ..LookupCounts::default()
        },
        cross_file_layers: 3,
        inherited_layers: 2,
        resolve_export: 2,
        ..Cost::default()
    };
    let warm = Cost {
        work: LookupCounts {
            step_evaluations: 5,
            alternative_builds: 1,
            alternative_chains: 1,
            tail_expansions: 1,
            file_layer_bindings: 3,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    let expected = vec![cold, warm];
    let (goto, report) = reader_costs(shiny_possible_fixture);
    assert_eq!(goto, expected);
    assert_eq!(report, expected);
    assert_eq!(navigation_costs(shiny_possible_fixture), expected);
}

#[test]
fn test_notebook_read_that_a_later_cell_ends() {
    // The first cell reads `x` in a function body, which sees the later
    // cell's write: one step for the body and one for the later cell. A cell
    // can't be a `source()` target, so the walk doesn't read the workspace's
    // sourcing files, which would index the unrelated `other.R` cold.
    let cold = || Cost {
        work: LookupCounts {
            step_evaluations: 2,
            file_layer_bindings: 1,
            ..LookupCounts::default()
        },
        cross_file_layers: 1,
        resolve_export: 1,
        ..Cost::default()
    };
    let warm = || Cost {
        work: LookupCounts {
            step_evaluations: 2,
            file_layer_bindings: 1,
            ..LookupCounts::default()
        },
        ..Cost::default()
    };
    for reader in [Reader::Goto, Reader::Report, Reader::Navigation] {
        let mut db = TestDb::new();
        let other = workspace_scripts(&mut db, &[("other.R", "y <- 1\n")])[0];
        let (_, cells) = open_notebook(&mut db, &["x <- 1\nf <- function() x\n", "x <- 2\n"]);
        let read = *offsets(&db, cells[0], "x\n").last().unwrap();
        assert_eq!(costs(&db, cells[0], reader, &[read, read]), vec![
            cold(),
            warm()
        ]);
        assert_eq!(db.executions_for("semantic_index", other), 0);
    }
}

#[test]
fn misses_and_incomplete_bindings_do_not_read_package_sites() {
    for reader in [Reader::Report, Reader::Goto] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            ("rlang", "export(current_env)", None, ""),
            ("patpkg", "exportPattern('^z')", None, ""),
            ("base", "", None, ""),
        ]);
        packages[0].set_has_lazy_data_index(&mut db).to(true);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(rlang); library(patpkg); nope(); z_cold()",
        )])[0];
        for name in ["nope", "z_cold"] {
            measure(&db, file, reader, offsets(&db, file, name)[0]);
            assert_eq!(db.executions_of("Package::namespace_sites"), 0);
        }
    }
}

/// Goto and the report share dataset membership on hits and misses, and
/// export evidence on misses. Dataset edits do not invalidate that evidence.
#[test]
fn package_evidence_is_read_on_demand() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[STATS]);
    let file = workspace_scripts(&mut db, &[("main.R", "filter\nmystery\n")])[0];
    let hit = offsets(&db, file, "filter")[0];
    let miss = offsets(&db, file, "mystery")[0];
    let counts = |db: &TestDb| {
        (
            db.executions_of("File::export_is_bound"),
            db.executions_of("Package::has_conditional_export"),
            db.executions_of("export_evidence"),
            db.executions_of("lazy_data_contains"),
        )
    };
    measure(&db, file, Reader::Goto, hit);
    measure(&db, file, Reader::Report, hit);
    assert_eq!(counts(&db), (1, 0, 0, 1));
    measure(&db, file, Reader::Goto, miss);
    assert_eq!(counts(&db), (1, 1, 1, 2));
    measure(&db, file, Reader::Report, miss);
    assert_eq!(counts(&db), (1, 1, 1, 2));
    measure(&db, file, Reader::Report, miss);
    assert_eq!(counts(&db), (1, 1, 1, 2));
    packages[0].set_lazy_data(&mut db, vec![String::from("other")]);
    measure(&db, file, Reader::Report, miss);
    assert_eq!(counts(&db), (1, 1, 1, 3));
    packages[0].set_lazy_data(&mut db, vec![String::from("mystery")]);
    measure(&db, file, Reader::Report, miss);
    assert_eq!(counts(&db), (1, 1, 1, 4));
}

/// A diagnostic pass visits each repeated call independently, but the
/// attach decision depends on the name, not the use kind or call site.
#[test]
fn repeated_callees_share_the_attach_decision() {
    let mut db = TestDb::new();
    let stats = install_library(&mut db, &[STATS])[0];
    let file = workspace_scripts(&mut db, &[("main.R", "filter(); filter(); filter")])[0];
    let reads = offsets(&db, file, "filter");
    assert_eq!(reads.len(), 3);
    for &offset in &reads {
        measure(&db, file, Reader::Report, offset);
        assert_eq!(db.executions_of("Package::attached_binding"), 1);
        assert_eq!(db.executions_of("lazy_data_contains"), 1);
    }
    stats.set_lazy_data(&mut db, vec![String::from("other")]);
    measure(&db, file, Reader::Report, reads[0]);
    assert_eq!(db.executions_of("Package::attached_binding"), 1);
    stats.set_lazy_data(&mut db, vec![String::from("filter")]);
    measure(&db, file, Reader::Report, reads[0]);
    assert_eq!(db.executions_of("Package::attached_binding"), 2);
}

#[test]
fn package_text_edits_reuse_export_metadata() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("front", "exportPattern('.')", Some(""), ""),
        STATS,
    ]);
    let source = packages[0].source_files(&db)[0];
    let file = workspace_scripts(&mut db, &[("main.R", "library(front)\nfilter")])[0];
    let offset = offsets(&db, file, "filter")[0];
    for (text, expected) in [
        ("", "stats"),
        ("filter <- function(x) x", "front"),
        ("", "stats"),
    ] {
        source
            .set_source_text_override(&mut db)
            .to(Some(text.to_string()));
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Expected a supplier report")
        };
        assert_eq!(report.supplying_package(&db), Some(expected));
        assert_eq!(db.executions_of("Package::has_conditional_export"), 1);
        assert_eq!(db.executions_of("export_evidence"), 1);
        assert_eq!(db.executions_of("lazy_data_contains"), 2);
    }
}

/// `front` conditionally exports a `filter` its sources define, in front of
/// `stats`; the script reads `filter` twice.
fn conditional_export_fixture(db: &mut TestDb) -> (File, Vec<TextSize>) {
    install_library(db, &[
        (
            "front",
            "if (unix) export(filter)\n",
            Some("filter <- function(x) x\n"),
            "",
        ),
        STATS,
    ]);
    let files = workspace_scripts(db, &[("main.R", "library(front)\nfilter\n")]);
    let read = *offsets(db, files[0], "filter").last().unwrap();
    (files[0], vec![read, read])
}

/// The step count matches a pattern export in front of `stats`. The cold read
/// parses `front.R` once for its own definitions (`resolve_export` 2 rather
/// than 1), and the report computes one defining route per read, as for any
/// package step with definitions.
#[test]
fn test_conditional_export_with_sources() {
    let walk = |tail_expansions| LookupCounts {
        step_evaluations: 3,
        alternative_builds: 1,
        alternative_chains: 1,
        tail_expansions,
        ..LookupCounts::default()
    };
    let report = |tail_expansions| LookupCounts {
        reexport_chains: 2,
        defining_routes: 2,
        ..walk(tail_expansions)
    };
    let cold = |work| Cost {
        work,
        cross_file_layers: 1,
        inherited_layers: 1,
        resolve_export: 2,
        ..Cost::default()
    };
    let warm = |work| Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(
        reader_costs(conditional_export_fixture),
        (vec![cold(walk(2)), warm(walk(1))], vec![
            cold(report(2)),
            warm(report(1))
        ])
    );
}

/// The own path ends at `helper.R`'s top level. The path from `main.R` reads
/// `main.R`'s end-of-file `x`, the import from the call, which ends it: one
/// more step and file layer binding. Cold, reading it indexes `main.R`,
/// whose `source()` call resolves through `main.R`'s layers and search-path
/// tail.
#[test]
fn test_sourced_file_lazy_read_bound_by_its_own_top_level() {
    let work = LookupCounts {
        step_evaluations: 3,
        file_layer_bindings: 1,
        ..LookupCounts::default()
    };
    let cold = || Cost {
        work: LookupCounts {
            tail_expansions: 1,
            ..work
        },
        cross_file_layers: 2,
        resolve_export: 1,
        ..Cost::default()
    };
    let warm = || Cost {
        work,
        ..Cost::default()
    };
    assert_eq!(
        reader_costs(sourced_lazy_own_read),
        (vec![cold(), warm()], vec![cold(), warm()])
    );
}

/// `helper.R`, which `main.R` sources, binds `x` at its top level and reads
/// it in a function body.
fn sourced_lazy_own_read(db: &mut TestDb) -> (File, Vec<TextSize>) {
    let files = workspace_scripts(db, &[
        ("main.R", "source(\"helper.R\")\n"),
        ("helper.R", "x <- 1\ng <- function() x\n"),
    ]);
    let read = *offsets(db, files[1], "x\n").last().unwrap();
    (files[1], vec![read, read])
}

/// A script that binds `x` at its top level, reads it in a function body and
/// reads `y`, which nothing binds, in another.
const GATE_SCRIPT: &str = "x <- 1\ng <- function() x\nh <- function() y\n";

/// Ten scripts `s0.R` to `s9.R`, each [`GATE_SCRIPT`], that source nothing.
fn gate_workspace(db: &mut TestDb) -> Vec<File> {
    let names: Vec<String> = (0..10).map(|index| format!("s{index}.R")).collect();
    let scripts: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), GATE_SCRIPT))
        .collect();
    workspace_scripts(db, &scripts)
}

/// Goto's work for the read of `x` in a function body of `s0.R`, which binds
/// `x` at its top level, in [`gate_workspace()`]: cold, warm, after an edit
/// that only moves the read's offset, after an edit to another script, after
/// `s1.R` starts sourcing `s0.R`, after an edit that only moves that call's
/// offset, and after `s1.R` stops sourcing `s0.R`.
///
/// The read reads the files that source `s0.R` at their top level, so a cold
/// read indexes every script to build that reverse map, and after any
/// workspace edit the edited script is indexed again to revalidate it. While
/// `s1.R` sources `s0.R`, the path from `s1.R` adds one step and one file
/// layer binding, `s1.R`'s end-of-file `x`, which ends it. Indexing `s1.R`
/// expands its search-path tail, through which its `source()` call resolves.
#[test]
fn test_lazy_read_bound_by_its_own_top_level_across_workspace_edits() {
    let work = LookupCounts {
        step_evaluations: 2,
        ..LookupCounts::default()
    };
    let sourced = LookupCounts {
        step_evaluations: 3,
        tail_expansions: 1,
        file_layer_bindings: 1,
        ..work
    };
    let reindexed = GateCost {
        work,
        semantic_index: 1,
        ..GateCost::default()
    };
    assert_eq!(gate_sequence("x\n"), [
        GateCost {
            work: LookupCounts {
                load_contexts: 2,
                ..work
            },
            semantic_index: 10,
            top_level_sourcing_files_by_target: 1,
            ..GateCost::default()
        },
        GateCost {
            work,
            ..GateCost::default()
        },
        reindexed,
        reindexed,
        GateCost {
            work: LookupCounts {
                load_contexts: 1,
                ..sourced
            },
            semantic_index: 1,
            top_level_sourcing_files_by_target: 1,
            ..GateCost::default()
        },
        GateCost {
            work: sourced,
            semantic_index: 1,
            ..GateCost::default()
        },
        GateCost {
            top_level_sourcing_files_by_target: 1,
            ..reindexed
        },
    ]);
}

/// The control for the bound read above, through the same edits: the read
/// of `y` in another function body of `s0.R`, which nothing binds.
#[test]
fn test_unbound_lazy_read_across_workspace_edits() {
    let work = LookupCounts {
        step_evaluations: 2,
        alternative_builds: 1,
        alternative_chains: 1,
        tail_expansions: 1,
        ..LookupCounts::default()
    };
    // With `s1.R` as a caller, the read also walks `s1.R`'s sourcing path:
    // `s1.R`'s file layer, then its chain.
    let sourced = LookupCounts {
        step_evaluations: 4,
        alternative_chains: 2,
        tail_expansions: 3,
        file_layer_bindings: 1,
        ..work
    };
    let reindexed = GateCost {
        work,
        semantic_index: 1,
        ..GateCost::default()
    };
    assert_eq!(gate_sequence("y\n"), [
        GateCost {
            work: LookupCounts {
                load_contexts: 2,
                ..work
            },
            semantic_index: 10,
            sourcing_files_by_target: 1,
            ..GateCost::default()
        },
        GateCost {
            work,
            ..GateCost::default()
        },
        reindexed,
        reindexed,
        GateCost {
            work: LookupCounts {
                load_contexts: 5,
                ..sourced
            },
            semantic_index: 1,
            sourcing_files_by_target: 1,
            ..GateCost::default()
        },
        GateCost {
            work: LookupCounts {
                load_contexts: 1,
                ..sourced
            },
            semantic_index: 1,
            ..GateCost::default()
        },
        GateCost {
            sourcing_files_by_target: 1,
            ..reindexed
        },
    ]);
}

/// Goto's work for the last read matching `needle` in `s0.R` of
/// [`gate_workspace()`], measured in a fresh database through the sequence
/// that [`test_lazy_read_bound_by_its_own_top_level_across_workspace_edits()`]
/// describes.
fn gate_sequence(needle: &str) -> [GateCost; 7] {
    let mut db = TestDb::new();
    let files = gate_workspace(&mut db);
    let reader = files[0];
    let edit = |db: &mut TestDb, file: File, text: &str| {
        file.set_source_text_override(db)
            .to(Some(String::from(text)));
        gate_cost(db, reader, needle)
    };
    let cold = gate_cost(&db, reader, needle);
    let warm = gate_cost(&db, reader, needle);
    let offset_edit = edit(&mut db, reader, &format!("\n{GATE_SCRIPT}"));
    let unrelated_edit = edit(&mut db, files[5], &format!("{GATE_SCRIPT}z <- 1\n"));
    let caller_added = edit(&mut db, files[1], "source(\"s0.R\")\n");
    let caller_offset_edit = edit(&mut db, files[1], "\nsource(\"s0.R\")\n");
    let caller_removed = edit(&mut db, files[1], GATE_SCRIPT);
    [
        cold,
        warm,
        offset_edit,
        unrelated_edit,
        caller_added,
        caller_offset_edit,
        caller_removed,
    ]
}

/// The control for the bound read above: the read of `y`, which `s0.R`
/// doesn't bind, walks the sourcing contexts, so a cold read indexes every
/// script to build the reverse map of `source()` targets.
#[test]
fn test_unbound_lazy_read_in_an_unsourced_workspace() {
    let mut db = TestDb::new();
    let files = gate_workspace(&mut db);
    let work = LookupCounts {
        step_evaluations: 2,
        alternative_builds: 1,
        alternative_chains: 1,
        tail_expansions: 1,
        ..LookupCounts::default()
    };
    assert_eq!(
        [
            gate_cost(&db, files[0], "y\n"),
            gate_cost(&db, files[0], "y\n")
        ],
        [
            GateCost {
                work: LookupCounts {
                    load_contexts: 2,
                    ..work
                },
                semantic_index: 10,
                sourcing_files_by_target: 1,
                ..GateCost::default()
            },
            GateCost {
                work,
                ..GateCost::default()
            },
        ]
    );
}

/// A package file can't be sourced, so its bound lazy read reads no reverse
/// map, though the workspace holds scripts. Learning that reads the file's
/// load kind, one more load context cold. The unbound read of `y` in the same
/// file is the control.
#[test]
fn test_package_file_lazy_read_reads_no_reverse_map() {
    let cold_and_warm = |needle: &str| {
        let mut db = TestDb::new();
        gate_workspace(&mut db);
        let package = gate_package(&mut db);
        [
            gate_cost(&db, package, needle),
            gate_cost(&db, package, needle),
        ]
    };
    let expected = |work: LookupCounts| {
        [
            GateCost {
                work: LookupCounts {
                    load_contexts: 2,
                    ..work
                },
                semantic_index: 1,
                ..GateCost::default()
            },
            GateCost {
                work,
                ..GateCost::default()
            },
        ]
    };
    // The bound read's cold second load context comes from the
    // `can_be_sourced()` guard that the unbound read already pays.
    assert_eq!(
        cold_and_warm("x\n"),
        expected(LookupCounts {
            step_evaluations: 2,
            ..LookupCounts::default()
        })
    );
    assert_eq!(
        cold_and_warm("y\n"),
        expected(LookupCounts {
            step_evaluations: 2,
            alternative_builds: 1,
            alternative_chains: 1,
            tail_expansions: 1,
            ..LookupCounts::default()
        })
    );
}

/// An eager read runs while its file's `source()` calls run, before their
/// callers' later writes, so it reads neither reverse map, though `main.R`
/// sources `defs.R` at its top level and then rebinds `x`.
#[test]
fn test_eager_read_reads_no_top_level_callers() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("defs.R", "x <- 1\nx\n"),
        ("main.R", "source(\"defs.R\")\nx <- \"after\"\n"),
    ]);
    assert_eq!(gate_cost(&db, files[0], "x\n"), GateCost {
        work: LookupCounts {
            step_evaluations: 1,
            load_contexts: 1,
            ..LookupCounts::default()
        },
        semantic_index: 1,
        ..GateCost::default()
    });
}

/// A workspace package `mypkg` whose one file is [`GATE_SCRIPT`], added beside
/// the workspace's scripts. Returns the package file.
fn gate_package(db: &mut TestDb) -> File {
    let scripts_root = db.workspace_roots().roots(db)[0];
    let files = workspace_package(db, &[("a.R", GATE_SCRIPT)]);
    let package_root = db.workspace_roots().roots(db)[0];
    db.workspace_roots()
        .set_roots(db)
        .to(vec![scripts_root, package_root]);
    files[0]
}

/// The work of one goto query and the executions of the semantic index and
/// of both reverse maps of `source()` targets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct GateCost {
    work: LookupCounts,
    semantic_index: usize,
    sourcing_files_by_target: usize,
    top_level_sourcing_files_by_target: usize,
}

/// The cost of goto at the last occurrence of `needle` in `file`.
fn gate_cost(db: &TestDb, file: File, needle: &str) -> GateCost {
    let executions = |db: &TestDb| {
        (
            db.executions_of("File::semantic_index"),
            db.executions_of("sourcing_files_by_target"),
            db.executions_of("top_level_sourcing_files_by_target"),
        )
    };
    let before = executions(db);
    reset_lookup_counts();
    let offset = *offsets(db, file, needle).last().unwrap();
    file.resolve_at(db, offset);
    let work = lookup_counts();
    let after = executions(db);
    GateCost {
        work,
        semantic_index: after.0 - before.0,
        sourcing_files_by_target: after.1 - before.1,
        top_level_sourcing_files_by_target: after.2 - before.2,
    }
}

#[test]
fn navigation_and_reports_visit_possible_deferred_attaches() {
    let mut db = TestDb::new();
    install_library(&mut db, &[P]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(p); function() f()",
    )])[0];
    let offset = offsets(&db, file, "f()")[0];
    for reader in [Reader::Goto, Reader::Report] {
        assert_eq!(measure(&db, file, reader, offset).work.step_evaluations, 3);
    }
}

#[test]
fn navigation_and_reports_share_caller_attach_events() {
    let mut db = TestDb::new();
    install_library(&mut db, &[P]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "if (flag) library(p); source('h.R')"),
        ("h.R", "f(); function() f()"),
    ]);
    for (offset, checks) in offsets(&db, files[1], "f()").into_iter().zip([1, 2]) {
        for reader in [Reader::Goto, Reader::Report] {
            measure(&db, files[1], reader, offset);
            assert_eq!(db.executions_of("File::caller_attach_view"), checks);
            assert_eq!(db.executions_of("File::caller_attach_events"), 1);
        }
    }
}

#[test]
fn repeated_calls_share_the_rank_index_replay_and_projection() {
    for (prefix, checks) in [("", 0), ("if (flag) library(p); ", 50)] {
        let mut db = TestDb::new();
        install_library(&mut db, &[P]);
        let calls = "source('h.R'); ".repeat(50);
        let files = workspace_scripts(&mut db, &[
            ("main.R", &format!("{prefix}{calls}")),
            ("h.R", "f()"),
        ]);
        for reader in [Reader::Goto, Reader::Report] {
            let cost = measure(&db, files[1], reader, TextSize::from(0));
            assert_eq!(cost.work.alternative_chains, 51);
            assert_eq!(db.executions_of("File::caller_attach_view"), checks);
            let replays = usize::from(checks != 0);
            assert_eq!(db.executions_of("File::caller_attach_events"), replays);
            assert_eq!(db.executions_of("attach_replay"), replays);
            assert_eq!(db.executions_of("attach_suppliers"), replays);
            assert_eq!(db.executions_of("File::source_attach_offsets"), replays);
        }
    }
}

#[test]
fn a_caller_replays_once_and_only_for_names_that_reach_its_attaches() {
    for prefix in ["", "if (flag) library(p); "] {
        let mut db = TestDb::new();
        install_library(&mut db, &[P]);
        let main = format!("{prefix}f <- function() 1; source('h.R')");
        let mut helper = String::from("f(); ");
        for number in 0..60 {
            helper.push_str(&format!("name{number}(); "));
        }
        let file = workspace_scripts(&mut db, &[("main.R", &main), ("h.R", &helper)])[1];
        for reader in [Reader::Goto, Reader::Report] {
            measure(&db, file, reader, TextSize::from(0));
        }
        assert_eq!(db.executions_of("File::caller_attach_events"), 0);
        assert_eq!(db.executions_of("attach_replay"), 0);
        assert_eq!(db.executions_of("attach_suppliers"), 0);
        for offset in offsets(&db, file, "name") {
            assert!(file.name_may_be_in_scope(&db, offset));
            measure(&db, file, Reader::Goto, offset);
        }
        let replays = usize::from(!prefix.is_empty());
        assert_eq!(db.executions_of("File::caller_attach_events"), replays);
        assert_eq!(db.executions_of("attach_replay"), replays);
        assert_eq!(db.executions_of("attach_suppliers"), 60 * replays);
    }
}

#[test]
fn deferred_uses_with_the_same_attach_view_share_one_replay() {
    let mut db = TestDb::new();
    install_library(&mut db, &[P]);
    let names = (0..60)
        .map(|number| format!("name{number}(); "))
        .collect::<String>();
    let script = format!("if (flag) library(p); run <- function() {{ {names} }}");
    let file = workspace_scripts(&mut db, &[("main.R", &script)])[0];
    for offset in offsets(&db, file, "name") {
        assert!(file.name_may_be_in_scope(&db, offset));
    }
    assert_eq!(db.executions_of("attach_replay"), 1);
    assert_eq!(db.executions_of("attach_suppliers"), 60);
}

#[test]
fn untracked_lookups_recycle_shifted_replay_keys() {
    let mut db = TestDb::new();
    install_library(&mut db, &[P]);
    let file = workspace_scripts(&mut db, &[("main.R", "")])[0];
    // Salsa 0.28 has a separate LRU per shard and keeps three active
    // revisions. Allow enough shifts for a stale slot in the same shard
    // without assuming any particular hash distribution.
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let shards = (cpus * 4).next_power_of_two();
    let suppliers = "attach_suppliers::interned_arguments";
    for shift in 0..=3 * shards {
        let prefix = "library(p); ".repeat(shift);
        let source = format!("{prefix}if (flag) library(p); run <- function() f()");
        file.set_source_text_override(&mut db).to(Some(source));
        let offset = offsets(&db, file, "f()")[0];
        file.resolve_at(&db, offset);
        file.suppliers_at(&db, offset);
        if db.reused_slot("ReplayKey") && db.reused_slot(suppliers) {
            break;
        }
    }
    assert!(db.reused_slot("ReplayKey"));
    assert!(db.reused_slot(suppliers));
}
