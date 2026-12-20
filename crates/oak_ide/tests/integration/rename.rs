//! Rename at the ide layer.
//!
//! The notebook section pins which cells a rename edits, since that is
//! user-visible behavior that the Positron e2e tests rely on.

use aether_path::FilePath;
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

use crate::support::add_workspace_package;
use crate::support::default_package;
use crate::support::edit_pairs;
use crate::support::edit_ranges;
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
        "Can't rename: symbol is bound by a computed name (`c(\"x\")`)."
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
        "Can't rename: symbol is bound by a computed name (`c(\"x\")`)."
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
        "Can't rename: symbol is bound by a computed name (`c(\"x\")`)."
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
        "Can't rename: symbol is bound by a computed name (`c(\"x\")`)."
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
        "Can't rename: symbol is written as a raw string (`r\"(x)\"`)."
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
