//! Oak binds each helper's required formals at the call and evaluates its
//! body under its defining frame. A helper can use the results of nested
//! calls, but their effects belong to the outer call.

use std::collections::HashSet;

use biome_rowan::TextSize;
use oak_index::builder::limit_expansion_allowance;
use oak_index::semantic_index::AmbiguityReason;
use oak_index::semantic_index::ResourceLimit;
use oak_index::semantic_index::SemanticDiagnostic;
use salsa::Setter;

use crate::test_path::file_path;
use crate::testing::install_library;
use crate::tests::helper_invocation::assert_lints_match_direct;
use crate::tests::helper_invocation::expected_answers;
use crate::tests::helper_invocation::loop_answers;
use crate::tests::helper_invocation::offset;
use crate::tests::helper_invocation::padded_body;
use crate::tests::helper_invocation::scripts;
use crate::tests::helper_invocation::shadow_lints;
use crate::tests::helper_invocation::LintRow;
use crate::tests::helper_invocation::ALLOWANCE;
use crate::tests::helper_invocation::ONE;
use crate::tests::helper_invocation::OUTER_C;
use crate::tests::helper_invocation::OUTER_MASK;
use crate::tests::helper_invocation::TWO;
use crate::tests::source_call_view::definition_line;
use crate::tests::test_db::TestDb;
use crate::workspace_analysis_limit;
use crate::AnalysisLimitReason;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Name;

/// The scripts beside `main.R`. `set.R` and `config.R` set `p` to `"b.R"`,
/// `data.R` binds `fit` and `models.R` reads it. `local.R` binds only its
/// own `z`. `attach.R` attaches `mask`. `global.R` sources `set.R` into
/// the global frame, then binds `p` in its own frame. `unplaced.R` writes
/// `p` to an environment Oak can't identify, `global_p.R` writes `p` to
/// the global frame, and `mixed_p.R` does both. `eval_export.R` runs an
/// unknown expression in an unknown environment, then binds `p` in its
/// own frame. `reset.R` binds `c` to a scalar.
const FILES: &[(&str, &str)] = &[
    ("w/set.R", "p <- 'b.R'\n"),
    ("w/local.R", "z <- 1\n"),
    ("w/attach.R", "library(mask)\n"),
    ("w/global.R", "source('set.R')\np <- 'private.R'\n"),
    ("w/config.R", "p <- 'b.R'\n"),
    ("w/data.R", "fit <- 1\n"),
    ("w/models.R", "y <- fit\n"),
    ("w/before.R", ""),
    ("w/a.R", ""),
    ("w/b.R", ""),
    ("w/c.R", ""),
    ("w/unplaced.R", "evalq(p <- 'b.R', e)\n"),
    ("w/global_p.R", "assign('p', 'b.R', envir = globalenv())\n"),
    (
        "w/mixed_p.R",
        "assign('p', 'b.R', envir = globalenv())\nevalq(p <- 'b.R', e)\n",
    ),
    ("w/eval_export.R", "eval(x, e)\np <- 'c.R'\n"),
    ("w/reset.R", "c <- 1\n"),
];

/// Pair each load-time source path with the head of the call that owns
/// it. Rank distinguishes operations replayed at the same offset.
fn operations(main: &str) -> Vec<(String, String)> {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(c)",
        Some("c <- function(...) 'b.R'"),
        "",
    )]);
    let mut sources = vec![("w/main.R", main)];
    sources.extend_from_slice(FILES);
    let files = scripts(&mut db, &sources);
    let mut operations: Vec<_> = files[0]
        .source_sites(&db)
        .iter()
        .filter_map(|site| {
            let rank = site.operation()?.rank;
            let start = usize::from(site.offset());
            let head = main[start..].split('(').next().unwrap();
            Some((rank, head.to_string(), site.path().to_string()))
        })
        .collect();
    operations.sort_by_key(|(rank, ..)| *rank);
    operations
        .into_iter()
        .map(|(_, head, path)| (head, path))
        .collect()
}

type OperationRow = (&'static str, &'static [(&'static str, &'static str)]);

fn assert_operations(rows: &[OperationRow]) {
    let mut mismatches = Vec::new();
    for &(main, expected) in rows {
        let actual = operations(main);
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        if actual != expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// In the first row `set.R` changes the global `p`, but `f()` reads its
/// own `p`. R sources `set.R`, `c.R` and then `b.R` back in the script.
/// Deeper and repeated calls in a body being evaluated also record each
/// source at the outer call.
#[test]
fn test_a_nested_helper_belongs_to_the_outer_call() {
    assert_operations(&[
        (
            "p <- 'a.R'\ng <- function() source('set.R')\nf <- function() { p <- 'c.R'; g(); source(p) }\nf()\nsource(p)\n",
            &[("f", "set.R"), ("f", "c.R"), ("source", "b.R")],
        ),
        (
            "g <- function() source('a.R')\nf <- function() g()\nh <- function() f()\nh()\n",
            &[("h", "a.R")],
        ),
        (
            "g <- function() source('a.R')\nf <- function() { g(); g() }\nf()\n",
            &[("f", "a.R"), ("f", "a.R")],
        ),
    ]);
}

/// The callee reads free names in its defining frame, not in the caller's.
/// R sources `a.R` from `g()` beside `f()`, but `c.R` from a `g()` that
/// `f()` defines, since `f()`'s `p` is `"c.R"` when `g()` runs.
#[test]
fn test_a_nested_helper_runs_under_its_defining_frame() {
    assert_operations(&[
        (
            "p <- 'a.R'\ng <- function() source(p)\nf <- function() { p <- 'c.R'; g(); source(p) }\nf()\n",
            &[("f", "a.R"), ("f", "c.R")],
        ),
        (
            "p <- 'a.R'\ng <- function() source('set.R')\nf <- function() { g <- function() source(p); p <- 'c.R'; g(); source(p) }\nf()\n",
            &[("f", "c.R"), ("f", "c.R")],
        ),
        // An alias keeps the literal's frame. R sources `a.R` from the
        // file frame, not the block's `b.R`.
        (
            "p <- 'a.R'\nf <- function() source(p)\nlocal({ p <- 'b.R'; g <- f; g() })\n",
            &[("g", "a.R")],
        ),
        (
            "setup <- function() source('a.R')\nlocal(setup())\n",
            &[("setup", "a.R")],
        ),
    ]);
}

/// Since `quote()` doesn't evaluate `path()`, R sources only `a.R`.
/// Neither `return()` nor `repeat { next }` lets R reach `g()`. With
/// `repeat { break }`, R leaves the loop and calls `g()`.
#[test]
fn test_a_quoted_or_dead_helper_call_is_not_entered() {
    assert_operations(&[
        (
            "p <- 'a.R'\npath <- function() source('set.R')\nf <- function() { quote(path()); source(p) }\nf()\n",
            &[("f", "a.R")],
        ),
        (
            "g <- function() source('a.R')\nf <- function() { return(NULL); g() }\nf()\n",
            &[],
        ),
        (
            "g <- function() source('a.R')\nrepeat { next }\ng()\n",
            &[],
        ),
        (
            "g <- function() source('a.R')\nrepeat { break }\ng()\n",
            &[("g", "a.R")],
        ),
    ]);
}

/// Required formals are bound to the caller's actuals, by position or by
/// name, and each call binds its own.
#[test]
fn test_a_helper_binds_its_formals_at_each_call() {
    assert_operations(&[
        (
            "script_path <- function(x) x\nload <- function(name) {\n  path <- script_path(name)\n  source(path)\n}\nsetup <- function() { load('data.R'); load(name = 'models.R') }\nsetup()\n",
            &[("setup", "data.R"), ("setup", "models.R")],
        ),
        (
            "h <- function(x) source(x)\nh('a.R')\nh('b.R')\n",
            &[("h", "a.R"), ("h", "b.R")],
        ),
        (
            "id <- function(x) x\nf <- function() { source(id('a.R')); source(id('b.R')) }\nf()\n",
            &[("f", "a.R"), ("f", "b.R")],
        ),
        (
            "h <- function(file, other) source(file)\nh(other = 1, 'a.R')\n",
            &[("h", "a.R")],
        ),
    ]);
}

/// Oak joins the values of reachable `return()` calls with the last
/// expression's value on paths that fall through. Reading the result
/// must not repeat the helper's effects. In the first three rows R sources
/// `config.R` once, then `b.R`, with or without an intervening assignment.
#[test]
fn test_a_helper_result_supplies_a_value_once() {
    assert_operations(&[
        (
            "path <- function() { source('config.R'); p }\nsource(path())\n",
            &[("path", "config.R"), ("source", "b.R")],
        ),
        (
            "path <- function() { source('config.R'); p }\np <- path()\nsource(p)\n",
            &[("path", "config.R"), ("source", "b.R")],
        ),
        (
            "path <- function() { source('config.R'); p }\nf <- function() source(path())\nf()\n",
            &[("f", "config.R"), ("f", "b.R")],
        ),
        (
            "script_path <- function(x) x\nload <- function(name) source(name)\nsetup <- function() load(script_path('data.R'))\nsetup()\n",
            &[("setup", "data.R")],
        ),
        (
            "script_path <- function(x) x\nload <- function(name) source(name)\nload(script_path('data.R'))\n",
            &[("load", "data.R")],
        ),
        (
            "path <- function() 'a.R'\nf <- function() { return(path()); 'c.R' }\nsource(f())\n",
            &[("source", "a.R")],
        ),
        // `return()` reads an identifier at its visit, as a helper's
        // formal does.
        (
            "f <- function() { p <- 'a.R'; return(p); 'c.R' }\nsource(f())\n",
            &[("source", "a.R")],
        ),
        (
            "f <- function() { p <- 'a.R'; return((p)) }\nsource(f())\n",
            &[("source", "a.R")],
        ),
        // An early return and the tail agree, then disagree. R sources
        // `a.R` in the first row, and `a.R` or `b.R` in the second.
        (
            "path <- function() { if (k) return('a.R'); 'a.R' }\nsource(path())\n",
            &[("source", "a.R")],
        ),
        (
            "path <- function() { if (k) return('a.R'); 'b.R' }\nsource(path())\n",
            &[],
        ),
        // R never forces `x` and sources `a.R`. Oak treats the argument's
        // write as a possible delayed write, so it can't keep `p` exact.
        (
            "f <- function(x) 'a.R'\np <- f(p <- 'b.R')\nsource(p)\n",
            &[],
        ),
        // An ordinary call whose result is unused doesn't interrupt the
        // body. R sources `a.R`.
        (
            "f <- function() { message('x'); 'a.R' }\nsource(f())\n",
            &[("source", "a.R")],
        ),
    ]);
}

/// Oak reads arguments in written order, while R forces a formal when the
/// body first uses it (see "Arguments are evaluated in the order written"
/// in `AGENTS.md`).
///
/// In the first row R forces `x` after `set.R` changes `p`, so it sources
/// `set.R` then `b.R`. Oak reads `p` at the call and keeps `"a.R"`.
///
/// In the second row R forces `x` then `y`, sourcing `a.R`, `set.R` and
/// `c.R`. Oak reads `p` for `x` and visits `path()` for `y` on the way
/// into `h()`, so `set.R` comes first and `x` keeps `"a.R"`. In the third
/// row the visit of `path()` comes first, so `y` reads `"b.R"`, and R
/// sources `set.R`, `c.R` and `b.R`.
///
/// The next rows read `p` at its written place among the arguments, after
/// a written `g()` sources `set.R` and before a later one does. With `h()`
/// forcing `x` first, R reads `"b.R"` for `y` when `g()` supplies `x` in
/// any order, so `h(y = p, x = g())` departs from R. With `h()` that never
/// forces `x`, R never calls `g()` and sources `a.R` for each call of
/// `h()`. Oak still runs `g()` at its written place and reads `"b.R"`
/// after it: that is the written-order rule, not R's forcing. `k()` reads
/// `x`, which R and Oak read before `g()` runs.
///
/// In the last row both R and Oak select `f()` at the call head. R then
/// forces `f <- g`, sources `a.R` and calls `g()` at `f(1)`, sourcing
/// `b.R`. Oak treats the promise's write as a possible rebinding of `f`,
/// so it doesn't enter the second call.
#[test]
fn test_arguments_are_read_in_written_order() {
    let g = "p <- 'a.R'\ng <- function() source('set.R')\n";
    let forced = format!("{g}h <- function(x, y) {{ force(x); source(y) }}\n");
    let unforced = format!("{g}h <- function(x, y) source(y)\n");
    let set_then = |path: &str| {
        vec![
            (String::from("g"), String::from("set.R")),
            (String::from("h"), path.to_string()),
        ]
    };
    let rows = [
        (format!("{forced}h(g(), p)\n"), set_then("b.R")),
        (format!("{forced}h(g(), c(p))\n"), set_then("b.R")),
        (format!("{forced}h(x = g(), y = p)\n"), set_then("b.R")),
        (format!("{forced}h(y = p, x = g())\n"), set_then("a.R")),
        (format!("{unforced}h(g(), p)\n"), set_then("b.R")),
        (format!("{unforced}h(g(), c(p))\n"), set_then("b.R")),
        (format!("{unforced}h(x = g(), y = p)\n"), set_then("b.R")),
        (format!("{unforced}h(y = p, x = g())\n"), set_then("a.R")),
        (
            format!("{g}k <- function(x, y) source(x)\nk(p, g())\n"),
            vec![
                (String::from("g"), String::from("set.R")),
                (String::from("k"), String::from("a.R")),
            ],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        if actual != *expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());

    assert_operations(&[
        (
            "p <- 'a.R'\nh <- function(x) { source('set.R'); source(x) }\nh(p)\n",
            &[("h", "set.R"), ("h", "a.R")],
        ),
        (
            "p <- 'a.R'\npath <- function() { source('set.R'); 'c.R' }\nh <- function(x, y) { source(x); source(y) }\nh(p, path())\n",
            &[("path", "set.R"), ("h", "a.R"), ("h", "c.R")],
        ),
        (
            "p <- 'a.R'\npath <- function() { source('set.R'); 'c.R' }\nh <- function(x, y) { source(x); source(y) }\nh(path(), p)\n",
            &[("path", "set.R"), ("h", "c.R"), ("h", "b.R")],
        ),
        (
            "g <- function(x) source('b.R')\nf <- function(x) { force(x); source('a.R') }\nf(f <- g)\nf(1)\n",
            &[("f", "a.R")],
        ),
    ]);
}

/// The definitions the read on the last line of `main` reaches, with
/// `models` as `models.R`.
fn reads(main: &str, models: &str) -> Vec<String> {
    let mut db = TestDb::new();
    let mut sources = vec![("w/main.R", main), ("w/models.R", models)];
    sources.extend(FILES.iter().filter(|(path, _)| *path != "w/models.R"));
    let files = scripts(&mut db, &sources);
    let last_line = main.trim_end().rfind('\n').map_or(0, |at| at + 1);
    files[0]
        .resolve_at(&db, TextSize::from(last_line as u32))
        .into_iter()
        .map(|definition| definition_line(&db, definition))
        .collect()
}

const SETUP: &str = "script_path <- function(x) x\nload <- function(name) {\n  path <- script_path(name)\n  source(path)\n}\nsetup <- function() { load('data.R'); load(name = 'models.R') }\nsetup()\n";

/// The files `setup()` sources reach the script, but the helpers' formals
/// and locals don't. When both files bind `fit`, the second one wins.
#[test]
fn test_nested_imports_reach_the_script_without_the_helpers_locals() {
    for name in ["name", "path", "x"] {
        let main = format!("{SETUP}{name}\n");
        assert_eq!((name, reads(&main, "y <- fit\n")), (name, vec![]));
    }
    let main = format!("{SETUP}fit\n");
    assert_eq!(reads(&main, "y <- fit\n"), vec!["data.R: fit <- 1"]);
    assert_eq!(reads(&main, "fit <- 2\n"), vec!["models.R: fit <- 2"]);
}

/// The second file sees the first file's `fit` at its load-time
/// operation.
#[test]
fn test_a_nested_import_reaches_the_next_operation() {
    let mut db = TestDb::new();
    let mut sources = vec![("w/main.R", SETUP)];
    sources.extend_from_slice(FILES);
    let files = scripts(&mut db, &sources);
    let name = Name::new(&db, "fit");
    let at_operations: Vec<(String, Vec<String>)> = files[0]
        .source_sites(&db)
        .iter()
        .filter_map(|site| {
            let rank = site.operation()?.rank;
            let definitions = files[0]
                .binding_at_source_call(&db, rank, name)
                .as_ref()
                .map(|at| {
                    at.definitions()
                        .iter()
                        .map(|definition| definition_line(&db, *definition))
                        .collect()
                })
                .unwrap_or_default();
            Some((site.path().to_string(), definitions))
        })
        .collect();
    assert_eq!(at_operations, vec![
        (String::from("data.R"), vec![]),
        (String::from("models.R"), vec![String::from(
            "data.R: fit <- 1"
        )]),
    ]);
}

/// The two calls to `g()` share an outer call site but have different
/// ranks. Only the second sees the write to `x` from `a.R`, just as if
/// the script called `source()` directly.
#[test]
fn test_repeated_nested_calls_take_their_own_positions() {
    let main = "x <- 1\ng <- function() source('h.R')\ns <- function() source('a.R')\nf <- function() { g(); s(); g() }\nf()\nz <- x\n";
    assert_eq!(
        loop_answers(main),
        expected_answers(&[("h.R", &[ONE]), ("a.R", &[ONE]), ("h.R", &[TWO])], &[TWO])
    );
}

/// Build a chain of `depth` helpers with `statements` in the innermost
/// body. `call` receives the outermost call expression, `h1()`.
fn chain(depth: usize, statements: &str, call: impl Fn(&str) -> String) -> String {
    let mut main = format!("h{depth} <- function() {statements}\n");
    for level in (1..depth).rev() {
        main.push_str(&format!("h{level} <- function() h{}()\n", level + 1));
    }
    main.push_str(&call("h1()"));
    main
}

/// Eight active bodies, the outermost included, are entered. The ninth is
/// refused, so its effects are missed and the result is unknown. R
/// sources `a.R` at any depth.
#[test]
fn test_nested_entries_stop_at_the_depth_limit() {
    let entered =
        |depth: usize| operations(&chain(depth, "source('a.R')", |call| format!("{call}\n")));
    assert_eq!(entered(8), vec![(String::from("h1"), String::from("a.R"))]);
    assert_eq!(entered(9), vec![]);
    let result =
        |depth: usize| operations(&chain(depth, "'a.R'", |call| format!("source({call})\n")));
    assert_eq!(result(8), vec![(
        String::from("source"),
        String::from("a.R")
    )]);
    assert_eq!(result(9), vec![]);
}

/// Oak refuses to reenter an active helper, so it scans each body once
/// here and leaves the outer result unknown. R recurses until the stack
/// overflows, sourcing `a.R` repeatedly in the first row and alternating
/// `a.R` and `b.R` in the second. In the last row R returns `'a.R'` and
/// sources it if `k` is true. Otherwise it recurses until the stack overflows.
#[test]
fn test_an_active_helper_is_not_entered_again() {
    assert_operations(&[
        ("f <- function() { source('a.R'); f() }\nf()\n", &[(
            "f", "a.R",
        )]),
        (
            "f <- function() { source('a.R'); g() }\ng <- function() { source('b.R'); f() }\nf()\n",
            &[("f", "a.R"), ("f", "b.R")],
        ),
        (
            "f <- function() { if (k) return('a.R'); f() }\nsource(f())\n",
            &[],
        ),
    ]);
}

/// The body of `f()` calls `g()`, so the calls share both the allowance and
/// the replay record of `f()`. All three small calls fit. With the padded
/// body, the third `g()` exceeds the allowance at each `f()`. Oak keeps the
/// first two operations, leaves the result unknown and starts the next
/// `f()` with a fresh allowance. R sources `a.R` three times per `f()` and
/// sources `c.R` between the two calls in the padded program.
#[test]
fn test_nested_entries_share_the_outer_allowance() {
    let small = "g <- function() source('a.R')\nf <- function() { g(); g(); g() }\nf()\n";
    assert_operations(&[(small, &[("f", "a.R"), ("f", "a.R"), ("f", "a.R")])]);

    let body = padded_body(ALLOWANCE * 3 / 8, "source('a.R')");
    let main = format!(
        "g <- function() {body}\nf <- function() {{ g(); g(); g(); 'c.R' }}\np <- f()\nsource(p)\nf()\n"
    );
    let first = offset(&main, "f()\nsource");
    let second = main.len() - "f()\n".len();
    let a = |at: usize| (at, String::from("a.R"));
    let actual: Vec<(usize, String)> = {
        let mut db = TestDb::new();
        let mut sources = vec![("w/main.R", main.as_str())];
        sources.extend_from_slice(FILES);
        let files = scripts(&mut db, &sources);
        files[0]
            .source_sites(&db)
            .iter()
            .filter(|site| site.operation().is_some())
            .map(|site| (usize::from(site.offset()), site.path().to_string()))
            .collect()
    };
    assert_eq!(actual, vec![a(first), a(first), a(second), a(second)]);
}

/// Oak requires one actual per formal and rejects defaults and `...`.
/// A refusal keeps argument effects but misses the helper's effects and
/// makes any enclosing helper's result unknown.
///
/// R sources `a.R` in the first two rows and rejects `h(1, 2)` for an
/// unused argument without running the body. In the fourth row R never
/// forces `x` and sources only `b.R`. Oak scans the argument as ordinary
/// and records only `a.R`. In the last row R sources `a.R`.
#[test]
fn test_an_unsupported_match_refuses_entry() {
    assert_operations(&[
        ("h <- function(x, y = 1) source(x)\nh('a.R')\n", &[]),
        ("h <- function(...) source('a.R')\nh(1)\n", &[]),
        ("h <- function(x) source('a.R')\nh(1, 2)\n", &[]),
        (
            "h <- function(x, y = 1) source('b.R')\nh(source('a.R'))\n",
            &[("source", "a.R")],
        ),
        (
            "h <- function(x, y = 1) 'z'\nf <- function() { h(1); 'a.R' }\nsource(f())\n",
            &[],
        ),
    ]);
}

/// A refusal in one arm leaves the result unknown but preserves which
/// effects are conditional and which are certain. With `k` true throughout,
/// R recurses until the stack overflows, sourcing `a.R` on each call
/// (`before.R` in the second row). With `k` false, R sources `b.R` then
/// `c.R` in the first row, `before.R` then `c.R` in the second and nothing
/// in the last.
#[test]
fn test_a_refusal_in_one_arm_keeps_the_effects_of_both() {
    assert_operations(&[
        (
            "f <- function() { if (k) { source('a.R'); f() } else source('b.R'); 'c.R' }\np <- f()\nsource(p)\n",
            &[("f", "a.R"), ("f", "b.R")],
        ),
        (
            "f <- function() { source('before.R'); if (k) f(); 'c.R' }\nsource(f())\n",
            &[("f", "before.R")],
        ),
    ]);
    let main = "x <- 1\nf <- function() { if (k) { source('a.R'); f() }; NULL }\nf()\nz <- x\n";
    assert_eq!(
        loop_answers(main),
        expected_answers(&[("a.R", &[ONE])], &[ONE, TWO])
    );
}

/// Passing or returning a value must not move the lookup of `c()` to the
/// use of that value. The inherited-shadow lint compares the lookup at
/// the outer call where it ran, or at its original site outside a helper.
#[test]
fn test_a_result_keeps_its_lookups_where_they_ran() {
    let c_lint: &[&str] = &["c@c('a.R')"];
    let rows: &[LintRow] = &[
        (
            OUTER_C,
            "path <- function() c('a.R')\np <- path()\nsource(p)\n",
            "p <- c('a.R')\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "path <- function() c('a.R')\nsource(path())\n",
            "source(c('a.R'))\n",
            c_lint,
        ),
        (
            OUTER_C,
            "path <- function() c('a.R')\nf <- function() source(path())\nf()\n",
            "source(c('a.R'))\n",
            c_lint,
        ),
        (
            OUTER_C,
            "p <- c('a.R')\nh <- function(x) source(x)\ng <- function(x) h(x)\ng(p)\n",
            "p <- c('a.R')\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "g <- function() c('a.R')\nh <- function(x) source(x)\nf <- function() h(g())\nf()\n",
            "source(c('a.R'))\n",
            c_lint,
        ),
        (
            OUTER_C,
            "path <- function() c('a.R')\nf <- function() { a <- path(); if (k) return(NULL); b <- path(); source(b) }\nf()\n",
            "b <- c('a.R')\nsource(b)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "h <- function() { path <- function() c('a.R'); source(path()) }\n",
            "h <- function() source(c('a.R'))\n",
            c_lint,
        ),
        (
            OUTER_MASK,
            "path <- function() c('a.R')\nsource(path())\n",
            "source(c('a.R'))\n",
            c_lint,
        ),
    ];
    assert_lints_match_direct(rows);
}

/// Report each written site once. Within one evaluation, an attach
/// between calls to `path()` means only the first `c()` lookup sees the
/// packages present at entry. Joining the results must preserve that
/// lookup in either arm order.
#[test]
fn test_a_written_site_lints_once_across_evaluations() {
    let c_lint = vec![String::from("c@c('a.R')")];
    for main in [
        "path <- function() c('a.R')\nsource(path())\nsource(path())\n",
        "path <- function() c('a.R')\nf <- function() { source(path()); library(other); source(path()) }\nf()\n",
        "path <- function() c('a.R')\nf <- function() { a <- path(); library(other); b <- path(); p <- if (k) a else b; source(p) }\nf()\n",
        "path <- function() c('a.R')\nf <- function() { a <- path(); library(other); b <- path(); p <- if (k) b else a; source(p) }\nf()\n",
        "path <- function() c('a.R')\na <- path()\nlibrary(other)\nb <- path()\np <- if (k) b else a\nsource(p)\n",
    ] {
        assert_eq!((main, shadow_lints(OUTER_C, main)), (main, c_lint.clone()));
    }
}

/// R sources `b.R` in both rows because the sourcing file masks `c()`.
/// A returned value carries the lookup of `c()` to `source(p)`, so Oak
/// reports the same shadow as in direct code. With `<<-`, Oak keeps no
/// exact value in either form, so `source(p)` stays unresolved and the
/// lookup doesn't affect an indexing decision.
#[test]
fn test_a_value_leaving_an_evaluation_lints_as_direct_code() {
    let c_lint: &[&str] = &["c@c('a.R')"];
    let rows: &[LintRow] = &[
        (
            OUTER_C,
            "path <- function() c('a.R')\nf <- function() path()\np <- f()\nsource(p)\n",
            "p <- c('a.R')\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "path <- function() p <<- c('a.R')\npath()\nsource(p)\n",
            "p <<- c('a.R')\nsource(p)\n",
            &[],
        ),
    ];
    assert_lints_match_direct(rows);
}

/// `if (k) source <- identity` may replace base `source()`. Once Oak
/// resolves a path from a nested call, it should warn about the same
/// binding as for a literal path. An unknown path identifies no target,
/// and a masked or rejected call sources nothing, so none warrants a warning.
///
/// One known gap affects both `source(path())` and `source(gp)` with a
/// global `gp`. Only the evaluation at `f()` resolves `a.R`, and its
/// diagnostics stay in scratch records. Oak should warn at the written
/// `source()` call.
#[test]
fn test_a_deferred_source_path_warns_about_a_local_competitor() {
    let prelude = "path <- function() 'a.R'\nid <- function(x) x\n\
                   dyn <- function() paste0(x)\ngp <- 'a.R'\n";
    let competitor = "if (k) source <- identity\n";
    for (statement, warns) in [
        ("source('a.R')", true),
        ("p <- 'a.R'; source(p)", true),
        ("source(path())", true),
        ("source((path()))", true),
        ("source(id('a.R'))", true),
        ("source(path(), local = TRUE)", true),
        ("source(dyn())", false),
        ("source(path(), bogus = 1)", false),
    ] {
        let main = format!("{prelude}{competitor}{statement}\n");
        let expected: &[&str] = if warns { &["source"] } else { &[] };
        assert_eq!(
            (statement, competitor_warnings(&main)),
            (statement, expected.to_vec())
        );
        let masked = format!("{prelude}source <- identity\n{statement}\n");
        assert_eq!(
            (statement, competitor_warnings(&masked)),
            (statement, Vec::new())
        );
    }
    for statement in ["source(path())", "source(gp)"] {
        let main = format!("{prelude}f <- function() {{\n{competitor}{statement}\n}}\nf()\n");
        assert_eq!(
            (statement, competitor_warnings(&main)),
            (statement, Vec::new())
        );
        assert_eq!(operations(&main), vec![(
            String::from("f"),
            String::from("a.R")
        )]);
    }
    // Another known gap is that unordered loop bodies prevent helper
    // entry. Oak misses the path and should give the same warning as for
    // a literal path in the loop.
    for (statement, warns) in [("source('a.R')", true), ("source(path())", false)] {
        let main = format!("{prelude}{competitor}for (i in xs) {statement}\n");
        let expected: &[&str] = if warns { &["source"] } else { &[] };
        assert_eq!(
            (statement, competitor_warnings(&main)),
            (statement, expected.to_vec())
        );
    }
}

/// The text of the binding that each conditional-shadow warning of `main`
/// names.
fn competitor_warnings(main: &str) -> Vec<&str> {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "")]);
    files[0]
        .semantic_index(&db)
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            SemanticDiagnostic::AmbiguousCalleeResolution {
                reason: AmbiguityReason::ConditionalShadow { binding_range },
                ..
            } => Some(&main[usize::from(binding_range.start())..usize::from(binding_range.end())]),
            _ => None,
        })
        .collect()
}

/// Each `run()` enters the `setup()` bound when it runs, not the one bound
/// at the end of the file. R sources `a.R`, then `b.R`. The local `source`
/// in `run()` doesn't reach `setup()`'s body, which looks `source` up from
/// the file frame.
#[test]
fn test_a_nested_call_enters_the_helper_bound_when_it_runs() {
    for main in [
        "run <- function() { source <- identity; setup() }\nsetup <- function() source('a.R')\nrun()\nsetup <- function() source('b.R')\nrun()\n",
        "run <- function() setup()\nsetup <- function() source('a.R')\nrun()\nsetup <- function() source('b.R')\nrun()\n",
    ] {
        let expected = vec![
            (String::from("run"), String::from("a.R")),
            (String::from("run"), String::from("b.R")),
        ];
        assert_eq!((main, operations(main)), (main, expected));
        assert_eq!((main, written_sites(main)), (main, vec![
            String::from("a.R"),
            String::from("b.R")
        ]));
    }
}

/// The paths of the `source()` sites written in `main` that aren't
/// load-time operations, in offset order.
fn written_sites(main: &str) -> Vec<String> {
    let mut db = TestDb::new();
    let mut sources = vec![("w/main.R", main)];
    sources.extend_from_slice(FILES);
    let files = scripts(&mut db, &sources);
    files[0]
        .source_sites(&db)
        .iter()
        .filter(|site| site.operation().is_none())
        .map(|site| site.path().to_string())
        .collect()
}

/// The paths of the `source()` sites of `outer.R` when it sources
/// `main.R`, in offset order. `mask` exports `c()`, as for `operations()`.
fn outer_paths(outer: &str, main: &str) -> Vec<String> {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(c)",
        Some("c <- function(...) 'b.R'"),
        "",
    )]);
    let mut sources = vec![("w/outer.R", outer), ("w/main.R", main)];
    sources.extend_from_slice(FILES);
    let files = scripts(&mut db, &sources);
    files[0]
        .source_sites(&db)
        .iter()
        .map(|site| site.path().to_string())
        .collect()
}

/// A `return()` from an exit handler replaces the helper's result. Oak
/// keeps earlier effects but treats the result as unknown if the handler
/// can return. R sources `b.R` in the first row. In the second it always
/// sources `before.R`, then `b.R` if `k` is true or `a.R` otherwise.
/// Neither an ordinary handler nor one that only defines a function with
/// a `return()` changes the tail's `a.R`.
#[test]
fn test_an_exit_handler_that_returns_replaces_the_result() {
    assert_operations(&[
        (
            "path <- function() { on.exit(return('b.R')); 'a.R' }\nsource(path())\n",
            &[],
        ),
        (
            "path <- function() { source('before.R'); on.exit(if (k) return('b.R')); 'a.R' }\nsource(path())\n",
            &[("path", "before.R")],
        ),
        (
            "path <- function() { on.exit(message('done')); 'a.R' }\nsource(path())\n",
            &[("source", "a.R")],
        ),
        (
            "path <- function() { on.exit(f <- function() return('b.R')); 'a.R' }\nsource(path())\n",
            &[("source", "a.R")],
        ),
    ]);
}

/// A function literal passed to `h()` captures the caller's frame,
/// whether the result of `h()` is assigned or read directly by `source()`.
/// R sources `set.R` then `b.R` in every row. In the last row Oak suspends
/// the frame of `f()` while `h()` runs, so it can't enter `x()` and the
/// result of `h()` is unknown.
#[test]
fn test_a_function_literal_actual_keeps_the_callers_frame() {
    assert_operations(&[
        (
            "p <- 'a.R'\nh <- function(x) { x(); p }\nsource(h(function() source('set.R')))\n",
            &[("h", "set.R"), ("source", "b.R")],
        ),
        (
            "p <- 'a.R'\nh <- function(x) { x(); p }\nq <- h(function() source('set.R'))\nsource(q)\n",
            &[("h", "set.R"), ("source", "b.R")],
        ),
        (
            "p <- 'a.R'\nh <- function(x) { x(); p }\nf <- function() source(h(function() source('set.R')))\nf()\n",
            &[],
        ),
    ]);
}

/// When `g()` writes to the frame of `f()`, R sources `b.R` whether `g()`
/// is defined inside `f()` or beside it. Oak must account for the possible
/// write even if it suspends that frame while `g()` runs. A private
/// assignment or `assign()` in the frame of `g()` leaves the caller's `p`
/// intact, so R sources `a.R`.
///
/// The known gap is `eval.parent()`. Without a declaration, Oak assumes
/// it doesn't write to the caller in either placement (see "Unannotated
/// functions are strict" in `AGENTS.md`). Oak should withhold the path
/// as it does for `evalq()`.
#[test]
fn test_a_write_into_a_suspended_caller_reaches_it_on_resume() {
    let caller = |g: &str, inside: bool, before: &str, call: &str| {
        if inside {
            format!("f <- function() {{ {g}; p <- 'a.R'; {before}{call}; source(p) }}\nf()\n")
        } else {
            format!("{g}\nf <- function() {{ p <- 'a.R'; {before}{call}; source(p) }}\nf()\n")
        }
    };
    let mut rows = Vec::new();
    for inside in [false, true] {
        for (g, before, call, expected) in [
            (
                "g <- function(e) evalq(p <- 'b.R', e)",
                "e <- environment(); ",
                "g(e)",
                &[][..],
            ),
            (
                "g <- function(nm) assign(nm, 'b.R', envir = parent.frame())",
                "",
                "g('p')",
                &[][..],
            ),
            (
                "g <- function() eval.parent(quote(p <- 'b.R'))",
                "",
                "g()",
                &[("f", "a.R")][..],
            ),
            (
                "g <- function() { p <- 'b.R'; p }",
                "",
                "g()",
                &[("f", "a.R")][..],
            ),
            (
                "g <- function() assign('p', 'b.R')",
                "",
                "g()",
                &[("f", "a.R")][..],
            ),
        ] {
            rows.push((caller(g, inside, before, call), expected));
        }
    }
    // The write in `k()` must reach `f()` even though both `f()` and
    // `g()` are suspended.
    rows.push((
        String::from(
            "k <- function(e) evalq(p <- 'b.R', e)\ng <- function(e) k(e)\nf <- function() { p <- 'a.R'; g(environment()); source(p) }\nf()\n",
        ),
        &[][..],
    ));
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        if actual != expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// A write to an environment Oak can't identify, as `get_env()` returns,
/// may land in a suspended caller. Whether `g()` makes it directly or
/// through a file it sources, R sources `b.R` when the environment is the
/// frame of `f()`, so Oak withholds the path. The suspended caller is the
/// frame of `f()`, or the frames of `f()` and `g()` when `k()` makes the
/// write. A write only to the global frame leaves the caller's `p` intact,
/// so R sources `a.R`. A write to a name Oak can't identify may change `p`
/// in R, but Oak assumes it doesn't and keeps `a.R` (see "A write changes
/// only the names Oak can identify" in `AGENTS.md`). Every row gives the
/// same answer when `g()` is defined inside `f()`. No frame is suspended
/// then, and the write reaches the live frame of `f()` directly.
///
/// The same holds when `g()` calls its sibling `read()` after the write,
/// for an `assign()` or a write that `k()` makes while `g()` is suspended.
/// An assignment in `f()` after `g()` returns makes `p` exact again. A
/// private write in `g()`, a write to a new environment or a write only to
/// the global frame leaves the `p` of `f()` intact. A sibling read after
/// a write that `g()` makes itself is a known gap (see
/// `test_a_sibling_read_sees_an_unplaced_write_before_the_writer_returns()`).
#[test]
fn test_an_unplaced_write_reaches_every_suspended_caller() {
    let caller = |helpers: &str, inside: bool| {
        if inside {
            format!("f <- function() {{ {helpers}; p <- 'a.R'; g(); source(p) }}\nf()\n")
        } else {
            format!("{helpers}\nf <- function() {{ p <- 'a.R'; g(); source(p) }}\nf()\n")
        }
    };
    let kept = &[("f", "a.R")][..];
    let mut rows = Vec::new();
    for inside in [false, true] {
        for (helpers, expected) in [
            (
                "g <- function() assign('p', 'b.R', envir = get_env())",
                &[][..],
            ),
            ("g <- function() evalq(p <- 'b.R', get_env())", &[][..]),
            (
                "g <- function() source('unplaced.R')",
                &[("f", "unplaced.R")][..],
            ),
            (
                "g <- function() source('unplaced.R', local = TRUE)",
                &[][..],
            ),
            (
                "g <- function() source('global_p.R')",
                &[("f", "global_p.R"), ("f", "a.R")][..],
            ),
            (
                "g <- function() source('mixed_p.R')",
                &[("f", "mixed_p.R")][..],
            ),
            (
                "g <- function() assign(nm(), 'b.R', envir = get_env())",
                kept,
            ),
            (
                "g <- function() source('eval_export.R')",
                &[("f", "eval_export.R"), ("f", "a.R")][..],
            ),
            (
                "g <- function() source('eval_export.R', local = TRUE)",
                kept,
            ),
            (
                "k <- function() assign('p', 'b.R', envir = get_env()); g <- function() k()",
                &[][..],
            ),
            (
                "k <- function() source('unplaced.R'); g <- function() k()",
                &[("f", "unplaced.R")][..],
            ),
        ] {
            rows.push((caller(helpers, inside), expected));
        }
    }
    let sibling = |writer: &str, after: &str| {
        format!(
            "f <- function() {{ p <- 'a.R'; read <- function() source(p); {writer}; g(){after} }}\nf()\n"
        )
    };
    let reread = "; p <- 'a.R'; read()";
    for (writer, after, expected) in [
        (
            "g <- function() { assign('p', 'b.R', envir = get_env()); read() }",
            "",
            &[][..],
        ),
        (
            "k <- function() evalq(p <- 'b.R', get_env()); g <- function() { k(); read() }",
            "",
            &[][..],
        ),
        (
            "g <- function() evalq(p <- 'b.R', get_env())",
            reread,
            &[("f", "a.R")][..],
        ),
        (
            "g <- function() source('unplaced.R')",
            reread,
            &[("f", "unplaced.R"), ("f", "a.R")][..],
        ),
        ("g <- function() { p <- 'b.R'; read() }", "", kept),
        (
            "e <- new.env(); g <- function() { evalq(p <- 'b.R', e); read() }",
            "",
            kept,
        ),
        // An `assign()` outside the caller's frame makes `p` a `<<-` target
        // (see `note_assign_target()`), so Oak withholds it even though R
        // sources `a.R`.
        (
            "g <- function() { assign('p', 'b.R', envir = globalenv()); read() }",
            "",
            &[][..],
        ),
        (
            "g <- function() { source('global_p.R'); read() }",
            "",
            &[("f", "global_p.R"), ("f", "a.R")][..],
        ),
    ] {
        rows.push((sibling(writer, after), expected));
    }
    let top_level = |writer: &str| {
        format!("p <- 'a.R'\nread <- function() source(p)\ng <- function() {{ {writer}; read() }}\ng()\n")
    };
    for (writer, expected) in [
        ("source('unplaced.R')", &[("g", "unplaced.R")][..]),
        ("p <- 'b.R'", &[("g", "a.R")][..]),
    ] {
        rows.push((top_level(writer), expected));
    }
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        if actual != expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Known gap (D63): `g()` writes `p` to the environment `get_env()`
/// returns, directly or through `unplaced.R`, then calls its sibling
/// `read()`. When that environment is the frame of `f()`, or the global
/// frame at top level, R sources `b.R` from `read()`. Oak can't identify
/// the environment, so it should withhold the path. But the unplaced write
/// reaches the levels enclosing `g()` only when `g()` returns (see
/// `leave_block()`), so `read()` still finds `'a.R'` and Oak sources `a.R`.
/// In the third and fourth rows, the assignment in `f()` after `g()`
/// returns makes `p` exact again, so the second read sources `a.R`.
#[test]
#[ignore = "known gap (D63): a sibling read misses an unplaced write to its frame before the writer returns"]
fn test_a_sibling_read_sees_an_unplaced_write_before_the_writer_returns() {
    assert_operations(&[
        (
            "f <- function() { p <- 'a.R'; read <- function() source(p); g <- function() { evalq(p <- 'b.R', get_env()); read() }; g() }\nf()\n",
            &[],
        ),
        (
            "f <- function() { p <- 'a.R'; read <- function() source(p); g <- function() { source('unplaced.R'); read() }; g() }\nf()\n",
            &[("f", "unplaced.R")],
        ),
        (
            "f <- function() { p <- 'a.R'; read <- function() source(p); g <- function() { evalq(p <- 'b.R', get_env()); read() }; g(); p <- 'a.R'; read() }\nf()\n",
            &[("f", "a.R")],
        ),
        (
            "f <- function() { p <- 'a.R'; read <- function() source(p); g <- function() { source('unplaced.R'); read() }; g(); p <- 'a.R'; read() }\nf()\n",
            &[("f", "unplaced.R"), ("f", "a.R")],
        ),
        (
            "p <- 'a.R'\nread <- function() source(p)\ng <- function() { evalq(p <- 'b.R', get_env()); read() }\ng()\n",
            &[],
        ),
    ]);
}

/// Oak reaches the outer `g()` by skipping the non-function `c(1)` bound
/// to the formal. In `outer.R`, however, `c()` returns a function and R
/// calls it instead. In `writes` this leaves `p` at `"a.R"`. In `value`
/// the result assigned to `p` depends on `c()`, but the unrelated `q`
/// stays exact. Neither program can export `p` as an unconditional path.
#[test]
fn test_a_skip_that_selects_a_helper_keeps_its_evidence() {
    let outer = "c <- function(...) function() 1\nbase::source('main.R')\nbase::source(p)\n";
    let writes = "p <- 'a.R'\ng <- function() source('set.R')\nh <- function(g) g()\nh(c(1))\n";
    assert_eq!(outer_paths(outer, writes), vec!["main.R"]);
    let value = "q <- 'a.R'\ng <- function() 'b.R'\nh <- function(g) g()\np <- h(c(1))\n";
    assert_eq!(outer_paths(outer, value), vec!["main.R"]);
    let outer_q = "c <- function(...) function() 1\nbase::source('main.R')\nbase::source(q)\n";
    assert_eq!(outer_paths(outer_q, value), vec!["main.R", "a.R"]);
    // The lint names the lookup the skip relied on in both programs.
    assert_eq!(shadow_lints(OUTER_C, writes), vec!["c@c(1)"]);
    assert_eq!(shadow_lints(OUTER_C, value), vec!["c@c(1)"]);
}

/// R sources `a.R` from `outer.R` in every row. Oak withholds `q` only
/// when skipping the formal selects a helper whose effects may escape
/// its frame. Private assignments and a private source of `local.R` leave
/// `q` exact. A global source or a package attach can escape. So can the
/// global write to `p` in `global.R`, even though the file then binds `p`
/// privately. A write to an environment Oak can't identify, as `get_env()`
/// returns, can escape whether or not Oak can name its target, and
/// whether the helper makes it directly, through a candidate callee or in
/// a file it sources.
#[test]
fn test_a_skip_controls_writes_only_if_the_entry_escapes_its_frame() {
    let outer = "c <- function(...) function() 1\nbase::source('main.R')\nbase::source(q)\n";
    let program = |body: &str, call: &str| {
        let formal = if call == "h(c(1))" { "g" } else { "" };
        format!(
            "q <- 'a.R'\ng <- function() {{ {body}; 1 }}\nh <- function({formal}) g()\n{call}\n"
        )
    };
    let kept = vec!["main.R", "a.R"];
    let withheld = vec!["main.R"];
    let rows = [
        (program("z <- 1", "h(c(1))"), &kept),
        (program("source('local.R', local = TRUE)", "h(c(1))"), &kept),
        (program("source('local.R', local = TRUE)", "h()"), &kept),
        (
            program("source('attach.R', local = TRUE)", "h(c(1))"),
            &withheld,
        ),
        (
            program("source('global.R', local = TRUE)", "h(c(1))"),
            &withheld,
        ),
        (program("source('local.R')", "h(c(1))"), &withheld),
        (program("source('local.R')", "h()"), &kept),
        (program("assign('p', 'b.R')", "h(c(1))"), &kept),
        (program("local(p <- 'b.R')", "h(c(1))"), &kept),
        (program("p <<- 'b.R'", "h(c(1))"), &withheld),
        (
            program("evalq(p <- 'b.R', base::environment())", "h(c(1))"),
            &kept,
        ),
        (
            program("assign('p', 'b.R', envir = get_env())", "h(c(1))"),
            &withheld,
        ),
        (
            program("assign(nm(), 'b.R', envir = get_env())", "h(c(1))"),
            &withheld,
        ),
        (
            program("evalq(p <- 'b.R', get_env())", "h(c(1))"),
            &withheld,
        ),
        (
            program("evalq(assign(nm(), 'b.R'), get_env())", "h(c(1))"),
            &withheld,
        ),
        (
            program(
                "if (k) evalq <- function(expr, envir) expr; evalq(assign(nm(), 'b.R'), get_env())",
                "h(c(1))",
            ),
            &withheld,
        ),
        (
            program("source('unplaced.R', local = TRUE)", "h(c(1))"),
            &withheld,
        ),
        (
            program("source('eval_export.R', local = TRUE)", "h(c(1))"),
            &withheld,
        ),
        (
            program("source('missing.R', local = TRUE)", "h(c(1))"),
            &withheld,
        ),
        (
            program("source('before.R', local = TRUE)", "h(c(1))"),
            &kept,
        ),
        // Known gap: `eval()` of an unknown expression in an unknown
        // environment may also write outside the frame, so Oak should
        // withhold `q`. The scan treats it as an unknown write without
        // noting it as unplaced.
        (program("eval(x, get_env())", "h(c(1))"), &kept),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = outer_paths(outer, main);
        if &actual != *expected {
            mismatches.push((main.clone(), actual));
        }
    }
    assert_eq!(mismatches, Vec::<(String, Vec<String>)>::new());
}

/// A deferred path's destination keeps its evidence until the path
/// resolves. A masked `environment()` in the sourcing file sends the
/// import elsewhere, so R follows `a.R` there. Oak withholds `p`, as for
/// a literal path, while `base::environment()` keeps it exact. An
/// unknown path publishes none of the destination's lookups, so neither
/// form warns about `c()` or loses `p`.
#[test]
fn test_a_deferred_source_keeps_its_destination_evidence_pending() {
    let outer = "environment <- function() new.env()\nbase::source('main.R')\nbase::source(p)\n";
    for (main, expected) in [
        (
            "p <- 'a.R'\npath <- function() 'set.R'\nsource(path(), local = environment())\n",
            vec!["main.R"],
        ),
        (
            "p <- 'a.R'\nsource('set.R', local = environment())\n",
            vec!["main.R"],
        ),
        (
            "p <- 'a.R'\npath <- function() 'set.R'\nsource(path(), local = base::environment())\n",
            vec!["main.R", "b.R"],
        ),
    ] {
        let expected: Vec<String> = expected.into_iter().map(String::from).collect();
        assert_eq!((main, outer_paths(outer, main)), (main, expected));
    }
    let outer_c = "c <- function(...) TRUE\nbase::source('main.R')\nbase::source(p)\n";
    for operand in ["unknown()", "u"] {
        let main = format!("p <- 'a.R'\nsource({operand}, local = c(TRUE))\n");
        assert_eq!(
            (operand, outer_paths(outer_c, &main)),
            (operand, vec![String::from("main.R"), String::from("a.R")])
        );
        let main = format!("if (k) c <- identity\nsource({operand}, local = c(TRUE))\n");
        assert_eq!((operand, ambiguities(&main)), (operand, 0));
    }
}

/// The number of ambiguity diagnostics of `main`.
fn ambiguities(main: &str) -> usize {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "")]);
    files[0]
        .semantic_index(&db)
        .diagnostics()
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic,
                SemanticDiagnostic::AmbiguousCalleeResolution { .. }
            )
        })
        .count()
}

/// R checks `echo` first, so its write changes `p` and R sources `b.R`.
/// Oak reads effect inputs at the start of the call, so it folds `c(p)`
/// to `"a.R"` without seeing that write. In the second row the probe
/// can't fold `path()`. Oak uses its single visit, so both R and Oak
/// source `set.R` then `c.R`.
///
/// In the last rows R checks `local` before it reads `p`, so it sources
/// `b.R`. Oak probes the environment before the arguments run. A block
/// may change it, so Oak resolves no path, whether `local` assigns `p`
/// directly or through `g()`.
#[test]
fn test_a_source_path_is_probed_before_the_arguments_run() {
    assert_operations(&[
        (
            "p <- 'a.R'\nsource(c(p), echo = { p <- 'b.R'; FALSE })\n",
            &[("source", "a.R")],
        ),
        (
            "path <- function() { source('set.R'); 'c.R' }\nsource(path())\n",
            &[("path", "set.R"), ("source", "c.R")],
        ),
        ("p <- 'a.R'\nsource(p, local = { p <- 'b.R'; TRUE })\n", &[]),
        (
            "p <- 'a.R'\ng <- function() source('set.R')\nsource(p, local = { g(); TRUE })\n",
            &[("g", "set.R")],
        ),
    ]);
}

/// A declared result such as `base::c()`'s reads each argument where it
/// ran. Here the local `c()` sources `reset.R`, which rebinds `c` to a
/// scalar. The outer fold must not look `c` up again afterwards, where a
/// bare call would skip the scalar and reach `base::c()`. R sources
/// `reset.R`, then `b.R`, in the first four rows. In the fifth the local
/// result is unknown, so Oak resolves no path, and R sources `b.R` or
/// `c.R`.
///
/// An identifier keeps its value where it ran too. R evaluates `p` before
/// `set()` changes it in the sixth row, and after in the seventh. The
/// last rows are pure folds that no argument can disturb.
#[test]
fn test_a_declared_fold_reads_each_argument_where_it_ran() {
    let local_c = "c <- function(x) { source('reset.R'); 'b.R' }\n";
    let unknown_c = "c <- function(x) { source('reset.R'); if (k) 'b.R' else 'c.R' }\n";
    let set = "p <- 'a.R'\nset <- function() { source('set.R'); NULL }\n";
    let reset_then = |path: &str| {
        vec![
            (String::from("c"), String::from("reset.R")),
            (String::from("source"), path.to_string()),
        ]
    };
    let set_then = |path: &str| {
        vec![
            (String::from("set"), String::from("set.R")),
            (String::from("source"), path.to_string()),
        ]
    };
    let rows = [
        (
            format!("{local_c}source(base::c(c('a.R')))\n"),
            reset_then("b.R"),
        ),
        (
            format!("{local_c}p <- base::c(c('a.R'))\nsource(p)\n"),
            reset_then("b.R"),
        ),
        (
            format!("{local_c}source(base::c((c('a.R'))))\n"),
            reset_then("b.R"),
        ),
        (
            format!("{local_c}source(base::c(base::c(c('a.R'))))\n"),
            reset_then("b.R"),
        ),
        (format!("{unknown_c}source(base::c(c('a.R')))\n"), vec![(
            String::from("c"),
            String::from("reset.R"),
        )]),
        (format!("{set}source(c(p, set()))\n"), set_then("a.R")),
        (format!("{set}source(c(set(), p))\n"), set_then("b.R")),
        (String::from("p <- c(c('a.R'))\nsource(c(p))\n"), vec![(
            String::from("source"),
            String::from("a.R"),
        )]),
        (
            String::from("p <- 'a.R'\nq <- c((p), c(NULL))\nsource(q)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        if actual != *expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// A possible attach of `mask` in an argument can change which `c()` the
/// body sees, so Oak can't compare that lookup at the outer call. As in
/// direct code, only the row without an attach in `main.R` warns, whether
/// the other rows attach at file scope, in an argument or in the body.
#[test]
fn test_an_attach_in_an_actual_rules_out_the_entry_view() {
    let c_lint: &[&str] = &["c@c('a.R')"];
    let rows: &[LintRow] = &[
        (
            OUTER_MASK,
            "path <- function(x) { force(x); c('a.R') }\nsource(path(if (k) library(mask)))\n",
            "if (k) library(mask)\nsource(c('a.R'))\n",
            &[],
        ),
        (
            OUTER_MASK,
            "path <- function(x) { force(x); c('a.R') }\nif (k) library(mask)\nsource(path(1))\n",
            "if (k) library(mask)\nsource(c('a.R'))\n",
            &[],
        ),
        (
            OUTER_MASK,
            "path <- function(x) { force(x); if (k) library(mask); c('a.R') }\nsource(path(1))\n",
            "if (k) library(mask)\nsource(c('a.R'))\n",
            &[],
        ),
        (
            OUTER_MASK,
            "path <- function(x) { force(x); c('a.R') }\nsource(path(1))\n",
            "source(c('a.R'))\n",
            c_lint,
        ),
    ];
    assert_lints_match_direct(rows);
}

/// In the direct program, both calls to `g()` in `h(g(), g())` share one
/// byte allowance with `h()`, but not a replay record. They run before
/// `h()` is active, so Oak records `set.R` at `g()`. In the wrapped
/// program, `f()` is active and opened the allowance, so `g()` and `h()`
/// share both its bytes and its record. In both programs, Oak refuses the
/// second large call and leaves the result of `h()` unknown.
///
/// A default in `g()` also causes a refusal, but `h(h(...))` isn't
/// recursion because the outer body isn't active yet. R sources `set.R`
/// twice then `a.R` in the first two programs, and `a.R` in the others.
#[test]
fn test_the_actuals_of_a_planned_entry_share_its_allowance() {
    let body = padded_body(ALLOWANCE * 9 / 16, "source('set.R'); 'c.R'");
    let helpers =
        format!("g <- function() {body}\nh <- function(x, y) {{ force(x); force(y); 'a.R' }}\n");
    let direct = format!("{helpers}source(h(g(), g()))\n");
    let wrapped = format!("{helpers}f <- function() h(g(), g())\nsource(f())\n");
    let set = |head: &str| vec![(head.to_string(), String::from("set.R"))];
    assert_eq!(operations(&direct), set("g"));
    assert_eq!(operations(&wrapped), set("f"));
    assert_operations(&[
        (
            "g <- function(y = 1) y\nh <- function(x) { force(x); 'a.R' }\nsource(h(g()))\n",
            &[],
        ),
        ("h <- function(x) x\nsource(h(h('a.R')))\n", &[(
            "source", "a.R",
        )]),
    ]);
}

/// R evaluates the sequence of a `for` loop once, so Oak can enter `g()`
/// in `for (i in g())`. A loop condition or body can run again after a
/// rebinding, so Oak doesn't enter helpers there. A function defined in
/// the loop gets its own scan, where Oak can enter helpers again.
#[test]
fn test_a_loop_admits_helpers_only_before_it_starts() {
    let one = "g <- function() source('a.R')\n";
    for (loop_code, enters) in [
        ("for (i in g()) NULL", true),
        ("for (i in { g(); 1 }) NULL", true),
        ("for (i in 1:2) g()", false),
        ("while (g()) NULL", false),
        ("while (k) local(g())", false),
        ("while (k) local({ on.exit(g()); 1 })", false),
        ("repeat { g(); break }", false),
    ] {
        let expected = |head: &str| match enters {
            true => vec![(head.to_string(), String::from("a.R"))],
            false => vec![],
        };
        let direct = operations(&format!("{one}{loop_code}\n"));
        assert_eq!((loop_code, direct), (loop_code, expected("g")));
        let nested = operations(&format!("{one}f <- function() {loop_code}\nf()\n"));
        assert_eq!((loop_code, nested), (loop_code, expected("f")));
    }

    let main = "for (i in 1:2) {\n  f <- function() {\n    h <- function(p) source(p)\n    h('a.R')\n  }\n}\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    let resolved: Vec<_> = files[0]
        .source_sites(&db)
        .iter()
        .map(|site| (usize::from(site.offset()), site.path().to_string()))
        .collect();
    assert_eq!(resolved, vec![(
        main.find("h('a.R')").unwrap(),
        String::from("a.R")
    )]);
}

/// When Oak refuses `g()` because of its default, the body of `h()` isn't
/// active yet. The refusal must still make the result of `h()` unknown at
/// every nesting depth. Refusing `g()` inside `k()` also makes the result
/// of its caller `f()` unknown. R sources `a.R` in every row. Oak resolves
/// it only when `g()` has no default or `path()` supplies the path.
#[test]
fn test_a_refusal_in_the_actuals_interrupts_in_every_context() {
    let refused = "g <- function(y = 1) y\nh <- function(x) { force(x); 'a.R' }\n";
    let accepted = "g <- function() 1\nh <- function(x) { force(x); 'a.R' }\n";
    let rows = [
        (format!("{refused}source(h(g()))\n"), &[][..]),
        (
            format!("{refused}f <- function() source(h(g()))\nf()\n"),
            &[][..],
        ),
        (
            format!("{refused}k <- function() source(h(g()))\nf <- function() k()\nf()\n"),
            &[][..],
        ),
        (format!("{refused}q <- h(g())\nsource(q)\n"), &[][..]),
        (
            format!("{refused}f <- function() {{ q <- h(g()); source(q) }}\nf()\n"),
            &[][..],
        ),
        (
            format!("{refused}k <- function() {{ g(); 1 }}\nf <- function() {{ k(); 'a.R' }}\nsource(f())\n"),
            &[][..],
        ),
        // Oak plans `path()` after refusing `g()`, so it resolves `a.R`.
        // It misses `b.R` because `f()` was already active.
        (
            format!("{refused}path <- function() 'a.R'\nf <- function() {{ g(); source(path()); 'b.R' }}\nsource(f())\n"),
            &[("f", "a.R")][..],
        ),
        (
            format!("{accepted}f <- function() source(h(g()))\nf()\n"),
            &[("f", "a.R")][..],
        ),
        (
            format!("{accepted}k <- function() {{ g(); 1 }}\nf <- function() {{ k(); 'a.R' }}\nsource(f())\n"),
            &[("source", "a.R")][..],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        if actual != expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Oak enters a helper called in a live ordinary argument, directly, under
/// braces or as an operand, even when it doesn't use the result. R sources
/// `set.R` and later `b.R` in each row up to the controls. With a valid
/// `flag`, R also sources `c.R` between them, but Oak can't place that
/// source without knowing the destination.
///
/// In the last row `source('set.R')` is itself the argument of a refused
/// helper. Oak records the source but treats its writes as delayed promise
/// writes, so it can't resolve `source(p)`.
#[test]
fn test_a_helper_in_an_unread_argument_runs() {
    let path = "p <- 'a.R'\npath <- function() { source('set.R'); 'c.R' }\n";
    let g = "p <- 'a.R'\ng <- function() source('set.R')\n";
    let one = "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\n";
    let both = |head: &str| {
        vec![
            (head.to_string(), String::from("set.R")),
            (String::from("source"), String::from("b.R")),
        ]
    };
    let rows = [
        (format!("{g}print(g())\nsource(p)\n"), both("g")),
        (format!("{g}force(g())\nsource(p)\n"), both("g")),
        (
            format!("{path}h <- function(x, y = 1) force(x)\nh(path())\nsource(p)\n"),
            both("path"),
        ),
        (
            format!("{path}source(path(), local = flag)\nsource(p)\n"),
            both("path"),
        ),
        (
            format!("{g}h <- function(x) force(x)\nh(g())\nsource(p)\n"),
            both("g"),
        ),
        (
            String::from(
                "p <- 'a.R'\nh <- function(x, y = 1) force(x)\nh(source('set.R'))\nsource(p)\n",
            ),
            vec![(String::from("source"), String::from("set.R"))],
        ),
        // Braces around the call don't change how the argument runs.
        (format!("{g}print({{ g() }})\nsource(p)\n"), both("g")),
        (format!("{g}print({{ g(); 1 }})\nsource(p)\n"), both("g")),
        (
            format!("{g}print({{ x <- g(); x }})\nsource(p)\n"),
            both("g"),
        ),
        (
            format!("{g}h <- function(x) force(x)\nh({{ g() }})\nsource(p)\n"),
            both("g"),
        ),
        (
            format!("{path}h <- function(x, y = 1) force(x)\nh({{ path() }})\nsource(p)\n"),
            both("path"),
        ),
        (
            format!("{g}h <- function(x) {{ force(x); source(p) }}\nh({{ g() }})\n"),
            vec![
                (String::from("g"), String::from("set.R")),
                (String::from("h"), String::from("b.R")),
            ],
        ),
        (
            format!("{g}h <- function(x) {{ force(x); source(p) }}\nh((g()))\n"),
            vec![
                (String::from("g"), String::from("set.R")),
                (String::from("h"), String::from("b.R")),
            ],
        ),
        // Arithmetic, unary minus and subsetting evaluate their operands
        // when R forces the argument.
        (
            format!("{one}h <- function(x) force(x)\nh(1 + g())\nsource(p)\n"),
            both("g"),
        ),
        (
            format!("{one}h <- function(x) force(x)\nh(-g())\nsource(p)\n"),
            both("g"),
        ),
        (
            format!("{one}h <- function(x) force(x)\nh(g()[1])\nsource(p)\n"),
            both("g"),
        ),
        (format!("{one}print(1 + g())\nsource(p)\n"), both("g")),
        (
            format!("{one}x <- 1\nh <- function(x) force(x)\nh(x[g()] <- 2)\nsource(p)\n"),
            vec![
                (String::from("g"), String::from("set.R")),
                (String::from("source"), String::from("b.R")),
            ],
        ),
        // R runs the right-hand side of `&&` and `||` only on one value of
        // `k`, so `source(p)` reads `"a.R"` or `"b.R"` and Oak leaves its
        // path unknown.
        (
            format!("{one}h <- function(x) force(x)\nh(k && g())\nsource(p)\n"),
            vec![(String::from("g"), String::from("set.R"))],
        ),
        (
            format!("{one}h <- function(x) force(x)\nh(k || g())\nsource(p)\n"),
            vec![(String::from("g"), String::from("set.R"))],
        ),
        // Code that doesn't run when R forces the argument: quoted, in a
        // function literal, in an unforced default or after `return()`. R
        // sources only `a.R`.
        (
            format!("{one}h <- function(x) force(x)\nh(quote(1 + g()))\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (
            format!("{one}h <- function(x) force(x)\nh(function() 1 + g())\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (
            format!("{one}h <- function(x, y = 1 + g()) force(x)\nh(1)\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (
            format!(
                "{one}h <- function(x) force(x)\nf <- function() {{ return(1); h(1 + g()) }}\nf()\nsource(p)\n"
            ),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        // With `k` true, `quote` is `identity`, so R runs `1 + g()` and
        // sources `set.R`, then `b.R`. With `k` false R sources only `a.R`.
        // Oak indexes the call as base `quote()` (see "Report a choice
        // between interpretations" in `AGENTS.md`), so it doesn't enter
        // `g()`.
        (
            format!("{one}if (k) quote <- identity\nquote(1 + g())\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        // Known gap: a hook in a block of the argument runs when the block
        // returns, so R sources `set.R`, then `b.R`. Oak scans hooks as
        // lazy code, which never enters a helper, as at top level.
        (
            format!(
                "{one}h <- function(x) force(x)\nh(local({{ on.exit(1 + g()); 1 }}))\nsource(p)\n"
            ),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        // A helper entered from a live argument starts its own body without
        // that liveness: its quoted and lazy arguments still don't run.
        (
            format!(
                "{one}h <- function(x) force(x)\nw <- function() {{ print(quote(1 + g())); h(function() 1 + g()); 1 }}\nh(w())\nsource(p)\n"
            ),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (
            format!(
                "{one}h <- function(x) force(x)\nw <- function() {{ delayedAssign('z', 1 + g()); 1 }}\nh(w())\nsource(p)\n"
            ),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        // Neither quoted nor delayed code runs at the call, with or without
        // braces. R sources only `a.R`.
        (format!("{g}print(quote({{ g() }}))\nsource(p)\n"), vec![(
            String::from("source"),
            String::from("a.R"),
        )]),
        (
            format!("{g}delayedAssign('x', {{ g() }})\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (format!("{g}delayedAssign('x', g())\nsource(p)\n"), vec![(
            String::from("source"),
            String::from("a.R"),
        )]),
        // With `k` true R runs the argument and sources `set.R`, then
        // `b.R`. Oak indexes the call as base `quote()` (see "Report a
        // choice between interpretations" in `AGENTS.md`), so it enters `g()`
        // in neither form.
        (
            format!("{g}if (k) quote <- identity\nquote({{ g() }})\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
        (
            format!("{g}if (k) quote <- identity\nquote(g())\nsource(p)\n"),
            vec![(String::from("source"), String::from("a.R"))],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = operations(main);
        if actual != *expected {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Oak enters `g()` once in `1 + g()`, just as in `` `+`(1, g()) ``.
/// For unannotated operators, this holds at top level, in an argument
/// and in the body of a helper the scan enters.
#[test]
fn test_an_operand_runs_its_helper_wherever_the_operator_stands() {
    let setup = "p <- 'a.R'\nx <- 1\ng <- function() { source('set.R'); 1 }\nh <- function(x) force(x)\nf <- function(x) { source('set.R'); x }\n";
    let rows = [
        ("1 + g()", "g"),
        ("`+`(1, g())", "g"),
        ("1:g()", "g"),
        ("1 %o% g()", "g"),
        ("-g()", "g"),
        ("!g()", "g"),
        ("-(2 * (1 + g()))", "g"),
        ("x[g()]", "g"),
        ("x[[g()]]", "g"),
        ("g()$a", "g"),
        ("x[g()] <- 2", "g"),
        ("x[[g()]] <- 2", "g"),
        ("2 -> x[g()]", "g"),
        ("x[g()] <<- 2", "g"),
        ("names(x)[g()] <- 'a'", "g"),
        // R calls `f()` to read the value that `[<-` modifies.
        ("f(x)[1] <- 2", "f"),
        ("w(f(x)) <- 2", "f"),
        ("f(x, g()) <- 2", "g"),
    ];
    let mut mismatches = Vec::new();
    for (code, head) in rows {
        for (main, head) in [
            (format!("{setup}{code}\nsource(p)\n"), head),
            (format!("{setup}h({code})\nsource(p)\n"), head),
            (
                format!("{setup}u <- function() {{ {code}; 1 }}\nu()\nsource(p)\n"),
                "u",
            ),
        ] {
            let expected = vec![
                (head.to_string(), String::from("set.R")),
                (String::from("source"), String::from("b.R")),
            ];
            let actual = operations(&main);
            if actual != expected {
                mismatches.push((main, actual));
            }
        }
    }
    assert_eq!(mismatches, Vec::new());
}

#[test]
fn test_operands_run_in_order_and_on_their_own_paths() {
    assert_operations(&[
        (
            "g <- function() { source('a.R'); 1 }\nk <- function() { source('b.R'); 1 }\ng() + k()\n",
            &[("g", "a.R"), ("k", "b.R")],
        ),
        (
            "x <- 1\ng <- function() { source('a.R'); 1 }\nk <- function() { source('b.R'); 1 }\nx[k()] <- g()\n",
            &[("g", "a.R"), ("k", "b.R")],
        ),
        (
            "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\nif (1 + g()) source(p)\n",
            &[("g", "set.R"), ("source", "b.R")],
        ),
        (
            "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\nfor (i in 1:g()) 1\nsource(p)\n",
            &[("g", "set.R"), ("source", "b.R")],
        ),
        (
            "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\nbquote(.(1 + g()))\nsource(p)\n",
            &[("g", "set.R"), ("source", "b.R")],
        ),
        (
            "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\n!g() && k\nsource(p)\n",
            &[("g", "set.R"), ("source", "b.R")],
        ),
        // If `k` is false, `&&` skips `g()` and `p` stays "a.R".
        // Otherwise `g()` sources `set.R`, which sets `p` to "b.R".
        (
            "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\nz <- 1 + (k && g())\nsource(p)\n",
            &[("g", "set.R")],
        ),
        // Oak can't resolve `source(p)` after `g()` masks `base::c()`
        // in one row or writes to `p` with `<<-` in the other.
        (
            "g <- function() { library(mask); 1 }\nz <- 1 + g()\np <- c('a.R')\nsource(p)\n",
            &[],
        ),
        (
            "p <- 'a.R'\ng <- function() { p <<- 'b.R'; 1 }\nz <- 1 + g()\nsource(p)\n",
            &[],
        ),
        // Oak can use the literal result of `w()` without knowing the sum.
        (
            "g <- function() { source('b.R'); 1 }\nw <- function() { 1 + g(); 'a.R' }\nsource(w())\n",
            &[("w", "b.R"), ("source", "a.R")],
        ),
    ]);
}

/// `f(x) <- v` calls `` `f<-`() ``, not `f()`. Oak enters neither function,
/// so it doesn't record the `source()` in `f()`. Skipping `f()` isn't a
/// refusal, so Oak can still use the literal result of `w()`.
#[test]
fn test_a_replacement_does_not_call_the_function_its_target_names() {
    let f =
        "p <- 'a.R'\nx <- 1\nh <- function(x) force(x)\nf <- function(x) { source('set.R'); x }\n";
    let rows = [
        ("f(x) <- 2\nsource(p)\n", "a.R"),
        ("h(f(x) <- 2)\nsource(p)\n", "a.R"),
        ("w <- function() { f(x) <- 2; 1 }\nw()\nsource(p)\n", "a.R"),
        ("w <- function() { f(x) <- 2; 'c.R' }\nsource(w())\n", "c.R"),
        (
            "w <- function() { h(f(x) <- 2); 'c.R' }\nsource(w())\n",
            "c.R",
        ),
    ];
    for (code, path) in rows {
        assert_eq!(
            (code, operations(&format!("{f}{code}"))),
            (code, vec![(String::from("source"), path.to_string())])
        );
    }
}

/// In `1 + (y ~ g())`, `+` needs the formula, not the result of `g()`.
/// Likewise, in `y ~ 1 + g()`, `~` captures the whole sum.
#[test]
fn test_an_operator_does_not_run_captured_or_deferred_code() {
    let setup = "p <- 'a.R'\nx <- 1\ng <- function() { source('set.R'); 1 }\nh <- function(x) force(x)\nd <- function(x = 'set.R') { source(x); 1 }\n";
    let not_run = [
        "z <- y ~ g()",
        "z <- ~g()",
        "z <- y ~ 1 + g()",
        "z <- 1 + (y ~ g())",
        "z <- 1 + ~g()",
        "x[y ~ g()]",
        "w <- function() { 1 + (y ~ g()); 1 }\nw()",
        "w <- function() { y ~ g(); 1 }\nh(w())",
        "quote(1 + g())",
        "1 + quote(g())",
        "function() 1 + g()",
        "delayedAssign('z', 1 + g())",
        // R parses `g() |> quote()` as `quote(g())`, so `g()` doesn't run.
        // It parses `2 |> d()` as `d(2)`, so `d()` doesn't use its default.
        "g() |> quote()",
        "z <- 1 + (g() |> quote())",
        "z <- 1 + (2 |> d())",
        // Forcing `quote(g())` returns the call without running `g()`.
        "h(g() |> quote())",
    ];
    for code in not_run {
        let main = format!("{setup}{code}\nsource(p)\n");
        assert_eq!(
            (code, operations(&main)),
            (code, vec![(String::from("source"), String::from("a.R"))])
        );
    }
    // Known gap (D28). Forcing the argument doesn't evaluate the formula's
    // operands in R. Oak enters `g()` and changes `p` to "b.R" when it
    // should stay "a.R".
    for code in [
        "h(y ~ g())",
        "h(~g())",
        "h(1 + (y ~ g()))",
        "z <- `+`(1, y ~ g())",
    ] {
        let main = format!("{setup}{code}\nsource(p)\n");
        assert_eq!(
            (code, operations(&main)),
            (code, vec![
                (String::from("g"), String::from("set.R")),
                (String::from("source"), String::from("b.R")),
            ])
        );
    }
}

/// R parses `x |> f(y)` as `f(x, y)`, so a helper receives the input of a
/// native pipe like any other argument.
#[test]
fn test_a_native_pipe_supplies_an_argument_of_a_helper() {
    let setup = "p <- 'a.R'\ng <- function() { source('set.R'); 1 }\n";
    type Row<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)]);
    let rows: &[Row] = &[
        ("h <- function(x) force(x)", "g() |> h()", "h(g())", &[
            ("g", "set.R"),
            ("source", "b.R"),
        ]),
        ("h <- function(x) source('set.R')", "1 |> h()", "h(1)", &[
            ("h", "set.R"),
            ("source", "b.R"),
        ]),
        (
            "h <- function(x) source(x)",
            "'set.R' |> h()",
            "h('set.R')",
            &[("h", "set.R"), ("source", "b.R")],
        ),
        (
            "h <- function(k, x) source(x)",
            "'set.R' |> h(1, x = _)",
            "h(1, x = 'set.R')",
            &[("h", "set.R"), ("source", "b.R")],
        ),
        ("h <- function(x) p <<- x", "'b.R' |> h()", "h('b.R')", &[]),
        (
            "h <- function(x) x",
            "p <- 'b.R' |> h()",
            "p <- h('b.R')",
            &[("source", "b.R")],
        ),
    ];
    for (helper, piped, ordinary, expected) in rows {
        let expected: Vec<_> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        for code in [piped, ordinary] {
            let main = format!("{setup}{helper}\n{code}\nsource(p)\n");
            assert_eq!((&main, operations(&main)), (&main, expected.clone()));
        }
    }
}

#[test]
fn test_known_gaps_in_operands() {
    let setup = "p <- 'a.R'\nx <- 1\ng <- function() { source('set.R'); 1 }\n";
    let rows: &[(&str, &[(&str, &str)])] = &[
        // R reads `x[g()]` before it assigns to it, so it runs `g()` twice.
        // Oak runs `g()` once. Both calls in R set `p` to "b.R".
        ("x[g()][1] <- 2", &[("g", "set.R"), ("source", "b.R")]),
        // The function ignores its second operand, so R sources only `a.R`.
        // Oak treats every function without annotation as strict.
        ("`%first%` <- function(a, b) a\n1 %first% g()", &[
            ("g", "set.R"),
            ("source", "b.R"),
        ]),
        // R runs `g()` before testing `k`, so it sources `set.R`, then `b.R`
        // whether `k` is true or false. With infix `+`, the possible return
        // makes Oak consider a path that skips the whole sum. With `` `+`() ``,
        // that path skips only the second argument, so `g()` still runs.
        (
            "w <- function() { g() + (if (k) return(1) else 2); 1 }\nw()",
            &[("w", "set.R")],
        ),
        (
            "w <- function() { `+`(g(), if (k) return(1) else 2); 1 }\nw()",
            &[("w", "set.R"), ("source", "b.R")],
        ),
        // R sources `c.R`, then `a.R`. Oak counts skipping `g()` in the
        // formula as a refusal, so it can't resolve `source(w())`.
        ("w <- function() { y ~ g(); 'c.R' }\nsource(w())", &[(
            "source", "a.R",
        )]),
        // R sources `set.R`, then `b.R`. Inside an argument or operand,
        // Oak doesn't enter `g()` in a `local()` block or a `bquote()` hole.
        ("1 + local({ g() })", &[("source", "a.R")]),
        ("force(local({ g() }))", &[("source", "a.R")]),
        ("force(bquote(.(1 + g())))", &[("source", "a.R")]),
        // Both `local()` and `identity()` run the block, so R sources
        // `set.R`, then `b.R`. When Oak can't tell which function runs
        // the block, it skips `g()` both alone and in the sum.
        ("if (k) local <- identity\nlocal({ g() })", &[(
            "source", "a.R",
        )]),
        ("if (k) local <- identity\nlocal({ 1 + g() })", &[(
            "source", "a.R",
        )]),
        // R checks the condition once, so it sources `set.R`, then `b.R`.
        // Oak treats `while` conditions as unordered even when `break`
        // rules out a second iteration, so it doesn't enter `g()`.
        ("while (1 + g()) break", &[("source", "a.R")]),
    ];
    for (code, expected) in rows {
        let expected: Vec<_> = expected
            .iter()
            .map(|(head, path)| (head.to_string(), path.to_string()))
            .collect();
        let main = format!("{setup}{code}\nsource(p)\n");
        assert_eq!((*code, operations(&main)), (*code, expected));
    }
}

/// Oak can call a function through a formal only while its defining frame
/// is reachable. Suspending that frame prevents entry and leaves the
/// result unknown. An unknown actual masks an outer value, but bare call
/// lookup skips a known non-function. R sources `a.R` in every row except
/// the fourth, where forcing the unbound `u` raises an error.
#[test]
fn test_a_formal_alias_follows_the_function_it_holds() {
    assert_operations(&[
        (
            "f <- function() source('a.R')\nh <- function(x) x()\nh(f)\n",
            &[("h", "a.R")],
        ),
        (
            "h <- function(x) x()\nk <- function() { f <- function() source('a.R'); h(f) }\nk()\n",
            &[],
        ),
        (
            "h <- function(x) x()\nk <- function() { f <- function() 'a.R'; h(f) }\nsource(k())\n",
            &[],
        ),
        ("p <- 'a.R'\nh <- function(p) source(p)\nh(u)\n", &[]),
        (
            "g <- function() source('a.R')\nh <- function(g) g()\nh(1)\n",
            &[("h", "a.R")],
        ),
    ]);
}

// == The file's expansion allowance ==

/// Each exported name adds one unit to the cost of sourcing a file.
/// `a.R` exports two names, `wide.R` five and each file in `helpers/` one.
const EXPANSION_FILES: &[(&str, &str)] = &[
    ("w/a.R", "x <- 1\ny <- 2\n"),
    ("w/wide.R", "v1 <- 1\nv2 <- 2\nv3 <- 3\nv4 <- 4\nv5 <- 5\n"),
    ("w/helpers/g.R", "g1 <- 1\n"),
    ("w/helpers/h.R", "h1 <- 1\n"),
    ("w/b.R", ""),
    ("w/attach.R", "library(mask)\n"),
    ("w/empty.R", ""),
    ("w/inner.R", ""),
    ("w/outer.R", ""),
    ("w/next.R", ""),
    ("w/tail.R", ""),
];

/// Return `(call head, path)` pairs in load-time rank order and the
/// definitions visible to the read at the start of the last line. The
/// call head identifies which call owns a nested `source()` operation.
fn expansion_answers(main: &str, allowance: Option<u32>) -> (Vec<(String, String)>, Vec<String>) {
    let _allowance = allowance.map(limit_expansion_allowance);
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(c)",
        Some("c <- function(...) 'b.R'"),
        "",
    )]);
    let mut sources = vec![("w/main.R", main)];
    sources.extend_from_slice(EXPANSION_FILES);
    let files = scripts(&mut db, &sources);
    let mut operations: Vec<_> = files[0]
        .source_sites(&db)
        .iter()
        .filter_map(|site| {
            let rank = site.operation()?.rank;
            let start = usize::from(site.offset());
            let head = main[start..].split('(').next().unwrap();
            Some((rank, head.to_string(), site.path().to_string()))
        })
        .collect();
    operations.sort_by_key(|(rank, ..)| *rank);
    let operations = operations
        .into_iter()
        .map(|(_, head, path)| (head, path))
        .collect();
    let last_line = main.trim_end().rfind('\n').map_or(0, |at| at + 1);
    let read = files[0]
        .resolve_at(&db, TextSize::from(last_line as u32))
        .into_iter()
        .map(|definition| definition_line(&db, definition))
        .collect();
    (operations, read)
}

type ExpansionAnswer = (
    &'static [(&'static str, &'static str)],
    &'static [&'static str],
);

/// Each program has one expected answer per allowance. `None` selects
/// the default allowance.
type ExpansionRow<'a> = (&'a str, &'a [(Option<u32>, ExpansionAnswer)]);

fn assert_expansion_answers(rows: &[ExpansionRow<'_>]) {
    let mut mismatches = Vec::new();
    for &(main, runs) in rows {
        for &(allowance, (operations, read)) in runs {
            let actual = expansion_answers(main, allowance);
            let expected = (
                operations
                    .iter()
                    .map(|(head, path)| (head.to_string(), path.to_string()))
                    .collect::<Vec<_>>(),
                read.iter().map(|line| line.to_string()).collect::<Vec<_>>(),
            );
            if actual != expected {
                mismatches.push((main, allowance, actual));
            }
        }
    }
    assert_eq!(mismatches, Vec::new());
}

const X_FROM_A: &[&str] = &["a.R: x <- 1"];

/// Each `load_one()` costs four units for one operation, one target and
/// two exports. Starting with 13 units leaves just one for the fourth
/// `load_one()`. That call can still start even though its `source()`
/// costs four. Starting with 12 leaves nothing for the fourth call.
#[test]
fn test_the_expansion_allowance_refuses_new_entries_once_spent() {
    const PAIR: &str = "load_one <- function() if (k) source('a.R')\npair <- function() { load_one(); load_one() }\npair()\npair()\nx\n";
    let pairs: [&[(&str, &str)]; 5] = [
        &[],
        &[("pair", "a.R")],
        &[("pair", "a.R"), ("pair", "a.R")],
        &[("pair", "a.R"), ("pair", "a.R"), ("pair", "a.R")],
        &[
            ("pair", "a.R"),
            ("pair", "a.R"),
            ("pair", "a.R"),
            ("pair", "a.R"),
        ],
    ];
    assert_expansion_answers(&[(PAIR, &[
        (None, (pairs[4], X_FROM_A)),
        (Some(13), (pairs[4], X_FROM_A)),
        (Some(12), (pairs[3], X_FROM_A)),
        (Some(5), (pairs[2], X_FROM_A)),
        (Some(4), (pairs[1], X_FROM_A)),
        (Some(1), (pairs[1], X_FROM_A)),
        (Some(0), (pairs[0], &[])),
    ])]);
}

/// `wide.R` uses all seven units, but `inner()` and `outer()` have already
/// started. They still source `inner.R` and `outer.R` at two units each,
/// so it takes 12 units to leave one for `later()`. The direct call to
/// `source('tail.R')` needs no allowance.
#[test]
fn test_active_bodies_finish_after_the_allowance_is_spent() {
    const NESTED: &str = "inner <- function() { source('wide.R'); source('inner.R') }\nouter <- function() { inner(); source('outer.R') }\nlater <- function() source('next.R')\nouter()\nlater()\nsource('tail.R')\nv1\n";
    let v1: &[&str] = &["wide.R: v1 <- 1"];
    let all: &[(&str, &str)] = &[
        ("outer", "wide.R"),
        ("outer", "inner.R"),
        ("outer", "outer.R"),
        ("later", "next.R"),
        ("source", "tail.R"),
    ];
    let refused: &[(&str, &str)] = &[
        ("outer", "wide.R"),
        ("outer", "inner.R"),
        ("outer", "outer.R"),
        ("source", "tail.R"),
    ];
    assert_expansion_answers(&[(NESTED, &[
        (None, (all, v1)),
        (Some(7), (refused, v1)),
        (Some(11), (refused, v1)),
        (Some(12), (all, v1)),
    ])]);
}

/// With four units, `inner()` imports `x` but leaves nothing for `outer()`.
/// Its import survives even though Oak can't determine the path returned
/// by `outer()`. Inside `wrap()`, the refusal also makes the result of
/// `wrap()` unknown. A fifth unit lets `outer()` start in both cases.
#[test]
fn test_an_argument_can_spend_the_allowance_before_its_call_enters() {
    const DIRECT: &str = "inner <- function() source('a.R')\nouter <- function(x) { force(x); source('outer.R'); 'b.R' }\nsource(outer(inner()))\nx\n";
    const NESTED: &str = "inner <- function() source('a.R')\nouter <- function(x) { force(x); source('outer.R'); 'b.R' }\nwrap <- function() { source(outer(inner())); 'tail.R' }\nsource(wrap())\nx\n";
    let direct: &[(&str, &str)] = &[("inner", "a.R"), ("outer", "outer.R"), ("source", "b.R")];
    let nested: &[(&str, &str)] = &[
        ("wrap", "a.R"),
        ("wrap", "outer.R"),
        ("wrap", "b.R"),
        ("source", "tail.R"),
    ];
    assert_expansion_answers(&[
        (DIRECT, &[
            (None, (direct, X_FROM_A)),
            (Some(4), (&[("inner", "a.R")], X_FROM_A)),
            (Some(5), (direct, X_FROM_A)),
        ]),
        (NESTED, &[
            (None, (nested, X_FROM_A)),
            (Some(4), (&[("wrap", "a.R")], X_FROM_A)),
            (Some(5), (nested, X_FROM_A)),
        ]),
    ]);
}

/// Skipping `outer()` doesn't undo the `library(mask)` in its argument.
/// With `mask` attached, Oak can't determine the result of `c('tail.R')`.
/// Without it, `base::c()` supplies the path `tail.R`.
///
/// The file scan records `<<-` even if Oak skips `g()`. Either way, the
/// possible write to `x` rules out using `'b.R'` as an exact path.
#[test]
fn test_a_refused_entry_keeps_earlier_effects_and_known_writes() {
    const ATTACH: &str = "inner <- function() { library(mask); source('a.R') }\nouter <- function(x) { force(x); source('outer.R') }\nouter(inner())\nsource(c('tail.R'))\nx\n";
    const NO_ATTACH: &str = "inner <- function() source('a.R')\nouter <- function(x) { force(x); source('outer.R') }\nouter(inner())\nsource(c('tail.R'))\nx\n";
    const SUPER: &str = "x <- 'b.R'\nh <- function() source('empty.R')\ng <- function() x <<- 'a.R'\nh()\ng()\nsource(x)\nx\n";
    let both_x: &[&str] = &["main.R: x <- 'b.R'", "main.R: g <- function() x <<- 'a.R'"];
    assert_expansion_answers(&[
        (ATTACH, &[
            (None, (&[("inner", "a.R"), ("outer", "outer.R")], X_FROM_A)),
            (Some(4), (&[("inner", "a.R")], X_FROM_A)),
        ]),
        (NO_ATTACH, &[
            (
                None,
                (
                    &[("inner", "a.R"), ("outer", "outer.R"), ("source", "tail.R")],
                    X_FROM_A,
                ),
            ),
            (
                Some(4),
                (&[("inner", "a.R"), ("source", "tail.R")], X_FROM_A),
            ),
        ]),
        (SUPER, &[
            (None, (&[("h", "empty.R")], both_x)),
            (Some(2), (&[("h", "empty.R")], both_x)),
        ]),
    ]);
}

/// Nothing refunds the allowance. In each row the first outer call spends
/// all 4 units and the next entry is refused: a second outer call, the other arm of a
/// branch after the scan restores the state before it, an outer call
/// after an early return, and an outer call after a loop that sourced
/// `a.R` in a body. The loop body is scanned once, so it charges once.
/// One more unit admits the next entry in each row: `b.R` costs 2, so
/// in the branch row the final `g()` is still refused.
#[test]
fn test_the_expansion_allowance_is_never_refunded() {
    const HELPERS: &str = "h <- function() source('a.R')\ng <- function() source('b.R')\n";
    let outer = format!("{HELPERS}h()\ng()\nx\n");
    let branch = format!("{HELPERS}if (k) h() else g()\ng()\nx\n");
    let early = format!(
        "{HELPERS}f <- function() {{ if (k) {{ h(); return(NULL) }}; NULL }}\nf()\ng()\nx\n"
    );
    let looped =
        format!("{HELPERS}f <- function() {{ for (i in 1:2) source('a.R'); NULL }}\nf()\ng()\nx\n");
    assert_expansion_answers(&[
        (&outer, &[
            (None, (&[("h", "a.R"), ("g", "b.R")], X_FROM_A)),
            (Some(4), (&[("h", "a.R")], X_FROM_A)),
            (Some(5), (&[("h", "a.R"), ("g", "b.R")], X_FROM_A)),
        ]),
        (&branch, &[
            (
                None,
                (&[("h", "a.R"), ("g", "b.R"), ("g", "b.R")], X_FROM_A),
            ),
            (Some(4), (&[("h", "a.R")], X_FROM_A)),
            (Some(5), (&[("h", "a.R"), ("g", "b.R")], X_FROM_A)),
        ]),
        (&early, &[
            (None, (&[("f", "a.R"), ("g", "b.R")], X_FROM_A)),
            (Some(4), (&[("f", "a.R")], X_FROM_A)),
            (Some(5), (&[("f", "a.R"), ("g", "b.R")], X_FROM_A)),
        ]),
        (&looped, &[
            (None, (&[("f", "a.R"), ("g", "b.R")], X_FROM_A)),
            (Some(4), (&[("f", "a.R")], X_FROM_A)),
            (Some(5), (&[("f", "a.R"), ("g", "b.R")], X_FROM_A)),
        ]),
    ]);
}

/// Each row tests the cost of the first call by leaving zero or one unit
/// for `h()`. Oak charges one unit per group, one per target and one per
/// export. An empty file and a missing file each cost two units.
///
/// With `local = TRUE`, `missing.R` and `attach.R` each cost two units.
/// The walk replays nothing for the missing file and only the package
/// attach for `attach.R`. The two exports of `a.R` bring its cost to
/// four units even though the walk replays neither import.
///
/// Both `targets::tar_source()` calls have two targets, but repeating
/// `a.R` counts four exports instead of the directory's two.
#[test]
fn test_each_generated_group_charges_its_width() {
    const B: (&str, &str) = ("h", "b.R");
    assert_expansion_answers(&[
        (
            "e <- function() source('empty.R')\nh <- function() source('b.R')\ne()\nh()\nx\n",
            &[
                (None, (&[("e", "empty.R"), B], &[])),
                (Some(2), (&[("e", "empty.R")], &[])),
                (Some(3), (&[("e", "empty.R"), B], &[])),
            ],
        ),
        (
            "u <- function() source('missing.R')\nh <- function() source('b.R')\nu()\nh()\nx\n",
            &[
                (None, (&[("u", "missing.R"), B], &[])),
                (Some(2), (&[("u", "missing.R")], &[])),
                (Some(3), (&[("u", "missing.R"), B], &[])),
            ],
        ),
        (
            "l <- function() source('a.R', local = TRUE)\nh <- function() source('b.R')\nl()\nh()\nx\n",
            &[
                (None, (&[B], &[])),
                (Some(4), (&[], &[])),
                (Some(5), (&[B], &[])),
            ],
        ),
        (
            "l <- function() source('missing.R', local = TRUE)\nh <- function() source('b.R')\nl()\nh()\nx\n",
            &[
                (None, (&[B], &[])),
                (Some(2), (&[], &[])),
                (Some(3), (&[B], &[])),
            ],
        ),
        (
            "l <- function() source('attach.R', local = TRUE)\nh <- function() source('b.R')\nl()\nh()\nx\n",
            &[
                (None, (&[B], &[])),
                (Some(2), (&[], &[])),
                (Some(3), (&[B], &[])),
            ],
        ),
        (
            "t <- function() targets::tar_source(c('a.R', 'a.R'))\nh <- function() source('b.R')\nt()\nh()\nx\n",
            &[
                (None, (&[("t", "a.R"), ("t", "a.R"), B], X_FROM_A)),
                (Some(7), (&[("t", "a.R"), ("t", "a.R")], X_FROM_A)),
                (Some(8), (&[("t", "a.R"), ("t", "a.R"), B], X_FROM_A)),
            ],
        ),
        (
            "t <- function() targets::tar_source('helpers')\nh <- function() source('b.R')\nt()\nh()\ng1\n",
            &[
                (
                    None,
                    (&[("t", "helpers"), ("t", "helpers"), B], &["g.R: g1 <- 1"]),
                ),
                (
                    Some(5),
                    (&[("t", "helpers"), ("t", "helpers")], &["g.R: g1 <- 1"]),
                ),
                (
                    Some(6),
                    (&[("t", "helpers"), ("t", "helpers"), B], &["g.R: g1 <- 1"]),
                ),
            ],
        ),
    ]);
}

/// Here `a.R` exports only `x`, so each `h()` costs three units. Seven
/// units let all three calls start and give the same bindings at each rank
/// as direct `source()` calls. Six units leave only two ranks. Direct
/// calls keep all three ranks even with no allowance.
#[test]
fn test_wrapped_sources_match_direct_sources_within_the_allowance() {
    let direct =
        "x <- 1\nif (flag) source('a.R')\nif (flag) source('a.R')\nif (flag) source('a.R')\nz <- x\n";
    let wrapped = "x <- 1\nh <- function() if (flag) source('a.R')\nh()\nh()\nh()\nz <- x\n";
    let three = expected_answers(
        &[("a.R", &[ONE]), ("a.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
        &[ONE, TWO],
    );
    let two = expected_answers(&[("a.R", &[ONE]), ("a.R", &[ONE, TWO])], &[ONE, TWO]);
    let none = expected_answers(&[], &[ONE]);
    let runs = [
        (direct, None, three.clone()),
        (direct, Some(0), three.clone()),
        (wrapped, None, three.clone()),
        (wrapped, Some(7), three),
        (wrapped, Some(6), two),
        (wrapped, Some(0), none),
    ];
    for (main, allowance, expected) in runs {
        let _allowance = allowance.map(limit_expansion_allowance);
        assert_eq!(
            (main, allowance, loop_answers(main)),
            (main, allowance, expected)
        );
    }
}

// == The workspace's analysis limit ==

/// Show the refused call as source text rather than a byte range.
fn analysis_limit(db: &TestDb) -> Option<(String, String, ResourceLimit)> {
    let limit = workspace_analysis_limit(db)?;
    let AnalysisLimitReason::Denied(denial) = limit.reason else {
        panic!("Expected a denial, got {:?}", limit.reason)
    };
    let name = limit.file.path(db).file_name().unwrap_or_default();
    let call = &limit.file.source_text(db)[denial.call];
    Some((name.to_string(), call.to_string(), denial.limit))
}

fn expansion_limit(file: &str, call: &str) -> Option<(String, String, ResourceLimit)> {
    Some((file.to_string(), call.to_string(), ResourceLimit::Expansion))
}

/// Adding a second export to `a.R` raises the cost of `boot('a.R')` from
/// three to four units, leaving none for `boot('config.R')`. Changing
/// only the value of `x` rebuilds both indexes but leaves both files'
/// reasons unchanged, so Salsa can reuse [`workspace_analysis_limit()`].
#[test]
fn test_the_analysis_limit_follows_a_sourced_files_exports() {
    let _allowance = limit_expansion_allowance(4);
    let mut db = TestDb::new();
    let main = "boot <- function(f) source(f)\nboot('a.R')\nboot('config.R')\n";
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/a.R", "x <- 1\n"),
        ("w/config.R", "p <- 1\n"),
    ]);
    let a = files[1];
    assert_eq!(analysis_limit(&db), None);

    a.set_source_text_override(&mut db)
        .to(Some("x <- 1\ny <- 2\n".to_string()));
    assert_eq!(
        analysis_limit(&db),
        expansion_limit("main.R", "boot('config.R')")
    );

    assert_eq!(db.executions_of("workspace_analysis_limit"), 2);
    let index_builds = db.executions_of("File::semantic_index");
    a.set_source_text_override(&mut db)
        .to(Some("x <- 3\ny <- 2\n".to_string()));
    assert_eq!(
        analysis_limit(&db),
        expansion_limit("main.R", "boot('config.R')")
    );
    assert_eq!(db.executions_of("File::semantic_index"), index_builds + 2);
    assert_eq!(db.executions_of("workspace_analysis_limit"), 2);

    a.set_source_text_override(&mut db)
        .to(Some("x <- 1\n".to_string()));
    assert_eq!(analysis_limit(&db), None);
}

/// The workspace limit includes files listed by a root and open buffers
/// outside all roots. Removing either kind of file clears its limit.
#[test]
fn test_the_analysis_limit_follows_workspace_membership() {
    let _allowance = limit_expansion_allowance(3);
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", "y <- 1\n"), ("w/a.R", "x <- 1\n")]);
    assert_eq!(analysis_limit(&db), None);

    let denied = "h <- function(n) source('a.R')\nh(1)\nh(2)\n";
    let deny = File::new(
        &db,
        file_path("w/deny.R"),
        FileRevision::zero(),
        Some(denied.to_string()),
        None,
    );
    let root = db.workspace_roots().roots(&db)[0];
    let mut members = files.clone();
    members.push(deny);
    root.set_scripts(&mut db).to(members);
    assert_eq!(analysis_limit(&db), expansion_limit("deny.R", "h(2)"));

    root.set_scripts(&mut db).to(files);
    assert_eq!(analysis_limit(&db), None);

    // Outside the root, `a.R` doesn't resolve. Each call costs only two
    // units, so `h(2)` can start and `h(3)` is the first refusal.
    let scratch = File::new(
        &db,
        file_path("scratch/deny.R"),
        FileRevision::zero(),
        Some(format!("{denied}h(3)\n")),
        None,
    );
    db.orphan_root()
        .set_files(&mut db)
        .to(HashSet::from([scratch]));
    assert_eq!(analysis_limit(&db), expansion_limit("deny.R", "h(3)"));

    db.orphan_root().set_files(&mut db).to(HashSet::new());
    assert_eq!(analysis_limit(&db), None);
}
