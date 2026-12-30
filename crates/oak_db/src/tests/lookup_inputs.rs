//! Compare the suppliers at a use, the bindings listed at the same offset
//! and the unknown-name check when an input is missing, inherited or out
//! of reach.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::test_path::file_path;
use crate::testing::install_library;
use crate::testing::workspace_scripts;
use crate::testing::Library;
use crate::tests::lookup_readers::readers;
use crate::tests::notebook::open_notebook;
use crate::tests::test_db::library_root;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Package;
use crate::PackageFiles;
use crate::VisibleBinding;

const BASE: Library = ("base", "", None, "");
const STATS: Library = ("stats", "export(median)\n", None, "");
const P: Library = ("p", "export(f)\n", None, "");

/// `Withheld` if the file's inputs are incomplete, even when lookup finds
/// the name. Otherwise, `Known` if the name may be in scope and `Unknown`
/// if lookup finds no evidence of it.
#[derive(Debug, PartialEq, Eq)]
enum Warning {
    Known,
    Unknown,
    Withheld,
}

/// The suppliers of each lookup path, the bindings a listing at the same
/// offset gives the name, and the outcome of the unknown-name check.
type Answer = (Vec<(String, Vec<String>)>, Vec<String>, Warning);

/// The answer for the last occurrence of `needle` in `file`.
fn answer(db: &TestDb, file: File, needle: &str) -> Answer {
    let offset = file.source_text(db).rfind(needle).unwrap();
    let offset = TextSize::from(offset as u32);
    let name = needle.trim_end().trim_end_matches("()");

    let bindings = file
        .visible_names_at(db, offset)
        .entries
        .iter()
        .filter(|entry| entry.name.text(db) == name)
        .flat_map(|entry| &entry.bindings)
        .map(|binding| match binding {
            VisibleBinding::Definition { definition, .. } => {
                let path = definition.file(db).path(db);
                path.file_name().unwrap().to_string()
            },
            VisibleBinding::PackageExport { package, .. } => package.name(db).clone(),
        })
        .collect();

    let complete = file.unknown_names_complete(db, |_, _, _| {});
    let warning = match (complete, file.name_may_be_in_scope(db, offset)) {
        (false, _) => Warning::Withheld,
        (true, true) => Warning::Known,
        (true, false) => Warning::Unknown,
    };
    (readers(db, file, offset).paths, bindings, warning)
}

/// Packages with a `NAMESPACE` read or parse error, each with the earliest
/// attach site in `file` that reaches it, if any.
fn failures(db: &TestDb, file: File) -> Vec<(Option<TextRange>, String)> {
    let mut failures = Vec::new();
    file.unknown_names_complete(db, |site, package, _| {
        failures.push((site, package.name(db).clone()));
    });
    failures
}

fn expected(paths: &[(&str, &[&str])], bindings: &[&str], warning: Warning) -> Answer {
    let strings = |items: &[&str]| items.iter().map(|item| item.to_string()).collect();
    let paths = paths
        .iter()
        .map(|(context, suppliers)| (context.to_string(), strings(suppliers)))
        .collect();
    (paths, strings(bindings), warning)
}

/// Install these packages. `base` gets a complete export list, which the
/// unknown-name check requires.
fn install(db: &mut TestDb, libraries: &[Library]) -> Vec<Package> {
    let packages = install_library(db, libraries);
    for &package in &packages {
        if package.name(db) == "base" {
            let names = ["library", "source"].map(String::from).to_vec();
            package.set_export_names(db, Some(names));
        }
    }
    packages
}

/// Add a workspace package `mypkg` with one file, `R/a.R`, beside the
/// workspace's scripts.
fn add_package(db: &mut TestDb, namespace: &str, source: &str) -> File {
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
        Some(Namespace::parse(namespace).unwrap()),
        PackageFiles::default(),
        Vec::new(),
    );
    let file = File::new(
        &*db,
        file_path("w/mypkg/R/a.R"),
        FileRevision::zero(),
        Some(source.to_string()),
        Some(package),
    );
    package.set_source_files(db, vec![file]);
    let root = workspace_root(db, "w/mypkg");
    root.set_packages(db).to(vec![package]);
    let mut roots = db.workspace_roots().roots(db).clone();
    roots.push(root);
    db.workspace_roots().set_roots(db).to(roots);
    file
}

/// Adding `...` after an exact `FUN` argument leaves its suppliers,
/// visible bindings and unknown-name check unchanged. An unbound `typo`
/// is unknown in both calls.
#[test]
fn test_unknown_names_in_a_function_argument_beside_dots() {
    for (setup, argument, warning) in [
        ("", "typo", Warning::Unknown),
        ("typo <- function(x) x", "typo", Warning::Known),
        ("", "median", Warning::Known),
        ("median <- 4", "median", Warning::Known),
    ] {
        let answers = ["", ", ..."].map(|dots| {
            let mut db = TestDb::new();
            for package in install(&mut db, &[BASE, STATS]) {
                if package.name(&db) == "base" {
                    let names = ["library", "source", "lapply"].map(String::from).to_vec();
                    package.set_export_names(&mut db, Some(names));
                }
            }
            let source = format!(
                "f <- function(...) {{\n  {setup}\n  lapply(1, FUN = {argument}{dots})\n}}\n"
            );
            let files = workspace_scripts(&mut db, &[("a.R", &source)]);
            assert_eq!(files[0].diagnostics(&db), &Vec::new());
            answer(&db, files[0], argument)
        });
        assert_eq!(answers[0].2, warning);
        assert_eq!(answers[0], answers[1]);
    }
}

#[test]
fn test_missing_search_path_packages() {
    // The unknown-name check treats `Meta/package.rds` as evidence that
    // `stats` is installed even when the index has no entry for it.
    let library = tempfile::tempdir().unwrap();
    let metadata = library.path().join("stats/Meta");
    std::fs::create_dir_all(&metadata).unwrap();
    std::fs::write(metadata.join("package.rds"), "").unwrap();

    let missing = || expected(&[("own", &[])], &[], Warning::Unknown);
    let withheld = || expected(&[("own", &[])], &[], Warning::Withheld);
    let past_base = || expected(&[("own", &["unindexed base?"])], &[], Warning::Withheld);
    let stats = |warning| expected(&[("own", &["export stats"])], &["stats"], warning);

    // `median` in a script, `typo` in a script, `median` in package code,
    // whose search path has only `base`.
    for (libraries, on_disk, answers) in [
        (&[BASE, STATS][..], false, [
            stats(Warning::Known),
            missing(),
            missing(),
        ]),
        (&[BASE], false, [missing(), missing(), missing()]),
        (&[BASE], true, [withheld(), withheld(), missing()]),
        (&[STATS], false, [
            stats(Warning::Withheld),
            past_base(),
            past_base(),
        ]),
    ] {
        let mut db = TestDb::new();
        install(&mut db, libraries);
        if on_disk {
            let mut roots = db.library_roots().roots(&db).clone();
            roots.push(library_root(&db, library.path().to_str().unwrap()));
            set_library_roots(&mut db, roots);
        }
        let script = workspace_scripts(&mut db, &[("main.R", "median\ntypo\n")])[0];
        let package = add_package(&mut db, "", "median\n");
        assert_eq!(
            [
                answer(&db, script, "median"),
                answer(&db, script, "typo"),
                answer(&db, package, "median")
            ],
            answers
        );
    }
}

/// `main.R` and `setup.R` with these sources, `helper.R` and a package file.
/// The last two both read `f()` and `x`.
fn sourcing_workspace(db: &mut TestDb, main: &str, setup: &str) -> Vec<File> {
    let reads = "f()\nx\n";
    install(db, &[BASE, P]);
    let mut files = workspace_scripts(db, &[
        ("main.R", main),
        ("setup.R", setup),
        ("helper.R", reads),
    ]);
    files.push(add_package(db, "", reads));
    files
}

#[test]
fn test_inputs_from_sourcing_files() {
    let source = "source('helper.R')\nsource('mypkg/R/a.R')\n";
    let direct = format!("library(p)\nx <- 1\n{source}");
    let private =
        "g <- function(path) source(path, local = TRUE)\ng('helper.R')\ng('mypkg/R/a.R')\n";
    let x = "definitions main.R:2:1";
    let unbound = |warning| expected(&[("own", &[])], &[], warning);

    let mut db = TestDb::new();
    let files = sourcing_workspace(&mut db, "", "");
    for (main, setup, f_answer, x_answer) in [
        (
            direct.as_str(),
            "",
            expected(
                &[("own", &[]), ("main.R", &["export p"])],
                &["p"],
                Warning::Known,
            ),
            expected(
                &[("own", &[]), ("main.R", &[x])],
                &["main.R"],
                Warning::Known,
            ),
        ),
        (
            "library(p)\nx <- 1\nsource('setup.R')\n",
            source,
            expected(
                &[("own", &[]), ("setup.R", &["export p"])],
                &["p"],
                Warning::Known,
            ),
            expected(
                &[("own", &[]), ("setup.R", &[x])],
                &["main.R"],
                Warning::Known,
            ),
        ),
        (
            "library(nm, character.only = TRUE)\nx <- 1\nsource('setup.R')\n",
            source,
            expected(&[("own", &[]), ("setup.R", &[])], &[], Warning::Withheld),
            expected(
                &[("own", &[]), ("setup.R", &[x])],
                &["main.R"],
                Warning::Withheld,
            ),
        ),
        (
            private,
            "",
            unbound(Warning::Withheld),
            unbound(Warning::Withheld),
        ),
        ("", "", unbound(Warning::Unknown), unbound(Warning::Unknown)),
    ] {
        for (file, text) in [(files[0], main), (files[1], setup)] {
            file.set_source_text_override(&mut db)
                .to(Some(text.to_string()));
        }
        let mut fresh = TestDb::new();
        let fresh_files = sourcing_workspace(&mut fresh, main, setup);
        for (db, files) in [(&db, &files), (&fresh, &fresh_files)] {
            assert_eq!(answer(db, files[2], "f()"), f_answer);
            assert_eq!(answer(db, files[2], "x\n"), x_answer);
            // Package load order excludes sourcing contexts, so the package
            // file inherits neither bindings nor gaps from its callers.
            assert_eq!(answer(db, files[3], "f()"), unbound(Warning::Unknown));
            assert_eq!(answer(db, files[3], "x\n"), unbound(Warning::Unknown));
        }
    }
}

#[test]
fn test_attached_and_imported_inputs() {
    let f = |supplier, bindings, warning| expected(&[("own", &[supplier])], bindings, warning);
    let missing = |warning| expected(&[("own", &[])], &[], warning);
    // Either a script or, with a `NAMESPACE`, a package file.
    for (namespace, source, needle, answers) in [
        (None, "f()\nlibrary(p)\n", "f()", missing(Warning::Unknown)),
        (
            None,
            "g <- function() f()\nlibrary(p)\n",
            "f()",
            f("export p", &["p"], Warning::Known),
        ),
        (
            None,
            "if (flag) library(p)\nf()\n",
            "f()",
            f("export p?", &[], Warning::Known),
        ),
        (
            None,
            "if (flag) library(p)\ntypo\n",
            "typo",
            missing(Warning::Unknown),
        ),
        (
            None,
            "library(p)\ndata\n",
            "data",
            f("lazy p", &["p"], Warning::Known),
        ),
        (
            Some("import(p)"),
            "data\n",
            "data",
            missing(Warning::Unknown),
        ),
        (
            Some("import(p)"),
            "f()\n",
            "f()",
            f("export p", &["p"], Warning::Known),
        ),
        (
            Some("importFrom(missing, f)"),
            "f()\n",
            "f()",
            f("unknown missing", &[], Warning::Withheld),
        ),
        (
            Some("importFrom(missing, f)"),
            "typo\n",
            "typo",
            missing(Warning::Withheld),
        ),
    ] {
        let mut db = TestDb::new();
        let packages = install(&mut db, &[BASE, P]);
        packages[1].set_lazy_data(&mut db, vec![String::from("data")]);
        let file = match namespace {
            Some(namespace) => add_package(&mut db, namespace, source),
            None => workspace_scripts(&mut db, &[("main.R", source)])[0],
        };
        assert_eq!((source, answer(&db, file, needle)), (source, answers));
    }
}

/// Clear the namespace override for `bad` so the unknown-name check reads
/// its malformed `NAMESPACE` from the test filesystem.
fn unreadable_workspace(db: &mut TestDb, main: &str) -> Vec<File> {
    let namespace = file_path("libs/bad/NAMESPACE");
    db.insert_file(
        namespace.as_path().unwrap().to_path_buf(),
        String::from("export("),
    );
    let packages = install(db, &[BASE, P, ("bad", "", None, "")]);
    packages[2].set_namespace_override(db).to(None);
    workspace_scripts(db, &[("main.R", main), ("helper.R", "f()\n")])
}

#[test]
fn test_later_unreadable_package_withholds_warnings_only() {
    let readable = "library(p)\nf()\nsource('helper.R')\n";
    let unreadable = "library(p)\nf()\nlibrary(bad)\nlibrary(bad)\nsource('helper.R')\n";
    let first_attach = TextRange::at(TextSize::from(15), TextSize::from(12));

    let mut db = TestDb::new();
    let files = unreadable_workspace(&mut db, "");
    for (main, warning, main_failures, helper_failures) in [
        (readable, Warning::Known, vec![], vec![]),
        (
            unreadable,
            Warning::Withheld,
            vec![(Some(first_attach), String::from("bad"))],
            vec![(None, String::from("bad"))],
        ),
        (readable, Warning::Known, vec![], vec![]),
    ] {
        files[0]
            .set_source_text_override(&mut db)
            .to(Some(main.to_string()));
        let mut fresh = TestDb::new();
        let fresh_files = unreadable_workspace(&mut fresh, main);
        let own = expected(&[("own", &["export p"])], &["p"], warning);
        for (db, files) in [(&db, &files), (&fresh, &fresh_files)] {
            assert_eq!(answer(db, files[0], "f()"), own);
            assert_eq!(answer(db, files[1], "f()").2, own.2);
            assert_eq!(failures(db, files[0]), main_failures);
            assert_eq!(failures(db, files[1]), helper_failures);
        }
    }
}

/// A script, a package file and a notebook cell beside `main.R`, which has a
/// dynamic attach and sources the script and the package file.
fn mixed_workspace(db: &mut TestDb) -> [File; 3] {
    install(db, &[BASE, P]);
    let main = "library(nm, character.only = TRUE)\nsource('helper.R')\nsource('mypkg/R/a.R')\n";
    let reads = "f()\ntypo\n";
    let scripts = workspace_scripts(db, &[("main.R", main), ("helper.R", reads)]);
    let package = add_package(db, "", reads);
    let (_, cells) = open_notebook(db, &["library(p)\n", reads]);
    [scripts[1], package, cells[1]]
}

#[test]
fn test_unknown_name_check_reads_the_reverse_source_map_for_sourceable_files_only() {
    let mut db = TestDb::new();
    let [_, _, cell] = mixed_workspace(&mut db);
    assert_eq!(
        answer(&db, cell, "f()"),
        expected(&[("own", &["export p"])], &["p"], Warning::Known)
    );
    assert_eq!(
        answer(&db, cell, "typo"),
        expected(&[("own", &[])], &[], Warning::Unknown)
    );

    // Each file on its own database, so no other file's check fills the map.
    let checks = [0, 1, 2].map(|index| {
        let mut db = TestDb::new();
        let file = mixed_workspace(&mut db)[index];
        let complete = file.unknown_names_complete(&db, |_, _, _| {});
        (complete, db.executions_of("sourcing_files_by_target"))
    });
    assert_eq!(checks, [(false, 1), (true, 0), (true, 0)]);
}
