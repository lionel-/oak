//! Go to Definition, Find References, Prepare Rename and Rename asked at the
//! same occurrence. Each has its own answer: the bindings to show, the uses
//! that share a binding with the cursor, the name to edit, and every site
//! that must be edited together.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;

use crate::support::add_workspace_package;
use crate::support::edit_pairs;
use crate::support::edited_text;
use crate::support::install_library_package;
use crate::support::pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::upsert;

type Site = (File, TextRange);

const NOT_RENAMABLE: &str = "Can't rename identifier at cursor.";
const INSTALLED: &str = "Can't rename: symbol is defined in an installed package.";

fn goto(db: &OakDatabase, file: File, offset: TextSize) -> Vec<Site> {
    goto_definition(db, file, offset)
        .into_iter()
        .map(|target| (target.file, target.focus_range))
        .collect()
}

fn references(db: &OakDatabase, file: File, offset: TextSize) -> Vec<Site> {
    pairs(&find_references(db, file, offset, true))
}

fn edits(db: &OakDatabase, file: File, offset: TextSize) -> Result<Vec<Site>, String> {
    rename(db, file, offset, "new")
        .map(|edits| edit_pairs(&edits))
        .map_err(|error| error.to_string())
}

/// Lookup steps taken by `request`.
fn steps(request: impl FnOnce()) -> usize {
    reset_lookup_counts();
    request();
    lookup_counts().step_evaluations
}

#[test]
fn references_stop_at_a_shared_binding_and_rename_follows_the_group() {
    let mut db = OakDatabase::new();
    // Only the last read links `x <- 1` and `x <- 2`.
    // "if (c) { x <- 1; x } else x <- 2; x"
    //           9       17       26      34
    let file = upsert(&mut db, "main.R", "if (c) { x <- 1; x } else x <- 2; x");
    let [first, own, second, read] = [9, 17, 26, 34].map(|at| (file, range(at, at + 1)));

    for (cursor, targets, uses) in [
        (first, vec![first], vec![first, own, read]),
        (own, vec![first], vec![first, own, read]),
        (second, vec![second], vec![second, read]),
        (read, vec![first, second], vec![first, own, second, read]),
    ] {
        let start = cursor.1.start();
        assert_eq!(goto(&db, file, start), targets);
        assert_eq!(references(&db, file, start), uses);
        assert_eq!(edits(&db, file, start), Ok(vec![first, own, second, read]));
    }
}

#[test]
fn a_replacement_chain_navigates_to_the_binding_and_renames_every_root() {
    let mut db = OakDatabase::new();
    // "x <- 1; x$a <- 2; x$b <- 3; x"
    //  0       8         18        28
    let file = upsert(&mut db, "main.R", "x <- 1; x$a <- 2; x$b <- 3; x");
    let sites = [0, 8, 18, 28].map(|at| (file, range(at, at + 1)));

    for (_, cursor) in sites {
        assert_eq!(goto(&db, file, cursor.start()), [sites[0]]);
        assert_eq!(references(&db, file, cursor.start()), sites);
        assert_eq!(edits(&db, file, cursor.start()), Ok(sites.to_vec()));
    }
}

#[test]
fn a_trailing_cursor_asks_about_the_name_before_it() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "main.R", "foo <- function() 1; foo; \"foo\"()");
    let sites = [(0, 3), (21, 24), (26, 31)].map(|(start, end)| (file, range(start, end)));

    for (_, cursor) in sites {
        for offset in [cursor.start(), cursor.end()] {
            assert_eq!(goto(&db, file, offset), [sites[0]]);
            assert_eq!(references(&db, file, offset), sites);
            assert_eq!(
                prepare_rename(&db, file, offset).unwrap(),
                Some((cursor, "foo".to_string()))
            );
            assert_eq!(edits(&db, file, offset), Ok(sites.to_vec()));
        }
    }
}

#[test]
fn a_member_has_references_by_spelling_only() {
    let mut db = OakDatabase::new();
    // "a <- 1; x$a; y@a; z$a; a"
    //  0       8 10  13 15  18 20 23
    let file = upsert(&mut db, "main.R", "a <- 1; x$a; y@a; z$a; a");
    let site = |at| (file, range(at, at + 1));

    for (cursors, uses) in [
        (vec![10, 11, 20, 21], vec![site(10), site(20)]),
        (vec![15, 16], vec![site(15)]),
    ] {
        for cursor in cursors {
            let cursor = TextSize::from(cursor);
            assert_eq!(goto(&db, file, cursor), []);
            assert_eq!(references(&db, file, cursor), uses);
            assert_eq!(prepare_rename(&db, file, cursor).unwrap(), None);
            assert_eq!(edits(&db, file, cursor), Err(NOT_RENAMABLE.to_string()));
        }
    }
    let cursor = TextSize::from(0);
    assert_eq!(references(&db, file, cursor), [site(0), site(23)]);
}

#[test]
fn a_qualified_name_reaches_the_binding_its_operator_allows() {
    let mut db = OakDatabase::new();
    let home = add_workspace_package(&mut db, "home", "export(x)", &[(
        "a.R",
        "x <- 1; y <- 2; x; y",
    )])[0];
    // "home::x; home:::x; home::y; home:::y"
    //  0     6 9       16 19    25 28     35
    let main = upsert(&mut db, "main.R", "home::x; home:::x; home::y; home:::y");
    let site = |file, at| (file, range(at, at + 1));

    let x = [site(home, 0), site(home, 16)];
    let y = [site(home, 8), site(home, 19)];
    let qualified_x = [site(main, 6), site(main, 16)];
    let qualified_y = [site(main, 25), site(main, 35)];
    for (cursors, targets, uses) in [
        (vec![0, 5, 6, 7], vec![x[0]], [qualified_x, x]),
        (vec![9, 16, 17], vec![x[0]], [qualified_x, x]),
        // `home` doesn't export `y`, but its uses are still references.
        (vec![19, 25, 26], vec![], [qualified_y, y]),
        (vec![28, 35, 36], vec![y[0]], [qualified_y, y]),
    ] {
        for cursor in cursors {
            let cursor = TextSize::from(cursor);
            assert_eq!(goto(&db, main, cursor), targets);
            assert_eq!(references(&db, main, cursor), uses.concat());
            assert_eq!(prepare_rename(&db, main, cursor).unwrap(), None);
            assert_eq!(edits(&db, main, cursor), Err(NOT_RENAMABLE.to_string()));
        }
    }
    // The binding's rename still edits the qualified sites.
    assert_eq!(
        edits(&db, home, TextSize::from(0)),
        Ok([x, qualified_x].concat())
    );
}

#[test]
fn an_unresolved_package_has_references_by_spelling_only() {
    let mut db = OakDatabase::new();
    // "x <- 1; nope::x; nope:::x; other::x; x"
    //  0       8     14 17     24 27     34 37
    let file = upsert(&mut db, "main.R", "x <- 1; nope::x; nope:::x; other::x; x");
    let site = |at| (file, range(at, at + 1));

    for cursor in [8, 14, 15, 17, 24, 25] {
        let cursor = TextSize::from(cursor);
        assert_eq!(goto(&db, file, cursor), []);
        assert_eq!(references(&db, file, cursor), [site(14), site(24)]);
        assert_eq!(prepare_rename(&db, file, cursor).unwrap(), None);
    }
    assert_eq!(
        edits(&db, file, TextSize::from(0)),
        Ok(vec![site(0), site(37)])
    );
}

// Any linked use can prevent the rename. The first one to join gives the
// reason. At a single use, a skipped write is reported before an installed
// binding.
#[test]
fn rename_reports_the_first_conflict_that_joins() {
    let skipped = "Can't rename: `f` is reassigned to a non-function at main.R:1:51, so renaming would change which function `f()` calls.";
    for (source, expected) in [
        (
            "library(other); if (p) f <- function(x) x; if (q) f <- 1; f(1)",
            skipped,
        ),
        // `f(1)` joins before `f(2)`, which has both conflicts.
        (
            "library(other); if (p) f <- function(x) x; f(1); if (q) f <- 1; f(2)",
            INSTALLED,
        ),
    ] {
        let mut db = OakDatabase::new();
        install_library_package(&mut db, "other", &["f"], "b.R", "f <- function(y) y");
        let file = upsert(&mut db, "main.R", source);
        let start = TextSize::from(source.find("f <- function").unwrap() as u32);
        assert!(prepare_rename(&db, file, start).unwrap().is_some());
        assert_eq!(edits(&db, file, start), Err(expected.to_string()));
    }
}

// Preparing looks up the cursor alone. Neither the other uses in its file nor
// the uses in other files add a lookup.
#[test]
fn prepare_rename_does_not_expand_the_group() {
    let prepare = |calls: usize, files: usize| {
        let mut db = OakDatabase::new();
        let source = format!("f <- function(x) x; {}", "f(1); if (p) f; ".repeat(calls));
        let main = upsert(&mut db, "main.R", &source);
        let mut scripts = vec![main];
        for file in 0..files {
            let source = "source('main.R'); f(2)";
            scripts.push(upsert(&mut db, &format!("other{file}.R"), source));
        }
        place_in_workspace_scripts(&mut db, scripts);
        let cursor = TextSize::from(source.find("f(1)").unwrap() as u32);
        let prepared = steps(|| {
            assert!(prepare_rename(&db, main, cursor).unwrap().is_some());
        });
        let renamed = steps(|| {
            let edits = edits(&db, main, cursor).unwrap();
            assert_eq!(edits.len(), 1 + 2 * calls + files);
        });
        (prepared, renamed)
    };
    assert_eq!([prepare(1, 0), prepare(20, 0), prepare(20, 5)], [
        (1, 2),
        (1, 2),
        (1, 7)
    ]);
}

// In these examples, only the file-scope binding requires looking up
// `rare(1)` in other files. The lambda and ordinary string escapes in
// the other fixture don't trigger a search for `rare`.
#[test]
fn only_a_file_binding_searches_other_files_that_spell_the_name() {
    let search = |main: &str, other: &str| {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "main.R", main);
        let others = (0..5).map(|index| upsert(&mut db, &format!("other{index}.R"), other));
        let mut scripts: Vec<_> = others.collect();
        scripts.push(file);
        place_in_workspace_scripts(&mut db, scripts);
        let cursor = TextSize::from(main.find("rare").unwrap() as u32);
        let referenced = steps(|| {
            assert_eq!(references(&db, file, cursor).len(), 2);
        });
        let renamed = steps(|| {
            let edits = rename(&db, file, cursor, "new").unwrap();
            assert_eq!(edited_text(&db, file, &edits), main.replace("rare", "new"));
        });
        (referenced, renamed)
    };
    let hit = "rare(1)";
    let miss = r#"other <- \(x) paste(x, "\n", "\\d+")"#;
    let local = "run <- function() { rare <- 1; rare }";
    let global = "rare <- 1; rare";
    assert_eq!(search(local, miss), (1, 1));
    assert_eq!(search(local, hit), (1, 1));
    assert_eq!(search(global, miss), (1, 1));
    // `rare(1)` takes two steps in each file.
    assert_eq!(search(global, hit), (11, 11));
    assert_eq!(search(global, r#""r\x61re"(1)"#), (11, 11));
}
