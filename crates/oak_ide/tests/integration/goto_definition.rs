//! Goto-definition at the ide layer.
//!
//! These mostly check that `oak_ide::goto_definition()` assembles a
//! `NavigationTarget` from a resolved binding, i.e.:
//!
//! - A local def
//! - A cross-file `source()` jump
//! - A `pkg::sym` / `pkg:::sym` namespace access
//!
//! `callee_navigation` checks typed lookup against references and rename.
//! `oak_db` tests the underlying walk and `oak_semantic` the use-def map.
//!
//! The exception is visibility across notebook cells. It is user-visible
//! behavior that the Positron e2e tests rely on, so the main rules and their
//! negative cases are pinned here too, with notebooks opened through `DbScan`
//! the way the LSP opens them.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::goto_definition;
use oak_ide::NavigationTarget;
use oak_scan::DbScan;
use oak_types::SemanticModel;

use crate::support::cell_url;
use crate::support::file_url;
use crate::support::install_library_package;
use crate::support::offset_of;
use crate::support::open_notebook;
use crate::support::open_notebook_with_handles;
use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::upsert;

#[test]
fn test_local_definition_navigates_to_binding() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "x <- 1\nx\n");

    // Cursor on the use `x` on the second line (offset 7).
    let targets = goto_definition(&db, file, TextSize::from(7u32));
    assert_eq!(targets.len(), 1);
    let target = &targets[0];

    assert_eq!(target.file, file);
    assert_eq!(target.name, "x");
    assert_eq!(target.full_range, range(0, 1));
    assert_eq!(target.focus_range, range(0, 1));
}

#[test]
fn test_navigates_from_bquote_hole_use() {
    let mut db = OakDatabase::new();
    let source = "x <- 1\nbquote(.(x))\n";
    let file = upsert(&mut db, "a.R", source);

    // Cursor on the `x` inside `bquote`'s `.()` hole, which is a live use.
    let hole = source.rfind('x').unwrap() as u32;
    let targets = goto_definition(&db, file, TextSize::from(hole));
    assert_eq!(targets.len(), 1);

    let target = &targets[0];
    assert_eq!(target.file, file);
    assert_eq!(target.name, "x");
    assert_eq!(target.full_range, range(0, 1));
}

#[test]
fn test_navigates_from_trailing_edge_of_identifier() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "x <- 1\nx\n");

    // Cursor at the trailing edge of the use `x` (offset 8, right after it).
    // `classify` snaps back onto the name token before resolving. A half-open
    // `contains` would otherwise miss the use whose range ends at 8.
    let targets = goto_definition(&db, file, TextSize::from(8u32));
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].name, "x");
    assert_eq!(targets[0].full_range, range(0, 1));
}

#[test]
fn test_navigates_across_source_directive() {
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "helper <- function() 1\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nhelper\n");

    // Cursor on the forwarded `helper` use, on the line after the source().
    let offset = TextSize::from("source(\"helpers.R\")\n".len() as u32);
    let targets = goto_definition(&db, script, offset);
    assert_eq!(targets.len(), 1);
    let target = &targets[0];

    // The target lives in the sourced file, in that file's coordinates.
    assert_eq!(target.file, helpers);
    assert_eq!(target.name, "helper");
    assert_eq!(target.full_range, range(0, 6));
}

#[test]
fn test_navigates_to_package_export_via_library_call() {
    // The package resolution must survive
    // the handler's projection to a `NavigationTarget`. db-layer tests assert
    // `def.file`/`def.name`; this pins down that a package-resolved binding
    // actually yields a jump (i.e. its `name_range` is `Some`).
    let mut db = OakDatabase::new();
    let pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");

    // A script attaches `mypkg`, then uses the exported `foo`.
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");
    let offset = TextSize::from("library(mypkg)\n".len() as u32);

    let targets = goto_definition(&db, script, offset);
    assert_eq!(targets.len(), 1);
    let target = &targets[0];

    // Jumps into the package file, at the `foo` binding's coordinates.
    assert_eq!(target.file, pkg_file);
    assert_eq!(target.name, "foo");
    assert_eq!(target.full_range, range(0, 3));
}

#[test]
fn test_navigates_via_namespace_access_to_exported_binding() {
    let mut db = OakDatabase::new();

    let pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");

    let script = upsert(&mut db, "script.R", "mypkg::foo\n");

    // Cursor on `mypkg::f<@>oo`
    let targets = goto_definition(&db, script, TextSize::from(8));
    assert_eq!(targets.len(), 1);

    let target = &targets[0];
    assert_eq!(target.file, pkg_file);
    assert_eq!(target.name, "foo");
    assert_eq!(target.full_range, range(0, 3));
}

#[test]
fn test_navigates_via_namespace_access_to_internal_binding() {
    let mut db = OakDatabase::new();

    let pkg_file = install_library_package(&mut db, "mypkg", &[], "a.R", "foo <- function() 42\n");

    let script = upsert(&mut db, "script.R", "mypkg:::foo\n");

    // Cursor on `mypkg:::f<@>oo`
    let targets = goto_definition(&db, script, TextSize::from(9));
    assert_eq!(targets.len(), 1);

    let target = &targets[0];
    assert_eq!(target.file, pkg_file);
    assert_eq!(target.name, "foo");
    assert_eq!(target.full_range, range(0, 3));
}

#[test]
fn test_namespace_access_cant_jump_to_internal_binding_with_colon_colon() {
    // i.e. can't jump to internal `foo()` with `mypkg::foo()`!
    let mut db = OakDatabase::new();

    install_library_package(&mut db, "mypkg", &[], "a.R", "foo <- function() 42\n");

    let script = upsert(&mut db, "script.R", "mypkg::foo\n");

    let targets = goto_definition(&db, script, TextSize::from(8));
    assert!(targets.is_empty());
}

#[test]
fn test_namespace_access_can_jump_to_exported_binding_with_colon_colon_colon() {
    // i.e. can jump to exported `foo()` with `mypkg:::foo()`!
    let mut db = OakDatabase::new();

    let pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");

    let script = upsert(&mut db, "script.R", "mypkg:::foo\n");

    // Cursor on `mypkg:::f<@>oo`
    let targets = goto_definition(&db, script, TextSize::from(9));
    assert_eq!(targets.len(), 1);

    let target = &targets[0];
    assert_eq!(target.file, pkg_file);
    assert_eq!(target.name, "foo");
    assert_eq!(target.full_range, range(0, 3));
}

#[test]
fn test_namespace_access_to_unknown_package() {
    // No package named `mypkg` is installed, so the access resolves to nothing.
    let mut db = OakDatabase::new();
    let script = upsert(&mut db, "script.R", "mypkg::foo\n");
    let targets = goto_definition(&db, script, TextSize::from(8));
    assert!(targets.is_empty());
}

#[test]
fn test_navigates_to_both_candidates_through_source() {
    // The sourced file binds `foo` on both arms of a top-level `if`/`else`, so
    // the name has two candidate definitions. Multi-target exports carry both
    // through the `source()` forward, and goto-def offers both jumps.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "if (cond) foo <- 1 else foo <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nfoo\n");

    let offset = TextSize::from("source(\"helpers.R\")\n".len() as u32);
    let mut targets = goto_definition(&db, script, offset);
    assert_eq!(targets.len(), 2);

    // Both land in the sourced file, in definition order.
    targets.sort_by_key(|t| t.focus_range.start());
    assert!(targets.iter().all(|t| t.file == helpers && t.name == "foo"));
    assert_eq!(targets[0].focus_range, range(10, 13));
    assert_eq!(targets[1].focus_range, range(24, 27));
}

#[test]
fn test_navigates_to_assign_binding() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "assign(\"x\", 1)\nx\n");

    // Cursor on the use `x` on line 2.
    let offset = TextSize::from("assign(\"x\", 1)\n".len() as u32);
    let targets = goto_definition(&db, file, offset);
    assert_eq!(targets.len(), 1);
    let target = &targets[0];

    assert_eq!(target.file, file);
    assert_eq!(target.name, "x");
    // Lands on the quoted name argument `"x"`.
    assert_eq!(target.full_range, range(7, 10));
}

#[test]
fn test_navigates_to_delayed_assign_binding() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "delayedAssign(\"x\", expr)\nx\n");

    let offset = TextSize::from("delayedAssign(\"x\", expr)\n".len() as u32);
    let targets = goto_definition(&db, file, offset);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].name, "x");
    assert_eq!(targets[0].full_range, range(14, 17));
}

#[test]
fn test_navigates_from_assign_definition_site() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "assign(\"x\", 1)\nx\n");

    // Cursor on the `"x"` name literal at the definition site (offset 8, the `x`
    // inside the quotes), not a later use. Resolving lands on the def itself.
    let offset = TextSize::from("assign(\"".len() as u32);
    let targets = goto_definition(&db, file, offset);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].name, "x");
    assert_eq!(targets[0].full_range, range(7, 10));

    // TODO!(nse-resolver): goto for a `%<>%`/`%<~%` binding can't be tested here
    // yet, from a use or from its definition site. `SalsaImportsResolver` only
    // resolves `base`, so the operators aren't recognized at this layer until
    // the resolver walks the search path.
}

#[test]
fn test_navigates_through_a_conditional_attach_at_one_of_two_source_calls() {
    // The attach at the first `source()` call must remain available even though
    // it is not visible at the second call. Otherwise `foo` has no target.
    let mut db = OakDatabase::new();
    let pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");

    let main = upsert(
        &mut db,
        "main.R",
        "if (dev) {\n  library(mypkg)\n  source(\"helpers.R\")\n}\nsource(\"helpers.R\")\n",
    );
    let helpers = upsert(&mut db, "helpers.R", "foo\n");
    place_in_workspace_scripts(&mut db, vec![main, helpers]);

    let targets = goto_definition(&db, helpers, TextSize::from(0u32));
    assert_eq!(targets.len(), 1);
    let target = &targets[0];

    assert_eq!(target.file, pkg_file);
    assert_eq!(target.name, "foo");
    assert_eq!(target.full_range, range(0, 3));
}

// --- Notebooks ---

#[test]
fn test_notebook_navigates_to_earlier_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &[
        "helper <- function(x) x\n",
        "helper(1)\n",
    ]);

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "helper"));

    // The target is in cell 0's own coordinates.
    assert_eq!(targets, vec![target(cells[0], "helper", range(0, 6))]);
}

#[test]
fn test_notebook_latest_earlier_cell_wins() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x <- 2\n", "x\n"]);

    let targets = goto_definition(&db, cells[2], offset_of(&db, cells[2], "x"));

    assert_eq!(targets, vec![target(cells[1], "x", range(0, 1))]);
}

#[test]
fn test_notebook_own_cell_shadows_earlier_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x <- 2\nx\n"]);

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));

    assert_eq!(targets, vec![target(cells[1], "x", range(0, 1))]);
}

#[test]
fn test_notebook_function_body_navigates_to_later_cell() {
    // A function body runs after the cells have run, so it sees later cells.
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &[
        "f <- function() later\n",
        "later <- 1\n",
    ]);

    let targets = goto_definition(&db, cells[0], offset_of(&db, cells[0], "later"));

    assert_eq!(targets, vec![target(cells[1], "later", range(0, 5))]);
}

#[test]
fn test_notebook_library_in_earlier_cell() {
    let mut db = OakDatabase::new();
    let pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let cells = open_notebook(&mut db, "nb.ipynb", &["library(mypkg)\n", "foo\n"]);

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "foo"));

    assert_eq!(targets, vec![target(pkg_file, "foo", range(0, 3))]);
}

#[test]
fn test_notebook_order_comes_from_cell_list_not_handles() {
    // Handles are stable IDs, not positions. Here the cell with handle 2 is
    // first in the document, so it is the earlier cell.
    let mut db = OakDatabase::new();
    let cells = open_notebook_with_handles(&mut db, "nb.ipynb", &[2, 0], &["x <- 1\n", "x\n"]);

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));

    assert_eq!(targets, vec![target(cells[0], "x", range(0, 1))]);
}

#[test]
fn test_notebook_top_level_does_not_see_later_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["later\n", "later <- 1\n"]);

    let targets = goto_definition(&db, cells[0], offset_of(&db, cells[0], "later"));

    assert_eq!(targets, vec![]);
}

#[test]
fn test_notebook_top_level_does_not_see_own_later_binding_over_earlier_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\nx <- 2\n"]);

    // Cursor on the first `x` in cell 1, which runs before `x <- 2`.
    let targets = goto_definition(&db, cells[1], TextSize::from(0u32));

    assert_eq!(targets, vec![target(cells[0], "x", range(0, 1))]);
}

#[test]
fn test_notebook_cells_of_other_notebook_are_not_visible() {
    let mut db = OakDatabase::new();
    open_notebook(&mut db, "a.ipynb", &["x <- 1\n"]);
    let cells = open_notebook(&mut db, "b.ipynb", &["x\n"]);

    let targets = goto_definition(&db, cells[0], offset_of(&db, cells[0], "x"));

    assert_eq!(targets, vec![]);
}

#[test]
fn test_closed_notebook_cell_sees_no_other_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\n"]);
    db.close_notebook(&FilePath::from_url(&file_url("nb.ipynb")));

    // The cell buffers are still open, only the notebook is gone.
    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));

    assert_eq!(targets, vec![]);
}

#[test]
fn test_notebook_reorder_changes_target() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\n"]);
    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));
    assert_eq!(targets, vec![target(cells[0], "x", range(0, 1))]);

    // Move the use above the definition.
    db.set_notebook_cells(FilePath::from_url(&file_url("nb.ipynb")), vec![
        cells[1], cells[0],
    ]);

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));
    assert_eq!(targets, vec![]);
}

#[test]
fn test_notebook_edit_in_earlier_cell_changes_target() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\n"]);
    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));
    assert_eq!(targets, vec![target(cells[0], "x", range(0, 1))]);

    db.upsert_editor(
        FilePath::from_url(&cell_url("nb.ipynb", 0)),
        "y <- 1\n".to_string(),
    );

    let targets = goto_definition(&db, cells[1], offset_of(&db, cells[1], "x"));
    assert_eq!(targets, vec![]);
}

/// A target whose full range and focus range are both the binding's name.
fn target(file: File, name: &str, range: TextRange) -> NavigationTarget {
    NavigationTarget {
        file,
        name: name.to_string(),
        full_range: range,
        focus_range: range,
    }
}

/// Go-to-definition on the final `p` follows a global `source()` into
/// `config.R`. With `local = TRUE` inside `local()`, the import is private
/// to the block, so navigation stays in `main.R`.
#[test]
fn test_navigates_to_the_binding_a_block_leaves_in_the_script() {
    for (main, in_config) in [
        ("p <- \"old.R\"; source(\"config.R\"); p", true),
        ("p <- \"old.R\"; local(source(\"config.R\")); p", true),
        (
            "p <- \"old.R\"; local(source(\"config.R\", local = TRUE)); p",
            false,
        ),
    ] {
        let mut db = OakDatabase::new();
        let config = upsert(&mut db, "config.R", "p <- \"data.R\"\n");
        let script = upsert(&mut db, "main.R", main);
        let targets = goto_definition(&db, script, offset_of(&db, script, "p"));
        let expected = if in_config {
            target(config, "p", range(0, 1))
        } else {
            target(script, "p", range(0, 1))
        };
        assert_eq!(targets, vec![expected]);
    }
}

/// On the second iteration, `print(p)` reads the `p` that `p <<- 1` bound
/// in the script on the first iteration. The read should have type `1` and
/// navigate to that assignment. But `p` is unbound when the walk reaches
/// the read, so it registers no file-scope snapshot for the loop's back
/// edge to update.
#[test]
#[ignore = "a loop can't repair an enclosing snapshot that was never registered"]
fn test_loop_carried_super_def_reaches_a_read_before_it() {
    let mut db = OakDatabase::new();
    let script = upsert(
        &mut db,
        "main.R",
        "local({\n  for (i in 1:2) {\n    if (i > 1) print(p)\n    p <<- 1\n  }\n})\n",
    );
    let read = offset_of(&db, script, "p)");
    let write = u32::from(offset_of(&db, script, "p <<-"));
    assert_eq!(goto_definition(&db, script, read), vec![target(
        script,
        "p",
        range(write, write + 1)
    )]);
    let ty = SemanticModel::new(&db, script).type_at(read).unwrap();
    assert_eq!(ty.display(&db).to_string(), "1");
}

#[test]
fn goto_from_a_string_head() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", r#"foo <- function(x) x; "foo"(1)"#);
    let targets = goto_definition(&db, file, TextSize::from(24));
    assert_eq!(
        targets
            .iter()
            .map(|target| (target.file, target.focus_range))
            .collect::<Vec<_>>(),
        [(file, range(0, 3))]
    );
}
