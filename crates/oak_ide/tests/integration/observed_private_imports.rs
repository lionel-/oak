//! A call of a known helper can establish which file a `source()` in its
//! body reads, even when the body's own analysis can't resolve the path.
//! The written body keeps that file as a possible import at the written
//! call, beside the ordinary alternatives, since Oak need not have found
//! every call. A private `source(p, local = TRUE)` imports into the body's
//! frame, and a global `source()` into the body's view of the global frame.
//!
//! `a.R` binds `y <- 7L` and `w <- 1L`, `b.R` binds `y <- 9L`, `set.R`
//! binds `p <- 'new.R'`, `old.R` binds `z <- 1L`, `new.R` binds
//! `z <- 2L`, `c.R` binds `w <- 19L` and `d.R` binds `y <- 3L` and
//! `w <- 4L`. Sites are named after the `^` marks they fall on in `main.R`,
//! and after the file for offset 0 of another file.

use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::rename;
use oak_semantic::SemanticModel;

use crate::support::edit_pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

const FILES: &[(&str, &str)] = &[
    ("a.R", "y <- 7L; w <- 1L"),
    ("b.R", "y <- 9L"),
    ("set.R", "p <- 'new.R'"),
    ("old_p.R", "p <- 'old.R'"),
    ("old.R", "z <- 1L"),
    ("new.R", "z <- 2L"),
    ("c.R", "w <- 19L"),
    ("d.R", "y <- 3L; w <- 4L"),
];

/// `(main.R with marks, mark names, expected answers)`. A mark named
/// `read...` reports its type and goto; every mark reports its rename.
/// `a` and `b` report their rename and references from offset 0.
type Row = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

const ROWS: &[Row] = &[
    // No call: only the ordinary alternative.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y }",
        &["main", "read"],
        &[
            "read: 42L goto main",
            "rename main: main,read",
            "rename read: main,read",
            "rename a: a",
            "refs a: a",
        ],
    ),
    // One call adds `a.R`, and the ordinary `42L` stays.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y }; f()",
        &["main", "read"],
        &[
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read",
            "rename read: a,main,read",
            "rename a: a,main,read",
            "refs a: a,read",
        ],
    ),
    // A repeated call adds nothing more.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y }; f(); f()",
        &["main", "read"],
        &[
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read",
            "rename read: a,main,read",
            "rename a: a,main,read",
            "refs a: a,read",
        ],
    ),
    // A second call through another path adds `b.R`.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y }; f(); p <- 'b.R'; f()",
        &["main", "read"],
        &[
            "read: 42L | 7L | 9L goto a,b,main",
            "rename main: a,b,main,read",
            "rename read: a,b,main,read",
            "rename a: a,b,main,read",
            "refs a: a,read",
            "rename b: a,b,main,read",
            "refs b: b,read",
        ],
    ),
    // A read before the source is unaffected.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { ^y; source(p, local = TRUE); ^y }; f()",
        &["main", "read_before", "read"],
        &[
            "read_before: 42L goto main",
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read,read_before",
            "rename read_before: a,main,read,read_before",
            "rename read: a,main,read,read_before",
            "rename a: a,main,read,read_before",
            "refs a: a,read",
        ],
    ),
    // A later assignment replaces the import.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y <- 1L; ^y }; f()",
        &["main", "local", "read"],
        &[
            "read: 1L goto local",
            "rename main: main",
            "rename local: local,read",
            "rename read: local,read",
            "rename a: a",
            "refs a: a",
        ],
    ),
    // A conditional source adds a possible origin all the same.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { if (k) source(p, local = TRUE); ^y }; f()",
        &["main", "read"],
        &[
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read",
            "rename read: a,main,read",
            "rename a: a,main,read",
            "refs a: a,read",
        ],
    ),
    // The ordinary scan's definite import of the same file stays definite.
    (
        "^y <- 42L; f <- function() { source('a.R', local = TRUE); ^y }; f()",
        &["main", "read"],
        &[
            "read: 7L goto a",
            "rename main: main",
            "rename read: a,read",
            "rename a: a,read",
            "refs a: a,read",
        ],
    ),
    // A child defined before the source reads the frame after it.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { g <- function() ^y; source(p, local = TRUE); g() }; f()",
        &["main", "read"],
        &[
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read",
            "rename read: a,main,read",
            "rename a: a,main,read",
            "refs a: a,read",
        ],
    ),
    // The import stays in the body: the script's top level doesn't see it.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { source(p, local = TRUE); ^y }; f(); ^y; ^w",
        &["main", "read", "read_top", "read_w"],
        &[
            "read: 42L | 7L goto a,main",
            "read_top: 42L goto main",
            "read_w: Unknown goto ",
            "rename main: a,main,read,read_top",
            "rename read: a,main,read,read_top",
            "rename read_top: a,main,read,read_top",
            "rename read_w: refused",
            "rename a: a,main,read,read_top",
            "refs a: a,read",
        ],
    ),
    // A source into a `local()` block of the body writes the block's frame,
    // not the body's.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { local(source(p, local = TRUE)); ^y }; f()",
        &["main", "read"],
        &[
            "read: 42L goto main",
            "rename main: main,read",
            "rename read: main,read",
            "rename a: a",
            "refs a: a",
        ],
    ),
    // A read in the same block sees the file.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { local({ source(p, local = TRUE); ^y }) }; f()",
        &["main", "read"],
        &[
            "read: 42L | 7L goto a,main",
            "rename main: a,main,read",
            "rename read: a,main,read",
            "rename a: a,main,read",
            "refs a: a,read",
        ],
    ),
    // R reads `7L` inside the block and `42L` outside. A rename must
    // include the definition in `a.R` because the inner read can reach it.
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { local({ source(p, local = TRUE); ^y }); ^y }; f()",
        &["main", "read_in", "read_out"],
        &[
            "read_in: 42L | 7L goto a,main",
            "read_out: 42L goto main",
            "rename main: a,main,read_in,read_out",
            "rename read_in: a,main,read_in,read_out",
            "rename read_out: a,main,read_in,read_out",
            "rename a: a,main,read_in,read_out",
            "refs a: a,read_in",
        ],
    ),
    (
        "^y <- 42L; p <- 'a.R'; f <- function() { local({ source(p, local = TRUE); ^y }); ^y }; f(); f()",
        &["main", "read_in", "read_out"],
        &[
            "read_in: 42L | 7L goto a,main",
            "read_out: 42L goto main",
            "rename main: a,main,read_in,read_out",
            "rename read_in: a,main,read_in,read_out",
            "rename read_out: a,main,read_in,read_out",
            "rename a: a,main,read_in,read_out",
            "refs a: a,read_in",
        ],
    ),
    // Known gap: `local()` may be `identity()`, so the block has no
    // definite frame identity for the observed import. R reads `7L` in
    // either case. Renaming from `main` or the read omits `a.R`, changing
    // the result to `42L`. The type should include `7L`, and rename should
    // include the definition in `a.R` or refuse the edit.
    (
        "if (k) local <- identity; ^y <- 42L; p <- 'a.R'; f <- function() { local({ source(p, local = TRUE); ^y }) }; f()",
        &["main", "read"],
        &[
            "read: 42L goto main",
            "rename main: main,read",
            "rename read: main,read",
            "rename a: a",
            "refs a: a",
        ],
    ),
];

#[test]
fn test_a_private_import_observed_at_a_call_is_possible_at_the_written_source() {
    let mut mismatches = Vec::new();
    for &(marked, names, expected) in ROWS {
        let actual = answers(marked, names);
        let mut expected: Vec<String> = expected.iter().map(|line| line.to_string()).collect();
        expected.sort();
        if actual != expected {
            mismatches.push((marked, actual));
        }
    }
    assert_eq!(mismatches, Vec::<(&str, Vec<String>)>::new());
}

/// The body's scan can't rely on `p <- 'old.R'` because `source(path)`
/// may rebind `p`. It can't resolve `source(p)` either, but the call to
/// `f()` identifies `new.R` as a possible supplier of `z`.
#[test]
fn test_an_observed_import_leaves_no_stale_exact_path() {
    let marked = "path <- 'set.R'; f <- function() { ^p <- 'old.R'; source(path, local = TRUE); source(p, local = TRUE); ^p; ^z }; f()";
    let mut expected = vec![
        "read_p: \"new.R\" | \"old.R\" goto main_p,set",
        "read_z: 2L goto new",
        "rename main_p: main.R:84,main_p,read_p,set",
        "rename read_p: main.R:84,main_p,read_p,set",
        "rename read_z: new,read_z",
    ];
    expected.sort();
    assert_eq!(answers(marked, &["main_p", "read_p", "read_z"]), expected);

    // The same in a block with a fresh frame.
    let marked = "path <- 'set.R'; f <- function() { local({ ^p <- 'old.R'; source(path, local = TRUE); source(p, local = TRUE); ^p; ^z }) }; f()";
    let mut expected = vec![
        "read_p: \"new.R\" | \"old.R\" goto main_p,set",
        "read_z: 2L goto new",
        "rename main_p: main.R:92,main_p,read_p,set",
        "rename read_p: main.R:92,main_p,read_p,set",
        "rename read_z: new,read_z",
    ];
    expected.sort();
    assert_eq!(answers(marked, &["main_p", "read_p", "read_z"]), expected);
}

/// Rows of `source()` calls into the global frame. `old_p.R` binds
/// `p <- 'old.R'`, and `main.R:N` is the `p` of the written `source(p)`.
/// Each row reports the renames and references from `set.R` and `old_p.R`.
const GLOBAL_ROWS: &[Row] = &[
    // No call: the written `source(path)` resolves nothing, so `p` keeps
    // the exact value of `old_p.R`.
    (
        "path <- 'set.R'; f <- function() { source('old_p.R'); source(path); source(p); ^p; ^z }",
        &["read_p", "read_z"],
        &[
            "read_p: \"old.R\" goto old_p",
            "read_z: 1L goto old",
            "rename read_p: main.R:75,old_p,read_p",
            "rename read_z: old,read_z",
            "rename old_p: main.R:75,old_p,read_p",
            "refs old_p: main.R:75,old_p,read_p",
            "rename set: set",
            "refs set: set",
        ],
    ),
    // At `f()`, `set.R` changes `p` to `new.R`. The body's own scan keeps
    // both definitions of `p`, from `old_p.R` and `set.R`. Only the
    // observation at `source(p)` links `z` to `new.R`.
    (
        "path <- 'set.R'; f <- function() { source('old_p.R'); source(path); source(p); ^p; ^z }; f()",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:75,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:75,old_p,read_p,set",
            "refs old_p: main.R:75,old_p,read_p",
            "rename set: main.R:75,old_p,read_p,set",
            "refs set: main.R:75,read_p,set",
        ],
    ),
    (
        "path <- 'set.R'; f <- function() { source('old_p.R'); source(path); source(p); ^p; ^z }; f(); f()",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:75,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:75,old_p,read_p,set",
            "refs old_p: main.R:75,old_p,read_p",
            "rename set: main.R:75,old_p,read_p,set",
            "refs set: main.R:75,read_p,set",
        ],
    ),
    // A local `p` hides the global import.
    (
        "path <- 'set.R'; f <- function() { ^p <- 'old.R'; source(path); source(p); ^p; ^z }; f()",
        &["local", "read_p", "read_z"],
        &[
            "read_p: \"old.R\" goto local",
            "read_z: 1L goto old",
            "rename local: local,main.R:70,read_p",
            "rename read_p: local,main.R:70,read_p",
            "rename read_z: old,read_z",
            "rename set: set",
            "refs set: set",
        ],
    ),
    // A later definite import replaces the observed one.
    (
        "path <- 'set.R'; f <- function() { source(path); source('old_p.R'); source(p); ^p; ^z }; f()",
        &["read_p", "read_z"],
        &[
            "read_p: \"old.R\" goto old_p",
            "read_z: 1L goto old",
            "rename read_p: main.R:75,old_p,read_p",
            "rename read_z: old,read_z",
            "rename old_p: main.R:75,old_p,read_p",
            "refs old_p: main.R:75,old_p,read_p",
            "rename set: set",
            "refs set: set",
        ],
    ),
    // `run` is never called, but its body evaluates `f` at `f()` with
    // `run`'s `path`. The observed files stay in the bodies that run them:
    // the script's top level doesn't see `p`.
    (
        "run <- function() { path <- 'set.R'; f <- function() { source('old_p.R'); source(path); source(p); ^p; ^z }; f(); ^p }; ^p",
        &["read_p", "read_z", "read_run", "read_top"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "read_run: \"new.R\" goto set",
            "read_top: Unknown goto ",
            "rename read_p: main.R:95,old_p,read_p,read_run,set",
            "rename read_z: new,read_z",
            "rename read_run: main.R:95,old_p,read_p,read_run,set",
            "rename read_top: refused",
            "rename old_p: main.R:95,old_p,read_p,read_run,set",
            "refs old_p: main.R:95,old_p,read_p",
            "rename set: main.R:95,old_p,read_p,read_run,set",
            "refs set: main.R:95,read_p,read_run,set",
        ],
    ),
    // A nested helper sources `set.R` for `f('set.R')`. The written `g(x)`
    // in `f` keeps it as a possible import, as the written `source(path)`
    // above does, so `p` has no exact value at the written `source(p)`.
    (
        "g <- function(x) source(x); f <- function(x) { source('old_p.R'); g(x); source(p); ^p; ^z }; f('set.R')",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:79,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:79,old_p,read_p,set",
            "refs old_p: main.R:79,old_p,read_p",
            "rename set: main.R:79,old_p,read_p,set",
            "refs set: main.R:79,read_p,set",
        ],
    ),
    // The same with `g` defined in `f`.
    (
        "f <- function(x) { g <- function(y) source(y); source('old_p.R'); g(x); source(p); ^p; ^z }; f('set.R')",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:79,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:79,old_p,read_p,set",
            "refs old_p: main.R:79,old_p,read_p",
            "rename set: main.R:79,old_p,read_p,set",
            "refs set: main.R:79,read_p,set",
        ],
    ),
    // Two intervening calls, `g(x)` in `f` and `k(x)` in `g`.
    (
        "k <- function(x) source(x); g <- function(x) k(x); f <- function(x) { source('old_p.R'); g(x); source(p); ^p; ^z }; f('set.R')",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:102,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:102,old_p,read_p,set",
            "refs old_p: main.R:102,old_p,read_p",
            "rename set: main.R:102,old_p,read_p,set",
            "refs set: main.R:102,read_p,set",
        ],
    ),
    // A repeated call adds nothing more.
    (
        "g <- function(x) source(x); f <- function(x) { source('old_p.R'); g(x); source(p); ^p; ^z }; f('set.R'); f('set.R')",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:79,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:79,old_p,read_p,set",
            "refs old_p: main.R:79,old_p,read_p",
            "rename set: main.R:79,old_p,read_p,set",
            "refs set: main.R:79,read_p,set",
        ],
    ),
    // A second call with another actual sources `old_p.R` through `g(x)`,
    // so `source(p)` also reads `old.R`.
    (
        "g <- function(x) source(x); f <- function(x) { source('old_p.R'); g(x); source(p); ^p; ^z }; f('set.R'); f('old_p.R')",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 1L | 2L goto new,old",
            "rename read_p: main.R:79,old_p,read_p,set",
            "rename read_z: new,old,read_z",
            "rename old_p: main.R:79,old_p,read_p,set",
            "refs old_p: main.R:79,old_p,read_p",
            "rename set: main.R:79,old_p,read_p,set",
            "refs set: main.R:79,read_p,set",
        ],
    ),
    // A local `p` in `f` hides the global import of the nested helper.
    (
        "g <- function(x) source(x); f <- function(x) { ^p <- 'old.R'; g(x); source(p); ^p; ^z }; f('set.R')",
        &["local", "read_p", "read_z"],
        &[
            "read_p: \"old.R\" goto local",
            "read_z: 1L goto old",
            "rename local: local,main.R:74,read_p",
            "rename read_p: local,main.R:74,read_p",
            "rename read_z: old,read_z",
            "rename set: set",
            "refs set: set",
        ],
    ),
    // The written body doesn't enter a helper defined outside it, even
    // with a literal path, so the observation from `f()` supplies `set.R`.
    (
        "g <- function(x) source(x); f <- function() { source('old_p.R'); g('set.R'); source(p); ^p; ^z }; f()",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" | \"old.R\" goto old_p,set",
            "read_z: 2L goto new",
            "rename read_p: main.R:84,old_p,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: main.R:84,old_p,read_p,set",
            "refs old_p: main.R:84,old_p,read_p",
            "rename set: main.R:84,old_p,read_p,set",
            "refs set: main.R:84,read_p,set",
        ],
    ),
    // The written body enters its own `g('set.R')`, so `set.R` is a
    // definite import there. The observation from `f()` at the same call
    // adds no second, possible import of `set.R`.
    (
        "f <- function() { g <- function(x) source(x); source('old_p.R'); g('set.R'); source(p); ^p; ^z }; f()",
        &["read_p", "read_z"],
        &[
            "read_p: \"new.R\" goto set",
            "read_z: 2L goto new",
            "rename read_p: main.R:84,read_p,set",
            "rename read_z: new,read_z",
            "rename old_p: old_p",
            "refs old_p: old_p",
            "rename set: main.R:84,read_p,set",
            "refs set: main.R:84,read_p,set",
        ],
    ),
];

#[test]
fn test_a_global_import_observed_at_a_call_is_possible_at_the_written_source() {
    let mut mismatches = Vec::new();
    for &(marked, names, expected) in GLOBAL_ROWS {
        let actual = answers_from(marked, names, &["set", "old_p"]);
        let mut expected: Vec<String> = expected.iter().map(|line| line.to_string()).collect();
        expected.sort();
        if actual != expected {
            mismatches.push((marked, actual));
        }
    }
    assert_eq!(mismatches, Vec::<(&str, Vec<String>)>::new());
}

/// Rows where a nested helper sources the same file more than once. Each
/// row reports the renames and references from `a.R`, `b.R`, `c.R` and
/// `d.R`.
const REPEATED_ROWS: &[Row] = &[
    // R sources `a.R` again after `b.R` and reads `7L`. The body's own scan
    // enters `g(x)` without knowing `x`, so there `b.R` replaces `a.R`'s
    // `y`. The observation from `f('a.R')` keeps `a.R`'s `y` possible.
    (
        "f <- function(x) { g <- function(x) { source('a.R'); source('b.R'); source(x) }; g(x); ^y }; f('a.R')",
        &["read"],
        &[
            "read: 7L | 9L goto a,b",
            "rename read: a,b,read",
            "rename a: a,b,read",
            "refs a: a,read",
            "rename b: a,b,read",
            "refs b: b,read",
        ],
    ),
    // R reads `7L` when `k` is true and `9L` otherwise.
    (
        "f <- function(x) { g <- function(x) { source('a.R'); source('b.R'); if (k) source(x) }; g(x); ^y }; f('a.R')",
        &["read"],
        &[
            "read: 7L | 9L goto a,b",
            "rename read: a,b,read",
            "rename a: a,b,read",
            "refs a: a,read",
            "rename b: a,b,read",
            "refs b: b,read",
        ],
    ),
    // `b.R` replaces only `y`. The body's own scan already imports `a.R`'s
    // `w` at the end of `g()`, so the observation adds only `a.R`'s `y`.
    (
        "f <- function(x) { g <- function(x) { source('a.R'); source('b.R'); source(x) }; g(x); ^y; ^w }; f('a.R')",
        &["read_y", "read_w"],
        &[
            "read_y: 7L | 9L goto a,b",
            "read_w: 1L goto a.R:9",
            "rename read_y: a,b,read_y",
            "rename read_w: a.R:9,read_w",
            "rename a: a,b,read_y",
            "refs a: a,read_y",
            "rename b: a,b,read_y",
            "refs b: b,read_y",
        ],
    ),
    // Every run ends `g()` with `b.R`'s `y`, so `a.R`'s `y` doesn't come
    // back.
    (
        "f <- function() { g <- function() { source('a.R'); source('b.R') }; g(); ^y; ^w }; f()",
        &["read_y", "read_w"],
        &[
            "read_y: 9L goto b",
            "read_w: 1L goto a.R:9",
            "rename read_y: b,read_y",
            "rename read_w: a.R:9,read_w",
            "rename a: a",
            "refs a: a",
            "rename b: b,read_y",
            "refs b: b,read_y",
        ],
    ),
    // `f('b.R')` reads `9L` and `1L`, and `f('c.R')` reads `7L` and `19L`.
    // The body of `f` doesn't enter `g()`, defined outside it, so only the
    // observations supply `a.R`, `b.R` and `c.R` at the written `g(x)`.
    // Each run contributes a different name of `a.R`, in either order.
    (
        "g <- function(x) { source('a.R'); source(x) }; f <- function(x) { source('d.R'); g(x); ^y; ^w }; f('b.R'); f('c.R')",
        &["read_y", "read_w"],
        &[
            "read_y: 3L | 7L | 9L goto a,b,d",
            "read_w: 19L | 1L | 4L goto a.R:9,c,d.R:9",
            "rename read_y: a,b,d,read_y",
            "rename read_w: a.R:9,c,d.R:9,read_w",
            "rename a: a,b,d,read_y",
            "refs a: a,read_y",
            "rename b: a,b,d,read_y",
            "refs b: b,read_y",
            "rename c: a.R:9,c,d.R:9,read_w",
            "refs c: c,read_w",
            "rename d: a,b,d,read_y",
            "refs d: d,read_y",
        ],
    ),
    (
        "g <- function(x) { source('a.R'); source(x) }; f <- function(x) { source('d.R'); g(x); ^y; ^w }; f('c.R'); f('b.R')",
        &["read_y", "read_w"],
        &[
            "read_y: 3L | 7L | 9L goto a,b,d",
            "read_w: 19L | 1L | 4L goto a.R:9,c,d.R:9",
            "rename read_y: a,b,d,read_y",
            "rename read_w: a.R:9,c,d.R:9,read_w",
            "rename a: a,b,d,read_y",
            "refs a: a,read_y",
            "rename b: a,b,d,read_y",
            "refs b: b,read_y",
            "rename c: a.R:9,c,d.R:9,read_w",
            "refs c: c,read_w",
            "rename d: a,b,d,read_y",
            "refs d: d,read_y",
        ],
    ),
];

#[test]
fn test_an_observed_import_that_reaches_the_exit_survives_a_repeated_source() {
    let mut mismatches = Vec::new();
    for &(marked, names, expected) in REPEATED_ROWS {
        let actual = answers_from(marked, names, &["a", "b", "c", "d"]);
        let mut expected: Vec<String> = expected.iter().map(|line| line.to_string()).collect();
        expected.sort();
        if actual != expected {
            mismatches.push((marked, actual));
        }
    }
    assert_eq!(mismatches, Vec::<(&str, Vec<String>)>::new());
}

fn answers(marked: &str, names: &[&str]) -> Vec<String> {
    answers_from(marked, names, &["a", "b"])
}

/// As [`answers()`], reporting the rename and references from offset 0 of
/// each file in `origins` that `main.R` names.
fn answers_from(marked: &str, names: &[&str], origins: &[&str]) -> Vec<String> {
    let mut offsets = Vec::new();
    let mut code = String::new();
    for (i, part) in marked.split('^').enumerate() {
        if i > 0 {
            offsets.push(code.len());
        }
        code.push_str(part);
    }
    assert_eq!(offsets.len(), names.len());

    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", &code);
    let others: Vec<(File, &str)> = FILES
        .iter()
        .map(|&(name, text)| (upsert(&mut db, name, text), name))
        .collect();
    let mut files = vec![main];
    files.extend(others.iter().map(|(file, _)| *file));
    place_in_workspace_scripts(&mut db, files);

    let label = |file: File, offset: TextSize| {
        let offset = usize::from(offset);
        if let Some((_, name)) = others.iter().find(|(other, _)| *other == file) {
            let stem = name.trim_end_matches(".R");
            return match offset {
                0 => stem.to_string(),
                _ => format!("{name}:{offset}"),
            };
        }
        match offsets.iter().position(|&mark| mark == offset) {
            Some(i) => names[i].to_string(),
            None => format!("main.R:{offset}"),
        }
    };
    let labels = |sites: Vec<String>| {
        let mut sites = sites;
        sites.sort();
        sites.dedup();
        sites.join(",")
    };
    let rename_from = |file: File, offset: TextSize| match rename(&db, file, offset, "renamed") {
        Ok(edits) => labels(
            edit_pairs(&edits)
                .into_iter()
                .map(|(file, range)| label(file, range.start()))
                .collect(),
        ),
        Err(_) => String::from("refused"),
    };

    let mut answers = Vec::new();
    for (&offset, &name) in offsets.iter().zip(names) {
        let offset = TextSize::from(offset as u32);
        answers.push(format!("rename {name}: {}", rename_from(main, offset)));
        if !name.starts_with("read") {
            continue;
        }
        let mut ty: Vec<String> = SemanticModel::new(&db, main)
            .type_at(offset)
            .map(|ty| ty.display(&db).to_string())
            .unwrap_or_default()
            .split(" | ")
            .map(String::from)
            .collect();
        ty.sort();
        let goto = labels(
            goto_definition(&db, main, offset)
                .into_iter()
                .map(|target| label(target.file, target.focus_range.start()))
                .collect(),
        );
        answers.push(format!("{name}: {} goto {goto}", ty.join(" | ")));
    }

    // Report the first binding of each origin file a row names.
    for (file, name) in &others {
        let stem = name.trim_end_matches(".R");
        if !origins.contains(&stem) || !code.contains(&format!("'{name}'")) {
            continue;
        }
        let origin = TextSize::from(0);
        answers.push(format!("rename {stem}: {}", rename_from(*file, origin)));
        let refs = labels(
            find_references(&db, *file, origin, true)
                .into_iter()
                .map(|site| label(site.file, site.range.start()))
                .collect(),
        );
        answers.push(format!("refs {stem}: {refs}"));
    }
    answers.sort();
    answers
}
