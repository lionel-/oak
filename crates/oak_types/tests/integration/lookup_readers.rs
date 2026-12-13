//! The type at a use for the lookup cases that `oak_db` pins for goto and the
//! supplier report (`oak_db`'s `tests/lookup_readers.rs`).
//!
//! Where those cases read a name as a callee, as in `f()`, the read here is a
//! plain `f`. Inference records a bare callee as `Unknown` without looking it
//! up, so a callee's type would not depend on lookup.
//!
//! Package values are opaque, so many of these types are `Unknown` whether
//! the walk stops early, continues too far or finds no supplier. Those cases
//! also pin the value path's steps ([`value_steps()`]), and check that the
//! value reader takes the same steps as goto and the report
//! ([`walk_labels()`]).

use std::fs;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_db::walk_labels;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::WalkReader;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::UseId;
use oak_types::value_steps;
use salsa::Setter;
use tempfile::TempDir;

use crate::support::project_url;
use crate::support::shown;
use crate::support::type_at;
use crate::support::workspace_scripts;

/// A library package: name, `NAMESPACE` text, source of its single `R/` file
/// (`None` for a package without fetched sources) and `Depends` field.
type Library<'a> = (&'a str, &'a str, Option<&'a str>, &'a str);

const STATS: Library = (
    "stats",
    "export(filter)\n",
    Some("filter <- function(x) x\n"),
    "",
);
const P: Library = ("p", "export(f)\n", Some("f <- function() 1\n"), "");
const Q: Library = ("q", "export(f)\n", Some("f <- function() 2\n"), "");
const WRAPPER: Library = ("wrapper", "", Some(""), "unindexed");

/// A database with these library packages installed and attachable. The
/// `DESCRIPTION` files live in the returned directory, which must outlive
/// the database's queries.
fn library_db(libraries: &[Library]) -> (OakDatabase, TempDir, Vec<Package>) {
    let mut db = OakDatabase::new();
    let dir = TempDir::new().unwrap();
    let mut roots = Vec::new();
    let mut packages = Vec::new();
    for &(name, namespace, source, depends) in libraries {
        let package_dir = dir.path().join(name);
        fs::create_dir_all(&package_dir).unwrap();
        let description = package_dir.join("DESCRIPTION");
        fs::write(
            &description,
            format!("Package: {name}\nVersion: 1.0.0\nDepends: {depends}\n"),
        )
        .unwrap();
        let package = Package::new(
            &db,
            FilePath::from_path_buf(description).unwrap(),
            name.to_string(),
            FileRevision::zero(),
            FileRevision::zero(),
            None,
            Some(Namespace::parse(namespace).unwrap()),
            PackageFiles::default(),
            Vec::new(),
        );
        let files: Vec<File> = source
            .map(|text| {
                File::new(
                    &db,
                    FilePath::from_path_buf(package_dir.join(format!("R/{name}.R"))).unwrap(),
                    FileRevision::zero(),
                    Some(text.to_string()),
                    Some(package),
                )
            })
            .into_iter()
            .collect();
        package.set_source_files(&mut db, files);
        let root = Root::new(
            &db,
            FilePath::from_path_buf(package_dir).unwrap(),
            RootKind::Library,
            Vec::new(),
            vec![package],
            Vec::new(),
        );
        roots.push(root);
        packages.push(package);
    }
    db.default_environment()
        .set_status(&mut db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(&mut db).to(roots);
    (db, dir, packages)
}

/// A workspace package `mypkg` with this `NAMESPACE` and one `R/` file,
/// replacing the workspace roots.
fn workspace_package(db: &mut OakDatabase, namespace: &str, source: &str) -> File {
    let package = Package::new(
        &*db,
        FilePath::from_url(&project_url("mypkg/DESCRIPTION")),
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
        FilePath::from_url(&project_url("mypkg/R/g.R")),
        FileRevision::zero(),
        Some(source.to_string()),
        Some(package),
    );
    package.set_source_files(db, vec![file]);
    let root = Root::new(
        &*db,
        FilePath::from_url(&project_url("mypkg")),
        RootKind::Workspace,
        Vec::new(),
        vec![package],
        Vec::new(),
    );
    db.workspace_roots().set_roots(db).to(vec![root]);
    file
}

fn script_type(libraries: &[Library], source: &str, needle: &str) -> Option<String> {
    let (mut db, _dir, _) = library_db(libraries);
    let files = workspace_scripts(&mut db, &[("main.R", source)]);
    checked_type_at(&db, files[0], needle)
}

/// The type and the value-path steps ([`value_steps()`]) at the last
/// occurrence of `needle` in `main.R`.
fn script_case(libraries: &[Library], source: &str, needle: &str) -> (Option<String>, Vec<String>) {
    let (mut db, _dir, _) = library_db(libraries);
    let files = workspace_scripts(&mut db, &[("main.R", source)]);
    case_at(&db, files[0], needle)
}

/// The type and value-path steps at the last occurrence of `needle` in
/// `helper.R`, which `main.R` sources.
fn sourced_case(main: &str, helper: &str, needle: &str) -> (Option<String>, Vec<String>) {
    let (mut db, _dir, _) = library_db(&[STATS]);
    let files = workspace_scripts(&mut db, &[("main.R", main), ("helper.R", helper)]);
    case_at(&db, files[1], needle)
}

/// The type and value-path steps at the last occurrence of `needle`. The type
/// is inferred first, so the steps are traced on a warm database.
fn case_at(db: &OakDatabase, file: File, needle: &str) -> (Option<String>, Vec<String>) {
    let ty = type_at(db, file, needle);
    (ty, steps_at(db, file, needle))
}

/// The value-path steps at the last occurrence of `needle` in `main.R`, on a
/// database where no type has been inferred yet.
fn script_steps(source: &str, needle: &str) -> Vec<String> {
    let (mut db, _dir, _) = library_db(&[STATS]);
    let files = workspace_scripts(&mut db, &[("main.R", source)]);
    steps_at(&db, files[0], needle)
}

/// The type at the last occurrence of `needle`, after checking that the
/// value reader takes the same steps as goto and the report.
fn checked_type_at(db: &OakDatabase, file: File, needle: &str) -> Option<String> {
    steps_at(db, file, needle);
    type_at(db, file, needle)
}

/// The value-path steps at the last occurrence of `needle`, checked against
/// the steps goto and the report take.
fn steps_at(db: &OakDatabase, file: File, needle: &str) -> Vec<String> {
    let offset = TextSize::from(file.source_text(db).rfind(needle).unwrap() as u32);
    let scope = file.scope_at(db, offset);
    let use_id = scope
        .use_sites(db)
        .iter()
        .find(|(_, site)| site.range().start() == offset)
        .map(|(use_id, _)| use_id)
        .unwrap();
    let steps = value_steps(db, scope, use_id);
    assert_readers_take_the_same_steps(db, file, scope.scope_id(db), use_id, &steps);
    steps
}

/// The value fold incorporates the same steps, on the same paths in the same
/// order and with the same coverage, as goto and the supplier report walk.
/// The fold's lines are rewritten in the walk's terms: path starts as `own`
/// and `from <file>`, a gap without its coverage, and a step that doesn't bind the
/// name, `undefined` in the fold, as the possible step it is in the walk.
fn assert_readers_take_the_same_steps(
    db: &OakDatabase,
    file: File,
    scope: ScopeId,
    use_id: UseId,
    value_steps: &[String],
) {
    let values: Vec<String> = value_steps
        .iter()
        .map(|step| {
            if step == "own chain" {
                return String::from("own");
            }
            if let Some(file) = step.strip_prefix("chain from ") {
                return format!("from {file}");
            }
            if let Some(kind) = step.strip_suffix(" gap: possible") {
                return format!("{kind} gap");
            }
            match step.strip_suffix(": undefined") {
                Some(label) => format!("{label}: possible"),
                None => step.clone(),
            }
        })
        .collect();
    let walk = |reader| walk_labels(db, file, scope, use_id, reader);
    assert_eq!(walk(WalkReader::Goto), values);
    assert_eq!(walk(WalkReader::Report), values);
}

fn steps(steps: &[&str]) -> Vec<String> {
    steps.iter().map(|step| step.to_string()).collect()
}

#[test]
fn test_top_level_scope_with_a_local_write_and_a_resolved_forward() {
    let (mut db, _dir, _) = library_db(&[STATS]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "if (cond) filter <- 1 else source(\"helper.R\")\nfilter\n",
        ),
        ("helper.R", "filter <- 2\n"),
    ]);
    assert_eq!(checked_type_at(&db, files[0], "filter"), shown("1 | 2"));
}

#[test]
fn test_top_level_scope_with_a_local_write_and_an_unresolved_source() {
    let ty = script_type(
        &[STATS],
        "if (cond) filter <- 1 else source(\"missing.R\")\nfilter\n",
        "filter",
    );
    assert_eq!(ty, shown("1 | Unknown"));
}

#[test]
fn test_function_scope_with_a_local_write_and_a_resolved_forward() {
    let (mut db, _dir, _) = library_db(&[STATS]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "f <- function() {\n  if (cond) filter <- 1 else source(\"helper.R\")\n  filter\n}\n",
        ),
        ("helper.R", "filter <- 2\n"),
    ]);
    assert_eq!(checked_type_at(&db, files[0], "filter"), shown("1 | 2"));
}

#[test]
fn test_function_scope_with_a_local_write_and_an_unresolved_source() {
    let ty = script_type(
        &[STATS],
        "f <- function() {\n  if (cond) filter <- 1 else source(\"missing.R\")\n  filter\n}\n",
        "filter",
    );
    assert_eq!(ty, shown("1 | Unknown"));
}

#[test]
fn test_lexical_winner() {
    let ty = script_type(
        &[STATS],
        "f <- function() {\n  filter <- 1\n  filter\n}\n",
        "filter",
    );
    assert_eq!(ty, shown("1"));
}

/// Typing the definition `x <- y` loads `y`, a lookup nested in the one for
/// `x`. On a cold database it runs within the trace of `x` but stays out of it.
#[test]
fn test_value_steps_leave_out_nested_lookups() {
    let steps_of_x = script_steps("f <- function() {\n  y <- 1\n  x <- y\n  x\n}\n", "x\n");
    assert_eq!(steps_of_x, steps(&["lexical: definite"]));
}

#[test]
fn test_shiny_loader_sibling_and_sourcing_call_bind_the_name() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source(\"R/a.R\")\nf()\nshinyApp(ui, server)\n"),
        ("R/a.R", "x <- 1L\nf <- function() x\n"),
        ("R/b.R", "x <- \"b\"\n"),
    ]);
    assert_eq!(checked_type_at(&db, files[1], "x"), shown("\"b\" | 1L"));
}

#[test]
fn test_possible_attach_with_a_definition() {
    let case = script_case(
        &[
            (
                "pkga",
                "export(filter)\n",
                Some("filter <- function() 1\n"),
                "",
            ),
            STATS,
        ],
        "if (flag) library(pkga)\nfilter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach pkga: possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_reached_gap_without_a_supplier() {
    let case = script_case(
        &[WRAPPER],
        "if (flag) library(wrapper)\nmystery\n",
        "mystery",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach wrapper: undefined",
                "attach gap: possible"
            ])
        )
    );
}

#[test]
fn test_reached_gap_in_front_of_a_supplier() {
    let case = script_case(
        &[P, Q, WRAPPER],
        "library(q)\nif (flag) library(wrapper)\nf\n",
        "f\n",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach wrapper: undefined",
                "attach gap: possible",
                "package q: definite"
            ])
        )
    );
}

#[test]
fn test_gap_before_an_attach_leaves_it_possible() {
    let case = script_case(
        &[P, Q, WRAPPER],
        "if (flag) library(wrapper)\nlibrary(q)\nf\n",
        "f\n",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach q: possible",
                "possible attach wrapper: undefined",
                "attach gap: possible"
            ])
        )
    );
}

#[test]
fn test_conditional_local_literal_behind_a_reached_gap() {
    let case = script_case(
        &[WRAPPER],
        "if (flag) library(wrapper)\nif (cond) mystery <- 1\nmystery\n",
        "mystery\n",
    );
    assert_eq!(
        case,
        (
            shown("1 | Unknown"),
            steps(&[
                "own chain",
                "top level: possible",
                "possible attach wrapper: undefined",
                "attach gap: possible"
            ])
        )
    );
}

#[test]
fn test_conditional_local_literal_without_a_gap() {
    let case = script_case(&[WRAPPER], "if (cond) mystery <- 1\nmystery\n", "mystery\n");
    assert_eq!(
        case,
        (shown("1"), steps(&["own chain", "top level: possible"]))
    );
}

#[test]
fn test_explicit_export_without_sources() {
    let case = script_case(
        &[("dplyr", "export(filter)\n", None, ""), STATS],
        "library(dplyr)\nfilter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package dplyr: definite"
            ])
        )
    );
}

#[test]
fn test_import_from_a_package_that_is_not_installed() {
    let (mut db, _dir, _) = library_db(&[("base", "", Some("f <- function() 1\n"), "")]);
    let file = workspace_package(&mut db, "importFrom(missing, f)\n", "g <- function() f\n");
    assert_eq!(
        case_at(&db, file, "f\n"),
        (
            shown("Unknown"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "importFrom of mypkg: definite"
            ])
        )
    );
}

#[test]
fn test_pattern_export() {
    let case = script_case(
        &[("pat", "exportPattern(\"^[a-z]\")\n", None, ""), STATS],
        "library(pat)\nfilter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package pat: possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_conditional_export() {
    let case = script_case(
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
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package cond: possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_lazy_data() {
    let (mut db, _dir, packages) = library_db(&[("pkg", "", Some(""), ""), STATS]);
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    let files = workspace_scripts(&mut db, &[("main.R", "library(pkg)\nfilter\n")]);
    assert_eq!(
        case_at(&db, files[0], "filter"),
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package pkg: possible",
                "package stats: definite"
            ])
        )
    );
}

/// A lazy dataset doesn't end lookup, so a variable behind it joins the
/// dataset's `Unknown` with the candidates in front of it and behind it.
/// Every candidate behind a package layer is a package, whose value is
/// `Unknown` too, so the join shows in the steps.
#[test]
fn test_lazy_data_joins_the_candidates_around_it() {
    let (mut db, _dir, packages) = library_db(&[("pkg", "", Some(""), ""), STATS]);
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    let files = workspace_scripts(&mut db, &[(
        "main.R",
        "library(pkg)\nif (cond) filter <- 1\nfilter\n",
    )]);
    assert_eq!(
        case_at(&db, files[0], "filter\n"),
        (
            shown("1 | Unknown"),
            steps(&[
                "own chain",
                "top level: possible",
                "package pkg: possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_top_level_read_under_a_pinned_source_call() {
    let case = sourced_case("filter <- 1\nsource(\"helper.R\")\n", "filter\n", "filter");
    assert_eq!(
        case,
        (
            shown("Unknown | 1"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package stats: definite",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite"
            ])
        )
    );
}

#[test]
fn test_top_level_read_under_a_function_body_source_call() {
    let case = sourced_case(
        "load <- function() source(\"helper.R\")\nfilter <- 1\nload()\n",
        "filter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package stats: definite",
                "chain from main.R",
                "top level: undefined",
                "file main.R (uncertain): possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_function_body_read_under_a_pinned_source_call() {
    let case = sourced_case(
        "filter <- 1\nsource(\"helper.R\")\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown | 1"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: definite",
                "chain from main.R",
                "file main.R: definite"
            ])
        )
    );
}

#[test]
fn test_function_body_read_under_a_function_body_source_call() {
    let case = sourced_case(
        "load <- function() source(\"helper.R\")\nfilter <- 1\nload()\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("Unknown | 1"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: definite",
                "chain from main.R",
                "file main.R: definite"
            ])
        )
    );
}

/// `main.R` binds `x` differently before each of its two `source()` calls of
/// `helper.R` and again after the second.
#[test]
fn test_reads_under_two_pinned_source_calls_with_distinct_writes() {
    let main = "x <- 1L\nsource(\"helper.R\")\nx <- \"two\"\nsource(\"helper.R\")\nx <- TRUE\n";
    let helper = "x\ng <- function() x\n";
    assert_eq!(
        sourced_case(main, helper, "x\ng"),
        (
            shown("1L | \"two\""),
            steps(&[
                "own chain",
                "top level: undefined",
                "package stats: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite"
            ])
        )
    );
    assert_eq!(
        sourced_case(main, helper, "x\n"),
        (
            shown("TRUE"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "chain from main.R",
                "file main.R: definite"
            ])
        )
    );
}

/// `main.R` binds `x` only between its two `source()` calls of `helper.R`
/// and again after the second.
#[test]
fn test_reads_under_two_pinned_source_calls_with_a_write_between_them() {
    let main = "source(\"helper.R\")\nx <- 1L\nsource(\"helper.R\")\nx <- \"two\"\n";
    let helper = "x\ng <- function() x\n";
    assert_eq!(
        sourced_case(main, helper, "x\ng"),
        (
            shown("1L"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package stats: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: undefined",
                "package stats: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite"
            ])
        )
    );
    assert_eq!(
        sourced_case(main, helper, "x\n"),
        (
            shown("\"two\""),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "chain from main.R",
                "file main.R: definite"
            ])
        )
    );
}

/// `sourceDir()` sources `R/a.R` before `R/b.R` in one call, so `b.R`'s
/// sourcing chain from `main.R` holds `a.R` as a certain file layer. `a.R`
/// binds `f` conditionally, and `p`, attached before the call, exports it.
/// When the condition is false, the read reaches `p`.
#[test]
fn test_eager_read_of_a_conditional_export_in_an_earlier_sourced_file() {
    let (mut db, _dir, _) = library_db(&[P]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(p)\nsourceDir(\"R\")\n"),
        ("R/a.R", "if (cond) f <- 1\n"),
        ("R/b.R", "f\n"),
    ]);
    assert_eq!(
        case_at(&db, files[2], "f\n"),
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "chain from main.R",
                "top level: undefined",
                "file a.R: possible",
                "sourcing main.R: undefined",
                "package p: definite"
            ])
        )
    );
}

#[test]
fn test_gap_behind_a_winner() {
    let (mut db, _dir, _) = library_db(&[P, Q, WRAPPER]);
    let source = "if (flag) library(wrapper)\nf\n";
    let file = workspace_package(&mut db, "import(q)\n", source);
    assert_eq!(
        case_at(&db, file, "f\n"),
        (
            shown("Unknown"),
            steps(&["own chain", "top level: undefined", "import q: definite"])
        )
    );

    let file = workspace_package(&mut db, "", source);
    assert_eq!(
        case_at(&db, file, "f\n"),
        (
            shown("Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach wrapper: undefined",
                "attach gap: possible"
            ])
        )
    );
}

#[test]
fn environment_gap_follows_conditional_local_writes() {
    assert_eq!(
        script_case(&[STATS], "x <- 1; with(df, { if (flag) x <- 2; x })", "x }"),
        (
            shown("2 | 1 | Unknown"),
            steps(&[
                "lexical: possible",
                "environment gap: possible",
                "own chain",
                "top level: definite"
            ])
        )
    );
}
