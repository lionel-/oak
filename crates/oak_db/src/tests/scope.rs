use biome_rowan::TextSize;
use oak_semantic::DefinitionId;
use oak_semantic::ScopeId;
use oak_semantic::UseId;

use crate::test_path::file_path;
use crate::tests::test_db::TestDb;
use crate::File;
use crate::FileRevision;
use crate::Scope;

fn new_file(db: &TestDb, contents: &str) -> File {
    File::new(
        db,
        file_path("a.R"),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

fn offset_of(source: &str, needle: &str) -> TextSize {
    TextSize::from(source.find(needle).unwrap() as u32)
}

#[test]
fn test_scopes_follow_index_order() {
    let db = TestDb::new();
    let source = "f <- function() x\ng <- function() y\n";
    let file = new_file(&db, source);

    let scope_ids: Vec<ScopeId> = file
        .scopes(&db)
        .iter()
        .map(|scope| scope.scope_id(&db))
        .collect();
    assert_eq!(scope_ids, vec![
        ScopeId::from(0),
        ScopeId::from(1),
        ScopeId::from(2)
    ]);

    let g = file.scope_at(&db, offset_of(source, "y"));
    assert_eq!(g.scope_id(&db), ScopeId::from(2));
    assert_eq!(file.scope(&db, ScopeId::from(2)), Some(g));
    assert_eq!(file.scope(&db, ScopeId::from(3)), None);
}

#[test]
fn test_lazy_use_reaches_enclosing_bindings() {
    let db = TestDb::new();
    let source = "x <- \"a\"\nf <- function() x\nx <- \"b\"\n";
    let file = new_file(&db, source);
    let f = file.scope_at(&db, offset_of(source, "x\nx"));

    let uses = f.use_sites(&db);
    assert_eq!(uses.len(), 1);
    let use_site = &uses[UseId::from(0)];
    assert_eq!(f.symbol_table(&db).symbol(use_site.symbol()).name(), "x");

    let local = f.use_def_map(&db).bindings_at_use(UseId::from(0));
    assert!(local.definitions().is_empty());
    assert!(local.may_be_unbound());

    let lookup = file.use_lookup(&db, f.scope_id(&db), UseId::from(0));
    assert_eq!(lookup.lexical().count(), 1);
    let bindings = lookup.top_level().unwrap();
    assert!(!bindings.may_be_unbound());
    let file_scope = file.scope(&db, ScopeId::from(0)).unwrap();

    let names: Vec<_> = bindings
        .definitions()
        .iter()
        .map(|def_id| definition_name_and_scope(&db, file_scope, *def_id))
        .collect();
    assert_eq!(names, vec![
        ("x".to_string(), ScopeId::from(0)),
        ("x".to_string(), ScopeId::from(0))
    ]);
}

#[test]
fn test_definitely_bound_use_reaches_no_enclosing_bindings() {
    let db = TestDb::new();
    let source = "x <- 1\nf <- function() {\n  x <- 2\n  x\n}\n";
    let file = new_file(&db, source);
    let f = file.scope_at(&db, offset_of(source, "x <- 2"));

    let local = f.use_def_map(&db).bindings_at_use(UseId::from(0));
    assert_eq!(local.definitions().len(), 1);
    assert!(!local.may_be_unbound());
    let lookup = file.use_lookup(&db, f.scope_id(&db), UseId::from(0));
    assert!(lookup.top_level().is_none());
}

fn definition_name_and_scope(
    db: &TestDb,
    scope: Scope<'_>,
    def_id: DefinitionId,
) -> (String, ScopeId) {
    let definition = scope
        .file(db)
        .definition(db, scope.scope_id(db), def_id)
        .unwrap();
    (
        definition.name(db).text(db).to_string(),
        definition.scope(db),
    )
}
