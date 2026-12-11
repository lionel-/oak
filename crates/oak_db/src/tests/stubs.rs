use std::collections::BTreeSet;

use aether_path::FilePath;
use salsa::Database;
use salsa::Durability;

use crate::stub_declarations;
use crate::stub_declared_names;
use crate::stub_file;
use crate::test_path::file_path;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::FileRevision;
use crate::Package;
use crate::PackageFiles;
use crate::SidecarFact;
use crate::SourceDb;

#[test]
fn test_stub_file_by_package_name_without_a_package() {
    let db = TestDb::new();

    let Some(file) = stub_file(&db, "S7") else {
        panic!("no stub file for `S7`");
    };
    let Ok(path) = FilePath::parse("oak-stub:///S7.ty.R") else {
        panic!("invalid stub path");
    };
    assert_eq!(file.path(&db), &path);
    assert_eq!(
        Some(file.source_text(&db).as_str()),
        oak_semantic::stubs::text("S7")
    );
    assert_eq!(file.package(&db), None);

    assert_eq!(stub_file(&db, "S7"), Some(file));
    assert_eq!(stub_file(&db.clone(), "S7"), Some(file));
    assert_eq!(stub_file(&db, "dplyr"), None);
}

#[test]
fn test_stub_files_are_invisible_to_path_lookup() {
    let db = TestDb::new();
    let Some(file) = stub_file(&db, "base") else {
        panic!("no stub file for `base`");
    };
    assert_eq!(db.file_by_path(file.path(&db)), None);
    assert!(db.orphan_root().files(&db).is_empty());
}

#[test]
fn test_stub_declarations_by_function_name() {
    let db = TestDb::new();
    for package in oak_semantic::stubs::packages() {
        let Some(file) = stub_file(&db, package) else {
            panic!("no stub file for `{package}`");
        };
        assert_eq!(stub_declarations(&db, file).diagnostics(), &[]);
    }

    let Some(base) = stub_file(&db, "base") else {
        panic!("no stub file for `base`");
    };
    let Some(source) = stub_declarations(&db, base).declaration("source") else {
        panic!("no declaration for `source`");
    };
    assert_eq!(source.signature().formals()[0].name(), "file");
    assert_eq!(stub_declarations(&db, base).declaration("stopifnot"), None);
}

#[test]
fn test_stub_declared_names_over_all_stubs() {
    let db = TestDb::new();
    let names: Vec<&str> = stub_declared_names(&db)
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(names, vec![
        "%<>%",
        "%<~%",
        ":=",
        "assign",
        "bquote",
        "c",
        "defer",
        "delayedAssign",
        "eval",
        "evalq",
        "library",
        "loadNamespace",
        "local",
        "observe",
        "on.exit",
        "on_load",
        "quote",
        "reactive",
        "renderPlot",
        "renderPrint",
        "renderTable",
        "renderText",
        "renderUI",
        "require",
        "requireNamespace",
        "source",
        "stop",
        "substitute",
        "tar_source",
        "test_that",
        "with",
        "with.default",
        "within",
        "within.data.frame",
    ]);
}

/// The declarations are read from the parse tree alone, so a caller that is
/// building a semantic index can ask for them without forming a cycle.
#[test]
fn test_stub_queries_read_only_the_parse_tree() {
    let db = TestDb::new();
    stub_declared_names(&db);

    let expected: BTreeSet<String> = [
        "File::parse",
        "File::source_text",
        "stub_declarations",
        "stub_declared_names",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(db.executed_queries(), expected);
    assert_eq!(
        db.executions_of("stub_declarations"),
        oak_semantic::stubs::packages().count()
    );

    stub_declared_names(&db);
    assert_eq!(db.executions_of("stub_declared_names"), 1);
}

/// The queries over the stub inputs don't run again in a later revision.
#[test]
fn test_stub_queries_survive_a_new_revision() {
    let mut db = TestDb::new();
    let names = stub_declared_names(&db).clone();

    db.synthetic_write(Durability::HIGH);
    assert_eq!(stub_declared_names(&db), &names);
    assert_eq!(db.executions_of("stub_declared_names"), 1);
    assert_eq!(
        db.executions_of("stub_declarations"),
        oak_semantic::stubs::packages().count()
    );
}

/// Shipped stubs don't count as stored primitive stubs, so the sidecar is
/// still asked for them.
#[test]
fn test_stub_files_leave_primitive_stubs_unstored() {
    let db = TestDb::new();
    let base = Package::new(
        &db,
        file_path("libs/base/DESCRIPTION"),
        String::from("base"),
        FileRevision::zero(),
        FileRevision::zero(),
        Some(FileRevision::zero()),
        None,
        PackageFiles::default(),
        Vec::new(),
    );

    stub_declared_names(&db);
    assert!(stub_file(&db, "base").is_some());
    assert_eq!(base.generated_files(&db), &[]);
    assert!(!SidecarFact::PrimitiveStubs.is_stored(&db, base));
}
