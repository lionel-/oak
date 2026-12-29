//! The namespace, file path and roxygen tag sources.

use oak_completion::CompletionData;
use oak_completion::ResolveRequest;
use oak_ide::DocumentingPackage;
use oak_scan::DbScan;
use oak_scan::list_libraries;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::InsertTextFormat;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::Range;
use tower_lsp_server::ls_types::TextEdit;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::complete;
use crate::support::documenting_packages;
use crate::support::item;
use crate::support::labels;
use crate::support::resolve_request;

fn pkg_fixture(sources: &'static [(&'static str, &'static str)]) -> Fixture {
    Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(fun)\nexport(obj)\n",
        sources,
        ..Default::default()
    }])
}

const PKG_SOURCES: &[(&str, &str)] =
    &[("pkg.R", "fun <- function(x) x\nobj <- 1\ninternal <- 2\n")];

#[test]
fn test_package_argument_values() {
    let mut fixture = pkg_fixture(PKG_SOURCES);
    for code in [
        "library(<|>)",
        "library(pk<|>)",
        "library(package = pk<|>)",
        "require(pk<|>)",
        "requireNamespace('pk<|>')",
        "loadNamespace(\"pk<|>\")",
        "library('pk<|>', character.only = TRUE)",
    ] {
        let answer = fixture.complete("test.R", code);
        assert_eq!((code, labels(&answer)), (code, vec!["pkg"]));
        let package = item(&answer, "pkg");
        assert_eq!(package.kind, Some(CompletionItemKind::MODULE));
        assert_eq!(package.insert_text.as_deref(), Some("pkg"));
        assert_eq!(
            resolve_request(package),
            Some(ResolveRequest::Package {
                name: "pkg".to_string()
            })
        );
    }
    for code in [
        "requireNamespace(pk<|>)",
        "library(pk<|>, character.only = TRUE)",
        "library <- function(package) NULL\nlibrary(pk<|>)",
    ] {
        let answer = fixture.complete("test.R", code);
        assert!(
            !answer
                .documented_items()
                .iter()
                .any(|entry| entry.item.kind == Some(CompletionItemKind::MODULE))
        );
    }
    fixture.mark_libraries_pending();
    assert!(
        fixture
            .complete("test.R", "library(<|>)")
            .retry
            .libraries_pending
    );
}

/// Accepting a package inserts the same text on the right of a native pipe as
/// in the call that R builds for it.
#[test]
fn test_native_pipes_insert_packages_like_ordinary_calls() {
    let mut fixture = pkg_fixture(PKG_SOURCES);
    for (piped, ordinary) in [
        (
            "x |> library(package = pk<|>)",
            "library(x, package = pk<|>)",
        ),
        ("x |> library(pk<|>, help = _)", "library(pk<|>, help = x)"),
        ("x |> library(<|>, help = _)", "library(<|>, help = x)"),
        (
            "TRUE |> library('pk<|>', character.only = _)",
            "library('pk<|>', character.only = TRUE)",
        ),
        (
            "x |> loadNamespace(\"pk<|>\", lib.loc = _)",
            "loadNamespace(\"pk<|>\", lib.loc = x)",
        ),
    ] {
        for code in [piped, ordinary] {
            let answer = fixture.complete("test.R", code);
            assert_eq!((code, labels(&answer)), (code, vec!["pkg"]));
            let package = item(&answer, "pkg");
            assert_eq!(package.insert_text.as_deref(), Some("pkg"));
            assert_eq!(package.text_edit, None);
        }
    }
    for code in [
        "x |> library(pk<|>)",
        "x %>% library(package = pk<|>)",
        "x |> library(package = pk<|>, _)",
        "x |> library(package = _<|>)",
    ] {
        assert!(!fixture.candidates("test.R", code).argument_values());
    }
}

/// The domain takes the request even with no installed packages, so a host
/// learns that from the candidates rather than from their values.
#[test]
fn test_argument_domain_taking_the_request_is_reported() {
    let mut fixture = Fixture::new();
    for code in ["library(<|>)", "library(\"<|>\")"] {
        let candidates = fixture.candidates("test.R", code);
        assert!(candidates.argument_values());
        assert!(candidates.candidates().is_empty());
    }
    for code in ["console_fn(<|>)", "fu<|>", "requireNamespace(pk<|>)"] {
        assert!(!fixture.candidates("test.R", code).argument_values());
    }
}

#[test]
fn test_package_arguments_use_the_files_environment() {
    let mut fixture = pkg_fixture(PKG_SOURCES);
    fixture.write("DESCRIPTION", "Package: workspacepkg\nVersion: 1.0.0\n");
    fixture.write("R/work.R", "work <- TRUE\n");
    fixture.write("nested/.Rprofile", "");
    fixture.write("nested/script.R", "");
    fixture.scan_workspace();
    fixture.db.reconcile_environments();
    let outer = fixture.open("script.R", "").environment(&fixture.db);
    let inner = fixture.open("nested/script.R", "").environment(&fixture.db);
    assert_ne!(outer, inner);
    let library = fixture.project_dir().with_file_name("library");
    fixture
        .db
        .resolve_environment(outer, list_libraries(vec![library]), None);
    fixture.db.resolve_environment(inner, Vec::new(), None);
    assert_eq!(labels(&fixture.complete("script.R", "library(<|>)")), vec![
        "pkg",
        "workspacepkg"
    ]);
    assert_eq!(
        labels(&fixture.complete("nested/script.R", "library(<|>)")),
        vec!["workspacepkg"]
    );
}

#[test]
fn test_namespace_exports() {
    let mut fixture = pkg_fixture(PKG_SOURCES);

    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(labels(&answer), vec!["fun", "obj"]);
    assert!(answer.retry.packages_unsettled);
    assert!(!answer.retry.narrowed_by_typed_text);
    assert!(answer.retry.any());

    fixture.settle("pkg");
    let answer = fixture.complete("test.R", "pkg::<|>");
    assert!(!answer.retry.any());

    let fun = item(&answer, "fun");
    assert_eq!(fun.kind, Some(CompletionItemKind::FUNCTION));
    assert_eq!(fun.insert_text.as_deref(), Some("fun($0)"));
    assert_eq!(
        resolve_request(fun),
        Some(ResolveRequest::Function {
            name: "fun".to_string()
        })
    );
    assert_eq!(
        documenting_packages(&answer, "fun"),
        Some(vec![DocumentingPackage::Installed(fixture.package("pkg"))])
    );

    assert_eq!(item(&answer, "obj").kind, Some(CompletionItemKind::STRUCT));

    let answer = fixture.complete("test.R", "pkg:::<|>");
    assert_eq!(labels(&answer), vec!["fun", "internal", "obj"]);
}

#[test]
fn test_namespace_before_sources_arrive() {
    // Exports are known from `NAMESPACE`, but not their kinds
    let mut fixture = pkg_fixture(&[]);
    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(labels(&answer), vec!["fun", "obj"]);
    assert_eq!(item(&answer, "fun").kind, Some(CompletionItemKind::STRUCT));
}

#[test]
fn test_namespace_of_unknown_package() {
    let answer = complete("nopkg::<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
    assert!(!answer.retry.packages_unsettled);
}

#[test]
fn test_namespace_added_in_front_of_an_existing_name() {
    let mut fixture = pkg_fixture(PKG_SOURCES);
    let answer = fixture.complete("test.R", "pkg::<|>fun");

    // The item for the name already there consumes it, and comes first
    assert_eq!(labels(&answer), vec!["fun", "obj"]);
    let fun = item(&answer, "fun");
    assert_eq!(fun.preselect, Some(true));
    assert_eq!(
        fun.text_edit,
        Some(CompletionTextEdit::Edit(TextEdit {
            range: Range::new(Position::new(0, 5), Position::new(0, 8)),
            new_text: "fun".to_string(),
        }))
    );

    // In front of an existing call, the edit also covers the `(`
    let answer = fixture.complete("test.R", "pkg::<|>fun()");
    assert_eq!(
        item(&answer, "fun").text_edit,
        Some(CompletionTextEdit::Edit(TextEdit {
            range: Range::new(Position::new(0, 5), Position::new(0, 9)),
            new_text: "fun(".to_string(),
        }))
    );
}

#[test]
fn test_file_paths() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    fixture.write("R/sub/inner.R", "");

    let answer = fixture.complete("test.R", "source('R/<|>')");
    assert_eq!(labels(&answer), vec!["sub/", "utils.R"]);
    assert_eq!(answer.retry, Default::default());

    let directory = item(&answer, "sub/");
    assert_eq!(directory.kind, Some(CompletionItemKind::FOLDER));
    assert_eq!(
        directory
            .command
            .as_ref()
            .map(|command| command.command.as_str()),
        Some("editor.action.triggerSuggest")
    );
    let file = item(&answer, "utils.R");
    assert_eq!(file.kind, Some(CompletionItemKind::FILE));
    assert_eq!(file.command, None);
    let data: CompletionData = serde_json::from_value(file.data.clone().unwrap()).unwrap();
    assert_eq!(data, CompletionData::File {
        path: fixture.project_dir().join("R").join("utils.R"),
    });
}

#[test]
fn test_file_paths_in_unclosed_string_at_end_of_file() {
    let mut fixture = Fixture::new();
    fixture.write("data.csv", "");
    fixture.write("R/utils.R", "");

    let answer = fixture.complete("test.R", "x <- 1\n\"dat<|>");
    assert_eq!(labels(&answer), vec!["R/", "data.csv"]);
}

#[test]
fn test_file_paths_ignore_text_after_cursor() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    fixture.write("R/sub/inner.R", "");

    let answer = fixture.complete("test.R", "source('R/<|>sub/')");
    assert_eq!(labels(&answer), vec!["sub/", "utils.R"]);
}

#[test]
fn test_file_paths_with_punctuation_last() {
    let mut fixture = Fixture::new();
    fixture.write("dir/_b", "");
    fixture.write("dir/.a", "");
    fixture.write("dir/c", "");

    let answer = fixture.complete("test.R", "'dir/<|>'");
    assert_eq!(labels(&answer), vec!["c", ".a", "_b"]);
}

#[test]
fn test_file_paths_with_invalid_escape() {
    // https://github.com/posit-dev/positron/issues/6584
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    let answer = fixture.complete("test.R", r#"".\R\<|>""#);
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

#[test]
fn test_triggered_in_string_answers_nothing() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");

    let answer = fixture.complete_triggered("test.R", "'R/<|>'", '$');
    assert_eq!(labels(&answer), Vec::<&str>::new());

    // The same position without a trigger lists the directory
    let answer = fixture.complete("test.R", "'R/<|>'");
    assert_eq!(labels(&answer), vec!["utils.R"]);
}

#[test]
fn test_subset_string_lists_no_file_paths() {
    let mut fixture = Fixture::new();
    fixture.write("R/utils.R", "");
    let answer = fixture.complete("test.R", "x[\"<|>\"]");
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

const TAGS: &str = r#"
- name: aliases
  description: >
    Add additional aliases to the topic.
  template: ' ${1:alias}'

- name: description
  template: "\n${1:A short description...}\n"

- name: export
"#;

fn roxygen_fixture() -> Fixture {
    Fixture::with_library(&[LibraryPackage {
        name: "roxygen2",
        roxygen_tags: Some(TAGS),
        ..Default::default()
    }])
}

#[test]
fn test_roxygen_tags() {
    let mut fixture = roxygen_fixture();
    let answer = fixture.complete("test.R", "#' @<|>\nf <- function() 1");
    assert_eq!(labels(&answer), vec!["aliases", "description", "export"]);
    assert_eq!(answer.retry, Default::default());

    let aliases = item(&answer, "aliases");
    assert_eq!(aliases.insert_text.as_deref(), Some("aliases ${1:alias}"));
    assert_eq!(aliases.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(aliases.detail.as_deref(), Some("roxygen @aliases (R)"));
    assert_eq!(
        aliases.documentation,
        Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: "Add additional aliases to the topic.\n".to_string(),
        }))
    );
    assert_eq!(resolve_request(aliases), None);

    // Each line of the template continues the roxygen comment
    assert_eq!(
        item(&answer, "description").insert_text.as_deref(),
        Some("description\n#' ${1:A short description...}\n#' ")
    );

    let export = item(&answer, "export");
    assert_eq!(export.insert_text.as_deref(), Some("export"));
    assert_eq!(export.insert_text_format, None);

    // A typed tag ranks an exact match first
    let answer = fixture.complete("test.R", "#' @export<|>");
    assert_eq!(labels(&answer)[0], "export");
}

#[test]
fn test_roxygen_without_a_tag() {
    let mut fixture = roxygen_fixture();
    let answer = fixture.complete("test.R", "#' @param x<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

#[test]
fn test_roxygen_without_roxygen2() {
    let answer = complete("#' @<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

#[test]
fn unidentified_environment_keeps_package_completions() {
    let mut fixture = pkg_fixture(PKG_SOURCES);
    for code in ["with(df, library(pk<|>))", "evalq(library(pk<|>), e)"] {
        let answer = fixture.complete("test.R", code);
        assert_eq!(labels(&answer), vec!["pkg"]);
        assert_eq!(item(&answer, "pkg").kind, Some(CompletionItemKind::MODULE));
    }
}
