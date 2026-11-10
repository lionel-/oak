//! Ports of the tests in
//! `crates/ark/src/lsp/completions/sources/unique/namespace.rs`. Each test
//! keeps the name of the Ark test it ports.
//!
//! A synthetic installed `utils` provides the tested `NAMESPACE` entries.
//! Its sources are unavailable, matching Ark's installed-R fixture.

use oak_completion::ContextKind;
use oak_completion::PackageBuild;
use oak_completion::ResolveTarget;
use oak_completion::resolve_target;
use oak_scan::DbScan;
use oak_scan::SuppliedFacts;
use tower_lsp_server::ls_types::CompletionItemKind;

use super::kind_at;
use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::item;
use crate::support::labels;

fn utils_fixture() -> Fixture {
    Fixture::with_library(&[LibraryPackage {
        name: "utils",
        namespace: "export(adist)\nexport(osVersion)\nS3method(as.bibentry, bibentry)\n",
        ..Default::default()
    }])
}

fn installed_name(package: &Option<PackageBuild>) -> Option<&str> {
    match package {
        Some(PackageBuild::Installed { name, .. }) => Some(name),
        _ => None,
    }
}

#[test]
fn test_namespace_completions_after_colons() {
    let mut fixture = utils_fixture();

    let answer = fixture.complete("test.R", "utils::<|>");
    let labels = labels(&answer);
    assert!(labels.contains(&"adist"));
    assert!(answer.incompleteness.unsettled_packages);

    // Registering an S3 method does not export it.
    assert!(!labels.contains(&"as.bibentry.bibentry"));

    // Without fetched sources, internal names are unknown. Exports remain available.
    let answer = fixture.complete("test.R", "utils:::<|>");
    item(&answer, "adist");
    assert!(answer.incompleteness.unsettled_packages);

    // The client filters namespace items. Typed text does not restrict the answer.
    let answer = fixture.complete("test.R", "utils::bl<|>ah");
    item(&answer, "adist");
    assert!(answer.incompleteness.unsettled_packages);
}

// Oak's topic target identifies a package by `PackageBuild`, not just its name.
#[test]
fn test_namespace_object_resolves_to_topic() {
    let mut fixture = utils_fixture();

    // Without sources, exports have unknown kinds and resolve by help topic.
    let answer = fixture.complete("test.R", "utils::<|>");
    let os_version = item(&answer, "osVersion");
    assert_eq!(os_version.kind, Some(CompletionItemKind::STRUCT));
    let Some(ResolveTarget::Topic {
        name,
        package: PackageBuild::Installed { name: package, .. },
    }) = resolve_target(os_version).unwrap()
    else {
        panic!("expected a topic of an installed package");
    };
    assert_eq!((name.as_str(), package.as_str()), ("osVersion", "utils"));
}

#[test]
fn test_lazy_data_object_resolves_to_topic() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        ..Default::default()
    }]);
    let package = fixture.package("pkg");
    // A host supplies lazy data with the package's facts, which settles it.
    fixture.db.set_package_facts(package, SuppliedFacts {
        lazy_data: Some(vec![String::from("mtcars")]),
        ..Default::default()
    });

    let answer = fixture.complete("test.R", "pkg::<|>");
    assert_eq!(labels(&answer), vec!["mtcars"]);
    assert!(!answer.incompleteness.unsettled_packages);
    let mtcars = &answer.items[0];
    assert_eq!(mtcars.kind, Some(CompletionItemKind::STRUCT));
    let Some(ResolveTarget::Topic {
        name,
        package: PackageBuild::Installed { name: package, .. },
    }) = resolve_target(mtcars).unwrap()
    else {
        panic!("expected a topic of an installed package");
    };
    assert_eq!((name.as_str(), package.as_str()), ("mtcars", "pkg"));

    let answer = fixture.complete("test.R", "pkg:::<|>");
    assert_eq!(labels(&answer), Vec::<&str>::new());
}

#[test]
fn test_workspace_package_doesnt_depend_on_sources() {
    let mut fixture = Fixture::new();
    fixture.write("DESCRIPTION", "Package: mypkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(f)\n");
    fixture.write("R/f.R", "f <- function() NULL\n");
    fixture.scan_workspace();

    let answer = fixture.complete("test.R", "mypkg::<|>");
    assert!(!answer.incompleteness.unsettled_packages);
    assert_eq!(labels(&answer), vec!["f"]);
    assert_eq!(answer.items[0].kind, Some(CompletionItemKind::FUNCTION));
}

// Ark's word/operator sort prefixes put `f` and `x` before `%op%`. Oak's
// answer has that order and uses each item's rank as `sort_text`.
#[test]
fn test_library_package_items_take_kinds_from_sources() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "pkg",
        namespace: "export(f, x, `%op%`)\n",
        sources: &[(
            "f.R",
            "f <- function() NULL\nx <- 1\n`%op%` <- function(a, b) NULL\n",
        )],
        ..Default::default()
    }]);

    let answer = fixture.complete("test.R", "pkg::<|>");
    assert!(answer.incompleteness.unsettled_packages);
    assert_eq!(labels(&answer), vec!["f", "x", "%op%"]);

    let sort_texts: Vec<_> = answer
        .items
        .iter()
        .map(|item| item.sort_text.as_deref())
        .collect();
    assert_eq!(sort_texts, vec![Some("0"), Some("1"), Some("2")]);

    let kinds: Vec<_> = answer.items.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, vec![
        Some(CompletionItemKind::FUNCTION),
        Some(CompletionItemKind::STRUCT),
        Some(CompletionItemKind::FUNCTION),
    ]);

    let Some(ResolveTarget::Function { name, package }) = resolve_target(&answer.items[0]).unwrap()
    else {
        panic!("expected a function");
    };
    assert_eq!(name, "f");
    assert_eq!(installed_name(&package), Some("pkg"));
}

#[test]
fn test_expression_after_colon_colon_doesnt_result_in_completions() {
    assert!(!matches!(
        kind_at("base::+<|>"),
        Some(ContextKind::Namespace { .. })
    ));
}

#[test]
fn test_empty_set_of_completions_when_not_at_end_of_colons() {
    assert_eq!(kind_at("base:<|>:ab"), None);
    assert_eq!(kind_at("base:<|>::ab"), None);
    assert_eq!(kind_at("base::<|>:ab"), None);
}
