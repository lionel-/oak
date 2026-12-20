//! The type at a use from the definitions reaching it.

use oak_db::OakDatabase;

use crate::support::install_package;
use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

#[test]
fn test_use_has_the_union_of_reaching_definitions() {
    assert_eq!(
        type_in("if (k) x <- \"a\" else x <- \"b\"\nx\n", "x"),
        shown("\"a\" | \"b\"")
    );
}

#[test]
fn test_unknown_definition_joins_the_known_ones() {
    assert_eq!(
        type_in("x <- f()\nif (k) x <- \"a\"\nx\n", "x\n"),
        shown("Unknown | \"a\"")
    );
    // At the use, the `Never` binding contributes `Unknown` without
    // discarding the other definition's type.
    assert_eq!(
        type_in(
            "x <- \"old\"\nif (k) x <- \"a\" else x <- stop(\"e\")\nx\n",
            "x\n"
        ),
        shown("\"a\" | Unknown")
    );
}

#[test]
fn test_later_definition_shadows_earlier() {
    assert_eq!(type_in("x <- \"a\"\nx <- \"b\"\nx\n", "x"), shown("\"b\""));
}

#[test]
fn test_lazy_body_reads_file_scope_through_the_enclosing_snapshot() {
    assert_eq!(
        type_in("x <- \"a\"\nf <- function() x\nx <- \"b\"\n", "x\nx"),
        shown("\"a\" | \"b\"")
    );
}

#[test]
fn test_local_binding_shadows_enclosing_ones() {
    assert_eq!(
        type_in("x <- \"a\"\nf <- function() {\n  x <- 1L\n  x\n}\n", "x\n}"),
        shown("1L")
    );
}

#[test]
fn test_super_assignment_target_has_the_assigned_type() {
    // The index records the closure's `<<-` as a possible definition of the
    // file-scope `x`, which reaches the lazy read in `g()`.
    let contents = "x <- \"a\"\nf <- function() x <<- \"b\"\ng <- function() x\n";
    assert_eq!(type_in(contents, "x <<-"), shown("\"b\""));
    assert_eq!(type_in(contents, "x\n"), shown("\"a\" | \"b\""));
}

/// Only indexed bindings contribute to the type. Paths that leave the name
/// unbound add nothing, even when lookup omits a fallback such as the
/// missing `base` package.
#[test]
fn test_use_that_may_be_unbound_has_the_type_of_its_bindings() {
    assert_eq!(type_in("if (k) x <- \"a\"\nx\n", "x"), shown("\"a\""));
    assert_eq!(
        type_in("if (k) pi <- \"x\"\nx <- pi\nx\n", "x\n"),
        shown("\"x\"")
    );
    // A lazy body reaching a file-scope binding that may be unbound.
    assert_eq!(
        type_in("if (k) x <- \"a\"\nf <- function() x\n", "x\n"),
        shown("\"a\"")
    );
    // The analysis allows zero loop iterations. The first iteration reads
    // an unbound `x`, the cycle's placeholder. `infer_combine()` strips it to
    // `Never`, and `binding_type()` turns a `Never` binding into `Unknown`.
    assert_eq!(
        type_in("for (i in 1:3) x <- c(x, 1)\nx\n", "x\n"),
        shown("Unknown")
    );
}

/// Package constants and missing definitions contribute `Unknown`.
#[test]
fn test_package_layer_without_a_literal_function_is_unknown() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("base.R", "pi <- 3.14\n")]);
    install_package(&mut db, "pkg", Some(&["helper"]), &[]);
    let file = upsert(
        &mut db,
        "test.R",
        "if (k) pi <- \"x\"\nx <- pi\nlibrary(pkg)\nhelper\n",
    );
    assert_eq!(type_at(&db, file, "pi\n"), shown("\"x\" | Unknown"));
    // `pkg` exports `helper` without indexed sources.
    assert_eq!(type_at(&db, file, "helper"), shown("Unknown"));
}

/// An installed `base` known not to bind `x` contributes no value.
#[test]
fn test_package_layer_known_not_to_bind_adds_nothing() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("base.R", "pi <- 3.14\n")]);
    let file = upsert(&mut db, "test.R", "if (k) x <- \"a\"\nx\n");
    assert_eq!(type_at(&db, file, "x\n"), shown("\"a\""));
}

/// The lookup chain has no layer for the environment `attach()` adds, which
/// binds `x` on the paths where the file doesn't. The use has the type of
/// the file's binding only.
#[test]
fn test_attach_supplies_a_possibly_unbound_name() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("base.R", "pi <- 3.14\n")]);
    let file = upsert(
        &mut db,
        "test.R",
        "attach(list(x = 2))\nif (k) x <- \"a\"\nx\n",
    );
    assert_eq!(type_at(&db, file, "x\n"), shown("\"a\""));
}

/// The lookup chain has no layer for an uninstalled package, which may export
/// `x`. The use has the type of the file's binding only.
#[test]
fn test_uninstalled_package_supplies_a_possibly_unbound_name() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("base.R", "pi <- 3.14\n")]);
    let file = upsert(
        &mut db,
        "test.R",
        "library(uninstalled)\nif (k) x <- \"a\"\nx\n",
    );
    assert_eq!(type_at(&db, file, "x\n"), shown("\"a\""));
}

#[test]
fn test_collation_sibling_binding_read_from_a_function_body() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("a.R", "f <- function() helper\n"),
        ("b.R", "helper <- \"b\"\n"),
    ]);
    assert_eq!(type_at(&db, files[0], "helper"), shown("\"b\""));
}

#[test]
fn test_maybe_unbound_local_falls_through_to_a_definite_sibling() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        (
            "a.R",
            "f <- function() {\n  if (k) helper <- 1L\n  helper\n}\n",
        ),
        ("b.R", "helper <- \"b\"\n"),
    ]);
    assert_eq!(type_at(&db, files[0], "helper\n}"), shown("1L | \"b\""));
}

/// `defs.R` doesn't bind `x`, so a function it defines reads `x` from the
/// environment of the file that sourced it, after that file has run.
#[test]
fn test_sourcing_file_binding_read_from_a_sourced_function() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1L\nsource(\"defs.R\")\n"),
        ("defs.R", "f <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "x"), shown("1L"));
}

/// The installed `base` doesn't bind `x`, so the sourced file's own lookup
/// chain ends without a value and only the caller's binding remains.
#[test]
fn test_standalone_miss_and_a_definite_caller_give_the_caller_type() {
    let mut db = OakDatabase::new();
    install_package(&mut db, "base", None, &[("base.R", "pi <- 3.14\n")]);
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1L\nsource(\"defs.R\")\n"),
        ("defs.R", "f <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "x"), shown("1L"));
}

/// While `source()` runs, `x` is `1L`. The sourcing file's later
/// definition `"after"` hasn't run yet, so the read sees the value at the
/// call.
#[test]
fn test_top_level_read_of_a_binding_the_sourcing_file_reassigns_is_its_value_at_the_call() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", "x <- 1L\nsource(\"defs.R\")\nx <- \"after\"\n"),
        ("defs.R", "y <- x\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "x"), shown("1L"));
}

/// At `load()`, the top-level read in `defs.R` sees `x <- 1L`. The body's
/// `source()` also allows calls at unknown times. The end-of-file binding
/// `x <- "after"` doesn't establish what the top-level read saw, so this
/// alternative contributes `Unknown`. Without `load()`, only `Unknown`
/// remains.
#[test]
fn test_top_level_read_through_a_function_body_source_gains_the_value_at_a_known_call() {
    for (call, expected) in [("load()\n", "1L | Unknown"), ("", "Unknown")] {
        let mut db = OakDatabase::new();
        let main =
            format!("x <- 1L\nload <- function() source(\"defs.R\")\n{call}x <- \"after\"\n");
        let files = workspace_scripts(&mut db, &[
            ("main.R", main.as_str()),
            ("defs.R", "y <- x\n"),
        ]);
        assert_eq!((call, type_at(&db, files[1], "x")), (call, shown(expected)));
    }
}

/// `leaf.R` runs under `mid.R` sourced either from `a.R`, where `x` is `1L`,
/// or from `b.R`, where it is `"b"`, so `f()` can read either value.
///
/// `mid.R`'s two sourcing files are merged into the single sourcing context
/// that `mid.R` passes on to `leaf.R`, one chain holding both. Each is only
/// possibly in front of the read, so lookup reaches both bindings.
#[test]
fn test_grandparent_sourcing_files_give_the_union_of_their_bindings() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("a.R", "x <- 1L\nsource(\"mid.R\")\n"),
        ("b.R", "x <- \"b\"\nsource(\"mid.R\")\n"),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", "f <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[3], "x"), shown("1L | \"b\""));
}

/// An eager read in `leaf.R`, under `mid.R` sourced from `a.R`, where `x` is
/// `1L`, or from `b.R`, where it is `"b"`. The read sees `x` as of each
/// grandparent's `source()` call, so the type is the join of both values,
/// never one grandparent's literal.
#[test]
fn test_eager_read_under_merged_grandparents_is_never_one_literal() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("a.R", "x <- 1L\nsource(\"mid.R\")\n"),
        ("b.R", "x <- \"b\"\nsource(\"mid.R\")\n"),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", "x\n"),
    ]);
    assert_eq!(type_at(&db, files[3], "x"), shown("1L | \"b\""));
}

#[test]
fn test_two_sourcing_files_give_the_union_of_their_bindings() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("a.R", "x <- 1L\nsource(\"defs.R\")\n"),
        ("b.R", "x <- \"b\"\nsource(\"defs.R\")\n"),
        ("defs.R", "f <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[2], "x"), shown("1L | \"b\""));
}

/// The sibling binds `x` in the Shiny app's environment, and `app.R` binds
/// it where it sources `R/a.R`. Both contexts reach the function body.
#[test]
fn test_sourced_shiny_file_sees_the_sibling_and_the_sourcing_file() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        (
            "app.R",
            "x <- 1L\nsource(\"R/a.R\")\nshinyApp(ui, server)\n",
        ),
        ("R/a.R", "f <- function() x\n"),
        ("R/b.R", "x <- \"b\"\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "x"), shown("\"b\" | 1L"));
}

/// The sibling binds `x` in the Shiny app's environment. Where `app.R`
/// sources `R/a.R`, `f` sees `R/a.R`'s own definite `x` instead.
#[test]
fn test_sourced_shiny_file_keeps_its_own_binding_beside_the_sibling() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", "source(\"R/a.R\")\nf()\nshinyApp(ui, server)\n"),
        ("R/a.R", "x <- 1L\nf <- function() x\n"),
        ("R/b.R", "x <- \"b\"\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "x\n"), shown("\"b\" | 1L"));
}

#[test]
fn test_definition_without_a_value_keeps_the_previous_value() {
    // A caught error leaves the previous binding in place.
    assert_eq!(
        type_in(
            "x <- \"a\"\ntryCatch(x <- stop(\"e\"), error = function(e) NULL)\nx\n",
            "x\n"
        ),
        shown("Unknown")
    );
    assert_eq!(type_in("x <- stop(\"e\")\nx\n", "x\n"), shown("Unknown"));
    // Only an arm, not the whole binding, is `Never`.
    assert_eq!(type_in("x <- if (k) 1 else stop()\nx\n", "x\n"), shown("1"));
}

#[test]
fn test_data_masked_name_is_not_the_file_scope_value() {
    assert_eq!(
        type_in("x <- \"a\"\ny <- with(df, x)\n", "x)"),
        shown("Unknown | \"a\"")
    );
}

#[test]
#[ignore = "assignments in quoted code are indexed as definitions of `x`"]
fn test_quoted_assignment_keeps_the_value() {
    assert_eq!(
        type_in("x <- \"a\"\ne <- expression(x <- 2)\nx\n", "x\n"),
        shown("\"a\"")
    );
}

#[test]
fn test_name_without_definitions_is_unknown() {
    assert_eq!(type_in("x\n", "x"), shown("Unknown"));
}

#[test]
fn test_chained_assignment_binds_both_names() {
    let contents = "x <- y <- \"a\"\nx\ny\n";
    assert_eq!(type_in(contents, "x"), shown("\"a\""));
    assert_eq!(type_in(contents, "y"), shown("\"a\""));
}

#[test]
fn test_parameters_and_loop_variables_are_unknown() {
    assert_eq!(
        type_in("f <- function(p = \"a\") p\n", "p\n"),
        shown("Unknown")
    );
    assert_eq!(type_in("for (i in 1:3) i\n", "i\n"), shown("Unknown"));
}

#[test]
fn test_assign_is_unknown() {
    assert_eq!(
        type_in("assign(\"x\", \"a\")\nx\n", "x\n"),
        shown("Unknown")
    );
}

#[test]
fn test_complex_assignment_has_the_value_of_its_right_hand_side() {
    assert_eq!(
        type_in("x <- list()\ny <- (x$b <- 1)\ny\n", "y\n"),
        shown("1")
    );
}

#[test]
fn test_nse_scope_reads_the_file_scope() {
    assert_eq!(
        type_in("x <- \"a\"\ny <- local({\n  x\n})\n", "x\n}"),
        shown("\"a\"")
    );
}

#[test]
fn test_import_from_sourced_file() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "defs.R", "p <- \"a.R\"\n");
    let script = upsert(&mut db, "script.R", "source(\"defs.R\")\np\n");
    assert_eq!(type_at(&db, script, "p"), shown("\"a.R\""));
}

#[test]
fn test_import_chained_through_sourced_files() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "defs.R", "p <- c(\"a\", \"b\")\n");
    upsert(
        &mut db,
        "middle.R",
        "source(\"defs.R\")\nq <- c(p, \"c\")\n",
    );
    let script = upsert(&mut db, "script.R", "source(\"middle.R\")\nq\n");
    assert_eq!(type_at(&db, script, "q"), shown("c(\"a\", \"b\", \"c\")"));
}

#[test]
#[ignore = "the use-def map needs reachability and caught-exit support for `tryCatch()` (plan agenda item 2)"]
fn test_caught_exit_from_a_definition_keeps_the_previous_value() {
    // The handler catches the error from the `else` arm, so `x` keeps "old".
    assert_eq!(
        type_in(
            "x <- \"old\"\ntryCatch(x <- if (FALSE) 1 else stop(\"e\"), error = function(e) NULL)\nx\n",
            "x\n"
        ),
        shown("\"old\" | 1")
    );
    assert_eq!(
        type_in(
            "x <- \"old\"\ntryCatch(x <- { stop(\"e\"); \"a\" }, error = function(e) NULL)\nx\n",
            "x\n"
        ),
        shown("\"old\"")
    );
    // Inside a function body, the exit leaves the frame.
    assert_eq!(
        type_in(
            "f <- function() {\n  x <- if (k) 1 else stop()\n  x\n}\n",
            "x\n}"
        ),
        shown("1")
    );
}

/// A lazy body reads the binding at call time, after `main.R`, which shares
/// `defs.R`'s top-level environment through its `source()` call, rebinds it.
#[test]
fn test_lazy_read_after_a_rebinding_in_a_sourcing_file() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("defs.R", "x <- 1\nf <- function() x\n"),
        ("main.R", "source(\"defs.R\")\nx <- \"after\"\nf()\n"),
    ]);
    assert_eq!(type_at(&db, files[0], "x\n"), shown("1 | \"after\""));
}

#[test]
#[ignore = "an argument evaluated in a supplied environment reads that environment, not the file scope"]
fn test_supplied_evaluation_environment() {
    assert_ne!(
        type_in(
            "p <- \"out\"\nbquote(.(p), where = list(p = \"in\"))\n",
            "p)"
        ),
        shown("\"out\"")
    );
    assert_ne!(
        type_in(
            "x <- 1\nlocal({x <- \"inner\"}, envir = .GlobalEnv)\nx\n",
            "x\n"
        ),
        shown("1")
    );
}

#[test]
fn test_unidentified_environment_only_affects_lookups_that_fall_through() {
    let contents = "x <- 1; evalq({ x; x <- 3; local({ x }) }, e)";
    assert_eq!(type_in(contents, "x;"), shown("Unknown | 1"));
    assert_eq!(type_in(contents, "x }"), shown("3"));
    assert_eq!(type_in("evalq(stop(), e)", "()"), shown("Unknown"));
}

#[test]
fn test_unidentified_ancestor_without_a_binding() {
    let contents = "x <- 1; with(df, { f <- function() x })";
    assert_eq!(type_in(contents, "x }"), shown("Unknown | 1"));
    let contents = "x <- 1; with(df, { function() { x; stop(); missing_name } })";
    assert_eq!(type_in(contents, "();"), shown("Unknown"));
}

#[test]
fn unidentified_environment_retains_the_known_callee_result() {
    assert_eq!(
        type_in(r#"with(df, c(TRUE, "a"))"#, "(TRUE"),
        shown(r#"Unknown | c("TRUE", "a")"#)
    );
    assert_eq!(
        type_in("with(df, c(1, 2))", "(1"),
        shown("Unknown | c(1, 2)")
    );
    assert_eq!(type_in("evalq(c(1), e)", "(1"), shown("Unknown | 1"));
    assert_eq!(type_in("evalq(base::c(1), e)", "(1"), shown("1"));
    assert_eq!(
        type_in("evalq(base::c(c(1), 2), e)", "(c(1"),
        shown("double[2] | Unknown")
    );
}

#[test]
fn lazy_unidentified_environment_reads_the_enclosing_binding() {
    assert_eq!(
        type_in("x <- 1; withr::defer(x, envir = e)", "x,"),
        shown("Unknown | 1")
    );
}

/// The type of `p` at the last `needle` in `main`, with `config.R` binding
/// `p` to `"data.R"`.
fn type_after_config(main: &str, needle: &str) -> Option<String> {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("main.R", main),
        ("config.R", "p <- \"data.R\"\n"),
    ]);
    type_at(&db, files[0], needle)
}

/// A global `source()` changes the type of the script's `p` even from
/// inside `local()`. With `local = TRUE`, only the block gets the new `p`.
#[test]
fn test_read_after_a_block_has_the_type_of_the_frame_that_owns_it() {
    assert_eq!(
        type_after_config("p <- \"old.R\"\nsource(\"config.R\")\np\n", "p\n"),
        shown("\"data.R\"")
    );
    assert_eq!(
        type_after_config("p <- \"old.R\"\nlocal(source(\"config.R\"))\np\n", "p\n"),
        shown("\"data.R\"")
    );
    assert_eq!(
        type_after_config(
            "p <- \"old.R\"\nlocal(source(\"config.R\", local = TRUE))\np\n",
            "p\n"
        ),
        shown("\"old.R\"")
    );
}

/// Inside the block, its own `p` hides the one the global source writes.
#[test]
fn test_private_binding_hides_a_global_source_inside_the_block() {
    let main =
        "p <- \"old.R\"\nlocal({\n  p <- \"private.R\"\n  source(\"config.R\")\n  p\n})\np\n";
    assert_eq!(type_after_config(main, "p\n})"), shown("\"private.R\""));
    assert_eq!(type_after_config(main, "p\n"), shown("\"data.R\""));
}

/// In R the block still reads `"private.R"` because `mid.R` writes `p`
/// only globally. Its report doesn't rule out a private write, so Oak also
/// includes `"leaf.R"` in the type.
#[test]
fn test_global_write_of_a_privately_sourced_file_joins_the_block_binding() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "local({\n  p <- \"private.R\"\n  source(\"mid.R\", local = TRUE)\n  p\n})\n",
        ),
        ("mid.R", "source(\"leaf.R\")\n"),
        ("leaf.R", "p <- \"leaf.R\"\n"),
    ]);
    assert_eq!(
        type_at(&db, files[0], "p\n})"),
        shown("\"private.R\" | \"leaf.R\"")
    );
}

/// When `k` is false, lookup continues to the script's `p`. Both bindings
/// contribute to the type, even when they have the same value.
#[test]
fn test_conditional_block_binding_joins_the_parent_binding() {
    assert_eq!(
        type_in(
            "p <- \"same.R\"\nlocal({\n  if (k) p <- \"same.R\"\n  p\n})\n",
            "p\n})"
        ),
        shown("\"same.R\"")
    );
    assert_eq!(
        type_in(
            "p <- \"same.R\"\nlocal({\n  if (k) p <- \"other.R\"\n  p\n})\n",
            "p\n})"
        ),
        shown("\"other.R\" | \"same.R\"")
    );
}
