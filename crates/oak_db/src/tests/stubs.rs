use std::collections::BTreeSet;

use aether_path::FilePath;
use oak_index::semantic_index::EvalEnv;
use oak_index::semantic_index::EvalTiming;
use oak_index::semantic_index::ScopeId;
use oak_index::semantic_index::ScopeKind;
use oak_index::semantic_index::SemanticDiagnostic;
use salsa::Database;
use salsa::Durability;
use salsa::Setter;

use crate::stub_declarations;
use crate::stub_declared_names;
use crate::stub_file;
use crate::test_path::file_path;
use crate::tests::file_imports::install_packages;
use crate::tests::recovery::scripts;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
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
        oak_index::stubs::text("S7")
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
    for package in oak_index::stubs::packages() {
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
        "%>%",
        ".S3method",
        ".mapply",
        ":=",
        "Filter",
        "Find",
        "Map",
        "Negate",
        "NextMethod",
        "Position",
        "Reduce",
        "UseMethod",
        "Vectorize",
        "apply",
        "args",
        "assign",
        "bquote",
        "c",
        "caller_env",
        "current_env",
        "debug",
        "debugonce",
        "defer",
        "delayedAssign",
        "do.call",
        "eapply",
        "env",
        "environment",
        "eval",
        "evalq",
        "formals",
        "get",
        "get0",
        "global_env",
        "globalenv",
        "help",
        "kronecker",
        "lapply",
        "library",
        "loadNamespace",
        "local",
        "mapply",
        "match.fun",
        "new.env",
        "observe",
        "on.exit",
        "on_load",
        "outer",
        "parent.frame",
        "quote",
        "reactive",
        "renderPlot",
        "renderPrint",
        "renderTable",
        "renderText",
        "renderUI",
        "require",
        "requireNamespace",
        "return",
        "sapply",
        "source",
        "stop",
        "substitute",
        "sweep",
        "tapply",
        "tar_source",
        "test_that",
        "trace",
        "vapply",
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
        oak_index::stubs::packages().count()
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
        oak_index::stubs::packages().count()
    );
}

/// A file's index takes its declarations from the stub files: the scan's
/// table is built from `stub_declarations()` once, and neither an edit to
/// another file nor to the file itself rebuilds it.
#[test]
fn test_semantic_index_reads_declarations_from_the_stub_files() {
    let mut db = TestDb::new();
    let file_a = new_file(&db, "a.R", "local({\n  x <- 1\n})\n");
    let file_b = new_file(&db, "b.R", "y <- 2\n");

    let index = file_a.semantic_index(&db);
    assert_eq!(
        index.scope(ScopeId::from(1)).kind(),
        ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager)
    );
    assert_eq!(db.executions_of("stub_declaration_table"), 1);
    assert_eq!(
        db.executions_of("stub_declarations"),
        oak_index::stubs::packages().count()
    );

    file_b
        .set_source_text_override(&mut db)
        .to(Some(String::from("y <- 99\n")));
    file_a.semantic_index(&db);
    file_b.semantic_index(&db);
    assert_eq!(db.executions_of("File::semantic_index"), 2);

    file_a
        .set_source_text_override(&mut db)
        .to(Some(String::from("local({\n  x <- 2\n})\n")));
    file_a.semantic_index(&db);
    assert_eq!(db.executions_of("File::semantic_index"), 3);

    assert_eq!(db.executions_of("stub_declaration_table"), 1);
    assert_eq!(
        db.executions_of("stub_declarations"),
        oak_index::stubs::packages().count()
    );
}

/// The index follows the stub files' text, in both directions: declaring a
/// function in a stub gives its calls their effect, and removing the
/// declaration takes it away.
#[test]
fn test_semantic_index_follows_a_stub_declaration() {
    let mut db = TestDb::new();
    let file = new_file(&db, "a.R", "nested({\n  x <- 1\n})\n");
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File]);

    let original = declare_nested_in_base(&mut db);
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File, NESTED_EAGER]);

    restore_base(&mut db, original);
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File]);
}

/// The index rebuilt to break a `source()` cycle reads the same stub files.
/// It resolves no bare callee, so the call is qualified.
#[test]
fn test_source_cycle_recovery_follows_a_stub_declaration() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["base"]);
    let files = scripts(&mut db, "w", &[
        ("w/a.R", "source(\"b.R\")\nbase::nested({\n  x <- 1\n})\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let file = files[0];
    assert!(file
        .semantic_index(&db)
        .diagnostics()
        .contains(&SemanticDiagnostic::SourceCycle));
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File]);

    let original = declare_nested_in_base(&mut db);
    assert!(file
        .semantic_index(&db)
        .diagnostics()
        .contains(&SemanticDiagnostic::SourceCycle));
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File, NESTED_EAGER]);

    restore_base(&mut db, original);
    assert_eq!(scope_kinds(&db, file), [ScopeKind::File]);
}

const NESTED_EAGER: ScopeKind = ScopeKind::Nse(EvalEnv::Nested, EvalTiming::Eager);

/// Append a declaration of `nested()`, which no bundled stub declares, to
/// base's stub file. Returns the stub's original text.
fn declare_nested_in_base(db: &mut TestDb) -> String {
    let Some(base) = stub_file(&*db, "base") else {
        panic!("no stub file for `base`");
    };
    let original = base.source_text(&*db).clone();
    assert!(!original.contains("nested <-"));
    let declared = format!(
        "{original}\nnested <- function(code) {{\n    declare(oak({{ Eval(.(substitute(code)), envir = .(new.env(parent = parent.frame()))) }}))\n}}\n"
    );
    base.set_source_text_override(db).to(Some(declared));
    original
}

fn restore_base(db: &mut TestDb, original: String) {
    let Some(base) = stub_file(&*db, "base") else {
        panic!("no stub file for `base`");
    };
    base.set_source_text_override(db).to(Some(original));
}

fn scope_kinds(db: &TestDb, file: File) -> Vec<ScopeKind> {
    let index = file.semantic_index(db);
    index
        .scope_ids()
        .map(|scope| index.scope(scope).kind())
        .collect()
}

fn new_file(db: &TestDb, name: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(name),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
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
