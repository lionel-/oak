//! The type at a use for the lookup cases that `oak_db` pins for goto and the
//! supplier report (`oak_db`'s `tests/lookup_readers.rs`).
//!
//! For the same evidence and kind of use, compare the value path's
//! steps ([`value_steps()`]) with goto and the report ([`walk_labels()`]).
//! Values can include shipped functions or unknown data even when there
//! are no package-file sites at that step.

use std::fs;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_db::stub_file;
use oak_db::walk_labels;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_db::Supplier;
use oak_db::SupplierEvidence;
use oak_db::WalkReader;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::UseId;
use oak_types::value_steps;
use oak_types::SemanticModel;
use oak_types::Type;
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
    assert_readers_take_the_same_steps(db, file, scope.scope_id(db), use_id, &steps);
    steps
}

/// The value fold incorporates the same steps, on the same paths in the same
/// order and with the same coverage, as goto and the supplier report walk.
/// The fold's lines are rewritten in the walk's terms: path starts as `own`
/// and `from <file>`, and a gap without its coverage.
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
            step.clone()
        })
        .collect();
    let walk = |reader| walk_labels(db, file, scope, use_id, reader);
    assert_eq!(walk(WalkReader::Goto), values);
    assert_eq!(walk(WalkReader::Report), values);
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
    assert_eq!(checked_type_at(db, file, needle), shown(ty));
    let offset = last(db, file, needle);
    let files: Vec<_> = file
        .resolve_at(db, offset)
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
    let Some(report) = file.suppliers_at(db, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.paths.len(), 1);
    let endings: Vec<_> = report.paths[0]
        .suppliers
        .iter()
        .map(Supplier::ends_path)
        .collect();
    assert_eq!(endings, [true]);
    assert_eq!(report.supplying_package(db), supplier);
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
                "possible attach wrapper: undefined",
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
            shown("function() | Unknown"),
            steps(&[
                "own chain",
                "top level: undefined",
                "possible attach q: possible",
                "possible attach wrapper: undefined",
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
                "possible attach wrapper: undefined",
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
    assert_eq!(file.resolve_at(&db, offset), []);
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.supplying_package(&db), Some("pkg"));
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
    check_readers(
        &db,
        file,
        "filter",
        "Unknown | function(x)",
        &packages[1..],
        Some("stats"),
    );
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
            shown("TRUE"),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "base stub: undefined",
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
            shown("\"two\""),
            steps(&[
                "lexical: undefined",
                "own chain",
                "package stats: undefined",
                "base stub: undefined",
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
    let Some(report) = file.suppliers_at(db, last(db, file, "quote(")) else {
        panic!("Missing quote report")
    };
    assert_eq!(report.supplying_package(db), Some(package));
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
            file.resolve_at(&db, offset),
            file.resolve_export(&db, Name::new(&db, "stop"))
        );
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing report")
        };
        let suppliers = &report.paths[0].suppliers;
        assert_eq!(
            suppliers
                .iter()
                .map(Supplier::ends_path)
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
fn a_pattern_needs_a_write_before_the_declaration_can_describe_it() {
    let older = (
        "older",
        "export(current_env)",
        Some("current_env <- function(old) old"),
        "",
    );
    for (source, expected, first_target) in [
        (None, "Unknown | function(old)", 1),
        (Some("other <- 1"), "function(old)", 1),
        (
            Some("if (flag) current_env <- function(x) x"),
            "(function() -> Environment(.(parent.frame()))) | function(old)",
            0,
        ),
    ] {
        let front = ("rlang", "exportPattern('^current_env$')", source, "");
        let (mut db, _dir, packages) = library_db(&[front, older]);
        let file = workspace_scripts(&mut db, &[(
            "main.R",
            "library(older); library(rlang); current_env()",
        )])[0];
        let offset = last(&db, file, "current_env()");
        assert_eq!(checked_type_at(&db, file, "current_env()"), shown(expected));
        let sites = file.resolve_at(&db, offset);
        assert_eq!(
            sites
                .iter()
                .map(|definition| definition.file(&db))
                .collect::<Vec<_>>(),
            packages[first_target..]
                .iter()
                .map(|package| package.source_files(&db)[0])
                .collect::<Vec<_>>()
        );
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(report.supplying_package(&db), Some("older"));
        assert_eq!(
            report.paths[0].suppliers.last().map(Supplier::ends_path),
            Some(true)
        );
    }
}

#[test]
fn a_possible_attach_cannot_supply_a_name_excluded_by_the_namespace() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "older",
            "export(`:=`)",
            Some("`:=` <- function(a, b) a"),
            "",
        ),
        ("S7", "export(new_class)", None, ""),
    ]);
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
        let Some(report) = file.suppliers_at(&db, last(&db, file, "`:=`")) else {
            panic!("Missing report")
        };
        assert!(!report.uncertain_eager_attach);
    }
}

#[test]
fn a_possible_workspace_attach_does_not_supply_a_shipped_name() {
    let (mut db, _dir, packages) = library_db(&[
        (
            "older",
            "export(current_env)",
            Some("current_env <- function(old) old"),
            "",
        ),
        ("rlang", "export(other)", Some("other <- 1"), ""),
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
    // Use the fixture's real DESCRIPTION for the workspace package so the
    // attach's Depends closure is known.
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
    assert!(!packages[1].is_installed(&db));
    for file in files {
        check_readers(
            &db,
            file,
            "current_env",
            "function(old)",
            &packages[..1],
            Some("older"),
        );
    }
}

#[test]
fn a_declaration_cannot_hide_a_named_donor() {
    let donor = (
        "donor",
        "export(current_env)",
        Some("current_env <- function(old) old"),
        "",
    );
    for (source, expected, targets, supplier) in [
        (
            None,
            "(function() -> Environment(.(parent.frame()))) | function(old)",
            1..2,
            None,
        ),
        (Some("other <- 1"), "function(old)", 1..2, Some("donor")),
        (
            Some("if (flag) current_env <- function(x) x"),
            "(function() -> Environment(.(parent.frame()))) | function(old)",
            0..2,
            None,
        ),
        (
            Some("current_env <- function(x) x"),
            "function() -> Environment(.(parent.frame()))",
            0..1,
            Some("rlang"),
        ),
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
            supplier,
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
        assert_eq!(file.resolve_at(&db, last(&db, file, "filter\n")), []);
        assert_eq!(type_at(&db, file, "filter()"), shown("function(x)"));
        let offset = last(&db, file, "filter()");
        let definitions = file.resolve_at(&db, offset);
        let files: Vec<_> = definitions
            .iter()
            .map(|definition| definition.file(&db))
            .collect();
        assert_eq!(files, packages[1].source_files(&db));
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(report.supplying_package(&db), Some("stats"));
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
        let definitions = file.resolve_at(db, last(db, file, "filter"));
        assert_eq!(
            definitions
                .iter()
                .map(|def| def.file(db))
                .collect::<Vec<_>>(),
            [source, packages[1].source_files(db)[0]]
        );
        let Some(report) = file.suppliers_at(db, last(db, file, "filter")) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(report.supplying_package(db), Some("stats"));
        assert_eq!(
            report.paths[0].suppliers,
            packages
                .iter()
                .zip(definitions)
                .map(|(&package, definition)| Supplier {
                    evidence: SupplierEvidence::Definitions {
                        definitions: vec![definition],
                        route: vec![package]
                    },
                    definite: package == packages[1],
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
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("Missing supplier report")
    };
    assert_eq!(report.packages, packages);
    assert_eq!(report.paths.len(), 1);
    assert_eq!(report.paths[0].suppliers, [Supplier {
        evidence: SupplierEvidence::Unindexed { package: None },
        definite: false,
    }]);
    assert!(file.resolve_at(&db, offset).is_empty());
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
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.packages, packages);
        assert_eq!(report.paths[0].suppliers, [Supplier {
            evidence: SupplierEvidence::MixedReexport {
                definitions: file.resolve_at(&db, offset)
            },
            definite: true,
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
            let Some(report) = file.suppliers_at(&db, last(&db, file, "f")) else {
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
            assert_eq!(report.paths[0].suppliers, [Supplier {
                evidence: expected,
                definite: true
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
            file.resolve_at(&db, last(&db, file, "f\np::f"))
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
    let Some(report) = file.suppliers_at(&db, last(&db, file, "c")) else {
        panic!("Missing report")
    };
    assert_eq!(report.supplying_package(&db), Some("base"));
    assert_eq!(type_at(&db, file, "(1)"), shown("1 | Unknown"));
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
    assert_eq!(file.resolve_at(&db, last(&db, file, "mpg\n")), []);
    assert_eq!(type_at(&db, file, "mpg\n"), shown("Unknown"));
    assert_eq!(type_at(&db, file, "mpg()"), shown("function(later)"));
    let definitions = file.resolve_at(&db, last(&db, file, "mpg()"));
    assert_eq!(
        definitions
            .iter()
            .map(|def| def.file(&db))
            .collect::<Vec<_>>(),
        packages[1].source_files(&db)
    );
}

#[test]
fn a_conditional_attach_is_a_gap_for_a_lazy_callee() {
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
            "function(later)",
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
        file.resolve_at(&db, offset)
            .iter()
            .map(|def| def.file(&db))
            .collect::<Vec<_>>(),
        packages[0].source_files(&db)
    );
    assert_eq!(
        file.suppliers_at(&db, offset)
            .and_then(|report| report.supplying_package(&db).map(str::to_owned)),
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
fn a_deferred_alias_keeps_the_conditional_attach_gap() {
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
/// type, goto targets and selected supplier, for a value and a call head.
#[test]
fn attached_dataset_matrix() {
    let stats: &[usize] = &[1];
    let front: &[usize] = &[0];
    let both: &[usize] = &[0, 1];
    let later = ("function(x)", stats, Some("stats"));
    let data = ("Unknown", &[][..], Some("front"));
    let possible_data = ("Unknown | function(x)", stats, None);
    let export = ("function(y) | Unknown", front, Some("front"));
    let possible_export = ("function(y) | Unknown | function(x)", both, None);
    let conditional = (possible_export.0, both, Some("stats"));
    for (known, namespace, certain, possible) in [
        (true, "", [data, later], [possible_data, later]),
        (true, "export(filter)", [data, later], [
            possible_data,
            later,
        ]),
        (
            false,
            "",
            [(possible_data.0, stats, Some("stats")), later],
            [possible_data, later],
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
            for (needle, (ty, targets, supplier)) in
                ["filter\n", "filter()"].into_iter().zip(expected)
            {
                let offset = last(&db, file, needle);
                assert_eq!(checked_type_at(&db, file, needle), shown(ty));
                let files = file
                    .resolve_at(&db, offset)
                    .into_iter()
                    .map(|def| def.file(&db))
                    .collect::<Vec<_>>();
                let expected_files = targets
                    .iter()
                    .map(|&index| packages[index].source_files(&db)[0])
                    .collect::<Vec<_>>();
                assert_eq!(files, expected_files);
                let Some(report) = file.suppliers_at(&db, offset) else {
                    panic!("Missing report")
                };
                assert_eq!(report.supplying_package(&db), supplier);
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
fn a_sourcing_attach_gap_belongs_to_the_call_that_can_see_it() {
    let (mut db, _dir, _) = library_db(&[MASK_STOP]);
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "source('h.R'); if (flag) library(maskstop); source('h.R')",
        ),
        ("h.R", "stop('hi')"),
    ]);
    assert_eq!(value_steps_at(&db, files[1], "stop("), [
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
        "attach gap: possible",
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
fn a_sourcing_gap_respects_the_name_and_use_kind() {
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
        "file app.R: possible",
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
