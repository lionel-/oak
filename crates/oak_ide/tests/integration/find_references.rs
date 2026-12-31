//! Find-references at the ide layer.
//!
//! Each test wires up a small database, calls `find_references`, and checks
//! the returned `FileRange`s. Resolution coverage (reaching-defs, scope
//! chains, cross-file source) lives in `oak_db`'s tests; we only check the
//! orchestration here: scope decision, confirm step, member scan.
//!
//! Notebook cells are the exception. Which cells a reference reaches is
//! user-visible behavior that the Positron e2e tests rely on, so a few
//! notebook cases are pinned here too.
//!
//! Results are deterministically ordered (current file first, then by URL,
//! then by source offset), so tests assert the full result vector rather than
//! membership.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::rename;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;

use crate::support::add_workspace_package;
use crate::support::default_package;
use crate::support::edit_ranges;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
use crate::support::install_workspace_package;
use crate::support::offset;
use crate::support::open_notebook;
use crate::support::pairs;
use crate::support::place_in_workspace_scripts;
use crate::support::range;
use crate::support::ranges;
use crate::support::upsert;

// --- Local resolution ---

#[test]
fn test_local_simple() {
    // "x <- 1\nx\n"
    //  0      7
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx\n");

    let refs = find_references(&db, file, offset(7), true);
    assert_eq!(ranges(&refs), vec![range(0, 1), range(7, 8)]);
}

#[test]
fn test_local_excludes_declaration() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx\n");

    let refs = find_references(&db, file, offset(7), false);
    assert_eq!(ranges(&refs), vec![range(7, 8)]);
}

#[test]
fn test_from_definition_site() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx\n");

    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![range(0, 1), range(7, 8)]);
}

#[test]
fn test_includes_bquote_hole_use() {
    // The `x` inside `bquote`'s `.()` hole is a live use, so find-references
    // from the definition returns it alongside the def.
    let source = "x <- 1\nbquote(.(x))\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let hole = source.rfind('x').unwrap() as u32;
    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![range(0, 1), range(hole, hole + 1)]);
}

#[test]
fn test_shadowing_excludes_outer() {
    let source = "x <- 1\nf <- function() {\n  x <- 2\n  x\n}\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let inner_def = source.find("x <- 2").unwrap() as u32;
    let inner_use = source.rfind('x').unwrap() as u32;

    // Cursor on the inner use: inner pair only, outer `x` excluded.
    let refs = find_references(&db, file, offset(inner_use), true);
    assert_eq!(ranges(&refs), vec![
        range(inner_def, inner_def + 1),
        range(inner_use, inner_use + 1),
    ]);

    // Cursor on outer def: no uses, just the def.
    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![range(0, 1)]);
}

#[test]
fn test_free_variable_in_inner_scope() {
    let source = "x <- 1\nf <- function() {\n  x\n}\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let inner_use = source.rfind('x').unwrap() as u32;
    let refs = find_references(&db, file, offset(inner_use), true);
    assert_eq!(ranges(&refs), vec![
        range(0, 1),
        range(inner_use, inner_use + 1),
    ]);
}

#[test]
fn test_multiple_uses() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx + x + x\n");

    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![
        range(0, 1),
        range(7, 8),
        range(11, 12),
        range(15, 16),
    ]);
}

#[test]
fn test_parameter_refs() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "f <- function(x) {\n  x + x\n}\n");

    let refs = find_references(&db, file, offset(14), true);
    assert_eq!(ranges(&refs), vec![
        range(14, 15),
        range(21, 22),
        range(25, 26)
    ]);
}

#[test]
fn test_reassignment_separates_refs() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx <- 2\nx\n");

    // Second def: its use follows it; first def is killed.
    let refs = find_references(&db, file, offset(7), true);
    assert_eq!(ranges(&refs), vec![range(7, 8), range(14, 15)]);

    // First def: shadowed immediately, no uses.
    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![range(0, 1)]);
}

#[test]
fn test_conditional_binding_includes_both_defs() {
    let source = "if (TRUE) x <- 1 else x <- 2\nx\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let use_offset = source.rfind('x').unwrap() as u32;
    let refs = find_references(&db, file, offset(use_offset), true);
    assert_eq!(ranges(&refs), vec![
        range(10, 11),
        range(22, 23),
        range(use_offset, use_offset + 1),
    ]);
}

#[test]
fn test_super_assignment_targets_outer_scope() {
    let source = "x <- 1\nf <- function() x <<- 2\nx\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let super_def = source.find("x <<-").unwrap() as u32;
    let outer_use = source.rfind('x').unwrap() as u32;
    let refs = find_references(&db, file, offset(outer_use), true);
    assert_eq!(ranges(&refs), vec![
        range(0, 1),
        range(super_def, super_def + 1),
        range(outer_use, outer_use + 1),
    ]);
}

#[test]
fn test_references_from_assign_definition_site() {
    // Find-references invoked with the cursor ON the `assign()` name literal (not
    // a later use) resolves the binding and returns the declaration plus the use.
    // This is what the definition's own range enables: `definition_at` hit-tests
    // the name token at the definition site.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "assign(\"foo\", 1)\nfoo\n");

    // Cursor inside the `"foo"` literal.
    let refs = find_references(&db, file, offset(8), true);
    assert_eq!(ranges(&refs), vec![range(7, 12), range(17, 20)]);

    // TODO!(nse-resolver): find-references for a `%<>%`/`%<~%` binding can't be
    // tested here yet, from a use or from its definition site.
    // `SalsaImportsResolver` only resolves `base`, so the operators aren't
    // recognized as assign effects at this layer until the resolver walks the
    // search path.
}

// --- NSE lazy scopes ---

#[test]
fn test_on_exit_body_use_has_lazy_view() {
    // `on.exit(x)` runs at function exit, so its read of `x` sees the whole
    // function frame (lazy view): both `x <- 1` and the later `x <- 2` reach it.
    // Find-references from the *second* def includes the on.exit use even though
    // that use sits textually before it. An eager view would exclude it.
    let source = "f <- function() {\n  x <- 1\n  on.exit(x)\n  x <- 2\n}\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let on_exit_use = (source.find("on.exit(x)").unwrap() + "on.exit(".len()) as u32;
    let second_def = source.rfind("x <- 2").unwrap() as u32;

    let refs = find_references(&db, file, offset(second_def), true);
    assert_eq!(ranges(&refs), vec![
        range(on_exit_use, on_exit_use + 1),
        range(second_def, second_def + 1),
    ]);
}

#[test]
fn test_bquote_hole_nested_in_quoted_call() {
    // `foo(...)` is itself inside the quoted `expr`, so its call name is not a
    // live use; only the escaped `.(foo)` argument is. Regression test for a
    // reported LSP crash on this shape; it does not reproduce at this layer.
    let source = "foo <- function() {}\nbquote(foo(.(foo)))\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);

    let hole_use = source.rfind("foo").unwrap() as u32;

    let refs = find_references(&db, file, offset(0), true);
    assert_eq!(ranges(&refs), vec![
        range(0, 3),
        range(hole_use, hole_use + 3)
    ]);

    // Same result when the cursor starts on the hole's `foo` itself.
    let refs = find_references(&db, file, offset(hole_use), true);
    assert_eq!(ranges(&refs), vec![
        range(0, 3),
        range(hole_use, hole_use + 3)
    ]);
}

// --- Boundary cursor ---

#[test]
fn test_cursor_at_trailing_edge_resolves() {
    // `x` spans 7..8; cursor at 8 (trailing edge).
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\nx\n");

    let refs = find_references(&db, file, offset(8), true);
    assert_eq!(ranges(&refs), vec![range(0, 1), range(7, 8)]);
}

// --- No resolution ---

#[test]
fn test_no_identifier_at_offset() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "x <- 1\n");

    // Cursor on `<-` operator
    let refs = find_references(&db, file, offset(3), true);
    assert!(refs.is_empty());
}

#[test]
fn test_unbound_use_returns_empty() {
    // `foo` has no definition anywhere in the db.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo\n");

    let refs = find_references(&db, file, offset(0), true);
    assert!(refs.is_empty());
}

#[test]
fn test_namespace_rhs_returns_namespace_scan() {
    // Cursor on `mutate` RHS of `::` with no `dplyr` package in the db falls
    // back to the structural namespace scan: it matches `dplyr::mutate` across
    // files but not `tidyr::mutate` (different namespace) nor a bare `mutate()`
    // call (no package to resolve through, so there's no shared definition to
    // compare against). The resolve-and-bridge path is exercised by
    // `test_namespace_access_bridges_to_bare_name`.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "dplyr::mutate\n");
    let file2 = upsert(&mut db, "b.R", "dplyr::mutate\ntidyr::mutate\nmutate()\n");

    let refs = find_references(&db, file, offset(7), true);
    // a.R (primary) first, then b.R. b.R's `tidyr::mutate` and bare `mutate`
    // are excluded.
    assert_eq!(pairs(&refs), vec![
        (file, range(7, 13)),
        (file2, range(7, 13)),
    ]);
}

// --- Dollar/at member access ---

#[test]
fn test_dollar_lhs_resolves_only_to_variable() {
    // `foo` on the LHS of `$` is a real variable use. RHS `foo` (18..21)
    // is a member name, not part of the variable's references.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "foo <- list()\nfoo$foo\n");

    let refs = find_references(&db, file, offset(14), true);
    assert_eq!(ranges(&refs), vec![range(0, 3), range(14, 17)]);
}

#[test]
fn test_dollar_rhs_returns_member_scan() {
    // Cursor on `bar` RHS of `$` uses the structural member scan: it matches
    // `$bar` across files but not plain `bar`.
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "a.R", "foo <- list()\nfoo$bar\n");
    let file2 = upsert(&mut db, "b.R", "foo$bar\nbar\n");

    let refs = find_references(&db, file, offset(18), true);
    // a.R (primary) first, then b.R. b.R's plain `bar` at 8..11 is excluded.
    assert_eq!(pairs(&refs), vec![
        (file, range(18, 21)),
        (file2, range(4, 7)),
    ]);
}

#[test]
fn test_string_def_returns_quoted_range_for_def() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "\"foo\" <- 1\nfoo\n");

    let refs = find_references(&db, file, offset(11), true);
    assert_eq!(ranges(&refs), vec![range(0, 5), range(11, 14)]);
}

// --- Cross-file variable references ---

#[test]
fn test_cross_file_via_source() {
    // helpers.R defines `helper`; script.R sources it and uses it.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "helper <- function() 1\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nhelper\n");

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let refs = find_references(&db, script, offset(use_start), true);

    // script.R (primary) first with its use, then helpers.R with the def.
    assert_eq!(pairs(&refs), vec![
        (script, range(use_start, use_start + 6)),
        (helpers, range(0, 6)),
    ]);
}

#[test]
fn test_cross_file_ambiguous_binding_includes_both_defs() {
    // helpers.R binds `foo` on both arms of a top-level `if`/`else`, so the
    // name has two candidate definitions. script.R sources it and uses `foo`.
    // The use resolves to both candidates through the multi-target export
    // forward, so find-references reports both defs alongside the use.
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", "if (cond) foo <- 1 else foo <- 2\n");
    let script = upsert(&mut db, "script.R", "source(\"helpers.R\")\nfoo\n");

    let use_start = "source(\"helpers.R\")\n".len() as u32;
    let refs = find_references(&db, script, offset(use_start), true);

    // script.R (primary) first with its use, then helpers.R with both defs.
    assert_eq!(pairs(&refs), vec![
        (script, range(use_start, use_start + 3)),
        (helpers, range(10, 13)),
        (helpers, range(24, 27)),
    ]);
}

#[test]
fn test_different_binding_not_included() {
    // file2 has its own `foo` binding. Cursor on file1's `foo` must not
    // include file2's `foo`.
    let mut db = OakDatabase::new();
    let file1 = upsert(&mut db, "a.R", "foo <- 1\nfoo\n");
    let _file2 = upsert(&mut db, "b.R", "foo <- 99\nfoo\n");

    let refs = find_references(&db, file1, offset(0), true);
    assert_eq!(pairs(&refs), vec![
        (file1, range(0, 3)),
        (file1, range(9, 12)),
    ]);
}

#[test]
fn test_locally_scoped_stays_in_file() {
    // Parameter `x` is function-scoped, so only file1 is searched even though
    // file2 has same-name occurrences.
    let mut db = OakDatabase::new();
    let file1 = upsert(&mut db, "a.R", "f <- function(x) {\n  x + 1\n}\n");
    let _file2 = upsert(&mut db, "b.R", "x <- 99\nx\n");

    let param_offset = TextSize::from("f <- function(".len() as u32);
    let refs = find_references(&db, file1, param_offset, true);
    assert_eq!(pairs(&refs), vec![
        (file1, range(14, 15)),
        (file1, range(21, 22)),
    ]);
}

#[test]
fn test_cross_file_references_span_both_sourcing_files() {
    // `a.R` and `b.R` each define their own `foo`, source `helpers.R`, and use
    // `foo` again. Both sourcing files are separate possible runtimes of
    // `helpers.R`, so a references search from `helpers.R`'s `foo` must cover
    // both, not just the alphabetically-first one.
    let mut db = OakDatabase::new();
    let a_source = "foo <- 1\nsource(\"helpers.R\")\nfoo\n";
    let b_source = "foo <- 2\nsource(\"helpers.R\")\nfoo\n";
    let a = upsert(&mut db, "a.R", a_source);
    let b = upsert(&mut db, "b.R", b_source);
    let helpers = upsert(&mut db, "helpers.R", "foo\n");
    place_in_workspace_scripts(&mut db, vec![a, b, helpers]);

    let a_use = a_source.rfind("foo").unwrap() as u32;
    let b_use = b_source.rfind("foo").unwrap() as u32;

    let refs = find_references(&db, helpers, offset(0), true);
    // helpers.R (cursor's file) first, then a.R and b.R alphabetically by
    // path, def before use within each sourcing file.
    assert_eq!(pairs(&refs), vec![
        (helpers, range(0, 3)),
        (a, range(0, 3)),
        (a, range(a_use, a_use + 3)),
        (b, range(0, 3)),
        (b, range(b_use, b_use + 3)),
    ]);
}

// --- Bare name <-> namespace bridge ---

#[test]
fn test_package_symbol_bridges_to_namespace_access() {
    // `foo` is defined in workspace package `pkg`. A reference search from the
    // bare name also surfaces `pkg::foo` qualified sites, since they name the
    // same binding. `script.R`'s bare `foo` doesn't resolve to `pkg` (no
    // attach), so it isn't included.
    let mut db = OakDatabase::new();
    let foo_file =
        install_workspace_package(&mut db, "pkg", &["foo"], "foo.R", "foo <- function() 1\n");
    let script = upsert(&mut db, "script.R", "pkg::foo()\nfoo\n");

    // Cursor on the def `foo` at offset 0.
    let refs = find_references(&db, foo_file, offset(0), true);

    // `pkg`'s def (primary) first, then `pkg::foo` in script.R (5..8). The
    // bare `foo` in script.R (11..14) is excluded.
    assert_eq!(pairs(&refs), vec![
        (foo_file, range(0, 3)),
        (script, range(5, 8)),
    ]);
}

#[test]
fn test_namespace_access_bridges_to_bare_name() {
    // The inverse of `test_package_symbol_bridges_to_namespace_access`: a cursor
    // on `mypkg::foo` resolves `foo` in `mypkg` and runs the variable path, so
    // it surfaces the bare `foo` use that attaches `mypkg` too. `script.R` does
    // `library(mypkg)`, so its bare `foo` resolves to the same binding. `mypkg`
    // is a workspace package, so its editable def is included.
    let mut db = OakDatabase::new();
    let pkg_file =
        install_workspace_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nmypkg::foo()\nfoo\n");

    // Cursor on the `foo` in `mypkg::foo` (offset 22).
    let refs = find_references(&db, script, offset(22), true);

    // script.R (primary) first: the `mypkg::foo` qualified site (22..25) then the
    // bare `foo` use (28..31). Then `mypkg`'s def in a.R (0..3).
    assert_eq!(pairs(&refs), vec![
        (script, range(22, 25)),
        (script, range(28, 31)),
        (pkg_file, range(0, 3)),
    ]);
}

#[test]
fn test_namespace_access_excludes_installed_package_def() {
    // Same shape as the workspace bridge, but `mypkg` is an *installed* package.
    // Its source is read-only, so the def in a.R is dropped. Only the workspace
    // sites in script.R survive: the `mypkg::foo` qualified site and the bare
    // `foo` use that resolves through the attach.
    let mut db = OakDatabase::new();
    let _pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nmypkg::foo()\nfoo\n");

    let refs = find_references(&db, script, offset(22), true);
    assert_eq!(pairs(&refs), vec![
        (script, range(22, 25)),
        (script, range(28, 31)),
    ]);
}

#[test]
fn test_namespace_access_to_reexport_finds_source_definition() {
    // `reexport` only imports `foo`, so the `Exported` fallback reaches its
    // definition in `source`. `collect_package_qualified_uses()` only matches
    // qualifiers naming the defining package, so the result includes
    // `source::foo` but omits `reexport::foo`, the cursor site.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "source",
        &["foo"],
        "foo.R",
        "foo <- function() 1\n",
    );
    install_library_package_files(&mut db, "reexport", &[], &[]);
    let namespace = Namespace::parse("importFrom(source, foo)\nexport(foo)\n").unwrap();
    let reexport = default_package(&db, "reexport").unwrap();
    reexport.set_namespace_override(&mut db).to(Some(namespace));
    let script = upsert(&mut db, "script.R", "reexport::foo()\nsource::foo()\n");

    let refs = find_references(&db, script, offset(10), true);
    assert_eq!(pairs(&refs), vec![(script, range(24, 27))]);
}

#[test]
fn test_internal_access_to_reexport_does_not_reach_source_definition() {
    // R's `reexport:::foo` fails because `:::` doesn't search imports, so the
    // search matches `reexport:::foo` by text and never reaches `source::foo`.
    let mut db = OakDatabase::new();
    install_library_package(
        &mut db,
        "source",
        &["foo"],
        "foo.R",
        "foo <- function() 1\n",
    );
    install_library_package_files(&mut db, "reexport", &[], &[]);
    let namespace = Namespace::parse("importFrom(source, foo)\nexport(foo)\n").unwrap();
    let reexport = default_package(&db, "reexport").unwrap();
    reexport.set_namespace_override(&mut db).to(Some(namespace));
    let script = upsert(&mut db, "script.R", "reexport:::foo()\nsource::foo()\n");

    let refs = find_references(&db, script, offset(12), true);
    assert_eq!(pairs(&refs), vec![(script, range(11, 14))]);
}

#[test]
fn test_cursor_in_installed_package_finds_references() {
    // The cursor is in installed-package source itself: the user has navigated
    // into `mypkg` and runs find-references on its `foo`. Here library hits are
    // wanted, so the exclusion is lifted. We get the def and the sibling use
    // inside `mypkg`, plus the bare `foo` in the workspace script that attaches
    // it.
    let mut db = OakDatabase::new();
    let pkg_file = install_library_package(
        &mut db,
        "mypkg",
        &["foo"],
        "a.R",
        "foo <- function() 1\nfoo()\n",
    );
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    // Cursor on the def `foo` at offset 0 inside the package file.
    let refs = find_references(&db, pkg_file, offset(0), true);

    // a.R (primary, the library file) first: def (0..3) then the sibling use
    // `foo()` (20..23). Then the workspace use in script.R (15..18).
    assert_eq!(pairs(&refs), vec![
        (pkg_file, range(0, 3)),
        (pkg_file, range(20, 23)),
        (script, range(15, 18)),
    ]);
}

#[test]
fn test_cursor_in_installed_package_excludes_other_packages() {
    // Cursor in `mypkg` source again, but now a *second* installed package,
    // `otherpkg`, also calls `mypkg::foo`. References within `mypkg` and in the
    // workspace are kept, but the hit inside `otherpkg` is dropped: it's
    // read-only source the user didn't navigate into.
    let mut db = OakDatabase::new();
    let mypkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 1\n");
    let _otherpkg_file = install_library_package(&mut db, "otherpkg", &[], "b.R", "mypkg::foo()\n");
    let script = upsert(&mut db, "script.R", "mypkg::foo()\n");

    // Cursor on the def `foo` at offset 0 inside `mypkg`.
    let refs = find_references(&db, mypkg_file, offset(0), true);

    // `mypkg`'s def (primary) and the workspace `mypkg::foo` site. `otherpkg`'s
    // `mypkg::foo` is excluded.
    assert_eq!(pairs(&refs), vec![
        (mypkg_file, range(0, 3)),
        (script, range(7, 10)),
    ]);
}

#[test]
fn test_cursor_in_non_dependency_installed_package_finds_references() {
    // `mypkg` is not a workspace dependency, so `all_used_files()` excludes it.
    // Reference search must still include the cursor package.
    let mut db = OakDatabase::new();
    let files = install_library_package_files(&mut db, "mypkg", &["foo"], &[
        ("a.R", "foo <- function() 1\nfoo()\n"),
        ("b.R", "foo()\n"),
    ]);
    let (a_file, b_file) = (files[0], files[1]);
    let _script = upsert(&mut db, "script.R", "1 + 1\n");

    let refs = find_references(&db, a_file, offset(0), true);

    assert_eq!(pairs(&refs), vec![
        (a_file, range(0, 3)),
        (a_file, range(20, 23)),
        (b_file, range(0, 3)),
    ]);
}

#[test]
fn test_cross_package_references_via_library() {
    // A script attaches `mypkg` and uses its exported `foo`. The use resolves
    // through the package layer to the binding in the package file, confirming
    // the resolver follows the attach. The def lives in an
    // installed package, so it is excluded from the results: only the script
    // use is reported, with or without `include_declaration`.
    let mut db = OakDatabase::new();
    let _pkg_file =
        install_library_package(&mut db, "mypkg", &["foo"], "a.R", "foo <- function() 42\n");
    let script = upsert(&mut db, "script.R", "library(mypkg)\nfoo\n");

    let use_start = "library(mypkg)\n".len() as u32;
    let refs = find_references(&db, script, offset(use_start), true);
    assert_eq!(pairs(&refs), vec![(
        script,
        range(use_start, use_start + 3)
    )]);

    let refs = find_references(&db, script, offset(use_start), false);
    assert_eq!(pairs(&refs), vec![(
        script,
        range(use_start, use_start + 3)
    )]);
}

#[test]
fn test_cross_file_references_reach_past_a_lazy_source_call() {
    // `load()` can source `helpers.R` after `after` is defined, so its context
    // remains unpinned and references include `after` in `main.R`.
    let mut db = OakDatabase::new();
    let main_source =
        "load <- function() source(\"helpers.R\")\nsource(\"helpers.R\")\nafter <- 1\nafter\n";
    let main = upsert(&mut db, "main.R", main_source);
    let helpers = upsert(&mut db, "helpers.R", "after\n");
    place_in_workspace_scripts(&mut db, vec![helpers, main]);

    let def = main_source.find("after <- 1").unwrap() as u32;
    let use_ = main_source.rfind("after").unwrap() as u32;

    let refs = find_references(&db, helpers, offset(0), true);
    assert_eq!(pairs(&refs), vec![
        (helpers, range(0, 5)),
        (main, range(def, def + 5)),
        (main, range(use_, use_ + 5)),
    ]);
}

// --- Notebooks ---

#[test]
fn test_notebook_references_span_cells() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &[
        "x <- 1\n",
        "x + 1\n",
        "f <- function() x\n",
    ]);

    let refs = find_references(&db, cells[0], offset(0), true);

    // Results sort by URL, which here matches document order.
    assert_eq!(pairs(&refs), vec![
        (cells[0], range(0, 1)),
        (cells[1], range(0, 1)),
        (cells[2], range(16, 17)),
    ]);
}

#[test]
fn test_notebook_references_exclude_use_before_definition() {
    // The top-level use in cell 0 runs before cell 1 defines `x`.
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x\n", "x <- 1\n", "x\n"]);

    let refs = find_references(&db, cells[1], offset(0), true);

    assert_eq!(pairs(&refs), vec![
        (cells[1], range(0, 1)),
        (cells[2], range(0, 1)),
    ]);
}

#[test]
fn test_notebook_references_include_function_body_in_earlier_cell() {
    // A function body runs after the cells have run, so its use in cell 0
    // reaches the definition in cell 1.
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["f <- function() x\n", "x <- 1\n"]);

    let refs = find_references(&db, cells[1], offset(0), true);

    assert_eq!(pairs(&refs), vec![
        (cells[1], range(0, 1)),
        (cells[0], range(16, 17)),
    ]);
}

#[test]
fn test_notebook_references_stop_at_shadowing_cell() {
    let mut db = OakDatabase::new();
    let cells = open_notebook(&mut db, "nb.ipynb", &["x <- 1\n", "x\n", "x <- 2\n", "x\n"]);

    let refs = find_references(&db, cells[0], offset(0), true);

    assert_eq!(pairs(&refs), vec![
        (cells[0], range(0, 1)),
        (cells[1], range(0, 1)),
    ]);
}

#[test]
fn test_repeated_source_calls_reference_both_packages() {
    let mut db = OakDatabase::new();
    let a = install_library_package(&mut db, "a", &["f"], "f.R", "f <- function() 1\n");
    let b = install_library_package(&mut db, "b", &["f"], "f.R", "f <- function() 2\n");
    let main = upsert(
        &mut db,
        "main.R",
        "library(a)\nsource(\"h.R\")\nlibrary(b)\nsource(\"h.R\")\n",
    );
    let helper = upsert(&mut db, "h.R", "f()\n");
    let qualified = upsert(&mut db, "qualified.R", "a::f()\nb::f()\n");
    place_in_workspace_scripts(&mut db, vec![main, helper, qualified]);
    let refs = find_references(&db, helper, offset(0), false);
    assert_eq!(pairs(&refs), vec![
        (helper, range(0, 1)),
        (qualified, range(3, 4)),
        (qualified, range(10, 11))
    ]);
    for (definition, qualified_range) in [(a, range(3, 4)), (b, range(10, 11))] {
        let refs = find_references(&db, definition, offset(0), false);
        assert_eq!(pairs(&refs), vec![
            (helper, range(0, 1)),
            (qualified, qualified_range)
        ]);
    }
}

#[test]
fn references_include_string_heads_but_not_ordinary_strings() {
    let mut db = OakDatabase::new();
    let file = upsert(
        &mut db,
        "test.R",
        r#"foo <- function(x) x; "foo"(1); foo("foo")"#,
    );
    for cursor in [0, 24] {
        assert_eq!(ranges(&find_references(&db, file, offset(cursor), true)), [
            range(0, 3),
            range(22, 27),
            range(32, 35)
        ]);
    }
}

// --- Argument names of callers ---

/// `source` without its `@` markers, and the ranges they delimit.
fn unmarked(source: &str) -> (String, Vec<TextRange>) {
    let mut text = String::new();
    let mut found = Vec::new();
    for (index, piece) in source.split('@').enumerate() {
        let start = TextSize::of(&text);
        text.push_str(piece);
        if index % 2 == 1 {
            found.push(TextRange::new(start, TextSize::of(&text)));
        }
    }
    assert_eq!(source.matches('@').count(), 2 * found.len());
    (text, found)
}

/// Check the full set of references with and without the declaration.
/// The first two marks in the first file are the parameter and a read in
/// the body. Both must give the same references.
fn check_files(db: &OakDatabase, files: &[File], sources: &[&str]) {
    let marks: Vec<_> = sources.iter().map(|source| unmarked(source).1).collect();
    let found = |cursor: TextRange, include_declaration| {
        let refs = find_references(db, files[0], cursor.start(), include_declaration);
        let found = |file: &File| {
            let refs = refs.iter().filter(|site| site.file == *file);
            refs.map(|site| site.range).collect::<Vec<_>>()
        };
        assert!(refs.iter().all(|site| files.contains(&site.file)));
        files.iter().map(found).collect::<Vec<_>>()
    };
    let mut without_declaration = marks.clone();
    without_declaration[0].remove(0);
    for cursor in &marks[0][..2] {
        assert_eq!((sources, found(*cursor, true)), (sources, marks.clone()));
        assert_eq!(
            (sources, found(*cursor, false)),
            (sources, without_declaration.clone())
        );
    }
}

/// Like [`check_files()`], for one file.
fn check_marked(source: &str) {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &unmarked(source).0);
    check_files(&db, &[file], &[source]);
}

/// Each row follows `h <- function(<formals>) width`. Mark the argument
/// names that may select `width`.
fn check_callers(formals: &str, rows: &[&str]) {
    for calls in rows {
        let formals = formals.replacen("width", "@width@", 1);
        check_marked(&format!("h <- function({formals}) @width@\n{calls}\n"));
    }
}

#[test]
fn test_argument_names_of_direct_calls() {
    check_callers("width = 0, ...", &[
        "h(@width@ = 10)",
        "h(@w@ = 10)",
        r#"h(@"width"@ = 10)"#,
        r#"h(@"w"@ = 10)"#,
        "h(@`width`@ = 10)",
        // Matching compares the decoded string.
        r#"h(@"\x77idth"@ = 10)"#,
        // Oak doesn't decode escapes in backticks.
        r"h(`\x77idth` = 10)",
        // The value isn't a reference, even if it has the same name.
        "width <- 42; h(@width@ = width); h(@w@ = width)",
        // The name selects `width` although 42 supplies its value.
        "h(@width@ = , 42)",
        "h(@width@ = )",
        // No name to report.
        "h(10); h()",
        // The exact `width` leaves `w` for `...`.
        "h(@width@ = 1, w = 2)",
        "k <- function(width) width; k(width = 1)",
        "quote(h(width = 1)); bquote(h(width = .(h(@w@ = 1))))",
        "f <- function() { h(@w@ = 1); function() h(@width@ = 2) }",
        "g <- h; g(@w@ = 1)",
    ]);
    // For `w` to select `width`, an exact name must take `weight`.
    check_callers("width, weight = 1", &[
        "h(w = 1)",
        "h(@wi@ = 1); h(we = 1)",
        "h(@w@ = 1, weight = 2)",
        "h(w = 1, we = 2)",
    ]);
}

/// The argument expression refers to the caller's variable, and the argument
/// name to the parameter. Neither search gives the other's result, and no search
/// starts from the argument name.
#[test]
fn test_argument_names_are_not_uses_of_a_variable() {
    let source = "h <- function(width) width\nwidth <- 42\nh(w = width)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    for cursor in [27, 45] {
        let refs = find_references(&db, file, offset(cursor), true);
        assert_eq!(ranges(&refs), vec![range(27, 32), range(45, 50)]);
    }
    assert_eq!(find_references(&db, file, offset(41), true), vec![]);
}

#[test]
fn test_argument_names_through_a_wrapper() {
    check_callers("width = 0, ...", &[
        "relay <- function(...) h(...)\nrelay(@w@ = 10); relay(@width@ = 1); relay(1)",
        "relay <- function(...) h(...)\nwidth <- 42; relay(@w@ = width)",
        "relay <- function(...) h(...)\nrelay(@width@ = )",
        "relay <- function(...) { cat(1); if (k) h(...) }\nrelay(@w@ = 10)",
        "relay <- function(...) lapply(1:2, function(i) h(i, ...))\nrelay(@w@ = 10)",
        // Both `width` and `w` match the wrapper's own `width`.
        "relay <- function(width, ...) h(...)\nrelay(width = 10); relay(w = 1)",
        "relay <- function(width, ...) h(@w@ = width)\nrelay(width = 10)",
        // `w` abbreviates `widths` until another argument takes it.
        "relay <- function(widths, ...) h(...)\nrelay(w = 10); relay(widths = 1, @w@ = 10)",
        // Only an exact name matches a parameter after `...`.
        "relay <- function(..., widths = 0) h(...)\nrelay(@w@ = 10); relay(widths = 10)",
        // The wrapper supplies `width` itself.
        "relay <- function(...) h(@width@ = 1, ...)\nrelay(w = 10)",
        // Only one wrapper is followed.
        "relay <- function(...) h(...)\nouter <- function(...) relay(...)\nouter(width = 1)",
    ]);
}

/// An abbreviation beside `...` can count even when its match depends
/// on what `...` contains.
#[test]
fn test_argument_names_beside_dots() {
    check_callers("width = 0, ...", &[
        "relay <- function(...) h(@width@ = 10, ...)\nrelay(); relay(size = 5)",
        // `relay(width = 5)` leaves `w` in the `...` of `h()`.
        "relay <- function(...) h(@w@ = 10, ...)\nrelay()",
        "relay <- function(...) h(..., @w@ = 10)",
        "relay <- function(...) h(..., @w@ = 10, ...)",
        "relay <- function(...) h(@w@ = , ...)",
        "relay <- function(...) h(width = 1, width = 2, w = 3, ...)",
        "relay <- function(...) h(@width@ = 1, w = 3, ...)",
        "relay <- function(...) h(w = 1, wi = 2, ...)",
        "relay <- function(...) h(...)\nouter <- function(...) relay(@width@ = 1, ...)",
        "relay <- function(...) h(...)\nouter <- function(...) relay(@w@ = 1, ...)",
        // The wrapper keeps the name.
        "relay <- function(w, ...) h(...)\nouter <- function(...) relay(w = 1, ...)",
        // It passes `w` on if the `...` supplies `widths`.
        "relay <- function(widths, ...) h(...)\nouter <- function(...) relay(@w@ = 1, ...)",
        "relay <- function(...) c(h(...), h(1, ...))\nouter <- function(...) relay(@w@ = 1, ...)",
        "f <- if (flag) h else unknown\nouter <- function(...) c(f(@w@ = 1, ...), unknown(w = 1, ...))",
    ]);
    // Only an exact name matches a parameter after the dots.
    check_callers("..., width = 0", &[
        "relay <- function(...) h(w = 10, ...); h(@width@ = 1)",
    ]);
    // Oak counts `w` even though `2` is unused whenever `w` selects
    // `width`. The check doesn't reserve space for positional arguments.
    check_callers("width", &["relay <- function(...) h(@w@ = 10, 2, ...)"]);
}

/// In `h(... = 1, ...)`, the first `...` is an argument name that can
/// abbreviate `...arg`. The second forwards arguments.
#[test]
fn test_argument_names_spelled_as_dots() {
    let relay = "relay <- function(...) h(...)";
    let check = |formals: &str, calls: &str| {
        check_marked(&format!("h <- function({formals}) @...arg@\n{calls}\n"));
    };
    for calls in [
        "h(@...@ = 1)",
        "pick <- function(...) h(@...@ = 1, ...)",
        &format!("{relay}\nrelay(@...@ = 1)"),
        &format!("{relay}\npick <- function(...) relay(@...@ = 1, ...)"),
    ] {
        check("@...arg@ = 0, ...", calls);
    }
    // After the dots, only the exact name matches.
    for calls in [
        "h(... = 1); h(@...arg@ = 1)",
        "pick <- function(...) h(... = 1, ...)",
        &format!("{relay}\npick <- function(...) relay(... = 1, ...)"),
    ] {
        check("..., @...arg@ = 9", calls);
    }
}

/// S3 dispatch is a known gap. A search from `width` in `h.default()`
/// should also find `w` in `h(w = 1)`. R passes the argument on to
/// `h.default()`, but the type of the call head identifies only `h()`.
#[test]
fn test_argument_names_from_an_s3_method() {
    check_marked("h <- function(@width@, ...) { @width@; UseMethod('h') }\nh.default <- function(width, ...) width\nh(@w@ = 1)\n");
    check_marked("h <- function(width, ...) { width; UseMethod('h') }\nh.default <- function(@width@, ...) @width@\nh(w = 1)\n");
}

/// Known gap: in the last row, Oak lists `width` in `outer(width = 10)`. The
/// right answer leaves it out: R gives `outer(width = 10)()` the value 0,
/// because the default of `x` reads the `...` of the inner function. The index
/// binds parameters in order, so it finds the outer `...` there.
#[test]
fn test_argument_names_through_the_dots_of_a_default() {
    check_callers("width = 0, ...", &[
        // The inner `...` comes first.
        "outer <- function(...) function(..., x = h(...)) x\nouter(width = 10)",
        // Only `outer()` has a `...`.
        "outer <- function(...) function(x = h(...)) x\nouter(@width@ = 10)",
        "outer <- function(...) function(x = h(...), ...) x\nouter(@width@ = 10)",
    ]);
}

/// The last row has a known gap. Of the argument names, only `w` should
/// count as a reference to `width`. R reads the escaped parameter as `...`,
/// so `pick(width = 9)(weight = 2)` calls `h(w = 1, weight = 2)`.
/// The index misses the escape and finds the `...` of `pick()`, so Oak
/// also lists `width` in `pick(width = 9)`.
#[test]
fn test_argument_names_through_escaped_dots() {
    let check = |pick: &str| {
        check_marked(&format!(
            "h <- function(@width@, weight, ...) @width@\npick <- function(weight, ...) {pick}\n"
        ));
    };
    // `pick()` keeps any exact `weight`, so its `...` can't supply the
    // `weight` that would let `w` select `width`.
    check("function() h(w = 1, ...)\npick(@width@ = 9)()");
    check("function(...) h(@w@ = 1, ...)\npick(width = 9)(weight = 2)");
    check(
        r"function(`\x2e..`) h(@w@ = 1, ...)
pick(@width@ = 9)(weight = 2)",
    );
}

/// In the first row, `pick(width = 5)` leaves `w` for `weight`, and
/// `pick(weight = 5)` leaves it for `width`. Each row checks both reference
/// searches and expects rename to refuse both edits.
#[test]
fn test_one_argument_name_for_two_parameters_beside_dots() {
    // The calls, and whether the name is found from `width` and from `weight`.
    let rows = [
        ("pick <- function(...) h(@w@ = 10, ...)", true, true),
        ("pick <- function(...) h(..., @w@ = 10)", true, true),
        // An exact `width` or `weight` would appear twice, so neither
        // can disambiguate `w` in an accepted call.
        ("pick <- function(...) h(@w@ = 10, ..., ...)", false, false),
        ("pick <- function(...) h(..., @w@ = 10, ...)", false, false),
        // Without `...`, `w` is ambiguous.
        ("h(@w@ = 10)", false, false),
        ("pick <- function(...) relay(@w@ = 10, ...)", true, true),
        // `keep()` keeps an exact `weight`.
        ("pick <- function(...) keep(@w@ = 10, ...)", false, true),
        // The function that has the `...` keeps its own parameters.
        ("own <- function(weight, ...) h(@w@ = 10, ...)", false, true),
        ("own <- function(..., weight) h(@w@ = 10, ...)", false, true),
        (
            "own <- function(width, weight, ...) h(@w@ = 10, ...)",
            false,
            false,
        ),
        (
            "own <- function(weight, ...) function(i) h(@w@ = i, ...)",
            false,
            true,
        ),
        (
            "own <- function(weight, ...) function(i, ...) h(@w@ = i, ...)",
            true,
            true,
        ),
    ];
    let unmark = |text: &str| text.replace('@', "");
    let relays = "relay <- function(...) h(...)\nkeep <- function(..., weight) h(...)\n";
    for (calls, from_width, from_weight) in rows {
        let calls_for = |is_found| match is_found {
            true => calls.to_string(),
            false => unmark(calls),
        };
        let width = format!(
            "h <- function(@width@, weight, ...) c(@width@, weight)\n{relays}{}\n",
            calls_for(from_width)
        );
        let weight = format!(
            "h <- function(width, @weight@, ...) c(width, @weight@)\n{relays}{}\n",
            calls_for(from_weight)
        );
        check_marked(&width);
        check_marked(&weight);
        check_rename(&width, false);
        check_rename(&weight, false);
    }
}

/// For `w` to pass `relay()`, the `...` has to supply `wider`. Then `wide` passes
/// too, and it takes the parameter by its exact name.
#[test]
fn test_argument_names_that_pass_a_wrapper_together() {
    check_marked("h <- function(@wide@, ...) list(@wide@, ...)\nrelay <- function(wider, ...) h(...)\npick <- function(...) relay(w = 10, @wide@ = 11, ...)\n");
    check_marked("h <- function(@hac@, ...) list(@hac@, ...)\nrelay <- function(hab, ...) h(...)\npick <- function(...) relay(h = 1, ha = 2, ...)\n");
    check_marked("h <- function(@hac@, ...) list(@hac@, ...)\nrelay <- function(hab, hit, ...) h(...)\npick <- function(...) relay(h = 1, @ha@ = 2, ...)\n");
}

/// `relay()` can forward one argument without forwarding another.
/// Each row searches the same program from two parameters of `h()`.
#[test]
fn test_argument_names_that_pass_a_wrapper_alone() {
    let programs = [
        // `pick(widths = 0)` forwards `width`, leaving `weight` for `w`.
        // `pick(weights = 0)` does the reverse. With both, `w = 1` is unused.
        [
            "h <- function(@width@, weight) c(@width@, weight)
relay <- function(widths, weights, ...) h(@w@ = 1, ...)
pick <- function(...) relay(@width@ = 2, weight = 3, ...)",
            "h <- function(width, @weight@) c(width, @weight@)
relay <- function(widths, weights, ...) h(@w@ = 1, ...)
pick <- function(...) relay(width = 2, @weight@ = 3, ...)",
        ],
        // In `pick(widths = 0)`, `relay()` keeps `w = 2` and forwards
        // `width = 3`. Forwarding `w = 2` would duplicate `w = 1` in `h()`.
        [
            "h <- function(w, @width@) c(w, @width@)
relay <- function(weight, widths, ...) h(..., w = 1)
pick <- function(...) relay(w = 2, @width@ = 3, ...)",
            "h <- function(@w@, width) c(@w@, width)
relay <- function(weight, widths, ...) h(..., @w@ = 1)
pick <- function(...) relay(w = 2, width = 3, ...)",
        ],
        // `relay()` always forwards `wi`. It can forward `w = 2` only if
        // `...` supplies `weight`, and then `h()` gets two exact names for `w`.
        [
            "h <- function(@width@, ..., w = 0) c(@width@, w)
relay <- function(weight, ...) h(..., w = 1)
pick <- function(...) relay(@wi@ = 1, w = 2, ...)",
            "h <- function(width, ..., @w@ = 0) c(width, @w@)
relay <- function(weight, ...) h(..., @w@ = 1)
pick <- function(...) relay(wi = 1, w = 2, ...)",
        ],
    ];
    for [first, second] in programs {
        assert_eq!(unmarked(first).0, unmarked(second).0);
        check_marked(first);
        check_marked(second);
    }
}

/// R rejects the call to `h()` whenever `relay()` forwards any of the
/// named arguments written in `pick()`.
#[test]
fn test_argument_names_that_pass_a_wrapper_in_vain() {
    // `wi` and `wid` both need `widths`, so they compete whenever they arrive.
    check_marked(
        "h <- function(@width@, weight = 0) c(@width@, weight)
relay <- function(widths, ...) h(...)
pick <- function(...) relay(wi = 2, wid = 3, ...)",
    );
    // Even if `width` arrives without `weight`, it leaves `w = 1` unused.
    check_marked(
        "h <- function(@width@) @width@
relay <- function(widths, weights, ...) h(@w@ = 1, ...)
pick <- function(...) relay(width = 2, weight = 3, ...)",
    );
}

/// Oak can count `w` as a reference to `weight` even when the exact name
/// needed to disambiguate `w` leaves another argument unused.
#[test]
fn test_two_abbreviations_beside_dots() {
    let pick = "pick <- function(...) h(@w@ = 1, wi = 2, ...)";
    // In `pick(width = 5)`, `w` selects `weight` and `wi` goes to `...`.
    check_marked(&format!(
        "h <- function(width, @weight@, ...) c(width, @weight@)\n{pick}"
    ));
    // Oak also counts `w` here, an accepted false positive. It needs an exact `width` to select
    // `weight`, but then `h()` has no `...` to take `wi = 2`.
    check_marked(&format!(
        "h <- function(width, @weight@) c(width, @weight@)\n{pick}"
    ));
}

#[test]
fn test_argument_names_in_pipes() {
    check_callers("width = 0, ...", &[
        "1 |> h(@w@ = 10)",
        "1 |> h()",
        // The name counts and the `_` doesn't.
        "1 |> h(@width@ = _)",
        "relay <- function(...) h(...)\n1 |> relay(@width@ = _); 1 |> relay(@w@ = 10)",
        "relay <- function(...) 1 |> h(...)\nrelay(@w@ = 10)",
        "relay <- function(...) 1 |> h(@width@ = _, ...)\nrelay(size = 10)",
    ]);
}

/// Oak can't place the input of `%>%`, so it reports no argument names
/// from the pipe stage.
#[test]
fn test_argument_names_beside_an_unplaced_input() {
    check_callers("width = 0, ...", &[
        "1 %>% h(width = 10)",
        "library(magrittr)\n1 %>% h(width = 10)\nh(@width@ = 10)",
        "relay <- function(...) h(...)\n1 %>% relay(width = 10)",
        "relay <- function(...) 1 %>% h(...)\nrelay(width = 10)",
    ]);
}

/// A match in `h()` counts even if the outer call or forwarding site
/// may run another function.
#[test]
fn test_argument_names_with_several_possible_functions() {
    check_callers("width = 0, ...", &[
        "f <- if (flag) h else rev\nf(@width@ = 1); h(@w@ = 1)",
        "relay <- function(...) h(...)\nf <- if (flag) h else relay\nf(@width@ = 1); relay(@w@ = 1)",
        "f <- if (flag) h else unknown\nf(@width@ = 1); h(@w@ = 1)",
        "relay <- function(...) { if (flag) h <- rev; h(...) }\nrelay(@width@ = 1)",
        "f <- if (flag) h else rev\nrelay <- function(...) c(f(...), h(...))\nrelay(@w@ = 1)",
        "f <- if (flag) h else rev\nrelay <- function(...) f(...)\nrelay(@w@ = 1)",
        "unknown(width = 1); h(@w@ = 1)",
        "relay <- function(...) c(unknown(...), h(...))\nrelay(@w@ = 1)",
    ]);
}

/// Known gap. Oak misses `width` in `relay(FALSE, width = 1)`. R forwards
/// it to `h()` because the assignment doesn't run. Oak sees a possible
/// assignment to `...` and follows no arguments through that splice.
#[test]
fn test_argument_names_through_dots_with_a_conditional_assignment() {
    check_callers("width", &[
        "relay <- function(k, ...) { if (k) `...` <- 1; h(...) }\nrelay(FALSE, width = 1); h(@w@ = 1)",
    ]);
}

/// Known gap. Oak misses `width` in the first row. The decoded name `a\b`
/// contains a backslash, so Oak treats it like a name with an undecoded
/// escape and skips argument matching for the whole call.
#[test]
fn test_argument_names_beside_an_unreadable_name() {
    check_callers("width, ...", &[
        r#"h(width = 1, "a\\b" = 2)"#,
        r#"h(@width@ = 1, "ab" = 2)"#,
    ]);
}

/// Search the same program from different parameters. A name can count
/// for more than one function even when rename refuses to edit it.
#[test]
fn test_argument_names_from_each_possible_function() {
    let programs: &[&[(&str, bool)]] = &[
        &[
            (
                "h <- function(@width@ = 0, ...) @width@
b <- function(weight = 1, ...) weight
f <- if (flag) h else b
f(@w@ = 10); f(@width@ = 1); f(weight = 1)",
                false,
            ),
            (
                "h <- function(width = 0, ...) width
b <- function(@weight@ = 1, ...) @weight@
f <- if (flag) h else b
f(@w@ = 10); f(width = 1); f(@weight@ = 1)",
                false,
            ),
        ],
        // A conditional redefinition.
        &[
            (
                "h <- function(@width@ = 0) @width@
if (flag) h <- function(weight = 1) weight
h(@w@ = 10)",
                false,
            ),
            (
                "h <- function(width = 0) width
if (flag) h <- function(@weight@ = 1) @weight@
h(@w@ = 10)",
                false,
            ),
        ],
        // `w` can reach `h()` directly or through `relay()`.
        &[
            (
                "h <- function(@width@ = 0, ...) @width@
relay <- function(size, ...) h(size, ...)
f <- if (flag) h else relay
f(@w@ = 1, size = 2)",
                false,
            ),
            (
                "h <- function(width = 0, ...) width
relay <- function(@size@, ...) h(@size@, ...)
f <- if (flag) h else relay
f(w = 1, @size@ = 2)",
                false,
            ),
        ],
        &[(
            "h <- function(@width@ = 0) @width@
f <- if (flag) h else unknown
f(@w@ = 1)",
            false,
        )],
        // `b()` rejects the first call because it has no `size` parameter.
        &[
            (
                "h <- function(@width@ = 0, ...) @width@
b <- function(wide = 1) wide
f <- if (flag) h else b
f(@wi@ = 1, size = 2); f(@wi@ = 1)",
                false,
            ),
            (
                "h <- function(width = 0, ...) width
b <- function(@wide@ = 1) @wide@
f <- if (flag) h else b
f(wi = 1, size = 2); f(@wi@ = 1)",
                false,
            ),
        ],
        // The same rejection occurs inside `relay()`.
        &[
            (
                "h <- function(@width@ = 0, ...) @width@
b <- function(wide = 1) wide
relay <- function(...) { if (flag) h <- b; h(...) }
relay(@wi@ = 1, size = 2); relay(@wi@ = 1)",
                false,
            ),
            (
                "h <- function(width = 0, ...) width
b <- function(@wide@ = 1) @wide@
relay <- function(...) { if (flag) h <- b; h(...) }
relay(wi = 1, size = 2); relay(@wi@ = 1)",
                false,
            ),
        ],
        // The assignment excludes `f()` from both searches. The separate
        // call to `b()` in `relay()` still counts for `weight`.
        &[
            (
                "h <- function(y, @width@ = 0) @width@
b <- function(y, weight = 1) weight
f <- if (flag) h else b
f(y, w = 1)[1] <- 2",
                false,
            ),
            (
                "h <- function(y, width = 0) width
b <- function(y, @weight@ = 1) @weight@
f <- if (flag) h else b
f(y, w = 1)[1] <- 2",
                false,
            ),
        ],
        &[
            (
                "h <- function(y, @width@ = 0) @width@
b <- function(y, weight = 1) weight
f <- if (flag) h else b
relay <- function(y, ...) { f(y, ...)[1] <- 2; b(y, ...) }
relay(y, w = 1)",
                false,
            ),
            (
                "h <- function(y, width = 0) width
b <- function(y, @weight@ = 1) @weight@
f <- if (flag) h else b
relay <- function(y, ...) { f(y, ...)[1] <- 2; b(y, ...) }
relay(y, @w@ = 1)",
                false,
            ),
        ],
        &[(
            "h <- function(@width@ = 0) @width@
unknown(width = 1)",
            true,
        )],
    ];
    for program in programs {
        let text = unmarked(program[0].0).0;
        for (source, is_renamed) in *program {
            assert_eq!(unmarked(source).0, text);
            check_marked(source);
            check_rename(source, *is_renamed);
        }
    }
}

#[test]
fn test_argument_names_of_a_rejected_call() {
    check_callers("width = 0", &[
        "h(width = 1, height = 2); h(@w@ = 1)",
        "h(width = 1, width = 2)",
        "h(width = 1, w = 2)",
        // The wrapper rejects the call.
        "relay <- function(size, ...) h(...)\nrelay(width = 1, size = 1, size = 2)",
        "relay <- function(...) h(...)\nrelay(width = 1, height = 2); relay(@w@ = 1)",
        "k <- function(width, height) 1\nrelay <- function(...) c(k(...), h(...))\nrelay(width = 1, height = 2)",
    ]);
    // `k()` rejects `w` as unused, but `w` still selects `width` in `h()`.
    check_callers("width = 0, ...", &[
        "k <- function(height) 1\nrelay <- function(...) c(k(...), h(...))\nrelay(@w@ = 1, height = 2)",
    ]);
}

/// An assignment that modifies `h(y)[1]` calls both `h()` and `h<-()`. In
/// `y[h(y)] <- 2`, `h(y)` is an ordinary call.
#[test]
fn test_argument_names_in_assignment_targets() {
    check_callers("x, width = 0", &[
        "h(y, width = 1)[1] <- 2",
        "h(y, width = 1) <- 2",
        "y[h(y, @width@ = 1)] <- 2",
        "names(y)[h(y, @width@ = 1)] <- h(y, @w@ = 1)",
        "relay <- function(...) h(...)\nrelay(y, width = 1)[1] <- 2",
        "relay <- function(y, ...) h(y, ...)[1] <- 2\nrelay(y, width = 1)",
    ]);
}

#[test]
fn test_argument_names_of_a_recursive_call() {
    check_marked("h <- function(@width@, ...) if (@width@ > 1) h(@w@ = 1)\nh(@w@ = 2)\n");
    // The exact name takes `width`, so `w` goes to `...` and then selects
    // `width` in the inner call.
    check_marked("h <- function(@width@, ...) if (@width@ > 1) h(...)\nh(@width@ = 2, @w@ = 1)\n");
}

/// A name that reaches the parameter at several sites is one reference.
#[test]
fn test_one_argument_name_at_several_sites_of_a_function() {
    check_callers("width = 0, ...", &[
        "relay <- function(...) c(h(...), h(...))\nrelay(@w@ = 1)",
    ]);
}

/// The same `w` selects `width` in `a()` and `weight` in `b()`.
#[test]
fn test_one_argument_name_at_two_forwarding_sites() {
    let both = "both <- function(...) c(a(...), b(...))\n";
    check_marked(&format!(
        "a <- function(@width@ = 2, ...) @width@\nb <- function(weight = 3, ...) weight\n{both}both(@w@ = 10); both(@width@ = 10); both(weight = 10)\n"
    ));
    check_marked(&format!(
        "b <- function(@weight@ = 3, ...) @weight@\na <- function(width = 2, ...) width\n{both}both(@w@ = 10); both(width = 10); both(@weight@ = 10)\n"
    ));
}

/// The match limit applies to the whole outer call. If expanding `other()`
/// exceeds it, Oak skips `h()` in the same wrapper but still checks a
/// separate call to `h()`.
#[test]
fn test_argument_names_in_a_call_with_too_many_arguments() {
    let others = vec!["1"; 999].join(", ");
    let relay = |splices: usize| {
        let splices = vec!["..."; splices].join(", ");
        format!("other <- function(...) 1\nrelay <- function(...) {{ other({splices}); h(...) }}")
    };
    check_callers("width = 0, ...", &[
        &format!("{}\nrelay(@width@ = 10, {others})", relay(2)),
        &format!("{}\nrelay(width = 10, {others}); h(@w@ = 10)", relay(2000)),
        &format!(
            "{}\npick <- function(...) relay(@w@ = 10, {others}, ...)",
            relay(2)
        ),
        &format!(
            "{}\npick <- function(...) {{ relay(w = 10, {others}, ...); h(@w@ = 10, ...) }}",
            relay(2000)
        ),
    ]);
}

/// Oak keeps the escapes of a name in backticks, so it can't tell that R reads
/// this parameter as `width`.
#[test]
fn test_argument_names_of_an_escaped_parameter() {
    let source = "h <- function(`\\x77idth`) `\\x77idth`\nh(width = 1); h(`\\x77idth` = 1)\n";
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let refs = find_references(&db, file, offset(14), true);
    assert_eq!(ranges(&refs), vec![range(14, 24), range(26, 36)]);
}

#[test]
fn test_argument_names_across_files() {
    let sources = [
        "h <- function(@width@ = 0, ...) @width@\n",
        "relay <- function(...) h(...)\nh(@w@ = 1)\n",
        "width <- 1\nuser <- function() relay(@w@ = width)\npkg:::h(@width@ = 2)\n",
    ];
    let texts = sources.map(|source| unmarked(source).0);
    let mut db = OakDatabase::new();
    let files = add_workspace_package(&mut db, "pkg", "", &[
        ("a.R", &texts[0]),
        ("b.R", &texts[1]),
        ("c.R", &texts[2]),
    ]);
    check_files(&db, &files, &sources);
}

/// The type of `withr::defer` in the script contains only the shipped
/// declaration. The unqualified `defer` in the package identifies the
/// workspace function itself.
#[test]
fn test_argument_names_of_a_function_with_a_shipped_declaration() {
    let sources = [
        "defer <- function(@later@ = 1, ...) @later@\n",
        "h <- function(...) defer(@later@ = 2)\n",
    ];
    let texts = sources.map(|source| unmarked(source).0);
    let mut db = OakDatabase::new();
    let script = upsert(&mut db, "script.R", "withr::defer(later = 2)\n");
    place_in_workspace_scripts(&mut db, vec![script]);
    let files = add_workspace_package(&mut db, "withr", "export(defer)", &[
        ("a.R", &texts[0]),
        ("b.R", &texts[1]),
    ]);
    check_files(&db, &files, &sources);
}

/// A workspace function counts if the call head's type contains it alongside
/// a shipped declaration, but not if only the declaration identifies it.
#[test]
fn test_argument_names_beside_a_shipped_declaration() {
    let owner = "defer <- function(expr, @later@ = 1, ...) @later@\n";
    let unrelated = "defer <- function(expr, later = 1, ...) later\n";
    // The searches start from the first file.
    let programs = [
        [owner, "f <- if (k) defer else withr::defer\nuser <- function() f(1, @l@ = 2)\n"],
        [owner, "relay <- function(...) { f <- if (k) defer else withr::defer; f(...) }\nuser <- function() relay(1, @l@ = 2)\n"],
        [owner, "own <- function(expr, late) late\nf <- if (k) own else withr::defer\nuser <- function() f(1, l = 2)\n"],
        [owner, "own <- function(expr, late) late\nrelay <- function(...) { f <- if (k) own else withr::defer; f(...) }\nuser <- function() relay(1, l = 2)\n"],
        [
            "own <- function(expr, @late@) @late@\nf <- if (k) own else withr::defer\nuser <- function() f(1, @l@ = 2)\n",
            unrelated,
        ],
        [
            "own <- function(expr, @late@) @late@\nrelay <- function(...) { f <- if (k) own else withr::defer; f(...) }\nuser <- function() relay(1, @l@ = 2)\n",
            unrelated,
        ],
    ];
    for sources in programs {
        let texts = sources.map(|source| unmarked(source).0);
        let mut db = OakDatabase::new();
        let files = add_workspace_package(&mut db, "withr", "export(defer)", &[
            ("a.R", &texts[0]),
            ("b.R", &texts[1]),
        ]);
        check_files(&db, &files, &sources);
        let cursor = unmarked(sources[0]).1[0].start();
        assert!(rename(&db, files[0], cursor, "new_name").is_err());
    }
}

/// A search from a parameter of an installed function excludes argument
/// names in both installed and workspace calls.
#[test]
fn test_argument_names_of_an_installed_function() {
    let mut db = OakDatabase::new();
    let source = "h <- function(width) width\nk <- function() h(width = 1)\n";
    let installed = install_library_package(&mut db, "pkg", &["h"], "h.R", source);
    upsert(&mut db, "test.R", "pkg::h(width = 1)\n");
    let refs = find_references(&db, installed, offset(14), true);
    assert_eq!(pairs(&refs), vec![
        (installed, range(14, 19)),
        (installed, range(21, 26)),
    ]);
}

/// After each edit, an incremental search must agree with a fresh database.
#[test]
fn test_argument_names_after_an_edit() {
    let owner = "h <- function(@width@ = 0, ...) @width@\n";
    let relay = "relay <- function(...) h(...)\n";
    let user = "relay(@w@ = 10)\n";
    let steps = [
        [owner, relay, user],
        // The wrapper keeps the name, then passes it on again.
        [
            owner,
            "relay <- function(w, ...) h(...)\n",
            "relay(w = 10)\n",
        ],
        [owner, relay, user],
        [owner, relay, "relay(1); relay(@width@ = 10)\n"],
        // `w` becomes ambiguous.
        [
            "h <- function(@width@ = 0, weight = 1) @width@\n",
            relay,
            "relay(w = 10)\n",
        ],
        [owner, "", "relay(w = 10)\n"],
        [owner, relay, user],
    ];
    let texts = |step: [&str; 3]| step.map(|source| unmarked(source).0);
    let open = |db: &mut OakDatabase, texts: &[String; 3]| {
        let names = ["a.R", "b.R", "c.R"];
        let files = names.iter().zip(texts);
        let files = files.map(|(name, text)| (*name, text.as_str()));
        add_workspace_package(db, "pkg", "", &files.collect::<Vec<_>>())
    };
    let mut db = OakDatabase::new();
    let files = open(&mut db, &texts(steps[0]));
    for step in steps {
        let texts = texts(step);
        for (file, text) in files.iter().zip(&texts) {
            file.set_source_text_override(&mut db)
                .to(Some(text.clone()));
        }
        check_files(&db, &files, &step);

        let mut new_db = OakDatabase::new();
        let new_files = open(&mut new_db, &texts);
        check_files(&new_db, &new_files, &step);
    }
}

/// Changing only the caller can change which function supplies `...`.
/// If that function keeps `weight`, `w` can no longer select `width`.
#[test]
fn test_argument_names_after_an_edit_of_the_dots_owner() {
    // The caller, and whether `w` is found from `width` and from `weight`.
    let steps = [
        ("own <- function(...) h(@w@ = 10, ...)\n", true, true),
        (
            "own <- function(weight, ...) h(@w@ = 10, ...)\n",
            false,
            true,
        ),
        (
            "own <- function(weight, ...) function(i) h(@w@ = i, ...)\n",
            false,
            true,
        ),
        (
            "own <- function(weight, ...) function(i, ...) h(@w@ = i, ...)\n",
            true,
            true,
        ),
        ("own <- function(...) h(@w@ = 10, ...)\n", true, true),
    ];
    let from_width = "h <- function(@width@, weight, ...) c(@width@, weight)\n";
    let from_weight = "h <- function(width, @weight@, ...) c(width, @weight@)\n";
    let h = unmarked(from_width).0;
    let check = |db: &OakDatabase, files: &[File], step: (&str, bool, bool)| {
        let (marked, in_width, in_weight) = step;
        let text = unmarked(marked).0;
        for (owner, is_found) in [(from_width, in_width), (from_weight, in_weight)] {
            let caller = if is_found { marked } else { text.as_str() };
            check_files(db, files, &[owner, caller]);
        }
    };

    let mut db = OakDatabase::new();
    let text = unmarked(steps[0].0).0;
    let files = add_workspace_package(&mut db, "pkg", "", &[("a.R", &h), ("b.R", &text)]);
    check(&db, &files, steps[0]);
    for step in &steps[1..] {
        let text = unmarked(step.0).0;
        files[1]
            .set_source_text_override(&mut db)
            .to(Some(text.clone()));
        check(&db, &files, *step);

        let mut new_db = OakDatabase::new();
        let new_files =
            add_workspace_package(&mut new_db, "pkg", "", &[("a.R", &h), ("b.R", &text)]);
        check(&new_db, &new_files, *step);
    }
}

/// Rename answers a stricter question. When it accepts, it edits exactly these
/// references. When it refuses, the references are still there.
#[test]
fn test_argument_names_and_rename() {
    let rows = [
        ("h(@w@ = 1); h(@\"width\"@ = 2)", true),
        ("relay <- function(...) h(...)\nrelay(@w@ = 1); h(1)", true),
        // `w` could go to `...`.
        (
            "relay <- function(...) h(@w@ = 1, ...)\nh(@width@ = 1)",
            false,
        ),
        ("f <- if (flag) h else rev\nf(@w@ = 1); h(@w@ = 1)", false),
        ("relay <- function(...) h(@width@ = 1, ...)", false),
        ("1 %>% h(w = 1)\nh(@w@ = 1)", false),
    ];
    for (calls, is_renamed) in rows {
        let source = format!("h <- function(@width@ = 0, ...) @width@\n{calls}\n");
        check_marked(&source);
        check_rename(&source, is_renamed);
    }
}

/// Check that rename edits exactly the marked names, or refuses.
fn check_rename(source: &str, is_renamed: bool) {
    let (text, marks) = unmarked(source);
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &text);
    let edits = rename(&db, file, marks[0].start(), "new_name");
    assert_eq!(
        (source, edits.ok().map(|edits| edit_ranges(&edits))),
        (source, is_renamed.then_some(marks))
    );
}
