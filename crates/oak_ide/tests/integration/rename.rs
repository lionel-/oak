//! Rename at the ide layer.
//!
//! The notebook section pins which cells a rename edits, since that is
//! user-visible behavior that the Positron e2e tests rely on.

use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::DbInputs;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::PackageFiles;
use oak_db::Root;
use oak_db::RootKind;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use url::Url;

use crate::support::add_library_package;
use crate::support::add_workspace_package;
use crate::support::default_package;
use crate::support::edit_pairs;
use crate::support::edit_ranges;
use crate::support::edited_text;
use crate::support::install_library_package;
use crate::support::install_workspace_package;
use crate::support::offset;
use crate::support::offset_of;
use crate::support::open_notebook;
use crate::support::pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::upsert;

// --- prepare_rename ---

#[test]
fn test_prepare_rename_on_def() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo <- 1\nfoo\n");

    let result = prepare_rename(&db, file, offset(0)).unwrap().unwrap();
    assert_eq!(result, (range(0, 3), "foo".to_string()));
}

#[test]
fn test_prepare_rename_on_use() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo <- 1\nfoo\n");

    let result = prepare_rename(&db, file, offset(9)).unwrap().unwrap();
    assert_eq!(result, (range(9, 12), "foo".to_string()));
}

#[test]
fn test_prepare_rename_namespace_access_returns_none() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "dplyr::mutate\n");

    assert!(prepare_rename(&db, file, offset(7)).unwrap().is_none());
}

#[test]
fn test_prepare_rename_non_identifier_returns_none() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\n");

    assert!(prepare_rename(&db, file, offset(3)).unwrap().is_none());
}

#[test]
fn test_prepare_rename_library_package_symbol_errors() {
    let mut db = OakDatabase::new();
    let lib_file = build_library_package_file(&mut db, "foo <- function() {}\n");

    let err = prepare_rename(&db, lib_file, offset(0)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

// --- rename: basic ---

#[test]
fn test_rename_def_and_use() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo <- 1\nfoo + foo\n");

    let targets = rename(&db, file, offset(0), "bar").unwrap();
    assert_eq!(edit_ranges(&targets), vec![
        range(0, 3),
        range(9, 12),
        range(15, 18)
    ]);
}

#[test]
fn test_rename_includes_bquote_hole_use() {
    // The `x` inside `bquote`'s `.()` hole is a real use, so renaming the
    // definition rewrites it along with the def.
    let source = "x <- 1\nbquote(.(x))\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let hole = source.rfind('x').unwrap() as u32;
    let targets = rename(&db, file, offset(0), "y").unwrap();
    assert_eq!(edit_ranges(&targets), vec![
        range(0, 1),
        range(hole, hole + 1),
    ]);
}

#[test]
fn test_rename_excludes_shadowed_outer() {
    let source = "x <- 1\nf <- function() {\n  x <- 2\n  x\n}\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let inner_def = source.find("x <- 2").unwrap() as u32;
    let inner_use = source.rfind('x').unwrap() as u32;
    let targets = rename(&db, file, offset(inner_def), "bar").unwrap();
    assert_eq!(edit_ranges(&targets), vec![
        range(inner_def, inner_def + 1),
        range(inner_use, inner_use + 1),
    ]);
}

#[test]
fn test_rename_from_either_arm_renames_both_arms() {
    // The later use reads either arm's binding, so renaming one arm renames
    // the other too.
    let mut db = OakDatabase::new();
    // "if (c) x <- 1 else x <- 2\nx\n"
    //  0      7           19     26
    let file = upsert(&mut db, "test.R", "if (c) x <- 1 else x <- 2\nx\n");

    for cursor in [7, 19, 26] {
        let edits = rename(&db, file, offset(cursor), "y").unwrap();
        assert_eq!(edit_ranges(&edits), vec![
            range(7, 8),
            range(19, 20),
            range(26, 27),
        ]);
    }
}

#[test]
fn test_rename_from_outer_read_keeps_block_definition_with_its_read() {
    // Under `base::local()`, renaming `w <- 2` without the read in the
    // block leaves that read unbound. A rename from the final read may
    // edit every site or refuse, but it must keep the block's pair together.
    //
    // This check alone doesn't protect the `identity()` case. The block
    // writes `w` in the caller, then `return(1)` leaves `evalq()` before
    // `w <- 3` can run. Renaming only `w <- 3` and the final read, as Oak
    // does in the first example, loses the binding that read needs. In the
    // second example, Oak finds no binding for the final read and refuses.
    let block =
        "evalq({\n  if (k) local <- identity\n  local({\n    w <- 2\n    w\n    return(1)\n  })\n";
    let later = format!("{block}  w <- 3\n}})\nw\n");
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &later);
    let write = later.find("w <- 3").unwrap() as u32;
    let final_read = later.rfind('w').unwrap() as u32;
    let edits = rename(&db, file, offset(final_read), "v").unwrap();
    assert_eq!(edit_ranges(&edits), [
        range(write, write + 1),
        range(final_read, final_read + 1),
    ]);

    let block_only = format!("{block}}})\nw\n");
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &block_only);
    let final_read = block_only.rfind('w').unwrap() as u32;
    assert!(rename(&db, file, offset(final_read), "v").is_err());
}

#[test]
fn test_rename_from_super_assignment_in_a_body() {
    // Renaming only the super-assignment would make k() return 0 instead of 1.
    let mut db = OakDatabase::new();
    let source = "x <- 0\ng <- function() x <<- 1\nx\nk <- function() x\ng()\nk()\n";
    let file = upsert(&mut db, "test.R", source);
    let cursor = offset_of(&db, file, "x <<-");
    assert_eq!(pairs(&find_references(&db, file, cursor, true)), [
        (file, range(23, 24)),
        (file, range(31, 32)),
        (file, range(49, 50)),
    ]);
    let edits = rename(&db, file, cursor, "renamed").unwrap();
    assert_eq!(edit_ranges(&edits), [
        range(0, 1),
        range(23, 24),
        range(31, 32),
        range(49, 50),
    ]);
}

/// `f()` runs after `x <- 2`, so its `<<-` sets `run()`'s `x` to 1 and
/// `run()` returns 1. The read can see `x <<- 1` as well as `x <- 2`, so a
/// rename from the read or from either of these writes must edit all
/// three. Oak drops the `<<-` from the read. Renaming `x <- 2` and the read
/// alone makes `run()` return 2. Renaming `x <- 0` alone is safe, since
/// `x <- 2` replaces it before `f()` runs.
#[test]
#[ignore = "known gap: a `<<-` from a closure called after a later write to its target in the defining function doesn't reach the function's read"]
fn test_rename_links_a_closure_super_assignment_after_a_later_write() {
    let source = "run <- function() { x <- 0; f <- function() x <<- 1; x <- 2; f(); x }\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let site = |needle: &str| {
        let start = source.find(needle).unwrap() as u32;
        range(start, start + 1)
    };
    let linked = vec![site("x <<-"), site("x <- 2"), site("x }")];
    for needle in ["x <<-", "x <- 2", "x }"] {
        let edits = rename(&db, file, site(needle).start(), "renamed").unwrap();
        assert_eq!((needle, edit_ranges(&edits)), (needle, linked.clone()));
    }
    let targets = goto_definition(&db, file, site("x }").start());
    let goto: Vec<_> = targets.iter().map(|target| target.focus_range).collect();
    assert_eq!(goto, vec![site("x <<-"), site("x <- 2")]);
}

#[test]
fn test_rename_links_successive_replacements() {
    // Each write's root reads the write before it, which links the chain
    // back to `x <- 1`.
    let mut db = OakDatabase::new();
    // "x <- 1\nx$a <- 2\nx$b <- 3\nx\n"
    //  0      7        16        25
    let file = upsert(&mut db, "test.R", "x <- 1\nx$a <- 2\nx$b <- 3\nx\n");

    for cursor in [0, 7, 16, 25] {
        let edits = rename(&db, file, offset(cursor), "y").unwrap();
        assert_eq!(edit_ranges(&edits), vec![
            range(0, 1),
            range(7, 8),
            range(16, 17),
            range(25, 26),
        ]);
    }
}

// --- rename: validation ---

#[test]
fn test_rename_non_renamable_errors() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "dplyr::mutate\n");

    let err = rename(&db, file, offset(7), "bar").unwrap_err();
    assert!(err.to_string().contains("Can't rename identifier"));
}

#[test]
fn test_rename_unbound_use_errors() {
    // Free variable with no binding anywhere in the db.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo\n");

    let err = rename(&db, file, offset(0), "bar").unwrap_err();
    assert!(err.to_string().contains("no binding"));
}

// --- rename: string heads and definitions ---

/// Project edits to `(range, new_text)`, for asserting how each site renders.
fn rendered(edits: &[oak_ide::RenameEdit]) -> Vec<(biome_rowan::TextRange, &str)> {
    edits
        .iter()
        .map(|e| (e.range, e.new_text.as_str()))
        .collect()
}

#[test]
fn rename_string_heads_like_identifier_uses() -> anyhow::Result<()> {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "test.R",
        r#"foo <- function(x) x; "foo"(1); 'foo'(2); foo(3)"#,
    );
    for cursor in [0, 24, 34, 42] {
        for (name, spelling) in [("bar", "bar"), ("a b", "`a b`"), (r"a\n", r"`a\\n`")] {
            let edits = rename(&db, file, offset(cursor), name)?;
            assert_eq!(rendered(&edits), [
                (range(0, 3), spelling),
                (range(22, 27), spelling),
                (range(32, 37), spelling),
                (range(42, 45), spelling),
            ]);
        }
    }
    Ok(())
}

#[test]
fn rename_raw_string_head_like_an_identifier_use() -> anyhow::Result<()> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", r#"foo <- function(x) x; r"(foo)"(1)"#);
    let edits = rename(&db, file, offset(25), "bar")?;
    assert_eq!(rendered(&edits), [
        (range(0, 3), "bar"),
        (range(22, 30), "bar")
    ]);
    Ok(())
}

#[test]
fn rename_string_head_round_trip() -> anyhow::Result<()> {
    let mut db = OakDatabase::new();
    let mut source = String::from(r#"foo <- function(x) x; "foo"(1)"#);
    for (name, expected) in [
        ("a b", "`a b` <- function(x) x; `a b`(1)"),
        ("foo", "foo <- function(x) x; foo(1)"),
    ] {
        let file = upsert(&mut db, "test.R", &source);
        let edits = rename(&db, file, offset(0), name)?;
        for edit in edits.into_iter().rev() {
            source.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        assert_eq!(source, expected);
    }
    Ok(())
}

#[test]
fn prepare_rename_string_head_selects_the_whole_token() -> anyhow::Result<()> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", r#"foo <- function(x) x; "\x66oo"(1)"#);
    assert_eq!(
        prepare_rename(&db, file, offset(24))?,
        Some((range(22, 30), String::from("foo")))
    );
    Ok(())
}

#[test]
fn test_rename_string_def_keeps_quotes() {
    // `"foo" <- 1` binds `foo` via a string. The def site stays a quoted string
    // (`"bar"`), spanning the quotes; the use is a bare identifier.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "\"foo\" <- 1\nfoo\n");

    let edits = rename(&db, file, offset(11), "bar").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(0, 5), "\"bar\""),
        (range(11, 14), "bar"),
    ]);
}

#[test]
fn test_rename_assign_call_keeps_quotes() {
    // `assign("foo", 1)` binds `foo` via a string argument. Unquoting it would
    // turn the name into a variable reference, so the def site stays quoted.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign(\"foo\", 1)\nfoo\n");

    let edits = rename(&db, file, offset(17), "bar").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(7, 12), "\"bar\""),
        (range(17, 20), "bar"),
    ]);
}

#[test]
fn test_rename_refuses_global_assign_in_a_body() {
    // Editing just the name string would leave print(x) unbound.
    let mut db = OakDatabase::new();
    let source = "g <- function() assign(\"x\", 2, envir = globalenv())\ng()\nprint(x)\n";
    let file = upsert(&mut db, "test.R", source);
    let cursor = offset_of(&db, file, "x\"");
    let err = rename(&db, file, cursor, "renamed").unwrap_err();
    assert_eq!(err.to_string(), "Can't rename identifier at cursor.");
}

#[test]
fn test_rename_refuses_computed_assign_name() {
    // Replacing the computed name `c("x")` with `y` would make `assign()`
    // look up a variable rather than bind the literal name `y`.
    let mut db = OakDatabase::new();
    let source = "assign(c(\"x\"), 1)\nx\n";
    let file = upsert(&mut db, "test.R", source);

    let use_start = source.rfind('x').unwrap() as u32;
    let err = rename(&db, file, offset(use_start), "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: the symbol is bound by a computed name (`c(\"x\")`) at test.R:1:8."
    );
}

#[test]
fn test_rename_refuses_computed_assign_name_in_another_file() {
    // Renaming only the sourcing script would leave its uses pointing to a
    // name that the sourced file does not bind.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "assign(c(\"x\"), 1)\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let err = rename(&db, script, offset(use_start), "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: the symbol is bound by a computed name (`c(\"x\")`) at helpers.R:1:8."
    );
}

/// In `nm <- "x"; assign(nm, 1)`, Oak refuses to rename `x` because its
/// name is computed. Renaming `nm` changes the variable that holds the
/// name without changing which name `assign()` binds.
#[test]
fn test_rename_distinguishes_a_computed_name_from_the_variable_that_holds_it() {
    let refused = |text: &str, location: &str| {
        Err(format!(
            "Can't rename: the symbol is bound by a computed name (`{text}`) at {location}."
        ))
    };
    let edited = |text: &str| Ok(String::from(text));
    // `^` marks the cursor.
    let rows = [
        ("nm <- 'x'; assign(nm, 1); ^x", refused("nm", "test.R:1:19")),
        (
            "nm <- 'x'; delayedAssign(nm, 1); ^x",
            refused("nm", "test.R:1:26"),
        ),
        (
            "nm <- 'x'; base::assign(nm, 1); ^x",
            refused("nm", "test.R:1:25"),
        ),
        (
            "`n m` <- 'x'; assign(`n m`, 1); ^x",
            refused("`n m`", "test.R:1:22"),
        ),
        // The argument reads the earlier binding of `nm`. The final `nm`
        // reads the binding created by `assign()`.
        (
            "nm <- 'nm'; assign(nm, 1); ^nm",
            refused("nm", "test.R:1:20"),
        ),
        (
            "^nm <- 'x'; assign(nm, 1); x",
            edited("g <- 'x'; assign(g, 1); x"),
        ),
        (
            "nm <- 'x'; assign(^nm, 1); x",
            edited("g <- 'x'; assign(g, 1); x"),
        ),
        ("assign('x', 1); ^x", edited("assign('g', 1); g")),
        (
            "delayedAssign(\"x\", 1); ^x",
            edited("delayedAssign(\"g\", 1); g"),
        ),
        (
            "base::assign('x', 1); ^x",
            edited("base::assign('g', 1); g"),
        ),
        // `%<>%` binds the name written on its left.
        (
            "library(magrittr); x %<>% f(); ^x",
            edited("library(magrittr); g %<>% f(); g"),
        ),
    ];
    for (marked, expected) in rows {
        let mut db = OakDatabase::new();
        add_library_package(&mut db, "magrittr", "export(`%<>%`)", &[]);
        let cursor = offset(marked.find('^').unwrap() as u32);
        let file = upsert(&mut db, "test.R", &marked.replacen('^', "", 1));

        let prepared = prepare_rename(&db, file, cursor).map(|_| ());
        let actual = rename(&db, file, cursor, "g").map(|edits| edited_text(&db, file, &edits));
        assert_eq!(
            (marked, prepared.map_err(|err| err.to_string())),
            (marked, expected.clone().map(|_| ()))
        );
        assert_eq!(
            (marked, actual.map_err(|err| err.to_string())),
            (marked, expected)
        );
    }
}

#[test]
fn test_rename_refuses_a_computed_name_that_is_also_a_linked_use() {
    // The final `nm` may read either binding, so it links them. The argument
    // of `assign()` is then both a use of the first and the computed name of
    // the second. The first `nm` doesn't reach the second binding itself, so
    // only the search for linked uses finds the computed name.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "nm <- 'nm'; if (flag) assign(nm, 1); nm");
    assert!(prepare_rename(&db, file, offset(0)).unwrap().is_some());
    assert_eq!(
        rename(&db, file, offset(0), "g").unwrap_err().to_string(),
        "Can't rename: the symbol is bound by a computed name (`nm`) at test.R:1:30."
    );
}

/// Quotes and backticks can touch a keyword, but a bare name can't.
#[test]
fn test_rename_keeps_a_bare_name_apart_from_adjacent_keywords() {
    // `^` marks the cursor.
    let rows = [
        // Keyword on the left
        (
            "^`f` <- 1; if (a) 1 else`f`",
            "g",
            "g <- 1; if (a) 1 else g",
        ),
        (
            "^f <- b; if (a) 1 else\"f\"()",
            "g",
            "g <- b; if (a) 1 else g()",
        ),
        (
            "^f <- b; if (a) 1 else'f'()",
            "g",
            "g <- b; if (a) 1 else g()",
        ),
        ("^f <- b; repeat\"f\"()", "g", "g <- b; repeat g()"),
        ("^f <- 1; for (i in`f`) i", "g", "g <- 1; for (i in g) i"),
        (
            "^f <- 1; if (a) 1 else`f`",
            ".g",
            ".g <- 1; if (a) 1 else .g",
        ),
        (
            "^f <- 1; if (a) 1 else`f`",
            "\u{e9}",
            "\u{e9} <- 1; if (a) 1 else \u{e9}",
        ),
        // Keyword on the right
        ("^f <- 1; if (a) `f`else 2", "g", "g <- 1; if (a) g else 2"),
        (
            "^f <- 1; if (a) `f`else 2",
            "g1",
            "g1 <- 1; if (a) g1 else 2",
        ),
        (
            "^f <- 1; if (a) `f`else 2",
            "g.",
            "g. <- 1; if (a) g. else 2",
        ),
        ("for (^`f`in x) f", "g", "for (g in x) g"),
        // Both sides
        (
            "^f <- 1; if (a) if (b) 1 else`f`else 2",
            "g",
            "g <- 1; if (a) if (b) 1 else g else 2",
        ),
        // Backticks and quotes keep the new name apart.
        (
            "^f <- 1; if (a) `f`else`f`",
            "a b",
            "`a b` <- 1; if (a) `a b`else`a b`",
        ),
        (
            "^f <- 1; if (a) 1 else`f`",
            "`if`",
            "`if` <- 1; if (a) 1 else`if`",
        ),
        ("if (a) 1 else'f' <- 2; ^f", "g", "if (a) 1 else'g' <- 2; g"),
        // The punctuation and whitespace in these rows already separate tokens.
        ("^`f` <- 1; -`f`+(`f`)*x[`f`]", "g", "g <- 1; -g+(g)*x[g]"),
        (
            "^f <- b; {\"f\"()}; \\(x)\"f\"()",
            "g",
            "g <- b; {g()}; \\(x)g()",
        ),
        ("^`f` <- 1\r\n`f`\r\n`f`", "g", "g <- 1\r\ng\r\ng"),
        ("^`f`<-1;`f`#f", "g", "g<-1;g#f"),
    ];
    for (marked, new_name, expected) in rows {
        let mut db = OakDatabase::new();
        let cursor = offset(marked.find('^').unwrap() as u32);
        let file = upsert(&mut db, "test.R", &marked.replacen('^', "", 1));
        let edits = rename(&db, file, cursor, new_name).unwrap();
        let actual = edited_text(&db, file, &edits);
        assert_eq!((marked, actual.as_str()), (marked, expected));
        assert!(!parse(&actual, RParserOptions::default()).has_errors());
    }
}

#[test]
fn test_rename_keeps_an_escaped_call_apart_from_a_keyword_in_another_file() {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "`a b` <- function() 42; source('h.R')");
    let source = r#"if (FALSE) 1 else"a\ b"()"#;
    let helpers = upsert(&mut db, "h.R", source);
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    let call = offset(source.find('"').unwrap() as u32);
    for (file, cursor) in [(main, offset(0)), (helpers, call)] {
        let edits = rename(&db, file, cursor, "g").unwrap();
        assert_eq!(
            edited_text(&db, main, &edits),
            "g <- function() 42; source('h.R')"
        );
        assert_eq!(edited_text(&db, helpers, &edits), "if (FALSE) 1 else g()");
    }
}

/// The left `x` of `x %<>% f()` reads the earlier binding and binds the
/// new one. Rename doesn't link the two. Starting from the first `x`
/// leaves the final read unchanged, while starting from the final `x`
/// leaves the initial assignment unchanged.
#[test]
#[ignore = "known gap: rename doesn't link a `%<>%` binding to the binding its left operand reads"]
fn test_rename_links_both_sides_of_a_binding_operator() {
    let source = "library(magrittr); x <- 1; x %<>% f(); x";
    let mut db = OakDatabase::new();
    add_library_package(&mut db, "magrittr", "export(`%<>%`)", &[]);
    let file = upsert(&mut db, "test.R", source);
    let actual: Vec<_> = source
        .match_indices("x")
        .map(|(start, _)| {
            let edits = rename(&db, file, offset(start as u32), "g").unwrap();
            edited_text(&db, file, &edits)
        })
        .collect();
    assert_eq!(actual, vec!["library(magrittr); g <- 1; g %<>% f(); g"; 3]);
}

/// A name and a call to it in `h.R`, with ordinary and escaped spellings.
const SOURCED_CALLS: [(&str, &str); 3] = [
    ("foo", "foo()\n"),
    ("`a b`", "`a b`()\n"),
    ("`a b`", "\"a\\ b\"()\n"),
];

/// `main.R` and `h.R` after a rename to `g` from each binding of `name` in
/// `main.R`, in source order, then from the call in `h.R`. `NAME` in `main`
/// stands for `name`, and `h.R` holds `call`.
fn renames_with_sourced_call(main: &str, name: &str, call: &str) -> Vec<(String, String)> {
    let source = main.replace("NAME", name);
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", &source);
    let helper = upsert(&mut db, "h.R", call);
    place_in_workspace_scripts(&mut db, vec![main, helper]);

    let bindings = source.match_indices(name).map(|(start, _)| (main, start));
    bindings
        .chain([(helper, 0)])
        .map(|(file, start)| {
            let edits = rename(&db, file, offset(start as u32), "g").unwrap();
            (
                edited_text(&db, main, &edits),
                edited_text(&db, helper, &edits),
            )
        })
        .collect()
}

/// `source(local = TRUE)` runs `h.R` in the frame of the block or function,
/// where the inner binding shadows the outer one. Lookup in `h.R` reads the
/// file scope of `main.R` instead. A rename from the outer binding then edits
/// the call too, which silently makes it run the outer function.
#[test]
#[ignore = "known gap: lookup in a file sourced into a local frame misses the bindings of that frame"]
fn test_rename_keeps_a_call_sourced_into_a_frame_with_its_nearer_binding() {
    let mut mismatches = Vec::new();
    for main in [
        "NAME <- function() 1\nlocal({\n  NAME <- function() 2\n  source('h.R', local = TRUE)\n})\n",
        "NAME <- function() 1\nf <- function() {\n  NAME <- function() 2\n  source('h.R', local = TRUE)\n}\nf()\n",
    ] {
        for (name, call) in SOURCED_CALLS {
            let outer = main.replacen("NAME", "g", 1).replace("NAME", name);
            let inner = main.replacen("NAME", name, 1).replace("NAME", "g");
            let renamed = String::from("g()\n");
            let expected = vec![
                (outer, call.to_string()),
                (inner.clone(), renamed.clone()),
                (inner, renamed),
            ];
            let actual = renames_with_sourced_call(main, name, call);
            if actual != expected {
                mismatches.push((name, call, actual));
            }
        }
    }
    assert_eq!(mismatches, Vec::new());
}

#[test]
fn test_rename_links_a_sourced_call_to_the_file_scope_binding_it_reads() {
    for (name, call) in SOURCED_CALLS {
        // No nearer binding shadows the outer one
        let main = "NAME <- function() 1\nlocal({\n  source('h.R', local = TRUE)\n})\n";
        let renamed = (main.replace("NAME", "g"), String::from("g()\n"));
        assert_eq!(renames_with_sourced_call(main, name, call), vec![
            renamed.clone(),
            renamed
        ]);

        // `source()` runs `h.R` in the global environment by default
        let main = "NAME <- function() 1\nlocal({\n  NAME <- function() 2\n  source('h.R')\n})\n";
        let outer = (
            main.replacen("NAME", "g", 1).replace("NAME", name),
            String::from("g()\n"),
        );
        let inner = (
            main.replacen("NAME", name, 1).replace("NAME", "g"),
            call.to_string(),
        );
        assert_eq!(renames_with_sourced_call(main, name, call), vec![
            outer.clone(),
            inner,
            outer
        ]);
    }
}

#[test]
fn test_rename_finds_no_binding_behind_an_alias_of_assign() {
    // Oak doesn't recognize the assignment through `set()`, so neither
    // call supplies a binding for the final `x`.
    for source in [
        "set <- assign; nm <- 'x'; set(nm, 1); x",
        "set <- assign; set('x', 1); x",
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let cursor = offset(source.rfind('x').unwrap() as u32);
        let err = rename(&db, file, cursor, "g").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Can't rename: symbol has no binding in the workspace."
        );
    }
}

#[test]
fn test_rename_refuses_a_computed_name_linked_from_another_file() {
    // Only the escaped call links the two files' bindings, so the refusal
    // depends on the cursor's search reaching `h.R`.
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", "`a b` <- function() 42; source('h.R')");
    let source = r#"nm <- "a\ b"; if (flag) assign(nm, function() 42); "a\ b"()"#;
    let helpers = upsert(&mut db, "h.R", source);
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    let refused = "Can't rename: the symbol is bound by a computed name (`nm`) at h.R:1:32.";
    let call = offset(source.rfind("\"a").unwrap() as u32);
    for (file, cursor) in [(main, offset(0)), (helpers, call)] {
        let err = rename(&db, file, cursor, "g").unwrap_err();
        assert_eq!(err.to_string(), refused);
    }
    // The definition in `main.R` doesn't reach the computed name on its own.
    assert!(prepare_rename(&db, main, offset(0)).unwrap().is_some());
    let err = prepare_rename(&db, helpers, call).unwrap_err();
    assert_eq!(err.to_string(), refused);
}

#[test]
fn test_rename_reports_the_first_site_it_cannot_edit() {
    let first = |source: &str| {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let cursor = offset(source.rfind('x').unwrap() as u32);
        rename(&db, file, cursor, "g").unwrap_err().to_string()
    };
    assert_eq!(
        first("nm <- 'x'; assign(r\"(x)\", 1); if (flag) assign(nm, 2); x"),
        "Can't rename: the symbol at test.R:1:19 is written as a raw string (`r\"(x)\"`)."
    );
    assert_eq!(
        first("nm <- 'x'; assign(nm, 2); if (flag) assign(r\"(x)\", 1); x"),
        "Can't rename: the symbol is bound by a computed name (`nm`) at test.R:1:19."
    );
}

#[test]
fn test_prepare_rename_refuses_computed_assign_name() {
    // Refused up front, so the client doesn't ask for a new name that
    // `rename()` would then reject.
    let mut db = OakDatabase::new();
    let source = "assign(c(\"x\"), 1)\nx\n";
    let file = upsert(&mut db, "test.R", source);

    let use_start = source.rfind('x').unwrap() as u32;
    let err = prepare_rename(&db, file, offset(use_start)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: the symbol is bound by a computed name (`c(\"x\")`) at test.R:1:8."
    );
}

#[test]
fn test_prepare_rename_refuses_computed_assign_name_in_another_file() {
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "assign(c(\"x\"), 1)\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let err = prepare_rename(&db, script, offset(use_start)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: the symbol is bound by a computed name (`c(\"x\")`) at helpers.R:1:8."
    );
}

#[test]
fn test_rename_refuses_raw_string_name() {
    // A raw string is a single string token, but rendering it as a bare
    // identifier would turn the name into a variable lookup.
    let mut db = OakDatabase::new();
    let source = "assign(r\"(x)\", 1)\nx\n";
    let file = upsert(&mut db, "test.R", source);

    let def_start = source.find('r').unwrap() as u32;
    let err = rename(&db, file, offset(def_start), "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: the symbol at test.R:1:8 is written as a raw string (`r\"(x)\"`)."
    );
}

#[test]
fn test_rename_string_def_preserves_single_quote_delimiter() {
    // The rendered string reuses the site's own delimiter.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign('foo', 1)\nfoo\n");

    let edits = rename(&db, file, offset(17), "bar").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(7, 12), "'bar'"),
        (range(17, 20), "bar"),
    ]);
}

#[test]
fn test_rename_rejects_invalid_name_even_for_string_only_symbol() {
    // Name validation is uniform: even a symbol only ever spelled as a string
    // (no bare-identifier site) is rejected for an invalid name up front, rather
    // than silently producing a string that couldn't be used as an identifier.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign(\"foo\", 1)\n");

    let err = rename(&db, file, offset(8), "if").unwrap_err();
    assert!(err.to_string().contains("reserved"));
}

#[test]
fn test_rename_to_non_syntactic_name_quotes_string_site_backticks_use() {
    // A non-syntactic target lands verbatim inside the quotes (a string holds
    // any name, no backticks), while the bare-identifier use gets backticks. The
    // string site renders the raw name, not the backtick-wrapped identifier form.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign(\"foo\", 1)\nfoo\n");

    let edits = rename(&db, file, offset(17), "non-syntactic").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(7, 12), "\"non-syntactic\""),
        (range(17, 20), "`non-syntactic`"),
    ]);
}

#[test]
fn test_rename_to_pre_wrapped_name_agrees_across_sites() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign(\"foo\", 1)\nfoo\n");

    let edits = rename(&db, file, offset(17), "`bar`").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(7, 12), "\"bar\""),
        (range(17, 20), "bar"),
    ]);
}

#[test]
fn test_rename_to_pre_wrapped_non_syntactic_name_agrees_across_sites() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "\"foo\" <- 1\nfoo\n");

    let edits = rename(&db, file, offset(11), "`foo bar`").unwrap();
    assert_eq!(rendered(&edits), vec![
        (range(0, 5), "\"foo bar\""),
        (range(11, 14), "`foo bar`"),
    ]);
}

// --- rename: code a helper evaluation may capture ---

/// The first `f()` captures `y` through base `quote()`, the second
/// evaluates it through `identity()`.
const CAPTURED_ONCE: &str = "y <- 42L\nf <- function() quote(y)\nf()\nquote <- identity\nf()\n";

#[test]
fn test_rename_refuses_a_use_that_an_evaluation_may_capture() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", CAPTURED_ONCE);
    let message = "Can't rename: `y` at test.R:2:23 may be captured as code rather than evaluated, so renaming it would change the captured expression.";
    // From the binding, the rename closure reaches the evaluated use.
    let err = rename(&db, file, offset(0), "z").unwrap_err();
    assert_eq!(err.to_string(), message);
    let cursor = offset_of(&db, file, "y)");
    let err = rename(&db, file, cursor, "z").unwrap_err();
    assert_eq!(err.to_string(), message);
}

/// One call of `f()` captures `y` and another evaluates it. In either
/// order, rename refuses from the definition and from the use, while an
/// unrelated local `y` in `g()` stays editable. A rebinding after the only
/// call isn't a second call, and two functions that both evaluate `y`
/// agree, so neither refuses.
#[test]
fn test_rename_refuses_captured_syntax_in_either_order() {
    let unrelated = "g <- function() { y <- 3L; y }\n";
    let rows = [
        (
            format!("y <- 42L\nf <- function() quote(y)\nf()\nquote <- identity\nf()\n{unrelated}"),
            None,
        ),
        (
            format!(
                "y <- 42L\nquote <- identity\nf <- function() quote(y)\nf()\nquote <- 1L\nf()\n{unrelated}"
            ),
            None,
        ),
        (
            format!("y <- 42L\nf <- function() quote(y)\nf()\nquote <- identity\n{unrelated}"),
            Some(vec!["y <-"]),
        ),
        (
            format!(
                "y <- 42L\nquote <- identity\nf <- function() quote(y)\nf()\nquote <- function(x) x\nf()\n{unrelated}"
            ),
            Some(vec!["y <-", "y)"]),
        ),
        // A formal named `quote` holds a scalar in one call, so the bare
        // call skips it and base `quote()` captures `y`, and a function in
        // the other, which evaluates `y`. Two scalars both capture `y`.
        (
            format!("y <- 42L\nh <- function(quote) quote(y)\nh(1)\nh(function(x) x)\n{unrelated}"),
            None,
        ),
        (
            format!("y <- 42L\nh <- function(quote) quote(y)\nh(function(x) x)\nh(1)\n{unrelated}"),
            None,
        ),
        (
            format!("y <- 42L\nh <- function(quote) quote(y)\nh(1)\nh(2)\n{unrelated}"),
            Some(vec!["y <-"]),
        ),
    ];
    for (source, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let site = |needle: &str| {
            let start = source.find(needle).unwrap() as u32;
            range(start, start + 1)
        };
        let expected = expected.map(|needles| needles.into_iter().map(site).collect::<Vec<_>>());
        let cursors: &[&str] = match expected {
            Some(ref sites) if sites.len() == 1 => &["y <-"],
            _ => &["y <-", "y)"],
        };
        for cursor in cursors {
            let actual = rename(&db, file, site(cursor).start(), "z")
                .ok()
                .map(|edits| edit_ranges(&edits));
            assert_eq!(
                (source.as_str(), *cursor, actual),
                (source.as_str(), *cursor, expected.clone())
            );
        }
        let local = source.find("y <- 3L").unwrap() as u32;
        let edits = rename(&db, file, offset(local), "z").unwrap();
        let read = source.rfind("y }").unwrap() as u32;
        assert_eq!(
            (source.as_str(), edit_ranges(&edits)),
            (source.as_str(), vec![
                range(local, local + 1),
                range(read, read + 1),
            ])
        );
    }
}

/// In `h(1)`, lookup skips the scalar `quote` and can reach `base::quote()`,
/// which captures `y`. The other call to `h()` evaluates the same `y`, so
/// Oak refuses to rename it. This holds even when `relay` might supply its
/// own function instead of re-exporting `base::quote()`.
#[test]
fn test_rename_refuses_syntax_a_reexported_function_may_capture() {
    for calls in ["h(function(x) x)\nh(1)", "h(1)\nh(function(x) x)"] {
        for load in ["", "library(relay)\n"] {
            let mut db = OakDatabase::new();
            install_library_package(&mut db, "relay", &[], "a.R", "");
            let namespace = Namespace::parse("export(quote)\nimportFrom(base, quote)").unwrap();
            default_package(&db, "relay")
                .unwrap()
                .set_namespace_override(&mut db)
                .to(Some(namespace));
            let source = format!("y <- 42L\n{load}h <- function(quote) quote(y)\n{calls}\n");
            let file = upsert(&mut db, "test.R", &source);
            for cursor in ["y <-", "y)"] {
                let at = offset_of(&db, file, cursor);
                let error = rename(&db, file, at, "z").unwrap_err().to_string();
                assert!(error.contains("may be captured as code"));
            }
        }
    }
}

/// `eval(quote(y))` evaluates `y` without calling `quote()` as an ordinary
/// callee. Against an evaluation that returns `y` as a symbol, in either
/// order, rename refuses from both ends. Evaluations that agree keep the
/// ordinary edit.
#[test]
fn test_rename_refuses_a_use_that_an_eval_of_a_quote_reads_and_another_call_captures() {
    let body = "f <- function() eval(quote(y))\n";
    let rows = [
        (
            format!("y <- 42L\n{body}f()\neval <- identity\nf()\n"),
            None,
        ),
        (
            format!("y <- 42L\neval <- identity\n{body}f()\neval <- 1L\nf()\n"),
            None,
        ),
        (format!("y <- 42L\n{body}f()\n"), Some(vec!["y <-", "y))"])),
        (
            format!("y <- 42L\n{body}f()\nf()\n"),
            Some(vec!["y <-", "y))"]),
        ),
    ];
    for (source, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let site = |needle: &str| {
            let start = source.find(needle).unwrap() as u32;
            range(start, start + 1)
        };
        let expected = expected.map(|needles| needles.into_iter().map(site).collect::<Vec<_>>());
        for cursor in ["y <-", "y))"] {
            let actual = rename(&db, file, site(cursor).start(), "z")
                .ok()
                .map(|edits| edit_ranges(&edits));
            assert_eq!(
                (source.as_str(), cursor, actual),
                (source.as_str(), cursor, expected.clone())
            );
        }
    }
}

#[test]
fn test_rename_beside_code_an_evaluation_may_capture() {
    // `f` and `quote` are outside the captured argument.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", CAPTURED_ONCE);
    let cursor = offset_of(&db, file, "f <-");
    let edits = rename(&db, file, cursor, "g").unwrap();
    assert_eq!(edit_ranges(&edits), vec![
        range(9, 10),
        range(34, 35),
        range(56, 57),
    ]);

    // A single evaluation captures `y`, so the capture holds no use of it.
    let source = "y <- 42L\nf <- function() quote(y)\nf()\n";
    let file = upsert(&mut db, "single.R", source);
    let edits = rename(&db, file, offset(0), "z").unwrap();
    assert_eq!(edit_ranges(&edits), vec![range(0, 1)]);
}

#[test]
fn test_rename_keeps_argument_lookups_and_the_caller_bypass_of_a_called_helper() {
    let mut db = OakDatabase::new();
    let source = "target <- function(x) x\nrun <- function() lapply(1, target)\nrun()\n";
    let file = upsert(&mut db, "lookup.R", source);
    let argument = source.rfind("target").unwrap() as u32;
    let edits = rename(&db, file, offset(0), "other").unwrap();
    assert_eq!(edit_ranges(&edits), vec![
        range(0, 6),
        range(argument, argument + 6),
    ]);

    let source = "run <- function() {\n  eval(quote(x <- 1))\n  x\n}\nrun()\n";
    let file = upsert(&mut db, "bypass.R", source);
    let def = source.find("x <-").unwrap() as u32;
    let read = source.rfind('x').unwrap() as u32;
    let edits = rename(&db, file, offset(read), "z").unwrap();
    assert_eq!(edit_ranges(&edits), vec![
        range(def, def + 1),
        range(read, read + 1)
    ]);
}

/// Known gap: `bquote()` evaluates the hole `.(y)` and captures `z`,
/// while `identity()` evaluates both names. Oak should refuse to rename
/// `z` in either order. With capture first it edits only the definition,
/// breaking the read. With evaluation first it edits both sites, changing
/// the captured expression. Both calls evaluate `y`, so renaming it at
/// both sites is correct.
#[test]
fn test_rename_in_a_capture_with_holes_that_an_evaluation_reads_is_a_known_gap() {
    let site = |source: &str, needle: &str| {
        let start = source.find(needle).unwrap() as u32;
        range(start, start + 1)
    };
    let capture_first =
        ". <- identity\ny <- 1L\nz <- 2L\nf <- function() bquote(.(y) + z)\nf()\nbquote <- identity\nf()\n";
    let evaluation_first =
        ". <- identity\ny <- 1L\nz <- 2L\nbquote <- identity\nf <- function() bquote(.(y) + z)\nf()\nbquote <- 1L\nf()\n";
    let unrelated = format!("{capture_first}g <- function() {{ z <- 3L; z }}\n");
    for (source, z_today) in [
        (capture_first, vec!["z <-"]),
        (evaluation_first, vec!["z <-", "z)"]),
        (unrelated.as_str(), vec!["z <-"]),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let z = site(source, "z <-").start();
        let edits = rename(&db, file, z, "w").unwrap();
        let expected: Vec<_> = z_today.iter().map(|needle| site(source, needle)).collect();
        assert_eq!((source, edit_ranges(&edits)), (source, expected));
        let y = site(source, "y <-").start();
        let edits = rename(&db, file, y, "w").unwrap();
        assert_eq!(
            (source, edit_ranges(&edits)),
            (source, vec![site(source, "y <-"), site(source, "y)"),])
        );
    }
}

// --- rename: cross-file workspace scripts ---

#[test]
fn test_rename_cross_file_workspace_scripts() {
    // Two top-level scripts in a workspace root, linked by `source()`. The
    // candidate scan finds both and the edit spans both files.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "helper <- function() 1\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nhelper\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let targets = rename(&db, script, offset(use_start), "helper2").unwrap();
    // script.R (cursor's file) first, then helpers.R.
    assert_eq!(edit_pairs(&targets), vec![
        (script, range(use_start, use_start + 6)),
        (helpers, range(0, 6)),
    ]);
}

#[test]
fn test_rename_spans_both_sourcing_files() {
    // Same fixture as
    // `find_references::test_cross_file_references_span_both_sourcing_files`.
    // Leaving one sourcing file's `foo` untouched would break that file's own
    // run of `helpers.R`, since it would still see the old name.
    let mut db = OakDatabase::new();
    let a_source = "foo <- 1\nsource(\"helpers.R\")\nfoo\n";
    let b_source = "foo <- 2\nsource(\"helpers.R\")\nfoo\n";
    let a = upsert(&mut db, "a.R", a_source);
    let b = upsert(&mut db, "b.R", b_source);
    let helpers = upsert(&mut db, "helpers.R", "foo\n");
    place_in_workspace_scripts(&mut db, vec![a, b, helpers]);

    let a_use = a_source.rfind("foo").unwrap() as u32;
    let b_use = b_source.rfind("foo").unwrap() as u32;

    let targets = rename(&db, helpers, offset(0), "bar").unwrap();
    assert_eq!(edit_pairs(&targets), vec![
        (helpers, range(0, 3)),
        (a, range(0, 3)),
        (a, range(a_use, a_use + 3)),
        (b, range(0, 3)),
        (b, range(b_use, b_use + 3)),
    ]);
}

/// The sites a rename of `p` edits from each site of `p` in `main.R`,
/// `a.R`, `b.R` and `h.R`, each site shown as its line with the name in
/// brackets. `None` when Oak refuses the rename.
fn renames_of_p(main: &str) -> Vec<(String, Option<Vec<String>>)> {
    let sources = [
        ("main.R", main),
        ("a.R", "p <- 'a'\n"),
        ("b.R", "p <- 'b'\n"),
        ("h.R", "y <- p\n"),
    ];
    let mut db = OakDatabase::new();
    let files: Vec<_> = sources
        .iter()
        .map(|(name, contents)| upsert(&mut db, name, contents))
        .collect();
    place_in_workspace_scripts(&mut db, files.clone());
    let shown = |file: oak_db::File, start: usize| {
        let Some(index) = files.iter().position(|candidate| *candidate == file) else {
            panic!("Edit outside the fixture");
        };
        let (name, contents) = sources[index];
        let line_start = contents[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = contents[start..]
            .find('\n')
            .map_or(contents.len(), |at| start + at);
        format!(
            "{name}: {}[p]{}",
            &contents[line_start..start],
            &contents[start + 1..line_end]
        )
    };
    let mut actual = Vec::new();
    for (file, (_, contents)) in files.iter().zip(sources) {
        for (start, _) in contents.match_indices('p') {
            let bytes = contents.as_bytes();
            let is_name_char = |at: usize| bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_';
            if (start > 0 && is_name_char(start - 1)) ||
                (start + 1 < bytes.len() && is_name_char(start + 1))
            {
                continue;
            }
            let edits = rename(&db, *file, offset(start as u32), "q")
                .ok()
                .map(|edits| {
                    let mut edits: Vec<_> = edits
                        .iter()
                        .map(|edit| shown(edit.file, usize::from(edit.range.start())))
                        .collect();
                    edits.sort();
                    edits
                });
            actual.push((shown(*file, start), edits));
        }
    }
    actual.sort();
    actual
}

/// Cursors that rename the same sites, and those sites. `None` when Oak
/// refuses the rename.
type RenameGroup = (&'static [&'static str], Option<&'static [&'static str]>);

/// The scan doesn't settle a bare `source` callee in a loop, so its imports
/// are possible writes. The read after the call reaches every file the loop
/// sources, and a rename from any end links them all. Known gap: in R the
/// first loop exits only after `a.R`, so `b.R` can't reach the read. A `<<-` that assigns the helper's own `p`
/// stays out of the file's links.
#[test]
fn test_rename_through_a_loop_in_a_called_helper() {
    const ENTRY: &str = "main.R: [p] <- 0";
    const READ: &str = "main.R: z <- [p]";
    const A: &str = "a.R: [p] <- 'a'";
    const B: &str = "b.R: [p] <- 'b'";
    const H: &str = "h.R: y <- [p]";
    const SUPER: &str = "main.R: [p] <<- 'super'";
    const LOCAL: &str = "main.R: [p] <- 1";
    const NEAR: &str = "main.R: local([p] <<- 'near')";
    let rows: &[(&str, &[RenameGroup])] = &[
        (
            "p <- 0\nh <- function() {\nrepeat {\nsource('a.R')\nif (c) break\nsource('b.R')\n}\n}\nh()\nz <- p\n",
            &[
                (&[ENTRY, READ, A, B], Some(&[A, B, ENTRY, READ])),
                // Nothing sources `h.R`, so its `p` is unbound.
                (&[H], None),
            ],
        ),
        (
            "p <- 0\nh <- function() {\nrepeat {\nsource('a.R')\np <<- 'super'\nsource('h.R')\nif (c) break\nsource('b.R')\n}\n}\nh()\nz <- p\n",
            &[(
                &[ENTRY, SUPER, READ, A, B, H],
                Some(&[A, B, H, ENTRY, SUPER, READ]),
            )],
        ),
        (
            "p <- 0\nh <- function() {\np <- 1\nrepeat {\nsource('a.R')\nlocal(p <<- 'near')\nsource('h.R')\nif (c) break\nsource('b.R')\n}\n}\nh()\nz <- p\n",
            &[
                (&[ENTRY, READ, A, B, H], Some(&[A, B, H, ENTRY, READ])),
                (&[LOCAL], Some(&[LOCAL])),
                (&[NEAR], Some(&[NEAR])),
            ],
        ),
    ];
    for (main, groups) in rows {
        let mut expected: Vec<(String, Option<Vec<String>>)> = groups
            .iter()
            .flat_map(|(cursors, edits)| {
                cursors.iter().map(move |cursor| {
                    let mut edits: Option<Vec<String>> =
                        edits.map(|edits| edits.iter().map(|edit| edit.to_string()).collect());
                    if let Some(edits) = edits.as_mut() {
                        edits.sort();
                    }
                    (cursor.to_string(), edits)
                })
            })
            .collect();
        expected.sort();
        assert_eq!((*main, renames_of_p(main)), (*main, expected));
    }
}

/// `source` holds `base::source()`, so each `source('a.R')` sets the global
/// `y` to `7L` before the read, which returns `7L`. As for a direct
/// `source('a.R')`, the read and `a.R`'s `y` must rename together, apart
/// from the script's `y <- 42L`. Oak doesn't recognize the alias, so the
/// read follows `y <- 42L`. Renaming that pair makes the read return `42L`.
#[test]
#[ignore = "known gap: a call through `source <- base::source` isn't recognized as `source()`"]
fn test_rename_through_an_alias_of_base_source_follows_the_sourced_file() {
    for main_source in [
        "y <- 42L; source <- base::source; source('a.R'); y",
        "y <- 42L; run <- function() { source <- base::source; source('a.R'); y }; run()",
        "y <- 42L; run <- function() { child <- function() { source <- base::source; source('a.R'); y }; child() }; run()",
    ] {
        let mut db = OakDatabase::new();
        let main = upsert(&mut db, "main.R", main_source);
        let a = upsert(&mut db, "a.R", "y <- 7L");
        place_in_workspace_scripts(&mut db, vec![main, a]);
        let written = main_source.find("y <-").unwrap() as u32;
        let read = main_source.rfind('y').unwrap() as u32;
        let rename_from = |file: File, start: u32| {
            let mut edits = edit_pairs(&rename(&db, file, offset(start), "renamed").unwrap());
            edits.sort_by_key(|(file, range)| (*file != main, range.start()));
            edits
        };
        let pair = vec![(main, range(read, read + 1)), (a, range(0, 1))];
        assert_eq!(
            (main_source, rename_from(main, read), rename_from(a, 0)),
            (main_source, pair.clone(), pair)
        );
        assert_eq!(
            (main_source, rename_from(main, written)),
            (main_source, vec![(main, range(written, written + 1))])
        );
    }
}

#[test]
fn test_rename_from_either_declaration_renames_both_sourcing_files() {
    // The helper's use reads `a.R`'s `x` or `b.R`'s, depending on which file
    // sources it, so renaming either declaration renames the other.
    let mut db = OakDatabase::new();
    let a = upsert(&mut db, "a.R", "x <- 1\nsource(\"helpers.R\")\n");
    let b = upsert(&mut db, "b.R", "x <- 2\nsource(\"helpers.R\")\n");
    let helpers = upsert(&mut db, "helpers.R", "x\n");
    place_in_workspace_scripts(&mut db, vec![a, b, helpers]);

    let edits = rename(&db, a, offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (a, range(0, 1)),
        (b, range(0, 1)),
        (helpers, range(0, 1)),
    ]);
    let edits = rename(&db, b, offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (b, range(0, 1)),
        (a, range(0, 1)),
        (helpers, range(0, 1)),
    ]);

    // References keep matching uses that may read the cursor's binding.
    let refs = find_references(&db, a, offset(0), true);
    assert_eq!(pairs(&refs), vec![(a, range(0, 1)), (helpers, range(0, 1))]);
    let refs = find_references(&db, b, offset(0), true);
    assert_eq!(pairs(&refs), vec![(b, range(0, 1)), (helpers, range(0, 1))]);
}

#[test]
fn test_rename_from_either_arm_renames_both_arms_through_a_sourcing_script_use() {
    // The script's `x` after `source("helpers.R")` reads either arm's
    // binding, so that use links the arms like a bare use in helpers.R.
    let mut db = OakDatabase::new();
    // "if (c) x <- 1 else x <- 2\n"
    //  0      7           19
    let helpers = upsert(&mut db, "helpers.R", "if (c) x <- 1 else x <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);
    let use_start = "source(\"helpers.R\")\n".len() as u32;

    for cursor in [7, 19] {
        let edits = rename(&db, helpers, offset(cursor), "y").unwrap();
        assert_eq!(edit_pairs(&edits), vec![
            (helpers, range(7, 8)),
            (helpers, range(19, 20)),
            (script, range(use_start, use_start + 1)),
        ]);
    }

    let edits = rename(&db, script, offset(use_start), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (script, range(use_start, use_start + 1)),
        (helpers, range(7, 8)),
        (helpers, range(19, 20)),
    ]);
}

// --- rename: cross-file workspace package ---

#[test]
fn test_rename_cross_file_workspace_package() {
    // `shared` is defined in a.R and used by a function body in b.R, a sibling
    // file in the same workspace package. Package collation makes b.R's use
    // resolve to a.R's def, so the rename spans both package files.
    let mut db = OakDatabase::new();
    let files = build_workspace_package(&mut db, &[
        ("a.R", "shared <- 1\n"),
        ("b.R", "use_shared <- function() shared\n"),
    ]);
    let (a, b) = (files[0], files[1]);

    // Cursor on the def `shared` in a.R at offset 0.
    let targets = rename(&db, a, offset(0), "renamed").unwrap();
    let use_start = "use_shared <- function() ".len() as u32;
    assert_eq!(edit_pairs(&targets), vec![
        (a, range(0, 6)),
        (b, range(use_start, use_start + 6)),
    ]);
}

#[test]
fn test_rename_from_either_arm_renames_both_arms_through_a_qualified_use() {
    // `p::x` names either arm's binding, so renaming one arm renames the
    // other too, as a bare use after the `if` would.
    let mut db = OakDatabase::new();
    // "if (c) x <- 1 else x <- 2\n"
    //  0      7           19
    let p = add_workspace_package(&mut db, "p", "export(x)\n", &[(
        "a.R",
        "if (c) x <- 1 else x <- 2\n",
    )])[0];
    // "p::x\n"
    //  0  3
    let user = add_workspace_package(&mut db, "user", "", &[("use.R", "p::x\n")])[0];

    for cursor in [7, 19] {
        let edits = rename(&db, p, offset(cursor), "y").unwrap();
        assert_eq!(edit_pairs(&edits), vec![
            (p, range(7, 8)),
            (p, range(19, 20)),
            (user, range(3, 4)),
        ]);
    }

    // References keep matching uses that may read the cursor's binding.
    let refs = find_references(&db, p, offset(7), true);
    assert_eq!(pairs(&refs), vec![(p, range(7, 8)), (user, range(3, 4))]);
}

#[test]
fn test_rename_from_either_arm_renames_both_arms_through_a_sibling_file_use() {
    // A function body in b.R reads `x` as a free variable, which reaches
    // either arm's binding in a.R through package collation, so that use
    // links the arms like a bare use after the `if`.
    let mut db = OakDatabase::new();
    // "if (c) x <- 1 else x <- 2\n"
    //  0      7           19
    let files = build_workspace_package(&mut db, &[
        ("a.R", "if (c) x <- 1 else x <- 2\n"),
        ("b.R", "f <- function() x\n"),
    ]);
    let (a, b) = (files[0], files[1]);
    let use_start = "f <- function() ".len() as u32;

    for cursor in [7, 19] {
        let edits = rename(&db, a, offset(cursor), "y").unwrap();
        assert_eq!(edit_pairs(&edits), vec![
            (a, range(7, 8)),
            (a, range(19, 20)),
            (b, range(use_start, use_start + 1)),
        ]);
    }

    let edits = rename(&db, b, offset(use_start), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (b, range(use_start, use_start + 1)),
        (a, range(7, 8)),
        (a, range(19, 20)),
    ]);
}

#[test]
fn test_rename_from_one_arm_of_a_package_renames_that_arm_only() {
    // No use reads both arms' bindings, and no `p::x` site exists to link
    // them, so each arm renames alone.
    let mut db = OakDatabase::new();
    // "if (c) { x <- 1; print(x) } else { x <- 2; print(x) }\n"
    //  0        9             23          35            49
    let p = add_workspace_package(&mut db, "p", "export(x)\n", &[(
        "a.R",
        "if (c) { x <- 1; print(x) } else { x <- 2; print(x) }\n",
    )])[0];

    let edits = rename(&db, p, offset(9), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (p, range(9, 10)),
        (p, range(23, 24))
    ]);

    let edits = rename(&db, p, offset(35), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (p, range(35, 36)),
        (p, range(49, 50))
    ]);
}

/// `a.R` and `b.R` attach workspace package `pkg`, define `f` and source
/// `mid.R`, which sources `leaf.R` with the use `f()`. `other.R` reads
/// `pkg::f`. Returns `[a, b, leaf, other, pkg_file]`.
fn grandparents_in_front_of_a_workspace_package(db: &mut OakDatabase) -> [File; 5] {
    let a = upsert(
        db,
        "a.R",
        "library(pkg)\nf <- function() 2\nsource(\"mid.R\")\n",
    );
    let b = upsert(
        db,
        "b.R",
        "library(pkg)\nf <- function() 3\nsource(\"mid.R\")\n",
    );
    let mid = upsert(db, "mid.R", "source(\"leaf.R\")\n");
    let leaf = upsert(db, "leaf.R", "f()\n");
    let other = upsert(db, "other.R", "pkg::f()\n");
    place_in_workspace_scripts(db, vec![a, b, mid, leaf, other]);
    let pkg_file =
        add_workspace_package(db, "pkg", "export(f)\n", &[("f.R", "f <- function() 1\n")])[0];
    [a, b, leaf, other, pkg_file]
}

#[test]
fn test_rename_through_grandparent_definitions_edits_the_package() {
    // Known false link: no run of `leaf.R` reads `pkg`'s `f`, since both
    // grandparents define `f` before sourcing `mid.R`. Lookup treats
    // definitions lifted through several sourcing contexts as possible, so
    // `pkg`'s `f` stays on the path and joins the linked set, and rename
    // edits it and the unrelated `pkg::f` use.
    let mut db = OakDatabase::new();
    let [a, b, leaf, other, pkg_file] = grandparents_in_front_of_a_workspace_package(&mut db);
    let declaration = offset_of(&db, a, "f <-");

    let edits = rename(&db, a, declaration, "g").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (a, range(13, 14)),
        (b, range(13, 14)),
        (leaf, range(0, 1)),
        (other, range(5, 6)),
        (pkg_file, range(0, 1)),
    ]);
}

#[test]
fn test_references_from_the_package_reach_a_use_behind_grandparent_definitions() {
    // The same known false link, seen from `pkg`'s declaration.
    let mut db = OakDatabase::new();
    let [_, _, leaf, other, pkg_file] = grandparents_in_front_of_a_workspace_package(&mut db);

    let refs = find_references(&db, pkg_file, offset(0), true);
    assert_eq!(pairs(&refs), vec![
        (pkg_file, range(0, 1)),
        (leaf, range(0, 1)),
        (other, range(5, 6)),
    ]);
}

// --- rename: installed packages ---

#[test]
fn test_rename_refuses_library_package_symbol() {
    // Symbol defined in an installed-package file. Even with the file open and
    // its sources available, editing it wouldn't change what's installed, so
    // rename refuses.
    let mut db = OakDatabase::new();
    let lib_file = build_library_package_file(&mut db, "foo <- function() {}\n");

    // Cursor on the def `foo` at offset 0.
    let err = rename(&db, lib_file, offset(0), "bar").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

#[test]
fn test_rename_refuses_package_export_used_via_library() {
    // `library(mypkg)` then a use of its exported `foo`. The use now resolves
    // through the package layer to the installed-package binding, so rename
    // refuses with the installed-package guard. Before package-layer resolution
    // this use was unbound and errored with "no binding" instead.
    let mut db = OakDatabase::new();
    let _pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    let use_start = "library(mypkg)\n".len() as u32;
    let err = rename(&db, script, offset(use_start), "bar").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

#[test]
fn test_rename_succeeds_for_workspace_package_export_via_library() {
    // `library(mypkg)` where `mypkg` is a *workspace* package. Unlike an
    // installed package, workspace files are editable, so rename must succeed
    // and rewrite both the script use and the definition in the package file.
    let mut db = OakDatabase::new();
    let pkg_file =
        install_workspace_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    let use_start = "library(mypkg)\n".len() as u32;
    let result = rename(&db, script, offset(use_start), "bar").unwrap();
    assert_eq!(edit_pairs(&result), vec![
        (script, range(use_start, use_start + 3)),
        (pkg_file, range(0, 3)),
    ]);
}

#[test]
fn test_rename_through_a_conditional_export_of_a_workspace_package() {
    // `mypkg` exports `foo` only when `unix` holds, and its sources define
    // it. The script's use may read that definition, so rename edits both.
    let mut db = OakDatabase::new();
    let pkg_file = add_workspace_package(&mut db, "mypkg", "if (unix) export(foo)\n", &[(
        "a.R",
        "foo <- function() 42\n",
    )])[0];
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    let use_start = "library(mypkg)\n".len() as u32;
    let result = rename(&db, script, offset(use_start), "bar").unwrap();
    assert_eq!(edit_pairs(&result), vec![
        (script, range(use_start, use_start + 3)),
        (pkg_file, range(0, 3)),
    ]);
}

#[test]
fn test_rename_refuses_a_use_that_may_read_an_installed_conditional_export() {
    // The use may read installed `mypkg`'s conditionally exported `foo`,
    // which rename can't edit.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "mypkg", &[], "a.R", "foo <- function() 42\n");
    let namespace = Namespace::parse("if (unix) export(foo)\n").unwrap();
    default_package(&db, "mypkg")
        .unwrap()
        .set_namespace_override(&mut db)
        .to(Some(namespace));
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    let use_start = "library(mypkg)\n".len() as u32;
    let err = rename(&db, script, offset(use_start), "bar").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

#[test]
fn test_conditional_workspace_export_in_front_of_an_installed_export_links_both() {
    // The script's use reads `mypkg`'s `foo` when `unix` holds and installed
    // `back`'s `foo` otherwise. References from the declaration include the
    // use, and rename refuses because the use also reads `back`'s `foo`.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "back", &["foo"], "a.R", "foo <- function() 1\n");
    let pkg_file = add_workspace_package(&mut db, "mypkg", "if (unix) export(foo)\n", &[(
        "a.R",
        "foo <- function() 42\n",
    )])[0];
    let script = upsert(&mut db, "script.R", "library(back)\nlibrary(mypkg)\nfoo\n");

    let use_start = "library(back)\nlibrary(mypkg)\n".len() as u32;
    let refs = find_references(&db, pkg_file, offset(0), true);
    assert_eq!(pairs(&refs), vec![
        (pkg_file, range(0, 3)),
        (script, range(use_start, use_start + 3)),
    ]);
    let err = rename(&db, pkg_file, offset(0), "bar").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

#[test]
fn test_rename_refuses_a_declaration_linked_to_an_installed_binding() {
    // When `flag` is false, the last use reads `mypkg`'s `x`, which rename
    // can't edit. Renaming the declaration would leave that use reading the
    // installed binding on one path and nothing on the other.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "mypkg", &["x"], "a.R", "x <- 1\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nif (flag) x <- 1\nx\n");
    let declaration = offset_of(&db, script, "x <- 1");

    let err = rename(&db, script, declaration, "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

// --- rename: notebooks ---

#[test]
fn test_notebook_rename_edits_across_cells() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &[
        "helper <- function() 1\n",
        "helper()\n",
    ]);

    let targets = rename(&db, cells[1], offset(0), "util").unwrap();
    // Cell 1 (cursor's file) first, then cell 0.
    assert_eq!(edit_pairs(&targets), vec![
        (cells[1], range(0, 6)),
        (cells[0], range(0, 6)),
    ]);
}

#[test]
fn test_notebook_rename_respects_shadowing_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\n", "x <- 2\n", "x\n"]);

    let targets = rename(&db, cells[0], offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&targets), vec![
        (cells[0], range(0, 1)),
        (cells[1], range(0, 1)),
    ]);
}

// --- helpers for root / package wiring ---

/// Build a workspace package holding `files` (name, contents), each with the
/// package back-pointer set, and register it under a workspace root. Returns
/// the created `File`s in order.
fn build_workspace_package(db: &mut OakDatabase, files: &[(&str, &str)]) -> Vec<File> {
    let pkg = empty_package(db, "file:///project/pkg/DESCRIPTION");
    let created: Vec<File> = files
        .iter()
        .map(|(name, contents)| {
            let url =
                FilePath::from_url(&Url::parse(&format!("file:///project/pkg/R/{name}")).unwrap());
            File::new(
                db,
                url,
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(pkg),
            )
        })
        .collect();
    pkg.set_source_files(db, created.clone());

    let root_url = FilePath::from_url(&Url::parse("file:///project/pkg/").unwrap());
    let root = Root::new(db, root_url, RootKind::Workspace, vec![], vec![pkg], vec![]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    created
}

/// Build a single installed-package file under a library root.
fn build_library_package_file(db: &mut OakDatabase, contents: &str) -> File {
    let pkg = empty_package(db, "file:///lib/pkg/DESCRIPTION");
    let url = FilePath::from_url(&Url::parse("file:///lib/pkg/R/foo.R").unwrap());
    let file = File::new(
        db,
        url,
        FileRevision::zero(),
        Some(contents.to_string()),
        Some(pkg),
    );
    pkg.set_source_files(db, vec![file]);

    let root_url = FilePath::from_url(&Url::parse("file:///lib/").unwrap());
    let root = Root::new(db, root_url, RootKind::Library, vec![], vec![pkg], vec![]);
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(vec![root]));
    db.library_roots().set_roots(db).to(vec![root]);
    file
}

fn empty_package(db: &OakDatabase, description_url: &str) -> Package {
    Package::new(
        db,
        FilePath::from_url(&Url::parse(description_url).unwrap()),
        "pkg".to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        None,
        PackageFiles::default(),
        vec![],
    )
}

#[test]
fn test_rename_package_function_after_a_branch_whose_sibling_returns() {
    // Every path that reaches `f(1)` attaches `mask`, whichever arm
    // returns, so renaming the package's `f` must edit the call too, from
    // either end.
    for (arms, wrap) in [
        ("library(mask) else base::return()", false),
        ("base::return() else library(mask)", false),
        ("library(mask) else base::return()", true),
        ("base::return() else library(mask)", true),
    ] {
        let block = format!("base::evalq({{ if (k) {arms}; f(1) }})");
        let script = match wrap {
            true => format!("g <- function() {{ {block} }}\n"),
            false => format!("{block}\n"),
        };
        let mut db = OakDatabase::new();
        let main = upsert(&mut db, "main.R", &script);
        place_in_workspace_scripts(&mut db, vec![main]);
        let pkg_file = add_workspace_package(&mut db, "mask", "export(f)\n", &[(
            "f.R",
            "f <- function(x) x\n",
        )])[0];
        let call = script.find("f(1)").unwrap() as u32;
        let definition = (pkg_file, range(0, 1));
        let use_site = (main, range(call, call + 1));
        let edits = rename(&db, pkg_file, offset(0), "g2").unwrap();
        assert_eq!(
            (&script, edit_pairs(&edits)),
            (&script, vec![definition, use_site])
        );
        let edits = rename(&db, main, offset(call), "g2").unwrap();
        assert_eq!(
            (&script, edit_pairs(&edits)),
            (&script, vec![use_site, definition])
        );
    }
}

/// The scan sees `p()` skip a scalar and call the outer `p()`. Typed
/// lookup can't rule out a function in the nearer binding, so
/// go-to-definition finds both bindings.
///
/// Renaming either binding or the call must edit all three together.
/// If the nearer binding is a parameter, rename refuses even when all
/// calls to `h()` pass positional arguments.
#[test]
fn test_rename_links_a_function_reached_by_skipping_a_scalar() {
    // (program, the binding the scan skips, whether it is a formal)
    let rows = [
        (
            "p <- function() source('a.R')\nvalue <- function() 1\nlocal({\n    p <- value()\n    p()\n})\n",
            "p <- value",
            false,
        ),
        (
            "p <- function() source('a.R')\nh <- function(p) p()\nh(1)\n",
            "p) p()",
            true,
        ),
        (
            "p <- function() source('a.R')\nh <- function(p) p()\nh(1)\nh(function() 0)\n",
            "p) p()",
            true,
        ),
        (
            "p <- function() source('a.R')\nh <- function(p) p()\nh(function() 0)\nh(1)\n",
            "p) p()",
            true,
        ),
    ];
    for (source, nearer, formal) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let site = |needle: &str| {
            let Some(start) = source.find(needle) else {
                panic!("Missing {needle}");
            };
            range(start as u32, start as u32 + 1)
        };
        let (outer, nearer, call) = (site("p <- function"), site(nearer), site("p()"));

        let targets = goto_definition(&db, file, call.start());
        let mut goto: Vec<_> = targets.iter().map(|target| target.focus_range).collect();
        goto.sort_by_key(|range| range.start());
        assert_eq!((source, goto), (source, vec![outer, nearer]));

        let expected = (!formal).then(|| vec![outer, nearer, call]);
        for cursor in [outer, nearer, call] {
            let actual = rename(&db, file, cursor.start(), "q")
                .ok()
                .map(|edits| edit_ranges(&edits));
            assert_eq!((source, cursor, actual), (source, cursor, expected.clone()));
        }
        if formal {
            let err = rename(&db, file, call.start(), "q").unwrap_err();
            assert_eq!(
                err.to_string(),
                "Can't rename: the parameter `p` at test.R:2:15 is linked to a definition of `p` in another scope at test.R:1:1, and Oak doesn't rename them together."
            );
        }
    }
}

/// `p(x) <- 42` calls `` `p<-`() ``, not `p()`, so the scan records no skip
/// linking the local `p` to the outer function. The index treats the head
/// as a use of the local `p`, so only the local rename reaches it.
#[test]
fn test_rename_ignores_the_head_of_a_replacement_target() {
    let source = "p <- function(x) 2\n`p<-` <- function(x, value) value\nvalue <- function() 1\nlocal({ p <- value(); x <- 1; p(x) <- 42; x })\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let edits = rename(&db, file, offset(0), "q").unwrap();
    assert_eq!(edit_ranges(&edits), vec![range(0, 1)]);

    let local = offset_of(&db, file, "p <- value");
    let err = rename(&db, file, local, "q").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: `p` at test.R:4:31 is the function of a replacement call, which R evaluates by calling `p<-` rather than `p`."
    );
}

/// A program, its cursors, and the edited sites or the refusal.
type RenameRow<'a> = (&'a str, &'a [&'a str], Result<&'a [&'a str], &'a str>);

/// In `p(x) <- 42`, rename refuses to edit `p` but can rename `x`.
/// In `x[p(1)] <- 42`, `p(1)` is an ordinary call, so both names are editable.
#[test]
fn test_rename_refuses_the_function_of_a_replacement_target() {
    let refused = "Can't rename: `p` at test.R:1:21 is the function of a replacement call, which R evaluates by calling `p<-` rather than `p`.";
    let refused_piped = refused.replace("1:21", "1:26");
    let refused_assigned = refused.replace("1:21", "1:36");
    // Each needle marks the one-letter name at its start.
    let rows: [RenameRow; 11] = [
        (
            "p <- function(x) 2; p(x) <- 42\n",
            &["p <-", "p(x) <-"],
            Err(refused),
        ),
        (
            "p <- function(x) 2; x |> p() <- 42\n",
            &["p <-", "p() <-"],
            Err(&refused_piped),
        ),
        (
            "\"p\" |> assign(function(x) 2); x |> p() <- 42\n",
            &["p\"", "p() <-"],
            Err(&refused_assigned),
        ),
        (
            "p <- function(x) 2; x <- 1 |> p()\n",
            &["p <-", "p()"],
            Ok(&["p <-", "p()"]),
        ),
        (
            "p <- function(x) 2; x <- p(x)\n",
            &["p <-", "p(x)"],
            Ok(&["p <-", "p(x)"]),
        ),
        (
            "p <- function(x) 2; p(x) -> x\n",
            &["p <-", "p(x)"],
            Ok(&["p <-", "p(x)"]),
        ),
        (
            "p <- function(x) 2; x <- 1; x[p(1)] <- 42\n",
            &["p <-", "p(1)"],
            Ok(&["p <-", "p(1)"]),
        ),
        ("x <- p(1); x\n", &["x <-", "x\n"], Ok(&["x <-", "x\n"])),
        ("p(1) -> x; x\n", &["x;", "x\n"], Ok(&["x;", "x\n"])),
        (
            "x <- 1; x[p(1)] <- 42; x\n",
            &["x <- 1", "x[", "x\n"],
            Ok(&["x <- 1", "x[", "x\n"]),
        ),
        (
            "x <- 1; p(x) <- 42; x\n",
            &["x <- 1", "x)", "x\n"],
            Ok(&["x <- 1", "x)", "x\n"]),
        ),
    ];
    for (source, cursors, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let site = |needle: &str| {
            let Some(start) = source.find(needle) else {
                panic!("Missing {needle}");
            };
            range(start as u32, start as u32 + 1)
        };
        let expected = expected
            .map(|needles| {
                needles
                    .iter()
                    .map(|&needle| site(needle))
                    .collect::<Vec<_>>()
            })
            .map_err(|message| message.to_string());
        for &cursor in cursors {
            let actual = rename(&db, file, site(cursor).start(), "zq")
                .map(|edits| edit_ranges(&edits))
                .map_err(|err| err.to_string());
            assert_eq!((source, cursor, actual), (source, cursor, expected.clone()));
        }
    }
}

/// In `h(p = 0)`, `p()` calls the outer function. In `h(p = function() 2)`,
/// it calls the argument. That makes `p()` a use of both bindings. Oak won't
/// rename a parameter together with a binding in another scope, and neither
/// `p =` argument name can start a rename.
#[test]
fn test_rename_refuses_a_skipped_formal_named_by_a_call() {
    let source =
        "p <- function() source('a.R')\nh <- function(p) p()\nh(p = 0)\nh(p = function() 2)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let cursors: Vec<u32> = source
        .match_indices('p')
        .map(|(at, _)| at as u32)
        .filter(|&at| {
            let bytes = source.as_bytes();
            let at = at as usize;
            let is_name_char = |at: usize| bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_';
            !(at > 0 && is_name_char(at - 1)) && !(at + 1 < bytes.len() && is_name_char(at + 1))
        })
        .collect();
    // The outer `p`, the formal, the call and the two argument names.
    assert_eq!(cursors.len(), 5);
    for cursor in cursors {
        let refused = rename(&db, file, offset(cursor), "q").is_err();
        assert_eq!((cursor, refused), (cursor, true));
    }
}

/// Known gap: the scan doesn't observe that `p()` skips a parameter's
/// default value, or skips the parameter in an exit handler. R calls the
/// outer `p` in both programs, so renaming one `p` without the other makes
/// `p()` fail. Rename should refuse from every cursor.
#[test]
fn test_rename_misses_the_outer_function_behind_a_default_or_in_an_exit_handler() {
    let programs = [
        (
            "p <- function() 2\nh <- function(p = 0) p()\nh()\n",
            "p = 0",
        ),
        (
            "p <- function() 2\nh <- function(p) on.exit(p())\nh(0)\n",
            "p) on",
        ),
    ];
    for (source, formal) in programs {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let formal = offset_of(&db, file, formal);
        let call = offset_of(&db, file, "p()");
        let sites = |cursor| edit_ranges(&rename(&db, file, cursor, "q").unwrap());
        let one = |start| TextRange::at(start, offset(1));
        assert_eq!((source, sites(offset(0))), (source, vec![one(offset(0))]));
        for cursor in [formal, call] {
            assert_eq!(
                (source, sites(cursor)),
                (source, vec![one(formal), one(call)])
            );
        }
    }
}

/// `f(1, 1)` calls `base::ncol()` because the argument `ncol` is a number.
/// Known gap: if Oak's facts about base lack `ncol()`, it knows of no other
/// candidate and renames the call with the parameter, so R no longer finds
/// the function.
#[test]
fn test_rename_needs_the_outer_function_to_refuse_a_skipped_parameter() {
    let source = "f <- function(x, ncol) ncol(x)\nf(1, 1)\n";
    let answers = ["ncol <- function(x) 1L\n", ""].map(|base| {
        let mut db = OakDatabase::new();
        install_library_package(&mut db, "base", &[], "base.R", base);
        let file = upsert(&mut db, "test.R", source);
        let formal = offset_of(&db, file, "ncol) ");
        rename(&db, file, formal, "n")
            .map(|edits| edit_ranges(&edits))
            .map_err(|err| err.to_string())
    });
    assert_eq!(answers, [
        Err("Can't rename: symbol is defined in an installed package.".to_string()),
        Ok(vec![range(17, 21), range(23, 27)]),
    ]);
}

/// A program, its cursors, the edits expected from each cursor (`None` for a
/// refusal) and an optional error message to check at `p()`.
type ParameterRow<'a> = (
    &'a str,
    &'a [&'a str],
    Option<&'a [&'a str]>,
    Option<&'a str>,
);

/// A parameter linked to another scope blocks rename even if every call
/// to `h()` is positional. In `LOCAL_POSITIONAL`, the scan sees `value()`
/// return `1`, but typed lookup considers both the local `p` and the
/// parameter as candidates for `p()`.
///
/// In `TYPED`, `c(1)` skips the local `c` and reaches `base::c()`. The type
/// of `c(1)`, and thus of the local `p`, includes `1`, so lookup for `p()`
/// continues to the parameter.
///
/// In `LITERAL` and `NO_SCOPE`, the parameter stays in its scope and the call
/// supplies it by name. `POSITIONAL_ONLY` has no such call.
#[test]
fn test_rename_refuses_a_parameter_linked_to_another_scope() {
    const LOCAL_NAMED: &str = "h <- function(p) {\n  value <- function() 1\n  local({ p <- value(); p() })\n}\nh(p = function() 2L)\n";
    const LOCAL_POSITIONAL: &str = "h <- function(p) {\n  value <- function() 1\n  local({ p <- value(); p() })\n}\nh(function() 2L)\n";
    const FUNCTION_NAMED: &str = "h <- function(p) {\n  value <- function() 1\n  g2 <- function() { p <- value(); p() }\n  g2()\n}\nh(p = function() 2L)\n";
    const FUNCTION_POSITIONAL: &str = "h <- function(p) {\n  value <- function() 1\n  g2 <- function() { p <- value(); p() }\n  g2()\n}\nh(function() 2L)\n";
    const SKIPPED_PARAMETER: &str =
        "f <- function() {\n  p <- function() 2L\n  h <- function(p) p()\n  h(1)\n}\nf()\n";
    const LITERAL: &str = "h <- function(p) local({ p <- 0; p() })\nh(p = function() 2)\n";
    const CONDITIONAL: &str = "h <- function(p) {\n  value <- function() 1\n  local({ if (k) p <- value(); p() })\n}\nh(p = function() 2L)\n";
    const MIXED: &str = "h <- function(p) {\n  value <- function() 1\n  local({ p <- if (k) 0 else value(); p() })\n}\nh(p = function() 2L)\n";
    const NO_SCOPE: &str = "h <- function(p) p()\nh(p = function() 2)\n";
    const NO_PARAMETER: &str = "f <- function() {\n  p <- function() 2L\n  value <- function() 1\n  local({ p <- value(); p() })\n}\nf()\n";
    const REPLACEMENT: &str = "h <- function(p) {\n  value <- function() 1\n  attr(p, \"foo\") <- 1\n  local({ p <- value(); p() })\n}\nh(p = function() 2)\n";
    const TIED_BY_READ: &str = "h <- function(p) {\n  value <- function() 1\n  g <- function() p\n  p <- function() 2\n  local({ p <- value(); p() })\n}\nh(p = function() 2)\n";
    const TYPED: &str = "flag <- FALSE\nh <- function(p) {\n  value <- function() if (flag) 1 else function(x) function() 3\n  c <- value()\n  local({ p <- c(1); p() })\n}\nh(p = function() 2)\n";
    const POSITIONAL_ONLY: &str = "h <- function(p) p()\nh(1)\n";

    let reached = "Can't rename: the parameter `p` at test.R:1:15 is linked to a definition of `p` in another scope at test.R:3:11, and Oak doesn't rename them together.";
    let skipped = "Can't rename: the parameter `p` at test.R:3:17 is linked to a definition of `p` in another scope at test.R:2:3, and Oak doesn't rename them together.";

    let rows: [ParameterRow; 15] = [
        (
            LOCAL_NAMED,
            &["p) {", "p <- value", "p()"],
            None,
            Some(reached),
        ),
        (LOCAL_POSITIONAL, &["p) {", "p <- value", "p()"], None, None),
        (FUNCTION_NAMED, &["p) {", "p <- value", "p()"], None, None),
        (
            FUNCTION_POSITIONAL,
            &["p) {", "p <- value", "p()"],
            None,
            None,
        ),
        (
            SKIPPED_PARAMETER,
            &["p <- function", "p) p()", "p()"],
            None,
            Some(skipped),
        ),
        (
            LITERAL,
            &["p) local", "p()"],
            Some(&["p) local", "p()", "p = function"]),
            None,
        ),
        (LITERAL, &["p <- 0"], Some(&["p <- 0"]), None),
        (CONDITIONAL, &["p) {", "p <- value", "p()"], None, None),
        (MIXED, &["p) {", "p <- if", "p()"], None, None),
        (
            NO_SCOPE,
            &["p) p()", "p()"],
            Some(&["p) p()", "p()", "p = function"]),
            None,
        ),
        (REPLACEMENT, &["p <- value"], None, None),
        (TIED_BY_READ, &["p <- value"], None, None),
        (TYPED, &["p <- c"], None, None),
        (
            POSITIONAL_ONLY,
            &["p) p()", "p()"],
            Some(&["p) p()", "p()"]),
            None,
        ),
        (
            NO_PARAMETER,
            &["p <- function", "p <- value", "p()"],
            Some(&["p <- function", "p <- value", "p()"]),
            None,
        ),
    ];
    for (source, cursors, expected, message) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let site = |needle: &str| {
            let Some(start) = source.find(needle) else {
                panic!("Missing {needle}");
            };
            range(start as u32, start as u32 + 1)
        };
        let expected = expected.map(|needles| {
            needles
                .iter()
                .map(|&needle| site(needle))
                .collect::<Vec<_>>()
        });
        for &cursor in cursors {
            let actual = rename(&db, file, site(cursor).start(), "q")
                .ok()
                .map(|edits| edit_ranges(&edits));
            assert_eq!((source, cursor, actual), (source, cursor, expected.clone()));
        }
        if let Some(message) = message {
            let err = rename(&db, file, site("p()").start(), "q").unwrap_err();
            assert_eq!((source, err.to_string()), (source, message.to_string()));
        }
    }
}

// Scripts for the tests of skips whose answer depends on the frame of
// `mid.R`. In each, `leaf.R` replaces a function of `mid.R` with a scalar
// in the global frame, so a later bare call skips it only when `mid.R`
// runs globally. `k` is `'c.R'` in every `mid.R`, and `q` depends on the
// skip only in `RETURN_MID` and `SKIP_MID`.
//
// In `RETURN_MID`, `return('a.R')` in `f()` skips `return <- 1` and calls
// base `return()` globally, so `q` is `'a.R'`. Privately the script's own
// `return()` survives and `q` is `'b.R'`. `RETURN_SAME_MID` has nothing
// after the call, so `q` is `'a.R'` in both frames.
//
// In `SKIP_MID`, `g()` in `h()` skips the formal bound to the string `p`
// globally and calls the outer `g()`, so `q` is `'a.R'`. Privately `p`
// stays the function and `q` is `'b.R'`. In `SKIP_SAME_MID`, both
// functions give `'a.R'`. In `SKIP_EFFECT_MID`, `h(p)` sources `a.R`
// globally and `b.R` privately, and `q` is `'a.R'` in both frames.
const RETURN_LEAF: &str = "return <- 1\n";
const RETURN_MID: &str =
    "return <- function(x) x\nsource('leaf.R')\nk <- 'c.R'\nf <- function() {\n  return('a.R')\n  'b.R'\n}\nq <- f()\n";
const RETURN_SAME_MID: &str =
    "return <- function(x) x\nsource('leaf.R')\nk <- 'c.R'\nf <- function() return('a.R')\nq <- f()\n";
const SKIP_LEAF: &str = "p <- 'zz'\n";
const SKIP_MID: &str = "p <- function() 'b.R'\nsource('leaf.R')\nk <- 'c.R'\ng <- function() 'a.R'\nh <- function(g) g()\nq <- h(p)\n";
const SKIP_SAME_MID: &str = "p <- function() 'a.R'\nsource('leaf.R')\nk <- 'c.R'\ng <- function() 'a.R'\nh <- function(g) g()\nq <- h(p)\n";
const SKIP_EFFECT_MID: &str = "p <- function() source('b.R')\nsource('leaf.R')\nk <- 'c.R'\ng <- function() source('a.R')\nh <- function(g) g()\nh(p)\nq <- 'a.R'\n";

const PRIVATE_Q: &str = "local({\n  source('mid.R', local = TRUE)\n  source(q)\n})\ny\n";
const GLOBAL_Q: &str = "source('mid.R')\nsource(q)\ny\n";
const PRIVATE_K: &str = "local({\n  source('mid.R', local = TRUE)\n  source(k)\n})\ny\n";
const GLOBAL_K: &str = "source('mid.R')\nsource(k)\ny\n";

const READS_A: [&str; 5] = [
    "goto a",
    "rename read: a,read",
    "rename a: a,read",
    "rename b: b",
    "rename c: c",
];
const READS_B: [&str; 5] = [
    "goto b",
    "rename read: b,read",
    "rename a: a",
    "rename b: b,read",
    "rename c: c",
];
const READS_C: [&str; 5] = [
    "goto c",
    "rename read: c,read",
    "rename a: a",
    "rename b: b",
    "rename c: c,read",
];

/// After a skip whose answer depends on the frame of `mid.R`, a global
/// importer reads the global frame's `q`, and `k` stays exact for every
/// importer. R reads `y` from `a.R` for `q` and from `c.R` for `k`. A
/// global importer of `SKIP_EFFECT_MID` that reads `y` right after it
/// reads the `y` that `h(p)` sources from `a.R`. A private importer of `q`
/// is a known gap (see
/// `test_rename_from_a_private_importer_after_a_frame_dependent_skip()`).
///
/// Each row gives the sites goto finds from the read, then the sites a
/// rename from the read and from the `y` of `a.R`, `b.R` and `c.R` edits.
#[test]
fn test_rename_after_a_frame_dependent_skip_from_a_global_importer_or_of_an_unrelated_name() {
    let rows = [
        ("return", RETURN_LEAF, RETURN_MID, GLOBAL_Q, READS_A),
        ("return", RETURN_LEAF, RETURN_MID, GLOBAL_K, READS_C),
        ("return", RETURN_LEAF, RETURN_MID, PRIVATE_K, READS_C),
        ("skip", SKIP_LEAF, SKIP_MID, GLOBAL_Q, READS_A),
        ("skip", SKIP_LEAF, SKIP_MID, GLOBAL_K, READS_C),
        ("skip", SKIP_LEAF, SKIP_MID, PRIVATE_K, READS_C),
        (
            "effect",
            SKIP_LEAF,
            SKIP_EFFECT_MID,
            "source('mid.R')\ny\n",
            READS_A,
        ),
    ];
    let mut mismatches = Vec::new();
    for (name, leaf, mid, main, expected) in rows {
        let actual = read_answers(main, &[("leaf.R", leaf), ("mid.R", mid)]);
        if actual != expected {
            mismatches.push((name, main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Known gap (D63): a lookup skip that relies only on the frame of `mid.R`
/// being global doesn't carry that requirement to the result. R sources
/// `b.R` in a private frame of `RETURN_MID` and `SKIP_MID` from `source(q)`,
/// and in a private frame of `SKIP_EFFECT_MID` from `h(p)`, then reads `y`
/// from `b.R`. For `q`, Oak follows the global frame's `a.R`: goto finds
/// `a.R`, and a rename from the read or from `a.R`'s `y` edits `a.R` and
/// the read. For `SKIP_EFFECT_MID`, goto finds nothing and a rename from
/// the read refuses. In every row a rename from `b.R`'s `y` edits that site
/// alone, and R's read of `y` then fails.
#[test]
#[ignore = "known gap (D63): a private importer gets the global frame's answer after a frame-dependent skip"]
fn test_rename_from_a_private_importer_after_a_frame_dependent_skip() {
    let rows = [
        ("return", RETURN_LEAF, RETURN_MID, PRIVATE_Q),
        ("skip", SKIP_LEAF, SKIP_MID, PRIVATE_Q),
        (
            "effect",
            SKIP_LEAF,
            SKIP_EFFECT_MID,
            "local({\n  source('mid.R', local = TRUE)\n})\ny\n",
        ),
    ];
    let mut mismatches = Vec::new();
    for (name, leaf, mid, main) in rows {
        let actual = read_answers(main, &[("leaf.R", leaf), ("mid.R", mid)]);
        if actual != READS_B {
            mismatches.push((name, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// When both frames of `mid.R` give the same answer, every importer reads
/// `y` from the file R sources: `a.R` for `q` and `c.R` for `k`. In
/// `SKIP_EFFECT_MID` the skip decides only which file `h(p)` sources, and
/// `source(q)` then sources `a.R` in both frames, so `b.R`'s `y` is
/// overwritten before the read. The global importer of `k` reads `c.R`.
#[test]
fn test_rename_after_a_skip_that_both_frames_agree_on() {
    let mids = [
        ("return", RETURN_LEAF, RETURN_SAME_MID),
        ("skip", SKIP_LEAF, SKIP_SAME_MID),
        ("effect", SKIP_LEAF, SKIP_EFFECT_MID),
    ];
    let importers = [
        (PRIVATE_Q, READS_A),
        (GLOBAL_Q, READS_A),
        (PRIVATE_K, READS_C),
        (GLOBAL_K, READS_C),
    ];
    let mut mismatches = Vec::new();
    for (name, leaf, mid) in mids {
        for (main, expected) in importers {
            let actual = read_answers(main, &[("leaf.R", leaf), ("mid.R", mid)]);
            if actual != expected {
                mismatches.push((name, main, actual));
            }
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Goto from the last `y` in `main_text`, then the sites a rename edits
/// from that read and from the `y` of each of `a.R`, `b.R` and `c.R`, or
/// `refused`. These files bind `y` to `7L`, `9L` and `5L`. `files` are the
/// other workspace scripts beside `main.R`.
fn read_answers(main_text: &str, files: &[(&str, &str)]) -> [String; 5] {
    let mut db = OakDatabase::new();
    let main = upsert(&mut db, "main.R", main_text);
    let mut scripts = vec![main];
    for (path, text) in files {
        scripts.push(upsert(&mut db, path, text));
    }
    let a = upsert(&mut db, "a.R", "y <- 7L\n");
    let b = upsert(&mut db, "b.R", "y <- 9L\n");
    let c = upsert(&mut db, "c.R", "y <- 5L\n");
    scripts.extend([a, b, c]);
    place_in_workspace_scripts(&mut db, scripts);

    let read = TextSize::from(main_text.rfind('y').unwrap() as u32);
    let label = |file: File, offset: TextSize| match (file, usize::from(offset)) {
        (file, _) if file == a => String::from("a"),
        (file, _) if file == b => String::from("b"),
        (file, _) if file == c => String::from("c"),
        (file, offset) if file == main && offset == usize::from(read) => String::from("read"),
        (_, offset) => format!("{offset}"),
    };
    let rename_from = |file: File, offset: TextSize| match rename(&db, file, offset, "renamed") {
        Ok(edits) => {
            let mut sites: Vec<String> = edit_pairs(&edits)
                .into_iter()
                .map(|(file, range)| label(file, range.start()))
                .collect();
            sites.sort();
            sites.join(",")
        },
        Err(_) => String::from("refused"),
    };
    let mut goto: Vec<String> = goto_definition(&db, main, read)
        .into_iter()
        .map(|target| label(target.file, target.focus_range.start()))
        .collect();
    goto.sort();

    let start = TextSize::from(0);
    [
        format!("goto {}", goto.join(",")),
        format!("rename read: {}", rename_from(main, read)),
        format!("rename a: {}", rename_from(a, start)),
        format!("rename b: {}", rename_from(b, start)),
        format!("rename c: {}", rename_from(c, start)),
    ]
}

/// A `main.R` where `write()` runs `write`, then calls its sibling
/// `read()`, which sources `target`. The script then reads `y`. `run()`
/// binds `e` to `env`. `DIRECT_WRITE` sets `p` to `'b.R'` in `e`, and
/// `FORWARDED_WRITE` sources `w.R`, which makes the same write, into the
/// frame of `write()`. Oak can't identify `e` in either case, so the write
/// is unplaced.
fn sibling_read(target: &str, env: &str, write: &str) -> String {
    format!(
        "run <- function() {{\n  p <- 'a.R'\n  k <- 'c.R'\n  e <- {env}\n  read <- function() source({target})\n  write <- function() {{\n    {write}\n    read()\n  }}\n  write()\n}}\nrun()\ny\n"
    )
}

const DIRECT_WRITE: &str = "evalq(p <- 'b.R', e)";
const FORWARDED_WRITE: &str = "source('w.R', local = TRUE)";

/// When `e` is a new environment, `p` of `run()` stays `'a.R'`, so R
/// sources `a.R` and the read of `y` gives `7L`. A read of `k` sources
/// `c.R` whatever `e` is, and a private write in `write()` leaves the `p`
/// of `run()` alone. The sibling read when `e` is the frame of `run()` is
/// a known gap (see
/// `test_rename_from_a_sibling_read_after_an_unplaced_write_to_its_frame()`).
///
/// Each row gives the sites goto finds from the read, then the sites a
/// rename from the read and from the `y` of `a.R`, `b.R` and `c.R` edits.
#[test]
fn test_rename_from_a_sibling_read_after_an_unplaced_write_elsewhere() {
    let rows = [
        (sibling_read("p", "new.env()", DIRECT_WRITE), READS_A),
        (sibling_read("p", "new.env()", FORWARDED_WRITE), READS_A),
        (sibling_read("k", "environment()", DIRECT_WRITE), READS_C),
        (sibling_read("k", "environment()", FORWARDED_WRITE), READS_C),
        (sibling_read("k", "new.env()", DIRECT_WRITE), READS_C),
        (sibling_read("p", "environment()", "p <- 'b.R'"), READS_A),
    ];
    let mut mismatches = Vec::new();
    for (main, expected) in &rows {
        let actual = read_answers(main, &[("w.R", "evalq(p <- 'b.R', e)\n")]);
        if actual != *expected {
            mismatches.push((main, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Known gap (D63): `e` is the frame of `run()`, so when `write()` calls
/// `read()` before returning, R sources `b.R` and the read of `y` gives
/// `9L`. The unplaced write reaches the levels enclosing `write()` only
/// when `write()` returns, so Oak still reads `'a.R'` in `read()`: goto
/// finds `a.R`, a rename from the read or from `a.R`'s `y` edits `a.R` and
/// the read, and a rename from `b.R`'s `y` edits that site alone. R's read
/// of `y` then fails.
#[test]
#[ignore = "known gap (D63): a sibling read misses an unplaced write to its frame before the writer returns"]
fn test_rename_from_a_sibling_read_after_an_unplaced_write_to_its_frame() {
    let mut mismatches = Vec::new();
    for write in [DIRECT_WRITE, FORWARDED_WRITE] {
        let main = sibling_read("p", "environment()", write);
        let actual = read_answers(&main, &[("w.R", "evalq(p <- 'b.R', e)\n")]);
        if actual != READS_B {
            mismatches.push((write, actual));
        }
    }
    assert_eq!(mismatches, Vec::new());
}
