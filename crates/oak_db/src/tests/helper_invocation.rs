//! A known helper's global `source()` calls appear at the helper call as
//! well as in its body. Only the sites at a load-time helper call get
//! operation ranks. A private `source()` imports into the helper's frame
//! without adding a source operation at the caller.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::semantic_index::UseKind;
use salsa::Setter;

use crate::analysis_limit::deferred_reload_groups;
use crate::connected_deferred_reload;
use crate::file_diagnostics::inherited_shadow_diagnostics;
use crate::file_source_site::private_callers_by_target;
use crate::test_path::file_path;
use crate::testing::install_library;
use crate::testing::install_packages;
use crate::tests::resolver::add_stub;
use crate::tests::source_call_view::definition_line;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::workspace_analysis_limit;
use crate::AnalysisLimitReason;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::Name;

pub(super) fn scripts(db: &mut TestDb, sources: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(&*db, "w");
    let files: Vec<File> = sources
        .iter()
        .map(|(path, text)| {
            File::new(
                &*db,
                file_path(path),
                FileRevision::zero(),
                Some(text.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// Each `source()` site of `main` as the text at its offset up to the next
/// `(`, and whether it is a load-time operation. Load-time operations take
/// ranks in this order.
fn sites(main: &str) -> Vec<(String, bool)> {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    files[0]
        .source_sites(&db)
        .iter()
        .map(|site| {
            assert_eq!(site.path(), "a.R");
            let start = usize::from(site.offset());
            let head = main[start..].split('(').next().unwrap();
            (head.to_string(), site.operation().is_some())
        })
        .collect()
}

/// The written site in the helper's body is never a load-time operation.
/// Each call at load time that enters the helper adds one.
#[test]
fn test_a_call_that_selects_one_helper_in_its_frame_sources_at_the_call() {
    let written = (String::from("source"), false);
    for (main, calls) in [
        ("f <- function() source('a.R'); g <- f; g()", vec!["g"]),
        (
            "local({ setup <- function() source('a.R'); setup() })",
            vec!["setup"],
        ),
        ("setup <- function() source('a.R'); setup(); setup()", vec![
            "setup", "setup",
        ]),
    ] {
        let expected: Vec<(String, bool)> = std::iter::once(written.clone())
            .chain(calls.into_iter().map(|call| (call.to_string(), true)))
            .collect();
        assert_eq!((main, sites(main)), (main, expected));
    }
}

/// Calling `setup()` from `local()` doesn't change its defining frame.
/// As in R, it runs under the file frame and sources `a.R`.
#[test]
fn test_a_helper_called_in_a_block_sources_at_the_call() {
    let main = "setup <- function() source('a.R'); local(setup())";
    assert_eq!(operations_at(main, "setup"), vec!["a.R"]);
    assert_eq!(sites(main), vec![
        (String::from("source"), false),
        (String::from("setup"), true),
    ]);
}

/// A call enters a helper only if its lookup selects one function literal.
/// Otherwise the call adds no operation.
#[test]
fn test_a_call_without_one_helper_in_its_frame_sources_nothing_at_the_call() {
    for main in [
        // A competing definition in the block.
        "setup <- function() source('a.R'); local({ if (k) setup <- function() NULL; setup() })",
        "local({ setup <- function() source('a.R'); if (k) setup <- function() NULL; setup() })",
        "local({ setup <- if (k) 1 else function() source('a.R'); setup() })",
        // On the scalar path, bare lookup skips the entire file frame.
        // It can't recover the helper that the scalar overwrote.
        "setup <- function() source('a.R'); if (k) setup <- 1; setup()",
        // A value read doesn't skip the scalar.
        "setup <- function() source('a.R'); if (k) setup <- 1; (setup)()",
    ] {
        assert_eq!(
            (main, sites(main)),
            (main, vec![(String::from("source"), false)])
        );
    }
}

/// Calling `f()` through the block's alias `g` doesn't change where it
/// reads `p`. As in R, `g()` sources the file frame's `a.R`, not the
/// block's `b.R`.
#[test]
fn test_an_alias_called_in_another_frame_runs_under_the_defining_frame() {
    let main = "p <- 'a.R'; f <- function() source(p); local({ p <- 'b.R'; g <- f; g() })";
    assert_eq!(operations_at(main, "g"), vec!["a.R"]);
}

/// A recursive `f()` isn't entered again, so the body's `source()` adds
/// one operation. A call to `f()` inside `g()` is entered, and its
/// operation belongs to the outer call `g()`.
#[test]
fn test_a_helper_is_entered_once_per_active_evaluation() {
    let written = (String::from("source"), false);
    assert_eq!(sites("f <- function() { source('a.R'); f() }; f()"), vec![
        written.clone(),
        (String::from("f"), true)
    ]);
    assert_eq!(
        sites("f <- function() source('a.R'); g <- function() f(); g()"),
        vec![written, (String::from("g"), true)]
    );
}

/// Each `source()` site of `main` as its path, the text at its offset up to
/// the next `(`, and whether it is a load-time operation. `set.R` sets `p`
/// to `"b.R"`, `old.R` sets it to `"a.R"`, and the installed package `mask`
/// exports a `c()` that returns `"b.R"`.
fn paths(main: &str) -> Vec<(String, String, bool)> {
    let mut db = TestDb::new();
    install_library(&mut db, &[(
        "mask",
        "export(c)",
        Some("c <- function(...) 'b.R'"),
        "",
    )]);
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/set.R", "p <- 'b.R'\n"),
        ("w/old.R", "p <- 'a.R'\n"),
        ("w/before.R", ""),
        ("w/a.R", ""),
        ("w/b.R", ""),
        ("w/c.R", ""),
    ]);
    files[0]
        .source_sites(&db)
        .iter()
        .map(|site| {
            let start = usize::from(site.offset());
            let head = main[start..].split('(').next().unwrap();
            (
                site.path().to_string(),
                head.to_string(),
                site.operation().is_some(),
            )
        })
        .collect()
}

/// Paths of load-time operations at calls with this `head` in `main`.
fn operations_at(main: &str, head: &str) -> Vec<String> {
    paths(main)
        .into_iter()
        .filter(|(_, at, operation)| at == head && *operation)
        .map(|(path, ..)| path)
        .collect()
}

/// The nested `g()` sources `set.R`, whose global import of `p` can't hide
/// the local `p` in `f()`. R sources `set.R`, then `c.R`.
#[test]
fn test_a_nested_helper_call_leaves_a_nearer_local_exact() {
    let main = "p <- 'a.R'\ng <- function() source('set.R')\nf <- function() { p <- 'c.R'; g(); source(p) }\nf()\n";
    assert_eq!(operations_at(main, "f"), vec!["set.R", "c.R"]);
}

/// In the first row, `f()` sources `old.R`, `set.R` and `b.R`. Only the
/// call resolves `source(path)` to `set.R`. The body's own scan treats
/// that file as a possible global import, so `source(p)` can no longer
/// rely on the `a.R` supplied by `old.R`. The path stays exact without a
/// call or when a local binding or later global import determines `p`.
#[test]
fn test_a_global_import_observed_at_a_call_withholds_a_stale_written_path() {
    let site = |path: &str, head: &str, operation: bool| {
        (String::from(path), String::from(head), operation)
    };
    let written = |path: &str| site(path, "source", false);
    let at_call = |path: &str| site(path, "f", true);
    let body = "f <- function() { source('old.R'); source(path); source(p) }";
    let rows = [
        (format!("path <- 'set.R'\n{body}\nf()\n"), vec![
            written("old.R"),
            at_call("old.R"),
            at_call("set.R"),
            at_call("b.R"),
        ]),
        (format!("path <- 'set.R'\n{body}\nf()\nf()\n"), vec![
            written("old.R"),
            at_call("old.R"),
            at_call("set.R"),
            at_call("b.R"),
            at_call("old.R"),
            at_call("set.R"),
            at_call("b.R"),
        ]),
        (format!("path <- 'set.R'\n{body}\n"), vec![
            written("old.R"),
            written("a.R"),
        ]),
        (
            String::from(
                "path <- 'set.R'\nf <- function() { p <- 'c.R'; source('old.R'); source(path); source(p) }\nf()\n",
            ),
            vec![
                written("old.R"),
                written("c.R"),
                at_call("old.R"),
                at_call("set.R"),
                at_call("c.R"),
            ],
        ),
        (
            String::from(
                "path <- 'set.R'\nf <- function() { source(path); source('old.R'); source(p) }\nf()\n",
            ),
            vec![
                written("old.R"),
                written("a.R"),
                at_call("set.R"),
                at_call("old.R"),
                at_call("a.R"),
            ],
        ),
        // The call in `run`'s body evaluates `f`, whose `path` is `run`'s.
        // Its sites at `f()` are written sites of `run`'s body.
        (
            String::from(
                "run <- function() { path <- 'set.R'; f <- function() { source('old.R'); source(path); source(p) }; f() }\n",
            ),
            vec![
                written("old.R"),
                site("old.R", "f", false),
                site("set.R", "f", false),
                site("b.R", "f", false),
            ],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in rows {
        let actual = paths(&main);
        if actual != expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// R runs `g()` after any earlier effects in `f()`. It sources `set.R`,
/// which sets `p` to `"b.R"`, so `source(p)` reads the new path. Oak
/// enters `g()` under its defining frame, whether that's the file frame
/// or the frame of `f()`.
#[test]
fn test_a_nested_helper_call_applies_its_effects_at_the_outer_call() {
    for (main, expected) in [
        (
            "p <- 'a.R'\ng <- function() source('set.R')\nf <- function() { g(); source(p) }\nf()\n",
            vec!["set.R", "b.R"],
        ),
        (
            "p <- 'a.R'\ng <- function() source('set.R')\nf <- function() { source('before.R'); g(); source(p) }\nf()\n",
            vec!["before.R", "set.R", "b.R"],
        ),
        // `g` is defined in the body of `f`, so the evaluation at `f()`
        // enters it under the frame of `f()`.
        (
            "p <- 'a.R'\nf <- function() { g <- function() source('set.R'); g(); source(p) }\nf()\n",
            vec!["set.R", "b.R"],
        ),
    ] {
        let actual = operations_at(main, "f");
        assert_eq!((main, actual.iter().map(String::as_str).collect()), (main, expected));
    }
}

/// When `debug` is false, `source('set.R')` sets `p` to `b.R`. Otherwise
/// `p` stays `a.R`. So `source(p)` reads `a.R` or `b.R` and has no exact
/// path.
#[test]
fn test_a_disputed_source_call_withholds_the_path_it_may_change() {
    let main = "p <- 'a.R'\nif (debug) source <- function(...) NULL\nsource('set.R')\nsource(p)\n";
    assert_eq!(paths(main), vec![(
        String::from("set.R"),
        String::from("source"),
        true
    )]);
}

/// The same dispute through a helper: when `debug` is false, `setup()`
/// sources `set.R`, so `source(p)` reads `a.R` or `b.R` and should have no
/// exact path. The disputed `setup()` enters neither literal, so Oak loses
/// the helper's effects and keeps `a.R` exact.
#[test]
#[ignore = "known gap: a call that may select one of several helpers enters none, and a path its helper may change stays exact"]
fn test_a_disputed_helper_call_withholds_the_path_it_may_change() {
    let main = "p <- 'a.R'\nsetup <- function() source('set.R')\nif (debug) setup <- function() NULL\nsetup()\nsource(p)\n";
    assert_eq!(operations_at(main, "source"), Vec::<String>::new());
}

/// Each iteration calls `f()`, which sources `set.R` and changes `p` to
/// `b.R`. The `while` loop can also run zero times, leaving `a.R`. Oak
/// scans loop bodies in unordered mode and skips `f()`, so it treats
/// `a.R` as exact in both rows. As with a direct `source()` in the loop,
/// it should at least withhold that path.
#[test]
#[ignore = "known gap: a helper called in a loop isn't entered, and the path it may change stays exact"]
fn test_a_helper_called_in_a_loop_withholds_a_stale_path() {
    for main in [
        "p <- 'a.R'\nf <- function() source('set.R')\nfor (i in 1:2) f()\nsource(p)\n",
        "p <- 'a.R'\nf <- function() source('set.R')\nwhile (k) f()\nsource(p)\n",
    ] {
        assert_eq!(
            (
                main,
                operations_at(main, "source").contains(&String::from("a.R"))
            ),
            (main, false)
        );
    }
}

/// In R the exit hook attaches `mask` before the final `source()`, so
/// `c()` returns `"b.R"`. Oak scans the hook at the end of the helper or
/// `local()` block but doesn't carry the attach past the call. It trusts
/// `base::c()` and resolves `a.R` instead of at least withholding the path
/// as it does for an eager `library(mask)`.
#[test]
#[ignore = "known gap: an attach in a helper's exit hook doesn't reach the code after the call"]
fn test_an_attach_in_a_helper_exit_hook_reaches_the_code_after_the_call() {
    for main in [
        "f <- function() {\n  on.exit(library(mask))\n  return(NULL)\n}\nf()\nsource(c('a.R'))\n",
        "local({\n  on.exit(library(mask))\n  NULL\n})\nsource(c('a.R'))\n",
    ] {
        assert_eq!(
            (
                main,
                operations_at(main, "source").contains(&String::from("a.R"))
            ),
            (main, false)
        );
    }
}

/// A helper that sources the file that calls it closes the same cycle as a
/// direct `source()` of that file, whether its path is a literal or a
/// variable in the file frame. Both forms produce one rebuild finding.
#[test]
fn test_a_helper_that_sources_its_caller_closes_a_cycle() {
    for main in [
        "source('main.R')",
        "f <- function() source('main.R'); f()",
        "p <- 'main.R'; f <- function() source(p); f()",
    ] {
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[("w/main.R", main)]);
        let findings: Vec<&str> = files[0]
            .diagnostics(&db)
            .iter()
            .map(crate::tests::finding_kind)
            .collect();
        assert_eq!(
            (main, files[0].source_sites(&db).len(), findings),
            (main, 0, vec!["RebuiltWithoutImports"])
        );
    }
}

/// Compare one file's index with the workspace limit. `reload` is the text
/// of the deferred self-reload the index marks. Each site pairs the path
/// passed to `source()` with the target file name, if resolved.
#[derive(Debug, PartialEq)]
struct SelfSource {
    rebuilt: bool,
    limit: Option<(String, AnalysisLimitReason)>,
    reload: Option<String>,
    sites: Vec<(String, Option<String>)>,
}

fn self_source(db: &TestDb, file: File) -> SelfSource {
    let name = |file: File| file.path(db).file_name().unwrap_or_default().to_string();
    let index = file.semantic_index(db);
    SelfSource {
        rebuilt: index.rebuilt_without_imports(),
        limit: workspace_analysis_limit(db).map(|limit| (name(limit.file), limit.reason)),
        reload: index
            .deferred_self_reload()
            .map(|call| range_text(db, file, call)),
        sites: file
            .source_sites(db)
            .iter()
            .map(|site| (site.path().to_string(), site.target().map(name)))
            .collect(),
    }
}

fn range_text(db: &TestDb, file: File, range: TextRange) -> String {
    file.source_text(db)[usize::from(range.start())..usize::from(range.end())].to_string()
}

fn rebuilt_main() -> Option<(String, AnalysisLimitReason)> {
    Some((
        String::from("main.R"),
        AnalysisLimitReason::RebuiltWithoutImports,
    ))
}

/// At the definition of `f()`, Oak records the path without following
/// it. Only the load-time call to `f()` closes the cycle. Removing the
/// call clears the workspace limit and restores the reload marker.
#[test]
fn test_a_body_that_sources_its_own_file_is_unresolved_until_called() {
    let inert = "f <- function() source('main.R')\n";
    let unresolved = SelfSource {
        rebuilt: false,
        limit: None,
        reload: Some(String::from("source('main.R')")),
        sites: vec![(String::from("main.R"), None)],
    };
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", inert)]);
    assert_eq!(self_source(&db, files[0]), unresolved);

    files[0]
        .set_source_text_override(&mut db)
        .to(Some(format!("{inert}f()\n")));
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: true,
        limit: rebuilt_main(),
        reload: None,
        sites: vec![],
    });

    files[0]
        .set_source_text_override(&mut db)
        .to(Some(inert.to_string()));
    assert_eq!(self_source(&db, files[0]), unresolved);
}

/// Oak follows the call back to `main.R` even in a conditional branch,
/// an eager `local()` block or a helper it evaluates at load time.
#[test]
fn test_a_load_time_self_source_rebuilds_without_imports() {
    for main in [
        "source('main.R')",
        "local(source('main.R'))",
        "local({ x <- 1; source('main.R', local = TRUE) })",
        "if (k) source('main.R')",
        "f <- function() source('main.R')\nf()",
        "f <- function() source('main.R')\nlocal({ f() })",
        "local({ f <- function() source('main.R'); f() })",
        "f <- function() local({ source('main.R') })\nf()",
        "f <- function(x) x\nf(source('main.R'))",
        "f <- function(p) source(p)\nf('main.R')",
        "g <- function() { f <- function() source('main.R'); f() }\ng()",
        "g <- function() local({ f <- function() source('main.R'); f() })\ng()",
    ] {
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[("w/main.R", main)]);
        let rebuilt = SelfSource {
            rebuilt: true,
            limit: rebuilt_main(),
            reload: None,
            sites: vec![],
        };
        assert_eq!((main, self_source(&db, files[0])), (main, rebuilt));
    }
}

/// `SourceContext::Deferred` describes the scan, not when R runs the call.
/// Starting with the first `on.exit()` example, R reloads `main.R` during
/// the initial load, but Oak skips the reload rather than reporting a cycle.
#[test]
fn test_a_deferred_self_source_marks_the_reload_without_a_limit() {
    let mut mismatches = Vec::new();
    for main in [
        "f <- function() source('main.R')",
        "g <- function() { f <- function() source('main.R'); f() }",
        "f <- function() source('main.R')\ng <- function() f()",
        "f <- function() source('main.R')\ng <- function() local({ f() })",
        "local({ setHook('x', function(...) source('main.R')) })",
        "f <- function() setHook('x', function(...) source('main.R'))\nf()",
        "local({ on.exit(source('main.R')) })",
        "f <- function() on.exit(source('main.R'))\nf()",
        "f <- function() source('main.R')\ng <- function(a = f()) a\ng()",
        "lapply(1L, function(i) source('main.R'))",
        "f <- function() source('main.R')\nlapply(1L, function(i) f())",
        "f <- function() source('main.R')\ntryCatch(stop(), error = function(e) f())",
        "(function() source('main.R'))()",
        "f <- function() source('main.R')\n(function() f())()",
        "f <- function(...) source('main.R')\nf()",
        "f <- function() source('main.R')\n(f)()",
    ] {
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[("w/main.R", main)]);
        let actual = self_source(&db, files[0]);
        let actual = (actual.rebuilt, actual.limit, actual.reload);
        let expected = (false, None, Some(String::from("source('main.R')")));
        if actual != expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Calling `g()` would reload `main.R`. When scanning the uncalled body,
/// Oak doesn't enter the file-level `f()`, so it misses the value of `p`
/// and leaves the reload unmarked.
#[test]
fn test_a_reload_through_a_parameter_in_an_uncalled_body_is_unmarked() {
    let main = "f <- function(p) source(p)\ng <- function() f('main.R')\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main)]);
    let actual = self_source(&db, files[0]);
    assert_eq!(
        (actual.rebuilt, actual.limit, actual.reload),
        (false, None, None)
    );
}

/// The deferred call targets another file, so Oak follows `source('b.R')`
/// even though R only defines `f()` when loading `main.R`. Indexing `b.R`
/// requires the exports of `main.R`, so Oak rebuilds both without imports.
#[test]
fn test_an_indirect_deferred_cycle_rebuilds_without_imports() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "f <- function() source('b.R')\n"),
        ("w/b.R", "source('main.R')\n"),
    ]);
    let actual = self_source(&db, files[0]);
    assert_eq!((actual.rebuilt, actual.limit), (true, rebuilt_main()));
}

/// Registering the hook doesn't run it, so `x` still comes from `a.R`.
#[test]
fn test_a_hook_that_sources_its_own_file_keeps_the_file_imports() {
    let main = "source('a.R')\nsetHook('x', function(...) source('main.R'))\nx\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: false,
        limit: None,
        reload: Some(String::from("source('main.R')")),
        sites: vec![
            (String::from("a.R"), Some(String::from("a.R"))),
            (String::from("main.R"), None),
        ],
    });
    let Some(read) = main.rfind('x') else {
        panic!("Missing the read of `x`")
    };
    let definitions: Vec<String> = files[0]
        .resolve_at(&db, TextSize::from(read as u32))
        .into_iter()
        .map(|definition| definition_line(&db, definition))
        .collect();
    assert_eq!(definitions, ["a.R: x <- 1"]);
}

/// In packrat's `init.R`, an RStudio hook reloads the file later. Without
/// a cycle, Oak can resolve `local()` and keep `libDir` out of the file's
/// exports. Moving `source()` out of the hook creates a loading cycle.
#[test]
fn test_packrat_init_reloading_itself_from_a_hook_is_not_a_cycle() {
    let deferred = "local({\n  libDir <- 'lib'\n  if (interactive()) {\n    setHook('rstudio.sessionInit', function(...) {\n      source('packrat/init.R')\n    })\n    return(invisible(NULL))\n  }\n})\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/packrat/init.R", deferred)]);
    let names: Vec<&str> = files[0]
        .exports_classified(&db)
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert_eq!(names, Vec::<&str>::new());
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: false,
        limit: None,
        reload: Some(String::from("source('packrat/init.R')")),
        sites: vec![(String::from("packrat/init.R"), None)],
    });

    let eager = "local({\n  if (interactive()) {\n    source('packrat/init.R')\n  }\n})\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/packrat/init.R", eager)]);
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: true,
        limit: Some((
            String::from("init.R"),
            AnalysisLimitReason::RebuiltWithoutImports
        )),
        reload: None,
        sites: vec![],
    });
}

#[test]
fn test_a_body_that_sources_another_file_resolves_it() {
    let main = "g <- function() source('other.R')\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/other.R", "y <- 1\n")]);
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: false,
        limit: None,
        reload: None,
        sites: vec![(String::from("other.R"), Some(String::from("other.R")))],
    });
}

/// `tar_source()` also accepts a directory. When the deferred call names
/// its own file, it skips the directory fallback and leaves the path
/// unresolved, as a reload of the file.
#[test]
fn test_a_body_that_tar_sources_its_own_file_is_unresolved() {
    let deferred = "library(targets)\ng <- function() tar_source('main.R')\n";
    let mut db = TestDb::new();
    install_packages(&mut db, &["targets"]);
    let files = scripts(&mut db, &[("w/main.R", deferred)]);
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: false,
        limit: None,
        reload: Some(String::from("tar_source('main.R')")),
        sites: vec![(String::from("main.R"), None)],
    });

    let eager = "library(targets)\ntar_source('main.R')\n";
    let mut db = TestDb::new();
    install_packages(&mut db, &["targets"]);
    let files = scripts(&mut db, &[("w/main.R", eager)]);
    assert_eq!(self_source(&db, files[0]), SelfSource {
        rebuilt: true,
        limit: rebuilt_main(),
        reload: None,
        sites: vec![],
    });
}

/// Each row pairs a file with the file and call text of the nearest
/// skipped reload, if any.
fn reload_groups(db: &TestDb, files: &[File]) -> Vec<(String, Option<(String, String)>)> {
    let name = |file: File| file.path(db).file_name().unwrap_or_default().to_string();
    files
        .iter()
        .map(|&file| {
            let reload = connected_deferred_reload(db, file)
                .map(|reload| (name(reload.file), range_text(db, reload.file, reload.call)));
            (name(file), reload)
        })
        .collect()
}

fn group_row(file: &str, origin: Option<(&str, &str)>) -> (String, Option<(String, String)>) {
    (
        file.to_string(),
        origin.map(|(origin, call)| (origin.to_string(), call.to_string())),
    )
}

const MAIN_RELOAD: Option<(&str, &str)> = Some(("main.R", "source('main.R')"));

#[test]
fn test_a_deferred_reload_connects_files_by_source_edges_in_both_directions() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        (
            "w/main.R",
            "f <- function() source('main.R')\nsource('a.R')\n",
        ),
        ("w/a.R", "x <- 1\n"),
        ("w/driver.R", "source('main.R')\n"),
        ("w/top.R", "source('driver.R')\n"),
        ("w/other.R", "z <- 1\n"),
        ("w/m2.R", "g <- function() source('m2.R')\nsource('b.R')\n"),
        ("w/b.R", "y <- 1\n"),
        ("w/loader.R", "sourceDir('lib')\n"),
        ("w/lib/m3.R", "h <- function() source('lib/m3.R')\n"),
        ("w/lib/c.R", "w <- 1\n"),
    ]);
    let m2 = Some(("m2.R", "source('m2.R')"));
    let m3 = Some(("m3.R", "source('lib/m3.R')"));
    assert_eq!(reload_groups(&db, &files), vec![
        group_row("main.R", MAIN_RELOAD),
        group_row("a.R", MAIN_RELOAD),
        group_row("driver.R", MAIN_RELOAD),
        group_row("top.R", MAIN_RELOAD),
        group_row("other.R", None),
        group_row("m2.R", m2),
        group_row("b.R", m2),
        group_row("loader.R", m3),
        group_row("m3.R", m3),
        group_row("c.R", m3),
    ]);
}

/// Both reloads are one edge from `shared.R`. Path order breaks the tie
/// in favor of `r1.R`, even if the workspace lists `r2.R` first or lists
/// every file twice.
#[test]
fn test_deferred_reload_groups_do_not_depend_on_workspace_order() {
    let sources = [
        (
            "w/r1.R",
            "f <- function() source('r1.R')\nsource('shared.R')\n",
        ),
        (
            "w/r2.R",
            "g <- function() source('r2.R')\nsource('shared.R')\n",
        ),
        ("w/shared.R", "x <- 1\n"),
    ];
    let expected = vec![
        group_row("r1.R", Some(("r1.R", "source('r1.R')"))),
        group_row("r2.R", Some(("r2.R", "source('r2.R')"))),
        group_row("shared.R", Some(("r1.R", "source('r1.R')"))),
    ];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let listed: Vec<(&str, &str)> = order.iter().map(|&index| sources[index]).collect();
        let mut db = TestDb::new();
        let files = scripts(&mut db, &listed);
        let answers = |db: &TestDb| {
            let mut answers = reload_groups(db, &files);
            answers.sort();
            answers
        };
        assert_eq!((order, answers(&db)), (order, expected.clone()));

        let root = db.workspace_roots().roots(&db)[0];
        let twice = files.iter().chain(&files).copied().collect();
        root.set_scripts(&mut db).to(twice);
        assert_eq!((order, answers(&db)), (order, expected.clone()));
    }
}

/// Only evaluating `f('a.R')` reveals the path, so neither `source_targets()`
/// nor `sourced_by()` links `main.R` to `a.R`. A skipped reload in either
/// file still blocks rename in both, even when `a.R` is empty.
#[test]
fn test_a_private_source_through_a_parameter_connects_the_files() {
    let reload = |file: &str| format!("r <- function() source('{file}')\n");
    let load = "f <- function(p) source(p, local = TRUE)\nf('a.R')\nf('a.R')\nf('b.R')\n";
    for (main, a, call) in [
        (
            format!("{}{load}", reload("main.R")),
            String::new(),
            "main.R",
        ),
        (load.to_string(), reload("a.R"), "a.R"),
    ] {
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[
            ("w/main.R", main.as_str()),
            ("w/a.R", a.as_str()),
            ("w/b.R", ""),
            ("w/other.R", "source('nope.R')\n"),
        ]);
        let source = format!("source('{call}')");
        let origin = Some((call, source.as_str()));
        let connected = vec![
            group_row("main.R", origin),
            group_row("a.R", origin),
            group_row("b.R", origin),
            group_row("other.R", None),
        ];
        assert_eq!(reload_groups(&db, &files), connected);
        assert_eq!(files[0].source_targets(&db), &Vec::<File>::new());
        assert_eq!(files[1].sourced_by(&db), &Vec::<File>::new());

        let edited = main.replace("f('a.R')\n", "");
        files[0]
            .set_source_text_override(&mut db)
            .to(Some(edited.clone()));
        let main_group = (call == "main.R").then_some(origin).flatten();
        assert_eq!(reload_groups(&db, &files), vec![
            group_row("main.R", main_group),
            group_row("a.R", (call == "a.R").then_some(origin).flatten()),
            group_row("b.R", main_group),
            group_row("other.R", None),
        ]);

        files[0].set_source_text_override(&mut db).to(Some(main));
        assert_eq!(reload_groups(&db, &files), connected);
    }
}

/// Every row connects `a.R` to the reload in `main.R`. A record for
/// `source('a.R', local = TRUE)` doesn't cover a separate call to
/// `source(p, local = TRUE)`, even when `p` is also `'a.R'`.
///
/// In the `bquote()` row, the body scan skips the quoted `source()` call.
/// Only the second call to `f()` reaches it, after `bquote <- identity`.
#[test]
fn test_a_private_source_is_observed_unless_its_call_records_it() {
    let observed: &[&str] = &["a.R"];
    for (body, targets) in [
        ("source(p, local = TRUE)", observed),
        ("local(source(p, local = TRUE))", observed),
        (
            "if (k) local <- identity; local(source(p, local = TRUE))",
            observed,
        ),
        (
            "source('a.R', local = TRUE); source(p, local = TRUE)",
            observed,
        ),
        ("bquote({ source(p, local = TRUE); .(1) })", observed),
        ("source('a.R', local = TRUE)", &[]),
        ("q <- 'a.R'; source(q, local = TRUE)", &[]),
        (
            "if (k) local <- identity; local(source('a.R', local = TRUE))",
            &[],
        ),
    ] {
        let main = format!(
            "r <- function() source('main.R')\n. <- identity\nf <- function(p) {{ {body} }}\nf('a.R')\nbquote <- identity\nf('a.R')\n"
        );
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[("w/main.R", main.as_str()), ("w/a.R", "")]);
        let names: Vec<String> = files[0]
            .observed_private_targets(&db)
            .map(|file| file.path(&db).file_name().unwrap_or_default().to_string())
            .collect();
        let expected = targets.iter().map(|name| name.to_string()).collect();
        assert_eq!((body, names), (body, expected));
        assert_eq!(reload_groups(&db, &files), vec![
            group_row("main.R", MAIN_RELOAD),
            group_row("a.R", MAIN_RELOAD),
        ]);
    }
}

/// Keeping callers in path order and offsets out of the map lets Salsa
/// reuse results that depend on it when files move in the workspace list
/// or calls move within a file.
#[test]
fn test_private_callers_do_not_depend_on_offsets_or_order() {
    let load = "f <- function(p) source(p, local = TRUE)\nf('a.R')\n";
    for order in [[0, 1, 2], [2, 1, 0]] {
        let sources = [("w/m1.R", load), ("w/m2.R", load), ("w/a.R", "x\n")];
        let listed: Vec<(&str, &str)> = order.iter().map(|&index| sources[index]).collect();
        let mut db = TestDb::new();
        let files = scripts(&mut db, &listed);
        let names = |db: &TestDb| -> Vec<(String, Vec<String>)> {
            let name = |file: &File| file.path(db).file_name().unwrap_or_default().to_string();
            private_callers_by_target(db)
                .iter()
                .map(|(target, callers)| (name(target), callers.iter().map(name).collect()))
                .collect()
        };
        let expected = vec![(String::from("a.R"), vec![
            String::from("m1.R"),
            String::from("m2.R"),
        ])];
        assert_eq!(names(&db), expected);
        for &file in &files {
            let moved = format!("# moved\n{}", file.source_text(&db));
            file.set_source_text_override(&mut db).to(Some(moved));
        }
        assert_eq!(names(&db), expected);
    }
}

#[test]
fn test_an_edit_that_adds_then_removes_an_edge_updates_the_group() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "f <- function() source('main.R')\n"),
        ("w/other.R", "z <- 1\n"),
    ]);
    let other = |db: &TestDb| reload_groups(db, &files[1..]);
    assert_eq!(other(&db), vec![group_row("other.R", None)]);

    files[1]
        .set_source_text_override(&mut db)
        .to(Some(String::from("source('main.R')\nz <- 1\n")));
    assert_eq!(other(&db), vec![group_row("other.R", MAIN_RELOAD)]);

    files[1]
        .set_source_text_override(&mut db)
        .to(Some(String::from("z <- 1\n")));
    assert_eq!(other(&db), vec![group_row("other.R", None)]);
}

/// Moving the call changes the range that [`connected_deferred_reload()`]
/// returns, not the group map. Salsa reuses the map within a revision.
#[test]
fn test_an_edit_that_moves_the_reload_keeps_the_groups() {
    let main = "f <- function() source('main.R')\nsource('a.R')\n";
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    let groups = deferred_reload_groups(&db).clone();
    assert_eq!(db.executions_of("deferred_reload_groups"), 1);
    let first = connected_deferred_reload(&db, files[1]).map(|reload| reload.call);
    assert_eq!(db.executions_of("deferred_reload_groups"), 1);

    files[0]
        .set_source_text_override(&mut db)
        .to(Some(format!("# moved\n{main}")));
    let moved = connected_deferred_reload(&db, files[1]).map(|reload| reload.call);
    assert_eq!(deferred_reload_groups(&db), &groups);
    let shift = TextSize::of("# moved\n");
    assert_eq!(moved, first.map(|call| call + shift));
}

/// Maximum trimmed body size in bytes per call.
pub(super) const ALLOWANCE: usize = 32 * 1024;

/// A helper body of `statements` padded with a comment to `length` trimmed
/// bytes. The comment counts toward the allowance like code.
pub(super) fn padded_body(length: usize, statements: &str) -> String {
    let open = format!("{{ {statements}\n#");
    let close = "\n}";
    let pad = length - open.len() - close.len();
    format!("{open}{}{close}", "x".repeat(pad))
}

/// At the byte limit the call adds a load-time operation. One extra byte
/// leaves only the written site in the body.
#[test]
fn test_a_call_evaluates_a_body_up_to_the_allowance() {
    let written = (String::from("source"), false);
    let at_limit = padded_body(ALLOWANCE, "source('a.R')");
    assert_eq!(sites(&format!("f <- function() {at_limit}; f()")), vec![
        written.clone(),
        (String::from("f"), true)
    ]);
    let over = padded_body(ALLOWANCE + 1, "source('a.R')");
    assert_eq!(sites(&format!("f <- function() {over}; f()")), vec![
        written
    ]);
}

/// Even when the body exceeds the allowance, the file scan records its
/// `<<-` writes. Later reads can reach `x`, and `source(q)` can't rely on
/// `a.R`. Only evaluation at the call would import `y` from `config.R`
/// into file scope. Code after the call stays reachable and the unrelated
/// `p` keeps its value.
#[test]
fn test_a_refused_call_keeps_only_what_the_file_scan_records() {
    let statements = "\nx <<- 1\nq <<- 'c.R'\nsource('config.R')";
    for (body, y) in [
        (format!("{{ {statements}\n}}"), vec!["config.R: y <- 2"]),
        (padded_body(ALLOWANCE + 1, statements), vec![]),
    ] {
        let main = format!(
            "p <- 'a.R'\nq <- 'a.R'\nf <- function() {body}\nf()\nx\ny\nsource(q)\nsource(p)\n"
        );
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[
            ("w/main.R", &main),
            ("w/a.R", ""),
            ("w/c.R", ""),
            ("w/config.R", "y <- 2\n"),
        ]);
        let read = |needle: &str| -> Vec<String> {
            files[0]
                .resolve_at(&db, TextSize::from(offset(&main, needle) as u32))
                .into_iter()
                .map(|definition| definition_line(&db, definition))
                .collect()
        };
        assert_eq!(read("x\ny"), vec!["main.R: x <<- 1"]);
        assert_eq!(read("y\nsource"), y);
        let after_call: Vec<_> = files[0]
            .source_sites(&db)
            .iter()
            .filter(|site| usize::from(site.offset()) > offset(&main, "f()\n"))
            .map(|site| {
                (
                    site.path().to_string(),
                    usize::from(site.offset()),
                    site.operation().is_some(),
                )
            })
            .collect();
        assert_eq!(after_call, vec![(
            String::from("a.R"),
            offset(&main, "source(p)"),
            true
        )]);
    }
}

/// Each outer call has its own allowance. Two calls of a helper whose body
/// takes most of it are both evaluated, and a refused call leaves the next
/// call's allowance whole.
#[test]
fn test_each_call_has_its_own_allowance() {
    let written = (String::from("source"), false);
    let entered = (String::from("f"), true);
    let most = padded_body(ALLOWANCE * 3 / 4, "source('a.R')");
    assert_eq!(sites(&format!("f <- function() {most}; f(); f()")), vec![
        written.clone(),
        entered.clone(),
        entered.clone()
    ]);
    let over = padded_body(ALLOWANCE + 1, "source('a.R')");
    assert_eq!(
        sites(&format!(
            "g <- function() {over}; f <- function() source('a.R'); g(); f()"
        )),
        vec![written.clone(), written, entered]
    );
}

/// Each `source()` site of `main`, with no other indexed script, as its
/// path, the text at its offset up to the next `(`, whether no indexed file
/// matched its path, and whether it is a load-time operation. Then whether
/// the file's exports are incomplete.
fn unresolved_sites(main: &str) -> (Vec<(String, String, bool, bool)>, bool) {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", main)]);
    let sites = files[0]
        .source_sites(&db)
        .iter()
        .map(|site| {
            let start = usize::from(site.offset());
            let head = main[start..].split('(').next().unwrap();
            (
                site.path().to_string(),
                head.to_string(),
                site.target().is_none(),
                site.operation().is_some(),
            )
        })
        .collect();
    let dynamic = files[0]
        .semantic_index(&db)
        .export_writes()
        .has_dynamic_exports();
    (sites, dynamic)
}

/// A called helper whose paths match no indexed file sources them at the
/// call as unresolved load-time operations, as the same body does directly
/// or in `local()`, and leaves the file's exports incomplete as they do. An
/// uncalled helper keeps only its written sites, which are not operations.
#[test]
fn test_unresolved_sources_of_a_called_helper_stay_unresolved_at_the_call() {
    let body = "source('missing.R'); source('D:/x/b.R')";
    let site = |path: &str, head: &str, operation: bool| {
        (path.to_string(), head.to_string(), true, operation)
    };
    let direct = vec![
        site("missing.R", "source", true),
        site("D:/x/b.R", "source", true),
    ];
    let written = vec![
        site("missing.R", "source", false),
        site("D:/x/b.R", "source", false),
    ];
    let called = written
        .iter()
        .cloned()
        .chain([
            site("missing.R", "load", true),
            site("D:/x/b.R", "load", true),
        ])
        .collect();
    for (main, expected) in [
        (body.to_string(), (direct.clone(), true)),
        (format!("local({{ {body} }})"), (direct, true)),
        (
            format!("load <- function() {{ {body} }}; load()"),
            (called, true),
        ),
        (format!("load <- function() {{ {body} }}"), (written, false)),
    ] {
        assert_eq!(
            (main.as_str(), unresolved_sites(&main)),
            (main.as_str(), expected)
        );
    }
}

/// For each load-time operation of `main`, its path and the definitions of
/// `x` recorded at it, then the definitions the last `x` of `main` reads.
/// `h.R` reads `x` and `a.R` writes it.
pub(super) fn loop_answers(main: &str) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let sources = [
        ("w/main.R", main),
        ("w/h.R", "y <- x\n"),
        ("w/a.R", "x <- 2\n"),
    ];
    operation_answers(&sources, "x", main.rfind('x').unwrap())
}

/// For each load-time operation of the first of `sources`, its path and the
/// definitions of `name` recorded at it, then the definitions that the
/// `name` at offset `read` reaches.
fn operation_answers(
    sources: &[(&str, &str)],
    name: &str,
    read: usize,
) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let mut db = TestDb::new();
    let files = scripts(&mut db, sources);
    let name = Name::new(&db, name);
    let at_operations = files[0]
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
    let read = files[0]
        .resolve_at(&db, TextSize::from(read as u32))
        .into_iter()
        .map(|definition| definition_line(&db, definition))
        .collect();
    (at_operations, read)
}

pub(super) fn expected_answers(
    at_operations: &[(&str, &[&str])],
    outside: &[&str],
) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    (
        at_operations
            .iter()
            .map(|(path, lines)| {
                (
                    path.to_string(),
                    lines.iter().map(|line| line.to_string()).collect(),
                )
            })
            .collect(),
        outside.iter().map(|line| line.to_string()).collect(),
    )
}

pub(super) const ONE: &str = "main.R: x <- 1";
pub(super) const TWO: &str = "a.R: x <- 2";

/// A loop body, the definitions of `x` at each load-time operation, and the
/// definitions a later read of `x` reaches.
type LoopRow = (
    &'static str,
    &'static [(&'static str, &'static [&'static str])],
    &'static [&'static str],
);

/// A helper's loop is replayed at the call with the same back edges and
/// exits as the same body in a top-level block or evaluated by `local()`.
#[test]
fn test_a_replayed_loop_matches_the_same_loop_in_a_block() {
    let rows: &[LoopRow] = &[
        (
            "repeat { if (k) { source('h.R'); break }; source('a.R') }",
            &[("h.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        (
            "while (k) { source('h.R'); source('a.R') }",
            &[("h.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        (
            "for (i in 1:2) { source('h.R'); if (k) next; source('a.R') }",
            &[("h.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        (
            "repeat { repeat { source('h.R'); if (k) break; source('a.R') }; if (j) break }",
            &[("h.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        // Neither arm continues, so no back edge reaches `h.R`.
        (
            "repeat { if (k) { source('a.R'); break } else { source('h.R'); break } }",
            &[("a.R", &[ONE]), ("h.R", &[ONE])],
            &[ONE, TWO],
        ),
        (
            "repeat { if (k) { source('a.R'); break }; if (j) break }; source('h.R')",
            &[("a.R", &[ONE]), ("h.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        // A write after the loop replaces the loop's writes.
        (
            "repeat { if (k) { source('h.R'); break }; source('a.R') }; source('a.R')",
            &[
                ("h.R", &[ONE, TWO]),
                ("a.R", &[ONE, TWO]),
                ("a.R", &[ONE, TWO]),
            ],
            &[TWO],
        ),
    ];
    for (body, at_operations, outside) in rows {
        let expected = expected_answers(at_operations, outside);
        for main in [
            format!("x <- 1\n{{ {body} }}\nz <- x\n"),
            format!("x <- 1\nlocal({{ {body} }})\nz <- x\n"),
            format!("x <- 1\nsetup <- function() {{ {body} }}\nsetup()\nz <- x\n"),
        ] {
            assert_eq!(
                (main.as_str(), loop_answers(&main)),
                (main.as_str(), expected.clone())
            );
        }
    }
}

/// A `return()` from a replayed loop skips the rest of the helper, as it
/// skips the rest of a `local()` body, so the write after the loop runs
/// only on the paths that leave the loop otherwise.
#[test]
fn test_a_return_from_a_replayed_loop_skips_the_rest_of_the_helper() {
    let rows: &[LoopRow] = &[
        (
            "repeat { if (k) { source('h.R'); return(NULL) }; source('a.R') }; source('a.R')",
            &[("h.R", &[ONE, TWO]), ("a.R", &[ONE, TWO])],
            &[ONE, TWO],
        ),
        (
            "repeat { if (k) { source('h.R'); return(NULL) }; if (j) break }; source('a.R')",
            &[("h.R", &[ONE]), ("a.R", &[ONE])],
            &[ONE, TWO],
        ),
    ];
    for (body, at_operations, outside) in rows {
        let expected = expected_answers(at_operations, outside);
        for main in [
            format!("x <- 1\nlocal({{ {body} }})\nz <- x\n"),
            format!("x <- 1\nsetup <- function() {{ {body} }}\nsetup()\nz <- x\n"),
        ] {
            assert_eq!(
                (main.as_str(), loop_answers(&main)),
                (main.as_str(), expected.clone())
            );
        }
    }
}

/// For each load-time operation of `main`, its path and the definitions of
/// `p` recorded at it, then the definitions the last `<- p` of `main`
/// reads. `a.R`, `b.R` and `c.R` each write `p` on every path, `part.R`
/// only when `k` is true, and `h.R` reads it. `sourceDir('R')` sources a
/// file that writes `p` on every path, then one that writes it only when
/// `k` is true. `sourceDir('S')` sources them in the other order.
fn write_answers(main: &str) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let sources = [
        ("w/main.R", main),
        ("w/a.R", "p <- 'a'\n"),
        ("w/b.R", "p <- 'b'\n"),
        ("w/c.R", "p <- 'c'\n"),
        ("w/part.R", "if (k) p <- 'part'\n"),
        ("w/h.R", "y <- p\n"),
        ("w/R/1.R", "p <- 'full'\n"),
        ("w/R/2.R", "if (k) p <- 'part'\n"),
        ("w/S/1.R", "if (k) p <- 'part'\n"),
        ("w/S/2.R", "p <- 'full'\n"),
    ];
    operation_answers(&sources, "p", main.rfind("<- p").unwrap() + 3)
}

const P_ENTRY: &str = "main.R: p <- 0";
const P_A: &str = "a.R: p <- 'a'";
const P_B: &str = "b.R: p <- 'b'";
const P_C: &str = "c.R: p <- 'c'";
const P_PART: &str = "part.R: if (k) p <- 'part'";
const P_DIR_FULL: &str = "1.R: p <- 'full'";
const P_DIR_PART: &str = "2.R: if (k) p <- 'part'";
const P_DIR_FULL_LAST: &str = "2.R: p <- 'full'";
const P_SUPER: &str = "main.R: p <<- 'super'";
const P_LOCAL: &str = "main.R: if (k) p <- 'c' else h()";

/// The definitions of a name at each load-time operation, and those that a
/// later read reaches.
type Answers = (
    &'static [(&'static str, &'static [&'static str])],
    &'static [&'static str],
);

/// A helper called at load time publishes each write of its body at the
/// operations that follow it in the body and at the code after the call,
/// as `local()` does for the same body.
#[test]
fn test_a_helper_call_publishes_its_writes_as_local_does() {
    let rows: &[LoopRow] = &[
        // A write on every path, on some paths, in one of two arms, or on
        // none. `h.R` after the call reads what the body leaves.
        (
            "source('a.R')",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_A])],
            &[P_A],
        ),
        (
            "if (k) source('a.R')",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY, P_A])],
            &[P_ENTRY, P_A],
        ),
        (
            "if (k) source('a.R') else source('b.R')",
            &[("a.R", &[P_ENTRY]), ("b.R", &[P_ENTRY]), ("h.R", &[P_A, P_B])],
            &[P_A, P_B],
        ),
        ("if (k) NULL", &[("h.R", &[P_ENTRY])], &[P_ENTRY]),
        // Both arms replace the entry and the earlier write.
        (
            "source('c.R')\nif (k) source('a.R') else source('b.R')",
            &[
                ("c.R", &[P_ENTRY]),
                ("a.R", &[P_C]),
                ("b.R", &[P_C]),
                ("h.R", &[P_A, P_B]),
            ],
            &[P_A, P_B],
        ),
        // An operation in the other arm reads the entry, one in sequence
        // reads the earlier write, and a later write replaces both arms.
        (
            "if (k) source('a.R') else source('h.R')",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY]), ("h.R", &[
                P_ENTRY, P_A,
            ])],
            &[P_ENTRY, P_A],
        ),
        (
            "source('a.R')\nsource('h.R')",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_A]), ("h.R", &[P_A])],
            &[P_A],
        ),
        (
            "if (k) source('a.R') else source('b.R')\nsource('c.R')",
            &[
                ("a.R", &[P_ENTRY]),
                ("b.R", &[P_ENTRY]),
                ("c.R", &[P_A, P_B]),
                ("h.R", &[P_C]),
            ],
            &[P_C],
        ),
        // The arm that never exits reads the entry in `h.R`. The code after
        // the call sees only the arm that exits. In R the normal exit gives
        // `"a"` and the `h.R` in the other arm reads `0`.
        (
            "if (k) source('a.R') else { source('h.R'); repeat { stop('no exit') } }",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY]), ("h.R", &[P_A])],
            &[P_A],
        ),
        (
            "if (k) {\nsource('a.R')\nsource('h.R')\n} else {\nsource('b.R')\nsource('h.R')\n}",
            &[
                ("a.R", &[P_ENTRY]),
                ("h.R", &[P_A]),
                ("b.R", &[P_ENTRY]),
                ("h.R", &[P_B]),
                ("h.R", &[P_A, P_B]),
            ],
            &[P_A, P_B],
        ),
        // The targets of one call apply in order. A later partial write
        // adds to a full one, and a later full write replaces a partial one.
        (
            "sourceDir('R')",
            &[("R", &[P_ENTRY]), ("R", &[P_ENTRY]), ("h.R", &[
                P_DIR_FULL, P_DIR_PART,
            ])],
            &[P_DIR_FULL, P_DIR_PART],
        ),
        (
            "sourceDir('S')",
            &[("S", &[P_ENTRY]), ("S", &[P_ENTRY]), ("h.R", &[
                P_DIR_FULL_LAST,
            ])],
            &[P_DIR_FULL_LAST],
        ),
        // Two values that name the same file give one target. Different
        // files, a vector of paths, or an unmatched path give no operation.
        (
            "f <- if (k) 'a.R' else 'a.R'\nsource(f)",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_A])],
            &[P_A],
        ),
        (
            "f <- if (k) 'a.R' else 'part.R'\nsource(f)",
            &[("h.R", &[P_ENTRY])],
            &[P_ENTRY],
        ),
        (
            "source(c('a.R', 'part.R'))",
            &[("h.R", &[P_ENTRY])],
            &[P_ENTRY],
        ),
        (
            "f <- if (k) 'a.R' else 'missing.R'\nsource(f)",
            &[("h.R", &[P_ENTRY])],
            &[P_ENTRY],
        ),
        (
            "source('part.R')",
            &[("part.R", &[P_ENTRY]), ("h.R", &[P_ENTRY, P_PART])],
            &[P_ENTRY, P_PART],
        ),
        (
            "if (k) source('part.R') else source('a.R')",
            &[("part.R", &[P_ENTRY]), ("a.R", &[P_ENTRY]), ("h.R", &[
                P_ENTRY, P_PART, P_A,
            ])],
            &[P_ENTRY, P_PART, P_A],
        ),
        // A `<<-` adds a possible write. A later full write replaces it.
        (
            "p <<- 'super'\nsource('a.R')",
            &[("a.R", &[P_ENTRY, P_SUPER]), ("h.R", &[P_A])],
            &[P_A],
        ),
        (
            "if (k) p <<- 'super'",
            &[("h.R", &[P_ENTRY, "main.R: if (k) p <<- 'super'"])],
            &[P_ENTRY, "main.R: if (k) p <<- 'super'"],
        ),
        // A `<<-` that assigns the body's own `p` writes no binding of the
        // file.
        (
            "q <- 1\nlocal(q <<- 2)\np <- 1\nlocal(p <<- 'near')\nsource('h.R')",
            &[("h.R", &[P_ENTRY]), ("h.R", &[P_ENTRY])],
            &[P_ENTRY],
        ),
        // A `return()` skips the rest of the body.
        (
            "if (k) {\nsource('a.R')\nreturn(NULL)\n}\nsource('b.R')",
            &[("a.R", &[P_ENTRY]), ("b.R", &[P_ENTRY]), ("h.R", &[P_A, P_B])],
            &[P_A, P_B],
        ),
        (
            "if (k) return(NULL)\nsource('a.R')",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY, P_A])],
            &[P_ENTRY, P_A],
        ),
        (
            "if (k) { if (j) source('a.R') else source('b.R') } else source('c.R')",
            &[
                ("a.R", &[P_ENTRY]),
                ("b.R", &[P_ENTRY]),
                ("c.R", &[P_ENTRY]),
                ("h.R", &[P_A, P_B, P_C]),
            ],
            &[P_A, P_B, P_C],
        ),
        (
            "if (k) { if (j) source('a.R') }",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY, P_A])],
            &[P_ENTRY, P_A],
        ),
        (
            "if (k) source('a.R') else if (j) source('b.R')",
            &[("a.R", &[P_ENTRY]), ("b.R", &[P_ENTRY]), ("h.R", &[
                P_ENTRY, P_A, P_B,
            ])],
            &[P_ENTRY, P_A, P_B],
        ),
        // `h.R` sees `a.R` from the second iteration on.
        (
            "while (k) { source('h.R'); source('a.R') }",
            &[
                ("h.R", &[P_ENTRY, P_A]),
                ("a.R", &[P_ENTRY, P_A]),
                ("h.R", &[P_ENTRY, P_A]),
            ],
            &[P_ENTRY, P_A],
        ),
        // Both arms break, so nothing is carried to the next iteration.
        (
            "repeat { if (k) { source('a.R'); break } else { source('h.R'); break } }",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_ENTRY]), ("h.R", &[
                P_ENTRY, P_A,
            ])],
            &[P_ENTRY, P_A],
        ),
        // Known gap: in a loop, a later iteration could follow a rebinding
        // of `source`, so the scan doesn't settle the bare callee. Its
        // imports are possible writes that never replace another, here and
        // in the same loop at top level. In R, `a.R` reads `0` or `"b"`,
        // `b.R` reads `"a"`, and the loop exits only after `a.R`, so the
        // code after the call reads `"a"`. With `base::source()`, Oak gives
        // these answers (see
        // `test_a_qualified_source_in_a_loop_replaces_earlier_writes()`).
        (
            "repeat { source('a.R'); if (c) break; source('b.R') }",
            &[
                ("a.R", &[P_ENTRY, P_A, P_B]),
                ("b.R", &[P_ENTRY, P_A, P_B]),
                ("h.R", &[P_ENTRY, P_A, P_B]),
            ],
            &[P_ENTRY, P_A, P_B],
        ),
        (
            "repeat { source('h.R'); if (c) break; source('a.R') }",
            &[
                ("h.R", &[P_ENTRY, P_A]),
                ("a.R", &[P_ENTRY, P_A]),
                ("h.R", &[P_ENTRY, P_A]),
            ],
            &[P_ENTRY, P_A],
        ),
        (
            "for (i in 1:2) { if (k) break; source('a.R') }",
            &[("a.R", &[P_ENTRY, P_A]), ("h.R", &[P_ENTRY, P_A])],
            &[P_ENTRY, P_A],
        ),
        (
            "for (i in 1:2) { source('h.R'); if (k) next; source('a.R') }",
            &[
                ("h.R", &[P_ENTRY, P_A]),
                ("a.R", &[P_ENTRY, P_A]),
                ("h.R", &[P_ENTRY, P_A]),
            ],
            &[P_ENTRY, P_A],
        ),
        // Known gap, as above. In R, `h.R` reads `"a"` on every iteration
        // because the `<<-` assigns the body's own `p`.
        (
            "p <- 1\nrepeat { source('a.R'); local(p <<- 'near'); source('h.R'); if (c) break; source('b.R') }",
            &[
                ("a.R", &[P_ENTRY, P_A, P_B]),
                ("h.R", &[P_ENTRY, P_A, P_B]),
                ("b.R", &[P_ENTRY, P_A, P_B]),
                ("h.R", &[P_ENTRY, P_A, P_B]),
            ],
            &[P_ENTRY, P_A, P_B],
        ),
        (
            "repeat { source('a.R'); if (c) return(NULL); source('b.R') }",
            &[
                ("a.R", &[P_ENTRY, P_A, P_B]),
                ("b.R", &[P_ENTRY, P_A, P_B]),
                ("h.R", &[P_ENTRY, P_A, P_B]),
            ],
            &[P_ENTRY, P_A, P_B],
        ),
        (
            "library(stats)\nsource('a.R')\nlibrary(utils)",
            &[("a.R", &[P_ENTRY]), ("h.R", &[P_A])],
            &[P_A],
        ),
    ];
    for (body, at_operations, read) in rows {
        let expected = expected_answers(at_operations, read);
        for main in [
            format!("p <- 0\nh <- function() {{\n{body}\n}}\nh()\nsource('h.R')\nz <- p\n"),
            format!("p <- 0\nlocal({{\n{body}\n}})\nsource('h.R')\nz <- p\n"),
        ] {
            assert_eq!(
                (main.as_str(), write_answers(&main)),
                (main.as_str(), expected.clone())
            );
        }
    }
}

/// The helper body, a `(path, supplier)` pair for each load-time `source()`,
/// and the supplier after the helper returns. The supplier is the file that
/// binds `p` and `q` at that point.
type SequenceRow = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// `a.R` and `b.R` each write `p` and `q` on every path, in opposite orders.
/// Whichever file runs last supplies both bindings. A file without exports
/// or an unresolved path changes neither binding.
///
/// We check that `a.R` supplies both names at the operation that sources
/// `h.R`, not what a read inside `h.R` finds. That read can also see bindings
/// from the lazy `source()` site in the helper body.
///
/// Inside `run()`, the helper call has the same effect on the following read,
/// but Oak assigns no load-time ranks to its `source()` calls.
#[test]
fn test_a_helper_call_keeps_writes_of_the_same_names_in_sequence() {
    let rows: &[SequenceRow] = &[
        (
            "source('a.R')\nsource('h.R')\nsource('b.R')",
            &[("a.R", "main.R"), ("h.R", "a.R"), ("b.R", "a.R")],
            "b.R",
        ),
        (
            "source('a.R')\nsource('h.R')\nsource('b.R')\nsource('a.R')",
            &[
                ("a.R", "main.R"),
                ("h.R", "a.R"),
                ("b.R", "a.R"),
                ("a.R", "b.R"),
            ],
            "a.R",
        ),
        (
            "source('a.R')\nsource('empty.R')\nsource('h.R')\nsource('b.R')",
            &[
                ("a.R", "main.R"),
                ("empty.R", "a.R"),
                ("h.R", "a.R"),
                ("b.R", "a.R"),
            ],
            "b.R",
        ),
        (
            "source('a.R')\nsource('missing.R')\nsource('h.R')\nsource('b.R')",
            &[
                ("a.R", "main.R"),
                ("missing.R", "a.R"),
                ("h.R", "a.R"),
                ("b.R", "a.R"),
            ],
            "b.R",
        ),
    ];
    for (body, at_operations, after) in rows {
        for name in ["p", "q"] {
            let line = |file: &str| format!("{file}: {name} <- 1");
            let at_operations: Vec<(String, Vec<String>)> = at_operations
                .iter()
                .map(|(path, supplier)| (path.to_string(), vec![line(supplier)]))
                .collect();
            let helper = format!("h <- function() {{\n{body}\n}}\nh()\nz <- {name}\n");
            for (main, at_operations) in [
                (format!("p <- 1\nq <- 1\n{helper}"), at_operations.clone()),
                (
                    format!("p <- 1\nq <- 1\nlocal({{\n{body}\n}})\nz <- {name}\n"),
                    at_operations,
                ),
                (
                    format!("p <- 1\nq <- 1\nrun <- function() {{\n{helper}}}\n"),
                    vec![],
                ),
            ] {
                let sources = [
                    ("w/main.R", main.as_str()),
                    ("w/a.R", "p <- 1\nq <- 1\n"),
                    ("w/b.R", "q <- 1\np <- 1\n"),
                    ("w/empty.R", "NULL\n"),
                    ("w/h.R", "y <- c(p, q)\n"),
                ];
                let read = main.rfind(&format!("<- {name}")).unwrap() + "<- ".len();
                assert_eq!(
                    (main.as_str(), operation_answers(&sources, name, read)),
                    (main.as_str(), (at_operations, vec![line(after)]))
                );
                assert_last_definition_reaches_the_only_read(&sources, name);
            }
        }
    }
}

const P_FILE: &str = "p.R: p <- 1";
const Q_FILE: &str = "q.R: q <- 1";
const P_FIRST: &str = "main.R: p <- 0";
const Q_FIRST: &str = "main.R: q <- 0";

/// The definitions of `p`, then those of `q`.
type NamePair = [&'static [&'static str]; 2];

/// The helper body, then the definitions of both names at each load-time
/// operation and after the call.
type NameOrderRow = (&'static str, &'static [(&'static str, NamePair)], NamePair);

/// The caller mentions `p` before `q`, but the helper writes `q` first.
/// Matching symbols by position instead of name would swap the imports.
/// At each `source()` and after the call, a path that skips an import
/// keeps the caller's definition, if any.
///
/// Inside `run()`, the final read sees the same definitions, but the
/// `source()` calls have no load-time ranks.
#[test]
fn test_a_helper_call_keeps_names_apart_when_it_writes_them_in_another_order() {
    let rows: &[NameOrderRow] = &[
        (
            "source('q.R')\nsource('p.R')\nsource('h.R')",
            &[
                ("q.R", [&[P_FIRST], &[Q_FIRST]]),
                ("p.R", [&[P_FIRST], &[Q_FILE]]),
                ("h.R", [&[P_FILE], &[Q_FILE]]),
            ],
            [&[P_FILE], &[Q_FILE]],
        ),
        (
            "source('q.R')\nif (k) source('p.R')\nsource('h.R')",
            &[
                ("q.R", [&[P_FIRST], &[Q_FIRST]]),
                ("p.R", [&[P_FIRST], &[Q_FILE]]),
                ("h.R", [&[P_FIRST, P_FILE], &[Q_FILE]]),
            ],
            [&[P_FIRST, P_FILE], &[Q_FILE]],
        ),
        (
            "if (k) source('q.R')\nsource('p.R')\nsource('h.R')",
            &[
                ("q.R", [&[P_FIRST], &[Q_FIRST]]),
                ("p.R", [&[P_FIRST], &[Q_FIRST, Q_FILE]]),
                ("h.R", [&[P_FILE], &[Q_FIRST, Q_FILE]]),
            ],
            [&[P_FILE], &[Q_FIRST, Q_FILE]],
        ),
    ];
    for (body, at_operations, after) in rows {
        for (column, name) in ["p", "q"].into_iter().enumerate() {
            let at_operations: Vec<(&str, &[&str])> = at_operations
                .iter()
                .map(|(path, names)| (*path, names[column]))
                .collect();
            let bound = expected_answers(&at_operations, after[column]);
            let in_function = (Vec::new(), bound.1.clone());
            let helper = format!("h <- function() {{\n{body}\n}}\nh()\nz <- {name}\n");
            for (main, expected) in [
                (format!("p <- 0\nq <- 0\n{helper}"), bound.clone()),
                (
                    format!("p <- 0\nq <- 0\nlocal({{\n{body}\n}})\nz <- {name}\n"),
                    bound.clone(),
                ),
                (format!("c(p, q)\n{helper}"), without_caller(bound)),
                (
                    format!("p <- 0\nq <- 0\nrun <- function() {{\n{helper}}}\n"),
                    in_function,
                ),
            ] {
                assert_eq!(
                    (main.as_str(), name_answers(&main, name)),
                    (main.as_str(), expected)
                );
            }
        }
    }
}

/// The expected answers without the definitions in `main.R`.
fn without_caller(
    (mut at_operations, mut after): (Vec<(String, Vec<String>)>, Vec<String>),
) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let imported = |line: &String| !line.starts_with("main.R");
    for (_, lines) in &mut at_operations {
        lines.retain(imported);
    }
    after.retain(imported);
    (at_operations, after)
}

/// Return each load-time source path with the definitions of `name` that
/// reach it, then the definitions that reach the final `z <- name`.
fn name_answers(main: &str, name: &str) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let sources = [
        ("w/main.R", main),
        ("w/p.R", "p <- 1\n"),
        ("w/q.R", "q <- 1\n"),
        ("w/h.R", "y <- c(p, q)\n"),
    ];
    let read = main.rfind(&format!("<- {name}")).unwrap() + "<- ".len();
    operation_answers(&sources, name, read)
}

/// Inside `local()`, `q <<- 2` writes the helper's `q`, not the file's.
/// The helper has no local `p`, so `p <<- 'super'` adds a possible
/// definition alongside the file's original `p`.
#[test]
fn test_a_super_assignment_without_a_file_definition_binds_nothing_at_the_call() {
    let body = "q <- 1\nlocal(q <<- 2)\np <<- 'super'\nsource('h.R')";
    let helper = format!("h <- function() {{\n{body}\n}}\nh()\n");
    let p: &[&str] = &[P_FIRST, P_SUPER];
    for (name, lines) in [("p", p), ("q", &[Q_FIRST])] {
        let main = format!("p <- 0\nq <- 0\n{helper}z <- {name}\n");
        assert_eq!(
            (main.as_str(), name_answers(&main, name)),
            (main.as_str(), expected_answers(&[("h.R", lines)], lines))
        );
    }

    // Without an outer `q`, the file scope needs no symbol for it.
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/main.R", &helper), ("w/h.R", "NULL\n")]);
    let index = files[0].semantic_index(&db);
    let mut exports: Vec<&str> = index.exports().into_keys().collect();
    exports.sort();
    assert_eq!(exports, ["h", "p"]);
    assert_eq!(index.symbols(ScopeId::from(0)).id("q"), None);
}

/// When `main.R` sources `a.R` twice, both imports resolve to the same line
/// in `a.R`. Check the definition ID in `main.R` to distinguish the last
/// import from the first.
fn assert_last_definition_reaches_the_only_read(sources: &[(&str, &str)], name: &str) {
    let mut db = TestDb::new();
    let files = scripts(&mut db, sources);
    let index = files[0].semantic_index(&db);
    let file_scope = ScopeId::from(0);
    let symbol = index.symbols(file_scope).id(name).unwrap();
    let last = index
        .definitions(file_scope)
        .iter()
        .filter(|(_, definition)| definition.symbol() == symbol)
        .map(|(id, _)| (file_scope, id))
        .last();
    let reads = index.uses_of(name);
    assert_eq!(reads.len(), 1);
    let (scope, read, _) = reads[0];
    let reaching: Vec<_> = index.reaching_definitions(scope, read).collect();
    assert_eq!(
        (sources[0].1, reaching),
        (sources[0].1, vec![last.unwrap()])
    );
}

/// `base::source()` is settled in a loop, so its imports replace earlier
/// writes there, in a helper as at top level. The back edge carries `b.R`
/// to the first `source()`, `a.R` on the next iteration. It doesn't reach
/// `h.R` or the code after the loop, because `a.R` replaces it first, even
/// though `h.R` follows the `break` check. These are R's answers.
#[test]
fn test_a_qualified_source_in_a_loop_replaces_earlier_writes() {
    let rows: &[LoopRow] = &[
        (
            "repeat { base::source('a.R'); if (c) break; base::source('b.R') }",
            &[("a.R", &[P_ENTRY, P_B]), ("b.R", &[P_A])],
            &[P_A],
        ),
        (
            "repeat { base::source('a.R'); if (c) break; base::source('h.R'); base::source('b.R') }",
            &[("a.R", &[P_ENTRY, P_B]), ("h.R", &[P_A]), ("b.R", &[P_A])],
            &[P_A],
        ),
    ];
    for (body, at_operations, read) in rows {
        let expected = expected_answers(at_operations, read);
        for main in [
            format!("p <- 0\nh <- function() {{\n{body}\n}}\nh()\nz <- p\n"),
            format!("p <- 0\n{body}\nz <- p\n"),
        ] {
            assert_eq!(
                (main.as_str(), write_answers(&main)),
                (main.as_str(), expected.clone())
            );
        }
    }
}

/// The file scan records a helper's `<<-` as a possible write at the
/// helper's definition. The call publishes that same definition where the
/// body runs it, never a new one. It never replaces another write, even one
/// it follows in the body, and it stays possible after a later `p <- 2`
/// before the call. `local()` makes its own definition where it runs.
#[test]
fn test_a_helper_call_publishes_its_super_assignments_at_the_call() {
    let in_loop =
        "repeat {\nsource('a.R')\np <<- 'super'\nsource('h.R')\nif (c) break\nsource('b.R')\n}";
    let super_after_a: Answers = (
        &[("a.R", &[P_ENTRY, P_SUPER]), ("h.R", &[P_SUPER, P_A])],
        &[P_SUPER, P_A],
    );
    // Indexing the body records its `<<-` in the file frame, where the
    // helper's `source('a.R')` at the call may still see it.
    let only_a: Answers = (&[("a.R", &[P_ENTRY, P_SUPER]), ("h.R", &[P_A])], &[P_A]);
    let rows: &[(String, Answers)] = &[
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\np <<- 'super'\n}\nh()\nsource('h.R')\nz <- p\n"),
            super_after_a,
        ),
        // An ordinary argument that R forces at its call runs its `<<-`
        // there, like the direct form above.
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nreturn(\np <<- 'super'\n)\n}\nh()\nsource('h.R')\nz <- p\n"),
            super_after_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nforce(\np <<- 'super'\n)\n}\nh()\nsource('h.R')\nz <- p\n"),
            super_after_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nreturn({\np <<- 'super'\n1\n})\n}\nh()\nsource('h.R')\nz <- p\n"),
            super_after_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nprint({\np <<- 'super'\n})\n}\nh()\nsource('h.R')\nz <- p\n"),
            super_after_a,
        ),
        // A `source()` after the `<<-` replaces it, written directly or in
        // an argument.
        (
            String::from("p <- 0\nh <- function() {\np <<- 'super'\nsource('a.R')\n}\nh()\nsource('h.R')\nz <- p\n"),
            only_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nforce(\np <<- 'super'\n)\nsource('a.R')\n}\nh()\nsource('h.R')\nz <- p\n"),
            only_a,
        ),
        // A `<<-` that doesn't run at the call: in a delayed value that is
        // never forced, in a function literal, after `return()` or quoted.
        // R leaves `a.R`'s `p`.
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\ndelayedAssign('z', force(\np <<- 'super'\n))\n}\nh()\nsource('h.R')\nz <- p\n"),
            only_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nk <- function() force(\np <<- 'super'\n)\n}\nh()\nsource('h.R')\nz <- p\n"),
            only_a,
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nreturn(1)\nforce(\np <<- 'super'\n)\n}\nh()\nsource('h.R')\nz <- p\n"),
            (&[("a.R", &[P_ENTRY]), ("h.R", &[P_A])], &[P_A]),
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nprint(quote(force(\np <<- 'super'\n)))\n}\nh()\nsource('h.R')\nz <- p\n"),
            (&[("a.R", &[P_ENTRY]), ("h.R", &[P_A])], &[P_A]),
        ),
        // Oak indexes the call as base `quote()` (see "Report a choice
        // between interpretations" in `AGENTS.md`). With `k` true, R
        // evaluates the `<<-` and `h.R` reads `"super"`.
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\nif (k) quote <- identity\nquote(\np <<- 'super'\n)\n}\nh()\nsource('h.R')\nz <- p\n"),
            (&[("a.R", &[P_ENTRY]), ("h.R", &[P_A])], &[P_A]),
        ),
        // Known gap: the exit hook runs its `<<-` when `h()` returns, so
        // R's `h.R` reads `"super"`. Oak scans hooks as lazy code.
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\non.exit(force(\np <<- 'super'\n))\n}\nh()\nsource('h.R')\nz <- p\n"),
            only_a,
        ),
        // Known gap: a default rules out entry, so the call replays
        // neither the `source()` nor the `<<-`. R never forces `x` and
        // `h.R` reads `"a"`.
        (
            String::from("p <- 0\nh <- function(x = (\np <<- 'super'\n)) {\nsource('a.R')\n1\n}\nh()\nsource('h.R')\nz <- p\n"),
            (&[("h.R", &[P_ENTRY, P_SUPER])], &[P_ENTRY, P_SUPER]),
        ),
        (
            String::from("p <- 0\nlocal({\nsource('a.R')\np <<- 'super'\n})\nsource('h.R')\nz <- p\n"),
            (
                &[("a.R", &[P_ENTRY]), ("h.R", &[P_A, P_SUPER])],
                &[P_A, P_SUPER],
            ),
        ),
        (
            String::from("p <- 0\nh <- function() {\nsource('a.R')\np <<- 'super'\n}\np <- 2\nh()\nsource('h.R')\nz <- p\n"),
            (
                &[("a.R", &["main.R: p <- 2"]), ("h.R", &[P_SUPER, P_A])],
                &[P_SUPER, P_A],
            ),
        ),
        // Known gap, as for the loop without `<<-`: the bare `source` callee
        // in a loop isn't settled. In R, `h.R` reads `"super"` on every
        // iteration and the code after the call reads `"super"`.
        (
            format!("p <- 0\nh <- function() {{\n{in_loop}\n}}\nh()\nz <- p\n"),
            (
                &[
                    ("a.R", &[P_ENTRY, P_SUPER, P_A, P_B]),
                    ("h.R", &[P_ENTRY, P_SUPER, P_A, P_B]),
                    ("b.R", &[P_ENTRY, P_SUPER, P_A, P_B]),
                ],
                &[P_ENTRY, P_SUPER, P_A, P_B],
            ),
        ),
        (
            format!("p <- 0\nlocal({{\n{in_loop}\n}})\nz <- p\n"),
            (
                &[
                    ("a.R", &[P_ENTRY, P_A, P_SUPER, P_B]),
                    ("h.R", &[P_ENTRY, P_A, P_SUPER, P_B]),
                    ("b.R", &[P_ENTRY, P_A, P_SUPER, P_B]),
                ],
                &[P_ENTRY, P_A, P_SUPER, P_B],
            ),
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, (at_operations, read)) in rows {
        let actual = write_answers(main);
        if actual != expected_answers(at_operations, read) {
            mismatches.push((main.as_str(), actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// A call inside a loop of the caller, or in a function body whose frame
/// doesn't hold the helper, enters nothing: only the file's later writes
/// reach it. A helper defined in the body is entered at a call there. Its
/// `source()` writes the file frame, which a later read of the body reaches
/// only when the body has no `p` of its own on that path.
#[test]
fn test_a_helper_call_publishes_its_writes_only_where_it_is_entered() {
    let rows: &[(&str, Answers)] = &[
        (
            "p <- 0\nh <- function() if (k) source('a.R') else source('b.R')\nfor (i in 1:2) { source('h.R'); h() }\nz <- p\n",
            (&[("h.R", &[P_ENTRY])], &[P_ENTRY]),
        ),
        (
            "p <- 0\nh <- function() repeat { source('h.R'); if (j) break; source('a.R') }\nwhile (k) { h() }\nz <- p\n",
            (&[], &[P_ENTRY]),
        ),
        // The same helper called at load time and in a body: only the
        // load-time call is entered, and the body reads the file's `p`.
        (
            "p <- 0\nh <- function() source('a.R')\nh()\nsource('h.R')\nrun <- function() {\nh()\nz <- p\n}\n",
            (&[("a.R", &[P_ENTRY]), ("h.R", &[P_A])], &[P_A]),
        ),
        (
            "p <- 0\nh <- function() source('a.R')\nrun <- function(k) {\nif (k) p <- 'c' else h()\nz <- p\n}\n",
            (&[], &[P_LOCAL, P_ENTRY]),
        ),
        (
            "p <- 0\nrun <- function(k) {\nh <- function() source('a.R')\nif (k) p <- 'c' else h()\nz <- p\n}\n",
            (&[], &[P_LOCAL, P_A]),
        ),
        (
            "p <- 0\nrun <- function(k) {\nh <- function() if (j) source('a.R')\nif (k) p <- 'c' else h()\nz <- p\n}\n",
            (&[], &[P_LOCAL, P_ENTRY, P_A]),
        ),
        (
            "p <- 0\nrun <- function() {\nh <- function() { source('a.R'); if (j) source('b.R') }\nh()\nz <- p\n}\n",
            (&[], &[P_A, P_B]),
        ),
        (
            "p <- 0\nrun <- function() {\nh <- function() repeat { source('a.R'); if (j) break; source('b.R') }\nh()\nz <- p\n}\n",
            (&[], &[P_ENTRY, P_A, P_B]),
        ),
        // In a body, the `<<-` is the body's write, not a file definition.
        (
            "p <- 0\nrun <- function() {\nh <- function() {\np <<- 'super'\nsource('a.R')\n}\nh()\nz <- p\n}\n",
            (&[], &[P_SUPER, P_A]),
        ),
    ];
    for (main, (at_operations, read)) in rows {
        assert_eq!(
            (*main, write_answers(main)),
            (*main, expected_answers(at_operations, read))
        );
    }
}

/// What `main.R` records for the choices helper evaluations made at one
/// call: the value reads of a name as (bound on every path, reaching
/// definitions), the paths of the `source()` sites written in the body
/// (not load-time operations), the syntax that may also be captured, and
/// each ambiguity diagnostic as its reason and the offset of its cause, or
/// of the call for a conflicting argument treatment.
#[derive(Debug, PartialEq)]
struct Observed {
    reads: Vec<(bool, usize)>,
    written: Vec<String>,
    also_captured: Vec<String>,
    causes: Vec<(&'static str, usize)>,
}

fn observed(db: &mut TestDb, main: &str, name: &str) -> Observed {
    let files = scripts(db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    let file = files[0];
    let index = file.semantic_index(&*db);
    let text =
        |range: TextRange| main[usize::from(range.start())..usize::from(range.end())].to_string();
    let reads = index
        .uses_of(name)
        .iter()
        .filter(|(_, _, use_)| use_.kind() == UseKind::Value)
        .map(|(scope, site, _)| {
            (
                index.use_is_bound(*scope, *site),
                index.reaching_definitions(*scope, *site).count(),
            )
        })
        .collect();
    let written = file
        .source_sites(&*db)
        .iter()
        .filter(|site| site.operation().is_none())
        .map(|site| site.path().to_string())
        .collect();
    let also_captured = index
        .also_captured()
        .iter()
        .map(|range| text(*range))
        .collect();
    let causes = index
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            SemanticDiagnostic::AmbiguousCalleeResolution {
                reason, call_range, ..
            } => Some(match reason {
                AmbiguityReason::LazyShadow { overwrite_range } => {
                    ("LazyShadow", usize::from(overwrite_range.start()))
                },
                AmbiguityReason::ConditionalShadow { binding_range } => {
                    ("ConditionalShadow", usize::from(binding_range.start()))
                },
                AmbiguityReason::ConditionalAttach { attach_range, .. } => {
                    ("ConditionalAttach", usize::from(attach_range.start()))
                },
                AmbiguityReason::ConflictingArgumentTreatment => (
                    "ConflictingArgumentTreatment",
                    usize::from(call_range.start()),
                ),
            }),
            _ => None,
        })
        .collect();
    Observed {
        reads,
        written,
        also_captured,
        causes,
    }
}

/// `mask` exports an ordinary `quote()`, and `cap` one that captures its
/// argument. `capeval` exports an `eval()` that captures its argument,
/// and `relay` re-exports base `eval()`, a possible writer whose lookup
/// establishes no treatment of the arguments.
fn quote_db() -> TestDb {
    let mut db = TestDb::new();
    add_stub(
        &mut db,
        "cap",
        "quote <- function(expr) declare(oak({ .(substitute(expr)) }))",
    );
    add_stub(
        &mut db,
        "capeval",
        "eval <- function(expr) declare(oak({ .(substitute(expr)) }))",
    );
    install_library(&mut db, &[
        (
            "mask",
            "export(quote)",
            Some("quote <- function(expr) expr"),
            "",
        ),
        ("cap", "export(quote)", None, ""),
        ("capeval", "export(eval)", None, ""),
        ("relay", "importFrom(base, eval)\nexport(eval)", None, ""),
    ]);
    db
}

/// An attach or a scalar reset between two evaluations changes which
/// `quote()` the call selects. When one captures `y` and the other
/// evaluates it, the call reports the conflicting treatment itself, once,
/// whatever changed the choice. Two different functions that treat `y`
/// alike, a possible writer whose treatment is unknown, and a call that
/// never happens establish no conflict.
#[test]
fn test_a_new_choice_reports_the_conflict_at_the_call() {
    let conflict = ("ConflictingArgumentTreatment", "quote(y)");
    // (main, reads of `y`, whether `y` is also captured, cause of each
    // diagnostic as its reason and the text at its offset)
    let rows = [
        (
            "y <- 1L; quote <- 1L; f <- function() quote(y); f(); library(mask); f()",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        (
            "y <- 1L; f <- function() quote(y); f(); library(mask); f()",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        (
            "y <- 1L; f <- function() quote(y); f(); library(mask); quote <- 1L; f()",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        (
            "y <- 1L; library(cap); quote <- identity; f <- function() quote(y); f(); quote <- 1L; f()",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        // Base `quote()` and `cap`'s both capture `y`.
        (
            "y <- 1L; f <- function() quote(y); f(); library(cap); f()",
            vec![],
            false,
            vec![],
        ),
        // `identity()` and `mask`'s `quote()` both evaluate `y`.
        (
            "y <- 1L; quote <- identity; f <- function() quote(y); f(); library(mask); quote <- 1L; f()",
            vec![(true, 1)],
            false,
            vec![],
        ),
        // The second evaluation finds a possible writer, which adds doubt
        // but establishes no evaluation against the first capture.
        (
            "y <- 1L; library(capeval); f <- function() eval(y); f(); library(relay); f()",
            vec![],
            false,
            vec![],
        ),
        // A formal named `quote` holds a scalar in one call, which the bare
        // call skips to capture `y` with base `quote()`, and a function in
        // the other, which evaluates `y`. In either order.
        (
            "y <- 1L; h <- function(quote) quote(y); h(1); h(function(x) x)",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        (
            "y <- 1L; h <- function(quote) quote(y); h(function(x) x); h(1)",
            vec![(true, 1)],
            true,
            vec![conflict],
        ),
        // Both calls skip the scalar formal and capture `y`.
        (
            "y <- 1L; h <- function(quote) quote(y); h(1); h(2)",
            vec![],
            false,
            vec![],
        ),
        // Neither a later attach nor a later rebinding is a second call.
        (
            "y <- 1L; f <- function() quote(y); f(); library(mask)",
            vec![],
            false,
            vec![],
        ),
        (
            "y <- 1L; f <- function() quote(y); f(); quote <- identity",
            vec![],
            false,
            vec![("LazyShadow", "quote <- identity")],
        ),
    ];
    for (main, reads, captured, causes) in rows {
        let mut db = quote_db();
        let actual = observed(&mut db, main, "y");
        let expected = Observed {
            reads,
            written: vec![],
            also_captured: captured.then(|| String::from("y")).into_iter().collect(),
            causes: causes
                .into_iter()
                .map(|(reason, needle)| (reason, offset(main, needle)))
                .collect(),
        };
        assert_eq!((main, actual), (main, expected));
    }
}

/// An argument that sources a file in a script that binds no other name.
/// One evaluation captures the `source()` call and another runs it, in
/// either order, so the read of `x` after the call is possibly bound, with
/// two reaching definitions. A single evaluation that captures it imports
/// nothing.
#[test]
fn test_a_captured_source_is_possible_after_an_evaluation() {
    let body = "f <- function() { quote(source('a.R')); x }";
    let disputed = |causes| Observed {
        reads: vec![(false, 2)],
        written: vec![String::from("a.R")],
        also_captured: vec![String::from("source('a.R')")],
        causes,
    };
    let capture_first = format!("{body}; f(); quote <- identity; f()");
    let evaluation_first = format!("quote <- identity; {body}; f(); quote <- 1L; f()");
    let rows: [(String, Observed); 3] = [
        (
            capture_first.clone(),
            disputed(vec![(
                "LazyShadow",
                offset(&capture_first, "quote <- identity"),
            )]),
        ),
        (
            evaluation_first.clone(),
            disputed(vec![(
                "ConflictingArgumentTreatment",
                offset(&evaluation_first, "quote(source"),
            )]),
        ),
        (format!("{body}; f()"), Observed {
            reads: vec![(false, 0)],
            written: vec![],
            also_captured: vec![],
            causes: vec![],
        }),
    ];
    for (main, expected) in rows {
        let mut db = TestDb::new();
        let actual = observed(&mut db, &main, "x");
        assert_eq!((main.as_str(), actual), (main.as_str(), expected));
    }
}

pub(super) fn offset(main: &str, needle: &str) -> usize {
    let Some(start) = main.find(needle) else {
        panic!("Missing {needle}")
    };
    start
}

/// `same` evaluates `x` in the caller, `quoter` captures it, and `rej`
/// declares one formal, so its match rejects the call.
fn choice_db() -> TestDb {
    let mut db = TestDb::new();
    add_stub(
        &mut db,
        "same",
        "f <- function(x, y) declare(oak({ Eval(.(substitute(x)), envir = .(parent.frame())) }))",
    );
    add_stub(
        &mut db,
        "quoter",
        "f <- function(x, y) declare(oak({ .(substitute(x)) }))",
    );
    add_stub(
        &mut db,
        "rej",
        "f <- function(x) declare(oak({ .(substitute(x)) }))",
    );
    install_library(&mut db, &[
        ("same", "export(f)", None, ""),
        ("quoter", "export(f)", None, ""),
        ("rej", "export(f)", None, ""),
    ]);
    db
}

/// The first choice whose match accepts the call supplies the treatment.
/// A rejected choice only adds doubt, and neither it nor the written
/// reading establishes a capture against an evaluation.
#[test]
fn test_the_first_accepted_choice_supplies_the_treatment() {
    let run = "run <- function() { f(a <- 'a.R', b <- 1); source(a) }";
    let answer = |defs: usize| Observed {
        reads: vec![(false, defs)],
        written: vec![],
        also_captured: vec![],
        causes: vec![],
    };
    let call = offset(run, "f(a <- 'a.R', b <- 1)");
    let rows = [
        // A rejected choice gives no treatment, so the later live choice
        // supplies it, as when that choice is the only one. The written
        // capture makes the evaluation possible.
        (
            "library(rej); run(); library(same); run(); library(quoter)",
            answer(1),
        ),
        ("library(same); run(); library(quoter)", answer(1)),
        // Only an observed capture against an observed evaluation adds a
        // possible visit.
        ("library(same); run(); library(quoter); run()", Observed {
            reads: vec![(false, 1)],
            written: vec![],
            also_captured: vec![String::from("a <- 'a.R'")],
            causes: vec![("ConflictingArgumentTreatment", call)],
        }),
        // The observed capture supplies the treatment. The written
        // evaluation makes it uncertain, and an uncertain capture is not
        // visited.
        (
            "library(rej); run(); library(quoter); run(); library(same)",
            answer(0),
        ),
        // Neither a rejected choice nor a rejected written match evaluates
        // the actual or establishes a capture against an evaluation.
        ("library(rej); run(); library(quoter)", answer(0)),
        ("library(quoter); run(); library(rej)", answer(0)),
        // A rejection alone establishes no evaluation: the written live
        // treatment stays possible.
        ("library(rej); run(); library(same)", answer(1)),
    ];
    for (calls, expected) in rows {
        let main = format!("{run}; {calls}");
        let mut db = choice_db();
        let actual = observed(&mut db, &main, "a");
        assert_eq!((calls, actual), (calls, expected));
    }
    // The written lookup alone gives the same answer when it selects the
    // capture and a possible attach supplies the evaluation.
    let main = format!("{run}; library(quoter); if (k) library(same)");
    let mut db = choice_db();
    assert_eq!(observed(&mut db, &main, "a"), answer(0));
}

/// At each private `source()` in the body, repeated calls to `f()` add
/// at most one possible import per file and name. An observation never
/// duplicates an import the body's own scan resolved or adds a `source()`
/// site of its own.
#[test]
fn test_observed_private_imports_are_kept_once_per_file() {
    // (body, imports in `f`'s scope, `source()` sites in `f`'s scope)
    let rows = [
        ("f <- function() { source(p, local = TRUE); y }", 0, 0),
        ("f <- function() { source(p, local = TRUE); y }; f()", 2, 0),
        (
            "f <- function() { source(p, local = TRUE); y }; f(); f()",
            2,
            0,
        ),
        (
            "f <- function() { source(p, local = TRUE); y }; f(); p <- 'b.R'; f()",
            3,
            0,
        ),
        // In a loop of the body, an evaluation resolves no path from the
        // variable `p`, so it observes no file there. A literal path in a
        // loop resolves in both scans, and the observation adds nothing to
        // the ordinary import.
        (
            "f <- function() { for (i in 1:2) source(p, local = TRUE); y }; f(); f()",
            0,
            0,
        ),
        (
            "f <- function() { for (i in 1:2) source('a.R', local = TRUE); y }; f(); f()",
            2,
            1,
        ),
        (
            "f <- function() { source('a.R', local = TRUE); y }; f()",
            2,
            1,
        ),
        // One evaluation that sources the same file twice at one call
        // observes it once.
        (
            "paths <- c('a.R', 'a.R'); f <- function() { targets::tar_source(paths, envir = environment()); y }; f()",
            2,
            0,
        ),
    ];
    let mut actual = Vec::new();
    for (body, _, _) in rows {
        let main = format!("p <- 'a.R'; {body}");
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[
            ("w/main.R", &main),
            ("w/a.R", "y <- 7L\nw <- 1L\n"),
            ("w/b.R", "y <- 9L\n"),
        ]);
        let index = files[0].semantic_index(&db);
        let Some(scope) = index
            .scope_ids()
            .find(|&scope| index.scope(scope).kind() == ScopeKind::Function)
        else {
            panic!("No function scope in {main}");
        };
        let imports = index
            .definitions(scope)
            .iter()
            .filter(|(_, def)| matches!(def.kind(), DefinitionKind::Import { .. }))
            .count();
        let sites = index
            .semantic_calls()
            .iter()
            .filter(|call| {
                call.scope() == scope && matches!(call.kind(), SemanticCallKind::Source { .. })
            })
            .count();
        actual.push((body, imports, sites));
    }
    assert_eq!(actual, rows);
}

/// The imports observed at a `source()` in the body are defined in the order
/// the calls first sourced each file, whatever the file names. Sourcing
/// `b.R` again adds nothing.
#[test]
fn test_observed_private_imports_keep_the_order_first_sourced() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        (
            "w/main.R",
            "f <- function() { source(p, local = TRUE); y }; p <- 'b.R'; f(); p <- 'a.R'; f(); p <- 'b.R'; f()",
        ),
        ("w/a.R", "y <- 7L\nw <- 1L\n"),
        ("w/b.R", "y <- 9L\n"),
    ]);
    let index = files[0].semantic_index(&db);
    let imports: Vec<String> = index
        .scope_ids()
        .flat_map(|scope| index.definitions(scope).iter())
        .filter_map(|(_, def)| match def.kind() {
            DefinitionKind::Import { file, name, .. } => {
                let path = file.path();
                let base = path.rsplit('/').next().unwrap_or(path);
                Some(format!("{base}:{name}"))
            },
            _ => None,
        })
        .collect();
    assert_eq!(imports, vec!["b.R:y", "a.R:w", "a.R:y"]);
}

/// The inherited-shadow lints of `main.R` when `outer.R` sources it, as
/// the callee and the text of the call each lint highlights. `mask`
/// exports an ordinary `c()`, `msrc` an ordinary `source()`, `other` only
/// `x`, and `samec` a `c()` declared as `base::c()` is. `attach.R`
/// attaches `mask` and `attach_src.R` attaches `msrc`.
pub(super) fn shadow_lints(outer: &str, main: &str) -> Vec<String> {
    let mut db = TestDb::new();
    add_stub(
        &mut db,
        "samec",
        "c <- function(..., recursive = FALSE, use.names = TRUE) {\n    declare(oak({\n        Returns(Combine(\n            ...,\n            recursive = .(recursive),\n            use.names = .(use.names)\n        ))\n    }))\n}\n",
    );
    install_library(&mut db, &[
        ("mask", "export(c)", Some("c <- function(...) 'b.R'"), ""),
        (
            "msrc",
            "export(source)",
            Some("source <- function(...) NULL"),
            "",
        ),
        ("other", "export(x)", Some("x <- 1"), ""),
        (
            "samec",
            "export(c)",
            Some("c <- function(..., recursive = FALSE, use.names = TRUE) NULL"),
            "",
        ),
    ]);
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/outer.R", outer),
        ("w/a.R", ""),
        ("w/attach.R", "library(mask)\n"),
        ("w/attach_src.R", "library(msrc)\n"),
    ]);
    inherited_shadow_diagnostics(&db, files[0])
        .iter()
        .map(|shadow| {
            let range = shadow.range();
            let call = &main[usize::from(range.start())..usize::from(range.end())];
            format!("{}@{call}", shadow.callee())
        })
        .collect()
}

/// `(outer.R, main.R with the helper, main.R with the same code written
/// directly, lints of both)`.
pub(super) type LintRow = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

/// Check that each helper row lints exactly what its direct row lints.
pub(super) fn assert_lints_match_direct(rows: &[LintRow]) {
    let mut mismatches = Vec::new();
    for &(outer, helper, direct, expected) in rows {
        let actual = (shadow_lints(outer, helper), shadow_lints(outer, direct));
        if actual.0 != expected || actual.1 != expected {
            mismatches.push((helper, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

pub(super) const OUTER_C: &str = "c <- function(...) 'b.R'\nbase::source('main.R')\n";
const OUTER_SOURCE: &str = "source <- identity\nbase::source('main.R')\n";
pub(super) const OUTER_MASK: &str = "library(mask)\nbase::source('main.R')\n";
const OUTER_MASK_AFTER: &str = "base::source('main.R')\nlibrary(mask)\n";
const OUTER_MSRC: &str = "library(msrc)\nbase::source('main.R')\n";
const OUTER_MSRC_AFTER: &str = "base::source('main.R')\nlibrary(msrc)\n";

/// A value that a helper call consumes keeps the lookups that produced it
/// where they ran. Here `c()` runs at the top level of `main.R`, so the
/// lint highlights that call, as it does when `source(p)` is written
/// directly, and whatever the number of calls.
#[test]
fn test_a_helper_call_lints_a_consumed_value_where_it_was_produced() {
    let c_lint: &[&str] = &["c@c('a.R')"];
    let rows: &[LintRow] = &[
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() source(p)\nf()\n",
            "p <- c('a.R')\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() source(p)\nf()\nf()\n",
            "p <- c('a.R')\nsource(p)\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() source(p)\nf()\nsource(p)\n",
            "p <- c('a.R')\nsource(p)\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() source(p)\n",
            "p <- c('a.R')\n",
            &[],
        ),
        // A later rebinding of `c` doesn't change the lookup that ran.
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() source(p)\nf()\nc <- function(...) 'z.R'\n",
            "p <- c('a.R')\nsource(p)\nc <- function(...) 'z.R'\n",
            c_lint,
        ),
        (
            OUTER_C,
            "c <- base::c\np <- c('a.R')\nf <- function() source(p)\nf()\n",
            "c <- base::c\np <- c('a.R')\nsource(p)\n",
            &[],
        ),
        (
            OUTER_MASK,
            "p <- c('a.R')\nf <- function() source(p)\nf()\n",
            "p <- c('a.R')\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_MASK_AFTER,
            "p <- c('a.R')\nf <- function() source(p)\nf()\n",
            "p <- c('a.R')\nsource(p)\n",
            &[],
        ),
        // An attach in the helper doesn't change a lookup that ran before
        // the call.
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() { library(other); source(p) }\nf()\n",
            "p <- c('a.R')\nlibrary(other)\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_C,
            "p <- c('a.R')\nf <- function() { library(mask); source(p) }\nf()\n",
            "p <- c('a.R')\nlibrary(mask)\nsource(p)\n",
            c_lint,
        ),
    ];
    assert_lints_match_direct(rows);
}

/// Compare a lookup in the body at `f()` only when the attaches at `f()`
/// still apply. An earlier attach inside the helper can prevent that
/// comparison. The lint highlights the inner call, not `f()`.
#[test]
fn test_a_helper_call_lints_a_lookup_in_its_body_where_the_call_runs() {
    let source_lint: &[&str] = &["source@source(p)"];
    let c_lint: &[&str] = &["c@c(path)"];
    let rows: &[LintRow] = &[
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() source(p)\nf()\n",
            "p <- 'a.R'\nsource(p)\n",
            source_lint,
        ),
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() source(p)\nf()\nf()\n",
            "p <- 'a.R'\nsource(p)\n",
            source_lint,
        ),
        (
            OUTER_SOURCE,
            "f <- function() source('a.R')\nf()\n",
            "source('a.R')\n",
            &["source@source('a.R')"],
        ),
        // A local binding in the body decides the lookup in every context.
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() { source <- base::source; source(p) }\nf()\n",
            "p <- 'a.R'\nsource <- base::source\nsource(p)\n",
            &[],
        ),
        // `source` is still unbound in `main.R` when `f()` runs.
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() source(p)\nf()\nsource <- function(...) NULL\n",
            "p <- 'a.R'\nsource(p)\nsource <- function(...) NULL\n",
            source_lint,
        ),
        (
            OUTER_MSRC,
            "p <- 'a.R'\nf <- function() source(p)\nf()\n",
            "p <- 'a.R'\nsource(p)\n",
            source_lint,
        ),
        // `msrc` is attached only after `f()` has run.
        (
            OUTER_MSRC_AFTER,
            "p <- 'a.R'\nf <- function() source(p)\nf()\n",
            "p <- 'a.R'\nsource(p)\n",
            &[],
        ),
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            c_lint,
        ),
        // Only an attach before `c(path)` can change that lookup.
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { library(mask); p <- c(path); source(p) }\nf()\n",
            "path <- 'a.R'\nlibrary(mask)\np <- c(path)\nsource(p)\n",
            &[],
        ),
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { p <- c(path); library(mask); source(p) }\nf()\n",
            "path <- 'a.R'\np <- c(path)\nlibrary(mask)\nsource(p)\n",
            c_lint,
        ),
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { source('attach.R'); p <- c(path); source(p) }\nf()\n",
            "path <- 'a.R'\nsource('attach.R')\np <- c(path)\nsource(p)\n",
            &[],
        ),
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { if (k) library(mask); p <- c(path); source(p) }\nf()\n",
            "path <- 'a.R'\nif (k) library(mask)\np <- c(path)\nsource(p)\n",
            &[],
        ),
        // Only the first call runs before `mask` is attached in `main.R`.
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { p <- c(path); source(p) }\nf()\nlibrary(mask)\nf()\n",
            "path <- 'a.R'\np <- c(path)\nsource(p)\nlibrary(mask)\n",
            c_lint,
        ),
        (
            OUTER_MSRC,
            "p <- 'a.R'\nf <- function() { library(msrc); source(p) }\nf()\n",
            "p <- 'a.R'\nlibrary(msrc)\nsource(p)\n",
            &[],
        ),
        (
            OUTER_MSRC,
            "p <- 'a.R'\nf <- function() { source('attach_src.R'); source(p) }\nf()\n",
            "p <- 'a.R'\nsource('attach_src.R')\nsource(p)\n",
            &["source@source('attach_src.R')"],
        ),
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() { if (k) library(msrc); source(p) }\nf()\n",
            "p <- 'a.R'\nif (k) library(msrc)\nsource(p)\n",
            &[],
        ),
        // A possible attach that no branch witnesses.
        (
            OUTER_MASK,
            "path <- 'a.R'\nf <- function() { while (k) library(mask); p <- c(path); source(p) }\nf()\n",
            "path <- 'a.R'\nwhile (k) library(mask)\np <- c(path)\nsource(p)\n",
            &[],
        ),
        // A possible attach of a package that can't supply `c`. The later
        // rebinding keeps the written body's own lint out of the rows.
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { if (k) library(other); p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\nif (k) library(other)\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            c_lint,
        ),
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { while (k) library(other); p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\nwhile (k) library(other)\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            c_lint,
        ),
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() { if (k) library(other); source(p) }\nf()\nsource <- function(...) NULL\n",
            "p <- 'a.R'\nif (k) library(other)\nsource(p)\nsource <- function(...) NULL\n",
            source_lint,
        ),
    ];
    assert_lints_match_direct(rows);
}

/// `(outer.R, main.R with the helper, main.R with the same code written
/// directly, lints with the helper, lints of the direct code)`.
type MissRow = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

/// A definite attach in the helper changes the search path, so Oak skips
/// the comparison at the helper call. This misses a lint that direct code
/// reports even when the package doesn't supply the name (`other`) or
/// supplies a function with the same treatment (`samec`). A later rebinding
/// of `c` or `source` suppresses the body's separate lint. Without that
/// rebinding the body still reports it.
///
/// Possible attaches agree with direct code. `other` can't affect the
/// lookup, and a possible `samec` leaves no single baseline in either case.
#[test]
fn test_a_helper_call_misses_a_lint_when_its_own_attaches_change_the_view() {
    let rows: &[MissRow] = &[
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { library(other); p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\nlibrary(other)\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            &[],
            &["c@c(path)"],
        ),
        (
            OUTER_SOURCE,
            "p <- 'a.R'\nf <- function() { library(other); source(p) }\nf()\nsource <- function(...) NULL\n",
            "p <- 'a.R'\nlibrary(other)\nsource(p)\nsource <- function(...) NULL\n",
            &[],
            &["source@source(p)"],
        ),
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { library(samec); p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\nlibrary(samec)\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            &[],
            &["c@c(path)"],
        ),
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { library(other); p <- c(path); source(p) }\nf()\n",
            "path <- 'a.R'\nlibrary(other)\np <- c(path)\nsource(p)\n",
            &["c@c(path)"],
            &["c@c(path)"],
        ),
        (
            OUTER_C,
            "path <- 'a.R'\nf <- function() { if (k) library(samec); p <- c(path); source(p) }\nf()\nc <- function(...) 'z.R'\n",
            "path <- 'a.R'\nif (k) library(samec)\np <- c(path)\nsource(p)\nc <- function(...) 'z.R'\n",
            &[],
            &[],
        ),
    ];
    let mut actual = Vec::new();
    for &(outer, helper, direct, ..) in rows {
        actual.push((
            outer,
            helper,
            direct,
            shadow_lints(outer, helper),
            shadow_lints(outer, direct),
        ));
    }
    let expected: Vec<_> = rows
        .iter()
        .map(|&(outer, helper, direct, helper_lints, direct_lints)| {
            (
                outer,
                helper,
                direct,
                helper_lints
                    .iter()
                    .map(|lint| lint.to_string())
                    .collect::<Vec<_>>(),
                direct_lints
                    .iter()
                    .map(|lint| lint.to_string())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(actual, expected);
}
