use oak_completion::CalleeTopic;
use oak_completion::CompletionData;
use oak_completion::ResolveRequest;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_ide::DocumentingPackage;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::InsertTextFormat;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::Range;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::complete;
use crate::support::documenting_packages;
use crate::support::item;
use crate::support::labels;
use crate::support::resolve_request;

const MY_FUN: &str = "my_fun <- function(y, x = 1, ...) x + y\n";

#[test]
fn test_only_formals_at_an_empty_argument() {
    let answer = complete(&format!("{MY_FUN}my_fun(<|>)"));
    assert_eq!(labels(&answer), vec!["y = ", "x = ", "..."]);
    assert!(!answer.retry.narrowed_by_typed_text);

    let answer = complete(&format!("{MY_FUN}my_fun(1, <|>)"));
    assert_eq!(labels(&answer), vec!["y = ", "x = ", "..."]);
}

#[test]
fn test_formals_before_names_at_a_typed_argument() {
    let answer = complete(&format!("{MY_FUN}yy <- 1\nmy_fun(y<|>)"));
    let labels = labels(&answer);
    assert_eq!(labels[..3], ["y = ", "x = ", "..."]);
    assert!(labels.contains(&"yy"));
    assert!(labels.contains(&"TRUE"));
    assert!(answer.retry.narrowed_by_typed_text);
}

#[test]
fn test_names_and_no_formals_in_a_value() {
    let answer = complete(&format!("{MY_FUN}yy <- 1\nmy_fun(x = <|>)"));
    let labels = labels(&answer);
    assert!(!labels.contains(&"y = "));
    assert!(labels.contains(&"yy"));
}

#[test]
fn test_formal_items() {
    let answer = complete(&format!("{MY_FUN}my_fun(<|>)"));

    let y = item(&answer, "y = ");
    assert_eq!(y.kind, Some(CompletionItemKind::FIELD));
    assert_eq!(y.insert_text.as_deref(), Some("y = "));
    assert_eq!(y.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(y.filter_text.as_deref(), Some("y"));

    // An empty edit lets `...` be selected without inserting text.
    let dots = item(&answer, "...");
    let cursor = Position::new(1, 7);
    assert_eq!(
        dots.text_edit,
        Some(CompletionTextEdit::Edit(
            tower_lsp_server::ls_types::TextEdit {
                range: Range::new(cursor, cursor),
                new_text: String::new(),
            }
        ))
    );

    // Script functions have no package identity for parameter help.
    assert_eq!(
        resolve_request(y),
        Some(ResolveRequest::Parameter {
            name: "y".to_string(),
            callee: "my_fun".to_string(),
            topic: Some(CalleeTopic {
                name: "my_fun".to_string(),
                written_package: None,
            }),
        })
    );
    assert_eq!(documenting_packages(&answer, "y = "), None);
}

#[test]
fn test_non_syntactic_formal_is_quoted() {
    let answer = complete("f <- function(`a b`) 1\nf(<|>)");
    assert_eq!(labels(&answer), vec!["`a b` = "]);
}

#[test]
fn test_undescribed_callee_has_no_formals() {
    // This unsourced script is not visible to callee resolution.
    let mut fixture = Fixture::new();
    fixture.open("other.R", "my_fun <- function(y, x) x + y\n");
    let answer = fixture.complete("test.R", "my_fun(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

#[test]
fn test_alias_offers_the_functions_formals() {
    let answer = complete("my_fun <- function(y, x) x + y\nother <- my_fun\nother(<|>)");
    assert_eq!(labels(&answer), ["y = ", "x = "]);
}

const PKG_NAMESPACE: &str = "export(adist)\n";
const PKG_SOURCES: &[(&str, &str)] = &[("pkg.R", "adist <- function(x, y = NULL) NULL\n")];

#[test]
fn test_namespaced_callee_from_package_sources() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: PKG_NAMESPACE,
        sources: PKG_SOURCES,
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "pkg::adist(<|>)");
    assert_eq!(labels(&answer), vec!["x = ", "y = "]);
    assert!(answer.retry.packages_unsettled);

    assert_eq!(
        resolve_request(item(&answer, "x = ")),
        Some(ResolveRequest::Parameter {
            name: "x".to_string(),
            callee: "pkg::adist".to_string(),
            topic: Some(CalleeTopic {
                name: "adist".to_string(),
                written_package: Some("pkg".to_string()),
            }),
        })
    );
    assert_eq!(
        documenting_packages(&answer, "x = "),
        Some(vec![DocumentingPackage::Installed(fixture.package("pkg"))])
    );
}

#[test]
fn test_attached_callee_from_package_sources() {
    // `other` stays unsettled throughout; the answer doesn't consult it.
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: PKG_NAMESPACE,
            sources: PKG_SOURCES,
            ..Default::default()
        },
        LibraryPackage {
            name: "other",
            ..Default::default()
        },
    ]);

    let answer = fixture.complete("test.R", "library(pkg)\nadist(<|>)");
    assert_eq!(labels(&answer), vec!["x = ", "y = "]);
    assert!(answer.retry.packages_unsettled);

    fixture.settle("pkg");
    let answer = fixture.complete("test.R", "library(pkg)\nadist(<|>)");
    assert!(!answer.retry.packages_unsettled);
}

#[test]
fn test_unsettled_callee_package_without_formals_keeps_the_answer_incomplete() {
    // `pkg` is unsettled because the fixture leaves its facts outstanding.
    // A consulted package keeps the answer incomplete even when it supplies
    // no formals, since its pending work can still supply the callee.
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: PKG_NAMESPACE,
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "pkg::adist(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.retry.packages_unsettled);

    let answer = fixture.complete("test.R", "library(pkg)\nadist(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.retry.packages_unsettled);
}

#[test]
fn test_reexport_is_incomplete_until_its_source_settles() {
    // `source` stays unsettled until settled below (the fixture leaves its
    // facts outstanding), and its pending work can still supply the formals.
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "source",
            namespace: "export(foo)\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "reexport",
            namespace: "importFrom(source, foo)\nexport(foo)\n",
            ..Default::default()
        },
    ]);
    fixture.settle("reexport");

    let answer = fixture.complete("test.R", "library(reexport)\nfoo(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.retry.packages_unsettled);

    let answer = fixture.complete("test.R", "reexport::foo(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.retry.packages_unsettled);

    fixture.settle("source");
    let answer = fixture.complete("test.R", "library(reexport)\nfoo(<|>)");
    assert!(!answer.retry.packages_unsettled);
    let answer = fixture.complete("test.R", "reexport::foo(<|>)");
    assert!(!answer.retry.packages_unsettled);
}

#[test]
fn test_script_redefinition_of_a_sourced_package_function_has_no_package() {
    let mut fixture = Fixture::new();
    fixture.write("DESCRIPTION", "Package: pkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(foo)\n");
    fixture.write("R/foo.R", "foo <- function(pkg_arg) NULL\n");
    fixture.scan_workspace();

    let answer = fixture.complete(
        "script.R",
        "source(\"R/foo.R\")\nfoo <- function(local) local\nfoo(<|>)",
    );
    assert_eq!(labels(&answer), vec!["local = "]);
    assert_eq!(
        resolve_request(item(&answer, "local = ")),
        Some(ResolveRequest::Parameter {
            name: "local".to_string(),
            callee: "foo".to_string(),
            topic: Some(CalleeTopic {
                name: "foo".to_string(),
                written_package: None,
            }),
        })
    );
    assert_eq!(documenting_packages(&answer, "local = "), None);

    // Before the redefinition, the sourced package function applies.
    let answer = fixture.complete(
        "script.R",
        "source(\"R/foo.R\")\nfoo(<|>)\nfoo <- function(local) local\n",
    );
    assert_eq!(labels(&answer), vec!["pkg_arg = "]);
    assert_eq!(
        documenting_packages(&answer, "pkg_arg = "),
        Some(vec![DocumentingPackage::Workspace(fixture.package("pkg"))])
    );
}

#[test]
fn test_call_before_a_local_definition_has_the_attached_package() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(f)\n",
        sources: &[("f.R", "f <- function(pkg_arg) NULL\n")],
        ..Default::default()
    }]);

    let answer = fixture.complete(
        "test.R",
        "library(pkg)\ng <- function() {\n  f(<|>)\n  f <- function(x) 1\n}\n",
    );
    assert_eq!(labels(&answer), vec!["pkg_arg = "]);
    assert!(answer.retry.packages_unsettled);

    assert_eq!(
        documenting_packages(&answer, "pkg_arg = "),
        Some(vec![DocumentingPackage::Installed(fixture.package("pkg"))])
    );
}

#[test]
fn test_unsettled_export_pattern_package_makes_the_answer_incomplete() {
    // `foo` might match `pkg`'s export pattern once its sources arrive, and
    // `pkg` is unsettled (the fixture leaves its facts outstanding).
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "exportPattern(\"^[^.]\")\n",
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "library(pkg)\nfoo(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.retry.any());
}

#[test]
fn test_formal_data_round_trips() {
    let answer = complete(&format!("{MY_FUN}my_fun(<|>)"));
    let data: CompletionData =
        serde_json::from_value(item(&answer, "x = ").data.clone().unwrap()).unwrap();
    assert_eq!(data, CompletionData::Parameter {
        name: "x".to_string(),
        callee: "my_fun".to_string(),
        topic: Some(CalleeTopic {
            name: "my_fun".to_string(),
            written_package: None,
        }),
    });
}

#[test]
fn one_lookup_for_argument_values_and_formals() {
    let mut fixture = Fixture::new();
    reset_lookup_counts();
    let answer = fixture.complete("test.R", "my_fun <- function(x) x; my_fun(<|>)");
    assert_eq!(labels(&answer), ["x = "]);
    assert_eq!(lookup_counts().step_evaluations, 1);
}

/// Recognition looks the callee up to decide how a function completes at an
/// argument. The combined request reuses that lookup to build the items. A
/// host's separate `candidates()` call only has the owned context, so it looks
/// the callee up again if the items need it.
#[test]
fn test_callee_lookups_for_a_function_argument() {
    let combined = |code: &str| {
        let mut fixture = Fixture::new();
        reset_lookup_counts();
        fixture.complete("test.R", code);
        lookup_counts().step_evaluations
    };
    let split = |code: &str| {
        let mut fixture = Fixture::new();
        reset_lookup_counts();
        fixture.candidates("test.R", code);
        lookup_counts().step_evaluations
    };
    for (code, expected) in [
        ("mean <- function(x) x; mea<|>", (0, 0)),
        ("my_fun <- function(x) x; my_fun(my<|>)", (1, 2)),
        ("my_fun <- function(x) x; my_fun(<|>)", (1, 2)),
        ("my_fun <- function(x, y) x; 1 |> my_fun(my<|>)", (1, 2)),
        ("my_fun <- function(x, y) x; 1 |> my_fun(<|>)", (1, 2)),
        ("my_fun <- function(x) x; my_fun(1 + my<|>)", (1, 1)),
        ("my_fun <- function(x) x; my_fun(foo$my<|>)", (1, 2)),
        ("my_fun <- function(x) x; my_fun(pkg::my<|>)", (1, 1)),
        // Only the inner callee
        ("g <- f <- function(x) x; f(g(my<|>))", (1, 2)),
        // One lookup takes two steps
        ("lapply(xs, me<|>)", (2, 4)),
        ("debug(me<|>)", (2, 4)),
    ] {
        assert_eq!((combined(code), split(code)), expected, "{code}");
    }
}
