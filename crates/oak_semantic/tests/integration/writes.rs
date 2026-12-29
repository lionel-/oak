//! Writes other than plain assignments. A replacement write such as
//! `x[1] <- v` is a definition of `x` in flow order, typed `Unknown`.
//! Writes without indexed definitions leave inferred types unchanged.

use oak_db::OakDatabase;

use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

#[test]
fn test_replacement_write_makes_its_root_unknown() {
    for target in [
        "x$b <- 1",
        "x[1] <- 1",
        "x[[1]] <- 1",
        "x@b <- 1",
        "names(x) <- \"n\"",
        "names(x)[1] <- \"n\"",
        "take(quote(x)) <- \"n\"",
        "x |> quote() |> take() <- \"n\"",
        "take(quote(x), (x <- \"b\")) <- \"n\"",
        "attr(x, \"a\") <- 1",
        "x$b = 1",
        "1 -> x$b",
    ] {
        let contents = format!("x <- \"a\"\n{target}\nx\n");
        assert_eq!(type_in(&contents, "x\n"), shown("Unknown"), "{target}");
    }
}

/// A top-level `<<-` assigns in the global environment only when no
/// enclosing environment binds the name, so the read after it may see the
/// modified value. The index records no definition for a `<<-` replacement
/// form, so `x` keeps its literal.
#[test]
#[ignore = "D6 owns the enclosing-scope lookup for `<<-` replacement forms"]
fn test_top_level_super_replacement_joins_the_previous_binding() {
    for target in ["x$b <<- 1", "1 ->> x$b"] {
        let contents = format!("x <- \"a\"\n{target}\nx\n");
        assert_eq!(
            type_in(&contents, "x\n"),
            shown("\"a\" | Unknown"),
            "{target}"
        );
    }
}

#[test]
fn test_read_before_a_replacement_write_keeps_its_literal() {
    assert_eq!(
        type_in("x <- \"a\"\ny <- x\nx[1] <- \"b\"\n", "x\nx[1]"),
        shown("\"a\"")
    );
}

#[test]
fn test_read_after_a_replacement_write_is_unknown() {
    assert_eq!(
        type_in("x <- \"a\"\nx[1] <- \"b\"\nx\n", "x\n"),
        shown("Unknown")
    );
}

/// The replacement write in `f()` binds the parameter `df`, so it leaves the
/// file-scope `df` read by `source()` untouched.
#[test]
fn test_replacement_write_in_a_function_keeps_the_outer_literal() {
    let contents =
        "df <- \"input.csv\"\nsource(df)\nf <- function(df) {\n  df[1] <- \"other\"\n}\n";
    assert_eq!(type_in(contents, "df)\nf"), shown("\"input.csv\""));
}

#[test]
fn test_replacement_write_in_each_scope_of_the_file() {
    // The replacement write creates a local `x` in the body.
    assert_eq!(
        type_in(
            "x <- \"a\"\nf <- function() {\n  x$b <- 1\n  x\n}\n",
            "x\n}"
        ),
        shown("Unknown")
    );
}

/// The complex super-assignment may modify the file-scope `x`. The index
/// records no definition for a `<<-` replacement form, so `x` keeps its
/// literal.
#[test]
#[ignore = "D6 owns the enclosing-scope lookup for `<<-` replacement forms"]
fn test_super_replacement_in_a_function_joins_the_file_binding() {
    assert_eq!(
        type_in("x <- \"a\"\nf <- function() x$b <<- 1\nf()\nx\n", "x\n"),
        shown("\"a\" | Unknown")
    );
}

#[test]
#[ignore = "no effect handler models unbinding by `base::rm()`"]
fn test_rm_makes_the_removed_names_unknown() {
    for call in [
        "rm(x)",
        "rm(\"x\")",
        "remove(x)",
        "base::rm(x)",
        "rm(y, x)",
        "(rm)(x)",
        "\"rm\"(x)",
        "(base::rm)(x)",
    ] {
        let contents = format!("x <- \"a\"\n{call}\nx\n");
        assert_eq!(type_in(&contents, "x\n"), shown("Unknown"), "{call}");
    }
}

#[test]
fn test_other_names_keep_their_types() {
    assert_eq!(
        type_in("x <- \"a\"\ny <- list()\ny$b <- 1\nrm(z)\nx\n", "x\n"),
        shown("\"a\"")
    );
}

#[test]
fn test_unattributed_write_changes_no_type() {
    // A user-defined `+<-` replacement function can make `p + 1 <- v` write
    // `p`, but the index records no definition for it.
    assert_eq!(
        type_in("x <- \"a\"\np + 1 <- 2\nx\n", "x\n"),
        shown("\"a\"")
    );
    assert_eq!(
        type_in("x <- \"a\"\nassign(nm, \"b\")\nx\n", "x\n"),
        shown("\"a\"")
    );
}

#[test]
fn test_replacement_write_in_sourced_file() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "defs.R", "p <- \"a.R\"\np$b <- 1\n");
    let script = upsert(&mut db, "script.R", "source(\"defs.R\")\np\n");
    assert_eq!(type_at(&db, script, "p"), shown("Unknown"));
}

#[test]
fn test_replacement_write_in_a_file_sourced_after_the_definition() {
    for write in ["x[2] <- \"z\"", "names(x) <- \"n\""] {
        let mut db = OakDatabase::new();
        upsert(&mut db, "b.R", &format!("{write}\n"));
        let main = upsert(&mut db, "main.R", "x <- \"a\"\nsource(\"b.R\")\nx\n");
        assert_eq!(type_at(&db, main, "x\n"), shown("Unknown"), "{write}");
    }
}

#[test]
fn test_replacement_write_in_an_intermediate_file_of_an_import_chain() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "defs.R", "p <- \"a\"\n");
    upsert(&mut db, "middle.R", "source(\"defs.R\")\np[1] <- \"b\"\n");
    let main = upsert(&mut db, "main.R", "source(\"middle.R\")\np\n");
    assert_eq!(type_at(&db, main, "p"), shown("Unknown"));
}

#[test]
#[ignore = "source-cycle recovery rebuilds a cycle member without its `source()` targets"]
fn test_replacement_write_in_files_sourcing_each_other() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "b.R", "source(\"c.R\")\n");
    upsert(&mut db, "c.R", "source(\"b.R\")\nx[2] <- \"z\"\n");
    let main = upsert(&mut db, "main.R", "x <- \"a\"\nsource(\"b.R\")\nx\n");
    assert_eq!(type_at(&db, main, "x\n"), shown("Unknown"));
}

#[test]
#[ignore = "global-environment writes from function-body `source()` calls have no reaching import definition"]
fn test_source_from_a_function_writes_the_global_environment() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "b.R", "x <- 1\n");
    let main = upsert(
        &mut db,
        "main.R",
        "x <- \"a\"\nf <- function() source(\"b.R\")\nf()\nx\n",
    );
    assert_eq!(type_at(&db, main, "x\n"), shown("Unknown"));
}

/// A helper entered at its call writes the global environment through its
/// `source()` calls. The read after the call joins the values its paths
/// leave there, and a read in a body joins the body's own `x` on the paths
/// that assign it.
#[test]
fn test_a_called_helpers_sources_supply_later_reads() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "a.R", "x <- \"a\"\n");
    upsert(&mut db, "b.R", "x <- \"b\"\n");
    let rows = [
        (
            "x <- \"x\"\nh <- function() if (k) source(\"a.R\") else source(\"b.R\")\nh()\nx\n",
            "\"a\" | \"b\"",
        ),
        (
            "x <- \"x\"\nh <- function() if (k) source(\"a.R\")\nh()\nx\n",
            "\"x\" | \"a\"",
        ),
        // Known gap: the scan doesn't settle a bare `source` callee in a
        // loop, so its imports are possible writes. In R the loop exits
        // only after `a.R`, so `x` is `"a"`.
        (
            "x <- \"x\"\nh <- function() repeat { source(\"a.R\"); if (c) break; source(\"b.R\") }\nh()\nx\n",
            "\"x\" | \"a\" | \"b\"",
        ),
        (
            "x <- \"x\"\nrun <- function(k) {\nh <- function() source(\"a.R\")\nif (k) x <- \"c\" else h()\nx\n}\n",
            "\"c\" | \"a\"",
        ),
    ];
    for (contents, expected) in rows {
        let main = upsert(&mut db, "main.R", contents);
        assert_eq!(
            (contents, type_at(&db, main, "x\n")),
            (contents, shown(expected))
        );
    }
}

#[test]
fn test_writes_of_other_names_in_sourced_files_keep_types() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "b.R", "y[2] <- \"z\"\n");
    let main = upsert(&mut db, "main.R", "x <- \"a\"\nsource(\"b.R\")\nx\n");
    assert_eq!(type_at(&db, main, "x\n"), shown("\"a\""));
}

/// The closures write `"b"` at call time, after `x <- "a"`. Their writes
/// must remain possible definitions for the later read even when a closure
/// is defined before that assignment.
#[test]
#[ignore = "closure writes are not retained as possible definitions for later reads (plan decision D6)"]
fn test_writes_in_an_enclosing_frame_reach_later_reads() {
    for contents in [
        "f <- function() x <<- \"b\"\nx <- \"a\"\nf()\nx\n",
        "f <- function() {\n  g <- function() x <<- \"b\"\n  g()\n}\nx <- \"a\"\nf()\nx\n",
        "x <- \"a\"\nf <- function() assign(\"x\", \"b\", inherits = TRUE)\nf()\nx\n",
    ] {
        assert_eq!(
            type_in(contents, "x\n"),
            shown("\"a\" | \"b\""),
            "{contents}"
        );
    }
}

#[test]
#[ignore = "delayed writes are not retained as possible definitions for later reads (plan decision D6)"]
fn test_delayed_writes_reach_later_reads() {
    assert_eq!(
        type_in(
            "delayedAssign(\"d\", { x <- \"b\"; 1 })\nx <- \"a\"\nd\nx\n",
            "x\n"
        ),
        shown("\"a\" | \"b\"")
    );
    // `rlang::on_load()` evaluates its body in its parent scope.
    assert_eq!(
        type_in("rlang::on_load(x <- \"b\")\nx <- \"a\"\nx\n", "x\n"),
        shown("\"a\" | \"b\"")
    );
    assert_eq!(
        type_in("x <- \"a\"\nrlang::on_load(x$b <- 1)\nx\n", "x\n"),
        shown("\"a\" | Unknown")
    );
}

#[test]
#[ignore = "closure writes are not retained as possible definitions for later reads (plan decision D6)"]
fn test_enclosing_frame_writes_in_a_sourced_file() {
    let mut db = OakDatabase::new();
    upsert(&mut db, "b.R", "f <- function() x <<- \"b\"\n");
    let main = upsert(&mut db, "main.R", "source(\"b.R\")\nx <- \"a\"\nf()\nx\n");
    assert_eq!(type_at(&db, main, "x\n"), shown("\"a\" | \"b\""));
}

/// The replacement in `main.R` changes `x` after `init.R` binds it, so the
/// read in `defs.R` cannot use `init.R`'s literal type.
#[test]
fn test_replacement_write_in_a_sourcing_file_read_from_a_sourced_function() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        (
            "main.R",
            "source(\"init.R\")\nx[1] <- 2L\nsource(\"defs.R\")\n",
        ),
        ("init.R", "x <- 1L\n"),
        ("defs.R", "f <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[2], "x"), shown("Unknown"));
}

/// `c.R` loads after `a.R` and modifies `helper` in the shared namespace,
/// so the read in `b.R` cannot use `a.R`'s literal type.
#[test]
fn test_replacement_write_in_a_collation_sibling_read_from_a_function_body() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("a.R", "helper <- \"a\"\n"),
        ("b.R", "f <- function() helper\n"),
        ("c.R", "helper[1] <- \"z\"\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "helper"), shown("Unknown"));
}

/// Lookup visits siblings in reverse load order, so `c.R`'s definite binding
/// stops the chain before `a.R`'s earlier write.
#[test]
fn test_replacement_write_in_a_sibling_past_the_definite_binding_keeps_the_type() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("a.R", "helper[1] <- \"z\"\n"),
        ("b.R", "f <- function() helper\n"),
        ("c.R", "helper <- \"c\"\n"),
    ]);
    assert_eq!(type_at(&db, files[1], "helper"), shown("\"c\""));
}

/// At runtime, `c.R` calls `set()` after `b.R` binds `x`, so `f()` reads
/// `"changed"`. Lookup walks files in reverse load order and stops at
/// `b.R`'s definite binding before reaching `set()`'s write in `a.R`.
/// The write's execution order differs from its file's load order.
#[test]
#[ignore = "closure writes are not retained as possible definitions for later reads (plan decision D6)"]
fn test_delayed_write_in_an_earlier_sibling_reaches_later_reads() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("a.R", "set <- function() x <<- \"changed\"\n"),
        ("b.R", "x <- 1L\n"),
        ("c.R", "set()\nf <- function() x\n"),
    ]);
    assert_eq!(type_at(&db, files[2], "x\n"), shown("1L | \"changed\""));
}
