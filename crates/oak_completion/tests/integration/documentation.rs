//! Documentation targets carried by candidates and answers.

use oak_completion::CompletionAnswer;
use oak_completion::PackageDocumentation;
use oak_completion::Source;
use oak_db::Package;
use oak_ide::DocumentationTarget;
use oak_ide::DocumentingPackage;

use crate::support::Fixture;
use crate::support::LibraryPackage;

fn library() -> Fixture {
    Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: "export(fun)\nexport(obj)\n",
            sources: &[("pkg.R", "fun <- function(x, y) x\nobj <- 1\n")],
            ..Default::default()
        },
        LibraryPackage {
            name: "inner",
            namespace: "export(helper)\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "outer",
            namespace: "importFrom(inner, helper)\nexport(helper)\n",
            ..Default::default()
        },
    ])
}

fn documentation(
    fixture: &mut Fixture,
    code: &str,
    source: Source,
    label: &str,
) -> Option<DocumentationTarget> {
    package_documentation(fixture, code, source, label).map(|documentation| documentation.target)
}

fn package_documentation(
    fixture: &mut Fixture,
    code: &str,
    source: Source,
    label: &str,
) -> Option<PackageDocumentation> {
    let candidates = fixture.candidates("test.R", code);
    let found = candidates
        .candidates
        .into_iter()
        .find(|candidate| candidate.source == source && candidate.item.label == label);
    match found {
        Some(candidate) => candidate.documentation,
        None => panic!("no candidate {label:?} from {source:?} in {code:?}"),
    }
}

fn installed(packages: &[Package]) -> Vec<DocumentingPackage> {
    packages
        .iter()
        .map(|package| DocumentingPackage::Installed(*package))
        .collect()
}

fn packages(target: Option<DocumentationTarget>) -> Vec<DocumentingPackage> {
    match target {
        Some(target) => target.packages().to_vec(),
        None => panic!("expected a documentation target"),
    }
}

fn answer_documentation<'a>(
    answer: &'a CompletionAnswer,
    label: &str,
) -> Option<&'a DocumentationTarget> {
    let found = answer
        .documented_items()
        .iter()
        .find(|documented| documented.item.label == label);
    match found {
        Some(documented) => documented
            .documentation
            .as_ref()
            .map(|documentation| &documentation.target),
        None => panic!("no item {label:?}"),
    }
}

#[test]
fn test_attached_names_carry_their_package() {
    let mut fixture = library();
    let pkg = fixture.package("pkg");

    let code = "library(pkg)\nfu<|>";
    let target = documentation(&mut fixture, code, Source::Names, "fun");
    assert_eq!(packages(target), installed(&[pkg]));

    let target = documentation(&mut fixture, code, Source::Names, "obj");
    assert_eq!(packages(target), installed(&[pkg]));
}

#[test]
fn test_answer_aligns_documentation_with_items() {
    let mut fixture = library();
    let pkg = fixture.package("pkg");

    let answer = fixture.complete("test.R", "library(pkg)\nlocal_value <- 1\n<|>");

    // Use `obj` because the keyword source also has a `fun` snippet.
    let obj = answer_documentation(&answer, "obj").unwrap();
    assert_eq!(obj.packages(), installed(&[pkg]).as_slice());
    assert_eq!(answer_documentation(&answer, "local_value"), None);
    assert_eq!(answer_documentation(&answer, "if"), None);

    let items: Vec<_> = answer
        .documented_items()
        .iter()
        .map(|entry| entry.item.clone())
        .collect();
    let (parts, _) = answer.into_parts();
    let parts_items: Vec<_> = parts
        .into_iter()
        .map(|documented| documented.item)
        .collect();
    assert_eq!(parts_items, items);
}

#[test]
fn test_namespace_names_carry_their_package() {
    let mut fixture = library();
    let pkg = fixture.package("pkg");

    let target = documentation(&mut fixture, "pkg::<|>", Source::Namespace, "fun");
    assert_eq!(packages(target), installed(&[pkg]));
}

#[test]
fn test_reexport_lists_defining_package_first() {
    let mut fixture = library();
    let inner = fixture.package("inner");
    let outer = fixture.package("outer");

    let target = documentation(&mut fixture, "outer::<|>", Source::Namespace, "helper");
    assert_eq!(packages(target), installed(&[inner, outer]));

    let code = "library(outer)\nhel<|>";
    let target = documentation(&mut fixture, code, Source::Names, "helper");
    assert_eq!(packages(target), installed(&[inner, outer]));
}

/// Each source's route finds its target again. A callee's route survives
/// typing after the callee but not an edit before it.
#[test]
fn test_routes_find_targets_again() {
    let mut fixture = library();
    for (code, source, label) in [
        ("outer::<|>", Source::Namespace, "helper"),
        ("library(outer)\nhel<|>", Source::Names, "helper"),
        ("library(pkg)\nfun(<|>)", Source::Formals, "x = "),
    ] {
        let Some(documentation) = package_documentation(&mut fixture, code, source, label) else {
            panic!("no documentation for {label:?} in {code:?}");
        };
        let file = fixture.open("test.R", &code.replace("<|>", ""));
        let target = documentation.route.target(&fixture.db, file);
        assert_eq!(target, Some(documentation.target));
    }

    let code = "library(pkg)\nfun(<|>)";
    let Some(documentation) = package_documentation(&mut fixture, code, Source::Formals, "x = ")
    else {
        panic!("no documentation for formals in {code:?}");
    };
    let file = fixture.open("test.R", "library(pkg)\nfun(x = 1)");
    let target = documentation.route.target(&fixture.db, file);
    assert_eq!(target, Some(documentation.target));
    let file = fixture.open("test.R", "library(pkg)\n\nfun()");
    assert_eq!(documentation.route.target(&fixture.db, file), None);
}

#[test]
fn test_formals_carry_callee_package() {
    let mut fixture = library();
    let pkg = fixture.package("pkg");

    let code = "library(pkg)\nfun(<|>)";
    let target = documentation(&mut fixture, code, Source::Formals, "x = ");
    assert_eq!(packages(target), installed(&[pkg]));

    let target = documentation(&mut fixture, "pkg::fun(<|>)", Source::Formals, "y = ");
    assert_eq!(packages(target), installed(&[pkg]));
}

#[test]
fn test_script_definitions_carry_none() {
    let mut fixture = library();

    let code = "my_fun <- function(a) a\nmy_fun(<|>)";
    assert_eq!(
        documentation(&mut fixture, code, Source::Formals, "a = "),
        None
    );

    let code = "my_fun <- function(a) a\nmy_<|>";
    assert_eq!(
        documentation(&mut fixture, code, Source::Names, "my_fun"),
        None
    );
}

/// Match hover's refusal to use package help for script or function-local
/// definitions that shadow an export.
#[test]
fn test_shadowing_definitions_carry_none() {
    let mut fixture = library();

    let code = "library(pkg)\nfun <- function() 1\nfu<|>";
    assert_eq!(
        documentation(&mut fixture, code, Source::Names, "fun"),
        None
    );

    let code = "library(pkg)\nf <- function() {\n  fun <- 1\n  fu<|>\n}";
    assert_eq!(
        documentation(&mut fixture, code, Source::Names, "fun"),
        None
    );
}

/// Visible-name completion withholds help for all definition bindings because
/// they are not flow-sensitive. This includes workspace namespace definitions
/// that hover can resolve to the workspace package.
#[test]
fn test_workspace_package_definitions_carry_none() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(helper_fn)\n");
    fixture.write("R/a.R", "helper_fn <- function() 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    let candidates = fixture.candidates("R/b.R", "helper<|>");
    let Some(candidate) = candidates
        .candidates
        .into_iter()
        .find(|candidate| candidate.source == Source::Names && candidate.item.label == "helper_fn")
    else {
        panic!("no candidate `helper_fn`");
    };
    assert_eq!(candidate.documentation, None);
}

/// Even with unconditional `library()` calls, visible-name completion withholds
/// help for names exported by both packages because its bindings are not
/// flow-sensitive. A name exported by only one package keeps its target.
#[test]
fn test_name_exported_by_two_attached_packages_carries_none() {
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "one",
            namespace: "export(shared)\nexport(only_one)\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "two",
            namespace: "export(shared)\n",
            ..Default::default()
        },
    ]);
    let one = fixture.package("one");

    let code = "library(one)\nlibrary(two)\n<|>";
    assert_eq!(
        documentation(&mut fixture, code, Source::Names, "shared"),
        None
    );
    let target = documentation(&mut fixture, code, Source::Names, "only_one");
    assert_eq!(packages(target), installed(&[one]));
}

/// A package without sources may supply any name matching its `exportPattern()`.
/// If it comes before an explicit export in lookup order, completion withholds
/// that export's help. Lookup checks the last attached package first, so
/// attaching the pattern package first leaves the explicit export's target intact.
#[test]
fn test_pattern_package_without_sources_withholds_later_exports() {
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: "export(fun)\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "pattern",
            namespace: "exportPattern(\"^f\")\n",
            ..Default::default()
        },
    ]);
    let pkg = fixture.package("pkg");

    let code = "library(pkg)\nlibrary(pattern)\nfu<|>";
    assert_eq!(
        documentation(&mut fixture, code, Source::Names, "fun"),
        None
    );

    let code = "library(pattern)\nlibrary(pkg)\nfu<|>";
    let target = documentation(&mut fixture, code, Source::Names, "fun");
    assert_eq!(packages(target), installed(&[pkg]));
}

/// A conditional definition may leave the imported function in place, so
/// neither package's page is offered, as hover offers none.
#[test]
fn test_definition_beside_import_of_other_package_carries_none() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "importFrom(inner, helper)\n");
    fixture.write("R/a.R", "if (cond) helper <- function() 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    let candidates = fixture.candidates("R/b.R", "hel<|>");
    let Some(candidate) = candidates
        .candidates
        .into_iter()
        .find(|candidate| candidate.source == Source::Names && candidate.item.label == "helper")
    else {
        panic!("no candidate `helper`");
    };
    assert_eq!(candidate.documentation, None);
}
