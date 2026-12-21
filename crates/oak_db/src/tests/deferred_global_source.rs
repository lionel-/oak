//! A global `source()` in a function body of a script writes the global
//! frame when the body runs. The body's own analysis sees those writes
//! where it reads the global binding, without publishing them to the
//! script's top level or to unrelated functions.

use biome_rowan::TextSize;
use oak_index_vec::Idx;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::ScopeId;
use salsa::Setter;

use crate::test_path::file_path;
use crate::tests::helper_invocation::offset;
use crate::tests::source_call_view::definition_line;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::VisibleBinding;

const SOURCED: &[(&str, &str)] = &[
    ("w/set.R", "p <- 'b.R'\n"),
    ("w/old.R", "p <- 'a.R'\n"),
    ("w/b.R", "b <- 1\n"),
    ("w/c.R", "c <- 1\n"),
];

fn scripts(db: &mut TestDb, main: &str) -> File {
    scripts_with(db, main, SOURCED)
}

fn scripts_with(db: &mut TestDb, main: &str, sourced: &[(&str, &str)]) -> File {
    let root = workspace_root(&*db, "w");
    let files: Vec<File> = std::iter::once(("w/main.R", main))
        .chain(sourced.iter().copied())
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
    files[0]
}

/// The paths of `main`'s `source()` sites, in walk order.
fn paths(main: &str) -> Vec<String> {
    let mut db = TestDb::new();
    let file = scripts(&mut db, main);
    file.source_sites(&db)
        .iter()
        .map(|site| site.path().to_string())
        .collect()
}

/// A body that imports `p` globally supplies it to a later `source(p)` in
/// the same body. A local binding of `p` hides the import, and a binding in
/// a function between the body and the script hides it from the body too,
/// so the scan withholds the path there.
#[test]
fn test_a_global_import_in_a_body_supplies_a_later_path_in_that_body() {
    let set = || String::from("set.R");
    let rows: Vec<(&str, Vec<String>)> = vec![
        ("run <- function() { source('set.R'); source(p) }", vec![
            set(),
            "b.R".into(),
        ]),
        (
            "p <- 'x.R'; run <- function() { source('set.R'); source(p) }",
            vec![set(), "b.R".into()],
        ),
        (
            "run <- function() { p <- 'c.R'; source('set.R'); source(p) }",
            vec![set(), "c.R".into()],
        ),
        (
            "run <- function() { source('set.R'); p <- 'c.R'; source(p) }",
            vec![set(), "c.R".into()],
        ),
        // The local and the import agree on every path.
        (
            "run <- function() { if (k) p <- 'b.R'; source('set.R'); source(p) }",
            vec![set(), "b.R".into()],
        ),
        // Known limit: neither frame binds `p` on every path, so the scan
        // finds no exact value even though both strings agree.
        (
            "run <- function() { if (k) p <- 'b.R' else source('set.R'); source(p) }",
            vec![set()],
        ),
        (
            "run <- function() { if (k) p <- 'c.R'; source('set.R'); source(p) }",
            vec![set()],
        ),
        (
            "run <- function() { local({ source('set.R') }); source(p) }",
            vec![set(), "b.R".into()],
        ),
        (
            "run <- function() { if (k) return(); source('set.R'); source(p) }",
            vec![set(), "b.R".into()],
        ),
        // The scan doesn't trust a value carried out of a loop, as at top
        // level (see the last row).
        (
            "run <- function() { repeat { source('set.R'); break }; source(p) }",
            vec![set()],
        ),
        (
            "run <- function() { while (k) { source(p); source('set.R') } }",
            vec![set()],
        ),
        (
            "run <- function() { source('old.R'); if (k) source('set.R'); source(p) }",
            vec!["old.R".into(), set()],
        ),
        // A helper defined and called in the body writes the global frame
        // at the call.
        (
            "run <- function() { f <- function() source('set.R'); f(); source(p) }",
            vec![set(), set(), "b.R".into()],
        ),
        (
            "run <- function() { local({ f <- function() source('set.R'); f() }); source(p) }",
            vec![set(), set(), "b.R".into()],
        ),
        // A function between the body and the script binds `p`, earlier or
        // later than the body, so the body's read of `p` finds that binding.
        (
            "run <- function() { p <- 'c.R'; child <- function() { source('set.R'); source(p) } }",
            vec![set()],
        ),
        (
            "run <- function() { child <- function() { source('set.R'); source(p) }; p <- 'c.R' }",
            vec![set()],
        ),
        // A delayed write may change the global `p` before the read.
        (
            "run <- function() { source('set.R'); source(p) }; g <- function() p <<- 'c.R'",
            vec![set()],
        ),
        // Neither a sibling function nor the script's top level sees the import.
        (
            "other <- function() source('set.R'); run <- function() source(p)",
            vec![set()],
        ),
        ("run <- function() source('set.R'); source(p)", vec![set()]),
        ("repeat { source('set.R'); break }; source(p)", vec![set()]),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in rows {
        let actual = paths(main);
        if actual != expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// The bindings of `p` visible at the first `^` in `marked`, as the file
/// and scope of each definition, `main` for the script and `set` for
/// `set.R`. `None` if `p` is not visible.
fn visible_p(marked: &str) -> Option<Vec<String>> {
    let offset = marked.find('^').unwrap();
    let main = marked.replace('^', "");
    let mut db = TestDb::new();
    let file = scripts(&mut db, &main);
    let visible = file.visible_names_at(&db, TextSize::from(offset as u32));
    let entries: Vec<_> = visible
        .entries
        .iter()
        .filter(|entry| entry.name.text(&db) == "p")
        .collect();
    let [entry] = entries.as_slice() else {
        assert!(entries.is_empty());
        return None;
    };
    Some(
        entry
            .bindings
            .iter()
            .map(|binding| match binding {
                VisibleBinding::Definition { definition, .. } => {
                    let owner = if definition.file(&db) == file {
                        "main"
                    } else {
                        "set"
                    };
                    format!("{owner}@{}", definition.scope(&db).index())
                },
                VisibleBinding::PackageExport { .. } => String::from("package"),
            })
            .collect(),
    )
}

/// Code that runs in the importing body sees the import among the
/// script's names. Code elsewhere doesn't, and a nearer binding comes
/// first.
#[test]
fn test_a_global_import_in_a_body_is_visible_only_where_that_body_runs() {
    let set = || Some(vec![String::from("set@0")]);
    let main =
        "run <- function() { source('set.R'); p; child <- function() p }; other <- function() p\n";
    let at = |needle: &str, nth: usize| {
        let (start, _) = main.match_indices(needle).nth(nth).unwrap();
        format!("{}^{}", &main[..start], &main[start..])
    };
    let rows = [
        (at("p;", 0), set()),
        (at("p }", 0), set()),
        (at("p\n", 0), None),
        (format!("{main}^"), None),
        (
            String::from(
                "run <- function() { local(source('set.R')); ^p }; other <- function() p\n",
            ),
            set(),
        ),
        (
            String::from(
                "outer <- function() { p <- 1; run <- function() { source('set.R'); ^p } }\n",
            ),
            Some(vec![String::from("main@1"), String::from("set@0")]),
        ),
        (
            String::from("p <- 1\nrun <- function() { source('set.R'); source('set.R'); ^p }\n"),
            Some(vec![String::from("set@0"), String::from("main@0")]),
        ),
    ];
    let mut mismatches = Vec::new();
    for (marked, expected) in rows {
        let actual = visible_p(&marked);
        if actual != expected {
            mismatches.push((marked, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// The import is not a binding of the script: neither its exports nor the
/// names visible at its top level include it.
#[test]
fn test_a_global_import_in_a_body_is_not_a_binding_of_the_script() {
    let mut db = TestDb::new();
    let main = "p <- 1\nrun <- function() source('set.R')\n";
    let file = scripts(&mut db, main);

    let mut exports: Vec<&str> = file.exports(&db).iter().map(|(name, _)| name).collect();
    exports.sort();
    assert_eq!(exports, vec!["p", "run"]);
    assert_eq!(file.exports(&db).get("p").map(<[_]>::len), Some(1));

    let index = file.semantic_index(&db);
    let names: Vec<&str> = index
        .scope_bindings(ScopeId::from(0))
        .map(|(_, def)| index.symbols(ScopeId::from(0)).symbol(def.symbol()).name())
        .collect();
    assert_eq!(names, vec!["p", "run"]);

    let visible = file.visible_names_at(&db, TextSize::of(main));
    let entry = visible
        .entries
        .iter()
        .find(|entry| entry.name.text(&db) == "p")
        .unwrap();
    let definitions = entry
        .bindings
        .iter()
        .filter(|binding| matches!(binding, VisibleBinding::Definition { .. }))
        .count();
    assert_eq!(definitions, 1);
}

/// The body's own scan enters `g('set.R')` and imports `set.R` there.
/// `f()` observes the same import at that call, through `g()`. The
/// observation adds no second import of `p` from `set.R` at the call.
#[test]
fn test_an_observed_import_through_an_entered_helper_adds_no_second_import() {
    let mut db = TestDb::new();
    let main = "f <- function() { g <- function(x) source(x); source('old.R'); g('set.R'); source(p) }; f()\n";
    let file = scripts(&mut db, main);
    assert_eq!(imports_at(&db, file, main, "g('set.R')"), vec!["set.R:p"]);
}

/// `g()` sources `set.R` three times, and `f()` runs twice. The written
/// `g(x)` in `f` keeps one possible import of `set.R`.
#[test]
fn test_an_observed_import_through_a_written_call_is_kept_once() {
    let mut db = TestDb::new();
    let main = "g <- function(x) { source(x); source(c(x, x)) }; f <- function(x) { g(x); NULL }; f('set.R'); f('set.R')\n";
    let file = scripts(&mut db, main);
    assert_eq!(imports_at(&db, file, main, "g(x)"), vec!["set.R:p"]);
}

/// `a.R` binds `y` and `z`, `b.R` and `c.R` overwrite one each, and `d.R`
/// binds both.
const REPEATED: &[(&str, &str)] = &[
    ("w/a.R", "y <- 7\nz <- 17\n"),
    ("w/b.R", "y <- 9\n"),
    ("w/c.R", "z <- 19\n"),
    ("w/d.R", "y <- 1\nz <- 2\n"),
];

/// `g()` sources `a.R` again after `b.R` for `f('a.R')`, so `a.R`'s `y`
/// reaches the end of `g()`, as it does when `k` is true in the second
/// row. The body's own scan enters `g(x)` without knowing `x`, and there
/// `b.R` replaces `a.R`'s `y`. The written `g(x)` keeps `a.R`'s `y` as a
/// possible import, but not its `z`, which the body's own scan already
/// imports from `a.R` at the end of `g()`. Without a final `source(x)`,
/// both runs end with `b.R`'s `y`, and `a.R`'s `y` doesn't come back.
#[test]
fn test_an_observed_import_that_reaches_the_exit_survives_a_repeated_source() {
    let rows = [
        (
            "f <- function(x) { g <- function(x) { source('a.R'); source('b.R'); source(x) }; g(x); y }; f('a.R')\n",
            vec!["a.R:y", "a.R:z", "b.R:y", "a.R:y"],
        ),
        (
            "f <- function(x) { g <- function(x) { source('a.R'); source('b.R'); if (k) source(x) }; g(x); y }; f('a.R')\n",
            vec!["a.R:y", "a.R:z", "b.R:y", "a.R:y"],
        ),
        (
            "f <- function(x) { g <- function(x) { source('a.R'); source('b.R') }; g(x); y }; f('a.R')\n",
            vec!["a.R:y", "a.R:z", "b.R:y"],
        ),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in rows {
        let mut db = TestDb::new();
        let file = scripts_with(&mut db, main, REPEATED);
        let actual = imports_at(&db, file, main, "g(x)");
        if actual != expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::<(&str, Vec<String>)>::new());
}

/// `f('b.R')` ends `g()` with `b.R`'s `y` and `a.R`'s `z`, and `f('c.R')`
/// with `a.R`'s `y` and `c.R`'s `z`. The body of `f` doesn't enter `g()`,
/// defined outside it, so only the observations supply imports at the
/// written `g(x)`. It keeps both names of `a.R`, whichever run comes
/// first. Files and names appear in the order first seen at the exit of
/// `g()`.
#[test]
fn test_an_observed_import_keeps_every_name_that_reaches_the_exit() {
    let program = |first: &str, second: &str| {
        format!(
            "g <- function(x) {{ source('a.R'); source(x) }}\nf <- function(x) {{ source('d.R'); g(x); y; z }}\nf('{first}'); f('{second}')\n"
        )
    };
    for (first, second, expected) in [
        ("b.R", "c.R", ["a.R:z", "a.R:y", "b.R:y", "c.R:z"]),
        ("c.R", "b.R", ["a.R:y", "a.R:z", "c.R:z", "b.R:y"]),
    ] {
        let main = program(first, second);
        let mut db = TestDb::new();
        let file = scripts_with(&mut db, &main, REPEATED);
        assert_eq!(imports_at(&db, file, &main, "g(x)"), expected);
    }
}

/// `g()` sources `b.R` first, but sourcing it again replaces that `y`. The
/// first import to reach the exit is `z` from `c.R`, so `c.R` comes first at
/// the written `g()`.
#[test]
fn test_observed_files_follow_the_order_their_imports_reach_the_exit() {
    let mut db = TestDb::new();
    let main = "g <- function() { source('b.R'); source('c.R'); source('b.R') }\nf <- function() { g(); y; z }\nf()\n";
    let file = scripts_with(&mut db, main, REPEATED);
    assert_eq!(imports_at(&db, file, main, "g();"), vec!["c.R:z", "b.R:y"]);
}

/// The `z <<- 0` between the two `source()` calls of `g()` is a write of
/// the evaluation that imports nothing. `f('b.R')` ends `g()` with `a.R`'s
/// `z`, the `<<-` and `b.R`'s `y`, and `f('c.R')` with `a.R`'s `y` and
/// `c.R`'s `z`. The written `g(x)` keeps the imports among them, and
/// neither `d.R`, sourced before `g()` was entered, nor the replaced name
/// of `a.R`.
#[test]
fn test_an_observed_import_after_a_deferred_write_reaches_the_exit() {
    let program = |path: &str| {
        format!(
            "g <- function(x) {{ source('a.R'); z <<- 0; source(x) }}\nf <- function(x) {{ source('d.R'); g(x); y; z }}\nf('{path}')\n"
        )
    };
    let rows = [
        ("b.R", vec!["a.R:z", "b.R:y"]),
        ("c.R", vec!["a.R:y", "c.R:z"]),
    ];
    let mut mismatches = Vec::new();
    for (path, expected) in rows {
        let main = program(path);
        let mut db = TestDb::new();
        let file = scripts_with(&mut db, &main, REPEATED);
        let actual = imports_at(&db, file, &main, "g(x)");
        if actual != expected {
            mismatches.push((path, actual));
        }
    }
    assert_eq!(mismatches, Vec::<(&str, Vec<String>)>::new());
}

/// `f()` calls `g()` and then `h()`. Only `g()` imports `y` and `z` from
/// `a.R`. Even when those bindings reach the end of `h()`, the index must
/// not record them as imports at the call to `h()`.
///
/// The read after `h()` always finds `z` from `a.R`. In the first four
/// rows, the scan of `f` treats observed imports as possible writes, so
/// `y` from `a.R` remains a candidate even when `h()` sources `b.R`. In
/// the last row, the scan enters both helpers and `b.R` replaces `y`.
#[test]
fn test_an_observed_import_belongs_to_the_nested_call_that_made_it() {
    let written = |h: &str| {
        (
            format!(
                "g <- function(x) source(x)\nh <- {h}\nf <- function(x, other) {{ g(x); h(other); y; z }}\nf('a.R', 'b.R')\n"
            ),
            ["g(x)", "h(other)"],
        )
    };
    let (a_y, b_y, a_z) = ("a.R: y <- 7", "b.R: y <- 9", "a.R: z <- 17");
    let rows = [
        (
            written("function(x) source(x)"),
            vec!["b.R:y"],
            vec![a_y, b_y],
        ),
        (written("function(x) NULL"), vec![], vec![a_y]),
        (
            written("function(x) { return(NULL); source(x) }"),
            vec![],
            vec![a_y],
        ),
        (
            written("function(x) { if (k) return(NULL); source(x) }"),
            vec!["b.R:y"],
            vec![a_y, b_y],
        ),
        (
            (
                String::from(
                    "f <- function() { g <- function(x) source(x); h <- function(x) source(x); g('a.R'); h('b.R'); y; z }\nf()\n",
                ),
                ["g('a.R')", "h('b.R')"],
            ),
            vec!["b.R:y"],
            vec![b_y],
        ),
    ];
    let mut mismatches = Vec::new();
    for ((main, [first, second]), at_second, y) in rows {
        let mut db = TestDb::new();
        let file = scripts_with(&mut db, &main, REPEATED);
        let read = |needle: &str| -> Vec<String> {
            let read = offset(&main, needle) + "; ".len();
            let mut lines: Vec<String> = file
                .resolve_at(&db, TextSize::from(read as u32))
                .into_iter()
                .map(|definition| definition_line(&db, definition))
                .collect();
            lines.sort();
            lines
        };
        let actual = [
            imports_at(&db, file, &main, first),
            imports_at(&db, file, &main, second),
            read("; y; z"),
            read("; z }"),
        ];
        if actual != [vec!["a.R:y", "a.R:z"], at_second, y, vec![a_z]] {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// One directory load sources many files. The written `g(d)` in `f`
/// keeps a possible import of each, in load order.
#[test]
fn test_an_observed_directory_load_through_a_written_call_keeps_every_file() {
    let mut db = TestDb::new();
    let main = "g <- function(d) sourceDir(d); f <- function(d) { g(d); NULL }; f('R')\n";
    let root = workspace_root(&db, "w");
    let loaded: Vec<(String, String)> = (0..40)
        .map(|i| (format!("w/R/f{i:02}.R"), format!("v{i:02} <- {i}\n")))
        .collect();
    let files: Vec<File> = std::iter::once(("w/main.R".to_string(), main.to_string()))
        .chain(loaded)
        .map(|(path, text)| {
            File::new(
                &db,
                file_path(&path),
                FileRevision::zero(),
                Some(text),
                None,
            )
        })
        .collect();
    root.set_scripts(&mut db).to(files.clone());
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    let expected: Vec<String> = (0..40).map(|i| format!("f{i:02}.R:v{i:02}")).collect();
    assert_eq!(imports_at(&db, files[0], main, "g(d)"), expected);
}

/// The imports defined at the first `needle` in `main`, as `file:name`.
fn imports_at(db: &TestDb, file: File, main: &str, needle: &str) -> Vec<String> {
    let call = TextSize::from(offset(main, needle) as u32);
    let index = file.semantic_index(db);
    index
        .scope_ids()
        .flat_map(|scope| index.definitions(scope).iter())
        .map(|(_, def)| def)
        .filter(|def| def.range().start() == call)
        .filter_map(|def| match def.kind() {
            DefinitionKind::Import { file, name, .. } => {
                let path = file.path();
                let base = path.rsplit('/').next().unwrap_or(path);
                Some(format!("{base}:{name}"))
            },
            _ => None,
        })
        .collect()
}

/// Scanning `run()` resolves `source(path)` to `set.R` at `f()`. The
/// global view of `run()` gets the import, and the view of `f()` gets a
/// possible import at `source(path)`. Nothing calls `run()`, so neither
/// import binds `p` at the script's top level.
#[test]
fn test_an_observed_global_import_is_not_a_binding_of_the_script() {
    let mut db = TestDb::new();
    let main = "run <- function() { path <- 'set.R'; f <- function() { source('old.R'); source(path); source(p) }; f() }\n";
    let file = scripts(&mut db, main);

    let exports: Vec<&str> = file.exports(&db).iter().map(|(name, _)| name).collect();
    assert_eq!(exports, vec!["run"]);

    let index = file.semantic_index(&db);
    let names: Vec<&str> = index
        .scope_bindings(ScopeId::from(0))
        .map(|(_, def)| index.symbols(ScopeId::from(0)).symbol(def.symbol()).name())
        .collect();
    assert_eq!(names, vec!["run"]);
    assert_eq!(visible_p(&format!("{main}^")), None);
}
