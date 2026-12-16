//! Verifies the recovery handlers Salsa selects for known query cycles.
//!
//! Tests clear [`recovery`] immediately before querying a cycle because Salsa
//! memoizes the cycle result and a warm database might not invoke a handler
//! again.

use camino::Utf8PathBuf;
use oak_package_metadata::namespace::Import;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use stdext::SortedVec;

use crate::file_imports::CollationView;
use crate::package_resolve::Binding;
use crate::package_resolve::DeclaredBinding;
use crate::recovery;
use crate::test_path::file_path;
use crate::test_path::path_name;
use crate::tests::file_imports::install_packages;
use crate::tests::test_db::library_root;
use crate::tests::test_db::make_package;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Name;
use crate::NamespaceVisibility;
use crate::NoSite;
use crate::Package;
use crate::PackageFiles;
use crate::PackageSites;

/// Sorted so the assertion doesn't pin salsa's traversal order. Deduplicated
/// because salsa re-runs cycle participants to fixpoint, making a handler's
/// firing count an iteration artifact rather than behaviour.
pub(super) fn assert_fired(expected: &[&str]) {
    let mut fired = recovery::fired();
    fired.sort();
    fired.dedup();
    assert_eq!(fired, expected);
}

/// Assert that `inherited_layers()` stayed out of the cycle.
///
/// The `semantic_index()` check keeps this from passing vacuously. A fixture
/// that stopped forming a cycle would record nothing at all, and the absence
/// assertion alone would still hold. [`crate::tests::cycle_results`] guards the
/// same hazard with its `assert_fixture_cycles()`.
fn assert_inherited_layers_did_not_fire() {
    let fired = recovery::fired();
    assert!(fired
        .iter()
        .any(|entry| entry.starts_with("semantic_index(")));
    assert!(!fired
        .iter()
        .any(|entry| entry.starts_with("inherited_layers(")));
}

/// Register loose scripts under a fresh workspace root, returned in the order
/// they are declared.
pub(super) fn scripts(db: &mut TestDb, root_path: &str, sources: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(&*db, root_path);
    let files: Vec<File> = sources
        .iter()
        .map(|(path, text)| {
            File::new(
                &*db,
                file_path(path),
                FileRevision::zero(),
                Some(text.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    let roots = db.workspace_roots();
    roots.set_roots(db).to(vec![root]);
    files
}

// == Matrix rows ==

#[test]
fn test_semantic_index_and_exports_fire_on_mutual_source_cycle() {
    // Bare mutual `source()` pair, the shape of
    // `test_mutual_sourcing_devolves_to_standalone_scripts`
    // (`tests/file_imports.rs`) and `test_cyclic_source_returns_empty_exports_without_panicking`
    // (`tests/file_exports.rs`).
    let mut db = TestDb::new();
    install_packages(&mut db, &["base"]);
    let files = scripts(&mut db, "w", &[
        ("w/a.R", "source(\"b.R\")\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);

    recovery::reset();
    let _ = files[0].semantic_index(&db);

    // `source_resolution()` reads `exports()`, `attached_packages()` and
    // `export_writes()` for the target. Each query can enter the cycle,
    // even though the fixture has no `library()` calls.
    assert_fired(&[
        "attached_packages(w/a.R)",
        "attached_packages(w/b.R)",
        "export_values(w/a.R)",
        "export_values(w/b.R)",
        "export_writes(w/a.R)",
        "export_writes(w/b.R)",
        "exports(w/a.R)",
        "exports(w/b.R)",
        "semantic_index(w/a.R)",
        "semantic_index(w/b.R)",
    ]);
}

#[test]
fn test_attached_packages_fires_and_anywhere_does_not() {
    // Package analog of the #15631 ring, adapted from the loose-script
    // `R/` collation fallback removed in `test_r_directory_collation_with_a_source_call_does_not_panic`
    // (`tests/workspace.rs`); package collation reaches the same cycle.
    // Touching `c.R` first is what makes salsa re-enter `attached_packages`
    // rather than `semantic_index`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["pkga", "pkgb", "pkgc"]);
    let (pkg, files) = make_package(&mut db, "proj", Namespace::default(), &[
        ("ws/proj/R/a.R", "library(pkga)\nsource(\"R/b.R\")\n"),
        ("ws/proj/R/b.R", "library(pkgb)\n"),
        ("ws/proj/R/c.R", "library(pkgc)\n"),
    ]);
    let root = workspace_root(&db, "ws/proj");
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    recovery::reset();
    let _ = files[2].used_packages(&db);

    assert_fired(&[
        "attached_packages(ws/proj/R/a.R)",
        "attached_packages(ws/proj/R/b.R)",
        "cross_file_layers(ws/proj/R/b.R, Eager)",
        "export_values(ws/proj/R/b.R)",
        "export_writes(ws/proj/R/b.R)",
        "exports(ws/proj/R/a.R)",
        "exports(ws/proj/R/b.R)",
        "semantic_index(ws/proj/R/a.R)",
        "semantic_index(ws/proj/R/b.R)",
    ]);
}

#[test]
fn test_cross_file_layers_fires_on_cold_entry() {
    // `test_cold_entry_to_cross_file_layers_recovers` (`tests/file_imports.rs`).
    let mut db = TestDb::new();
    install_packages(&mut db, &["base", "pkga"]);
    let (pkg, files) = make_package(&mut db, "mypkg", Namespace::default(), &[
        ("ws/mypkg/R/a.R", "library(pkga)\nsource(\"R/b.R\")\n"),
        ("ws/mypkg/R/b.R", "library(pkga)\n"),
    ]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    recovery::reset();
    let _ = files[1].cross_file_layers(&db, CollationView::Eager);

    // `cross_file_layers(b, Eager)` is the repeated key; `attached_packages`,
    // `exports` and `semantic_index` ride along on both sides of the ring.
    assert_fired(&[
        "attached_packages(ws/mypkg/R/a.R)",
        "attached_packages(ws/mypkg/R/b.R)",
        "cross_file_layers(ws/mypkg/R/b.R, Eager)",
        "export_values(ws/mypkg/R/b.R)",
        "export_writes(ws/mypkg/R/b.R)",
        "exports(ws/mypkg/R/a.R)",
        "exports(ws/mypkg/R/b.R)",
        "semantic_index(ws/mypkg/R/a.R)",
        "semantic_index(ws/mypkg/R/b.R)",
    ]);
}

#[test]
fn a_metadata_route_entering_a_ring_has_no_declared_donor() {
    let mut db = TestDb::new();
    let a = disk_package(&mut db, "a", "export(c)\nimportFrom(b, c)", "");
    let b = disk_package(&mut db, "b", "export(c)\nimportFrom(a, c)", "");
    let outer = disk_package(&mut db, "outer", "export(c)\nimportFrom(a, c)", "");
    let root = workspace_root(&db, "ws");
    root.set_packages(&mut db).to(vec![a, b, outer]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    recovery::reset();
    assert_eq!(
        outer.declared_binding(&db, Name::new(&db, "c"), NamespaceVisibility::Exported),
        DeclaredBinding::Relay(None)
    );
    assert_eq!(db.executions_of("File::semantic_index"), 0);
    assert_fired(&[]);
}

#[test]
fn test_package_resolve_fires_on_mutual_reexport() {
    // `test_mutual_reexport_does_not_cycle` (`tests/package_resolve.rs`).
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let namespace_a = Namespace {
        exports: SortedVec::from_vec(vec!["foo".to_string()]),
        imports: vec![Import {
            name: "foo".to_string(),
            package: "b".to_string(),
        }],
        ..Default::default()
    };
    let (a, _a_files) = make_package(&mut db, "a", namespace_a, &[(
        "workspace/a/R/a.R",
        "b::foo\n",
    )]);

    let namespace_b = Namespace {
        exports: SortedVec::from_vec(vec!["foo".to_string()]),
        imports: vec![Import {
            name: "foo".to_string(),
            package: "a".to_string(),
        }],
        ..Default::default()
    };
    let (b, _b_files) = make_package(&mut db, "b", namespace_b, &[(
        "workspace/b/R/b.R",
        "a::foo\n",
    )]);

    root.set_packages(&mut db).to(vec![a, b]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    recovery::reset();
    let _ = a.resolve(&db, Name::new(&db, "foo"), NamespaceVisibility::Exported);

    assert_fired(&[
        "Package::resolve(a, foo, Exported)",
        "Package::resolve(b, foo, Exported)",
    ]);
}

/// Start from either side of the ring or its importer, with either reader
/// cold. Recovery must discard even a conditional own site in the ring.
#[test]
fn recovered_reexports_have_no_edge_for_either_reader_to_follow() {
    for first in ["a", "b", "outer"] {
        for value_first in [true, false] {
            let mut db = TestDb::new();
            let a = disk_package(
                &mut db,
                "a",
                "export(foo)\nimportFrom(b, foo)",
                "if (flag) foo <- function() 1",
            );
            let b = disk_package(&mut db, "b", "export(foo)\nimportFrom(a, foo)", "");
            let outer = disk_package(&mut db, "outer", "export(foo)\nimportFrom(a, foo)", "");
            let root = workspace_root(&db, "ws");
            root.set_packages(&mut db).to(vec![a, b, outer]);
            db.workspace_roots().set_roots(&mut db).to(vec![root]);
            let reader = outer.source_files(&db)[0];
            let visibility = NamespaceVisibility::Exported;
            let check = |db: &TestDb| {
                let name = Name::new(db, "foo");
                let (_, required) =
                    reader.resolve_qualified_name(db, Name::new(db, first), name, visibility);
                if value_first {
                    assert!(required.value(db).has_unknown());
                }
                let sites = required.sites(db);
                assert_eq!(sites.definitions(), []);
                let target = if first == "b" { b } else { a };
                assert_eq!(sites.without_site(), [NoSite::Required(target)]);
                assert!(required.value(db).has_unknown());
                assert_eq!(required.value(db).functions(), []);
                for package in [a, b] {
                    let raw = package.namespace_binding(db, name, visibility);
                    assert_eq!(raw.binding(), Binding::Unresolved);
                    assert!(!raw.value(db).has_unknown());
                    assert_eq!(raw.sites(db).as_ref(), &PackageSites::default());
                }
                assert_eq!(
                    outer.namespace_binding(db, name, visibility).binding(),
                    Binding::Definite
                );
                assert_fired(&[
                    "Package::resolve(a, foo, Exported)",
                    "Package::resolve(b, foo, Exported)",
                ]);
            };
            recovery::reset();
            check(&db);
            let generated = File::new(
                &db,
                file_path("ws/a/generated.R"),
                FileRevision::zero(),
                Some(String::from("foo <- function(x) x")),
                Some(a),
            );
            a.set_generated_files(&mut db, vec![generated]);
            recovery::reset();
            let name = Name::new(&db, "foo");
            let result = outer.namespace_binding(&db, name, visibility);
            assert_eq!(
                result
                    .value(&db)
                    .functions()
                    .iter()
                    .map(|function| function.file(&db))
                    .collect::<Vec<_>>(),
                [generated]
            );
            assert!(!result.value(&db).has_unknown());
            assert_eq!(result.sites(&db).without_site(), []);
            assert_eq!(resolve_foo(&db, outer), [
                "ws/a/R/a.R: foo",
                "ws/a/generated.R: foo"
            ]);
            assert_fired(&[]);
            a.set_generated_files(&mut db, vec![]);
            recovery::reset();
            check(&db);
        }
    }
}

#[test]
fn test_namespace_revision_bump_breaks_memoized_reexport_cycle() {
    // Scanners leave `namespace_override` unset and report a `NAMESPACE` edit
    // by bumping `namespace_revision`, which `read_namespace()` reads before
    // reading the file. This drives that path: the cycle's fallback memoizes,
    // then `b` stops re-exporting `a::foo` and re-exports `c::foo` instead.
    // The post-break answer differs from the empty fallback, so a memo that
    // survived the bump would fail the comparison rather than match it.
    let (mut db, [a, b, _c]) = reexport_ring("export(foo)\nimportFrom(a, foo)\n");

    recovery::reset();
    assert!(resolve_foo(&db, a).is_empty());
    assert_fired(&[
        "Package::resolve(a, foo, Exported)",
        "Package::resolve(b, foo, Exported)",
    ]);

    // The file read is untracked. Only the revision bump tells Salsa that
    // `read_namespace(b)` is stale, as a scanner's would after a disk edit.
    let broken = "export(foo)\nimportFrom(c, foo)\n";
    db.insert_file(namespace_file("b"), broken.to_string());
    b.set_namespace_revision(&mut db).to(FileRevision::from(2));

    recovery::reset();
    let resolved = resolve_foo(&db, a);
    assert_fired(&[]);

    let (fresh_db, [fresh_a, _, _]) = reexport_ring(broken);
    assert_eq!(resolved, resolve_foo(&fresh_db, fresh_a));
    assert_eq!(resolved, ["ws/c/R/c.R: foo"]);
}

/// Packages `a` and `b` re-export `foo` from each other, with `b`'s
/// `NAMESPACE` given by `b_namespace`. `c` defines and exports `foo`.
fn reexport_ring(b_namespace: &str) -> (TestDb, [Package; 3]) {
    let mut db = TestDb::new();
    let a = disk_package(&mut db, "a", "export(foo)\nimportFrom(b, foo)\n", "");
    let b = disk_package(&mut db, "b", b_namespace, "");
    let c = disk_package(&mut db, "c", "export(foo)\n", "foo <- function() 1\n");
    let root = workspace_root(&db, "ws");
    root.set_packages(&mut db).to(vec![a, b, c]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    (db, [a, b, c])
}

/// Unlike `make_package()`, reads `NAMESPACE` from the database's files under
/// a nonzero `namespace_revision`, the way scanned packages do.
fn disk_package(db: &mut TestDb, name: &str, namespace: &str, source: &str) -> Package {
    db.insert_file(namespace_file(name), namespace.to_string());
    let pkg = Package::new(
        &*db,
        file_path(&format!("ws/{name}/DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::from(1),
        None,
        None,
        PackageFiles::default(),
        Vec::new(),
    );
    let file = File::new(
        &*db,
        file_path(&format!("ws/{name}/R/{name}.R")),
        FileRevision::zero(),
        Some(source.to_string()),
        Some(pkg),
    );
    pkg.set_source_files(db, vec![file]);
    pkg
}

fn namespace_file(name: &str) -> Utf8PathBuf {
    file_path(&format!("ws/{name}/NAMESPACE"))
        .as_path()
        .unwrap()
        .to_path_buf()
}

/// `pkg::foo`'s definitions, rendered as `path: name`.
fn resolve_foo(db: &TestDb, pkg: Package) -> Vec<String> {
    pkg.resolve(db, Name::new(db, "foo"), NamespaceVisibility::Exported)
        .iter()
        .map(|definition| {
            format!(
                "{}: {}",
                path_name(definition.file(db).path(db)),
                definition.name(db).text(db).as_str()
            )
        })
        .collect()
}

// == `inherited_layers()` recovery does not run for source cycles ==
//
// Each test enters `inherited_layers()` cold. Warming `semantic_index()` first
// would collapse the cycle before the query runs, so the assertion would hold
// even if this query could participate.
//
// One fixture per distinct route into the query: a plain `source()` ring,
// path-based `sourceDir()` expansion, and a ring closed by an edit against a
// warm cache. Ring size and call qualification do not change the route.

#[test]
fn test_inherited_layers_never_fires_on_bare_mutual_pair() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["base"]);
    let files = scripts(&mut db, "w", &[
        ("w/a.R", "source(\"b.R\")\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);

    recovery::reset();
    for file in &files {
        let _ = file.inherited_layers(&db, CollationView::Eager);
    }

    assert_inherited_layers_did_not_fire();
}

#[test]
fn test_inherited_layers_never_fires_on_source_dir_mutual_pair() {
    // `sourceDir()` expansion (`source_dir_scripts`) is path-based, so unlike
    // `source()` the sourced-file list doesn't route through `exports()`.
    let mut db = TestDb::new();
    let files = scripts(&mut db, "ws", &[
        ("ws/dirA/a.R", "sourceDir(\"dirB\")\n"),
        ("ws/dirB/b.R", "sourceDir(\"dirA\")\n"),
    ]);

    recovery::reset();
    for file in &files {
        let _ = file.inherited_layers(&db, CollationView::Eager);
    }

    assert_inherited_layers_did_not_fire();
}

#[test]
fn test_inherited_layers_never_fires_on_ring_closed_by_edit() {
    // Acyclic pair, queried so `a`'s index memoizes from a prior revision,
    // then `b` is edited to close the ring and both are queried again.
    let mut db = TestDb::new();
    install_packages(&mut db, &["base"]);
    let files = scripts(&mut db, "w", &[
        ("w/a.R", "source(\"b.R\")\n"),
        ("w/b.R", "b_val <- 1\n"),
    ]);
    let (a, b) = (files[0], files[1]);

    // Warm `a`'s index against the acyclic pair.
    let _ = a.semantic_index(&db);

    recovery::reset();
    b.set_source_text_override(&mut db)
        .to(Some("source(\"a.R\")\n".to_string()));
    let _ = a.inherited_layers(&db, CollationView::Eager);
    let _ = b.inherited_layers(&db, CollationView::Eager);

    assert_inherited_layers_did_not_fire();
}

#[test]
fn test_base_binds_fires_when_base_source_reaches_a_non_base_super_assignment() {
    // `other.R` calls `base_binds()`, which indexes base's `a.R`. That file
    // sources `script.R`, whose own `<<-` on the same name calls `base_binds()`
    // with the key already active. `zzz` has no registry entry in base, so
    // lookup falls through to `base_binds()`.
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[(
        "ws/base/R/a.R",
        "source(\"../../../script.R\")\n",
    )]);
    let root = library_root(&db, "libs/base");
    root.set_packages(&mut db).to(vec![base]);
    set_library_roots(&mut db, vec![root]);
    let files = scripts(&mut db, "", &[
        ("script.R", "f <- function() zzz <<- 1\n"),
        ("other.R", "g <- function() zzz <<- 1\n"),
    ]);

    recovery::reset();
    let _ = files[1].semantic_index(&db);

    assert_fired(&[
        "attached_packages(script.R)",
        "base_binds(base, zzz)",
        "export_values(script.R)",
        "export_writes(script.R)",
        "exports(script.R)",
        "exports(ws/base/R/a.R)",
        "semantic_index(script.R)",
        "semantic_index(ws/base/R/a.R)",
    ]);

    // The `semantic_index()` recoveries in the same cycle already report it to
    // the user on the file whose `source()` call closes it.
    let kinds: Vec<&str> = files[0]
        .diagnostics(&db)
        .iter()
        .map(|diagnostic| diagnostic.kind().as_str())
        .collect();
    assert_eq!(kinds, ["source-cycle"]);
}
