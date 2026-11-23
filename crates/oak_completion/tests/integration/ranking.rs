use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::complete;
use crate::support::labels;

fn position(labels: &[&str], label: &str) -> usize {
    match labels.iter().position(|candidate| *candidate == label) {
        Some(position) => position,
        None => panic!("no {label:?} in {labels:?}"),
    }
}

#[test]
fn test_in_scope_before_workspace_tier() {
    let mut fixture = Fixture::new();
    fixture.open("other.R", "zz_workspace <- 1\n");
    let answer = fixture.complete("test.R", "zz_local <- 1\nzz<|>");
    let ranked = labels(&answer);
    assert!(position(&ranked, "zz_local") < position(&ranked, "zz_workspace"));

    // An exact match ranks first, even from the workspace
    let mut fixture = Fixture::new();
    fixture.open("other.R", "zz <- 1\n");
    let answer = fixture.complete("test.R", "zz_local <- 1\nzz<|>");
    assert_eq!(labels(&answer)[..2], ["zz", "zz_local"]);

    // A backquoted name is exact without its backquotes
    let mut fixture = Fixture::new();
    fixture.open("other.R", "`zz z` <- 1\n");
    let answer = fixture.complete("test.R", "`zz z_local` <- 1\n`zz z`<|>");
    assert_eq!(labels(&answer)[..2], ["zz z", "zz z_local"]);
}

#[test]
fn test_exact_match_first() {
    let answer = complete("mean_x <- 1\nmean <- 2\nmean<|>");
    assert_eq!(labels(&answer)[0], "mean");

    // `if` comes before the `if` snippet and `iffy` as a keyword exact match
    let answer = complete("iffy <- 1\nif<|>");
    assert_eq!(labels(&answer)[..2], ["if", "if"]);
}

#[test]
fn test_file_names_before_packages_and_keywords() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(fo_pkg)\n",
        ..Default::default()
    }]);
    let answer = fixture.complete("test.R", "library(pkg)\nfo_local <- 1\nfo<|>");
    let labels = labels(&answer);
    assert!(position(&labels, "fo_local") < position(&labels, "for"));
    assert!(position(&labels, "for") < position(&labels, "fo_pkg"));
}

#[test]
fn test_dot_and_symbolic_names_last() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(.hidden)\nexport(visible)\nexport(`%op%`)\n",
        ..Default::default()
    }]);
    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(labels(&answer), vec!["visible", "%op%", ".hidden"]);

    let answer = complete("`%+%` <- function(a, b) a\nzed <- 1\n<|>");
    let labels = labels(&answer);
    assert!(position(&labels, "zed") < position(&labels, "%+%"));
}
