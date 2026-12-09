//! Navigation through replacement writes such as `x$a <- v`.
//!
//! The index records a replacement as a definition of the root name.
//! Goto-definition follows it to the plain binding. Find-references and
//! rename include the write's root once, as a use rather than a declaration.

use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;

use crate::support::add_workspace_package;
use crate::support::edit_pairs;
use crate::support::edit_ranges;
use crate::support::install_library_package;
use crate::support::install_workspace_package;
use crate::support::offset;
use crate::support::offset_of;
use crate::support::pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::ranges;
use crate::support::upsert;

fn goto_pairs(db: &OakDatabase, file: File, needle: &str) -> Vec<(File, biome_rowan::TextRange)> {
    goto_definition(db, file, offset_of(db, file, needle))
        .into_iter()
        .map(|target| (target.file, target.full_range))
        .collect()
}

// --- Goto-definition ---

#[test]
fn test_goto_follows_successive_replacements() {
    let mut db = OakDatabase::new();
    // "x <- 1\nx$a <- 2\nx[1] <- 3\nx\n"
    //  0      7        16        26
    let file = upsert(&mut db, "test.R", "x <- 1\nx$a <- 2\nx[1] <- 3\nx\n");

    assert_eq!(goto_pairs(&db, file, "x\n"), vec![(file, range(0, 1))]);
    // The root of a write is a use of the binding before it.
    assert_eq!(goto_pairs(&db, file, "x[1]"), vec![(file, range(0, 1))]);
}

#[test]
fn test_goto_keeps_both_paths_of_a_conditional_replacement() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nif (c) names(x) <- \"a\"\nx\n");

    assert_eq!(goto_pairs(&db, file, "x\n"), vec![(file, range(0, 1))]);
}

#[test]
fn test_goto_follows_a_local_replacement_in_a_function() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "test.R",
        "x <- 1\nf <- function() {\n  x$a <- 1\n  x\n}\n",
    );

    assert_eq!(goto_pairs(&db, file, "x\n"), vec![(file, range(0, 1))]);
}

#[test]
fn test_goto_from_a_super_replacement_root() {
    // The root of a `<<-` replacement is a plain use, resolved by ordinary
    // lookup from the function's scope, which here finds the file's `x`.
    // D6 owns resolving it against the binding `<<-` targets.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nf <- function() x[1] <<- 2\nx\n");

    assert_eq!(goto_pairs(&db, file, "x[1]"), vec![(file, range(0, 1))]);
    assert_eq!(goto_pairs(&db, file, "x\n"), vec![(file, range(0, 1))]);
}

#[test]
fn test_goto_follows_a_replacement_in_a_sourced_file() {
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x <- 1\nx$a <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");

    assert_eq!(goto_pairs(&db, script, "x\n"), vec![(helpers, range(0, 1))]);
}

#[test]
fn test_goto_follows_a_sourced_replacement_back_to_the_sourcing_file() {
    // `helpers.R` modifies the `x` its sourcing file bound before the call.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x$a <- 2\n");
    let script = upsert(&mut db, "script.R", "x <- 1\nsource(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    assert_eq!(goto_pairs(&db, helpers, "x$a"), vec![(script, range(0, 1))]);
    assert_eq!(goto_pairs(&db, script, "x\n"), vec![(script, range(0, 1))]);

    let use_start = "x <- 1\nsource(\"helpers.R\")\n".len() as u32;
    let edits = rename(&db, script, offset(use_start), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (script, range(0, 1)),
        (script, range(use_start, use_start + 1)),
        (helpers, range(0, 1)),
    ]);
}

#[test]
fn test_goto_follows_a_replacement_in_a_file_sourced_twice() {
    // At the second call, `x` is the first call's write, so the helper's
    // replacement also reaches itself. Both lead back to `x <- 1`.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x$a <- 2\n");
    let script = upsert(
        &mut db,
        "script.R",
        "x <- 1\nsource(\"helpers.R\")\nsource(\"helpers.R\")\nx\n",
    );
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    assert_eq!(goto_pairs(&db, helpers, "x$a"), vec![(script, range(0, 1))]);
    assert_eq!(goto_pairs(&db, script, "x\n"), vec![(script, range(0, 1))]);

    let use_start = "x <- 1\nsource(\"helpers.R\")\nsource(\"helpers.R\")\n".len() as u32;
    let edits = rename(&db, script, offset(use_start), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (script, range(0, 1)),
        (script, range(use_start, use_start + 1)),
        (helpers, range(0, 1)),
    ]);
}

// --- Find-references ---

#[test]
fn test_references_list_each_site_once() {
    let mut db = OakDatabase::new();
    // "x <- 1\nx$a <- 2\nx\n"
    //  0      7        16
    let file = upsert(&mut db, "test.R", "x <- 1\nx$a <- 2\nx\n");
    let expected = vec![range(0, 1), range(7, 8), range(16, 17)];

    for cursor in [0, 7, 16] {
        let refs = find_references(&db, file, offset(cursor), true);
        assert_eq!(ranges(&refs), expected);
    }

    let refs = find_references(&db, file, offset(16), false);
    assert_eq!(ranges(&refs), vec![range(7, 8), range(16, 17)]);
}

#[test]
fn test_references_across_source() {
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x <- 1\nx$a <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let refs = find_references(&db, script, offset(use_start), true);
    assert_eq!(pairs(&refs), vec![
        (script, range(use_start, use_start + 1)),
        (helpers, range(0, 1)),
        (helpers, range(7, 8)),
    ]);
}

#[test]
fn test_namespace_references_without_a_plain_binding_scan_qualified_uses() {
    let mut db = OakDatabase::new();
    install_workspace_package(&mut db, "mypkg", &["foo"], "a.R", "foo$a <- 1\n");
    let script = upsert(&mut db, "script.R", "mypkg::foo\nmypkg::foo\n");

    let refs = find_references(&db, script, offset(7), true);
    assert_eq!(pairs(&refs), vec![
        (script, range(7, 10)),
        (script, range(18, 21)),
    ]);
}

// --- Rename ---

#[test]
fn test_rename_from_a_local_binding_widens_to_the_file_binding() {
    // The write in `f` modifies the local `x` or the file's `x`. Renaming
    // the local binding renames the file's, and with it the later use in the
    // file scope.
    let mut db = OakDatabase::new();
    // "x <- 0\nf <- function() {\n  if (c) x <- 1\n  x$a <- 2\n}\nx\n"
    //  0                                   34        43           54
    let file = upsert(
        &mut db,
        "test.R",
        "x <- 0\nf <- function() {\n  if (c) x <- 1\n  x$a <- 2\n}\nx\n",
    );

    let edits = rename(&db, file, offset(34), "y").unwrap();
    assert_eq!(edit_ranges(&edits), vec![
        range(0, 1),
        range(34, 35),
        range(43, 44),
        range(54, 55),
    ]);
}

#[test]
fn test_rename_refuses_a_replacement_shared_with_an_installed_binding() {
    // When `flag` is false, the write modifies `mypkg`'s `x`, which rename
    // can't edit, so renaming the local `x` would leave the write's root
    // reading the installed binding on that path.
    let mut db = OakDatabase::new();
    install_library_package(&mut db, "mypkg", &["x"], "a.R", "x <- 1\n");
    let script = upsert(
        &mut db,
        "script.R",
        "library(mypkg)\nif (flag) x <- 1\nx$a <- 2\n",
    );
    let declaration = offset_of(&db, script, "x <- 1");

    assert!(prepare_rename(&db, script, declaration).unwrap().is_some());
    let err = rename(&db, script, declaration, "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol is defined in an installed package."
    );
}

#[test]
fn test_rename_edits_the_root_once() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nnames(x)[1] <- \"a\"\nx\n");

    let edits = rename(&db, file, offset_of(&db, file, "x\n"), "y").unwrap();
    assert_eq!(edit_ranges(&edits), vec![
        range(0, 1),
        range(13, 14),
        range(26, 27)
    ]);
    assert!(edits.iter().all(|edit| edit.new_text == "y"));
}

#[test]
fn test_rename_across_source() {
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x <- 1\nx$a <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nx\n");
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let edits = rename(&db, script, offset(use_start), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (script, range(use_start, use_start + 1)),
        (helpers, range(0, 1)),
        (helpers, range(7, 8)),
    ]);
}

#[test]
fn test_rename_covers_every_binding_a_shared_replacement_modifies() {
    // The helper's write modifies `x <- 1` at the first call and `x <- 2` at
    // the second. Renaming either binding renames the other, so the write's
    // root stays valid at both calls.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "x$a <- 3\n");
    // "x <- 1\nsource(\"helpers.R\")\nx <- 2\nsource(\"helpers.R\")\nx\n"
    //  0      7                    27     34                   54
    let script = upsert(
        &mut db,
        "script.R",
        "x <- 1\nsource(\"helpers.R\")\nx <- 2\nsource(\"helpers.R\")\nx\n",
    );
    place_in_workspace_scripts(&mut db, vec![helpers, script]);

    let expected = vec![
        (script, range(0, 1)),
        (script, range(27, 28)),
        (script, range(54, 55)),
        (helpers, range(0, 1)),
    ];
    for cursor in [0, 27] {
        let edits = rename(&db, script, offset(cursor), "y").unwrap();
        assert_eq!(edit_pairs(&edits), expected);
    }

    // References keep matching uses that may read the cursor's binding.
    let refs = find_references(&db, script, offset(0), true);
    assert_eq!(pairs(&refs), vec![
        (script, range(0, 1)),
        (script, range(54, 55)),
        (helpers, range(0, 1)),
    ]);
}

#[test]
fn test_rename_through_a_local_shared_replacement_keeps_the_package_symbol() {
    // `p` imports `x` from `q`. The write in `local()` modifies the local `x`
    // or `q`'s, so renaming `q`'s widens to the local binding. `p`'s own
    // top-level `x` stays, and so does `p::x`, which names it.
    let mut db = OakDatabase::new();
    let q = add_workspace_package(&mut db, "q", "export(x)\n", &[("x.R", "x <- 1\n")])[0];
    // "local({\n  if (flag) x <- 1\n  x$a <- 2\n})\nx <- 10\n"
    //  0                   20       29
    let p = add_workspace_package(&mut db, "p", "importFrom(q, x)\nexport(x)\n", &[(
        "a.R",
        "local({\n  if (flag) x <- 1\n  x$a <- 2\n})\nx <- 10\n",
    )])[0];
    // "p::x\nq::x\n"
    //  0     5
    let user = add_workspace_package(&mut db, "user", "", &[("use.R", "p::x\nq::x\n")])[0];

    let edits = rename(&db, q, offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (q, range(0, 1)),
        (p, range(20, 21)),
        (p, range(29, 30)),
        (user, range(8, 9)),
    ]);
}

#[test]
fn test_rename_through_a_shadowed_replacement_keeps_the_package_symbol() {
    // `p` imports `x` from `q`, so renaming `q`'s `x` renames the root of
    // `p`'s write. `p::x` names `p`'s later `x <- 10`, not the write, so it
    // stays.
    let mut db = OakDatabase::new();
    let q = add_workspace_package(&mut db, "q", "export(x)\n", &[("x.R", "x <- 1\n")])[0];
    let p = add_workspace_package(&mut db, "p", "importFrom(q, x)\nexport(x)\n", &[(
        "a.R",
        "x$a <- 2\nx <- 10\n",
    )])[0];
    // "p::x\nq::x\n"
    //  0     5
    let user = add_workspace_package(&mut db, "user", "", &[("use.R", "p::x\nq::x\n")])[0];

    let edits = rename(&db, q, offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (q, range(0, 1)),
        (p, range(0, 1)),
        (user, range(8, 9)),
    ]);
}

#[test]
fn test_rename_through_a_final_replacement_renames_the_package_symbol() {
    // `p`'s write is its last binding of `x`, so `p::x` names the write and
    // is renamed with the `x` it modifies.
    let mut db = OakDatabase::new();
    let q = add_workspace_package(&mut db, "q", "export(x)\n", &[("x.R", "x <- 1\n")])[0];
    let p = add_workspace_package(&mut db, "p", "importFrom(q, x)\nexport(x)\n", &[(
        "a.R",
        "x$a <- 2\n",
    )])[0];
    // "p::x\nq::x\n"
    //  0     5
    let user = add_workspace_package(&mut db, "user", "", &[("use.R", "p::x\nq::x\n")])[0];

    let edits = rename(&db, q, offset(0), "y").unwrap();
    assert_eq!(edit_pairs(&edits), vec![
        (q, range(0, 1)),
        (p, range(0, 1)),
        (user, range(3, 4)),
        (user, range(8, 9)),
    ]);
}

#[test]
fn test_rename_links_a_replacement_without_a_plain_binding_of_its_own() {
    // The write's root reaches no binding, but the last use reads either the
    // write or `x <- 2`, which links them. Renaming from the read after the
    // write gives the same edits as from the last use.
    let mut db = OakDatabase::new();
    // "if (c) {\n  x$a <- 1\n  x\n} else {\n  x <- 2\n}\nx\n"
    //  0          11         22            35         44
    let file = upsert(
        &mut db,
        "test.R",
        "if (c) {\n  x$a <- 1\n  x\n} else {\n  x <- 2\n}\nx\n",
    );

    for cursor in [11, 22, 35, 44] {
        let edits = rename(&db, file, offset(cursor), "y").unwrap();
        assert_eq!(edit_ranges(&edits), vec![
            range(11, 12),
            range(22, 23),
            range(35, 36),
            range(44, 45),
        ]);
    }
}

#[test]
fn test_rename_refuses_a_replacement_without_any_plain_binding() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x$a <- 1\nx\n");

    let err = rename(&db, file, offset_of(&db, file, "x\n"), "y").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename: symbol has no binding in the workspace."
    );
}
