//! Definition queries that reach themselves converge from `Divergent`.

use oak_db::OakDatabase;
use salsa::Setter;

use crate::support::shown;
use crate::support::type_at;
use crate::support::type_in;
use crate::support::upsert;
use crate::support::value_steps_at;
use crate::support::workspace_package;
use crate::support::workspace_scripts;

#[test]
fn test_growing_vector_in_loop_widens() {
    let contents = "x <- 1\nfor (i in 1:3) x <- c(x, 1)\nx\n";
    assert_eq!(type_in(contents, "x\n"), shown("double[?]"));
}

#[test]
fn test_loop_from_null_widens() {
    let contents = "x <- NULL\nfor (i in 1:3) x <- c(x, \"a\")\nx\n";
    assert_eq!(type_in(contents, "x\n"), shown("NULL | character[?]"));
}

#[test]
fn test_loop_through_unknown_operation_keeps_the_initial_value() {
    // The index allows zero iterations even for `1:3`, so `1` remains
    // a known alternative for `x`.
    let contents = "x <- 1\nfor (i in 1:3) x <- x + 1\nx\n";
    assert_eq!(type_in(contents, "x\n"), shown("1 | Unknown"));
}

#[test]
fn test_loop_over_a_partly_unknown_value_converges() {
    let contents = "x <- if (k) \"a\" else f()\nfor (i in 1:3) x <- c(x, \"b\")\nx\n";
    assert_eq!(type_in(contents, "x\n"), shown("character[?] | Unknown"));
}

#[test]
fn test_loop_keeping_its_value_stays_literal() {
    let contents = "x <- \"a\"\nfor (i in 1:3) x <- c(x)\nx\n";
    assert_eq!(type_in(contents, "x\n"), shown("\"a\""));
}

// Mutual `source()` calls trigger semantic-index and export cycle recovery,
// leaving neither file with imports from the other. These fixtures therefore
// test index recovery, not a cycle between type queries. Querying the files in
// either order must give the same types.
const A: &str = "source(\"b.R\")\nx <- c(\"a\", y)\nx\n";
const B: &str = "y <- \"b\"\nsource(\"a.R\")\nz <- c(x, \"c\")\nz\n";

#[test]
fn test_files_sourcing_each_other_entered_from_a() {
    let mut db = OakDatabase::new();
    let a = upsert(&mut db, "a.R", A);
    let b = upsert(&mut db, "b.R", B);
    let x = type_at(&db, a, "x\n");
    let z = type_at(&db, b, "z\n");
    assert_eq!((x, z), (shown("Unknown"), shown("Unknown")));
}

#[test]
fn test_files_sourcing_each_other_entered_from_b() {
    let mut db = OakDatabase::new();
    let a = upsert(&mut db, "a.R", A);
    let b = upsert(&mut db, "b.R", B);
    let z = type_at(&db, b, "z\n");
    let x = type_at(&db, a, "x\n");
    assert_eq!((x, z), (shown("Unknown"), shown("Unknown")));
}

// Function bodies of two collation siblings read each other's bindings.
// Definition inference doesn't enter nested functions, so these reads don't
// join a query cycle between the files' bindings. Querying either file first
// must give the same types.
const SIBLING_A: &str = "x <- \"a\"\nf <- function() {\n  u <- c(y, x)\n  u\n}\n";
const SIBLING_B: &str = "y <- \"b\"\ng <- function() {\n  v <- c(x, y)\n  v\n}\n";

#[test]
fn test_siblings_reading_each_other_entered_from_a() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[("a.R", SIBLING_A), ("b.R", SIBLING_B)]);
    let u = type_at(&db, files[0], "u\n");
    let v = type_at(&db, files[1], "v\n");
    assert_eq!((u, v), (shown("c(\"b\", \"a\")"), shown("c(\"a\", \"b\")")));
}

#[test]
fn test_siblings_reading_each_other_entered_from_b() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[("a.R", SIBLING_A), ("b.R", SIBLING_B)]);
    let v = type_at(&db, files[1], "v\n");
    let u = type_at(&db, files[0], "u\n");
    assert_eq!((u, v), (shown("c(\"b\", \"a\")"), shown("c(\"a\", \"b\")")));
}

// `app.R`'s `x` reads `y` from the Shiny sibling `R/a.R`, whose `y` reads `x`
// where `app.R`'s function `f()` sources `R/a.R`. That read is eager, and the
// sourcing file's end-of-file `x` can postdate the call, so it is `Unknown`
// and doesn't reach back into `app.R`'s definition: no cycle forms. Querying
// any file first must give the same types.
const SHINY_APP: &str =
    "f <- function() source(\"R/a.R\")\nx <- if (k) \"a\" else c(y, \"a\")\nshinyApp(ui, server)\n";
const SHINY_A: &str = "y <- if (k) \"b\" else c(x, \"b\")\n";
const SHINY_B: &str = "h <- function() y\n";

/// The types of `app.R`'s `x`, `R/a.R`'s `y` and the `y` read by `R/b.R`'s
/// function, after a first query of the file at `entry`.
fn shiny_types(entry: usize) -> Vec<Option<String>> {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[
        ("app.R", SHINY_APP),
        ("R/a.R", SHINY_A),
        ("R/b.R", SHINY_B),
    ]);
    let needles = ["x <-", "y <-", "y\n"];
    type_at(&db, files[entry], needles[entry]);
    files
        .iter()
        .zip(needles)
        .map(|(file, needle)| type_at(&db, *file, needle))
        .collect()
}

const SHINY_TYPES: [&str; 3] = [
    "character[2] | \"a\" | Unknown",
    "\"b\" | Unknown",
    "\"b\" | Unknown",
];

#[test]
fn test_shiny_files_reading_each_other_entered_from_app() {
    assert_eq!(shiny_types(0), SHINY_TYPES.map(shown));
}

#[test]
fn test_shiny_files_reading_each_other_entered_from_the_sourced_file() {
    assert_eq!(shiny_types(1), SHINY_TYPES.map(shown));
}

#[test]
fn test_shiny_files_reading_each_other_entered_from_the_lazy_reader() {
    assert_eq!(shiny_types(2), SHINY_TYPES.map(shown));
}

// `R/a.R` sources `R/b.R` locally, so its `y` is `R/b.R`'s definition, which
// reads `x` from the earlier sibling `R/a.R` at its end. That `x` is the
// conditional definition reading `y`, so `end_of_file_place()` for `R/a.R`'s
// `x` reaches itself. On the paths where `R/a.R` doesn't bind `x`, lookup
// falls back to `R/0.R`, so the cycle's places are possibly undefined. R
// gives `x` either `99L` or `"b"`. Querying any file first must give the
// same types.
const COLLATION_0: &str = "x <- 99L\ny <- 98L\n";
const COLLATION_A: &str = "source(\"R/b.R\", local = TRUE)\nif (k) x <- y\n";
const COLLATION_B: &str = "y <- if (k) \"b\" else x\n";
const COLLATION_C: &str = "x\n";

/// The types of `R/a.R`'s `y`, `R/b.R`'s `x` and `R/c.R`'s `x`, after a
/// first query of the file at `entry`.
fn collation_types(entry: usize) -> Vec<Option<String>> {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        ("0.R", COLLATION_0),
        ("a.R", COLLATION_A),
        ("b.R", COLLATION_B),
        ("c.R", COLLATION_C),
    ]);
    let files = &files[1..];
    let needles = ["y\n", "x\n", "x\n"];
    type_at(&db, files[entry], needles[entry]);
    files
        .iter()
        .zip(needles)
        .map(|(file, needle)| type_at(&db, *file, needle))
        .collect()
}

const COLLATION_TYPES: [&str; 3] = ["\"b\" | 99L", "\"b\" | 99L", "\"b\" | 99L"];

#[test]
fn test_collation_cycle_through_a_local_source_entered_from_the_sourcing_file() {
    assert_eq!(collation_types(0), COLLATION_TYPES.map(shown));
}

#[test]
fn test_collation_cycle_through_a_local_source_entered_from_the_sourced_file() {
    assert_eq!(collation_types(1), COLLATION_TYPES.map(shown));
}

#[test]
fn test_collation_cycle_through_a_local_source_entered_from_a_later_sibling() {
    assert_eq!(collation_types(2), COLLATION_TYPES.map(shown));
}

/// R gives `x` the value `0L`: `R/b.R` runs while `R/a.R` sources it, when
/// `x` is `0L`, and `x <- if (FALSE) 1L else y` then copies it.
///
/// Collation fixes `R/b.R`'s load order, so `File::inherited_layers()` gives
/// it no sourcing context for `R/a.R`'s local `source()` call. Its read of
/// `x` sees `R/a.R` only as an earlier sibling, through `R/a.R`'s
/// end-of-file `x`, which is the definition reading `y` again. That cycle
/// converges to `1L`, and the `0L` that `x` holds during the call never
/// enters it. A sourcing context would read `R/a.R` as of the call, which is
/// opaque, and add `Unknown`.
#[test]
#[ignore = "a collation file sourced locally by an earlier sibling has no sourcing context"]
fn test_collation_forward_local_source_reads_the_value_at_the_call() {
    let mut db = OakDatabase::new();
    let files = workspace_package(&mut db, "pkg", &[
        (
            "a.R",
            "x <- 0L\nsource(\"R/b.R\", local = TRUE)\nx <- if (FALSE) 1L else y\n",
        ),
        ("b.R", "y <- x\n"),
        ("c.R", "x\n"),
    ]);
    assert_eq!(type_at(&db, files[0], "x <- if"), shown("1L | Unknown"));
    assert_eq!(type_at(&db, files[2], "x\n"), shown("1L | Unknown"));
}

// `main.R`'s `x <- y` reads `y` from the first `source("a.R")` call, whose
// `y <- x` reads `x` as of the second call, where it is that same `x <- y`.
// So `source_call_place()` for `x` at the second call reaches itself. R
// errors at the first call, where `x` is unbound, and nothing else gives the
// cycle a value, so it converges to `Unknown`. The read in `a.R` is entered
// through `place_load()` directly, which makes `source_call_place()` the
// repeated query, and the inference of `x <- y` through `main.R`'s read of
// `y`. Both orders must give the same types.
const CALL_MAIN: &str = "source(\"a.R\")\nx <- y\nsource(\"a.R\")\n";
const CALL_A: &str = "y <- x\n";

/// The steps of `a.R`'s read of `x`, its type and the type of `main.R`'s read
/// of `y`, after a first read of `a.R`'s `x` (`entry` 0) or of `main.R`'s `y`.
fn call_cycle(entry: usize) -> (Vec<String>, Option<String>, Option<String>) {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[("main.R", CALL_MAIN), ("a.R", CALL_A)]);
    let steps = match entry {
        0 => value_steps_at(&db, files[1], "x\n"),
        _ => {
            type_at(&db, files[0], "y\n");
            value_steps_at(&db, files[1], "x\n")
        },
    };
    (
        steps,
        type_at(&db, files[1], "x\n"),
        type_at(&db, files[0], "y\n"),
    )
}

fn call_cycle_expected() -> (Vec<String>, Option<String>, Option<String>) {
    let steps = [
        "own chain",
        "top level: undefined",
        "base stub: undefined",
        "chain from main.R",
        "top level: undefined",
        "sourcing main.R: undefined",
        "base stub: undefined",
        "chain from main.R",
        "top level: undefined",
        "sourcing main.R: definite",
    ];
    (
        steps.map(String::from).to_vec(),
        shown("Unknown"),
        shown("Unknown"),
    )
}

#[test]
fn test_value_at_a_source_call_reaching_itself_entered_from_the_sourced_file() {
    assert_eq!(call_cycle(0), call_cycle_expected());
}

#[test]
fn test_value_at_a_source_call_reaching_itself_entered_from_the_sourcing_file() {
    assert_eq!(call_cycle(1), call_cycle_expected());
}

/// Replacing `main.R`'s `x <- y` with `x <- 1L` on the same database breaks
/// the cycle, so `a.R`'s read of `x` takes the literal at the second call
/// instead of the `Unknown` the cycle converged to. The steps stay the same:
/// the edit changes the value at the second call, not its coverage.
#[test]
fn test_edit_breaking_a_source_call_cycle_gives_the_literal() {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[("main.R", CALL_MAIN), ("a.R", CALL_A)]);
    assert_eq!(
        (
            value_steps_at(&db, files[1], "x\n"),
            type_at(&db, files[1], "x\n")
        ),
        (call_cycle_expected().0, shown("Unknown"))
    );

    files[0]
        .set_source_text_override(&mut db)
        .to(Some(String::from(
            "source(\"a.R\")\nx <- 1L\nsource(\"a.R\")\n",
        )));
    assert_eq!(
        (
            value_steps_at(&db, files[1], "x\n"),
            type_at(&db, files[1], "x\n")
        ),
        (call_cycle_expected().0, shown("1L"))
    );
}

// `app.R`'s `x` reads `y` from the Shiny sibling `R/a.R` at its end, through
// `end_of_file_place()`. `R/a.R`'s `y` reads `x` as of `app.R`'s top-level
// `source("R/a.R")`, through `source_call_place()`, which is `app.R`'s `x`
// again. Each read is entered through `place_load()` directly, so either
// query can be the repeated one. Both orders must give the same types.
const MIXED_APP: &str =
    "x <- if (k) \"a\" else c(y, \"a\")\nsource(\"R/a.R\")\nshinyApp(ui, server)\n";
const MIXED_A: &str = "y <- if (k) \"b\" else c(x, \"b\")\n";

/// The steps of `app.R`'s read of `y` and `R/a.R`'s read of `x`, then the
/// types of `app.R`'s `x` and `R/a.R`'s `y`, after a first read in the file
/// at `entry`.
fn mixed_cycle(entry: usize) -> (Vec<String>, Vec<String>, Vec<Option<String>>) {
    let mut db = OakDatabase::new();
    let files = workspace_scripts(&mut db, &[("app.R", MIXED_APP), ("R/a.R", MIXED_A)]);
    let reads = ["y, ", "x, "];
    value_steps_at(&db, files[entry], reads[entry]);
    (
        value_steps_at(&db, files[0], reads[0]),
        value_steps_at(&db, files[1], reads[1]),
        vec![
            type_at(&db, files[0], "x <-"),
            type_at(&db, files[1], "y <-"),
        ],
    )
}

fn mixed_cycle_expected() -> (Vec<String>, Vec<String>, Vec<Option<String>>) {
    let app = ["own chain", "top level: undefined", "file a.R: definite"];
    let a = [
        "own chain",
        "top level: undefined",
        "base stub: undefined",
        "chain from app.R",
        "top level: undefined",
        "sourcing app.R: definite",
    ];
    (
        app.map(String::from).to_vec(),
        a.map(String::from).to_vec(),
        vec![shown("character[?]"), shown("character[?]")],
    )
}

#[test]
fn test_cycle_through_an_end_of_file_read_and_a_source_call_entered_from_app() {
    assert_eq!(mixed_cycle(0), mixed_cycle_expected());
}

#[test]
fn test_cycle_through_an_end_of_file_read_and_a_source_call_entered_from_the_sourced_file() {
    assert_eq!(mixed_cycle(1), mixed_cycle_expected());
}
