//! Tests which exports become workspace symbols, which files are searched,
//! and how queries match. The export set itself is covered by `oak_db`'s
//! `File::exports_classified()` tests.

use biome_rowan::TextRange;
use oak_db::ExportedSymbolKind;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::workspace_symbols;
use oak_ide::WorkspaceSymbolKind;
use oak_ide::WorkspaceSymbolKind::Function;
use oak_ide::WorkspaceSymbolKind::Section;
use oak_ide::WorkspaceSymbolKind::Variable;
use oak_ide::WorkspaceSymbolOptions;

use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::upsert;

const WITH_SECTIONS: WorkspaceSymbolOptions = WorkspaceSymbolOptions {
    include_comment_sections: true,
};

fn search(db: &OakDatabase, query: &str) -> Vec<(File, String, WorkspaceSymbolKind, TextRange)> {
    search_with(db, query, WorkspaceSymbolOptions::default())
}

fn search_with(
    db: &OakDatabase,
    query: &str,
    options: WorkspaceSymbolOptions,
) -> Vec<(File, String, WorkspaceSymbolKind, TextRange)> {
    workspace_symbols(db, query, options)
        .into_iter()
        .map(|symbol| (symbol.file, symbol.name, symbol.kind, symbol.range))
        .collect()
}

fn names(db: &OakDatabase, query: &str) -> Vec<String> {
    names_with(db, query, WorkspaceSymbolOptions::default())
}

fn names_with(db: &OakDatabase, query: &str, options: WorkspaceSymbolOptions) -> Vec<String> {
    workspace_symbols(db, query, options)
        .into_iter()
        .map(|symbol| symbol.name)
        .collect()
}

/// A workspace with one script per `(name, contents)`, in that order.
fn workspace(files: &[(&str, &str)]) -> (OakDatabase, Vec<File>) {
    let mut db = OakDatabase::new();
    let files: Vec<File> = files
        .iter()
        .map(|(name, contents)| upsert(&mut db, name, contents))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    (db, files)
}

#[test]
fn test_one_symbol_per_live_definition() {
    let (db, files) = workspace(&[(
        "a.R",
        "f <- function() 1\nif (cond) x <- 1 else x <- 2\ny <- 1\ny <- 2\n",
    )]);
    let a = files[0];

    // Both arms of the `if`/`else` are live, the first `y` is not.
    assert_eq!(search(&db, ""), vec![
        (a, String::from("f"), Function, range(0, 1)),
        (a, String::from("x"), Variable, range(28, 29)),
        (a, String::from("x"), Variable, range(40, 41)),
        (a, String::from("y"), Variable, range(54, 55)),
    ]);
}

#[test]
fn test_loop_variables_and_imports_are_not_symbols() {
    let (db, files) = workspace(&[
        ("a.R", "for (i in 1:3) NULL\nsource(\"b.R\")\nz <- 1\n"),
        ("b.R", "g <- function() 1\n"),
    ]);
    let (a, b) = (files[0], files[1]);

    // Verify that `i` and `g` reach the search as exports, so their absence
    // from its results tests filtering rather than export discovery.
    let exported: Vec<(&str, bool)> = a
        .exports_classified(&db)
        .iter()
        .map(|symbol| {
            let filtered = matches!(
                symbol.kind,
                ExportedSymbolKind::LoopVariable { .. } | ExportedSymbolKind::Import { .. }
            );
            (symbol.name.as_str(), filtered)
        })
        .collect();
    assert_eq!(exported, vec![("i", true), ("g", true), ("z", false)]);

    // `g` appears once, from its definition in `b.R`, not from `a.R`'s import.
    assert_eq!(search(&db, ""), vec![
        (a, String::from("z"), Variable, range(34, 35)),
        (b, String::from("g"), Function, range(0, 1)),
    ]);
}

#[test]
fn test_files_in_a_source_cycle_keep_their_symbols() {
    let (db, _) = workspace(&[
        ("a.R", "fa <- function() 1\nsource(\"b.R\")\n"),
        ("b.R", "fb <- function() 2\nsource(\"a.R\")\n"),
    ]);

    assert_eq!(names(&db, ""), vec![String::from("fa"), String::from("fb")]);
}

#[test]
fn test_files_outside_workspace_roots_are_not_searched() {
    let mut db = OakDatabase::new();
    let inside = upsert(&mut db, "inside.R", "inside <- 1\n");
    upsert(&mut db, "orphan.R", "orphan <- 1\n");
    place_in_workspace_scripts(&mut db, vec![inside]);

    assert_eq!(names(&db, ""), vec![String::from("inside")]);
}

#[test]
fn test_query_matches_characters_in_order() {
    let (db, _) = workspace(&[("a.R", "foo_bar <- 1\nbaz <- 1\n")]);

    assert_eq!(names(&db, "fb"), vec![String::from("foo_bar")]);
    assert_eq!(names(&db, "foo_bar"), vec![String::from("foo_bar")]);
    assert_eq!(names(&db, "ba"), vec![
        String::from("foo_bar"),
        String::from("baz")
    ]);
    assert_eq!(names(&db, "bf"), Vec::<String>::new());
}

#[test]
fn test_query_ignores_ascii_case() {
    let (db, _) = workspace(&[("a.R", "FooBar <- 1\nqux <- 1\n")]);

    assert_eq!(names(&db, "fb"), vec![String::from("FooBar")]);
    assert_eq!(names(&db, "FOOBAR"), vec![String::from("FooBar")]);
    assert_eq!(names(&db, "QX"), vec![String::from("qux")]);
}

#[test]
fn test_empty_query_matches_every_symbol() {
    let (db, _) = workspace(&[("a.R", "foo <- 1\nbar <- function() 1\n")]);

    assert_eq!(names(&db, ""), vec![
        String::from("foo"),
        String::from("bar")
    ]);
}

#[test]
fn test_query_without_match_returns_nothing() {
    let (db, _) = workspace(&[("a.R", "foo <- 1\nbar <- 1\n")]);

    assert_eq!(names(&db, "xyz"), Vec::<String>::new());
    assert_eq!(names(&db, "foooo"), Vec::<String>::new());
}

#[test]
fn test_sections_are_excluded_by_default() {
    let (db, _) = workspace(&[("a.R", "# Setup ----\nfoo <- 1\n")]);

    assert_eq!(names(&db, ""), vec![String::from("foo")]);
}

#[test]
fn test_sections_follow_definitions_in_each_file() {
    let (db, files) = workspace(&[
        ("a.R", "# Setup ----\nfoo <- 1\n## Helpers ====\n"),
        ("b.R", "# More ----\nbar <- 1\n"),
    ]);
    let (a, b) = (files[0], files[1]);

    assert_eq!(search_with(&db, "", WITH_SECTIONS), vec![
        (a, String::from("foo"), Variable, range(13, 16)),
        (a, String::from("Setup"), Section, range(0, 12)),
        (a, String::from("Helpers"), Section, range(22, 37)),
        (b, String::from("bar"), Variable, range(12, 15)),
        (b, String::from("More"), Section, range(0, 11)),
    ]);
}

#[test]
fn test_sections_are_listed_independently_of_definitions() {
    let (db, files) = workspace(&[("a.R", "# f ----\nf <- function() 1\n")]);
    let a = files[0];

    assert_eq!(search_with(&db, "f", WITH_SECTIONS), vec![
        (a, String::from("f"), Function, range(9, 10)),
        (a, String::from("f"), Section, range(0, 8)),
    ]);
}

#[test]
fn test_query_matches_section_titles() {
    let (db, _) = workspace(&[(
        "a.R",
        "# Data Loading ----\n# Plots ----\ndata_loader <- 1\n",
    )]);

    assert_eq!(names_with(&db, "DL", WITH_SECTIONS), vec![
        String::from("data_loader"),
        String::from("Data Loading"),
    ]);
    assert_eq!(names_with(&db, "plo", WITH_SECTIONS), vec![String::from(
        "Plots"
    )]);
}
