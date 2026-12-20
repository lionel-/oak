use biome_rowan::TextRange;
use oak_package_metadata::namespace::Namespace;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::SemanticDiagnostic;
use oak_semantic::ExportWrites;
use oak_semantic::ScopeId;
use oak_semantic::WriteKinds;
use salsa::Setter;
use stdext::SortedVec;

use crate::test_path::file_path;
use crate::testing::install_library;
use crate::tests::file_imports::install_packages;
use crate::tests::test_db::make_package;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::SourceSite;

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

#[test]
fn test_source_call_to_registered_file_resolves_target() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "x <- 1\n"),
        ("w/a.R", "source(\"b.R\")\n"),
    ]);
    let b = files[0];
    let a = files[1];

    let sites = a.source_sites(&db);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].target(), Some(b));
    assert_eq!(sites[0].path(), "b.R");
    assert_eq!(sites[0].scope(), ScopeId::from(0));
}

#[test]
fn test_source_call_to_unregistered_path_keeps_site_with_no_target() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "source(\"nope.R\")\n")]);
    let a = files[0];

    let sites = a.source_sites(&db);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].target(), None);
    assert_eq!(sites[0].path(), "nope.R");
}

#[test]
fn test_two_source_calls_produce_sites_in_call_order() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "b_val <- 1\n"),
        ("w/c.R", "c_val <- 2\n"),
        ("w/a.R", "source(\"b.R\")\nsource(\"c.R\")\n"),
    ]);
    let a = files[2];

    let sites = a.source_sites(&db);
    assert_eq!(sites.len(), 2);
    assert_eq!(sites[0].path(), "b.R");
    assert_eq!(sites[1].path(), "c.R");
    assert!(sites[0].offset() < sites[1].offset());
}

#[test]
fn test_source_call_inside_function_body_has_non_file_scope() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "helper <- 1\n"),
        ("w/a.R", "f <- function() source(\"helpers.R\")\n"),
    ]);
    let a = files[1];

    let sites = a.source_sites(&db);
    assert_eq!(sites.len(), 1);
    assert_ne!(sites[0].scope(), ScopeId::from(0));
}

#[test]
fn test_source_sites_yields_immediate_target_only() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/c.R", "c_val <- 1\n"),
        ("w/b.R", "source(\"c.R\")\n"),
        ("w/a.R", "source(\"b.R\")\n"),
    ]);
    let b = files[1];
    let a = files[2];

    // a sources b, b sources c. a's own semantic_calls() only records the
    // source() call literally in a's text, so c never shows up here.
    let sites = a.source_sites(&db);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].target(), Some(b));
    assert_eq!(sites[0].path(), "b.R");
}

#[test]
fn test_file_with_no_source_calls_has_empty_source_sites() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n")]);
    let a = files[0];

    assert!(a.source_sites(&db).is_empty());
}

#[test]
fn test_source_sites_backdates_across_unrelated_edit() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/b.R", "x <- 1\n"),
        ("w/a.R", "source(\"b.R\")\n"),
    ]);
    let a = files[1];

    let before: Vec<SourceSite> = a.source_sites(&db).clone();
    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("File::source_sites"), 2);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);

    // Appending an unrelated statement changes a's semantic_index but not
    // its source() calls, so `source_sites` re-executes for `a` and returns
    // an unchanged value. `sourcing_files_by_target` reads that value, so it
    // backdates rather than re-executing.
    a.set_source_text_override(&mut db)
        .to(Some("source(\"b.R\")\nx <- 1\n".to_string()));
    let after: Vec<SourceSite> = a.source_sites(&db).clone();
    let _ = a.sourced_by(&db);

    assert_eq!(before, after);
    assert_eq!(db.executions("File::source_sites"), 3);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);
}

#[test]
fn test_source_call_registers_reverse_site() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    assert_eq!(a.sourced_by(&db), &vec![b]);
}

// A global `source()` in a script's `local()` block runs the target in the
// script's frame, so it counts as a top-level call. A private one doesn't.
#[test]
fn test_sourced_by_at_top_level_includes_only_callers_with_file_scope_sites() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/target.R", "x <- 1\n"),
        ("w/top.R", "source('target.R')\n"),
        ("w/local.R", "local({ source('target.R') })\n"),
        ("w/function.R", "f <- function() source('target.R')\n"),
        ("w/braces.R", "{ source('target.R') }\n"),
        (
            "w/both.R",
            "f <- function() source('target.R')\nsource('target.R')\nsource('target.R')\n",
        ),
        ("w/private.R", "local(source('target.R', local = TRUE))\n"),
    ]);
    let target = files[0];
    let top = files[1];
    let local = files[2];
    let function = files[3];
    let braces = files[4];
    let both = files[5];
    let private = files[6];

    assert_eq!(braces.source_sites(&db)[0].scope(), ScopeId::from(0));
    assert_eq!(local.source_sites(&db)[0].scope(), ScopeId::from(0));
    assert_ne!(private.source_sites(&db)[0].scope(), ScopeId::from(0));
    assert_eq!(target.sourced_by(&db), &[
        both, braces, function, local, private, top
    ]);
    assert_eq!(target.sourced_by_at_top_level(&db), &[
        both, braces, local, top
    ]);
}

#[test]
fn test_sourced_by_at_top_level_backdates_when_only_the_call_offset_changes() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/target.R", "x <- 1\n"),
        ("w/caller.R", "source('target.R')\n"),
    ]);
    let target = files[0];
    let caller = files[1];

    assert_eq!(target.sourced_by_at_top_level(&db), &[caller]);
    let offset = caller.source_sites(&db)[0].offset();
    caller
        .set_source_text_override(&mut db)
        .to(Some("\nsource('target.R')\n".to_string()));

    assert_eq!(target.sourced_by_at_top_level(&db), &[caller]);
    assert!(caller.source_sites(&db)[0].offset() > offset);
    assert_eq!(db.executions("top_level_sourcing_files_by_target"), 1);
    assert_eq!(db.executions("File::sourced_by_at_top_level"), 1);
}

/// The top-level callers of `target.R` after each edit to `caller.R`, with
/// the executions of `File::sourced_by_at_top_level()` and of its reverse
/// map since the previous stage. A call in a function body isn't listed, and
/// the caller's top-level targets stay empty and backdate, so neither
/// re-executes. The same call in a top-level branch is listed. An edit that
/// only moves that call leaves the caller's top-level targets equal, so
/// neither re-executes either.
#[test]
fn test_sourced_by_at_top_level_follows_the_call_scope() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/target.R", "x <- 1\n"),
        ("w/caller.R", "y <- 1\n"),
    ]);
    let target = files[0];
    let caller = files[1];
    let mut last = (0, 0);
    let mut stage = |db: &mut TestDb, text: Option<&str>| {
        if let Some(text) = text {
            caller
                .set_source_text_override(db)
                .to(Some(text.to_string()));
        }
        let callers = target.sourced_by_at_top_level(db).clone();
        let executions = (
            db.executions_of("File::sourced_by_at_top_level"),
            db.executions_of("top_level_sourcing_files_by_target"),
        );
        let delta = (executions.0 - last.0, executions.1 - last.1);
        last = executions;
        (callers, delta)
    };

    let empty = stage(&mut db, None);
    let function_body = stage(&mut db, Some("f <- function() source('target.R')\n"));
    let branch = stage(&mut db, Some("if (k) source('target.R')\n"));
    let moved = stage(&mut db, Some("\nif (k) source('target.R')\n"));
    let removed = stage(&mut db, Some("y <- 1\n"));

    assert_eq!([empty, function_body, branch, moved, removed], [
        (vec![], (1, 1)),
        (vec![], (0, 0)),
        (vec![caller], (1, 1)),
        (vec![caller], (0, 0)),
        (vec![], (1, 1)),
    ]);
}

#[test]
fn test_two_sourcing_files_are_ordered_by_path() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/c.R", "source(\"a.R\")\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let c = files[1];
    let b = files[2];

    assert_eq!(a.sourced_by(&db), &vec![b, c]);
}

#[test]
fn test_file_nobody_sources_is_sourced_by_nothing() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "x <- 1\n")]);
    let a = files[0];

    assert!(a.sourced_by(&db).is_empty());
}

#[test]
fn test_unresolved_source_call_contributes_no_reverse_site() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"nope.R\")\n"),
    ]);
    let a = files[0];

    assert!(a.sourced_by(&db).is_empty());
}

#[test]
fn test_file_sourcing_same_target_twice_is_listed_once() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\nsource(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    assert_eq!(a.sourced_by(&db), &vec![b]);

    // Both call positions are still reachable, just through the volatile
    // forward query rather than the position-free reverse one.
    let sites = b.source_sites(&db);
    assert_eq!(sites.len(), 2);
    assert!(sites[0].offset() < sites[1].offset());
}

#[test]
fn test_file_sourcing_itself_does_not_panic_or_recurse() {
    // `source("a.R")` inside `a.R` cycles `semantic_index(a)` through
    // `exports(a)`, so the index gets rebuilt with `NoopImportsResolver`. That
    // resolver leaves `resolve_effects` at its default `None`, so a bare
    // `source()` isn't recognized as effectful and no site is recorded.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "source(\"a.R\")\n")]);
    let a = files[0];

    assert!(a.sourced_by(&db).is_empty());
}

#[test]
fn test_adding_source_call_in_new_file_updates_sourced_by() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];
    assert_eq!(a.sourced_by(&db).len(), 1);

    let root = db.workspace_roots().roots(&db)[0];
    let c = File::new(
        &db,
        file_path("w/c.R"),
        FileRevision::zero(),
        Some("source(\"a.R\")\n".to_string()),
        None,
    );
    root.set_scripts(&mut db).to(vec![a, b, c]);

    assert_eq!(a.sourced_by(&db), &vec![b, c]);
}

#[test]
fn test_edit_above_a_source_call_does_not_invalidate_sourced_by() {
    // Inserting a line above `source("a.R")` shifts its offset, so `b`'s
    // `source_sites` re-executes with a changed value. `sourced_by` carries no
    // offsets, so it stays green through an edit that changed no source edge.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    let _ = a.sourced_by(&db);
    let before = b.source_sites(&db)[0].offset();
    assert_eq!(db.executions("File::sourced_by"), 1);

    b.set_source_text_override(&mut db)
        .to(Some("library(dplyr)\nsource(\"a.R\")\n".to_string()));

    let _ = a.sourced_by(&db);
    assert!(b.source_sites(&db)[0].offset() > before);
    assert_eq!(db.executions("File::sourced_by"), 1);
}

#[test]
fn test_edit_above_a_source_call_does_not_rebuild_the_reverse_map() {
    // Offset-only edits recompute `File::source_targets()` without invalidating
    // `sourcing_files_by_target()`.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);
    assert_eq!(db.executions("File::source_targets"), 2);

    b.set_source_text_override(&mut db)
        .to(Some("library(dplyr)\nsource(\"a.R\")\n".to_string()));

    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);
    assert_eq!(db.executions("File::source_targets"), 3);
}

#[test]
fn test_retargeting_a_source_call_rebuilds_the_reverse_map() {
    // A target change must invalidate `sourcing_files_by_target()` to remove the
    // old reverse edge and add the new one.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
        ("w/c.R", "c_val <- 1\n"),
    ]);
    let a = files[0];
    let b = files[1];
    let c = files[2];

    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);

    b.set_source_text_override(&mut db)
        .to(Some("source(\"c.R\")\n".to_string()));

    assert!(a.sourced_by(&db).is_empty());
    assert_eq!(c.sourced_by(&db), &vec![b]);
    assert_eq!(db.executions("sourcing_files_by_target"), 2);
}

#[test]
fn test_sourcing_files_by_target_firewalls_file_additions_from_sourced_by() {
    // An unrelated body edit alone backdates all the way through (see the
    // previous test). Adding a file anywhere changes `workspace_files` for
    // real, forcing `sourcing_files_by_target` to re-execute, but `a`'s own
    // entry is unaffected so `File::sourced_by` still backdates.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("sourcing_files_by_target"), 1);
    assert_eq!(db.executions("File::sourced_by"), 1);

    let root = db.workspace_roots().roots(&db)[0];
    let elsewhere = File::new(
        &db,
        file_path("w/z.R"),
        FileRevision::zero(),
        Some("z_val <- 1\n".to_string()),
        None,
    );
    root.set_scripts(&mut db).to(vec![a, b, elsewhere]);

    let _ = a.sourced_by(&db);
    assert_eq!(db.executions("sourcing_files_by_target"), 2);
    assert_eq!(db.executions("File::sourced_by"), 1);
}

#[test]
fn test_adding_source_call_to_existing_file_invalidates_sourced_by() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", "a_val <- 1\n"), ("w/b.R", "x <- 1\n")]);
    let a = files[0];
    let b = files[1];

    assert!(a.sourced_by(&db).is_empty());
    assert_eq!(db.executions("File::sourced_by"), 1);

    b.set_source_text_override(&mut db)
        .to(Some("source(\"a.R\")\n".to_string()));

    assert_eq!(a.sourced_by(&db), &vec![b]);
    assert_eq!(db.executions("sourcing_files_by_target"), 2);
    assert_eq!(db.executions("File::sourced_by"), 2);
}

#[test]
fn test_removing_source_call_invalidates_sourced_by() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];

    assert_eq!(a.sourced_by(&db), &vec![b]);
    assert_eq!(db.executions("File::sourced_by"), 1);

    b.set_source_text_override(&mut db)
        .to(Some("x <- 1\n".to_string()));

    assert!(a.sourced_by(&db).is_empty());
    assert_eq!(db.executions("File::sourced_by"), 2);
}

#[test]
fn test_retargeting_source_call_moves_the_edge() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/a.R", "a_val <- 1\n"),
        ("w/b.R", "b_val <- 2\n"),
        ("w/c.R", "source(\"a.R\")\n"),
    ]);
    let a = files[0];
    let b = files[1];
    let c = files[2];

    assert_eq!(a.sourced_by(&db), &vec![c]);
    assert!(b.sourced_by(&db).is_empty());

    c.set_source_text_override(&mut db)
        .to(Some("source(\"b.R\")\n".to_string()));

    assert!(a.sourced_by(&db).is_empty());
    assert_eq!(b.sourced_by(&db), &vec![c]);
}

#[test]
fn test_registering_the_target_resolves_a_dangling_source_call() {
    // `source_sites` resolves targets through `file_by_path`, so a site that
    // named a file the scanner hadn't reached yet fills in once it lands in a
    // root.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/b.R", "source(\"a.R\")\n")]);
    let b = files[0];

    assert_eq!(b.source_sites(&db)[0].target(), None);

    let root = db.workspace_roots().roots(&db)[0];
    let a = File::new(
        &db,
        file_path("w/a.R"),
        FileRevision::zero(),
        Some("a_val <- 1\n".to_string()),
        None,
    );
    root.set_scripts(&mut db).to(vec![a, b]);

    assert_eq!(b.source_sites(&db)[0].target(), Some(a));
    assert_eq!(a.sourced_by(&db), &vec![b]);
}

// --- What sourced files report ---
//
// Candidate files ensure a stale path resolves to the wrong file rather
// than going unnoticed because the file is missing.

/// Register `scripts` beside the candidate files and return the handles of
/// `scripts` in order.
fn setup_with_candidates(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let candidates = [("w/a.R", ""), ("w/b.R", ""), ("w/x.R", ""), ("w/y.R", "")];
    let all: Vec<(&str, &str)> = candidates.iter().chain(scripts).copied().collect();
    setup_workspace(db, &all).split_off(candidates.len())
}

/// The paths `file` sources, requiring each to resolve.
fn sourced_paths(db: &TestDb, file: File) -> Vec<String> {
    file.source_sites(db)
        .iter()
        .map(|site| {
            assert!(site.target().is_some());
            site.path().to_string()
        })
        .collect()
}

#[test]
fn test_only_resolved_eval_executes_returned_syntax() {
    let mut db = TestDb::new();
    let pkg = install_packages(&mut db, &["maskeval"])[0];
    pkg.set_namespace_override(&mut db).to(Some(Namespace {
        exports: SortedVec::from_vec(vec!["eval".to_string()]),
        ..Namespace::default()
    }));
    let files = setup_with_candidates(&mut db, &[("w/main.R", "library(maskeval)\np <- 'a.R'\neval(base::quote(p <- 'b.R'))\nbase::source(p)\nbase::eval(base::quote(p <- 'b.R'))\nbase::source(p)\n")]);
    assert_eq!(sourced_paths(&db, files[0]), ["a.R", "b.R"]);
}

#[test]
fn directly_sourcing_a_conditional_export_keeps_candidate_site() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "if (flag) source <- identity"),
        ("w/main.R", "source('helpers.R')\nsource('candidate.R')"),
    ]);
    let paths: Vec<_> = files[1]
        .source_sites(&db)
        .iter()
        .map(|site| site.path())
        .collect();
    assert_eq!(paths, ["helpers.R", "candidate.R"]);
}

#[test]
fn test_disputed_source_coverage_in_later_invocation() {
    // The body is indexed before the possible import, but can run after it.
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/helpers.R", "c <- function(...) 'other.R'\n"),
        ("w/main.R", "f <- function() base::source(c('next.R'))\nif (flag) source <- identity\nsource('helpers.R')\nf()\n"),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["helpers.R"]);
    assert_eq!(files[1].semantic_index(&db).diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "source".into(),
            call_range: TextRange::new(71.into(), 90.into()),
            reason: AmbiguityReason::ConditionalShadow {
                binding_range: TextRange::new(52.into(), 58.into()),
            },
        }
    ]);
}

#[test]
fn test_source_in_assign_value_can_replace_the_destination() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set_e.R", "e <- globalenv()"),
        ("w/main.R", "f <- function() { e <- environment(); assign('x', { source('set_e.R', local = TRUE); 1 }, envir = e) }"),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set_e.R"]);
    assert!(files[1]
        .semantic_index(&db)
        .symbols(ScopeId::from(1))
        .get("x")
        .is_none());
}

#[test]
fn test_imported_frame_write_keeps_the_sourcing_files_own_constant() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/helpers.R", "assign('x', 1, envir = globalenv())"),
        ("w/main.R", "p <- 'a.R'; source('helpers.R'); source(p)"),
    ]);
    assert!(files[0].export_writes(&db).has_dynamic_exports());
    assert_eq!(sourced_paths(&db, files[1]), ["helpers.R", "a.R"]);
    assert!(!files[1].semantic_index(&db).has_dynamic_source());
    // The incomplete write summary propagates, not the helper's ban on
    // exporting constants.
    assert!(files[1].export_writes(&db).has_dynamic_exports());
    assert!(files[1].export_values(&db).contains_key("p"));
}

#[test]
fn test_imported_constant_only_withholds_its_own_value() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/helpers.R", "p <- c('a.R'); q <- 'b.R'"),
        ("w/main.R", "source('helpers.R'); source(q); source(p)"),
    ]);
    assert!(!files[0].export_writes(&db).has_dynamic_exports());
    assert_eq!(files[0].export_values(&db).len(), 1);
    assert_eq!(sourced_paths(&db, files[1]), ["helpers.R", "b.R"]);
    assert!(files[1].semantic_index(&db).has_dynamic_source());
}

#[test]
fn test_source_reads_a_constant_the_sourced_file_exports() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/config.R", "data_file <- \"x.R\"\n"),
        ("w/main.R", "source(\"config.R\")\nsource(data_file)\n"),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["config.R", "x.R"]);
}

#[test]
fn test_source_reads_no_constant_from_a_conditional_export() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/config.R", "if (k) data_file <- \"x.R\"\n"),
        ("w/main.R", "source(\"config.R\")\nsource(data_file)\n"),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["config.R"]);
    assert!(files[1].semantic_index(&db).has_dynamic_source());
}

#[test]
fn test_source_of_a_file_with_incomplete_exports_forwards_known_values() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "p <- 'a.R'\nassign(nm, v)\n"),
        ("w/main.R", "source('set.R')\nsource(p)\n"),
    ]);
    assert!(files[0].export_writes(&db).has_dynamic_exports());
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
}

#[test]
fn test_source_of_a_file_with_dynamic_exports_keeps_known_callees() {
    // Unknown writes do not introduce a lexical binding for `c`.
    let main = "source(\"set.R\")\np <- c(\"a.R\")\nsource(p)\n";
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "assign(nm, f)\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);

    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[("w/set.R", "x <- 1\n"), ("w/main.R", main)]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
}

#[test]
fn test_source_of_a_plain_file_keeps_callees_trusted() {
    let main = "source(\"set.R\")\nsource(c(\"a.R\"))\n";
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[("w/set.R", "x <- 1\n"), ("w/main.R", main)]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);

    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "assign(nm, f)\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
}

#[test]
fn test_source_ends_the_value_of_a_name_the_sourced_file_modifies() {
    let main = "p <- \"a.R\"\nsource(\"set.R\")\nsource(p)\n";
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "p[1] <- \"b.R\"\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R"]);

    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "q[1] <- \"b.R\"\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
}

#[test]
fn test_source_ends_the_value_of_a_super_assignment_target() {
    // A closure from `set.R` may assign `p` whenever it's called.
    let main = "source(\"set.R\")\np <- \"a.R\"\nset()\nsource(p)\n";
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "set <- function() p <<- \"b.R\"\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R"]);

    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "set <- function() q <<- \"b.R\"\n"),
        ("w/main.R", main),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
}

#[test]
fn test_source_reports_through_a_chain_of_sourced_files() {
    // `mid.R` forwards `config.R`'s constant and reports the `<<-` target
    // from `set.R`.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/config.R", "data_file <- \"x.R\"\n"),
        ("w/set.R", "set <- function() p <<- \"b.R\"\n"),
        ("w/mid.R", "source(\"config.R\")\nsource(\"set.R\")\n"),
        (
            "w/main.R",
            "source(\"mid.R\")\nsource(data_file)\np <- \"a.R\"\nset()\nsource(p)\n",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[3]), ["mid.R", "x.R"]);
}

#[test]
fn test_global_source_from_a_function_keeps_the_local_value() {
    // R sources `a.R`: `set.R` runs in the global environment and leaves the
    // function's `p` alone. With `local = TRUE`, it overwrites that `p`.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "p <- \"b.R\"\n"),
        (
            "w/main.R",
            "f <- function() {\n  p <- \"a.R\"\n  source(\"set.R\")\n  source(p)\n}\n",
        ),
        (
            "w/local.R",
            "f <- function() {\n  p <- \"a.R\"\n  source(\"set.R\", local = TRUE)\n  source(p)\n}\n",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R", "a.R"]);
    assert_eq!(sourced_paths(&db, files[2]), ["set.R", "b.R"]);
}

#[test]
fn test_possibly_shadowed_source_establishes_no_constant() {
    // When `flag` is true, `source()` is a no-op and R sources `a.R`.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "p <- \"b.R\"\n"),
        (
            "w/main.R",
            "p <- \"a.R\"\nif (flag) source <- function(...) NULL\nsource(\"set.R\")\nbase::source(p)\n",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R"]);
}

#[test]
fn test_write_target_computed_through_imports_hides_sourced_constants() {
    // The sourcing file's `c()` makes `set.R`'s `assign()` write `p`, so R
    // sources `b.R`.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        (
            "w/set.R",
            "p <- \"a.R\"\nnm <- c(\"q\")\nassign(nm, \"b.R\")\n",
        ),
        (
            "w/main.R",
            "c <- function(...) \"p\"\nsource(\"set.R\")\nsource(p)\n",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R"]);
}

// The scan and walk answer different questions about the same final `p`.
// Number its syntactic assignment targets from zero, including dead ones.
fn assert_jump_flow(body: &str, paths: &[&str], reaching: &[usize]) {
    let mut db = TestDb::new();
    let main = format!("p <- 'a.R'; {body}; source(p)");
    let file = setup_with_candidates(&mut db, &[("w/main.R", &main)])[0];
    assert_eq!(sourced_paths(&db, file), paths);

    let index = file.semantic_index(&db);
    let scope = ScopeId::from(0);
    let (use_id, use_) = index.uses(scope).iter().last().unwrap();
    let assignments: Vec<_> = index
        .definitions(scope)
        .iter()
        .filter_map(|(id, def)| (def.symbol() == use_.symbol()).then_some(id))
        .collect();
    assert_eq!(assignments.len(), main.matches("p <-").count());
    let expected: Vec<_> = reaching.iter().map(|&i| assignments[i]).collect();
    let bindings = index.use_def_map(scope).bindings_at_use(use_id);
    assert_eq!(bindings.definitions(), expected);
    assert!(!bindings.may_be_unbound());
}

#[test]
fn test_direct_jump_dead_tail_and_exiting_rhs() {
    assert_jump_flow("repeat { break; p <- 'b.R' }", &["a.R"], &[0]);
    assert_jump_flow("repeat { p <- { break; 'b.R' } }", &["a.R"], &[0]);
    assert_jump_flow(
        "repeat { if (flag) break else next; p <- 'b.R' }",
        &["a.R"],
        &[0],
    );
}

#[test]
fn test_direct_jump_branch_and_zero_trip() {
    assert_jump_flow("for (i in xs) { p <- 'b.R'; break }", &[], &[0, 1]);
    assert_jump_flow("repeat { p <- 'b.R'; break }", &[], &[1]);
    assert_jump_flow(
        "repeat { if (flag) { p <- 'b.R'; next }; p <- 'c.R'; break }",
        &[],
        &[2],
    );
    assert_jump_flow("repeat { if (flag) { p <- 'b.R'; next }; break }", &[], &[
        0, 1,
    ]);
}

#[test]
fn test_literal_break_routes_structurally_after_rebinding() {
    assert_jump_flow("repeat { if (flag) { flag <- FALSE; `break` <- function() NULL; next }; break; p <- 'b.R'; rm(`break`); break }", &["a.R"], &[0]);
}

#[test]
fn test_direct_jump_nested_loop_targets() {
    assert_jump_flow(
        "repeat { for (i in (break)) p <- 'c.R'; p <- 'b.R'; break }",
        &["a.R"],
        &[0],
    );
    assert_jump_flow(
        "repeat { while ({ break; TRUE }) p <- 'c.R'; p <- 'b.R'; break }",
        &[],
        &[2],
    );
}

#[test]
fn test_direct_jump_argument_and_isolated_function() {
    assert_jump_flow(
        "repeat { base::evalq({ break }); p <- 'b.R'; break }",
        &["a.R"],
        &[0],
    );
    assert_jump_flow("repeat { f(break); p <- 'b.R'; break }", &[], &[0, 1]);
    assert_jump_flow(
        "repeat { f <- function() break; p <- 'b.R'; break }",
        &[],
        &[1],
    );
    assert_jump_flow("repeat { local({ break }); p <- 'b.R'; break }", &[], &[1]);
}

#[test]
fn test_direct_jump_return_caught_by_evalq() {
    // `evalq()` catches the `return()`, so `p <- 'b.R'` runs after it, while
    // the `break` in the same body leaves the loop with `a.R`.
    assert_jump_flow(
        "repeat { base::evalq({ if (k) return(NULL); break }); p <- 'b.R'; break }",
        &[],
        &[0, 1],
    );
}

// `local()` gives `return()` a target even at file scope. Check which
// files the scan sees `main.R` source and which writes the walk finds at
// the final `p`. Each helper gives `p` an unknown value, so an import can
// reach that read without supplying an exact path. `reaching` identifies
// assignments by statement and imports by file.
fn assert_return_flow(main: &str, helpers: &[&str], paths: &[&str], reaching: &[&str]) {
    let mut db = TestDb::new();
    let helpers: Vec<String> = helpers.iter().map(|name| format!("w/{name}")).collect();
    let mut scripts = vec![("w/main.R", main)];
    scripts.extend(helpers.iter().map(|name| (name.as_str(), "p <- f()")));
    let file = setup_with_candidates(&mut db, &scripts)[0];
    assert_eq!(sourced_paths(&db, file), paths);

    let index = file.semantic_index(&db);
    let scope = ScopeId::from(0);
    let (use_id, _) = index.uses(scope).iter().last().unwrap();
    let bindings = index.use_def_map(scope).bindings_at_use(use_id);
    let labels: Vec<String> = bindings
        .definitions()
        .iter()
        .map(|&id| {
            let definition = &index.definitions(scope)[id];
            match definition.kind() {
                DefinitionKind::Import { file, .. } => {
                    let name = file.path().rsplit('/').next().unwrap_or_default();
                    format!("import {name}")
                },
                _ => {
                    let start = usize::from(definition.range().start());
                    main[start..].split(';').next().unwrap().to_string()
                },
            }
        })
        .collect();
    assert_eq!(labels, reaching);
    assert!(!bindings.may_be_unbound());
}

#[test]
fn test_return_in_local_keeps_effects_before_and_after_it() {
    assert_return_flow(
        "p <- 'old.R'; local({ source('h1.R'); if (k) return(NULL); source('h2.R') }); source(p)",
        &["h1.R", "h2.R"],
        &["h1.R", "h2.R"],
        &["import h1.R", "import h2.R"],
    );
}

#[test]
fn test_disputed_return_in_local_keeps_the_tail_possible() {
    let main =
        "p <- 'old.R'; local({ if (k) return <- identity; return(NULL); source('h1.R') }); source(p)";
    assert_return_flow(main, &["h1.R"], &["h1.R"], &["p <- 'old.R'", "import h1.R"]);

    let mut db = TestDb::new();
    let file = setup_with_candidates(&mut db, &[("w/main.R", main), ("w/h1.R", "")])[0];
    let at = |text: &str| {
        let start = main.find(text).unwrap();
        TextRange::new((start as u32).into(), ((start + text.len()) as u32).into())
    };
    assert_eq!(file.semantic_index(&db).diagnostics(), [
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name: "return".into(),
            call_range: at("return(NULL)"),
            reason: AmbiguityReason::ConditionalShadow {
                binding_range: at("return"),
            },
        }
    ]);
}

#[test]
fn test_return_out_of_loop_in_local_skips_the_loop_exit() {
    assert_return_flow(
        "p <- 'old.R'; local({ repeat { if (k) return(NULL); source('h1.R') }; source('h2.R') }); source(p)",
        &["h1.R", "h2.R"],
        &["h1.R"],
        &["p <- 'old.R'", "import h1.R"],
    );
}

#[test]
fn test_return_in_local_keeps_its_exit_handler_possible() {
    // The handler sources `h1.R` on both normal and early exit, so the
    // scan loses the exact path in `p`. The walk should also find
    // `import h1.R` at the final `p`, but it misses imports from exit
    // handlers even without `return()`.
    for main in [
        "p <- 'old.R'; local({ on.exit(source('h1.R')); if (k) return(NULL) }); source(p)",
        "p <- 'old.R'; local({ on.exit(source('h1.R')) }); source(p)",
    ] {
        assert_return_flow(main, &["h1.R"], &["h1.R"], &["p <- 'old.R'"]);
    }
}

/// An `on.exit()` hook in a same-frame `evalq()` runs on both early return
/// and fallthrough. Reads inside the body precede the hook. After the call,
/// Oak withholds paths the hook may change rather than inferring `b.R`,
/// because it scans the hook only at the end of the scan unit.
///
/// Check each body at file scope, in an uncalled function and in a called
/// function. In the last case each resolved path appears both in the body
/// and at the call.
#[test]
fn test_exit_hook_in_evalq_runs_when_the_evaluation_returns() {
    let rows: &[(&str, &[&str])] = &[
        (
            "p <- 'a.R'; evalq({ on.exit(p <- 'b.R'); p <- 'c.R'; source(p) }); source(p)",
            &["c.R"],
        ),
        (
            "p <- 'a.R'; evalq({ on.exit(p <- 'b.R'); source(p) }); source(p)",
            &["a.R"],
        ),
        (
            "p <- 'a.R'; evalq({ on.exit(p <- 'b.R'); return(NULL) }); source(p)",
            &[],
        ),
        (
            "p <- 'a.R'; evalq({ on.exit(p <- 'b.R'); if (k) return(NULL); p <- 'c.R' }); source(p)",
            &[],
        ),
        ("p <- 'a.R'; evalq(on.exit(p <- 'b.R')); source(p)", &[]),
        (
            "p <- 'a.R'; evalq({ if (k) on.exit(p <- 'b.R') }); source(p)",
            &[],
        ),
        (
            "p <- 'a.R'; eval(quote({ on.exit(p <- 'b.R') })); source(p)",
            &[],
        ),
        // R reads `c.R`: the inner hook runs before `p <- 'c.R'`. The hook
        // stays queued until the end of the scan unit, so the outer
        // evaluation withholds its writes again, which loses the exact path.
        (
            "p <- 'a.R'; evalq({ evalq(on.exit(p <- 'b.R')); p <- 'c.R' }); source(p)",
            &[],
        ),
        // A `break` or `next` leaves the body before the hook runs. The
        // loop withholds the names its body may write, which include those
        // of the hook.
        (
            "p <- 'a.R'; repeat evalq({ on.exit(p <- 'b.R'); break }); source(p)",
            &[],
        ),
        (
            "p <- 'a.R'; for (i in 1) evalq({ on.exit(p <- 'b.R'); next }); source(p)",
            &[],
        ),
        (
            "p <- 'a.R'; repeat evalq({ on.exit(q <- 'b.R'); break }); source(p)",
            &["a.R"],
        ),
        // A later overwrite, a hook that writes another name, a hook in a
        // fresh frame inside the body and a hook that is never registered
        // leave the exact path.
        (
            "p <- 'a.R'; evalq({ on.exit(p <- 'b.R') }); p <- 'c.R'; source(p)",
            &["c.R"],
        ),
        (
            "p <- 'a.R'; evalq({ on.exit(q <- 'b.R') }); source(p)",
            &["a.R"],
        ),
        (
            "p <- 'a.R'; evalq(local({ on.exit(p <- 'b.R') })); source(p)",
            &["a.R"],
        ),
        (
            "p <- 'a.R'; evalq({ return(NULL); on.exit(p <- 'b.R') }); source(p)",
            &["a.R"],
        ),
    ];
    for (body, expected) in rows {
        let called: Vec<&str> = expected.iter().chain(expected.iter()).copied().collect();
        for (main, expected) in [
            (body.to_string(), expected.to_vec()),
            (format!("f <- function() {{ {body} }}"), expected.to_vec()),
            (format!("f <- function() {{ {body} }}; f()"), called),
        ] {
            let mut db = TestDb::new();
            let file = setup_with_candidates(&mut db, &[("w/c.R", ""), ("w/main.R", &main)])[1];
            assert_eq!(
                (main.as_str(), sourced_paths(&db, file)),
                (
                    main.as_str(),
                    expected.iter().map(|path| path.to_string()).collect()
                )
            );
        }
    }
}

/// A hook that `f()` registers in an `evalq()` body writes `f`'s frame with
/// `<-`, so the caller's `p` keeps its path after the call. A `<<-` in the
/// hook may write the caller's `p`, so the path is withheld there.
#[test]
fn test_exit_hook_in_evalq_writes_the_frame_of_the_evaluation() {
    for (main, expected) in [
        (
            "p <- 'a.R'; f <- function() { p <- 'x.R'; evalq({ on.exit(p <- 'b.R') }) }; f(); source(p)",
            &["a.R"][..],
        ),
        (
            "p <- 'a.R'; f <- function() evalq({ on.exit(p <- 'b.R') }); f(); source(p)",
            &["a.R"],
        ),
        (
            "p <- 'a.R'; f <- function() evalq({ on.exit(p <<- 'b.R') }); f(); source(p)",
            &[],
        ),
    ] {
        let mut db = TestDb::new();
        let file = setup_with_candidates(&mut db, &[("w/main.R", main)])[0];
        assert_eq!((main, sourced_paths(&db, file)), (
            main,
            expected.iter().map(|path| path.to_string()).collect()
        ));
    }
}

/// R runs the hook when `evalq()` returns, so `set.R` sets `p` to `b.R`
/// before the last `source(p)`, and R sources `b.R`. The names a `source()`
/// in a hook may write are unknown until the hook runs at the end of the
/// scan unit, so Oak keeps `a.R`. It should at least withhold the path.
#[test]
#[ignore = "known gap: a `source()` in an exit hook of a same-frame evaluated body doesn't withhold the names its file writes"]
fn test_sourcing_exit_hook_in_evalq_withholds_the_path() {
    let body = "p <- 'a.R'; evalq({ on.exit(source('set.R', local = TRUE)) }); source(p)";
    for main in [
        body.to_string(),
        format!("f <- function() {{ {body} }}"),
        format!("f <- function() {{ {body} }}; f()"),
    ] {
        let mut db = TestDb::new();
        let file =
            setup_with_candidates(&mut db, &[("w/set.R", "p <- 'b.R'\n"), ("w/main.R", &main)])[1];
        assert_eq!(
            (main.as_str(), sourced_paths(&db, file)),
            (main.as_str(), vec![String::from("set.R")])
        );
    }
}

/// When the body runs, R executes the hook on return from `evalq()` and
/// sources `b.R` in both cases:
///
/// - `assign(nm, 'b.R')` writes `p` through a local that names it. The
///   names withheld at the end of the evaluated body are the hook's
///   syntactic writes, which miss a computed target.
/// - `library(mask)` attaches a package whose `c()` returns `'b.R'`. The
///   hook's attach doesn't reach the code after the body, so Oak trusts
///   `base::c()`.
///
/// Oak keeps `a.R` in each placement. Even without evaluating the hook
/// at the return, it should stop treating `a.R` as exact.
#[test]
#[ignore = "known gap: a computed write or an attach in an exit hook of a same-frame evaluated body doesn't withhold the path"]
fn test_exit_hook_in_evalq_withholds_a_computed_write_or_an_attach() {
    for body in [
        "p <- 'a.R'; nm <- 'p'; evalq(on.exit(assign(nm, 'b.R'))); source(p)",
        "evalq({ on.exit(library(mask)); return(NULL) }); source(c('a.R'))",
    ] {
        for main in [
            body.to_string(),
            format!("f <- function() {{ {body} }}"),
            format!("f <- function() {{ {body} }}; f()"),
        ] {
            let mut db = TestDb::new();
            install_library(&mut db, &[(
                "mask",
                "export(c)",
                Some("c <- function(...) 'b.R'"),
                "",
            )]);
            let file = setup_with_candidates(&mut db, &[("w/main.R", &main)])[0];
            let stale = file
                .source_sites(&db)
                .iter()
                .any(|site| site.path() == "a.R");
            assert_eq!((main.as_str(), stale), (main.as_str(), false));
        }
    }
}

#[test]
fn test_direct_jump_uncertain_eager_argument() {
    assert_jump_flow(
        "if (mask) evalq <- function(x) NULL; repeat { evalq(break); p <- 'b.R'; break }",
        &[],
        &[0, 1],
    );
    assert_jump_flow(
        "repeat { if (flag) { evalq <- function(x) NULL; next }; evalq(break); p <- 'b.R'; break }",
        &[],
        &[0, 1],
    );
    assert_jump_flow("repeat { if (flag) { evalq <- function(x) NULL; next }; base::evalq(break); p <- 'b.R'; break }", &["a.R"], &[0]);
}

#[test]
fn test_direct_jump_attach_predecessors() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        (
            "w/operand.R",
            "repeat { flag && { library(splines); break }; break }",
        ),
        (
            "w/branch.R",
            "repeat { if (flag) next else library(splines); break }",
        ),
        (
            "w/exit.R",
            "repeat { if (flag) break else library(splines); break }",
        ),
    ]);
    for (file, certain) in files.into_iter().zip([false, true, false]) {
        let index = file.semantic_index(&db);
        assert_eq!(index.attached_packages_anywhere(), ["splines"]);
        assert_eq!(
            index.attached_packages(),
            if certain { vec!["splines"] } else { vec![] }
        );
    }
}

#[test]
fn test_direct_jump_keeps_only_reached_effects_certain() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/main.R", "repeat { library(stats); f({ library(graphics); break }); library(utils); break; library(methods); source('dead.R') }"),
        ("w/dead.R", "p <- 1"),
    ]);
    let index = files[0].semantic_index(&db);
    assert_eq!(index.attached_packages(), ["stats"]);
    assert_eq!(index.attached_packages_anywhere(), [
        "stats", "graphics", "utils"
    ]);
    assert!(files[0].source_sites(&db).is_empty());
    assert!(files[1].sourced_by(&db).is_empty());
}

#[test]
fn test_direct_jump_skipped_argument_preserves_entry_definition() {
    assert_jump_flow("repeat { f({ p <- 'b.R'; break }); break }", &[], &[0, 1]);
    assert_jump_flow(
        "repeat { f({ p <- 'b.R'; break; p <- 'c.R' }); break }",
        &[],
        &[0, 1],
    );
    assert_jump_flow("repeat { f(p <- 'b.R'); break }", &[], &[1]);
}

#[test]
fn test_direct_jump_dead_isolated_source_stays_out_of_reverse_edges() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/main.R", "repeat { break; local({ source('dead.R') }); f <- function() { library(utils); library(pkg, character.only = TRUE); source(path); source('dead.R') }; on.exit({ x <- 1; source('dead.R') }) }"),
        ("w/dead.R", "p <- 1"),
    ]);
    assert!(files[0].source_sites(&db).is_empty());
    assert!(files[1].sourced_by(&db).is_empty());
    let index = files[0].semantic_index(&db);
    assert!(index.attached_packages_anywhere().is_empty());
    assert!(index.exports().is_empty());
    assert!(!index.has_dynamic_source());
    assert!(!index.has_dynamic_attach());
}

#[test]
fn test_literal_break_routes_structurally_after_sourced_rebinding() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/main.R", "while (again()) { if (ready()) { break; base::source('after.R') } else { base::source('mask.R'); next } }; result"),
        ("w/mask.R", "`break` <- function() NULL"),
        ("w/after.R", "result <- 1"),
    ]);
    // Recognized control syntax is structural even if a helper exports its name.
    assert_eq!(sourced_paths(&db, files[0]), ["mask.R"]);
    assert!(files[2].sourced_by(&db).is_empty());
    assert!(!files[0]
        .semantic_index(&db)
        .exports()
        .contains_key("result"));
}

#[test]
fn test_direct_jump_disputed_import_inside_body() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/helper.R", "p <- 'b.R'"),
        ("w/main.R", "p <- 'a.R'; repeat { source('helper.R'); base::source(p); q <- p; base::source(q); if (flag) break; source <- identity; next }"),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["helper.R"]);
    let index = files[1].semantic_index(&db);
    let scope = ScopeId::from(0);
    let p = index.definitions(scope)[0.into()].symbol();
    let uses: Vec<_> = index
        .uses(scope)
        .iter()
        .filter_map(|(id, u)| (u.symbol() == p).then_some(id))
        .collect();
    assert_eq!(uses.len(), 2);
    for use_id in uses {
        let bindings = index.use_def_map(scope).bindings_at_use(use_id);
        assert_eq!(bindings.definitions(), &[0.into(), 1.into()]);
    }
}

#[test]
fn test_assignment_after_for_sequence_resolves_source_path() {
    let mut db = TestDb::new();
    let main = "for (i in (p <- 1:3)) {}\np <- 'a.R'\nsource(p)\n";
    let files = setup_with_candidates(&mut db, &[("w/main.R", main)]);
    assert_eq!(sourced_paths(&db, files[0]), ["a.R"]);
}

#[test]
fn test_for_sequence_in_a_promise_keeps_source_path_unknown() {
    let mut db = TestDb::new();
    let main = "delayedAssign('x', for (i in (p <- 'b.R')) {})\np <- 'a.R'\nsource(p)\n";
    let files = setup_with_candidates(&mut db, &[("w/main.R", main)]);
    assert!(files[0].source_sites(&db).is_empty());
    assert!(files[0].semantic_index(&db).has_dynamic_source());
}

#[test]
fn test_delayed_write_in_a_sourced_file_vetoes_its_target() {
    // Forcing `x` after the plain assignment writes `p`, so R sources `b.R`.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/set.R", "delayedAssign(\"x\", p <- \"b.R\")\n"),
        (
            "w/main.R",
            "source(\"set.R\")\np <- \"a.R\"\nx\nsource(p)\n",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["set.R"]);
}

#[test]
fn test_source_of_a_collation_ring_member_reports_unknown_writes() {
    // `R/a.R` sources its collation successor `R/b.R`, whose collation
    // layers read `R/a.R`'s attaches. The ring is rebuilt without cross-file
    // resolution, so `R/a.R` can't report that `b.R` sets `p`. R sources
    // `y.R`.
    let mut db = TestDb::new();
    install_packages(&mut db, &["pkga"]);
    let (pkg, members) = make_package(&mut db, "proj", Namespace::default(), &[
        ("ws/proj/R/a.R", "library(pkga)\nsource(\"R/b.R\")\n"),
        ("ws/proj/R/b.R", "library(pkga)\np <- \"y.R\"\n"),
    ]);
    let scripts: Vec<File> = [
        ("ws/proj/x.R", ""),
        ("ws/proj/y.R", ""),
        (
            "ws/proj/main.R",
            "p <- \"x.R\"\nsource(\"R/a.R\")\nbase::source(p)\n",
        ),
    ]
    .iter()
    .map(|(path, contents)| {
        File::new(
            &db,
            file_path(path),
            FileRevision::zero(),
            Some(contents.to_string()),
            None,
        )
    })
    .collect();
    let root = workspace_root(&db, "ws/proj");
    root.set_packages(&mut db).to(vec![pkg]);
    root.set_scripts(&mut db).to(scripts.clone());
    db.workspace_roots().set_roots(&mut db).to(vec![root]);

    assert_eq!(sourced_paths(&db, scripts[2]), ["R/a.R", "x.R"]);
    assert!(members[0].export_writes(&db).has_dynamic_exports());
}

#[test]
fn test_source_of_a_cycle_participant_reads_no_constant() {
    // `one.R` and `two.R` source each other, so both are rebuilt without
    // cross-file resolution and `one.R` reports dynamic exports.
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/one.R", "data_file <- \"x.R\"\nsource(\"two.R\")\n"),
        ("w/two.R", "source(\"one.R\")\n"),
        ("w/main.R", "source(\"one.R\")\nsource(data_file)\n"),
    ]);
    assert_eq!(sourced_paths(&db, files[2]), ["one.R"]);
    assert!(files[0].export_writes(&db).has_dynamic_exports());
}

#[test]
fn test_editing_a_sourced_constant_updates_the_sourcing_file() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/config.R", "data_file <- \"x.R\"\nf <- function() 1\n"),
        ("w/main.R", "source(\"config.R\")\nsource(data_file)\n"),
    ]);
    let config = files[0];
    let main = files[1];
    assert_eq!(sourced_paths(&db, main), ["config.R", "x.R"]);
    assert_eq!(db.executions_for("File::semantic_index", main), 1);

    config.set_source_text_override(&mut db).to(Some(
        "data_file <- \"y.R\"\nf <- function() 1\n".to_string(),
    ));
    assert_eq!(sourced_paths(&db, main), ["config.R", "y.R"]);
    assert_eq!(db.executions_for("File::semantic_index", main), 2);

    // An edit that keeps the exports, writes and constants leaves the
    // sourcing file's index alone.
    config.set_source_text_override(&mut db).to(Some(
        "data_file <- \"y.R\"\nf <- function() 2 + 2\n".to_string(),
    ));
    assert_eq!(sourced_paths(&db, main), ["config.R", "y.R"]);
    assert_eq!(db.executions_for("File::semantic_index", config), 3);
    assert_eq!(db.executions_for("File::semantic_index", main), 2);
}

#[test]
fn test_dead_publication_super_target() {
    let mut db = TestDb::new();
    let file = setup_with_candidates(&mut db, &[(
        "w/main.R",
        "p <- 'a.R'; repeat { break; p <<- 'b.R' }; source(p)",
    )])[0];
    assert_eq!(sourced_paths(&db, file), ["a.R"]);
    assert_eq!(
        writes_of_kind(file.export_writes(&db), WriteKinds::SUPER),
        (vec![], false)
    );
}

#[test]
fn test_dead_publication_complex_write() {
    let mut db = TestDb::new();
    let file = setup_workspace(&mut db, &[("w/main.R", "repeat { break; z[1] <- 1 }")])[0];
    assert_eq!(
        writes_of_kind(file.export_writes(&db), WriteKinds::NON_EXPORTED),
        (vec![], false)
    );
}

/// The sorted named targets of `kind`, and whether `kind` is incomplete.
fn writes_of_kind(writes: &ExportWrites, kind: WriteKinds) -> (Vec<&str>, bool) {
    let mut names: Vec<&str> = writes
        .targets()
        .filter(|(_, kinds)| kinds.contains(kind))
        .map(|(name, _)| name)
        .collect();
    names.sort_unstable();
    (names, writes.incomplete().contains(kind))
}

#[test]
fn test_dead_publication_lazy_shadow() {
    let mut db = TestDb::new();
    let file = setup_workspace(&mut db, &[(
        "w/main.R",
        "repeat { break; local <- identity }; f <- function() local(1)",
    )])[0];
    assert_eq!(file.semantic_index(&db).diagnostics(), []);
}

#[test]
fn test_dead_publication_navigation() {
    let mut db = TestDb::new();
    let file = setup_workspace(&mut db, &[(
        "w/main.R",
        "repeat { break; f <- function(p) { p; x <- 1; x; base::assign('y', 2); y } }",
    )])[0];
    let index = file.semantic_index(&db);
    let scope = ScopeId::from(1);
    for name in ["p", "x", "y"] {
        let symbol = index.symbols(scope).id(name).unwrap();
        let defs: Vec<_> = index
            .definitions(scope)
            .iter()
            .filter_map(|(id, d)| (d.symbol() == symbol).then_some(id))
            .collect();
        assert_eq!(defs.len(), 1);
        let uses: Vec<_> = index
            .uses(scope)
            .iter()
            .filter_map(|(id, u)| (u.symbol() == symbol).then_some(id))
            .collect();
        assert_eq!(uses.len(), 1);
        let bindings = index.use_def_map(scope).bindings_at_use(uses[0]);
        assert_eq!(bindings.definitions(), defs);
        assert!(!bindings.may_be_unbound());
    }
    assert!(index.exports().is_empty());
}

#[test]
fn test_dead_publication_does_not_subscribe_or_notify_closures() {
    let mut db = TestDb::new();
    let file = setup_workspace(&mut db, &[(
        "w/main.R",
        "x <- 0; before <- function() x; repeat { break; x <- 1; x; dead <- function() x }; x <- 2",
    )])[0];
    let index = file.semantic_index(&db);
    let file = ScopeId::from(0);
    let x = index.symbols(file).id("x").unwrap();
    let defs: Vec<_> = index
        .definitions(file)
        .iter()
        .filter_map(|(id, d)| (d.symbol() == x).then_some((file, id)))
        .collect();
    assert_eq!(defs.len(), 3);
    // The live closure sees only the live writes. The two dead uses can see
    // their local predecessor, but not the subsequent live overwrite.
    let uses = index.uses_of("x");
    assert_eq!(uses.len(), 3);
    for (scope, id, _) in uses {
        let expected = if scope == ScopeId::from(1) {
            vec![defs[0], defs[2]]
        } else {
            vec![defs[1]]
        };
        assert_eq!(
            index.reaching_definitions(scope, id).collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn test_dead_publication_excludes_effect_dependencies() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        (
            "w/main.R",
            "repeat { break; library(utils); source(c('dead.R')); pkg::f(); assign(c('z'), 1) }",
        ),
        ("w/dead.R", "x <- 1"),
    ]);
    let index = files[0].semantic_index(&db);
    assert!(index.callee_dependencies().is_empty());
    assert!(index.namespace_accesses().is_empty());
    assert!(index.attached_packages_anywhere().is_empty());
    assert!(files[0].source_sites(&db).is_empty());
    assert!(files[1].sourced_by(&db).is_empty());
    assert!(index.exports().is_empty());
    assert_eq!(index.export_writes(), &Default::default());
}

#[test]
fn test_dead_publication_retains_possible_super_targets() {
    let mut db = TestDb::new();
    let file = setup_with_candidates(&mut db, &[("w/main.R", "p <- 'a.R'; source(p); f <- function() repeat { if (flag) next; ignore(break); 'b.R' ->> p; break; assign('z', 1, inherits = TRUE) }")])[0];
    assert!(sourced_paths(&db, file).is_empty());
    assert_eq!(
        writes_of_kind(file.export_writes(&db), WriteKinds::SUPER),
        (vec!["p"], false)
    );
}

#[test]
fn test_infix_short_circuit_evaluated_or_quoted() {
    for op in ["&&", "||"] {
        assert_jump_flow(&format!("{{ p <- 'b.R'; flag }} {op} flag"), &["b.R"], &[1]);
        assert_jump_flow(&format!("flag {op} {{ p <- 'b.R'; TRUE }}"), &[], &[0, 1]);
        assert_jump_flow(
            &format!("flag {op} {{ p <- 'b.R'; TRUE }}; p <- 'x.R'"),
            &["x.R"],
            &[2],
        );
        assert_jump_flow(
            &format!("flag {op} wrapper(p <- 'b.R'); p <- 'x.R'"),
            &[],
            &[2],
        );
        assert_jump_flow(
            &format!("`{op}` <- function(x, y) y; flag {op} {{ p <- 'b.R'; TRUE }}; p <- 'x.R'"),
            &["x.R"],
            &[2],
        );
        let mut db = TestDb::new();
        let script = format!("p <- 'a.R'; q <- 'x.R'; quote({{ p <- 'b.R'; flag }} {op} {{ q <- 'y.R'; TRUE }}); source(p); source(q)");
        let file = setup_with_candidates(&mut db, &[("w/main.R", &script)])[0];
        assert_eq!(sourced_paths(&db, file), ["a.R", "x.R"]);
    }
}

#[test]
fn test_helper_calls_caller_configure() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        ("w/helper.R", "p <- 'a.R'; configure()"),
        (
            "w/main.R",
            "configure <- function() p <<- 'b.R'; source('helper.R'); source(p)",
        ),
    ]);
    assert_eq!(sourced_paths(&db, files[1]), ["helper.R"]);
}

#[test]
fn test_eager_write_in_unidentified_frame() {
    assert_jump_flow("base::evalq(p <- 'b.R', envir = e)", &[], &[0, 1]);
    assert_jump_flow(
        "base::evalq(p <- 'b.R', envir = e); p <- 'x.R'",
        &["x.R"],
        &[2],
    );
}

#[test]
fn test_argument_reads_and_outstanding_writes() {
    for (script, paths) in [
        ("p <- 'a.R'; wrapper(base::source(p))", vec!["a.R"]),
        ("p <- 'a.R'; base::evalq(base::source(p), envir=e)", vec![]),
        ("base::bquote(.(p <- 'b.R'), where=e); p <- 'a.R'; base::source(p)", vec!["a.R"]),
        ("if (flag) base::delayedAssign('x', p <- 'b.R', eval.env=e); p <- 'a.R'; x; base::source(p)", vec![]),
        ("p <- 'a.R'; base::quote(base::delayedAssign('x', p <- 'b.R')); base::source(p)", vec!["a.R"]),
    ] {
        let mut db = TestDb::new();
        let file = setup_with_candidates(&mut db, &[("w/main.R", script)])[0];
        assert_eq!(sourced_paths(&db, file), paths, "{script}");
    }
}

#[test]
fn test_unquoted_hole_is_eager_and_splice_may_skip() {
    assert_jump_flow("base::bquote(.(p <- 'b.R'))", &["b.R"], &[1]);
    assert_jump_flow("base::bquote(list(..(p <- 'b.R')), splice = flag)", &[], &[
        0, 1,
    ]);
    assert_jump_flow(
        "base::bquote(list(..(p <- 'b.R')), splice = flag); p <- 'x.R'",
        &["x.R"],
        &[2],
    );
}

#[test]
fn test_unknown_frame_may_shadow_the_later_callee() {
    let mut db = TestDb::new();
    let files = setup_with_candidates(&mut db, &[
        (
            "w/main.R",
            "base::evalq(source <- identity, envir=e); source('h.R'); base::source(p)",
        ),
        ("w/h.R", "p <- 'a.R'"),
    ]);
    assert_eq!(sourced_paths(&db, files[0]), ["h.R"]);
    assert!(!files[0].semantic_index(&db).export_is_bound("source"));
    assert!(!files[0].semantic_index(&db).export_is_bound("p"));
}

#[test]
fn unforced_repeat_keeps_source_reachable() {
    for (prefix, reachable) in [
        ("repeat {}", false),
        ("f({ g(); repeat {} })", true),
        ("f(repeat {})", true),
    ] {
        let mut db = TestDb::new();
        let main = format!("{prefix}; base::source('after.R')");
        let files = setup_workspace(&mut db, &[
            ("w/main.R", &main),
            ("w/after.R", "helper <- 1"),
        ]);
        assert_eq!(files[0].source_sites(&db).len(), usize::from(reachable));
        assert_eq!(files[1].sourced_by(&db).len(), usize::from(reachable));
    }
}
