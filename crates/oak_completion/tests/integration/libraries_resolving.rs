//! Completion answers while any environment has a library resolution run
//! pending. The fixture's installed packages are settled to distinguish
//! pending resolution from outstanding package work.

use aether_path::FilePath;
use oak_completion::Incompleteness;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_scan::DbScan;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::item;
use crate::support::labels;

fn pkg_fixture() -> Fixture {
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: "export(fun)\n",
            sources: &[("pkg.R", "fun <- function(x) x\n")],
            ..Default::default()
        },
        LibraryPackage {
            name: "roxygen2",
            roxygen_tags: Some("- name: export\n"),
            ..Default::default()
        },
    ]);
    fixture.settle("pkg");
    fixture.settle("roxygen2");
    fixture
}

fn resolving() -> Incompleteness {
    Incompleteness {
        libraries_resolving: true,
        ..Default::default()
    }
}

#[test]
fn test_visible_names_are_incomplete_while_libraries_resolve() {
    let mut fixture = pkg_fixture();
    let code = "library(pkg)\n<|>";

    let answer = fixture.complete("test.R", code);
    item(&answer, "fun");
    assert!(!answer.incompleteness.libraries_resolving);

    fixture.mark_libraries_pending();
    let answer = fixture.complete("test.R", code);
    item(&answer, "fun");
    assert!(answer.incompleteness.libraries_resolving);
    assert!(answer.incompleteness.is_incomplete());
}

#[test]
fn test_namespace_is_incomplete_while_libraries_resolve() {
    let mut fixture = pkg_fixture();

    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(answer.incompleteness, Default::default());
    let answer = fixture.complete("test.R", "nopkg::<|>");
    assert_eq!(answer.incompleteness, Default::default());

    fixture.mark_libraries_pending();

    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(labels(&answer), vec!["fun"]);
    assert_eq!(answer.incompleteness, resolving());
    assert!(answer.incompleteness.is_incomplete());

    let answer = fixture.complete("test.R", "nopkg::<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert_eq!(answer.incompleteness, resolving());
}

#[test]
fn test_formals_are_incomplete_while_libraries_resolve() {
    let mut fixture = pkg_fixture();
    fixture.mark_libraries_pending();

    let answer = fixture.complete("test.R", "pkg::fun(<|>)");
    assert_eq!(labels(&answer), vec!["x = "]);
    assert_eq!(answer.incompleteness, resolving());

    let answer = fixture.complete("test.R", "library(pkg)\nfun(<|>)");
    assert_eq!(labels(&answer), vec!["x = "]);
    assert_eq!(answer.incompleteness, resolving());

    let answer = fixture.complete("test.R", "nopkg::fun(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert_eq!(answer.incompleteness, resolving());

    let answer = fixture.complete("test.R", "my_fun <- function(y) y\nmy_fun(<|>)");
    assert_eq!(labels(&answer), vec!["y = "]);
    assert_eq!(answer.incompleteness, resolving());
}

#[test]
fn test_roxygen_tags_are_incomplete_while_libraries_resolve() {
    let mut fixture = pkg_fixture();
    fixture.mark_libraries_pending();

    let answer = fixture.complete("test.R", "#' @<|>\nf <- function() 1");
    assert_eq!(labels(&answer), vec!["export"]);
    assert_eq!(answer.incompleteness, resolving());

    let mut fixture = Fixture::new();
    fixture.mark_libraries_pending();
    let answer = fixture.complete("test.R", "#' @<|>\nf <- function() 1");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert_eq!(answer.incompleteness, resolving());
}

#[test]
fn test_answers_reading_no_library_are_incomplete_while_libraries_resolve() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    fixture.mark_libraries_pending();

    let answer = fixture.complete("test.R", "source('R/<|>')");
    assert_eq!(labels(&answer), vec!["utils.R"]);
    assert_eq!(answer.incompleteness, resolving());

    let answer = fixture.complete("test.R", "x$<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert_eq!(answer.incompleteness, resolving());
}

#[test]
fn test_no_context_has_no_answer_while_libraries_resolve() {
    let mut fixture = Fixture::new();
    fixture.mark_libraries_pending();

    let answer = fixture.complete("test.R", "# comm<|>ent");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert_eq!(answer.incompleteness, Default::default());
}

/// A scanned workspace whose `project/b.R` uses the workspace environment,
/// and the path of a file outside the workspace, which uses the default
/// environment. Returns the default and workspace environments.
fn two_environment_fixture() -> (Fixture, FilePath, Environment, Environment) {
    let mut fixture = Fixture::new();
    fixture.write(".Rprofile", "");
    fixture.scan_workspace();
    fixture.db.reconcile_environments();

    let outside = fixture.project_dir().parent().unwrap().join("outside.R");
    let outside = FilePath::from_path_buf(outside).unwrap();
    let in_default = fixture.db.upsert_editor(outside.clone(), String::new());
    let in_workspace = fixture.open("b.R", "");
    let default = fixture.db.default_environment();
    let workspace = in_workspace.environment(&fixture.db);
    assert_eq!(in_default.environment(&fixture.db), default);
    assert_ne!(workspace, default);

    (fixture, outside, default, workspace)
}

#[test]
fn test_answers_are_complete_while_no_environment_resolves() {
    let (mut fixture, outside, _, _) = two_environment_fixture();

    let answer = fixture.complete_at_path(outside, "nopkg::<|>", None);
    assert_eq!(answer.incompleteness, Default::default());
    let answer = fixture.complete("b.R", "nopkg::<|>");
    assert_eq!(answer.incompleteness, Default::default());
}

#[test]
fn test_pending_workspace_environment_makes_default_file_incomplete() {
    let (mut fixture, outside, _, workspace) = two_environment_fixture();
    fixture.db.mark_environment_pending(workspace);

    let answer = fixture.complete_at_path(outside, "nopkg::<|>", None);
    assert_eq!(answer.incompleteness, resolving());
}

#[test]
fn test_pending_default_environment_makes_workspace_file_incomplete() {
    let (mut fixture, _, default, _) = two_environment_fixture();
    fixture.db.mark_environment_pending(default);

    let answer = fixture.complete("b.R", "nopkg::<|>");
    assert_eq!(answer.incompleteness, resolving());
}
