use biome_rowan::TextSize;
use oak_index_vec::Idx;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::ScopeId;
use oak_semantic::UseId;
use salsa::Setter;

use crate::test_path::file_path;
use crate::testing::install_library as install_described_library;
use crate::tests::test_db::library_root;
use crate::tests::test_db::make_package;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::Coverage;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::Root;
use crate::Segment;
use crate::StepSource;
use crate::Supplier;
use crate::SupplierEvidence;
use crate::SupplierPath;
use crate::SupplierPaths;
use crate::SupplierReport;
use crate::ValueStep;
use crate::ValueVisit;

/// A package's name, `NAMESPACE` text, and optional source for its single
/// `R/` file. `None` models a package without fetched sources.
type PackageSpec<'a> = (&'a str, &'a str, Option<&'a str>);

fn cursor(source: &str) -> (String, TextSize) {
    let offset = source.find('|').unwrap();
    (source.replacen('|', "", 1), TextSize::from(offset as u32))
}

fn make_file(db: &TestDb, path: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(path),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

fn make_spec_package(db: &mut TestDb, (name, namespace, source): PackageSpec) -> Package {
    let namespace = Namespace::parse(namespace).unwrap();
    let path = format!("ws/{name}/R/{name}.R");
    let files: Vec<(&str, &str)> = source
        .map(|text| (path.as_str(), text))
        .into_iter()
        .collect();
    make_package(db, name, namespace, &files).0
}

/// Install library packages, one root each, replacing the library roots.
fn install_library(db: &mut TestDb, packages: &[PackageSpec]) -> Vec<Package> {
    let mut roots = Vec::new();
    let mut installed = Vec::new();
    for &spec in packages {
        let package = make_spec_package(db, spec);
        let root = library_root(db, &format!("libs/{}", spec.0));
        root.set_packages(db).to(vec![package]);
        roots.push(root);
        installed.push(package);
    }
    set_library_roots(db, roots);
    installed
}

/// Register a workspace root `w` with these scripts, replacing the workspace
/// roots. Returns the root and the scripts in order.
fn workspace_scripts(db: &mut TestDb, scripts: &[(&str, &str)]) -> (Root, Vec<File>) {
    let root = workspace_root(db, "w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| make_file(db, path, contents))
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    (root, files)
}

/// A standalone script `w/main.R` and the offset of its `|` marker.
fn script(db: &mut TestDb, source: &str) -> (File, TextSize) {
    let (text, offset) = cursor(source);
    let (_, files) = workspace_scripts(db, &[("w/main.R", &text)]);
    (files[0], offset)
}

fn script_suppliers(db: &mut TestDb, source: &str) -> Vec<String> {
    let (file, offset) = script(db, source);
    let report = file.suppliers_at(db, offset).unwrap();
    own_alternative(db, &report)
}

/// Describe each supplier by its kind and route, package, or file.
/// A trailing `?` marks evidence that is not definite.
fn describe(db: &TestDb, suppliers: &[Supplier]) -> Vec<String> {
    let package_name = |package: &Package| package.name(db).clone();
    let route = |route: &[Package]| route.iter().map(package_name).collect::<Vec<_>>().join(">");
    suppliers
        .iter()
        .map(|supplier| {
            let line = match &supplier.evidence {
                SupplierEvidence::UnidentifiedEnvironment => String::from("environment gap"),
                SupplierEvidence::Definitions {
                    definitions,
                    route: path,
                } if path.is_empty() => {
                    let file = definitions[0].file(db).path(db).file_name().unwrap();
                    format!("definitions {file}")
                },
                SupplierEvidence::Definitions { route: path, .. } => {
                    format!("definitions {}", route(path))
                },
                SupplierEvidence::MixedReexport { .. } => String::from("mixed re-export"),
                SupplierEvidence::Exported { route: path } => {
                    format!("export {}", route(path))
                },
                SupplierEvidence::LazyData { package, .. } => {
                    format!("lazy {}", package_name(package))
                },
                SupplierEvidence::PatternExport { package } => {
                    format!("pattern {}", package_name(package))
                },
                SupplierEvidence::ConditionalExport { package } => {
                    format!("conditional {}", package_name(package))
                },
                SupplierEvidence::UnknownPackage { name } => format!("unknown {name}"),
                SupplierEvidence::Unindexed { package: None } => String::from("unindexed base"),
                SupplierEvidence::Unindexed {
                    package: Some(package),
                } => {
                    format!("unindexed {}", package_name(package))
                },
            };
            match supplier.definite {
                true => line,
                false => format!("{line}?"),
            }
        })
        .collect()
}

fn own_alternative(db: &TestDb, report: &SupplierReport) -> Vec<String> {
    let own = &report.paths[0];
    assert_eq!(own.sourcing_file, None);
    describe(db, &own.suppliers)
}

fn sourcing_alternative(db: &TestDb, report: &SupplierReport, sourcing_file: File) -> Vec<String> {
    let path = report
        .paths
        .iter()
        .find(|path| path.sourcing_file == Some(sourcing_file))
        .unwrap();
    describe(db, &path.suppliers)
}

fn call_suppliers(db: &TestDb, report: &SupplierReport, file: File) -> Vec<Vec<String>> {
    report
        .paths
        .iter()
        .filter(|path| path.sourcing_file == Some(file))
        .map(|path| describe(db, &path.suppliers))
        .collect()
}

/// The report lists both bindings because `p <- 1` definitely binds `p`
/// but `p()` skips it and reaches the outer function.
#[test]
fn test_a_write_the_scan_skipped_does_not_end_the_path() {
    let mut db = TestDb::new();
    let (file, offset) = script(
        &mut db,
        "p <- function() 1\nh <- function() { p <- 1; |p() }\n",
    );
    let report = file.suppliers_at(&db, offset).unwrap();
    assert_eq!(report.paths.len(), 1);
    let suppliers = &report.paths[0].suppliers;
    assert_eq!(own_alternative(&db, &report), vec![
        "definitions main.R?",
        "definitions main.R"
    ]);
    let ends: Vec<bool> = suppliers.iter().map(Supplier::ends_path).collect();
    assert_eq!(ends, vec![false, true]);
}

const FILTER_SOURCE: &str = "filter <- function(x) x\n";

#[test]
fn test_attached_export_without_sources_stops_the_walk() {
    // dplyr's explicit export hides `stats::filter()` although it has no
    // definition.
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("dplyr", "export(filter)\n", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let (file, offset) = script(&mut db, "library(dplyr)\n|filter\n");
    let report = file.suppliers_at(&db, offset).unwrap();
    assert_eq!(report.paths.len(), 1);
    assert_eq!(own_alternative(&db, &report), vec!["export dplyr"]);
    assert_eq!(report.packages, vec![packages[0]]);
}

#[test]
fn test_attached_export_with_sources_reports_its_definitions() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("dplyr", "export(filter)\n", Some(FILTER_SOURCE)),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let suppliers = script_suppliers(&mut db, "library(dplyr)\n|filter\n");
    assert_eq!(suppliers, vec!["definitions dplyr"]);
}

#[test]
fn test_pattern_package_without_sources_is_a_possible_binding() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["pattern pat", "definitions stats"]);
}

/// A value lookup doesn't stop at a pattern export, since `pat` may not
/// export the name.
#[test]
fn test_pattern_package_without_sources_is_not_a_definite_binding() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let (file, offset) = script(&mut db, "library(pat)\n|filter\n");
    let (scope, use_id) = expression_at(&db, file, offset).unwrap();
    let mut steps = PackageSteps::default();
    file.use_lookup(&db, scope, use_id).walk_values(&mut steps);
    assert_eq!(steps.definite, vec![false, true]);
}

/// A value attach has already checked its dataset index, so it needs
/// the same export evidence as a bulk import.
#[test]
fn a_value_attach_and_a_bulk_import_share_the_export_evidence() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("pkg", "export(other)", None)]);
    let (file, offset) = script(&mut db, "library(pkg)\n|mystery");
    let Some((scope, use_id)) = expression_at(&db, file, offset) else {
        panic!("Missing use")
    };
    file.use_lookup(&db, scope, use_id)
        .walk_values(&mut PackageSteps::default());
    assert_eq!(db.executions_of("export_evidence"), 1);
    assert_eq!(db.executions_of("lazy_data_contains"), 1);
    let (text, offset) = cursor("g <- function() |mystery");
    let Ok(namespace) = Namespace::parse("import(pkg)") else {
        panic!("Invalid namespace")
    };
    let (package, files) = make_package(&mut db, "mypkg", namespace, &[("ws/mypkg/R/g.R", &text)]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    let Some(report) = files[0].suppliers_at(&db, offset) else {
        panic!("Missing report")
    };
    assert_eq!(own_alternative(&db, &report), ["unindexed base?"]);
    assert_eq!(db.executions_of("export_evidence"), 1);
    assert_eq!(db.executions_of("lazy_data_contains"), 1);
}

/// After a possible local write, values can still reach the base stub.
/// Goto offers only the local definition.
#[test]
fn test_value_lookup_uses_the_base_stub_without_a_library() {
    let mut db = TestDb::new();
    let (file, offset) = script(&mut db, "if (flag) stop <- 1; |stop");
    let Some((scope, use_id)) = expression_at(&db, file, offset) else {
        panic!("Missing use")
    };
    let mut steps = PackageSteps::default();
    file.use_lookup(&db, scope, use_id).walk_values(&mut steps);
    assert_eq!(steps.definite, vec![true]);
    let [definition] = file.resolve_at(&db, offset)[..] else {
        panic!("Expected only the local binding")
    };
    assert_eq!(definition.file(&db), file);
}

#[test]
fn lookup_word_stubs_are_definite_without_a_base_library() {
    let mut db = TestDb::new();
    for name in [
        "do.call",
        "match.fun",
        "lapply",
        "sapply",
        "vapply",
        "mapply",
        ".mapply",
        "apply",
        "outer",
        "kronecker",
        "tapply",
        "sweep",
        "eapply",
        "Map",
        "Reduce",
        "Filter",
        "Find",
        "Position",
        "Negate",
        "Vectorize",
        ".S3method",
        "get",
        "get0",
    ] {
        let (file, offset) = script(&mut db, &format!("|{name}"));
        let Some((scope, use_id)) = expression_at(&db, file, offset) else {
            panic!("Missing use of `{name}`")
        };
        let mut steps = PackageSteps::default();
        file.use_lookup(&db, scope, use_id).walk_values(&mut steps);
        assert_eq!(steps.definite, [true]);
    }
}

/// Whether each package step of a value walk that binds the name is
/// definite, in lookup order.
#[derive(Default)]
struct PackageSteps {
    definite: Vec<bool>,
}

impl<'db> ValueVisit<'db> for PackageSteps {
    fn step(&mut self, step: ValueStep<'db>) {
        if matches!(step.source, StepSource::Package(_)) && step.coverage.is_some() {
            self.definite
                .push(step.coverage == Some(Coverage::Definite));
        }
    }

    fn path(&mut self, _sourcing_file: Option<File>) {}

    fn gap(&mut self, _segment: Segment) {}
}

#[test]
fn test_conditional_export_is_possible_until_export_names_are_known() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("cond", "if (unix) export(filter)\n", Some(FILTER_SOURCE)),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let source = "library(cond)\n|filter\n";
    let suppliers = script_suppliers(&mut db, source);
    assert_eq!(suppliers, vec!["definitions cond?", "definitions stats"]);

    packages[0].set_export_names(&mut db, Some(Vec::new()));
    let suppliers = script_suppliers(&mut db, source);
    assert_eq!(suppliers, vec!["definitions stats"]);
}

#[test]
fn test_conditional_export_without_sources_is_possible_evidence() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("cond", "if (unix) export(filter)\n", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let suppliers = script_suppliers(&mut db, "library(cond)\n|filter\n");
    assert_eq!(suppliers, vec!["conditional cond?", "definitions stats"]);
}

#[test]
fn test_pattern_package_with_sources_reports_its_definitions() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", Some(FILTER_SOURCE)),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["definitions pat"]);

    // Once sources are available, a pattern match alone is not evidence of
    // a binding.
    let suppliers = script_suppliers(&mut db, "library(pat)\n|other\n");
    assert_eq!(suppliers, ["unindexed base?"]);
}

fn known_names(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| name.to_string()).collect())
}

#[test]
fn test_pattern_package_with_known_names_supplies_only_listed_names() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    let pat = packages[0];

    // An unlisted name isn't exported, so the walk continues past `pat`.
    pat.set_export_names(&mut db, known_names(&["mutate"]));
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["definitions stats"]);

    pat.set_export_names(&mut db, known_names(&["filter"]));
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["export pat"]);

    // Unknown names, as after a failed read, make `pat` a possible binding.
    pat.set_export_names(&mut db, None);
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["pattern pat", "definitions stats"]);
}

#[test]
fn test_pattern_package_with_known_names_and_sources() {
    // Known names decide the export, sources supply the definitions.
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", Some(FILTER_SOURCE)),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    packages[0].set_export_names(&mut db, known_names(&["filter", "other"]));

    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["definitions pat"]);
    // A listed name without a definition was created at load time.
    let suppliers = script_suppliers(&mut db, "library(pat)\n|other\n");
    assert_eq!(suppliers, vec!["export pat"]);

    packages[0].set_export_names(&mut db, known_names(&["other"]));
    let suppliers = script_suppliers(&mut db, "library(pat)\n|filter\n");
    assert_eq!(suppliers, vec!["definitions stats"]);
}

#[test]
fn test_listed_name_does_not_follow_imports() {
    // Like a pattern export, a known export name is the namespace's own
    // binding, whereas `export()` re-exports the import.
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        (
            "pat",
            "exportPattern(\"^[a-z]\")\nimportFrom(donor, f)\n",
            None,
        ),
        ("donor", "export(f)\n", Some("f <- function() 1\n")),
    ]);
    packages[0].set_export_names(&mut db, known_names(&["f"]));
    let suppliers = script_suppliers(&mut db, "library(pat)\n|f\n");
    assert_eq!(suppliers, vec!["export pat"]);
}

#[test]
fn test_import_from_unknown_package_is_an_unknown_supplier() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("base", "", Some("f <- function() 1\n"))]);
    let (text, offset) = cursor("g <- function() |f()\n");
    let namespace = Namespace::parse("importFrom(missing, f)\n").unwrap();
    let (package, files) = make_package(&mut db, "mypkg", namespace, &[("ws/mypkg/R/g.R", &text)]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let report = files[0].suppliers_at(&db, offset).unwrap();
    assert_eq!(own_alternative(&db, &report), vec!["unknown missing"]);
    // The import names the supplier although `missing` is not installed.
    assert_eq!(report.supplying_package(&db), Some("missing"));
    // The import binds `f`, so goto stops there instead of reaching `base`.
    assert_eq!(files[0].resolve_at(&db, offset), Vec::new());
}

#[test]
fn test_reexport_from_unknown_package_is_an_unknown_supplier() {
    // `reexport_chain()` stops at the unknown hop, so the route alone would
    // look like an explicit export of `wrapper`.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrapper", "export(f)\nimportFrom(missing, f)\n", None),
        ("stats", "export(f)\n", Some("f <- function() 1\n")),
    ]);
    let suppliers = script_suppliers(&mut db, "library(wrapper)\n|f\n");
    assert_eq!(suppliers, vec!["unknown missing"]);
}

#[test]
fn test_import_from_pattern_package_is_an_explicit_export() {
    // The import binds `f` from `pat`, which R only allows when `pat`
    // exports it, so `pat` is a definite supplier even without sources.
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("pat", "exportPattern(\"^[a-z]\")\n", None),
        ("base", "", Some("f <- function() 1\n")),
    ]);
    let (text, offset) = cursor("g <- function() |f()\n");
    let namespace = Namespace::parse("importFrom(pat, f)\n").unwrap();
    let (package, files) = make_package(&mut db, "mypkg", namespace, &[("ws/mypkg/R/g.R", &text)]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let report = files[0].suppliers_at(&db, offset).unwrap();
    assert_eq!(own_alternative(&db, &report), vec!["export pat"]);
}

#[test]
fn test_lazy_data_on_an_attach_stops_only_a_value_use() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pkg", "", None),
        ("stats", "export(filter)\n", Some(FILTER_SOURCE)),
    ]);
    packages[0].set_lazy_data(&mut db, vec!["filter".to_string()]);
    let suppliers = script_suppliers(&mut db, "library(pkg)\n|filter\n");
    assert_eq!(suppliers, vec!["lazy pkg"]);
    let suppliers = script_suppliers(&mut db, "library(pkg)\n|filter()\n");
    assert_eq!(suppliers, vec!["lazy pkg", "definitions stats"]);
}

#[test]
fn a_bulk_import_sees_the_export_under_a_dataset() {
    let mut db = TestDb::new();
    let front = install_library(&mut db, &[(
        "front",
        "export(quote)",
        Some("quote <- function(x) x"),
    )])[0];
    let (text, offset) = cursor("|quote(y <- 1)");
    let namespace = Namespace {
        package_imports: vec!["front".to_string()],
        ..Default::default()
    };
    let (package, files) = make_package(&mut db, "mypkg", namespace, &[("ws/mypkg/R/g.R", &text)]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    for data in [vec![], vec!["quote".to_string()]] {
        front.set_lazy_data(&mut db, data);
        let Some(report) = files[0].suppliers_at(&db, offset) else {
            panic!("Missing quote supplier")
        };
        assert_eq!(own_alternative(&db, &report), ["definitions front"]);
        assert_eq!(files[0].semantic_index(&db).export("y").count(), 1);
    }
}

#[test]
fn test_lazy_data_through_bulk_import_is_not_evidence() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pkg", "", None),
        ("base", "", Some("thing <- function() 1\n")),
    ]);
    packages[0].set_lazy_data(&mut db, vec!["thing".to_string()]);

    let (text, offset) = cursor("g <- function() |thing()\n");
    let namespace = Namespace::parse("import(pkg)\n").unwrap();
    let (package, files) = make_package(&mut db, "mypkg", namespace, &[("ws/mypkg/R/g.R", &text)]);
    let root = workspace_root(&db, "ws/mypkg");
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let report = files[0].suppliers_at(&db, offset).unwrap();
    assert_eq!(own_alternative(&db, &report), vec!["definitions base"]);
}

#[test]
fn test_helper_sees_the_parents_attach_in_the_parents_alternative() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("dplyr", "export(mutate)\n", None)]);
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/main.R", "library(dplyr)\nsource(\"helper.R\")\n"),
        ("w/helper.R", "mutate\n"),
    ]);
    let (main, helper) = (files[0], files[1]);

    let report = helper.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(report.paths.len(), 2);
    assert_eq!(own_alternative(&db, &report), ["unindexed base?"]);
    assert_eq!(sourcing_alternative(&db, &report, main), vec![
        "export dplyr"
    ]);
}

#[test]
fn test_attach_at_one_of_two_source_sites_is_not_definite() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pkga", "export(shared)\n", Some("shared <- function() 1\n")),
        ("pkgb", "export(shared)\n", Some("shared <- function() 2\n")),
    ]);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/main.R",
            "library(pkga)\nsource(\"helpers.R\")\nlibrary(pkgb)\nsource(\"helpers.R\")\n",
        ),
        ("w/helpers.R", "shared\n"),
    ]);
    let (main, helpers) = (files[0], files[1]);

    let report = helpers.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(call_suppliers(&db, &report, main), vec![
        vec!["definitions pkga"],
        vec!["definitions pkgb"]
    ]);
    // The two sourcing alternatives name different packages.
    assert_eq!(report.supplying_package(&db), None);

    let definitions = helpers.resolve_at(&db, TextSize::from(0));
    assert_eq!(definitions.len(), 2);
    assert_eq!(definitions[0].file(&db), packages[0].files(&db)[0]);
    assert_eq!(definitions[1].file(&db), packages[1].files(&db)[0]);
}

#[test]
fn test_binding_at_one_of_two_source_sites_is_not_definite() {
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/main.R",
            "first <- 1\nsource(\"helpers.R\")\nsecond <- 2\nsource(\"helpers.R\")\n",
        ),
        ("w/helpers.R", "second\n"),
    ]);
    let (main, helpers) = (files[0], files[1]);

    let report = helpers.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(call_suppliers(&db, &report, main), vec![
        vec!["unindexed base?"],
        vec!["definitions main.R"]
    ]);
    // A file layer in one sourcing alternative means user code may supply the
    // name, although the other alternative reaches only unindexed base.
    assert_eq!(report.supplying_package(&db), None);

    helpers
        .set_source_text_override(&mut db)
        .to(Some("first\n".to_string()));
    let report = helpers.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(call_suppliers(&db, &report, main), vec![
        vec!["definitions main.R"],
        vec!["definitions main.R"]
    ]);
}

#[test]
fn test_eager_and_function_body_calls_keep_distinct_attach_views() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[
        ("pkga", "export(f)\n", Some("f <- function() 1\n")),
        ("pkgb", "export(f)\n", Some("f <- function() 2\n")),
    ]);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/main.R",
            "library(pkga)\nsource(\"h.R\")\nload <- function() source(\"h.R\")\nlibrary(pkgb)\n",
        ),
        ("w/h.R", "f()\n"),
    ]);
    let offset = TextSize::from(0);
    let report = files[1].suppliers_at(&db, offset).unwrap();
    assert_eq!(call_suppliers(&db, &report, files[0]), vec![
        vec!["definitions pkga"],
        vec!["definitions pkgb?", "definitions pkga?", "unindexed base?"],
    ]);
    let defs = files[1].resolve_at(&db, offset);
    assert_eq!(
        defs.iter().map(|def| def.file(&db)).collect::<Vec<_>>(),
        vec![packages[0].files(&db)[0], packages[1].files(&db)[0]]
    );
}

#[test]
fn test_unpinned_source_site_file_layer_is_not_definite() {
    // The `source()` call is inside `load()`, so its execution position
    // relative to top-level bindings is unknown to the index. The known call
    // `load()` adds a path pinned at that call, where `after` is definite.
    // The unpinned path stays possible.
    let unpinned = vec!["definitions main.R?", "unindexed base?"];
    for (call, expected) in [
        ("load()\n", vec![
            vec!["definitions main.R"],
            unpinned.clone(),
        ]),
        ("", vec![unpinned.clone()]),
    ] {
        let mut db = TestDb::new();
        let main =
            format!("load <- function() source(\"helpers.R\")\nafter <- function() 1\n{call}");
        let (_, files) = workspace_scripts(&mut db, &[
            ("w/main.R", main.as_str()),
            ("w/helpers.R", "after\n"),
        ]);
        let (main, helpers) = (files[0], files[1]);

        let report = helpers.suppliers_at(&db, TextSize::from(0)).unwrap();
        let expected: Vec<Vec<String>> = expected
            .into_iter()
            .map(|path| path.into_iter().map(String::from).collect())
            .collect();
        assert_eq!((call, call_suppliers(&db, &report, main)), (call, expected));
    }
}

#[test]
fn test_reexport_route_lists_the_wrapper_then_the_donor() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrapper", "export(f)\nimportFrom(donor, f)\n", None),
        ("donor", "export(f)\n", Some("f <- function() 1\n")),
    ]);
    let suppliers = script_suppliers(&mut db, "library(wrapper)\n|f\n");
    assert_eq!(suppliers, vec!["definitions wrapper>donor"]);
}

#[test]
fn test_reexport_route_without_donor_sources_is_an_explicit_export() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrapper", "export(f)\nimportFrom(donor, f)\n", None),
        ("donor", "export(f)\n", None),
    ]);
    let suppliers = script_suppliers(&mut db, "library(wrapper)\n|f\n");
    assert_eq!(suppliers, vec!["export wrapper>donor"]);
}

#[test]
fn test_reexport_route_stops_at_a_relay_defining_its_own_binding() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrapper", "export(f)\nimportFrom(relay, f)\n", None),
        (
            "relay",
            "export(f)\nimportFrom(donor, f)\n",
            Some("f <- function() 1\n"),
        ),
        ("donor", "export(f)\n", Some("f <- function() 2\n")),
    ]);
    let suppliers = script_suppliers(&mut db, "library(wrapper)\n|f\n");
    assert_eq!(suppliers, vec!["definitions wrapper>relay"]);
}

#[test]
fn test_two_wrappers_of_one_donor_report_the_same_supplying_package() {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("wrap1", "export(f)\nimportFrom(donor, f)\n", None),
        ("wrap2", "export(f)\nimportFrom(donor, f)\n", None),
        ("donor", "export(f)\n", Some("f <- function() 1\n")),
    ]);
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/main1.R", "library(wrap1)\nsource(\"h.R\")\n"),
        ("w/main2.R", "library(wrap2)\nsource(\"h.R\")\n"),
        ("w/h.R", "f\n"),
    ]);
    let (main1, main2, helper) = (files[0], files[1], files[2]);

    let report = helper.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(sourcing_alternative(&db, &report, main1), vec![
        "definitions wrap1>donor"
    ]);
    assert_eq!(sourcing_alternative(&db, &report, main2), vec![
        "definitions wrap2>donor"
    ]);
    assert_eq!(report.supplying_package(&db), Some("donor"));
}

#[test]
fn test_workspace_package_definitions_are_evidence() {
    let mut db = TestDb::new();
    let (text, offset) = cursor("library(wpkg)\n|f\n");
    let namespace = Namespace::parse("export(f)\n").unwrap();
    let (package, _) = make_package(&mut db, "wpkg", namespace, &[(
        "w/wpkg/R/f.R",
        "f <- function() 1\n",
    )]);
    let root = workspace_root(&db, "w");
    let main = make_file(&db, "w/main.R", &text);
    root.set_scripts(&mut db).to(vec![main]);
    root.set_packages(&mut db).to(vec![package]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let report = main.suppliers_at(&db, offset).unwrap();
    assert_eq!(own_alternative(&db, &report), vec!["definitions wpkg"]);
    // Only installed packages are reported as consulted.
    assert_eq!(report.packages, Vec::new());
}

#[test]
fn test_pattern_export_facts_change_the_source_effect() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[("pat", "exportPattern(\"^s\")\n", None)]);
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/main.R", "library(pat)\nsource(\"helper.R\")\n"),
        ("w/helper.R", "x <- 1\n"),
    ]);
    assert_eq!(files[0].source_targets(&db), &[files[1]]);
    packages[0].set_export_names(&mut db, known_names(&["source"]));
    assert!(files[0].source_targets(&db).is_empty());
    packages[0].set_export_names(&mut db, known_names(&[]));
    assert_eq!(files[0].source_targets(&db), &[files[1]]);
}

#[test]
fn test_base_without_sources_is_unindexed() {
    let mut db = TestDb::new();
    install_library(&mut db, &[("base", "", None)]);
    let suppliers = script_suppliers(&mut db, "|paste\n");
    assert_eq!(suppliers, vec!["unindexed base?"]);

    // With sources, `base` no longer supplies fallback evidence for unknown names.
    install_library(&mut db, &[("base", "", Some("cat <- function() 1\n"))]);
    let suppliers = script_suppliers(&mut db, "|paste\n");
    assert_eq!(suppliers, Vec::<String>::new());
}

#[test]
fn test_workspace_base_is_not_an_installed_export_list() {
    let mut db = TestDb::new();
    let base = make_spec_package(&mut db, ("base", "", Some("cat <- function(...) NULL")));
    let (root, files) = workspace_scripts(&mut db, &[("ws/main.R", "paste(x)")]);
    root.set_packages(&mut db).to(vec![base]);
    let Some(report) = files[0].suppliers_at(&db, TextSize::from(0)) else {
        panic!("Missing paste report")
    };
    assert_eq!(report.packages, []);
    assert!(!report.has_evidence());
    assert_eq!(report.supplying_package(&db), Some("base"));
}

#[test]
fn test_base_with_known_names_supplies_only_listed_names() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[("base", "", None)]);
    packages[0].set_export_names(&mut db, known_names(&["paste"]));

    let suppliers = script_suppliers(&mut db, "|paste\n");
    assert_eq!(suppliers, vec!["export base"]);
    let suppliers = script_suppliers(&mut db, "|unknown\n");
    assert_eq!(suppliers, Vec::<String>::new());
}

#[test]
fn unidentified_environment_keeps_undeclared_base_names_unindexed_until_listed() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[("base", "", None)]);
    let (file, offset) = script(&mut db, "with(df, |paste())");
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("missing paste")
    };
    assert_eq!(own_alternative(&db, &report), [
        "environment gap?",
        "unindexed base?"
    ]);
    assert_eq!(report.supplying_package(&db), Some("base"));

    packages[0].set_export_names(&mut db, known_names(&["with", "paste"]));
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("missing paste")
    };
    assert_eq!(own_alternative(&db, &report), [
        "environment gap?",
        "export base"
    ]);
    assert_eq!(report.supplying_package(&db), Some("base"));

    let (file, offset) = script(&mut db, "with(df, |missing_name)");
    let Some(report) = file.suppliers_at(&db, offset) else {
        panic!("missing use")
    };
    assert_eq!(own_alternative(&db, &report), ["environment gap?"]);
    assert_eq!(report.supplying_package(&db), None);
    assert!(report.has_evidence());
    assert!(file.name_may_be_in_scope(&db, offset));
    assert!(file.resolve_at(&db, offset).is_empty());
}

#[test]
fn test_local_binding_ends_the_only_path() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "stats",
        "export(filter)\n",
        Some(FILTER_SOURCE),
    )]);
    let (file, offset) = script(&mut db, "f <- function(filter) |filter\n");
    let report = file.suppliers_at(&db, offset).unwrap();
    assert_eq!(report.paths.len(), 1);
    assert_eq!(own_alternative(&db, &report), vec!["definitions main.R"]);
}

#[test]
fn test_definition_site_gives_one_path_ending_at_its_definition() {
    let mut db = TestDb::new();
    let (file, offset) = script(&mut db, "|filter <- 1\n");
    let definitions = file.resolve_at(&db, offset);
    assert_eq!(definitions.len(), 1);
    assert_eq!(file.suppliers_at(&db, offset).unwrap(), SupplierReport {
        paths: SupplierPaths::new(
            SupplierPath {
                sourcing_file: None,
                suppliers: vec![Supplier {
                    declared_by: None,
                    evidence: SupplierEvidence::Definitions {
                        definitions,
                        route: Vec::new(),
                    },
                    definite: true,
                }],
            },
            Vec::new(),
        ),
        uncertain_attach: false,
        packages: Vec::new(),
    });
}

#[test]
fn test_no_name_at_offset_has_no_report() {
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[("w/main.R", "1 + 2\n")]);
    assert_eq!(files[0].suppliers_at(&db, TextSize::from(0)), None);
}

#[test]
fn test_merged_grandparent_binding_keeps_later_supplier() {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "pkga",
        "export(f)\n",
        Some("f <- function() 1\n"),
    )]);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/main.R",
            "library(pkga)\nsource(\"mid.R\")\nf <- function() 2\nsource(\"mid.R\")\n",
        ),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let report = files[2].suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(sourcing_alternative(&db, &report, files[1]), vec![
        "definitions main.R?",
        "definitions pkga"
    ]);
}

/// `main.R` binds `f` before only one of its two `source()` calls, so
/// go-to-definition and supplier reporting also include the package binding.
#[test]
fn test_merged_grandparent_goto_and_report_are_pinned() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[(
        "pkga",
        "export(f)\n",
        Some("f <- function() 1\n"),
    )]);
    let main = "library(pkga)\nsource(\"mid.R\")\nf <- function() 2\nsource(\"mid.R\")\n";
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/main.R", main),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let main_f = files[0].resolve_at(&db, TextSize::from(main.find("f <-").unwrap() as u32));
    let pkga_f = packages[0].resolve(&db, Name::new(&db, "f"), NamespaceVisibility::Exported);
    assert_eq!(main_f.len(), 1);
    assert_eq!(pkga_f.len(), 1);

    let offset = TextSize::from(0);
    assert_eq!(files[2].resolve_at(&db, offset), vec![main_f[0], pkga_f[0]]);
    assert_eq!(
        files[2].suppliers_at(&db, offset).unwrap(),
        SupplierReport {
            paths: SupplierPaths::new(
                SupplierPath {
                    sourcing_file: None,
                    suppliers: vec![Supplier {
                        declared_by: None,
                        evidence: SupplierEvidence::Unindexed { package: None },
                        definite: false
                    }],
                },
                vec![SupplierPath {
                    sourcing_file: Some(files[1]),
                    suppliers: vec![
                        Supplier {
                            declared_by: None,
                            evidence: SupplierEvidence::Definitions {
                                definitions: main_f,
                                route: Vec::new(),
                            },
                            definite: false,
                        },
                        Supplier {
                            declared_by: None,
                            evidence: SupplierEvidence::Definitions {
                                definitions: pkga_f,
                                route: vec![packages[0]],
                            },
                            definite: true,
                        },
                    ],
                }],
            ),
            uncertain_attach: false,
            packages: vec![packages[0]],
        }
    );
}

// --- Definitions lifted from the files that source a parent ---

/// Installs `pkga`, which exports and defines `f`.
fn install_pkga(db: &mut TestDb) -> Package {
    install_library(db, &[("pkga", "export(f)\n", Some("f <- function() 1\n"))])[0]
}

/// The suppliers on `leaf`'s path through `parent`, at the first `f` in
/// `leaf_text`.
fn path_through(db: &TestDb, leaf: File, leaf_text: &str, parent: File) -> Vec<String> {
    let offset = TextSize::from(leaf_text.find('f').unwrap() as u32);
    let report = leaf.suppliers_at(db, offset).unwrap();
    sourcing_alternative(db, &report, parent)
}

#[test]
fn test_two_grandparents_definitions_are_possible() {
    // `mid.R` runs under `a.R` or under `b.R`, so each grandparent's `f`
    // binds only on its own runs: both are possible and both reach goto.
    //
    // Over-approximation: the path continues to `pkga`, whose `f` no run
    // reaches, since both grandparents define `f` before sourcing `mid.R`.
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/a.R",
            "library(pkga)\nf <- function() 2\nsource(\"mid.R\")\n",
        ),
        (
            "w/b.R",
            "library(pkga)\nf <- function() 3\nsource(\"mid.R\")\n",
        ),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions a.R?",
        "definitions b.R?",
        "definitions pkga",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 3);
    let report = leaf.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(report.supplying_package(&db), None);
}

#[test]
fn test_two_grandparents_definitions_without_a_package() {
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/a.R", "f <- function() 2\nsource(\"mid.R\")\n"),
        ("w/b.R", "f <- function() 3\nsource(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions a.R?",
        "definitions b.R?",
        "unindexed base?",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

#[test]
fn test_two_grandparents_definitions_are_possible_in_a_function_body() {
    // The deferred view lifts the grandparents' end-of-file layers, which are
    // certain for each of them but not for `mid.R`.
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let leaf_text = "g <- function() f()\n";
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/a.R",
            "library(pkga)\nf <- function() 2\nsource(\"mid.R\")\n",
        ),
        (
            "w/b.R",
            "library(pkga)\nf <- function() 3\nsource(\"mid.R\")\n",
        ),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", leaf_text),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    let offset = TextSize::from(leaf_text.find("f()").unwrap() as u32);
    let report = leaf.suppliers_at(&db, offset).unwrap();
    assert_eq!(sourcing_alternative(&db, &report, mid), vec![
        "definitions a.R?",
        "definitions b.R?",
        "definitions pkga",
    ]);
}

#[test]
fn test_one_of_two_grandparents_defines_the_name() {
    // On `b.R`'s runs `f` is `pkga`'s, so `a.R`'s `f` is possible and the
    // path continues to `pkga`.
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/a.R",
            "library(pkga)\nf <- function() 2\nsource(\"mid.R\")\n",
        ),
        ("w/b.R", "library(pkga)\nsource(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions a.R?",
        "definitions pkga",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

#[test]
fn test_lazily_sourcing_grandparent_definitions_stay_possible() {
    // `a.R` sources `mid.R` from a function body, which may run before `f`
    // is defined. From `mid.R` the path through `a.R` is `[a.R?, pkga?]`;
    // lifted into `leaf.R`, `a.R`'s definitions stay possible. Its attaches
    // are lifted as certain, so `pkga` ends the path.
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let mid_text = "source(\"leaf.R\")\nf()\n";
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/a.R",
            "library(pkga)\ng <- function() source(\"mid.R\")\nf <- function() 2\n",
        ),
        ("w/mid.R", mid_text),
        ("w/leaf.R", "f()\n"),
    ]);
    let (a, mid, leaf) = (files[0], files[1], files[2]);

    let offset = TextSize::from(mid_text.find("f()").unwrap() as u32);
    let report = mid.suppliers_at(&db, offset).unwrap();
    assert_eq!(sourcing_alternative(&db, &report, a), vec![
        "definitions a.R?",
        "definitions pkga?",
        "unindexed base?",
    ]);
    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions a.R?",
        "definitions pkga",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
    let report = leaf.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(report.supplying_package(&db), None);
}

#[test]
fn test_possible_grandparent_definitions_stay_possible_when_lifted_again() {
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/a.R",
            "g <- function() source(\"mid.R\")\nf <- function() 2\n",
        ),
        ("w/mid.R", "source(\"mid2.R\")\n"),
        ("w/mid2.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid2, leaf) = (files[2], files[3]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid2), vec![
        "definitions a.R?",
        "unindexed base?",
    ]);
}

#[test]
fn test_fan_in_two_levels_up_keeps_definitions_possible() {
    // `mid.R` has one sourcing context, `g.R`, whose own entry already marks
    // `a.R`'s and `b.R`'s definitions possible. They stay possible when
    // lifted into `leaf.R`.
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/a.R", "f <- function() 2\nsource(\"g.R\")\n"),
        ("w/b.R", "f <- function() 3\nsource(\"g.R\")\n"),
        ("w/g.R", "source(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[3], files[4]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions a.R?",
        "definitions b.R?",
        "unindexed base?",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

#[test]
fn test_two_grandparents_definitions_are_possible_in_each_call_alternative() {
    // `mid.R` sources `leaf.R` twice, so each call has its own alternative.
    // The grandparents' definitions are lifted possible into both.
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/a.R", "f <- function() 2\nsource(\"mid.R\")\n"),
        ("w/b.R", "f <- function() 3\nsource(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\nsource(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    let report = leaf.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(call_suppliers(&db, &report, mid), vec![
        vec!["definitions a.R?", "definitions b.R?", "unindexed base?"],
        vec!["definitions a.R?", "definitions b.R?", "unindexed base?"],
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

#[test]
fn test_single_chain_grandparent_definition_stays_certain() {
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/main.R",
            "library(pkga)\nf <- function() 2\nsource(\"mid.R\")\n",
        ),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[1], files[2]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions main.R"
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 1);
}

#[test]
fn test_one_of_two_grandparents_attaches_the_package() {
    // Known limit: grandparent attaches are lifted as certain. On `b.R`'s
    // runs `pkga` isn't attached and `f` is unbound, but the path through
    // `mid.R` ends definitely at `pkga`.
    let mut db = TestDb::new();
    let pkga = install_pkga(&mut db);
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/a.R", "library(pkga)\nsource(\"mid.R\")\n"),
        ("w/b.R", "source(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[2], files[3]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions pkga"
    ]);
    let report = leaf.suppliers_at(&db, TextSize::from(0)).unwrap();
    assert_eq!(report.supplying_package(&db), Some(pkga.name(&db).as_str()));
}

#[test]
fn test_definition_above_a_fan_in_is_possible() {
    // Known limit: `top.R`'s `f` binds on every run, but `mid.R` runs under
    // `a.R` or `b.R`, so the layers lifted through either are possible. `f`
    // arrives once through each, at different calls of `top.R`, and the path
    // continues to `pkga`, whose `f` no run reaches.
    let mut db = TestDb::new();
    install_pkga(&mut db);
    let (_, files) = workspace_scripts(&mut db, &[
        (
            "w/top.R",
            "library(pkga)\nf <- function() 2\nsource(\"a.R\")\nsource(\"b.R\")\n",
        ),
        ("w/a.R", "source(\"mid.R\")\n"),
        ("w/b.R", "source(\"mid.R\")\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (mid, leaf) = (files[3], files[4]);

    assert_eq!(path_through(&db, leaf, "f()\n", mid), vec![
        "definitions top.R?",
        "definitions top.R?",
        "definitions pkga",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

#[test]
fn test_layer_reached_through_two_grandparents_is_reported_once() {
    // `parent.R` runs under `a.R` or `b.R`, and both run under the same call
    // of `shared.R` in `root.R`, so `root.R`'s layer arrives through each.
    // The second copy offers the same `f` and can't end the path where the
    // first didn't, so it is lifted once, in front of `b.R`'s own `f`.
    let mut db = TestDb::new();
    let (_, files) = workspace_scripts(&mut db, &[
        ("w/root.R", "f <- function(x) x\nsource(\"shared.R\")\n"),
        ("w/shared.R", "source(\"a.R\")\nsource(\"b.R\")\n"),
        ("w/a.R", "source(\"parent.R\")\n"),
        ("w/b.R", "f <- function(y) y\nsource(\"parent.R\")\n"),
        ("w/parent.R", "source(\"leaf.R\")\n"),
        ("w/leaf.R", "f()\n"),
    ]);
    let (parent, leaf) = (files[4], files[5]);

    assert_eq!(path_through(&db, leaf, "f()\n", parent), vec![
        "definitions root.R?",
        "definitions b.R?",
        "unindexed base?",
    ]);
    assert_eq!(leaf.resolve_at(&db, TextSize::from(0)).len(), 2);
}

/// When the binding before `source()` is conditional, go-to-definition and
/// supplier reporting also include the attached package in the same alternative.
#[test]
fn test_conditional_binding_before_the_only_call_keeps_the_later_supplier() {
    let mut db = TestDb::new();
    let packages = install_library(&mut db, &[(
        "pkga",
        "export(f)\n",
        Some("f <- function() 1\n"),
    )]);
    let main = "library(pkga)\nif (cond) f <- function() 2\nsource(\"leaf.R\")\n";
    let (_, files) = workspace_scripts(&mut db, &[("w/main.R", main), ("w/leaf.R", "f()\n")]);
    let Some(f_offset) = main.find("f <-") else {
        panic!("`main.R` binds `f`");
    };
    let main_f = files[0].resolve_at(&db, TextSize::from(f_offset as u32));
    let pkga_f = packages[0].resolve(&db, Name::new(&db, "f"), NamespaceVisibility::Exported);
    assert_eq!(main_f.len(), 1);
    assert_eq!(pkga_f.len(), 1);

    let offset = TextSize::from(0);
    assert_eq!(files[1].resolve_at(&db, offset), vec![main_f[0], pkga_f[0]]);
    let Some(report) = files[1].suppliers_at(&db, offset) else {
        panic!("`f` is a name");
    };
    assert_eq!(sourcing_alternative(&db, &report, files[0]), vec![
        "definitions main.R?",
        "definitions pkga"
    ]);
}

/// The expression use of the written name at `offset`.
fn expression_at(db: &TestDb, file: File, offset: TextSize) -> Option<(ScopeId, UseId)> {
    let occurrence = file.semantic_index(db).occurrence_at(offset)?;
    Some((occurrence.scope(), occurrence.expression()?))
}

/// The body of `f()` below attaches `mask` and `other` in one order before
/// `return()` and in the other when it falls through.
const RETURN_JOIN_BODY: &str =
    "base::evalq({ if (k) { library(mask); library(other); base::return() } \
    else { library(other); library(mask) } })\n\
    base::evalq({ |return(1); source('a.R') })\n";

/// A lazy body attaches `mask` and `other` in one order before `return()`
/// and in the other when it falls through. When the body runs, neither
/// order is certain, even if the enclosing scope attaches `mask` after
/// the definition: the body's scan comes after the enclosing scan, but
/// that attach need not be in place when the body runs (as in
/// `test_attach_order_ambiguity_ignores_enclosing_attaches_after_the_call()`).
/// Then all four sites stay conditional. An attach before the definition
/// is in place and keeps its position, so only `other` can move and the
/// fallthrough sites stay open.
///
/// At `return(1)`, the file-level `library(mask)` makes `mask` definite
/// in both file programs: a lazy view treats unconditional top-level
/// attaches as preceding every body. That attach doesn't reach the
/// nested body, which only an earlier attach could supply.
///
/// The file programs don't call `f()`, so no evaluation adds attaches
/// (see `test_return_join_in_an_entered_helper_keeps_each_first_position()`).
/// The written `library()` sites keep their coverage, identified by scope
/// and position. The call `h()` replays the helper's four attaches at the
/// call, where no interval can describe them, so these entries are unknown.
/// The later `library(mask)` in `g` stays unconditional. That needs the
/// packages' `Depends` to be known: otherwise a replayed attach may bring
/// in a package that binds `library` (see
/// `test_a_helper_attach_keeps_a_later_independent_attach_certain()`).
#[test]
fn test_return_join_in_a_function_compares_orders_after_entry() {
    let evalq = RETURN_JOIN_BODY;
    let function = format!("f <- function(k) {{\n{evalq}}}\n");
    let nested = format!(
        "g <- function(k) {{\nh <- function() {{\n{evalq}}}\nresult <- h()\nlibrary(mask)\nresult\n}}\n"
    );
    let branches = |scope: usize| {
        ["mask branch", "other branch", "other branch", "mask branch"]
            .map(|label| (scope, label))
            .to_vec()
    };
    let replayed = vec![
        "mask unknown",
        "other unknown",
        "other unknown",
        "mask unknown",
    ];
    // (program, packages have a `DESCRIPTION`, written sites, replays, suppliers)
    for (program, described, written, replays, suppliers) in [
        (
            format!("{function}library(mask)\n"),
            false,
            [branches(1), vec![(0, "mask full")]].concat(),
            vec![],
            vec!["definitions other?", "definitions mask"],
        ),
        (function.clone(), false, branches(1), vec![], vec![
            "definitions mask?",
            "definitions other?",
            "unknown base",
        ]),
        (
            format!("library(mask)\n{function}"),
            false,
            vec![
                (0, "mask full"),
                (1, "mask branch"),
                (1, "other branch"),
                (1, "other full"),
                (1, "mask full"),
            ],
            vec![],
            vec!["definitions other?", "definitions mask"],
        ),
        (
            nested,
            true,
            [branches(2), vec![(1, "mask full")]].concat(),
            replayed,
            vec!["definitions mask?", "definitions other?", "unknown base"],
        ),
    ] {
        let mut db = TestDb::new();
        install_return_maskers(&mut db, described);
        let (file, offset) = script(&mut db, &program);
        let expected = (
            written
                .into_iter()
                .map(|(scope, label)| (scope, label.to_string()))
                .collect(),
            replays.into_iter().map(String::from).collect(),
        );
        assert_eq!((&program, attach_coverage(&db, file)), (&program, expected));
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing report")
        };
        assert_eq!(
            (&program, own_alternative(&db, &report)),
            (
                &program,
                suppliers.iter().map(|label| label.to_string()).collect()
            )
        );
    }
}

/// The programs of
/// `test_return_join_in_a_function_compares_orders_after_entry()` with the
/// call `f(k)`, which Oak evaluates. The call replays the body's four
/// attaches at file scope. These replays are unknown, except that an
/// attach before the definition is in place when the replay runs, which
/// makes the fallthrough replays unconditional.
///
/// Without a `DESCRIPTION`, a replayed attach of `mask` or `other` may
/// bring in a package that binds `library`, so the bare `library()` calls
/// that follow, in the body and at file scope, may call another function
/// (see `test_a_helper_attach_keeps_a_later_independent_attach_certain()`).
/// Their sites are unknown, while `base::library(mask)` stays
/// unconditional.
///
/// With a `DESCRIPTION`, the written sites keep the coverage they have
/// without the call. The suppliers at `return(1)` list each possible first
/// position of a package. In `[other?, mask?, mask]`, `mask?` is the
/// position from the replay at `f(k)`. On the arm that attaches `other`
/// and then `mask`, `mask` goes in front of `other` there, and the later
/// `library(mask)` doesn't move it. The definite `mask` is the later
/// file-level attach. With `mask` attached first, both arms put `other`
/// in front of `mask`, so `definitions other` is the precise answer, with
/// or without the call.
#[test]
fn test_return_join_in_an_entered_helper_keeps_each_first_position() {
    let function = format!("f <- function(k) {{\n{RETURN_JOIN_BODY}}}\nf(k)\n");
    let branches = ["mask branch", "other branch", "other branch", "mask branch"];
    let unknown = [
        "mask unknown",
        "other unknown",
        "other unknown",
        "mask unknown",
    ];
    let after_mask = ["mask unknown", "other unknown", "other full", "mask full"];
    #[rustfmt::skip]
    let rows: Vec<EnteredRow> = vec![
        // (program, packages have a `DESCRIPTION`, written sites, replays, suppliers)
        (
            format!("{function}library(mask)\n"),
            false,
            [unknown.map(|label| (1, label)).to_vec(), vec![(0, "mask unknown")]].concat(),
            unknown.to_vec(),
            vec!["definitions mask?", "definitions other?", "unknown base"],
        ),
        (
            format!("{function}base::library(mask)\n"),
            false,
            [unknown.map(|label| (1, label)).to_vec(), vec![(0, "mask full")]].concat(),
            unknown.to_vec(),
            vec!["definitions other?", "definitions mask?", "unknown base"],
        ),
        (
            function.clone(),
            false,
            unknown.map(|label| (1, label)).to_vec(),
            unknown.to_vec(),
            vec!["definitions mask?", "definitions other?", "unknown base"],
        ),
        (
            format!("library(mask)\n{function}"),
            false,
            [vec![(0, "mask full")], unknown.map(|label| (1, label)).to_vec()].concat(),
            after_mask.to_vec(),
            vec!["definitions other?", "definitions mask"],
        ),
        (
            format!("{function}library(mask)\n"),
            true,
            [branches.map(|label| (1, label)).to_vec(), vec![(0, "mask full")]].concat(),
            unknown.to_vec(),
            vec!["definitions other?", "definitions mask?", "definitions mask"],
        ),
        (
            format!("{function}base::library(mask)\n"),
            true,
            [branches.map(|label| (1, label)).to_vec(), vec![(0, "mask full")]].concat(),
            unknown.to_vec(),
            vec!["definitions other?", "definitions mask?", "definitions mask"],
        ),
        (
            function.clone(),
            true,
            branches.map(|label| (1, label)).to_vec(),
            unknown.to_vec(),
            vec!["definitions mask?", "definitions other?", "unknown base"],
        ),
        (
            format!("library(mask)\n{function}"),
            true,
            vec![
                (0, "mask full"),
                (1, "mask branch"),
                (1, "other branch"),
                (1, "other full"),
                (1, "mask full"),
            ],
            after_mask.to_vec(),
            vec!["definitions other"],
        ),
    ];
    let labels =
        |labels: Vec<&str>| -> Vec<String> { labels.into_iter().map(String::from).collect() };
    for (program, described, written, replays, suppliers) in rows {
        let mut db = TestDb::new();
        install_return_maskers(&mut db, described);
        let (file, offset) = script(&mut db, &program);
        let (actual_written, actual_replays) = attach_coverage(&db, file);
        let written: Vec<(usize, String)> = written
            .into_iter()
            .map(|(scope, label)| (scope, label.to_string()))
            .collect();
        assert_eq!(
            (&program, described, actual_written),
            (&program, described, written)
        );
        assert_eq!(
            (&program, described, actual_replays),
            (&program, described, labels(replays))
        );
        let Some(report) = file.suppliers_at(&db, offset) else {
            panic!("Missing report")
        };
        assert_eq!(
            (&program, described, own_alternative(&db, &report)),
            (&program, described, labels(suppliers))
        );
    }
}

/// A program, whether its packages have a `DESCRIPTION`, and its written
/// sites, replayed attaches and suppliers at the cursor.
type EnteredRow = (
    String,
    bool,
    WrittenSites,
    Vec<&'static str>,
    Vec<&'static str>,
);

/// A helper that attaches `other` on one branch runs before an
/// unconditional `library(mask)`, called directly or from a function. The
/// helper's written site keeps its branch coverage and `library(mask)`
/// stays unconditional. The replay at the call, with or without arguments,
/// has no interval the index can represent, so it is unknown.
///
/// This holds when the packages' `Depends` are known. Without a
/// `DESCRIPTION`, Oak can't rule out that attaching `other` brings in a
/// package that binds `library`. Every later bare `library()` call may then
/// call another function, so the scan can't confirm its attach, while
/// `base::library()` stays unconditional. This happens with a plain
/// conditional attach too, and after a top-level call such as `f(k)`, whose
/// replay is a possible attach of `other` at file scope. A function body
/// inherits every possible attach of the scope that defines it, including
/// the replay of its own attach at its call, so the helper's own site is
/// unknown as well.
#[test]
fn test_a_helper_attach_keeps_a_later_independent_attach_certain() {
    #[rustfmt::skip]
    let rows: Vec<(&str, bool, WrittenSites, Vec<&str>)> = vec![
        // (program, packages have a `DESCRIPTION`, written sites, replays)
        (
            "f <- function(k) { if (k) library(other); 1 }; f(k); library(mask)\n",
            true,
            vec![(1, "other branch"), (0, "mask full")],
            vec!["other unknown"],
        ),
        (
            "h <- function() { if (k) library(other); 1 }; h(); library(mask)\n",
            true,
            vec![(1, "other branch"), (0, "mask full")],
            vec!["other unknown"],
        ),
        (
            "g <- function(k) { h <- function() { if (k) library(other); 1 }; h(); library(mask) }\n",
            true,
            vec![(2, "other branch"), (1, "mask full")],
            vec!["other unknown"],
        ),
        (
            "if (k) library(other); library(mask)\n",
            false,
            vec![(0, "other branch"), (0, "mask unknown")],
            vec![],
        ),
        (
            "if (k) library(other); base::library(mask)\n",
            false,
            vec![(0, "other branch"), (0, "mask full")],
            vec![],
        ),
        (
            "f <- function(k) { if (k) library(other); 1 }; f(k); library(mask)\n",
            false,
            vec![(1, "other unknown"), (0, "mask unknown")],
            vec!["other unknown"],
        ),
        (
            "f <- function(k) { if (k) library(other); 1 }; f(k); base::library(mask)\n",
            false,
            vec![(1, "other unknown"), (0, "mask full")],
            vec!["other unknown"],
        ),
        (
            "g <- function(k) { h <- function() { if (k) library(other); 1 }; h(); library(mask) }\n",
            false,
            vec![(2, "other unknown"), (1, "mask unknown")],
            vec!["other unknown"],
        ),
        (
            "g <- function(k) { h <- function() { if (k) library(other); 1 }; h(); base::library(mask) }\n",
            false,
            vec![(2, "other unknown"), (1, "mask full")],
            vec!["other unknown"],
        ),
    ];
    let mut mismatches = Vec::new();
    for (program, described, written, replays) in rows {
        let mut db = TestDb::new();
        install_return_maskers(&mut db, described);
        let (_, files) = workspace_scripts(&mut db, &[("w/main.R", program)]);
        let actual = attach_coverage(&db, files[0]);
        let expected = (
            written
                .into_iter()
                .map(|(scope, label)| (scope, label.to_string()))
                .collect(),
            replays.into_iter().map(String::from).collect(),
        );
        if actual != expected {
            mismatches.push((program, described, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// The expected written `library()` sites in source order, each as its
/// scope's index and its package and coverage (see [`attach_coverage()`]).
type WrittenSites = Vec<(usize, &'static str)>;

/// Install `mask` and `other`, which both export `return()`. With
/// `described`, each has a `DESCRIPTION` with no `Depends`, so Oak knows
/// every package an attach brings in.
fn install_return_maskers(db: &mut TestDb, described: bool) {
    let mask = (
        "mask",
        "export(return)\n",
        Some("return <- function(x) x\n"),
    );
    let other = (
        "other",
        "export(return)\n",
        Some("return <- function(y) y\n"),
    );
    if described {
        install_described_library(db, &[
            (mask.0, mask.1, mask.2, ""),
            (other.0, other.1, other.2, ""),
        ]);
    } else {
        install_library(db, &[mask, other]);
    }
}

/// The attach entries of `file`'s index. The written `library()` sites come
/// first, in source order, each as its scope's index and its package and
/// coverage. Each written call appears exactly once. The rest are entries
/// that replay a helper's attaches at its call, in index order.
fn attach_coverage(db: &TestDb, file: File) -> (Vec<(usize, String)>, Vec<String>) {
    let text = file.source_text(db);
    let mut written = Vec::new();
    let mut replays = Vec::new();
    for call in file.semantic_index(db).semantic_calls() {
        let SemanticCallKind::Attach { package, region } = call.kind() else {
            continue;
        };
        let coverage = match region {
            AttachRegion::Unconditional => "full",
            AttachRegion::Conditional { .. } => "branch",
            AttachRegion::Unknown => "unknown",
        };
        let label = format!("{package} {coverage}");
        let range = call.range();
        let call_text = &text[usize::from(range.start())..usize::from(range.end())];
        if call_text.contains("library(") {
            written.push((usize::from(range.start()), call.scope().index(), label));
        } else {
            replays.push(label);
        }
    }
    written.sort_by_key(|(offset, _, _)| *offset);
    let matched: Vec<usize> = written
        .iter()
        .map(
            |(offset, _, _)| match text[*offset..].starts_with("base::") {
                true => offset + "base::".len(),
                false => *offset,
            },
        )
        .collect();
    let sites: Vec<usize> = text
        .match_indices("library(")
        .map(|(offset, _)| offset)
        .collect();
    assert_eq!(matched, sites);
    let written = written
        .into_iter()
        .map(|(_, scope, label)| (scope, label))
        .collect();
    (written, replays)
}
