//! Enclosing-call information and host-supplied formals.

use oak_completion::CalleeTopic;
use oak_completion::Candidate;
use oak_completion::Candidates;
use oak_completion::CompletionData;
use oak_completion::EnclosingCall;
use oak_completion::ItemDocumentation;
use oak_completion::RetryReasons;
use oak_completion::Source;
use oak_ide::BindingOwner;
use oak_ide::DocumentingPackage;
use oak_ide::documentation_target;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::range;

/// `pkg::fun()` has static formals, and `pkg::none()` has none. `nosrc::helper()` has a documentation
/// target but no sources from which to read formals. With no sources or
/// export names, `base` supplies guessed targets for unknown bare names.
fn library() -> Fixture {
    Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: "export(fun)\nexport(none)\n",
            sources: &[(
                "pkg.R",
                "fun <- function(x, y) x\nnone <- function() NULL\n",
            )],
            ..Default::default()
        },
        LibraryPackage {
            name: "nosrc",
            namespace: "export(helper)\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "base",
            ..Default::default()
        },
    ])
}

fn packages(names: &[&str]) -> BindingOwner {
    BindingOwner::Packages(names.iter().map(|name| name.to_string()).collect())
}

#[test]
fn test_supplied_formals_are_ignored_when_static_formals_are_known() {
    let mut fixture = library();
    for code in ["library(pkg)\nfun(<|>)", "pkg::fun(<|>)"] {
        let Some(call) = fixture.enclosing_call("test.R", code) else {
            panic!("expected an enclosing call in {code:?}");
        };
        assert_eq!(call.owner, packages(&["pkg"]));
        assert!(!call.accepts_supplied_formals());
        assert_eq!(fixture.supplied_formals("test.R", code, &["z"]), vec![]);
    }
}

/// Known empty formals are static formals, unlike unknown ones, so a host
/// supplies none.
#[test]
fn test_supplied_formals_are_ignored_when_static_formals_are_empty() {
    let mut fixture = library();
    for code in ["library(pkg)\nnone(<|>)", "pkg::none(<|>)"] {
        let Some(call) = fixture.enclosing_call("test.R", code) else {
            panic!("expected an enclosing call in {code:?}");
        };
        assert_eq!(call.owner, packages(&["pkg"]));
        assert!(!call.accepts_supplied_formals());
        assert_eq!(fixture.supplied_formals("test.R", code, &["z"]), vec![]);
    }
}

/// Both packages supply the same formals. Their documentation follows
/// the same order as the definitions in the sourced helper.
#[test]
fn test_static_formals_list_both_owners() {
    let sources: &[(&str, &str)] = &[("f.R", "shared <- function(x) x\n")];
    let mut fixture = Fixture::with_library(&[
        LibraryPackage {
            name: "one",
            namespace: "export(shared)\n",
            sources,
            ..Default::default()
        },
        LibraryPackage {
            name: "two",
            namespace: "export(shared)\n",
            sources,
            ..Default::default()
        },
    ]);
    fixture.write(
        "main_a.R",
        "if (use_a) {\n  library(one)\n  source(\"helpers.R\")\n}\n",
    );
    fixture.write(
        "main_b.R",
        "if (use_b) {\n  library(two)\n  source(\"helpers.R\")\n}\n",
    );
    fixture.write("helpers.R", "shared()\n");
    fixture.scan_workspace();

    let candidates = fixture.candidates("helpers.R", "shared(<|>)\n");
    assert_eq!(
        candidates.call().map(|call| call.owner.clone()),
        Some(packages(&["one", "two"]))
    );
    let formals: Vec<_> = candidates
        .candidates()
        .iter()
        .filter(|candidate| candidate.source == Source::Formals)
        .map(|candidate| {
            (
                parameter_name(candidate),
                candidate.documentation.package().unwrap().target.packages(),
            )
        })
        .collect();
    let owners = [
        DocumentingPackage::Installed(fixture.package("one")),
        DocumentingPackage::Installed(fixture.package("two")),
    ];
    assert_eq!(formals, vec![("x", owners.as_slice())]);
}

/// The owner decides whether a host may answer for the call, as with a
/// custom completer at `Sys.getenv(df$|)`, even where no formal can go. While
/// `masks`' exports are unknown, its pattern may supply `Sys.getenv`, so the
/// answer stays incomplete until the owner is known.
#[test]
fn test_owner_at_values_and_extractions_waits_for_pending_packages() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "masks",
        namespace: "exportPattern(\"^Sys\")\n",
        ..Default::default()
    }]);
    let facts = |candidates: Candidates| {
        let owner = candidates.call().map(|call| call.owner.clone());
        (owner, candidates.retry.packages_unsettled)
    };
    let codes = [
        "library(masks)\nSys.getenv(df$<|>)",
        "library(masks)\nSys.getenv(x = <|>)",
    ];

    for code in codes {
        assert_eq!(
            (code, facts(fixture.candidates("test.R", code))),
            (code, (Some(BindingOwner::Unknown), true))
        );
    }

    fixture.settle("masks");
    let masks = fixture.package("masks");
    masks.set_export_names(&mut fixture.db, Some(vec![String::from("Sys.getenv")]));
    for code in codes {
        assert_eq!(
            (code, facts(fixture.candidates("test.R", code))),
            (code, (Some(packages(&["masks"])), false))
        );
    }
}

/// Without a host, nothing can answer at an extraction, so `completions()`
/// doesn't wait for the packages that may supply the enclosing callee. The
/// library-pending rule still applies.
#[test]
fn test_static_completions_at_extractions_ignore_pending_callee_packages() {
    let mut fixture = Fixture::with_library(&[LibraryPackage {
        name: "masks",
        namespace: "exportPattern(\"^Sys\")\n",
        ..Default::default()
    }]);
    let code = "library(masks)\nSys.getenv(df$<|>)";

    assert!(fixture.candidates("test.R", code).retry.packages_unsettled);
    let answer = fixture.complete("test.R", code);
    assert_eq!(answer.documented_items(), &[]);
    assert_eq!(answer.retry, RetryReasons::default());

    fixture.mark_libraries_pending();
    let answer = fixture.complete("test.R", code);
    assert_eq!(answer.retry, RetryReasons {
        libraries_pending: true,
        ..Default::default()
    });
}

/// The enclosing call is reported in argument values and after `$`, but
/// neither position accepts supplied parameter names.
#[test]
fn test_enclosing_call_at_argument_values_and_extractions() {
    let mut fixture = library();
    let facts = |call: Option<EnclosingCall>| {
        call.map(|call| (call.site.callee.clone(), call.accepts_supplied_formals()))
    };
    for (code, callee) in [
        ("library(nosrc)\nhelper(x = <|>)", "helper"),
        ("console_fn(obj$<|>)", "console_fn"),
    ] {
        assert_eq!(
            facts(fixture.enclosing_call("test.R", code)),
            Some((String::from(callee), false))
        );
        assert_eq!(fixture.supplied_formals("test.R", code, &["x"]), vec![]);
    }
    assert_eq!(
        facts(fixture.enclosing_call("test.R", "console_fn(<|>)")),
        Some((String::from("console_fn"), true))
    );
}

#[test]
fn test_no_call_or_argument_domain_has_no_enclosing_call() {
    let mut fixture = library();
    assert_eq!(fixture.enclosing_call("test.R", "fu<|>"), None);
    assert_eq!(fixture.enclosing_call("test.R", "library(<|>)"), None);
    assert_eq!(fixture.supplied_formals("test.R", "fu<|>", &["x"]), vec![]);
}

#[test]
fn test_targeted_callee_without_static_formals_documents_supplied_formals() {
    let mut fixture = library();
    let nosrc = fixture.package("nosrc");
    let code = "library(nosrc)\nhelper(<|>)";

    let Some(call) = fixture.enclosing_call("test.R", code) else {
        panic!("expected an enclosing call");
    };
    assert_eq!(call.owner, packages(&["nosrc"]));
    assert!(call.accepts_supplied_formals());

    let [candidate] = fixture
        .supplied_formals("test.R", code, &["x"])
        .try_into()
        .unwrap();
    assert_eq!(candidate.source, Source::Formals);
    let ItemDocumentation::Documented(documentation) = candidate.documentation else {
        panic!("expected the callee's documentation");
    };
    assert_eq!(documentation.target.packages(), &[
        DocumentingPackage::Installed(nosrc)
    ]);

    let file = fixture.open("test.R", "library(nosrc)\nhelper()");
    assert_eq!(
        documentation.route.target(&fixture.db, file),
        Some(documentation.target.clone())
    );
}

/// A callee can contain whitespace or backquotes, so items carry the parsed
/// topic and written package alongside the source text.
#[test]
fn test_supplied_formals_carry_the_callee_parsed_topic() {
    let mut fixture = library();
    let topic = |written_package: Option<&str>| CalleeTopic {
        name: String::from("helper"),
        written_package: written_package.map(String::from),
    };
    for (code, callee, written_package) in [
        ("nosrc::helper(<|>)", "nosrc::helper", Some("nosrc")),
        ("nosrc :: helper(<|>)", "nosrc :: helper", Some("nosrc")),
        ("nosrc::`helper`(<|>)", "nosrc::`helper`", Some("nosrc")),
        ("library(nosrc)\n`helper`(<|>)", "`helper`", None),
    ] {
        let [candidate] = fixture
            .supplied_formals("test.R", code, &["x"])
            .try_into()
            .unwrap();
        assert!(candidate.documentation.package().is_some());
        assert_eq!(
            parameter_callee(&candidate),
            (String::from(callee), Some(topic(written_package)))
        );
    }
}

/// `obj$f` names no help topic, so its items carry only the callee's text.
#[test]
fn test_member_callee_items_name_its_text() {
    let mut fixture = Fixture::new();
    let Some(call) = fixture.enclosing_call("test.R", "obj$f(<|>)") else {
        panic!("expected an enclosing call for `obj$f`");
    };
    assert_eq!(call.owner, BindingOwner::Unknown);

    let [candidate] = fixture
        .supplied_formals("test.R", "obj$f(<|>)", &["x"])
        .try_into()
        .unwrap();
    assert_eq!(candidate.documentation, ItemDocumentation::Unknown);
    assert_eq!(parameter_callee(&candidate), (String::from("obj$f"), None));
}

#[test]
fn test_unknown_callee_supplied_formals_keep_their_order() {
    let mut fixture = Fixture::new();
    let candidates = fixture.supplied_formals("test.R", "console_fn(<|>)", &["b", "a"]);
    let documentation: Vec<_> = candidates
        .iter()
        .map(|candidate| (parameter_name(candidate), candidate.documentation.clone()))
        .collect();
    assert_eq!(documentation, vec![
        ("b", ItemDocumentation::Unknown),
        ("a", ItemDocumentation::Unknown),
    ]);
}

/// A guessed `base` target tells nothing about who owns the callee.
#[test]
fn test_guessed_base_target_is_unknown() {
    let mut fixture = library();
    let file = fixture.open("test.R", "console_fn()");
    let lookup = documentation_target(&fixture.db, file, range(0, 10));
    assert!(lookup.page_target().is_some());
    assert_eq!(lookup.package_target(), None);

    let call = fixture.enclosing_call("test.R", "console_fn(<|>)");
    assert_eq!(call.map(|call| call.owner), Some(BindingOwner::Unknown));
}

/// A binding owned by user code takes precedence over a function of the
/// same name elsewhere, even when static analysis cannot describe it.
#[test]
fn test_user_code_owns_local_and_script_callees() {
    let mut fixture = library();
    for code in [
        "apply_one <- function(g) g(<|>)",
        "adder <- make_adder(1)\nadder(<|>)",
        "Sys.getenv <- function(only_this) NULL\nSys.getenv(<|>)",
        "Sys.getenv <- function(only_this) NULL\nSys.getenv(obj$<|>)",
    ] {
        let call = fixture.enclosing_call("test.R", code);
        assert_eq!(
            call.map(|call| call.owner),
            Some(BindingOwner::UserCode),
            "{code}"
        );
    }
    assert_eq!(
        fixture.supplied_formals("test.R", "adder <- make_adder(1)\nadder(<|>)", &["x"]),
        vec![]
    );
}

/// A guessed `base` page cannot document the parameters of an unresolved
/// callee. Once the definition of `helper()` is gone and only a guess
/// remains, the formals' callee route rejects it.
#[test]
fn test_callee_route_ignores_a_guessed_base_target() {
    let mut fixture = library();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "");
    fixture.write("R/a.R", "helper <- function(x) x\n");
    fixture.write("R/b.R", "");
    fixture.scan_workspace();

    let candidates = fixture.candidates("R/b.R", "helper(<|>)");
    let formal = candidates
        .candidates()
        .iter()
        .find(|candidate| candidate.source == Source::Formals);
    let Some(ItemDocumentation::Documented(documentation)) =
        formal.map(|candidate| candidate.documentation.clone())
    else {
        panic!("expected documented formals");
    };
    let file = fixture.open("R/b.R", "helper()");
    assert_eq!(
        documentation.route.target(&fixture.db, file),
        Some(documentation.target.clone())
    );

    fixture.open("R/a.R", "");
    let file = fixture.open("R/b.R", "helper()");
    let lookup = documentation_target(&fixture.db, file, range(0, 6));
    assert!(lookup.page_target().is_some());
    assert_eq!(lookup.package_target(), None);
    assert_eq!(documentation.route.target(&fixture.db, file), None);
}

/// A quoted callee names its help topic as in hover, but static analysis
/// doesn't resolve its owner.
#[test]
fn test_quoted_callee_items_carry_its_topic() {
    let mut fixture = Fixture::new();
    let code = "\"mean\"(<|>)";
    let Some(call) = fixture.enclosing_call("test.R", code) else {
        panic!("expected an enclosing call for `\"mean\"`");
    };
    assert_eq!(call.owner, BindingOwner::Unknown);

    let [candidate] = fixture
        .supplied_formals("test.R", code, &["x"])
        .try_into()
        .unwrap();
    assert_eq!(candidate.documentation, ItemDocumentation::Unknown);
    let topic = CalleeTopic {
        name: String::from("mean"),
        written_package: None,
    };
    assert_eq!(
        parameter_callee(&candidate),
        (String::from("\"mean\""), Some(topic))
    );
}

#[test]
fn test_accepts_supplied_formals_agrees_with_supply_formals() {
    let mut fixture = library();
    for (code, accepts) in [
        ("console_fn(<|>)", true),
        ("library(nosrc)\nhelper(<|>)", true),
        ("obj$f(<|>)", true),
        ("pkg::fun(<|>)", false),
        ("console_fn(obj$<|>)", false),
        ("library(nosrc)\nhelper(x = <|>)", false),
        ("adder <- make_adder(1)\nadder(<|>)", false),
    ] {
        let Some(call) = fixture.enclosing_call("test.R", code) else {
            panic!("expected an enclosing call in {code:?}");
        };
        let supplied = fixture.supplied_formals("test.R", code, &["z"]);
        assert_eq!(
            (code, call.accepts_supplied_formals(), supplied.is_empty()),
            (code, accepts, !accepts)
        );
    }
}

/// `wspkg`'s `R/a.R` sources `inst/h.R`, which defines the exported `f()`
/// outside the namespace files. Evidence reached through the package's
/// exports is the package's binding, so the bare name after `library(wspkg)`
/// agrees with `wspkg::f`.
#[test]
fn test_export_defined_in_a_sourced_file_is_a_package_binding() {
    let mut fixture = Fixture::new();
    fixture.write("DESCRIPTION", "Package: wspkg\nVersion: 1.0.0\n");
    fixture.write("NAMESPACE", "export(f)\n");
    fixture.write("R/a.R", "source(\"inst/h.R\", local = TRUE)\n");
    fixture.write("inst/h.R", "f <- make_fn()\n");
    fixture.write("use.R", "library(wspkg)\nf()\nwspkg::f()\n");
    fixture.scan_workspace();

    let file = fixture.open("use.R", "library(wspkg)\nf()\nwspkg::f()\n");
    let bare = documentation_target(&fixture.db, file, range(15, 16));
    let qualified = documentation_target(&fixture.db, file, range(19, 27));
    assert_eq!(bare.owner(), &packages(&["wspkg"]));
    assert_eq!(qualified.owner(), &packages(&["wspkg"]));
    assert!(qualified.package_target().is_some());
    assert_eq!(bare.package_target(), qualified.package_target());

    for code in ["library(wspkg)\nf(<|>)\n", "wspkg::f(<|>)\n"] {
        let call = fixture.enclosing_call("use.R", code);
        assert_eq!(call.map(|call| call.owner), Some(packages(&["wspkg"])));
    }
}

fn parameter_name(candidate: &Candidate) -> &str {
    candidate.item.filter_text.as_deref().unwrap()
}

fn parameter_callee(candidate: &Candidate) -> (String, Option<CalleeTopic>) {
    let data = serde_json::from_value(candidate.item.data.clone().unwrap()).unwrap();
    let CompletionData::Parameter { callee, topic, .. } = data else {
        panic!("expected parameter data, got {data:?}");
    };
    (callee, topic)
}
