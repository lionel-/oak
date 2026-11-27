//! Test that IDE requests use the installed copy visible to each file.
//!
//! The `/project` environment and the default list `lib_a`. The nested
//! `/project/sub` environment lists `lib_b` before `lib_a`. The merged
//! library list puts `lib_a` first, so using it for lookup would select
//! the same copy from both directories.

use aether_path::FilePath;
use biome_rowan::TextRange;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::NamespaceVisibility;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_ide::argument_values;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::namespace_completions;
use oak_ide::static_signature_help;
use oak_ide::SignatureParameter;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use url::Url;

use crate::support::offset_of;
use crate::support::pairs;
use crate::support::range;

const LIB_A: &str = "lib_a";
const LIB_B: &str = "lib_b";

fn path(path: &str) -> FilePath {
    // Give Windows file URLs a drive letter so they convert to native paths
    // for `File::environment()`.
    let url = if cfg!(windows) {
        format!("file:///C:/{path}")
    } else {
        format!("file:///{path}")
    };
    FilePath::from_url(&Url::parse(&url).unwrap())
}

/// Create an in-memory install with sources under `R/`. Return the package
/// and its files in input order.
fn install(
    db: &mut OakDatabase,
    library: &str,
    name: &str,
    namespace: &str,
    files: &[(&str, &str)],
) -> (Package, Vec<File>) {
    let namespace = match Namespace::parse(namespace) {
        Ok(namespace) => namespace,
        Err(err) => panic!("Invalid NAMESPACE: {err:?}"),
    };
    let package = Package::new(
        db,
        path(&format!("{library}/{name}/DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let files: Vec<File> = files
        .iter()
        .map(|&(file_name, contents)| {
            File::new(
                db,
                path(&format!("{library}/{name}/R/{file_name}")),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(package),
            )
        })
        .collect();
    package.set_source_files(db, files.clone());
    (package, files)
}

/// Set up the libraries and environments from the module docs. Supply
/// script paths relative to `/project`. Returns scripts in input order.
fn set_up(
    db: &mut OakDatabase,
    lib_a: Vec<Package>,
    lib_b: Vec<Package>,
    scripts: &[(&str, &str)],
) -> Vec<File> {
    let lib_a = Root::new(
        db,
        path(LIB_A),
        RootKind::Library,
        Vec::new(),
        lib_a,
        Vec::new(),
    );
    let lib_b = Root::new(
        db,
        path(LIB_B),
        RootKind::Library,
        Vec::new(),
        lib_b,
        Vec::new(),
    );

    let names: Vec<&str> = scripts.iter().map(|&(name, _)| name).collect();
    let scripts: Vec<File> = scripts
        .iter()
        .map(|&(name, contents)| {
            File::new(
                db,
                path(&format!("project/{name}")),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    let project = Root::new(
        db,
        path("project"),
        RootKind::Workspace,
        scripts.clone(),
        Vec::new(),
        vec![path("project/sub")],
    );
    db.workspace_roots().set_roots(db).to(vec![project]);

    let resolved = |db: &OakDatabase, dir: &str, roots: Vec<Root>| {
        Environment::new(
            db,
            Some(path(dir)),
            EnvironmentStatus::Resolved(roots),
            None,
            false,
        )
    };
    let root_environment = resolved(db, "project", vec![lib_a]);
    let sub_environment = resolved(db, "project/sub", vec![lib_b, lib_a]);
    db.workspace_environments()
        .set_environments(db)
        .to(vec![root_environment, sub_environment]);
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(vec![lib_a]));
    db.library_roots().set_roots(db).to(vec![lib_a, lib_b]);

    for (&script, name) in scripts.iter().zip(names) {
        let expected = match name.starts_with("sub/") {
            true => sub_environment,
            false => root_environment,
        };
        assert_eq!(script.environment(db), expected);
    }

    scripts
}

/// Give each copy of `pkg` a different parameter for `f` and one export
/// unique to that copy, so IDE results can distinguish the two.
fn install_two_copies(db: &mut OakDatabase) -> (Package, File, Package, File) {
    let (copy_a, files_a) = install(db, LIB_A, "pkg", "export(f)\nexport(only_a)\n", &[(
        "f.R",
        "f <- function(a) NULL\nonly_a <- function() NULL\n",
    )]);
    let (copy_b, files_b) = install(db, LIB_B, "pkg", "export(f)\nexport(only_b)\n", &[(
        "f.R",
        "f <- function(b) NULL\nonly_b <- function() NULL\n",
    )]);
    (copy_a, files_a[0], copy_b, files_b[0])
}

const ATTACH_AND_QUALIFY: &str = "library(pkg)\nf()\npkg::f()\n";

/// Ranges of the bare `f` and the qualified `f` in [`ATTACH_AND_QUALIFY`].
fn attach_and_qualify_ranges() -> [TextRange; 2] {
    [range(13, 14), range(22, 23)]
}

#[test]
fn test_references_from_bare_name_keep_qualified_sites_of_the_same_install_only() {
    let mut db = OakDatabase::new();
    let (copy_a, _, copy_b, _) = install_two_copies(&mut db);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", ATTACH_AND_QUALIFY),
        ("other.R", "pkg::f()\n"),
        ("sub/main.R", ATTACH_AND_QUALIFY),
        ("sub/other.R", "pkg::f()\n"),
    ]);
    let (main, other) = (scripts[0], scripts[1]);
    let [bare, qualified] = attach_and_qualify_ranges();

    // The bare `f` in `main.R` resolves to `lib_a`'s copy. Sites in `sub/`
    // name `lib_b`'s copy, bare or qualified.
    let refs = find_references(&db, main, bare.start(), true);
    assert_eq!(pairs(&refs), vec![
        (main, bare),
        (main, qualified),
        (other, range(5, 6)),
    ]);
}

#[test]
fn test_references_from_qualified_name_resolve_the_package_in_the_cursor_environment() {
    let mut db = OakDatabase::new();
    let (copy_a, _, copy_b, _) = install_two_copies(&mut db);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", ATTACH_AND_QUALIFY),
        ("sub/main.R", ATTACH_AND_QUALIFY),
        ("sub/other.R", "pkg::f()\n"),
    ]);
    let (sub_main, sub_other) = (scripts[1], scripts[2]);
    let [bare, qualified] = attach_and_qualify_ranges();

    // `pkg::f` in `sub/main.R` is `lib_b`'s `f`, which `main.R` doesn't use.
    let refs = find_references(&db, sub_main, qualified.start(), true);
    assert_eq!(pairs(&refs), vec![
        (sub_main, bare),
        (sub_main, qualified),
        (sub_other, range(5, 6)),
    ]);
}

#[test]
fn test_references_fallback_for_package_unknown_to_cursor_environment() {
    let mut db = OakDatabase::new();
    let (copy_b, _) = install(&mut db, LIB_B, "pkg", "export(g)\n", &[(
        "g.R",
        "g <- function() NULL\n",
    )]);
    let scripts = set_up(&mut db, Vec::new(), vec![copy_b], &[
        ("main.R", "pkg::g()\n"),
        ("other.R", "pkg::g()\n"),
        ("sub/main.R", "pkg::g()\n"),
    ]);
    let (main, other) = (scripts[0], scripts[1]);

    // The root files cannot resolve `pkg`, so their sites match by text.
    // Exclude the nested site because it resolves `pkg` to the `lib_b` copy.
    let refs = find_references(&db, main, range(5, 6).start(), true);
    assert_eq!(pairs(&refs), vec![
        (main, range(5, 6)),
        (other, range(5, 6))
    ]);
}

#[test]
fn test_references_fallback_for_package_without_the_name_keeps_same_install_sites() {
    let mut db = OakDatabase::new();
    let (copy_a, _) = install(&mut db, LIB_A, "pkg", "", &[]);
    let (copy_b, _) = install(&mut db, LIB_B, "pkg", "", &[]);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", "pkg::g()\n"),
        ("other.R", "pkg::g()\n"),
        ("sub/main.R", "pkg::g()\n"),
        ("sub/other.R", "pkg::g()\n"),
    ]);
    let (sub_main, sub_other) = (scripts[2], scripts[3]);

    // Neither copy defines `g`, so match by text only among sites that
    // resolve `pkg` to the same `lib_b` copy as the cursor.
    let refs = find_references(&db, sub_main, range(5, 6).start(), true);
    assert_eq!(pairs(&refs), vec![
        (sub_main, range(5, 6)),
        (sub_other, range(5, 6)),
    ]);
}

#[test]
fn test_goto_definition_on_qualified_name_jumps_to_the_file_environment_copy() {
    let mut db = OakDatabase::new();
    let (copy_a, file_a, copy_b, file_b) = install_two_copies(&mut db);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", "pkg::f()\n"),
        ("sub/main.R", "pkg::f()\n"),
    ]);

    let targets: Vec<File> = goto_definition(&db, scripts[0], range(5, 6).start())
        .into_iter()
        .map(|target| target.file)
        .collect();
    assert_eq!(targets, vec![file_a]);

    let targets: Vec<File> = goto_definition(&db, scripts[1], range(5, 6).start())
        .into_iter()
        .map(|target| target.file)
        .collect();
    assert_eq!(targets, vec![file_b]);
}

fn completion_names(db: &OakDatabase, file: File, package: &str) -> Option<Vec<String>> {
    let completions = namespace_completions(db, file, package, NamespaceVisibility::Exported)?;
    Some(
        completions
            .items
            .into_iter()
            .map(|item| item.name)
            .collect(),
    )
}

#[test]
fn test_namespace_completions_list_the_file_environment_copy() {
    let mut db = OakDatabase::new();
    let (copy_a, _, copy_b, _) = install_two_copies(&mut db);
    let (solo, _) = install(&mut db, LIB_B, "solo", "export(s)\n", &[(
        "s.R",
        "s <- function() NULL\n",
    )]);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b, solo], &[
        ("main.R", ""),
        ("sub/main.R", ""),
    ]);
    let (main, sub_main) = (scripts[0], scripts[1]);

    assert_eq!(
        completion_names(&db, main, "pkg"),
        Some(vec![String::from("f"), String::from("only_a")])
    );
    assert_eq!(
        completion_names(&db, sub_main, "pkg"),
        Some(vec![String::from("f"), String::from("only_b")])
    );

    // Only the nested environment can see the library containing `solo`.
    assert_eq!(completion_names(&db, main, "solo"), None);
    assert_eq!(
        completion_names(&db, sub_main, "solo"),
        Some(vec![String::from("s")])
    );
}

#[test]
fn test_signature_help_on_qualified_call_uses_the_file_environment_copy() {
    let mut db = OakDatabase::new();
    let (copy_a, _, copy_b, _) = install_two_copies(&mut db);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", "pkg::f()\n"),
        ("sub/main.R", "pkg::f()\n"),
    ]);

    let parameters = |file: File| {
        let cursor = offset_of(&db, file, ")");
        static_signature_help(&db, file, cursor).unwrap().parameters
    };
    let parameter = |name: &str| SignatureParameter {
        name: name.to_string(),
        label: name.to_string(),
    };
    assert_eq!(parameters(scripts[0]), Some(vec![parameter("a")]));
    assert_eq!(parameters(scripts[1]), Some(vec![parameter("b")]));
}

/// Oak analyzes each installed copy in its library's home environment
/// (`Root::home_environment()`). The default lists `wrapper`'s library
/// but not `donor`'s, so Oak cannot follow the re-export of `fun`. An R
/// session in `sub/` has both libraries and can resolve `wrapper::fun`.
#[test]
fn test_reexport_from_package_only_in_a_project_library_is_missed_from_a_shared_library() {
    let mut db = OakDatabase::new();
    let (wrapper, _) = install(
        &mut db,
        LIB_A,
        "wrapper",
        "importFrom(donor, fun)\nexport(fun)\n",
        &[],
    );
    let (donor, donor_files) = install(&mut db, LIB_B, "donor", "export(fun)\n", &[(
        "fun.R",
        "fun <- function(x) NULL\n",
    )]);
    let scripts = set_up(&mut db, vec![wrapper], vec![donor], &[(
        "sub/main.R",
        "donor::fun()\nwrapper::fun()\n",
    )]);
    let file = scripts[0];

    assert_eq!(wrapper.environment(&db), db.default_environment());

    let targets: Vec<File> = goto_definition(&db, file, offset_of(&db, file, "fun()\nwrapper"))
        .into_iter()
        .map(|target| target.file)
        .collect();
    assert_eq!(targets, vec![donor_files[0]]);

    let targets: Vec<File> = goto_definition(&db, file, offset_of(&db, file, "fun()\n"))
        .into_iter()
        .map(|target| target.file)
        .collect();
    assert_eq!(targets, Vec::new());
}

#[test]
fn test_references_from_bare_name_in_helper_sourced_from_two_environments_keep_both_installs() {
    let mut db = OakDatabase::new();
    let (copy_a, file_a, copy_b, file_b) = install_two_copies(&mut db);
    let scripts = set_up(&mut db, vec![copy_a], vec![copy_b], &[
        ("main.R", "library(pkg)\nsource('shared/helper.R')\n"),
        ("other.R", "pkg::f()\n"),
        ("shared/helper.R", "f()\n"),
        ("sub/main.R", "library(pkg)\nsource('../shared/helper.R')\n"),
        ("sub/other.R", "pkg::f()\n"),
    ]);
    let (other, helper, sub_other) = (scripts[1], scripts[2], scripts[4]);

    // Each launcher attaches its own environment's copy, so the helper's
    // bare `f` names both.
    let targets: Vec<File> = goto_definition(&db, helper, range(0, 1).start())
        .into_iter()
        .map(|target| target.file)
        .collect();
    assert_eq!(targets, vec![file_a, file_b]);

    let refs = find_references(&db, helper, range(0, 1).start(), true);
    assert_eq!(pairs(&refs), vec![
        (helper, range(0, 1)),
        (other, range(5, 6)),
        (sub_other, range(5, 6)),
    ]);
}

#[test]
fn test_package_names_come_from_the_file_environment() {
    let mut db = OakDatabase::new();
    let (dplyr, _) = install(&mut db, LIB_A, "dplyr", "", &[]);
    let (shared_a, _) = install(&mut db, LIB_A, "shared", "", &[]);
    let (shared_b, _) = install(&mut db, LIB_B, "shared", "", &[]);
    let (tidyr, _) = install(&mut db, LIB_B, "tidyr", "", &[]);
    let scripts = set_up(&mut db, vec![dplyr, shared_a], vec![shared_b, tidyr], &[
        ("main.R", "library()\n"),
        ("sub/main.R", "library()\n"),
    ]);

    let names = |file: File| {
        let cursor = offset_of(&db, file, ")");
        argument_values(&db, file, cursor).unwrap().values
    };
    assert_eq!(names(scripts[0]), vec!["dplyr", "shared"]);
    assert_eq!(names(scripts[1]), vec!["dplyr", "shared", "tidyr"]);
}
