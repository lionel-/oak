//! The untyped site probe ([`File::resolve_at()`]) and supplier report
//! ([`File::suppliers_at()`]) asserted side by side for the same use.

use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::navigation_targets;
use crate::test_path::file_path;
pub(super) use crate::testing::install_library;
pub(super) use crate::testing::workspace_scripts;
pub(super) use crate::testing::Library;
use crate::tests::environment_packages::package;
use crate::tests::environment_packages::resolved;
use crate::tests::environment_packages::script;
use crate::tests::environment_packages::set_environments;
use crate::tests::environment_packages::workspace;
use crate::tests::lazy_use::append_lazy_use;
use crate::tests::test_db::library_root;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;
use crate::Package;
use crate::PackageFiles;
use crate::Supplier;
use crate::SupplierEvidence;

pub(super) const STATS: Library = (
    "stats",
    "export(filter)\n",
    Some("filter <- function(x) x\n"),
    "",
);

/// What goto and the report give at one use. Definitions are named as
/// [`positions()`] gives them, suppliers as [`describe()`] gives them, and
/// paths by their sourcing file (`own` for the file's own context).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Readers {
    goto: Vec<String>,
    pub(super) paths: Vec<(String, Vec<String>)>,
    uncertain_attach: bool,
    packages: Vec<String>,
    supplying_package: Option<String>,
}

pub(super) fn readers(db: &TestDb, file: File, offset: TextSize) -> Readers {
    let report = file.suppliers_at(db, offset).unwrap();
    Readers {
        goto: positions(db, &file.resolve_at(db, offset)),
        paths: report
            .paths
            .iter()
            .map(|path| {
                assert_ends_at_definite_binding(&path.suppliers);
                let context = match path.sourcing_file {
                    Some(file) => file_name(db, file),
                    None => String::from("own"),
                };
                (context, describe(db, &path.suppliers))
            })
            .collect(),
        uncertain_attach: report.uncertain_attach,
        packages: report
            .packages
            .iter()
            .map(|package| package.name(db).clone())
            .collect(),
        supplying_package: report.supplying_package(db).map(String::from),
    }
}

/// Check a path's shape: only the last supplier can end the path.
fn assert_ends_at_definite_binding(suppliers: &[Supplier]) {
    if let Some((_, front)) = suppliers.split_last() {
        assert!(!front.iter().any(Supplier::ends_path));
    }
}

fn file_name(db: &TestDb, file: File) -> String {
    file.path(db).file_name().unwrap().to_string()
}

/// Each definition as `file:line:column` of its name, 1-based.
fn positions(db: &TestDb, definitions: &[Definition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| {
            let file = definition.file(db);
            let offset = usize::from(definition.name_range(db).unwrap().start());
            let before = &file.source_text(db)[..offset];
            let line = before.matches('\n').count() + 1;
            let column = offset - before.rfind('\n').map_or(0, |newline| newline + 1) + 1;
            format!("{}:{line}:{column}", file_name(db, file))
        })
        .collect()
}

/// Each supplier by kind, then route or definitions, with a trailing `?`
/// when it is not definite. Package definitions show their route, then the
/// definitions.
fn describe(db: &TestDb, suppliers: &[Supplier]) -> Vec<String> {
    let package_name = |package: &Package| package.name(db).clone();
    let route = |route: &[Package]| route.iter().map(package_name).collect::<Vec<_>>().join(">");
    suppliers
        .iter()
        .map(|supplier| {
            let line = match &supplier.evidence {
                SupplierEvidence::UnidentifiedEnvironment => String::from("environment gap"),
                SupplierEvidence::Definitions {
                    definitions,
                    route: path,
                } if path.is_empty() => {
                    format!("definitions {}", positions(db, definitions).join(","))
                },
                SupplierEvidence::Definitions {
                    definitions,
                    route: path,
                } => format!(
                    "definitions {} {}",
                    route(path),
                    positions(db, definitions).join(",")
                ),
                SupplierEvidence::MixedReexport { definitions } => {
                    format!("mixed {}", positions(db, definitions).join(","))
                },
                SupplierEvidence::Exported { route: path } => {
                    format!("export {}", route(path))
                },
                SupplierEvidence::LazyData { package, .. } => {
                    format!("lazy {}", package_name(package))
                },
                SupplierEvidence::PatternExport { package } => {
                    format!("pattern {}", package_name(package))
                },
                SupplierEvidence::ConditionalExport { package } => {
                    format!("conditional {}", package_name(package))
                },
                SupplierEvidence::UnknownPackage { name } => format!("unknown {name}"),
                SupplierEvidence::Unindexed { package: None } => String::from("unindexed base"),
                SupplierEvidence::Unindexed {
                    package: Some(package),
                } => {
                    format!("unindexed {}", package_name(package))
                },
            };
            match supplier.definite {
                true => line,
                false => format!("{line}?"),
            }
        })
        .collect()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn paths(items: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    items
        .iter()
        .map(|(context, suppliers)| (context.to_string(), strings(suppliers)))
        .collect()
}

/// A workspace package `mypkg` with this `NAMESPACE` and one `R/` file.
fn workspace_package(db: &mut TestDb, namespace: &str, source: &str) -> File {
    let package = Package::new(
        &*db,
        file_path("w/mypkg/DESCRIPTION"),
        String::from("mypkg"),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::parse(namespace).unwrap()),
        PackageFiles::default(),
        Vec::new(),
    );
    let file = File::new(
        &*db,
        file_path("w/mypkg/R/g.R"),
        FileRevision::zero(),
        Some(source.to_string()),
        Some(package),
    );
    package.set_source_files(db, vec![file]);
    let root = workspace_root(db, "w/mypkg");
    root.set_packages(db).to(vec![package]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    file
}

/// The offset of the last occurrence of `needle` in `file`.
fn last(db: &TestDb, file: File, needle: &str) -> TextSize {
    TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32)
}

fn script_readers(libraries: &[Library], source: &str, needle: &str) -> Readers {
    let mut db = TestDb::new();
    install_library(&mut db, libraries);
    let files = workspace_scripts(&mut db, &[("main.R", source)]);
    readers(&db, files[0], last(&db, files[0], needle))
}

fn sourced_readers(main: &str, helper: &str, needle: &str) -> Readers {
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS]);
    let files = workspace_scripts(&mut db, &[("main.R", main), ("helper.R", helper)]);
    readers(&db, files[1], last(&db, files[1], needle))
}

#[test]
fn test_top_level_scope_with_a_local_write_and_a_resolved_forward() {
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "if (cond) filter <- 1 else source(\"helper.R\")\nfilter\n",
        ),
        ("helper.R", "filter <- 2\n"),
    ]);
    assert_eq!(
        readers(&db, files[0], last(&db, files[0], "filter")),
        Readers {
            goto: strings(&["main.R:1:11", "helper.R:1:1"]),
            paths: paths(&[("own", &["definitions main.R:1:11,helper.R:1:1"])]),
            uncertain_attach: false,
            packages: strings(&[]),
            supplying_package: None,
        }
    );
}

#[test]
fn test_top_level_scope_with_a_local_write_and_an_unresolved_source() {
    let readers = script_readers(
        &[STATS],
        "if (cond) filter <- 1 else source(\"missing.R\")\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["main.R:1:11", "stats.R:1:1"]),
        paths: paths(&[("own", &[
            "definitions main.R:1:11?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

/// The global `source()` imports into the body's view of the global frame,
/// so the read takes the possible local, then the import at file scope. The
/// local arm adds nothing to the global step, which is definite.
#[test]
fn test_function_scope_with_a_local_write_and_a_resolved_forward() {
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "f <- function() {\n  if (cond) filter <- 1 else source(\"helper.R\")\n  filter\n}\n",
        ),
        ("helper.R", "filter <- 2\n"),
    ]);
    assert_eq!(
        readers(&db, files[0], last(&db, files[0], "filter")),
        Readers {
            goto: strings(&["main.R:2:13", "helper.R:1:1"]),
            paths: paths(&[("own", &[
                "definitions main.R:2:13?",
                "definitions helper.R:1:1",
            ])]),
            uncertain_attach: false,
            packages: strings(&[]),
            supplying_package: None,
        }
    );
}

#[test]
fn test_function_scope_with_a_local_write_and_an_unresolved_source() {
    let readers = script_readers(
        &[STATS],
        "f <- function() {\n  if (cond) filter <- 1 else source(\"missing.R\")\n  filter\n}\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["main.R:2:13", "stats.R:1:1"]),
        paths: paths(&[("own", &[
            "definitions main.R:2:13?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

/// A conditional write in a function and a conditional write at the top
/// level of a sourced file. Both are on every path, in lookup order, in
/// front of each context's own layers; goto lists each definition once. The
/// call's own import does not count as a later write by `main.R`.
#[test]
fn test_lexical_and_own_top_level_evidence_start_every_path() {
    let readers = sourced_readers(
        "source(\"helper.R\")\n",
        "if (flag) filter <- function(y) y\nf <- function() {\n  if (flag) filter <- function(x) x\n  filter()\n}\n",
        "filter()",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["helper.R:3:13", "helper.R:1:11", "stats.R:1:1"]),
        paths: paths(&[
            ("own", &[
                "definitions helper.R:3:13?",
                "definitions helper.R:1:11?",
                "definitions stats stats.R:1:1",
            ]),
            ("main.R", &[
                "definitions helper.R:3:13?",
                "definitions helper.R:1:11?",
                "definitions stats stats.R:1:1",
            ]),
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_lexical_winner() {
    let readers = script_readers(
        &[STATS],
        "f <- function() {\n  filter <- 1\n  filter\n}\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["main.R:2:3"]),
        paths: paths(&[("own", &["definitions main.R:2:3"])]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: None,
    });
}

#[test]
fn test_shiny_loader_sibling_and_sourcing_call_bind_the_name() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source(\"R/a.R\")\nf()\nshinyApp(ui, server)\n"),
        ("R/a.R", "x <- 1L\nf <- function() x\n"),
        ("R/b.R", "x <- \"b\"\n"),
    ]);
    assert_eq!(readers(&db, files[1], last(&db, files[1], "x")), Readers {
        goto: strings(&["b.R:1:1", "a.R:1:1"]),
        paths: paths(&[
            ("own", &["definitions b.R:1:1"]),
            ("app.R", &["definitions a.R:1:1"])
        ]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: None,
    });
}

#[test]
fn test_possible_attach_with_a_definition() {
    let readers = script_readers(
        &[
            (
                "pkga",
                "export(filter)\n",
                Some("filter <- function() 1\n"),
                "",
            ),
            STATS,
        ],
        "if (flag) library(pkga)\nfilter()\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["pkga.R:1:1", "stats.R:1:1"]),
        paths: paths(&[("own", &[
            "definitions pkga pkga.R:1:1?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: true,
        packages: strings(&["pkga", "stats"]),
        supplying_package: None,
    });
}

pub(super) const P: Library = ("p", "export(f)\n", Some("f <- function() 1\n"), "");
pub(super) const Q: Library = ("q", "export(f)\n", Some("f <- function() 2\n"), "");
const WRAPPER: Library = ("wrapper", "", Some(""), "unindexed");

#[test]
fn test_reached_gap_without_a_supplier() {
    let readers = script_readers(
        &[WRAPPER],
        "if (flag) library(wrapper)\nmystery()\n",
        "mystery",
    );
    assert_eq!(readers, Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["unindexed base?"])]),
        uncertain_attach: true,
        packages: strings(&["wrapper"]),
        supplying_package: None,
    });
}

#[test]
fn test_reached_gap_in_front_of_a_supplier() {
    let readers = script_readers(
        &[P, Q, WRAPPER],
        "library(q)\nif (flag) library(wrapper)\nf()\n",
        "f()",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["q.R:1:1"]),
        paths: paths(&[("own", &["definitions q q.R:1:1"])]),
        uncertain_attach: true,
        packages: strings(&["wrapper", "q"]),
        supplying_package: None,
    });
}

#[test]
fn test_gap_before_an_attach_leaves_it_possible() {
    let readers = script_readers(
        &[P, Q, WRAPPER],
        "if (flag) library(wrapper)\nlibrary(q)\nf()\n",
        "f()",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["q.R:1:1"]),
        paths: paths(&[("own", &["definitions q q.R:1:1?", "unindexed base?"])]),
        uncertain_attach: true,
        packages: strings(&["q", "wrapper"]),
        supplying_package: None,
    });
}

#[test]
fn test_explicit_export_without_sources() {
    let readers = script_readers(
        &[("dplyr", "export(filter)\n", None, ""), STATS],
        "library(dplyr)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["export dplyr"])]),
        uncertain_attach: false,
        packages: strings(&["dplyr"]),
        supplying_package: Some(String::from("dplyr")),
    });
}

#[test]
fn test_import_from_a_package_that_is_not_installed() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("base", "", Some("f <- function() 1\n"), "")]);
    let file = workspace_package(&mut db, "importFrom(missing, f)\n", "g <- function() f()\n");
    assert_eq!(readers(&db, file, last(&db, file, "f()")), Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["unknown missing"])]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: Some(String::from("missing")),
    });
}

#[test]
fn test_pattern_export() {
    let readers = script_readers(
        &[("pat", "exportPattern(\"^[a-z]\")\n", None, ""), STATS],
        "library(pat)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1"]),
        paths: paths(&[("own", &["pattern pat", "definitions stats stats.R:1:1"])]),
        uncertain_attach: false,
        packages: strings(&["pat", "stats"]),
        supplying_package: Some(String::from("stats")),
    });
}

#[test]
fn test_conditional_export() {
    let readers = script_readers(
        &[
            (
                "cond",
                "if (unix) export(filter)\n",
                Some("filter <- function(x) x\n"),
                "",
            ),
            STATS,
        ],
        "library(cond)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["cond.R:1:1", "stats.R:1:1"]),
        paths: paths(&[("own", &[
            "definitions cond cond.R:1:1?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: false,
        packages: strings(&["cond", "stats"]),
        supplying_package: Some(String::from("stats")),
    });
}

/// A conditional `export()` of a name that an unconditional directive or the
/// known export list also exports adds nothing: `front` binds `filter`
/// definitely, for goto and the report.
#[test]
fn test_conditional_export_overlapping_another_export_is_definite() {
    for (namespace, export_names) in [
        ("export(filter)\nif (unix) export(filter)\n", None),
        (
            "exportPattern(\"^filter$\")\nif (unix) export(filter)\n",
            None,
        ),
        (
            "if (unix) export(filter)\n",
            Some(vec![String::from("filter")]),
        ),
    ] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            ("front", namespace, Some("filter <- function(x) x\n"), ""),
            STATS,
        ]);
        if export_names.is_some() {
            packages[0].set_export_names(&mut db, export_names);
        }
        let files = workspace_scripts(&mut db, &[("main.R", "library(front)\nfilter\n")]);
        assert_eq!(
            readers(&db, files[0], last(&db, files[0], "filter")),
            Readers {
                goto: strings(&["front.R:1:1"]),
                paths: paths(&[("own", &["definitions front front.R:1:1"])]),
                uncertain_attach: false,
                packages: strings(&["front"]),
                supplying_package: Some(String::from("front")),
            }
        );
    }
}

/// A conditional export offers only the package's own definitions. A
/// conditional re-export of an import stays metadata evidence and doesn't
/// follow the import to `donor`; with an own definition, the route ends at
/// `wrapper`.
#[test]
fn test_conditional_reexport_offers_only_own_definitions() {
    let donor: Library = (
        "donor",
        "export(filter)\n",
        Some("filter <- function(d) d\n"),
        "",
    );
    let namespace = "importFrom(donor, filter)\nif (unix) export(filter)\n";

    let readers_without_own = script_readers(
        &[("wrapper", namespace, Some(""), ""), donor, STATS],
        "library(wrapper)\nfilter\n",
        "filter",
    );
    assert_eq!(readers_without_own, Readers {
        goto: strings(&["stats.R:1:1"]),
        paths: paths(&[("own", &[
            "conditional wrapper?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: false,
        packages: strings(&["wrapper", "stats"]),
        supplying_package: Some(String::from("stats")),
    });

    let readers_with_own = script_readers(
        &[
            ("wrapper", namespace, Some("filter <- function(w) w\n"), ""),
            donor,
            STATS,
        ],
        "library(wrapper)\nfilter\n",
        "filter",
    );
    assert_eq!(readers_with_own, Readers {
        goto: strings(&["wrapper.R:1:1", "stats.R:1:1"]),
        paths: paths(&[("own", &[
            "definitions wrapper wrapper.R:1:1?",
            "definitions stats stats.R:1:1"
        ],)]),
        uncertain_attach: false,
        packages: strings(&["wrapper", "stats"]),
        supplying_package: Some(String::from("stats")),
    });
}

#[test]
fn test_lazy_data() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[("pkg", "", Some(""), ""), STATS]);
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    let files = workspace_scripts(&mut db, &[("main.R", "library(pkg)\nfilter\n")]);
    assert_eq!(
        readers(&db, files[0], last(&db, files[0], "filter")),
        Readers {
            goto: vec![],
            paths: paths(&[("own", &["lazy pkg"],)]),
            uncertain_attach: false,
            packages: strings(&["pkg"]),
            supplying_package: Some(String::from("pkg")),
        }
    );
}

#[test]
fn conditional_write_and_its_fallback_have_distinct_suppliers() {
    let front = (
        "front",
        "exportPattern('.')",
        Some("if (flag) filter <- function(y) y"),
        "",
    );
    let got = script_readers(&[front, STATS], "library(front)\nfilter", "filter");
    assert_eq!(
        got.paths,
        paths(&[("own", &[
            "definitions front front.R:1:11?",
            "definitions stats stats.R:1:1",
        ])])
    );
    assert_eq!(got.packages, strings(&["front", "stats"]));
}

#[test]
fn mixed_reexport_ends_the_path_without_a_unique_route() {
    let relay = (
        "relay",
        "export(f)\nimportFrom(p, f)",
        Some("if (flag) f <- function(y) y"),
        "",
    );
    for (libraries, expected, consulted) in [
        (vec![relay, P], "mixed relay.R:1:11,p.R:1:1", vec![
            "relay", "p",
        ]),
        (vec![relay], "mixed relay.R:1:11", vec!["relay"]),
    ] {
        let got = script_readers(&libraries, "library(relay)\nf", "f");
        assert_eq!(got.paths, paths(&[("own", &[expected])]));
        assert_eq!(got.packages, strings(&consulted));
        assert_eq!(got.supplying_package, None);
    }
}

#[test]
fn an_absent_named_donor_can_still_declare_the_callee() {
    for (donor, count) in [("base", 0), ("missing", 1)] {
        let mut db = TestDb::new();
        let file = workspace_package(
            &mut db,
            &format!("importFrom({donor}, quote)"),
            "quote(y <- 1)",
        );
        let got = readers(&db, file, last(&db, file, "quote"));
        assert_eq!(got.goto, Vec::<String>::new());
        assert_eq!(got.supplying_package.as_deref(), Some(donor));
        assert_eq!(file.semantic_index(&db).export("y").count(), count);
    }
}

#[test]
fn a_relay_keeps_the_argument_scope_but_only_finished_lookup_selects_own_sites() {
    for (own, targets) in [
        ("", vec!["shiny.R:1:1"]),
        ("reactive <- function(x) x", vec!["relay.R:1:1"]),
        ("if (flag) reactive <- function(x) x", vec![
            "relay.R:1:11",
            "shiny.R:1:1",
        ]),
    ] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            (
                "relay",
                "export(reactive)\nimportFrom(shiny, reactive)",
                Some(own),
                "",
            ),
            (
                "shiny",
                "export(reactive)",
                Some("reactive <- function(expr) expr"),
                "",
            ),
        ]);
        let file = workspace_scripts(&mut db, &[(
            "a.R",
            "library(relay); p <- 'a.R'; reactive({ p <- 1 }); source(p)",
        )])[0];
        assert_eq!(file.semantic_index(&db).scope_ids().count(), 2);
        assert!(file.source_sites(&db).is_empty());
        for package in packages {
            assert_eq!(
                db.executions_for("File::semantic_index", package.source_files(&db)[0]),
                0
            );
        }
        assert_eq!(
            readers(&db, file, last(&db, file, "reactive")).goto,
            targets
        );
    }
}

#[test]
fn named_import_without_targets_reports_only_the_donor() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    for donor in [None, Some(("p", "if (unix) export(f)", None, ""))] {
        let mut db = TestDb::new();
        let mut libraries = vec![relay];
        libraries.extend(donor);
        install_library(&mut db, &libraries);
        for (import, route) in [
            ("importFrom(p, f)", "export p"),
            ("importFrom(relay, f)", "export relay>p"),
        ] {
            let file = workspace_package(&mut db, import, "g <- function() f");
            let got = readers(&db, file, last(&db, file, "f"));
            let expected = if donor.is_some() { route } else { "unknown p" };
            assert_eq!(got.paths, paths(&[("own", &[expected])]));
        }
    }
}

#[test]
fn a_possible_dataset_does_not_make_the_callee_uncertain() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "export(other)", None, ""), STATS])[0];
    front.set_has_lazy_data_index(&mut db).to(true);
    let file = workspace_scripts(&mut db, &[("main.R", "if (flag) library(front)\nfilter()")])[0];
    let offset = last(&db, file, "filter");
    let stats = "definitions stats stats.R:1:1";
    for (names, suppliers) in [
        (None, vec![stats]),
        (Some(vec![String::from("filter")]), vec![
            "lazy front?",
            stats,
        ]),
    ] {
        front.set_lazy_data(&mut db, names);
        let got = readers(&db, file, offset);
        assert_eq!(got.paths, paths(&[("own", &suppliers)]));
        assert!(!got.uncertain_attach);
        assert_eq!(got.supplying_package.as_deref(), Some("stats"));
    }
}

/// The source of a front package's `R/` file that defines `filter`.
const FILTER: Option<&str> = Some("filter <- function(x) x\n");

/// A front package that exports `filter` under a condition and defines it.
const CONDITIONAL_EXPORT: CoverageCase = CoverageCase {
    kind: "conditional export",
    front: ("front", "if (unix) export(filter)\n", FILTER, ""),
    export_names: None,
    lazy_data: &[],
};

/// One evidence kind of an attached package in front of `stats`.
struct CoverageCase {
    kind: &'static str,
    front: Library<'static>,
    export_names: Option<&'static [&'static str]>,
    lazy_data: &'static [&'static str],
}

/// What goto and the report give for `filter` behind `case`'s package,
/// attached unconditionally when `certain` and conditionally otherwise.
fn coverage_row(case: &CoverageCase, certain: bool) -> CoverageRow {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[case.front, STATS]);
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    packages[0].set_export_names(&mut db, case.export_names.map(names));
    packages[0].set_lazy_data(&mut db, names(case.lazy_data));
    let attach = format!("library({})\n", case.front.0);
    let source = match certain {
        true => format!("{attach}filter\n"),
        false => format!("if (flag) {attach}filter\n"),
    };
    let files = workspace_scripts(&mut db, &[("main.R", &source)]);
    let readers = readers(&db, files[0], last(&db, files[0], "filter"));
    let [(_, suppliers)] = <[_; 1]>::try_from(readers.paths).unwrap();
    CoverageRow {
        kind: case.kind,
        certain,
        goto: readers.goto,
        suppliers,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CoverageRow {
    kind: &'static str,
    certain: bool,
    goto: Vec<String>,
    suppliers: Vec<String>,
}

/// What goto and the report give for `filter` in package code, behind an
/// unindexed `base`: the base namespace comes before the package's attaches,
/// so `base` is certainly in front of the attached `stats`.
fn unindexed_base_row() -> CoverageRow {
    let mut db = TestDb::new();
    install_library(&mut db, &[("base", "", None, ""), STATS]);
    let file = workspace_package(&mut db, "", "library(stats)\ng <- function() filter\n");
    let readers = readers(&db, file, last(&db, file, "filter"));
    let [(_, suppliers)] = <[_; 1]>::try_from(readers.paths).unwrap();
    CoverageRow {
        kind: "unindexed base",
        certain: true,
        goto: readers.goto,
        suppliers,
    }
}

/// What goto and the report give for `filter` in `helper.R`, behind the
/// pinned sourcing file that writes it on one path only before
/// `source("helper.R")`. Only the sourcing file attaches `q`, and `stats`
/// isn't installed, so `q`'s definition is reachable only past the
/// conditional write. The suppliers are those of the sourcing file's
/// alternative.
fn conditional_write_row() -> CoverageRow {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "q",
        "export(filter)\n",
        Some("filter <- function(x) x\n"),
        "",
    )]);
    let main = "library(q)\nif (flag) filter <- 1\nsource(\"helper.R\")\n";
    let files = workspace_scripts(&mut db, &[("main.R", main), ("helper.R", "filter\n")]);
    let readers = readers(&db, files[1], last(&db, files[1], "filter"));
    let [(own, own_suppliers), (_, suppliers)] = <[_; 2]>::try_from(readers.paths).unwrap();
    assert_eq!(
        (own.as_str(), own_suppliers),
        ("own", strings(&["unindexed base?"]))
    );
    CoverageRow {
        kind: "conditional write",
        certain: true,
        goto: readers.goto,
        suppliers,
    }
}

fn row(kind: &'static str, certain: bool, goto: &[&str], suppliers: &[&str]) -> CoverageRow {
    CoverageRow {
        kind,
        certain,
        goto: strings(goto),
        suppliers: strings(suppliers),
    }
}

/// A layer certainly in front of the use covers the name definitely when it
/// writes it on every path, exports the name explicitly or lists it, or
/// imports it from a package that isn't installed. Goto and the report stop
/// there. Every other layer, and any layer that isn't certainly in front,
/// keeps `stats` behind it, including a sourcing file that writes the name on
/// some paths only and an unindexed `base`.
#[test]
fn test_coverage_rule() {
    let cases = [
        CoverageCase {
            kind: "definitions",
            front: ("front", "export(filter)\n", FILTER, ""),
            export_names: None,
            lazy_data: &[],
        },
        CoverageCase {
            kind: "explicit export",
            front: ("front", "export(filter)\n", None, ""),
            export_names: None,
            lazy_data: &[],
        },
        CoverageCase {
            kind: "listed export",
            front: ("front", "", None, ""),
            export_names: Some(&["filter"]),
            lazy_data: &[],
        },
        CoverageCase {
            kind: "unknown package",
            front: (
                "front",
                "export(filter)\nimportFrom(missing, filter)\n",
                None,
                "",
            ),
            export_names: None,
            lazy_data: &[],
        },
        CoverageCase {
            kind: "pattern export",
            front: ("front", "exportPattern(\"^f\")\n", None, ""),
            export_names: None,
            lazy_data: &[],
        },
        CONDITIONAL_EXPORT,
        CoverageCase {
            kind: "lazy data",
            front: ("front", "", Some(""), ""),
            export_names: None,
            lazy_data: &["filter"],
        },
    ];
    let rows: Vec<CoverageRow> = cases
        .iter()
        .flat_map(|case| [coverage_row(case, true), coverage_row(case, false)])
        .chain([unindexed_base_row(), conditional_write_row()])
        .collect();

    let stats = "definitions stats stats.R:1:1";
    assert_eq!(rows, vec![
        row("definitions", true, &["front.R:1:1"], &[
            "definitions front front.R:1:1"
        ]),
        row("definitions", false, &["front.R:1:1", "stats.R:1:1"], &[
            "definitions front front.R:1:1?",
            stats
        ]),
        row("explicit export", true, &[], &["export front"]),
        row("explicit export", false, &["stats.R:1:1"], &[
            "export front?",
            stats
        ]),
        row("listed export", true, &[], &["export front"]),
        row("listed export", false, &["stats.R:1:1"], &[
            "export front?",
            stats
        ]),
        row("unknown package", true, &[], &["unknown missing"]),
        row("unknown package", false, &["stats.R:1:1"], &[
            "unknown missing?",
            stats
        ]),
        row("pattern export", true, &["stats.R:1:1"], &[
            "pattern front",
            stats
        ]),
        row("pattern export", false, &["stats.R:1:1"], &[
            "pattern front?",
            stats
        ]),
        row(
            "conditional export",
            true,
            &["front.R:1:1", "stats.R:1:1"],
            &["definitions front front.R:1:1?", stats]
        ),
        row(
            "conditional export",
            false,
            &["front.R:1:1", "stats.R:1:1"],
            &["definitions front front.R:1:1?", stats]
        ),
        row("lazy data", true, &[], &["lazy front"]),
        row("lazy data", false, &["stats.R:1:1"], &[
            "lazy front?",
            stats
        ]),
        row("unindexed base", true, &["stats.R:1:1"], &[
            "unindexed base?",
            stats
        ]),
        row("conditional write", true, &["main.R:2:11", "q.R:1:1"], &[
            "definitions main.R:2:11?",
            "definitions q q.R:1:1"
        ]),
    ]);
}

/// A lazy use is offered a conditional export's own definition as it is
/// offered a conditional write in a file layer: a candidate that doesn't end
/// lookup, so `stats` follows.
#[test]
fn test_lazy_resolve_offers_a_conditional_export_and_continues() {
    let mut db = TestDb::new();
    install_library(&mut db, &[CONDITIONAL_EXPORT.front, STATS]);
    let files = workspace_scripts(&mut db, &[("main.R", "library(front)\n")]);
    let offset = append_lazy_use(&mut db, files[0], "filter");
    assert_eq!(
        positions(&db, &files[0].resolve_at(&db, offset)),
        strings(&["front.R:1:1", "stats.R:1:1"])
    );
}

/// A lazy use stops at a layer that covers the name without definitions, as
/// an eager use does, so it doesn't reach the deeper definitions.
#[test]
fn test_lazy_use_stops_at_layers_without_definitions() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("dplyr", "export(filter)\n", None, ""), STATS]);
    let files = workspace_scripts(&mut db, &[("main.R", "library(dplyr)\n")]);
    let offset = append_lazy_use(&mut db, files[0], "filter");
    assert_eq!(
        positions(&db, &files[0].resolve_at(&db, offset)),
        Vec::<String>::new()
    );

    let mut db = TestDb::new();
    install_library(&mut db, &[("base", "", Some("f <- function() 1\n"), "")]);
    let file = workspace_package(&mut db, "importFrom(missing, f)\n", "g <- 1\n");
    let offset = append_lazy_use(&mut db, file, "f");
    assert_eq!(
        positions(&db, &file.resolve_at(&db, offset)),
        Vec::<String>::new()
    );
}

#[test]
fn test_top_level_read_under_a_pinned_source_call() {
    let readers = sourced_readers(
        "filter <- 1\nsource(\"helper.R\")\nfilter <- 2\n",
        "filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:1:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &["definitions main.R:1:1"])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

/// The body's `source()` can run at any call of `load()`, so the read keeps
/// the end-of-file alternative. The known call `load()` adds the view at
/// that call, where `filter <- 1` is definite.
#[test]
fn test_top_level_read_under_a_function_body_source_call() {
    let readers = sourced_readers(
        "load <- function() source(\"helper.R\")\nfilter <- 1\nload()\n",
        "filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:2:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &["definitions main.R:2:1"]),
            ("main.R", &[
                "definitions main.R:2:1?",
                "definitions stats stats.R:1:1"
            ])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_top_level_read_under_an_uncalled_function_body_source_call() {
    let readers = sourced_readers(
        "load <- function() source(\"helper.R\")\nfilter <- 1\n",
        "filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:2:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &[
                "definitions main.R:2:1?",
                "definitions stats stats.R:1:1"
            ])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_function_body_read_under_a_pinned_source_call() {
    let readers = sourced_readers(
        "filter <- 1\nsource(\"helper.R\")\nfilter <- 2\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:3:1", "main.R:1:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &[
                "definitions main.R:3:1?",
                "definitions main.R:1:1"
            ])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

/// The known call `load()` adds the deferred view of that call. It agrees
/// with the end-of-file alternative the body's `source()` keeps.
#[test]
fn test_function_body_read_under_a_function_body_source_call() {
    let readers = sourced_readers(
        "load <- function() source(\"helper.R\")\nfilter <- 1\nload()\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:2:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &["definitions main.R:2:1"]),
            ("main.R", &["definitions main.R:2:1"])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_function_body_read_under_an_uncalled_function_body_source_call() {
    let readers = sourced_readers(
        "load <- function() source(\"helper.R\")\nfilter <- 1\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["stats.R:1:1", "main.R:2:1"]),
        paths: paths(&[
            ("own", &["definitions stats stats.R:1:1"]),
            ("main.R", &["definitions main.R:2:1"])
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_gap_behind_a_winner() {
    let mut db = TestDb::new();
    install_library(&mut db, &[P, Q, WRAPPER]);
    let source = "if (flag) library(wrapper)\nf()\n";
    let file = workspace_package(&mut db, "import(q)\n", source);
    assert_eq!(readers(&db, file, last(&db, file, "f()")), Readers {
        goto: strings(&["q.R:1:1"]),
        paths: paths(&[("own", &["definitions q q.R:1:1"])]),
        uncertain_attach: false,
        packages: strings(&["q"]),
        supplying_package: Some(String::from("q")),
    });

    let file = workspace_package(&mut db, "", source);
    assert_eq!(readers(&db, file, last(&db, file, "f()")), Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["unindexed base?"])]),
        uncertain_attach: true,
        packages: strings(&["wrapper"]),
        supplying_package: None,
    });
}

#[test]
fn test_nested_conditional_binding_over_a_definite_outer_binding() {
    let readers = script_readers(
        &[STATS],
        "f <- function() {\n  filter <- 1\n  g <- function() {\n    if (cond) filter <- 2\n    filter\n  }\n}\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["main.R:4:15", "main.R:2:3"]),
        paths: paths(&[("own", &[
            "definitions main.R:4:15?",
            "definitions main.R:2:3"
        ],)]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: None,
    });
}

/// `main.R` writes `filter` before each of its two `source("helper.R")` calls
/// and after the last one, and reads it after each call. `helper.R` writes it
/// conditionally, then reads it.
fn two_calls_fixture(db: &mut TestDb) -> (File, File) {
    install_library(db, &[STATS]);
    let files = workspace_scripts(db, &[
        (
            "main.R",
            "filter <- 1\nsource(\"helper.R\")\nfilter\nfilter <- 2\nsource(\"helper.R\")\nfilter\nfilter <- 3\n",
        ),
        ("helper.R", "if (cond) filter <- 4\nfilter\n"),
    ]);
    (files[0], files[1])
}

#[test]
fn test_sourced_read_under_two_calls_with_distinct_writes() {
    let mut db = TestDb::new();
    let (_, helper) = two_calls_fixture(&mut db);
    assert_eq!(readers(&db, helper, last(&db, helper, "filter")), Readers {
        goto: strings(&["helper.R:1:11", "stats.R:1:1", "main.R:1:1", "main.R:4:1"]),
        paths: paths(&[
            ("own", &[
                "definitions helper.R:1:11?",
                "definitions stats stats.R:1:1"
            ],),
            ("main.R", &[
                "definitions helper.R:1:11?",
                "definitions main.R:1:1"
            ],),
            ("main.R", &[
                "definitions helper.R:1:11?",
                "definitions main.R:4:1"
            ],)
        ]),
        uncertain_attach: false,
        packages: strings(&["stats"]),
        supplying_package: None,
    });
}

#[test]
fn test_reads_before_and_after_the_second_source_call() {
    let mut db = TestDb::new();
    let (main, _) = two_calls_fixture(&mut db);
    let source = main.source_text(&db);
    let before = TextSize::from(source.find("filter\nfilter <- 2").unwrap() as u32);
    let after = TextSize::from(source.find("filter\nfilter <- 3").unwrap() as u32);
    assert_eq!(readers(&db, main, before), Readers {
        goto: strings(&["main.R:1:1", "helper.R:1:11"]),
        paths: paths(&[("own", &["definitions main.R:1:1,helper.R:1:11"])]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: None,
    });
    assert_eq!(readers(&db, main, after), Readers {
        goto: strings(&["main.R:4:1", "helper.R:1:11"]),
        paths: paths(&[("own", &["definitions main.R:4:1,helper.R:1:11"])]),
        uncertain_attach: false,
        packages: strings(&[]),
        supplying_package: None,
    });
}

/// `helper.R` is sourced from `proj/main.R` and from `proj/sub/main.R`, which
/// run in different environments, and sources `leaf.R` in turn. Each
/// environment's library has its own `base`, defining `foo()` in `lib_a.R`
/// and `lib_b.R`.
#[test]
fn test_sourcing_contexts_in_two_environments_keep_distinct_tails() {
    let mut db = TestDb::new();
    let helper = script(&db, "proj/shared/helper.R", "source('shared/leaf.R')\n");
    let leaf = script(&db, "proj/shared/leaf.R", "foo()\n");
    let top = script(&db, "proj/main.R", "source('shared/helper.R')\n");
    let nested = script(&db, "proj/sub/main.R", "source('../shared/helper.R')\n");
    workspace(&mut db, vec![helper, leaf, top, nested], &["proj/sub"]);
    let mut roots = Vec::new();
    for dir in ["lib_a", "lib_b"] {
        let base = package(&db, dir, "base", "export(foo)");
        let file = script(
            &db,
            &format!("{dir}/base/R/{dir}.R"),
            "foo <- function() 1\n",
        );
        file.set_package(&mut db).to(Some(base));
        base.set_source_files(&mut db, vec![file]);
        let root = library_root(&db, dir);
        root.set_packages(&mut db).to(vec![base]);
        roots.push(root);
    }
    let root_environment = resolved(&db, "proj", vec![roots[0]]);
    let sub_environment = resolved(&db, "proj/sub", vec![roots[1]]);
    set_environments(&mut db, vec![root_environment, sub_environment], Vec::new());

    assert_eq!(readers(&db, leaf, last(&db, leaf, "foo")), Readers {
        goto: strings(&["lib_a.R:1:1", "lib_b.R:1:1"]),
        paths: paths(&[
            ("own", &["definitions base lib_a.R:1:1"]),
            ("helper.R", &["definitions base lib_a.R:1:1"]),
            ("helper.R", &["definitions base lib_b.R:1:1"])
        ]),
        uncertain_attach: false,
        packages: strings(&["base", "base"]),
        supplying_package: Some(String::from("base")),
    });
}

#[test]
fn test_attached_import_from_a_package_that_is_not_installed() {
    let readers = script_readers(
        &[
            (
                "wrapper",
                "export(filter)\nimportFrom(missing, filter)\n",
                None,
                "",
            ),
            STATS,
        ],
        "library(wrapper)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["unknown missing"])]),
        uncertain_attach: false,
        packages: strings(&["wrapper"]),
        supplying_package: Some(String::from("missing")),
    });
}

#[test]
fn test_reexport_chain_whose_last_hop_is_not_installed() {
    let readers = script_readers(
        &[
            (
                "wrapper",
                "export(filter)\nimportFrom(relay, filter)\n",
                None,
                "",
            ),
            (
                "relay",
                "export(filter)\nimportFrom(missing, filter)\n",
                None,
                "",
            ),
            STATS,
        ],
        "library(wrapper)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&[]),
        paths: paths(&[("own", &["unknown missing"])]),
        uncertain_attach: false,
        packages: strings(&["wrapper", "relay"]),
        supplying_package: Some(String::from("missing")),
    });
}

#[test]
fn test_reexport_chain_through_a_relay_that_defines_the_name() {
    let readers = script_readers(
        &[
            (
                "wrapper",
                "export(filter)\nimportFrom(relay, filter)\n",
                None,
                "",
            ),
            (
                "relay",
                "export(filter)\nimportFrom(donor, filter)\n",
                Some("filter <- function() 1\n"),
                "",
            ),
            (
                "donor",
                "export(filter)\n",
                Some("filter <- function() 2\n"),
                "",
            ),
            STATS,
        ],
        "library(wrapper)\nfilter\n",
        "filter",
    );
    assert_eq!(readers, Readers {
        goto: strings(&["relay.R:1:1"]),
        paths: paths(&[("own", &["definitions wrapper>relay relay.R:1:1"])]),
        uncertain_attach: false,
        packages: strings(&["wrapper", "relay", "donor"]),
        supplying_package: Some(String::from("relay")),
    });
}

/// Goto's raw definitions at `offset` and their navigation targets, the
/// replacement writes and the origins, named as [`positions()`] names them.
fn navigation(db: &TestDb, file: File, offset: TextSize) -> [Vec<String>; 3] {
    let definitions = file.resolve_at(db, offset);
    let targets = navigation_targets(db, definitions.clone());
    [
        positions(db, &definitions),
        positions(db, &targets.replacements),
        positions(db, &targets.origins),
    ]
}

/// The root of `x[i]` reads `x <- 1` and, through the loop's back edge, the
/// write itself.
#[test]
fn test_navigation_through_a_replacement_that_reaches_itself_in_a_loop() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[(
        "main.R",
        "f <- function() {\n  x <- 1\n  for (i in 1:2) x[i] <- i\n  x\n}\n",
    )]);
    let offset = last(&db, files[0], "x");
    assert_eq!(navigation(&db, files[0], offset), [
        strings(&["main.R:2:3", "main.R:3:18"]),
        strings(&["main.R:3:18"]),
        strings(&["main.R:2:3"]),
    ]);
}

/// At the second `source()` call, the root of `x$a` reads the write made by
/// the first.
#[test]
fn test_navigation_through_a_replacement_that_reaches_itself_across_files() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1\nfor (i in 1:2) source(\"helper.R\")\nx\n"),
        ("helper.R", "x$a <- 2\n"),
    ]);
    let offset = last(&db, files[0], "x");
    assert_eq!(navigation(&db, files[0], offset), [
        strings(&["main.R:1:1", "helper.R:1:1"]),
        strings(&["helper.R:1:1"]),
        strings(&["main.R:1:1"]),
    ]);
    assert_eq!(navigation(&db, files[1], TextSize::from(0)), [
        strings(&["main.R:1:1", "helper.R:1:1"]),
        strings(&["helper.R:1:1"]),
        strings(&["main.R:1:1"]),
    ]);
}

#[test]
fn a_dataset_that_stops_the_walk_also_ends_the_supplier_path() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "", None, ""), STATS])[0];
    front.set_lazy_data(&mut db, vec![String::from("filter")]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(front)\nfilter")])[0];
    let Some(report) = file.suppliers_at(&db, last(&db, file, "filter")) else {
        panic!("Missing report")
    };
    let [supplier] = report.paths[0].suppliers.as_slice() else {
        panic!("Expected one supplier")
    };
    assert_eq!(supplier.evidence, SupplierEvidence::LazyData {
        package: front,
        binds: true
    });
    assert!(supplier.ends_path());
    assert_eq!(report.supplying_package(&db), Some("front"));
}

const OPERATION_LIBRARIES: [Library; 5] = [
    ("base", "export(library, source)", None, ""),
    ("splines", "export(bs)", Some("bs <- function(x) x\n"), ""),
    ("p", "export(bs)", Some("bs <- function(x) NULL\n"), ""),
    ("q", "export(bs)", Some("bs <- function(x) 1\n"), ""),
    (
        "h",
        "export(source)",
        Some("source <- function(...) NULL\n"),
        "",
    ),
];

fn operation_files(main: &str, child: &str) -> (TestDb, File, File) {
    let mut db = TestDb::new();
    install_library(&mut db, &OPERATION_LIBRARIES);
    let files = workspace_scripts(&mut db, &[("main.R", main), ("b.R", child)]);
    (db, files[0], files[1])
}

fn bs_in_child(main: &str, child: &str) -> Readers {
    let (db, _, child_file) = operation_files(main, child);
    readers(&db, child_file, last(&db, child_file, "bs"))
}

#[test]
fn a_source_operation_sees_the_attaches_that_reach_it_after_its_arguments() {
    let splines = paths(&[
        ("own", &["unindexed base?"]),
        ("main.R", &["definitions splines splines.R:1:1"]),
    ]);
    for (main, expected) in [
        (
            "x <- 'old'\nsource('b.R', echo = { x <- 'new'; library(splines); FALSE })",
            &splines,
        ),
        // `p` also exports `bs()`, but `splines` attaches in front of it.
        (
            "library(p); source('b.R', echo = { library(splines); FALSE })",
            &splines,
        ),
        (
            "if (k) library(p); source('b.R', echo = { library(splines); FALSE })",
            &splines,
        ),
        (
            "if (k) library(p) else source('b.R', echo = { library(splines); FALSE })",
            &splines,
        ),
        (
            "source('b.R', echo = { if (k) library(splines) else library(splines); FALSE })",
            &splines,
        ),
        // `h` may supply `source()` but does not export `bs()`, so it
        // cannot change which package supplies `bs()` in `b.R`.
        (
            "if (k) library(h); source('b.R', echo = { library(splines); FALSE })",
            &splines,
        ),
        // Attaching `splines` again leaves it behind `p`.
        (
            "library(splines); library(p); source('b.R', echo = { library(splines); FALSE })",
            &paths(&[
                ("own", &["unindexed base?"]),
                ("main.R", &["definitions p p.R:1:1"]),
            ]),
        ),
    ] {
        assert_eq!(bs_in_child(main, "bs(1)\n").paths, *expected);
    }
}

#[test]
fn the_head_of_a_source_call_keeps_its_own_candidates() {
    // An attach in the arguments runs after the head is looked up.
    let (db, main, _) = operation_files("source('b.R', echo = { if (k) library(h); FALSE })", "");
    assert_eq!(
        readers(&db, main, TextSize::from(0)).paths,
        paths(&[("own", &["export base"])])
    );

    // If `h` attaches first, its `source()` competes with `base::source()`.
    let (db, main, _) = operation_files(
        "if (k) library(h); source('b.R', echo = { library(splines); FALSE })",
        "",
    );
    assert_eq!(
        readers(&db, main, last(&db, main, "source")).paths,
        paths(&[("own", &["definitions h h.R:1:1?", "export base"])])
    );
}

#[test]
fn a_repeated_attach_is_a_separate_occurrence() {
    // If `k`, `p` stays behind `q`. Otherwise the second `library(p)` puts
    // it in front.
    assert_eq!(
        bs_in_child(
            "if (k) library(p); library(q); library(p); source('b.R')",
            "bs(1)\n"
        )
        .paths,
        paths(&[
            ("own", &["unindexed base?"]),
            ("main.R", &[
                "definitions p p.R:1:1?",
                "definitions q q.R:1:1",
            ])
        ])
    );
    // With the repeat after `source()`, `q` wins on both paths.
    assert_eq!(
        bs_in_child(
            "if (k) library(p); library(q); source('b.R'); library(p)",
            "bs(1)\n"
        )
        .paths,
        paths(&[
            ("own", &["unindexed base?"]),
            ("main.R", &["definitions q q.R:1:1",])
        ])
    );
}

#[test]
fn alternating_operations_each_see_their_own_attaches() {
    let readers = bs_in_child(
        "library(p); source('b.R'); library(splines); source('b.R')",
        "bs(1)\n",
    );
    assert_eq!(
        readers.paths,
        paths(&[
            ("own", &["unindexed base?"]),
            ("main.R", &["definitions p p.R:1:1"]),
            ("main.R", &["definitions splines splines.R:1:1"]),
        ])
    );
}

#[test]
fn the_child_sees_its_own_forwarded_attach_once() {
    assert_eq!(
        bs_in_child("source('b.R')", "library(splines)\nbs(1)\n").paths,
        paths(&[
            ("own", &["definitions splines splines.R:1:1"]),
            ("main.R", &["definitions splines splines.R:1:1"]),
        ])
    );
}

#[test]
fn a_deferred_read_keeps_attaches_before_the_operation_that_reach_it() {
    let child = "f <- function() bs(1)\n";
    assert_eq!(
        bs_in_child(
            "if (k) library(p); source('b.R', echo = { library(splines); FALSE }); library(q)",
            child
        )
        .paths,
        paths(&[
            ("own", &["unindexed base?"]),
            ("main.R", &["definitions q q.R:1:1",])
        ])
    );
    // A sibling arm does not reach the operation.
    assert_eq!(
        bs_in_child("if (k) library(p) else source('b.R')", child).paths,
        paths(&[
            ("own", &["unindexed base?"]),
            ("main.R", &["unindexed base?"])
        ])
    );
}
