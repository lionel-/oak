use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::all_package_dependencies;
use crate::package_fetch_demand;
use crate::test_path::file_path;
use crate::tests::test_db::default_package;
use crate::tests::test_db::library_root;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Package;
use crate::PackageFiles;

/// Register `names` as installed packages (empty sources) under a single
/// library root. Each `DESCRIPTION` has the fields a source request needs
/// ([`Package::can_request_sources()`]).
fn register_library(db: &mut TestDb, names: &[&str]) {
    let names: Vec<(&str, &str)> = names.iter().map(|name| (*name, "")).collect();
    register_library_with_depends(db, &names);
}

/// Each pair gives a package name and the contents of its `Depends` field.
fn register_library_with_depends(db: &mut TestDb, packages: &[(&str, &str)]) {
    let lib = library_root(&*db, "libs");
    let packages: Vec<Package> = packages
        .iter()
        .map(|(name, depends)| {
            let description_path = file_path(&format!("libs/{name}/DESCRIPTION"));
            db.insert_file(
                description_path.as_path().unwrap().to_path_buf(),
                format!(
                    "Package: {name}\nVersion: 1.0.0\nBuilt: R 4.5.0; ; 2025-01-01; unix\nDepends: {depends}\n"
                ),
            );
            Package::new(
                &*db,
                description_path,
                name.to_string(),
                FileRevision::zero(),
                FileRevision::zero(),
                None,
                None,
                PackageFiles::default(),
                Vec::new(),
            )
        })
        .collect();
    lib.set_packages(db).to(packages);
    set_library_roots(db, vec![lib]);
}

/// Add a workspace root at `proj` holding one script with `contents` injected
/// as the editor override (so the semantic index sees it without disk).
fn workspace_with_script(db: &mut TestDb, contents: &str) {
    let root = workspace_root(&*db, "proj");
    let file = File::new(
        &*db,
        file_path("proj/script.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    );
    root.set_scripts(db).to(vec![file]);
    db.workspace_roots().set_roots(db).to(vec![root]);
}

/// Create a `proj` workspace root with editor overrides for `scripts`.
/// Paths are relative to `proj`.
fn workspace_with_scripts(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(&*db, "proj");
    let files: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| {
            File::new(
                &*db,
                file_path(&format!("proj/{path}")),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

fn package_fetch_demand_names(db: &TestDb) -> Vec<String> {
    package_fetch_demand(db)
        .iter()
        .map(|&pkg| pkg.name(db).clone())
        .collect()
}

fn set_namespace(db: &mut TestDb, name: &str, namespace: &str) {
    let package = default_package(db, name).unwrap();
    let namespace = Namespace::parse(namespace).unwrap();
    package.set_namespace_override(db).to(Some(namespace));
}

fn all_package_dependencies_names(db: &TestDb) -> Vec<String> {
    all_package_dependencies(db)
        .iter()
        .map(|&pkg| pkg.name(db).clone())
        .collect()
}

#[test]
fn test_collects_library_and_namespace_accesses() {
    let mut db = TestDb::new();
    register_library(&mut db, &["foo", "bar", "unused"]);
    workspace_with_script(&mut db, "library(foo)\nbar::thing()\n");

    // `foo` via `library()`, `bar` via `::`; `unused` is installed but never
    // referenced. Sorted by name.
    assert_eq!(all_package_dependencies_names(&db), vec!["bar", "foo"]);
}

#[test]
fn test_collects_internal_namespace_access() {
    let mut db = TestDb::new();
    register_library(&mut db, &["rlang"]);
    workspace_with_script(&mut db, "rlang:::abort()\n");

    assert_eq!(all_package_dependencies_names(&db), vec!["rlang"]);
}

#[test]
fn test_collects_bare_namespace_access() {
    // A `pkg::` still being typed names the package before any symbol follows
    let mut db = TestDb::new();
    register_library(&mut db, &["foo", "bar"]);
    workspace_with_script(&mut db, "foo::\nbar:::\n");

    assert_eq!(all_package_dependencies_names(&db), vec!["bar", "foo"]);
}

#[test]
fn test_collects_imports_and_depends_from_workspace_package() {
    let description = file_path("proj/DESCRIPTION");
    let mut db = TestDb::with_files([(
        description.as_path().unwrap().to_path_buf(),
        "Package: mypkg\nVersion: 1.0.0\nImports: rlang\nDepends: cli\n".to_string(),
    )]);
    register_library(&mut db, &["rlang", "cli", "unused"]);

    let root = workspace_root(&db, "proj");
    let pkg = Package::new(
        &db,
        description,
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // `cli` via `Depends`, `rlang` via `Imports`. The workspace package
    // `mypkg` itself is not included (it resolves to a workspace root).
    assert_eq!(all_package_dependencies_names(&db), vec!["cli", "rlang"]);
}

#[test]
fn test_collects_transitive_depends_of_an_attach() {
    let mut db = TestDb::new();
    register_library_with_depends(&mut db, &[
        ("outer", "mid"),
        ("mid", "inner, ghost"),
        ("inner", "outer"),
        ("accessed", "unused"),
        ("unused", ""),
    ]);
    workspace_with_script(&mut db, "library(outer)\naccessed::f()\n");

    // `accessed::f()` requests `accessed` but does not attach `unused`.
    assert_eq!(all_package_dependencies_names(&db), vec![
        "accessed", "inner", "mid", "outer"
    ]);
    assert_eq!(package_fetch_demand_names(&db), vec![
        "accessed", "inner", "mid", "outer"
    ]);
}

#[test]
fn test_collects_transitive_depends_of_a_workspace_package() {
    let description = file_path("proj/DESCRIPTION");
    let mut db = TestDb::with_files([(
        description.as_path().unwrap().to_path_buf(),
        "Package: mypkg\nVersion: 1.0.0\nImports: imported\nDepends: outer\n".to_string(),
    )]);
    register_library_with_depends(&mut db, &[
        ("outer", "inner"),
        ("inner", ""),
        ("imported", "unused"),
        ("unused", ""),
    ]);

    let root = workspace_root(&db, "proj");
    let pkg = Package::new(
        &db,
        description,
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // `Imports` requests `imported` without expanding its `Depends`.
    assert_eq!(all_package_dependencies_names(&db), vec![
        "imported", "inner", "outer"
    ]);
}

#[test]
fn test_uninstalled_name_is_dropped() {
    let mut db = TestDb::new();
    register_library(&mut db, &["foo"]);
    workspace_with_script(&mut db, "library(ghost)\nfoo::thing()\n");

    // `ghost` has no installed entity to populate, so only `foo` survives.
    assert_eq!(all_package_dependencies_names(&db), vec!["foo"]);
}

#[test]
fn test_workspace_package_self_reference_is_dropped() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "proj");
    let pkg = Package::new(
        &db,
        file_path("proj/DESCRIPTION"),
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let file = File::new(
        &db,
        file_path("proj/R/a.R"),
        FileRevision::zero(),
        Some("mypkg::helper()\n".to_string()),
        Some(pkg),
    );
    pkg.set_source_files(&mut db, vec![file]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // `mypkg::helper` resolves to the workspace package, which already has its
    // source, so it's dropped.
    assert!(all_package_dependencies_names(&db).is_empty());
}

#[test]
fn test_empty_workspace_uses_nothing() {
    let db = TestDb::new();
    assert!(all_package_dependencies_names(&db).is_empty());
}

#[test]
fn test_default_search_path_packages_are_always_available_to_workspace_scripts() {
    let mut db = TestDb::new();
    register_library(&mut db, &[
        "base",
        "datasets",
        "grDevices",
        "graphics",
        "methods",
        "stats",
        "utils",
        "unused",
    ]);
    // A script that attaches nothing and references no package.
    workspace_with_script(&mut db, "1 + 1\n");

    // Every installed default search path package is implicitly available, even
    // though the script never references them. `unused` isn't on the search
    // path and is never referenced, so it drops out.
    assert_eq!(all_package_dependencies_names(&db), vec![
        "base",
        "datasets",
        "grDevices",
        "graphics",
        "methods",
        "stats",
        "utils"
    ]);
}

#[test]
fn test_default_search_path_packages_are_always_available_to_workspace_packages() {
    let description = file_path("proj/DESCRIPTION");
    let mut db = TestDb::with_files([(
        description.as_path().unwrap().to_path_buf(),
        "Package: mypkg\nVersion: 1.0.0\nImports: rlang\n".to_string(),
    )]);
    register_library(&mut db, &["rlang", "base", "stats"]);

    let pkg = Package::new(
        &db,
        description,
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );

    let root = workspace_root(&db, "proj");
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // `mypkg` only declares `rlang` in `Imports` and nothing in `Depends`, but
    // the default search path packages `base` and `stats` are always available
    // even though the `DESCRIPTION` never mentions them.
    assert_eq!(all_package_dependencies_names(&db), vec![
        "base", "rlang", "stats"
    ]);
}

#[test]
fn test_shiny_app_depends_on_shiny_without_a_library_call() {
    // `loadSupport()` attaches `shiny`, so Shiny apps do not call `library(shiny)`.
    // Include its sources so definitions imported from `shiny` resolve.
    let mut db = TestDb::new();
    register_library(&mut db, &["shiny"]);
    workspace_with_scripts(&mut db, &[("app.R", "shinyApp(ui, server)\n")]);

    assert_eq!(all_package_dependencies_names(&db), vec!["shiny"]);
}

#[test]
fn test_shiny_support_files_depend_on_shiny() {
    // `loadSupport()` also sources `global.R` and `R/` files with `shiny` attached.
    let mut db = TestDb::new();
    register_library(&mut db, &["shiny"]);
    workspace_with_scripts(&mut db, &[
        ("app.R", "shinyApp(ui, server)\n"),
        ("global.R", "app_title <- \"Playground\"\n"),
        ("R/greet.R", "greet <- function(who) who\n"),
    ]);

    assert_eq!(all_package_dependencies_names(&db), vec!["shiny"]);
}

#[test]
fn test_non_shiny_workspace_does_not_depend_on_shiny() {
    // Only Shiny's app marker call enables its implicit attach.
    let mut db = TestDb::new();
    register_library(&mut db, &["shiny"]);
    workspace_with_scripts(&mut db, &[("app.R", "1 + 1\n")]);

    assert!(all_package_dependencies_names(&db).is_empty());
}

#[test]
fn test_uninstalled_implicit_attach_is_dropped() {
    // Implicit attachments require an installed package, like explicitly named dependencies.
    let mut db = TestDb::new();
    register_library(&mut db, &["foo"]);
    workspace_with_scripts(&mut db, &[("app.R", "shinyApp(ui, server)\n")]);

    assert!(all_package_dependencies_names(&db).is_empty());
}

#[test]
fn test_testthat_file_depends_on_testthat() {
    // testthat attaches itself while it runs test files, so unqualified expectations
    // need its sources.
    let mut db = TestDb::new();
    register_library(&mut db, &["testthat"]);

    let root = workspace_root(&db, "proj");
    let pkg = Package::new(
        &db,
        file_path("proj/DESCRIPTION"),
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let test = File::new(
        &db,
        file_path("proj/tests/testthat/test-greet.R"),
        FileRevision::zero(),
        Some("expect_equal(1, 1)\n".to_string()),
        Some(pkg),
    );
    pkg.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(all_package_dependencies_names(&db), vec!["testthat"]);
}

#[test]
fn test_loader_attach_brings_its_depends() {
    let mut db = TestDb::new();
    register_library_with_depends(&mut db, &[("testthat", "waldo"), ("waldo", "")]);

    let root = workspace_root(&db, "proj");
    let pkg = Package::new(
        &db,
        file_path("proj/DESCRIPTION"),
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let test = File::new(
        &db,
        file_path("proj/tests/testthat/test-greet.R"),
        FileRevision::zero(),
        Some("expect_equal(1, 1)\n".to_string()),
        Some(pkg),
    );
    pkg.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(package_fetch_demand_names(&db), vec!["testthat", "waldo"]);
}

#[test]
fn test_source_call_between_loose_r_scripts_collects_every_attach() {
    // Layout from https://github.com/posit-dev/positron/issues/15631. A loose
    // `R/` script is standalone, so building `c.R`'s index never reaches `a.R`
    // or `b.R` and no attach is lost to cycle recovery.
    let mut db = TestDb::new();
    register_library(&mut db, &["pkga", "pkgb", "pkgc"]);
    let files = workspace_with_scripts(&mut db, &[
        ("R/a.R", "library(pkga)\nsource(\"R/b.R\")\n"),
        ("R/b.R", "library(pkgb)\n"),
        ("R/c.R", "library(pkgc)\n"),
    ]);

    let _ = files[2].used_packages(&db);

    assert_eq!(all_package_dependencies_names(&db), vec![
        "pkga", "pkgb", "pkgc"
    ]);
}

#[test]
fn test_single_r_file_does_not_panic() {
    // Smoke test for https://github.com/posit-dev/positron/issues/15631#issuecomment-5437414045
    // We couldn't reproduce the reported panic but we keep that test as baseline.
    let mut db = TestDb::new();
    let files = workspace_with_scripts(&mut db, &[("R/test.R", "x <- 1\n")]);

    let _ = all_package_dependencies_names(&db);
    let _ = files[0].used_packages(&db);
    let _ = files[0].imports(&db);
    let _ = files[0].diagnostics(&db);
}

#[test]
fn test_fetch_demand_includes_package_argument_hints_without_attaching() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b", "base", "dep", "donor", "wrapper"]);
    set_namespace(&mut db, "a", "export(x)\nimportFrom(donor, x)\n");
    set_namespace(
        &mut db,
        "wrapper",
        "export(loadNamespace)\nimportFrom(base, loadNamespace)\n",
    );
    let files = workspace_with_scripts(&mut db, &[(
        "script.R",
        r#"
requireNamespace(quietly = TRUE, "a")
f <- function() wrapper::loadNamespace(lib.loc = NULL, package = r"(b)")
base::loadNamespace("notinstalled")
"#,
    )]);

    // The hinted package's re-export sources are fetched too, but none of
    // the hints count as a workspace dependency or a search-path attachment.
    assert_eq!(all_package_dependencies_names(&db), vec!["base", "wrapper"]);
    assert_eq!(package_fetch_demand_names(&db), vec![
        "a", "b", "base", "donor", "wrapper"
    ]);
    assert!(files[0].attached_packages_anywhere(&db).is_empty());

    // With no sources the wrapper's NAMESPACE supplies its route to base.
    // Once its own definition is known, the wrapper no longer gets the
    // donor's argument domain.
    let wrapper = default_package(&db, "wrapper").unwrap();
    let source = File::new(
        &db,
        file_path("libs/wrapper/R/wrapper.R"),
        FileRevision::zero(),
        Some("loadNamespace <- function(package, ...) NULL\n".to_string()),
        Some(wrapper),
    );
    wrapper.set_source_files(&mut db, vec![source]);
    assert_eq!(package_fetch_demand_names(&db), vec![
        "a", "base", "donor", "wrapper"
    ]);

    files[0]
        .set_source_text_override(&mut db)
        .to(Some("loadNamespace('dep')\n".to_string()));
    assert_eq!(package_fetch_demand_names(&db), vec!["base", "dep"]);
}

#[test]
fn test_fetch_demand_skips_package_argument_hints_in_inert_code() {
    let mut db = TestDb::new();
    register_library(&mut db, &[
        "bare",
        "base",
        "livebare",
        "livequalified",
        "quoted",
    ]);
    workspace_with_script(
        &mut db,
        r#"
quote(requireNamespace("bare"))
quote(base::requireNamespace("quoted"))
base::quote(loadNamespace("bare"))
base::quote(base::loadNamespace("quoted"))
f <- function() {
    requireNamespace("livebare")
    base::loadNamespace("livequalified")
}
"#,
    );
    assert_eq!(package_fetch_demand_names(&db), vec![
        "base",
        "livebare",
        "livequalified"
    ]);
}

#[test]
fn test_fetch_demand_matches_named_package_when_other_options_go_to_dots() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "MASS", "ignored"]);
    workspace_with_script(
        &mut db,
        r#"
requireNamespace(package = "MASS", versionCheck = NULL)
requireNamespace(pac = "ignored", "ignored", versionCheck = NULL)
f <- function(...) requireNamespace("ignored", ...)
"#,
    );
    assert_eq!(package_fetch_demand_names(&db), vec!["MASS", "base"]);
}

#[test]
fn test_fetch_demand_keeps_exact_named_strings_despite_partial_or_forwarded_args() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "forwarded", "ignored", "partial"]);
    workspace_with_script(
        &mut db,
        r#"
base::loadNamespace(package = "partial", lib = NULL)
f <- function(...) {
    requireNamespace(..., package = "forwarded")
    requireNamespace(..., "ignored")
}
base::loadNamespace(lib = NULL, "ignored")
"#,
    );
    assert_eq!(package_fetch_demand_names(&db), vec![
        "base",
        "forwarded",
        "partial"
    ]);
}

#[test]
fn test_fetch_demand_treats_tagged_dots_as_forwarded() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "exact", "later", "other"]);
    workspace_with_script(
        &mut db,
        r#"
f <- function(...) base::requireNamespace(quietly = ..., 'later')
g <- function(...) base::requireNamespace(package = ..., 'other')
h <- function(...) base::requireNamespace(quietly = ..., package = 'exact')
"#,
    );
    assert_eq!(package_fetch_demand_names(&db), vec!["base", "exact"]);
}

#[test]
fn test_fetch_demand_decodes_escaped_package_strings() {
    let mut db = TestDb::new();
    register_library(&mut db, &["MASS", "base", "stats"]);
    workspace_with_script(
        &mut db,
        r#"
requireNamespace("\x4dASS")
base::loadNamespace(package = "stat\u0073")
"#,
    );
    assert_eq!(package_fetch_demand_names(&db), vec![
        "MASS", "base", "stats"
    ]);
}

#[test]
fn test_package_argument_hints_skip_uncertain_character_only() {
    let mut db = TestDb::new();
    let files = workspace_with_scripts(&mut db, &[(
        "script.R",
        r#"
base::library(quoted, character.only = FALSE)
base::library("literal", character.only = TRUE)
base::library(package = partial, char = TRUE)
base::library(dynamic, character.only = flag)
f <- function(...) base::library(package = forwarded, ...)
f <- function(...) base::library(package = backticked, `...`)
f <- function(...) base::library(`...`, positional)
f <- function(...) base::library(package = tagged, character.only = `...`)
"#,
    )]);
    // Test the domain hints separately from the existing attach handler.
    assert_eq!(files[0].package_argument_hints(&db), &["literal", "quoted"]);
}

#[test]
fn test_fetch_demand_skips_dynamic_and_shadowed_package_arguments() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "ignored", "selected", "shadow"]);
    set_namespace(&mut db, "shadow", "export(loadNamespace)\n");
    workspace_with_script(
        &mut db,
        r#"
requireNamespace(ignored)
loadNamespace(paste0("ignored"))
loadNamespace(lib.loc = "ignored")
requireNamespace(pac = "ignored", "ignored")
f <- function(...) requireNamespace(..., "ignored")
f <- function(requireNamespace) requireNamespace("ignored")
requireNamespace <- function(...) NULL
requireNamespace("ignored")
library(shadow)
loadNamespace("ignored")
base::requireNamespace("selected")
"#,
    );

    assert_eq!(package_fetch_demand_names(&db), vec![
        "base", "selected", "shadow"
    ]);
}

#[test]
fn test_fetch_demand_includes_the_package_from_a_native_pipe() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "ignored", "selected"]);
    workspace_with_script(&mut db, r#""selected" |> loadNamespace("ignored")"#);
    assert_eq!(package_fetch_demand_names(&db), vec!["base", "selected"]);
}

/// Package hints for a workspace script. The installed package `shadow`
/// exports `loadNamespace()`, and `wrapper` re-exports `base::loadNamespace()`.
fn argument_hints(code: &str) -> Vec<String> {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "shadow", "wrapper"]);
    set_namespace(&mut db, "shadow", "export(loadNamespace)\n");
    set_namespace(
        &mut db,
        "wrapper",
        "export(loadNamespace)\nimportFrom(base, loadNamespace)\n",
    );
    let files = workspace_with_scripts(&mut db, &[("script.R", code)]);
    files[0].package_argument_hints(&db).clone()
}

/// A native pipe and the corresponding ordinary call should give the same
/// package hints, even when the parser recovers from malformed arguments.
#[test]
fn test_native_pipes_hint_like_ordinary_calls() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (piped, ordinary, hints) in [
        (
            r#""a" |> loadNamespace("b")"#,
            r#"loadNamespace("a", "b")"#,
            vec!["a"],
        ),
        (
            r#""a" |> loadNamespace("b", lib.loc = _)"#,
            r#"loadNamespace("b", lib.loc = "a")"#,
            vec!["b"],
        ),
        (
            r#""a" |> loadNamespace("b", package = _)"#,
            r#"loadNamespace("b", package = "a")"#,
            vec!["a"],
        ),
        (
            r#""a" |> loadNamespace(package = )"#,
            r#"loadNamespace("a", package = )"#,
            vec!["a"],
        ),
        (
            r#""a" |> base::loadNamespace()"#,
            r#"base::loadNamespace("a")"#,
            vec!["a"],
        ),
        // The spelling of the input
        (
            r#"r"(a)" |> loadNamespace()"#,
            r#"loadNamespace(r"(a)")"#,
            vec!["a"],
        ),
        (
            r#""\x61" |> loadNamespace()"#,
            r#"loadNamespace("\x61")"#,
            vec!["a"],
        ),
        (
            r#"paste0("a") |> loadNamespace()"#,
            r#"loadNamespace(paste0("a"))"#,
            vec![],
        ),
        // Bare names, and the flag that makes R evaluate them
        ("a |> library()", "library(a)", vec!["a"]),
        ("a |> library(package = _)", "library(package = a)", vec![
            "a",
        ]),
        ("a |> requireNamespace()", "requireNamespace(a)", vec![]),
        (
            "FALSE |> library(a, character.only = _)",
            "library(a, character.only = FALSE)",
            vec!["a"],
        ),
        (
            "TRUE |> library(a, character.only = _)",
            "library(a, character.only = TRUE)",
            vec![],
        ),
        (
            "flag |> library(a, character.only = _)",
            "library(a, character.only = flag)",
            vec![],
        ),
        (
            r#"TRUE |> library("a", character.only = _)"#,
            r#"library("a", character.only = TRUE)"#,
            vec!["a"],
        ),
        (
            "a |> library(character.only = TRUE)",
            "library(a, character.only = TRUE)",
            vec![],
        ),
        // Chains
        (
            r#""a" |> identity() |> loadNamespace()"#,
            r#"loadNamespace(identity("a"))"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace() |> loadNamespace("b", lib.loc = _)"#,
            r#"loadNamespace("b", lib.loc = loadNamespace("a"))"#,
            vec!["a", "b"],
        ),
        // Splices
        (
            r#"f <- function(...) ... |> loadNamespace("a")"#,
            r#"f <- function(...) loadNamespace(..., "a")"#,
            vec![],
        ),
        (
            r#"f <- function(...) ... |> loadNamespace(package = "a", lib.loc = _)"#,
            r#"f <- function(...) loadNamespace(package = "a", lib.loc = ...)"#,
            vec!["a"],
        ),
        (
            r#"f <- function(...) "a" |> loadNamespace(...)"#,
            r#"f <- function(...) loadNamespace("a", ...)"#,
            vec![],
        ),
        (
            r#"f <- function(...) "a" |> loadNamespace(package = _, ...)"#,
            r#"f <- function(...) loadNamespace(package = "a", ...)"#,
            vec!["a"],
        ),
        // Partial names and names with escapes
        (
            r#""a" |> loadNamespace(pack = _)"#,
            r#"loadNamespace(pack = "a")"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace(lib = NULL)"#,
            r#"loadNamespace("a", lib = NULL)"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace(package = _, lib = NULL)"#,
            r#"loadNamespace(package = "a", lib = NULL)"#,
            vec!["a"],
        ),
        (
            r#""a" |> loadNamespace("packag\x65" = _)"#,
            r#"loadNamespace("packag\x65" = "a")"#,
            vec!["a"],
        ),
        (
            r#""a" |> loadNamespace("lib\x2eloc" = NULL)"#,
            r#"loadNamespace("a", "lib\x2eloc" = NULL)"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace(package = _, "lib\x2eloc" = NULL)"#,
            r#"loadNamespace(package = "a", "lib\x2eloc" = NULL)"#,
            vec!["a"],
        ),
        // Unreadable names
        (
            r#""a" |> loadNamespace(package = _, NULL = 1)"#,
            r#"loadNamespace(package = "a", NULL = 1)"#,
            vec![],
        ),
        (
            r#""a" |> requireNamespace(NULL = 1)"#,
            r#"requireNamespace("a", NULL = 1)"#,
            vec![],
        ),
        (
            r#""a" |> requireNamespace(1 = 2)"#,
            r#"requireNamespace("a", 1 = 2)"#,
            vec!["a"],
        ),
        // Calls that R rejects
        (
            r#""a" |> loadNamespace(package = _, package = "b")"#,
            r#"loadNamespace(package = "a", package = "b")"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace(nope = 1)"#,
            r#"loadNamespace("a", nope = 1)"#,
            vec![],
        ),
        // Captured calls
        (
            r#"quote("a" |> loadNamespace())"#,
            r#"quote(loadNamespace("a"))"#,
            vec![],
        ),
        (
            r#"quote("a" |> base::loadNamespace())"#,
            r#"quote(base::loadNamespace("a"))"#,
            vec![],
        ),
        (
            r#""a" |> loadNamespace() |> quote()"#,
            r#"quote(loadNamespace("a"))"#,
            vec![],
        ),
        // Other functions of the same name, and a re-export
        (
            r#"loadNamespace <- function(...) NULL; "a" |> loadNamespace()"#,
            r#"loadNamespace <- function(...) NULL; loadNamespace("a")"#,
            vec![],
        ),
        (
            r#"library(shadow); "a" |> loadNamespace()"#,
            r#"library(shadow); loadNamespace("a")"#,
            vec!["shadow"],
        ),
        (
            r#""a" |> wrapper::loadNamespace()"#,
            r#"wrapper::loadNamespace("a")"#,
            vec!["a"],
        ),
    ] {
        for code in [piped, ordinary] {
            actual.push((code, argument_hints(code)));
            expected.push((code, hints.iter().map(ToString::to_string).collect()));
        }
    }
    assert_eq!(actual, expected);
}

/// When the match omits the pipe input, Oak gives no hints even for a
/// package supplied explicitly by name.
#[test]
fn test_unplaced_pipe_inputs_give_no_hints() {
    for code in [
        r#""a" %>% loadNamespace()"#,
        r#""a" %>% loadNamespace("b")"#,
        r#""a" %>% loadNamespace(package = "b")"#,
        "a %>% library()",
        r#""a" |> loadNamespace(_)"#,
        r#""a" |> loadNamespace(package = "b", _)"#,
        r#""a" |> loadNamespace(package = "b", lib.loc = f(_))"#,
        r#""a" |> loadNamespace(package = _, lib.loc = _)"#,
        r#"(|> loadNamespace("b"))"#,
    ] {
        assert_eq!((code, argument_hints(code)), (code, vec![]));
    }
}

#[test]
fn test_fetch_demand_follows_reexport_chain() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b", "c", "unused"]);
    workspace_with_script(&mut db, "a::x()\n");
    set_namespace(&mut db, "a", "export(x)\nimportFrom(b, x)\n");
    set_namespace(&mut db, "b", "export(x)\nimportFrom(c, x)\n");
    set_namespace(&mut db, "c", "export(x)\n");

    assert_eq!(all_package_dependencies_names(&db), vec!["a"]);
    assert_eq!(package_fetch_demand_names(&db), vec!["a", "b", "c"]);
}

#[test]
fn test_fetch_demand_terminates_on_reexport_cycle() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b"]);
    workspace_with_script(&mut db, "a::x()\n");
    set_namespace(&mut db, "a", "export(x)\nimportFrom(b, x)\n");
    set_namespace(&mut db, "b", "export(x)\nimportFrom(a, x)\n");

    assert_eq!(package_fetch_demand_names(&db), vec!["a", "b"]);
}

#[test]
fn test_fetch_demand_skips_imports_that_are_not_reexported() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b"]);
    workspace_with_script(&mut db, "a::x()\n");
    // The imported `z` is not exported, and `ghost` is not installed.
    set_namespace(
        &mut db,
        "a",
        "export(x)\nexport(y)\nimportFrom(b, z)\nimportFrom(ghost, y)\n",
    );

    assert_eq!(package_fetch_demand_names(&db), vec!["a"]);
}

fn is_pending(db: &TestDb, name: &str) -> bool {
    default_package(db, name).unwrap().is_pending(db)
}

#[test]
fn test_demanded_package_without_sources_is_pending_while_fetching_is_possible() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "src", "unused"]);
    workspace_with_script(&mut db, "a::x()\n");
    set_namespace(&mut db, "a", "export(x)\nimportFrom(src, x)\n");

    assert!(!is_pending(&db, "a"));

    db.package_jobs()
        .set_sources_may_be_fetched(&mut db)
        .to(true);
    assert!(is_pending(&db, "a"));
    assert!(is_pending(&db, "src"));
    assert!(!is_pending(&db, "unused"));

    // Settlement follows the edit without a host writing job state.
    let script = db.workspace_roots().roots(&db)[0].scripts(&db)[0];
    script
        .set_source_text_override(&mut db)
        .to(Some("unused::y()\n".to_string()));
    assert!(!is_pending(&db, "a"));
    assert!(is_pending(&db, "unused"));
}

#[test]
fn test_sources_or_a_failed_fetch_at_the_current_revision_settle() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b"]);
    workspace_with_script(&mut db, "a::x()\nb::y()\n");
    db.package_jobs()
        .set_sources_may_be_fetched(&mut db)
        .to(true);

    let a = default_package(&db, "a").unwrap();
    let b = default_package(&db, "b").unwrap();
    let current = Some(FileRevision::zero());
    let stale = Some(FileRevision::from(1));

    a.set_sources_revision(&mut db).to(stale);
    b.set_sources_failed_revision(&mut db).to(stale);
    assert!(a.is_pending(&db));
    assert!(b.is_pending(&db));

    a.set_sources_revision(&mut db).to(current);
    b.set_sources_failed_revision(&mut db).to(current);
    assert!(!a.is_pending(&db));
    assert!(!b.is_pending(&db));
}

#[test]
fn test_fetch_running_after_disable_keeps_package_unsettled() {
    // With no demand and fetching disabled, only a fetch marker at the
    // current revision keeps `a` unsettled.
    let mut db = TestDb::new();
    register_library(&mut db, &["a"]);
    let a = default_package(&db, "a").unwrap();
    assert!(!a.is_pending(&db));

    a.set_fetch_running_after_disable(&mut db)
        .to(Some(FileRevision::from(1)));
    assert!(!a.is_pending(&db));

    a.set_fetch_running_after_disable(&mut db)
        .to(Some(FileRevision::zero()));
    assert!(a.is_pending(&db));
}

#[test]
fn test_package_without_facts_is_pending_while_facts_may_be_computed() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b"]);
    let a = default_package(&db, "a").unwrap();
    let b = default_package(&db, "b").unwrap();
    assert!(!a.is_pending(&db));

    db.package_jobs()
        .set_facts_may_be_computed(&mut db)
        .to(true);
    assert!(a.is_pending(&db));

    let current = Some(FileRevision::zero());
    let stale = Some(FileRevision::from(1));
    a.set_facts_revision(&mut db).to(stale);
    b.set_facts_failed_revision(&mut db).to(stale);
    assert!(a.is_pending(&db));
    assert!(b.is_pending(&db));

    a.set_facts_revision(&mut db).to(current);
    b.set_facts_failed_revision(&mut db).to(current);
    assert!(!a.is_pending(&db));
    assert!(!b.is_pending(&db));
}

#[test]
fn test_workspace_package_is_never_unsettled() {
    let mut db = TestDb::new();
    let package = Package::new(
        &db,
        file_path("proj/wpkg/DESCRIPTION"),
        String::from("wpkg"),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let root = workspace_root(&db, "proj");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    db.package_jobs()
        .set_facts_may_be_computed(&mut db)
        .to(true);
    db.package_jobs()
        .set_sources_may_be_fetched(&mut db)
        .to(true);
    package
        .set_fetch_running_after_disable(&mut db)
        .to(Some(FileRevision::zero()));

    assert!(!package.is_pending(&db));
}

#[test]
fn test_package_without_source_request_fields_is_settled() {
    let mut db = TestDb::new();
    register_library(&mut db, &["a", "b"]);
    let description_path = file_path("libs/a/DESCRIPTION");
    db.insert_file(
        description_path.as_path().unwrap().to_path_buf(),
        String::from("Package: a\nVersion: 1.0.0\n"),
    );
    workspace_with_script(&mut db, "a::x()\nb::y()\n");
    db.package_jobs()
        .set_sources_may_be_fetched(&mut db)
        .to(true);

    let a = default_package(&db, "a").unwrap();
    let b = default_package(&db, "b").unwrap();
    assert!(!a.can_request_sources(&db));
    assert!(b.can_request_sources(&db));
    assert!(!a.is_pending(&db));
    assert!(b.is_pending(&db));
}

#[test]
fn unidentified_environment_keeps_package_argument_hints() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "one", "two"]);
    let files = workspace_with_scripts(&mut db, &[(
        "main.R",
        r#"with(df, requireNamespace("one"))
evalq(requireNamespace("two"), e)"#,
    )]);
    assert_eq!(files[0].package_argument_hints(&db), &["one", "two"]);
    assert_eq!(package_fetch_demand_names(&db), vec!["base", "one", "two"]);
}

#[test]
fn a_possible_deferred_mask_withholds_the_argument_domain_and_fetch_hint() {
    let mut db = TestDb::new();
    register_library(&mut db, &["base", "mask", "hint"]);
    set_namespace(&mut db, "mask", "export(loadNamespace)");
    let file = workspace_with_scripts(&mut db, &[(
        "main.R",
        "if (flag) library(mask); run <- function() loadNamespace('hint')",
    )])[0];
    assert_eq!(file.package_argument_hints(&db), &["mask"]);
    assert_eq!(package_fetch_demand_names(&db), ["base", "mask"]);
    set_namespace(&mut db, "mask", "export(other)");
    assert_eq!(file.package_argument_hints(&db), &["hint", "mask"]);
    assert_eq!(package_fetch_demand_names(&db), ["base", "hint", "mask"]);
}
