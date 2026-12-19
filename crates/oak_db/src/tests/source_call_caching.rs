//! A top-level read in a sourced file depends on the bindings of its name at
//! the `source()` call, not on the whole sourcing file. A lazy read also
//! depends on the later writes of that name.
//!
//! [`File::resolve_at()`] is untracked, so these tests use a tracked wrapper
//! to count lookup executions across edits. They separately count the
//! projections that read the sourcing file's `no_eq` index and recompute
//! after edits even when their results stay equal.

use biome_rowan::TextSize;
use salsa::Setter;

use crate::test_path::file_path;
use crate::testing::install_library;
use crate::tests::source_call_view::definition_line;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::Db;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;

const CALLER: &str = "eager_resolve";
const PROJECTION: &str = "File::binding_at_source_call";

#[salsa::tracked(returns(clone))]
fn eager_resolve<'db>(db: &'db dyn Db, file: File, offset: TextSize) -> Vec<Definition<'db>> {
    file.resolve_at(db, offset)
}

const HELPERS: &str = "y <- x\n";

/// The offset of the read of `x` in [`HELPERS`].
fn read_offset() -> TextSize {
    TextSize::from(5)
}

/// `w/main.R` sourcing `w/helpers.R`, which holds [`HELPERS`], plus `w/other.R`
/// for tests that insert another call.
fn setup(main_text: &str) -> (TestDb, File, File) {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let make = |db: &TestDb, path: &str, text: &str| {
        File::new(
            db,
            file_path(path),
            FileRevision::zero(),
            Some(text.to_string()),
            None,
        )
    };
    let main = make(&db, "w/main.R", main_text);
    let helpers = make(&db, "w/helpers.R", HELPERS);
    let other = make(&db, "w/other.R", "z <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, other]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    (db, main, helpers)
}

fn edit(db: &mut TestDb, file: File, text: &str) {
    file.set_source_text_override(db).to(Some(text.to_string()));
}

fn targets(db: &TestDb, helpers: File) -> Vec<String> {
    eager_resolve(db, helpers, read_offset())
        .iter()
        .map(|definition| definition_line(db, *definition))
        .collect()
}

/// Count navigation independently of inference. The read is at the same
/// offset across edits to the sourcing file.
#[salsa::tracked(returns(clone))]
fn lazy_resolve<'db>(db: &'db dyn Db, file: File, offset: TextSize) -> Vec<Definition<'db>> {
    file.resolve_at(db, offset)
}

#[test]
fn later_writes_backdate_across_unrelated_edits() {
    let (mut db, main, helper) = setup("source('helpers.R')\nx <- 2\nx <- 3\n");
    let child = "x <- 1\nf <- function() x\n";
    edit(&mut db, helper, child);
    let offset = TextSize::from(child.rfind('x').unwrap() as u32);
    let read = |db: &TestDb| {
        lazy_resolve(db, helper, offset)
            .into_iter()
            .map(|definition| definition_line(db, definition))
            .collect::<Vec<_>>()
    };
    let expected = ["helpers.R: x <- 1", "main.R: x <- 2", "main.R: x <- 3"];
    assert_eq!(read(&db), expected);
    edit(
        &mut db,
        main,
        "# moved\nsource('helpers.R')\nz <- 0\nx <- 2\nx <- 3\n",
    );
    assert_eq!(read(&db), expected);
    assert_eq!(db.executions("File::writes_after_source_call"), 2);
    assert_eq!(db.executions("lazy_resolve"), 1);
    edit(&mut db, main, "x <- 2\nsource('helpers.R')\nx <- 3\n");
    assert_eq!(read(&db), ["helpers.R: x <- 1", "main.R: x <- 3"]);
    assert_eq!(db.executions("lazy_resolve"), 2);
}

#[test]
fn test_moving_a_definition_across_the_call_reruns_the_caller() {
    // The end-of-file binding stays `x <- 2`, but the definition reaching the
    // call changes, so lookup must run again.
    let (mut db, main, helpers) = setup("x <- 1\nsource(\"helpers.R\")\nx <- 2\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    assert_eq!(db.executions(CALLER), 1);

    edit(&mut db, main, "x <- 1\nx <- 2\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 2"]);
    assert_eq!(db.executions(CALLER), 2);
}

#[test]
fn test_changing_another_name_at_the_call_does_not_rerun_the_caller() {
    let (mut db, main, helpers) = setup("x <- 1\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    let projections = db.executions(PROJECTION);

    edit(&mut db, main, "x <- 1\nw <- 2\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    assert_eq!(db.executions(CALLER), 1);
    // The projection for `x` recomputes, but Salsa backdates its equal result.
    assert_eq!(db.executions(PROJECTION), projections + 1);
}

#[test]
fn test_comment_edit_does_not_rerun_the_caller() {
    let (mut db, main, helpers) = setup("x <- 1\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    let projections = db.executions(PROJECTION);

    edit(&mut db, main, "# Setup\n\nx <- 1\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    assert_eq!(db.executions(CALLER), 1);
    assert_eq!(db.executions(PROJECTION), projections + 1);
}

#[test]
fn test_function_body_edit_does_not_rerun_the_caller() {
    let (mut db, main, helpers) = setup("x <- 1\nf <- function() 1\nsource(\"helpers.R\")\n");
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    let projections = db.executions(PROJECTION);

    edit(
        &mut db,
        main,
        "x <- 1\nf <- function() {\n  x <- 3\n  2\n}\nsource(\"helpers.R\")\n",
    );
    assert_eq!(targets(&db, helpers), vec!["main.R: x <- 1"]);
    assert_eq!(db.executions(CALLER), 1);
    assert_eq!(db.executions(PROJECTION), projections + 1);
}

#[test]
fn test_inserting_and_removing_a_call_ahead_matches_a_fresh_lookup() {
    // Call insertion changes ranks, so this test checks answers against a
    // fresh database rather than asserting an execution count.
    let texts = [
        "x <- 1\nsource(\"helpers.R\")\nx <- 2\nsource(\"helpers.R\")\n",
        "x <- 1\nsource(\"other.R\")\nx <- 3\nsource(\"helpers.R\")\nx <- 2\nsource(\"helpers.R\")\n",
        "x <- 1\nsource(\"helpers.R\")\nx <- 2\nsource(\"helpers.R\")\n",
    ];
    let (mut db, main, helpers) = setup(texts[0]);
    for text in texts {
        edit(&mut db, main, text);
        let (fresh_db, _, fresh_helpers) = setup(text);
        assert_eq!(targets(&db, helpers), targets(&fresh_db, fresh_helpers));
    }
    assert_eq!(targets(&db, helpers), vec![
        "main.R: x <- 1",
        "main.R: x <- 2"
    ]);
}

#[test]
fn test_attaches_reaching_the_operation_backdate_across_edits() {
    let (mut db, main, helpers) = setup("library(p); source('helpers.R')\n");
    install_library(&mut db, &[
        ("base", "export(library, source)", None, ""),
        ("p", "export(x)", Some("x <- 1"), ""),
        ("q", "export(x)", Some("x <- 2"), ""),
    ]);
    // The count is cumulative. Edits that preserve the reaching attaches
    // should not rerun `eager_resolve()`.
    for (text, expected, executions) in [
        ("library(p); source('helpers.R')\n", &["p.R: x <- 1"][..], 1),
        (
            "# comment\nlibrary(p); source('helpers.R')\n",
            &["p.R: x <- 1"],
            1,
        ),
        (
            "z <- 0; library(p); source('helpers.R')\n",
            &["p.R: x <- 1"],
            1,
        ),
        // Moving `library(p)` into `echo` changes what reaches the call
        // head, but not what reaches `helpers.R`.
        (
            "source('helpers.R', echo = { library(p); FALSE })\n",
            &["p.R: x <- 1"],
            1,
        ),
        ("source('helpers.R'); library(p)\n", &[], 2),
        (
            "source('helpers.R', echo = { library(q); FALSE })\n",
            &["q.R: x <- 2"],
            3,
        ),
        (
            "if (k) library(p); source('helpers.R', echo = { library(q); FALSE })\n",
            &["q.R: x <- 2"],
            4,
        ),
        (
            "# comment\nif (k) library(p); source('helpers.R', echo = { library(q); FALSE })\n",
            &["q.R: x <- 2"],
            4,
        ),
    ] {
        edit(&mut db, main, text);
        assert_eq!(targets(&db, helpers), expected);
        assert_eq!(db.executions(CALLER), executions);
    }
}
