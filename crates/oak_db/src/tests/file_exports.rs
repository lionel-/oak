use std::collections::HashMap;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use salsa::Setter;

use crate::test_path::file_path;
use crate::tests::resolver::install_packages;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::ExportEntry;
use crate::ExportedSymbol;
use crate::ExportedSymbolKind;
use crate::File;
use crate::FileRevision;

/// Build a workspace root at `/w` populated with the given scripts.
/// Returns the file handles in the same order. Registers the root with
/// `WorkspaceRoots` so `file_by_path` finds the files.
fn setup_workspace(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| {
            File::new(
                db,
                file_path(name),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

fn entries(db: &TestDb, file: File) -> HashMap<String, Vec<ExportEntry>> {
    file.exports(db)
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_vec()))
        .collect()
}

#[test]
fn test_local_top_level_definitions_become_local_entries() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\nf <- function() 2\n")]);

    let map = entries(&db, files[0]);
    assert_eq!(map.len(), 2);
    assert_eq!(map.get("x"), Some(&vec![ExportEntry::Local]));
    assert_eq!(map.get("f"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_nested_definitions_are_not_exported() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "f <- function() { y <- 1; y }\n")]);

    let map = entries(&db, files[0]);
    assert_eq!(map.len(), 1);
    assert!(map.contains_key("f"));
    assert!(!map.contains_key("y"));
}

#[test]
fn test_source_call_to_unresolved_path_drops_forwarding() {
    let mut db = TestDb::new();
    // Only `a.R` is registered; `helpers.R` has no entry, so the
    // `source()` call produces no forwarding `Import`.
    let files = setup_workspace(&mut db, &[("w/a.R", "source(\"helpers.R\")\nx <- 1\n")]);

    let map = entries(&db, files[0]);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get("x"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_source_call_to_resolved_file_produces_import_entries() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "helper <- function() 1\n"),
        ("w/analysis.R", "source(\"helpers.R\")\nx <- 1\n"),
    ]);
    let helpers = files[0];
    let analysis = files[1];

    let map = entries(&db, analysis);
    assert_eq!(map.len(), 2);
    assert_eq!(map.get("x"), Some(&vec![ExportEntry::Local]));
    assert_eq!(
        map.get("helper"),
        Some(&vec![ExportEntry::Import {
            file: helpers,
            name: "helper".to_string(),
        }])
    );
}

#[test]
fn test_sourced_then_local_resolves_to_local() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "shared <- 1\n"),
        ("w/analysis.R", "source(\"helpers.R\")\nshared <- 2\n"),
    ]);
    let analysis = files[1];

    // The local `shared <- 2` runs after the `source()`, overwriting the
    // sourced binding. Only the local is in effect at end of file.
    let map = entries(&db, analysis);
    assert_eq!(map.get("shared"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_two_sources_of_same_name_keeps_last_forward() {
    let mut db = TestDb::new();

    // Both `b` and `c` define `dup`. R evaluates each `source()` in sequence,
    // so `c`'s assignment overwrites `b`'s. Only the `c` forward is in effect
    // at end of file.
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "dup <- 1\n"),
        ("w/c.R", "dup <- 2\n"),
        ("w/a.R", "source(\"b.R\")\nsource(\"c.R\")\n"),
    ]);
    let c = files[1];
    let a = files[2];

    let map = entries(&db, a);
    assert_eq!(
        map.get("dup"),
        Some(&vec![ExportEntry::Import {
            file: c,
            name: "dup".to_string(),
        }])
    );
}

#[test]
fn test_sources_then_local_resolves_to_local() {
    let mut db = TestDb::new();

    // sources first, then local. The local is the last assignment, so it
    // overwrites both sourced forwards and is the only binding in effect at
    // end of file.
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "dup <- 1\n"),
        ("w/c.R", "dup <- 2\n"),
        ("w/a.R", "source(\"b.R\")\nsource(\"c.R\")\ndup <- 3\n"),
    ]);
    let a = files[2];

    let map = entries(&db, a);
    assert_eq!(map.get("dup"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_source_local_source_resolves_to_last_source() {
    let mut db = TestDb::new();

    // Local in the middle, sources either side. Each statement assigns in
    // order; the last write (the `c` source) overwrites the rest, so only the
    // `c` forward is in effect at end of file.
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "dup <- 1\n"),
        ("w/c.R", "dup <- 2\n"),
        ("w/a.R", "source(\"b.R\")\ndup <- 3\nsource(\"c.R\")\n"),
    ]);
    let c = files[1];
    let a = files[2];

    let map = entries(&db, a);
    assert_eq!(
        map.get("dup"),
        Some(&vec![ExportEntry::Import {
            file: c,
            name: "dup".to_string(),
        }])
    );
}

#[test]
fn test_local_then_sources_resolves_to_last_source() {
    let mut db = TestDb::new();

    // Local first, sources later. The sources reassign in order, so the last
    // source (`c`) overwrites the rest and is the only binding in effect at
    // end of file.
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "dup <- 1\n"),
        ("w/c.R", "dup <- 2\n"),
        ("w/a.R", "dup <- 3\nsource(\"b.R\")\nsource(\"c.R\")\n"),
    ]);
    let c = files[1];
    let a = files[2];

    let map = entries(&db, a);
    assert_eq!(
        map.get("dup"),
        Some(&vec![ExportEntry::Import {
            file: c,
            name: "dup".to_string(),
        }])
    );
}

#[test]
fn test_repeated_local_with_source_resolves_to_last_local() {
    let mut db = TestDb::new();

    // Local, then a sourced forward of the same name, then a later local. The
    // last statement (`dup <- 3`) overwrites the rest, so only the local is in
    // effect at end of file.
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "dup <- 1\n"),
        ("w/a.R", "dup <- 2\nsource(\"b.R\")\ndup <- 3\n"),
    ]);
    let a = files[1];

    let map = entries(&db, a);
    assert_eq!(map.get("dup"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_if_else_source_and_local_keeps_both_entries() {
    let mut db = TestDb::new();

    // `source()` on one `if` arm, a local rebind on the other. Either arm could
    // run, so both the sourced forward and the local are in effect at end of
    // file. The firewall keeps both entries, in definition order.
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "shared <- 1\n"),
        (
            "w/analysis.R",
            "if (cond) source(\"helpers.R\") else shared <- 2\n",
        ),
    ]);
    let helpers = files[0];
    let analysis = files[1];

    let map = entries(&db, analysis);
    assert_eq!(
        map.get("shared"),
        Some(&vec![
            ExportEntry::Import {
                file: helpers,
                name: "shared".to_string(),
            },
            ExportEntry::Local,
        ])
    );
}

#[test]
fn test_source_call_inside_function_body_does_not_affect_top_level_exports() {
    let mut db = TestDb::new();

    // A function body's `source()` runs only when the function is
    // called; statically it injects into the function's runtime scope,
    // not into the file's top-level bindings.
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "injected <- 1\n"),
        ("w/a.R", "f <- function() source(\"helpers.R\")\n"),
    ]);
    let a = files[1];

    let map = entries(&db, a);
    assert!(map.contains_key("f"));
    assert!(!map.contains_key("injected"));
}

#[test]
fn test_source_chain_forwards_through_two_files() {
    let mut db = TestDb::new();

    let files = setup_workspace(&mut db, &[
        ("w/leaf.R", "deep <- 1\n"),
        ("w/mid.R", "source(\"leaf.R\")\n"),
        ("w/top.R", "source(\"mid.R\")\n"),
    ]);
    let mid = files[1];
    let top = files[2];

    // top forwards `deep` through mid -> leaf. The forwarding entry on
    // top points to `mid` (the direct source target). Chasing the
    // chain through resolution lands on `leaf` (Local).
    let map = entries(&db, top);
    assert_eq!(
        map.get("deep"),
        Some(&vec![ExportEntry::Import {
            file: mid,
            name: "deep".to_string(),
        }])
    );
}

#[test]
fn test_cyclic_source_returns_empty_exports_without_panicking() {
    let mut db = TestDb::new();

    // a.R sources b.R; b.R sources a.R. Illegal user code. Both
    // `File::exports` and `File::semantic_index` carry cycle handlers;
    // `exports`'s FallbackImmediate returns empty for every cycle
    // participant. The test pins the observable behaviour at the
    // `exports` surface and that the call returns without panicking.
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "source(\"b.R\")\na_local <- 1\n"),
        ("w/b.R", "source(\"a.R\")\nb_local <- 2\n"),
    ]);
    let a = files[0];
    let b = files[1];

    let a_map = entries(&db, a);
    let b_map = entries(&db, b);
    assert!(a_map.is_empty());
    assert!(b_map.is_empty());
}

#[test]
fn test_editing_function_body_keeps_exports_stable() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "f <- function() 1\n")]);
    let file = files[0];

    let initial = entries(&db, file);
    // Salsa's debug format puts `(` right after the query name, which keeps
    // this pattern from also matching `File::exports_classified()`.
    assert_eq!(db.executions("File::exports_("), 1);

    // An edit inside the function body changes `semantic_index` but
    // not the file's exports (still just `f`).
    file.set_source_text_override(&mut db)
        .to(Some("f <- function() 2\n".to_string()));
    let after = entries(&db, file);

    assert_eq!(initial, after);
    // `exports` re-executes (its input `semantic_index` changed) but
    // downstream consumers see the same value via salsa backdating.
}

#[test]
fn test_iteration_order_is_stable_across_databases() {
    // Check `FileExports::iter()` itself; source resolution sorts names before
    // creating import definitions, independently of this iteration order.
    let script = (
        "w/a.R",
        "one <- 1\ntwo <- 2\nthree <- 3\nfour <- 4\nfive <- 5\nsix <- 6\nseven <- 7\neight <- 8\n",
    );

    let order = |db: &TestDb, file: File| -> Vec<String> {
        file.exports(db)
            .iter()
            .map(|(name, _)| name.to_string())
            .collect()
    };

    let mut first_db = TestDb::new();
    let first = setup_workspace(&mut first_db, &[script]);

    let mut second_db = TestDb::new();
    let second = setup_workspace(&mut second_db, &[script]);

    assert_eq!(order(&first_db, first[0]).len(), 8);
    assert_eq!(order(&first_db, first[0]), order(&second_db, second[0]));
}

// == Classified exports ==

fn classified(db: &TestDb, file: File) -> Vec<ExportedSymbol> {
    file.exports_classified(db).clone()
}

/// Range of the first occurrence of `needle` in `text`.
fn first(text: &str, needle: &str) -> TextRange {
    let start = text.find(needle).unwrap();
    TextRange::at(TextSize::from(start as u32), TextSize::of(needle))
}

/// Range of the last occurrence of `needle` in `text`.
fn last(text: &str, needle: &str) -> TextRange {
    let start = text.rfind(needle).unwrap();
    TextRange::at(TextSize::from(start as u32), TextSize::of(needle))
}

fn function(name: &str, name_range: TextRange) -> ExportedSymbol {
    ExportedSymbol {
        kind: ExportedSymbolKind::Function { name_range },
        name: name.to_string(),
    }
}

fn variable(name: &str, name_range: TextRange) -> ExportedSymbol {
    ExportedSymbol {
        kind: ExportedSymbolKind::Variable { name_range },
        name: name.to_string(),
    }
}

#[test]
fn test_exports_classified_pipe_result_is_a_variable() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["magrittr"]);
    for stage in ["function(y) y", "(function(y) y)"] {
        let text = format!("library(magrittr)\nx %<>% {stage}\n");
        let file = setup_workspace(&mut db, &[("w/a.R", &text)])[0];
        assert_eq!(classified(&db, file), [variable("x", first(&text, "x"))]);
    }
}

#[test]
fn test_exports_classified_classifies_by_bound_value() {
    let text = "\
f1 <- function() 1
f2 = \\(x) x
(function() 3) -> f3
assign(\"f4\", function() 4)
v1 <- 1
v2 = f1
5 -> v3
assign(\"v4\", 6)
";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        function("f1", first(text, "f1")),
        function("f2", first(text, "f2")),
        function("f3", first(text, "f3")),
        function("f4", first(text, "\"f4\"")),
        variable("v1", first(text, "v1")),
        variable("v2", first(text, "v2")),
        variable("v3", first(text, "v3")),
        variable("v4", first(text, "\"v4\"")),
    ]);
}

#[test]
fn test_exports_classified_classifies_top_level_super_assignment_by_value() {
    let text = "f <<- function() 1\nx <<- 1\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        function("f", first(text, "f")),
        variable("x", first(text, "x")),
    ]);
}

#[test]
fn test_exports_classified_includes_definitions_in_top_level_blocks() {
    let text = "if (cond) {\n  fun <- function() 1\n}\n{\n  x <- 1\n}\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        function("fun", first(text, "fun")),
        variable("x", first(text, "x")),
    ]);
}

#[test]
fn test_exports_classified_keeps_only_the_last_sequential_binding() {
    let text = "x <- 1\nx <- 2\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![variable(
        "x",
        last(text, "x")
    )]);
}

#[test]
fn test_exports_classified_keeps_both_arms_of_if_else() {
    let text = "if (c) x <- 1 else x <- function() 2\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        variable("x", first(text, "x")),
        function("x", last(text, "x")),
    ]);
}

#[test]
fn test_exports_classified_unquotes_names() {
    let text = "\"foo\" <- 1\n`bar` <- 2\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        variable("foo", first(text, "\"foo\"")),
        variable("bar", first(text, "`bar`")),
    ]);
}

#[test]
fn test_exports_classified_reports_top_level_for_variable() {
    let text = "for (i in xs) NULL\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![ExportedSymbol {
        kind: ExportedSymbolKind::LoopVariable {
            name_range: first(text, "i"),
        },
        name: "i".to_string(),
    }]);
}

#[test]
fn test_exports_classified_reports_source_forward_as_import() {
    let text = "source(\"helpers.R\")\nx <- 1\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "helper <- function() 1\n"),
        ("w/analysis.R", text),
    ]);
    let helpers = files[0];

    assert_eq!(classified(&db, files[1]), vec![
        ExportedSymbol {
            kind: ExportedSymbolKind::Import {
                file: helpers,
                name: "helper".to_string(),
            },
            name: "helper".to_string(),
        },
        variable("x", first(text, "x")),
    ]);
}

#[test]
fn test_exports_classified_includes_super_assignment_in_function_body() {
    // With no enclosing function binding `g`, the index targets the file
    // scope. It records `g` while walking `f`'s value, before binding `f`.
    let text = "f <- function() g <<- function() 1\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        function("g", first(text, "g")),
        function("f", first(text, "f")),
    ]);
}

#[test]
fn test_exports_classified_replacement_stands_for_its_origin() {
    // Symbols point to the bindings behind live replacement definitions.
    // `y` has no plain binding, so it has no classified symbol.
    let text = "\
f <- function() 1
environment(f) <- e
v <- list()
if (c) v$a <- 1
y$a <- 1
";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        function("f", first(text, "f")),
        variable(
            "v",
            TextRange::at(first(text, "v <-").start(), TextSize::of("v"))
        ),
    ]);
    // Unlike `exports_classified()`, `exports()` includes names without a plain binding.
    let map = entries(&db, files[0]);
    assert_eq!(map.get("y"), Some(&vec![ExportEntry::Local]));
}

#[test]
fn test_exports_classified_replacement_keeps_definition_order() {
    let text = "a <- 1\nb <- 2\na[1] <- 3\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);

    assert_eq!(classified(&db, files[0]), vec![
        variable("a", first(text, "a")),
        variable("b", first(text, "b")),
    ]);
}

#[test]
fn test_exports_classified_replacement_of_an_import_has_no_symbol() {
    // The write modifies the `f` that `helpers.R` exports, which has no
    // symbol in this file.
    let text = "source(\"helpers.R\")\nenvironment(f) <- e\n";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", text),
        ("w/helpers.R", "f <- function() 1\n"),
    ]);

    assert_eq!(classified(&db, files[0]), vec![]);
}

#[test]
fn test_listing_heuristic_is_not_a_literal() {
    let source = "(function(x) x) -> right; left <- ((function() 1)); prim <- .Primitive('c')";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", source)]);
    assert_eq!(classified(&db, files[0]), [
        function("right", first(source, "right")),
        function("left", first(source, "left")),
        variable("prim", first(source, "prim")),
    ]);
}
