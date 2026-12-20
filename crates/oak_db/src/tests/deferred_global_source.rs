//! A global `source()` in a function body of a script writes the global
//! frame when the body runs. The body's own analysis sees those writes
//! where it reads the global binding, without publishing them to the
//! script's top level or to unrelated functions.

use biome_rowan::TextSize;
use oak_index_vec::Idx;
use oak_semantic::ScopeId;
use salsa::Setter;

use crate::test_path::file_path;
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
    let root = workspace_root(&*db, "w");
    let files: Vec<File> = std::iter::once(("w/main.R", main))
        .chain(SOURCED.iter().copied())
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
