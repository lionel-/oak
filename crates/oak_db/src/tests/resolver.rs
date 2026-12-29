use std::collections::HashSet;
use std::ops::Range;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index::semantic_index::AmbiguityReason;
use oak_index::semantic_index::AttachRegion;
use oak_index::semantic_index::CalleeKind;
use oak_index::semantic_index::CalleeUsage;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::EvalEnv;
use oak_index::semantic_index::EvalTiming;
use oak_index::semantic_index::OccurrenceUses;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::ScopeKind;
use oak_index::semantic_index::SemanticCallKind;
use oak_index::semantic_index::SemanticDiagnostic;
use oak_index::semantic_index::SemanticIndex;
use oak_index::semantic_index::UseKind;
use oak_package_metadata::namespace::Import;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use stdext::SortedVec;

use crate::package_resolve::Binding;
use crate::package_resolve::Condition;
use crate::stub_file;
use crate::test_path::file_path;
pub(super) use crate::testing::install_packages;
use crate::tests::finding_kind;
use crate::tests::lookup_readers::install_library;
use crate::tests::test_db::library_root;
use crate::tests::test_db::make_package;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::DiagnosticFinding;
use crate::File;
use crate::FileRevision;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::PackageFiles;
use crate::Root;

const SEMANTIC_INDEX: &str = "File::semantic_index";

mod attach_parity;
mod package_lookup;

fn make_script(db: &mut TestDb, name: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(name),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

/// Build a fresh workspace root, attach the given scripts, register
/// it on the singleton `WorkspaceRoots` input.
fn setup_workspace(db: &mut TestDb, scripts: &[(&str, &str)]) -> (Root, Vec<File>) {
    let root = workspace_root(db, "");
    let scripts: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| make_script(db, name, contents))
        .collect();
    root.set_scripts(db).to(scripts.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    (root, scripts)
}

/// Build a `pkg`-named workspace package with `files` as its collation-ordered
/// `R/` sources and an empty NAMESPACE. Returns the files in collation order.
fn setup_package(db: &mut TestDb, files: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "pkg");
    let pkg = Package::new(
        db,
        file_path("pkg/DESCRIPTION"),
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    );
    let entities: Vec<File> = files
        .iter()
        .map(|(path, contents)| {
            File::new(
                db,
                file_path(path),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(pkg),
            )
        })
        .collect();
    pkg.set_source_files(db, entities.clone());
    root.set_packages(db).to(vec![pkg]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    entities
}

/// Build a `pkg` package whose `tests/testthat/` files are `scripts` (so they
/// resolve as test files, not `R/` sources). Returns the script files in the
/// given order.
fn setup_testthat(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "pkg");
    let pkg = Package::new(
        db,
        file_path("pkg/DESCRIPTION"),
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    );
    let entities: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| {
            File::new(
                db,
                file_path(path),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(pkg),
            )
        })
        .collect();
    pkg.set_scripts(db).to(entities.clone());
    root.set_packages(db).to(vec![pkg]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    entities
}

#[test]
fn test_testthat_test_that_is_nse_without_library() {
    // The runner attaches testthat before a test file's body runs, so a bare
    // `test_that` resolves to its NSE annotation with no `library(testthat)`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["testthat"]);
    let files = setup_testthat(&mut db, &[(
        "pkg/tests/testthat/test-a.R",
        "test_that(\"x\", {\n    y <- 1\n})\n",
    )]);

    let index = files[0].semantic_index(&db);
    let test_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(test_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );

    let testthat = db
        .default_environment()
        .package_by_name(&db, "testthat")
        .unwrap();
    testthat.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(files[0].semantic_index(&db).scope_ids().count(), 1);
}

#[test]
fn test_testthat_helper_attach_enables_nse() {
    // A `helper*.R` file is sourced into the test env before the body runs, so
    // its `library(shiny)` puts shiny on the search path and the test's bare
    // `reactive` is NSE.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let files = setup_testthat(&mut db, &[
        ("pkg/tests/testthat/helper-x.R", "library(shiny)\n"),
        (
            "pkg/tests/testthat/test-a.R",
            "reactive({\n    x <- 1\n})\n",
        ),
    ]);

    let index = files[1].semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_testthat_helper_definition_shadows() {
    // A `helper*.R` file defines `local`, so the test's bare `local` resolves
    // to that helper definition rather than base's NSE `local`. No NSE scope.
    let mut db = TestDb::new();
    let files = setup_testthat(&mut db, &[
        ("pkg/tests/testthat/helper-x.R", "local <- function(x) x\n"),
        ("pkg/tests/testthat/test-a.R", "local({\n    y <- 1\n})\n"),
    ]);

    let index = files[1].semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_namespace_import_from_enables_nse() {
    // `importFrom(shiny, reactive)` brings `reactive` into the package
    // namespace, so a bare `reactive` call resolves to shiny's NSE annotation
    // with no `library()`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let root = workspace_root(&db, "ws");
    let namespace = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "shiny".to_string(),
        }],
        ..Default::default()
    };
    let (pkg, files) = make_package(&mut db, "pkg", namespace, &[(
        "ws/pkg/R/a.R",
        "reactive({\n    x <- 1\n})\n",
    )]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_namespace_bulk_import_enables_nse() {
    let mut db = TestDb::new();
    let (caller, file, shiny) = bulk_import_shiny(&mut db);
    attach_to_workspace(&mut db, caller);
    install(&mut db, &[shiny]);

    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn a_bulk_import_of_workspace_shiny_supplies_the_shipped_effect() {
    let mut db = TestDb::new();
    let (caller, file, shiny) = bulk_import_shiny(&mut db);
    let root = workspace_root(&db, "ws");
    root.set_packages(&mut db).to(vec![caller, shiny]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
    assert_eq!(index.export("x").count(), 0);
}

fn bulk_import_shiny(db: &mut TestDb) -> (Package, File, Package) {
    let namespace = Namespace {
        package_imports: vec!["shiny".to_string()],
        ..Default::default()
    };
    let (caller, files) = make_package(db, "caller", namespace, &[(
        "ws/caller/R/a.R",
        "reactive({ x <- 1 })",
    )]);
    let (shiny, _) = make_package(db, "shiny", exporting(&["reactive"]), &[]);
    (caller, files[0], shiny)
}

#[test]
fn qualified_calls_take_a_workspace_packages_shipped_effect() {
    let mut db = TestDb::new();
    let (shiny, files) = make_package(&mut db, "shiny", exporting(&["reactive"]), &[(
        "ws/shiny/R/a.R",
        "shiny::reactive({ x <- 1 }); shiny:::reactive({ y <- 1 })",
    )]);
    attach_to_workspace(&mut db, shiny);
    assert_eq!(files[0].semantic_index(&db).scope_ids().count(), 3);
}

#[test]
fn only_internal_calls_can_take_an_unexported_shipped_effect() {
    let mut db = TestDb::new();
    let (shiny, _) = make_package(&mut db, "shiny", Namespace::default(), &[]);
    install(&mut db, &[shiny]);
    let file = make_script(
        &mut db,
        "app.R",
        "shiny::reactive({ x <- 1 }); shiny:::reactive({ y <- 1 })",
    );
    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(index.export("x").count(), 1);
    assert_eq!(index.export("y").count(), 0);
}

#[test]
fn test_namespace_reexport_chases_to_source_package() {
    // `caller` imports `reactive` from `mypkg`, which re-exports it from shiny
    // (`importFrom(shiny, reactive)`). The NSE annotation lives under shiny, so
    // resolution follows one hop through `mypkg`'s import to `shiny`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "ws");

    let caller_ns = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "mypkg".to_string(),
        }],
        ..Default::default()
    };
    let (caller, files) = make_package(&mut db, "caller", caller_ns, &[(
        "ws/caller/R/a.R",
        "reactive({\n    x <- 1\n})\n",
    )]);

    let mypkg_ns = Namespace {
        exports: SortedVec::from_vec(vec!["reactive".to_string()]),
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "shiny".to_string(),
        }],
        ..Default::default()
    };
    let (mypkg, _) = make_package(&mut db, "mypkg", mypkg_ns, &[]);

    root.set_packages(&mut db).to(vec![caller, mypkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_namespace_reexport_requires_export() {
    // `caller` importFroms `reactive` from `mypkg`, but `mypkg` only importFroms
    // it from shiny without re-exporting it. mypkg doesn't hand `reactive` to
    // its importers (R errors "could not find function"), so the bare call is
    // not NSE. The re-export chase is gated on mypkg's own exports, same as
    // `Package::resolve`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "ws");

    let caller_ns = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "mypkg".to_string(),
        }],
        ..Default::default()
    };
    let (caller, files) = make_package(&mut db, "caller", caller_ns, &[(
        "ws/caller/R/a.R",
        "reactive({\n    x <- 1\n})\n",
    )]);

    // mypkg imports reactive from shiny but does NOT export it.
    let mypkg_ns = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "shiny".to_string(),
        }],
        ..Default::default()
    };
    let (mypkg, _) = make_package(&mut db, "mypkg", mypkg_ns, &[]);

    root.set_packages(&mut db).to(vec![caller, mypkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_testthat_namespace_import_enables_nse() {
    // A test file runs in a child of the package's namespace, so the package's
    // `importFrom(shiny, reactive)` is visible to the test body: a bare
    // `reactive` is NSE without any `library()`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let root = workspace_root(&db, "pkg");
    let namespace = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "shiny".to_string(),
        }],
        ..Default::default()
    };
    let pkg = Package::new(
        &db,
        file_path("pkg/DESCRIPTION"),
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let test = File::new(
        &db,
        file_path("pkg/tests/testthat/test-a.R"),
        FileRevision::zero(),
        Some("reactive({\n    x <- 1\n})\n".to_string()),
        Some(pkg),
    );
    pkg.set_scripts(&mut db).to(vec![test]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = test.semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_sibling_definition_shadows_attached_nse() {
    // `a.R` defines `reactive`, so in the later `b.R` the bare `reactive` call
    // resolves to that sibling definition, not shiny's NSE function, even
    // though `b.R` attaches shiny. A collation predecessor's binding beats the
    // attached search path, so no NSE scope is pushed.
    let mut db = TestDb::new();
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", "reactive <- function(x) x\n"),
        ("pkg/R/b.R", "library(shiny)\nreactive({\n    x <- 1\n})\n"),
    ]);
    let b = files[1];

    let index = b.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_namespace_import_shadows_attached_nse() {
    // The package importFroms `reactive` from `dep`, which exports it as a plain
    // function, and `a.R` also attaches shiny, whose `reactive` is NSE. R
    // searches the namespace before the attached search path, so the plain
    // `dep::reactive` binds the name and shadows shiny's NSE one. Export-driven
    // shadowing: the namespace import stops the walk even though it has no
    // effect, so the bare call is not NSE.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let root = workspace_root(&db, "ws");
    let namespace = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "dep".to_string(),
        }],
        ..Default::default()
    };
    let (pkg, files) = make_package(&mut db, "pkg", namespace, &[(
        "ws/pkg/R/a.R",
        "library(shiny)\nreactive({\n    x <- 1\n})\n",
    )]);
    let dep_ns = Namespace {
        exports: SortedVec::from_vec(vec!["reactive".to_string()]),
        ..Default::default()
    };
    let (dep, _) = make_package(&mut db, "dep", dep_ns, &[(
        "ws/dep/R/z.R",
        "reactive <- function(x) x\n",
    )]);
    root.set_packages(&mut db).to(vec![pkg, dep]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_higher_attach_plain_export_shadows_lower_nse() {
    // `a.R` attaches shiny (NSE `reactive`) then `dep`, which exports `reactive`
    // as a plain function. `dep` is attached last, so it's highest on the search
    // path and its plain `reactive` binds the name, shadowing shiny's NSE one.
    // The bare call is not NSE.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let root = workspace_root(&db, "ws");
    let dep_ns = Namespace {
        exports: SortedVec::from_vec(vec!["reactive".to_string()]),
        ..Default::default()
    };
    let (dep, _) = make_package(&mut db, "dep", dep_ns, &[(
        "ws/dep/R/z.R",
        "reactive <- function(x) x\n",
    )]);
    let (pkg, files) = make_package(&mut db, "pkg", Namespace::default(), &[(
        "ws/pkg/R/a.R",
        "library(shiny)\nlibrary(dep)\nreactive({\n    x <- 1\n})\n",
    )]);
    root.set_packages(&mut db).to(vec![pkg, dep]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 1);
}

#[test]
fn test_later_sibling_does_not_shadow() {
    // `b.R` defines `reactive`, but it's a collation successor of `a.R`, so it
    // hasn't loaded when `a.R` runs. `a.R`'s bare `reactive` still resolves to
    // shiny (attached in `a.R`) and stays NSE. The predecessors-only rule.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", "library(shiny)\nreactive({\n    x <- 1\n})\n"),
        ("pkg/R/b.R", "reactive <- function(x) x\n"),
    ]);
    let a = files[0];

    let index = a.semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_predecessor_sibling_attach_enables_nse() {
    // `a.R` attaches shiny at top level. By the time `b.R` loads shiny is on
    // the search path, so `b.R`'s bare `reactive` is NSE without a `library()`
    // of its own.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", "library(shiny)\n"),
        ("pkg/R/b.R", "reactive({\n    x <- 1\n})\n"),
    ]);
    let b = files[1];

    let index = b.semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_cross_file_source_injection() {
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\n"),
        ("b.R", "x <- 1\n"),
    ]);
    let (a, b) = (scripts[0], scripts[1]);

    let index = a.semantic_index(&db);
    let file_scope = ScopeId::from(0);

    let exports = index.exports();
    assert!(exports.contains_key("x"));

    let import_def = index
        .definitions(file_scope)
        .iter()
        .find(|(_, def)| matches!(def.kind(), DefinitionKind::Import { .. }));
    assert!(import_def.is_some());

    match import_def.unwrap().1.kind() {
        DefinitionKind::Import { file, name, .. } => {
            assert_eq!(file, &b.path(&db).to_url());
            assert_eq!(name, "x");
        },
        _ => unreachable!(),
    }
}

#[test]
fn test_editing_sourced_file_invalidates_caller_index() {
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\n"),
        ("b.R", "x <- 1\n"),
    ]);
    let (a, b) = (scripts[0], scripts[1]);

    let _ = a.semantic_index(&db);
    assert_eq!(db.executions("semantic_index"), 2);

    // Add a new top-level definition in `b`. `a` sees `b`'s exports
    // change, so its index must re-run.
    b.set_source_text_override(&mut db)
        .to(Some("x <- 1\ny <- 2\n".to_string()));
    let _ = a.semantic_index(&db);
    // 4 = 2 initial (a + b) + 2 re-runs (b's parse and index invalidate
    // first via the contents bump, then a's index re-runs because its
    // dep on b's index lost validity).
    assert_eq!(db.executions("semantic_index"), 4);

    let index = a.semantic_index(&db);
    let exports = index.exports();
    assert!(exports.contains_key("x"));
    assert!(exports.contains_key("y"));
}

#[test]
fn test_source_cycle_preserves_local_analysis() {
    // `a` sources `b`, `b` sources `a`. Salsa breaks the cycle by
    // rebuilding one side with `NoopImportsResolver`, so that side keeps its
    // own local definitions but loses the cross-file imports from the
    // cycle partner. The other side completes normally.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\nx_a <- 1\n"),
        ("b.R", "source(\"a.R\")\nx_b <- 2\n"),
    ]);
    let (a, b) = (scripts[0], scripts[1]);

    let index_a = a.semantic_index(&db);
    let index_b = b.semantic_index(&db);

    // Both files keep their own local binding regardless of which side
    // salsa picks as the cycle break point.
    assert!(index_a.exports().contains_key("x_a"));
    assert!(index_b.exports().contains_key("x_b"));
}

#[test]
fn test_library_in_sourced_file_records_attach_call() {
    // R runtime: `source("helpers.R")` runs every top-level statement
    // in `helpers.R`, including its `library()` calls. Those attaches
    // persist in the caller's search path, so `SalsaImportsResolver`
    // plumbs the sourced file's `file_attached_packages` through
    // `SourceResolution` and the builder re-records them as `Attach`
    // semantic calls at the `source()` call's offset.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("helpers.R", "library(dplyr)\n"),
        ("analysis.R", "source(\"helpers.R\")\n"),
    ]);
    let analysis = scripts[1];

    let index = analysis.semantic_index(&db);
    let attaches: Vec<&str> = index
        .semantic_calls()
        .iter()
        .filter_map(|c| match c.kind() {
            SemanticCallKind::Attach { package, .. } => Some(package.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(attaches, vec!["dplyr"]);
}

#[test]
fn test_library_propagates_transitively_through_source_chains() {
    // a sources b sources c; c does `library(dplyr)`. Each hop's
    // `SalsaImportsResolver` pulls the previous file's attaches through
    // `file_attached_packages`, so `dplyr` ends up recorded as an
    // attach in `a`'s semantic_index.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("c.R", "library(dplyr)\n"),
        ("b.R", "source(\"c.R\")\n"),
        ("a.R", "source(\"b.R\")\n"),
    ]);
    let a = scripts[2];

    let index = a.semantic_index(&db);
    let attaches: Vec<&str> = index
        .semantic_calls()
        .iter()
        .filter_map(|c| match c.kind() {
            SemanticCallKind::Attach { package, .. } => Some(package.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(attaches, vec!["dplyr"]);
}

#[test]
fn test_qualified_attach_of_missing_package_in_sourced_sibling_keeps_source() {
    // Looking up cross-file attaches to suppress `b.R`'s missing-package
    // warning during indexing would re-enter `a.R`'s index through its
    // `source()` of `b.R`. The qualified attach call avoids that lookup during
    // effect resolution, so this test isolates the diagnostic's dependency.
    let mut db = TestDb::new();
    let a_source = "base::source(\"R/b.R\")\nfrom_b\n";
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", a_source),
        (
            "pkg/R/b.R",
            "base::require(pkgNotInstalled, quietly = TRUE)\nfrom_b <- 1\n",
        ),
    ]);
    let (a, b) = (files[0], files[1]);

    let offset = TextSize::from(a_source.rfind("from_b").unwrap() as u32);
    let definitions = a.resolve_at(&db, offset);
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].file(&db), b);

    let a_kinds: Vec<&str> = a.diagnostics(&db).iter().map(finding_kind).collect();
    let b_kinds: Vec<&str> = b.diagnostics(&db).iter().map(finding_kind).collect();
    assert_eq!(a_kinds, Vec::<&str>::new());
    assert_eq!(b_kinds, vec!["UninstalledPackage"]);
}

#[test]
fn test_qualified_attach_order_ambiguity_in_sourced_sibling_keeps_source() {
    // Reading pre-file attaches while indexing `b.R` can re-enter
    // `File::semantic_index()` for `a.R`, which sources `b.R`. Cycle recovery
    // then loses `from_b`, even though the `source()` calls form no cycle.
    let mut db = TestDb::new();
    install_packages(&mut db, &["stats", "utils"]);
    let a_source = "base::source(\"R/b.R\")\nfrom_b\n";
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", a_source),
        (
            "pkg/R/b.R",
            "\
if (flag) {
  base::library(stats)
  base::library(utils)
} else {
  base::library(utils)
  base::library(stats)
}
from_b <- 1
",
        ),
    ]);
    let (a, b) = (files[0], files[1]);

    let offset = TextSize::from(a_source.rfind("from_b").unwrap() as u32);
    let definitions = a.resolve_at(&db, offset);
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].file(&db), b);

    let a_kinds: Vec<&str> = a.diagnostics(&db).iter().map(finding_kind).collect();
    assert_eq!(a_kinds, Vec::<&str>::new());
}

#[test]
fn test_closure_capture_with_source_before_function() {
    // source() comes first, so by the time `f`'s body is walked the
    // file-scope symbol table already has `helper` flagged
    // `IS_BOUND` via the injected Import. The free-variable lookup
    // inside `f` finds it through the existing enclosing-snapshot
    // machinery, no pre-scan needed.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        (
            "script.R",
            "source(\"helpers.R\")\nf <- function() helper\n",
        ),
        ("helpers.R", "helper <- 1\n"),
    ]);
    let script = scripts[0];

    let index = script.semantic_index(&db);
    let file_scope = ScopeId::from(0);
    let fn_scope = ScopeId::from(1);

    // The function body's lone use is `helper`. Its enclosing snapshot
    // should point at the file scope and the bindings should be
    // non-empty (containing the Import).
    let fn_map = index.use_def_map(fn_scope);
    let use_id = oak_index::UseId::from(0);
    let bindings = fn_map.bindings_at_use(use_id);
    assert!(bindings.may_be_unbound());

    let (enclosing_scope, enclosing_bindings) = index
        .enclosing_bindings(fn_scope, use_id)
        .expect("`helper` should have an enclosing snapshot at the file scope");
    assert_eq!(enclosing_scope, file_scope);
    assert!(!enclosing_bindings.definitions().is_empty());

    // The enclosing binding is the Import injected by source().
    let def_id = enclosing_bindings.definitions()[0];
    let def = &index.definitions(file_scope)[def_id];
    assert!(matches!(def.kind(), DefinitionKind::Import { .. }));
}

#[test]
fn test_sourced_file_library_attaches_in_caller() {
    // `b.R` calls `library(foo)`. After `a.R` sources `b.R`, the
    // resolver carries `foo` into `a`'s attached-packages set, so a
    // scope query against `a` sees the same packages it would see if
    // the `library(foo)` call had appeared directly in `a`.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\n"),
        ("b.R", "library(foo)\n"),
    ]);
    let a = scripts[0];

    let index = a.semantic_index(&db);
    assert!(index.attached_packages().contains(&"foo"));
}

#[test]
fn test_attached_package_enables_nse_scope() {
    // `library(shiny)` attaches shiny, so the eager `reactive` resolves through
    // `SalsaImportsResolver::resolve_effects` walking the `attached` set to
    // shiny's NSE annotation and pushes a lazy nested scope. Base-only
    // resolution would miss it.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let (_, scripts) = setup_workspace(&mut db, &[(
        "app.R",
        "library(shiny)\nreactive({\n    x <- 1\n})\n",
    )]);
    let app = scripts[0];

    let index = app.semantic_index(&db);
    let reactive_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(reactive_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn test_base_nse_resolves_with_no_attaches() {
    // No attaches, so the search-path walk falls straight through to base:
    // `local` is a base NSE function and still pushes its nested scope. Guards
    // the base fallback through the new attached-walk code path.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[("s.R", "local({\n    x <- 1\n})\n")]);
    let s = scripts[0];

    let index = s.semantic_index(&db);
    let local_scope = ScopeId::from(1);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(local_scope).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );

    install_packages(&mut db, &["base"]);
    let base = db
        .default_environment()
        .package_by_name(&db, "base")
        .unwrap();
    base.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(s.semantic_index(&db).scope_ids().count(), 1);
}

/// A package file whose index consults base's export names for `local` (an
/// NSE call) and `mean` (a `<<-` target), with base installed and exporting
/// `names`.
fn base_exports_package(names: &[&str]) -> (TestDb, Package, File) {
    let mut db = TestDb::new();
    install_packages(&mut db, &["base"]);
    let base = db
        .default_environment()
        .package_by_name(&db, "base")
        .unwrap();
    base.set_export_names(&mut db, Some(base_names(names)));
    let files = setup_package(&mut db, &[(
        "pkg/R/a.R",
        "f <- function() {\n    local({\n        x <- 1\n    })\n    mean <<- 1\n}\n",
    )]);
    (db, base, files[0])
}

fn base_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn test_unrelated_base_export_change_does_not_rebuild_package_index() {
    let (mut db, base, file) = base_exports_package(&["local", "mean"]);
    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 3);
    assert_locked_super_assignment(index, "mean", "base");
    assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 1);

    base.set_export_names(&mut db, Some(base_names(&["local", "mean", "sum"])));
    let _ = file.semantic_index(&db);
    assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 1);
}

#[test]
fn test_base_export_change_of_a_consulted_name_rebuilds_package_index() {
    let (mut db, base, file) = base_exports_package(&["local", "mean"]);
    let _ = file.semantic_index(&db);

    // Without `local` among base's exports, the call no longer opens an NSE
    // scope.
    base.set_export_names(&mut db, Some(base_names(&["mean"])));
    let index = file.semantic_index(&db);
    assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 2);
    assert_eq!(index.scope_ids().count(), 2);
    assert_locked_super_assignment(index, "mean", "base");

    // Without `mean`, nothing binds the `<<-` target.
    base.set_export_names(&mut db, Some(base_names(&["local"])));
    let index = file.semantic_index(&db);
    assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 3);
    assert_eq!(index.scope_ids().count(), 3);
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_lazy_library_in_sourced_file_does_not_attach_in_caller() {
    // `b.R` calls `library(shiny)` inside a function body, so it attaches only
    // if that function runs. Sourcing `b.R` defines the function but never
    // calls it, so `shiny` must not be forwarded into the caller. `b.R`'s
    // eager top-level `library(dplyr)` does forward.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\n"),
        ("b.R", "library(dplyr)\nf <- function() library(shiny)\n"),
    ]);
    let a = scripts[0];

    let index = a.semantic_index(&db);
    let attaches = index.attached_packages();
    assert!(attaches.contains(&"dplyr"));
    assert!(!attaches.contains(&"shiny"));
}

#[test]
fn test_source_to_unregistered_url_resolves_to_none() {
    // `a.R` sources `b.R` but `b.R` isn't registered. The `Source`
    // semantic call is still recorded so diagnostics can flag the
    // unresolved import; no `Import` definition lands in `a`'s file
    // scope.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[("a.R", "source(\"b.R\")\n")]);
    let a = scripts[0];

    let index = a.semantic_index(&db);

    let imports = index
        .definitions(ScopeId::from(0))
        .iter()
        .any(|(_, def)| matches!(def.kind(), DefinitionKind::Import { .. }));
    assert!(!imports);

    let source_calls: Vec<_> = index
        .semantic_calls()
        .iter()
        .filter_map(|c| match c.kind() {
            SemanticCallKind::Source { path, resolved } => Some((path.as_str(), resolved)),
            _ => None,
        })
        .collect();
    assert_eq!(source_calls, [("b.R", &None)]);
}

#[test]
fn test_source_resolves_absolute_path() {
    // `source("/abs/b.R")` joins to an absolute path regardless of
    // `a`'s parent directory. The target URL is reconstructed
    // unambiguously and the registered script at that URL is found.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"/abs/b.R\")\n"),
        ("abs/b.R", "x <- 1\n"),
    ]);
    let a = scripts[0];

    let index = a.semantic_index(&db);
    assert!(index.exports().contains_key("x"));
}

#[test]
fn test_source_chain_propagates_exports_transitively() {
    // a sources b, b sources c, c defines x_c. Each Import is recorded
    // at its `source()` call site, and `file_exports` walks them all
    // out, so a sees x_a, x_b (forwarded from b), and x_c (forwarded
    // from b which forwarded it from c).
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "source(\"b.R\")\nx_a <- 1\n"),
        ("b.R", "source(\"c.R\")\nx_b <- 2\n"),
        ("c.R", "x_c <- 3\n"),
    ]);
    let a = scripts[0];

    let exports = a.semantic_index(&db).exports();
    assert!(exports.contains_key("x_a"));
    assert!(exports.contains_key("x_b"));
    assert!(exports.contains_key("x_c"));
}

#[test]
#[ignore = "known limitation: pre-scan does not yet detect `source()` injection. \
            When source() follows the function definition, the function's free-variable \
            lookup runs before the Import lands in the file scope, so the enclosing \
            snapshot misses it. Fixing this requires extending the pre-scan to consult \
            the resolver for source() / library() targets -- the same extension NSE \
            scope resolution needs to detect imported NSE call targets that are \
            brought in by source() / library() later in the file. TODO(nse)"]
fn test_closure_capture_with_source_after_function() {
    // Function defined first, source() injected after. The walk
    // processes `f`'s body before the source() call, so when
    // `register_enclosing_snapshot` looks up `helper` in the file
    // scope, neither the symbol table nor the pre-scan knows about it
    // yet, and the snapshot doesn't register.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        (
            "script.R",
            "f <- function() helper\nsource(\"helpers.R\")\n",
        ),
        ("helpers.R", "helper <- 1\n"),
    ]);
    let script = scripts[0];

    let index = script.semantic_index(&db);
    let fn_scope = ScopeId::from(1);

    let use_id = oak_index::UseId::from(0);
    assert!(index.enclosing_bindings(fn_scope, use_id).is_some());
}

#[test]
fn test_source_anchors_relative_to_workspace_root() {
    // With no enclosing environment directory, assume a session started at
    // the workspace root. `source("b.R")` targets `proj/b.R`, not `proj/sub/b.R`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "proj");
    let a = File::new(
        &db,
        file_path("proj/sub/a.R"),
        FileRevision::zero(),
        Some("source(\"b.R\")\n".to_string()),
        None,
    );
    let b = File::new(
        &db,
        file_path("proj/b.R"),
        FileRevision::zero(),
        Some("x <- 1\n".to_string()),
        None,
    );
    root.set_scripts(&mut db).to(vec![a, b]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = a.semantic_index(&db);
    assert!(index.exports().contains_key("x"));
}

#[test]
fn test_source_anchors_to_parent_dir_when_no_workspace() {
    // Calling file isn't under any workspace root, so the anchor
    // falls back to the file's own parent directory.
    let mut db = TestDb::new();
    let a = File::new(
        &db,
        file_path("dir/a.R"),
        FileRevision::zero(),
        Some("source(\"b.R\")\n".to_string()),
        None,
    );
    let b = File::new(
        &db,
        file_path("dir/b.R"),
        FileRevision::zero(),
        Some("x <- 1\n".to_string()),
        None,
    );
    db.orphan_root()
        .set_files(&mut db)
        .to(HashSet::from([a, b]));

    let index = a.semantic_index(&db);
    assert!(index.exports().contains_key("x"));
}

/// Distinct function names in the two `utils.R` files identify which anchor
/// resolved the source path. The caller supplies any environment directories.
fn setup_subproject(db: &mut TestDb, script: &str) -> (Root, File) {
    let root = workspace_root(db, "proj");
    let top = make_script(db, "proj/utils.R", "top_fn <- function() 1\n");
    let sub = make_script(db, "proj/sub/utils.R", "sub_fn <- function() 1\n");
    let script = make_script(db, "proj/sub/script.R", script);
    root.set_scripts(db).to(vec![top, sub, script]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    (root, script)
}

#[test]
fn test_source_anchors_at_environment_dir() {
    // Starting the session in `proj/sub` makes `../utils.R` target `proj/utils.R`.
    let mut db = TestDb::new();
    let (root, script) = setup_subproject(&mut db, "source(\"../utils.R\")\n");
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);

    let index = script.semantic_index(&db);
    assert!(index.exports().contains_key("top_fn"));
}

#[test]
fn test_source_in_environment_dir_does_not_fall_back_to_workspace_root() {
    let mut db = TestDb::new();
    let (root, script) = setup_subproject(&mut db, "source(\"utils.R\")\n");
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);

    let index = script.semantic_index(&db);
    assert!(index.exports().contains_key("sub_fn"));
    assert!(!index.exports().contains_key("top_fn"));
}

#[test]
fn test_source_in_environment_dir_misses_workspace_root_paths() {
    // `sub/utils.R` written against the workspace root doesn't resolve from
    // the environment directory `proj/sub` (it would be `proj/sub/sub/utils.R`).
    let mut db = TestDb::new();
    let (root, script) = setup_subproject(&mut db, "source(\"sub/utils.R\")\n");
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);

    let index = script.semantic_index(&db);
    assert!(!index.exports().contains_key("sub_fn"));
}

#[test]
fn test_source_anchors_at_nearest_environment_dir() {
    let mut db = TestDb::new();
    let (root, script) = setup_subproject(&mut db, "source(\"utils.R\")\n");
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj"), file_path("proj/sub")]);

    let index = script.semantic_index(&db);
    assert!(index.exports().contains_key("sub_fn"));
    assert!(!index.exports().contains_key("top_fn"));
}

#[test]
fn test_source_chain_anchors_each_file_separately() {
    // Per-file anchoring makes the nested `source("utils.R")` load
    // `proj/sub/utils.R`, exporting `sub_fn` through `main.R`. R would load
    // `proj/utils.R` and define `top_fn` in a session whose working directory
    // remains `proj`, because these `source()` calls do not change `getwd()`.
    let mut db = TestDb::new();
    let (root, _) = setup_subproject(&mut db, "source(\"utils.R\")\n");
    let main = make_script(&mut db, "proj/main.R", "source(\"sub/script.R\")\n");
    let mut scripts = root.scripts(&db).clone();
    scripts.push(main);
    root.set_scripts(&mut db).to(scripts);
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);

    let index = main.semantic_index(&db);
    assert!(index.exports().contains_key("sub_fn"));
    assert!(!index.exports().contains_key("top_fn"));
}

#[test]
fn test_source_anchor_follows_environment_dir_changes() {
    // Changing `environment_dirs` must invalidate the cached `semantic_index()`
    // even though the source text is unchanged.
    let mut db = TestDb::new();
    let (root, script) = setup_subproject(&mut db, "source(\"utils.R\")\n");
    assert!(script.semantic_index(&db).exports().contains_key("top_fn"));

    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);
    let index = script.semantic_index(&db);
    assert!(index.exports().contains_key("sub_fn"));
    assert!(!index.exports().contains_key("top_fn"));

    root.set_environment_dirs(&mut db).to(vec![]);
    let index = script.semantic_index(&db);
    assert!(index.exports().contains_key("top_fn"));
    assert!(!index.exports().contains_key("sub_fn"));
}

#[test]
fn test_source_dir_anchors_at_environment_dir() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "proj");
    let main = make_script(&mut db, "proj/sub/main.R", "sourceDir(\"R\")\n");
    let top = make_script(&mut db, "proj/R/top.R", "top_fn <- function() 1\n");
    let sub = make_script(&mut db, "proj/sub/R/sub.R", "sub_fn <- function() 1\n");
    root.set_scripts(&mut db).to(vec![main, top, sub]);
    root.set_environment_dirs(&mut db)
        .to(vec![file_path("proj/sub")]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = main.semantic_index(&db);
    assert!(index.exports().contains_key("sub_fn"));
    assert!(!index.exports().contains_key("top_fn"));
}

#[test]
fn test_source_path_with_parent_dir_segments() {
    // `source("../b.R")` from `dir/sub/a.R` normalises to `dir/b.R`.
    // Exercises the `..` handling in `normalise_path`.
    let mut db = TestDb::new();
    let a = File::new(
        &db,
        file_path("dir/sub/a.R"),
        FileRevision::zero(),
        Some("source(\"../b.R\")\n".to_string()),
        None,
    );
    let b = File::new(
        &db,
        file_path("dir/b.R"),
        FileRevision::zero(),
        Some("x <- 1\n".to_string()),
        None,
    );
    db.orphan_root()
        .set_files(&mut db)
        .to(HashSet::from([a, b]));

    let index = a.semantic_index(&db);
    assert!(index.exports().contains_key("x"));
}

#[test]
fn test_sourced_names_are_minted_in_sorted_order() {
    // `source_resolution()` sorts the names it forwards, so the `Import`
    // definitions a sourcing file mints for them land in the arena in name
    // order rather than in the target's `FileExports` hash order.
    let mut db = TestDb::new();
    let (_, scripts) = setup_workspace(&mut db, &[
        ("helpers.R", "zeta <- 1\nalpha <- 2\nmu <- 3\n"),
        ("main.R", "source(\"helpers.R\")\n"),
    ]);
    let main = scripts[1];

    let index = main.semantic_index(&db);
    let exports = index.exports();
    let def_id = |name: &str| exports.get(name).unwrap()[0].0;

    assert!(def_id("alpha") < def_id("mu"));
    assert!(def_id("mu") < def_id("zeta"));
}

#[test]
fn test_super_assignment_to_attached_export_is_locked() {
    // `helper` has no registry annotation, so only `pkgx`'s NAMESPACE says
    // it's bound. R errors on the locked binding instead of assigning.
    let mut db = TestDb::new();
    let (pkgx, _) = make_package(&mut db, "pkgx", exporting(&["helper"]), &[]);
    install(&mut db, &[pkgx]);
    let (_, scripts) = setup_workspace(&mut db, &[(
        "script.R",
        "library(pkgx)\nf <- function() helper <<- 1\n",
    )]);

    let index = scripts[0].semantic_index(&db);
    assert!(index.symbols(ScopeId::from(0)).get("helper").is_none());
    assert_locked_super_assignment(index, "helper", "pkgx");
}

#[test]
fn test_super_assignment_to_unattached_export_assigns_globally() {
    let mut db = TestDb::new();
    let (pkgx, _) = make_package(&mut db, "pkgx", exporting(&["helper"]), &[]);
    install(&mut db, &[pkgx]);
    let (_, scripts) = setup_workspace(&mut db, &[("script.R", "f <- function() helper <<- 1\n")]);

    let index = scripts[0].semantic_index(&db);
    assert!(index.symbols(ScopeId::from(0)).get("helper").is_some());
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_to_default_search_path_export_is_locked() {
    // `stats` is attached at startup, so `median` is locked without any
    // `library()` call.
    let mut db = TestDb::new();
    let (stats, _) = make_package(&mut db, "stats", exporting(&["median"]), &[]);
    install(&mut db, &[stats]);
    let (_, scripts) = setup_workspace(&mut db, &[("script.R", "f <- function() median <<- 1\n")]);

    let index = scripts[0].semantic_index(&db);
    assert!(index.symbols(ScopeId::from(0)).get("median").is_none());
    assert_locked_super_assignment(index, "median", "stats");
}

#[test]
fn test_super_assignment_to_base_definition_is_locked() {
    // Base has no NAMESPACE, so its top-level definitions count as exports.
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[(
        "ws/base/R/eval.R",
        "local <- function(expr) expr\n",
    )]);
    install(&mut db, &[base]);
    let (_, scripts) = setup_workspace(&mut db, &[("script.R", "f <- function() local <<- 1\n")]);

    let index = scripts[0].semantic_index(&db);
    assert!(index.symbols(ScopeId::from(0)).get("local").is_none());
    assert_locked_super_assignment(index, "local", "base");
}

#[test]
fn test_super_assignment_in_base_to_own_definition_is_not_locked() {
    // Base's own files skip the base layer, which would otherwise read the
    // index being built. `local` is defined in a collation successor, which
    // the eager view omits, so the walk reaches the `base` package layer
    // itself.
    let mut db = TestDb::new();
    let (base, files) = make_package(&mut db, "base", Namespace::default(), &[
        ("ws/base/R/a.R", "f <- function() local <<- 1\n"),
        ("ws/base/R/b.R", "local <- function(expr) expr\n"),
    ]);
    install(&mut db, &[base]);

    let index = files[0].semantic_index(&db);
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_to_import_from_is_locked() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let root = workspace_root(&db, "ws");
    let namespace = Namespace {
        imports: vec![Import {
            name: "reactive".to_string(),
            package: "shiny".to_string(),
        }],
        ..Default::default()
    };
    let (pkg, files) = make_package(&mut db, "pkg", namespace, &[(
        "ws/pkg/R/a.R",
        "f <- function() reactive <<- 1\n",
    )]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[0].semantic_index(&db);
    // Names the package `reactive` comes from, not the importer `pkg`.
    assert_locked_super_assignment(index, "reactive", "shiny");
}

#[test]
fn test_super_assignment_to_namespace_sibling_is_not_locked() {
    // The sibling's `cache` shadows `other`'s export. Namespace bindings are
    // treated as assignable, which allows the `.onLoad` pattern.
    let mut db = TestDb::new();
    let (other, _) = make_package(&mut db, "other", exporting(&["cache"]), &[]);
    install(&mut db, &[other]);
    let root = workspace_root(&db, "ws");
    let namespace = Namespace {
        package_imports: vec!["other".to_string()],
        ..Default::default()
    };
    let (pkg, files) = make_package(&mut db, "pkg", namespace, &[
        ("ws/pkg/R/a.R", "cache <- NULL\n"),
        (
            "ws/pkg/R/b.R",
            ".onLoad <- function(libname, pkgname) cache <<- 1\n",
        ),
    ]);
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let index = files[1].semantic_index(&db);
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_from_package_script_to_own_export_is_locked() {
    // A `data-raw/` script belongs to `mypkg` but isn't loaded into its
    // namespace. Attaching `mypkg` gives it a locked package environment.
    let mut db = TestDb::new();
    let (mypkg, script) = package_with_script(
        &mut db,
        exporting(&["helper"]),
        "library(mypkg)\nf <- function() helper <<- 1\n",
    );
    install(&mut db, &[]);
    attach_to_workspace(&mut db, mypkg);

    let index = script.semantic_index(&db);
    assert_locked_super_assignment(index, "helper", "mypkg");
}

#[test]
fn test_super_assignment_from_package_script_continues_past_own_package() {
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[(
        "ws/base/R/eval.R",
        "local <- function(expr) expr\n",
    )]);
    install(&mut db, &[base]);
    let (mypkg, script) = package_with_script(
        &mut db,
        exporting(&["helper"]),
        "library(mypkg)\nf <- function() local <<- 1\n",
    );
    attach_to_workspace(&mut db, mypkg);

    let index = script.semantic_index(&db);
    assert_locked_super_assignment(index, "local", "base");
}

#[test]
fn test_fixme_top_level_super_assignment_to_shiny_sibling_binding_is_not_locked() {
    // FIXME This should report `LockedSuperAssignment`. Shiny's `R/` files
    // share an environment, which top-level `<<-` in `b.R` skips to reach
    // base's locked `local` binding. The resolver stops at `a.R` instead
    // because `File` layers do not identify shared environments.
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[(
        "ws/base/R/eval.R",
        "local <- function(expr) expr\n",
    )]);
    install(&mut db, &[base]);
    let (_, scripts) = setup_workspace(&mut db, &[
        ("app.R", "shinyApp(ui, server)\n"),
        ("R/a.R", "local <- 0\n"),
        ("R/b.R", "local <<- 1\n"),
    ]);

    let index = scripts[2].semantic_index(&db);
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_super_assignment_to_domain_only_base_function_is_not_locked() {
    // `base` has no sources or export names, so only registry entries with
    // effects establish its bindings. `loadNamespace()` declares argument
    // domains only, while `library()` has an attach effect.
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[]);
    install(&mut db, &[base]);
    let (_, scripts) = setup_workspace(&mut db, &[
        ("a.R", "loadNamespace <<- identity\n"),
        ("b.R", "library <<- identity\n"),
        ("c.R", "outer <- function() loadNamespace <<- identity"),
        (
            "d.R",
            "outer <- function() { inner <- function() loadNamespace <<- identity }",
        ),
    ]);

    // In all three scopes, `<<-` can reach the locked `base::loadNamespace`
    // binding in R. Oak needs more than an argument domain to report the lock.
    for script in [scripts[0], scripts[2], scripts[3]] {
        assert!(script.semantic_index(&db).diagnostics().is_empty());
    }
    assert_locked_super_assignment(scripts[1].semantic_index(&db), "library", "base");
}

fn package_with_script(db: &mut TestDb, namespace: Namespace, contents: &str) -> (Package, File) {
    let (mypkg, _) = make_package(db, "mypkg", namespace, &[]);
    let script = File::new(
        db,
        file_path("ws/mypkg/data-raw/script.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        Some(mypkg),
    );
    mypkg.set_scripts(db).to(vec![script]);
    (mypkg, script)
}

fn attach_to_workspace(db: &mut TestDb, package: Package) {
    let root = workspace_root(db, "ws");
    root.set_packages(db).to(vec![package]);
    db.workspace_roots().set_roots(db).to(vec![root]);
}

fn exporting(names: &[&str]) -> Namespace {
    Namespace {
        exports: SortedVec::from_vec(names.iter().map(|name| name.to_string()).collect()),
        ..Default::default()
    }
}

/// Install each of `packages` on its own library root, replacing any
/// previously installed packages.
fn install(db: &mut TestDb, packages: &[Package]) {
    let roots: Vec<Root> = packages
        .iter()
        .map(|package| {
            let root = library_root(db, &format!("libs/{}", package.name(db)));
            root.set_packages(db).to(vec![*package]);
            root
        })
        .collect();
    set_library_roots(db, roots);
}

fn assert_locked_super_assignment(
    index: &SemanticIndex,
    expected_name: &str,
    expected_package: &str,
) {
    assert_eq!(index.diagnostics().len(), 1);
    assert!(matches!(
        &index.diagnostics()[0],
        SemanticDiagnostic::LockedSuperAssignment { name, package, .. }
            if name == expected_name && package == expected_package
    ));
}

#[test]
fn test_direct_attach_scope_decision() {
    let mut db = TestDb::new();
    let mut packages = Vec::new();
    for (name, namespace) in [
        ("shiny", "export(reactive)"),
        ("mask", "export(reactive)"),
        ("same", "importFrom(shiny, reactive)\nexport(reactive)"),
        ("gap", "export(reactive)"),
        ("wrapper", ""),
        ("quiet", ""),
        ("unknownData", "export(reactive)"),
    ] {
        let (package, _) = make_package(&mut db, name, Namespace::parse(namespace).unwrap(), &[]);
        if name != "gap" {
            db.insert_file(
                package
                    .description_path(&db)
                    .as_path()
                    .unwrap()
                    .to_path_buf(),
                format!(
                    "Package: {name}\nVersion: 1.0\nDepends: {}\n",
                    if name == "wrapper" { "mask" } else { "" }
                ),
            );
        }
        if name == "unknownData" {
            package.set_has_lazy_data_index(&mut db).to(true);
        }
        packages.push(package);
    }
    install(&mut db, &packages);
    for (arm, args, expected_site) in [
        ("library(mask)", "{ y <- 1 }", Some("library(mask)")),
        (
            "library(mask) else reactive <- identity",
            "{ y <- 1 }",
            Some("library(mask)"),
        ),
        (
            "{library(wrapper); library(quiet)}",
            "{ y <- 1 }",
            Some("library(wrapper)"),
        ),
        ("library(gap)", "{ y <- 1 }", None),
        ("library(unknownData)", "{ y <- 1 }", None),
        ("library(same)", "{ y <- 1 }", None),
        ("library(mask)", "", None),
        ("{library(mask); library(same)}", "{ y <- 1 }", None),
    ] {
        let source = format!(
            "library(shiny)\ny <- 'a.R'\nif (flag) {arm}\nreactive({args})\nbase::source(y)"
        );
        let file = make_script(&mut db, "a.R", &source);
        let index = file.semantic_index(&db);
        let decisions: Vec<_> = index
            .diagnostics()
            .iter()
            .filter_map(|diagnostic| {
                let SemanticDiagnostic::AmbiguousCalleeResolution {
                    name,
                    call_range,
                    reason,
                } = diagnostic
                else {
                    return None;
                };
                if name != "reactive" {
                    return None;
                }
                let AmbiguityReason::ConditionalAttach { attach_range, .. } = reason else {
                    panic!("unexpected ambiguity: {reason:?}");
                };
                assert_eq!(
                    &source[usize::from(call_range.start())..usize::from(call_range.end())],
                    format!("reactive({args})")
                );
                Some(&source[usize::from(attach_range.start())..usize::from(attach_range.end())])
            })
            .collect();
        assert_eq!(decisions, expected_site.as_slice(), "{source}");
        if expected_site.is_some() || matches!(arm, "library(gap)" | "library(unknownData)") {
            assert!(file.source_sites(&db).is_empty());
        }
        assert_eq!(
            index.scope_ids().count(),
            if args.is_empty() { 1 } else { 2 }
        );
    }

    // There is no confirmed attach if the call used to attach shiny was itself disputed.
    let source = "if (flag) library <- identity\nif (a) library(shiny)\nreactive(x)";
    let file = make_script(&mut db, "a.R", source);
    assert!(!file.semantic_index(&db).diagnostics().iter().any(|diagnostic| matches!(diagnostic, SemanticDiagnostic::AmbiguousCalleeResolution {name, ..} if name == "reactive")));
}

#[test]
fn test_conditional_attach_disputes_local_scope() {
    for code in at_file_and_function_scope("if (k) library(mask); local({ x <- 1 })") {
        let mut db = TestDb::new();
        install_library(&mut db, &[("mask", "export(local)", None, "")]);
        let file = make_script(&mut db, "main.R", &code);
        let index = file.semantic_index(&db);
        let [SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason:
                AmbiguityReason::ConditionalAttach {
                    package,
                    attach_range,
                },
        }] = index.diagnostics()
        else {
            panic!("Expected one conditional attach for {code}")
        };
        assert_eq!(name, "local");
        assert_eq!(package, "mask");
        assert_eq!(
            &code[Range::<usize>::from(*call_range)],
            "local({ x <- 1 })"
        );
        assert_eq!(&code[Range::<usize>::from(*attach_range)], "library(mask)");
        let (scope, _) = index.scope_at(call_range.start());
        let children = index.child_scope_ids(scope).collect::<Vec<_>>();
        let [nested] = children[..] else {
            panic!("Expected the local scope")
        };
        assert_eq!(
            index.scope(nested).kind(),
            ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
        );
        assert!(index.symbols(nested).get("x").is_some());
    }
}

#[test]
fn test_conditional_attach_disputes_sourced_bindings() {
    for code in with_conditional_attach("mask", "source('a.R'); helper") {
        let mut db = TestDb::new();
        install_library(&mut db, &[("mask", "export(source)", None, "")]);
        let (_, files) = setup_workspace(&mut db, &[("main.R", &code), ("a.R", "helper <- 1")]);
        let index = files[0].semantic_index(&db);
        assert_eq!(index.diagnostics(), []);
        let [(scope, site, _)] = index.uses_of("helper")[..] else {
            panic!("Expected one helper read")
        };
        // In a function body the global `source()` imports into the body's
        // view of the global frame, which the read reaches through the file
        // scope's snapshot.
        let bindings = match index.enclosing_bindings(scope, site) {
            Some((file, bindings)) if scope != ScopeId::from(0) => {
                assert_eq!(file, ScopeId::from(0));
                assert_eq!(
                    index
                        .use_def_map(scope)
                        .bindings_at_use(site)
                        .definition_count(),
                    0
                );
                bindings
            },
            _ => index.use_def_map(scope).bindings_at_use(site),
        };
        assert_eq!(
            (bindings.definition_count(), bindings.may_be_unbound()),
            (1, true)
        );
    }
}

/// A branch in an enclosing scan can mask the callee, but neither an
/// earlier nor a later attach proves which path reaches a call to `f`.
#[test]
fn test_enclosing_conditional_attach_vetoes_without_a_witness() {
    for (block, dynamic) in [
        ("local({ x <- 1 })", false),
        ("local({ x <- 'a.R'; source(x) })", true),
    ] {
        let definition = format!("f <- function() {{ {block} }}");
        let called = format!("{definition}; f(); if (k) library(mask)");
        for body in [
            format!("if (k) library(mask); {definition}"),
            called.clone(),
        ] {
            for code in at_file_and_function_scope(&body) {
                // The known call `f()` runs before the attach, so its
                // evaluation uses base `local()` and sources `a.R` at the
                // call, in either context. See below. The written body's
                // `local()` stays disputed in both contexts.
                if dynamic && body == called {
                    continue;
                }
                let mut db = TestDb::new();
                install_library(&mut db, &[("mask", "export(local)", None, "")]);
                let file = make_script(&mut db, "main.R", &code);
                let index = file.semantic_index(&db);
                assert_eq!(index.diagnostics(), []);
                assert!(file.diagnostics(&db).is_empty());
                assert_eq!(
                    index
                        .scope_ids()
                        .filter(|&scope| index.scope(scope).kind() ==
                            ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager))
                        .count(),
                    1
                );
                assert_eq!(index.has_dynamic_source(), dynamic);
                assert!(source_paths(&db, file).is_empty());
            }
        }
    }
    // The body's own `source(x)` stays dynamic, since the attach can mask
    // `local()` at a later call. The known call `f()` precedes the attach,
    // so its evaluation sources `a.R` at the call. In a function body, the
    // call's `source()` writes to the body's view of the global frame.
    let body = "f <- function() { local({ x <- 'a.R'; source(x) }) }; f(); if (k) library(mask)";
    for code in at_file_and_function_scope(body) {
        let mut db = TestDb::new();
        install_library(&mut db, &[("mask", "export(local)", None, "")]);
        let file = make_script(&mut db, "main.R", &code);
        let index = file.semantic_index(&db);
        assert_eq!(index.diagnostics(), []);
        assert!(file.diagnostics(&db).is_empty());
        assert!(index.has_dynamic_source());
        let sites: Vec<_> = file
            .source_sites(&db)
            .iter()
            .map(|site| (site.path(), &code[usize::from(site.offset())..][..3]))
            .collect();
        assert_eq!(sites, vec![("a.R", "f()")]);
    }
}

#[test]
fn test_disputed_library_keeps_a_possible_mask() {
    for code in with_conditional_attach("first", "library(mask); source(c('a.R'))") {
        let mut db = TestDb::new();
        install_library(&mut db, &[
            ("first", "export(library)", None, ""),
            ("mask", "export(c)", None, ""),
        ]);
        let file = make_script(&mut db, "main.R", &code);
        let index = file.semantic_index(&db);
        let [first, mask] = index.semantic_calls() else {
            panic!("Expected two attaches")
        };
        assert_eq!(first.kind(), &SemanticCallKind::Attach {
            package: "first".into(),
            region: AttachRegion::Conditional {
                end: first.range().end()
            }
        });
        assert_eq!(mask.kind(), &SemanticCallKind::Attach {
            package: "mask".into(),
            region: AttachRegion::Unknown
        });
        assert!(!index.has_dynamic_attach());
        assert!(index.has_dynamic_source());
        assert!(source_paths(&db, file).is_empty());
        assert_eq!(index.diagnostics(), []);
        assert!(file.diagnostics(&db).is_empty());
    }
}

#[test]
fn test_forwarded_attach_ends_with_the_source_arm() {
    for guard in ["", "if (k) "] {
        let body = format!("{guard}source('attach.R', local = TRUE); base::source(c('a.R'))");
        for code in at_file_and_function_scope(&body) {
            let mut db = TestDb::new();
            install_library(&mut db, &[("other", "export(c)", None, "")]);
            let (_, files) = setup_workspace(&mut db, &[
                ("main.R", &code),
                ("attach.R", "library(other)"),
            ]);
            let [source, attach] = files[0].semantic_index(&db).semantic_calls() else {
                panic!("Expected a source and its attach")
            };
            let region = if guard.is_empty() {
                AttachRegion::Unconditional
            } else {
                AttachRegion::Conditional {
                    end: source.range().end(),
                }
            };
            assert_eq!(attach.kind(), &SemanticCallKind::Attach {
                package: "other".into(),
                region
            });
        }
    }
}

#[test]
fn test_disputed_library_coverage_survives_a_lazy_shadow_or_an_enclosing_call() {
    for (export, code) in [
        (
            "library",
            "f <- function() { if (k) library(mask); library(rlang) }; library <- identity",
        ),
        (
            "local",
            "f <- function() { if (k) library(mask); local({ library(rlang) }) }",
        ),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[
            ("mask", &format!("export({export})"), None, ""),
            ("rlang", "export(current_env)", None, ""),
        ]);
        let file = make_script(&mut db, "main.R", code);
        let [_, attach] = file.semantic_index(&db).semantic_calls() else {
            panic!("Expected two attaches")
        };
        assert_eq!(attach.kind(), &SemanticCallKind::Attach {
            package: "rlang".into(),
            region: AttachRegion::Unknown
        });
    }
}

fn with_conditional_attach(package: &str, body: &str) -> [String; 3] {
    let attach = format!("if (k) library({package})");
    let [file, function] = at_file_and_function_scope(&format!("{attach}; {body}"));
    [
        file,
        function,
        format!("f <- function() {{ {attach}; g <- function() {{ {body} }} }}"),
    ]
}

fn at_file_and_function_scope(body: &str) -> [String; 2] {
    [
        body.to_string(),
        format!("outer <- function() {{ {body} }}"),
    ]
}

#[test]
fn test_attached_dataset_masks_export_for_both_head_orders() {
    let mut db = TestDb::new();
    let (front, _) = make_package(&mut db, "front", exporting(&["quote"]), &[(
        "front/R/quote.R",
        "quote <- function(x) x",
    )]);
    install(&mut db, &[front]);
    let files = [
        r#"library(front); quote(y <- 1); "quote"(z <- 1); (quote)(v <- 1); front::quote(q <- 1)"#,
        r#"library(front); (quote)(v <- 1); "quote"(z <- 1); quote(y <- 1); front::quote(q <- 1)"#,
    ]
    .map(|source| make_script(&mut db, "main.R", source));
    for masked in [false, true, false] {
        front.set_lazy_data(
            &mut db,
            if masked {
                vec!["quote".to_string()]
            } else {
                vec![]
            },
        );
        let answers = files.map(|file| {
            let index = file.semantic_index(&db);
            let symbols = index.symbols(ScopeId::from(0));
            ["y", "z", "v", "q"].map(|name| symbols.get(name).is_some())
        });
        assert_eq!(answers, [[!masked, !masked, true, true]; 2]);
    }
    front.set_export_names(
        &mut db,
        Some(vec!["quote".to_string(), "other".to_string()]),
    );
    for file in files {
        let _ = file.semantic_index(&db);
        assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 3);
    }
}

#[test]
fn test_guarded_dataset_cannot_dispute_a_direct_call() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "export(c)", None, "")])[0];
    let file = make_script(
        &mut db,
        "main.R",
        "if (k) library(front); source(c('a.R')); source((c)('b.R'))",
    );
    front.set_lazy_data(&mut db, vec!["c".to_string()]);
    assert_eq!(source_paths(&db, file), ["a.R"]);
    assert!(file.semantic_index(&db).diagnostics().is_empty());
}

fn source_paths(db: &TestDb, file: File) -> Vec<&str> {
    file.source_sites(db)
        .iter()
        .map(|site| site.path())
        .collect()
}

#[test]
fn unread_data_disputes_a_direct_call_only_over_an_export() {
    for (namespace, exact) in [("", true), ("export(c)", false)] {
        let mut db = TestDb::new();
        let front = install_library(&mut db, &[("front", namespace, None, "")])[0];
        front.set_has_lazy_data_index(&mut db).to(true);
        for guard in ["", "if (k) "] {
            let source = format!("{guard}library(front); source(c('a.R')); source((c)('b.R'))");
            let file = make_script(&mut db, "main.R", &source);
            assert_eq!(source_paths(&db, file), exact.then_some("a.R").as_slice());
            assert!(file.semantic_index(&db).diagnostics().is_empty());
        }
    }
}

#[test]
fn function_arguments_distinguish_value_reads_from_function_lookup() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "export(assign)", None, "")])[0];
    front.set_lazy_data(&mut db, vec!["assign".to_string()]);
    for (call, writer) in [
        ("g(assign)", false),
        ("g('assign')", false),
        ("do.call(assign, args)", false),
        ("do.call((assign), args)", false),
        ("do.call('assign', args)", true),
        ("do.call(('assign'), args)", true),
        ("match.fun(assign)", true),
        ("match.fun('assign')", true),
        ("lapply(xs, assign)", true),
        ("sapply(xs, assign)", true),
        ("Map(assign, xs)", true),
        ("Reduce(assign, xs)", true),
        ("Filter(assign, xs)", true),
        ("lapply(xs, 'assign')", true),
        ("lapply(assign, print)", false),
        ("lapply(xs, (assign))", false),
        ("base::lapply(FUN = assign, X = xs)", true),
    ] {
        let file = make_script(&mut db, "main.R", &format!("library(front); {call}"));
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, writer));
    }
}

// The file's own scan reaches base `lapply()`, whose `FUN` looks `"f"` up as
// a function, so `main.R`'s index records that lookup whichever file sources
// it, with the callee dependency on `lapply` that the lookup relies on. The
// existing inherited-shadow check then compares the callee in each context:
// on its own `main.R` reaches base `lapply()`, which looks `"f"` up, while
// `loader.R` supplies an undeclared function, so the check reports the call.
#[test]
fn sourcing_file_that_rebinds_lapply_keeps_the_files_own_lookup() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[
        ("main.R", "f <- function(x) x; lapply(xs, 'f')"),
        (
            "loader.R",
            "lapply <- function(X, FUN) NULL; source('main.R')",
        ),
    ]);
    let main = files[0];
    assert_eq!(main.sourced_by(&db), &files[1..]);
    let source = main.source_text(&db);
    let Some(start) = source.find("'f'") else {
        panic!("Missing string")
    };
    let index = main.semantic_index(&db);
    let kinds: Vec<_> = index
        .scope_ids()
        .flat_map(|scope| index.uses(scope).iter())
        .filter(|(_, site)| usize::from(site.range().start()) == start)
        .map(|(_, site)| site.kind())
        .collect();
    let dependencies: Vec<_> = index
        .callee_dependencies()
        .iter()
        .map(|dependency| dependency.name())
        .collect();
    let shadows: Vec<_> = main
        .diagnostics(&db)
        .iter()
        .filter_map(|finding| match finding {
            DiagnosticFinding::InheritedShadow(shadow) => {
                Some(&source[Range::<usize>::from(shadow.range())])
            },
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [UseKind::Function]);
    assert_eq!(dependencies, ["lapply"]);
    assert_eq!(shadows, ["lapply(xs, 'f')"]);
}

// The selected `lapply()` is `mask`'s, which declares nothing, so the scan
// doesn't look for a later shadow. A possible attach of `same` supplies a
// declared `lapply()`, and the candidate join makes its lookup possible.
#[test]
fn an_undeclared_callee_with_a_possible_declared_supplier_publishes_a_possible_lookup() {
    for code in [
        "library(mask); if (k) library(same); lapply(xs, f)",
        "run <- function() { library(mask); if (k) library(same); lapply(xs, f) }",
        "library(mask); run <- function() lapply(xs, f); if (k) library(same)",
    ] {
        let mut db = TestDb::new();
        let stubs = db.stub_files();
        let mut files = stubs.files(&db).clone();
        let Some((_, base)) = files.iter().find(|(name, _)| name == "base") else {
            panic!("Missing base stub")
        };
        files.push(("same".into(), *base));
        stubs.set_files(&mut db).to(files);
        install_library(&mut db, &[
            (
                "mask",
                "export(lapply)",
                Some("lapply <- function(X, FUN) X\n"),
                "",
            ),
            ("same", "export(lapply)", None, ""),
        ]);
        let (_, scripts) = setup_workspace(&mut db, &[("main.R", code)]);
        let index = scripts[0].semantic_index(&db);
        let Some(offset) = code.rfind(", f)") else {
            panic!("Missing argument")
        };
        let Some(occurrence) = index.occurrence_at(TextSize::from(offset as u32 + 2)) else {
            panic!("No occurrence at the argument")
        };
        let possible = match occurrence.uses() {
            OccurrenceUses::Fallback { lookup, .. } => Some(lookup.is_possible()),
            OccurrenceUses::Expression { .. } | OccurrenceUses::Lookup(_) => None,
        };
        assert_eq!((code, possible), (code, Some(true)));
    }
}

// `nsdo`'s `do.call()` looks a string up from its namespace, which Oak
// doesn't walk. A candidate that looks up from another frame can't make the
// caller's lookup definite: with a possible attach of `nsdo` the lookup is
// possible, and with `nsdo` attached no candidate looks up from the caller.
#[test]
fn a_candidate_looking_up_elsewhere_leaves_the_callers_lookup_possible() {
    for (code, expected) in [
        ("do.call(\"g\", list())", Some(false)),
        ("if (k) library(nsdo); do.call(\"g\", list())", Some(true)),
        ("library(nsdo); do.call(\"g\", list())", None),
    ] {
        let mut db = TestDb::new();
        add_stub(
            &mut db,
            "nsdo",
            "do.call <- function(what, args, quote = FALSE, envir = parent.frame()) declare(oak({ if (.(is.character(what))) GetFunction(.(what), envir = .(asNamespace(\"nsdo\"))) }))",
        );
        install_library(&mut db, &[("nsdo", "export(do.call)", None, "")]);
        let (_, scripts) = setup_workspace(&mut db, &[("main.R", code)]);
        let index = scripts[0].semantic_index(&db);
        let Some(offset) = code.find("\"g\"") else {
            panic!("Missing string")
        };
        // A string without a lookup has no occurrence.
        let possible = index
            .occurrence_at(TextSize::from(offset as u32))
            .and_then(|occurrence| match occurrence.uses() {
                OccurrenceUses::Lookup(lookup) => Some(lookup.is_possible()),
                OccurrenceUses::Expression { .. } | OccurrenceUses::Fallback { .. } => None,
            });
        assert_eq!((code, possible), (code, expected));
    }
}

// The dataset `assign` is a value, so a symbol reaches base `assign()` only
// where R's `match.fun()` recovers the symbol written at the call and looks it
// up as a function.
#[test]
fn bare_symbols_are_function_lookups_only_where_match_fun_sees_them() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "export(assign)", None, "")])[0];
    front.set_lazy_data(&mut db, vec!["assign".to_string()]);
    for (call, writer) in [
        ("vapply(xs, assign, '')", true),
        ("mapply(assign, xs, ys)", true),
        (".mapply(assign, list(xs, ys), NULL)", true),
        ("apply(m, 1, assign)", true),
        ("outer(xs, ys, assign)", true),
        ("tapply(xs, groups, assign)", true),
        ("sweep(m, 1, s, assign)", true),
        ("eapply(env, assign)", true),
        ("Find(assign, xs)", true),
        ("Position(assign, xs)", true),
        ("Negate(assign)", true),
        (".S3method('print', 'example', assign)", true),
        // `outer()` calls `match.fun()` on its own `FUN`, which holds the
        // dataset.
        ("kronecker(xs, ys, assign)", false),
        // `Vectorize()` finds no formals for the dataset and returns it
        // unchanged; `match.fun()` never runs.
        ("Vectorize(assign)", false),
    ] {
        let file = make_script(&mut db, "main.R", &format!("library(front); {call}"));
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, writer));
    }
}

// Known gap: R reads the local `1` in both calls and calls no writer, so the
// file's writes are complete. Oak reports a dynamic export because the writer
// check reaches past a local binding to an attached writer in
// `may_reach_writer()`.
#[test]
fn local_value_masks_stay_cautious_in_the_writer_check() {
    let mut db = TestDb::new();
    for call in ["g(source)", "get(\"source\")"] {
        let file = make_script(&mut db, "main.R", &format!("source <- 1; {call}"));
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, true));
    }
}

#[test]
fn writer_arguments_follow_the_full_signature() {
    let mut db = TestDb::new();
    for (call, writer) in [
        // R matches the partial name to FUN and calls source.
        (r#"lapply(xs, FU = "source")"#, true),
        // R decodes the name as FUN and calls source.
        (r#"lapply(xs, "\x46UN" = "source")"#, true),
        // R refills the empty FUN by position and calls source.
        (r#"lapply(FUN = , xs, "source")"#, true),
        // R pipes files into X and calls source.
        (r#"files |> lapply("source")"#, true),
        // R gives FUN to paste and passes "source" to it as data.
        (r#"lapply(1, "source", FU = paste)"#, false),
        // In `function(...) lapply(xs, print, "source", ...)`, R passes
        // "source" as data. Oak can't prove placement with forwarded dots.
        // Scan the body at file scope to observe its write summary.
        (r#"lapply(xs, print, "source", ...)"#, true),
        // R pipes xs into X, gives FUN to attr and passes it "source" as data.
        (r#"xs |> lapply(attr, "source")"#, false),
        // magrittr does the same, but Oak can't prove where `%>%` puts xs.
        (r#"xs %>% lapply(attr, "source")"#, true),
        // R rejects the extra argument before calling assign.
        (r#"do.call("assign", list(), extra = 1)"#, false),
    ] {
        let file = make_script(&mut db, "main.R", call);
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, writer));
    }
}

#[test]
fn match_fun_callers_look_up_the_function_but_not_the_data() {
    let mut db = TestDb::new();
    for (call, writer) in [
        // R calls source before checking its result against FUN.VALUE.
        (r#"vapply(files, "source", "")"#, true),
        // R uses "assign" as the result template, not the function.
        (r#"vapply(xs, f, "assign")"#, false),
        // R calls assign once for each name and value.
        (r#"mapply("assign", c("a", "b"), 1:2)"#, true),
        // R passes "source" through the dots to identity.
        (r#"mapply(identity, "source")"#, false),
        // R calls source with the file names in the `dots` list.
        (r#".mapply("source", list(files), NULL)"#, true),
        // R coerces `dots` to a list and passes "source" to identity.
        (r#".mapply(identity, "source", NULL)"#, false),
        // R calls source on each row.
        (r#"apply(m, 1, "source")"#, true),
        // R looks for a dimension named "source".
        (r#"apply(m, "source", length)"#, false),
        // R calls assign with "x" and 1.
        (r#"outer("x", 1, "assign")"#, true),
        // R passes "source" and 1 to paste.
        (r#"outer("source", 1, paste)"#, false),
        // R calls assign through outer() with "x" and 1.
        (r#"kronecker("x", 1, "assign")"#, true),
        // R passes "source" and 1 to paste through outer().
        (r#"kronecker("source", 1, paste)"#, false),
        // R calls source on each nonempty group.
        (r#"tapply(files, groups, "source")"#, true),
        // R uses "source" as a group label.
        (r#"tapply(1, "source", f)"#, false),
        // R calls assign with the matrix and the expanded STATS.
        (r#"sweep(m, 1, 1, "assign")"#, true),
        // R tries to subtract the string in STATS, not call source.
        (r#"sweep(m, 1, "source")"#, false),
        // R calls source on the values in the environment.
        (r#"eapply(env, "source")"#, true),
        // R passes "source" to paste after each value.
        (r#"eapply(env, paste, "source")"#, false),
        // R calls source before Find rejects its result as a predicate.
        (r#"Find("source", files)"#, true),
        // R tests the string "source" with is.character.
        (r#"Find(is.character, "source")"#, false),
        // R calls source before Position rejects its result as a predicate.
        (r#"Position("source", files)"#, true),
        // R returns "source" if no element matches.
        (r#"Position(is.null, xs, nomatch = "source")"#, false),
        // R looks up source now but calls it only when the wrapper runs.
        (r#"Negate("source")"#, true),
        // R looks up assign now but calls it only when the wrapper runs.
        (r#"Vectorize("assign")"#, true),
        // R rejects "source" as a name of paste()'s arguments.
        (r#"Vectorize(paste, "source")"#, false),
        // R registers source as the method without calling it.
        (r#".S3method("print", "example", "source")"#, true),
        // R registers identity for the class named "source".
        (r#".S3method("print", "source", identity)"#, false),
    ] {
        let file = make_script(&mut db, "main.R", call);
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, writer));
    }
}

#[test]
fn lookup_words_add_to_the_ordinary_writer_check() {
    let mut db = TestDb::new();
    for (call, writer) in [
        ("g(base::source)", true),
        (r#"match.fun("assign")"#, true),
        (r#"get("source")"#, true),
        (r#"get0("source")"#, true),
        (r#"p <- 1; get("p")"#, false),
        (r#"lapply(1, function(x, cb) cb("a.R"), source)"#, true),
        // A local function can accept arguments the declared signature rejects.
        (
            "do.call <- function(what, args, extra) NULL; do.call(base::source, list(), extra = 1)",
            true,
        ),
        // The local `lapply()` returns `"source"` without a lookup.
        (
            r#"lapply <- function(X, FUN) FUN; lapply(xs, "source")"#,
            false,
        ),
    ] {
        let file = make_script(&mut db, "main.R", call);
        let writes = file.semantic_index(&db).export_writes();
        assert_eq!((call, writes.has_dynamic_exports()), (call, writer));
    }
}

#[test]
fn get_reads_the_value_behind_a_name_not_the_function() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[("front", "export(assign)", None, "")])[0];
    front.set_lazy_data(&mut db, vec!["assign".to_string()]);
    let file = make_script(
        &mut db,
        "main.R",
        "library(front); get('assign'); get0('assign')",
    );
    assert!(!file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
}

const QUOTING_LAPPLY: &str = "lapply <- function(X, FUN, ...) declare(oak({ .(substitute(X)) }))";
const REVERSED_LAPPLY: &str = "lapply <- function(FUN, X, ...) declare(oak({ MatchFun(.(FUN)) }))";

#[test]
fn unread_data_keeps_the_first_masked_handler() {
    // When front supplies lapply, R returns the assignment without running
    // it, so y remains unbound. Neither base nor another unread package
    // behind front can make the assignment definite.
    let mut db = TestDb::new();
    add_stub(&mut db, "front", QUOTING_LAPPLY);
    add_stub(&mut db, "middle", REVERSED_LAPPLY);
    let packages = install_library(&mut db, &[
        (
            "front",
            "export(lapply)",
            Some("lapply <- function(X, FUN, ...) substitute(X)"),
            "",
        ),
        ("middle", "export(lapply)", None, ""),
        ("mask", "export(lapply)", None, ""),
    ]);
    for package in &packages[..2] {
        package.set_has_lazy_data_index(&mut db).to(true);
    }
    for code in [
        r#"library(front); lapply(y <- 1, "source"); y"#,
        r#"library(mask); library(middle); library(front); lapply(y <- 1, "source"); y"#,
    ] {
        let file = make_script(&mut db, "main.R", code);
        let index = file.semantic_index(&db);
        let [(scope, site, _)] = index.uses_of("y")[..] else {
            panic!("Expected one read of y")
        };
        assert!(!index.use_is_bound(scope, site));
        assert!(!index.export_is_bound("y"));
    }
}

#[test]
fn unread_data_keeps_the_first_masked_lookup() {
    // R looks up the first argument when front supplies lapply. If a dataset
    // masks it, R calls base::lapply and looks up the second argument.
    let mut db = TestDb::new();
    add_stub(&mut db, "front", REVERSED_LAPPLY);
    let front = install_library(&mut db, &[("front", "export(lapply)", None, "")])[0];
    front.set_has_lazy_data_index(&mut db).to(true);
    let dynamic = [
        r#"library(front); lapply("source", files)"#,
        r#"library(front); lapply(files, "source")"#,
    ]
    .map(|code| {
        let file = make_script(&mut db, "main.R", code);
        file.semantic_index(&db)
            .export_writes()
            .has_dynamic_exports()
    });
    assert_eq!(dynamic, [true, true]);
}

#[test]
fn unread_data_may_expose_a_lookup_operation() {
    // If a dataset masks `front::lapply()`, the bare call skips the dataset
    // and reaches `base::lapply()`, which looks up `source()`.
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[(
        "front",
        "export(lapply)",
        Some("lapply <- function(X, FUN) NULL"),
        "",
    )])[0];
    front.set_has_lazy_data_index(&mut db).to(true);
    let file = make_script(&mut db, "main.R", "library(front); lapply(files, 'source')");
    assert!(file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
    front.set_lazy_data(&mut db, vec![]);
    assert!(!file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
    front.set_lazy_data(&mut db, vec!["lapply".to_string()]);
    assert!(file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
}

#[test]
fn unread_data_may_let_a_call_reach_a_deeper_writer() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[(
        "front",
        "export(assign)",
        Some("assign <- function(...) NULL"),
        "",
    )])[0];
    front.set_has_lazy_data_index(&mut db).to(true);
    let file = make_script(
        &mut db,
        "main.R",
        "library(front); p <- 'a.R'; assign('p', v); source(p)",
    );
    assert!(file.source_sites(&db).is_empty());
    assert_eq!(
        file.semantic_index(&db).definitions(ScopeId::from(0)).len(),
        1
    );
    front.set_lazy_data(&mut db, vec![]);
    assert_eq!(source_paths(&db, file), ["a.R"]);
    front.set_lazy_data(&mut db, vec!["assign".to_string()]);
    assert!(file.source_sites(&db).is_empty());
    assert_eq!(
        file.semantic_index(&db).definitions(ScopeId::from(0)).len(),
        2
    );
}

#[test]
fn guarded_dataset_does_not_hide_a_dependency_witness() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[
        ("front", "export(quote)", None, "other"),
        ("other", "export(quote)", Some("quote <- function(x) x"), ""),
    ])[0];
    front.set_lazy_data(&mut db, vec!["quote".to_string()]);
    let source = "if (k) library(front); quote(y <- 1)";
    let file = make_script(&mut db, "main.R", source);
    let index = file.semantic_index(&db);
    assert_eq!(index.export("y").count(), 0);
    let [SemanticDiagnostic::AmbiguousCalleeResolution {
        name,
        reason:
            AmbiguityReason::ConditionalAttach {
                package,
                attach_range,
            },
        ..
    }] = index.diagnostics()
    else {
        panic!("Expected a conditional attach")
    };
    assert_eq!(
        (
            name.as_str(),
            package.as_str(),
            &source[usize::from(attach_range.start())..usize::from(attach_range.end())]
        ),
        ("quote", "front", "library(front)")
    );
}

#[test]
fn an_effect_free_declaration_masks_base_until_the_stub_changes() {
    for workspace in [false, true] {
        let mut db = TestDb::new();
        let Some(stub) = stub_file(&db, "shiny") else {
            panic!("Missing shiny stub")
        };
        let (shiny, _) = make_package(
            &mut db,
            "shiny",
            Namespace::parse("exportPattern('^quote$')")
                .unwrap_or_else(|_| panic!("Invalid namespace")),
            &[],
        );
        if workspace {
            attach_to_workspace(&mut db, shiny);
        } else {
            install(&mut db, &[shiny]);
        }
        let file = make_script(&mut db, "main.R", "library(shiny); quote(y <- 1)");
        for (text, count) in [
            ("", 0),
            ("quote <- function(x) declare(oak({ Returns(Never) }))", 1),
            ("", 0),
        ] {
            stub.set_source_text_override(&mut db)
                .to(Some(text.to_string()));
            assert_eq!(file.semantic_index(&db).export("y").count(), count);
        }
    }
}

#[test]
fn a_guarded_relay_is_not_a_witness() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "wrapper",
        "export(quote)\nimportFrom(base, quote)",
        None,
        "",
    )]);
    let file = make_script(
        &mut db,
        "main.R",
        "if (flag) library(wrapper); quote(y <- 1)",
    );
    let index = file.semantic_index(&db);
    assert_eq!(index.export("y").count(), 0);
    assert!(index.diagnostics().is_empty());
}

fn relay(name: &str, donor: &str) -> Namespace {
    Namespace {
        imports: vec![Import {
            name: name.to_string(),
            package: donor.to_string(),
        }],
        ..exporting(&[name])
    }
}

#[test]
fn lookup_operations_alone_do_not_establish_a_lock() {
    // In R, `<<-` can reach the locked `lapply` binding in `base`. Without
    // sources or an export list, `MatchFun(.(FUN))` alone cannot tell Oak
    // that the binding is locked.
    let mut db = TestDb::new();
    let (base, _) = make_package(&mut db, "base", Namespace::default(), &[]);
    install(&mut db, &[base]);
    for code in [
        "lapply <<- identity",
        "function() lapply <<- identity",
        "function() function() lapply <<- identity",
    ] {
        let file = make_script(&mut db, "main.R", code);
        assert!(file.semantic_index(&db).diagnostics().is_empty());
    }
}

#[test]
fn qualified_lookup_operations_skip_metadata_without_a_writer() {
    // The argument names no writer, so following the re-export to
    // `base::get()` cannot change the write summary. A `Get` lookup isn't
    // recorded in the index, so nothing else needs the search.
    let mut db = TestDb::new();
    let (wrapper, _) = make_package(&mut db, "wrapper", relay("get", "base"), &[]);
    install(&mut db, &[wrapper]);
    let file = make_script(&mut db, "main.R", "wrapper::get('x')");
    assert!(!file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
    assert_eq!(db.executions_of("Package::declared_binding"), 0);
}

#[test]
fn possible_reexport_can_add_a_lookup_operation() {
    // Attaching `wrapper` after `mask` selects `base::lapply()` instead
    // of `mask::lapply()`. Both force `X` and bind `y`, but only
    // `base::lapply()` looks up `source()`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "mask",
            "export(lapply)",
            Some("lapply <- function(X, FUN) X"),
            "",
        ),
        (
            "wrapper",
            "export(lapply)\nimportFrom(base, lapply)",
            None,
            "",
        ),
    ]);
    let body = "library(mask); if (k) library(wrapper); lapply(y <- files, 'source'); y";
    check_lookup_writer(&mut db, body, true);
}

#[test]
fn selected_handler_hides_a_lookup_through_a_possible_reexport() {
    // When k is true, R calls base::lapply() through baseish, so source()
    // runs on each file. Known gap: has_dynamic_exports() should be true.
    // Oak skips passes_writer() when it selects front's handler. The fix
    // waits for the follow-up that separates the selected handler from the
    // other possible callees: a handler describes only its own callee.
    let mut db = TestDb::new();
    add_stub(&mut db, "front", QUOTING_LAPPLY);
    install_library(&mut db, &[
        (
            "front",
            "export(lapply)",
            Some("lapply <- function(X, FUN, ...) substitute(X)"),
            "",
        ),
        (
            "baseish",
            "export(lapply)\nimportFrom(base, lapply)",
            None,
            "",
        ),
    ]);
    let file = make_script(
        &mut db,
        "main.R",
        r#"library(front); if (k) library(baseish); lapply(files, "source")"#,
    );
    assert!(!file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
}

#[test]
fn sole_handler_skips_the_writer_check() {
    // In R, front::lapply() quotes X and never calls source(), so exports
    // are not dynamic. The writer check must not run when the handler is
    // the only candidate.
    let mut db = TestDb::new();
    add_stub(&mut db, "front", QUOTING_LAPPLY);
    install_library(&mut db, &[(
        "front",
        "export(lapply)",
        Some("lapply <- function(X, FUN, ...) substitute(X)"),
        "",
    )]);
    let file = make_script(
        &mut db,
        "main.R",
        r#"library(front); lapply(files, "source")"#,
    );
    assert!(!file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());
}

#[test]
fn unidentified_supplier_keeps_lookups_with_an_unrelated_handler() {
    // In R, k selects between mask's function and base::lapply through
    // relay. Only the latter calls source. Both force X, but Oak cannot
    // rule out a quoted argument when it cannot identify the supplier and
    // another package declares a handler.
    for handler in [false, true] {
        let mut db = TestDb::new();
        if handler {
            add_stub(&mut db, "other", QUOTING_LAPPLY);
        }
        install_library(&mut db, &[
            (
                "mask",
                "export(lapply)",
                Some("lapply <- function(X, FUN) X"),
                "",
            ),
            (
                "relay",
                "export(lapply)\nimportFrom(base, lapply)",
                None,
                "",
            ),
        ]);
        let results = [
            r#"library(mask); if (k) library(relay); lapply(files, "source")"#,
            r#"library(mask); if (k) library(relay); lapply(y <- files, "source"); y"#,
        ]
        .map(|code| {
            let file = make_script(&mut db, "main.R", code);
            let index = file.semantic_index(&db);
            assert!(index.diagnostics().is_empty());
            (
                index.export_writes().has_dynamic_exports(),
                index.export_is_bound("y"),
            )
        });
        assert_eq!(results, [(true, false), (true, !handler)]);
    }
}

pub(crate) fn add_stub(db: &mut TestDb, package: &str, code: &str) {
    let stubs = db.stub_files();
    let mut files = stubs.files(db).clone();
    let file = make_script(db, &format!("{package}.ty.R"), code);
    files.push((package.to_string(), file));
    stubs.set_files(db).to(files);
}

const BOUND: (bool, bool) = (true, true);
const POSSIBLE: (bool, bool) = (false, true);
const UNBOUND: (bool, bool) = (false, false);
const CANDIDATE_BODY: &str = "f(a <- 'a.R', b <- 1); source(a); b";

/// same evaluates x in the caller and quoter quotes it. third quotes y but
/// is never attached, so its declaration must not make y uncertain. Each
/// of `packages` has a name, a NAMESPACE and Depends. Those in `unread`
/// have a lazy-data index Oak has not read.
fn candidate_db(packages: &[(&str, &str, &str)], unread: &[&str]) -> TestDb {
    let mut db = TestDb::new();
    add_stub(
        &mut db,
        "same",
        "f <- function(x, y) declare(oak({ Eval(.(substitute(x)), envir = .(parent.frame())) }))",
    );
    add_stub(
        &mut db,
        "quoter",
        "f <- function(x, y) declare(oak({ .(substitute(x)) }))",
    );
    add_stub(
        &mut db,
        "third",
        "f <- function(x, y) declare(oak({ .(substitute(y)) }))",
    );
    let libraries: Vec<_> = [
        ("same", "export(f)", ""),
        ("quoter", "export(f)", ""),
        ("third", "export(f)", ""),
    ]
    .iter()
    .chain(packages)
    .map(|&(name, namespace, depends)| (name, namespace, None, depends))
    .collect();
    for package in install_library(&mut db, &libraries) {
        if unread.contains(&package.name(&db).as_str()) {
            package.set_has_lazy_data_index(&mut db).to(true);
        }
    }
    db
}

/// The answers for the reads of `a` and `b` in `main.R`.
#[derive(Debug, PartialEq, Eq)]
struct CandidateAnswers {
    bindings: [(bool, bool); 2],
    paths: Vec<String>,
    dynamic_source: bool,
    /// The attach that the warning about `f` cites.
    witness: Option<String>,
}

impl CandidateAnswers {
    /// The source is dynamic unless `paths` include `a.R`.
    fn new(bindings: [(bool, bool); 2], paths: &[&str], witness: Option<&str>) -> Self {
        Self {
            bindings,
            paths: paths.iter().copied().map(String::from).collect(),
            dynamic_source: !paths.contains(&"a.R"),
            witness: witness.map(String::from),
        }
    }

    fn read(db: &mut TestDb, code: &str, scripts: &[(&str, &str)]) -> Self {
        let mut all = vec![("main.R", code)];
        all.extend_from_slice(scripts);
        let (_, files) = setup_workspace(db, &all);
        let index = files[0].semantic_index(db);
        let bindings = ["a", "b"].map(|name| {
            let [(scope, site, _)] = index.uses_of(name)[..] else {
                panic!("Expected one read of {name}")
            };
            (
                index.use_is_bound(scope, site),
                index.reaching_definitions(scope, site).next().is_some(),
            )
        });
        let witness = match index.diagnostics() {
            [] => None,
            [SemanticDiagnostic::AmbiguousCalleeResolution {
                name,
                reason: AmbiguityReason::ConditionalAttach { attach_range, .. },
                ..
            }] if name == "f" => Some(code[Range::<usize>::from(*attach_range)].to_string()),
            diagnostics => panic!("Unexpected diagnostics: {diagnostics:?}"),
        };
        Self {
            bindings,
            paths: source_paths(db, files[0])
                .into_iter()
                .map(String::from)
                .collect(),
            dynamic_source: index.has_dynamic_source(),
            witness,
        }
    }
}

#[test]
fn test_reattach_through_dependency_and_source() {
    let body = format!("library(quoter); library(same); {CANDIDATE_BODY}");
    let lazy =
        |prefix: &str, suffix: &str| format!("run <- function() {{ {prefix}{body} }}; {suffix}");
    // wrapper attaches same through Depends. A source inside run() can
    // mask a handler but cannot supply the selected handler. Both
    // functions evaluate y, so b is bound even when there is no
    // diagnostic site for the change in precedence.
    for (code, bindings, paths, witness) in [
        (
            format!("if (k) library(wrapper); {body}"),
            [POSSIBLE, BOUND],
            &[][..],
            Some("library(wrapper)"),
        ),
        (
            format!("while (k) library(wrapper); {body}"),
            [POSSIBLE, BOUND],
            &[][..],
            None,
        ),
        (
            lazy("", "if (k) library(wrapper); run()"),
            [POSSIBLE, BOUND],
            &[],
            None,
        ),
        (
            lazy("", "library(wrapper); run()"),
            [UNBOUND, BOUND],
            &[],
            None,
        ),
        // `attach.R` attaches `same` before `quoter`. Reattaching `same`
        // doesn't move it ahead of `quoter` on the search path, so `f()`
        // quotes `a`. The two entries for `attach.R` are the written site
        // and `run()` (see
        // `test_reattach_bodies_source_at_the_call_and_at_the_written_site()`).
        (
            lazy("source('attach.R'); ", "run()"),
            [UNBOUND, BOUND],
            &["attach.R", "attach.R"],
            None,
        ),
        // Without `run()`, the body's attach of `same` is only a candidate,
        // so `a` stays possible.
        (
            lazy("source('attach.R'); ", ""),
            [POSSIBLE, BOUND],
            &["attach.R"],
            None,
        ),
        (
            lazy("if (k) source('attach.R'); ", ""),
            [POSSIBLE, BOUND],
            &["attach.R"],
            Some("source('attach.R')"),
        ),
        (
            lazy("if (k) source('attach.R'); ", "run()"),
            [POSSIBLE, BOUND],
            &["attach.R", "attach.R"],
            Some("source('attach.R')"),
        ),
    ] {
        let mut db = candidate_db(&[("wrapper", "", "same")], &[]);
        let actual = CandidateAnswers::read(&mut db, &code, &[("attach.R", "library(same)")]);
        let expected = CandidateAnswers::new(bindings, paths, witness);
        assert_eq!((&code, actual), (&code, expected));
    }
}

/// Each `source()` site of `main.R` as its path, the text at its offset up
/// to the next `(`, and whether it is a load-time operation.
fn candidate_sites(code: &str, scripts: &[(&str, &str)]) -> Vec<(String, String, bool)> {
    let mut db = candidate_db(&[("wrapper", "", "same")], &[]);
    let mut all = vec![("main.R", code)];
    all.extend_from_slice(scripts);
    let (_, files) = setup_workspace(&mut db, &all);
    files[0]
        .source_sites(&db)
        .iter()
        .map(|site| {
            let start = usize::from(site.offset());
            let head = code[start..].split('(').next().unwrap();
            (
                site.path().to_string(),
                head.to_string(),
                site.operation().is_some(),
            )
        })
        .collect()
}

/// A top-level `run()` adds a load-time operation at the call, not at
/// the written `source()` in its body. In an eager `local()` block the
/// written `source()` itself is the load-time operation. Check the sites
/// separately from which `f()` the reattach selects.
#[test]
fn test_reattach_bodies_source_at_the_call_and_at_the_written_site() {
    let body = format!("library(quoter); library(same); {CANDIDATE_BODY}");
    let lazy =
        |prefix: &str, suffix: &str| format!("run <- function() {{ {prefix}{body} }}; {suffix}");
    let site =
        |path: &str, head: &str, operation: bool| (path.to_string(), head.to_string(), operation);
    for (code, path, expected) in [
        (lazy("source('attach.R'); ", "run()"), "attach.R", vec![
            site("attach.R", "source", false),
            site("attach.R", "run", true),
        ]),
        (
            lazy("if (k) source('attach.R'); ", "run()"),
            "attach.R",
            vec![
                site("attach.R", "source", false),
                site("attach.R", "run", true),
            ],
        ),
        (lazy("source('attach.R'); ", ""), "attach.R", vec![site(
            "attach.R", "source", false,
        )]),
        (lazy("if (k) source('attach.R'); ", ""), "attach.R", vec![
            site("attach.R", "source", false),
        ]),
        (
            format!("local({{ if (k) source('attach.R'); {body} }})"),
            "attach.R",
            vec![site("attach.R", "source", true)],
        ),
        // With no earlier attach of `same`, `library(same)` puts it ahead
        // of `quoter` on the search path. `f()` evaluates `a`, so both
        // sites resolve `a.R`.
        (lazy("", "run()"), "a.R", vec![
            site("a.R", "source", false),
            site("a.R", "run", true),
        ]),
        (lazy("", ""), "a.R", vec![site("a.R", "source", false)]),
    ] {
        let actual: Vec<_> = candidate_sites(&code, &[("attach.R", "library(same)")])
            .into_iter()
            .filter(|(site_path, _, _)| site_path == path)
            .collect();
        assert_eq!((code.as_str(), actual), (code.as_str(), expected));
    }
}

#[test]
fn test_shared_dependency_can_expose_a_later_binder() {
    // first attaches same. second attaches quoter, then same, so on its
    // own same wins. After first, same keeps its earlier place and quoter
    // wins. Both evaluate y, so b stays bound.
    let lazy = |suffix: &str| {
        format!("run <- function() {{ library(second); {CANDIDATE_BODY} }}; {suffix}")
    };
    for (code, a, witness) in [
        (format!("library(second); {CANDIDATE_BODY}"), BOUND, None),
        (
            format!("library(first); library(second); {CANDIDATE_BODY}"),
            UNBOUND,
            None,
        ),
        (
            format!("if (k) library(first); library(second); {CANDIDATE_BODY}"),
            POSSIBLE,
            Some("library(first)"),
        ),
        (
            format!("library(first); if (k) library(second); {CANDIDATE_BODY}"),
            POSSIBLE,
            Some("library(second)"),
        ),
        // second alone supplies same, which neither site alone changes.
        (
            format!("if (k) library(first); if (j) library(second); {CANDIDATE_BODY}"),
            POSSIBLE,
            Some("library(second)"),
        ),
        (
            format!("while (k) library(first); library(second); {CANDIDATE_BODY}"),
            POSSIBLE,
            None,
        ),
        (lazy(""), BOUND, None),
        (lazy("if (k) library(first); run()"), POSSIBLE, None),
    ] {
        let mut db = candidate_db(&[("first", "", "same"), ("second", "", "quoter, same")], &[
        ]);
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        let paths: &[&str] = if a == BOUND { &["a.R"] } else { &[] };
        let expected = CandidateAnswers::new([a, BOUND], paths, witness);
        assert_eq!((&code, actual), (&code, expected));
    }
    // `same` supplies `f()` at `run()`, so the index lists `a.R` at both
    // the written site and the call.
    let code = lazy("run()");
    let mut db = candidate_db(&[("first", "", "same"), ("second", "", "quoter, same")], &[
    ]);
    let actual = CandidateAnswers::read(&mut db, &code, &[]);
    let expected = CandidateAnswers::new([BOUND, BOUND], &["a.R", "a.R"], None);
    assert_eq!((&code, actual), (&code, expected));
}

#[test]
fn test_own_binder_shields_a_dependency() {
    // front attaches quoter, then its own ordinary f, which wins. relay
    // attaches quoter, then plain, whose ordinary f wins. No other attach
    // brings in front or plain, so quoter cannot win.
    let lazy = |suffix: &str| {
        format!("run <- function() {{ library(other); {CANDIDATE_BODY} }}; {suffix}")
    };
    for code in [
        format!("library(other); if (k) library(front); {CANDIDATE_BODY}"),
        format!("library(other); if (k) library(relay); {CANDIDATE_BODY}"),
        format!("library(other); while (k) library(front); {CANDIDATE_BODY}"),
        lazy("if (k) library(front); run()"),
    ] {
        let mut db = candidate_db(
            &[
                ("other", "export(f)", ""),
                ("plain", "export(f)", ""),
                ("front", "export(f)", "quoter"),
                ("relay", "", "quoter, plain"),
            ],
            &[],
        );
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        // The possible attach still rules out an exact path.
        let expected = CandidateAnswers::new([BOUND, BOUND], &[], None);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn test_unread_binder_below_a_settled_winner() {
    // Oak cannot tell whether rear and tail bind f: their lazy data may
    // hold a dataset named f. mixed attaches tail, then same. Where same
    // may win over the ordinary f of other, both evaluate a, but the
    // handlers differ, so the path is not exact.
    for (code, bindings, witness) in [
        // other wins ahead of rear, and no possible attach brings in other.
        (
            format!("library(other); if (k) library(same); {CANDIDATE_BODY}"),
            [BOUND, BOUND],
            Some("library(same)"),
        ),
        (
            format!("library(rear); library(other); if (k) library(same); {CANDIDATE_BODY}"),
            [BOUND, BOUND],
            Some("library(same)"),
        ),
        (
            format!("library(rear); library(same); if (k) library(quoter); {CANDIDATE_BODY}"),
            [POSSIBLE, BOUND],
            Some("library(quoter)"),
        ),
        // Nothing else brings in same, so tail cannot win.
        (
            format!("library(other); if (k) library(mixed); {CANDIDATE_BODY}"),
            [BOUND, BOUND],
            Some("library(mixed)"),
        ),
        // first can attach same earlier, so that rear or tail can win.
        // Oak cannot tell what either supplies.
        (
            format!("if (k) library(first); library(rear); library(same); {CANDIDATE_BODY}"),
            [POSSIBLE, POSSIBLE],
            None,
        ),
        (
            format!("library(first); if (k) library(mixed); {CANDIDATE_BODY}"),
            [POSSIBLE, POSSIBLE],
            None,
        ),
    ] {
        let mut db = candidate_db(
            &[
                ("other", "export(f)", ""),
                ("rear", "export(f)", ""),
                ("tail", "export(f)", ""),
                ("first", "", "same"),
                ("mixed", "", "tail, same"),
            ],
            &["rear", "tail"],
        );
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        let expected = CandidateAnswers::new(bindings, &[], witness);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn test_unsettled_first_binder_on_the_chosen_path() {
    // pattern's export pattern admits f but Oak cannot establish that it
    // binds f, so the indexed lookup passes over it. When k is true, the
    // second attach of same does not move it and quoter wins below pattern.
    // pattern does not establish a winner, so Oak cannot tell which
    // functions may run.
    let tail = format!("library(quoter); library(same); library(pattern); {CANDIDATE_BODY}");
    for (code, bindings, paths) in [
        (tail.clone(), [BOUND, BOUND], &["a.R"][..]),
        (format!("library(same); {tail}"), [UNBOUND, BOUND], &[]),
        (
            format!("if (k) library(same); {tail}"),
            [POSSIBLE, POSSIBLE],
            &[],
        ),
        (
            format!("while (k) library(same); {tail}"),
            [POSSIBLE, POSSIBLE],
            &[],
        ),
    ] {
        let mut db = candidate_db(&[("pattern", "exportPattern('^f$')", "")], &[]);
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        let expected = CandidateAnswers::new(bindings, paths, None);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn test_attach_and_source_at_one_range() {
    // combo attaches a package Oak may not name, then sources a file. q.R
    // attaches quoter, so quoter may win over same. Neither other nor
    // unrelated exports f. combo2 attaches the package it names. In a
    // loop, its call may run after a rebinding: its attach stays
    // confirmed, but its source does not.
    let combo = "combo <- function(pkg, file, flag) declare(oak({ \
        Attach(if (.(flag)) .(pkg) else .(substitute(pkg))); \
        Source(.(file), envir = .(globalenv())) }))\n\
        combo2 <- function(pkg, file) declare(oak({ \
        Attach(.(substitute(pkg))); Source(.(file), envir = .(globalenv())) }))";
    let prefix = "library(mix); library(same);";
    for (code, b, source) in [
        // Two calls with the same readings and source.
        (
            format!(
                "{prefix} other <- 'unrelated'; \
                    if (k) {{ library(other, character.only = flag); source('q.R') }}; \
                    {CANDIDATE_BODY}"
            ),
            BOUND,
            "q.R",
        ),
        // The source confirms quoter. The readings concern other packages.
        (
            format!("{prefix} other <- 'unrelated'; if (k) combo(other, 'q.R', flag); {CANDIDATE_BODY}"),
            BOUND,
            "q.R",
        ),
        // One reading may attach quoter or another package, so the source
        // does not confirm quoter, whichever operation records it first.
        (
            format!("{prefix} quoter <- 'unrelated'; if (k) combo(quoter, 'q.R', flag); {CANDIDATE_BODY}"),
            POSSIBLE,
            "q.R",
        ),
        (
            format!("{prefix} while (k) combo2(quoter, 'q.R'); {CANDIDATE_BODY}"),
            POSSIBLE,
            "q.R",
        ),
        (
            format!("{prefix} while (k) combo2(quoter, 'empty.R'); {CANDIDATE_BODY}"),
            BOUND,
            "empty.R",
        ),
    ] {
        let mut db = candidate_db(
            &[
                ("mix", "export(combo, combo2)", ""),
                ("other", "", ""),
                ("unrelated", "", ""),
            ],
            &[],
        );
        add_stub(&mut db, "mix", combo);
        let actual = CandidateAnswers::read(&mut db, &code, &[
            ("q.R", "library(quoter)"),
            ("empty.R", ""),
        ]);
        let expected = CandidateAnswers::new([POSSIBLE, b], &[source], None);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn test_lazy_attach_beside_a_forwarded_attach_at_one_range() {
    // Inside `run()`, the attach forwarded from `other.R` can only mask a
    // callee. Even when both attaches share the range of `combo2()`, only
    // `other` is mask-only. The direct attach of `quoter` still supplies
    // `f()`, which quotes the assignment to `a`, as when `library()` and
    // `source()` are separate calls.
    let combo2 = "combo2 <- function(pkg, file) declare(oak({ \
        Attach(.(substitute(pkg))); Source(.(file), envir = .(globalenv())) }))";
    let prefix = "library(mix); library(same);";
    for (code, paths) in [
        (
            format!(
                "{prefix} run <- function() {{ library(quoter); source('other.R'); \
                    {CANDIDATE_BODY} }}"
            ),
            &["other.R"][..],
        ),
        (
            format!("{prefix} run <- function() {{ combo2(quoter, 'other.R'); {CANDIDATE_BODY} }}"),
            &["other.R"][..],
        ),
    ] {
        let mut db = candidate_db(&[("mix", "export(combo2)", ""), ("other", "", "")], &[]);
        add_stub(&mut db, "mix", combo2);
        let actual = CandidateAnswers::read(&mut db, &code, &[("other.R", "library(other)")]);
        let expected = CandidateAnswers::new([UNBOUND, BOUND], paths, None);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn test_use_candidates_name_one_of_two_attaches_at_one_range() {
    // In a loop, the attach of `combo2()` stays confirmed but its source
    // does not (see `test_attach_and_source_at_one_range()`). So the
    // direct attach of `quoter` is in the loop body's chosen search order,
    // while the attach that the source forwards from `q.R` is only
    // possible. Both have the range of `combo2()`, but only the forwarded
    // attach is a candidate at `f()`.
    let combo2 = "combo2 <- function(pkg, file) declare(oak({ \
        Attach(.(substitute(pkg))); Source(.(file), envir = .(globalenv())) }))";
    let code = "library(mix); library(same); while (k) { combo2(quoter, 'q.R'); f(x) }";
    let mut db = candidate_db(&[("mix", "export(combo2)", "")], &[]);
    add_stub(&mut db, "mix", combo2);
    let (_, files) = setup_workspace(&mut db, &[("main.R", code), ("q.R", "library(quoter)")]);
    let index = files[0].semantic_index(&db);

    let quoter: Vec<_> = index
        .attach_calls()
        .filter_map(|(slot, call)| match call.kind() {
            SemanticCallKind::Attach { package, region } if package == "quoter" => {
                Some((slot, call.range(), region.clone()))
            },
            _ => None,
        })
        .collect();
    let call_text = "combo2(quoter, 'q.R')";
    let call_start = TextSize::from(code.find(call_text).unwrap() as u32);
    let call = TextRange::at(call_start, TextSize::of(call_text));
    // The closing `}` is the last byte of `code`.
    let body_end = TextSize::of(code);
    let direct = (2, call, AttachRegion::Conditional { end: body_end });
    let forwarded = (4, call, AttachRegion::Unknown);
    assert_eq!(quoter, [direct, forwarded.clone()]);

    let use_start = TextSize::from(code.find("f(x)").unwrap() as u32);
    assert_eq!(index.attach_candidates_at_start(use_start), [forwarded.0]);
}

#[test]
fn test_dependency_attached_before_the_site() {
    // quoter is attached before wrapper on every path, so wrapper cannot
    // move it, and other wins either way.
    // Known gap: a should be bound, the path a.R, with no warning. The
    // scan proves that a site cannot move its own package, not its
    // dependencies.
    for (code, witness) in [
        (
            format!("library(quoter); library(other); if (k) library(wrapper); {CANDIDATE_BODY}"),
            None,
        ),
        (
            format!(
                "library(quoter); library(other); run <- function() {{ {CANDIDATE_BODY} }}; \
                    if (k) library(wrapper); run()"
            ),
            Some("library(wrapper)"),
        ),
    ] {
        let mut db = candidate_db(&[("other", "export(f)", ""), ("wrapper", "", "quoter")], &[
        ]);
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        let expected = CandidateAnswers::new([POSSIBLE, BOUND], &[], witness);
        assert_eq!((&code, actual), (&code, expected));
    }
}

#[test]
fn qualified_reexports_keep_argument_lookups() {
    let mut db = TestDb::new();
    let (wrapper, _) = make_package(&mut db, "wrapper", relay("lapply", "base"), &[]);
    let (outer, _) = make_package(&mut db, "outer", relay("lapply", "wrapper"), &[]);
    install(&mut db, &[wrapper, outer]);

    // Both re-exports reach `base::lapply()`, which forces `X` and binds
    // `y` in both calls. It treats `"source"` as a function name in `FUN`
    // and as data in `X`.
    for package in ["wrapper", "outer"] {
        for (args, writer) in [
            ("y <- files, 'source'", true),
            ("y <- 'source', print", false),
        ] {
            let body = format!("{package}::lapply({args}); y");
            check_lookup_writer(&mut db, &body, writer);
        }
    }
}

fn check_lookup_writer(db: &mut TestDb, body: &str, writer: bool) {
    let function = format!("function() {{ {body} }}");
    let nested = format!("function() {function}");
    for code in [body, &function, &nested] {
        let file = make_script(db, "main.R", code);
        let index = file.semantic_index(db);
        let [(scope, site, _)] = index.uses_of("y")[..] else {
            panic!("Expected one read of y")
        };
        assert!(index.use_is_bound(scope, site));
        assert!(index.diagnostics().is_empty());
        // A possible call to `source()` inside a function does not count
        // as a write made when the file is sourced.
        if scope == ScopeId::from(0) {
            assert_eq!(index.export_writes().has_dynamic_exports(), writer);
        }
    }
}

#[test]
fn a_possible_qualified_writer_vetoes_only_its_targets() {
    let mut db = TestDb::new();
    let (wrapper, _) = make_package(&mut db, "wrapper", relay("assign", "base"), &[]);
    let (outer, _) = make_package(&mut db, "outer", relay("assign", "wrapper"), &[]);
    let (other, _) = make_package(&mut db, "other", exporting(&["assign"]), &[]);
    let (producer, _) = make_package(&mut db, "producer", relay("environment", "base"), &[]);
    let (evaluator, _) = make_package(&mut db, "evaluator", relay("eval", "base"), &[]);
    install(&mut db, &[wrapper, outer, other, producer, evaluator]);
    for (code, exact) in [
        (
            "f <- function() wrapper::assign('p', v, inherits = TRUE)",
            false,
        ),
        (
            "f <- function() outer::assign('p', v, inherits = TRUE)",
            false,
        ),
        (
            "f <- function() wrapper:::assign('p', v, inherits = TRUE)",
            true,
        ),
        (
            "f <- function() other::assign('p', v, inherits = TRUE)",
            true,
        ),
        (
            "f <- function() wrapper::assign('q', v, inherits = TRUE)",
            true,
        ),
        (
            "f <- function() wrapper::assign('p', v, envir = base::environment())",
            true,
        ),
        (
            "f <- function() base::assign('p', v, envir = producer::environment())",
            false,
        ),
        (
            "f <- function() base::assign('p', v, envir = base::environment())",
            true,
        ),
        ("evaluator::eval(quote(p <- 1))", false),
        ("evaluator::eval(quote(q <- 1))", true),
        ("wrapper::assign('p', v)", false),
        ("nm <- 'p'; wrapper::assign(nm, v)", false),
        ("nm <- 'q'; wrapper::assign(nm, v)", true),
        ("wrapper::assign('q', v)", true),
        ("other::assign('p', v)", true),
        ("g(p, wrapper::assign('p', v))", false),
        ("g(p, other::assign('p', v))", true),
    ] {
        let source = format!("p <- 'a.R'; {code}; base::source(p)");
        let file = make_script(&mut db, "main.R", &source);
        assert_eq!(
            (code, source_paths(&db, file).as_slice()),
            (code, exact.then_some("a.R").as_slice())
        );
        assert_eq!(file.semantic_index(&db).export("p").count(), 1);
    }
}

#[test]
fn qualified_reexport_can_hide_a_writer_from_the_syntax_only_check() {
    let mut db = TestDb::new();
    let (package, _) = make_package(&mut db, "relay", relay("lapply", "base"), &[]);
    install(&mut db, &[package]);
    let call = r#"relay::lapply(files, "source")"#;
    let file = make_script(&mut db, "main.R", call);
    assert!(file
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports());

    // Known gap: the syntax-only check sees only relay's own declarations.
    // It should suspect the writer too and withhold e as the target of
    // assign(). The fix awaits a decision on how to handle re-exports.
    let code = format!("e <- environment(); assign('x', {{ {call}; 1 }}, envir = e)");
    let file = make_script(&mut db, "main.R", &code);
    assert_eq!(file.semantic_index(&db).export("x").count(), 1);
}

#[test]
fn a_possible_writer_can_change_the_frame_in_a_sibling_argument() {
    let mut db = TestDb::new();
    let (wrapper, _) = make_package(&mut db, "wrapper", relay("assign", "base"), &[]);
    let (other, _) = make_package(&mut db, "other", exporting(&["assign"]), &[]);
    install(&mut db, &[wrapper, other]);
    for (writer, count) in [
        ("wrapper::assign('p', v)", 0),
        ("other::assign('p', v)", 1),
        ("wrapper::assign('q', v)", 1),
    ] {
        let source = format!("p <- environment(); base::assign('x', {writer}, envir = p)");
        let file = make_script(&mut db, "main.R", &source);
        assert_eq!(file.semantic_index(&db).export("x").count(), count);
    }
}

#[test]
fn a_relay_cannot_supply_a_constant_or_a_definite_writer() {
    for own in ["", "c <- identity", "if (flag) c <- identity"] {
        let mut db = TestDb::new();
        let (wrapper, _) = make_package(&mut db, "wrapper", relay("c", "base"), &[(
            "ws/wrapper/R/a.R",
            own,
        )]);
        let (outer, _) = make_package(&mut db, "outer", relay("c", "wrapper"), &[]);
        let (writer, _) = make_package(&mut db, "writer", relay("assign", "base"), &[]);
        install(&mut db, &[wrapper, outer, writer]);
        for package in ["wrapper", "outer"] {
            let file = make_script(
                &mut db,
                "main.R",
                &format!("library({package}); source(c('a.R')); source({package}::c('b.R'))"),
            );
            assert!(file.source_sites(&db).is_empty());
            assert!(file.semantic_index(&db).diagnostics().is_empty());
        }
        let file = make_script(
            &mut db,
            "main.R",
            "library(writer); p <- 'a.R'; assign('p', v); source(p)",
        );
        assert!(file.source_sites(&db).is_empty());
        assert_eq!(file.semantic_index(&db).export("p").count(), 1);
        assert_eq!(
            file.semantic_index(&db).definitions(ScopeId::from(0)).len(),
            1
        );
    }
}

#[test]
fn test_lazy_writer_without_a_witness() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("magrittr", "export('%<>%')", None, ""),
        (
            "relay",
            "export('%<>%')\nimportFrom(magrittr, '%<>%')",
            None,
            "",
        ),
    ]);
    let results =
        [("magrittr", false), ("relay", false), ("magrittr", true)].map(|(pkg, unread)| {
            packages[0].set_has_lazy_data_index(&mut db).to(unread);
            let attach = format!("if (k) library({pkg})");
            let body = "p <- 'a.R'; p %<>% paste0('x'); source(p)";
            [
                format!("{attach}; {body}"),
                format!("{attach}; f <- function() {{ {body} }}"),
                format!("f <- function() {{ {attach}; {body} }}"),
            ]
            .map(|code| {
                let file = make_script(&mut db, "main.R", &code);
                (
                    file.source_sites(&db).len(),
                    file.semantic_index(&db).diagnostics().len(),
                )
            })
        });
    assert_eq!(results, [[(0, 1); 3], [(0, 0); 3], [(0, 0); 3]]);
}

#[test]
fn test_pattern_without_a_binding_preserves_base_effects() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mypkg",
        "exportPattern('^[[:alpha:]]+')",
        None,
        "",
    )]);
    let (_, files) = setup_workspace(&mut db, &[
        ("assign.R", "library(mypkg); assign('x', 1); x"),
        ("eval.R", "library(mypkg); eval(quote(x <- 1))"),
        ("main.R", "library(mypkg); source('helper.R')"),
        ("helper.R", "x <- 1"),
        ("path.R", "library(mypkg); source(c('a.R'))"),
    ]);
    assert_eq!(
        (
            files[0]
                .semantic_index(&db)
                .definitions(ScopeId::from(0))
                .len(),
            files[1].semantic_index(&db).export("x").count(),
            files[2].semantic_index(&db).export_is_bound("x"),
            source_paths(&db, files[4])
        ),
        (1, 1, true, vec!["a.R"])
    );
}

#[test]
fn only_a_guarded_attach_checks_unconfirmed_exports() {
    for namespace in [
        "if (getRversion() >= '4.0.0') export(c)",
        "if (cond) export(c)",
        "{ export(c) }",
        "",
        "exportPattern('^c$')",
    ] {
        let mut db = TestDb::new();
        let front = install_library(&mut db, &[(
            "front",
            namespace,
            Some("c <- function(...) 'b.R'"),
            "",
        )])[0];
        if namespace.is_empty() {
            front.set_namespace_override(&mut db).to(None);
        }
        let files = ["if (k) ", ""].map(|prefix| {
            make_script(
                &mut db,
                "main.R",
                &format!("{prefix}library(front); source(c('a.R'))"),
            )
        });
        let actual = files.map(|file| source_paths(&db, file));
        assert_eq!((namespace, actual), (namespace, [vec![], vec!["a.R"]]));
    }
}

#[test]
fn an_unconditional_attach_currently_needs_a_confirmed_export_to_select_quote() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[(
        "pkg",
        "if (getRversion() >= '3.0.0') export(quote)",
        Some("quote <- function(x) x"),
        "",
    )])[0];
    let file = make_script(&mut db, "main.R", "library(pkg); quote(y <- 1)");
    let index = file.semantic_index(&db);
    let binding =
        front.namespace_binding(&db, Name::new(&db, "quote"), NamespaceVisibility::Exported);
    assert_eq!(binding.binding(), Binding::Conditional(Condition::Export));
    assert_eq!(
        (index.export("y").count(), index.diagnostics().len()),
        (0, 0)
    );
    let file = make_script(
        &mut db,
        "main.R",
        "library(pkg); p <- 'a.R'; quote(p <- 'b.R'); source(p)",
    );
    assert_eq!(source_paths(&db, file), ["a.R"]);
}

#[test]
fn unread_data_can_expose_a_writer_even_below_a_declared_non_writer() {
    let mut db = TestDb::new();
    let Some(stub) = stub_file(&db, "shiny") else {
        panic!("Missing shiny stub")
    };
    stub.set_source_text_override(&mut db).to(Some(
        "assign <- function(x, value) declare(oak({ .(substitute(value)) }))".to_string(),
    ));
    let front = install_library(&mut db, &[("shiny", "export(assign)", None, "")])[0];
    let file = make_script(
        &mut db,
        "main.R",
        "library(shiny); p <- 'a.R'; assign('p', v); source(p)",
    );
    assert_eq!(source_paths(&db, file), ["a.R"]);
    front.set_has_lazy_data_index(&mut db).to(true);
    assert!(file.source_sites(&db).is_empty());
    assert_eq!(file.semantic_index(&db).export("p").count(), 1);
    front.set_lazy_data(&mut db, vec![]);
    assert_eq!(source_paths(&db, file), ["a.R"]);
}

#[test]
fn a_dropped_attach_cannot_claim_a_fallback_to_base() {
    for (namespace, depends) in [
        ("if (cond) export(quote)", ""),
        ("export(foo)", "missing_dep"),
        ("", ""),
        ("export(quote)", ""),
        ("unreadable", ""),
        ("uninstalled", ""),
    ] {
        let mut db = TestDb::new();
        let mut libraries = vec![("other", "export(quote)", Some("quote <- function(x) x"), "")];
        if namespace != "uninstalled" {
            libraries.push(("front", namespace, None, depends));
        }
        let packages = install_library(&mut db, &libraries);
        match namespace {
            "" | "export(quote)" => packages[1].set_lazy_data(&mut db, vec!["quote".to_string()]),
            "unreadable" => {
                packages[1].set_namespace_override(&mut db).to(None);
            },
            _ => {},
        }
        let file = make_script(
            &mut db,
            "main.R",
            "library(other); if (k) library(front); f <- function() quote(y <- 1)",
        );
        let index = file.semantic_index(&db);
        assert!(index.symbols(ScopeId::from(1)).get("y").is_some());
        let ambiguous = index.diagnostics().iter().any(|diagnostic| {
            matches!(
                diagnostic,
                SemanticDiagnostic::AmbiguousCalleeResolution { .. }
            )
        });
        assert_eq!((namespace, ambiguous), (namespace, false));
    }
}

#[test]
fn test_disputed_relayed_writers() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("magrittr", r#"export("%<>%")"#, None, ""),
        (
            "relay",
            r#"importFrom(magrittr, "%<>%")
export("%<>%")
importFrom(base, assign)
export(assign)"#,
            None,
            "",
        ),
    ]);
    for (name, call, end) in [
        ("assign", "assign('x', 1)", 69),
        ("`%<>%`", "x %<>% f()", 65),
    ] {
        let code =
            format!("library(relay); if (k) {name} <- identity; x <- 'a.R'; {call}; source(x)");
        let file = make_script(&mut db, "main.R", &code);
        let index = file.semantic_index(&db);
        assert_eq!(index.export("x").count(), 1);
        assert!(index.export_is_bound("x"));
        assert!(index.has_dynamic_source());
        assert_eq!(index.diagnostics(), [
            SemanticDiagnostic::AmbiguousCalleeResolution {
                name: name.trim_matches('`').into(),
                call_range: TextRange::new(55.into(), end.into()),
                reason: AmbiguityReason::ConditionalShadow {
                    binding_range: TextRange::new(23.into(), 29.into())
                },
            }
        ]);
    }
    let file = make_script(
        &mut db,
        "field.R",
        "library(relay); if (k) `%<>%` <- identity; x$y %<>% f()",
    );
    let index = file.semantic_index(&db);
    assert_eq!(index.export("x").count(), 0);
    assert_eq!(index.diagnostics(), []);
}

/// Oak evaluates the block in the caller's frame for both `base::evalq()`
/// and an ordinary function. Even when Oak can't tell which one `relay`
/// supplies, only `x <- 'new'` reaches the final read.
#[test]
fn test_relay_evaluates_an_ordinary_block() {
    for (load, call) in [
        ("library(relay)", "evalq"),
        ("library(relay)", "relay::evalq"),
        ("if (k) library(relay)", "evalq"),
        ("library(relay)", "other"),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[(
            "relay",
            "export(evalq, other)\nimportFrom(base, evalq)",
            Some("evalq <- function(expr) NULL\nother <- function(expr) expr"),
            "",
        )]);
        let code = format!("{load}; x <- 'old'; {call}({{ x <- 'new' }}); x");
        let file = make_script(&mut db, "main.R", &code);
        let definitions: Vec<_> = file
            .resolve_at(&db, TextSize::from((code.len() - 1) as u32))
            .iter()
            .filter_map(|definition| definition.name_range(&db))
            .map(|range| usize::from(range.start()))
            .collect();
        let shadow = make_script(
            &mut db,
            "other.R",
            &format!("{load}; {call}({{ quote <- identity }}); f <- function() quote(y <- 1)"),
        );
        assert_eq!(
            (&code, definitions, shadow.semantic_index(&db).diagnostics()),
            (&code, vec![code.find("x <- 'new'").unwrap()], &[][..])
        );
    }
}

/// `base::evalq()` catches `return('a.R')`, so `path()` continues and
/// returns `'b.R'`. In an ordinary argument, `return()` can exit `path()`
/// instead. If `relay` may supply either function, Oak can't resolve the path.
#[test]
fn test_relayed_return_boundary() {
    for (load, call, paths) in [
        ("1", "evalq", &["b.R"][..]),
        ("library(relay)", "evalq", &[]),
        ("library(relay)", "relay::evalq", &[]),
        ("if (k) library(relay)", "evalq", &[]),
        ("library(relay)", "other", &[]),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[(
            "relay",
            "export(evalq, other)\nimportFrom(base, evalq)",
            None,
            "",
        )]);
        let code = format!(
            "{load}; path <- function() {{ {call}(return('a.R')); 'b.R' }}; source(path())"
        );
        let file = make_script(&mut db, "main.R", &code);
        assert_eq!((&code, source_paths(&db, file)), (&code, paths.to_vec()));
    }
}

/// Oak can't resolve the path, but it records a value dependency on `c()`
/// because `base::c()` has a value rule. This holds even when `local = k`
/// leaves the target environment unknown. No candidate for `evalq()` has
/// a value rule.
#[test]
fn test_relayed_value_dependency() {
    for load in ["library(relay)", "if (k) library(relay)"] {
        for (args, expected) in [
            ("c('a.R')", vec!["c"]),
            ("evalq('a.R')", vec![]),
            ("c('a.R'), local = k", vec!["c"]),
        ] {
            let mut db = TestDb::new();
            install_library(&mut db, &[(
                "relay",
                "export(c, evalq)\nimportFrom(base, c, evalq)",
                None,
                "",
            )]);
            let file = make_script(&mut db, "main.R", &format!("{load}; source({args})"));
            let index = file.semantic_index(&db);
            let names: Vec<_> = index
                .callee_dependencies()
                .iter()
                .filter(|dependency| dependency.usage() == CalleeUsage::Value)
                .map(|dependency| dependency.name())
                .collect();
            assert_eq!((load, args, names), (load, args, expected));
            assert!(index.has_dynamic_source());
        }
    }
}

#[test]
fn test_relay_attach_coverage() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "relay",
            "export(local)\nimportFrom(base, local)",
            Some("local <- function(expr) NULL"),
            "",
        ),
        ("shiny", "", None, ""),
        (
            "front",
            "exportPattern('^library$')",
            Some("library <- function(x) NULL"),
            "",
        ),
    ]);
    let relay = make_script(
        &mut db,
        "relay.R",
        "library(relay); local({ library(shiny) })",
    );
    let pattern = make_script(&mut db, "pattern.R", "library(front); library(shiny)");
    assert_eq!(
        (
            relay.semantic_index(&db).attached_packages(),
            pattern.semantic_index(&db).attached_packages()
        ),
        (vec!["relay"], vec!["front", "shiny"])
    );
}

#[test]
fn a_possible_source_invalidates_only_names_the_file_can_write() {
    for package in ["relay", "front"] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            (
                "relay",
                "export(source)\nimportFrom(base, source)",
                None,
                "",
            ),
            (
                "front",
                "export(source)",
                Some("source <- function(...) NULL"),
                "",
            ),
        ]);
        packages[1].set_has_lazy_data_index(&mut db).to(true);
        let code = format!("library({package}); p <- 'a.R'; source('b.R'); base::source(p); p");
        let (_, files) = setup_workspace(&mut db, &[
            ("main.R", &code),
            ("b.R", "p <- 'z.R'; added <- 1"),
            (
                "control.R",
                &format!("library({package}); q <- 'a.R'; source('b.R'); base::source(q)"),
            ),
        ]);
        let main = files[0];
        assert_eq!(source_paths(&db, main), ["b.R"]);
        assert_eq!(
            main.resolve_at(&db, TextSize::from((code.len() - 1) as u32))
                .len(),
            2
        );
        let index = main.semantic_index(&db);
        assert_eq!(index.export("added").count(), 1);
        assert!(!index.export_is_bound("added"));
        assert_eq!(source_paths(&db, files[2]), ["b.R", "a.R"]);
    }
}

/// If `q` names `b.R`, Oak records that file. Its possible write to `p`
/// makes the later `base::source(p)` dynamic. If the first path is unknown,
/// Oak leaves `p` alone and reports no ambiguity. Only a conditional attach
/// leaves `base::source()` selected here, so only then does the unknown
/// path count as a dynamic source.
#[test]
fn a_possible_source_reads_a_bound_helper_result() {
    for load in POSSIBLE_SOURCE_LOADS {
        assert_eq!(
            possible_source_paths(load, "path <- function() 'b.R'; q <- path(); source(q)"),
            (to_strings(&["b.R"]), true, 0)
        );
        assert_eq!(
            possible_source_paths(load, "path <- function() readLines('x'); source(path())"),
            (to_strings(&["a.R"]), load.starts_with("if"), 0)
        );
    }
}

const POSSIBLE_SOURCE_LOADS: [&str; 4] = [
    "library(relay)",
    "library(front)",
    "if (k) library(relay)",
    "if (k) library(front)",
];

/// Both candidates treat the path as an ordinary argument, so Oak can use
/// the result of `path()` even when only one candidate sources the file.
/// A possible write to `p` leaves the later `base::source(p)` unresolved.
#[test]
fn a_possible_source_reads_a_call_path_from_its_visit() {
    let once = &["b.R"][..];
    let twice = &["b.R", "b.R", "c.R"][..];
    for load in POSSIBLE_SOURCE_LOADS {
        for (middle, paths) in [
            ("source('b.R')", once),
            ("path <- function() 'b.R'; source(path())", once),
            ("path <- function() 'b.R'; source((path()))", once),
            ("path <- function() 'b.R'; source(c(path()))", once),
            ("path <- function() 'b.R'; q <- path(); source(q)", once),
            (
                "path <- function() 'b.R'; w <- function() source(path()); w()",
                once,
            ),
            ("path <- function() 'b.R'; local({ source(path()) })", once),
            // Oak records `b.R` once when scanning the body of `path()`
            // and once when evaluating it, not once per candidate.
            (
                "path <- function() { source('b.R'); 'c.R' }; source(path())",
                twice,
            ),
        ] {
            assert_eq!(
                (load, middle, possible_source_paths(load, middle)),
                (load, middle, (to_strings(paths), true, 0))
            );
        }
    }
    for middle in [
        "path <- function() 'b.R'; relay::source(path())",
        "path <- function() 'b.R'; w <- function() relay::source(path()); w()",
    ] {
        assert_eq!(
            (middle, possible_source_paths("1", middle)),
            (middle, (to_strings(once), true, 0))
        );
    }
}

/// Sourcing `b.R` sets `p` to `'z.R'`. If a local function may mask
/// `base::source()`, Oak still resolves `path()` but can't tell whether
/// `b.R` changes `p`.
#[test]
fn a_call_path_with_a_known_or_a_rebound_source() {
    let path = "path <- function() 'b.R'; source(path())";
    assert_eq!(
        possible_source_paths("1", path),
        (to_strings(&["b.R", "z.R"]), false, 0)
    );
    for load in ["1", "library(relay)"] {
        let load = format!("{load}; if (k) source <- function(...) NULL");
        let (paths, dynamic, _) = possible_source_paths(&load, path);
        assert_eq!((&load, paths, dynamic), (&load, to_strings(&["b.R"]), true));
    }
}

/// If the path is unknown, `base::source()` could write any export. Even
/// with a known path, another candidate could call the writer passed as
/// `echo`. Both cases make exports dynamic, but neither counts as a dynamic
/// source because Oak hasn't selected `base::source()`.
#[test]
fn a_possible_source_leaves_the_exports_open_if_some_write_is_unknown() {
    for (args, dynamic) in [
        ("'b.R'", false),
        ("path()", false),
        ("path(), echo = identity", false),
        ("k", true),
        ("unknown()", true),
        ("'b.R', echo = base::source", true),
        ("path(), echo = base::source", true),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[(
            "relay",
            "export(source)\nimportFrom(base, source)",
            None,
            "",
        )]);
        let code = format!(
            "library(relay); path <- function() 'b.R'; unknown <- function() k; source({args})"
        );
        let (_, files) = setup_workspace(&mut db, &[("main.R", &code), ("b.R", "x <- 1")]);
        let index = files[0].semantic_index(&db);
        assert_eq!(
            (args, index.export_writes().has_dynamic_exports()),
            (args, dynamic)
        );
        assert!(!index.has_dynamic_source());
    }
}

/// Return the recorded paths, whether any source is dynamic, and the
/// diagnostic count for `load; p <- 'a.R'; middle; base::source(p)`.
/// `relay` re-exports `base::source()`. Oak hasn't read the dataset names
/// in `front`, so a dataset may hide `front::source()` from a bare call.
fn possible_source_paths(load: &str, middle: &str) -> (Vec<String>, bool, usize) {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "relay",
            "export(source)\nimportFrom(base, source)",
            None,
            "",
        ),
        (
            "front",
            "export(source)",
            Some("source <- function(...) NULL"),
            "",
        ),
    ]);
    packages[1].set_has_lazy_data_index(&mut db).to(true);
    let code = format!("{load}; p <- 'a.R'; {middle}; base::source(p)");
    let (_, files) = setup_workspace(&mut db, &[
        ("main.R", &code),
        ("b.R", "p <- 'z.R'; added <- 1"),
    ]);
    let main = files[0];
    let index = main.semantic_index(&db);
    assert!(!index.export_is_bound("added") || !index.has_dynamic_source());
    let paths = source_paths(&db, main)
        .into_iter()
        .map(String::from)
        .collect();
    (paths, index.has_dynamic_source(), index.diagnostics().len())
}

fn to_strings(paths: &[&str]) -> Vec<String> {
    paths.iter().copied().map(String::from).collect()
}

/// `relay` may re-export the donor's `f()` or supply an ordinary function.
/// `same::f()` agrees with ordinary evaluation on both arguments.
/// `quoter::f()` quotes only `x`, so `b` is still bound. `strict::f()`
/// rejects the call, so both writes are uncertain.
#[test]
fn test_unidentified_supplier_disputes_one_argument() {
    let relay = |donor| format!("export(f)\nimportFrom({donor}, f)");
    for (donor, bindings) in [
        ("same", [BOUND, BOUND]),
        ("quoter", [UNBOUND, BOUND]),
        ("strict", [POSSIBLE, POSSIBLE]),
    ] {
        let mut db = TestDb::new();
        let declaration = match donor {
            "same" => "f <- function(x, y) declare(oak({ Eval(.(substitute(x)), envir = .(parent.frame())) }))",
            "quoter" => "f <- function(x, y) declare(oak({ .(substitute(x)) }))",
            _ => "f <- function(x) declare(oak({ .(substitute(x)) }))",
        };
        add_stub(&mut db, donor, declaration);
        install_library(&mut db, &[
            (donor, "export(f)", None, ""),
            ("relay", &relay(donor), None, ""),
        ]);
        for call in [
            format!("library(relay); {CANDIDATE_BODY}"),
            format!("run <- function() {{ {CANDIDATE_BODY} }}; library(relay); run()"),
        ] {
            let actual = CandidateAnswers::read(&mut db, &call, &[]);
            let expected = CandidateAnswers::new(bindings, &[], None);
            assert_eq!((donor, &call, actual), (donor, &call, expected));
        }
    }
}

/// Oak hasn't read the dataset names in `front`. A dataset named `f` would
/// mask the function that quotes `x`, so the call could reach `deep::f()`,
/// which sources the file named by `x`. The candidates disagree only on `x`,
/// so Oak can't use the result of `path()` but can count on the write to `b`.
#[test]
fn test_unread_data_disputes_an_argument_a_deeper_writer_evaluates() {
    let path = "path <- function() 'b.R'; f(path(), b <- 1); a <- 'a.R'; source(a); b";
    for load in [
        "library(deep); library(front)",
        "library(deep); if (k) library(front)",
    ] {
        for (body, a) in [(CANDIDATE_BODY, POSSIBLE), (path, BOUND)] {
            for code in [
                format!("{load}; {body}"),
                format!("run <- function() {{ {body} }}; {load}; run()"),
                format!("{load}; run <- function() {{ {body} }}; run()"),
            ] {
                let mut db = TestDb::new();
                add_stub(
                    &mut db,
                    "front",
                    "f <- function(x, y) declare(oak({ .(substitute(x)) }))",
                );
                add_stub(
                    &mut db,
                    "deep",
                    "f <- function(x, y) declare(oak({ Source(.(x), envir = .(globalenv())) }))",
                );
                let packages = install_library(&mut db, &[
                    ("deep", "export(f)", None, ""),
                    ("front", "export(f)", None, ""),
                ]);
                packages[1].set_has_lazy_data_index(&mut db).to(true);
                let actual = CandidateAnswers::read(&mut db, &code, &[("b.R", "")]);
                assert_eq!((&code, actual.bindings), (&code, [a, BOUND]));
                assert!(!actual.paths.contains(&"b.R".to_string()));
            }
        }
    }
}

/// Known gaps. In each of the first three rows, the final read of `p` should
/// reach both definitions. Oak treats the calls as ordinary function calls
/// and finds only one definition in each row.
///
/// In the first two rows, a dataset in `front` can hide its `quote()` from
/// a bare call. Then `base::quote()` captures the assignment. In the second
/// row, `front`'s `eval()` need not run the captured code.
///
/// In the third row, `relay` may supply its own `evalq()` or re-export
/// `base::evalq()`, which catches `return()` and lets `w()` read `p` after
/// the assignment.
///
/// Marking the argument uncertain isn't enough. In the last row, the
/// conditional attach makes the argument uncertain, so Oak doesn't enter
/// `set()` and misses its possible write to `p`.
#[test]
fn test_a_lookup_that_settles_on_an_ordinary_function_hides_a_capture() {
    let set = "set <- function() p <<- 'b.R'";
    for (code, definitions) in [
        ("library(front); p <- 'a.R'; quote(p <- 'b.R'); p", vec![
            "p <- 'b.R'",
        ]),
        (
            "library(front); p <- 'a.R'; eval(quote(p <- 'b.R')); p",
            vec!["p <- 'b.R'"],
        ),
        (
            "library(relay); w <- function() { p <- 'a.R'; \
                relay::evalq({ p <- 'b.R'; return(NULL) }); p }; w()",
            vec!["p <- 'a.R'"],
        ),
        (
            &format!("library(front); {set}; p <- 'a.R'; quote(set()); p"),
            vec!["p <<- 'b.R'", "p <- 'a.R'"],
        ),
        (
            &format!("if (k) library(front); {set}; p <- 'a.R'; quote(set()); p"),
            vec!["p <- 'a.R'"],
        ),
    ] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            ("front", "export(eval, quote)", None, ""),
            ("relay", "export(evalq)\nimportFrom(base, evalq)", None, ""),
        ]);
        packages[0].set_has_lazy_data_index(&mut db).to(true);
        let file = make_script(&mut db, "main.R", code);
        let read = code.rfind("; p").unwrap() + 2;
        let mut actual: Vec<_> = file
            .resolve_at(&db, TextSize::from(read as u32))
            .iter()
            .filter_map(|definition| definition.name_range(&db))
            .map(|range| usize::from(range.start()))
            .collect();
        actual.sort_unstable();
        let expected: Vec<_> = definitions
            .iter()
            .filter_map(|definition| code.find(definition))
            .collect();
        assert_eq!((code, actual), (code, expected));
    }
}

/// Only the second `run()` skips `1L` and reaches `front::f()` or `deep::f()`.
/// One quotes `x` and the other evaluates it, so `a` may be unbound.
/// Both evaluate `y`, so `b` is bound.
#[test]
fn test_an_observed_package_dispute_joins_arguments() {
    let source = "Source(.(x), envir = .(globalenv()))";
    let eval = "Eval(.(substitute(x)), envir = .(parent.frame()))";
    let quote = ".(substitute(x))";
    for (front, deep) in [(quote, source), (eval, quote)] {
        let mut db = TestDb::new();
        for (name, operation) in [("front", front), ("deep", deep)] {
            let declaration = format!("f <- function(x, y) declare(oak({{ {operation} }}))");
            add_stub(&mut db, name, &declaration);
        }
        let packages = install_library(&mut db, &[
            ("deep", "export(f)", None, ""),
            ("front", "export(f)", None, ""),
        ]);
        packages[1].set_has_lazy_data_index(&mut db).to(true);
        let code = format!(
            "library(deep); library(front); f <- function(x, y) NULL; \
                run <- function() {{ {CANDIDATE_BODY} }}; run(); f <- 1L; run()"
        );
        let actual = CandidateAnswers::read(&mut db, &code, &[]);
        assert_eq!((front, actual.bindings), (front, [POSSIBLE, BOUND]));
        assert!(actual.paths.is_empty());
    }
}

/// The body scan and the first `run()` find the local function. Only the
/// second `run()` skips `1L` and reaches a package function that may look
/// up `'source'` as a function name.
#[test]
fn test_an_observed_package_dispute_keeps_argument_lookups() {
    for (load, name, args, found) in [
        ("library(relay)", "lapply", "1, 'source'", true),
        ("library(front)", "lapply", "'source', 1", true),
        ("library(front)", "lapply", "1, 'source'", true),
        ("library(deep); library(front)", "f", "1, 'source'", true),
        (
            "library(deep); if (k) library(front)",
            "f",
            "1, 'source'",
            false,
        ),
    ] {
        let mut db = TestDb::new();
        add_stub(
            &mut db,
            "front",
            &format!("{REVERSED_LAPPLY}\nf <- function(x, y) declare(oak({{ MatchFun(.(y)) }}))"),
        );
        add_stub(
            &mut db,
            "deep",
            "f <- function(x, y) declare(oak({ Source(.(x), envir = .(globalenv())) }))",
        );
        let packages = install_library(&mut db, &[
            ("deep", "export(f)", None, ""),
            ("front", "export(f, lapply)", None, ""),
            (
                "relay",
                "export(lapply)\nimportFrom(base, lapply)",
                None,
                "",
            ),
        ]);
        packages[1].set_has_lazy_data_index(&mut db).to(true);
        let code = format!(
            "{load}; {name} <- function(x, y) NULL; run <- function() {name}({args}); \
                run(); {name} <- 1L; run()"
        );
        let file = make_script(&mut db, "main.R", &code);
        let kinds: Vec<_> = file
            .semantic_index(&db)
            .uses_of("source")
            .iter()
            .map(|(_, _, use_)| use_.kind())
            .collect();
        let expected: &[_] = if found { &[UseKind::Function] } else { &[] };
        assert_eq!((&code, kinds.as_slice()), (&code, expected));
    }
}

#[test]
fn a_relayed_library_is_a_possible_attach_without_a_witness() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "relay",
            "export(library)\nimportFrom(base, library)",
            None,
            "",
        ),
        ("shiny", "export(reactive)", None, ""),
    ]);
    let code = "library(relay); library(shiny); reactive({ x <- 1 }); f <- function() reactive({ y <- 1 })";
    let file = make_script(&mut db, "main.R", code);
    let index = file.semantic_index(&db);
    assert_eq!(index.attached_packages_anywhere(), ["relay", "shiny"]);
    assert_eq!(index.attached_packages(), ["relay"]);
    assert!(index.diagnostics().is_empty());
}

#[test]
fn test_unread_data_can_expose_source() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[(
        "front",
        "export(source)",
        Some("source <- function(...) NULL"),
        "",
    )])[0];
    front.set_has_lazy_data_index(&mut db).to(true);
    let outcomes = [
        "library(front); source('b.R')",
        "library(front); do.call('source', list('b.R'))",
        "library(front); p <- 'a.R'; do.call('source', list('b.R')); base::source(p)",
        "on.exit({ library(front); p <- 'a.R'; source('b.R'); base::source(p) })",
    ]
    .map(|source| {
        let file = make_script(&mut db, "main.R", source);
        (
            file.semantic_index(&db)
                .export_writes()
                .has_dynamic_exports(),
            file.source_sites(&db).len(),
        )
    });
    // The direct call records a possible path. With no indexed `b.R`,
    // there is no named write to invalidate `p`, even in the hook.
    assert_eq!(outcomes, [(true, 1), (true, 0), (true, 1), (true, 2)]);
}

#[test]
fn test_negative_export_list_is_not_an_internal_filter() {
    let mut db = TestDb::new();
    let shiny = install_library(&mut db, &[("shiny", "export(reactive)", None, "")])[0];
    shiny.set_export_names(&mut db, Some(vec![]));
    let file = make_script(
        &mut db,
        "main.R",
        "shiny::reactive({ x <- 1 }); shiny:::reactive({ y <- 1 })",
    );
    let index = file.semantic_index(&db);
    assert_eq!(
        (
            index.export("x").count(),
            index.export("y").count(),
            index.scope_ids().count()
        ),
        (1, 0, 2)
    );
}

#[test]
fn test_quoted_non_writers_skip_qualified_metadata() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("shiny", "export(reactive)", None, "")]);
    let file = make_script(&mut db, "main.R", "quote(shiny::reactive(1))");
    let _ = file.semantic_index(&db);
    assert_eq!(db.executions_of("Package::declared_binding"), 0);
}

#[test]
fn test_undeclared_donor_depth_does_not_invalidate_clients() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("front", "export(quote)\nimportFrom(other, quote)", None, ""),
        ("other", "export(quote)", None, ""),
    ]);
    let file = make_script(&mut db, "main.R", "library(front); quote(y <- 1)");
    assert_eq!(file.semantic_index(&db).export("y").count(), 1);
    packages[1]
        .set_namespace_override(&mut db)
        .to(Some(relay("quote", "missing")));
    assert_eq!(file.semantic_index(&db).export("y").count(), 1);
    assert_eq!(db.executions_for(SEMANTIC_INDEX, file), 1);
}

#[test]
fn test_loader_frames_and_cache() {
    for (write, paths) in [
        ("c <- 1", vec!["a.R"]),
        ("if (k) c <- 1", vec![]),
        ("if (k) c <- 1 else c <- 2", vec!["a.R"]),
        ("c <- c(1)", vec![]),
    ] {
        let mut db = TestDb::new();
        let files = setup_package(&mut db, &[
            ("pkg/R/a.R", "c <- function(...) 'old'"),
            ("pkg/R/b.R", write),
            (
                "pkg/R/reader.R",
                "source(c('a.R')); c <- 1; source(c('b.R'))",
            ),
        ]);
        let mut expected = paths;
        expected.push("b.R");
        assert_eq!(source_paths(&db, files[2]), expected);
    }
}

#[test]
fn test_sourced_proof_and_revalidate() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[
        ("main.R", "source('helper.R'); source(c('a.R'))"),
        ("helper.R", "if (k) c <- 1 else c <- 2"),
    ]);
    assert_eq!(source_paths(&db, files[0]), ["helper.R", "a.R"]);
    for (code, paths) in [
        ("c <- c(1)", vec!["helper.R"]),
        ("c <- 1", vec!["helper.R", "a.R"]),
        ("c <- function(x) x", vec!["helper.R"]),
    ] {
        files[1]
            .set_source_text_override(&mut db)
            .to(Some(code.to_string()));
        assert_eq!(source_paths(&db, files[0]), paths);
    }
}

#[test]
fn test_guarded_attach_witness() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("front", "export(quote)", None, "")]);
    let file = make_script(
        &mut db,
        "main.R",
        "if (k) { library(front); quote <- 1 }; quote(y <- 1)",
    );
    let index = file.semantic_index(&db);
    assert!(index.symbols(ScopeId::from(0)).get("y").is_none());
    assert!(
        matches!(index.diagnostics(), [SemanticDiagnostic::AmbiguousCalleeResolution {reason: AmbiguityReason::ConditionalAttach { package, .. }, ..}] if package == "front")
    );
}

#[test]
fn test_recovery_withholds_a_sourced_scalar_proof() {
    for first in [0, 1] {
        let mut db = TestDb::new();
        let (_, files) = setup_workspace(&mut db, &[
            ("a.R", "source('b.R'); c <- 1"),
            ("b.R", "source('a.R'); c <- 2"),
        ]);
        files[first].semantic_index(&db);
        for file in files {
            let index = file.semantic_index(&db);
            assert!(index.export_is_bound("c"));
            assert_eq!(*index.export_callee("c").indexed(), CalleeKind::Unknown);
        }
    }
}

#[test]
fn test_recovery_withholds_a_constant() {
    for (sourced, expected) in [("x <- 1", true), ("source('a.R')", false)] {
        let mut db = TestDb::new();
        let (_, files) = setup_workspace(&mut db, &[
            ("a.R", "source('b.R'); p <- 'c.R'"),
            ("b.R", sourced),
        ]);
        let index = files[0].semantic_index(&db);
        assert!(index.export_is_bound("p"));
        assert_eq!(index.export_values().contains_key("p"), expected);
        assert_eq!(files[0].export_values(&db).contains_key("p"), expected);
    }
}

#[test]
fn test_recovery_withholds_an_independent_skip() {
    for (sourced, expected) in [
        ("x <- 1", CalleeKind::NonFunction),
        ("source('a.R')", CalleeKind::Unknown),
    ] {
        let mut db = TestDb::new();
        let (_, files) = setup_workspace(&mut db, &[
            ("a.R", "source('b.R'); c <- 1; c(2)"),
            ("b.R", sourced),
        ]);
        let index = files[0].semantic_index(&db);
        let [(scope, call, _)] = index.uses_of("c")[..] else {
            panic!("Expected one use of c")
        };
        let bindings = index.use_def_map(scope).bindings_at_use(call);
        assert_eq!(index.binding_kind(scope, bindings), expected);
    }
}

#[test]
fn test_helper_export_path() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[
        (
            "helpers.R",
            "make_path <- function() 'a.R'; p <- make_path(); source(p); x <- 'keep.R'",
        ),
        ("main.R", "source('helpers.R'); source(x)"),
        ("keep.R", "value <- 1"),
    ]);
    let index = files[0].semantic_index(&db);
    let names = index
        .callee_dependencies()
        .iter()
        .map(|dependency| dependency.name())
        .collect::<Vec<_>>();
    // `make_path()` returns `'a.R'`, so `source(p)` is a resolved source and
    // depends on the lookup of `source`, as `p <- 'a.R'; source(p)` would.
    assert_eq!(
        (
            files[0].export_values(&db).contains_key("x"),
            names,
            source_paths(&db, files[1])
        ),
        (true, vec!["source"], vec!["helpers.R", "keep.R"])
    );
}

#[test]
fn test_sibling_keeps_private_scalar_proof() {
    let mut db = TestDb::new();
    let files = setup_package(&mut db, &[
        ("pkg/R/a.R", "quote <- 1; local({ quote <- 2 })"),
        ("pkg/R/b.R", "quote(y <- 1)"),
    ]);
    assert_eq!(files[1].semantic_index(&db).export("y").count(), 0);
}

#[test]
fn test_skip_cannot_export_conditional_constant() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[
        ("helpers3.R", "quote <- c(1); x <- 'a.R'; quote(x <- 'b.R')"),
        (
            "main3.R",
            "c <- function(...) identity; source('helpers3.R'); source(x)",
        ),
    ]);
    assert_eq!(
        (
            files[0].export_values(&db).contains_key("x"),
            source_paths(&db, files[1])
        ),
        (false, vec!["helpers3.R"])
    );
}

/// A sourcing file can mask an unqualified producer. Whether the scan can
/// identify the frame, as it can for `environment()`, makes no difference.
#[test]
fn test_environment_skip_is_exported_only_for_a_qualified_producer() {
    for (producer, main_paths) in [
        ("environment()", vec!["defs.R"]),
        ("new.env()", vec!["defs.R"]),
        ("base::environment()", vec!["defs.R", "a.R"]),
        ("base::new.env()", vec!["defs.R", "a.R"]),
        ("base::parent.frame(1)", vec!["defs.R", "a.R"]),
    ] {
        let mut db = TestDb::new();
        let binding = format!("source <- {producer}");
        let (_, files) = setup_workspace(&mut db, &[
            ("defs.R", &binding),
            ("main.R", "source('defs.R'); source('a.R')"),
            ("direct.R", &format!("{binding}; source('a.R')")),
            ("a.R", "x <- 1"),
        ]);
        assert_eq!(source_paths(&db, files[1]), main_paths);
        assert_eq!(source_paths(&db, files[2]), ["a.R"]);
    }
}

/// The mask can make `quote()` run `identity()` instead, so the helper
/// cannot export `x` as exact unless the producer is qualified.
#[test]
fn test_masked_producer_withholds_exports_of_a_skip() {
    for (producer, mask, exported) in [
        ("environment()", "environment", false),
        ("new.env()", "new.env", false),
        ("new.env(parent = g())", "new.env", false),
        ("parent.frame(1)", "parent.frame", false),
        ("base::new.env()", "new.env", true),
    ] {
        let mut db = TestDb::new();
        let (_, files) = setup_workspace(&mut db, &[
            (
                "helpers.R",
                &format!("quote <- {producer}; x <- 'a.R'; quote(x <- 'b.R')"),
            ),
            (
                "main.R",
                &format!("{mask} <- function(...) identity; source('helpers.R'); source(x)"),
            ),
            ("a.R", "y <- 1"),
        ]);
        assert_eq!(files[0].export_values(&db).contains_key("x"), exported);
        let paths = if exported {
            vec!["helpers.R", "a.R"]
        } else {
            vec!["helpers.R"]
        };
        assert_eq!(source_paths(&db, files[1]), paths);
    }
}

#[test]
fn test_unconfirmed_masks_dispute_writes_and_attaches() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny", "magrittr"]);
    let (_, files) = setup_workspace(&mut db, &[
        ("a.R", "`%<>%` <- identity; assign <- identity; library <- identity"),
        ("main.R", "library(magrittr); if (k) source <- identity; source('a.R'); x %<>% f(); with(d, { assign('y', 1); library(shiny); y })")]);
    let index = files[1].semantic_index(&db);
    let [(scope, site, _)] = index.uses_of("y")[..] else {
        panic!("Expected a read of y")
    };
    assert_eq!(scope, ScopeId::from(1));
    assert_eq!(
        (
            index.export("x").count(),
            index.export_is_bound("x"),
            index.symbols(scope).get("y").is_some(),
            index
                .use_def_map(scope)
                .bindings_at_use(site)
                .may_be_unbound(),
            index.attached_packages_anywhere(),
            index.attached_packages()
        ),
        (1, false, true, true, vec!["magrittr", "shiny"], vec![
            "magrittr"
        ])
    );
}

#[test]
fn test_lazy_unconfirmed_mask_disputes_write() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[(
        "h.R",
        "if (k) assign <- identity; f <- function() {assign('y', 1); y}",
    )]);
    let index = files[0].semantic_index(&db);
    let [(scope, site, _)] = index.uses_of("y")[..] else {
        panic!("Expected a read of y")
    };
    let binding = index.use_def_map(scope).bindings_at_use(site);
    assert_eq!(
        (binding.definition_count(), binding.may_be_unbound()),
        (1, true)
    );
}

#[test]
fn test_owner_write_after_registration() {
    let mut db = TestDb::new();
    let (_, files) = setup_workspace(&mut db, &[("h.R", "on.exit({ p <- c('a.R'); source(p) }); if (k) source <- identity; source('defines_c.R')"), ("defines_c.R", "c <- identity")]);
    assert_eq!(source_paths(&db, files[0]), ["defines_c.R"]);
}

#[test]
fn test_skip_withholds_exports_only_for_writes() {
    for (body, paths, attaches) in [
        ("quote <- c(1); quote(x)", vec!["defs.R", "a.R"], vec![]),
        (
            "library <- c('dplyr'); library(dplyr); p <- c('b.R')",
            vec!["defs.R", "a.R"],
            vec!["dplyr"],
        ),
        ("quote <- c(1); quote(x <- 'b.R')", vec!["defs.R"], vec![]),
    ] {
        let mut db = TestDb::new();
        install_packages(&mut db, &["dplyr"]);
        let (_, files) = setup_workspace(&mut db, &[
            ("defs.R", &format!("root <- \"a.R\"\n{body}")),
            ("main.R", "source('defs.R'); source(root)"),
            ("a.R", "y <- 1"),
        ]);
        let index = files[0].semantic_index(&db);
        let calls = index
            .callee_dependencies()
            .iter()
            .filter(|dep| dep.name() == "c")
            .count();
        assert_eq!(calls, 1);
        assert_eq!(source_paths(&db, files[1]), paths);
        assert_eq!(index.attached_packages(), attaches);
        assert!(!files[0].export_values(&db).contains_key("p"));
    }
}
