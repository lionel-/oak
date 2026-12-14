use oak_package_metadata::namespace::Import;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::signature::Signature;
use oak_semantic::stubs::packages;
use salsa::plumbing::AsId;
use salsa::Setter;
use stdext::SortedVec;

use crate::stub_declarations;
use crate::stub_file;
use crate::test_path::file_path;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::Db;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;
use crate::FunctionId;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::PackageFiles;
use crate::PackageProjection;
use crate::PackageProjection::Analysis;
use crate::PackageProjection::Sources;

/// Build a workspace package in its own root and return its files in input order.
fn setup_package(
    db: &mut TestDb,
    pkg_name: &str,
    exports: &[&str],
    files: &[(&str, &str)],
) -> (Package, Vec<File>) {
    let root = workspace_root(db, &format!("workspace/{pkg_name}"));
    let (pkg, file_entities) = new_package(db, pkg_name, exports, &[], files);
    root.set_packages(db).to(vec![pkg]);
    db.workspace_roots().set_roots(db).to(vec![root]);

    (pkg, file_entities)
}

/// Build a package without installing it in a workspace root.
fn new_package(
    db: &mut TestDb,
    pkg_name: &str,
    exports: &[&str],
    imports: &[(&str, &str)],
    files: &[(&str, &str)],
) -> (Package, Vec<File>) {
    let namespace = Namespace {
        exports: SortedVec::from_vec(exports.iter().map(|export| export.to_string()).collect()),
        imports: imports
            .iter()
            .map(|(name, package)| Import {
                name: name.to_string(),
                package: package.to_string(),
            })
            .collect(),
        ..Default::default()
    };
    let pkg = Package::new(
        db,
        file_path(&format!("workspace/{pkg_name}/DESCRIPTION")),
        pkg_name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );

    let file_entities: Vec<File> = files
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
    pkg.set_source_files(db, file_entities.clone());

    (pkg, file_entities)
}

fn name<'db>(db: &'db TestDb, text: &str) -> Name<'db> {
    Name::new(db, text)
}

fn one_function<'db>(db: &'db TestDb, definitions: &[Definition<'db>]) -> FunctionId<'db> {
    let [definition] = definitions else {
        panic!("Expected one definition")
    };
    match definition.function(db) {
        Some(function) => function,
        None => panic!("Expected a function literal"),
    }
}

#[test]
fn missing_stub_or_declaration() {
    let mut db = TestDb::new();
    for (package, binding) in [("nostub", "stop"), ("base", "stopifnot")] {
        let source = format!("{binding} <- function(x) x");
        let (package, files) = setup_package(&mut db, package, &[binding], &[(
            "workspace/pkg/R/a.R",
            &source,
        )]);
        assert_eq!(
            projected_files(&db, package, binding, NamespaceVisibility::Exported),
            [files.clone(), files]
        );
    }
}

#[test]
fn every_declaration_has_a_literal_with_the_same_signature() {
    let mut db = TestDb::new();
    for package in packages() {
        let (supplier, _) = new_package(&mut db, package, &[], &[], &[]);
        let Some(file) = stub_file(&db, package) else {
            panic!("Missing stub for {package}");
        };
        for (binding, declaration) in stub_declarations(&db, file).declarations() {
            let definitions = supplier.resolve_projected(
                &db,
                name(&db, binding),
                NamespaceVisibility::Internal,
                Analysis,
            );
            let function = one_function(&db, &definitions);
            assert_eq!(function.file(&db), file);
            assert_eq!(function.signature(&db), declaration.signature());
        }
    }
}

#[test]
fn declaration_keeps_its_identity_when_sources_arrive() {
    let mut db = TestDb::new();
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub");
    };
    let id = one_function(&db, &stub.resolve_export(&db, name(&db, "stop"))).as_id();
    let (base, _) = setup_package(&mut db, "base", &[], &[]);
    let stop = name(&db, "stop");
    let visibility = NamespaceVisibility::Exported;
    let analysis = base.resolve_projected(&db, stop, visibility, Analysis);
    assert_eq!(one_function(&db, &analysis).as_id(), id);
    assert_eq!(base.resolve_projected(&db, stop, visibility, Sources), []);

    let source = File::new(
        &db,
        file_path("workspace/base/R/stop.R"),
        FileRevision::zero(),
        Some("stop <- function(message) NULL".to_string()),
        Some(base),
    );
    base.set_source_files(&mut db, vec![source]);
    let stop = name(&db, "stop");
    let analysis = base.resolve_projected(&db, stop, visibility, Analysis);
    assert_eq!(one_function(&db, &analysis).as_id(), id);
    assert_eq!(db.executions_for("semantic_index", source), 0);
    let navigation = base.resolve_projected(&db, stop, visibility, Sources);
    assert_eq!(navigation, source.resolve_export(&db, stop));
    assert_eq!(
        one_function(&db, &navigation).signature(&db),
        &Signature::from_names(["message"])
    );
}

#[test]
fn undeclared_functions_keep_all_source_candidates() {
    let mut db = TestDb::new();
    let (package, files) = setup_package(&mut db, "shiny", &["f", "missing"], &[
        ("workspace/shiny/R/a.R", "f <- function(a) a"),
        ("workspace/shiny/R/b.R", "f <- function(b) b"),
    ]);
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(projected_files(&db, package, "f", visibility), [
        files.clone(),
        files
    ]);
    assert_eq!(projected_files(&db, package, "missing", visibility), [
        vec![],
        vec![]
    ]);
}

#[test]
fn primitive_stubs_are_only_for_analysis_and_follow_shipped_stubs() {
    let mut db = TestDb::new();
    let (base, files) = setup_package(&mut db, "base", &[], &[(
        "workspace/base/R/sum.R",
        "source('primitives.R')\nsum <- function(x) x",
    )]);
    base.set_source_files(&mut db, vec![]);
    let text = "sum <- function(..., na.rm = FALSE) NULL\nc <- function(...) NULL";
    let primitives = File::new(
        &db,
        file_path("workspace/base/primitives.R"),
        FileRevision::zero(),
        Some(text.to_string()),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![primitives]);
    let sum = name(&db, "sum");
    let visibility = NamespaceVisibility::Exported;
    let analysis = base.resolve_projected(&db, sum, visibility, Analysis);
    let function = one_function(&db, &analysis);
    assert_eq!(function.file(&db), primitives);
    assert_eq!(function.signature(&db).dots(), Some(0));
    let id = function.as_id();
    assert_eq!(base.resolve_projected(&db, sum, visibility, Sources), []);

    base.set_source_files(&mut db, files.clone());
    let sum = name(&db, "sum");
    let analysis = base.resolve_projected(&db, sum, visibility, Analysis);
    assert_eq!(one_function(&db, &analysis).as_id(), id);
    assert_eq!(
        base.resolve_projected(&db, sum, visibility, Sources),
        files[0].resolve_export(&db, sum)
    );
    let combine = name(&db, "c");
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    assert_eq!(
        files[0].resolve_export(&db, combine),
        primitives.resolve_export(&db, combine)
    );
    assert_eq!(projected_files(&db, base, "c", visibility), [
        vec![stub],
        vec![]
    ]);
}

fn projected_files(
    db: &TestDb,
    package: Package,
    binding: &str,
    visibility: NamespaceVisibility,
) -> [Vec<File>; 2] {
    let binding = name(db, binding);
    [Analysis, Sources].map(|projection| {
        package
            .resolve_projected(db, binding, visibility, projection)
            .iter()
            .map(|definition| definition.file(db))
            .collect()
    })
}

#[salsa::tracked(returns(copy))]
fn candidate_count(db: &dyn Db, package: Package, projection: PackageProjection) -> usize {
    package
        .resolve_projected(
            db,
            Name::new(db, "f"),
            NamespaceVisibility::Exported,
            projection,
        )
        .len()
}

#[salsa::tracked(returns(copy))]
fn imported_count(db: &dyn Db, relay: Package) -> usize {
    let Some((_, resolution)) = relay.named_import(db, Name::new(db, "f"), Analysis) else {
        panic!("Missing import")
    };
    resolution.into_source().definitions().len()
}

#[test]
fn unrelated_donor_exports_do_not_invalidate_named_imports() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");
    let (donor, _) = new_package(&mut db, "donor", &[], &[], &[]);
    let (relay, _) = new_package(&mut db, "relay", &["f"], &[("f", "donor")], &[]);
    root.set_packages(&mut db).to(vec![donor, relay]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    for namespace in ["exportPattern('.')", "exportPattern('.')\nexport(other)"] {
        let Ok(namespace) = Namespace::parse(namespace) else {
            panic!("Invalid namespace")
        };
        donor.set_namespace_override(&mut db).to(Some(namespace));
        assert_eq!(imported_count(&db, relay), 0);
        assert_eq!(candidate_count(&db, relay, Analysis), 0);
    }
    donor.set_export_names(&mut db, Some(vec![String::from("other")]));
    assert_eq!(imported_count(&db, relay), 0);
    assert_eq!(candidate_count(&db, relay, Analysis), 0);
    assert_eq!(db.executions_of("imported_count"), 1);
    // The donor runs for all three revisions, the relay only for the first.
    assert_eq!(db.executions_of("Package::resolve_projected_binding"), 4);
}

#[test]
fn unrelated_package_files_do_not_invalidate_projection_readers() {
    let mut db = TestDb::new();
    let (package, _) = setup_package(&mut db, "pkg", &["f"], &[(
        "workspace/pkg/R/a.R",
        "f <- function(x) x",
    )]);
    for projection in [Analysis, Sources] {
        assert_eq!(candidate_count(&db, package, projection), 1);
    }
    let other = File::new(
        &db,
        file_path("workspace/pkg/R/b.R"),
        FileRevision::zero(),
        Some("x <- 1".to_string()),
        Some(package),
    );
    package.add_source_file(&mut db, other);
    for projection in [Analysis, Sources] {
        assert_eq!(candidate_count(&db, package, projection), 1);
    }
    assert_eq!(db.executions_of("Package::resolve_projected_binding"), 4);
    assert_eq!(db.executions_of("candidate_count"), 2);
}

#[test]
fn mixed_candidates_are_all_preserved() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["f"], &[
        ("workspace/pkg/R/a.R", "f <- function(x) x"),
        ("workspace/pkg/R/b.R", "f <- g"),
    ]);
    assert_eq!(
        projected_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [files.clone(), files]
    );
}

#[test]
fn a_conditional_generated_write_leaves_the_source_reachable() {
    let mut db = TestDb::new();
    let (base, files) = setup_package(&mut db, "base", &[], &[(
        "workspace/base/R/f.R",
        "f <- function(x) x",
    )]);
    let generated = File::new(
        &db,
        file_path("workspace/base/generated.R"),
        FileRevision::zero(),
        Some(String::from("if (flag) f <- function(y) y")),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![generated]);
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(projected_files(&db, base, "f", visibility), [
        vec![generated, files[0]],
        files.clone()
    ]);
    let all = base.resolve(&db, name(&db, "f"), visibility);
    assert_eq!(all.iter().map(|def| def.file(&db)).collect::<Vec<_>>(), [
        files[0], generated
    ]);
}

#[test]
fn a_generated_nonliteral_shadows_source_for_analysis() {
    let mut db = TestDb::new();
    let (base, files) = setup_package(&mut db, "base", &[], &[(
        "workspace/base/R/a.R",
        "`[` <- function(x) x",
    )]);
    let generated = File::new(
        &db,
        file_path("workspace/base/primitives.R"),
        FileRevision::zero(),
        Some("`[` <- .Primitive('[')".to_string()),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![generated]);
    assert_eq!(
        projected_files(&db, base, "[", NamespaceVisibility::Exported),
        [vec![generated], files]
    );
    let analysis =
        base.resolve_projected(&db, name(&db, "["), NamespaceVisibility::Exported, Analysis);
    assert_eq!(
        analysis
            .into_iter()
            .map(|definition| definition.function(&db))
            .collect::<Vec<_>>(),
        [None]
    );
}

#[test]
fn declared_name_with_no_literal_stays_in_the_stub() {
    check_declared_binding("f <- g", &[false]);
}

#[test]
fn declared_name_with_two_literals_stays_in_the_stub() {
    check_declared_binding("if (flag) f <- function(y) y", &[true, true]);
}

fn check_declared_binding(extra: &str, literals: &[bool]) {
    let mut db = TestDb::new();
    let (base, files) = setup_package(&mut db, "base", &[], &[(
        "workspace/base/R/a.R",
        "f <- function(x) x",
    )]);
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    stub.set_source_text_override(&mut db).to(Some(format!(
        "f <- function(x) {{ declare(oak(Returns(Never))) }}\n{extra}"
    )));
    assert!(stub_declarations(&db, stub).declaration("f").is_some());
    base.set_source_files(&mut db, vec![]);
    for sources in [vec![], files] {
        base.set_source_files(&mut db, sources.clone());
        let visibility = NamespaceVisibility::Exported;
        let analysis = base.resolve_projected(&db, name(&db, "f"), visibility, Analysis);
        assert_eq!(analysis, stub.resolve_export(&db, name(&db, "f")));
        assert_eq!(
            analysis
                .iter()
                .map(|definition| definition.function(&db).is_some())
                .collect::<Vec<_>>(),
            literals
        );
        assert_eq!(projected_files(&db, base, "f", visibility), [
            vec![stub; literals.len()],
            sources
        ]);
    }
}

#[test]
fn only_the_named_export_assumes_a_conditional_directive_ran() {
    let mut db = TestDb::new();
    let (package, files) = setup_package(&mut db, "pkg", &[], &[(
        "workspace/pkg/R/f.R",
        "f <- function(x) x",
    )]);
    let Ok(namespace) = Namespace::parse("if (unix) export(f)") else {
        panic!("Invalid namespace")
    };
    package.set_namespace_override(&mut db).to(Some(namespace));
    let exported = NamespaceVisibility::Exported;
    let binding = name(&db, "f");
    for projection in [PackageProjection::All, Analysis, Sources] {
        assert!(package
            .resolve_projected(&db, binding, exported, projection)
            .is_empty());
        let (donor, source) =
            files[0].resolve_qualified_name(&db, name(&db, "pkg"), binding, exported, projection);
        assert_eq!(donor, Some(package));
        assert_eq!(source.definitions(), files[0].resolve_export(&db, binding));
        assert!(!source.has_unknown());
    }
}

#[test]
fn projections_honor_visibility() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "shiny", &[], &[(
        "workspace/shiny/R/a.R",
        "f <- function(x) x",
    )]);
    assert_eq!(
        projected_files(&db, pkg, "f", NamespaceVisibility::Internal),
        [files.clone(), files]
    );
    assert_eq!(
        projected_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![], vec![]]
    );
    assert_eq!(
        projected_files(&db, pkg, "renderText", NamespaceVisibility::Exported),
        [vec![], vec![]]
    );
}

#[test]
fn only_analysis_follows_reexports_to_the_base_stub() {
    let mut db = TestDb::new();
    let (relay, _) = new_package(&mut db, "relay", &["stop"], &[("stop", "base")], &[]);
    let stop = name(&db, "stop");
    let visibility = NamespaceVisibility::Exported;
    let definitions = relay.resolve_projected(&db, stop, visibility, Analysis);
    assert_eq!(
        Some(one_function(&db, &definitions).file(&db)),
        stub_file(&db, "base")
    );
    assert!(relay.resolve(&db, stop, visibility).is_empty());
    assert!(relay
        .resolve_projected(&db, stop, visibility, Sources)
        .is_empty());
}

#[test]
fn only_analysis_finds_a_shipped_declaration_behind_conditional_writes() {
    let mut db = TestDb::new();
    let (relay, files) = new_package(
        &mut db,
        "relay",
        &["current_env"],
        &[("current_env", "rlang")],
        &[
            (
                "workspace/relay/R/a.R",
                "if (flag) current_env <- function(x) x",
            ),
            (
                "workspace/relay/R/b.R",
                "if (other) current_env <- function(y) y",
            ),
        ],
    );
    let Some(stub) = stub_file(&db, "rlang") else {
        panic!("Missing rlang stub")
    };
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(projected_files(&db, relay, "current_env", visibility), [
        vec![files[0], files[1], stub],
        files.clone(),
    ]);
    files[1]
        .set_source_text_override(&mut db)
        .to(Some(String::from("current_env <- function(y) y")));
    assert_eq!(projected_files(&db, relay, "current_env", visibility), [
        files.clone(),
        files
    ]);
}

#[test]
fn projections_follow_reexports_to_the_supplier() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");
    let (shiny, files) = new_package(&mut db, "shiny", &["renderText"], &[], &[(
        "workspace/shiny/R/a.R",
        "renderText <- function(x) x",
    )]);
    let (pkg, _) = new_package(
        &mut db,
        "pkg",
        &["renderText"],
        &[("renderText", "shiny")],
        &[],
    );
    root.set_packages(&mut db).to(vec![shiny, pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let Some(stub) = stub_file(&db, "shiny") else {
        panic!("Missing shiny stub")
    };
    assert_eq!(
        projected_files(&db, pkg, "renderText", NamespaceVisibility::Exported),
        [vec![stub], files]
    );
    assert_eq!(
        projected_files(&db, pkg, "renderText", NamespaceVisibility::Internal),
        [vec![], vec![]]
    );
}

#[test]
fn filtering_generated_targets_does_not_expose_a_shadowed_import() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");
    let (donor, files) = new_package(&mut db, "donor", &["f"], &[], &[(
        "workspace/donor/R/a.R",
        "f <- function(x) x",
    )]);
    let (relay, _) = new_package(&mut db, "relay", &["f"], &[("f", "donor")], &[]);
    root.set_packages(&mut db).to(vec![donor, relay]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let generated = File::new(
        &db,
        file_path("workspace/relay/generated.R"),
        FileRevision::zero(),
        Some(String::from("f <- function(y) y")),
        Some(relay),
    );
    relay.set_generated_files(&mut db, vec![generated]);
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(projected_files(&db, relay, "f", visibility), [
        vec![generated],
        vec![]
    ]);
    generated
        .set_source_text_override(&mut db)
        .to(Some(String::from("if (flag) f <- function(y) y")));
    assert_eq!(projected_files(&db, relay, "f", visibility), [
        vec![generated, files[0]],
        files
    ]);
}

#[test]
fn forwarded_bindings_appear_only_once() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["f"], &[
        ("workspace/pkg/R/a.R", "f <- function(x) x"),
        ("workspace/pkg/R/b.R", "source('R/a.R')"),
    ]);
    let binding = name(&db, "f");
    let [definition] = files[0].resolve_export(&db, binding)[..] else {
        panic!("Expected one definition of `f`");
    };
    assert_eq!(pkg.resolve(&db, binding, NamespaceVisibility::Exported), [
        definition, definition
    ]);
    assert_eq!(
        projected_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![files[0]], vec![files[0]]]
    );
}

#[test]
fn navigation_excludes_generated_definitions_forwarded_from_another_package() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");
    let (base, _) = new_package(&mut db, "base", &[], &[], &[]);
    let generated = File::new(
        &db,
        file_path("workspace/base/primitives.R"),
        FileRevision::zero(),
        Some("sum <- function(...) NULL".to_string()),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![generated]);
    let (pkg, _) = new_package(&mut db, "pkg", &["sum"], &[], &[(
        "workspace/pkg/R/a.R",
        "source('base/primitives.R')",
    )]);
    root.set_packages(&mut db).to(vec![base, pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let sum = name(&db, "sum");
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(
        pkg.resolve(&db, sum, visibility),
        generated.resolve_export(&db, sum)
    );
    assert_eq!(projected_files(&db, pkg, "sum", visibility), [
        vec![generated],
        vec![]
    ]);
}

#[test]
fn sourced_scripts_are_not_generated_files() {
    let mut db = TestDb::new();
    let (pkg, _) = setup_package(&mut db, "pkg", &["f"], &[(
        "workspace/pkg/R/a.R",
        "source('inst/helper.R')",
    )]);
    let script = File::new(
        &db,
        file_path("workspace/pkg/inst/helper.R"),
        FileRevision::zero(),
        Some("f <- function(x) x".to_string()),
        Some(pkg),
    );
    pkg.set_scripts(&mut db).to(vec![script]);
    assert_eq!(
        projected_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![script], vec![script]]
    );
}

#[test]
fn test_exported_visible_via_exported_lookup() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["foo"], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), files[0]);
    assert_eq!(defs[0].name(&db).text(&db).as_str(), "foo");
}

#[test]
fn test_exported_lookup_filters_unexported_name() {
    // `foo` is bound in the package but not in NAMESPACE.exports. The
    // `Exported` lookup must not surface it.
    let mut db = TestDb::new();
    let (pkg, _files) = setup_package(&mut db, "pkg", &[], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert!(defs.is_empty());
}

#[test]
fn test_internal_lookup_finds_unexported_name() {
    // `pkg:::foo` sees the binding even though it's not in NAMESPACE.exports.
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &[], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Internal);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), files[0]);
}

#[test]
fn test_internal_lookup_also_finds_exported_name() {
    // `:::` is a superset: exported names are also reachable via Internal.
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["foo"], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Internal);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), files[0]);
}

#[test]
fn test_unknown_name_returns_empty() {
    let mut db = TestDb::new();
    let (pkg, _files) = setup_package(&mut db, "pkg", &["foo"], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n",
    )]);

    assert!(pkg
        .resolve(&db, name(&db, "nope"), NamespaceVisibility::Exported)
        .is_empty());
    assert!(pkg
        .resolve(&db, name(&db, "nope"), NamespaceVisibility::Internal)
        .is_empty());
}

#[test]
fn test_resolves_binding_in_correct_file_for_multi_file_package() {
    // `foo` is in `a.R`, `bar` is in `b.R`. Each `pkg::name` lookup
    // lands on the right file.
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["foo", "bar"], &[
        ("workspace/pkg/R/a.R", "foo <- function() 1\n"),
        ("workspace/pkg/R/b.R", "bar <- function() 2\n"),
    ]);

    let foo_defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(foo_defs.len(), 1);
    assert_eq!(foo_defs[0].file(&db), files[0]);

    let bar_defs = pkg.resolve(&db, name(&db, "bar"), NamespaceVisibility::Exported);
    assert_eq!(bar_defs.len(), 1);
    assert_eq!(bar_defs[0].file(&db), files[1]);
}

#[test]
fn test_conditional_binding_fans_out() {
    // Top-level `if (cond) foo <- 1 else foo <- 2` produces two candidate
    // Definitions for `foo`, one per branch. Multi-target exports surface both,
    // so `Package::resolve` returns both candidates from the single file.
    let mut db = TestDb::new();
    let (pkg, _files) = setup_package(&mut db, "pkg", &["foo"], &[(
        "workspace/pkg/R/a.R",
        "if (cond) foo <- 1 else foo <- 2\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 2);
}

#[test]
fn test_stub_and_onload_override_both_returned() {
    // The R-package idiom: a top-level stub plus a runtime override
    // installed from `.onLoad` via `<<-`. Both bindings live in the
    // package namespace, so `Package::resolve` returns both.
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["foo"], &[
        ("workspace/pkg/R/foo.R", "foo <- function() stop('stub')\n"),
        (
            "workspace/pkg/R/zzz.R",
            ".onLoad <- function(libname, pkgname) {\n  foo <<- function() 'real'\n}\n",
        ),
    ]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 2);
    let target_files: Vec<File> = defs.iter().map(|d| d.file(&db)).collect();
    assert!(target_files.contains(&files[0]));
    assert!(target_files.contains(&files[1]));
}

#[test]
fn test_reexport_via_import_from_resolves_to_source() {
    // dplyr re-exports tibble's `tibble`: NAMESPACE carries `export(tibble)`
    // plus `importFrom(tibble, tibble)`, and the only R source is a bare
    // `tibble::tibble` expression (not an assignment). The binding lives in
    // tibble, so `dplyr::tibble` must follow the import and resolve there.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let (tibble, tibble_files) = new_package(&mut db, "tibble", &["tibble"], &[], &[(
        "workspace/tibble/R/tibble.R",
        "tibble <- function() 1\n",
    )]);
    let (dplyr, _dplyr_files) =
        new_package(&mut db, "dplyr", &["tibble"], &[("tibble", "tibble")], &[(
            "workspace/dplyr/R/reexport.R",
            "tibble::tibble\n",
        )]);

    root.set_packages(&mut db).to(vec![tibble, dplyr]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let defs = dplyr.resolve(&db, name(&db, "tibble"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), tibble_files[0]);
    assert_eq!(defs[0].name(&db).text(&db).as_str(), "tibble");
}

#[test]
fn test_internal_lookup_does_not_follow_imports() {
    // R's `pkg:::name` does not search imports, so `dplyr:::tibble` fails
    // even though `dplyr` re-exports `tibble`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let (tibble, tibble_files) = new_package(&mut db, "tibble", &["tibble", "tbl_only"], &[], &[(
        "workspace/tibble/R/tibble.R",
        "tibble <- function() 1\ntbl_only <- function() 2\n",
    )]);
    let (dplyr, _dplyr_files) = new_package(
        &mut db,
        "dplyr",
        &["tibble"],
        &[("tibble", "tibble"), ("tbl_only", "tibble")],
        &[("workspace/dplyr/R/filter.R", "filter <- function() 1\n")],
    );

    root.set_packages(&mut db).to(vec![tibble, dplyr]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert!(dplyr
        .resolve(&db, name(&db, "tibble"), NamespaceVisibility::Internal)
        .is_empty());
    assert!(dplyr
        .resolve(&db, name(&db, "tbl_only"), NamespaceVisibility::Internal)
        .is_empty());

    let defs = dplyr.resolve(&db, name(&db, "tibble"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), tibble_files[0]);

    assert_eq!(
        dplyr.reexport_chain(&db, "tibble", NamespaceVisibility::Internal),
        vec![dplyr]
    );
    assert_eq!(
        dplyr.reexport_chain(&db, "tibble", NamespaceVisibility::Exported),
        vec![dplyr, tibble]
    );
}

#[test]
fn test_self_reexport_does_not_cycle() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let (pkg, _files) = new_package(&mut db, "pkg", &["foo"], &[("foo", "pkg")], &[(
        "workspace/pkg/R/a.R",
        "bar <- function() 1\n",
    )]);

    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert!(pkg
        .resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported)
        .is_empty());
    assert!(pkg
        .resolve(&db, name(&db, "foo"), NamespaceVisibility::Internal)
        .is_empty());
}

#[test]
fn test_mutual_reexport_does_not_cycle() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let (a, _a_files) = new_package(&mut db, "a", &["foo"], &[("foo", "b")], &[(
        "workspace/a/R/a.R",
        "b::foo\n",
    )]);
    let (b, _b_files) = new_package(&mut db, "b", &["foo"], &[("foo", "a")], &[(
        "workspace/b/R/b.R",
        "a::foo\n",
    )]);

    root.set_packages(&mut db).to(vec![a, b]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(
        projected_files(&db, a, "foo", NamespaceVisibility::Exported),
        [vec![], vec![]]
    );
    assert!(a
        .resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported)
        .is_empty());
    assert!(b
        .resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported)
        .is_empty());
}

#[test]
fn test_same_name_defined_in_multiple_files_returns_each() {
    // Two files in the package both define `foo`. `Package::resolve`
    // surfaces both candidates. (R's runtime would have one wins via
    // collation order, but goto-def should offer all candidates.)
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["foo"], &[
        ("workspace/pkg/R/a.R", "foo <- function() 1\n"),
        ("workspace/pkg/R/b.R", "foo <- function() 2\n"),
    ]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 2);
    let target_files: Vec<File> = defs.iter().map(|d| d.file(&db)).collect();
    assert!(target_files.contains(&files[0]));
    assert!(target_files.contains(&files[1]));
}

#[test]
fn test_base_exports_every_top_level_binding() {
    // `base` doesn't have a `NAMESPACE`, so there are no namespace exports for it.
    // Instead, `NamespaceVisibility::Exported` lookups on `base` skip the export check and
    // fall straight through to looking for a top-level binding anywhere in the `base`
    // source files.
    //
    // Note that this won't find primitives! These have no top-level binding.
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "base", &[], &[(
        "workspace/base/R/a.R",
        "foo <- function() 1\n",
    )]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), files[0]);
    assert_eq!(defs[0].name(&db).text(&db).as_str(), "foo");
}

/// Add `exportPattern()` regexes to `pkg`'s in-memory NAMESPACE.
fn set_export_patterns(db: &mut TestDb, pkg: Package, patterns: &[&str]) {
    let mut namespace = pkg.namespace(db).clone();
    namespace.export_patterns = patterns.iter().map(|pattern| pattern.to_string()).collect();
    pkg.set_namespace_override(db).to(Some(namespace));
}

#[test]
fn test_export_pattern_exports_matching_binding() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &[], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\n.hidden <- function() 2\n",
    )]);
    set_export_patterns(&mut db, pkg, &[r"^[^\.]"]);

    let defs = pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].file(&db), files[0]);

    assert!(pkg
        .resolve(&db, name(&db, ".hidden"), NamespaceVisibility::Exported)
        .is_empty());
    assert_eq!(
        pkg.resolve(&db, name(&db, ".hidden"), NamespaceVisibility::Internal)
            .len(),
        1
    );
}

#[test]
fn test_export_pattern_does_not_follow_imports() {
    // R applies export patterns to the namespace environment, which doesn't
    // hold imports, so a pattern can't re-export `foo` from `src`
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");

    let (src, _src_files) = new_package(&mut db, "src", &["foo"], &[], &[(
        "workspace/src/R/foo.R",
        "foo <- function() 1\n",
    )]);
    let (pkg, _pkg_files) = new_package(&mut db, "pkg", &[], &[("foo", "src")], &[(
        "workspace/pkg/R/a.R",
        "bar <- function() 1\n",
    )]);
    set_export_patterns(&mut db, pkg, &["."]);

    root.set_packages(&mut db).to(vec![src, pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert!(pkg
        .resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported)
        .is_empty());
    assert_eq!(
        pkg.resolve(&db, name(&db, "bar"), NamespaceVisibility::Exported)
            .len(),
        1
    );
}

#[test]
fn test_export_pattern_that_fails_to_compile_is_skipped() {
    // Back-references are valid POSIX but not supported by Rust's `regex`
    let mut db = TestDb::new();
    let (pkg, _files) = setup_package(&mut db, "pkg", &[], &[(
        "workspace/pkg/R/a.R",
        "foo <- function() 1\naa <- 1\n",
    )]);
    set_export_patterns(&mut db, pkg, &[r"(a)\1", "^f"]);

    assert_eq!(
        pkg.resolve(&db, name(&db, "foo"), NamespaceVisibility::Exported)
            .len(),
        1
    );
    assert!(pkg
        .resolve(&db, name(&db, "aa"), NamespaceVisibility::Exported)
        .is_empty());
}
