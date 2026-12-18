//! Search-path lookup for package `Depends` and testthat's default session
//! packages.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::resolver::AttachLookup;
use oak_semantic::resolver::ImportedEffects;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::EvalEnv;
use oak_semantic::semantic_index::EvalTiming;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::ImportsResolver;
use salsa::Setter;

use crate::file_imports::CollationView;
use crate::file_imports::OwnAttaches;
use crate::file_imports::ResolutionLayer;
use crate::imports::resolve_effect;
use crate::imports::SalsaImportsResolver;
use crate::load_context::SearchPathKind;
use crate::search::attach_closure;
use crate::test_path::file_path;
use crate::tests::file_imports::shape;
use crate::tests::test_db::library_root;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::DiagnosticKind;
use crate::File;
use crate::FileRevision;
use crate::ImportLayer;
use crate::Package;
use crate::PackageFiles;
use crate::Root;
use crate::Supplier;
use crate::SupplierEvidence;
use crate::SupplierPath;
use crate::SupplierPaths;
use crate::VisibleBinding;

/// Package name, `NAMESPACE` text, source for one `R/` file, and the contents
/// of the `Depends` field.
type LibrarySpec<'a> = (&'a str, &'a str, &'a str, &'a str);

const STATS: LibrarySpec = (
    "stats",
    "export(median)\nexport(rnorm)\n",
    "median <- function(x) x\nrnorm <- function(n) n\n",
    "",
);

const BASE: LibrarySpec = ("base", "", "cat <- function(...) NULL\n", "");

fn cursor(source: &str) -> (String, TextSize) {
    let offset = source.find('|').unwrap();
    (source.replacen('|', "", 1), TextSize::from(offset as u32))
}

fn description(name: &str, depends: &str) -> String {
    format!("Package: {name}\nVersion: 1.0.0\nDepends: {depends}\n")
}

/// Replace the library roots with one root per package.
fn install_library(db: &mut TestDb, specs: &[LibrarySpec]) -> Vec<Package> {
    let mut roots = Vec::new();
    let mut packages = Vec::new();
    for &spec in specs {
        let (root, package) = library_package(db, spec, true);
        roots.push(root);
        packages.push(package);
    }
    set_library_roots(db, roots);
    packages
}

/// A library root holding one package. Without `with_description`, the
/// package's `DESCRIPTION` is missing and its `Depends` unknown.
fn library_package(
    db: &mut TestDb,
    (name, namespace, source, depends): LibrarySpec,
    with_description: bool,
) -> (Root, Package) {
    let description_path = file_path(&format!("libs/{name}/DESCRIPTION"));
    if with_description {
        db.insert_file(
            description_path.as_path().unwrap().to_path_buf(),
            description(name, depends),
        );
    }
    let package = Package::new(
        &*db,
        description_path,
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::parse(namespace).unwrap()),
        PackageFiles::default(),
        Vec::new(),
    );
    let file = File::new(
        &*db,
        file_path(&format!("libs/{name}/R/{name}.R")),
        FileRevision::zero(),
        Some(source.to_string()),
        Some(package),
    );
    package.set_source_files(db, vec![file]);
    let root = library_root(&*db, &format!("libs/{name}"));
    root.set_packages(db).to(vec![package]);
    (root, package)
}

/// Register `pkg` with an empty `NAMESPACE`. Files outside `R/` are
/// registered as package scripts, including files in `tests/testthat/`.
fn workspace_package(db: &mut TestDb, depends: &str, sources: &[(&str, &str)]) -> Vec<File> {
    let description_path = file_path("w/pkg/DESCRIPTION");
    db.insert_file(
        description_path.as_path().unwrap().to_path_buf(),
        description("pkg", depends),
    );
    let package = Package::new(
        &*db,
        description_path,
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = sources
        .iter()
        .map(|(path, source)| {
            File::new(
                &*db,
                file_path(&format!("w/pkg/{path}")),
                FileRevision::zero(),
                Some(source.to_string()),
                Some(package),
            )
        })
        .collect();
    let (r_files, scripts): (Vec<File>, Vec<File>) = files
        .iter()
        .partition(|file| file.path(&*db).to_string().contains("/R/"));
    package.set_source_files(db, r_files);
    package.set_scripts(db).to(scripts);
    let root = workspace_root(&*db, "w");
    root.set_packages(db).to(vec![package]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

fn workspace_script(db: &mut TestDb, source: &str) -> File {
    workspace_scripts(db, &[("main.R", source)])[0]
}

fn workspace_scripts(db: &mut TestDb, sources: &[(&str, &str)]) -> Vec<File> {
    let files: Vec<File> = sources
        .iter()
        .map(|(path, source)| {
            File::new(
                &*db,
                file_path(&format!("w/{path}")),
                FileRevision::zero(),
                Some(source.to_string()),
                None,
            )
        })
        .collect();
    let root = workspace_root(&*db, "w");
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

#[test]
fn forwarded_attach_mask() {
    for disputed in [false, true] {
        for attach in ["mask", "wrapper"] {
            let mut db = TestDb::new();
            install_library(&mut db, &[
                ("wrapper", "", "", "mask"),
                ("mask", "export(c)", "c <- identity", ""),
            ]);
            let prefix = if disputed {
                "if (flag) source <- identity\n"
            } else {
                ""
            };
            let main = format!("p <- 'ok.R'\n{prefix}source('helpers.R')\nbase::source(c('next.R'))\nbase::source(p)");
            let files = workspace_scripts(&mut db, &[
                ("helpers.R", &format!("library({attach})")),
                ("main.R", &main),
            ]);
            let paths: Vec<_> = files[1]
                .source_sites(&db)
                .iter()
                .map(|site| site.path())
                .collect();
            assert_eq!(
                paths,
                ["helpers.R", "ok.R"],
                "{attach}, disputed={disputed}"
            );
        }
    }
}

#[test]
fn forwarded_attach_mask_incomplete_metadata() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("wrapper", "", "", "unindexed")]);
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", "library(wrapper)"),
        ("main.R", "if (flag) source <- identity\nsource('helpers.R')\nbase::source(c('next.R'))\nbase::source(base::c('ok.R'))"),
    ]);
    let paths: Vec<_> = files[1]
        .source_sites(&db)
        .iter()
        .map(|site| site.path())
        .collect();
    assert_eq!(paths, ["helpers.R", "ok.R"]);
    assert_eq!(files[1].semantic_index(&db).diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "source".into(),
            call_range: TextRange::new(29.into(), 48.into()),
            reason: AmbiguityReason::ConditionalShadow {
                binding_range: TextRange::new(10.into(), 16.into()),
            },
        }
    ]);
}

#[test]
fn forwarded_attach_mask_respects_known_exports() {
    let mut db = TestDb::new();
    let pkg = install_library(&mut db, &[("wrapper", "exportPattern('^c$')", "", "")])[0];
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", "library(wrapper)"),
        (
            "main.R",
            "if (flag) source <- identity\nsource('helpers.R')\nbase::source(c('next.R'))",
        ),
    ]);
    let paths = |db: &TestDb| {
        files[1]
            .source_sites(db)
            .iter()
            .map(|site| site.path().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&db), ["helpers.R"]);
    pkg.set_export_names(&mut db, Some(vec!["unrelated".to_string()]));
    assert_eq!(paths(&db), ["helpers.R", "next.R"]);
}

/// The names of the packages whose files define the name at `offset`.
fn resolved_packages(db: &TestDb, file: File, offset: TextSize) -> Vec<String> {
    file.resolve_at(db, offset)
        .iter()
        .map(|definition| {
            let package = definition.file(db).package(db).unwrap();
            package.name(db).to_string()
        })
        .collect()
}

/// The packages supplying the name at `offset` in the file's own context.
fn supplier_packages(db: &TestDb, file: File, offset: TextSize) -> Vec<String> {
    let report = file.suppliers_at(db, offset).unwrap();
    let own = &report.paths[0];
    assert_eq!(own.sourcing_file, None);
    own.suppliers
        .iter()
        .map(|Supplier { evidence, .. }| match evidence {
            SupplierEvidence::Definitions { definitions, .. } => {
                let package = definitions[0].file(db).package(db).unwrap();
                package.name(db).to_string()
            },
            other => panic!("Unexpected supplier evidence: {other:?}"),
        })
        .collect()
}

fn exports_visible(db: &TestDb, file: File, offset: TextSize, name: &str) -> bool {
    file.visible_names_at(db, offset)
        .entries
        .iter()
        .any(|entry| {
            entry.name.text(db) == name &&
                entry
                    .bindings
                    .iter()
                    .any(|binding| matches!(binding, VisibleBinding::PackageExport { .. }))
        })
}

#[test]
fn test_package_code_sees_its_depends() {
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS, BASE]);
    let (source, offset) = cursor("f <- function() |rnorm(1)\n");
    let files = workspace_package(&mut db, "stats", &[("R/a.R", &source)]);
    let file = files[0];

    assert_eq!(resolved_packages(&db, file, offset), vec!["stats"]);
    assert_eq!(supplier_packages(&db, file, offset), vec!["stats"]);
    assert!(exports_visible(&db, file, offset, "rnorm"));
    // The base namespace precedes attached packages in package code, and the
    // tail does not repeat it.
    assert_eq!(shape(&db, file.imports(&db)), vec![
        "Package(base)".to_string(),
        "Package(stats)".to_string(),
    ]);
}

#[test]
fn test_package_code_without_depends_does_not_see_the_default_search_path() {
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS, BASE]);
    let source = "f <- function() {\n  rnorm(1)\n  median(1)\n  cat(1)\n}\n";
    let files = workspace_package(&mut db, "", &[("R/a.R", source)]);
    let file = files[0];
    let at = |name: &str| TextSize::from(source.find(name).unwrap() as u32);

    for name in ["rnorm", "median"] {
        assert_eq!(resolved_packages(&db, file, at(name)), Vec::<String>::new());
        assert_eq!(supplier_packages(&db, file, at(name)), Vec::<String>::new());
        assert!(!exports_visible(&db, file, at(name), name));
    }
    assert_eq!(resolved_packages(&db, file, at("cat")), vec!["base"]);
    assert_eq!(shape(&db, file.imports(&db)), vec![
        "Package(base)".to_string()
    ]);
}

#[test]
fn test_attach_brings_transitive_depends_once_through_a_cycle() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "outer",
            "export(outer_fn)\n",
            "outer_fn <- function() 1\n",
            "mid",
        ),
        (
            "mid",
            "export(mid_fn)\n",
            "mid_fn <- function() 1\n",
            "inner",
        ),
        (
            "inner",
            "export(inner_fn)\n",
            "inner_fn <- function() 1\n",
            "outer",
        ),
        BASE,
    ]);
    let (source, offset) = cursor("library(outer)\n|inner_fn()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(resolved_packages(&db, file, offset), vec!["inner"]);
    assert_eq!(supplier_packages(&db, file, offset), vec!["inner"]);
    assert!(exports_visible(&db, file, offset, "inner_fn"));
    assert!(exports_visible(&db, file, offset, "mid_fn"));
    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(outer)".to_string(),
        "Package(mid)".to_string(),
        "Package(inner)".to_string(),
        "Package(base)".to_string(),
    ]);

    // A transitive attachment has the same visibility as its `library()` call.
    let (source, offset) = cursor("|inner_fn()\nlibrary(outer)\n");
    let file = workspace_script(&mut db, &source);
    assert_eq!(resolved_packages(&db, file, offset), Vec::<String>::new());
}

#[test]
fn test_later_depends_ranks_above_an_earlier_one() {
    // If neither dependency is already attached, R attaches them in
    // declaration order and searches the later one first.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("outer", "", "", "first, second"),
        ("first", "export(f)\n", "f <- function() 1\n", ""),
        ("second", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (source, offset) = cursor("library(outer)\n|f()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(resolved_packages(&db, file, offset), vec!["second"]);
    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(outer)".to_string(),
        "Package(second)".to_string(),
        "Package(first)".to_string(),
    ]);
}

#[test]
fn test_package_code_sees_transitive_depends() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("outer", "", "", "inner"),
        (
            "inner",
            "export(inner_fn)\n",
            "inner_fn <- function() 1\n",
            "",
        ),
    ]);
    let (source, offset) = cursor("f <- function() |inner_fn()\n");
    let files = workspace_package(&mut db, "outer", &[("R/a.R", &source)]);

    assert_eq!(resolved_packages(&db, files[0], offset), vec!["inner"]);
}

#[test]
fn test_tidyverse_attaches_its_members() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("tidyverse", "", "", ""),
        ("dplyr", "export(mutate)\n", "mutate <- function(x) x\n", ""),
    ]);
    let (source, offset) = cursor("library(tidyverse)\n|mutate()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(resolved_packages(&db, file, offset), vec!["dplyr"]);
}

#[test]
fn test_testthat_file_sees_the_default_search_path_and_depends() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        STATS,
        (
            "extra",
            "export(extra_fn)\n",
            "extra_fn <- function() 1\n",
            "",
        ),
        BASE,
    ]);
    let source = "median(1)\nextra_fn()\n";
    let files = workspace_package(&mut db, "extra", &[
        ("R/a.R", "f <- function() median(1)\n"),
        ("tests/testthat/test-a.R", source),
    ]);
    let test = files[1];
    let offset = TextSize::from(0);

    assert_eq!(resolved_packages(&db, test, offset), vec!["stats"]);
    assert_eq!(supplier_packages(&db, test, offset), vec!["stats"]);
    assert!(exports_visible(&db, test, offset, "median"));
    let extra = TextSize::from(source.find("extra_fn").unwrap() as u32);
    assert_eq!(resolved_packages(&db, test, extra), vec!["extra"]);
    assert_eq!(shape(&db, test.imports(&db)), vec![
        "File(a.R)".to_string(),
        "Package(base)".to_string(),
        "Package(extra)".to_string(),
        "Package(stats)".to_string(),
    ]);

    // The package's `R/` files do not inherit `stats` from the session.
    let r_file = files[0];
    let r_source = r_file.source_text(&db).clone();
    let median = TextSize::from(r_source.find("median").unwrap() as u32);
    assert_eq!(resolved_packages(&db, r_file, median), Vec::<String>::new());
}

#[test]
fn test_attached_depends_supplies_nse_effects() {
    // The index builder must find `shiny` through `meta`'s `Depends` to apply
    // the NSE effect for `reactive()`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("meta", "", "", "shiny"),
        ("shiny", "export(reactive)", "", ""),
    ]);
    let file = workspace_script(&mut db, "library(meta)\nreactive({\n    x <- 1\n})\n");

    let index = file.semantic_index(&db);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

#[test]
fn a_parsed_empty_namespace_excludes_the_shipped_effect() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("shiny", "", "", "")]);
    let file = workspace_script(&mut db, "library(shiny)\nreactive({ x <- 1 })");
    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().collect::<Vec<_>>(), [ScopeId::from(0)]);
}

#[test]
fn test_collation_predecessor_attach_brings_depends() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("outer", "", "", "inner"),
        (
            "inner",
            "export(inner_fn)\n",
            "inner_fn <- function() 1\n",
            "",
        ),
    ]);
    let (source, offset) = cursor("f <- function() |inner_fn()\n");
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "library(outer)\n"),
        ("R/b.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["inner"]);
}

#[test]
fn test_shared_dependency_keeps_its_first_attach_position() {
    // R: `library(a)` attaches `c` then `a`. `library(b)` skips the attached
    // `c` and attaches `b` on top. The search order is `b`, `a`, `c`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("a", "export(f)\n", "f <- function() 1\n", "c"),
        ("b", "", "", "c"),
        ("c", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (source, offset) = cursor("library(a)\nlibrary(b)\n|f()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(b)".to_string(),
        "Package(a)".to_string(),
        "Package(c)".to_string(),
    ]);
    assert_eq!(resolved_packages(&db, file, offset), vec!["a"]);
}

const MASK_QUOTE: LibrarySpec = ("mask", "export(quote)", "quote <- function(x) x", "");

#[test]
fn test_missing_base_quote_precedes_depends_during_scan() {
    let mut db = TestDb::new();
    install_library(&mut db, &[MASK_QUOTE]);
    let file = workspace_package(&mut db, "mask", &[("R/a.R", "quote(y <- 1)")])[0];
    let mut resolver = SalsaImportsResolver::new(&db, file);
    let ImportedEffects::Settled(Some(quote)) = resolver.resolve_qualified_effects("base", "quote")
    else {
        panic!("Missing base::quote declaration")
    };
    assert_eq!(file.semantic_index(&db).export("y").count(), 0);
    assert_eq!(
        resolver.resolve_effects("quote", UseKind::Function, &[]),
        ImportedEffects::Settled(Some(quote))
    );
}

#[test]
fn test_missing_base_quote_precedes_depends_in_supplier_report_and_goto() {
    let mut db = TestDb::new();
    install_library(&mut db, &[MASK_QUOTE]);
    let (source, offset) = cursor("|quote(y <- 1)");
    let file = workspace_package(&mut db, "mask", &[("R/a.R", &source)])[0];
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("Missing quote report")
    };
    assert_eq!(report.supplying_package(&db), Some("base"));
    assert_eq!(report.packages, []);
    assert_eq!(file.resolve_at(&db, offset), []);
}

const BASE_QUOTE: LibrarySpec = ("base", "", "quote <- function(expr) expr", "");

#[test]
fn test_helper_quote_has_different_suppliers_standalone_and_sourced() {
    for (library, targets) in [
        (&[MASK_QUOTE, BASE_QUOTE][..], vec!["base", "mask"]),
        (&[MASK_QUOTE][..], vec!["mask"]),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, library);
        let files = workspace_scripts(&mut db, &[
            ("main.R", "library(mask)\nsource('helper.R')"),
            ("helper.R", "quote(x)"),
        ]);
        let offset = TextSize::from(0);
        let Some(report) = files[1].suppliers_at(&db, offset) else {
            panic!("Missing quote report")
        };
        assert_eq!(report.supplying_package(&db), None);
        assert_eq!(resolved_packages(&db, files[1], offset), targets);
    }
}

#[test]
fn test_possible_namespace_base_can_shadow_mask_in_a_sourcing_path() {
    for library in [&[MASK_QUOTE, BASE_QUOTE][..], &[MASK_QUOTE][..]] {
        let mut db = TestDb::new();
        install_library(&mut db, library);
        let files = workspace_package(&mut db, "mask", &[
            ("R/a.R", "source('pkg/mid.R')"),
            ("script.R", "library(mask)\nsource('pkg/mid.R')"),
            ("mid.R", "source('pkg/leaf.R')"),
            ("leaf.R", "quote(x)"),
        ]);
        assert_eq!(files[2].sourced_by(&db).len(), 2);
        let Some(mut report) = files[3].suppliers_at(&db, TextSize::from(0)) else {
            panic!("Missing quote report")
        };
        assert_eq!(report.supplying_package(&db), None);
        // Isolate the path through mid.R from leaf.R's standalone lookup.
        let path = &report.paths[1];
        assert_eq!(path.sourcing_file, Some(files[2]));
        report.paths = SupplierPaths::new(path.clone(), []);
        assert_eq!(report.supplying_package(&db), Some("mask"));
    }
}

#[test]
fn test_missing_base_undeclared_name_has_unindexed_evidence() {
    let mut db = TestDb::new();
    let file = workspace_script(&mut db, "unknown()");
    let Some(report) = file.suppliers_at(&db, TextSize::from(0)) else {
        panic!("Missing unknown report")
    };
    assert_eq!(
        report.paths,
        SupplierPaths::new(
            SupplierPath {
                sourcing_file: None,
                suppliers: vec![Supplier {
                    declared_by: None,
                    evidence: SupplierEvidence::Unindexed { package: None },
                    definite: false,
                }],
            },
            []
        )
    );
    assert_eq!(report.supplying_package(&db), Some("base"));
}

#[test]
fn test_missing_base_stops_the_lock_check_without_establishing_a_lock() {
    let mut db = TestDb::new();
    install_library(&mut db, &[MASK_QUOTE]);
    let file = workspace_package(&mut db, "mask", &[("R/a.R", "f <- function() quote <<- 1")])[0];
    let mut resolver = SalsaImportsResolver::new(&db, file);
    assert_eq!(resolver.binding_package("quote", &[]), None);
    assert_eq!(file.semantic_index(&db).diagnostics(), []);
}

#[test]
fn test_missing_base_binds_domain_only_declarations() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(requireNamespace)",
        "requireNamespace <- function(package) package",
        "",
    )]);
    let file = workspace_package(&mut db, "mask", &[("R/a.R", "requireNamespace('x')")])[0];
    let layers = file
        .cross_file_layers(&db, CollationView::Eager)
        .resolution_order(&db, &OwnAttaches::from_builder(file, &[]));
    let Some(effect) = resolve_effect(&db, &layers, "requireNamespace") else {
        panic!("Expected a settled lookup")
    };
    assert_eq!(effect.declaration, None);
    assert_eq!(effect.layer, Some(&ResolutionLayer::Base(None)));
    let offset = TextSize::from(0);
    assert_eq!(file.resolve_at(&db, offset), []);
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("Missing requireNamespace report")
    };
    assert_eq!(report.supplying_package(&db), Some("base"));
}

#[test]
fn test_missing_base_outranks_an_optional_attach_in_package_code() {
    let mut db = TestDb::new();
    install_library(&mut db, &[MASK_QUOTE]);
    let file = workspace_package(&mut db, "", &[(
        "R/a.R",
        "if (flag) library(mask)\nquote(y <- 1)",
    )])[0];
    let mut resolver = SalsaImportsResolver::new(&db, file);
    assert!(!resolver.attach_may_bind("mask", "quote", UseKind::Function));
    assert_eq!(file.semantic_index(&db).diagnostics(), []);
    assert!(matches!(
        resolver.attach_lookup("quote", UseKind::Function, &[], 0..0),
        AttachLookup::Incomplete
    ));
}

#[test]
fn test_base_namespace_outranks_depends_in_package_code() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "dplyr",
            "export(intersect)\n",
            "intersect <- function(x, y) x\n",
            "",
        ),
        ("base", "", "intersect <- function(x, y) y\n", ""),
    ]);
    let (source, offset) = cursor("f <- function() |intersect(1, 2)\n");
    let files = workspace_package(&mut db, "dplyr", &[("R/a.R", &source)]);
    let file = files[0];

    assert_eq!(resolved_packages(&db, file, offset), vec!["base"]);
    assert_eq!(supplier_packages(&db, file, offset), vec!["base"]);

    // `base` contributes one binding although it appears both as the
    // namespace's enclosure and in the search path.
    let names = file.visible_names_at(&db, offset);
    let entry = names
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "intersect")
        .unwrap();
    let exporters: Vec<String> = entry
        .bindings
        .iter()
        .map(|binding| match binding {
            VisibleBinding::PackageExport { package, .. } => package.name(&db).to_string(),
            VisibleBinding::Definition { .. } => panic!("Unexpected definition binding"),
        })
        .collect();
    assert_eq!(exporters, vec!["base", "dplyr"]);
}

#[test]
fn test_attach_walk_reports_what_it_cannot_follow() {
    let mut db = TestDb::new();
    let (outer_root, outer) = library_package(&mut db, ("outer", "", "", "ghost, bare"), true);
    let (bare_root, bare) = library_package(&mut db, ("bare", "", "", ""), false);
    let (plot_root, plot) = library_package(&mut db, ("plot", "", "", "graphics"), true);
    set_library_roots(&mut db, vec![outer_root, bare_root, plot_root]);
    let environment = db.default_environment();

    let walk = attach_closure(&db, environment, &[], ["missing", "outer"]);
    assert_eq!(walk.packages, vec![outer, bare]);
    assert_eq!(walk.unresolved, vec!["missing", "ghost"]);
    assert_eq!(walk.depends_unknown, vec![bare]);

    // An implied package the search path already attached is skipped without
    // being resolved, even when it is not installed.
    let attached = SearchPathKind::Default.attached_names();
    let walk = attach_closure(&db, environment, attached, ["plot"]);
    assert_eq!(walk.packages, vec![plot]);
    assert_eq!(walk.unresolved, Vec::<String>::new());
}

#[test]
fn test_depends_on_a_default_package_keeps_it_in_the_tail() {
    // R attaches `stats` at startup, so `library(mass)` does not attach it
    // again above `dplyr`, and `filter` still finds `dplyr`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("stats", "export(filter)\n", "filter <- function(x) x\n", ""),
        ("dplyr", "export(filter)\n", "filter <- function(x) x\n", ""),
        ("mass", "", "", "stats"),
        BASE,
    ]);
    let (source, offset) = cursor("library(dplyr)\nlibrary(mass)\n|filter()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(mass)".to_string(),
        "Package(dplyr)".to_string(),
        "Package(stats)".to_string(),
        "Package(base)".to_string(),
    ]);
    assert_eq!(resolved_packages(&db, file, offset), vec!["dplyr"]);
}

#[test]
fn test_explicit_attach_of_a_default_package_keeps_it_in_the_tail() {
    // R's `library(stats)` returns early because `stats` is already in
    // `search()`, so `filter` still finds `dplyr`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("stats", "export(filter)\n", "filter <- function(x) x\n", ""),
        ("dplyr", "export(filter)\n", "filter <- function(x) x\n", ""),
        BASE,
    ]);
    let (source, offset) = cursor("library(dplyr)\nlibrary(stats)\n|filter()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(dplyr)".to_string(),
        "Package(stats)".to_string(),
        "Package(base)".to_string(),
    ]);
    assert_eq!(resolved_packages(&db, file, offset), vec!["dplyr"]);
}

#[test]
fn test_reattach_in_the_same_file_keeps_the_first_position() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("tibble", "export(f)\n", "f <- function() 1\n", ""),
        ("dplyr", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (source, offset) = cursor("library(tibble)\nlibrary(dplyr)\nlibrary(tibble)\n|f()\n");
    let file = workspace_script(&mut db, &source);

    assert_eq!(shape(&db, &file.imports_at(&db, offset)), vec![
        "Package(dplyr)".to_string(),
        "Package(tibble)".to_string(),
    ]);
    assert_eq!(resolved_packages(&db, file, offset), vec!["dplyr"]);
}

#[test]
fn test_reattach_of_a_collation_predecessors_package_keeps_its_position() {
    // `a.R` runs first and attaches `tibble`, so `b.R`'s `library(tibble)`
    // leaves it below `dplyr`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("tibble", "export(f)\n", "f <- function() 1\n", ""),
        ("dplyr", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (source, offset) = cursor("library(dplyr)\nlibrary(tibble)\ng <- function() |f()\n");
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "library(tibble)\n"),
        ("R/b.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["dplyr"]);
}

/// `p` and `q`, both exporting `f()`.
const P_AND_Q: [LibrarySpec; 2] = [
    ("p", "export(f)\n", "f <- function() 1\n", ""),
    ("q", "export(f)\n", "f <- function() 2\n", ""),
];

#[test]
fn eager_join_respects_first_attach_including_depends() {
    let mut db = TestDb::new();
    let mut packages = P_AND_Q.to_vec();
    packages.push(BASE);
    packages.push(("wrapper", "", "", "p"));
    install_library(&mut db, &packages);
    for (script, targets, exact) in [
        (
            "library(q)\nif (flag) library(wrapper)\n|f()",
            vec!["p", "q"],
            None,
        ),
        (
            "library(wrapper)\nlibrary(q)\nif (flag) library(p)\n|f()",
            vec!["q"],
            Some("q"),
        ),
        (
            "if (flag) library(wrapper)\nlibrary(q)\n|f()",
            vec!["q"],
            Some("q"),
        ),
        (
            "if (flag) library(wrapper)\nlibrary(q)\nlibrary(p)\n|f()",
            vec!["p", "q"],
            None,
        ),
        (
            "if (flag) { library(p); library(q) } else { library(q); library(p) }\n|f()",
            vec!["p", "q"],
            None,
        ),
    ] {
        let (source, offset) = cursor(script);
        let file = workspace_script(&mut db, &source);
        assert_eq!(resolved_packages(&db, file, offset), targets);
        assert_eq!(supplier_packages(&db, file, offset), targets);
        assert_eq!(
            file.suppliers_at(&db, offset)
                .unwrap()
                .supplying_package(&db),
            exact
        );
    }
}

#[test]
fn eager_join_possible_position_is_not_a_witness() {
    let mut db = TestDb::new();
    let specs = ["maskA", "maskB", "shiny"]
        .map(|name| (name, "export(reactive)", "reactive <- function(x) x", ""));
    install_library(&mut db, &specs);
    let (source, offset) = cursor("if (flag) library(maskA) else library(maskB)\nlibrary(shiny)\nlibrary(maskA)\nlibrary(maskB)\n|reactive({write <- 1})");
    let file = workspace_script(&mut db, &source);
    // One mask *must* first attach after shiny. A navigation query need not
    // know that correlation, but cannot use shiny as a conflicting witness.
    let mut targets = resolved_packages(&db, file, offset);
    targets.retain(|name| name != "shiny");
    assert_eq!(targets, ["maskB", "maskA"]);
    assert_eq!(
        file.suppliers_at(&db, offset)
            .unwrap()
            .supplying_package(&db),
        None
    );
    assert!(!file.semantic_index(&db).diagnostics().iter().any(|diagnostic| matches!(diagnostic, SemanticDiagnostic::AmbiguousCalleeResolution { name, .. } if name == "reactive")));
}

#[test]
fn eager_join_missing_depends_is_not_a_supplier_or_a_miss() {
    for (depends, uncertain) in [("unindexed", true), ("", false)] {
        let mut db = TestDb::new();
        install_library(&mut db, &[("wrapper", "", "", depends), BASE]);
        let (source, offset) = cursor("if (flag) library(wrapper)\n|mystery()");
        let file = workspace_script(&mut db, &source);
        let report = file.suppliers_at(&db, offset).unwrap();
        assert!(file.resolve_at(&db, offset).is_empty());
        assert!(!report.has_evidence());
        assert_eq!(report.uncertain_attach, uncertain);
        assert_eq!(file.name_may_be_in_scope(&db, offset), uncertain);
        if uncertain {
            assert_eq!(report.supplying_package(&db), None);
        }

        let mut packages = P_AND_Q.to_vec();
        packages.push(("wrapper", "", "", depends));
        install_library(&mut db, &packages);
        let (source, offset) = cursor("library(q)\nif (flag) library(wrapper)\n|f()");
        let file = workspace_script(&mut db, &source);
        assert_eq!(resolved_packages(&db, file, offset), ["q"]);
        let report = file.suppliers_at(&db, offset).unwrap();
        assert_eq!(report.supplying_package(&db), (!uncertain).then_some("q"));
    }
}

#[test]
fn disputed_actual_import_does_not_bind_on_every_path() {
    for (prefix, call, certain, known_path) in [
        (
            "if (flag) library(shiny)",
            "reactive(base::evalq(base::source('h.R')))",
            false,
            false,
        ),
        // Ordinary arguments retain their existing editor lookup policy, but
        // their writes cannot establish an exact path.
        ("", "wrapper(base::source('h.R'))", true, false),
        ("", "base::evalq(base::source('h.R'))", true, true),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[
            ("shiny", "export(reactive)", "reactive <- function(x) x", ""),
            ("provider", "export(f)", "f <- identity", ""),
        ]);
        let (source, offset) = cursor(&format!(
            "{prefix}\n{call}\n|greet()\nf()\nsource('fallback.R')\nbase::source(path)"
        ));
        let files = workspace_scripts(&mut db, &[
            (
                "h.R",
                "greet <- identity\nsource <- identity\npath <- 'next.R'\nlibrary(provider)",
            ),
            ("main.R", &source),
        ]);
        let main = files[1];
        let targets: Vec<_> = main
            .resolve_at(&db, offset)
            .iter()
            .map(|def| def.file(&db))
            .collect();
        assert_eq!(targets, [files[0]]);
        assert_eq!(main.semantic_index(&db).export_is_bound("greet"), certain);
        let lookup = TextSize::try_from(source.find("f()").unwrap()).unwrap();
        assert_eq!(resolved_packages(&db, main, lookup), ["provider"]);
        assert_eq!(
            main.suppliers_at(&db, lookup)
                .unwrap()
                .supplying_package(&db),
            certain.then_some("provider")
        );
        let paths: Vec<_> = main
            .source_sites(&db)
            .iter()
            .map(|site| site.path())
            .collect();
        let mut expected = vec!["h.R"];
        if !certain {
            expected.push("fallback.R");
        }
        if known_path {
            expected.push("next.R");
        }
        assert_eq!(paths, expected);
        let attached: Vec<_> = main
            .attached_packages(&db)
            .iter()
            .map(|pkg| pkg.text(&db).as_str())
            .collect();
        assert_eq!(attached, if certain { vec!["provider"] } else { vec![] });
    }
}

#[test]
fn disputed_direct_attach_is_not_published_as_certain() {
    for (setup, certain) in [
        (
            "if (flag) library(shiny)\nreactive(base::library(provider))",
            false,
        ),
        ("if (flag) library <- identity\nlibrary(provider)", false),
        ("wrapper(base::library(provider))", true),
        ("base::library(provider)", true),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[
            BASE,
            ("shiny", "export(reactive)", "reactive <- function(x) x", ""),
            ("provider", "export(f)", "f <- identity", ""),
        ]);
        let (helper, offset) = cursor(&format!("{setup}\n|f()"));
        let (main, later) = cursor("base::source('helper.R')\n|f()");
        let files = workspace_scripts(&mut db, &[("helper.R", &helper), ("main.R", &main)]);
        let helper = files[0];
        assert_eq!(resolved_packages(&db, helper, offset), ["provider"]);
        assert_eq!(
            helper.attached_packages(&db).len(),
            usize::from(certain),
            "{setup}"
        );
        assert_eq!(
            helper
                .suppliers_at(&db, offset)
                .unwrap()
                .supplying_package(&db),
            certain.then_some("provider")
        );
        assert!(helper
            .attached_packages_anywhere(&db)
            .iter()
            .any(|name| name.text(&db) == "provider"));
        assert_eq!(
            files[1]
                .suppliers_at(&db, later)
                .unwrap()
                .supplying_package(&db),
            certain.then_some("provider")
        );
    }
}

#[test]
fn eager_join_unconfirmed_source_forwards_navigable_depends() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrapper", "", "", "mask"),
        ("mask", "export(f)", "f <- identity", ""),
    ]);
    let (main, offset) = cursor("if (flag) source <- identity\nsource('helpers.R')\n|f()");
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", "library(wrapper)"),
        ("main.R", &main),
    ]);
    assert_eq!(resolved_packages(&db, files[1], offset), ["mask"]);
    let report = files[1].suppliers_at(&db, offset).unwrap();
    assert!(!report.paths[0].suppliers[0].definite);
    assert_eq!(report.supplying_package(&db), None);
}

#[test]
fn test_package_code_repeating_its_depends_leaves_it_in_place() {
    // The package's `Depends` attaches `p` before `a.R` runs, so `library(p)`
    // leaves it below `q` in lookup order.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("library(q)\nlibrary(p)\n|f()\n");
    let files = workspace_package(&mut db, "p", &[("R/a.R", &source)]);

    assert_eq!(resolved_packages(&db, files[0], offset), vec!["q"]);
}

#[test]
fn test_earlier_file_repeating_the_depends_leaves_it_in_place() {
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("|f()\n");
    let files = workspace_package(&mut db, "p", &[
        ("R/a.R", "library(q)\nlibrary(p)\n"),
        ("R/b.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["q"]);
}

#[test]
fn test_earlier_files_deferred_attach_does_not_make_a_branch_attach_certain() {
    // The `on_load()` hook runs later, so only the `else` arm attaches `p`
    // while `a.R` runs. `b.R`'s `library(p)` then attaches `p` above `q`.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("library(q)\nlibrary(p)\n|f()\n");
    let files = workspace_package(&mut db, "", &[
        (
            "R/a.R",
            "if (flag) local(rlang::on_load(library(p))) else library(p)\n",
        ),
        ("R/b.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["p"]);
}

/// Each fixture loads its first file before its second, using package
/// collation or testthat helper order.
const R_FILES: [&str; 2] = ["R/a.R", "R/b.R"];
const HELPER_FILES: [&str; 2] = ["tests/testthat/helper-a.R", "tests/testthat/helper-b.R"];

/// Resolve the name at the cursor in source `a` at `paths[0]`, with `p` and
/// `q` installed and source `b` at the later `paths[1]`.
fn resolved_in_earlier_file(paths: [&str; 2], a: &str, b: &str) -> Vec<String> {
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor(a);
    let files = workspace_package(&mut db, "", &[(paths[0], &source), (paths[1], b)]);
    resolved_packages(&db, files[0], offset)
}

#[test]
fn test_top_level_attach_repeated_by_a_later_file_keeps_its_position() {
    // `b.R`'s repeat of `a.R`'s `library(p)` leaves `p` where `a.R` put it.
    // At top level, `p` is attached after `q`. In a function body, later
    // files outrank `a.R`'s top level, so promoting `p` to `b.R`'s position
    // would put it above `q`, which `a.R` attached after `p`.
    for paths in [R_FILES, HELPER_FILES] {
        // Control: a top-level cursor gets the Eager view, which never
        // includes `b.R`, so this holds whatever the later-files walk does.
        let top_level = "library(q)\nlibrary(p)\n|f()\n";
        assert_eq!(
            resolved_in_earlier_file(paths, top_level, "library(p)\n"),
            vec!["p"]
        );
        let body = "library(p)\nlibrary(q)\ng <- function() |f()\n";
        assert_eq!(resolved_in_earlier_file(paths, body, "library(p)\n"), vec![
            "q"
        ]);
    }
}

#[test]
fn test_function_body_repeating_a_later_files_attach_leaves_it_in_place() {
    // With `g()` called after collation, `b.R`'s `p` is already attached.
    // The body's `library(p)` leaves it below the body's `q` in lookup order.
    let a = "g <- function() {\n  library(q)\n  library(p)\n  |f()\n}\n";
    for paths in [R_FILES, HELPER_FILES] {
        assert_eq!(resolved_in_earlier_file(paths, a, "library(p)\n"), vec![
            "q"
        ]);
    }
}

#[test]
fn test_later_files_attach_outranks_own_top_level_attach_in_a_function_body() {
    // `b.R` attaches `p` after `a.R` attaches `q`, so `p` has higher lookup
    // priority. The body's `library(p)` leaves that order unchanged.
    let a = "library(q)\ng <- function() {\n  library(p)\n  |f()\n}\n";
    for paths in [R_FILES, HELPER_FILES] {
        assert_eq!(resolved_in_earlier_file(paths, a, "library(p)\n"), vec![
            "p"
        ]);
    }
}

#[test]
fn test_sourcing_context_keeps_the_sourcing_files_later_attaches() {
    // For `g()`'s deferred lookup in `h.R`, the context inherited from
    // `a.R` includes `p` from the later `b.R`.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("g <- function() |f()\n");
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "source(\"pkg/inst/h.R\")\n"),
        ("R/b.R", "library(p)\n"),
        ("inst/h.R", &source),
    ]);
    let h = files[2];
    assert_eq!(h.sourced_by(&db), &vec![files[0]]);

    let sourced: Vec<Vec<String>> = h
        .sourcing_alternatives_at(&db, offset)
        .into_iter()
        .map(|(_, layers)| {
            layers
                .into_iter()
                .filter_map(|(layer, _)| match layer {
                    ImportLayer::Package(package) => Some(package.name(&db).to_string()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert_eq!(sourced, vec![vec!["p".to_string()]]);
    assert_eq!(resolved_packages(&db, h, offset), vec!["p"]);
}

#[test]
fn test_testthat_file_repeating_the_depends_leaves_it_in_place() {
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("library(q)\nlibrary(p)\n|f()\n");
    let files = workspace_package(&mut db, "p", &[
        ("R/a.R", "x <- 1\n"),
        ("tests/testthat/test-a.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["q"]);
}

#[test]
fn test_package_file_repeating_the_depends_leaves_it_in_place_for_testthat() {
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let (source, offset) = cursor("|f()\n");
    let files = workspace_package(&mut db, "p", &[
        ("R/a.R", "library(q)\nlibrary(p)\n"),
        ("tests/testthat/test-a.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[1], offset), vec!["q"]);
}

#[test]
fn test_index_time_effects_agree_with_resolution_on_a_repeated_attach() {
    // `shiny`, attached by the package's `Depends`, stays below `other`, so
    // `reactive()` is `other`'s plain function both for the index builder's
    // NSE lookup and for resolution after indexing.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "shiny",
            "export(reactive)\n",
            "reactive <- function(x) x\n",
            "",
        ),
        (
            "other",
            "export(reactive)\n",
            "reactive <- function(x) x\n",
            "",
        ),
    ]);
    let (source, offset) = cursor("library(other)\nlibrary(shiny)\n|reactive({\n    x <- 1\n})\n");
    let files = workspace_package(&mut db, "shiny", &[("R/a.R", &source)]);
    let file = files[0];

    let index = file.semantic_index(&db);
    assert!(index.scope_ids().all(|id| !index.scope(id).kind().is_nse()));
    assert_eq!(resolved_packages(&db, file, offset), vec!["other"]);
}

#[test]
fn test_index_time_effects_follow_an_attach_above_the_depends() {
    // With no own attaches, `shiny` from `Depends` supplies `reactive()`,
    // so the index builder gives its argument an NSE scope.
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "shiny",
        "export(reactive)\n",
        "reactive <- function(x) x\n",
        "",
    )]);
    let source = "reactive({\n    x <- 1\n})\n";
    let files = workspace_package(&mut db, "shiny", &[("R/a.R", source)]);

    let index = files[0].semantic_index(&db);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

/// `DT` and `shiny`, both exporting `renderDataTable()`.
const DT_AND_SHINY: [LibrarySpec; 2] = [
    (
        "DT",
        "export(renderDataTable)\n",
        "renderDataTable <- function() 1\n",
        "",
    ),
    (
        "shiny",
        "export(renderDataTable)\n",
        "renderDataTable <- function() 2\n",
        "",
    ),
];

#[test]
fn test_shiny_global_repeating_shiny_leaves_it_in_place() {
    // `loadSupport()` runs with `shiny` attached, so `global.R`'s
    // `library(shiny)` leaves it below `DT`.
    let mut db = TestDb::new();
    install_library(&mut db, &DT_AND_SHINY);
    let (source, offset) = cursor("|renderDataTable()\n");
    let files = workspace_scripts(&mut db, &[
        ("app.R", "shinyApp(ui, server)\n"),
        ("global.R", "library(DT)\nlibrary(shiny)\n"),
        ("R/utils.R", &source),
    ]);

    assert_eq!(resolved_packages(&db, files[2], offset), vec!["DT"]);
}

#[test]
fn test_shiny_file_repeating_shiny_leaves_it_in_place_in_its_own_context() {
    // In its own context `utils.R` runs with `shiny` attached, so its
    // `library(shiny)` leaves it below `DT`. Sourced from `app.R`, the
    // sourcing context walks `utils.R`'s attaches after the search-path tail
    // only, so `shiny` ranks above `DT` there and both answers are returned.
    let mut db = TestDb::new();
    install_library(&mut db, &DT_AND_SHINY);
    let (source, offset) = cursor("library(DT)\nlibrary(shiny)\n|renderDataTable()\n");
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source(\"R/utils.R\")\nshinyApp(ui, server)\n"),
        ("R/utils.R", &source),
    ]);
    let utils = files[1];
    assert_eq!(utils.sourced_by(&db), &vec![files[0]]);

    let first_package = |layers: Vec<ImportLayer>| {
        layers.into_iter().find_map(|layer| match layer {
            ImportLayer::Package(package) => Some(package.name(&db).to_string()),
            _ => None,
        })
    };
    let own = utils.loader_fallback_at(&db, offset);
    assert_eq!(first_package(own), Some("DT".to_string()));
    let sourced: Vec<Option<String>> = utils
        .sourcing_alternatives_at(&db, offset)
        .into_iter()
        .map(|(_, layers)| first_package(layers.into_iter().map(|(layer, _)| layer).collect()))
        .collect();
    assert_eq!(sourced, vec![Some("shiny".to_string())]);
    assert_eq!(resolved_packages(&db, utils, offset), vec!["DT", "shiny"]);
}

#[test]
fn test_later_files_unresolved_attach_leaves_the_deferred_band_incomplete() {
    // Only the deferred view of `a.R` includes `b.R`, whose `ghost` is not
    // installed.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "library(p)\n"),
        ("R/b.R", "library(ghost)\n"),
    ]);

    assert!(files[0]
        .cross_file_layers(&db, CollationView::Eager)
        .attaches()
        .is_complete());
    assert!(!files[0]
        .cross_file_layers(&db, CollationView::Deferred)
        .attaches()
        .is_complete());
}

/// Whether the band `file` inherits from each file that sources it is
/// complete, per [`CollationView`].
fn inherited_complete(db: &TestDb, file: File) -> [Vec<bool>; 2] {
    [CollationView::Eager, CollationView::Deferred].map(|view| {
        file.listed_layers(db, view)
            .iter()
            .map(|site| site.attaches.is_complete())
            .collect()
    })
}

#[test]
fn test_sourcing_files_unresolved_attach_leaves_the_inherited_band_incomplete() {
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(ghost)\nsource(\"h.R\")\n"),
        ("h.R", ""),
    ]);
    assert_eq!(inherited_complete(&db, files[1]), [vec![false], vec![
        false
    ]]);

    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(p)\nsource(\"h.R\")\n"),
        ("h.R", ""),
    ]);
    assert_eq!(inherited_complete(&db, files[1]), [vec![true], vec![true]]);
}

#[test]
fn test_grandparents_unresolved_attach_leaves_the_inherited_band_incomplete() {
    // `mid.R` attaches nothing itself, so only the band it inherits from
    // `main.R` carries the gap to `leaf.R`.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(ghost)\nsource(\"mid.R\")\n"),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", ""),
    ]);
    assert_eq!(inherited_complete(&db, files[2]), [vec![false], vec![
        false
    ]]);

    let files = workspace_scripts(&mut db, &[
        ("main.R", "library(p)\nsource(\"mid.R\")\n"),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", ""),
    ]);
    assert_eq!(inherited_complete(&db, files[2]), [vec![true], vec![true]]);
}

#[test]
fn test_sourcing_files_later_collation_gap_leaves_the_inherited_band_incomplete() {
    // Only `a.R`'s deferred context includes `b.R`, whose `ghost` is not
    // installed.
    let mut db = TestDb::new();
    install_library(&mut db, &P_AND_Q);
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "source(\"pkg/inst/h.R\")\n"),
        ("R/b.R", "library(ghost)\n"),
        ("inst/h.R", ""),
    ]);
    let h = files[2];
    assert_eq!(h.sourced_by(&db), &vec![files[0]]);
    assert_eq!(inherited_complete(&db, h), [vec![true], vec![false]]);
}

#[test]
fn test_cycle_recovery_seeds_own_attaches_with_the_loader_only() {
    // A cold `cross_file_layers()` for `b.R` in `CollationView::Eager`
    // re-enters through `a.R`'s `source()` call and recovers without `a.R`'s
    // attaches. The own walk skips the loader's `p` but attaches `r` in
    // `b.R`'s own band because the recovered seed excludes `a.R`'s `r`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("p", "", "", ""),
        ("q", "", "", ""),
        ("r", "", "", ""),
    ]);
    let files = workspace_package(&mut db, "p", &[
        ("R/a.R", "library(r)\nsource(\"pkg/R/b.R\")\n"),
        ("R/b.R", "library(q)\nlibrary(p)\nlibrary(r)\n"),
    ]);
    let b = files[1];

    let layers = b.cross_file_layers(&db, CollationView::Eager);
    assert!(layers.recovered_source_cycle());
    let names = ["q", "p", "r"].map(String::from);
    let own = OwnAttaches::from_builder(b, &names);
    let packages: Vec<ImportLayer> = layers
        .lookup_order(&db, &own)
        .into_iter()
        .filter(|layer| matches!(layer, ImportLayer::Package(_)))
        .collect();
    assert_eq!(shape(&db, &packages), vec![
        "Package(r)".to_string(),
        "Package(q)".to_string(),
        "Package(p)".to_string(),
    ]);
}

#[test]
fn test_pinned_guarded_source_still_sees_the_guarded_attach() {
    // `h.R` runs from inside the `if`, after `library(p)`, so its sourcing
    // context includes `p` although `p` is not a certain attach of `main.R`.
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "p",
        "export(p_fn)\n",
        "p_fn <- function() 1\n",
        "",
    )]);
    let (source, offset) = cursor("|p_fn()\n");
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "if (flag) {\n  library(p)\n  source(\"h.R\")\n}\n",
        ),
        ("h.R", &source),
    ]);

    assert!(files[0].attached_packages(&db).is_empty());
    assert_eq!(resolved_packages(&db, files[1], offset), vec!["p"]);
}

#[test]
fn test_guarded_attach_in_an_earlier_file_does_not_count_as_attached() {
    // `a.R`'s guarded attach is excluded from `b.R`'s inherited search path,
    // so `b.R`'s `library(p)` puts `p` ahead of `q` in lookup order.
    // This matches R's search path when `flag` is false.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("p", "export(f)\n", "f <- function() 1\n", ""),
        ("q", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (b_source, b_offset) = cursor("library(q)\nlibrary(p)\n|f()\n");
    let (c_source, c_offset) = cursor("|f()\n");
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "if (flag) library(p)\n"),
        ("R/b.R", &b_source),
        ("R/c.R", &c_source),
    ]);

    assert!(files[0].attached_packages(&db).is_empty());
    assert_eq!(resolved_packages(&db, files[1], b_offset), vec!["p"]);
    assert_eq!(resolved_packages(&db, files[2], c_offset), vec!["p"]);
}

#[test]
fn test_require_in_a_condition_counts_as_attached_for_later_files() {
    // `require(p)` runs regardless of which arm is taken. Since `p` is already
    // attached, `b.R`'s `library(p)` leaves `q` ahead of `p` in lookup order.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("p", "export(f)\n", "f <- function() 1\n", ""),
        ("q", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (b_source, b_offset) = cursor("library(q)\nlibrary(p)\n|f()\n");
    let files = workspace_package(&mut db, "", &[
        ("R/a.R", "if (!require(p)) install.packages(\"p\")\n"),
        ("R/b.R", &b_source),
    ]);

    let attached: Vec<&str> = files[0]
        .attached_packages(&db)
        .iter()
        .map(|name| name.text(&db).as_str())
        .collect();
    assert_eq!(attached, vec!["p"]);
    assert_eq!(resolved_packages(&db, files[1], b_offset), vec!["q"]);
}

#[test]
fn test_guarded_attach_in_a_sourced_helper_is_not_forwarded() {
    // `h.R`'s guarded attach is not forwarded through `source()`, so
    // `main.R`'s `library(p)` puts `p` ahead of `q` in lookup order.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("p", "export(f)\n", "f <- function() 1\n", ""),
        ("q", "export(f)\n", "f <- function() 2\n", ""),
    ]);
    let (main_source, offset) = cursor("source(\"h.R\")\nlibrary(q)\nlibrary(p)\n|f()\n");
    let files = workspace_scripts(&mut db, &[
        ("main.R", &main_source),
        ("h.R", "if (flag) library(p)\n"),
    ]);
    let main = files[0];

    assert_eq!(main.source_targets(&db), &[files[1]]);
    let attached: Vec<&str> = main
        .attached_packages(&db)
        .iter()
        .map(|name| name.text(&db).as_str())
        .collect();
    assert_eq!(attached, vec!["q", "p"]);
    assert_eq!(resolved_packages(&db, main, offset), vec!["p"]);
}

#[test]
fn test_guarded_attach_counts_as_a_dependency() {
    let mut db = TestDb::new();
    let file = workspace_script(&mut db, "if (flag) library(p)\n");

    assert!(file.attached_packages(&db).is_empty());
    let anywhere: Vec<&str> = file
        .attached_packages_anywhere(&db)
        .iter()
        .map(|name| name.text(&db).as_str())
        .collect();
    assert_eq!(anywhere, vec!["p"]);
    let used: Vec<&str> = file
        .used_packages(&db)
        .iter()
        .map(|name| name.text(&db).as_str())
        .collect();
    assert_eq!(used, vec!["p"]);
}

#[test]
fn test_attach_walk_skips_an_explicit_name_already_attached() {
    // R's `library()` returns early for a package in `search()`, so neither
    // the package nor its `Depends` are resolved again.
    let mut db = TestDb::new();
    let (plot_root, _) = library_package(&mut db, ("plot", "", "", "ghost"), true);
    set_library_roots(&mut db, vec![plot_root]);
    let environment = db.default_environment();

    let walk = attach_closure(&db, environment, &["plot"], ["plot"]);
    assert_eq!(walk.packages, Vec::<Package>::new());
    assert_eq!(walk.unresolved, Vec::<String>::new());
}

#[test]
fn test_testthat_depends_on_a_default_package_stays_below_testthat() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "testthat",
            "export(filter)\n",
            "filter <- function(x) x\n",
            "",
        ),
        ("stats", "export(filter)\n", "filter <- function(x) x\n", ""),
        BASE,
    ]);
    let files = workspace_package(&mut db, "stats", &[
        ("R/a.R", "f <- 1\n"),
        ("tests/testthat/test-a.R", "filter()\n"),
    ]);
    let test = files[1];

    assert_eq!(shape(&db, test.imports(&db)), vec![
        "File(a.R)".to_string(),
        "Package(base)".to_string(),
        "Package(testthat)".to_string(),
        "Package(stats)".to_string(),
    ]);
    assert_eq!(resolved_packages(&db, test, TextSize::from(0)), vec![
        "testthat"
    ]);
}

const BASE_WITH_LIBRARY: LibrarySpec = ("base", "", "library <- function(...) NULL\n", "");
const CLI: LibrarySpec = ("cli", "", "", "");
const RLANG: LibrarySpec = ("rlang", "", "", "");
const VCTRS: LibrarySpec = ("vctrs", "", "", "");

fn attach_order_messages(db: &TestDb, file: File) -> Vec<&str> {
    file.diagnostics(db)
        .iter()
        .filter(|diagnostic| diagnostic.kind() == DiagnosticKind::AmbiguousAttachOrder)
        .map(|diagnostic| diagnostic.message())
        .collect()
}

fn has_attach_order_ambiguity(db: &TestDb, file: File) -> bool {
    !attach_order_messages(db, file).is_empty()
}

#[test]
fn test_attach_order_ambiguity_ignores_a_repeated_default_package() {
    // `stats` is on the default search path before the script runs, so both
    // arms leave it in place and search `cli` first.
    let mut db = TestDb::new();
    install_library(&mut db, &[STATS, CLI, BASE_WITH_LIBRARY]);
    let file = workspace_script(
        &mut db,
        "\
if (cond) {
    library(stats)
    library(cli)
    library(stats)
} else {
    library(cli)
    library(stats)
}
",
    );

    assert!(!has_attach_order_ambiguity(&db, file));
}

#[test]
fn test_attach_order_ambiguity_ignores_a_repeated_depends() {
    // The loader attaches `cli` from `Depends` before package code runs.
    let mut db = TestDb::new();
    install_library(&mut db, &[CLI, RLANG, BASE_WITH_LIBRARY]);
    let files = workspace_package(&mut db, "cli", &[(
        "R/a.R",
        "\
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
",
    )]);

    assert!(!has_attach_order_ambiguity(&db, files[0]));
}

#[test]
fn test_attach_order_ambiguity_still_flags_packages_attached_in_the_arms() {
    let mut db = TestDb::new();
    install_library(&mut db, &[CLI, RLANG, BASE_WITH_LIBRARY]);
    let files = workspace_package(&mut db, "", &[(
        "R/a.R",
        "\
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
",
    )]);

    assert_eq!(attach_order_messages(&db, files[0]), vec![
        "Ambiguous attach order.\nThe branches attach `rlang`, `cli` in different orders, so \
         which package masks the other depends on the branch taken."
    ]);
}

#[test]
fn test_attach_order_ambiguity_names_only_packages_attached_in_the_arms() {
    // The loader attaches `cli` from `Depends`, so `library(cli)` cannot
    // change its position. Only `rlang` and `vctrs` have branch-dependent order.
    let mut db = TestDb::new();
    install_library(&mut db, &[CLI, RLANG, VCTRS, BASE_WITH_LIBRARY]);
    let files = workspace_package(&mut db, "cli", &[(
        "R/a.R",
        "\
if (cond) {
    library(cli)
    library(rlang)
    library(vctrs)
} else {
    library(vctrs)
    library(rlang)
    library(cli)
}
",
    )]);

    assert_eq!(attach_order_messages(&db, files[0]), vec![
        "Ambiguous attach order.\nThe branches attach `vctrs`, `rlang` in different orders, so \
         which package masks the other depends on the branch taken."
    ]);
}

#[test]
fn test_attach_order_ambiguity_ignores_a_disagreement_only_about_a_depends() {
    // The arms differ only in where they call `library(cli)`, which has no
    // effect because the loader attaches `cli` from `Depends`.
    let mut db = TestDb::new();
    install_library(&mut db, &[CLI, RLANG, VCTRS, BASE_WITH_LIBRARY]);
    let files = workspace_package(&mut db, "cli", &[(
        "R/a.R",
        "\
if (cond) {
    library(rlang)
    library(cli)
    library(vctrs)
} else {
    library(cli)
    library(rlang)
    library(vctrs)
}
",
    )]);

    assert!(!has_attach_order_ambiguity(&db, files[0]));
}

const REACTIVE_PACKAGES: [LibrarySpec; 3] = [
    ("shiny", "export(reactive)", "reactive <- function(x) x", ""),
    ("mask", "export(reactive)", "reactive <- function(x) x", ""),
    (
        "same",
        "importFrom(shiny, reactive)\nexport(reactive)",
        "",
        "",
    ),
];

fn assert_one_reactive_scope(db: &TestDb, file: File) {
    let index = file.semantic_index(db);
    assert_eq!(index.scope_ids().count(), 2);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Lazy)
    );
}

fn assert_no_reactive_lint(db: &TestDb, file: File) {
    assert!(!file.semantic_index(db).diagnostics().iter().any(|d| matches!(d, SemanticDiagnostic::AmbiguousCalleeResolution {name, ..} if name == "reactive")));
}

#[test]
fn reactive_loop_straight_line_controls() {
    let mut db = TestDb::new();
    install_library(&mut db, &REACTIVE_PACKAGES);
    let (source, offset) = cursor("library(shiny); |reactive({ x <- 1 })");
    let file = workspace_script(&mut db, &source);
    assert_eq!(resolved_packages(&db, file, offset), ["shiny"]);
    assert_one_reactive_scope(&db, file);

    let (source, offset) = cursor("library(shiny); library(mask); |reactive({ x <- 1 })");
    let file = workspace_script(&mut db, &source);
    assert_eq!(resolved_packages(&db, file, offset), ["mask"]);
    assert_eq!(file.semantic_index(&db).scope_ids().count(), 1);
}

#[test]
fn reactive_loop_next() {
    check_reactive_loop("next");
}

#[test]
fn reactive_loop_break() {
    check_reactive_loop("break");
}

fn check_reactive_loop(jump: &str) {
    let mut db = TestDb::new();
    install_library(&mut db, &REACTIVE_PACKAGES);
    let source = format!(
        "\
library(shiny)
p <- 'a.R'
stable <- 'helper.R'
repeat {{
    if (ready()) {{ reactive({{ p <- 'b.R' }}); break }}
    library(mask)
    {jump}
}}
q <- p
base::source(q)
base::source(stable)"
    );
    let files = workspace_scripts(&mut db, &[
        ("main.R", &source),
        ("a.R", ""),
        ("b.R", ""),
        ("helper.R", ""),
    ]);
    let file = files[0];
    assert_one_reactive_scope(&db, file);
    let paths: Vec<_> = file
        .source_sites(&db)
        .iter()
        .map(|site| site.path())
        .collect();
    if jump == "next" {
        assert_eq!(paths, ["helper.R"]);
    } else {
        assert_no_reactive_lint(&db, file);
        // Unknown is also sound: proving the mask cannot return is optional.
        assert!(paths == ["helper.R"] || paths == ["a.R", "helper.R"]);
    }
}

#[test]
fn reactive_loop_same_treatment() {
    let mut db = TestDb::new();
    install_library(&mut db, &REACTIVE_PACKAGES);
    let file = workspace_script(
        &mut db,
        "library(shiny); repeat { if (flag) library(same); reactive({ x <- 1 }); break }",
    );
    assert_one_reactive_scope(&db, file);
    assert_no_reactive_lint(&db, file);
}

#[test]
fn reactive_loop_direct_conflict_has_witness() {
    let mut db = TestDb::new();
    install_library(&mut db, &REACTIVE_PACKAGES);
    let source = "library(shiny); repeat { if (flag) library(mask); reactive({ x <- 1 }); break }";
    let file = workspace_script(&mut db, source);
    assert_one_reactive_scope(&db, file);
    let index = file.semantic_index(&db);
    let witnesses: Vec<_> = index
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| {
            let SemanticDiagnostic::AmbiguousCalleeResolution {
                call_range,
                reason: AmbiguityReason::ConditionalAttach { attach_range, .. },
                ..
            } = diagnostic
            else {
                return None;
            };
            Some((
                &source[usize::from(call_range.start())..usize::from(call_range.end())],
                &source[usize::from(attach_range.start())..usize::from(attach_range.end())],
            ))
        })
        .collect();
    assert_eq!(witnesses, [("reactive({ x <- 1 })", "library(mask)")]);
}

#[test]
fn reactive_first_attach_witness() {
    for (setup, cause) in [
        ("if (flag) library(shiny); library(mask); library(shiny)", Some("library(shiny)")),
        ("library(shiny); if (flag) library(mask); if (other) x <- 1 else x <- 2", Some("library(mask)")),
        ("library(shiny); if (flag) { library(mask); reactive <- identity }", None),
        ("library(shiny); if (flag) library(mask); base::library(paste0(pkg), character.only = TRUE)", None),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &REACTIVE_PACKAGES);
        let source = format!("{setup}; reactive({{ x <- 1 }})");
        let file = workspace_script(&mut db, &source);
        let actual: Vec<_> = file.semantic_index(&db).diagnostics().iter().filter_map(|d| match d {
            SemanticDiagnostic::AmbiguousCalleeResolution { name, reason: AmbiguityReason::ConditionalAttach { attach_range, .. }, .. } if name == "reactive" => Some(usize::from(attach_range.start())),
            _ => None,
        }).collect();
        assert_eq!(actual, cause.map(|call| source.find(call).unwrap()).into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn reactive_loop_nested_import_lookup() {
    // The inner break does not settle the outer back edge. If mask attached
    // before ready() was true, source is identity and imported is unbound.
    let (main, offset) = cursor(
        "p <- 'a.R'
repeat {
    if (ready()) {
        repeat { source('config.R'); break }
        q <- p
        base::source(q)
        |imported()
        break
    }
    library(mask)
    next
}",
    );
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(source)",
        "source <- identity",
        "",
    )]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", &main),
        ("config.R", "p <- 'b.R'; imported <- function() 1"),
        ("a.R", ""),
        ("b.R", ""),
    ]);
    let file = files[0];
    let sites: Vec<_> = file
        .source_sites(&db)
        .iter()
        .map(|site| site.path())
        .collect();
    assert_eq!(sites, ["config.R"]);
    let defs: Vec<_> = file
        .resolve_at(&db, offset)
        .iter()
        .map(|def| def.file(&db))
        .collect();
    assert_eq!(defs, [files[1]]);
    let index = file.semantic_index(&db);
    let occurrence = index.occurrence_at(offset).unwrap();
    let (scope, usage) = (occurrence.scope(), occurrence.expression().unwrap());
    assert!(!index.use_is_bound(scope, usage));
}

#[test]
fn disputed_actual_binding_preserves_fallback_callee() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "shiny",
        "export(reactive)",
        "reactive <- function(x) x",
        "",
    )]);
    let file = workspace_script(
        &mut db,
        "if (flag) library(shiny)\nreactive(source <- identity)\nsource('h.R')",
    );
    assert!(!file.semantic_index(&db).export_is_bound("source"));
    assert_eq!(
        file.source_sites(&db)
            .iter()
            .map(|site| site.path())
            .collect::<Vec<_>>(),
        ["h.R"]
    );
}

#[test]
fn conditional_attach_checks_bulk_imports_for_the_called_name() {
    for (other, warn) in [
        (Some("export(f)"), true),
        (Some("export(reactive)"), false),
        (None, false),
    ] {
        let mut db = TestDb::new();
        let mut specs = vec![(
            "shiny",
            "import(other)\nexport(reactive)",
            "reactive <- function(x) x",
            "",
        )];
        if let Some(namespace) = other {
            specs.push(("other", namespace, "f <- reactive <- identity", ""));
        }
        install_library(&mut db, &specs);
        let file = workspace_script(&mut db, "if (flag) library(shiny); reactive({ x <- 1 })");
        let warned = file.semantic_index(&db).diagnostics().iter().any(|d| matches!(d, SemanticDiagnostic::AmbiguousCalleeResolution { name, .. } if name == "reactive"));
        assert_eq!(warned, warn);
    }
}
