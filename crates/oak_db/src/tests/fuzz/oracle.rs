//! Tests the distinctions preserved by resolution observations.
//!
//! Losing a distinction would make the incremental and fresh results compare
//! equal while they describe different bindings.

use biome_rowan::TextSize;
use salsa::Setter;

use crate::fuzz::oracle::observe::observe;
use crate::fuzz::oracle::observe::observe_definitions;
use crate::fuzz::oracle::observe::KindTag;
use crate::fuzz::oracle::observe::Resolved;
use crate::fuzz::Answer;
use crate::test_path::file_path;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Name;

fn setup_workspace(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| {
            File::new(
                db,
                file_path(name),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

fn observation(db: &TestDb, file: File, text: &str) -> Vec<Resolved> {
    let definitions = file.resolve_export(db, Name::new(db, text));
    observe_definitions(db, &definitions)
}

#[test]
fn test_projects_a_local_binding() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n")]);

    let observed = observation(&db, files[0], "x");

    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].path, "w/a.R");
    assert_eq!(observed[0].name, "x");
    assert_eq!(observed[0].kind, KindTag::Assignment);
    assert_eq!(observed[0].forward, None);
}

#[test]
fn test_separates_two_names() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\ny <- 2\n")]);

    let first = observation(&db, files[0], "x");
    let second = observation(&db, files[0], "y");

    assert_ne!(first, second);
}

#[test]
fn test_separates_the_same_name_in_two_files() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n"), ("w/b.R", "x <- 1\n")]);

    let first = observation(&db, files[0], "x");
    let second = observation(&db, files[1], "x");

    assert_ne!(first, second);
    assert_eq!(first[0].path, "w/a.R");
    assert_eq!(second[0].path, "w/b.R");
}

#[test]
fn test_separates_two_binding_kinds() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "x <- 1\n"),
        ("w/b.R", "for (x in 1) NULL\n"),
    ]);

    let assignment = observation(&db, files[0], "x");
    let for_variable = observation(&db, files[1], "x");

    assert_eq!(assignment[0].kind, KindTag::Assignment);
    assert_eq!(for_variable[0].kind, KindTag::ForVariable);
}

/// Only the ranges differ, so a projection without them would report these bindings as equal.
#[test]
fn test_separates_a_shifted_range() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n"), ("w/b.R", "\n\nx <- 1\n")]);

    let first = observation(&db, files[0], "x");
    let second = observation(&db, files[1], "x");

    assert_ne!(first[0].range, second[0].range);
}

/// Both `if` arms bind `x` at file scope. The same path, name, and kind require
/// ranges to keep the definitions distinct.
#[test]
fn test_keeps_two_bindings_of_one_name_apart() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "if (cond) x <- 1 else x <- 2\n")]);

    let observed = observation(&db, files[0], "x");

    assert_eq!(observed.len(), 2);
    assert_eq!(observed[0].path, observed[1].path);
    assert_eq!(observed[0].name, observed[1].name);
    assert_ne!(observed[0].range, observed[1].range);
    assert!(observed[0].range.start() < observed[1].range.start());
}

/// Verify that observation performs no query while a cold query remains
/// available. Execution counts cannot distinguish a memo hit from a call that
/// never ran.
#[test]
fn test_projection_executes_no_query() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n")]);

    let definitions = files[0].resolve_export(&db, Name::new(&db, "x"));
    let executions = db.executions("");

    let _ = observe_definitions(&db, &definitions);

    assert_eq!(db.executions(""), executions);

    // Execute a query resolution left cold to verify that the counter
    // increments.
    let _ = files[0].diagnostics(&db);
    assert!(db.executions("") > executions);
}

/// The supplier, variable, and uses projections also run no query, including
/// the projection of a replacement root.
#[test]
fn test_feature_projections_execute_no_query() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\nx$a <- 2\nx\n")]);
    let offset = TextSize::from(16);

    let report = files[0].suppliers_at(&db, offset);
    let variable = files[0].resolve_variable_at(&db, offset);
    let uses = files[0].resolved_uses_of(&db, Name::new(&db, "x"));
    assert!(uses
        .iter()
        .any(|resolved_use| resolved_use.replacement.is_some()));
    let executions = db.executions("");

    let _ = observe(&db, Answer::Suppliers(report.as_ref()));
    let _ = observe(&db, Answer::Variable(variable.as_ref()));
    let _ = observe(&db, Answer::ResolvedUses(&uses));

    assert_eq!(db.executions(""), executions);
}
