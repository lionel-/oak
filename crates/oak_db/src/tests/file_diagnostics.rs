//! Snapshot tests for diagnostics rendering. Each test is one case, with a
//! comment explaining whether it's correct-by-design or a known gap.

use std::ops::Range;

use oak_package_metadata::namespace::Import;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::CalleeSite;
use salsa::Setter;
use stdext::SortedVec;

use crate::file_diagnostics::inherited_shadow_diagnostics;
use crate::file_imports::CollationView;
use crate::file_imports::LookupFrame;
use crate::file_imports::LookupLayer;
use crate::test_path::file_path;
use crate::tests::diagnostic_render::render;
use crate::tests::file_imports::shape;
use crate::tests::lookup_readers::install_library;
use crate::tests::lookup_readers::workspace_scripts;
use crate::tests::resolver::add_stub;
use crate::tests::resolver::install_packages;
use crate::tests::test_db::library_root;
use crate::tests::test_db::make_package;
use crate::tests::test_db::set_library_roots;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::DiagnosticKind;
use crate::File;
use crate::FileRevision;
use crate::Package;
use crate::PackageFiles;

fn new_file(db: &TestDb, name: &str, contents: &str) -> File {
    File::new(
        db,
        file_path(name),
        FileRevision::zero(),
        Some(contents.to_string()),
        None,
    )
}

#[test]
fn test_diagnostic_ambiguous_attach_order() {
    // The arms attach the same two packages in opposite orders, so which one
    // masks the other after the `if` depends on the branch taken. Flagged
    // even though `cli` and `rlang` share no names today.
    let mut db = TestDb::new();
    install_packages(&mut db, &["cli", "rlang"]);
    let source = "\
if (cond) {
    library(cli)
    library(rlang)
} else {
    library(rlang)
    library(cli)
}
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_argument_matching_no_scope_silent() {
    // Correct by design, silent. `test_that(1)` has no second argument at
    // all, so there's no `code` block to scope on either path. The
    // conditional `test_that <- identity` has nothing to shadow.
    let mut db = TestDb::new();
    install_packages(&mut db, &["testthat"]);
    let source = "\
library(testthat)
if (cond) {
    test_that <- identity
}
test_that(1)
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

/// A diagnostic witness needs a concrete export and a complete Depends walk,
/// not just shiny's stub declaration.
fn install_shiny_for_attach_witness(db: &mut TestDb) {
    install_packages(db, &["shiny"]);
    let package = db
        .default_environment()
        .package_by_name(db, "shiny")
        .unwrap();
    db.insert_file(
        package
            .description_path(db)
            .as_path()
            .unwrap()
            .to_path_buf(),
        "Package: shiny\nVersion: 1.0\n".to_owned(),
    );
    package
        .set_namespace_override(db)
        .to(Some(Namespace::parse("export(reactive)").unwrap()));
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
fn test_diagnostic_conditional_attach_branch_join() {
    // `library(shiny)` attaches on only the `if` path, so the attach drops at
    // the join and `reactive()` reads as plain. `reactive`'s NSE annotation
    // comes from the static effect registry keyed on the package name
    // `shiny`, which needs `shiny` to resolve as an installed package.
    // Unlike base functions, non-base packages have no hardcoded fallback.
    let mut db = TestDb::new();
    install_shiny_for_attach_witness(&mut db);
    let source = "\
if (cond) library(shiny)
reactive({
    x <- 1
})
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_attach_wins_over_shadow() {
    // The `if` branch attaches shiny and the `else` branch conditionally
    // shadows `reactive`, so both branches create a join-scope ambiguity.
    // Only the attach diagnostic fires for this call. The shadow diagnostic
    // doesn't also pile on.
    let mut db = TestDb::new();
    install_shiny_for_attach_witness(&mut db);
    let source = "\
if (sample(0:1, 1)) {
    library(shiny)
} else {
    reactive <- identity
}
reactive(1)
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_shadow_definite_silent() {
    // Correct by design, silent. `local` is reassigned before the call on
    // the only path there is, so by the time `local({ x <- 1 })` runs,
    // `local` is plain `identity()`. There's no NSE effect left to be
    // ambiguous about.
    let db = TestDb::new();
    let source = "\
local <- identity
local({ x <- 1 })
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_shadow_eager() {
    // The inner `local({ y <- 1 })` is flagged because `local` is
    // conditionally reassigned earlier in the same outer scope, which is an
    // eager NSE scope. That conditional binding could shadow the inner
    // call, so it's ambiguous. This uses base `local()`, so no package
    // fixture is needed.
    let db = TestDb::new();
    let source = "\
local({
    if (cond) local <- identity
    local({
        y <- 1
    })
})
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_shadow_from_parameter_default() {
    // The body's `local()` is ambiguous because the default binds `local`
    // only when `cond` is true.
    let db = TestDb::new();
    let source = "\
f <- function(x = if (cond) local <- identity) {
    local({
        y <- 1
    })
}
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_shadow_package_call() {
    // A conditional reassignment of `test_that` earlier in the same eager
    // scope makes the later `test_that(...)` call ambiguous, the same shape
    // as the base `local()` case, but through a real package effect
    // (`testthat::test_that()`) instead of the hardcoded base fallback.
    let mut db = TestDb::new();
    install_packages(&mut db, &["testthat"]);
    let source = "\
library(testthat)
if (cond) {
    test_that <- identity
}
test_that(\"d\", { x <- 1 })
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_conditional_shadow_enclosing_scope() {
    // The eager body can reach the conditional assignment in the file.
    let db = TestDb::new();
    let source = "\
if (cond) local <- identity
with(d, {
    local({ y <- 1 })
})
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_gap_lazy_sibling_attach() {
    // Known gap, silent. Nothing calls `g()` here, so its `library(shiny)`
    // never runs. Even if something called `g()`, the scan of `f()` sees
    // only attaches that reach its own scan. It could not tell that
    // `reactive()` might run after `g()`. Catching this requires a pass
    // over the file's lazy contexts to find calls to `g()`, not a probe
    // at the call site in `f()`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let source = "\
g <- function() library(shiny)
f <- function() reactive({ x <- 1 })
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_named_arg_before_block_scopes_correctly() {
    // After `desc` binds by name, the block fills `code` despite appearing first.
    // Its `test_that()` resolution is conditionally shadowed and must still gain
    // the `code` scope.
    let mut db = TestDb::new();
    install_packages(&mut db, &["testthat"]);
    let source = "\
library(testthat)
if (cond) {
    test_that <- identity
}
test_that({ x <- 1 }, desc = \"d\")
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_installed_package_silent() {
    // Correct by design, silent. `shiny` is registered as installed, so the
    // attach resolves and there's nothing to report about it.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let source = "library(shiny)\n";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_lazy_shadow_interleaved() {
    // `f`'s body calls both `with()` and a nested `local()`, and both
    // symbols are reassigned afterwards at file scope, so each call is
    // flagged for the same lazy-timing reason: an assignment at file scope
    // that might run before the call. The two calls share a line, so this
    // also checks marker ordering: the outer `with()` call starts before
    // the nested `local()` call, and both marker rows must appear in that
    // order.
    let db = TestDb::new();
    let source = "\
f <- function() with(local({ x <- 1 }), { y <- 2 })
local <- identity
with <- identity
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_lazy_shadow_reassignment() {
    // `f` is never called, so there's no way to know whether
    // `local <- identity` at file scope would run before or after `f`'s
    // eventual call. That undetermined timing is why the inner
    // `local({ x <- 1 })` is flagged. This exercises base's `local()` NSE
    // annotation, which resolves without any package fixture:
    // `SalsaImportsResolver` falls back to a static base registry when
    // nothing else applies.
    let db = TestDb::new();
    let source = "\
f <- function() local({ x <- 1 })
local <- identity
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_lazy_shadow_value_in_effect_argument() {
    let db = TestDb::new();
    let source = "\
f <- function() source(c(\"helpers.R\"))
c <- identity
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_unconditional_attach_silent() {
    // Correct by design, silent. `library(shiny)` attaches on every path,
    // so `reactive()` is unambiguously NSE. Nothing competes with it.
    let mut db = TestDb::new();
    install_packages(&mut db, &["shiny"]);
    let source = "\
library(shiny)
reactive({ x <- 1 })
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_uninstalled_package_conditional() {
    // Same source as the conditional-attach-at-a-branch-join case, but this
    // time `shiny` is never registered as an installed package, deliberately.
    // Without a resolvable package, `reactive` never gets an NSE annotation in
    // the first place, so there's no attach to be conditional about, and the
    // ambiguity diagnostic can't fire. We report the uninstalled package
    // instead, so the user still gets a signal that analysis is degraded here.
    let db = TestDb::new();
    let source = "\
if (cond) library(shiny)
reactive({
    x <- 1
})
";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_uninstalled_package_unconditional() {
    let db = TestDb::new();
    let source = "library(shiny)\n";
    let file = new_file(&db, "a.R", source);

    insta::assert_snapshot!(render("a.R", source, file.diagnostics(&db)));
}

#[test]
fn test_diagnostic_source_cycle() {
    // `a.R` and `b.R` source each other, which R can't run. The recovery that
    // breaks the salsa cycle is the only place that knows, so the diagnostic is
    // raised there and anchored at the start of the file: under
    // `NoopImportsResolver` a bare `source()` isn't recognized as effectful, so
    // there's no recorded call to point at.
    let mut db = TestDb::new();
    let a_source = "source(\"b.R\")\n";
    let (a, _b) = cyclic_pair(&mut db, a_source, "source(\"a.R\")\n");

    insta::assert_snapshot!(render("w/a.R", a_source, a.diagnostics(&db)));
}

#[test]
fn test_diagnostic_source_cycle_reported_on_both_files() {
    // Salsa's `FallbackImmediate` hands every participant its fallback, not just
    // the one it re-entered, so both files are rebuilt degraded and both warn.
    // That's what lets a file-local diagnostic cover a cycle it can't name:
    // whichever file the user has open carries its own copy.
    let mut db = TestDb::new();
    let b_source = "source(\"a.R\")\n";
    let (a, b) = cyclic_pair(&mut db, "source(\"b.R\")\n", b_source);

    assert_eq!(a.diagnostics(&db).len(), 1);
    insta::assert_snapshot!(render("w/b.R", b_source, b.diagnostics(&db)));
}

#[test]
fn test_diagnostic_inherited_shadow() {
    // `a.R` binds `source` and then sources `b.R` through `base::source`, which
    // no binding can shadow. Inside `b.R`, its own bare `source("c.R")` was
    // analysed as base `source` (the scan knows nothing about source sites), but
    // `b.R`'s `imports()` now reaches `a.R`'s `source <- identity` through the
    // inherited band. That's the one call the two disagree about, so we say so
    // instead of silently picking a side.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let a = new_file(&db, "w/a.R", "source <- identity\nbase::source(\"b.R\")\n");
    let b_source = "foo <- 1\nsource(\"c.R\")\n";
    let b = new_file(&db, "w/b.R", b_source);
    let c = new_file(&db, "w/c.R", "foo\n");
    root.set_scripts(&mut db).to(vec![a, b, c]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render("w/b.R", b_source, b.diagnostics(&db)));
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_ordinary_sourcing() {
    // The check must not fire just because the inherited search path reaches
    // `base`, which really does bind `source`. Both views settle on the same
    // `Package(base)` layer, so there's no disagreement to report.
    //
    // `install_package_binding` rather than `install_packages`: the latter
    // registers a package with no files, so no `Package` layer binds anything
    // and the case this test is about wouldn't arise at all.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source"]);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "source(\"helpers.R\")\n");
    let helpers_source = "source(\"more.R\")\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_when_file_binds_the_name_after_the_call() {
    // `helpers.R` binds `source` itself, but only after the call. When
    // `source("more.R")` runs at top level, `helpers.R` hasn't bound `source`
    // yet, so the inherited `identity` runs when sourced by `main.R` and the
    // warning is valid.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "source <- identity\nbase::source(\"helpers.R\")\n",
    );
    let helpers_source = "source(\"more.R\")\nsource <- identity\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

/// Renders `h.R`'s diagnostics when `main.R` binds `source` to `identity`
/// before sourcing `h.R` through `base::source`.
fn inherited_source_binding_diagnostics(h_source: &str) -> String {
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "source <- identity\nbase::source(\"h.R\")\n",
    );
    let h = new_file(&db, "w/h.R", h_source);
    let donor = new_file(&db, "w/donor.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, h, donor]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    render("w/h.R", h_source, h.diagnostics(&db))
}

#[test]
fn test_diagnostic_no_inherited_shadow_in_a_function_body_when_file_binds_the_name() {
    // A function body reads the file's end-of-file bindings, where `h.R`'s own
    // `source <- identity` wins in every context. A `load()` call made at top
    // level before that binding would run the inherited `identity`, which this
    // view doesn't model.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "load <- function() source(\"donor.R\")\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_in_a_function_body() {
    // Without an own binding of `source`, the function body's call reads the
    // inherited `identity` when sourced by `main.R`.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "load <- function() source(\"donor.R\")\n"
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_in_nested_local_blocks_before_a_later_binding() {
    // `local()` bodies run at their call site while the file loads, so the call
    // runs before `h.R` binds `source` and still reads the inherited `identity`.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "local({ local(source(\"donor.R\")) })\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_in_a_local_block_inside_a_function_body() {
    // The `local()` block runs whenever `f()` is called, so the call reads the
    // file's end-of-file `source <- identity`.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "f <- function() local(source(\"donor.R\"))\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_in_a_function_body_inside_a_local_block() {
    // The function body is lazy even though the `local()` block around it runs
    // while the file loads.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "local({ f <- function() source(\"donor.R\") })\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_after_a_conditional_binding() {
    // When `flag` is false, the call reads the inherited `identity`.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "if (flag) source <- identity\nsource(\"donor.R\")\n"
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_string_callee_at_top_level() {
    // The later binding does not reach the string head.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "\"source\"(\"donor.R\")\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_a_string_callee_in_a_function_body() {
    // The function body reads the end-of-file binding.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "load <- function() \"source\"(\"donor.R\")\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_a_parenthesized_callee_in_a_function_body() {
    // The call starts at the parenthesis rather than at the use of `source`.
    insta::assert_snapshot!(inherited_source_binding_diagnostics(
        "load <- function() (source)(\"donor.R\")\nsource <- identity\n"
    ));
}

#[test]
fn test_diagnostic_inherited_attach_shadows_a_callee() {
    // `main.R` attaches a package exporting its own `library`, and that attach
    // reaches `helpers.R` only through inheritance. So `helpers.R`'s scan
    // resolved its `library(dplyr)` callee to base `library`, while `imports()`
    // resolves it to `shadowr::library`. This is the case a check keyed on `File`
    // layers alone misses, and attach ordering is most of what inheritance
    // contributes.
    //
    // `shadowr` deliberately shadows `library` rather than `source`: shadowing
    // `source` would also shadow `main.R`'s own `source("helpers.R")` call, which
    // would stop being effectful and take the whole inheritance edge with it.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "library(shadowr)\nsource(\"helpers.R\")\n");
    let helpers_source = "library(dplyr)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_attach_without_sources_shadows_a_callee() {
    // As above, but `shadowr` only exports `library`, with no sources. The
    // export alone shadows base `library` at runtime, and the effect check
    // decides by it, so the message must name `shadowr` too.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_exports(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "library(shadowr)\nsource(\"helpers.R\")\n");
    let helpers_source = "library(dplyr)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_when_neither_binding_is_effectful() {
    // `zzz-shadow.R` (autoloaded alongside `helpers.R` by the Shiny app) and
    // `main.R` both bind `library` to a plain function, so either winner leaves
    // the call equally non-NSE. The call is in a function body, which runs
    // after `zzz-shadow.R` has loaded.
    //
    // The shadow must be a successor. A predecessor prevents `library(dplyr)`
    // from reaching `semantic_calls()` during the eager scan.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let main = new_file(
        &db,
        "w/main.R",
        "library <- identity\nsource(\"R/helpers.R\")\n",
    );
    let helpers_source = "f <- function() library(dplyr)\n";
    let helpers = new_file(&db, "w/R/helpers.R", helpers_source);
    let shadow = new_file(&db, "w/R/zzz-shadow.R", "library <- function(...) NULL\n");
    root.set_scripts(&mut db)
        .to(vec![app, main, helpers, shadow]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/R/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

/// `helpers.R` resolves `mapper()` to `utils`, whose declaration looks up
/// `f` with `MatchFun`. Sourced by `main.R`, which attaches `other` first,
/// the call reaches `other::mapper()`, declared by `other`. The report
/// compares what each declaration looks up at this call's arguments.
fn mapper_lookup_shadows(other: &str) -> usize {
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "utils", &["mapper"]);
    install_package_binding(&mut db, "other", &["mapper"]);
    add_stub(
        &mut db,
        "utils",
        "mapper <- function(f, g) declare(oak({ MatchFun(.(f)) }))",
    );
    add_stub(&mut db, "other", other);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "library(other)\nsource(\"helpers.R\")\n");
    let helpers = new_file(&db, "w/helpers.R", "mapper(a, b)\n");
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    helpers
        .diagnostics(&db)
        .iter()
        .filter(|diagnostic| diagnostic.kind() == DiagnosticKind::InheritedShadow)
        .count()
}

/// `helpers.R` resolves `getter()` to `utils`, whose `GetFunction()` looks
/// the string up from the caller. Sourced by `main.R`, which attaches `other`
/// first, the call reaches `other::getter()`, whose declaration differs only
/// in where it looks up. The two treat the call differently exactly when the
/// index would record different lookups for them.
fn getter_lookup_shadows(other_envir: &str, call: &str) -> usize {
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "utils", &["getter"]);
    install_package_binding(&mut db, "other", &["getter"]);
    add_stub(
        &mut db,
        "utils",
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
    helpers
        .diagnostics(&db)
        .iter()
        .filter(|diagnostic| diagnostic.kind() == DiagnosticKind::InheritedShadow)
        .count()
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
        // Only `utils` looks up from the caller.
        (".(asNamespace(\"other\"))", "getter(\"a\")", 1),
        // `utils` ignores `envir`, while `other` looks up from a frame Oak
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
    helpers
        .diagnostics(&db)
        .iter()
        .filter(|diagnostic| diagnostic.kind() == DiagnosticKind::InheritedShadow)
        .count()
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
fn test_diagnostic_no_inherited_shadow_for_domain_only_callees() {
    // `requireNamespace()` and `loadNamespace()` declare only argument domains,
    // so shadowing them produces no inherited-shadow diagnostic. This also
    // applies to `requireNamespace()` inside `library()`'s `package` expression.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &[
        "source",
        "library",
        "requireNamespace",
        "loadNamespace",
    ]);
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "requireNamespace <- function(...) NULL\nloadNamespace <- identity\nsource(\"helpers.R\")\n",
    );
    let helpers_source = "\
requireNamespace(\"dplyr\")
f <- function() loadNamespace(\"dplyr\")
library(requireNamespace(\"dplyr\"), character.only = TRUE)
";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(helpers.diagnostics(&db), &Vec::new());
}

#[test]
fn test_diagnostic_inherited_shadow_at_top_level_before_a_later_siblings_binding() {
    // As above, but the call is at top level. Run by the Shiny app, it runs
    // before `zzz-shadow.R` and attaches `dplyr` through base's `library()`.
    // Sourced by `main.R`, it calls `identity()`.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let main = new_file(
        &db,
        "w/main.R",
        "library <- identity\nsource(\"R/helpers.R\")\n",
    );
    let helpers_source = "library(dplyr)\n";
    let helpers = new_file(&db, "w/R/helpers.R", helpers_source);
    let shadow = new_file(&db, "w/R/zzz-shadow.R", "library <- function(...) NULL\n");
    root.set_scripts(&mut db)
        .to(vec![app, main, helpers, shadow]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/R/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_follows_the_binding_at_the_call() {
    // `library(dplyr)` runs during `source()`. A possible binding of `library`
    // before that call makes the callee ambiguous, but a later binding does not.
    let inherited_shadows = |main_source: &str| {
        let mut db = TestDb::new();
        install_package_binding(&mut db, "base", &["source", "library"]);
        install_package_binding(&mut db, "dplyr", &[]);
        let root = workspace_root(&db, "w");
        let main = new_file(&db, "w/main.R", main_source);
        let helpers = new_file(&db, "w/helpers.R", "library(dplyr)\n");
        root.set_scripts(&mut db).to(vec![main, helpers]);
        db.workspace_roots().set_roots(&mut db).to(vec![root]);
        helpers
            .diagnostics(&db)
            .iter()
            .filter(|diagnostic| diagnostic.kind() == DiagnosticKind::InheritedShadow)
            .count()
    };

    assert_eq!(
        inherited_shadows("if (cond) library <- identity\nsource(\"helpers.R\")\n"),
        1
    );
    assert_eq!(
        inherited_shadows("source(\"helpers.R\")\nlibrary <- identity\n"),
        0
    );
}

#[test]
fn test_diagnostic_inherited_namespace_import_shadows_a_callee() {
    // Same shape as `test_diagnostic_inherited_attach_shadows_a_callee`, but the
    // sourcing side reaches `library` through `mypkg`'s NAMESPACE
    // (`importFrom(shadowr, library)`) rather than through a `library()` call,
    // pinning the `ImportLayer::From` arm of `describe_source`.
    //
    // `mypkg` imports `library` rather than `source` deliberately. Shadowing
    // `source` would stop `main.R`'s own `source("helpers.R")` from being
    // effectful and take the inheritance edge with it.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);

    let root = workspace_root(&db, "w/mypkg");
    let namespace = Namespace {
        imports: vec![Import {
            name: "library".to_string(),
            package: "shadowr".to_string(),
        }],
        ..Default::default()
    };
    let pkg = Package::new(
        &db,
        file_path("w/mypkg/DESCRIPTION"),
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let main = File::new(
        &db,
        file_path("w/mypkg/R/main.R"),
        FileRevision::zero(),
        Some("source(\"helpers.R\")\n".to_string()),
        Some(pkg),
    );
    pkg.set_source_files(&mut db, vec![main]);
    root.set_packages(&mut db).to(vec![pkg]);

    let helpers_source = "library(dplyr)\n";
    let helpers = new_file(&db, "w/mypkg/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // Fails fast if `source()` path anchoring changes, since the whole fixture
    // rests on this edge existing.
    assert_eq!(helpers.sourced_by(&db).as_slice(), [main]);

    insta::assert_snapshot!(render(
        "w/mypkg/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_own_attach_ordering() {
    // `helpers.R`'s `library(dplyr)` runs inside `local()`, before its own
    // top-level `library(shadowr)`, so the scan resolved that callee to base
    // `library` while the end-of-file read view resolves it to
    // `shadowr::library`. A real disagreement, but caused by `helpers.R`'s own
    // ordering, not by anything it inherits, so blaming the source site would be
    // wrong. Authored shadowing belongs to `EffectAmbiguity`.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "source(\"helpers.R\")\n");
    let helpers_source = "local({\n  library(dplyr)\n})\nlibrary(shadowr)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_not_masked_by_an_agreeing_context() {
    // `mypkg/R/main.R` agrees through `importFrom(base, library)`, but
    // `zzscript.R` resolves `library` through `shadowr`. The contexts are
    // alternative runtimes, so flattening them would hide this disagreement.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);

    let root = workspace_root(&db, "w");
    let namespace = Namespace {
        imports: vec![Import {
            name: "library".to_string(),
            package: "base".to_string(),
        }],
        ..Default::default()
    };
    let pkg = Package::new(
        &db,
        file_path("w/mypkg/DESCRIPTION"),
        "mypkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let main = File::new(
        &db,
        file_path("w/mypkg/R/main.R"),
        FileRevision::zero(),
        Some("source(\"helpers.R\")\n".to_string()),
        Some(pkg),
    );
    pkg.set_source_files(&mut db, vec![main]);
    root.set_packages(&mut db).to(vec![pkg]);

    let helpers_source = "library(dplyr)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let script = new_file(
        &db,
        "w/zzscript.R",
        "library(shadowr)\nbase::source(\"helpers.R\")\n",
    );
    root.set_scripts(&mut db).to(vec![helpers, script]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    // Require both source edges. This masking case needs one matching and one
    // differing context.
    assert_eq!(helpers.sourced_by(&db).as_slice(), [main, script]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_names_every_differing_context() {
    // `a.R` shadows `source` locally and `b.R` resolves it through `shadowr`, so
    // both differ from the standalone effect. Report one diagnostic with both
    // contexts rather than two squiggles on one call.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source"]);
    install_package_binding(&mut db, "shadowr", &["source"]);
    let root = workspace_root(&db, "w");
    let a = new_file(&db, "w/a.R", "source <- identity\nbase::source(\"c.R\")\n");
    let b = new_file(&db, "w/b.R", "library(shadowr)\nbase::source(\"c.R\")\n");
    let c_source = "source(\"d.R\")\n";
    let c = new_file(&db, "w/c.R", c_source);
    let d = new_file(&db, "w/d.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![a, b, c, d]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render("w/c.R", c_source, c.diagnostics(&db)));
}

#[test]
fn test_diagnostic_inherited_shadow_when_only_the_standalone_view_binds() {
    // In a function body, standalone `helpers.R` resolves `library` through
    // its Shiny-autoloaded `R/` sibling. The `main.R` source-site context
    // excludes that sibling and reaches base's builtin without a scanned base
    // root.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let main = new_file(&db, "w/main.R", "source(\"R/helpers.R\")\n");
    let helpers_source = "f <- function() library(dplyr)\n";
    let helpers = new_file(&db, "w/R/helpers.R", helpers_source);
    let shadow = new_file(&db, "w/R/zzz-shadow.R", "library <- function(...) NULL\n");
    root.set_scripts(&mut db)
        .to(vec![app, main, helpers, shadow]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/R/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_loader_only_sibling_attach() {
    // In a function body, standalone `helpers.R` sees `shadowr` through
    // `loadSupport()` and its `R/` sibling. The `run.R` context excludes that
    // sibling and falls through to base.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "shadowr", &["library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let run = new_file(&db, "w/run.R", "source(\"R/helpers.R\")\n");
    let helpers_source = "f <- function() library(dplyr)\n";
    let helpers = new_file(&db, "w/R/helpers.R", helpers_source);
    let zzz = new_file(&db, "w/R/zzz.R", "library(shadowr)\n");
    root.set_scripts(&mut db).to(vec![app, run, helpers, zzz]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/R/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_at_top_level_before_a_later_siblings_binding() {
    // A top-level call runs before the Shiny app loads `zzz-shadow.R`, so it
    // reaches base's `library()` in both contexts.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "dplyr", &[]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let main = new_file(&db, "w/main.R", "source(\"R/helpers.R\")\n");
    let helpers = new_file(&db, "w/R/helpers.R", "library(dplyr)\n");
    let shadow = new_file(&db, "w/R/zzz-shadow.R", "library <- function(...) NULL\n");
    root.set_scripts(&mut db)
        .to(vec![app, main, helpers, shadow]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(helpers.diagnostics(&db), &Vec::new());
}

#[test]
fn test_diagnostic_no_inherited_shadow_from_a_later_siblings_attach_at_top_level() {
    // `a.R`'s top-level `tar_source()` runs before `b.R` attaches `other`, so
    // it resolves to `targets` on its own as when `run.R` sources `a.R`. The
    // own context's run order, which ranks `b.R`'s `other` above `a.R`'s
    // `targets` for function bodies, must not leak into this comparison.
    // `tar_source()` defaults to sourcing `R/`, which would make `a.R` source
    // itself, hence the explicit path.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "library"]);
    install_package_binding(&mut db, "targets", &["tar_source"]);
    install_package_binding(&mut db, "other", &["tar_source"]);
    let root = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let run = new_file(&db, "w/run.R", "source(\"R/a.R\")\n");
    let a_source = "library(targets)\ntar_source(\"none.R\")\n";
    let a = new_file(&db, "w/R/a.R", a_source);
    let b = new_file(&db, "w/R/b.R", "library(other)\n");
    root.set_scripts(&mut db).to(vec![app, run, a, b]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);
    assert_eq!(a.sourced_by(&db), &vec![run]);

    assert_eq!(a.diagnostics(&db), &Vec::new());
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_nested_value_callee() {
    // Only the nested `c()` call is ambiguous, since `source()` resolves the
    // same way in both contexts. Standalone analysis infers "more.R" through
    // base `c()`, but cannot infer a path through `main.R`'s binding of `c`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"other.R\"\nsource(\"helpers.R\")\n",
    );
    let helpers_source = "source(c(\"more.R\"))\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_an_effect_callee_also_consulted_for_its_value() {
    // Evaluating the `assign()` name makes `c()` consult `source` for a value
    // handler, which neither context has, so the value usage agrees. The
    // effect usage of the same call differs, and must still be reported.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "source <- function(...) NULL\nbase::source(\"helpers.R\")\n",
    );
    let helpers_source = "assign(c(source(\"more.R\")), 1)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_value_callee_of_a_definition() {
    // `assign()` produces a definition, not a semantic call, but the bound name
    // still came from `c()`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"y\"\nsource(\"helpers.R\")\n",
    );
    let helpers_source = "assign(c(\"x\"), 1)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_value_callee_that_failed_to_evaluate() {
    // Report the differing value handlers even though neither context yields
    // a static path. Standalone analysis uses base `c()` but cannot evaluate
    // `path`, while `main.R`'s binding of `c` has no value handler.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"other.R\"\nsource(\"helpers.R\")\n",
    );
    let helpers_source = "source(c(path))\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_inherited_shadow_for_a_value_callee_read_through_a_binding() {
    // Preserve the failed evaluation's lookup through the alias so
    // `source(q)` reports the same ambiguity as `source(c(path))`.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"other.R\"\nsource(\"helpers.R\")\n",
    );
    let helpers_source = "p <- c(path)\nq <- p\nsource(q)\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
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
fn test_diagnostic_no_inherited_shadow_for_an_unread_binding() {
    // No effect reads `p`, so its callee lookup must not produce a diagnostic.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"other.R\"\nsource(\"helpers.R\")\n",
    );
    let helpers = new_file(&db, "w/helpers.R", "p <- c(\"more.R\")\n");
    root.set_scripts(&mut db).to(vec![main, helpers]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(helpers.diagnostics(&db), &Vec::new());
}

#[test]
fn test_diagnostic_source_cycle_through_a_path_read_from_a_binding() {
    let mut db = TestDb::new();
    let (a, b) = cyclic_pair(&mut db, "p <- \"b.R\"\nsource(p)\n", "source(\"a.R\")\n");
    for file in [a, b] {
        let diagnostics = file.diagnostics(&db);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind(), DiagnosticKind::SourceCycle);
    }
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_a_function_local_value_callee() {
    // The `c` that `source()` consults is the function's own binding in every
    // context, so `main.R`'s `c` can't change it.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main = new_file(
        &db,
        "w/main.R",
        "c <- function(...) \"other.R\"\nsource(\"helpers.R\")\n",
    );
    let helpers_source =
        "f <- function() {\n  c <- function(...) \"more.R\"\n  source(c(\"more.R\"))\n}\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_no_inherited_shadow_for_a_value_callee_in_ordinary_sourcing() {
    // Both contexts resolve `c` to base, so the inferred path is the same.
    let mut db = TestDb::new();
    install_package_binding(&mut db, "base", &["source", "c"]);
    let root = workspace_root(&db, "w");
    let main = new_file(&db, "w/main.R", "source(\"helpers.R\")\n");
    let helpers_source = "source(c(\"more.R\"))\n";
    let helpers = new_file(&db, "w/helpers.R", helpers_source);
    let more = new_file(&db, "w/more.R", "x <- 1\n");
    root.set_scripts(&mut db).to(vec![main, helpers, more]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    insta::assert_snapshot!(render(
        "w/helpers.R",
        helpers_source,
        helpers.diagnostics(&db)
    ));
}

/// Register an installed package that really binds and exports `symbols`, so
/// `Package::resolve` finds them. `install_packages` registers packages with no
/// files, which makes every `Package` layer inert. Additive across calls, so
/// several fixtures can coexist.
fn install_package_binding(db: &mut TestDb, name: &str, symbols: &[&str]) {
    let pkg = install_package_exports(db, name, symbols);
    let contents: String = symbols
        .iter()
        .map(|symbol| format!("{symbol} <- function(...) NULL\n"))
        .collect();
    let file = File::new(
        db,
        file_path(&format!("libs/{name}/R/exports.R")),
        FileRevision::zero(),
        Some(contents),
        Some(pkg),
    );
    pkg.set_source_files(db, vec![file]);
}

/// Register an installed package whose NAMESPACE exports `symbols` but which
/// has no source files, so it binds the names without definitions.
fn install_package_exports(db: &mut TestDb, name: &str, symbols: &[&str]) -> Package {
    let root = library_root(db, &format!("libs/{name}"));
    let namespace = Namespace {
        exports: SortedVec::from_vec(symbols.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    let pkg = Package::new(
        db,
        file_path(&format!("libs/{name}/DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    root.set_packages(db).to(vec![pkg]);

    let mut roots = db.library_roots().roots(db).clone();
    roots.push(root);
    set_library_roots(db, roots);
    pkg
}

/// Two workspace scripts at `w/a.R` and `w/b.R`, whose contents are expected to
/// `source()` each other.
fn cyclic_pair(db: &mut TestDb, a_source: &str, b_source: &str) -> (File, File) {
    let root = workspace_root(db, "w");
    let a = new_file(db, "w/a.R", a_source);
    let b = new_file(db, "w/b.R", b_source);
    root.set_scripts(db).to(vec![a, b]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    (a, b)
}

#[test]
fn test_diagnostic_source_cycle_with_three_participants() {
    // `a.R` -> `b.R` -> `c.R` -> `a.R`. Recovery isn't special-cased to
    // pairs: every file on the ring gets its own `SourceCycle` diagnostic.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let a_source = "source(\"b.R\")\n";
    let b_source = "source(\"c.R\")\n";
    let c_source = "source(\"a.R\")\n";
    let a = new_file(&db, "w/a.R", a_source);
    let b = new_file(&db, "w/b.R", b_source);
    let c = new_file(&db, "w/c.R", c_source);
    root.set_scripts(&mut db).to(vec![a, b, c]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(a.diagnostics(&db).len(), 1);
    assert_eq!(b.diagnostics(&db).len(), 1);
    assert_eq!(c.diagnostics(&db).len(), 1);
    insta::assert_snapshot!(render("w/a.R", a_source, a.diagnostics(&db)));
}

#[test]
fn test_diagnostic_source_cycle_not_reported_on_a_caller_outside_the_cycle() {
    // `main.R` sources into the cyclic `a.R` / `b.R` pair but isn't itself a
    // cycle participant. `FallbackImmediate` fans out to the files salsa
    // actually re-entered, not to every caller reachable from them, so
    // `main.R` stays clean while `a.R` and `b.R` each get one diagnostic.
    let mut db = TestDb::new();
    let root = workspace_root(&db, "w");
    let main_source = "source(\"a.R\")\n";
    let a_source = "source(\"b.R\")\n";
    let b_source = "source(\"a.R\")\n";
    let main = new_file(&db, "w/main.R", main_source);
    let a = new_file(&db, "w/a.R", a_source);
    let b = new_file(&db, "w/b.R", b_source);
    root.set_scripts(&mut db).to(vec![main, a, b]);
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert!(main.diagnostics(&db).is_empty());
    assert_eq!(a.diagnostics(&db).len(), 1);
    assert_eq!(b.diagnostics(&db).len(), 1);
}

const BACK_EDGE_SOURCING: &str = "library(pkga)\nsource(\"R/b.R\")\n";
const BACK_EDGE_SUCCESSOR: &str = "library(pkgb)\n";
const PKG_BACK_EDGE_SOURCING: &str = "library(pkga)\nsource(\"pkg/R/b.R\")\n";
const TESTTHAT_BACK_EDGE_SOURCING: &str = "library(pkga)\nsource(\"pkg/tests/testthat/setup.R\")\n";

#[test]
fn test_diagnostic_source_cycle_shiny_autoload_sourcing_file() {
    // `R/a.R` is the file that actually writes the `source()` call, so the
    // "mutual `source()` calls" wording is at least half true here.
    let mut db = TestDb::new();
    let (a, _b) = shiny_back_edge(&mut db);

    insta::assert_snapshot!(render("w/R/a.R", BACK_EDGE_SOURCING, a.diagnostics(&db)));
}

#[test]
fn test_diagnostic_source_cycle_shiny_autoload_successor() {
    // `R/b.R` contains no `source()` call at all. It is degraded because
    // `FallbackImmediate` hands every cycle participant its fallback, so the
    // message's premise is simply false for this file.
    let mut db = TestDb::new();
    let (_a, b) = shiny_back_edge(&mut db);

    insta::assert_snapshot!(render("w/R/b.R", BACK_EDGE_SUCCESSOR, b.diagnostics(&db)));
}

#[test]
fn test_diagnostic_source_cycle_package_collation_sourcing_file() {
    let mut db = TestDb::new();
    let (a, _b) = package_back_edge(&mut db);

    insta::assert_snapshot!(render(
        "w/pkg/R/a.R",
        PKG_BACK_EDGE_SOURCING,
        a.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_source_cycle_package_collation_successor() {
    // `source()` inside a package's `R/` is already wrong on its own, and
    // `b.R` carries the same generic message without having written one.
    let mut db = TestDb::new();
    let (_a, b) = package_back_edge(&mut db);

    insta::assert_snapshot!(render(
        "w/pkg/R/b.R",
        BACK_EDGE_SUCCESSOR,
        b.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_source_cycle_testthat_support_sourcing_file() {
    let mut db = TestDb::new();
    let (helper, _setup) = testthat_back_edge(&mut db);

    insta::assert_snapshot!(render(
        "w/pkg/tests/testthat/helper.R",
        TESTTHAT_BACK_EDGE_SOURCING,
        helper.diagnostics(&db)
    ));
}

#[test]
fn test_diagnostic_source_cycle_testthat_support_successor() {
    // testthat already sources `setup.R` after `helper.R`, so the explicit
    // call is a double load rather than a cycle the user wrote.
    let mut db = TestDb::new();
    let (_helper, setup) = testthat_back_edge(&mut db);

    insta::assert_snapshot!(render(
        "w/pkg/tests/testthat/setup.R",
        BACK_EDGE_SUCCESSOR,
        setup.diagnostics(&db)
    ));
}

/// Query `first`'s diagnostics before anything else touches `db`, then read
/// `second`'s diagnostics and both files' `imports()`. Returns rendered
/// diagnostics and import shapes for `first` then `second`, so callers can
/// compare across entry orders.
fn probe_entry_order(
    db: &TestDb,
    first: File,
    first_path: &str,
    first_source: &str,
    second: File,
    second_path: &str,
    second_source: &str,
) -> (String, String, Vec<String>, Vec<String>) {
    let first_render = render(first_path, first_source, first.diagnostics(db));
    let second_render = render(second_path, second_source, second.diagnostics(db));
    let first_shape = shape(db, first.imports(db));
    let second_shape = shape(db, second.imports(db));
    (first_render, second_render, first_shape, second_shape)
}

#[test]
fn test_diagnostic_source_cycle_shiny_autoload_entry_order_does_not_matter() {
    // PR 1393's central finding: which query salsa re-enters, and therefore
    // which recovery handler fires, depends on which file is queried first.
    // Build two separate databases, enter one via the sourcing file and the
    // other via its successor, and require the same outcome either way.
    let mut sourcing_first = TestDb::new();
    let (a1, b1) = shiny_back_edge(&mut sourcing_first);
    let (a1_render, b1_render, a1_shape, b1_shape) = probe_entry_order(
        &sourcing_first,
        a1,
        "w/R/a.R",
        BACK_EDGE_SOURCING,
        b1,
        "w/R/b.R",
        BACK_EDGE_SUCCESSOR,
    );

    let mut successor_first = TestDb::new();
    let (a2, b2) = shiny_back_edge(&mut successor_first);
    let (b2_render, a2_render, b2_shape, a2_shape) = probe_entry_order(
        &successor_first,
        b2,
        "w/R/b.R",
        BACK_EDGE_SUCCESSOR,
        a2,
        "w/R/a.R",
        BACK_EDGE_SOURCING,
    );

    assert_eq!(a1_render, a2_render);
    assert_eq!(b1_render, b2_render);
    assert_eq!(a1_shape, a2_shape);
    assert_eq!(b1_shape, b2_shape);
}

#[test]
fn test_diagnostic_source_cycle_package_collation_entry_order_does_not_matter() {
    let mut sourcing_first = TestDb::new();
    let (a1, b1) = package_back_edge(&mut sourcing_first);
    let (a1_render, b1_render, a1_shape, b1_shape) = probe_entry_order(
        &sourcing_first,
        a1,
        "w/pkg/R/a.R",
        PKG_BACK_EDGE_SOURCING,
        b1,
        "w/pkg/R/b.R",
        BACK_EDGE_SUCCESSOR,
    );

    let mut successor_first = TestDb::new();
    let (a2, b2) = package_back_edge(&mut successor_first);
    let (b2_render, a2_render, b2_shape, a2_shape) = probe_entry_order(
        &successor_first,
        b2,
        "w/pkg/R/b.R",
        BACK_EDGE_SUCCESSOR,
        a2,
        "w/pkg/R/a.R",
        PKG_BACK_EDGE_SOURCING,
    );

    assert_eq!(a1_render, a2_render);
    assert_eq!(b1_render, b2_render);
    assert_eq!(a1_shape, a2_shape);
    assert_eq!(b1_shape, b2_shape);
}

#[test]
fn test_diagnostic_source_cycle_testthat_support_entry_order_does_not_matter() {
    let mut sourcing_first = TestDb::new();
    let (helper1, setup1) = testthat_back_edge(&mut sourcing_first);
    let (helper1_render, setup1_render, helper1_shape, setup1_shape) = probe_entry_order(
        &sourcing_first,
        helper1,
        "w/pkg/tests/testthat/helper.R",
        TESTTHAT_BACK_EDGE_SOURCING,
        setup1,
        "w/pkg/tests/testthat/setup.R",
        BACK_EDGE_SUCCESSOR,
    );

    let mut successor_first = TestDb::new();
    let (helper2, setup2) = testthat_back_edge(&mut successor_first);
    let (setup2_render, helper2_render, setup2_shape, helper2_shape) = probe_entry_order(
        &successor_first,
        setup2,
        "w/pkg/tests/testthat/setup.R",
        BACK_EDGE_SUCCESSOR,
        helper2,
        "w/pkg/tests/testthat/helper.R",
        TESTTHAT_BACK_EDGE_SOURCING,
    );

    assert_eq!(helper1_render, helper2_render);
    assert_eq!(setup1_render, setup2_render);
    assert_eq!(helper1_shape, helper2_shape);
    assert_eq!(setup1_shape, setup2_shape);
}

#[test]
fn test_diagnostic_source_cycle_confined_to_its_own_workspace_root() {
    // Two workspace roots: `w` runs a Shiny app with a back-edge cycle in its
    // `R/` autoload, `h` is an unrelated healthy workspace. Recovery degrades
    // every cycle participant, and `h`'s file is not one, so it must come out
    // clean even though both roots share the same `WorkspaceRoots` and
    // `LibraryRoots` inputs.
    let mut db = TestDb::new();
    install_packages(&mut db, &["base", "shiny", "pkga", "pkgb", "pkgc"]);

    let cycling = workspace_root(&db, "w");
    let app = new_file(&db, "w/app.R", "shinyApp(ui, server)\n");
    let a = new_file(&db, "w/R/a.R", BACK_EDGE_SOURCING);
    let b = new_file(&db, "w/R/b.R", BACK_EDGE_SUCCESSOR);
    cycling.set_scripts(&mut db).to(vec![app, a, b]);

    let healthy = workspace_root(&db, "h");
    let healthy_source = "library(pkgc)\n";
    let healthy_file = new_file(&db, "h/main.R", healthy_source);
    healthy.set_scripts(&mut db).to(vec![healthy_file]);

    db.workspace_roots()
        .set_roots(&mut db)
        .to(vec![cycling, healthy]);

    assert_eq!(a.diagnostics(&db).len(), 1);
    assert_eq!(b.diagnostics(&db).len(), 1);
    assert!(healthy_file.diagnostics(&db).is_empty());
    assert_eq!(shape(&db, healthy_file.imports(&db)), vec![
        "Package(pkgc)".to_string(),
        "Package(base)".to_string(),
    ]);
}

/// A Shiny app whose autoloaded `R/a.R` sources its collation successor
/// `R/b.R`. Returns the two `R/` files, sourcing file first.
fn shiny_back_edge(db: &mut TestDb) -> (File, File) {
    install_packages(db, &["base", "shiny", "pkga", "pkgb"]);
    let root = workspace_root(&*db, "w");
    let app = new_file(&*db, "w/app.R", "shinyApp(ui, server)\n");
    let a = new_file(&*db, "w/R/a.R", BACK_EDGE_SOURCING);
    let b = new_file(&*db, "w/R/b.R", BACK_EDGE_SUCCESSOR);
    root.set_scripts(db).to(vec![app, a, b]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    (a, b)
}

/// The same back edge inside a package's `R/` collation.
fn package_back_edge(db: &mut TestDb) -> (File, File) {
    install_packages(db, &["base", "pkga", "pkgb"]);
    let workspace = workspace_root(&*db, "w");
    let pkg = back_edge_package(&*db);
    let a = package_file(&*db, "w/pkg/R/a.R", PKG_BACK_EDGE_SOURCING, pkg);
    let b = package_file(&*db, "w/pkg/R/b.R", BACK_EDGE_SUCCESSOR, pkg);
    pkg.set_source_files(db, vec![a, b]);
    workspace.set_packages(db).to(vec![pkg]);
    db.workspace_roots().set_roots(db).to(vec![workspace]);
    (a, b)
}

/// The same back edge across testthat support files, which sort `helper.R`
/// before `setup.R`.
fn testthat_back_edge(db: &mut TestDb) -> (File, File) {
    install_packages(db, &["testthat", "base", "pkga", "pkgb"]);
    let workspace = workspace_root(&*db, "w");
    let pkg = back_edge_package(&*db);
    let helper = package_file(
        &*db,
        "w/pkg/tests/testthat/helper.R",
        TESTTHAT_BACK_EDGE_SOURCING,
        pkg,
    );
    let setup = package_file(
        &*db,
        "w/pkg/tests/testthat/setup.R",
        BACK_EDGE_SUCCESSOR,
        pkg,
    );
    pkg.set_scripts(db).to(vec![helper, setup]);
    workspace.set_packages(db).to(vec![pkg]);
    db.workspace_roots().set_roots(db).to(vec![workspace]);
    (helper, setup)
}

fn back_edge_package(db: &TestDb) -> Package {
    Package::new(
        db,
        file_path("w/pkg/DESCRIPTION"),
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(Namespace::default()),
        PackageFiles::default(),
        Vec::new(),
    )
}

fn package_file(db: &TestDb, path: &str, contents: &str, pkg: Package) -> File {
    File::new(
        db,
        file_path(path),
        FileRevision::zero(),
        Some(contents.to_string()),
        Some(pkg),
    )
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
        install_library(&mut db, &[(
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
            "package `front`"
        } else {
            "a binding in `main.R`"
        };
        for diagnostic in diagnostics {
            assert_eq!(diagnostic.message(), format!("This `source` call has an ambiguous effect.\nIt resolves through package `base` when the file is sourced on its own, and to {supplier} when sourced by `main.R`."));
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
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].message(), "This `source` call has an ambiguous effect.\nIt resolves through package `base` when the file is sourced on its own, and to a binding in `helpers.R` when sourced by `main.R`.");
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
    assert_eq!(diagnostic.message(), "This `c()` call resolves differently depending on the sourcing context.\nIt resolves through package `base` when the file is sourced on its own, and to a binding in `main.R` when sourced by `main.R`.");
}

#[test]
fn test_shared_frame_across_namespace_and_script_callers() {
    let warning = "This `source` call has an ambiguous effect.\nIt resolves through package `base` when the file is sourced on its own, and to a binding in `z.R` when sourced by `mid.R`.";
    for (code, expected) in [
        ("source('donor.R')", vec![warning]),
        ("source <- 1; source('donor.R')", vec![]),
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
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message())
                .collect::<Vec<_>>(),
            expected
        );
    }
}
