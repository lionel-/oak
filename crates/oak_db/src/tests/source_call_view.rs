//! A top-level read in a sourced file resolves through its sourcing file's
//! bindings at the `source()` call ([`SourceCallView`]), never through the
//! sourcing file's end-of-file exports.
//!
//! [`SourceCallView`]: crate::SourceCallView

use biome_rowan::TextSize;
use oak_semantic::semantic_index::SourceRank;
use salsa::Setter;

use crate::fuzz::probe::source_operation_count;
use crate::recovery;
use crate::test_path::file_path;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::Db;
use crate::DbInputs;
use crate::Definition;
use crate::File;
use crate::FileRevision;
use crate::ImportLayer;
use crate::Name;
use crate::SourceCallView;
use crate::SupplierEvidence;

fn scripts(db: &mut TestDb, sources: &[(&str, &str)]) -> Vec<File> {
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

fn offset_of(text: &str, needle: &str, nth: usize) -> TextSize {
    let Some((offset, _)) = text.match_indices(needle).nth(nth) else {
        panic!("`{needle}` occurs fewer than {} times", nth + 1);
    };
    TextSize::from(offset as u32)
}

/// The line holding the definition's name, prefixed with its file name, or
/// `<import>` for a definition without a name token.
pub(super) fn definition_line(db: &dyn Db, definition: Definition<'_>) -> String {
    let Some(range) = definition.name_range(db) else {
        return String::from("<import>");
    };
    let file = definition.file(db);
    let text = file.source_text(db);
    let start = usize::from(range.start());
    let line_start = text[..start].rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = text[start..]
        .find('\n')
        .map_or(text.len(), |newline| start + newline);
    let file_name = file.path(db).file_name().unwrap_or_default().to_string();
    format!("{file_name}: {}", &text[line_start..line_end])
}

fn goto(db: &TestDb, file: File, offset: TextSize) -> Vec<String> {
    file.resolve_at(db, offset)
        .into_iter()
        .map(|definition| definition_line(db, definition))
        .collect()
}

fn views_at(db: &TestDb, file: File, offset: TextSize) -> Vec<SourceCallView> {
    file.sourcing_alternatives_at(db, offset)
        .into_iter()
        .flat_map(|(_, layers)| layers)
        .filter_map(|(layer, _)| match layer {
            ImportLayer::SourcingFile(view) => Some(view),
            _ => None,
        })
        .collect()
}

/// The body can run after either call. The ordinary write can only run
/// after the first. Neither suffix includes the child's own import.
#[test]
fn deferred_writes_reach_every_suffix() {
    let mut db = TestDb::new();
    let main = "change <- function() x <<- 3\nsource('h.R')\nx <- 5\nsource('h.R')\n";
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/h.R", "x <- 1\nf <- function() x\n"),
    ]);
    let caller = files[0];
    let ranks = operation_ranks(&db, caller);
    assert_eq!(ranks.len(), 2);
    let suffix = |nth: usize| {
        let rank = ranks[nth];
        // Unlike x, f is only imported, even on the first suffix.
        assert!(!caller.has_writes_after_source(&db, rank, Name::new(&db, "f")));
        caller
            .writes_after_source_call(&db, rank, Name::new(&db, "x"))
            .iter()
            .map(|&def| definition_line(&db, def))
            .collect::<Vec<_>>()
    };
    assert_eq!(suffix(0), [
        "main.R: x <- 5",
        "main.R: change <- function() x <<- 3"
    ]);
    assert_eq!(suffix(1), ["main.R: change <- function() x <<- 3"]);
}

#[test]
fn a_global_assign_in_a_body_does_not_change_eager_reads() {
    let mut db = TestDb::new();
    let main =
        "x <- 0\nchange <- function() assign('x', 7, envir = globalenv())\nx\nsource('h.R')\n";
    let files = scripts(&mut db, &[("w/main.R", main), ("w/h.R", "x\n")]);
    assert_eq!(goto(&db, files[0], offset_of(main, "x\n", 0)), [
        "main.R: x <- 0"
    ]);
    assert_eq!(goto(&db, files[1], TextSize::from(0)), ["main.R: x <- 0"]);
}

#[test]
fn a_single_directory_entry_is_not_a_direct_call() {
    let mut db = TestDb::new();
    let main = "targets::tar_source('helpers')\nx <- 2\n";
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/helpers/h.R", "f <- function() x\n"),
    ]);
    let [site] = files[0].source_sites(&db).as_slice() else {
        panic!("expected one source site");
    };
    assert_eq!(site.target(), Some(files[1]));
    let Some(operation) = site.operation() else {
        panic!("a file-scope directory source is a load-time operation");
    };
    assert!(!files[0].semantic_index(&db).direct_source(operation.rank));
}

#[test]
fn the_fuzz_probe_counts_load_time_operations() {
    // The two top-level calls that source `a.R` have distinct ranks. The
    // two files in `helpers` share one rank, and the call in `f()` has none.
    let mut db = TestDb::new();
    let main = "source('a.R')\nsource('a.R')\ntargets::tar_source('helpers')\n\
        f <- function() source('a.R')\n";
    let files = scripts(&mut db, &[
        ("w/main.R", main),
        ("w/a.R", "x <- 1\n"),
        ("w/helpers/g.R", "y <- 1\n"),
        ("w/helpers/h.R", "z <- 1\n"),
    ]);
    assert_eq!(files[0].source_sites(&db).len(), 5);
    assert_eq!(source_operation_count(files[0].semantic_index(&db)), 3);
}

#[test]
fn the_fuzz_probe_counts_each_call_of_a_helper() {
    // The two calls to `setup()` get distinct ranks. The written `source()`
    // in the body has none.
    let mut db = TestDb::new();
    let main = "setup <- function() source('a.R')\nsetup()\nsetup()\n";
    let files = scripts(&mut db, &[("w/main.R", main), ("w/a.R", "x <- 1\n")]);
    assert_eq!(source_operation_count(files[0].semantic_index(&db)), 2);
}

/// Each load-time rank in `file`'s `Source` sites, once, in walk order.
/// A directory call's targets appear together and share one rank.
fn operation_ranks(db: &TestDb, file: File) -> Vec<SourceRank> {
    let mut ranks: Vec<SourceRank> = Vec::new();
    for site in file.source_sites(db) {
        let Some(operation) = site.operation() else {
            continue;
        };
        if ranks.last() != Some(&operation.rank) {
            ranks.push(operation.rank);
        }
    }
    ranks
}

// == Coverage ==

#[test]
fn test_top_level_read_resolves_to_the_definition_at_the_call() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "x <- 1L\nsource(\"defs.R\")\nx <- \"after\"\n"),
        ("w/defs.R", "y <- x\n"),
    ]);
    let (main, defs) = (files[0], files[1]);
    let read = TextSize::from(5);
    assert_eq!(goto(&db, defs, read), vec!["main.R: x <- 1L"]);

    let Some(report) = defs.suppliers_at(&db, read) else {
        panic!("`x` is a name");
    };
    let sourcing: Vec<(Vec<String>, bool)> = report
        .paths
        .iter()
        .filter(|path| path.sourcing_file == Some(main))
        .flat_map(|path| &path.suppliers)
        .map(|supplier| match &supplier.evidence {
            SupplierEvidence::Definitions { definitions, .. } => (
                definitions
                    .iter()
                    .map(|definition| definition_line(&db, *definition))
                    .collect(),
                supplier.definite,
            ),
            evidence => panic!("unexpected evidence {evidence:?}"),
        })
        .collect();
    assert_eq!(sourcing, vec![(
        vec![String::from("main.R: x <- 1L")],
        true
    )]);
}

#[test]
fn test_read_before_the_sourced_files_own_definition_skips_it() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "x <- 1\nsource(\"helpers.R\")\n"),
        ("w/helpers.R", "y <- x\nx <- 2\n"),
    ]);
    assert_eq!(goto(&db, files[1], TextSize::from(5)), vec![
        "main.R: x <- 1"
    ]);
}

#[test]
fn test_file_sourced_twice_reads_its_own_forward_at_the_second_call() {
    // The second call sees the `Import` the first one made, which forwards to
    // `h.R`'s exports and stops there.
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "x <- 1\nsource(\"h.R\")\nsource(\"h.R\")\n"),
        ("w/h.R", "y <- x\nx <- 2\n"),
    ]);
    assert_eq!(goto(&db, files[1], TextSize::from(5)), vec![
        "main.R: x <- 1",
        "h.R: x <- 2"
    ]);
}

#[test]
fn test_call_in_a_loop_sees_the_definition_carried_around_the_loop() {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[
        ("w/main.R", "while (c) {\n  source(\"h.R\")\n  x <- 2\n}\n"),
        ("w/h.R", "y <- x\n"),
    ]);
    assert_eq!(goto(&db, files[1], TextSize::from(5)), vec![
        "main.R:   x <- 2"
    ]);
}

#[test]
fn test_function_body_read_sees_the_later_write_and_the_binding_at_the_call() {
    let mut db = TestDb::new();
    let helpers = "f <- function() x\n";
    let files = scripts(&mut db, &[
        ("w/main.R", "x <- 1\nsource(\"helpers.R\")\nx <- 2\n"),
        ("w/helpers.R", helpers),
    ]);
    assert_eq!(goto(&db, files[1], offset_of(helpers, "x", 0)), vec![
        "main.R: x <- 2",
        "main.R: x <- 1"
    ]);
}

// == Boundness ==

#[test]
fn test_binding_is_definite_only_when_bound_on_every_path_to_every_call() {
    let mut db = TestDb::new();
    let main = "a <- 1\nif (c) b <- 1\nsource(\"h.R\")\nc <- 1\nsource(\"h.R\")\n";
    let files = scripts(&mut db, &[("w/main.R", main), ("w/h.R", "a\nb\nc\nd\n")]);
    let h = files[1];

    let views = views_at(&db, h, TextSize::from(0));
    assert_eq!(views.len(), 2);

    let describe = |name: &str| -> Vec<(bool, bool, usize)> {
        views
            .iter()
            .map(|view| {
                let name = Name::new(&db, name);
                let binding = view.binding(&db, name);
                (
                    binding.is_bound(),
                    view.binds(&db, name).bound,
                    binding.definitions.len(),
                )
            })
            .collect()
    };
    assert_eq!(describe("a"), vec![(true, true, 1), (true, true, 1)]);
    assert_eq!(describe("b"), vec![(true, false, 1), (true, false, 1)]);
    assert_eq!(describe("c"), vec![(false, false, 0), (true, true, 1)]);
    assert_eq!(describe("d"), vec![(false, false, 0), (false, false, 0)]);
}

// == Cycles ==

const CYCLE_A: &str = "y_a <- w\nx <- 1\nsource(\"b.R\")\n";
const CYCLE_B: &str = "w <- 0\ny_b <- x\nsource(\"a.R\")\n";
const CYCLE_B_NO_BACK_EDGE: &str = "w <- 0\ny_b <- x\n";

#[derive(Clone, Copy, Debug)]
enum Entry {
    GotoInA,
    GotoInB,
    SuppliersInA,
    SuppliersInB,
    Diagnostics,
}

const ENTRIES: [Entry; 5] = [
    Entry::GotoInA,
    Entry::GotoInB,
    Entry::SuppliersInA,
    Entry::SuppliersInB,
    Entry::Diagnostics,
];

type CycleProbe = (Vec<String>, Vec<String>, Vec<String>);

/// Runs `entry` first on a fresh database, then returns go-to-definition
/// targets for each file's free read and the sorted, deduplicated recovery log.
fn probe_cycle(b_text: &str, entry: Entry) -> CycleProbe {
    let mut db = TestDb::new();
    let files = scripts(&mut db, &[("w/a.R", CYCLE_A), ("w/b.R", b_text)]);
    run_entry(&db, files[0], files[1], b_text, entry)
}

/// Runs `entry` on `db` with a fresh recovery log, then returns what
/// [`probe_cycle()`] returns.
fn run_entry(db: &TestDb, a: File, b: File, b_text: &str, entry: Entry) -> CycleProbe {
    let read_in_a = offset_of(CYCLE_A, "w", 0);
    let read_in_b = offset_of(b_text, "x", 0);

    recovery::reset();
    match entry {
        Entry::GotoInA => drop(a.resolve_at(db, read_in_a)),
        Entry::GotoInB => drop(b.resolve_at(db, read_in_b)),
        Entry::SuppliersInA => drop(a.suppliers_at(db, read_in_a)),
        Entry::SuppliersInB => drop(b.suppliers_at(db, read_in_b)),
        Entry::Diagnostics => drop(a.diagnostics(db)),
    }
    let goto_a = goto(db, a, read_in_a);
    let goto_b = goto(db, b, read_in_b);
    let mut fired = recovery::fired();
    fired.sort();
    fired.dedup();
    (goto_a, goto_b, fired)
}

/// Recovery rebuilds both indexes without cross-file resolution, so neither
/// index records a source edge and no call view forms. Results and recovery
/// logs do not depend on which query runs first.
#[test]
fn test_mutual_source_cycle_resolves_alike_from_each_cold_entry() {
    let fired: Vec<String> = [
        "attached_packages",
        "export_values",
        "export_writes",
        "exports",
        "semantic_index",
    ]
    .iter()
    .flat_map(|query| ["a", "b"].map(|file| format!("{query}(w/{file}.R)")))
    .collect();
    let expected = (Vec::<String>::new(), Vec::<String>::new(), fired);

    let probes: Vec<_> = ENTRIES
        .iter()
        .map(|&entry| probe_cycle(CYCLE_B, entry))
        .collect();
    assert_eq!(probes, vec![expected; ENTRIES.len()]);
}

/// Removing the back edge from a database that has already recovered from the
/// cycle gives the same answers as a database that never cycled, with no new
/// recovery.
#[test]
fn test_removing_the_back_edge_ends_recovery() {
    let expected = (
        Vec::<String>::new(),
        vec![String::from("a.R: x <- 1")],
        Vec::<String>::new(),
    );

    for entry in ENTRIES {
        let mut db = TestDb::new();
        let files = scripts(&mut db, &[("w/a.R", CYCLE_A), ("w/b.R", CYCLE_B)]);
        let (a, b) = (files[0], files[1]);

        let (_, goto_b, fired) = run_entry(&db, a, b, CYCLE_B, entry);
        assert_eq!(goto_b, Vec::<String>::new());
        assert!(!fired.is_empty());

        b.set_source_text_override(&mut db)
            .to(Some(CYCLE_B_NO_BACK_EDGE.to_string()));
        let probe = run_entry(&db, a, b, CYCLE_B_NO_BACK_EDGE, entry);
        assert_eq!(probe, expected);
    }
}
