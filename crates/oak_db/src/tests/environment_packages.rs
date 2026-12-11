//! Tests for per-environment package lookup, how files and packages select
//! an environment, and which installed copies enter fetch demand.

use biome_rowan::TextRange;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::file_imports::CollationView;
use crate::load_context::load_context;
use crate::load_context::LoadKind;
use crate::package_fetch_demand;
use crate::test_path::file_path;
use crate::tests::lazy_use::append_lazy_use;
use crate::tests::test_db::library_root;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::DiagnosticKind;
use crate::Environment;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::ImportLayer;
use crate::Package;
use crate::PackageFiles;
use crate::Root;

/// A package named `name` with its `DESCRIPTION` under `dir`, an empty
/// `NAMESPACE` unless `namespace` is given, and no files.
pub(super) fn package(db: &TestDb, dir: &str, name: &str, namespace: &str) -> Package {
    let namespace = match Namespace::parse(namespace) {
        Ok(namespace) => namespace,
        Err(err) => panic!("Invalid NAMESPACE: {err:?}"),
    };
    Package::new(
        db,
        file_path(&format!("{dir}/{name}/DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    )
}

fn library(db: &mut TestDb, path: &str, names: &[&str]) -> (Root, Vec<Package>) {
    let root = library_root(&*db, path);
    let packages: Vec<Package> = names
        .iter()
        .map(|name| package(db, path, name, ""))
        .collect();
    root.set_packages(db).to(packages.clone());
    (root, packages)
}

pub(super) fn script(db: &TestDb, path: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(path),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

pub(super) fn resolved(db: &TestDb, dir: &str, roots: Vec<Root>) -> Environment {
    Environment::new(
        db,
        Some(file_path(dir)),
        EnvironmentStatus::Resolved(roots),
        None,
        false,
    )
}

/// Mirror `oak_scan`'s merge order in the fixture. Keep the first occurrence
/// of each library across the workspace environments, then the default.
pub(super) fn set_environments(db: &mut TestDb, workspace: Vec<Environment>, default: Vec<Root>) {
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(default));
    db.workspace_environments()
        .set_environments(db)
        .to(workspace.clone());

    let mut merged: Vec<Root> = Vec::new();
    let mut environments = workspace;
    environments.push(db.default_environment());
    for environment in environments {
        for &root in environment.status(db).library_roots() {
            if !merged.contains(&root) {
                merged.push(root);
            }
        }
    }
    db.library_roots().set_roots(db).to(merged);
}

pub(super) fn workspace(db: &mut TestDb, scripts: Vec<File>, dirs: &[&str]) -> Root {
    let root = workspace_root(&*db, "proj");
    root.set_scripts(db).to(scripts);
    root.set_environment_dirs(db)
        .to(dirs.iter().map(|dir| file_path(dir)).collect());
    db.workspace_roots().set_roots(db).to(vec![root]);
    root
}

#[test]
fn test_lookup_searches_workspace_then_libraries_in_order() {
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &[]);
    let local = package(&db, "proj", "pkg", "");
    root.set_packages(&mut db).to(vec![local]);
    let (first, first_packages) = library(&mut db, "lib1", &["pkg", "a"]);
    let (second, second_packages) = library(&mut db, "lib2", &["a", "b"]);
    set_environments(&mut db, Vec::new(), vec![first, second]);

    let default = db.default_environment();
    assert_eq!(default.package_by_name(&db, "pkg"), Some(local));
    assert_eq!(default.package_by_name(&db, "a"), Some(first_packages[1]));
    assert_eq!(default.package_by_name(&db, "b"), Some(second_packages[1]));
    assert_eq!(default.package_by_name(&db, "missing"), None);

    // An environment without a successful run sees only workspace packages.
    let unresolved = Environment::new(
        &db,
        Some(file_path("proj")),
        EnvironmentStatus::Unresolved,
        None,
        false,
    );
    assert_eq!(unresolved.package_by_name(&db, "pkg"), Some(local));
    assert_eq!(unresolved.package_by_name(&db, "a"), None);
}

#[test]
fn test_loadable_packages_keep_the_copy_lookup_finds() {
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &[]);
    let local = package(&db, "proj", "pkg", "");
    root.set_packages(&mut db).to(vec![local]);
    let (first, first_packages) = library(&mut db, "lib1", &["pkg", "b"]);
    let (second, second_packages) = library(&mut db, "lib2", &["b", "a"]);
    set_environments(&mut db, Vec::new(), vec![first, second]);

    // The workspace copy of `pkg` shadows the library copy, and `lib1`'s
    // `b` shadows `lib2`'s.
    let default = db.default_environment();
    let packages = default.loadable_packages(&db);
    assert_eq!(packages, vec![second_packages[1], first_packages[1], local]);
    for package in packages {
        let name = package.name(&db);
        assert_eq!(default.package_by_name(&db, name), Some(package));
    }

    // An unresolved environment lists only workspace packages.
    let unresolved = Environment::new(
        &db,
        Some(file_path("proj")),
        EnvironmentStatus::Unresolved,
        None,
        false,
    );
    assert_eq!(unresolved.loadable_packages(&db), vec![local]);
}

#[test]
fn test_file_lists_the_packages_of_its_own_environment() {
    let mut db = TestDb::new();
    let top = script(&db, "proj/a.R", "");
    let nested = script(&db, "proj/sub/b.R", "");
    let outside = script(&db, "elsewhere/c.R", "");
    workspace(&mut db, vec![top, nested], &["proj/sub"]);
    let (lib_a, packages_a) = library(&mut db, "lib_a", &["dplyr", "shared"]);
    let (lib_b, packages_b) = library(&mut db, "lib_b", &["shared", "tidyr"]);
    let (user_lib, user_packages) = library(&mut db, "user", &["usethis"]);
    let root_environment = resolved(&db, "proj", vec![lib_a]);
    let sub_environment = resolved(&db, "proj/sub", vec![lib_b, lib_a]);
    set_environments(&mut db, vec![root_environment, sub_environment], vec![
        user_lib,
    ]);

    let loadable = |file: File| file.environment(&db).loadable_packages(&db);
    assert_eq!(loadable(top), packages_a);
    assert_eq!(loadable(nested), vec![
        packages_a[0],
        packages_b[0],
        packages_b[1],
    ]);
    assert_eq!(loadable(outside), user_packages);
}

#[test]
fn test_two_environments_resolve_one_name_to_different_copies() {
    let mut db = TestDb::new();
    let inside = script(&db, "proj/a.R", "library(dplyr)");
    let outside = script(&db, "elsewhere/b.R", "library(dplyr)");
    workspace(&mut db, vec![inside], &[]);
    let (project_lib, project_packages) = library(&mut db, "proj/renv/library", &["dplyr"]);
    let (user_lib, user_packages) = library(&mut db, "user", &["dplyr"]);
    let project = resolved(&db, "proj", vec![project_lib]);
    set_environments(&mut db, vec![project], vec![user_lib]);

    assert_eq!(inside.environment(&db), project);
    assert_eq!(outside.environment(&db), db.default_environment());
    assert_eq!(inside.imports(&db), &vec![ImportLayer::Package(
        project_packages[0]
    )]);
    assert_eq!(outside.imports(&db), &vec![ImportLayer::Package(
        user_packages[0]
    )]);
}

#[test]
fn test_home_of_library_listed_by_default_is_default() {
    let mut db = TestDb::new();
    workspace(&mut db, Vec::new(), &[]);
    let (shared, shared_packages) = library(&mut db, "shared", &["pkg"]);
    let file = script(&db, "shared/pkg/R/a.R", "");
    file.set_package(&mut db).to(Some(shared_packages[0]));
    shared_packages[0].set_source_files(&mut db, vec![file]);
    let project = resolved(&db, "proj", vec![shared]);
    set_environments(&mut db, vec![project], vec![shared]);

    let default = db.default_environment();
    assert_eq!(shared.home_environment(&db), default);
    assert_eq!(shared_packages[0].environment(&db), default);
    assert_eq!(file.environment(&db), default);
}

#[test]
fn test_home_of_library_listed_only_by_a_project_is_that_project() {
    let mut db = TestDb::new();
    workspace(&mut db, Vec::new(), &["proj/sub"]);
    let (project_lib, project_packages) = library(&mut db, "proj/sub/renv/library", &["pkg"]);
    let (user_lib, _) = library(&mut db, "user", &[]);
    let file = script(&db, "proj/sub/renv/library/pkg/R/a.R", "");
    file.set_package(&mut db).to(Some(project_packages[0]));
    project_packages[0].set_source_files(&mut db, vec![file]);
    let root_environment = resolved(&db, "proj", vec![user_lib]);
    let project = resolved(&db, "proj/sub", vec![project_lib, user_lib]);
    set_environments(&mut db, vec![root_environment, project], vec![user_lib]);

    assert_eq!(project_lib.home_environment(&db), project);
    assert_eq!(project_packages[0].environment(&db), project);
    assert_eq!(file.environment(&db), project);
    assert_eq!(user_lib.home_environment(&db), db.default_environment());
}

#[test]
fn test_home_switches_to_default_when_it_lists_the_library() {
    let mut db = TestDb::new();
    workspace(&mut db, Vec::new(), &[]);
    let (shared, shared_packages) = library(&mut db, "shared", &["pkg"]);
    let project = resolved(&db, "proj", vec![shared]);

    // Only the project lists `shared` at first, so it is the initial home.
    set_environments(&mut db, vec![project], Vec::new());
    assert_eq!(shared.home_environment(&db), project);
    assert_eq!(shared_packages[0].environment(&db), project);

    set_environments(&mut db, vec![project], vec![shared]);
    let default = db.default_environment();
    assert_eq!(shared.home_environment(&db), default);
    assert_eq!(shared_packages[0].environment(&db), default);
}

#[test]
fn test_fetch_demand_keeps_both_copies_of_a_package() {
    let mut db = TestDb::new();
    let top = script(&db, "proj/a.R", "library(dplyr)");
    let nested = script(&db, "proj/sub/b.R", "library(dplyr)");
    workspace(&mut db, vec![top, nested], &["proj/sub"]);
    let (lib_a, packages_a) = library(&mut db, "lib_a", &["base", "dplyr"]);
    let (lib_b, packages_b) = library(&mut db, "lib_b", &["base", "dplyr"]);
    let root_environment = resolved(&db, "proj", vec![lib_a]);
    let sub_environment = resolved(&db, "proj/sub", vec![lib_b]);
    set_environments(&mut db, vec![root_environment, sub_environment], Vec::new());

    // Both copies of `base` come from the environments' default search paths.
    // Each `library(dplyr)` call requests the copy visible to its file.
    assert_eq!(package_fetch_demand(&db), &vec![
        packages_a[0],
        packages_b[0],
        packages_a[1],
        packages_b[1],
    ]);
}

#[test]
fn test_inherited_search_path_tail_expands_in_each_sourcing_files_environment() {
    let mut db = TestDb::new();
    let helper = script(&db, "proj/shared/helper.R", "");
    let top = script(&db, "proj/main.R", "source('shared/helper.R')");
    let nested = script(&db, "proj/sub/main.R", "source('../shared/helper.R')");
    workspace(&mut db, vec![helper, top, nested], &["proj/sub"]);
    let (lib_a, packages_a) = library(&mut db, "lib_a", &["base"]);
    let (lib_b, packages_b) = library(&mut db, "lib_b", &["base"]);
    let root_environment = resolved(&db, "proj", vec![lib_a]);
    let sub_environment = resolved(&db, "proj/sub", vec![lib_b]);
    set_environments(&mut db, vec![root_environment, sub_environment], Vec::new());
    assert_eq!(helper.sourced_by(&db), &vec![top, nested]);

    // The sourcing alternatives a lazy use in the helper walks.
    let offset = append_lazy_use(&mut db, helper, "foo");
    let alternatives = helper.sourcing_alternatives_at(&db, offset);
    let tails: Vec<Option<&ImportLayer>> = alternatives
        .iter()
        .map(|(_, layers)| layers.last().map(|(layer, _)| layer))
        .collect();
    assert_eq!(tails, vec![
        Some(&ImportLayer::Package(packages_a[0])),
        Some(&ImportLayer::Package(packages_b[0])),
    ]);

    // The flattened view has one tail, from the helper's own environment.
    assert_eq!(
        helper.imports(&db).last(),
        Some(&ImportLayer::Package(packages_a[0]))
    );
}

#[test]
fn test_transitively_sourced_file_keeps_each_launchers_search_path_tail() {
    let mut db = TestDb::new();
    // Relative `source()` paths resolve from the environment directory.
    let helper = script(&db, "proj/shared/helper.R", "source('shared/leaf.R')");
    let leaf = script(&db, "proj/shared/leaf.R", "foo()");
    let top = script(&db, "proj/main.R", "source('shared/helper.R')");
    let nested = script(&db, "proj/sub/main.R", "source('../shared/helper.R')");
    workspace(&mut db, vec![helper, leaf, top, nested], &["proj/sub"]);

    // Each library has its own `base` copy defining `foo()`.
    let mut copies = Vec::new();
    let mut roots = Vec::new();
    for dir in ["lib_a", "lib_b"] {
        let base = package(&db, dir, "base", "export(foo)");
        let file = script(&db, &format!("{dir}/base/R/foo.R"), "foo <- function() 1");
        file.set_package(&mut db).to(Some(base));
        base.set_source_files(&mut db, vec![file]);
        let root = library_root(&db, dir);
        root.set_packages(&mut db).to(vec![base]);
        copies.push(file);
        roots.push(root);
    }
    let root_environment = resolved(&db, "proj", vec![roots[0]]);
    let sub_environment = resolved(&db, "proj/sub", vec![roots[1]]);
    set_environments(&mut db, vec![root_environment, sub_environment], Vec::new());
    assert_eq!(leaf.sourced_by(&db), &vec![helper]);

    let offset = append_lazy_use(&mut db, leaf, "foo");
    let definitions: Vec<File> = leaf
        .resolve_at(&db, offset)
        .iter()
        .map(|definition| definition.file(&db))
        .collect();
    assert_eq!(definitions, copies);
}

#[test]
fn test_nested_package_file_resolves_imports_in_the_package_environment() {
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &["proj/pkg/tests"]);
    let local = package(&db, "proj", "pkg", "import(dep)");
    let test = script(&db, "proj/pkg/tests/testthat/test-a.R", "");
    test.set_package(&mut db).to(Some(local));
    local.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![local]);
    let (lib_a, packages_a) = library(&mut db, "lib_a", &["dep", "testthat"]);
    let (lib_b, _) = library(&mut db, "lib_b", &["dep", "testthat"]);
    let package_environment = resolved(&db, "proj", vec![lib_a]);
    let tests_environment = resolved(&db, "proj/pkg/tests", vec![lib_b]);
    // Put `lib_b` first in the merged list as well as in the test file's
    // environment. Neither order should drive the package's imports.
    set_environments(
        &mut db,
        vec![tests_environment, package_environment],
        Vec::new(),
    );

    assert_eq!(test.environment(&db), tests_environment);
    assert_eq!(local.environment(&db), package_environment);
    assert_eq!(test.imports(&db), &vec![
        ImportLayer::Import(packages_a[0]),
        ImportLayer::Package(packages_a[1]),
    ]);
}

#[test]
fn test_testthat_repeat_of_a_depends_skips_the_nested_librarys_copy() {
    // The package's `Depends` attaches `dep` from the package environment.
    // Seeds compare names rather than package identities, so the test file's
    // `library(dep)` is skipped even though its environment resolves `dep`
    // to a different copy. That nested-library copy never enters lookup.
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &["proj/pkg/tests"]);
    let description = file_path("proj/pkg/DESCRIPTION");
    db.insert_file(
        description.as_path().unwrap().to_path_buf(),
        "Package: pkg\nVersion: 1.0.0\nDepends: dep\n".to_string(),
    );
    let local = package(&db, "proj", "pkg", "");
    let test = script(&db, "proj/pkg/tests/testthat/test-a.R", "library(dep)\n");
    test.set_package(&mut db).to(Some(local));
    local.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![local]);
    let (lib_a, packages_a) = library(&mut db, "lib_a", &["dep", "testthat"]);
    let (lib_b, packages_b) = library(&mut db, "lib_b", &["dep"]);
    let package_environment = resolved(&db, "proj", vec![lib_a]);
    let tests_environment = resolved(&db, "proj/pkg/tests", vec![lib_b]);
    set_environments(
        &mut db,
        vec![tests_environment, package_environment],
        Vec::new(),
    );

    assert_eq!(test.environment(&db), tests_environment);
    assert_eq!(
        tests_environment.package_by_name(&db, "dep"),
        Some(packages_b[0])
    );
    assert_eq!(test.imports(&db), &vec![
        ImportLayer::Package(packages_a[0]),
        ImportLayer::Package(packages_a[1]),
    ]);
}

#[test]
fn test_testthat_repeat_of_a_depends_missing_from_the_nested_library_is_not_uninstalled() {
    // Although the tests environment lacks `dep`, `Depends` attaches it
    // from the package environment before the file runs. `library(dep)`
    // is a no-op and must not produce `UninstalledPackage`.
    let (db, test) = testthat_file_without_dep_in_nested_library("Depends: dep\n");
    assert_eq!(test.diagnostics(&db), &[]);
}

#[test]
fn test_testthat_attach_missing_from_the_nested_library_is_uninstalled() {
    let (db, test) = testthat_file_without_dep_in_nested_library("");
    let diagnostics: Vec<(DiagnosticKind, TextRange)> = test
        .diagnostics(&db)
        .iter()
        .map(|diagnostic| (diagnostic.kind(), diagnostic.range()))
        .collect();
    assert_eq!(diagnostics, vec![(
        DiagnosticKind::UninstalledPackage,
        TextRange::new(0.into(), 12.into())
    )]);
}

/// Creates `tests/testthat/test-a.R` with `library(dep)` and appends
/// `description_fields` to the package's `DESCRIPTION`. Only the package
/// environment's library contains `dep`, not the `tests/` environment's.
fn testthat_file_without_dep_in_nested_library(description_fields: &str) -> (TestDb, File) {
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &["proj/pkg/tests"]);
    let description = file_path("proj/pkg/DESCRIPTION");
    db.insert_file(
        description.as_path().unwrap().to_path_buf(),
        format!("Package: pkg\nVersion: 1.0.0\n{description_fields}"),
    );
    let local = package(&db, "proj", "pkg", "");
    let test = script(&db, "proj/pkg/tests/testthat/test-a.R", "library(dep)\n");
    test.set_package(&mut db).to(Some(local));
    local.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![local]);
    let (lib_a, _) = library(&mut db, "lib_a", &["dep", "testthat"]);
    let (lib_b, _) = library(&mut db, "lib_b", &["testthat"]);
    let package_environment = resolved(&db, "proj", vec![lib_a]);
    let tests_environment = resolved(&db, "proj/pkg/tests", vec![lib_b]);
    set_environments(
        &mut db,
        vec![tests_environment, package_environment],
        Vec::new(),
    );

    assert_eq!(test.environment(&db), tests_environment);
    assert_eq!(tests_environment.package_by_name(&db, "dep"), None);
    (db, test)
}

#[test]
fn test_testthat_helper_repeating_an_earlier_helpers_attach_keeps_the_nested_librarys_copy() {
    // `helper-a.R` attaches `p` from the tests library, its own environment,
    // so `helper-b.R`'s `library(p)` is a no-op that leaves that copy in
    // place. Resolving `helper-a.R`'s attach in the package environment
    // instead would put the outer copy, which lacks `f_nested()`, in its
    // place.
    let (mut db, helpers, nested_file) = nested_library_helpers(["library(p)\n", "library(p)\n"]);
    assert_eq!(resolved_files(&mut db, helpers[1], "f_nested"), vec![
        nested_file
    ]);
}

#[test]
fn test_testthat_helpers_later_attach_resolves_in_its_own_environment() {
    // `helper-a.R`'s deferred lookup rewalks `helper-b.R`'s `library(p)` in
    // `helper-b.R`'s environment, the tests library.
    let (mut db, helpers, nested_file) = nested_library_helpers(["", "library(p)\n"]);
    assert_eq!(resolved_files(&mut db, helpers[0], "f_nested"), vec![
        nested_file
    ]);
}

/// `helper-a.R` and `helper-b.R` with the given sources in a package's
/// `tests/testthat/`, whose `tests/` environment has its own copy of `p`
/// exporting `f_nested()`. The package environment's copy of `p` exports
/// nothing. Returns the helpers and the file defining `f_nested()`.
fn nested_library_helpers(sources: [&str; 2]) -> (TestDb, Vec<File>, File) {
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &["proj/pkg/tests"]);
    let local = package(&db, "proj", "pkg", "");
    let helpers: Vec<File> = ["helper-a.R", "helper-b.R"]
        .iter()
        .zip(sources)
        .map(|(name, source)| script(&db, &format!("proj/pkg/tests/testthat/{name}"), source))
        .collect();
    for helper in &helpers {
        helper.set_package(&mut db).to(Some(local));
    }
    local.set_scripts(&mut db).to(helpers.clone());
    root.set_packages(&mut db).to(vec![local]);

    let (lib_a, _) = library(&mut db, "lib_a", &["p", "testthat"]);
    let nested = package(&db, "lib_b", "p", "export(f_nested)");
    let nested_file = script(&db, "lib_b/p/R/f.R", "f_nested <- function() 1\n");
    nested_file.set_package(&mut db).to(Some(nested));
    nested.set_source_files(&mut db, vec![nested_file]);
    let lib_b = library_root(&db, "lib_b");
    lib_b.set_packages(&mut db).to(vec![nested]);

    let package_environment = resolved(&db, "proj", vec![lib_a]);
    let tests_environment = resolved(&db, "proj/pkg/tests", vec![lib_b]);
    set_environments(
        &mut db,
        vec![tests_environment, package_environment],
        Vec::new(),
    );
    assert_eq!(helpers[0].environment(&db), tests_environment);
    assert_eq!(local.environment(&db), package_environment);
    (db, helpers, nested_file)
}

/// The files defining what a lazy use of `name` in `file` resolves to.
fn resolved_files(db: &mut TestDb, file: File, name: &str) -> Vec<File> {
    let offset = append_lazy_use(db, file, name);
    file.resolve_at(db, offset)
        .iter()
        .map(|definition| definition.file(db))
        .collect()
}

#[test]
fn test_unreadable_description_of_the_loading_package_closes_the_gate() {
    // Package code runs after the loader attaches the package's `Depends`.
    // While `pkg`'s own `DESCRIPTION` is unreadable, those are unknown, even
    // though `pkg` itself isn't an attach layer.
    let mut db = TestDb::new();
    let root = workspace(&mut db, Vec::new(), &[]);
    let local = package(&db, "proj", "pkg", "");
    let file = script(&db, "proj/pkg/R/f.R", "f <- function() 1\n");
    file.set_package(&mut db).to(Some(local));
    local.set_source_files(&mut db, vec![file]);
    root.set_packages(&mut db).to(vec![local]);

    let base = described_package(&mut db, "lib", "base", "", "");
    base.set_export_names(&mut db, Some(Vec::new()));
    let lib = library_root(&db, "lib");
    lib.set_packages(&mut db).to(vec![base]);
    let environment = resolved(&db, "proj", vec![lib]);
    set_environments(&mut db, vec![environment], Vec::new());

    for view in [CollationView::Eager, CollationView::Deferred] {
        assert_eq!(
            load_context(&db, file, view).kind,
            LoadKind::Namespace(local)
        );
    }
    let report = |_, _, _: &str| panic!("Unexpected NAMESPACE failure");
    assert!(!file.unknown_names_complete(&db, report));

    let description = file_path("proj/pkg/DESCRIPTION");
    db.insert_file(
        description.as_path().unwrap().to_path_buf(),
        "Package: pkg\nVersion: 1.0.0\n".to_string(),
    );
    local
        .set_description_revision(&mut db)
        .to(FileRevision::from(1u128));
    assert!(file.unknown_names_complete(&db, report));
}

#[test]
fn test_stored_lazy_names_open_the_gate_but_pattern_packages_still_need_exports() {
    // No facts are recorded at the current revision throughout, as after a
    // context reset: stored lazy names count anyway, and a pattern package
    // still needs stored export names.
    let mut db = TestDb::new();
    let file = script(&db, "proj/a.R", "library(plain)\nlibrary(pat)\n");
    workspace(&mut db, vec![file], &[]);
    let base = package(&db, "lib", "base", "");
    base.set_export_names(&mut db, Some(vec![String::from("library")]));
    let plain = described_package(&mut db, "lib", "plain", "export(f)", "");
    let pat = described_package(&mut db, "lib", "pat", "exportPattern('^x')", "");
    for pkg in [plain, pat] {
        pkg.set_has_lazy_data_index(&mut db).to(true);
    }
    let lib = library_root(&db, "lib");
    lib.set_packages(&mut db).to(vec![base, plain, pat]);
    let environment = resolved(&db, "proj", vec![lib]);
    set_environments(&mut db, vec![environment], Vec::new());
    let complete = |db: &TestDb| {
        file.unknown_names_complete(db, |_, _, _: &str| panic!("Unexpected NAMESPACE failure"))
    };

    pat.set_export_names(&mut db, Some(vec![String::from("x1")]));
    pat.set_lazy_data(&mut db, Some(Vec::new()));
    assert!(!complete(&db));

    plain.set_lazy_data(&mut db, Some(vec![String::from("d")]));
    assert_eq!(plain.facts_revision(&db), None);
    assert_eq!(pat.facts_revision(&db), None);
    assert!(complete(&db));

    pat.set_export_names(&mut db, None);
    assert!(!complete(&db));
}

#[test]
fn test_source_path_read_from_a_binding_keeps_the_gate_open() {
    // Unknown source paths suppress the file's unknown-name lints. Reading
    // a known path from a binding must not trigger that suppression.
    let mut db = TestDb::new();
    let literal = script(&db, "proj/literal.R", "source(\"helpers.R\")\n");
    let read = script(&db, "proj/read.R", "a <- \"helpers.R\"\nsource(a)\n");
    let dynamic = script(&db, "proj/dynamic.R", "source(get_path())\n");
    let helpers = script(&db, "proj/helpers.R", "x <- 1\n");
    workspace(&mut db, vec![literal, read, dynamic, helpers], &[]);
    let base = package(&db, "lib", "base", "");
    base.set_export_names(&mut db, Some(vec![String::from("source")]));
    let lib = library_root(&db, "lib");
    lib.set_packages(&mut db).to(vec![base]);
    let environment = resolved(&db, "proj", vec![lib]);
    set_environments(&mut db, vec![environment], Vec::new());
    let complete = |file: File| {
        file.unknown_names_complete(&db, |_, _, _: &str| panic!("Unexpected NAMESPACE failure"))
    };

    assert!(complete(literal));
    assert!(complete(read));
    assert!(!complete(dynamic));
}

#[test]
fn test_source_of_a_file_with_dynamic_exports_closes_the_gate() {
    // `set.R` may bind any name through `assign(nm, f)`, so a name the
    // sourcing file uses may come from it. A function body's dynamic
    // `assign()` runs in its own frame and keeps the gate open.
    let mut db = TestDb::new();
    let dynamic = script(&db, "proj/dynamic.R", "source(\"set.R\")\n");
    let lazy = script(&db, "proj/lazy.R", "source(\"lazy_set.R\")\n");
    let set = script(&db, "proj/set.R", "assign(nm, f)\n");
    let lazy_set = script(&db, "proj/lazy_set.R", "g <- function() assign(nm, f)\n");
    workspace(&mut db, vec![dynamic, lazy, set, lazy_set], &[]);
    let base = package(&db, "lib", "base", "");
    base.set_export_names(
        &mut db,
        Some(vec![String::from("source"), String::from("assign")]),
    );
    let lib = library_root(&db, "lib");
    lib.set_packages(&mut db).to(vec![base]);
    let environment = resolved(&db, "proj", vec![lib]);
    set_environments(&mut db, vec![environment], Vec::new());
    let complete = |file: File| {
        file.unknown_names_complete(&db, |_, _, _: &str| panic!("Unexpected NAMESPACE failure"))
    };

    assert!(!complete(dynamic));
    assert!(complete(lazy));
    // The file's own dynamic `assign()` doesn't hold back its lints.
    assert!(complete(set));
}

/// A package under `dir` whose `DESCRIPTION` lists `depends`, so its
/// `Depends` are known.
fn described_package(
    db: &mut TestDb,
    dir: &str,
    name: &str,
    namespace: &str,
    depends: &str,
) -> Package {
    let description = file_path(&format!("{dir}/{name}/DESCRIPTION"));
    db.insert_file(
        description.as_path().unwrap().to_path_buf(),
        format!("Package: {name}\nVersion: 1.0.0\nDepends: {depends}\n"),
    );
    package(db, dir, name, namespace)
}
