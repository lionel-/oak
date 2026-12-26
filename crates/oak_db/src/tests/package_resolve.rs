use oak_package_metadata::namespace::Import;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::signature::Signature;
use oak_semantic::stubs::packages;
use salsa::plumbing::AsId;
use salsa::Setter;
use stdext::SortedVec;

use crate::file_imports::ResolutionLayer;
use crate::imports::resolve_effect;
use crate::lookup_counts;
use crate::package_resolve::Binding;
use crate::package_resolve::DeclaredBinding;
use crate::package_resolve::DeclaredDonor;
use crate::package_resolve::Missing;
use crate::recovery;
use crate::reset_lookup_counts;
use crate::stub_declarations;
use crate::stub_file;
use crate::test_path::file_path;
use crate::tests::lookup_readers::install_library;
use crate::tests::recovery::assert_fired;
use crate::tests::test_db::library_root;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::BindingKind;
use crate::Db;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;
use crate::FunctionId;
use crate::ImportLayer;
use crate::Name;
use crate::NamespaceVisibility;
use crate::NoSite;
use crate::Package;
use crate::PackageFiles;
use crate::PackageSites;
use crate::PackageValue;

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

fn function_at_site<'db>(db: &'db TestDb, definitions: &[Definition<'db>]) -> FunctionId<'db> {
    let [definition] = definitions else {
        panic!("Expected one definition")
    };
    match definition.function(db) {
        Some(function) => function,
        None => panic!("Expected a function literal"),
    }
}

fn only_function<'db>(value: &PackageValue<'db>) -> FunctionId<'db> {
    assert!(!value.has_unknown());
    let [function] = value.functions() else {
        panic!("Expected one function")
    };
    *function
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
            value_and_site_files(&db, package, binding, NamespaceVisibility::Exported),
            [files.clone(), files]
        );
    }
}

#[test]
fn every_declaration_has_a_literal_with_the_same_signature() {
    for package in packages() {
        let mut db = TestDb::new();
        let installed = install_library(&mut db, &[(package, "", None, "")])[0];
        let Some(file) = stub_file(&db, package) else {
            panic!("Missing stub for {package}");
        };
        let names = stub_declarations(&db, file)
            .declarations()
            .map(|(binding, _)| binding.to_string())
            .collect();
        installed.set_export_names(&mut db, Some(names));
        for (binding, declaration) in stub_declarations(&db, file).declarations() {
            let definitions = file.resolve_export(&db, name(&db, binding));
            let function = function_at_site(&db, &definitions);
            assert_eq!(function.file(&db), file);
            assert_eq!(function.signature(&db), declaration.signature());
            for visibility in [NamespaceVisibility::Internal, NamespaceVisibility::Exported] {
                let value = installed
                    .namespace_binding(&db, name(&db, binding), visibility)
                    .value(&db);
                assert_eq!(value.functions(), [function]);
                assert!(!value.has_unknown());
            }
        }
    }
}

fn installed_base(db: &mut TestDb, files: &[(&str, &str)]) -> (Package, Vec<File>) {
    let (base, files) = new_package(db, "base", &[], &[], files);
    let root = library_root(db, "workspace/base");
    root.set_packages(db).to(vec![base]);
    set_library_roots(db, vec![root]);
    (base, files)
}

#[test]
fn declaration_keeps_its_identity_when_sources_arrive() {
    let mut db = TestDb::new();
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub");
    };
    let id = function_at_site(&db, &stub.resolve_export(&db, name(&db, "stop"))).as_id();
    let (base, _) = installed_base(&mut db, &[]);
    let stop = name(&db, "stop");
    let visibility = NamespaceVisibility::Exported;
    let value = base.namespace_binding(&db, stop, visibility).value(&db);
    assert_eq!(only_function(&value).as_id(), id);
    assert_eq!(
        base.namespace_binding(&db, stop, visibility)
            .sites(&db)
            .without_site(),
        [NoSite::Required(base)]
    );
    assert_eq!(base.resolve(&db, stop, visibility), []);

    let source = File::new(
        &db,
        file_path("workspace/base/R/stop.R"),
        FileRevision::zero(),
        Some("stop <- function(message) NULL".to_string()),
        Some(base),
    );
    base.set_source_files(&mut db, vec![source]);
    let stop = name(&db, "stop");
    let value = base.namespace_binding(&db, stop, visibility).value(&db);
    assert_eq!(only_function(&value).as_id(), id);
    assert_eq!(db.executions_for("semantic_index", source), 0);
    let navigation = base.resolve(&db, stop, visibility);
    assert_eq!(
        base.namespace_binding(&db, stop, visibility)
            .sites(&db)
            .without_site(),
        []
    );
    assert_eq!(navigation, source.resolve_export(&db, stop));
    assert_eq!(
        function_at_site(&db, &navigation).signature(&db),
        &Signature::from_names(["message"])
    );
}

#[test]
fn a_pattern_route_does_not_index_files_for_an_ineligible_import() {
    let mut db = TestDb::new();
    let package = install_library(&mut db, &[(
        "pkg",
        "exportPattern('^f$')\nimportFrom(absent, f)",
        Some("f <- function() 1"),
        "",
    )])[0];
    let file = package.source_files(&db)[0];
    assert_eq!(
        package.supplying_route(&db, "f", NamespaceVisibility::Exported),
        Some(vec![package])
    );
    assert_eq!(db.executions_for("semantic_index", file), 0);
    assert_eq!(db.executions_of("File::resolve_export"), 0);
    assert_eq!(db.executions_of("Package::namespace_sites"), 0);
}

/// The parameter of each function that the shipped `current_env()` stands for.
/// Every function in these fixtures has one parameter, which names it.
fn real_functions(db: &TestDb) -> Vec<&str> {
    let current_env = shipped_function(db, "current_env");
    current_env
        .real_functions(db)
        .iter()
        .map(|function| function.signature(db).formals()[0].name())
        .collect()
}

fn shipped_function<'db>(db: &'db TestDb, binding: &str) -> FunctionId<'db> {
    let Some(stub) = stub_file(db, "rlang") else {
        panic!("Missing rlang stub")
    };
    function_at_site(db, &stub.resolve_export(db, name(db, binding)))
}

#[test]
fn a_shipped_declaration_stands_for_the_functions_of_the_namespace() {
    let contents = "current_env <- function(replaced) 1
current_env <- function(selected) 1
helper <- function(undeclared) {
  current_env <- function(nested) 1
}
alias <- current_env
";
    let hook = ".onLoad <- function(...) current_env <<- function(hook) 1\n";
    // `:::` finds the binding even when the package doesn't export it.
    for (package, exports, expected) in [
        ("rlang", ["current_env"], &["selected", "hook"][..]),
        ("rlang", ["helper"], &["selected", "hook"]),
        ("other", ["current_env"], &[]),
    ] {
        let mut db = TestDb::new();
        let (_, files) = setup_package(&mut db, package, &exports, &[
            ("workspace/R/a.R", contents),
            ("workspace/R/zzz.R", hook),
        ]);
        assert_eq!(real_functions(&db), expected);

        // Asking about an ordinary function stores nothing.
        assert_eq!(db.executions("declared_functions"), 1);
        let current_env = name(&db, "current_env");
        let source = function_at_site(&db, &files[0].resolve_export(&db, current_env));
        assert_eq!(source.real_functions(&db), []);
        assert_eq!(db.executions("declared_functions"), 1);
    }
}

#[test]
fn a_shipped_declaration_stands_for_a_reexported_function() {
    let forward = "importFrom(donor, current_env)\nexport(current_env)";
    let relay = "importFrom(relay, current_env)\nexport(current_env)";
    let stranger = "importFrom(stranger, current_env)\nexport(current_env)";
    let absent = "importFrom(absent, current_env)\nexport(current_env)";
    let hidden = "importFrom(donor, current_env)";
    let own = "current_env <- function(own) 1";
    let conditional = "if (flag) current_env <- function(own) 1";
    for (namespace, source, expected) in [
        (forward, None, &["donor"][..]),
        (relay, None, &["donor"]),
        (stranger, None, &["stranger"]),
        (forward, Some(conditional), &["own", "donor"]),
        // R uses the package's own function.
        (forward, Some(own), &["own"]),
        (hidden, None, &[]),
        (absent, None, &[]),
        // Without the `importFrom()`, `own()` can't be in the workspace.
        ("export(current_env)", Some(own), &[]),
    ] {
        let mut db = TestDb::new();
        install_library(&mut db, &[
            ("rlang", namespace, source, ""),
            ("relay", forward, None, ""),
            (
                "donor",
                "export(current_env)",
                Some("current_env <- function(donor) 1"),
                "",
            ),
            (
                "stranger",
                "export(current_env)",
                Some("current_env <- function(stranger) 1"),
                "",
            ),
        ]);
        assert_eq!(real_functions(&db), expected, "{namespace} {source:?}");
    }
}

#[test]
fn a_shipped_declaration_stands_for_nothing_in_a_reexport_ring() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        (
            "rlang",
            "importFrom(relay, current_env)\nexport(current_env)",
            None,
            "",
        ),
        (
            "relay",
            "importFrom(rlang, current_env)\nexport(current_env)",
            None,
            "",
        ),
    ]);
    assert_eq!(real_functions(&db), Vec::<&str>::new());
}

/// Indexing the files of `base` for each `c()` would be costly.
#[test]
fn a_shipped_declaration_indexes_only_library_packages_that_import_the_name() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "rlang",
            "importFrom(other, env)\nexport(current_env, env)",
            Some("current_env <- function(own) 1"),
            "",
        ),
        (
            "other",
            "export(current_env, env)",
            Some("current_env <- function(a) 1\nenv <- function(b) 1"),
            "",
        ),
    ]);
    let indexed = |db: &TestDb| {
        [0, 1].map(|index| {
            let file = packages[index].source_files(db)[0];
            db.executions_for("semantic_index", file)
        })
    };
    assert_eq!(real_functions(&db), Vec::<&str>::new());
    assert_eq!(indexed(&db), [0, 0]);
    let env = shipped_function(&db, "env");
    assert_eq!(env.real_functions(&db).len(), 1);
    assert_eq!(indexed(&db), [1, 1]);
}

/// The type of `rlang::current_env` stays the same whatever the package binds,
/// so nothing else tells a reader that the function changed.
#[test]
fn a_shipped_declaration_follows_a_change_of_site() {
    let mut db = TestDb::new();
    let (package, files) = setup_package(&mut db, "rlang", &["current_env"], &[(
        "workspace/R/a.R",
        "current_env <- function(first) 1\n",
    )]);
    let value = |db: &TestDb| {
        let current_env = name(db, "current_env");
        let resolution = package.namespace_binding(db, current_env, NamespaceVisibility::Exported);
        only_function(&resolution.value(db)).as_id()
    };
    let shipped = value(&db);
    assert_eq!(real_functions(&db), ["first"]);

    let set = |db: &mut TestDb, text: &str| {
        files[0]
            .set_source_text_override(db)
            .to(Some(text.to_string()));
    };
    set(&mut db, "current_env <- function(second) 1\n");
    assert_eq!(real_functions(&db), ["second"]);
    set(&mut db, "other <- function(third) 1\n");
    assert_eq!(real_functions(&db), Vec::<&str>::new());
    set(&mut db, "if (flag) current_env <- function(fourth) 1\n");
    assert_eq!(real_functions(&db), ["fourth"]);
    assert_eq!(value(&db), shipped);
}

#[test]
fn a_workspace_attach_supplies_a_shipped_name() {
    let mut db = TestDb::new();
    let (package, _) = setup_package(&mut db, "rlang", &["current_env"], &[]);
    assert!(!package.is_installed(&db));
    let binding = name(&db, "current_env");
    for possible in [false, true] {
        assert_eq!(
            package
                .attached_binding(&db, binding, possible)
                .declared_by(&db),
            Some(package)
        );
    }
}

#[test]
fn a_workspace_package_supplies_its_shipped_effect() {
    let mut db = TestDb::new();
    let (package, _) = setup_package(&mut db, "shiny", &["reactive"], &[]);
    assert!(!package.is_installed(&db));
    let layers = [ResolutionLayer::Import(ImportLayer::Package(package))];
    let Some(effect) = resolve_effect(&db, &layers, "reactive") else {
        panic!("Expected a settled lookup")
    };
    assert_eq!(effect.layer, Some(&layers[0]));
    assert!(effect.declaration.is_some());
}

#[test]
fn parsed_exports_exclude_an_omitted_binding_operator_during_the_scan() {
    let mut db = TestDb::new();
    let package = install_library(&mut db, &[(
        "S7",
        "export(new_class)\nif (cond) export(`@`)",
        None,
        "",
    )])[0];
    let layers = [ResolutionLayer::Import(ImportLayer::Package(package))];
    let Some(effect) = resolve_effect(&db, &layers, ":=") else {
        panic!("Expected a settled lookup")
    };
    assert_eq!(effect.layer, None);
    assert_eq!(effect.declaration, None);
}

#[test]
fn skipped_directives_cannot_rule_out_an_export() {
    for namespace in [
        "{ export(f) }",
        "x <- export(f)",
        "export(c(a,b))",
        "if (cond) exportMethods(c(a,b))",
    ] {
        let mut db = TestDb::new();
        let package = install_library(&mut db, &[("pkg", namespace, None, "")])[0];
        assert_eq!(package.export_in_list(&db, name(&db, "f")), None);
    }
}

#[test]
fn a_declared_conditional_export_has_a_definite_binding_and_an_own_site() {
    let mut db = TestDb::new();
    let package = install_library(&mut db, &[(
        "rlang",
        "if (cond) export(current_env)",
        Some("current_env <- function(x) x"),
        "",
    )])[0];
    let binding = name(&db, "current_env");
    let visibility = NamespaceVisibility::Exported;
    let resolution = package.namespace_binding(&db, binding, visibility);
    assert_eq!(resolution.binding(), Binding::Definite);
    assert_eq!(resolution.declared_by(&db), Some(package));
    assert_eq!(
        package.resolve(&db, binding, visibility),
        package.source_files(&db)[0].resolve_export(&db, binding)
    );
}

#[test]
fn enumeration_respects_a_negative_list_even_for_an_explicit_export() {
    let mut db = TestDb::new();
    let package = install_library(&mut db, &[(
        "pkg",
        "export(f)",
        Some("f <- function() 1"),
        "",
    )])[0];
    package.set_export_names(&mut db, Some(Vec::new()));
    assert_eq!(
        package
            .names(&db, NamespaceVisibility::Exported)
            .bindings
            .get("f"),
        None
    );
    assert_eq!(
        package
            .names(&db, NamespaceVisibility::Internal)
            .bindings
            .get("f"),
        Some(BindingKind::Function)
    );
}

#[test]
fn a_declaration_does_not_replace_the_real_site_reason() {
    let mut db = TestDb::new();
    let package = install_library(&mut db, &[("rlang", "export(current_env)", None, "")])[0];
    let resolution =
        package.namespace_binding(&db, name(&db, "current_env"), NamespaceVisibility::Exported);
    assert_eq!(resolution.sites(&db).without_site(), [NoSite::Export(
        package
    )]);
}

#[test]
fn a_two_hop_reexport_reads_the_installed_suppliers_files_only_for_sites() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "outer",
            "export(renderText)\nimportFrom(relay, renderText)",
            None,
            "",
        ),
        (
            "relay",
            "export(renderText)\nimportFrom(shiny, renderText)",
            None,
            "",
        ),
        (
            "shiny",
            "export(renderText)",
            Some("renderText <- function(x) x"),
            "",
        ),
    ]);
    let file = packages[2].source_files(&db)[0];
    let binding = name(&db, "renderText");
    reset_lookup_counts();
    let resolution = packages[0].namespace_binding(&db, binding, NamespaceVisibility::Exported);
    let value = resolution.value(&db);
    assert_eq!(
        Some(only_function(&value).file(&db)),
        stub_file(&db, "shiny")
    );
    assert_eq!(db.executions_for("semantic_index", file), 0);
    assert_eq!(lookup_counts().reexport_chains, 0);
    assert_eq!(lookup_counts().reexport_hops, 0);
    assert_eq!(resolution.declared_by(&db), Some(packages[2]));
    assert_eq!(db.executions_for("semantic_index", file), 0);
    let sites = resolution.sites(&db);
    assert_eq!(db.executions_for("semantic_index", file), 1);
    assert_eq!(sites.definitions(), file.resolve_export(&db, binding));
    assert_eq!(sites.without_site(), []);
}

#[test]
fn a_declared_reexport_changes_sites_but_not_value_when_sources_arrive() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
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
    let front = packages[0];
    let donor = packages[1].source_files(&db)[0];
    let Some(stub) = stub_file(&db, "rlang") else {
        panic!("Missing rlang stub")
    };
    let check = |db: &TestDb, sites: &[File], competing: bool| {
        let visibility = NamespaceVisibility::Exported;
        let resolution = front.namespace_binding(db, name(db, "current_env"), visibility);
        assert_eq!(resolution.binding(), Binding::Definite);
        assert_eq!(only_function(&resolution.value(db)).file(db), stub);
        assert_eq!(
            value_and_site_files(db, front, "current_env", visibility),
            [vec![stub], sites.to_vec()]
        );
        assert_eq!(resolution.sites(db).without_site(), []);
        assert_eq!(resolution.sites(db).competing_import(), competing);
    };
    check(&db, &[donor], false);
    assert_eq!(
        front.supplying_route(&db, "current_env", NamespaceVisibility::Exported),
        Some(packages.clone())
    );
    // A successful fetch can also return an empty file list.
    front
        .set_sources_revision(&mut db)
        .to(Some(FileRevision::zero()));
    check(&db, &[donor], false);
    assert_eq!(
        front.supplying_route(&db, "current_env", NamespaceVisibility::Exported),
        Some(packages)
    );
    let file = File::new(
        &db,
        file_path("libs/rlang/R/rlang.R"),
        FileRevision::zero(),
        Some(String::from("if (flag) current_env <- function(x) x")),
        Some(front),
    );
    front.set_source_files(&mut db, vec![file]);
    check(&db, &[file, donor], true);
    file.set_source_text_override(&mut db)
        .to(Some(String::from("current_env <- function(x) x")));
    check(&db, &[file], false);
    assert_eq!(db.executions_of("Package::namespace_value"), 1);
}

#[test]
fn a_declared_reexport_switches_sites_without_reading_either_donor_for_its_value() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "rlang",
            "export(current_env)\nimportFrom(p, current_env)",
            Some("other <- 1"),
            "",
        ),
        (
            "p",
            "export(current_env)",
            Some("current_env <- function(p) p"),
            "",
        ),
        (
            "q",
            "export(current_env)",
            Some("current_env <- function(q) q"),
            "",
        ),
    ]);
    let front = packages[0];
    let visibility = NamespaceVisibility::Exported;
    for (index, donor) in [(1, "p"), (2, "q")] {
        let namespace = Namespace::parse(&format!(
            "export(current_env)\nimportFrom({donor}, current_env)"
        ))
        .unwrap();
        front.set_namespace_override(&mut db).to(Some(namespace));
        let binding = name(&db, "current_env");
        let resolution = front.namespace_binding(&db, binding, visibility);
        assert_eq!(resolution.binding(), Binding::Definite);
        assert_eq!(
            Some(only_function(&resolution.value(&db)).file(&db)),
            stub_file(&db, "rlang")
        );
        assert_eq!(db.executions_of("Package::namespace_value"), 1);
        let file = packages[index].source_files(&db)[0];
        assert_eq!(db.executions_for("semantic_index", file), 0);
        assert_eq!(
            db.executions_for("semantic_index", front.source_files(&db)[0]),
            index - 1
        );
        assert_eq!(
            resolution.sites(&db).definitions(),
            file.resolve_export(&db, binding)
        );
        assert_eq!(db.executions_of("Package::namespace_sites"), index);
    }
}

#[test]
fn a_declared_reexport_cycle_has_no_real_site() {
    for source in [None, Some("if (flag) current_env <- function(x) x")] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            (
                "rlang",
                "export(current_env)\nimportFrom(donor, current_env)",
                None,
                "",
            ),
            (
                "donor",
                "export(current_env)\nimportFrom(rlang, current_env)",
                source,
                "",
            ),
        ]);
        let front = packages[0];
        let binding = name(&db, "current_env");
        recovery::reset();
        let resolution = front.namespace_binding(&db, binding, NamespaceVisibility::Exported);
        assert_eq!(resolution.binding(), Binding::Definite);
        assert_eq!(
            Some(only_function(&resolution.value(&db)).file(&db)),
            stub_file(&db, "rlang")
        );
        assert_eq!(resolution.sites(&db).definitions(), []);
        // R cannot load this ring. Recovery leaves the undeclared peer unbound.
        let peer = packages[1].namespace_binding(&db, binding, NamespaceVisibility::Exported);
        assert_eq!(peer.binding(), Binding::Unresolved);
        assert_eq!(peer.value(&db), PackageValue::default());
        assert_eq!(peer.sites(&db).as_ref(), &PackageSites::default());
        assert_fired(&[
            "Package::resolve(donor, current_env, Exported)",
            "Package::resolve(rlang, current_env, Exported)",
        ]);
        assert_eq!(resolution.sites(&db).without_site(), [NoSite::Required(
            front
        )]);
    }
}

#[test]
fn a_declared_reexport_with_a_missing_or_non_exporting_donor() {
    for present in [false, true] {
        let mut db = TestDb::new();
        let specs = [
            (
                "rlang",
                "export(current_env)\nimportFrom(donor, current_env)",
                None,
                "",
            ),
            (
                "donor",
                "export(other)",
                Some("current_env <- function(x) x"),
                "",
            ),
        ];
        let packages = install_library(&mut db, if present { &specs } else { &specs[..1] });
        let resolution = packages[0].namespace_binding(
            &db,
            name(&db, "current_env"),
            NamespaceVisibility::Exported,
        );
        assert_eq!(resolution.binding(), Binding::Definite);
        assert_eq!(resolution.declared_by(&db), Some(packages[0]));
        assert_eq!(
            Some(only_function(&resolution.value(&db)).file(&db)),
            stub_file(&db, "rlang")
        );
        let sites = resolution.sites(&db);
        let reason = if present {
            NoSite::Required(packages[1])
        } else {
            NoSite::Missing(name(&db, "donor"))
        };
        assert_eq!(sites.definitions(), []);
        assert_eq!(sites.without_site(), [reason]);
    }
}

#[test]
fn a_conditional_wrapper_adds_its_write_to_the_declared_donor_value() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "wrapper",
            "export(current_env)\nimportFrom(rlang, current_env)",
            Some("if (flag) current_env <- function(w) w"),
            "",
        ),
        (
            "rlang",
            "export(current_env)",
            Some("current_env <- function(x) x"),
            "",
        ),
    ]);
    let wrapper = packages[0].source_files(&db)[0];
    let donor = packages[1].source_files(&db)[0];
    let Some(stub) = stub_file(&db, "rlang") else {
        panic!("Missing rlang stub")
    };
    let binding = name(&db, "current_env");
    let resolution = packages[0].namespace_binding(&db, binding, NamespaceVisibility::Exported);
    assert_eq!(resolution.declared_by(&db), None);
    let value = resolution.value(&db);
    assert!(!value.has_unknown());
    assert_eq!(
        value
            .functions()
            .iter()
            .map(|function| function.file(&db))
            .collect::<Vec<_>>(),
        [wrapper, stub]
    );
    assert_eq!(db.executions_for("semantic_index", donor), 0);
    let sites = resolution.sites(&db);
    assert!(sites.competing_import());
    assert_eq!(
        sites
            .definitions()
            .iter()
            .map(|site| site.file(&db))
            .collect::<Vec<_>>(),
        [wrapper, donor]
    );
}

#[test]
fn a_declared_export_reads_package_files_only_for_sites() {
    for (namespace, listed) in [
        ("export(current_env)", false),
        ("exportPattern('.')", true),
        ("exportPattern('.')", false),
        ("export(current_env)\nimportFrom(donor, current_env)", false),
    ] {
        let mut db = TestDb::new();
        let package = install_library(&mut db, &[(
            "rlang",
            namespace,
            Some("current_env <- function(x) x"),
            "",
        )])[0];
        if listed {
            package.set_export_names(&mut db, Some(vec![String::from("current_env")]));
        }
        let file = package.source_files(&db)[0];
        let binding = name(&db, "current_env");
        let resolution = package.namespace_binding(&db, binding, NamespaceVisibility::Exported);
        assert_eq!(resolution.binding(), Binding::Definite);
        assert_eq!(db.executions_of("File::resolve_export"), 0);
        assert_eq!(resolution.declared_by(&db), Some(package));
        let value = resolution.value(&db);
        assert_eq!(
            Some(only_function(&value).file(&db)),
            stub_file(&db, "rlang")
        );
        assert_eq!(db.executions_for("semantic_index", file), 0);
        assert_eq!(db.executions_of("Package::namespace_sites"), 0);
        assert_eq!(db.executions_of("Package::namespace_decision"), 0);
        let sites = resolution.sites(&db);
        assert_eq!(sites.definitions(), file.resolve_export(&db, binding));
        assert_eq!(sites.without_site(), []);
        assert_eq!(db.executions_of("Package::namespace_decision"), 1);
        assert_eq!(db.executions_of("Package::namespace_value"), 1);
        assert_eq!(db.executions_of("Package::namespace_sites"), 1);
    }
}

#[test]
fn only_an_explicit_export_can_forward_a_declaration() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pat", "exportPattern('^c$')\nimportFrom(base, c)", None, ""),
        ("relay", "export(c)\nimportFrom(base, c)", None, ""),
        ("outer", "export(c)\nimportFrom(relay, c)", None, ""),
        ("shiny", "export(reactive)", None, ""),
    ]);
    let exported = NamespaceVisibility::Exported;
    let internal = NamespaceVisibility::Internal;
    let key = name(&db, "c");
    assert_eq!(
        packages[0].declared_binding(&db, key, exported),
        DeclaredBinding::Absent
    );
    for (relay, direct) in [(packages[1], true), (packages[2], false)] {
        assert_eq!(
            relay.declared_binding(&db, key, exported),
            DeclaredBinding::Relay(Some(DeclaredDonor {
                package: name(&db, "base"),
                direct
            }))
        );
        assert_eq!(
            relay.declared_binding(&db, key, internal),
            DeclaredBinding::Absent
        );
    }
    packages[0].set_export_names(&mut db, Some(vec!["c".to_string()]));
    assert_eq!(
        packages[0].declared_binding(&db, name(&db, "c"), exported),
        DeclaredBinding::Export
    );
    packages[3].set_export_names(&mut db, Some(vec![]));
    let key = name(&db, "reactive");
    assert_eq!(
        packages[3].declared_binding(&db, key, exported),
        DeclaredBinding::Absent
    );
    assert_eq!(
        packages[3].declared_binding(&db, key, internal),
        DeclaredBinding::Shipped
    );
    assert_eq!(db.executions_of("File::semantic_index"), 0);
}

#[test]
fn a_negative_list_excludes_even_an_explicit_export_but_not_internal_access() {
    for namespace in ["exportPattern('.')", "export(current_env)"] {
        let mut db = TestDb::new();
        let package = install_library(&mut db, &[("rlang", namespace, None, "")])[0];
        package.set_export_names(&mut db, Some(Vec::new()));
        let binding = name(&db, "current_env");
        let export = package.namespace_binding(&db, binding, NamespaceVisibility::Exported);
        assert_eq!(export.binding(), Binding::Unresolved);
        assert_eq!(export.value(&db), PackageValue::default());
        assert_eq!(export.sites(&db).as_ref(), &PackageSites::default());
        assert_eq!(
            package.attached_binding(&db, binding, true).binding(),
            Binding::Unresolved
        );
        let internal = package.namespace_binding(&db, binding, NamespaceVisibility::Internal);
        let function = only_function(&internal.value(&db));
        assert_eq!(Some(function.file(&db)), stub_file(&db, "rlang"));
        assert_eq!(internal.sites(&db).without_site(), [NoSite::Required(
            package
        )]);
    }
}

#[test]
fn undeclared_functions_keep_all_source_candidates() {
    let mut db = TestDb::new();
    let (package, files) = setup_package(&mut db, "shiny", &["f", "missing"], &[
        ("workspace/shiny/R/a.R", "f <- function(a) a"),
        ("workspace/shiny/R/b.R", "f <- function(b) b"),
    ]);
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(value_and_site_files(&db, package, "f", visibility), [
        files.clone(),
        files
    ]);
    assert_eq!(value_and_site_files(&db, package, "missing", visibility), [
        vec![],
        vec![]
    ]);
}

#[test]
fn primitive_stubs_are_sites_and_follow_shipped_declarations_for_values() {
    let mut db = TestDb::new();
    let (base, files) = installed_base(&mut db, &[(
        "workspace/base/R/sum.R",
        "source('primitives.R')\nsum <- function(x) x",
    )]);
    base.set_source_files(&mut db, vec![]);
    let text = "sum <- function(..., na.rm = FALSE) NULL\nc <- function(...) NULL";
    let primitives = File::new(
        &db,
        file_path("workspace/base/R/primitives.R"),
        FileRevision::zero(),
        Some(text.to_string()),
        Some(base),
    );
    base.set_generated_files(&mut db, vec![primitives]);
    let sum = name(&db, "sum");
    let visibility = NamespaceVisibility::Exported;
    let value = base.namespace_binding(&db, sum, visibility).value(&db);
    let function = only_function(&value);
    assert_eq!(function.file(&db), primitives);
    assert_eq!(function.signature(&db).dots(), Some(0));
    let id = function.as_id();
    assert_eq!(
        base.resolve(&db, sum, visibility),
        primitives.resolve_export(&db, sum)
    );

    base.set_source_files(&mut db, files.clone());
    let sum = name(&db, "sum");
    let value = base.namespace_binding(&db, sum, visibility).value(&db);
    assert_eq!(only_function(&value).as_id(), id);
    assert_eq!(
        base.resolve(&db, sum, visibility),
        [
            files[0].resolve_export(&db, sum),
            primitives.resolve_export(&db, sum)
        ]
        .concat()
    );
    let combine = name(&db, "c");
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    assert_eq!(
        files[0].resolve_export(&db, combine),
        primitives.resolve_export(&db, combine)
    );
    assert_eq!(value_and_site_files(&db, base, "c", visibility), [
        vec![stub],
        vec![primitives, primitives]
    ]);
}

fn value_and_site_files(
    db: &TestDb,
    package: Package,
    binding: &str,
    visibility: NamespaceVisibility,
) -> [Vec<File>; 2] {
    let binding = name(db, binding);
    let resolution = package.namespace_binding(db, binding, visibility);
    [
        resolution
            .value(db)
            .functions()
            .iter()
            .map(|function| function.file(db))
            .collect(),
        package
            .resolve(db, binding, visibility)
            .iter()
            .map(|definition| definition.file(db))
            .collect(),
    ]
}

#[salsa::tracked(returns(copy))]
fn candidate_count(db: &dyn Db, package: Package) -> usize {
    package
        .namespace_binding(db, Name::new(db, "f"), NamespaceVisibility::Exported)
        .value(db)
        .functions()
        .len()
}

#[salsa::tracked(returns(copy))]
fn site_count(db: &dyn Db, package: Package) -> usize {
    package
        .resolve(db, Name::new(db, "f"), NamespaceVisibility::Exported)
        .len()
}

#[salsa::tracked(returns(copy))]
fn imported_count(db: &dyn Db, relay: Package) -> usize {
    let resolution = relay.named_import(db, Name::new(db, "f"));
    resolution.value(db).functions().len()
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
        assert_eq!(candidate_count(&db, relay), 0);
    }
    donor.set_export_names(&mut db, Some(vec![String::from("other")]));
    assert_eq!(imported_count(&db, relay), 0);
    assert_eq!(candidate_count(&db, relay), 0);
    assert_eq!(db.executions_of("imported_count"), 1);
    // The donor runs for all three revisions, the relay only for the first.
    assert_eq!(db.executions_of("Package::namespace_decision"), 4);
}

#[test]
fn unrelated_package_files_do_not_invalidate_value_or_site_readers() {
    let mut db = TestDb::new();
    let (package, _) = setup_package(&mut db, "pkg", &["f"], &[(
        "workspace/pkg/R/a.R",
        "f <- function(x) x",
    )]);
    assert_eq!(candidate_count(&db, package), 1);
    assert_eq!(site_count(&db, package), 1);
    let other = File::new(
        &db,
        file_path("workspace/pkg/R/b.R"),
        FileRevision::zero(),
        Some("x <- 1".to_string()),
        Some(package),
    );
    package.add_source_file(&mut db, other);
    assert_eq!(candidate_count(&db, package), 1);
    assert_eq!(site_count(&db, package), 1);
    assert_eq!(db.executions_of("Package::namespace_decision"), 2);
    assert_eq!(db.executions_of("candidate_count"), 1);
    assert_eq!(db.executions_of("site_count"), 1);
}

#[test]
fn mixed_candidates_are_all_preserved() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "pkg", &["f"], &[
        ("workspace/pkg/R/a.R", "f <- function(x) x"),
        ("workspace/pkg/R/b.R", "f <- g"),
    ]);
    let value = pkg
        .namespace_binding(&db, name(&db, "f"), NamespaceVisibility::Exported)
        .value(&db);
    assert!(value.has_unknown());
    assert_eq!(
        value_and_site_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![files[0]], files]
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
    assert_eq!(value_and_site_files(&db, base, "f", visibility), [
        vec![generated, files[0]],
        vec![files[0], generated]
    ]);
    let all = base.resolve(&db, name(&db, "f"), visibility);
    assert_eq!(all.iter().map(|def| def.file(&db)).collect::<Vec<_>>(), [
        files[0], generated
    ]);
}

#[test]
fn a_generated_nonliteral_shadows_the_source_value() {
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
        value_and_site_files(&db, base, "[", NamespaceVisibility::Exported),
        [vec![], vec![files[0], generated]]
    );
    let value = base
        .namespace_binding(&db, name(&db, "["), NamespaceVisibility::Exported)
        .value(&db);
    assert_eq!(value.functions(), []);
    assert!(value.has_unknown());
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
    let (base, files) = installed_base(&mut db, &[("workspace/base/R/a.R", "f <- function(x) x")]);
    let Some(stub) = stub_file(&db, "base") else {
        panic!("Missing base stub")
    };
    stub.set_source_text_override(&mut db).to(Some(format!(
        "f <- function(x) {{ declare(oak({{ Returns(Never) }})) }}\n{extra}"
    )));
    assert!(stub_declarations(&db, stub).declaration("f").is_some());
    base.set_source_files(&mut db, vec![]);
    for sources in [vec![], files] {
        base.set_source_files(&mut db, sources.clone());
        let visibility = NamespaceVisibility::Exported;
        let value = base
            .namespace_binding(&db, name(&db, "f"), visibility)
            .value(&db);
        let definitions = stub.resolve_export(&db, name(&db, "f"));
        assert_eq!(
            definitions
                .iter()
                .map(|definition| definition.function(&db).is_some())
                .collect::<Vec<_>>(),
            literals
        );
        let functions = definitions
            .iter()
            .filter_map(|definition| definition.function(&db))
            .collect::<Vec<_>>();
        assert_eq!(value.functions(), functions);
        assert_eq!(value.has_unknown(), literals.contains(&false));
        assert_eq!(value_and_site_files(&db, base, "f", visibility), [
            vec![stub; functions.len()],
            sources
        ]);
    }
}

#[test]
fn a_conditional_site_does_not_hide_an_alternative_without_a_site() {
    let mut db = TestDb::new();
    let (wrapper, files) = new_package(&mut db, "wrapper", &["f"], &[("f", "absent")], &[(
        "workspace/wrapper/R/f.R",
        "if (flag) f <- function() 1",
    )]);
    let (donor, _) = new_package(&mut db, "donor", &[], &[], &[]);
    let root = workspace_root(&db, "workspace");
    root.set_packages(&mut db).to(vec![wrapper, donor]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let missing = conditional_sites(&db, wrapper, files[0]);
    assert!(missing.competing_import());
    assert_eq!(missing.without_site(), [NoSite::Missing(name(
        &db, "absent"
    ))]);
    let Ok(import) = Namespace::parse("export(f)\nimportFrom(donor, f)") else {
        panic!("Invalid import")
    };
    wrapper.set_namespace_override(&mut db).to(Some(import));
    assert_eq!(conditional_sites(&db, wrapper, files[0]).without_site(), [
        NoSite::Required(donor)
    ]);
    let Ok(export) = Namespace::parse("export(f)") else {
        panic!("Invalid export")
    };
    donor
        .set_namespace_override(&mut db)
        .to(Some(export.clone()));
    assert_eq!(conditional_sites(&db, wrapper, files[0]).without_site(), [
        NoSite::Export(donor)
    ]);
    wrapper.set_namespace_override(&mut db).to(Some(export));
    let fallback = conditional_sites(&db, wrapper, files[0]);
    assert!(!fallback.competing_import());
    assert_eq!(fallback.without_site(), [NoSite::NamespaceFallback(
        wrapper
    )]);
    wrapper.set_lazy_data(&mut db, vec![String::from("f")]);
    let data = wrapper
        .attached_binding(&db, name(&db, "f"), false)
        .sites(&db);
    assert_eq!(data.definitions(), []);
    assert_eq!(data.without_site(), [NoSite::LazyData(wrapper)]);
}

fn conditional_sites(db: &TestDb, wrapper: Package, file: File) -> PackageSites<'_> {
    let visibility = NamespaceVisibility::Exported;

    let binding = name(db, "f");
    let resolution = wrapper.namespace_binding(db, binding, visibility);
    assert_eq!(resolution.binding(), Binding::Definite);
    assert!(resolution.value(db).has_unknown());
    let sites = resolution.sites(db);
    assert_eq!(sites.definitions(), file.resolve_export(db, binding));
    sites.into_owned()
}

#[test]
fn an_unfetched_pattern_does_not_erase_a_conditional_export() {
    let mut db = TestDb::new();
    let (package, _) = setup_package(&mut db, "pkg", &[], &[]);
    let Ok(namespace) = Namespace::parse("exportPattern('.')\nif (unix) export(f)") else {
        panic!("Invalid namespace")
    };
    package.set_namespace_override(&mut db).to(Some(namespace));
    let resolution = package.attached_binding(&db, name(&db, "f"), false);
    assert_eq!(
        resolution.binding(),
        Binding::Incomplete(Missing::ExportNames)
    );
    assert_eq!(resolution.sites(&db).without_site(), [NoSite::Export(
        package
    )]);
    assert_eq!(db.executions_of("Package::namespace_sites"), 0);
    assert!(resolution.value(&db).has_unknown());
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
    assert!(package.resolve(&db, binding, exported).is_empty());
    let (donor, resolution) =
        files[0].resolve_qualified_name(&db, name(&db, "pkg"), binding, exported);
    assert_eq!(donor, Some(package));
    let definitions = files[0].resolve_export(&db, binding);
    let value = resolution.value(&db);
    assert_eq!(only_function(&value), function_at_site(&db, &definitions));
    assert_eq!(resolution.sites(&db).definitions(), definitions);
    assert_eq!(resolution.sites(&db).without_site(), []);
}

#[test]
fn values_and_sites_honor_visibility() {
    let mut db = TestDb::new();
    let (pkg, files) = setup_package(&mut db, "shiny", &[], &[(
        "workspace/shiny/R/a.R",
        "f <- function(x) x",
    )]);
    assert_eq!(
        value_and_site_files(&db, pkg, "f", NamespaceVisibility::Internal),
        [files.clone(), files]
    );
    assert_eq!(
        value_and_site_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![], vec![]]
    );
    assert_eq!(
        value_and_site_files(&db, pkg, "renderText", NamespaceVisibility::Exported),
        [vec![], vec![]]
    );
}

#[test]
fn a_missing_base_reexport_supplies_a_value_but_no_site() {
    let mut db = TestDb::new();
    let (relay, _) = new_package(&mut db, "relay", &["stop"], &[("stop", "base")], &[]);
    let stop = name(&db, "stop");
    let visibility = NamespaceVisibility::Exported;
    let value = relay.namespace_binding(&db, stop, visibility).value(&db);
    assert_eq!(
        Some(only_function(&value).file(&db)),
        stub_file(&db, "base")
    );
    assert!(relay.resolve(&db, stop, visibility).is_empty());
}

#[test]
fn a_missing_donor_supplies_a_declared_value_behind_conditional_writes() {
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
    assert_eq!(
        value_and_site_files(&db, relay, "current_env", visibility),
        [vec![files[0], files[1], stub], files.clone(),]
    );
    files[1]
        .set_source_text_override(&mut db)
        .to(Some(String::from("current_env <- function(y) y")));
    assert_eq!(
        value_and_site_files(&db, relay, "current_env", visibility),
        [files.clone(), files]
    );
}

#[test]
fn values_and_sites_follow_reexports_to_the_workspace_supplier() {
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
    // The value is the shipped declaration's and the site is the workspace
    // package's own definition.
    let Some(stub) = stub_file(&db, "shiny") else {
        panic!("Missing shiny stub")
    };
    assert_eq!(
        value_and_site_files(&db, pkg, "renderText", NamespaceVisibility::Exported),
        [vec![stub], files]
    );
    assert_eq!(
        value_and_site_files(&db, pkg, "renderText", NamespaceVisibility::Internal),
        [vec![], vec![]]
    );
}

#[test]
fn generated_binding_cuts_off_a_shadowed_import() {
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
    assert_eq!(value_and_site_files(&db, relay, "f", visibility), [
        vec![generated],
        vec![generated]
    ]);
    generated
        .set_source_text_override(&mut db)
        .to(Some(String::from("if (flag) f <- function(y) y")));
    assert_eq!(value_and_site_files(&db, relay, "f", visibility), [
        vec![generated, files[0]],
        vec![generated, files[0]]
    ]);
}

#[test]
fn forwarded_bindings_appear_only_once_in_values() {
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
        value_and_site_files(&db, pkg, "f", NamespaceVisibility::Exported),
        [vec![files[0]], vec![files[0], files[0]]]
    );
}

#[test]
fn navigation_includes_generated_definitions_forwarded_from_another_package() {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "workspace");
    let (base, _) = installed_base(&mut db, &[]);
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
    root.set_packages(&mut db).to(vec![pkg]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let sum = name(&db, "sum");
    let visibility = NamespaceVisibility::Exported;
    assert_eq!(
        pkg.resolve(&db, sum, visibility),
        generated.resolve_export(&db, sum)
    );
    assert_eq!(value_and_site_files(&db, pkg, "sum", visibility), [
        vec![generated],
        vec![generated]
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
        value_and_site_files(&db, pkg, "f", NamespaceVisibility::Exported),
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

    for package in [a, b] {
        assert_eq!(
            package
                .namespace_binding(&db, name(&db, "foo"), NamespaceVisibility::Exported)
                .binding(),
            Binding::Unresolved
        );
    }
    assert_eq!(
        value_and_site_files(&db, a, "foo", NamespaceVisibility::Exported),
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
