//! Tests of the inherited-shadow findings: which calls
//! `inherited_shadow_diagnostics()` flags and which bindings it records as
//! deciding them. The rendered reports are tested in `oak_diagnostics`.

use std::ops::Range;

use oak_index::semantic_index::CalleeSite;
use oak_index::semantic_index::CalleeUsage;
use oak_index::value::Value;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::file_diagnostics::inherited_shadow_diagnostics;
use crate::file_imports::CollationView;
use crate::file_imports::LookupFrame;
use crate::file_imports::LookupLayer;
use crate::test_path::file_path;
use crate::testing::default_package;
use crate::testing::install_package_binding;
use crate::testing::install_packages;
use crate::tests::lookup_readers::install_library;
use crate::tests::lookup_readers::workspace_scripts;
use crate::tests::resolver::add_stub;
use crate::tests::test_db::make_package;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::DiagnosticFinding;
use crate::File;
use crate::FileRevision;
use crate::ShadowConflict;
use crate::ShadowOrigin;

fn new_file(db: &TestDb, name: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(name),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

fn inherited_shadows(db: &TestDb, file: File) -> usize {
    file.diagnostics(db)
        .iter()
        .filter(|finding| matches!(finding, DiagnosticFinding::InheritedShadow(_)))
        .count()
}

/// `helpers.R` resolves `mapper()` to `stats`, whose declaration looks up
/// `f` with `MatchFun`. Sourced by `main.R`, which attaches `other` first,
/// the call reaches `other::mapper()`, declared by `other`. The report
/// compares what each declaration looks up at this call's arguments.
fn mapper_lookup_shadows(other: &str) -> usize {
    mapper_shadows(
        "mapper <- function(f, g) declare(oak({ MatchFun(.(f)) }))",
        other,
        "mapper(a, b)",
    )
}

fn mapper_shadows(stats: &str, other: &str, call: &str) -> usize {
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "stats", &["mapper"]);
    install_package_binding(&mut db, "other", &["mapper"]);
    add_stub(&mut db, "stats", stats);
    add_stub(&mut db, "other", other);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "library(other)\nsource(\"helpers.R\")\n");
    let helpers = new_file(&db, "w/helpers.R", &format!("{call}\n"));
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    inherited_shadows(&db, helpers)
}

/// `helpers.R` resolves `getter()` to `stats`, whose `GetFunction()` looks
/// the string up from the caller. Sourced by `main.R`, which attaches `other`
/// first, the call reaches `other::getter()`, whose declaration differs only
/// in where it looks up. The two treat the call differently exactly when the
/// index would record different lookups for them.
fn getter_lookup_shadows(other_envir: &str, call: &str) -> usize {
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "stats", &["getter"]);
    install_package_binding(&mut db, "other", &["getter"]);
    add_stub(
        &mut db,
        "stats",
        "getter <- function(f, envir = parent.frame()) declare(oak({ if (.(is.character(f))) GetFunction(.(f)) }))",
    );
    add_stub(
        &mut db,
        "other",
        &format!(
            "getter <- function(f, envir = parent.frame()) declare(oak({{ if (.(is.character(f))) GetFunction(.(f), envir = {other_envir}) }}))"
        ),
    );
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "library(other)\nsource(\"helpers.R\")\n");
    let helpers = new_file(&db, "w/helpers.R", &format!("{call}\n"));
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    inherited_shadows(&db, helpers)
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_lookup_from_another_frame() {
    for (other_envir, call, shadows) in [
        // Both look up from the caller.
        (".(envir)", "getter(\"a\")", 0),
        (".(parent.frame())", "getter(\"a\")", 0),
        // At file scope the global environment is the caller's frame.
        (".(globalenv())", "getter(\"a\")", 0),
        (".(globalenv())", "getter(\"a\", envir = globalenv())", 0),
        // Only `stats` looks up from the caller.
        (".(asNamespace(\"other\"))", "getter(\"a\")", 1),
        // `stats` ignores `envir`, while `other` looks up from a frame Oak
        // can't identify and records nothing.
        (".(envir)", "getter(\"a\", envir = e)", 1),
    ] {
        assert_eq!(
            (other_envir, call, getter_lookup_shadows(other_envir, call)),
            (other_envir, call, shadows)
        );
    }
}

/// `main.R` binds an undeclared `do.call()` and then sources `helpers.R`.
/// Base's `do.call()` looks the string up from its `envir`, so the two
/// callees treat the call differently exactly when base's lookup reads the
/// caller's frame. The report reads that frame as the scan did, including
/// through a variable holding an environment.
fn do_call_shadows(helpers: &str) -> usize {
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &[
        "source",
        "do.call",
        "list",
        "environment",
        "globalenv",
        "parent.frame",
    ]);
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "do.call <- function(...) NULL\nsource(\"helpers.R\")\n",
    );
    let helpers = new_file(&db, "w/helpers.R", helpers);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    inherited_shadows(&db, helpers)
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_do_call_environment() {
    for (helpers, shadows) in [
        // Written inline: R 4.5.2 looks `"g"` up from the caller's frame
        // with base's `do.call()`, and calls nothing with `main.R`'s.
        ("g <- function() 1\ndo.call(\"g\", list(), envir = environment())\n", 1),
        // Through a variable, at file scope and in a lazy body. The global
        // environment is the caller's frame at file scope.
        ("e <- globalenv()\ng <- function() 1\ndo.call(\"g\", list(), envir = e)\n", 1),
        ("e <- environment()\ng <- function() 1\ndo.call(\"g\", list(), envir = e)\n", 1),
        (
            "run <- function() {\n  e <- environment()\n  g <- function() 1\n  do.call(\"g\", list(), envir = e)\n}\n",
            1,
        ),
        // In a function, the global environment is not the caller's frame:
        // R 4.5.2 looks `"g"` up globally, the scan records no lookup, and
        // there is nothing to compare.
        (
            "run <- function() {\n  e <- globalenv()\n  g <- function() 1\n  do.call(\"g\", list(), envir = e)\n}\n",
            0,
        ),
        // An environment Oak can't identify records no lookup either.
        ("g <- function() 1\ndo.call(\"g\", list(), envir = e)\n", 0),
        (
            "run <- function() {\n  g <- function() 1\n  do.call(\"g\", list(), envir = parent.frame())\n}\n",
            0,
        ),
    ] {
        assert_eq!((helpers, do_call_shadows(helpers)), (helpers, shadows));
    }
}

/// Forwarded dots don't change the report when exact names supply the function
/// and any environment the lookup reads.
#[test]
fn test_diagnostic_inherited_shadow_beside_dots() {
    let run = |call: &str, dots: &str| {
        format!("g <- function() 1\nrun <- function(...) {{\n  {call}{dots})\n}}\n")
    };
    for (call, shadows) in [
        (
            "do.call(what = \"g\", args = list(), envir = environment()",
            1,
        ),
        (
            "do.call(what = \"g\", args = list(), envir = globalenv()",
            0,
        ),
        ("do.call(what = \"g\", args = list(), envir = e", 0),
        ("do.call(what = g, args = list(), envir = environment()", 0),
    ] {
        for dots in ["", ", ..."] {
            let helpers = run(call, dots);
            assert_eq!((&helpers, do_call_shadows(&helpers)), (&helpers, shadows));
        }
    }
    let mapper = |formals: &str, looked_up: &str| {
        format!("mapper <- function({formals}, ...) declare(oak({{ MatchFun(.({looked_up})) }}))")
    };
    for (other, shadows) in [
        (mapper("f, g", "f"), 0),
        (mapper("f, g", "g"), 1),
        (mapper("f, g, h = 1", "f"), 0),
        ("mapper <- function(f, g, ...) NULL".to_string(), 1),
    ] {
        for argument in ["a", "\"a\""] {
            for dots in ["", ", ..."] {
                let call = format!("mapper(f = {argument}, g = 1{dots})");
                assert_eq!(
                    (
                        &other,
                        &call,
                        mapper_shadows(&mapper("f, g", "f"), &other, &call)
                    ),
                    (&other, &call, shadows)
                );
            }
        }
    }
}

#[test]
fn test_diagnostic_inherited_shadow_for_lookups_of_another_argument() {
    // Both declarations look up a function, but `other` looks up `b`.
    let other = "mapper <- function(f, g) declare(oak({ MatchFun(.(g)) }))";
    assert_eq!(mapper_lookup_shadows(other), 1);
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_different_lookup_of_a_symbol() {
    // `MatchFun` looks up the bare symbol `a` as a function when its value
    // is not one. `GetFunction` reads only a string, so it looks up nothing.
    let other =
        "mapper <- function(f, g) declare(oak({ if (.(is.character(f))) GetFunction(.(f)) }))";
    assert_eq!(mapper_lookup_shadows(other), 1);
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_the_same_lookups() {
    // The declarations differ, but look up the same argument the same way
    // at this call.
    let other = "mapper <- function(f, g, h = 1) declare(oak({ MatchFun(.(f)) }))";
    assert_eq!(mapper_lookup_shadows(other), 0);
}

#[test]
fn test_later_attach_masks_a_frame_producer_and_a_value_producer() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["mask"]);
    let Some(package) = db.default_environment().package_by_name(&db, "mask") else {
        panic!("missing test package");
    };
    package.set_export_names(
        &mut db,
        Some(vec!["c".to_string(), "environment".to_string()]),
    );
    let source =
        "f <- function() { evalq(x <- 1, environment()); source(c('a.R')) }\nlibrary(mask)\n";
    let file = new_file(&db, "a.R", source);
    let index = file.semantic_index(&db);
    assert_eq!(index.scope_ids().count(), 3);
    assert!(index.has_dynamic_source());
    assert_eq!(file.diagnostics(&db), &Vec::new());
}

#[test]
fn test_inherited_frame_lookup_is_silent_and_withholds_exports() {
    for binding in ["'prod'", "function() new.env()"] {
        let mut db = TestDb::new();
        let root = workspace_root(&db, "w");
        let main = new_file(
            &db,
            "w/main.R",
            &format!("environment <- {binding}\nsource('helpers.R')\nsource(p)"),
        );
        let helpers = new_file(
            &db,
            "w/helpers.R",
            "e <- environment()\nevalq(p <- 'b.R', e)",
        );
        let b = new_file(&db, "w/b.R", "x <- 1");
        root.set_scripts(&mut db).to(vec![main, helpers, b]);
        db.workspace_roots().set_roots(&mut db).to(vec![root]);
        assert_eq!(helpers.diagnostics(&db), &Vec::new());
        assert!(main.semantic_index(&db).has_dynamic_source());
    }
}

#[test]
fn unproved_metadata_cannot_establish_an_inherited_conflict() {
    let cases = [
        ("relay", "source", "source('a.R')"),
        ("relay", "library", "library(shiny)"),
        ("outer", "c", "p <- c('a.R'); source(p)"),
        ("front", "c", "p <- c('a.R'); source(p)"),
    ];
    let counts = cases.map(|(package, name, helper)| {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[
            (
                "relay",
                &format!("export({name})\nimportFrom(base, {name})"),
                None,
                "",
            ),
            ("outer", "export(c)\nimportFrom(relay, c)", None, ""),
            ("front", "export(c)", None, ""),
        ]);
        packages[2].set_has_lazy_data_index(&mut db).to(true);
        let files = workspace_scripts(&mut db, &[
            ("helpers.R", helper),
            (
                "main.R",
                &format!("library({package}); base::source('helpers.R')"),
            ),
        ]);
        inherited_shadow_diagnostics(&db, files[0]).len()
    });
    assert_eq!(counts, [0; 4]);
}

#[test]
fn test_continuation_in_sourcing_contexts() {
    let direct = "source('donor.R')";
    let mask = "source <- identity; base::source('h.R')";
    for (helper, caller, expected) in [
        ("(source)('donor.R'); source <- identity", mask, vec![
            "(source)('donor.R')",
        ]),
        (
            "function() (source)('donor.R'); source <- identity",
            mask,
            vec![],
        ),
        ("source <- 1; source('donor.R')", mask, vec![]),
        (
            "source <- 1; source('donor.R')",
            "library(front); base::source('h.R')",
            vec![direct],
        ),
        (direct, "base::source('h.R'); library(front)", vec![]),
        (
            direct,
            "base::source('h.R'); library(front); base::source('h.R')",
            vec![direct],
        ),
        (direct, "if (k) library(front); base::source('h.R')", vec![]),
        ("if (k) library(front); source('donor.R')", mask, vec![]),
        ("if (k) source <- 1; source('donor.R')", mask, vec![direct]),
        ("local({source <- 1; source('donor.R')})", mask, vec![
            direct,
        ]),
        (
            direct,
            "if (k) source <- identity; base::source('h.R')",
            vec![direct],
        ),
        (
            direct,
            "base::source('h.R'); if (k) source <- identity",
            vec![],
        ),
        (
            direct,
            "base::source('h.R'); source <- identity; base::source('h.R')",
            vec![direct],
        ),
        (
            direct,
            "source <- 1; base::source('h.R'); source <- identity",
            vec![],
        ),
        (
            "(source)('donor.R')",
            "source <- 1; base::source('h.R')",
            vec!["(source)('donor.R')"],
        ),
        (
            "quote(y <- 1); local(x <- 1); assign('a', 1)",
            "quote <- local <- assign <- identity; base::source('h.R')",
            vec![],
        ),
    ] {
        let mut db = TestDb::new();
        let packages = install_library(&mut db, &[(
            "front",
            "export(source)",
            Some("source <- identity"),
            "",
        )]);
        let files = workspace_scripts(&mut db, &[
            ("h.R", helper),
            ("main.R", caller),
            ("donor.R", "x <- 1"),
        ]);
        let diagnostics = inherited_shadow_diagnostics(&db, files[0]);
        let calls = diagnostics
            .iter()
            .map(|diagnostic| &helper[Range::<usize>::from(diagnostic.range())])
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
        let supplier = if caller.contains("library(front)") {
            ShadowOrigin::Package(packages[0])
        } else {
            ShadowOrigin::Binding(files[1])
        };
        for diagnostic in diagnostics {
            assert_eq!(diagnostic.callee(), "source");
            assert_eq!(diagnostic.usage(), CalleeUsage::Effects);
            assert_eq!(diagnostic.standalone(), &ShadowOrigin::Base);
            assert_eq!(diagnostic.conflicts(), [ShadowConflict {
                sourcing: files[1],
                origin: supplier.clone(),
            }]);
        }
    }
}

#[test]
fn test_only_consumed_value_producers_warn() {
    for (helper, expected) in [
        ("p <- c('a.R'); source(p)", vec!["c('a.R')"]),
        ("p <- 'c'('a.R'); source(p)", vec!["'c'('a.R')"]),
        ("p <- (c)('a.R'); source(p)", vec!["(c)('a.R')"]),
        ("p <- (c)(path); q <- p; source(q)", vec!["(c)(path)"]),
        ("p <- 'c'(path); q <- p; source(q)", vec!["'c'(path)"]),
        ("quote <- c(1); quote(y <- 1)", vec!["c(1)"]),
        ("x <- c(1); quote <- x; quote(y <- 1); quote(z)", vec![
            "c(1)",
        ]),
        ("quote <- if (k) c(1) else c(2); quote(y <- 1)", vec![
            "c(1)", "c(2)",
        ]),
        ("quote <- c(1); quote <- 2; quote(y <- 1)", vec![]),
        ("quote <- c(1); (quote)(y <- 1)", vec![]),
        ("quote <- c(1)", vec![]),
        ("source(p)", vec![]),
    ] {
        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, &[
            ("helpers.R", helper),
            ("main.R", "c <- function(...) 'b.R'; source('helpers.R')"),
            ("a.R", "x <- 1"),
            ("b.R", "x <- 2"),
        ]);
        let diagnostics = inherited_shadow_diagnostics(&db, files[0]);
        let calls = diagnostics
            .iter()
            .map(|diagnostic| &helper[Range::<usize>::from(diagnostic.range())])
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
        let exports = files[0].export_values(&db);
        assert!(!exports.contains_key("p"));
        assert_eq!(exports.contains_key("quote"), helper.contains("quote <- 2"));
    }
}

fn inherited_calls(helper: &str, caller: &str, defs: &str) -> Vec<String> {
    let mut db = TestDb::new();
    install_library(&mut db, &[
        ("front", "export(source)", Some("source <- identity"), ""),
        ("magrittr", "export(`%<>%`)", None, ""),
    ]);
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", helper),
        ("main.R", caller),
        ("defs.R", defs),
        ("a.R", defs),
        ("donor.R", "x <- 1"),
    ]);
    inherited_shadow_diagnostics(&db, files[0])
        .iter()
        .map(|diagnostic| helper[Range::<usize>::from(diagnostic.range())].to_string())
        .collect()
}

#[test]
fn test_skip_producers_in_evaluation() {
    let cases = [
        "quote <- c(1); eval(quote(p <- 'a.R')); source(p)",
        "environment <- c(1); evalq(p <- 'a.R', environment()); source(p)",
        "parent.frame <- c(1); evalq(p <- 'a.R', environment(), parent.frame()); source(p)",
    ];
    let results = cases.map(|helper| {
        inherited_calls(
            helper,
            "c <- function(...) identity; source('helpers.R')",
            "",
        )
    });
    assert_eq!(results, [["c(1)"], ["c(1)"], ["c(1)"]]);
}

#[test]
fn test_skip_producers_of_return() {
    // Lookup skips the number from `base::c()` but stops at `identity()`
    // from the sourcing file's `c()`. Only inside a function does that
    // choice change control flow here. Even there, `base::return(1, 2)`
    // fails before evaluating either argument, so the scan doesn't rely
    // on skipping the local binding for an early exit.
    let results = [
        "f <- function() { return <- c(1); return(NULL) }",
        "return <- c(1); return(NULL)",
        "f <- function() { return <- c(1); return(1, 2) }",
    ]
    .map(|helper| {
        inherited_calls(
            helper,
            "c <- function(...) identity; source('helpers.R')",
            "",
        )
    });
    assert_eq!(results, [vec!["c(1)"], vec![], vec![]]);
}

/// The inherited-shadow findings in `helpers.R` when `main.R` sources it,
/// with the exact value `helpers.R` exports for `p`, if any.
fn inherited_return_shadows(helper: &str, caller: &str) -> (Vec<String>, Option<Value>) {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", helper),
        ("main.R", caller),
        ("a.R", "x <- 1"),
        ("b.R", "x <- 2"),
    ]);
    let calls = inherited_shadow_diagnostics(&db, files[0])
        .iter()
        .map(|diagnostic| helper[Range::<usize>::from(diagnostic.range())].to_string())
        .collect();
    let exports = files[0].export_values(&db);
    (
        calls,
        exports.get("p").map(|export| export.indexed().clone()),
    )
}

#[test]
fn test_inherited_rebinding_of_return() {
    // On its own, `helpers.R` returns from `evalq()` before `p <- 'b.R'`, so
    // `p` is `a.R`. Sourced by `main.R`, `return()` is `identity()` and `p`
    // becomes `b.R`. In the function, the same choice decides whether
    // `source('b.R')` runs.
    //
    // Oak indexes `helpers.R` without the caller's bindings, so it reports
    // the shadow but still exports `a.R` as the exact value of `p`.
    let rebinding = "return <- identity; source('helpers.R'); source(p)";
    let evalq = "p <- 'a.R'; base::evalq({ return(NULL); p <- 'b.R' })";
    let function = "f <- function() { return(NULL); source('b.R') }";
    let a = Some(Value::Character(vec![Some(String::from("a.R"))]));
    assert_eq!(
        inherited_return_shadows(evalq, rebinding),
        (vec![String::from("return(NULL)")], a.clone())
    );
    assert_eq!(inherited_return_shadows(function, rebinding).0, [
        "return(NULL)"
    ]);

    // Without the rebinding, every context selects `base::return()`.
    let plain = "source('helpers.R'); source(p)";
    assert_eq!(inherited_return_shadows(evalq, plain), (vec![], a));
    assert_eq!(
        inherited_return_shadows(function, plain).0,
        Vec::<String>::new()
    );
}

#[test]
fn test_operator_consumes_only_on_use() {
    let caller = "c <- function(...) identity; source('helpers.R')";
    let sites = [
        "`%<>%` <- c(1); x %<>% f()",
        "library(magrittr); `%<>%` <- c(1); x %<>% f()",
    ]
    .map(|helper| inherited_calls(helper, caller, ""));
    assert_eq!(sites, [vec![], vec!["c(1)"]]);
}

#[test]
fn test_imported_scalar_and_callable_in_one_call() {
    let results = [
        (
            "p <- c('a.R'); source(p)",
            "source('defs.R'); source('helpers.R')",
            "c <- 1",
        ),
        (
            "p <- c('a.R'); source(p)",
            "c <- 1; source('helpers.R')",
            "",
        ),
        (
            "source('donor.R')",
            "base::source('a.R'); base::source('helpers.R')",
            "source <- 1",
        ),
        (
            "source(c('x.R'))",
            "base::source('a.R'); base::source('helpers.R')",
            "source <- 1; c <- function(...) 'y.R'",
        ),
    ]
    .map(|(helper, caller, defs)| inherited_calls(helper, caller, defs));
    assert_eq!(results, [vec![], vec![], vec![], vec!["c('x.R')"]]);
}

#[test]
fn test_own_competition_on_both_paths() {
    let results = [
        (
            "if (k) source <- identity; source('donor.R')",
            "source <- identity; base::source('helpers.R')",
        ),
        (
            "if (k) source <- 1 else source <- identity; source('donor.R')",
            "library(front); base::source('helpers.R')",
        ),
        (
            "f <- function() { if (k) source <- identity; source('donor.R') }",
            "source <- identity; base::source('helpers.R')",
        ),
        (
            "if (k) library <- identity; library(shiny)",
            "library <- identity; base::source('helpers.R')",
        ),
        (
            "source <- identity; source('donor.R')",
            "base::source('helpers.R')",
        ),
        (
            "if (k) source <- identity else source <- function(...) NULL; source('donor.R')",
            "base::source('helpers.R')",
        ),
    ]
    .map(|(helper, caller)| inherited_calls(helper, caller, ""));
    assert_eq!(results, [
        vec!["source('donor.R')"],
        vec!["source('donor.R')"],
        vec!["source('donor.R')"],
        vec!["library(shiny)"],
        vec![],
        vec![]
    ]);
}

#[test]
fn test_lazy_local_skip_and_caller_attach() {
    let results = [
        (
            "f <- function() {source <- c(1); source('donor.R')}",
            "source <- identity; base::source('helpers.R')",
        ),
        (
            "source('donor.R')",
            "library(front); run <- function() base::source('helpers.R')",
        ),
    ]
    .map(|(helper, caller)| inherited_calls(helper, caller, ""));
    assert_eq!(results, [["source('donor.R')"], ["source('donor.R')"]]);
}

#[test]
fn test_shiny_loader_and_sourcing_frames() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source('mid.R'); shinyApp(ui, server)"),
        ("global.R", "x <- 1"),
        ("R/a.R", "x <- 2"),
        ("R/b.R", "x <- 3"),
        ("mid.R", "source('helper.R'); source('helper.R')"),
        ("helper.R", "source('donor.R')"),
    ]);
    let [app, global, first, last, _, helper] = files[..] else {
        panic!("Expected six scripts")
    };
    for file in [app, global, first, last] {
        for view in [CollationView::Eager, CollationView::Deferred] {
            let layers = file.cross_file_layers(&db, view);
            assert_eq!(
                layers
                    .environments
                    .lookup_files()
                    .filter(|member| *member == file)
                    .count(),
                1
            );
        }
    }
    // Both calls replace the direct prefix but keep the Shiny parents together.
    let paths = helper.lookup_alternatives_at(&db, 0.into(), false, true);
    assert_eq!(paths.len(), 2);
    for (_, layers) in paths {
        let frames: Vec<_> = layers
            .into_iter()
            .filter_map(|layer| match layer {
                LookupLayer::Import { frame, .. } if frame != LookupFrame::Independent => {
                    Some(frame)
                },
                _ => None,
            })
            .collect();
        assert_eq!(frames, [
            LookupFrame::Shared,
            LookupFrame::Shared,
            LookupFrame::Parent(last),
            LookupFrame::Parent(last),
            LookupFrame::Parent(global)
        ]);
    }
}

#[test]
fn test_later_scalar_precedes_own_binding() {
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "shinyApp(ui, server)"),
        (
            "R/helpers.R",
            "f <- function() source('donor.R'); source <- identity",
        ),
        ("R/zzz.R", "source <- 1"),
        ("main.R", "base::source('R/helpers.R')"),
        ("donor.R", "y <- 1"),
    ]);
    let diagnostics = inherited_shadow_diagnostics(&db, files[1]);
    let [diagnostic] = &diagnostics[..] else {
        panic!("Expected a single conflict")
    };
    assert_eq!(diagnostic.callee(), "source");
    assert_eq!(diagnostic.usage(), CalleeUsage::Effects);
    assert_eq!(diagnostic.standalone(), &ShadowOrigin::Base);
    assert_eq!(diagnostic.conflicts(), [ShadowConflict {
        sourcing: files[3],
        origin: ShadowOrigin::Binding(files[1]),
    }]);
}

#[test]
fn test_lookup_in_evaluated_quote() {
    let helper = "eval(quote(source(c('a.R'))))";
    let mut db = TestDb::new();
    let files = workspace_scripts(&mut db, &[
        ("helpers.R", helper),
        ("main.R", "c <- identity; source('helpers.R')"),
        ("a.R", "x <- 1"),
    ]);
    let index = files[0].semantic_index(&db);
    let Some(value) = index
        .callee_dependencies()
        .iter()
        .find(|dep| dep.name() == "c")
    else {
        panic!("Missing value dependency")
    };
    assert!(matches!(value.site(), CalleeSite::Indexed(_)));
    let diagnostics = inherited_shadow_diagnostics(&db, files[0]);
    let [diagnostic] = &diagnostics[..] else {
        panic!("Expected a single conflict")
    };
    assert_eq!(
        &helper[Range::<usize>::from(diagnostic.range())],
        "c('a.R')"
    );
    assert_eq!(diagnostic.callee(), "c");
    assert_eq!(diagnostic.usage(), CalleeUsage::Value);
    assert_eq!(diagnostic.standalone(), &ShadowOrigin::Base);
    assert_eq!(diagnostic.conflicts(), [ShadowConflict {
        sourcing: files[1],
        origin: ShadowOrigin::Binding(files[1]),
    }]);
}

#[test]
fn test_shared_frame_across_namespace_and_script_callers() {
    for (code, flagged) in [
        ("source('donor.R')", true),
        ("source <- 1; source('donor.R')", false),
    ] {
        let mut db = TestDb::new();
        install_package_binding(&mut db, "base", &["source"]);
        let root = workspace_root(&db, "ws/pkg");
        let (pkg, mains) = make_package(&mut db, "pkg", Namespace::default(), &[(
            "ws/pkg/R/main.R",
            "source('mid.R')",
        )]);
        root.set_packages(&mut db).to(vec![pkg]);
        let script = new_file(
            &db,
            "ws/pkg/z.R",
            "source <- identity; base::source('mid.R')",
        );
        let mid = new_file(&db, "ws/pkg/mid.R", "base::source('h.R')");
        let helper = new_file(&db, "ws/pkg/h.R", code);
        let donor = new_file(&db, "ws/pkg/donor.R", "x <- 1");
        root.set_scripts(&mut db)
            .to(vec![script, mid, helper, donor]);
        db.workspace_roots().set_roots(&mut db).to(vec![root]);
        assert_eq!(mid.sourced_by(&db).as_slice(), [mains[0], script]);
        assert_eq!(helper.sourced_by(&db).as_slice(), [mid]);
        assert_eq!(donor.sourced_by(&db).as_slice(), [helper]);

        let diagnostics = inherited_shadow_diagnostics(&db, helper);
        let expected = if flagged {
            let Some(base) = default_package(&db, "base") else {
                panic!("missing test package");
            };
            vec![(ShadowOrigin::Package(base), vec![ShadowConflict {
                sourcing: mid,
                origin: ShadowOrigin::Binding(script),
            }])]
        } else {
            vec![]
        };
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| (
                    diagnostic.standalone().clone(),
                    diagnostic.conflicts().to_vec()
                ))
                .collect::<Vec<_>>(),
            expected
        );
    }
}
