use oak_completion::CompletionData;
use oak_completion::ResolveTarget;
use oak_completion::resolve_target;
use oak_ide::DocumentingPackage;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionItemLabelDetails;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::InsertTextFormat;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::complete;
use crate::support::documenting_packages;
use crate::support::item;
use crate::support::labels;

/// The labels of the answer that aren't keywords or keyword snippets.
fn names(code: &str) -> Vec<String> {
    let answer = complete(code);
    answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| {
            !matches!(
                item.kind,
                Some(CompletionItemKind::KEYWORD) | Some(CompletionItemKind::SNIPPET)
            )
        })
        .map(|item| item.label.clone())
        .collect()
}

#[test]
fn test_keywords_where_a_name_can_go() {
    let answer = complete("<|>");
    let labels = labels(&answer);
    for keyword in ["TRUE", "NULL", "NA_character_", "function", "break"] {
        assert!(labels.contains(&keyword));
    }

    let keyword = item(&answer, "TRUE");
    assert_eq!(keyword.kind, Some(CompletionItemKind::KEYWORD));
    assert_eq!(
        keyword.label_details,
        Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("[keyword]".to_string()),
        })
    );

    let snippet = item(&answer, "fun");
    assert_eq!(snippet.kind, Some(CompletionItemKind::SNIPPET));
    assert_eq!(snippet.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(
        snippet.insert_text.as_deref(),
        Some("${1:name} <- function(${2:variables}) {\n\t${0}\n}")
    );

    let kinds: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| item.label == "for")
        .map(|item| item.kind)
        .collect();
    assert_eq!(kinds, vec![
        Some(CompletionItemKind::KEYWORD),
        Some(CompletionItemKind::SNIPPET)
    ]);
}

#[test]
fn test_nothing_after_a_complete_expression() {
    assert_eq!(labels(&complete("f()<|>")), Vec::<&str>::new());
    assert_eq!(labels(&complete("foo$<|>")), Vec::<&str>::new());
    assert_eq!(labels(&complete("x[\"<|>\"]")), Vec::<&str>::new());
}

#[test]
fn test_eager_top_level_sees_names_before_the_cursor() {
    assert_eq!(names("x <- 1\n<|>\ny <- 2"), vec!["x"]);
}

#[test]
fn test_lazy_function_body_sees_later_names() {
    let names = names("f <- function(a) {\n  inner <- 1\n  <|>\n}\nlater <- 1");
    assert_eq!(names, vec!["a", "inner", "f", "later"]);
}

#[test]
fn test_other_function_bodies_are_out_of_scope() {
    assert_eq!(names("f <- function() {\n  hidden <- 1\n}\n<|>"), vec!["f"]);
}

#[test]
fn test_dot_names_need_a_typed_dot() {
    assert_eq!(names(".hidden <- 1\nshown <- 2\n<|>"), vec!["shown"]);
    assert_eq!(names(".hidden <- 1\nshown <- 2\n.h<|>"), vec![
        "shown", ".hidden"
    ]);
}

#[test]
fn test_local_variable_item() {
    let answer = complete("x <- 1\n<|>");
    let x = item(&answer, "x");
    assert_eq!(x.kind, Some(CompletionItemKind::VARIABLE));
    assert_eq!(x.detail.as_deref(), Some("x"));
    assert_eq!(
        x.documentation,
        Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: "Defined in this document on line 1.".to_string(),
        }))
    );
    assert_eq!(resolve_target(x).unwrap(), None);

    let answer = complete("`a b` <- 1\n<|>");
    assert_eq!(item(&answer, "a b").insert_text.as_deref(), Some("`a b`"));
}

#[test]
fn test_local_function_item() {
    let answer = complete("f <- function(a, b = 2) 1\n<|>");
    let f = item(&answer, "f");
    assert_eq!(f.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(f.detail.as_deref(), Some("f(a, b = 2)"));
    assert_eq!(f.insert_text.as_deref(), Some("f($0)"));
    assert_eq!(f.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(
        f.command.as_ref().map(|command| command.command.as_str()),
        Some("editor.action.triggerParameterHints")
    );

    // Script functions have definition-site documentation, not package help to resolve.
    assert_eq!(resolve_target(f).unwrap(), None);

    let answer = complete("f <- function(a, b = 2) 1\ndebug(f<|>)");
    let f = item(&answer, "f");
    assert_eq!(f.insert_text.as_deref(), Some("f"));
    assert_eq!(f.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
}

#[test]
fn test_sourced_names_are_in_scope() {
    let mut fixture = Fixture::new();
    fixture.open("helpers.R", "helper <- function() 1\n");
    let answer = fixture.complete("test.R", "source(\"helpers.R\")\n<|>");
    let helper = item(&answer, "helper");
    assert_eq!(helper.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(
        helper.documentation,
        Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: format!(
                "Defined in `{}` on line 1.",
                fixture.project_dir().join("helpers.R").display()
            ),
        }))
    );
}

#[test]
fn test_attached_package_names() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(pkg_fun)\nexport(pkg_data)\n",
        sources: &[("pkg.R", "pkg_fun <- function(x) x\npkg_data <- 1\n")],
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "library(pkg)\n<|>");
    assert!(answer.incompleteness.unsettled_packages);

    let function = item(&answer, "pkg_fun");
    assert_eq!(function.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(
        function.label_details,
        Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("{pkg}".to_string()),
        })
    );
    assert_eq!(
        resolve_target(function).unwrap(),
        Some(ResolveTarget::Function {
            name: "pkg_fun".to_string()
        })
    );
    let pkg = vec![DocumentingPackage::Installed(fixture.package("pkg"))];
    assert_eq!(documenting_packages(&answer, "pkg_fun"), Some(pkg.clone()));

    let object = item(&answer, "pkg_data");
    assert_eq!(object.kind, Some(CompletionItemKind::STRUCT));
    assert_eq!(
        resolve_target(object).unwrap(),
        Some(ResolveTarget::Topic {
            name: "pkg_data".to_string()
        })
    );
    assert_eq!(documenting_packages(&answer, "pkg_data"), Some(pkg));
}

#[test]
fn test_unsettled_attached_package_without_names_is_incomplete() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "library(pkg)\n<|>");
    assert!(answer.incompleteness.unsettled_packages);

    // Workspace gating alone makes the answer incomplete once the package
    // has settled.
    fixture.settle("pkg");
    let answer = fixture.complete("test.R", "library(pkg)\n<|>");
    assert!(!answer.incompleteness.unsettled_packages);
    assert!(answer.incompleteness.is_incomplete());
}

#[test]
fn test_local_binding_shadows_a_package_export() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(shared)\n",
        sources: &[("pkg.R", "shared <- function() 1\n")],
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "library(pkg)\nshared <- 1\n<|>");
    let shared: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| &entry.item)
        .filter(|item| item.label == "shared")
        .collect();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].kind, Some(CompletionItemKind::VARIABLE));
    let data: CompletionData = serde_json::from_value(shared[0].data.clone().unwrap()).unwrap();
    assert_eq!(data, CompletionData::ScopeVariable {
        name: "shared".to_string()
    });
}
