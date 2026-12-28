use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::package_fetch_demand;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::SupplierEvidence;
use oak_db::SupplierOutcome;
use oak_db::TypedSupplier;
use oak_ide::callee_description;
use oak_ide::callee_help;
use oak_ide::documentation_target;
use oak_ide::goto_definition;
use oak_ide::namespace_documentation_target;
use oak_ide::static_hover;
use oak_ide::static_signature_help;
use oak_ide::visible_name_documentation;
use oak_ide::BindingOwner;
use oak_ide::DocumentationLookup;
use oak_ide::DocumentingPackage;
use oak_ide::VisibleNameDocumentation;
use oak_package_metadata::namespace::Namespace;
use oak_package_metadata::tests::temp_palmerpenguin;
use oak_scan::DbScan;
use oak_semantic::Resolver;
use oak_semantic::SemanticModel;
use oak_semantic::Type;
use salsa::Setter;

use crate::support::default_package;
use crate::support::install_described_library_packages;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
use crate::support::install_workspace_package;
use crate::support::install_workspace_package_files;
use crate::support::last_unqualified_offset;
use crate::support::lib_url;
use crate::support::offset_of;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;
use crate::support::workspace_url;

// Ignore earlier definitions and uses, and skip the `name` in `pkg::name`
// so the range spans the whole name expression.
fn lookup(db: &OakDatabase, file: File, expression: &str) -> DocumentationLookup {
    let start = last_unqualified_offset(db, file, expression);
    let range = TextRange::at(start, TextSize::from(expression.len() as u32));
    documentation_target(db, file, range)
}

fn definition_count(db: &OakDatabase, file: File, expression: &str) -> usize {
    let start = last_unqualified_offset(db, file, expression);
    Resolver::new(db)
        .resolve_at(file, start)
        .into_definitions()
        .len()
}

fn target(db: &OakDatabase, file: File, expression: &str) -> Option<Vec<DocumentingPackage>> {
    lookup(db, file, expression)
        .page_target()
        .cloned()
        .map(|target| target.packages().to_vec())
}

fn package(db: &OakDatabase, name: &str) -> Package {
    default_package(db, name).unwrap()
}

fn set_package_namespace(db: &mut OakDatabase, package: &str, text: &str) {
    let package = default_package(db, package).unwrap();
    let namespace = Namespace::parse(text).unwrap();
    package.set_namespace_override(db).to(Some(namespace));
}

#[test]
fn test_namespace_access_uses_written_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["exported"],
        "a.R",
        "exported <- function(x) NULL\ninternal <- 1\n",
    );
    install_library_package_files(&mut db, "pending", &["foo"], &[]);
    let pkg = package(&db, "pkg");
    let pending = package(&db, "pending");
    let file = upsert(
        &mut db,
        "test.R",
        "pkg::exported\npkg:::internal\npkg::typo\npending::foo\n",
    );

    let installed = Some(vec![DocumentingPackage::Installed(pkg)]);
    assert_eq!(target(&db, file, "pkg::exported"), installed);
    assert_eq!(target(&db, file, "pkg:::internal"), installed);
    // Help lookup, not name resolution, checks whether the page exists.
    assert_eq!(target(&db, file, "pkg::typo"), installed);

    let lookup = lookup(&db, file, "pending::foo");
    assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(pending)
    ]);
    assert_eq!(lookup.packages(), vec![pending]);
}

#[test]
fn test_namespace_access_to_unknown_package_has_no_target() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "nopkg::f()\n");

    assert_eq!(
        lookup(&db, file, "nopkg::f"),
        DocumentationLookup::default()
    );
}

#[test]
fn test_namespace_access_to_workspace_package() {
    let mut db = OakDatabase::new();
    install_workspace_package(&mut db, "pkg", &["foo"], "foo.R", "foo <- function() 1\n");
    let pkg = package(&db, "pkg");
    let file = upsert(&mut db, "test.R", "pkg::foo()\n");

    let lookup = lookup(&db, file, "pkg::foo");
    assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Workspace(pkg)
    ]);
    assert_eq!(lookup.packages(), vec![]);
}

#[test]
fn test_function_local_binding_has_no_target() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\ng <- function() {\n  f <- function(b) NULL\n  f()\n}\nh <- function(f) f()\n",
    );

    // The local function shadows `pkg::f()`.
    let start = file.source_text(&db).find("  f()").unwrap() as u32 + 2;
    let range = TextRange::at(TextSize::from(start), TextSize::from(1));
    assert_eq!(
        documentation_target(&db, file, range)
            .page_target()
            .cloned(),
        None
    );

    // The last `f` is a parameter use, not a package binding.
    assert_eq!(target(&db, file, "f"), None);
}

#[test]
fn test_function_local_binding_in_package_has_no_target() {
    let mut db = OakDatabase::new();
    let file = install_workspace_package(
        &mut db,
        "pkg",
        &["f"],
        "f.R",
        "f <- function() {\n  helper <- function() 1\n  helper()\n}\n",
    );

    assert_eq!(target(&db, file, "helper"), None);
}

#[test]
fn test_definition_in_workspace_package() {
    let mut db = OakDatabase::new();
    let files = install_workspace_package_files(&mut db, "pkg", &["foo"], &[
        ("a.R", "foo <- function(x) NULL\n"),
        ("b.R", "g <- function() foo()\n"),
    ]);
    let pkg = package(&db, "pkg");
    let script = upsert(&mut db, "test.R", "library(pkg)\nfoo()\n");

    let workspace = Some(vec![DocumentingPackage::Workspace(pkg)]);
    assert_eq!(target(&db, files[1], "foo"), workspace);
    assert_eq!(target(&db, script, "foo"), workspace);
}

#[test]
fn test_definition_in_fetched_sources() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    let pkg = package(&db, "pkg");
    let file = upsert(&mut db, "test.R", "library(pkg)\nfoo()\n");

    let lookup = lookup(&db, file, "foo");
    assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(pkg)
    ]);
    assert_eq!(lookup.packages(), vec![pkg]);
}

#[test]
fn test_alias_and_non_function_definitions_have_targets() {
    // Help covers bindings without usable formals.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["f", "g", "h"],
        "a.R",
        "f <- function(x) NULL\ng <- f\nh <- .Primitive(\"h\")\n",
    );
    let pkg = package(&db, "pkg");
    let file = upsert(&mut db, "test.R", "library(pkg)\ng()\nh()\n");

    let installed = Some(vec![DocumentingPackage::Installed(pkg)]);
    assert_eq!(target(&db, file, "g"), installed);
    assert_eq!(target(&db, file, "h"), installed);
}

#[test]
fn test_several_definitions_in_one_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["f"],
        "f.R",
        "if (cond) f <- function(a) 1 else f <- function(b) 2\n",
    );
    let pkg = package(&db, "pkg");
    let file = upsert(&mut db, "test.R", "library(pkg)\nf()\n");

    assert_eq!(
        target(&db, file, "f"),
        Some(vec![DocumentingPackage::Installed(pkg)])
    );
}

#[test]
fn test_definition_in_script_has_no_target() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\nf <- function(b) NULL\nf()\nif (cond) g <- 1\ng()\n",
    );

    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(target(&db, file, "g"), None);
}

/// Both sites reach the call. A script binding rules out package ownership.
#[test]
fn test_conditional_script_definition_in_front_of_a_package_includes_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\nif (cond) f <- function(b) NULL\nf()\n",
    );

    assert_eq!(definition_count(&db, file, "f"), 2);
    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(callee_formals(&db, file, "f"), None);
}

#[test]
fn test_attached_package_without_sources() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["foo"], &[]);
    install_library_package_files(&mut db, "other", &["bar"], &[]);
    let pkg = package(&db, "pkg");
    let other = package(&db, "other");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\nlibrary(other)\nfoo()\nunknown()\n",
    );

    // `other` is consulted first but doesn't export `foo`.
    let lookup_foo = lookup(&db, file, "foo");
    assert_eq!(lookup_foo.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(pkg)
    ]);
    assert_eq!(lookup_foo.packages(), vec![other, pkg]);

    let lookup_unknown = lookup(&db, file, "unknown");
    assert_eq!(lookup_unknown.page_target().cloned(), None);
    assert_eq!(lookup_unknown.packages(), vec![other, pkg]);
}

#[test]
fn test_attach_after_cursor_is_not_consulted() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["foo"], &[]);
    let file = upsert(&mut db, "test.R", "foo()\nlibrary(pkg)\n");

    assert_eq!(lookup(&db, file, "foo"), DocumentationLookup::default());
}

#[test]
fn test_lazy_data_alone_has_no_bare_target() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &[], &[]);
    let pkg = package(&db, "pkg");
    pkg.set_lazy_data(&mut db, vec![String::from("dataset")]);
    let file = upsert(&mut db, "test.R", "library(pkg)\ndataset\npkg::dataset\n");

    // An attached dataset stops a value read. Only the qualified name
    // gives a documentation target.
    assert_eq!(target(&db, file, "dataset"), None);
    assert_eq!(
        target(&db, file, "pkg::dataset"),
        Some(vec![DocumentingPackage::Installed(pkg)])
    );

    install_base_without_sources(&mut db);
    assert_eq!(target(&db, file, "dataset"), None);
}

#[test]
fn test_nothing_attached_consults_default_search_path() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "utils", &["head"], &[]);
    install_library_package(
        &mut db,
        "base",
        &[],
        "base.R",
        "paste <- function(...) NULL\n",
    );
    let utils = package(&db, "utils");
    let base = package(&db, "base");
    let file = upsert(&mut db, "test.R", "head()\npaste()\n");

    let lookup_head = lookup(&db, file, "head");
    assert_eq!(lookup_head.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(utils)
    ]);
    // `utils` exports `head`, so the walk stops before `base`.
    assert_eq!(lookup_head.packages(), vec![utils]);

    assert_eq!(
        target(&db, file, "paste"),
        Some(vec![DocumentingPackage::Installed(base)])
    );
}

#[test]
fn test_base_without_sources_is_the_fallback() {
    // Without a `NAMESPACE` or indexed files, `base` has no known exports.
    // Help lookup checks whether the name has a page.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "utils", &["head"], &[]);
    install_library_package_files(&mut db, "base", &[], &[]);
    let utils = package(&db, "utils");
    let base = package(&db, "base");
    let file = upsert(&mut db, "test.R", "paste()\nhead()\n");

    let lookup_paste = lookup(&db, file, "paste");
    assert_eq!(lookup_paste.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(base)
    ]);
    assert_eq!(lookup_paste.packages(), vec![utils, base]);

    // Known exports take precedence over the `base` fallback.
    assert_eq!(
        target(&db, file, "head"),
        Some(vec![DocumentingPackage::Installed(utils)])
    );
}

#[test]
fn test_base_with_only_primitive_stubs_is_the_fallback() {
    // Generated stubs cover primitives only, so `base`'s other exports are
    // still unknown.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "base", &[], &[]);
    let base = package(&db, "base");
    let stubs = File::new(
        &db,
        FilePath::from_url(&lib_url("base/primitives.R")),
        FileRevision::zero(),
        Some(String::from("sum <- function(..., na.rm = FALSE) NULL\n")),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![stubs]);
    let file = upsert(&mut db, "test.R", "paste()\nsum()\n");

    let installed = Some(vec![DocumentingPackage::Installed(base)]);
    assert_eq!(target(&db, file, "paste"), installed);
    assert_eq!(target(&db, file, "sum"), installed);
}

#[test]
fn test_base_fallback_target_is_a_guess_unless_a_stub_defines_the_name() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "utils", &["head"], &[]);
    let base = install_base_without_sources(&mut db);
    let stubs = File::new(
        &db,
        FilePath::from_url(&lib_url("base/primitives.R")),
        FileRevision::zero(),
        Some(String::from("sum <- function(..., na.rm = FALSE) NULL\n")),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![stubs]);
    let file = upsert(&mut db, "test.R", "paste()\nsum()\nhead()\nbase::paste()\n");

    // A guess is a page target without a package target.
    let is_guess = |db: &OakDatabase, expression| {
        let lookup = lookup(db, file, expression);
        lookup.page_target().is_some() && lookup.package_target().is_none()
    };
    assert!(is_guess(&db, "paste"));
    assert!(!is_guess(&db, "sum"));
    // A guess tells nothing about who owns the binding.
    assert_eq!(
        lookup(&db, file, "paste").owner().clone(),
        BindingOwner::Unknown
    );
    assert_eq!(
        lookup(&db, file, "sum").owner().clone(),
        BindingOwner::Packages(vec![String::from("base")])
    );
    assert!(!is_guess(&db, "head"));
    assert!(!is_guess(&db, "base::paste"));

    // Export-name metadata makes the `base` target definite without sources.
    base.set_export_names(&mut db, Some(vec![String::from("paste")]));
    assert!(!is_guess(&db, "paste"));
}

#[test]
fn test_user_code_owns_local_and_script_definitions() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\napply_one <- function(callback) callback()\nouter <- function() {\n  helper <- make()\n  helper()\n}\nadder <- make_adder(1)\nadder()\nif (cond) f <- function(b) NULL\nf()\npkg::f()\nunknown()\n",
    );

    let owner = |expression| lookup(&db, file, expression).owner().clone();
    assert_eq!(owner("callback"), BindingOwner::UserCode);
    assert_eq!(owner("helper"), BindingOwner::UserCode);
    assert_eq!(owner("adder"), BindingOwner::UserCode);
    assert_eq!(owner("f"), BindingOwner::UserCode);
    assert_eq!(
        owner("pkg::f"),
        BindingOwner::Packages(vec![String::from("pkg")])
    );
    assert_eq!(owner("unknown"), BindingOwner::Unknown);
}

#[test]
fn test_package_definitions_are_owned_by_their_package() {
    let mut db = OakDatabase::new();
    let files = install_workspace_package_files(&mut db, "pkg", &["foo"], &[
        ("a.R", "foo <- make_foo()\n"),
        ("b.R", "g <- function() foo()\n"),
    ]);
    install_library_package(
        &mut db,
        "lib",
        &["bar"],
        "bar.R",
        "bar <- function(x) NULL\n",
    );
    let script = upsert(&mut db, "test.R", "library(lib)\nbar()\n");

    assert_eq!(
        lookup(&db, files[1], "foo").owner().clone(),
        BindingOwner::Packages(vec![String::from("pkg")])
    );
    assert_eq!(
        lookup(&db, script, "bar").owner().clone(),
        BindingOwner::Packages(vec![String::from("lib")])
    );
}

#[test]
fn test_unknown_name_with_base_sources_has_no_target() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "base",
        &[],
        "base.R",
        "paste <- function(...) NULL\n",
    );
    let base = package(&db, "base");
    let file = upsert(&mut db, "test.R", "unknown()\n");

    let lookup = lookup(&db, file, "unknown");
    assert_eq!(lookup.page_target().cloned(), None);
    assert_eq!(lookup.packages(), vec![base]);
}

#[test]
fn test_packages_from_conditional_attaches_list_both_targets() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "a", &["f"], "f.R", "f <- function(a) NULL\n");
    install_library_package(&mut db, "b", &["f"], "f.R", "f <- function(b) NULL\n");
    // `helpers.R` can run with either package attached, so both definitions
    // reach `f()`.
    let main_a = upsert(
        &mut db,
        "main_a.R",
        "if (use_a) {\n  library(a)\n  source(\"helpers.R\")\n}\n",
    );
    let main_b = upsert(
        &mut db,
        "main_b.R",
        "if (use_b) {\n  library(b)\n  source(\"helpers.R\")\n}\n",
    );
    let helpers = upsert(&mut db, "helpers.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![main_a, main_b, helpers]);

    assert_eq!(definition_count(&db, helpers, "f"), 2);
    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "a")),
            DocumentingPackage::Installed(package(&db, "b"))
        ])
    );
}

/// Places `a.R`, `b.R`, `mid.R` and `leaf.R` in the workspace, where `a.R`
/// and `b.R` source `mid.R`, which sources `leaf.R` with the use `f()`.
/// Returns `leaf.R`.
fn grandparent_fixture(db: &mut OakDatabase, a_text: &str, b_text: &str) -> File {
    let a = upsert(db, "a.R", a_text);
    let b = upsert(db, "b.R", b_text);
    let mid = upsert(db, "mid.R", "source(\"leaf.R\")\n");
    let leaf = upsert(db, "leaf.R", "f()\n");
    place_in_workspace_scripts(db, vec![a, b, mid, leaf]);
    leaf
}

/// The index cannot tell that the two grandparents cover all runs. Goto
/// also lists the package, but both script definitions count for ownership.
#[test]
fn test_grandparent_definitions_in_front_of_a_package_include_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let leaf = grandparent_fixture(
        &mut db,
        "library(pkg)\nf <- function(b) NULL\nsource(\"mid.R\")\n",
        "library(pkg)\nf <- function(c) NULL\nsource(\"mid.R\")\n",
    );

    assert_eq!(definition_count(&db, leaf, "f"), 3);
    assert_eq!(target(&db, leaf, "f"), None);
}

/// Goto lists both the script binding above the fan-in and the package.
#[test]
fn test_definition_above_a_fan_in_includes_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let top = upsert(
        &mut db,
        "top.R",
        "library(pkg)\nf <- function(b) NULL\nsource(\"a.R\")\nsource(\"b.R\")\n",
    );
    let a = upsert(&mut db, "a.R", "source(\"mid.R\")\n");
    let b = upsert(&mut db, "b.R", "source(\"mid.R\")\n");
    let mid = upsert(&mut db, "mid.R", "source(\"leaf.R\")\n");
    let leaf = upsert(&mut db, "leaf.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![top, a, b, mid, leaf]);

    assert_eq!(definition_count(&db, leaf, "f"), 2);
    assert_eq!(target(&db, leaf, "f"), None);
}

#[test]
fn test_grandparent_definitions_without_a_package_are_user_code() {
    let mut db = OakDatabase::new();
    let leaf = grandparent_fixture(
        &mut db,
        "f <- function(b) NULL\nsource(\"mid.R\")\n",
        "f <- function(c) NULL\nsource(\"mid.R\")\n",
    );

    assert_eq!(definition_count(&db, leaf, "f"), 2);
    assert_eq!(target(&db, leaf, "f"), None);
    assert_eq!(lookup(&db, leaf, "f").owner(), &BindingOwner::UserCode);
}

/// One grandparent defines the name and the other reaches the package.
#[test]
fn test_one_grandparent_definition_in_front_of_a_package_includes_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let leaf = grandparent_fixture(
        &mut db,
        "library(pkg)\nf <- function(b) NULL\nsource(\"mid.R\")\n",
        "library(pkg)\nsource(\"mid.R\")\n",
    );

    assert_eq!(definition_count(&db, leaf, "f"), 2);
    assert_eq!(target(&db, leaf, "f"), None);
}

/// The grandparent can define `f` before or after sourcing `mid.R`.
#[test]
fn test_lazily_sourcing_grandparent_definition_includes_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let a = upsert(
        &mut db,
        "a.R",
        "library(pkg)\ng <- function() source(\"mid.R\")\nf <- function(b) NULL\n",
    );
    let mid = upsert(&mut db, "mid.R", "source(\"leaf.R\")\n");
    let leaf = upsert(&mut db, "leaf.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![a, mid, leaf]);

    assert_eq!(definition_count(&db, leaf, "f"), 2);
    assert_eq!(target(&db, leaf, "f"), None);
}

/// The package grandparent's load context lifts `base` possible into
/// `leaf.R`, and the search path's own `base` still ends the path.
#[test]
fn test_possible_base_from_a_package_grandparent_keeps_the_definite_base() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "base",
        &["foo", "source"],
        "base.R",
        "foo <- function() 0\n",
    );
    install_workspace_package(&mut db, "mypkg", &[], "a.R", "source('mid.R')\n");
    let root = db.workspace_roots().roots(&db)[0];
    let script = |db: &OakDatabase, name: &str, text: &str| {
        File::new(
            db,
            FilePath::from_url(&workspace_url(&format!("mypkg/{name}"))),
            FileRevision::zero(),
            Some(text.to_string()),
            None,
        )
    };
    let b = script(&db, "b.R", "source('mid.R')\n");
    let mid = script(&db, "mid.R", "source('leaf.R')\n");
    let leaf = script(&db, "leaf.R", "foo()\n");
    root.set_scripts(&mut db).to(vec![b, mid, leaf]);
    assert_eq!(mid.sourced_by(&db).len(), 2);

    let report = Resolver::new(&db)
        .suppliers_at(leaf, TextSize::from(0))
        .unwrap();
    let definite: Vec<bool> = report
        .paths
        .iter()
        .map(|path| {
            path.suppliers
                .iter()
                .any(|supplier| supplier.outcome == SupplierOutcome::EndsPath)
        })
        .collect();
    assert_eq!(definite, vec![true, true, true]);
    assert_eq!(
        leaf.untyped_supplying_package_at(&db, TextSize::from(0))
            .as_deref(),
        Some("base")
    );
}

/// Known limit: grandparent attaches are lifted as certain, so `pkg` answers
/// although `f` is unbound on `b.R`'s runs.
#[test]
fn test_one_grandparent_attaching_the_package_answers_from_the_package() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let pkg = package(&db, "pkg");
    let leaf = grandparent_fixture(
        &mut db,
        "library(pkg)\nsource(\"mid.R\")\n",
        "source(\"mid.R\")\n",
    );

    assert_eq!(definition_count(&db, leaf, "f"), 1);
    assert_eq!(
        target(&db, leaf, "f"),
        Some(vec![DocumentingPackage::Installed(pkg)])
    );
}

fn reexport_fixture(sources: bool) -> (OakDatabase, File, Package, Package) {
    let mut db = OakDatabase::new();
    if sources {
        install_library_package(
            &mut db,
            "source",
            &["foo"],
            "foo.R",
            "foo <- function(x) NULL\n",
        );
    } else {
        install_library_package_files(&mut db, "source", &["foo"], &[]);
    }
    install_library_package_files(&mut db, "reexport", &[], &[]);
    set_package_namespace(
        &mut db,
        "reexport",
        "importFrom(source, foo)\nexport(foo)\n",
    );
    let reexport = package(&db, "reexport");
    let source = package(&db, "source");
    let file = upsert(
        &mut db,
        "test.R",
        "library(reexport)\nfoo()\nreexport::foo()\n",
    );
    (db, file, reexport, source)
}

#[test]
fn test_namespace_reexport_lists_defining_then_written_package() {
    for sources in [false, true] {
        let (db, file, reexport, source) = reexport_fixture(sources);

        let lookup = lookup(&db, file, "reexport::foo");
        assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
            DocumentingPackage::Installed(source),
            DocumentingPackage::Installed(reexport),
        ]);
        assert_eq!(lookup.packages(), vec![reexport, source]);
    }
}

#[test]
fn optional_eager_attach_supplies_the_only_site() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["foo"],
        "foo.R",
        "foo <- function(x) NULL\n",
    );
    let file = upsert(&mut db, "test.R", "if (flag) library(pkg)\nfoo()\n");
    assert_eq!(
        target(&db, file, "foo"),
        Some(vec![DocumentingPackage::Installed(package(&db, "pkg"))])
    );
}

#[test]
fn test_bare_reexport_lists_defining_then_attached_package() {
    // With sources, the definition is in `source`, and the attached
    // `reexport` doesn't mask it, since it exports the same function.
    // Without sources, `reexport`'s exports lead to `source`.
    for sources in [false, true] {
        let (db, file, reexport, source) = reexport_fixture(sources);

        assert_eq!(
            target(&db, file, "foo"),
            Some(vec![
                DocumentingPackage::Installed(source),
                DocumentingPackage::Installed(reexport),
            ])
        );
    }
}

#[test]
fn a_declared_reexport_keeps_the_real_help_route_and_fetch_dependencies() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "donor",
        &["current_env"],
        "donor.R",
        "current_env <- function(old) old",
    );
    install_library_package_files(&mut db, "rlang", &[], &[]);
    set_package_namespace(
        &mut db,
        "rlang",
        "export(current_env)\nimportFrom(donor, current_env)",
    );
    let front = package(&db, "rlang");
    let donor = package(&db, "donor");
    let file = upsert(
        &mut db,
        "test.R",
        "library(rlang); current_env(); rlang::current_env()",
    );
    place_in_workspace_scripts(&mut db, vec![file]);
    let reexport = [
        DocumentingPackage::Installed(donor),
        DocumentingPackage::Installed(front),
    ];
    let source = File::new(
        &db,
        FilePath::from_url(&lib_url("rlang/R/env.R")),
        FileRevision::zero(),
        Some(String::from("other <- 1")),
        Some(front),
    );
    for (write, pages) in [
        (None, &reexport[..]),
        (Some("other <- 1"), &reexport[..]),
        (
            Some("if (flag) current_env <- function(x) x"),
            &reexport[1..],
        ),
        (Some("current_env <- function(x) x"), &reexport[1..]),
    ] {
        if let Some(write) = write {
            source
                .set_source_text_override(&mut db)
                .to(Some(write.to_string()));
            front.set_source_files(&mut db, vec![source]);
        }
        assert_eq!(package_fetch_demand(&db), &[donor, front]);
        for expression in ["current_env", "rlang::current_env"] {
            assert_eq!(lookup(&db, file, expression).packages(), [front, donor]);
            assert_eq!(target(&db, file, expression).as_deref(), Some(pages));
            assert_eq!(callee_formals(&db, file, expression), Some(Vec::new()));
        }
    }
}

#[test]
fn mixed_reexport_lists_both_owners() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "donor", &["f"], "f.R", "f <- function(x) x");
    install_library_package(
        &mut db,
        "wrapper",
        &["f"],
        "f.R",
        "if (flag) f <- function(y) y",
    );
    set_package_namespace(&mut db, "wrapper", "importFrom(donor, f)\nexport(f)");
    let file = upsert(&mut db, "test.R", "library(wrapper)\nf()\nwrapper::f()");
    let pages = Some(vec![
        DocumentingPackage::Installed(package(&db, "wrapper")),
        DocumentingPackage::Installed(package(&db, "donor")),
    ]);
    assert_eq!(target(&db, file, "f"), pages);
    assert_eq!(target(&db, file, "wrapper::f"), pages);
    let target = namespace_documentation_target(
        &db,
        file,
        package(&db, "wrapper"),
        "f",
        NamespaceVisibility::Exported,
    )
    .unwrap();
    assert_eq!(Some(target.packages()), pages.as_deref());
    let visible = file.visible_names_at(&db, last_unqualified_offset(&db, file, "f"));
    let Some(entry) = visible
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "f")
    else {
        panic!("Missing visible f")
    };
    assert_eq!(
        visible_name_documentation(&db, file, entry),
        Some(VisibleNameDocumentation::Package {
            package: package(&db, "wrapper"),
            visibility: NamespaceVisibility::Exported,
            target
        })
    );
}

#[test]
fn test_reexport_chain_lists_every_hop() {
    for sources in [false, true] {
        let mut db = OakDatabase::new();
        if sources {
            install_library_package(&mut db, "donor", &["f"], "f.R", "f <- function(x) NULL\n");
        } else {
            install_library_package_files(&mut db, "donor", &["f"], &[]);
        }
        install_library_package_files(&mut db, "relay", &[], &[]);
        install_library_package_files(&mut db, "wrapper", &[], &[]);
        set_package_namespace(&mut db, "relay", "importFrom(donor, f)\nexport(f)\n");
        set_package_namespace(&mut db, "wrapper", "importFrom(relay, f)\nexport(f)\n");
        let file = upsert(&mut db, "test.R", "library(wrapper)\nf()\nwrapper::f()\n");

        let expected = Some(vec![
            DocumentingPackage::Installed(package(&db, "donor")),
            DocumentingPackage::Installed(package(&db, "relay")),
            DocumentingPackage::Installed(package(&db, "wrapper")),
        ]);
        assert_eq!(target(&db, file, "wrapper::f"), expected);
        assert_eq!(target(&db, file, "f"), expected);
    }
}

#[test]
fn test_namespace_access_to_import_only_lists_written_package() {
    // `class` imports `dist()` from `stats` without exporting it. Neither
    // `class::dist` nor `class:::dist` accesses that import in R, so `stats`
    // is not a documentation candidate.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "stats", &["dist"], &[]);
    install_library_package_files(&mut db, "class", &["knn"], &[]);
    set_package_namespace(&mut db, "class", "importFrom(stats, dist)\nexport(knn)\n");
    let class = package(&db, "class");
    let file = upsert(&mut db, "test.R", "class::dist\nclass:::dist\n");

    let expected = Some(vec![DocumentingPackage::Installed(class)]);
    assert_eq!(target(&db, file, "class::dist"), expected);
    assert_eq!(target(&db, file, "class:::dist"), expected);
}

#[test]
fn test_range_must_span_the_whole_name() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["f"], &[]);
    let file = upsert(&mut db, "test.R", "library(pkg)\n-pkg::f\n-f\n");

    assert_eq!(lookup(&db, file, "-pkg::f"), DocumentationLookup::default());
    assert_eq!(lookup(&db, file, "-f"), DocumentationLookup::default());
    assert!(target(&db, file, "pkg::f").is_some());
}

fn masking_fixture(dplyr_sources: bool) -> (OakDatabase, File) {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter", "median"],
        "filter.R",
        "filter <- function(x) NULL\nmedian <- function(x) NULL\n",
    );
    if dplyr_sources {
        install_library_package(
            &mut db,
            "dplyr",
            &["filter", "mutate"],
            "dplyr.R",
            "filter <- function(.data, ...) NULL\nmutate <- function(.data, ...) NULL\n",
        );
    } else {
        install_library_package_files(&mut db, "dplyr", &["filter", "mutate"], &[]);
    }
    let file = upsert(
        &mut db,
        "test.R",
        "library(dplyr)\nfilter()\nmutate()\nmedian()\n",
    );
    (db, file)
}

fn callee_formals(db: &OakDatabase, file: File, callee: &str) -> Option<Vec<String>> {
    let start = last_unqualified_offset(db, file, &format!("{callee}("));
    let range = TextRange::at(start, TextSize::from(callee.len() as u32));
    let help = callee_help(db, file, range);
    assert_eq!(help.documentation, documentation_target(db, file, range));
    help.callee.description.map(|description| {
        description
            .formals
            .into_iter()
            .map(|formal| formal.name)
            .collect()
    })
}

#[test]
fn test_attached_package_without_sources_supplies_masked_name() {
    // `stats` has sources and `dplyr` doesn't. R calls `dplyr::filter()`, so
    // goto stops at `dplyr`'s export without a definition rather than reach
    // `stats::filter()`.
    let (db, file) = masking_fixture(false);
    let stats = package(&db, "stats");
    let dplyr = package(&db, "dplyr");
    let installed_dplyr = Some(vec![DocumentingPackage::Installed(dplyr)]);

    let lookup_filter = lookup(&db, file, "filter");
    assert_eq!(definition_count(&db, file, "filter"), 0);
    assert_eq!(
        lookup_filter
            .page_target()
            .cloned()
            .map(|target| target.packages().to_vec()),
        installed_dplyr
    );
    // `dplyr` stops the walk, so `stats` can't change the answer.
    assert_eq!(lookup_filter.packages(), vec![dplyr]);
    assert_eq!(callee_formals(&db, file, "filter"), None);

    assert_eq!(target(&db, file, "mutate"), installed_dplyr);
    assert_eq!(callee_formals(&db, file, "mutate"), None);

    assert_eq!(
        target(&db, file, "median"),
        Some(vec![DocumentingPackage::Installed(stats)])
    );
    assert_eq!(
        callee_formals(&db, file, "median"),
        Some(vec![String::from("x")])
    );
}

#[test]
fn test_attached_package_with_sources_supplies_target_and_formals() {
    let (db, file) = masking_fixture(true);
    let installed_dplyr = Some(vec![DocumentingPackage::Installed(package(&db, "dplyr"))]);
    let dplyr_formals = Some(vec![String::from(".data"), String::from("...")]);

    assert_eq!(target(&db, file, "filter"), installed_dplyr);
    assert_eq!(callee_formals(&db, file, "filter"), dplyr_formals);
    assert_eq!(target(&db, file, "mutate"), installed_dplyr);
    assert_eq!(callee_formals(&db, file, "mutate"), dplyr_formals);
}

#[test]
fn test_namespace_documentation_target_for_completions() {
    let (db, file, reexport, source) = reexport_fixture(false);

    let Some(target) =
        namespace_documentation_target(&db, file, reexport, "foo", NamespaceVisibility::Exported)
    else {
        panic!("Missing re-export target")
    };
    assert_eq!(target.packages(), [
        DocumentingPackage::Installed(source),
        DocumentingPackage::Installed(reexport),
    ]);
}

#[test]
fn test_visible_name_documentation_target_for_completions() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "source", &["foo"], &[]);
    install_library_package_files(&mut db, "reexport", &["shared", "shadowed"], &[]);
    set_package_namespace(
        &mut db,
        "reexport",
        "importFrom(source, foo)\nexport(foo, shared, shadowed, blocked)\n",
    );
    install_library_package_files(&mut db, "other", &["shared"], &[]);
    install_library_package_files(&mut db, "pattern", &[], &[]);
    set_package_namespace(&mut db, "pattern", "exportPattern(\"^blo\")\n");
    install_workspace_package(&mut db, "pkg", &["bar"], "bar.R", "bar <- function() 1\n");
    let reexport = package(&db, "reexport");
    let source = package(&db, "source");
    let pkg = package(&db, "pkg");
    let file = upsert(
        &mut db,
        "test.R",
        "library(reexport)\nlibrary(other)\nlibrary(pattern)\nlibrary(pkg)\nshadowed <- function() 1\ng <- function(local) {\n  \n}\n",
    );
    let cursor = TextSize::from(file.source_text(&db).rfind("  \n").unwrap() as u32 + 2);
    let visible = file.visible_names_at(&db, cursor);
    let visible_documentation = |name: &str| {
        let entry = visible
            .entries
            .iter()
            .find(|entry| entry.name.text(&db) == name)
            .unwrap();
        visible_name_documentation(&db, file, entry)
    };
    let visible_target = |name: &str| match visible_documentation(name) {
        Some(VisibleNameDocumentation::Package { target, .. }) => Some(target.packages().to_vec()),
        Some(VisibleNameDocumentation::UserCode) | None => None,
    };

    // A single package export can use the donor's documentation.
    assert_eq!(
        visible_target("foo"),
        Some(vec![
            DocumentingPackage::Installed(source),
            DocumentingPackage::Installed(reexport),
        ])
    );
    assert_eq!(
        visible_target("bar"),
        Some(vec![DocumentingPackage::Workspace(pkg)])
    );

    // A definition beside an export, multiple package exports, or an earlier
    // matching pattern without sources prevents a completion target.
    assert_eq!(visible_target("shadowed"), None);
    assert_eq!(visible_target("shared"), None);
    assert_eq!(visible_target("blocked"), None);

    assert_eq!(visible_target("g"), None);
    assert_eq!(visible_target("local"), None);

    // Script definitions and parameters are bindings outside any package,
    // so a host's function of the same name must not document them.
    for name in ["shadowed", "g", "local"] {
        assert_eq!(
            visible_documentation(name),
            Some(VisibleNameDocumentation::UserCode)
        );
    }
    assert_eq!(visible_documentation("shared"), None);
}

#[test]
fn test_import_without_export_is_not_searched() {
    // `importer` imports `helper()` from `donor` for its own use, so
    // `library(importer)` doesn't make it visible.
    for sources in [false, true] {
        let mut db = OakDatabase::new();
        if sources {
            install_library_package(
                &mut db,
                "donor",
                &["helper"],
                "helper.R",
                "helper <- function() NULL\n",
            );
        } else {
            install_library_package_files(&mut db, "donor", &["helper"], &[]);
        }
        install_library_package_files(&mut db, "importer", &["main"], &[]);
        set_package_namespace(
            &mut db,
            "importer",
            "importFrom(donor, helper)\nexport(main)\n",
        );
        let importer = package(&db, "importer");
        let file = upsert(&mut db, "test.R", "library(importer)\nhelper()\n");

        let lookup = lookup(&db, file, "helper");
        assert_eq!(lookup.page_target().cloned(), None);
        assert_eq!(lookup.packages(), vec![importer]);
    }
}

#[test]
fn test_import_without_export_does_not_mask() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "owner", &["f"], "f.R", "f <- function(x) NULL\n");
    install_library_package_files(&mut db, "donor", &["f"], &[]);
    install_library_package_files(&mut db, "importer", &["main"], &[]);
    set_package_namespace(&mut db, "importer", "importFrom(donor, f)\nexport(main)\n");
    let owner = package(&db, "owner");
    let importer = package(&db, "importer");
    let file = upsert(
        &mut db,
        "test.R",
        "library(owner)\nlibrary(importer)\nf()\n",
    );

    let lookup = lookup(&db, file, "f");
    assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(owner)
    ]);
    assert_eq!(lookup.packages(), vec![importer, owner]);
}

#[test]
fn test_callee_help_matches_separate_lookups() {
    let (db, file, _, _) = reexport_fixture(true);
    for callee in ["foo", "reexport::foo"] {
        let start = last_unqualified_offset(&db, file, &format!("{callee}("));
        let range = TextRange::at(start, TextSize::from(callee.len() as u32));

        let help = callee_help(&db, file, range);
        assert_eq!(help.callee, callee_description(&db, file, range));
        assert_eq!(help.documentation, documentation_target(&db, file, range));
        assert!(help.callee.description.is_some());
        assert!(help.documentation.page_target().cloned().is_some());
    }
}

#[test]
fn test_library_paths_come_from_the_file_environment() {
    let library = temp_palmerpenguin();
    let mut db = OakDatabase::new();
    db.set_library_paths(&[library.path().to_path_buf()]);
    let file = upsert(&mut db, "test.R", "penguins::path_to_file()\n");
    let root = db.library_roots().roots(&db)[0];

    let target = lookup(&db, file, "penguins::path_to_file")
        .page_target()
        .cloned()
        .unwrap();
    assert_eq!(target.packages(), [DocumentingPackage::Installed(package(
        &db, "penguins"
    ))]);
    assert_eq!(target.environment(), file.environment(&db));
    let expected = vec![root.path(&db).as_path().unwrap().to_path_buf()];
    assert_eq!(target.library_paths(&db), Some(expected));
}

#[test]
fn test_library_paths_are_none_while_the_environment_is_unresolved() {
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "pkg", &["f"], &[]);
    let file = upsert(&mut db, "test.R", "pkg::f()\n");

    let target = lookup(&db, file, "pkg::f").page_target().cloned().unwrap();
    let library = FilePath::from_url(&lib_url("pkg"));
    assert_eq!(
        target.library_paths(&db),
        Some(vec![library.as_path().unwrap().to_path_buf()])
    );

    // The target reads its environment's paths when asked, so a target
    // computed while resolved sees the environment become unresolved.
    db.default_environment()
        .set_status(&mut db)
        .to(EnvironmentStatus::Unresolved);
    assert_eq!(target.library_paths(&db), None);

    // An unresolved environment lists no libraries, so `pkg` isn't found.
    assert!(lookup(&db, file, "pkg::f").page_target().cloned().is_none());
}

fn install_base_without_sources(db: &mut OakDatabase) -> Package {
    install_library_package_files(db, "base", &[], &[]);
    package(db, "base")
}

#[test]
fn test_export_without_definition_keeps_help() {
    // An explicit export can still identify the documentation package when
    // fetching fails and no definition becomes available.
    let mut db = OakDatabase::new();
    let library = temp_palmerpenguin();
    std::fs::write(
        library.path().join("penguins/DESCRIPTION"),
        "Package: penguins\nVersion: 1.0\nBuilt: R 4.5.0; ; 2025-01-01; unix\n",
    )
    .unwrap();
    db.set_library_paths(&[library.path().to_path_buf()]);
    let failed = package(&db, "penguins");
    let file = upsert(&mut db, "test.R", "library(penguins)\npath_to_file()\n");
    place_in_workspace_scripts(&mut db, vec![file]);
    db.package_jobs()
        .set_sources_may_be_fetched(&mut db)
        .to(true);
    assert!(failed.is_pending(&db));
    let revision = failed.description_revision(&db);
    db.record_package_fetch_failure(failed, revision);
    assert!(!failed.is_pending(&db));

    let lookup = lookup(&db, file, "path_to_file");
    assert_eq!(lookup.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(failed)
    ]);
    assert_eq!(lookup.packages(), vec![failed]);
    assert_eq!(callee_formals(&db, file, "path_to_file"), None);
}

#[test]
fn test_pattern_package_without_sources_has_no_site() {
    // `pattern` ranks before `stats`. Its pattern matches `filter`, but
    // without sources there is no way to check whether it binds that name.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) NULL\n",
    );
    install_library_package_files(&mut db, "pattern", &[], &[]);
    set_package_namespace(&mut db, "pattern", "exportPattern(\"^f\")\n");
    let pattern = package(&db, "pattern");
    let file = upsert(&mut db, "test.R", "library(pattern)\nfilter()\n");

    let lookup = lookup(&db, file, "filter");
    assert_eq!(definition_count(&db, file, "filter"), 1);
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(package(&db, "stats"))])
    );
    assert!(lookup.packages().contains(&pattern));
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("x")])
    );
}

#[test]
fn test_broad_pattern_package_with_known_names() {
    // Known names tell whether `pattern` exports `filter`, so its broad
    // pattern doesn't leave the binding unknown.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) NULL\n",
    );
    install_library_package_files(&mut db, "pattern", &[], &[]);
    set_package_namespace(&mut db, "pattern", "exportPattern(\"^[[:alpha:]]+\")\n");
    let stats = package(&db, "stats");
    let pattern = package(&db, "pattern");
    let file = upsert(&mut db, "test.R", "library(pattern)\nfilter()\n");

    pattern.set_export_names(&mut db, Some(vec![String::from("mutate")]));
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(stats)])
    );
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("x")])
    );

    pattern.set_export_names(&mut db, Some(vec![String::from("filter")]));
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(pattern)])
    );
    assert_eq!(callee_formals(&db, file, "filter"), None);

    // An unknown pattern contributes Unknown but no navigation site.
    pattern.set_export_names(&mut db, None);
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(stats)])
    );
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("x")])
    );
}

#[test]
fn test_pattern_export_before_a_definite_supplier_keeps_the_page_and_formals() {
    for namespace in [
        "exportPattern(\"^[[:alpha:]]+\")\n",
        "exportPattern('.')\nif (unix) export(filter)",
    ] {
        let mut db = OakDatabase::new();
        install_library_package(
            &mut db,
            "stats",
            &["filter"],
            "filter.R",
            "filter <- function(x) NULL\n",
        );
        install_library_package_files(&mut db, "pattern", &[], &[]);
        set_package_namespace(&mut db, "pattern", namespace);
        let stats = package(&db, "stats");
        let pattern = package(&db, "pattern");
        let file = upsert(&mut db, "test.R", "library(pattern)\nfilter()\n");
        let offset = last_unqualified_offset(&db, file, "filter");

        let definitions = Resolver::new(&db)
            .resolve_at(file, offset)
            .into_definitions();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].file(&db).package(&db), Some(stats));

        // The pattern export may not bind `filter`, so `stats` stays behind it.
        let Some(report) = Resolver::new(&db).suppliers_at(file, offset) else {
            panic!("Missing supplier report")
        };
        assert_eq!(report.paths.len(), 1);
        assert_eq!(report.paths[0].suppliers, vec![
            TypedSupplier {
                declared_by: None,
                outcome: SupplierOutcome::Possible,
                value: Type::Unknown,
                evidence: SupplierEvidence::PatternExport { package: pattern },
            },
            TypedSupplier {
                declared_by: None,
                outcome: SupplierOutcome::EndsPath,
                value: Type::Function(definitions[0].function(&db).unwrap()),
                evidence: SupplierEvidence::Definitions {
                    definitions,
                    route: vec![stats],
                },
            },
        ]);
        assert!(!report.uncertain_attach);

        assert_eq!(report.packages, vec![pattern, stats]);

        // Effect resolution skips the pattern export.
        assert_eq!(
            file.untyped_supplying_package_at(&db, offset).as_deref(),
            Some("stats")
        );

        // The known site supplies the page but the type includes Unknown.
        let lookup_filter = lookup(&db, file, "filter");
        assert_eq!(
            target(&db, file, "filter"),
            Some(vec![DocumentingPackage::Installed(package(&db, "stats"))])
        );
        assert_eq!(lookup_filter.packages(), vec![pattern, stats]);
        assert_eq!(
            callee_formals(&db, file, "filter"),
            Some(vec![String::from("x")])
        );
    }
}

#[test]
fn test_base_with_known_names_is_a_definite_target() {
    let mut db = OakDatabase::new();
    let base = install_base_without_sources(&mut db);
    base.set_export_names(&mut db, Some(vec![String::from("mean")]));
    let file = upsert(&mut db, "test.R", "mean()\nunknown()\n");

    let lookup_mean = lookup(&db, file, "mean");
    assert_eq!(lookup_mean.page_target().cloned().unwrap().packages(), [
        DocumentingPackage::Installed(base)
    ]);
    assert_eq!(lookup_mean.packages(), vec![base]);
    // Names carry no signatures.
    assert_eq!(callee_formals(&db, file, "mean"), None);

    assert_eq!(target(&db, file, "unknown"), None);
}

#[test]
fn test_import_from_unknown_package_declines() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "filter.R",
        "filter <- function(x) NULL\n",
    );
    let file = install_workspace_package(&mut db, "pkg", &[], "a.R", "g <- function() filter()\n");
    set_package_namespace(&mut db, "pkg", "importFrom(missing, filter)\n");

    assert_eq!(target(&db, file, "filter"), None);
    assert_eq!(callee_formals(&db, file, "filter"), None);
}

#[test]
fn test_helper_keeps_the_target_its_parent_attaches() {
    // The helper's unknown `base` exports must not override evidence of
    // dplyr's `mutate()` in the sourcing file's context.
    for sources in [false, true] {
        let mut db = OakDatabase::new();
        if sources {
            install_library_package(
                &mut db,
                "dplyr",
                &["mutate"],
                "mutate.R",
                "mutate <- function(.data, ...) NULL\n",
            );
        } else {
            install_library_package_files(&mut db, "dplyr", &["mutate"], &[]);
        }
        install_base_without_sources(&mut db);
        let dplyr = package(&db, "dplyr");
        let main = upsert(&mut db, "main.R", "library(dplyr)\nsource(\"helpers.R\")\n");
        let helpers = upsert(&mut db, "helpers.R", "mutate()\n");
        place_in_workspace_scripts(&mut db, vec![main, helpers]);

        assert_eq!(
            target(&db, helpers, "mutate"),
            Some(vec![DocumentingPackage::Installed(dplyr)])
        );
        let formals = sources.then(|| vec![String::from(".data"), String::from("...")]);
        assert_eq!(callee_formals(&db, helpers, "mutate"), formals);
    }
}

#[test]
fn test_helper_sourced_twice_keeps_base_help() {
    // `a` is attached before both `source()` calls and `b` before the second
    // only. Neither exports `paste`, so both sites reach `base`.
    for base_sources in [false, true] {
        let mut db = OakDatabase::new();
        install_library_package(&mut db, "a", &["f"], "f.R", "f <- function(a) NULL\n");
        install_library_package(&mut db, "b", &["f"], "f.R", "f <- function(b) NULL\n");
        let base = if base_sources {
            install_library_package(
                &mut db,
                "base",
                &[],
                "base.R",
                "paste <- function(..., sep = \" \") NULL\n",
            );
            package(&db, "base")
        } else {
            install_base_without_sources(&mut db)
        };
        let main = upsert(
            &mut db,
            "main.R",
            "library(a)\nsource(\"helpers.R\")\nlibrary(b)\nsource(\"helpers.R\")\n",
        );
        let helpers = upsert(&mut db, "helpers.R", "paste()\n");
        place_in_workspace_scripts(&mut db, vec![main, helpers]);

        assert_eq!(
            target(&db, helpers, "paste"),
            Some(vec![DocumentingPackage::Installed(base)])
        );
        let formals = base_sources.then(|| vec![String::from("..."), String::from("sep")]);
        assert_eq!(callee_formals(&db, helpers, "paste"), formals);
    }
}

#[test]
fn test_lazy_data_does_not_mask_a_callee() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "stats", &["f"], "f.R", "f <- function(x) NULL\n");
    install_library_package_files(&mut db, "data", &[], &[]);
    let stats = package(&db, "stats");
    package(&db, "data").set_lazy_data(&mut db, vec![String::from("f")]);
    let file = upsert(&mut db, "test.R", "library(data)\nf()\n");

    assert_eq!(
        target(&db, file, "f"),
        Some(vec![DocumentingPackage::Installed(stats)])
    );
    assert_eq!(
        callee_formals(&db, file, "f"),
        Some(vec![String::from("x")])
    );
}

#[test]
fn test_lazy_data_through_import_does_not_hide_base() {
    // A bulk `import()` doesn't bring in lazy data, so the `base` fallback
    // still applies.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "data", &["other"], &[]);
    package(&db, "data").set_lazy_data(&mut db, vec![String::from("paste")]);
    let base = install_base_without_sources(&mut db);
    let file = install_workspace_package(&mut db, "pkg", &[], "a.R", "g <- function() paste()\n");
    set_package_namespace(&mut db, "pkg", "import(data)\n");

    assert_eq!(
        target(&db, file, "paste"),
        Some(vec![DocumentingPackage::Installed(base)])
    );
    assert_eq!(callee_formals(&db, file, "paste"), None);
}

#[test]
fn test_sourcing_files_attaching_different_exporters_list_both_targets() {
    // Without sources, each sourcing file's attach supplies `f` through an
    // export alone.
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "a", &["f"], &[]);
    install_library_package_files(&mut db, "b", &["f"], &[]);
    let a = package(&db, "a");
    let b = package(&db, "b");
    let main_a = upsert(&mut db, "main_a.R", "library(a)\nsource(\"helpers.R\")\n");
    let main_b = upsert(&mut db, "main_b.R", "library(b)\nsource(\"helpers.R\")\n");
    let helpers = upsert(&mut db, "helpers.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![main_a, main_b, helpers]);

    let lookup = lookup(&db, helpers, "f");
    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "a")),
            DocumentingPackage::Installed(package(&db, "b"))
        ])
    );
    assert_eq!(lookup.packages(), vec![a, b]);
    assert_eq!(callee_formals(&db, helpers, "f"), None);
}

#[test]
fn test_file_sourced_from_two_sites_with_different_attaches_lists_both_targets() {
    let mut db = OakDatabase::new();
    let a_file = install_library_package(&mut db, "a", &["f"], "f.R", "f <- function(a) NULL\n");
    let b_file = install_library_package(&mut db, "b", &["f"], "f.R", "f <- function(b) NULL\n");
    let main = upsert(
        &mut db,
        "main.R",
        "library(a)\nsource(\"helpers.R\")\nlibrary(b)\nsource(\"helpers.R\")\n",
    );
    let helpers = upsert(&mut db, "helpers.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "a")),
            DocumentingPackage::Installed(package(&db, "b"))
        ])
    );
    assert_eq!(callee_formals(&db, helpers, "f"), None);

    let targets = goto_definition(&db, helpers, TextSize::from(0));
    let files: Vec<File> = targets.iter().map(|target| target.file).collect();
    assert_eq!(files, vec![a_file, b_file]);
}

#[test]
fn test_partial_attach_can_fall_through_to_unindexed_base() {
    let mut db = OakDatabase::new();
    install_base_without_sources(&mut db);
    install_library_package(&mut db, "overlay", &["f"], "f.R", "f <- function(x) NULL\n");
    let overlay = package(&db, "overlay");
    let main = upsert(
        &mut db,
        "main.R",
        "source(\"helpers.R\")\nlibrary(overlay)\nsource(\"helpers.R\")\n",
    );
    let helpers = upsert(&mut db, "helpers.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![DocumentingPackage::Installed(overlay)])
    );
    assert_eq!(
        callee_formals(&db, helpers, "f"),
        Some(vec!["x".to_owned()])
    );
}

#[test]
fn test_partial_attach_with_known_base_names() {
    // The helper is sourced once before `library(overlay)` and once after.
    // Known `base` names decide whether the first call can reach `base::f`.
    let mut db = OakDatabase::new();
    let base = install_base_without_sources(&mut db);
    install_library_package(&mut db, "overlay", &["f"], "f.R", "f <- function(x) NULL\n");
    let overlay = package(&db, "overlay");
    let main = upsert(
        &mut db,
        "main.R",
        "source(\"helpers.R\")\nlibrary(overlay)\nsource(\"helpers.R\")\n",
    );
    let helpers = upsert(&mut db, "helpers.R", "f()\n");
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    base.set_export_names(
        &mut db,
        Some(vec![String::from("library"), String::from("source")]),
    );
    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![DocumentingPackage::Installed(overlay)])
    );
    assert_eq!(
        callee_formals(&db, helpers, "f"),
        Some(vec!["x".to_owned()])
    );

    // The first call reaches a known export without a site. Its page comes
    // first, but only the second call supplies formals.
    base.set_export_names(
        &mut db,
        Some(vec![
            String::from("f"),
            String::from("library"),
            String::from("source"),
        ]),
    );
    assert_eq!(
        target(&db, helpers, "f"),
        Some(vec![
            DocumentingPackage::Installed(base),
            DocumentingPackage::Installed(overlay),
        ])
    );
    assert_eq!(
        callee_formals(&db, helpers, "f"),
        Some(vec![String::from("x")])
    );
}

#[test]
fn test_two_wrappers_reexporting_one_donor_share_its_site() {
    for sources in [false, true] {
        let mut db = OakDatabase::new();
        if sources {
            install_library_package(&mut db, "donor", &["f"], "f.R", "f <- function(x) NULL\n");
        } else {
            install_library_package_files(&mut db, "donor", &["f"], &[]);
        }
        install_library_package_files(&mut db, "w1", &[], &[]);
        install_library_package_files(&mut db, "w2", &[], &[]);
        set_package_namespace(&mut db, "w1", "importFrom(donor, f)\nexport(f)\n");
        set_package_namespace(&mut db, "w2", "importFrom(donor, f)\nexport(f)\n");
        let main_a = upsert(&mut db, "main_a.R", "library(w1)\nsource(\"helpers.R\")\n");
        let main_b = upsert(&mut db, "main_b.R", "library(w2)\nsource(\"helpers.R\")\n");
        let helpers = upsert(&mut db, "helpers.R", "f()\n");
        place_in_workspace_scripts(&mut db, vec![main_a, main_b, helpers]);

        assert_eq!(
            target(&db, helpers, "f"),
            Some(vec![
                DocumentingPackage::Installed(package(&db, "donor")),
                DocumentingPackage::Installed(package(&db, "w1")),
                DocumentingPackage::Installed(package(&db, "w2")),
            ])
        );
        let formals = sources.then(|| vec![String::from("x")]);
        assert_eq!(callee_formals(&db, helpers, "f"), formals);
    }
}

#[test]
fn test_relay_defining_its_own_function_ends_the_route() {
    // `relay` imports and exports `f`, but its own definition takes
    // precedence over the imported one.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "donor", &["f"], "f.R", "f <- function(x) NULL\n");
    install_library_package(&mut db, "relay", &[], "f.R", "f <- function(y) NULL\n");
    install_library_package_files(&mut db, "wrapper", &[], &[]);
    set_package_namespace(&mut db, "relay", "importFrom(donor, f)\nexport(f)\n");
    set_package_namespace(&mut db, "wrapper", "importFrom(relay, f)\nexport(f)\n");
    let file = upsert(&mut db, "test.R", "library(wrapper)\nf()\n");

    assert_eq!(
        target(&db, file, "f"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "relay")),
            DocumentingPackage::Installed(package(&db, "wrapper")),
        ])
    );
    assert_eq!(
        callee_formals(&db, file, "f"),
        Some(vec![String::from("y")])
    );
}

#[test]
fn test_script_function_keeps_formals_without_target() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\nf <- function(b) NULL\nf()\n",
    );

    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(
        callee_formals(&db, file, "f"),
        Some(vec![String::from("b")])
    );
}

#[test]
fn test_workspace_definition_beside_import_from_of_the_same_name() {
    // The package's own namespace comes before its imports.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "other", &["f"], "f.R", "f <- function(x) NULL\n");
    let files = install_workspace_package_files(&mut db, "pkg", &[], &[
        ("a.R", "f <- function(own) NULL\n"),
        ("b.R", "g <- function() f()\n"),
    ]);
    set_package_namespace(&mut db, "pkg", "importFrom(other, f)\n");
    let pkg = package(&db, "pkg");

    assert_eq!(
        target(&db, files[1], "f"),
        Some(vec![DocumentingPackage::Workspace(pkg)])
    );
    assert_eq!(
        callee_formals(&db, files[1], "f"),
        Some(vec![String::from("own")])
    );
}

/// A Shiny app autoloads `R/a.R` and then `R/b.R`, which binds `f`
/// conditionally, and `main.R` sources `R/a.R`. `base` is unindexed. At
/// `f()` in `a.R`, the own path holds `b.R`'s `f` and then unindexed `base`,
/// and the sourcing path holds unindexed `base` only.
///
/// The only known function is `b.R`'s `f`. Unindexed base adds Unknown,
/// not a competing signature.
#[test]
fn test_shiny_conditional_sibling_in_front_of_unindexed_base() {
    let mut db = OakDatabase::new();
    install_base_without_sources(&mut db);
    let app = upsert(&mut db, "app.R", "shinyApp(ui, server)\n");
    let a = upsert(&mut db, "R/a.R", "g <- function() f()\n");
    let b = upsert(&mut db, "R/b.R", "if (flag) f <- function(x) NULL\n");
    let main = upsert(&mut db, "main.R", "source(\"R/a.R\")\n");
    place_in_workspace_scripts(&mut db, vec![app, a, b, main]);

    let callee = last_unqualified_offset(&db, a, "f(");
    let report = Resolver::new(&db).suppliers_at(a, callee).unwrap();
    assert_eq!(a.untyped_supplying_package_at(&db, callee).as_deref(), None);
    assert!(report.paths.iter().any(|path| !path.suppliers.is_empty()));
    assert_eq!(
        help_at(&db, a, callee),
        (None, Some(vec![String::from("x")]))
    );
}

/// With no definite binding behind it, a conditional definition is the only
/// candidate, and its formals are offered.
#[test]
fn test_sole_conditional_definition_offers_its_formals() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "base", &[], "base.R", "");
    let file = upsert(&mut db, "test.R", "if (flag) f <- function(x) NULL\nf()\n");

    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(
        callee_formals(&db, file, "f"),
        Some(vec![String::from("x")])
    );
}

/// The local definition is a candidate for both formals and ownership.
#[test]
fn test_conditional_local_definition_in_front_of_a_package_includes_user_code() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "pkg", &["f"], "f.R", "f <- function(a) NULL\n");
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\ng <- function() {\n  if (cond) f <- function(b) NULL\n  f()\n}\n",
    );

    assert_eq!(definition_count(&db, file, "f"), 2);
    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(callee_formals(&db, file, "f"), None);
}

/// Outside the branch both functions can run. Inside only the local one can.
#[test]
fn test_conditional_local_definition_answers_help_inside_its_branch() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "pkg",
        &["f"],
        "f.R",
        "f <- function(package_arg) NULL\n",
    );
    let file = upsert(
        &mut db,
        "test.R",
        "library(pkg)\ng <- function() {\n  if (cond) {\n    f <- function(local_arg) NULL\n    f()\n  }\n  f()\n}\n",
    );
    let inside = offset_of(&db, file, "    f()") + TextSize::from(4);
    let outside = offset_of(&db, file, "  f()\n}") + TextSize::from(2);

    assert_eq!(
        help_at(&db, file, inside),
        (None, Some(vec![String::from("local_arg")]))
    );
    assert_eq!(help_at(&db, file, outside), (None, None));
}

/// The conditional inner definition and the outer definition disagree.
#[test]
fn test_conditional_inner_definition_must_agree_with_the_outer_one() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "test.R",
        "g <- function() {\n  f <- function(outer) NULL\n  h <- function() {\n    if (cond) f <- function(inner) NULL\n    f()\n  }\n}\n",
    );

    assert_eq!(definition_count(&db, file, "f"), 2);
    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(callee_formals(&db, file, "f"), None);
}

/// The documentation target and formals for the callee named at `offset`,
/// with the static signature help's parameters checked against the formals.
fn help_at(
    db: &OakDatabase,
    file: File,
    offset: TextSize,
) -> (Option<Vec<DocumentingPackage>>, Option<Vec<String>>) {
    let range = TextRange::at(offset, TextSize::from(1));
    let help = callee_help(db, file, range);
    let target = documentation_target(db, file, range)
        .page_target()
        .cloned()
        .map(|target| target.packages().to_vec());
    let formals = help.callee.description.map(|description| {
        description
            .formals
            .into_iter()
            .map(|formal| formal.name)
            .collect::<Vec<_>>()
    });
    let parameters = static_signature_help(db, file, offset + TextSize::from(2))
        .and_then(|help| help.parameters)
        .map(|parameters| {
            parameters
                .into_iter()
                .map(|parameter| parameter.name)
                .collect::<Vec<_>>()
        });
    assert_eq!(parameters, formals);
    (target, formals)
}

/// A package file's conditional `f` is a possible binding in front of the
/// `importFrom()` of `other`'s `f`, which ends the lookup.
#[test]
fn test_conditional_package_sibling_in_front_of_an_import_precedes_the_import() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "other", &["f"], "f.R", "f <- function(x) NULL\n");
    let other = package(&db, "other");
    let files = install_workspace_package_files(&mut db, "pkg", &[], &[
        ("a.R", "if (cond) f <- function(own) NULL\n"),
        ("b.R", "g <- function() f()\n"),
    ]);
    set_package_namespace(&mut db, "pkg", "importFrom(other, f)\n");

    assert_eq!(definition_count(&db, files[1], "f"), 2);
    assert_eq!(
        target(&db, files[1], "f"),
        Some(vec![
            DocumentingPackage::Workspace(files[1].package(&db).unwrap()),
            DocumentingPackage::Installed(other)
        ])
    );
    assert_eq!(callee_formals(&db, files[1], "f"), None);
}

/// `a.R` reaches the use both through the function body and at top level.
/// Its signature disagrees with `b.R`'s, so there are no formals.
#[test]
fn test_definite_binding_keeps_a_definition_an_earlier_possible_binding_lists() {
    let mut db = OakDatabase::new();
    let a = upsert(&mut db, "a.R", "f <- function(a) NULL\n");
    let b = upsert(&mut db, "b.R", "f <- function(b) NULL\n");
    let main = upsert(
        &mut db,
        "main.R",
        "if (flag) source(\"a.R\") else source(\"b.R\")\ng <- function() {\n  if (cond) source(\"a.R\", local = TRUE)\n  f()\n}\n",
    );
    place_in_workspace_scripts(&mut db, vec![a, b, main]);

    assert_eq!(definition_count(&db, main, "f"), 2);
    assert_eq!(target(&db, main, "f"), None);
    assert_eq!(callee_formals(&db, main, "f"), None);
}

#[test]
fn exports_without_sites_keep_their_place_in_documentation_order() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "a", &["f"], "a.R", "f <- function(x) x");
    install_library_package_files(&mut db, "b", &["f"], &[]);
    for (first, later) in [("a", "b"), ("b", "a")] {
        let file = upsert(
            &mut db,
            "test.R",
            &format!("library({later}); if (flag) library({first}); f()"),
        );
        assert_eq!(definition_count(&db, file, "f"), 1);
        assert_eq!(
            callee_formals(&db, file, "f"),
            Some(vec![String::from("x")])
        );
        assert_eq!(
            target(&db, file, "f"),
            Some(vec![
                DocumentingPackage::Installed(package(&db, first)),
                DocumentingPackage::Installed(package(&db, later)),
            ])
        );
    }
}

/// The possible package comes first for both goto and documentation.
/// Both packages declare their `Depends`, so no gap separates them.
#[test]
fn test_possible_attach_in_front_of_a_definite_attach_lists_all_targets() {
    let mut db = OakDatabase::new();
    let dir = tempfile::tempdir().unwrap();
    install_described_library_packages(&mut db, dir.path(), &[
        ("pkg", "", "foo <- function(x) NULL\n"),
        ("base2", "", "foo <- function(y) NULL\n"),
    ]);
    // The lazy replay knows the site but not the function behind the
    // possible attach. Only the eager call has two known signatures.
    for (call, head, formals) in [
        ("foo()", "function(x) | function(y)", None),
        (
            "run <- function() foo()",
            "Unknown | function(y)",
            Some(vec![String::from("y")]),
        ),
    ] {
        let file = upsert(
            &mut db,
            "test.R",
            &format!("library(base2)\nif (flag) library(pkg)\n{call}\n"),
        );
        assert_eq!(attach_fallback(&db, file, "foo"), vec!["base2"]);
        assert_eq!(definition_count(&db, file, "foo"), 2);
        assert_eq!(
            target(&db, file, "foo"),
            Some(vec![
                DocumentingPackage::Installed(package(&db, "pkg")),
                DocumentingPackage::Installed(package(&db, "base2"))
            ])
        );
        let cursor = last_unqualified_offset(&db, file, "foo(");
        let ty = SemanticModel::new(&db, file).type_at(cursor).unwrap();
        assert_eq!(ty.display(&db).to_string(), head);
        assert_eq!(callee_formals(&db, file, "foo"), formals);
    }
}

/// The packages that definitely supply `callee` in its supplier report,
/// asserting that a possible attach makes the report uncertain.
fn attach_fallback(db: &OakDatabase, file: File, callee: &str) -> Vec<String> {
    let offset = last_unqualified_offset(db, file, &format!("{callee}("));
    let report = Resolver::new(db).suppliers_at(file, offset).unwrap();
    assert!(report.uncertain_attach);
    report
        .paths
        .iter()
        .flat_map(|path| &path.suppliers)
        .filter(|supplier| supplier.outcome == SupplierOutcome::EndsPath)
        .filter_map(|supplier| match &supplier.evidence {
            SupplierEvidence::Definitions { route, .. } | SupplierEvidence::Exported { route } => {
                route.first().map(|package| package.name(db).clone())
            },
            _ => None,
        })
        .collect()
}

/// One mask always attaches after `shiny`: `library()` of an attached package
/// does nothing, so the trailing `library()` of the mask the branch attached
/// leaves it in place, and the other mask attaches in front of `shiny`.
/// Answering `shiny`, the first definite package in the report, would be
/// wrong on every execution: the report marks both trailing attaches
/// possible because their positions are uncertain, not because they may not
/// run.
#[test]
fn test_reattach_after_a_branch_attach_lists_all_targets() {
    let mut db = OakDatabase::new();
    let dir = tempfile::tempdir().unwrap();
    install_described_library_packages(&mut db, dir.path(), &[
        ("maskA", "", "foo <- function(a) NULL\n"),
        ("maskB", "", "foo <- function(b) NULL\n"),
        ("shiny", "", "foo <- function(s) NULL\n"),
    ]);
    let file = upsert(
        &mut db,
        "test.R",
        "if (flag) library(maskA) else library(maskB)\nlibrary(shiny)\nlibrary(maskA)\nlibrary(maskB)\nfoo()\n",
    );

    assert_eq!(attach_fallback(&db, file, "foo"), vec!["shiny"]);
    assert_eq!(
        target(&db, file, "foo"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "maskB")),
            DocumentingPackage::Installed(package(&db, "maskA")),
            DocumentingPackage::Installed(package(&db, "shiny"))
        ])
    );
    assert_eq!(callee_formals(&db, file, "foo"), None);
}

/// `wrapper` attaches `p` through `Depends` when the branch runs, which
/// makes the trailing `library(p)` a no-op and leaves `q` in front.
/// Otherwise `p` attaches last and is in front. Answering `q` from the
/// report would be wrong whenever the branch doesn't run.
#[test]
fn test_reattach_of_a_depends_after_a_branch_attach_lists_all_targets() {
    let mut db = OakDatabase::new();
    let dir = tempfile::tempdir().unwrap();
    install_described_library_packages(&mut db, dir.path(), &[
        ("p", "", "foo <- function(p) NULL\n"),
        ("q", "", "foo <- function(q) NULL\n"),
        ("wrapper", "p", ""),
    ]);
    let file = upsert(
        &mut db,
        "test.R",
        "if (flag) library(wrapper)\nlibrary(q)\nlibrary(p)\nfoo()\n",
    );

    assert_eq!(attach_fallback(&db, file, "foo"), vec!["q"]);
    assert_eq!(
        target(&db, file, "foo"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "p")),
            DocumentingPackage::Installed(package(&db, "q"))
        ])
    );
    assert_eq!(callee_formals(&db, file, "foo"), None);
}

/// Both script definitions reach the call from one scope. The report doesn't
/// say which one is conditional, so formals need the two to agree.
#[test]
fn test_unconditional_and_conditional_definitions_in_one_scope_need_agreeing_formals() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "test.R",
        "f <- function(y) NULL\nif (cond) f <- function(x) NULL\nf()\n",
    );

    assert_eq!(definition_count(&db, file, "f"), 2);
    assert_eq!(target(&db, file, "f"), None);
    assert_eq!(callee_formals(&db, file, "f"), None);
}

/// The conditional export and the later package both have real sites.
#[test]
fn test_conditional_export_precedes_the_package() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "stats",
        &["filter"],
        "f.R",
        "filter <- function(x) NULL\n",
    );
    install_library_package(
        &mut db,
        "front",
        &[],
        "f.R",
        "filter <- function(own) NULL\n",
    );
    set_package_namespace(&mut db, "front", "if (unix) export(filter)\n");
    let stats = package(&db, "stats");
    let file = upsert(
        &mut db,
        "test.R",
        "library(stats)\nlibrary(front)\nfilter()\n",
    );

    assert_eq!(definition_count(&db, file, "filter"), 2);
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![
            DocumentingPackage::Installed(package(&db, "front")),
            DocumentingPackage::Installed(stats)
        ])
    );
    assert_eq!(callee_formals(&db, file, "filter"), None);
}

/// With nothing definite behind it, a conditional export whose sources define
/// the name is the only candidate, and help offers it.
#[test]
fn test_sole_conditional_export_offers_its_definition() {
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "base", &[], "base.R", "");
    install_library_package(
        &mut db,
        "front",
        &[],
        "f.R",
        "filter <- function(own) NULL\n",
    );
    set_package_namespace(&mut db, "front", "if (unix) export(filter)\n");
    let front = package(&db, "front");
    let file = upsert(&mut db, "test.R", "library(front)\nfilter()\n");

    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(front)])
    );
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("own")])
    );
}

/// Missing base adds no type. Unindexed base adds Unknown, which neither
/// competes with the known function nor contributes a navigation site.
#[test]
fn test_conditional_export_in_front_of_unindexed_base_lists_all_targets() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "front",
        &[],
        "f.R",
        "filter <- function(own) NULL\n",
    );
    set_package_namespace(&mut db, "front", "if (unix) export(filter)\n");
    let file = upsert(&mut db, "test.R", "library(front)\nfilter()\n");
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(package(&db, "front"))])
    );
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("own")])
    );

    install_base_without_sources(&mut db);
    assert_eq!(
        target(&db, file, "filter"),
        Some(vec![DocumentingPackage::Installed(package(&db, "front"))])
    );
    assert_eq!(
        callee_formals(&db, file, "filter"),
        Some(vec![String::from("own")])
    );
}

#[test]
fn unidentified_environment_keeps_base_help_and_navigation() {
    for indexed in [false, true] {
        let mut db = OakDatabase::new();
        if indexed {
            install_library_package(&mut db, "base", &["sum", "with", "evalq"], "base.R", "sum <- function(..., na.rm = FALSE) NULL\nwith <- function(data, expr) NULL\nevalq <- function(expr, envir) NULL\n");
        } else {
            install_base_without_sources(&mut db);
        }
        let base = package(&db, "base");
        for source in ["with(df, sum(x))", "evalq(sum(x), e)"] {
            let file = upsert(&mut db, "test.R", source);
            let start = offset_of(&db, file, "sum");
            let documentation = lookup(&db, file, "sum");
            assert_eq!(
                target(&db, file, "sum"),
                Some(vec![DocumentingPackage::Installed(base)])
            );
            assert_eq!(documentation.package_target().is_some(), indexed);
            let Some(hover) = static_hover(&db, file, start) else {
                panic!("missing hover")
            };
            let Some(signature) = static_signature_help(&db, file, offset_of(&db, file, "x)"))
            else {
                panic!("missing signature")
            };
            assert_eq!(hover.documentation, documentation);
            assert_eq!(signature.documentation, documentation);
            assert_eq!(signature.parameters, hover.parameters);
            assert_eq!(
                signature.parameters.map(|parameters| parameters
                    .into_iter()
                    .map(|parameter| parameter.name)
                    .collect::<Vec<_>>()),
                indexed.then(|| vec![String::from("..."), String::from("na.rm")])
            );
            assert_eq!(definition_count(&db, file, "sum"), usize::from(indexed));
        }
    }
}

#[test]
fn unidentified_environment_keeps_attached_package_help() {
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "dplyr",
        &["mutate"],
        "mutate.R",
        "mutate <- function(data, ...) NULL\n",
    );
    let file = upsert(&mut db, "test.R", "library(dplyr); with(df, mutate(x))");
    assert_eq!(
        target(&db, file, "mutate"),
        Some(vec![DocumentingPackage::Installed(package(&db, "dplyr"))])
    );
    assert_eq!(
        callee_formals(&db, file, "mutate"),
        Some(vec![String::from("data"), String::from("...")])
    );
    assert_eq!(definition_count(&db, file, "mutate"), 1);
}
