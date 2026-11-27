//! Tests for per-environment package lookup, how files and packages select
//! an environment, and which installed copies enter fetch demand.

use std::collections::HashSet;

use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::file_imports::CollationView;
use crate::package_fetch_demand;
use crate::test_path::file_path;
use crate::tests::test_db::library_root;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::Environment;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::ImportLayer;
use crate::Name;
use crate::Package;
use crate::PackageFiles;
use crate::Root;

/// A package named `name` with its `DESCRIPTION` under `dir`, an empty
/// `NAMESPACE` unless `namespace` is given, and no files.
fn package(db: &TestDb, dir: &str, name: &str, namespace: &str) -> Package {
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

fn script(db: &TestDb, path: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(path),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

fn resolved(db: &TestDb, dir: &str, roots: Vec<Root>) -> Environment {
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
fn set_environments(db: &mut TestDb, workspace: Vec<Environment>, default: Vec<Root>) {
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

fn workspace(db: &mut TestDb, scripts: Vec<File>, dirs: &[&str]) -> Root {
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

    let tails: Vec<Option<&ImportLayer>> = helper
        .imports_by_sourcing_file(&db)
        .iter()
        .map(|layers| layers.last())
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

    let definitions: Vec<File> = leaf
        .resolve(&db, Name::new(&db, "foo"))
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
fn test_testthat_helper_repeating_an_earlier_helpers_attach_keeps_the_nested_librarys_copy() {
    // `helper-a.R` attaches `p` from the tests library, its own environment,
    // so `helper-b.R`'s `library(p)` is a no-op that leaves that copy in
    // place. Resolving `helper-a.R`'s attach in the package environment
    // instead would put the outer copy, which lacks `f_nested()`, in its
    // place.
    let (db, helpers, nested_file) = nested_library_helpers(["library(p)\n", "library(p)\n"]);
    assert_eq!(resolved_files(&db, helpers[1], "f_nested"), vec![
        nested_file
    ]);
}

#[test]
fn test_testthat_helpers_later_attach_resolves_in_its_own_environment() {
    // `helper-a.R`'s deferred lookup rewalks `helper-b.R`'s `library(p)` in
    // `helper-b.R`'s environment, the tests library.
    let (db, helpers, nested_file) = nested_library_helpers(["", "library(p)\n"]);
    assert_eq!(resolved_files(&db, helpers[0], "f_nested"), vec![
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

fn resolved_files(db: &TestDb, file: File, name: &str) -> Vec<File> {
    file.resolve(db, Name::new(db, name))
        .iter()
        .map(|definition| definition.file(db))
        .collect()
}

#[test]
fn test_later_helpers_in_mixed_libraries_leave_the_deferred_band_incomplete() {
    // `helper-a.R` attaches the package library's `p`, which has no
    // `Depends`. The later `helper-b.R` sits in the nested fixture
    // environment, whose `p` depends on `q`, and the later `helper-c.R`
    // attaches `q`, which only the nested library has. Walking the later
    // helpers alone, `helper-b.R`'s `p` attaches the nested `q` and
    // `helper-c.R`'s `library(q)` is a repeat. In `helper-a.R`'s own lookup,
    // its `p` makes `helper-b.R`'s a no-op, so `library(q)` fails in the
    // package library. The deferred band must report that gap.
    let fixture = MixedLibraryHelpers::new(false);
    let db = &fixture.db;
    let helper_a = fixture.helper_a;
    assert!(helper_a
        .cross_file_layers(db, CollationView::Eager)
        .attaches()
        .is_complete());
    assert!(!helper_a
        .cross_file_layers(db, CollationView::Deferred)
        .attaches()
        .is_complete());
    assert_eq!(resolved_files(db, helper_a, "q_fn"), Vec::<File>::new());
}

#[test]
fn test_later_helpers_in_mixed_libraries_cover_the_copy_only_the_own_lookup_attaches() {
    // As above, but the package library also has a `q`. The stored later
    // band attaches the nested `p` and `q`, and `helper-c.R`'s `library(q)`
    // is a repeat there. `helper-a.R`'s own lookup skips `helper-b.R`'s `p`,
    // so `helper-c.R` attaches the package library's `q` instead, which the
    // stored band lacks. The attach coverage must include that copy so its
    // facts are checked.
    let fixture = MixedLibraryHelpers::new(true);
    let db = &fixture.db;
    let helper_a = fixture.helper_a;
    let Some((outer_q, outer_q_file)) = fixture.outer_q else {
        panic!("Expected the package library's `q`");
    };
    let context = helper_a.cross_file_layers(db, CollationView::Deferred);

    let band = context.attaches();
    assert!(band.is_complete());
    assert_eq!(band.layers(), &[
        ImportLayer::Package(fixture.inner_p),
        ImportLayer::Package(fixture.inner_q),
        ImportLayer::Package(fixture.testthat),
    ]);

    let coverage = context.attach_coverage();
    assert!(coverage.is_complete());
    // Coverage promises no order, and lists each package once.
    assert_eq!(coverage.packages().len(), 4);
    assert_eq!(
        coverage.packages().iter().copied().collect::<HashSet<_>>(),
        HashSet::from([fixture.inner_p, fixture.inner_q, outer_q, fixture.testthat])
    );

    // The file-level lookup and the lookup in `g()`'s body both run the own
    // context's rewalk and reach the package library's `q`.
    assert_eq!(resolved_files(db, helper_a, "q_fn"), vec![outer_q_file]);
    let offset = HELPER_A_SOURCE
        .find("q_fn()")
        .map(|offset| TextSize::from(offset as u32));
    let Some(offset) = offset else {
        panic!("Expected a `q_fn()` call");
    };
    assert!(helper_a
        .imports_at(db, offset)
        .contains(&ImportLayer::Package(outer_q)));
}

const HELPER_A_SOURCE: &str = "library(p)\ng <- function() q_fn()\n";

/// Three testthat helpers in `pkg`'s helper collation. `helper-a.R` and
/// `helper-c.R` resolve in the package library `lib_a`, which has a `p`
/// without `Depends` and, when `with_outer_q` is set, a `q` exporting `q_fn`.
/// `helper-b.R` sits in a nested fixture `tests/testthat/` directory and
/// resolves in `lib_b`, whose `p` depends on its `q`, which exports `q_fn`.
///
/// - `helper-a.R`: `library(p)` and a body calling `q_fn()`.
/// - `helper-b.R`: `library(p)`.
/// - `helper-c.R`: `library(q)`.
struct MixedLibraryHelpers {
    db: TestDb,
    helper_a: File,
    testthat: Package,
    inner_p: Package,
    inner_q: Package,
    outer_q: Option<(Package, File)>,
}

impl MixedLibraryHelpers {
    fn new(with_outer_q: bool) -> Self {
        let mut db = TestDb::new();
        let root = workspace(&mut db, Vec::new(), &["proj/pkg/inst/fixture"]);
        let local = described_package(&mut db, "proj", "pkg", "", "");
        let helpers: Vec<File> = [
            ("proj/pkg/tests/testthat/helper-a.R", HELPER_A_SOURCE),
            (
                "proj/pkg/inst/fixture/tests/testthat/helper-b.R",
                "library(p)\n",
            ),
            ("proj/pkg/tests/testthat/helper-c.R", "library(q)\n"),
        ]
        .iter()
        .map(|(path, source)| script(&db, path, source))
        .collect();
        for helper in &helpers {
            helper.set_package(&mut db).to(Some(local));
        }
        local.set_scripts(&mut db).to(helpers.clone());
        root.set_packages(&mut db).to(vec![local]);

        let outer_p = described_package(&mut db, "lib_a", "p", "", "");
        let testthat = described_package(&mut db, "lib_a", "testthat", "", "");
        let mut lib_a_packages = vec![outer_p, testthat];
        let outer_q = with_outer_q.then(|| exporting_q(&mut db, "lib_a"));
        if let Some((package, _)) = outer_q {
            lib_a_packages.push(package);
        }
        let lib_a = library_root(&db, "lib_a");
        lib_a.set_packages(&mut db).to(lib_a_packages);
        let inner_p = described_package(&mut db, "lib_b", "p", "", "q");
        let (inner_q, _) = exporting_q(&mut db, "lib_b");
        let lib_b = library_root(&db, "lib_b");
        lib_b.set_packages(&mut db).to(vec![inner_p, inner_q]);

        let package_environment = resolved(&db, "proj", vec![lib_a]);
        let fixture_environment = resolved(&db, "proj/pkg/inst/fixture", vec![lib_b]);
        set_environments(
            &mut db,
            vec![fixture_environment, package_environment],
            Vec::new(),
        );
        assert_eq!(helpers[0].environment(&db), package_environment);
        assert_eq!(helpers[1].environment(&db), fixture_environment);
        assert_eq!(helpers[2].environment(&db), package_environment);

        Self {
            db,
            helper_a: helpers[0],
            testthat,
            inner_p,
            inner_q,
            outer_q,
        }
    }
}

/// A `q` package under `dir` without `Depends`, exporting `q_fn` from its
/// one source file.
fn exporting_q(db: &mut TestDb, dir: &str) -> (Package, File) {
    let q = described_package(db, dir, "q", "export(q_fn)", "");
    let q_file = script(db, &format!("{dir}/q/R/q.R"), "q_fn <- function() 1\n");
    q_file.set_package(db).to(Some(q));
    q.set_source_files(db, vec![q_file]);
    (q, q_file)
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
