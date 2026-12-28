//! The type at a use for the lookup cases that `oak_db` pins for goto and the
//! supplier report (`oak_db`'s `tests/lookup_readers.rs`).
//!
//! For the same evidence and kind of use, compare the value path's
//! steps ([`value_steps()`]) with goto and the report ([`oak_semantic::assert_lookup_paths()`]).
//! Values can include shipped functions or unknown data even when there
//! are no package-file sites at that step.

use std::fs;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_db::stub_file;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::NoSite;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::SupplierEvidence;
use oak_db::SupplierOutcome;
use oak_db::TypedSupplier;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::value_steps;
use oak_semantic::Resolver;
use oak_semantic::SemanticModel;
use oak_semantic::Type;
use salsa::Setter;
use tempfile::TempDir;

use crate::support::project_url;
use crate::support::shown;
use crate::support::type_at;
use crate::support::value_steps_at;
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

fn last(db: &OakDatabase, file: File, needle: &str) -> TextSize {
    let Some(offset) = file.source_text(db).rfind(needle) else {
        panic!("Missing {needle}")
    };
    TextSize::from(offset as u32)
}

/// The value-path steps at the last occurrence of `needle`, checked against
/// the steps goto and the report take.
fn steps_at(db: &OakDatabase, file: File, needle: &str) -> Vec<String> {
    let offset = last(db, file, needle);
    let scope = file.scope_at(db, offset);
    let use_id = scope
        .use_sites(db)
        .iter()
        .find(|(_, site)| site.range().start() == offset)
        .map(|(use_id, _)| use_id)
        .unwrap();
    let steps = value_steps(db, scope, use_id);
    oak_semantic::assert_lookup_paths(db, scope, use_id);
    steps
}

/// Check the shared stopping point as well as each reader's answer. A
/// terminating package step must have a terminating supplier, even without
/// a navigation target.
fn check_readers(
    db: &OakDatabase,
    file: File,
    needle: &str,
    ty: &str,
    targets: &[Package],
    supplier: Option<&str>,
) {
    let suppliers = checked_suppliers(db, file, needle, ty, targets, supplier);
    assert_eq!(suppliers.len(), 1);
    assert_eq!(suppliers[0].outcome, SupplierOutcome::EndsPath);
}

fn checked_suppliers<'db>(
    db: &'db OakDatabase,
    file: File,
    needle: &str,
    ty: &str,
    targets: &[Package],
    supplier: Option<&str>,
) -> Vec<TypedSupplier<'db, Type<'db>>> {
    assert_eq!(checked_type_at(db, file, needle), shown(ty));
    let offset = last(db, file, needle);
    let files: Vec<_> = Resolver::new(db)
        .resolve_at(file, offset)
        .into_definitions()
        .iter()
        .map(|def| def.file(db))
        .collect();
    assert_eq!(
        files,
        targets
            .iter()
            .map(|pkg| pkg.source_files(db)[0])
            .collect::<Vec<_>>()
    );
    let Some(report) = Resolver::new(db).suppliers_at(file, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.paths.len(), 1);
    assert_eq!(
        file.untyped_supplying_package_at(db, offset).as_deref(),
        supplier
    );
    report.paths.into_iter().next().unwrap().suppliers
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
    assert_eq!(ty, shown("1 | function(x)"));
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
    assert_eq!(ty, shown("1 | function(x)"));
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
            shown("function() | function(x)"),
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
                "attach gap: possible",
                "base stub: undefined",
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
            shown("Unknown | function()"),
            steps(&[
                "own chain",
                "top level: undefined",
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
            shown("function() | Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach q: possible",
                "attach gap: possible",
                "base stub: undefined",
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
                "attach gap: possible",
                "base stub: undefined",
            ])
        )
    );
}

#[test]
fn test_conditional_local_literal_without_a_gap() {
    let case = script_case(&[WRAPPER], "if (cond) mystery <- 1\nmystery\n", "mystery\n");
    assert_eq!(
        case,
        (
            shown("1"),
            steps(&["own chain", "top level: possible", "base stub: undefined"])
        )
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
            shown("Unknown | function(x)"),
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
    let (mut db, _dir, packages) = library_db(&[
        (
            "cond",
            "if (unix) export(filter)\n",
            Some("filter <- function(x) x\n"),
            "",
        ),
        STATS,
    ]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(cond)\nfilter\n")])[0];
    let case = case_at(&db, file, "filter");
    let Some(Type::Union(union)) = SemanticModel::new(&db, file).type_at(last(&db, file, "filter"))
    else {
        panic!("Expected both filter functions")
    };
    let [Type::Function(front), Type::Function(back)] = union.elements(&db) else {
        panic!("Expected both filter functions")
    };
    assert_eq!(front.file(&db), packages[0].source_files(&db)[0]);
    assert_eq!(back.file(&db), packages[1].source_files(&db)[0]);
    assert_eq!(
        case,
        (
            shown("function(x) | function(x)"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package cond: possible",
                "package stats: definite"
            ])
        )
    );
}

/// The dataset ends value lookup for every reader.
#[test]
fn test_lazy_data() {
    let (mut db, _dir, packages) = library_db(&[("pkg", "", Some(""), ""), STATS]);
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(pkg)\nfilter\n")])[0];
    let offset = last(&db, file, "filter");
    assert_eq!(
        Resolver::new(&db)
            .resolve_at(file, offset)
            .into_definitions(),
        []
    );
    assert_eq!(
        file.untyped_supplying_package_at(&db, offset).as_deref(),
        Some("pkg")
    );
    assert_eq!(type_at(&db, file, "filter"), shown("Unknown"));
    assert_eq!(
        value_steps_at(&db, file, "filter"),
        steps(&["own chain", "top level: undefined", "package pkg: definite"])
    );
}

#[test]
fn test_lazy_data_keeps_only_candidates_in_front_of_it() {
    let (mut db, _dir, packages) = library_db(&[("pkg", "", Some(""), ""), STATS]);
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    let files = workspace_scripts(&mut db, &[(
        "main.R",
        "library(pkg)\nif (cond) filter <- 1\nfilter\n",
    )]);
    assert_eq!(type_at(&db, files[0], "filter\n"), shown("1 | Unknown"));
}

#[test]
fn test_unread_lazy_data_can_mask_an_export_or_a_later_function() {
    let (mut db, _dir, packages) = library_db(&[P, STATS]);
    let package = packages[0];
    package.set_has_lazy_data_index(&mut db).to(true);
    let file = workspace_scripts(&mut db, &[("main.R", "library(p)\nf\nfilter\np::f")])[0];
    assert_eq!(type_at(&db, file, "p::f"), shown("function()"));
    check_readers(
        &db,
        file,
        "f\n",
        "function() | Unknown",
        &packages[..1],
        Some("p"),
    );
    let suppliers = checked_suppliers(
        &db,
        file,
        "filter",
        "Unknown | function(x)",
        &packages[1..],
        Some("stats"),
    );
    assert_eq!(suppliers.len(), 2);
    assert_eq!(
        suppliers[0].evidence,
        SupplierEvidence::UnidentifiedEnvironment
    );
    assert_eq!(suppliers[0].outcome, SupplierOutcome::Possible);
    assert_eq!(suppliers[1].outcome, SupplierOutcome::EndsPath);
    package.set_lazy_data(&mut db, vec![]);
    assert_eq!(type_at(&db, file, "f\n"), shown("function()"));
    assert_eq!(type_at(&db, file, "filter"), shown("function(x)"));
    package.set_lazy_data(&mut db, vec![String::from("f")]);
    assert_eq!(type_at(&db, file, "f\n"), shown("Unknown"));
}

#[test]
fn test_top_level_read_under_a_pinned_source_call() {
    let case = sourced_case("filter <- 1\nsource(\"helper.R\")\n", "filter\n", "filter");
    assert_eq!(
        case,
        (
            shown("function(x) | 1"),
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

/// The known call `load()` adds the view at that call, which supplies `1`.
/// The body's `source()` keeps its end-of-file alternative.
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
            shown("function(x) | 1 | Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package stats: definite",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite",
                "chain from main.R",
                "top level: undefined",
                "file main.R (uncertain): possible",
                "package stats: definite"
            ])
        )
    );
}

#[test]
fn test_top_level_read_under_an_uncalled_function_body_source_call() {
    let case = sourced_case(
        "load <- function() source(\"helper.R\")\nfilter <- 1\n",
        "filter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("function(x) | Unknown"),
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
            shown("function(x) | 1"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: definite",
                "chain from main.R",
                "sourcing main.R: definite"
            ])
        )
    );
}

/// The known call `load()` adds the deferred view of that call. It supplies
/// the same `1` as the end-of-file alternative.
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
            shown("function(x) | 1"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: definite",
                "chain from main.R",
                "sourcing main.R: definite",
                "chain from main.R",
                "file main.R: definite"
            ])
        )
    );
}

#[test]
fn test_function_body_read_under_an_uncalled_function_body_source_call() {
    let case = sourced_case(
        "load <- function() source(\"helper.R\")\nfilter <- 1\n",
        "g <- function() filter\n",
        "filter",
    );
    assert_eq!(
        case,
        (
            shown("function(x) | 1"),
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
                "base stub: undefined",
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
            shown("\"two\" | TRUE | 1L"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "base stub: undefined",
                "chain from main.R",
                "after source in main.R: possible",
                "sourcing main.R: definite"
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
                "base stub: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: undefined",
                "package stats: undefined",
                "base stub: undefined",
                "chain from main.R",
                "top level: undefined",
                "sourcing main.R: definite"
            ])
        )
    );
    assert_eq!(
        sourced_case(main, helper, "x\n"),
        (
            shown("1L | \"two\""),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "base stub: undefined",
                "chain from main.R",
                "after source in main.R: possible",
                "sourcing main.R: possible",
                "package stats: undefined",
                "base stub: undefined"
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
            shown("Unknown | function()"),
            steps(&[
                "own chain",
                "top level: undefined",
                "base stub: undefined",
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
            shown("function()"),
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
                "base stub: undefined",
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

#[test]
fn test_package_values_follow_imports_and_reexports() {
    let (mut db, _dir, _) = library_db(&[P, ("relay", "export(f)\nimportFrom(p, f)\n", None, "")]);
    let file = workspace_package(
        &mut db,
        "importFrom(relay, f)\n",
        "g <- function() f\nrelay::f\nrelay:::f",
    );
    assert_eq!(
        checked_type_at(&db, file, "f\nrelay::f"),
        shown("function()")
    );
    assert_eq!(type_at(&db, file, "relay::f"), shown("function()"));
    assert_eq!(type_at(&db, file, "relay:::f"), shown("Unknown"));
}

#[test]
fn test_imports_and_reexports_can_reach_the_base_stub() {
    let (mut db, _dir, _) =
        library_db(&[("relay", "export(stop)\nimportFrom(base, stop)\n", None, "")]);
    let file = workspace_package(
        &mut db,
        "importFrom(base, stop)\n",
        "reader <- function() stop\nrelay::stop",
    );
    for needle in ["stop\n", "relay::stop"] {
        assert_eq!(
            type_at(&db, file, needle),
            shown("function(..., call. = TRUE, domain = NULL) -> Never")
        );
    }
}

#[test]
fn test_package_value_through_a_sourced_binding() {
    let (mut db, _dir, _) = library_db(&[P]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "source('helper.R')\ng\n"),
        ("helper.R", "library(p)\ng <- f\n"),
    ]);
    assert_eq!(checked_type_at(&db, files[0], "g"), shown("function()"));
}

const MASK_QUOTE: Library = ("mask", "export(quote)", Some("quote <- function(x) x"), "");
const QUOTE_READS: &str = "y <- 'a'\nquote(y <- 1)\ny\nquote";

fn check_quote(db: &OakDatabase, file: File, package: &str, value: &str, signature: &str) {
    assert_eq!(type_at(db, file, "quote"), shown(signature));
    assert_eq!(type_at(db, file, "y\n"), shown(value));
    assert_eq!(
        file.untyped_supplying_package_at(db, last(db, file, "quote("))
            .as_deref(),
        Some(package)
    );
}

#[test]
fn attached_quote_data_masks_only_the_unqualified_value() {
    let (mut db, _dir, packages) = library_db(&[MASK_QUOTE]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(mask); y <- 'a'; quote; (quote)(v <- 1); quote(y <- 1); 'quote'(z <- 1); mask::quote(q <- 1); y")])[0];
    packages[0].set_lazy_data(&mut db, vec!["quote".to_string()]);
    check_readers(&db, file, "quote;", "Unknown", &[], Some("mask"));
    check_readers(&db, file, "quote)(", "Unknown", &[], Some("mask"));
    for head in ["quote(y", "'quote'"] {
        assert_eq!(
            checked_type_at(&db, file, head),
            shown("function(expr) -> .(substitute(expr))")
        );
    }
    assert_eq!(type_at(&db, file, "mask::quote"), shown("function(x)"));
    assert_eq!(checked_type_at(&db, file, "y"), shown("\"a\""));
    packages[0].set_lazy_data(&mut db, vec![]);
    check_readers(&db, file, "quote(y", "function(x)", &packages, Some("mask"));
    assert_eq!(checked_type_at(&db, file, "y"), shown("1"));
}

#[test]
fn test_missing_base_quote_agrees_with_scan() {
    let (db, _dir, packages) = library_db(&[MASK_QUOTE, ("client", "", Some(QUOTE_READS), "mask")]);
    check_quote(
        &db,
        packages[1].source_files(&db)[0],
        "base",
        "\"a\"",
        "function(expr) -> .(substitute(expr))",
    );
}

#[test]
fn test_missing_base_quote_follows_imports_and_script_attaches() {
    let other = ("other", "export(quote)", Some("quote <- function(z) z"), "");
    let (mut db, _dir, packages) = library_db(&[
        MASK_QUOTE,
        other,
        (
            "client",
            "importFrom(other, quote)",
            Some(QUOTE_READS),
            "mask",
        ),
    ]);
    check_quote(
        &db,
        packages[2].source_files(&db)[0],
        "other",
        "1",
        "function(z)",
    );
    let script = format!("library(mask)\n{QUOTE_READS}");
    let file = workspace_scripts(&mut db, &[("main.R", &script)])[0];
    check_quote(&db, file, "mask", "1", "function(x)");
}

/// As in `oak_db`'s supplier tests, a helper can run on its own or after
/// an attach. `c` makes the base alternative visible in the call result.
#[test]
fn a_helper_keeps_base_and_the_mask_from_its_caller() {
    let mask = (
        "mask",
        "export(c, quote)",
        Some("c <- function(x) x\nquote <- function(x) x"),
        "",
    );
    let base = (
        "base",
        "",
        Some("c <- function(...) NULL\nquote <- function(expr) expr"),
        "",
    );
    for library in [&[mask, base][..], &[mask][..]] {
        let (mut db, _dir, _) = library_db(library);
        let files = workspace_scripts(&mut db, &[
            ("main.R", "library(mask); source('helper.R')"),
            ("helper.R", "quote(x); c(1)"),
        ]);
        assert_eq!(type_at(&db, files[1], "(x)"), shown("Unknown"));
        assert_eq!(type_at(&db, files[1], "(1)"), shown("1 | Unknown"));

        // The intermediate script is sourced both from a package namespace
        // and from a script with the mask attached.
        let caller = workspace_package(&mut db, "", "source('mid.R')");
        let Some(package) = caller.package(&db) else {
            panic!("Missing workspace package")
        };
        let [script, mid, leaf] = [
            ("script.R", "library(mask); source('mid.R')"),
            ("mid.R", "source('leaf.R')"),
            ("leaf.R", "quote(x); c(1)"),
        ]
        .map(|(path, code)| {
            File::new(
                &db,
                FilePath::from_url(&project_url(&format!("mypkg/{path}"))),
                FileRevision::zero(),
                Some(code.to_string()),
                Some(package),
            )
        });
        package.set_scripts(&mut db).to(vec![script, mid, leaf]);
        assert_eq!(mid.sourced_by(&db).len(), 2);
        assert_eq!(type_at(&db, leaf, "(x)"), shown("Unknown"));
        assert_eq!(type_at(&db, leaf, "(1)"), shown("1 | Unknown"));
    }
}

#[test]
fn all_readers_see_the_same_base_alternative_to_a_local_stop() {
    for (installed, names, step) in [
        (false, None, "base stub: definite"),
        (true, None, "package base: definite"),
        (
            true,
            Some(vec![String::from("stop")]),
            "package base: definite",
        ),
        (true, Some(vec![]), "package base: undefined"),
    ] {
        let base = [("base", "", None, "")];
        let (mut db, _dir, packages) = library_db(if installed { &base } else { &[] });
        let excluded = names == Some(vec![]);
        if installed {
            packages[0].set_export_names(&mut db, names);
        }
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "if (flag) stop <- function() 1; stop()",
        )])[0];
        let offset = last(&db, file, "stop()");
        assert_eq!(steps_at(&db, file, "stop()"), [
            "own chain",
            "top level: possible",
            step
        ]);
        let expected = if excluded {
            "function()"
        } else {
            "function() | (function(..., call. = TRUE, domain = NULL) -> Never)"
        };
        assert_eq!(type_at(&db, file, "stop()"), shown(expected));
        assert_eq!(
            Resolver::new(&db)
                .resolve_at(file, offset)
                .into_definitions(),
            file.resolve_export(&db, Name::new(&db, "stop"))
        );
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing report")
        };
        let suppliers = &report.paths[0].suppliers;
        assert_eq!(
            suppliers
                .iter()
                .map(|supplier| supplier.outcome == SupplierOutcome::EndsPath)
                .collect::<Vec<_>>(),
            if excluded {
                vec![false]
            } else {
                vec![false, true]
            }
        );
        if !installed {
            assert_eq!(suppliers[1].evidence, SupplierEvidence::UnknownPackage {
                name: String::from("base")
            });
        } else if !excluded {
            assert_eq!(suppliers[1].evidence, SupplierEvidence::Exported {
                route: packages
            });
        }
    }
}

#[test]
fn a_declaration_settles_a_pattern_export_without_a_definite_write() {
    let older = (
        "older",
        "export(current_env)",
        Some("current_env <- function(old) old"),
        "",
    );
    for (source, sites) in [
        (None, 0),
        (Some("other <- 1"), 0),
        (Some("if (flag) current_env <- function(x) x"), 1),
    ] {
        let front = ("rlang", "exportPattern('^current_env$')", source, "");
        let (mut db, _dir, packages) = library_db(&[front, older]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(older); library(rlang); current_env()",
        )])[0];
        check_readers(
            &db,
            file,
            "current_env()",
            "function() -> Environment(.(parent.frame()))",
            &packages[..sites],
            Some("rlang"),
        );
        let offset = last(&db, file, "current_env()");
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.packages, [packages[0]]);
    }
}

#[test]
fn a_builds_export_list_overrides_a_conflicting_reexport() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "rlang",
            "export(current_env)\nimportFrom(donor, current_env)",
            None,
            "",
        ),
        (
            "donor",
            "export(current_env)",
            Some("current_env <- function(old) old"),
            "",
        ),
    ]);
    packages[0].set_export_names(&mut db, Some(Vec::new()));
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(donor); library(rlang); current_env(); rlang::current_env; rlang:::current_env",
    )])[0];
    check_readers(
        &db,
        file,
        "current_env()",
        "function(old)",
        &packages[1..],
        Some("donor"),
    );
    assert_eq!(type_at(&db, file, "rlang::current_env"), shown("Unknown"));
    assert_eq!(
        type_at(&db, file, "rlang:::current_env"),
        shown("function() -> Environment(.(parent.frame()))")
    );
}

#[test]
fn a_possible_attach_cannot_supply_a_name_excluded_by_the_export_list() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "older",
            "export(`:=`)",
            Some("`:=` <- function(a, b) a"),
            "",
        ),
        (
            "S7",
            r#"
            S3method(print,S7_object)
            export("method<-")
            export(new_class)
            if (getRversion() < "4.3.0") export(`@`)
            if (getRversion() >= "4.3.0") S3method(base::`@`, S7_object)
            importFrom(stats,setNames)
            useDynLib(S7, .registration = TRUE)
        "#,
            None,
            "",
        ),
    ]);
    assert_eq!(packages[1].export_names(&db), None);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(older); if (flag) library(S7); x <- `:=`"),
        ("unconditional.R", "library(older); library(S7); x <- `:=`"),
        (
            "lazy.R",
            "library(older); if (flag) library(S7); function() `:=`",
        ),
    ]);
    for file in files {
        check_readers(
            &db,
            file,
            "`:=`",
            "function(a, b)",
            &packages[..1],
            Some("older"),
        );
        let Some(report) = Resolver::new(&db).suppliers_at(file, last(&db, file, "`:=`")) else {
            panic!("Missing report")
        };
        assert!(!report.uncertain_attach);
    }
    let qualified = workspace_scripts(&mut db, &[("qualified.R", "S7::`:=`; S7:::`:=`")])[0];
    assert_eq!(
        type_at(&db, qualified, "S7:::`:=`"),
        shown("function(lhs, rhs)")
    );
    assert_eq!(type_at(&db, qualified, "S7::`:=`"), shown("Unknown"));
}

#[test]
fn a_possible_workspace_attach_supplies_a_shipped_name_as_an_installed_one() {
    for in_workspace in [false, true] {
        let (mut db, _dir, packages) = library_db(&[
            (
                "older",
                "export(current_env)",
                Some("current_env <- function(old) old"),
                "",
            ),
            ("rlang", "export(current_env)", Some("other <- 1"), ""),
        ]);
        let files = workspace_scripts(&mut db, &[
            (
                "main.R",
                "library(older); if (flag) library(rlang); current_env",
            ),
            (
                "lazy.R",
                "library(older); if (flag) library(rlang); function() current_env",
            ),
        ]);
        if in_workspace {
            // Use the fixture's real DESCRIPTION for the workspace package so
            // the attach's Depends closure is known.
            let scripts = db.workspace_roots().roots(&db)[0];
            let [older, workspace] = db.library_roots().roots(&db)[..] else {
                panic!("Missing library roots")
            };
            db.library_roots().set_roots(&mut db).to(vec![older]);
            db.default_environment()
                .set_status(&mut db)
                .to(EnvironmentStatus::Resolved(vec![older]));
            workspace.set_kind(&mut db).to(RootKind::Workspace);
            db.workspace_roots()
                .set_roots(&mut db)
                .to(vec![scripts, workspace]);
        }
        assert_eq!(packages[1].is_installed(&db), !in_workspace);
        // `rlang` exports the name without a definition Oak can read, so the
        // function its possible attach adds is the shipped declaration's. A
        // deferred use replays the possible attach without a function
        // identity, for an installed package too.
        let expected = [
            "(function() -> Environment(.(parent.frame()))) | function(old)",
            "Unknown | function(old)",
        ];
        for (file, expected) in files.into_iter().zip(expected) {
            assert_eq!(checked_type_at(&db, file, "current_env"), shown(expected));
        }
    }
}

#[test]
fn a_declaration_supplies_the_type_but_not_the_reexport_sites() {
    let donor = (
        "donor",
        "export(current_env)",
        Some("current_env <- function(old) old"),
        "",
    );
    let expected = "function() -> Environment(.(parent.frame()))";
    for (source, targets) in [
        (None, 1..2),
        (Some("other <- 1"), 1..2),
        (Some("if (flag) current_env <- function(x) x"), 0..2),
        (Some("current_env <- function(x) x"), 0..1),
    ] {
        let front = (
            "rlang",
            "export(current_env)\nimportFrom(donor, current_env)",
            source,
            "",
        );
        let (mut db, _dir, packages) = library_db(&[front, donor]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(rlang); current_env(); rlang::current_env",
        )])[0];
        check_readers(
            &db,
            file,
            "current_env()",
            expected,
            &packages[targets],
            Some("rlang"),
        );
        assert_eq!(type_at(&db, file, "rlang::current_env"), shown(expected));
    }
}

#[test]
fn test_present_base_decides_whether_quote_is_exported() {
    let (mut db, _dir, packages) = library_db(&[
        MASK_QUOTE,
        ("base", "", None, ""),
        ("client", "", Some(QUOTE_READS), "mask"),
    ]);
    let file = packages[2].source_files(&db)[0];
    check_readers(
        &db,
        file,
        "quote(",
        "function(expr) -> .(substitute(expr))",
        &[],
        Some("base"),
    );
    packages[1].set_export_names(&mut db, Some(vec![String::from("quote")]));
    check_quote(
        &db,
        file,
        "base",
        "\"a\"",
        "function(expr) -> .(substitute(expr))",
    );
    packages[1].set_export_names(&mut db, Some(Vec::new()));
    check_quote(&db, file, "mask", "1", "function(x)");
}

#[test]
fn test_missing_base_precedes_depends_but_follows_imports() {
    let mask = ("mask", "export(stop)", Some("stop <- function(x) x"), "");
    let reader = Some("reader <- function() stop");
    let (db, _dir, packages) = library_db(&[
        mask,
        ("client", "", reader, "mask"),
        ("importer", "importFrom(mask, stop)", reader, "mask"),
    ]);
    let read = |package: Package| type_at(&db, package.source_files(&db)[0], "stop");
    assert_eq!(
        read(packages[1]),
        shown("function(..., call. = TRUE, domain = NULL) -> Never")
    );
    assert_eq!(read(packages[2]), shown("function(x)"));
    assert_eq!(
        script_type(&[mask], "library(mask)\nstop", "stop"),
        shown("function(x)")
    );
}

#[test]
fn test_attached_lazy_data_masks_even_a_conditional_export() {
    for (namespace, conditional) in [
        ("if (unix) export(filter)", true),
        ("export(filter)", false),
    ] {
        let (mut db, _dir, packages) = library_db(&[
            ("pkg", namespace, Some("filter <- function(y) y"), ""),
            STATS,
        ]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(pkg)\nfilter\nfilter()\npkg::filter",
        )])[0];
        let before = if conditional {
            "function(y) | function(x)"
        } else {
            "function(y)"
        };
        assert_eq!(type_at(&db, file, "filter\n"), shown(before));
        packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
        assert_eq!(type_at(&db, file, "filter\n"), shown("Unknown"));
        assert_eq!(
            Resolver::new(&db)
                .resolve_at(file, last(&db, file, "filter\n"))
                .into_definitions(),
            []
        );
        assert_eq!(type_at(&db, file, "filter()"), shown("function(x)"));
        let offset = last(&db, file, "filter()");
        let definitions = Resolver::new(&db)
            .resolve_at(file, offset)
            .into_definitions();
        let files: Vec<_> = definitions
            .iter()
            .map(|definition| definition.file(&db))
            .collect();
        assert_eq!(files, packages[1].source_files(&db));
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(
            file.untyped_supplying_package_at(&db, offset).as_deref(),
            Some("stats")
        );
        if !conditional {
            assert_eq!(type_at(&db, file, "pkg::filter"), shown("function(y)"));
        }
    }
}

#[test]
fn test_conditional_package_write_keeps_the_next_package() {
    let front = (
        "front",
        "exportPattern(\".\")",
        Some("if (flag) filter <- function(y) y"),
        "",
    );
    let (mut db, _dir, packages) = library_db(&[front, STATS]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(front)\nfilter")])[0];
    let source = packages[0].source_files(&db)[0];
    let conditional = |db: &OakDatabase| {
        assert_eq!(
            checked_type_at(db, file, "filter"),
            shown("function(y) | function(x)")
        );
        let definitions = Resolver::new(db)
            .resolve_at(file, last(db, file, "filter"))
            .into_definitions();
        assert_eq!(
            definitions
                .iter()
                .map(|def| def.file(db))
                .collect::<Vec<_>>(),
            [source, packages[1].source_files(db)[0]]
        );
        let Some(report) = Resolver::new(db).suppliers_at(file, last(db, file, "filter")) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(
            file.untyped_supplying_package_at(db, last(db, file, "filter"))
                .as_deref(),
            Some("stats")
        );
        assert_eq!(
            report.paths[0].suppliers,
            packages
                .iter()
                .zip(definitions)
                .map(|(&package, definition)| TypedSupplier {
                    declared_by: None,
                    outcome: if package == packages[1] {
                        SupplierOutcome::EndsPath
                    } else {
                        SupplierOutcome::Possible
                    },
                    value: Type::Function(definition.function(db).unwrap()),
                    evidence: SupplierEvidence::Definitions {
                        definitions: vec![definition],
                        route: vec![package]
                    },
                })
                .collect::<Vec<_>>()
        );
    };
    conditional(&db);
    source
        .set_source_text_override(&mut db)
        .to(Some(String::from("filter <- function(y) y")));
    check_readers(
        &db,
        file,
        "filter",
        "function(y)",
        &packages[..1],
        Some("front"),
    );
    source
        .set_source_text_override(&mut db)
        .to(front.2.map(String::from));
    conditional(&db);
}

#[test]
fn test_import_from_requires_the_conditional_pattern_export() {
    let (mut db, _dir, packages) = library_db(&[(
        "front",
        "exportPattern(\".\")",
        Some("if (flag) stop <- function(y) y"),
        "",
    )]);
    let file = workspace_package(&mut db, "importFrom(front, stop)", "g <- function() stop");
    check_readers(&db, file, "stop", "function(y)", &packages, Some("front"));
}

#[test]
fn test_import_from_a_conditional_export_with_a_conditional_write() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "front",
            "if (cond) export(stop)",
            Some("if (flag) stop <- function(y) y"),
            "",
        ),
        ("base", "export(stop)", Some("stop <- function(x) x"), ""),
    ]);
    let file = workspace_package(&mut db, "importFrom(front, stop)", "g <- function() stop");
    check_readers(
        &db,
        file,
        "stop",
        "function(y) | Unknown",
        &packages[..1],
        Some("front"),
    );
}

#[test]
fn test_listed_export_masks_later_packages_even_with_a_conditional_write() {
    check_certain_export("exportPattern(\".\")", Some(vec![String::from("stop")]));
}

#[test]
fn test_explicit_export_masks_later_packages_even_with_a_conditional_write() {
    check_certain_export("export(stop)", None);
}

fn check_certain_export(namespace: &str, listed: Option<Vec<String>>) {
    let (mut db, _dir, packages) = library_db(&[
        (
            "front",
            namespace,
            Some("if (flag) stop <- function(y) y"),
            "",
        ),
        ("mask", "export(stop)", Some("stop <- function(x) x"), ""),
    ]);
    packages[0].set_export_names(&mut db, listed);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(mask)\nlibrary(front)\nstop\nfront::stop",
    )])[0];
    check_readers(
        &db,
        file,
        "stop\n",
        "function(y) | Unknown",
        &packages[..1],
        Some("front"),
    );
    assert_eq!(
        type_at(&db, file, "front::stop"),
        shown("function(y) | Unknown")
    );
}

#[test]
fn a_self_import_with_a_conditional_write_keeps_the_cycle_fallback() {
    let (mut db, _dir, packages) = library_db(&[(
        "p",
        "export(f)\nimportFrom(p, f)",
        Some("if (flag) f <- function(y) y"),
        "",
    )]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(p)\nf\np::f")])[0];
    let offset = last(&db, file, "f\n");
    let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.packages, packages);
    assert_eq!(report.paths.len(), 1);
    assert_eq!(report.paths[0].suppliers, [TypedSupplier {
        declared_by: None,
        outcome: SupplierOutcome::NonBinding,
        value: Type::Unknown,
        evidence: SupplierEvidence::Unindexed { package: None },
    }]);
    assert!(Resolver::new(&db)
        .resolve_at(file, offset)
        .into_definitions()
        .is_empty());
    assert_eq!(type_at(&db, file, "f\n"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "p::f"), shown("Unknown"));
    assert_eq!(
        packages[0].supplying_route(&db, "f", NamespaceVisibility::Exported),
        Some(packages)
    );
}

#[test]
fn a_namespace_fallback_beside_a_write_keeps_one_supplier_through_a_relay() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    let donor = ("p", "export(f)", Some("if (flag) f <- function(y) y"), "");
    let (mut db, _dir, packages) = library_db(&[relay, donor]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(relay)\nf\nrelay::f\np:::f")])[0];
    check_readers(
        &db,
        file,
        "f\nrelay",
        "function(y) | Unknown",
        &packages[1..],
        Some("p"),
    );
    assert_eq!(
        type_at(&db, file, "relay::f"),
        shown("function(y) | Unknown")
    );
    assert_eq!(type_at(&db, file, "p:::f"), shown("function(y)"));
    assert_eq!(
        packages[0].supplying_route(&db, "f", NamespaceVisibility::Exported),
        Some(packages)
    );
}

#[test]
fn unread_data_can_mask_a_reexport_without_changing_its_supplier() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    let (mut db, _dir, packages) = library_db(&[relay, P]);
    packages[0].set_has_lazy_data_index(&mut db).to(true);
    let file = workspace_scripts(&mut db, &[("main.R", "library(relay)\nf\nrelay::f")])[0];
    check_readers(
        &db,
        file,
        "f\n",
        "function() | Unknown",
        &packages[1..],
        Some("p"),
    );
    assert_eq!(type_at(&db, file, "relay::f"), shown("function()"));
    packages[0].set_lazy_data(&mut db, vec![]);
    assert_eq!(type_at(&db, file, "f\n"), shown("function()"));
}

#[test]
fn test_conditional_package_write_keeps_the_reexport() {
    let front = (
        "front",
        "export(f)\nimportFrom(p, f)",
        Some("if (flag) f <- function(y) y"),
        "",
    );
    for (libraries, expected) in [
        (vec![front, P], "function(y) | function()"),
        (vec![front], "function(y) | Unknown"),
    ] {
        let (mut db, _dir, packages) = library_db(&libraries);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(front)\nf\nfront::f\nfront:::f",
        )])[0];
        check_readers(&db, file, "f\nfront::f", expected, &packages, None);
        let offset = last(&db, file, "f\nfront::f");
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(report.paths[0].suppliers, [TypedSupplier {
            declared_by: None,
            outcome: SupplierOutcome::EndsPath,
            value: SemanticModel::new(&db, file).type_at(offset).unwrap(),
            evidence: SupplierEvidence::MixedReexport {
                definitions: Resolver::new(&db)
                    .resolve_at(file, offset)
                    .into_definitions()
            },
        }]);
        assert_eq!(type_at(&db, file, "front::f"), shown(expected));
        assert_eq!(type_at(&db, file, "front:::f"), shown("function(y)"));
    }
}

#[test]
fn test_explicit_import_from_an_absent_non_base_package() {
    let (mut db, _dir, _) = library_db(&[]);
    let file = workspace_package(
        &mut db,
        "importFrom(rlang, current_env)",
        "reader <- function() current_env",
    );
    assert_eq!(
        type_at(&db, file, "current_env"),
        shown("function() -> Environment(.(parent.frame()))")
    );
}

#[test]
fn test_last_attach_wins() {
    let other = ("other", "export(f)", Some("f <- function(x) x"), "");
    assert_eq!(
        script_type(&[P, other], "library(p)\nlibrary(other)\nf", "f"),
        shown("function(x)")
    );
}

#[test]
fn test_attached_function_prefers_the_non_base_stub() {
    let (mut db, _dir, _) = library_db(&[(
        "rlang",
        "export(current_env)",
        Some("current_env <- function(x) x"),
        "",
    )]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(rlang)\ncurrent_env")])[0];
    let Some(Type::Function(function)) =
        SemanticModel::new(&db, file).type_at(last(&db, file, "current_env"))
    else {
        panic!("Missing attached current_env")
    };
    assert_eq!(Some(function.file(&db)), stub_file(&db, "rlang"));
}

#[test]
fn named_import_without_targets_still_names_the_donor() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    let base = ("base", "", Some("f <- function(x) x"), "");
    for donor in [
        None,
        Some(("p", "exportPattern('.')", Some(""), "")),
        Some(("p", "if (unix) export(f)", None, "")),
        Some(("p", "", Some("f <- function(private) private"), "")),
    ] {
        let mut libraries = vec![relay, base];
        libraries.extend(donor);
        let (mut db, _dir, packages) = library_db(&libraries);
        for (import, through_relay) in [("importFrom(p, f)", false), ("importFrom(relay, f)", true)]
        {
            let file = workspace_package(&mut db, import, "g <- function() f");
            check_readers(&db, file, "f", "Unknown", &[], Some("p"));
            let Some(report) = Resolver::new(&db).suppliers_at(file, last(&db, file, "f")) else {
                panic!("Missing supplier report")
            };
            let expected = if donor.is_none() {
                SupplierEvidence::UnknownPackage {
                    name: String::from("p"),
                }
            } else {
                let route = if through_relay {
                    vec![packages[0], packages[2]]
                } else {
                    vec![packages[2]]
                };
                SupplierEvidence::Exported { route }
            };
            assert_eq!(report.paths[0].suppliers, [TypedSupplier {
                declared_by: None,
                outcome: SupplierOutcome::EndsPath,
                value: Type::Unknown,
                evidence: expected,
            }]);
        }
    }
}

#[test]
fn direct_and_reexported_named_imports_require_the_same_conditional_directive() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    let donor = (
        "p",
        "if (unix) export(f)",
        Some("if (flag) f <- function(y) y"),
        "",
    );
    let (mut db, _dir, packages) = library_db(&[donor, relay]);
    for import in ["importFrom(p, f)", "importFrom(relay, f)"] {
        let file = workspace_package(
            &mut db,
            import,
            "g <- function() f\np::f\nrelay::f\nrelay:::f",
        );
        check_readers(
            &db,
            file,
            "f\np::f",
            "function(y) | Unknown",
            &packages[..1],
            Some("p"),
        );
        assert_eq!(
            type_at(&db, file, "relay::f"),
            shown("function(y) | Unknown")
        );
        assert_eq!(type_at(&db, file, "p::f"), shown("function(y) | Unknown"));
        let (_, resolution) = file.resolve_qualified_name(
            &db,
            Name::new(&db, "p"),
            Name::new(&db, "f"),
            NamespaceVisibility::Exported,
        );
        assert_eq!(
            resolution.sites(&db).definitions(),
            Resolver::new(&db)
                .resolve_at(file, last(&db, file, "f\np::f"))
                .into_definitions()
        );
        assert_eq!(type_at(&db, file, "relay:::f"), shown("Unknown"));
    }
}

#[test]
fn skipped_package_can_change_the_result_of_a_base_call() {
    let base = (
        "base",
        "",
        Some("stop <- function(...) NULL\nc <- function(...) NULL"),
        "",
    );
    for (namespace, source) in [
        (
            "if (unix) export(stop, c)",
            Some("stop <- c <- function(...) 1"),
        ),
        ("if (unix) export(stop, c)", None),
        ("exportPattern('.')", None),
        (
            "exportPattern('.')",
            Some("if (flag) stop <- c <- function(...) 1"),
        ),
    ] {
        let front = ("front", namespace, source, "");
        let (mut db, _dir, _) = library_db(&[front, base]);
        let file = workspace_scripts(&mut db, &[("main.R", "library(front)\nc(1)\nstop()")])[0];
        assert_eq!(type_at(&db, file, "()"), shown("Unknown"));
        assert_eq!(type_at(&db, file, "(1)"), shown("Unknown | 1"));
    }
}

#[test]
fn unindexed_base_is_not_a_competitor_to_its_own_fallback() {
    let (mut db, _dir, _) = library_db(&[("base", "", None, "")]);
    let file = workspace_scripts(&mut db, &[("main.R", "c(1)\nstop()")])[0];
    assert_eq!(type_at(&db, file, "()"), shown("Never"));
    assert_eq!(type_at(&db, file, "(1)"), shown("1"));
}

#[test]
fn a_conditional_directive_can_export_a_fallback_beside_a_pattern() {
    let relay = ("relay", "export(f)\nimportFrom(p, f)", None, "");
    let donor = (
        "p",
        "exportPattern('.')\nif (unix) export(f)",
        Some("if (flag) f <- function(y) y"),
        "",
    );
    let (mut db, _dir, _) = library_db(&[donor, relay, Q]);
    let files = workspace_scripts(&mut db, &[
        ("alone.R", "library(p)\nf\np::f"),
        ("behind.R", "library(q)\nlibrary(p)\nf"),
    ]);
    assert_eq!(
        checked_type_at(&db, files[0], "f\np::f"),
        type_at(&db, files[0], "p::f")
    );
    assert_eq!(
        checked_type_at(&db, files[1], "f"),
        shown("function(y) | Unknown | function()")
    );
    let file = workspace_package(
        &mut db,
        "importFrom(p, f)",
        "g <- function() f\np::f\nrelay::f",
    );
    for needle in ["f\np::f", "p::f", "relay::f"] {
        assert_eq!(type_at(&db, file, needle), shown("function(y) | Unknown"));
    }
}

#[test]
fn a_dataset_alone_cannot_shadow_a_call_on_a_possible_attach() {
    let base = ("base", "", Some("stop <- function(...) NULL"), "");
    let (mut db, _dir, packages) = library_db(&[("front", "export(other)", None, ""), base]);
    packages[0].set_has_lazy_data_index(&mut db).to(true);
    let file = workspace_scripts(&mut db, &[("main.R", "if (flag) library(front)\nstop()")])[0];
    assert_eq!(type_at(&db, file, "()"), shown("Never"));
    packages[0].set_lazy_data(&mut db, vec![String::from("stop")]);
    assert_eq!(type_at(&db, file, "()"), shown("Never"));
}

#[test]
fn possible_attaches_treat_fetched_pattern_misses_conservatively() {
    let base = ("base", "", Some("stop <- function(...) NULL"), "");
    for pattern in ["exportPattern('.')", "exportPattern('^foo')"] {
        let front = ("front", pattern, Some("foo <- function() 1"), "");
        let (mut db, _dir, _) = library_db(&[front, STATS, base]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "if (flag) library(front)\nfilter\nstop()",
        )])[0];
        assert_eq!(
            checked_type_at(&db, file, "filter"),
            shown("Unknown | function(x)")
        );
        assert_eq!(type_at(&db, file, "()"), shown("Unknown"));
    }
}

#[test]
fn a_conditional_pattern_can_export_a_fetched_stop() {
    let front = ("front", r#"if (unix) exportPattern("^[^\\.]")"#, None, "");
    let base = ("base", "", Some("stop <- function(...) NULL"), "");
    let (mut db, dir, packages) = library_db(&[front, base]);
    let Some(path) = FilePath::from_path_buf(dir.path().join("front/R/stop.R")) else {
        panic!("Invalid package file path")
    };
    let stop = File::new(
        &db,
        path,
        FileRevision::zero(),
        Some(String::from(r#"stop <- function(...) "front""#)),
        Some(packages[0]),
    );
    packages[0].set_source_files(&mut db, vec![stop]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(front)\nstop(\"x\")",
    )])[0];
    assert_eq!(type_at(&db, file, "(\"x\")"), shown("Unknown"));
}

#[test]
fn an_uncertain_mixed_reexport_can_shadow_a_base_call() {
    let donor = ("donor", "export(c)", Some("c <- function(...) 2"), "");
    let wrapper = (
        "wrapper",
        "importFrom(donor, c)\nexport(c)",
        Some("if (flag) c <- function(...) 1"),
        "",
    );
    let base = ("base", "", Some("c <- function(...) NULL"), "");
    let (mut db, _dir, _) = library_db(&[wrapper, donor, base]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "run <- function() { library(wrapper); source('helper.R') }",
        ),
        ("helper.R", "c(1)"),
    ]);
    let file = files[1];
    assert_eq!(
        file.untyped_supplying_package_at(&db, last(&db, file, "c"))
            .as_deref(),
        Some("base")
    );
    assert_eq!(type_at(&db, file, "(1)"), shown("1 | Unknown"));
}

#[test]
fn a_dataset_masks_a_declared_export_even_when_the_callee_skips_the_dataset() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "rlang",
            "export(current_env)",
            Some("current_env <- function(x) x"),
            "",
        ),
        (
            "older",
            "export(current_env)",
            Some("current_env <- function(old) old"),
            "",
        ),
    ]);
    packages[0].set_lazy_data(&mut db, vec![String::from("current_env")]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(older); library(rlang); current_env; current_env()",
    )])[0];
    check_readers(&db, file, "current_env;", "Unknown", &[], Some("rlang"));
    let offset = last(&db, file, "current_env;");
    let resolver = Resolver::new(&db);
    let Some(report) = resolver.suppliers_at(file, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.paths[0].suppliers[0].declared_by, None);
    assert_eq!(
        resolver.resolve_at(file, offset).resolution().without_site,
        Some(NoSite::LazyData(packages[0]))
    );
    assert_eq!(
        checked_type_at(&db, file, "current_env()"),
        shown("function(old)")
    );
    let call = last(&db, file, "current_env()");
    let report = resolver.suppliers_at(file, call).unwrap();
    assert_eq!(
        file.untyped_supplying_package_at(&db, call).as_deref(),
        Some("older")
    );
    assert_eq!(
        report.paths[0].suppliers[0].evidence,
        SupplierEvidence::LazyData {
            package: packages[0],
            binds: false
        }
    );
    let definitions = resolver.resolve_at(file, call).into_definitions();
    assert_eq!(
        definitions
            .iter()
            .map(|definition| definition.file(&db))
            .collect::<Vec<_>>(),
        packages[1].source_files(&db)
    );
}

#[test]
fn a_dataset_hides_later_value_definitions_but_not_functions() {
    let (mut db, _dir, packages) = library_db(&[
        ("ggplot2", "", None, ""),
        (
            "other",
            "export(mpg)",
            Some("mpg <- function(later) later"),
            "",
        ),
    ]);
    packages[0].set_lazy_data(&mut db, vec![String::from("mpg")]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(other)\nlibrary(ggplot2)\nmpg\nmpg()",
    )])[0];
    assert_eq!(
        Resolver::new(&db)
            .resolve_at(file, last(&db, file, "mpg\n"))
            .into_definitions(),
        []
    );
    assert_eq!(type_at(&db, file, "mpg\n"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "mpg()"), shown("function(later)"));
    let definitions = Resolver::new(&db)
        .resolve_at(file, last(&db, file, "mpg()"))
        .into_definitions();
    assert_eq!(
        definitions
            .iter()
            .map(|def| def.file(&db))
            .collect::<Vec<_>>(),
        packages[1].source_files(&db)
    );
}

#[test]
fn a_conditional_attach_contributes_unknown_to_a_lazy_callee() {
    let mask = ("maskc", "export(c)", Some("c <- function(mask) mask"), "");
    let (mut db, _dir, packages) = library_db(&[mask]);
    let files = workspace_scripts(&mut db, &[
        (
            "outside.R",
            "if (flag) library(maskc); f <- function() c(1)",
        ),
        (
            "inside.R",
            "if (flag) { library(maskc); f <- function() c(1) }",
        ),
        (
            "local.R",
            "if (flag) library(maskc); f <- function() { c <- function(x) x; c(1) }",
        ),
        ("eager.R", r#"if (flag) library(maskc); "c"(1)"#),
    ]);
    let base = "function(..., recursive = FALSE, use.names = TRUE)";
    assert_eq!(
        type_at(&db, files[0], "c(1)"),
        shown(&format!("Unknown | {base}"))
    );
    assert_eq!(type_at(&db, files[1], "c(1)"), shown("function(mask)"));
    assert_eq!(type_at(&db, files[2], "c(1)"), shown("function(x)"));
    assert_eq!(
        type_at(&db, files[3], r#""c""#),
        shown(&format!("function(mask) | {base}"))
    );
    packages[0].set_lazy_data(&mut db, vec![String::from("c")]);
    assert_eq!(type_at(&db, files[0], "c(1)"), shown(base));
}

#[test]
fn a_sourced_callee_skips_the_shared_frame_before_the_callers_attaches() {
    let front = ("front", "export(f)", Some("f <- function(attached) 0"), "");
    let (mut db, _dir, _) = library_db(&[front]);
    for (main, helper, expected) in [
        (
            "library(front); f <- function(old) 0; source('helper.R')",
            "f <- 1; f(1)",
            "function(attached)",
        ),
        (
            "library(front); source('helper.R')",
            "f <- 1; h <- function() f(1)",
            "function(attached)",
        ),
        (
            "library(front); source('helper.R'); f <- 1",
            "f <- function(own) 0; h <- function() f(1)",
            "function(own) | function(attached)",
        ),
        (
            "library(front); source('helper.R'); f <- function(later) 0",
            "f <- 1; h <- function() f(1)",
            "function(later) | function(attached)",
        ),
    ] {
        let files = workspace_scripts(&mut db, &[("main.R", main), ("helper.R", helper)]);
        assert_eq!(type_at(&db, files[1], "f(1)"), shown(expected));
    }
}

#[test]
fn a_sourced_body_sees_the_callers_parent_frames() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source('helper.R'); shinyApp(ui, server)"),
        ("helper.R", "f <- 1; h <- function() f(2)"),
        ("R/a.R", "f <- function(old) 0"),
        ("R/b.R", "f <- 2"),
        ("global.R", "f <- function(parent) 0"),
    ]);
    assert_eq!(type_at(&db, files[1], "f(2)"), shown("function(parent)"));
}

#[test]
fn a_dataset_over_a_reexport_cannot_make_a_returning_call_never() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "safe",
            "export(stop)",
            Some("stop <- function(...) 'safe'"),
            "",
        ),
        ("pkg", "importFrom(base, stop)\nexport(stop)", Some(""), ""),
        ("base", "", Some("stop <- function(...) NULL"), ""),
    ]);
    packages[1].set_lazy_data(&mut db, vec![String::from("stop")]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(safe); library(pkg); stop('hi')",
    )])[0];
    let offset = last(&db, file, "stop");
    assert_eq!(type_at(&db, file, "('hi')"), shown("Unknown"));
    assert_eq!(checked_type_at(&db, file, "stop"), shown("function(...)"));
    assert_eq!(
        Resolver::new(&db)
            .resolve_at(file, offset)
            .into_definitions()
            .iter()
            .map(|def| def.file(&db))
            .collect::<Vec<_>>(),
        packages[0].source_files(&db)
    );
    assert_eq!(
        file.untyped_supplying_package_at(&db, offset),
        shown("safe")
    );
}

#[test]
fn unread_data_over_a_definite_callee_stops_with_uncertainty() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "front",
            "export(filter)",
            Some("filter <- function(y) y"),
            "",
        ),
        STATS,
    ]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(front); filter()")])[0];
    packages[0].set_has_lazy_data_index(&mut db).to(true);
    assert_eq!(
        checked_type_at(&db, file, "filter"),
        shown("function(y) | Unknown")
    );
    packages[0].set_lazy_data(&mut db, vec![]);
    assert_eq!(checked_type_at(&db, file, "filter"), shown("function(y)"));
    packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
    assert_eq!(checked_type_at(&db, file, "filter"), shown("function(x)"));
}

#[test]
fn a_parent_frame_does_not_restore_an_overwritten_grandparent() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("gp.R", "f <- function(old) 0; source('app.R')"),
        ("app.R", "f <- 1; source('h.R'); shinyApp(ui, server)"),
        ("global.R", "# empty"),
        ("h.R", "f(1)"),
    ]);
    assert_eq!(type_at(&db, files[3], "f(1)"), shown("Unknown"));
}

#[test]
fn two_grandparents_share_the_overwritten_frame() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source('p.R'); shinyApp(ui, server)"),
        ("global.R", "# empty"),
        ("script.R", "f <- function(old) 0; source('p.R')"),
        ("p.R", "f <- 1; source('h.R')"),
        ("h.R", "f(1)"),
    ]);
    assert_eq!(type_at(&db, files[4], "f(1)"), shown("Unknown"));
}

#[test]
fn each_sourcing_call_replays_the_covered_prefix() {
    let (mut db, _dir, _) = library_db(&[
        ("p1", "export(f)", Some("f <- function(one) 1"), ""),
        ("p2", "export(f)", Some("f <- function(two) 2"), ""),
    ]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "library(p1); source('h.R'); library(p2); source('h.R')",
        ),
        ("h.R", "f <- 1; f(1)"),
    ]);
    assert_eq!(
        type_at(&db, files[1], "f(1)"),
        shown("function(one) | function(two)")
    );
    assert_eq!(value_steps_at(&db, files[1], "f(1)"), [
        "own chain",
        "top level: definite",
        "base stub: undefined",
        "chain from main.R",
        "top level: definite",
        "package p1: definite",
        "chain from main.R",
        "top level: definite",
        "package p2: definite",
    ]);
}

const MASK_STOP: Library = (
    "maskstop",
    "export(stop)",
    Some("stop <- function(mask) mask"),
    "",
);
const MAYBE_STOP: &str = "Unknown | (function(..., call. = TRUE, domain = NULL) -> Never)";

#[test]
fn a_conditional_reexport_can_mask_a_nonreturning_call() {
    let wrapper = (
        "wrapper",
        "importFrom(maskstop, stop)\nif (unix) export(stop)",
        None,
        "",
    );
    let (mut db, _dir, _) = library_db(&[MASK_STOP, wrapper]);
    let file = workspace_scripts(&mut db, &[("main.R", "library(wrapper); stop('x')")])[0];
    assert_eq!(
        type_at(&db, file, "stop('x')"),
        shown("Unknown | (function(..., call. = TRUE, domain = NULL) -> Never)")
    );
    assert_eq!(type_at(&db, file, "('x')"), shown("Unknown"));
}

#[test]
fn a_conditional_attach_of_an_uninstalled_package_can_mask_a_callee() {
    let (mut db, _dir, _) = library_db(&[]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(absent); stop('x')",
    )])[0];
    assert_eq!(type_at(&db, file, "('x')"), shown("Unknown"));
}

#[test]
fn conditional_attach_in_a_lazy_body_can_mask_a_callee() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP]);
    for code in [
        "f <- function() { if (flag) library(maskstop); stop('hi') }",
        "f <- function() { if (flag) library(maskstop); function() stop('hi') }",
    ] {
        let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
        assert_eq!(type_at(&db, file, "stop("), shown(MAYBE_STOP));
        assert_eq!(type_at(&db, file, "('hi')"), shown("Unknown"));
    }
}

#[test]
fn a_deferred_alias_keeps_the_conditional_attach_uncertainty() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(maskstop); f <- function() { g <- stop; g('hi') }",
    )])[0];
    assert_eq!(type_at(&db, file, "g('hi')"), shown(MAYBE_STOP));
    assert_eq!(type_at(&db, file, "('hi')"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "stop;"), shown(MAYBE_STOP));
}

#[test]
fn a_conditional_repeat_of_a_dependency_cannot_mask_again() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP, ("wrapper", "", Some(""), "maskstop")]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(wrapper); if (flag) library(maskstop); function() stop('hi')",
    )])[0];
    assert_eq!(type_at(&db, file, "stop("), shown("function(mask)"));
}

/// The two packages define visibly different functions. Each row gives the
/// type, goto targets, untyped supplier and ordered typed evidence for a
/// value and a call head. A skipped dataset is evidence, not a binding.
#[test]
fn attached_dataset_matrix() {
    let stats: &[usize] = &[1];
    let front: &[usize] = &[0];
    let both: &[usize] = &[0, 1];
    let stats_step = ("stats", SupplierOutcome::EndsPath);
    let later = ("function(x)", stats, Some("stats"), &[stats_step][..]);
    let skipped = (
        later.0,
        stats,
        later.2,
        &[("data", SupplierOutcome::NonBinding), stats_step][..],
    );
    let data = (
        "Unknown",
        &[][..],
        Some("front"),
        &[("data", SupplierOutcome::EndsPath)][..],
    );
    let possible_data = (
        "Unknown | function(x)",
        stats,
        None,
        &[("data", SupplierOutcome::Possible), stats_step][..],
    );
    let unread = (
        possible_data.0,
        stats,
        None,
        &[("gap", SupplierOutcome::Possible), stats_step][..],
    );
    let export = (
        "function(y) | Unknown",
        front,
        Some("front"),
        &[("front", SupplierOutcome::EndsPath)][..],
    );
    let possible_export = (
        "function(y) | Unknown | function(x)",
        both,
        None,
        &[("front", SupplierOutcome::Possible), stats_step][..],
    );
    let conditional = (possible_export.0, both, Some("stats"), possible_export.3);
    for (known, namespace, certain, possible) in [
        (true, "", [data, skipped], [possible_data, skipped]),
        (true, "export(filter)", [data, skipped], [
            possible_data,
            skipped,
        ]),
        (
            false,
            "",
            [(unread.0, stats, Some("stats"), unread.3), later],
            [unread, later],
        ),
        (false, "export(filter)", [export; 2], [possible_export; 2]),
        (
            false,
            "if (unix) export(filter)",
            [conditional; 2],
            [possible_export; 2],
        ),
    ] {
        let (mut db, _dir, packages) = library_db(&[
            ("front", namespace, Some("filter <- function(y) y"), ""),
            STATS,
        ]);
        packages[0].set_has_lazy_data_index(&mut db).to(true);
        if known {
            packages[0].set_lazy_data(&mut db, vec![String::from("filter")]);
        }
        for (prefix, expected) in [("", certain), ("if (flag) ", possible)] {
            let code = format!("{prefix}library(front)\nfilter\nfilter()");
            let file = workspace_scripts(&mut db, &[("main.R", &code)])[0];
            for (needle, (ty, targets, supplier, expected_steps)) in
                ["filter\n", "filter()"].into_iter().zip(expected)
            {
                let targets = targets
                    .iter()
                    .map(|&index| packages[index])
                    .collect::<Vec<_>>();
                let suppliers = checked_suppliers(&db, file, needle, ty, &targets, supplier);
                let steps = suppliers
                    .iter()
                    .map(|step| {
                        let label = match &step.evidence {
                            SupplierEvidence::LazyData { package, binds } => {
                                assert_eq!(*package, packages[0]);
                                assert_eq!(*binds, needle == "filter\n");
                                "data"
                            },
                            SupplierEvidence::UnidentifiedEnvironment => "gap",
                            SupplierEvidence::Definitions { route, .. } => {
                                assert_eq!(route.len(), 1);
                                route[0].name(&db).as_str()
                            },
                            other => panic!("Unexpected supplier: {other:?}"),
                        };
                        (label, step.outcome)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(steps, expected_steps);
            }
        }
    }
}

#[test]
fn repeated_heads_respect_attach_visibility_and_local_writes() {
    for (code, second) in [
        ("filter(1); library(front); filter(2)", "function(y)"),
        (
            "function() { filter(1); library(front); filter(2) }",
            "function(y)",
        ),
        // Both calls follow the attach in source order but lie outside its
        // arm. Only the eager candidates distinguish them.
        (
            "if (flag) library(front) else filter(1); filter(2)",
            "function(y) | function(x)",
        ),
    ] {
        let (mut db, _dir, _) = library_db(&[
            (
                "front",
                "export(filter)",
                Some("filter <- function(y) y"),
                "",
            ),
            STATS,
        ]);
        let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
        assert_eq!(type_at(&db, file, "filter(1)"), shown("function(x)"));
        assert_eq!(type_at(&db, file, "filter(2)"), shown(second));
    }
    for code in [
        "f(1); f <- function(x) x; f(2)",
        "function() { f(1); f <- function(x) x; f(2) }",
    ] {
        let mut db = OakDatabase::new();
        let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
        assert_eq!(type_at(&db, file, "f(1)"), shown("Unknown"));
        assert_eq!(type_at(&db, file, "f(2)"), shown("function(x)"));
    }
}

const BASE_STOP: &str = "function(..., call. = TRUE, domain = NULL) -> Never";
const SOURCED_STOP: &str = "(function(..., call. = TRUE, domain = NULL) -> Never) | Unknown";

#[test]
fn a_sourcing_files_conditional_attach_reaches_heads_and_values() {
    for target in ["h.R", "mid.R"] {
        let (mut db, _dir, _) = library_db(&[MASK_STOP]);
        let main = format!("if (flag) library(maskstop); source('{target}')");
        let mut scripts = vec![
            ("main.R", main.as_str()),
            (
                "h.R",
                "stop('a'); stop; g <- function() { stop('hi'); stop }",
            ),
        ];
        if target == "mid.R" {
            scripts.push(("mid.R", "source('h.R')"));
        }
        let helper = workspace_scripts(&mut db, &scripts)[1];
        for needle in ["stop('a')", "stop;", "stop('hi')", "stop }"] {
            assert_eq!(type_at(&db, helper, needle), shown(SOURCED_STOP));
        }
        assert_eq!(type_at(&db, helper, "('a')"), shown("Unknown"));
        assert_eq!(type_at(&db, helper, "('hi')"), shown("Unknown"));
    }
}

#[test]
fn a_possible_attach_belongs_to_the_call_that_can_see_it() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "source('h.R'); if (flag) library(maskstop); source('h.R')",
        ),
        ("h.R", "stop('hi')"),
    ]);
    check_attach(
        &db,
        files[1],
        "stop(",
        SOURCED_STOP,
        &["maskstop.R"],
        &[&["base"], &["base"], &["maskstop?", "base"]],
        true,
    );
    assert_eq!(steps_at(&db, files[1], "stop("), [
        "own chain",
        "top level: undefined",
        "base stub: definite",
        "chain from main.R",
        "top level: undefined",
        "sourcing main.R: undefined",
        "base stub: definite",
        "chain from main.R",
        "top level: undefined",
        "sourcing main.R: undefined",
        "opaque attach: possible",
        "base stub: definite",
    ]);
}

#[test]
fn only_deferred_reads_see_a_conditional_attach_after_source() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "source('h.R'); if (flag) library(maskstop)"),
        ("h.R", "stop('a'); g <- function() stop('hi')"),
    ]);
    assert_eq!(type_at(&db, files[1], "stop('a')"), shown(BASE_STOP));
    assert_eq!(type_at(&db, files[1], "stop('hi')"), shown(SOURCED_STOP));
    assert_eq!(type_at(&db, files[1], "('a')"), shown("Never"));
    assert_eq!(type_at(&db, files[1], "('hi')"), shown("Unknown"));
}

#[test]
fn a_possible_source_attach_respects_the_name_and_use_kind() {
    let (mut db, _dir, packages) = library_db(&[MASK_STOP]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "if (flag) library(maskstop); source('h.R')"),
        ("h.R", "stop; stop('hi'); c(1)"),
    ]);
    assert_eq!(type_at(&db, files[1], "stop('hi')"), shown(SOURCED_STOP));
    assert_eq!(
        type_at(&db, files[1], "c(1)"),
        shown("function(..., recursive = FALSE, use.names = TRUE)")
    );
    assert_eq!(type_at(&db, files[1], "('hi')"), shown("Unknown"));
    assert_eq!(type_at(&db, files[1], "(1)"), shown("1"));
    packages[0].set_lazy_data(&mut db, vec![String::from("stop")]);
    assert_eq!(type_at(&db, files[1], "stop('hi')"), shown(BASE_STOP));
    assert_eq!(type_at(&db, files[1], "stop;"), shown(SOURCED_STOP));
    assert_eq!(type_at(&db, files[1], "('hi')"), shown("Never"));
}

#[test]
fn a_shared_grandparent_precedes_the_loader_parent() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("gp.R", "f <- function(old) 0; source('app.R')"),
        (
            "app.R",
            "if (flag) f <- 1; source('h.R'); shinyApp(ui, server)",
        ),
        ("global.R", "f <- function(g) 0"),
        ("h.R", "g <- function() { f(1); f }"),
    ]);
    assert_eq!(
        type_at(&db, files[3], "f(1)"),
        shown("function(old) | function(g)")
    );
    assert_eq!(
        checked_type_at(&db, files[3], "f }"),
        shown("1 | function(old)")
    );
    assert_eq!(value_steps_at(&db, files[3], "f(1)"), [
        "lexical: undefined",
        "own chain",
        "base stub: undefined",
        "chain from app.R",
        "sourcing app.R: possible",
        "file gp.R: definite",
        "file global.R: definite",
    ]);
}

#[test]
fn merged_shared_grandparents_precede_the_loader_parent() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source('p.R'); shinyApp(ui, server)"),
        ("global.R", "f <- function(g) 0"),
        ("script.R", "f <- function(old) 0; source('p.R')"),
        ("p.R", "if (flag) f <- 1; source('h.R')"),
        ("h.R", "g <- function() { f(1); f }"),
    ]);
    assert_eq!(
        type_at(&db, files[4], "f(1)"),
        shown("function(old) | function(g)")
    );
    assert_eq!(
        checked_type_at(&db, files[4], "f }"),
        shown("1 | function(old) | function(g)")
    );
}

/// Compare coverage on every step, then the type, target files and supplier
/// routes on every path. `?` marks evidence that leaves the path open.
fn check_attach(
    db: &OakDatabase,
    file: File,
    needle: &str,
    ty: &str,
    targets: &[&str],
    paths: &[&[&str]],
    uncertain: bool,
) {
    assert_eq!(checked_type_at(db, file, needle), shown(ty));
    let offset = last(db, file, needle);
    let files = Resolver::new(db)
        .resolve_at(file, offset)
        .into_definitions()
        .into_iter()
        .map(|definition| {
            definition
                .file(db)
                .path(db)
                .file_name()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(files, targets);
    let Some(report) = Resolver::new(db).suppliers_at(file, offset) else {
        panic!("Missing report")
    };
    assert_eq!(report.uncertain_attach, uncertain);
    assert!(file.name_may_be_in_scope(db, offset));
    if uncertain {
        assert_eq!(
            file.untyped_supplying_package_at(db, offset).as_deref(),
            None
        );
    }
    let routes = report
        .paths
        .iter()
        .map(|path| {
            path.suppliers
                .iter()
                .map(|supplier| {
                    let mut label = match &supplier.evidence {
                        SupplierEvidence::Definitions { route, .. } if route.is_empty() => {
                            String::from("local")
                        },
                        SupplierEvidence::Definitions { route, .. } |
                        SupplierEvidence::Exported { route } => {
                            let mut label = route
                                .iter()
                                .map(|package| package.name(db).as_str())
                                .collect::<Vec<_>>()
                                .join(">");
                            if matches!(supplier.evidence, SupplierEvidence::Exported { .. }) {
                                label.push_str(" (no site)");
                            }
                            label
                        },
                        SupplierEvidence::LazyData {
                            package,
                            binds: false,
                        } => format!("data {}", package.name(db)),
                        SupplierEvidence::Unindexed { package: None } => String::from("unindexed"),
                        SupplierEvidence::UnidentifiedEnvironment => String::from("gap"),
                        SupplierEvidence::UnknownPackage { name } => name.clone(),
                        other => panic!("Unexpected supplier: {other:?}"),
                    };
                    if supplier.outcome != SupplierOutcome::EndsPath {
                        label.push('?');
                    }
                    label
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(routes, paths);
}

const MASK: Library = ("mask", "export(f)", Some("f <- function(mask) mask"), "");
const FRONT: Library = ("front", "export(f)", Some("f <- function(front) front"), "");

#[test]
fn a_possible_attach_competes_with_a_conditional_local() {
    for (workspace, source) in [(false, MASK.2), (false, None), (true, MASK.2)] {
        let (mut db, _dir, packages) = library_db(&[("mask", "export(f)", source, "")]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "if (flag) library(mask); run <- function() { if (p) f <- function() 1; f() }",
        )])[0];
        if workspace {
            let scripts = db.workspace_roots().roots(&db)[0];
            let root = db.library_roots().roots(&db)[0];
            db.library_roots().set_roots(&mut db).to(vec![]);
            db.default_environment()
                .set_status(&mut db)
                .to(EnvironmentStatus::Resolved(vec![]));
            root.set_kind(&mut db).to(RootKind::Workspace);
            db.workspace_roots()
                .set_roots(&mut db)
                .to(vec![scripts, root]);
        }
        assert_eq!(packages[0].is_installed(&db), !workspace);
        let (targets, mask): (&[&str], _) = match source {
            Some(_) => (&["main.R", "mask.R"], "mask?"),
            None => (&["main.R"], "mask (no site)?"),
        };
        check_attach(
            &db,
            file,
            "f()",
            "function() | Unknown",
            targets,
            &[&["local?", mask, "unindexed?"]],
            true,
        );
    }
}

#[test]
fn possible_attaches_from_the_use_and_both_callers_all_reach_it() {
    let (mut db, _dir, _) = library_db(&[MASK, P, Q]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "if (flag) library(q); source('mid.R')"),
        ("mid.R", "if (flag) library(p); source('h.R')"),
        ("h.R", "if (flag) library(mask); run <- function() f()"),
    ]);
    check_attach(
        &db,
        files[2],
        "f()",
        "Unknown",
        &["mask.R", "p.R", "q.R"],
        &[&["mask?", "unindexed?"], &[
            "mask?",
            "p?",
            "q?",
            "unindexed?",
        ]],
        true,
    );
}

#[test]
fn a_deferred_replay_keeps_distinct_suppliers_but_cannot_mask_an_import() {
    let (mut db, _dir, _) = library_db(&[MASK, P, FRONT]);
    let code = "library(front); if (a) library(mask); if (b) library(p); if (c) library(mask); run <- function() f()";
    let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
    check_attach(
        &db,
        file,
        "f()",
        "Unknown | function(front)",
        &["mask.R", "p.R", "front.R"],
        &[&["mask?", "p?", "front"]],
        true,
    );
    let file = workspace_package(&mut db, "importFrom(front, f)", code);
    check_attach(
        &db,
        file,
        "f()",
        "function(front)",
        &["front.R"],
        &[&["front"]],
        false,
    );
}

#[test]
fn unread_dependencies_keep_the_known_donor_and_the_unread_remainder() {
    let wrapper = ("wrapper", "", None, "relay, absent");
    let relay = ("relay", "export(f)\nimportFrom(mask, f)", None, "");
    let (mut db, _dir, packages) = library_db(&[wrapper, relay, MASK, FRONT]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(front); if (flag) library(wrapper); run <- function() f()",
    )])[0];
    check_attach(
        &db,
        file,
        "f()",
        "Unknown | function(front)",
        &["mask.R", "front.R"],
        &[&["relay>mask?", "gap?", "front"]],
        true,
    );
    assert_eq!(steps_at(&db, file, "f()"), [
        "lexical: undefined",
        "own chain",
        "opaque attach: possible",
        "attach gap: possible",
        "package front: definite"
    ]);
    let Some(report) = Resolver::new(&db).suppliers_at(file, last(&db, file, "f()")) else {
        panic!("Missing report")
    };
    assert_eq!(report.packages, packages[1..]);
}

#[test]
fn post_call_attaches_stay_behind_the_childs_own_band() {
    // Oak reads run during sourcing. At caller EOF, R uses mask if attached.
    for main in [
        "source('h.R'); if (flag) library(mask); run()",
        "source('h.R'); library(mask); run()",
        "source('h.R'); if (flag) library(mask); library(mask); run()",
        "source('h.R'); if (flag) library(mask); library(mid); library(mask); run()",
    ] {
        let (mut db, _dir, _) = library_db(&[MASK, FRONT, MID]);
        let files = workspace_scripts(&mut db, &[
            ("main.R", main),
            ("h.R", "library(front); f(1); run <- function() f()"),
        ]);
        for needle in ["f(1)", "f()"] {
            check_attach(
                &db,
                files[1],
                needle,
                "function(front)",
                &["front.R"],
                &[&["front"], &["front"]],
                false,
            );
            check_unique_supplier(&db, files[1], needle, "front");
        }
    }
}

#[test]
fn a_disputed_first_position_leaves_the_intervening_attach_reachable() {
    let (mut db, _dir, _) = library_db(&[MASK, FRONT, ("wrapper", "", None, "mask")]);
    for first in ["mask", "wrapper"] {
        let prefix = format!("if (flag) library({first}); library(front); library(mask)");
        let files = workspace_scripts(&mut db, &[
            (
                "main.R",
                &format!("{prefix}; run <- function() f(); source('h.R')"),
            ),
            ("h.R", "f(1); read <- function() f()"),
        ]);
        check_attach(
            &db,
            files[0],
            "f()",
            "function(mask) | Unknown",
            &["mask.R", "front.R"],
            &[&["mask?", "front"]],
            true,
        );
        assert_eq!(steps_at(&db, files[0], "f()"), [
            "lexical: undefined",
            "own chain",
            "possible attach mask: possible",
            "opaque import front: definite",
        ]);
        for needle in ["f(1)", "f()"] {
            check_attach(
                &db,
                files[1],
                needle,
                if needle == "f(1)" {
                    "function(mask) | function(front)"
                } else {
                    "function(mask) | Unknown"
                },
                &["mask.R", "front.R"],
                &[&["unindexed?"], &["mask?", "front"]],
                true,
            );
        }
    }
}

#[test]
fn a_dependency_already_attached_and_unreachable_attaches_do_not_compete() {
    let (mut db, _dir, _) = library_db(&[MASK, FRONT, ("wrapper", "", None, "mask")]);
    for text in [
        "if (flag) library(mask); library(front); run <- function() f()",
        "library(wrapper); library(front); if (flag) library(mask); run <- function() f()",
        "library(front); run <- function() { f(); if (flag) library(mask) }",
        "library(front); other <- function() library(mask); run <- function() f()",
    ] {
        let file = workspace_scripts(&mut db, &[("main.R", text)])[0];
        check_attach(
            &db,
            file,
            "f()",
            "function(front)",
            &["front.R"],
            &[&["front"]],
            false,
        );
        assert!(Resolver::new(&db)
            .suppliers_at(file, last(&db, file, "f()"))
            .is_some());
        assert_eq!(
            file.untyped_supplying_package_at(&db, last(&db, file, "f()"))
                .as_deref(),
            Some("front")
        );
    }
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(mask); run <- function() { f <- function(local) 1; f() }",
    )])[0];
    check_attach(
        &db,
        file,
        "f()",
        "function(local)",
        &["main.R"],
        &[&["local"]],
        false,
    );
}

const MID: Library = ("mid", "export(unrelated)", None, "");
const OTHER: Library = ("other", "export(f)", Some("f <- function(other) 1"), "");

fn check_mask_wins(db: &OakDatabase, file: File, needle: &str, paths: &[&[&str]]) {
    check_attach(
        db,
        file,
        needle,
        "function(mask)",
        &["mask.R"],
        paths,
        false,
    );
    check_unique_supplier(db, file, needle, "mask");
}

fn check_unique_supplier(db: &OakDatabase, file: File, needle: &str, package: &str) {
    assert_eq!(
        file.untyped_supplying_package_at(db, last(db, file, needle))
            .as_deref(),
        Some(package)
    );
}

#[test]
fn a_repeat_never_exposes_a_deeper_supplier() {
    for first in ["mask", "wrapper"] {
        for between in ["", "library(mid);"] {
            let (mut db, _dir, _) = library_db(&[OTHER, MID, MASK, ("wrapper", "", None, "mask")]);
            let code = format!("library(other); if (flag) library({first}); {between} library(mask); f(1); run <- function() f(2)");
            let file = workspace_scripts(&mut db, &[("main.R", &code)])[0];
            for needle in ["f(1)", "f(2)"] {
                check_mask_wins(&db, file, needle, &[&["mask"]]);
            }
        }
    }
}

#[test]
fn a_repeat_never_exposes_the_base_stub() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP, MID]);
    let code = "if (flag) library(maskstop); library(mid); library(maskstop); stop(1); run <- function() stop(2)";
    let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
    for needle in ["stop(1)", "stop(2)"] {
        check_attach(
            &db,
            file,
            needle,
            "function(mask)",
            &["maskstop.R"],
            &[&["maskstop"]],
            false,
        );
    }
}

#[test]
fn both_arms_give_one_certain_attach() {
    for prefix in ["", "library(other);"] {
        let (mut db, _dir, _) = library_db(&[OTHER, MASK]);
        let code = format!("{prefix} if (flag) {{ library(mask) }} else {{ library(mask) }}; f(1); run <- function() f(2); source('h.R')");
        let files = workspace_scripts(&mut db, &[
            ("main.R", &code),
            ("h.R", "f(1); read <- function() f(2)"),
        ]);
        for needle in ["f(1)", "f(2)"] {
            check_mask_wins(&db, files[0], needle, &[&["mask"]]);
            check_mask_wins(&db, files[1], needle, &[&["unindexed?"], &["mask"]]);
        }
    }
}

#[test]
fn an_earlier_dropped_attach_cannot_mask_a_later_winner() {
    for after in ["", "library(mask);"] {
        let (mut db, _dir, _) =
            library_db(&[MASK, FRONT, OTHER, ("wrapper", "", None, "mask, other")]);
        let code = format!(
            "if (flag) library(wrapper); library(front); {after} f(1); run <- function() f(2)"
        );
        let file = workspace_scripts(&mut db, &[("main.R", &code)])[0];
        if after.is_empty() {
            for needle in ["f(1)", "f(2)"] {
                check_attach(
                    &db,
                    file,
                    needle,
                    "function(front)",
                    &["front.R"],
                    &[&["front"]],
                    false,
                );
            }
        } else {
            for needle in ["f(1)", "f(2)"] {
                check_attach(
                    &db,
                    file,
                    needle,
                    if needle == "f(1)" {
                        "function(mask) | function(front)"
                    } else {
                        "function(mask) | Unknown"
                    },
                    &["mask.R", "front.R"],
                    &[&["mask?", "front"]],
                    true,
                );
            }
        }
    }
}

#[test]
fn earlier_and_duplicate_caller_attaches_do_not_mask_the_child() {
    for main in [
        "if (flag) library(front); source('h.R'); run()",
        "if (flag) library(mask); source('h.R'); run()",
        "source('h.R'); if (flag) library(mask); run()",
        "source('h.R'); library(mask); run()",
    ] {
        let (mut db, _dir, _) = library_db(&[MASK, FRONT]);
        let files = workspace_scripts(&mut db, &[
            ("main.R", main),
            ("h.R", "library(mask); f(1); run <- function() f(2)"),
        ]);
        for needle in ["f(1)", "f(2)"] {
            check_mask_wins(&db, files[1], needle, &[&["mask"], &["mask"]]);
        }
    }
}

#[test]
fn a_grandparents_attach_stays_behind_the_pinned_caller() {
    for calls in [1, 2] {
        let (mut db, _dir, _) = library_db(&[MASK, FRONT]);
        let mid = format!("library(mask); {}", "source('h.R');".repeat(calls));
        let files = workspace_scripts(&mut db, &[
            ("main.R", "if (flag) library(front); source('mid.R')"),
            ("mid.R", &mid),
            ("h.R", "f()"),
        ]);
        let mut paths = vec![&["unindexed?"][..]];
        paths.extend(vec![&["mask"][..]; calls]);
        check_mask_wins(&db, files[2], "f()", &paths);
    }
}

#[test]
fn the_pinned_callers_band_precedes_the_grandparents_disputed_repeat() {
    // The caller's own band starts with a fresh tail. Its mask is not
    // a repeat of either possible first position in the grandparent.
    for calls in [1, 2] {
        let (mut db, _dir, _) = library_db(&[MASK, FRONT]);
        let mid = format!("library(mask); {}", "source('h.R');".repeat(calls));
        let files = workspace_scripts(&mut db, &[
            (
                "main.R",
                "if (flag) library(mask); library(front); library(mask); source('mid.R')",
            ),
            ("mid.R", &mid),
            ("h.R", "f()"),
        ]);
        let mut paths = vec![&["unindexed?"][..]];
        paths.extend(vec![&["mask"][..]; calls]);
        check_mask_wins(&db, files[2], "f()", &paths);
    }
}

#[test]
fn a_caller_repeat_does_not_weaken_the_grandparents_certain_attach() {
    for calls in [1, 2] {
        let (mut db, _dir, _) = library_db(&[MASK, MID, OTHER]);
        let mid = format!(
            "if (flag) library(mask); library(mid); library(mask); {}",
            "source('h.R');".repeat(calls)
        );
        let files = workspace_scripts(&mut db, &[
            ("main.R", "library(other); library(mask); source('mid.R')"),
            ("mid.R", &mid),
            ("h.R", "f()"),
        ]);
        let mut paths = vec![&["unindexed?"][..]];
        paths.extend(vec![&["mask"][..]; calls]);
        check_mask_wins(&db, files[2], "f()", &paths);
    }
}

#[test]
fn a_pinned_call_excludes_the_other_arm() {
    let (mut db, _dir, packages) = library_db(&[MASK, ("base", "", Some("x <- 1"), "")]);
    packages[1].set_export_names(
        &mut db,
        Some(vec![
            "library".to_string(),
            "source".to_string(),
            "x".to_string(),
        ]),
    );
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "if (flag) { library(mask) } else { source('h.R') }",
        ),
        ("h.R", "f(1); run <- function() f(2)"),
    ]);
    let file = files[1];
    for needle in ["f(1)", "f(2)"] {
        assert_eq!(checked_type_at(&db, file, needle), shown("Unknown"));
        let offset = last(&db, file, needle);
        assert!(Resolver::new(&db)
            .resolve_at(file, offset)
            .into_definitions()
            .is_empty());
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing report")
        };
        assert_eq!(report.paths.len(), 2);
        assert!(report.paths.iter().all(|path| path.suppliers.is_empty()));
        assert!(!report.uncertain_attach);
        assert!(!file.name_may_be_in_scope(&db, offset));
    }
}

#[test]
fn dataset_evidence_survives_a_possible_attach_at_every_view() {
    let (mut db, _dir, packages) = library_db(&[
        ("pkg", "export(other)", None, ""),
        ("base", "", Some("x <- 1"), ""),
    ]);
    packages[0].set_lazy_data(&mut db, vec!["mpg".to_string()]);
    packages[1].set_export_names(
        &mut db,
        Some(vec![
            "library".to_string(),
            "source".to_string(),
            "x".to_string(),
        ]),
    );
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "source('h.R'); if (flag) library(pkg); mpg(1); run <- function() mpg(2)",
        ),
        ("h.R", "read <- function() mpg(3)"),
    ]);
    for needle in ["mpg(1)", "mpg(2)"] {
        check_attach(
            &db,
            files[0],
            needle,
            "Unknown",
            &[],
            &[&["data pkg?"]],
            false,
        );
        let Some(report) = Resolver::new(&db).suppliers_at(files[0], last(&db, files[0], needle))
        else {
            panic!("Missing report")
        };
        assert_eq!(report.packages, packages);
    }
    check_attach(
        &db,
        files[1],
        "mpg(3)",
        "Unknown",
        &[],
        &[&[], &["data pkg?"]],
        false,
    );
}

const DPLYR_SELECT: Library = (
    "dplyr",
    "export(select)",
    Some("select <- function(data) data"),
    "",
);
const MASS_SELECT: Library = (
    "MASS",
    "export(select)",
    Some("select <- function(obj) obj"),
    "",
);

#[test]
fn a_redundant_caller_attach_does_not_flip_the_childs_winner() {
    // At caller EOF, R uses MASS if attached, not the dplyr Oak sees during sourcing.
    for prefix in ["", "library(dplyr);"] {
        for guard in ["", "if (flag)"] {
            let (mut db, _dir, _) = library_db(&[DPLYR_SELECT, MASS_SELECT]);
            let main = format!("{prefix} source('h.R'); {guard} library(MASS)");
            let files = workspace_scripts(&mut db, &[
                ("main.R", &main),
                ("h.R", "library(dplyr); run <- function(x) select(x)"),
            ]);
            check_attach(
                &db,
                files[1],
                "select(x)",
                "function(data)",
                &["dplyr.R"],
                &[&["dplyr"], &["dplyr"]],
                false,
            );
            check_unique_supplier(&db, files[1], "select(x)", "dplyr");
        }
    }
}

#[test]
fn the_callers_own_attaches_keep_their_relative_order() {
    let (mut db, _dir, _) = library_db(&[DPLYR_SELECT, MASS_SELECT]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(dplyr); source('h.R'); library(MASS)"),
        ("h.R", "run <- function(x) select(x)"),
    ]);
    check_attach(
        &db,
        files[1],
        "select(x)",
        "function(obj)",
        &["MASS.R"],
        &[&["unindexed?"], &["MASS"]],
        false,
    );
    files[0].set_source_text_override(&mut db).to(Some(
        "library(dplyr); source('h.R'); if (flag) library(MASS)".to_string(),
    ));
    check_attach(
        &db,
        files[1],
        "select(x)",
        "Unknown | function(data)",
        &["MASS.R", "dplyr.R"],
        &[&["unindexed?"], &["MASS?", "dplyr"]],
        true,
    );
}

#[test]
fn a_grandparents_later_attach_stays_behind_the_direct_caller() {
    // At main.R EOF, R uses MASS if attached, not the dplyr Oak sees during sourcing.
    for guard in ["", "if (flag)"] {
        let (mut db, _dir, _) = library_db(&[DPLYR_SELECT, MASS_SELECT]);
        let main = format!("source('mid.R'); {guard} library(MASS)");
        let files = workspace_scripts(&mut db, &[
            ("main.R", &main),
            ("mid.R", "library(dplyr); source('h.R')"),
            ("h.R", "run <- function(x) select(x)"),
        ]);
        check_attach(
            &db,
            files[2],
            "select(x)",
            "function(data)",
            &["dplyr.R"],
            &[&["unindexed?"], &["dplyr"]],
            false,
        );
    }
}

#[test]
fn a_possible_child_attach_precedes_the_callers_last_winner() {
    // Unlike Oak, R puts the caller's later dplyr ahead of xts at EOF if attached.
    let (mut db, _dir, _) = library_db(&[
        (
            "data.table",
            "export(first)",
            Some("first <- function(table) table"),
            "",
        ),
        (
            "xts",
            "export(first)",
            Some("first <- function(series) series"),
            "",
        ),
        (
            "dplyr",
            "export(first)",
            Some("first <- function(data) data"),
            "",
        ),
    ]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "library(data.table); source('h.R'); library(dplyr)",
        ),
        ("h.R", "if (flag) library(xts); run <- function(x) first(x)"),
    ]);
    check_attach(
        &db,
        files[1],
        "first(x)",
        "Unknown | function(data)",
        &["xts.R", "dplyr.R"],
        &[&["xts?", "unindexed?"], &["xts?", "dplyr"]],
        true,
    );
    files[0].set_source_text_override(&mut db).to(Some(
        "library(data.table); source('h.R'); if (other) library(dplyr)".to_string(),
    ));
    check_attach(
        &db,
        files[1],
        "first(x)",
        "Unknown | function(table)",
        &["xts.R", "dplyr.R", "data.table.R"],
        &[&["xts?", "unindexed?"], &["xts?", "dplyr?", "data.table"]],
        true,
    );
}

#[test]
fn an_unread_dependency_can_have_attached_a_later_package_first() {
    let (mut db, _dir, _) = library_db(&[WRAPPER, MASK, FRONT]);
    let code = "if (flag) library(wrapper); base::library(front); base::library(mask); f(1); run <- function() f(2)";
    let file = workspace_scripts(&mut db, &[("main.R", code)])[0];
    for needle in ["f(1)", "f(2)"] {
        check_attach(
            &db,
            file,
            needle,
            "function(mask) | function(front) | Unknown",
            &["mask.R", "front.R"],
            &[&["mask?", "front?", "gap?", "unindexed?"]],
            true,
        );
    }
}

const ZZZ: Library = ("zzz", "export(unrelated)", Some("unrelated <- 1"), "");
const GUARD: &str = "if (flag) library(zzz)\n";

// The trees share the same package files. Compare actual definitions and
// supplier evidence, normalizing only the path to each tree's sourcing file.
fn check_unrelated_attach(
    libraries: &[Library],
    scripts: &[(&str, &str)],
    head: &str,
) -> [Option<String>; 2] {
    let mut installed = libraries.to_vec();
    installed.push(ZZZ);
    let (db, _dir, _) = library_db(&installed);
    check_attach_trees(db, scripts, head)
}

// List the sourcing chain through the head first, then any other files.
// A collation sibling or a sourced child forwards only certain attaches,
// so inserting the guard there does not trigger replay at the head.
fn check_attach_trees(
    mut db: OakDatabase,
    scripts: &[(&str, &str)],
    head: &str,
) -> [Option<String>; 2] {
    let eager = format!("{head}(1)");
    let Some(target_index) = scripts.iter().position(|(_, text)| text.contains(&eager)) else {
        panic!("Missing {eager}")
    };
    // Each line is a complete statement. Try one insertion at a time,
    // including both sides of each source call and the end of the file.
    let insertions = scripts.iter().enumerate().flat_map(|(file, (_, source))| {
        std::iter::once(0)
            .chain(source.match_indices('\n').map(|(pos, _)| pos + 1))
            .map(move |offset| Some((file, offset)))
    });
    let insertions: Vec<_> = std::iter::once(None).chain(insertions).collect();
    let mut trees = Vec::new();
    for (tree, &insertion) in insertions.iter().enumerate() {
        for (index, &(path, text)) in scripts.iter().enumerate() {
            let mut source = text.to_string();
            if let Some((_, offset)) = insertion.filter(|&(file, _)| file == index) {
                source.insert_str(offset, GUARD);
            }
            let source = source
                .replace("source('", &format!("source('tree{tree}/"))
                .replace("sourceDir('", &format!("sourceDir('tree{tree}/"));
            trees.push((format!("tree{tree}/{path}"), source));
        }
    }
    let scripts_per_tree = scripts.len();
    let direct = scripts[..target_index]
        .last()
        .and_then(|(path, _)| path.rsplit('/').next());
    let scripts = trees
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    let files = workspace_scripts(&mut db, &scripts);
    let targets = files
        .chunks_exact(scripts_per_tree)
        .map(|tree| tree[target_index]);
    [eager, format!("{head}(2)")].map(|needle| {
        let readers = |file: File, insertion: Option<(usize, usize)>| {
            let offset = last(&db, file, &needle);
            reset_lookup_counts();
            let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
                panic!("Missing report")
            };
            if let Some((inserted, _)) = insertion {
                let expected = if inserted == target_index {
                    report.paths.len()
                } else if inserted < target_index {
                    report.paths.len() - 1
                } else {
                    0
                };
                assert_eq!(lookup_counts().attach_replays, expected);
            }
            let paths = report
                .paths
                .iter()
                .map(|path| {
                    (
                        path.sourcing_file
                            .map(|file| file.path(&db).file_name().unwrap_or_default().to_string()),
                        path.suppliers.clone(),
                    )
                })
                .collect::<Vec<_>>();
            (
                checked_type_at(&db, file, &needle),
                Resolver::new(&db)
                    .resolve_at(file, offset)
                    .into_definitions(),
                paths,
                report.uncertain_attach,
                file.untyped_supplying_package_at(&db, offset),
                report.packages,
                file.name_may_be_in_scope(&db, offset),
            )
        };
        let original = readers(files[target_index], None);
        if direct.is_some() {
            assert_eq!(original.2[1].0.as_deref(), direct);
        }
        for (target, &insertion) in targets.clone().zip(&insertions).skip(1) {
            assert_eq!(readers(target, insertion), original);
        }
        original.0
    })
}

const HEADS: &str = "f(1); run <- function() f(2)\n";

#[test]
fn unrelated_attach_preserves_the_shiny_callers_cross_file_order() {
    let shiny = (
        "shiny",
        "export(dataTableOutput)",
        Some("dataTableOutput <- function(shiny) 1"),
        "",
    );
    let dt = (
        "DT",
        "export(dataTableOutput)",
        Some("dataTableOutput <- function(dt) 1"),
        "",
    );
    let types = check_unrelated_attach(
        &[shiny, dt],
        &[
            ("app.R", "source('helpers.R')\nshinyApp(ui, server)\n"),
            (
                "helpers.R",
                "dataTableOutput(1); out <- function() dataTableOutput(2)\n",
            ),
            ("global.R", "library(DT)\n"),
        ],
        "dataTableOutput",
    );
    assert_eq!(types, [shown("function(dt)"), shown("function(dt)")]);
}

#[test]
fn unrelated_attach_keeps_the_grandparent_ahead_of_the_callers_cross_file_band() {
    let types = check_unrelated_attach(
        &[MASK, FRONT, ("shiny", "", Some(""), "")],
        &[
            ("main.R", "library(mask)\nsource('app.R')\n"),
            ("app.R", "source('helpers.R')\nshinyApp(ui, server)\n"),
            ("helpers.R", HEADS),
            ("global.R", "library(front)\n"),
        ],
        "f",
    );
    assert_eq!(types, [shown("function(mask)"), shown("function(mask)")]);
}

#[test]
fn a_sourced_file_repeats_a_package_its_caller_attached_first() {
    // Unlike Oak, R leaves mask at its first position, so front wins.
    let (mut db, _dir, _) = library_db(&[MASK, FRONT]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(mask); library(front); source('h.R')"),
        ("h.R", "library(mask); f()"),
    ]);
    check_mask_wins(&db, files[1], "f()", &[&["mask"], &["mask"]]);
}

#[test]
fn unrelated_attach_preserves_the_direct_callers_repeat() {
    // Unlike Oak, R ignores the repeat in mid.R, so front wins.
    let types = check_unrelated_attach(
        &[MASK, FRONT],
        &[
            ("main.R", "library(mask)\nlibrary(front)\nsource('mid.R')\n"),
            ("mid.R", "library(mask)\nsource('h.R')\n"),
            ("h.R", HEADS),
        ],
        "f",
    );
    assert_eq!(types, [shown("function(mask)"), shown("function(mask)")]);
}

#[test]
fn unrelated_attach_preserves_a_winner_after_an_unread_dependency() {
    let types = check_unrelated_attach(
        &[WRAPPER, FRONT],
        &[(
            "main.R",
            "library(wrapper)\nlibrary(front)\nf(1); run <- function() f(2)\n",
        )],
        "f",
    );
    assert_eq!(types, [shown("function(front)"), shown("function(front)")]);
}

#[test]
fn unrelated_attach_preserves_a_winner_after_an_uninstalled_package() {
    let types = check_unrelated_attach(
        &[FRONT],
        &[(
            "main.R",
            "library(absent)\nlibrary(front)\nf(1); run <- function() f(2)\n",
        )],
        "f",
    );
    assert_eq!(types, [shown("function(front)"), shown("function(front)")]);
}

#[test]
fn unrelated_attach_preserves_consulted_packages() {
    check_unrelated_attach(
        &[MID, FRONT],
        &[(
            "main.R",
            "library(front)\nlibrary(mid)\nf(1); run <- function() f(2)\n",
        )],
        "f",
    );
}

#[test]
fn unrelated_attach_after_a_winner_is_not_a_consulted_package() {
    let (mut db, _dir, packages) = library_db(&[FRONT, ZZZ]);
    let file = workspace_scripts(&mut db, &[(
        "main.R",
        "library(front); if (flag) library(zzz); f(1); run <- function() f(2)",
    )])[0];
    for needle in ["f(1)", "f(2)"] {
        let Some(report) = Resolver::new(&db).suppliers_at(file, last(&db, file, needle)) else {
            panic!("Missing report")
        };
        assert_eq!(report.packages, [packages[0]]);
    }
}

#[test]
fn a_later_sibling_arm_is_not_excluded_from_the_deferred_caller_view() {
    let (mut db, _dir, packages) = library_db(&[MASK, ("base", "", Some("x <- 1"), "")]);
    packages[1].set_export_names(
        &mut db,
        Some(vec![
            "library".to_string(),
            "source".to_string(),
            "x".to_string(),
        ]),
    );
    let files = workspace_scripts(&mut db, &[
        ("main.R", "if (flag) source('h.R') else library(mask)"),
        ("h.R", HEADS),
    ]);
    let file = files[1];
    // The eager view stops at source(). The deferred view sees the later
    // attach but cannot tell that it belongs to the opposite arm.
    assert!(Resolver::new(&db)
        .resolve_at(file, last(&db, file, "f(1)"))
        .into_definitions()
        .is_empty());
    check_attach(
        &db,
        file,
        "f(2)",
        "Unknown",
        &["mask.R"],
        &[&[], &["mask?"]],
        true,
    );
}

#[test]
fn unrelated_attach_preserves_local_and_inherited_readers() {
    let wrapper = ("wrapper", "", None, "mask, other");
    let relay = ("relay", "export(f)\nimportFrom(mask, f)", None, "");
    for prefix in [
        "",
        "library(mask)\nlibrary(front)\nlibrary(mask)\n",
        "library(wrapper)\nlibrary(front)\nlibrary(mask)\n",
        "library(front)\nlibrary(relay)\nlibrary(mid)\n",
        "library(front)\nlibrary(nosite)\n",
        "library(front)\nlibrary(mid)\nlibrary(other)\n",
        "if (other) library(mask) else library(mask)\n",
        "if (other) library(mask)\nlibrary(front)\nlibrary(mask)\n",
    ] {
        let libraries = [
            MASK,
            FRONT,
            MID,
            OTHER,
            wrapper,
            relay,
            ("nosite", "export(f)", None, ""),
        ];
        check_unrelated_attach(&libraries, &[("main.R", &format!("{prefix}{HEADS}"))], "f");
        check_unrelated_attach(
            &libraries,
            &[
                ("main.R", &format!("{prefix}source('mid.R')\n")),
                ("mid.R", "source('h.R')\n"),
                ("h.R", HEADS),
            ],
            "f",
        );
    }
}

#[test]
fn unrelated_attach_preserves_pinned_and_deferred_winners() {
    for main in [
        "library(dplyr)\nsource('h.R')\nlibrary(MASS)\n",
        "source('h.R')\nlibrary(MASS)\n",
        "library(dplyr)\nsource('h.R')\nlibrary(MASS)\nsource('h.R')\n",
    ] {
        for child in ["", "library(dplyr)\n"] {
            let helper = format!("{child}select(1); run <- function() select(2)\n");
            check_unrelated_attach(
                &[DPLYR_SELECT, MASS_SELECT],
                &[("main.R", main), ("h.R", &helper)],
                "select",
            );
        }
    }
}

#[test]
fn unrelated_attach_preserves_an_unpinned_callers_packages() {
    check_unrelated_attach(
        &[FRONT, MID],
        &[
            (
                "main.R",
                "library(front)\nlibrary(mid)\nload <- function() source('h.R')\n",
            ),
            ("h.R", HEADS),
        ],
        "f",
    );
}

#[test]
fn unrelated_attach_preserves_a_conditional_export_at_two_grandparent_calls() {
    let maybe = (
        "maybe",
        "if (unix) export(f)",
        Some("f <- function(x) x"),
        "",
    );
    check_unrelated_attach(
        &[maybe],
        &[
            (
                "main.R",
                "library(maybe)\nsource('mid.R')\nsource('mid.R')\n",
            ),
            ("mid.R", "source('h.R')\n"),
            ("h.R", HEADS),
        ],
        "f",
    );
}

#[test]
fn unrelated_attach_preserves_a_shared_grandparents_consultations() {
    let maybe = (
        "maybe",
        "if (unix) export(f)",
        Some("f <- function(x) x"),
        "",
    );
    check_unrelated_attach(
        &[maybe],
        &[
            (
                "main.R",
                "library(maybe)\nsource('left.R')\nsource('right.R')\n",
            ),
            ("left.R", "source('mid.R')\n"),
            ("right.R", "source('mid.R')\n"),
            ("mid.R", "source('h.R')\n"),
            ("h.R", HEADS),
        ],
        "f",
    );
}

#[test]
fn unrelated_attach_preserves_a_lifted_unpinned_caller() {
    check_unrelated_attach(
        &[FRONT],
        &[
            (
                "main.R",
                "library(front)\nload <- function() source('mid.R')\n",
            ),
            ("mid.R", "source('h.R')\n"),
            ("h.R", HEADS),
        ],
        "f",
    );
}

#[test]
fn unrelated_attach_preserves_the_base_stub_and_its_mask() {
    for prefix in ["", "library(maskstop)\nlibrary(mid)\nlibrary(maskstop)\n"] {
        check_unrelated_attach(
            &[MASK_STOP, MID],
            &[(
                "main.R",
                &format!("{prefix}stop(1); run <- function() stop(2)\n"),
            )],
            "stop",
        );
    }
}

#[test]
fn unrelated_attach_preserves_source_dir_forwards() {
    for lifted in [false, true] {
        let middle = ("R/h.R", "source('helper.R')\n");
        let mut scripts = vec![("main.R", "sourceDir('R')\n")];
        if lifted {
            scripts.extend([middle, ("helper.R", HEADS)]);
        } else {
            scripts.push(("R/h.R", HEADS));
        }
        scripts.push(("R/a.R", "library(front)\n"));
        let types = check_unrelated_attach(&[FRONT], &scripts, "f");
        assert_eq!(types[1], shown("function(front)"));
    }
}

#[test]
fn unrelated_attach_preserves_a_whole_file_body_consultation() {
    let main = (
        "main.R",
        "library(front)\nload <- function() { if (verbose) library(mid); source('h.R') }\n",
    );
    check_unrelated_attach(&[FRONT, MID], &[main, ("h.R", HEADS)], "f");
    check_unrelated_attach(
        &[FRONT, MID],
        &[main, ("h.R", "source('helper.R')\n"), ("helper.R", HEADS)],
        "f",
    );
}

#[test]
fn replay_terminates_for_a_source_cycle_and_a_self_source() {
    for target in ["b.R", "a.R"] {
        let (mut db, _dir, _) = library_db(&[MASK, FRONT]);
        let main = format!(
            "base::library(front); if (flag) base::library(mask); source('{target}'); {HEADS}"
        );
        let other = if target == "b.R" { "source('a.R')" } else { "" };
        let files = workspace_scripts(&mut db, &[
            ("a.R", &main),
            ("b.R", other),
            ("caller.R", "source('a.R')"),
        ]);
        // The cyclic edge drops out during indexing. The independent caller
        // keeps a sourced alternative that exercises inherited replay.
        for (needle, ty) in [
            ("f(1)", "function(mask) | function(front)"),
            ("f(2)", "Unknown | function(front)"),
        ] {
            check_attach(
                &db,
                files[0],
                needle,
                ty,
                &["mask.R", "front.R"],
                &[&["mask?", "front"], &["mask?", "front"]],
                true,
            );
        }
    }
}

#[test]
fn unrelated_attach_preserves_a_head_in_the_caller() {
    let types = check_unrelated_attach(
        &[FRONT],
        &[
            (
                "main.R",
                "source('child.R')\nf(1); run <- function() f(2)\n",
            ),
            ("child.R", "library(front)\n"),
        ],
        "f",
    );
    assert_eq!(types, [shown("function(front)"), shown("function(front)")]);
}

#[test]
fn unrelated_attach_preserves_dataset_evidence() {
    let (mut db, _dir, packages) = library_db(&[FRONT, ("data", "", None, ""), ZZZ]);
    packages[1].set_lazy_data(&mut db, vec![String::from("f")]);
    check_attach_trees(
        db,
        &[
            ("main.R", "library(front)\nlibrary(data)\nsource('h.R')\n"),
            ("h.R", HEADS),
        ],
        "f",
    );
}

#[test]
fn test_loader_suppliers_and_effects() {
    for (write, global, target) in [
        ("quote <- 1", "", None),
        ("if (k) quote <- 1", "", Some(1)),
        ("quote <- 1", "quote <- function(parent) 0", Some(4)),
    ] {
        let mut db = OakDatabase::new();
        let files = workspace_scripts(&mut db, &[
            ("app.R", "shinyApp(ui, server)"),
            ("R/a.R", "quote <- function(old) 0"),
            ("R/b.R", write),
            ("R/reader.R", "quote(y <- 1)"),
            ("global.R", global),
        ]);
        let file = files[3];
        let sites = Resolver::new(&db)
            .resolve_at(file, last(&db, file, "quote"))
            .into_definitions();
        let ty = checked_type_at(&db, file, "quote");
        let steps = value_steps_at(&db, file, "quote");
        let (expected, path, writes) = match target {
            None => (
                "function(expr) -> .(substitute(expr))",
                vec![
                    "file b.R: definite",
                    "file global.R: undefined",
                    "base stub: definite",
                ],
                0,
            ),
            Some(1) => (
                "function(old) | (function(expr) -> .(substitute(expr)))",
                vec![
                    "file b.R: possible",
                    "file a.R: definite",
                    "file global.R: undefined",
                    "base stub: definite",
                ],
                0,
            ),
            Some(_) => (
                "function(parent)",
                vec!["file b.R: definite", "file global.R: definite"],
                1,
            ),
        };
        assert_eq!(ty, shown(expected));
        assert_eq!(
            steps,
            [vec!["own chain", "top level: undefined"], path].concat()
        );
        assert_eq!(file.scopes(&db)[0].definitions(&db).len(), writes);
        assert_eq!(
            sites.iter().map(|def| def.file(&db)).collect::<Vec<_>>(),
            target
                .into_iter()
                .map(|index| files[index])
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn test_sourcing_keeps_both_typed_results() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "c <- function(...) 'b.R'; source('helpers.R')"),
        ("helpers.R", "p <- c('a.R'); source(p); x"),
        ("a.R", "x <- 1"),
        ("b.R", "x <- 2"),
    ]);
    assert_eq!(type_at(&db, files[1], "p)"), shown("\"a.R\" | Unknown"));
    assert_eq!(type_at(&db, files[1], "x"), shown("1"));
    assert_eq!(files[1].source_sites(&db).len(), 1);
}

/// `mask` and `other` each export an ordinary `return()` that masks base's.
const RETURN_MASK: Library = (
    "mask",
    "export(return)\n",
    Some("return <- function(x) x\n"),
    "",
);
const RETURN_OTHER: Library = (
    "other",
    "export(return)\n",
    Some("return <- function(y) y\n"),
    "",
);

/// The type and steps at `return(1)` in the second `evalq()` body, after
/// a first body that ends with `first`.
fn after_return_join(first: &str) -> (Option<String>, Vec<String>) {
    let source = format!("evalq({{ {first} }}); evalq({{ return(1); source('a.R') }})");
    script_case(&[RETURN_MASK, RETURN_OTHER], &source, "return(1)")
}

#[test]
fn test_return_join_keeps_a_package_both_paths_attach() {
    let mask = (
        shown("function(x)"),
        steps(&[
            "own chain",
            "top level: undefined",
            "package mask: definite",
        ]),
    );
    let possible_mask = (
        shown("function(x) | function(value = NULL)"),
        steps(&[
            "own chain",
            "top level: undefined",
            "possible attach mask: possible",
            "base stub: definite",
        ]),
    );
    assert_eq!(
        after_return_join("if (k) { library(mask); base::return() } else library(mask)"),
        mask
    );
    assert_eq!(
        after_return_join("if (k) { library(mask); base::return() } else if (m) library(mask)"),
        possible_mask
    );
    // The paths attach both packages in different orders, so either can
    // supply `return()`. Oak keeps neither attach certain.
    assert_eq!(
        after_return_join(
            "if (k) { library(mask); library(other); base::return() } \
                else { library(other); library(mask) }"
        ),
        (
            shown("function(x) | function(y) | function(value = NULL)"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach mask: possible",
                "possible attach other: possible",
                "possible attach mask: possible",
                "base stub: definite",
            ])
        )
    );
}

#[test]
fn test_return_in_a_sibling_arm_attach_lookup() {
    let libraries = &[RETURN_MASK];
    let base = (
        shown("function(value = NULL)"),
        steps(&["own chain", "top level: undefined", "base stub: definite"]),
    );
    let mask = (
        shown("function(x)"),
        steps(&[
            "own chain",
            "top level: undefined",
            "package mask: definite",
        ]),
    );
    // The returning arm never attaches `mask`.
    let first = "evalq({ if (k) library(mask) else return(); return(1); source('a.R') })";
    assert_eq!(script_case(libraries, first, "return()"), base);
    let second = "evalq({ if (k) return() else library(mask); return(1); source('a.R') })";
    assert_eq!(script_case(libraries, second, "return()"), base);
    assert_eq!(script_case(libraries, second, "return(1)"), mask);
    // A path that neither attaches nor returns leaves `mask` possible.
    let missing = "evalq({ if (k) library(mask) else if (m) return(); return(1); source('a.R') })";
    assert_eq!(
        script_case(libraries, missing, "return(1)"),
        (
            shown("function(x) | function(value = NULL)"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach mask: possible",
                "base stub: definite",
            ])
        )
    );
}

#[test]
#[ignore = "known gap: an attach interval can't skip a sibling arm that returns"]
fn test_return_in_a_sibling_arm_keeps_the_first_arm_attached() {
    // Every path that reaches `return(1)` has attached `mask` in the first
    // arm, and the scan relies on `mask::return()`. Typed lookup must agree.
    // The first arm's interval ends at its close so that it doesn't cover
    // the `return()` in the second arm. Lookup after the `if` sees `mask`
    // only as a possible attach and also reaches base.
    //
    // An attach region would need holes for the sibling arms that return.
    // Here one excluded range would do, but not in general:
    // `if (a) { if (b) library(mask) else return(); f() } else return(); g()`
    // needs two disjoint holes.
    let source = "evalq({ if (k) library(mask) else return(); return(1); source('a.R') })";
    assert_eq!(
        script_case(&[RETURN_MASK], source, "return(1)"),
        (
            shown("function(x)"),
            steps(&[
                "own chain",
                "top level: undefined",
                "package mask: definite"
            ])
        )
    );
}
