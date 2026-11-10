use oak_completion::CompletionAnswer;
use oak_completion::CompletionData;
use oak_completion::Exactness;
use oak_completion::Fit;
use oak_completion::NameShape;
use oak_completion::Origin;
use oak_completion::PackageBuild;
use oak_completion::Reach;
use oak_completion::Relevance;
use oak_completion::ResolveTarget;
use oak_completion::Source;
use oak_completion::resolve_target;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::InsertTextFormat;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::Range;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::complete;
use crate::support::item;
use crate::support::labels;

const MY_FUN: &str = "my_fun <- function(y, x = 1, ...) x + y\n";

#[test]
fn test_only_formals_at_an_empty_argument() {
    let answer = complete(&format!("{MY_FUN}my_fun(<|>)"));
    assert_eq!(labels(&answer), vec!["y = ", "x = ", "..."]);
    assert!(!answer.incompleteness.workspace_tier);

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
    assert!(answer.incompleteness.workspace_tier);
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
        resolve_target(y).unwrap(),
        Some(ResolveTarget::Parameter {
            name: "y".to_string(),
            function: "my_fun".to_string(),
            package: None,
        })
    );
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

    // Callee descriptions do not follow aliases.
    let answer = complete("my_fun <- function(y, x) x + y\nother <- my_fun\nother(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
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
    assert!(answer.incompleteness.unsettled_packages);

    let Some(ResolveTarget::Parameter {
        name,
        function,
        package: Some(PackageBuild::Installed { name: package, .. }),
    }) = resolve_target(item(&answer, "x = ")).unwrap()
    else {
        panic!("expected a parameter of an installed package");
    };
    assert_eq!((name.as_str(), function.as_str()), ("x", "adist"));
    assert_eq!(package, "pkg");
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
    assert!(answer.incompleteness.unsettled_packages);

    fixture.settle("pkg");
    let answer = fixture.complete("test.R", "library(pkg)\nadist(<|>)");
    assert!(!answer.incompleteness.unsettled_packages);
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
    assert!(answer.incompleteness.unsettled_packages);

    let answer = fixture.complete("test.R", "library(pkg)\nadist(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.incompleteness.unsettled_packages);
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
    assert!(answer.incompleteness.unsettled_packages);

    let answer = fixture.complete("test.R", "reexport::foo(<|>)");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(answer.incompleteness.unsettled_packages);

    fixture.settle("source");
    let answer = fixture.complete("test.R", "library(reexport)\nfoo(<|>)");
    assert!(!answer.incompleteness.unsettled_packages);
    let answer = fixture.complete("test.R", "reexport::foo(<|>)");
    assert!(!answer.incompleteness.unsettled_packages);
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
        resolve_target(item(&answer, "local = ")).unwrap(),
        Some(ResolveTarget::Parameter {
            name: "local".to_string(),
            function: "foo".to_string(),
            package: None,
        })
    );

    // Before the redefinition, the sourced package function applies.
    let answer = fixture.complete(
        "script.R",
        "source(\"R/foo.R\")\nfoo(<|>)\nfoo <- function(local) local\n",
    );
    assert_eq!(labels(&answer), vec!["pkg_arg = "]);
    let Some(ResolveTarget::Parameter {
        package: Some(PackageBuild::Workspace { name: package, .. }),
        ..
    }) = resolve_target(item(&answer, "pkg_arg = ")).unwrap()
    else {
        panic!("expected a parameter of a workspace package");
    };
    assert_eq!(package, "pkg");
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
    assert!(answer.incompleteness.unsettled_packages);

    let Some(ResolveTarget::Parameter {
        package: Some(PackageBuild::Installed { name: package, .. }),
        ..
    }) = resolve_target(item(&answer, "pkg_arg = ")).unwrap()
    else {
        panic!("expected a parameter of an installed package");
    };
    assert_eq!(package, "pkg");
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
    assert!(answer.incompleteness.is_incomplete());
}

#[test]
fn test_formal_data_round_trips() {
    let answer = complete(&format!("{MY_FUN}my_fun(<|>)"));
    let data: CompletionData =
        serde_json::from_value(item(&answer, "x = ").data.clone().unwrap()).unwrap();
    assert_eq!(data, CompletionData::Parameter {
        name: "x".to_string(),
        function: "my_fun".to_string(),
        package: None,
    });
}

#[test]
fn test_host_replaces_the_formals_before_the_answer() {
    let mut fixture = Fixture::new();
    let mut candidates = fixture.candidates("test.R", &format!("{MY_FUN}my_fun(<|>)"));
    assert!(
        candidates
            .candidates
            .iter()
            .all(|candidate| candidate.source == Source::Formals)
    );

    // A host must remove static formals before adding a session's replacements.
    candidates
        .candidates
        .retain(|candidate| candidate.source != Source::Formals);
    let session = CompletionItem {
        label: "session = ".to_string(),
        kind: Some(CompletionItemKind::FIELD),
        ..Default::default()
    };
    let relevance = Relevance {
        fit: Fit::Specific,
        exact: Exactness::Partial,
        reach: Reach::Visible,
        shape: NameShape::Word,
        origin: Origin::Package,
    };
    candidates.push(Source::Host("call"), relevance, session);

    let answer = CompletionAnswer::new(candidates);
    assert_eq!(labels(&answer), vec!["session = "]);
}
