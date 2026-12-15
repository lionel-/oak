//! Documentation targets carried by candidates and answers.

use oak_completion::CompletionAnswer;
use oak_completion::ItemDocumentation;
use oak_completion::PackageDocumentation;
use oak_completion::Source;
use oak_db::Package;
use oak_ide::DocumentationTarget;
use oak_ide::DocumentingPackage;
use oak_ide::documentation_target;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::range;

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
    package_documentation_in(fixture, "test.R", code, source, label)
}

fn package_documentation_in(
    fixture: &mut Fixture,
    name: &str,
    code: &str,
    source: Source,
    label: &str,
) -> Option<PackageDocumentation> {
    item_documentation_in(fixture, name, code, source, label)
        .package()
        .cloned()
}

fn item_documentation_in(
    fixture: &mut Fixture,
    name: &str,
    code: &str,
    source: Source,
    label: &str,
) -> ItemDocumentation {
    let candidates = fixture.candidates(name, code);
    let found = candidates
        .candidates()
        .iter()
        .find(|candidate| candidate.source == source && candidate.item.label == label);
    match found {
        Some(candidate) => candidate.documentation.clone(),
        None => panic!("no candidate {label:?} from {source:?} in {code:?}"),
    }
}

fn workspace_package(fixture: &mut Fixture) -> Package {
    let file = fixture.open("R/b.R", "");
    match file.package(&fixture.db) {
        Some(package) => package,
        None => panic!("`R/b.R` isn't in a workspace package"),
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
            .package()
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

#[test]
fn mixed_reexport_completions_list_both_owners() {
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "donor",
            namespace: "export(helper)",
            sources: &[("d.R", "helper <- function(x) x")],
            ..Default::default()
        },
        LibraryPackage {
            name: "relay",
            namespace: "importFrom(donor, helper)\nexport(helper)",
            sources: &[("r.R", "if (flag) helper <- function(y) y")],
            ..Default::default()
        },
    ]);
    for (code, source) in [
        ("relay::<|>", Source::Namespace),
        ("library(relay)\nhel<|>", Source::Names),
    ] {
        let owners = [fixture.package("relay"), fixture.package("donor")];
        assert_eq!(
            packages(documentation(&mut fixture, code, source, "helper")),
            installed(&owners)
        );
    }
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

/// A package name at `library(|)` carries the package itself, for its
/// overview page, and its route finds the target again.
#[test]
fn test_package_names_carry_their_package() {
    let mut fixture = library();
    let pkg = fixture.package("pkg");

    let code = "library(pk<|>)";
    let Some(documentation) =
        package_documentation(&mut fixture, code, Source::ArgumentValues, "pkg")
    else {
        panic!("no documentation for `pkg` in {code:?}");
    };
    assert_eq!(
        documentation.target.packages(),
        installed(&[pkg]).as_slice()
    );

    let file = fixture.open("test.R", "library(pk)");
    let target = documentation.route.target(&fixture.db, file);
    assert_eq!(target, Some(documentation.target));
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

/// A script definition has no package help, and the session's function of
/// the same name is unrelated, so its items keep their documentation. Like
/// signature help, this holds when static analysis can't describe the value.
#[test]
fn test_script_definitions_keep_their_documentation() {
    let mut fixture = library();
    let keep = |fixture: &mut Fixture, code, source, label| {
        item_documentation_in(fixture, "test.R", code, source, label)
    };

    let code = "mean <- function(x) x\nmean(<|>)";
    assert_eq!(
        keep(&mut fixture, code, Source::Formals, "x = "),
        ItemDocumentation::Undocumented
    );

    let code = "mean <- function(x) x\nmea<|>";
    assert_eq!(
        keep(&mut fixture, code, Source::Names, "mean"),
        ItemDocumentation::Undocumented
    );

    let code = "adder <- make_adder(1)\nadd<|>";
    assert_eq!(
        keep(&mut fixture, code, Source::Names, "adder"),
        ItemDocumentation::Undocumented
    );
}

/// Match hover's refusal to use package help for script or function-local
/// definitions that shadow an export. The session must not document them
/// either.
#[test]
fn test_shadowing_definitions_keep_their_documentation() {
    let mut fixture = library();

    let code = "library(pkg)\nfun <- function() 1\nfu<|>";
    assert_eq!(
        item_documentation_in(&mut fixture, "test.R", code, Source::Names, "fun"),
        ItemDocumentation::Undocumented
    );

    let code = "library(pkg)\nf <- function() {\n  fun <- 1\n  fu<|>\n}";
    assert_eq!(
        item_documentation_in(&mut fixture, "test.R", code, Source::Names, "fun"),
        ItemDocumentation::Undocumented
    );
}

/// Items without static bindings, such as keywords, leave documentation to
/// the host.
#[test]
fn test_keywords_leave_documentation_to_the_host() {
    let mut fixture = library();
    let code = "i<|>";
    assert_eq!(
        item_documentation_in(&mut fixture, "test.R", code, Source::Keywords, "if"),
        ItemDocumentation::Unknown
    );
}

/// Completion and hover use the defining package's help. The saved route
/// resolves to the same target.
#[test]
fn test_workspace_package_definitions_carry_their_package() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(helper_fn)\n");
    fixture.write("R/a.R", "helper_fn <- function() 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();
    let wspkg = workspace_package(&mut fixture);

    let Some(documentation) = package_documentation_in(
        &mut fixture,
        "R/b.R",
        "helper<|>",
        Source::Names,
        "helper_fn",
    ) else {
        panic!("no documentation for `helper_fn`");
    };
    assert_eq!(documentation.target.packages(), &[
        DocumentingPackage::Workspace(wspkg)
    ]);
    let file = fixture.open("R/b.R", "helper");
    assert_eq!(
        documentation.route.target(&fixture.db, file),
        Some(documentation.target)
    );
}

/// The unconditional definition of `fun()` in `wspkg` shadows the import
/// from `pkg`, so the candidate carries `wspkg`'s documentation target.
#[test]
fn test_workspace_definition_shadowing_an_attached_export_carries_its_package() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "import(pkg)\nexport(fun)\n");
    fixture.write("R/a.R", "fun <- function(z) z\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();
    let wspkg = workspace_package(&mut fixture);

    let documentation =
        package_documentation_in(&mut fixture, "R/b.R", "fu<|>", Source::Names, "fun");
    assert_eq!(
        packages(documentation.map(|documentation| documentation.target)),
        vec![DocumentingPackage::Workspace(wspkg)]
    );
}

/// A function-local definition is not a namespace definition, even in a
/// package file. Like hover, completion gives it no package-help target.
#[test]
fn test_local_definitions_in_package_files_carry_none() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(outer)\n");
    fixture.write("R/a.R", "outer <- function() 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    let code = "f <- function() {\n  local_fn <- function() 2\n  local_<|>\n}";
    assert_eq!(
        package_documentation_in(&mut fixture, "R/b.R", code, Source::Names, "local_fn"),
        None
    );
}

/// Like hover, completion gives package-help targets only to function
/// definitions.
#[test]
fn test_workspace_package_object_definitions_carry_none() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(helper_obj)\n");
    fixture.write("R/a.R", "helper_obj <- 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    assert_eq!(
        package_documentation_in(
            &mut fixture,
            "R/b.R",
            "helper<|>",
            Source::Names,
            "helper_obj"
        ),
        None
    );
}

/// Workspace-tier items keep their "Defined in" text, whether the
/// definition is in a namespace file or not: a session object of the same
/// name may be unrelated, as with a package's `tests/helper.R`.
#[test]
fn test_workspace_tier_definitions_keep_their_documentation() {
    let mut fixture = Fixture::new();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "");
    fixture.write("R/a.R", "helper_ns <- function() 1\n");
    fixture.write("tests/helper.R", "helper_test <- function() 1\n");
    fixture.scan_workspace();

    let documentation = |fixture: &mut Fixture, label| {
        item_documentation_in(fixture, "scratch.R", "helper<|>", Source::Workspace, label)
    };
    assert_eq!(
        documentation(&mut fixture, "helper_ns"),
        ItemDocumentation::Undocumented
    );
    assert_eq!(
        documentation(&mut fixture, "helper_test"),
        ItemDocumentation::Undocumented
    );
}

/// Without a competing supplier, a conditional definition is the only
/// binding R can find, so completion and hover both use its package.
#[test]
fn test_conditional_definition_alone_carries_its_package() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "base",
        sources: &[("base.R", "")],
        ..Default::default()
    }]);
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(g)\n");
    fixture.write("R/a.R", "if (cond) f <- function(x) x\n");
    fixture.write("R/b.R", "g <- function() f()\n");
    fixture.scan_workspace();
    let wspkg = workspace_package(&mut fixture);

    let file = fixture.open("R/b.R", "g <- function() f()\n");
    let hover = documentation_target(&fixture.db, file, range(16, 17))
        .package_target()
        .cloned();
    let completion = package_documentation_in(
        &mut fixture,
        "R/b.R",
        "g <- function() f<|>",
        Source::Names,
        "f",
    )
    .map(|documentation| documentation.target);
    assert_eq!(packages(completion.clone()), vec![
        DocumentingPackage::Workspace(wspkg)
    ]);
    assert_eq!(completion, hover);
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
    // Both bindings are packages', so the session may still document it.
    assert_eq!(
        item_documentation_in(&mut fixture, "test.R", code, Source::Names, "shared"),
        ItemDocumentation::Unknown
    );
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

/// When the conditional definition does not run, the imported function can
/// supply the name. Completion still uses the definition's package because
/// visible bindings are not flow-sensitive.
#[test]
fn test_conditional_definition_beside_import_of_other_package_carries_its_package() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "importFrom(inner, helper)\n");
    fixture.write("R/a.R", "if (cond) helper <- function() 1\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    let candidates = fixture.candidates("R/b.R", "hel<|>");
    let Some(candidate) = candidates
        .candidates()
        .iter()
        .find(|candidate| candidate.source == Source::Names && candidate.item.label == "helper")
    else {
        panic!("no candidate `helper`");
    };
    let wspkg = workspace_package(&mut fixture);
    let target = candidate
        .documentation
        .package()
        .map(|documentation| documentation.target.clone());
    assert_eq!(packages(target), vec![DocumentingPackage::Workspace(wspkg)]);
}

/// A script that sources a package file shadows the attached export with
/// the sourced definition, in hover and completion alike.
#[test]
fn test_sourced_definition_beside_an_export_carries_its_package() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(fun)\n");
    fixture.write("R/a.R", "fun <- function(z) z\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();
    let wspkg = workspace_package(&mut fixture);

    let code = "library(pkg)\nsource(\"R/a.R\")\nfun()\n";
    let offset = (code.len() - "fun()\n".len()) as u32;
    let file = fixture.open("script.R", code);
    let hover = documentation_target(&fixture.db, file, range(offset, offset + 3))
        .package_target()
        .cloned();
    let completion = package_documentation_in(
        &mut fixture,
        "script.R",
        "library(pkg)\nsource(\"R/a.R\")\nfu<|>",
        Source::Names,
        "fun",
    )
    .map(|documentation| documentation.target);
    assert_eq!(packages(completion.clone()), vec![
        DocumentingPackage::Workspace(wspkg)
    ]);
    assert_eq!(completion, hover);
}
