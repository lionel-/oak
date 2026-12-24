use biome_rowan::TextSize;
use oak_index_vec::Idx;
use oak_semantic::effects::DirWalk;
use oak_semantic::semantic_index::AttachRegion;
use oak_semantic::semantic_index::DefinitionId;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::source_operation::SourceOperationLink;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ExportWrites;

use crate::common::build_with;
use crate::common::candidate_packages;
use crate::resolvers::source_report;
use crate::resolvers::TestImportsResolver;

/// Resolves `h.R` with no exports so `source('h.R')` records a call without
/// adding import definitions.
fn index(source: &str) -> SemanticIndex {
    build_with(
        source,
        TestImportsResolver::with_base().with_source("h.R", &[]),
    )
}

/// Describes bindings at the call's zero-based `nth` occurrence as
/// `(lines, may_be_unbound)`. No reaching definition means unbound on every path.
fn at_call(
    index: &SemanticIndex,
    source: &str,
    call: &str,
    nth: usize,
    name: &str,
) -> (Vec<String>, bool) {
    let rank = rank_of(index, source, call, nth);
    match index.bindings_at_source(rank, name) {
        Some(bindings) => describe(index, source, bindings),
        None => (Vec::new(), true),
    }
}

/// Describes bindings at the last file-scope read of `name` before `marker`,
/// in the same form as [`at_call()`].
fn at_read(index: &SemanticIndex, source: &str, marker: &str, name: &str) -> (Vec<String>, bool) {
    let file = ScopeId::from(0);
    let marker_start = offset_of(source, marker, 0);
    let mut reads: Vec<_> = index
        .uses_of(name)
        .into_iter()
        .filter(|(scope, _, site)| *scope == file && site.range().end() <= marker_start)
        .collect();
    reads.sort_by_key(|(_, _, site)| site.range().start());
    let Some((_, use_id, _)) = reads.last() else {
        panic!("no read of `{name}` before `{marker}`");
    };
    let bindings = index.use_def_map(file).bindings_at_use(*use_id);
    describe(index, source, bindings)
}

/// Returns the rank at the zero-based `nth` occurrence of `call`.
/// The test requires at least one `Source` site at that offset, and all
/// `Source` sites there must share one load-time rank.
fn rank_of(index: &SemanticIndex, source: &str, call: &str, nth: usize) -> SourceRank {
    let operations = operations_at(index, offset_of(source, call, nth));
    let Some(Some(first)) = operations.first() else {
        panic!("no load-time `source()` operation at `{call}`");
    };
    assert!(operations
        .iter()
        .all(|operation| operation.map(|link| link.rank) == Some(first.rank)));
    first.rank
}

/// One entry per `Source` site at `offset`, in target load order.
/// A lazy call contributes `None` per target so tests can distinguish an
/// unranked site from a missing one.
fn operations_at(index: &SemanticIndex, offset: TextSize) -> Vec<Option<SourceOperationLink>> {
    index
        .semantic_calls()
        .iter()
        .filter(|call| {
            matches!(call.kind(), SemanticCallKind::Source { .. }) && call.offset() == offset
        })
        .map(|call| call.source_operation())
        .collect()
}

fn offset_of(source: &str, needle: &str, nth: usize) -> TextSize {
    let Some((offset, _)) = source.match_indices(needle).nth(nth) else {
        panic!("`{needle}` not found");
    };
    TextSize::from(offset as u32)
}

/// Formats definitions as one-based line numbers, or `import <path>` for
/// `source()` imports, whose ranges are empty.
fn describe(index: &SemanticIndex, source: &str, bindings: &Bindings) -> (Vec<String>, bool) {
    let lines = bindings
        .definitions()
        .iter()
        .map(|&def_id| describe_definition(index, source, def_id))
        .collect();
    (lines, bindings.may_be_unbound())
}

fn describe_definition(index: &SemanticIndex, source: &str, def_id: DefinitionId) -> String {
    let def = &index.definitions(ScopeId::from(0))[def_id];
    if let DefinitionKind::Import { file, .. } = def.kind() {
        return format!("import {}", file.path());
    }
    let start = usize::from(def.range().start());
    let line = source[..start].matches('\n').count() + 1;
    format!("line {line}")
}

fn names_at(index: &SemanticIndex, rank: SourceRank) -> Vec<&str> {
    let mut names: Vec<&str> = index.names_at_source(rank).collect();
    names.sort();
    names
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

// --- Agreement with a read at the call ---

#[test]
fn test_call_sees_what_a_read_before_it_sees() {
    let source = "\
x <- 1
if (cond) y <- 1
x <- 2
x; y; z
source('h.R')
x <- 3
";
    let index = index(source);

    for name in ["x", "y", "z"] {
        assert_eq!(
            at_call(&index, source, "source(", 0, name),
            at_read(&index, source, "source(", name)
        );
    }
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 3"]), false)
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "y"),
        (lines(&["line 2"]), true)
    );
    assert_eq!(at_call(&index, source, "source(", 0, "z"), (vec![], true));
}

#[test]
fn test_call_excludes_its_own_imports_and_includes_earlier_ones() {
    let source = "\
x <- 1
source('a.R')
source('b.R')
";
    let resolver = TestImportsResolver::with_base()
        .with_source("a.R", &["x"])
        .with_source("b.R", &["y"]);
    let index = build_with(source, resolver);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 1"]), false)
    );
    assert_eq!(
        at_call(&index, source, "source(", 1, "x"),
        (lines(&["import /a.R"]), false)
    );
    assert_eq!(at_call(&index, source, "source(", 1, "y"), (vec![], true));

    assert_eq!(names_at(&index, rank_of(&index, source, "source(", 0)), [
        "x"
    ]);
    assert_eq!(names_at(&index, rank_of(&index, source, "source(", 1)), [
        "x"
    ]);
}

#[test]
fn test_call_in_function_body_has_no_rank() {
    let source = "f <- function() source('h.R')\n";
    let index = index(source);
    assert_eq!(operations_at(&index, offset_of(source, "source(", 0)), [
        None
    ]);
}

// --- Loops ---

#[test]
fn test_loop_name_first_bound_after_call_reaches_call() {
    let source = "\
while (cond) {
    x
    source('h.R')
    x <- 2
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 4"]), true)
    );
    assert_eq!(names_at(&index, rank_of(&index, source, "source(", 0)), [
        "x"
    ]);
}

#[test]
fn test_loop_write_before_call_kills_entry_and_back_edge() {
    let source = "\
x <- 1
while (cond) {
    x <- 2
    x
    source('h.R')
    x <- 3
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 3"]), false)
    );
}

#[test]
fn test_loop_carries_write_to_call_that_still_sees_entry() {
    let source = "\
x <- 1
for (i in 1:2) {
    x
    source('h.R')
    x <- 2
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 1", "line 5"]), false)
    );
}

#[test]
fn test_loop_break_keeps_write_from_coming_around() {
    let source = "\
while (cond) {
    x
    source('h.R')
    if (done) {
        x <- 2
        break
    }
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(at_call(&index, source, "source(", 0, "x"), (vec![], true));
    assert!(names_at(&index, rank_of(&index, source, "source(", 0)).is_empty());
}

#[test]
fn test_nested_loops_carry_outer_write_to_inner_call() {
    let source = "\
while (outer) {
    while (inner) {
        x
        source('h.R')
    }
    x <- 2
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 6"]), true)
    );
}

// --- Routed writes ---

#[test]
fn test_super_assignment_before_call_is_possible_candidate() {
    let source = "\
x <- 1
f <- function() x <<- 2
x
source('h.R')
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 1", "line 2"]), false)
    );
}

#[test]
fn test_on_load_write_is_not_seen_at_call() {
    let source = "\
x <- 1
rlang::on_load(x <- 2)
x
source('h.R')
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        (lines(&["line 1"]), false)
    );
    // The lazy write contributes to exports even though it cannot reach the call.
    assert_eq!(index.export("x").count(), 2);
}

// --- Branches ---

#[test]
fn test_call_in_else_arm_does_not_see_if_arm_binding() {
    let source = "\
if (cond) {
    x <- 1
} else {
    x
    source('h.R')
}
";
    let index = index(source);

    assert_eq!(
        at_call(&index, source, "source(", 0, "x"),
        at_read(&index, source, "source(", "x")
    );
    assert_eq!(at_call(&index, source, "source(", 0, "x"), (vec![], true));
    assert!(names_at(&index, rank_of(&index, source, "source(", 0)).is_empty());
}

// --- `sourceDir()` ---

#[test]
fn test_source_dir_call_is_one_observation_before_every_target() {
    // All targets share the caller's pre-call bindings. Cross-file lookup,
    // not this index, places earlier targets ahead of those bindings.
    let source = "\
x <- 1
sourceDir('dir')
x
end <- 0
";
    let resolver = TestImportsResolver::with_base().with_source_dir("dir", DirWalk::Shallow, &[
        ("dir/a.R", &["x"]),
        ("dir/b.R", &["y"]),
    ]);
    let index = build_with(source, resolver);

    assert_eq!(
        at_call(&index, source, "sourceDir(", 0, "x"),
        (lines(&["line 1"]), false)
    );
    assert_eq!(
        names_at(&index, rank_of(&index, source, "sourceDir(", 0)),
        ["x"]
    );
    assert_eq!(
        at_read(&index, source, "end <- 0", "x"),
        (lines(&["import /dir/a.R"]), false)
    );
}

// --- Names at a call ---

#[test]
fn test_names_at_call_include_conditional_bindings_only_once_bound() {
    let source = "\
source('h.R')
if (cond) x <- 1
source('h.R')
";
    let index = index(source);

    assert!(names_at(&index, rank_of(&index, source, "source(", 0)).is_empty());
    assert_eq!(names_at(&index, rank_of(&index, source, "source(", 1)), [
        "x"
    ]);
    assert_eq!(
        at_call(&index, source, "source(", 1, "x"),
        (lines(&["line 2"]), true)
    );
}

// --- Attaches reaching an operation ---

/// In `package#n`, `n` counts all `Attach` calls from zero, not just
/// calls for this package. Repeated attaches get distinct labels.
fn attach_label(index: &SemanticIndex, slot: usize) -> String {
    let SemanticCallKind::Attach { package, .. } = index.semantic_calls()[slot].kind() else {
        panic!("slot {slot} is not an attach");
    };
    let nth = index.semantic_calls()[..slot]
        .iter()
        .filter(|call| matches!(call.kind(), SemanticCallKind::Attach { .. }))
        .count();
    format!("{package}#{nth}")
}

/// The operation's selected attaches in flow order, then the possible ones
/// it did not select, in slot order.
fn selection_at(index: &SemanticIndex, rank: SourceRank) -> (Vec<String>, Vec<String>) {
    let selection = index.source_selection(rank).unwrap();
    let mut selected: Vec<_> = selection
        .selected_slots()
        .map(|slot| attach_label(index, slot))
        .collect();
    selected.reverse();
    let possible = selection
        .occurrences()
        .into_iter()
        .filter(|(_, selected)| !selected)
        .map(|(slot, _)| attach_label(index, slot))
        .collect();
    (selected, possible)
}

fn selection_of(
    index: &SemanticIndex,
    source: &str,
    call: &str,
    nth: usize,
) -> (Vec<String>, Vec<String>) {
    selection_at(index, rank_of(index, source, call, nth))
}

fn head_candidates(index: &SemanticIndex, source: &str, call: &str, nth: usize) -> Vec<String> {
    candidate_packages(index, offset_of(source, call, nth))
}

/// Attaching `h` can mask `base::source()`.
fn attach_resolver() -> TestImportsResolver {
    TestImportsResolver::with_base()
        .with_source("h.R", &[])
        .with_exports("h", &["source"])
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn test_operation_sees_an_attach_in_its_argument() {
    let source = "source('h.R', echo = { x <- 'new'; library(splines); FALSE })";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["splines#0"]), vec![])
    );
}

#[test]
fn test_an_argument_attach_is_no_candidate_for_the_head() {
    let source = "source('h.R', echo = { if (k) library(h); FALSE })";
    let index = build_with(source, attach_resolver());
    assert!(head_candidates(&index, source, "source(", 0).is_empty());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (vec![], strings(&["h#0"]))
    );
}

#[test]
fn test_an_earlier_candidate_stays_at_the_head_and_the_operation() {
    let source = "if (k) library(h); source('h.R', echo = { library(splines); FALSE })";
    let index = build_with(source, attach_resolver());
    assert_eq!(head_candidates(&index, source, "source(", 0), ["h"]);
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["splines#1"]), strings(&["h#0"]))
    );
}

#[test]
fn test_a_candidate_only_arm_is_possible_but_not_selected() {
    let source = "if (k) library(p) else library(q); source('h.R')";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (vec![], strings(&["p#0", "q#1"]))
    );
}

#[test]
fn test_each_attach_evaluation_is_its_own_occurrence() {
    // The second `library(p)` puts `p` ahead of `q` only if the first
    // `library(p)` did not run.
    let source = "if (k) library(p); library(q); library(p); source('h.R')";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["q#1", "p#2"]), strings(&["p#0"]))
    );

    // Only the second `source()` sees the repeated `library(p)`.
    let source = "if (k) library(p); library(q); source('h.R'); library(p); source('h.R')";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["q#1"]), strings(&["p#0"]))
    );
    assert_eq!(
        selection_of(&index, source, "source(", 1),
        (strings(&["q#1", "p#2"]), strings(&["p#0"]))
    );
}

#[test]
fn test_directory_targets_share_one_operation() {
    let mut a = source_report("dir/a.R", &[], ExportWrites::default(), &[]);
    a.packages = vec![String::from("p")];
    let mut b = source_report("dir/b.R", &[], ExportWrites::default(), &[]);
    b.packages = vec![String::from("p"), String::from("q")];
    let resolver = TestImportsResolver::with_base()
        .with_source("h.R", &[])
        .with_source_dir_reports("dir", DirWalk::Shallow, vec![a, b]);
    let source = "library(r); sourceDir('dir'); source('h.R')";
    let index = build_with(source, resolver);

    let rank = rank_of(&index, source, "sourceDir(", 0);
    let next = rank_of(&index, source, "source(", 0);
    let links: Vec<_> = index
        .semantic_calls()
        .iter()
        .filter_map(|call| call.source_operation())
        .map(|link| (link.rank, link.position))
        .collect();
    assert_eq!(links, [(rank, 0), (rank, 1), (next, 0)]);

    // All forwarded attaches follow the first `Source` slot. Using the
    // second slot as the boundary would include `p` from `a.R`.
    let selection = index.source_selection(rank).unwrap();
    let first_source = index
        .semantic_calls()
        .iter()
        .position(|call| call.source_operation().is_some())
        .unwrap();
    assert_eq!(selection.first_source_slot(), first_source);
    assert_eq!(selection_at(&index, rank), (strings(&["r#0"]), vec![]));
    // Both files forward `p` at the same range, but the next operation
    // must see both occurrences.
    assert_eq!(
        selection_at(&index, next),
        (strings(&["r#0", "p#1", "p#2", "q#3"]), vec![])
    );
}

/// `alpha` occurs twice in `three.R` and once in each file in `dir`.
/// Sourcing `probe.R` lets us inspect which attaches reach the next
/// operation without adding any of its own.
fn forwarding_resolver() -> TestImportsResolver {
    let mut exporting = source_report("dir/1.R", &["x"], ExportWrites::default(), &[]);
    exporting.packages = strings(&["alpha"]);
    let mut attaching = source_report("dir/2.R", &[], ExportWrites::default(), &[]);
    attaching.packages = strings(&["alpha", "beta"]);
    TestImportsResolver::with_base()
        .with_attaching_source("three.R", &["alpha", "beta", "alpha"])
        .with_attaching_source("two.R", &["gamma", "delta"])
        .with_source("plain.R", &["x"])
        .with_source("probe.R", &[])
        .with_source_dir_reports("dir", DirWalk::Shallow, vec![exporting, attaching])
}

/// The call rows identify each `Source` and `Attach` by slot. Each input
/// row lists the attach slots that reach one load-time operation. Selected
/// slots appear in reverse flow order, possible slots in ascending slot order.
fn call_rows(index: &SemanticIndex, source: &str) -> Vec<String> {
    let mut rows = Vec::new();
    let mut ranks = Vec::new();
    for (slot, call) in index.semantic_calls().iter().enumerate() {
        let start = usize::from(call.offset());
        let head = source[start..].split('(').next().unwrap();
        let kind = match call.kind() {
            SemanticCallKind::Source { path, resolved } => {
                let target = match resolved {
                    Some(url) => url.path().trim_start_matches('/'),
                    None => "unresolved",
                };
                let operation = match call.source_operation() {
                    Some(SourceOperationLink { rank, position }) => {
                        if !ranks.contains(&rank) {
                            ranks.push(rank);
                        }
                        format!("operation {}.{position}", rank.index())
                    },
                    None => String::from("no operation"),
                };
                format!("source {path} -> {target}, {operation}")
            },
            SemanticCallKind::Attach { package, region } => {
                let region = match region {
                    AttachRegion::Unknown => String::from("unknown"),
                    AttachRegion::Unconditional => String::from("unconditional"),
                    AttachRegion::Conditional { end } if *end == call.range().end() => {
                        String::from("to the end of the call")
                    },
                    AttachRegion::Conditional { end } => format!("to {end:?}"),
                };
                format!("attach {package}, {region}")
            },
        };
        rows.push(format!("{slot} {head}: {kind}"));
    }
    for rank in ranks {
        let selection = index.source_selection(rank).unwrap();
        let selected: Vec<usize> = selection.selected_slots().collect();
        rows.push(format!(
            "input {}: selected {selected:?}, possible {:?}",
            rank.index(),
            selection.possible_slots()
        ));
    }
    rows
}

fn assert_call_rows(resolver: impl Fn() -> TestImportsResolver, programs: &[(&str, &[&str])]) {
    for (source, expected) in programs {
        let index = build_with(source, resolver());
        assert_eq!(
            (*source, call_rows(&index, source)),
            (*source, strings(expected))
        );
    }
}

/// With `local = TRUE`, the file's imports stay in the helper, but package
/// attaches affect the global search path. At `f()`, the walk applies the
/// attaches in load order without adding a `Source` slot or operation.
#[test]
fn test_a_private_source_in_a_helper_forwards_only_attaches() {
    assert_call_rows(forwarding_resolver, &[
        (
            "f <- function() source('three.R', local = TRUE); f(); base::source('probe.R')",
            &[
                "0 source: source three.R -> three.R, no operation",
                "1 source: attach alpha, unconditional",
                "2 source: attach beta, unconditional",
                "3 source: attach alpha, unconditional",
                "4 f: attach alpha, unconditional",
                "5 f: attach beta, unconditional",
                "6 f: attach alpha, unconditional",
                "7 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [6, 5, 4], possible []",
            ],
        ),
        (
            "f <- function() if (k) source('three.R', local = TRUE); f(); base::source('probe.R')",
            &[
                "0 source: source three.R -> three.R, no operation",
                "1 source: attach alpha, to the end of the call",
                "2 source: attach beta, to the end of the call",
                "3 source: attach alpha, to the end of the call",
                "4 f: attach alpha, unknown",
                "5 f: attach beta, unknown",
                "6 f: attach alpha, unknown",
                "7 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [], possible [4, 5, 6]",
            ],
        ),
        (
            "f <- function() source('three.R', local = TRUE); if (k) f(); base::source('probe.R')",
            &[
                "0 source: source three.R -> three.R, no operation",
                "1 source: attach alpha, unconditional",
                "2 source: attach beta, unconditional",
                "3 source: attach alpha, unconditional",
                "4 f: attach alpha, to the end of the call",
                "5 f: attach beta, to the end of the call",
                "6 f: attach alpha, to the end of the call",
                "7 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [], possible [4, 5, 6]",
            ],
        ),
        (
            "f <- function() source('plain.R', local = TRUE); f(); base::source('probe.R')",
            &[
                "0 source: source plain.R -> plain.R, no operation",
                "1 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [], possible []",
            ],
        ),
        (
            "f <- function() source('gone.R', local = TRUE); f(); base::source('probe.R')",
            &[
                "0 source: source gone.R -> unresolved, no operation",
                "1 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [], possible []",
            ],
        ),
    ]);
}

/// Each target keeps its own attaches even if it exports no names. An
/// unresolved path keeps its position in the operation. In a script, Oak
/// records the targets at `f()` as well as in the body. If Oak can't track
/// the global frame, it records only the attaches at `f()`.
#[test]
fn test_each_target_of_one_call_forwards_its_own_attaches() {
    let script = || forwarding_resolver().with_global_file_frame();
    assert_call_rows(script, &[
        ("sourceDir('dir'); base::source('probe.R')", &[
            "0 sourceDir: source dir -> dir/1.R, operation 0.0",
            "1 sourceDir: attach alpha, unconditional",
            "2 sourceDir: source dir -> dir/2.R, operation 0.1",
            "3 sourceDir: attach alpha, unconditional",
            "4 sourceDir: attach beta, unconditional",
            "5 base::source: source probe.R -> probe.R, operation 1.0",
            "input 0: selected [], possible []",
            "input 1: selected [4, 3, 1], possible []",
        ]),
        (
            "f <- function() sourceDir('dir'); f(); base::source('probe.R')",
            &[
                "0 sourceDir: source dir -> dir/1.R, no operation",
                "1 sourceDir: attach alpha, unconditional",
                "2 sourceDir: source dir -> dir/2.R, no operation",
                "3 sourceDir: attach alpha, unconditional",
                "4 sourceDir: attach beta, unconditional",
                "5 f: source dir -> dir/1.R, operation 0.0",
                "6 f: attach alpha, unconditional",
                "7 f: source dir -> dir/2.R, operation 0.1",
                "8 f: attach alpha, unconditional",
                "9 f: attach beta, unconditional",
                "10 base::source: source probe.R -> probe.R, operation 1.0",
                "input 0: selected [], possible []",
                "input 1: selected [9, 8, 6], possible []",
            ],
        ),
        (
            "targets::tar_source(c('three.R', 'gone.R', 'two.R')); base::source('probe.R')",
            &[
                "0 targets::tar_source: source three.R -> three.R, operation 0.0",
                "1 targets::tar_source: attach alpha, unconditional",
                "2 targets::tar_source: attach beta, unconditional",
                "3 targets::tar_source: attach alpha, unconditional",
                "4 targets::tar_source: source gone.R -> unresolved, operation 0.1",
                "5 targets::tar_source: source two.R -> two.R, operation 0.2",
                "6 targets::tar_source: attach gamma, unconditional",
                "7 targets::tar_source: attach delta, unconditional",
                "8 base::source: source probe.R -> probe.R, operation 1.0",
                "input 0: selected [], possible []",
                "input 1: selected [7, 6, 3, 2, 1], possible []",
            ],
        ),
        (
            "f <- function() targets::tar_source(c('three.R', 'gone.R', 'two.R')); f(); base::source('probe.R')",
            &[
                "0 targets::tar_source: source three.R -> three.R, no operation",
                "1 targets::tar_source: attach alpha, unconditional",
                "2 targets::tar_source: attach beta, unconditional",
                "3 targets::tar_source: attach alpha, unconditional",
                "4 targets::tar_source: source gone.R -> unresolved, no operation",
                "5 targets::tar_source: source two.R -> two.R, no operation",
                "6 targets::tar_source: attach gamma, unconditional",
                "7 targets::tar_source: attach delta, unconditional",
                "8 f: source three.R -> three.R, operation 0.0",
                "9 f: attach alpha, unconditional",
                "10 f: attach beta, unconditional",
                "11 f: attach alpha, unconditional",
                "12 f: source gone.R -> unresolved, operation 0.1",
                "13 f: source two.R -> two.R, operation 0.2",
                "14 f: attach gamma, unconditional",
                "15 f: attach delta, unconditional",
                "16 base::source: source probe.R -> probe.R, operation 1.0",
                "input 0: selected [], possible []",
                "input 1: selected [15, 14, 11, 10, 9], possible []",
            ],
        ),
    ]);
    assert_call_rows(forwarding_resolver, &[
        (
            "f <- function() sourceDir('dir'); f(); base::source('probe.R')",
            &[
                "0 sourceDir: source dir -> dir/1.R, no operation",
                "1 sourceDir: attach alpha, unconditional",
                "2 sourceDir: source dir -> dir/2.R, no operation",
                "3 sourceDir: attach alpha, unconditional",
                "4 sourceDir: attach beta, unconditional",
                "5 f: attach alpha, unconditional",
                "6 f: attach alpha, unconditional",
                "7 f: attach beta, unconditional",
                "8 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [7, 6, 5], possible []",
            ],
        ),
        (
            "f <- function() targets::tar_source(c('three.R', 'gone.R', 'two.R')); f(); base::source('probe.R')",
            &[
                "0 targets::tar_source: source three.R -> three.R, no operation",
                "1 targets::tar_source: attach alpha, unconditional",
                "2 targets::tar_source: attach beta, unconditional",
                "3 targets::tar_source: attach alpha, unconditional",
                "4 targets::tar_source: source gone.R -> unresolved, no operation",
                "5 targets::tar_source: source two.R -> two.R, no operation",
                "6 targets::tar_source: attach gamma, unconditional",
                "7 targets::tar_source: attach delta, unconditional",
                "8 f: attach alpha, unconditional",
                "9 f: attach beta, unconditional",
                "10 f: attach alpha, unconditional",
                "11 f: attach gamma, unconditional",
                "12 f: attach delta, unconditional",
                "13 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [12, 11, 10, 9, 8], possible []",
            ],
        ),
    ]);
}

/// At file scope and in an eager `local()` block, `source(local = TRUE)`
/// is a load-time operation. Its attaches can reach the next `source()`
/// even outside the block.
#[test]
fn test_a_local_source_outside_a_helper_forwards_its_attaches() {
    let certain: &[&str] = &[
        "0 source: source three.R -> three.R, operation 0.0",
        "1 source: attach alpha, unconditional",
        "2 source: attach beta, unconditional",
        "3 source: attach alpha, unconditional",
        "4 base::source: source probe.R -> probe.R, operation 1.0",
        "input 0: selected [], possible []",
        "input 1: selected [3, 2, 1], possible []",
    ];
    let possible: &[&str] = &[
        "0 source: source three.R -> three.R, operation 0.0",
        "1 source: attach alpha, to the end of the call",
        "2 source: attach beta, to the end of the call",
        "3 source: attach alpha, to the end of the call",
        "4 base::source: source probe.R -> probe.R, operation 1.0",
        "input 0: selected [], possible []",
        "input 1: selected [], possible [1, 2, 3]",
    ];
    assert_call_rows(forwarding_resolver, &[
        (
            "source('three.R', local = TRUE); base::source('probe.R')",
            certain,
        ),
        (
            "local({ source('three.R', local = TRUE) }); base::source('probe.R')",
            certain,
        ),
        (
            "if (k) source('three.R', local = TRUE); base::source('probe.R')",
            possible,
        ),
        (
            "local({ if (k) source('three.R', local = TRUE) }); base::source('probe.R')",
            possible,
        ),
    ]);
}

/// Only the first `source()` definitely runs. The second call's attaches
/// are certain only inside the `if` arm, so their region is unknown at
/// `f()`. The third call may select `identity()`, so its attaches have
/// no known region even inside the helper.
#[test]
fn test_forwarded_attaches_are_as_certain_as_their_source_call() {
    let script = || forwarding_resolver().with_global_file_frame();
    assert_call_rows(script, &[
        (
            "source('two.R'); if (k) source('two.R'); if (k) source <- identity; source('two.R'); base::source('probe.R')",
            &[
                "0 source: source two.R -> two.R, operation 0.0",
                "1 source: attach gamma, unconditional",
                "2 source: attach delta, unconditional",
                "3 source: source two.R -> two.R, operation 1.0",
                "4 source: attach gamma, to the end of the call",
                "5 source: attach delta, to the end of the call",
                "6 source: source two.R -> two.R, operation 2.0",
                "7 source: attach gamma, unknown",
                "8 source: attach delta, unknown",
                "9 base::source: source probe.R -> probe.R, operation 3.0",
                "input 0: selected [], possible []",
                "input 1: selected [2, 1], possible []",
                "input 2: selected [2, 1], possible [4, 5]",
                "input 3: selected [2, 1], possible [4, 5, 7, 8]",
            ],
        ),
        (
            "f <- function() { source('two.R'); if (k) source('two.R'); if (k) source <- identity; source('two.R') }; f(); base::source('probe.R')",
            &[
                "0 source: source two.R -> two.R, no operation",
                "1 source: attach gamma, unconditional",
                "2 source: attach delta, unconditional",
                "3 source: source two.R -> two.R, no operation",
                "4 source: attach gamma, to the end of the call",
                "5 source: attach delta, to the end of the call",
                "6 source: source two.R -> two.R, no operation",
                "7 source: attach gamma, unknown",
                "8 source: attach delta, unknown",
                "9 f: source two.R -> two.R, operation 0.0",
                "10 f: attach gamma, unconditional",
                "11 f: attach delta, unconditional",
                "12 f: source two.R -> two.R, operation 1.0",
                "13 f: attach gamma, unknown",
                "14 f: attach delta, unknown",
                "15 f: source two.R -> two.R, operation 2.0",
                "16 f: attach gamma, unknown",
                "17 f: attach delta, unknown",
                "18 base::source: source probe.R -> probe.R, operation 3.0",
                "input 0: selected [], possible []",
                "input 1: selected [11, 10], possible []",
                "input 2: selected [11, 10], possible [13, 14]",
                "input 3: selected [11, 10], possible [13, 14, 16, 17]",
            ],
        ),
        (
            "f <- function() { source('two.R', local = TRUE); if (k) source('two.R', local = TRUE); if (k) source <- identity; source('two.R', local = TRUE) }; f(); base::source('probe.R')",
            &[
                "0 source: source two.R -> two.R, no operation",
                "1 source: attach gamma, unconditional",
                "2 source: attach delta, unconditional",
                "3 source: source two.R -> two.R, no operation",
                "4 source: attach gamma, to the end of the call",
                "5 source: attach delta, to the end of the call",
                "6 source: source two.R -> two.R, no operation",
                "7 source: attach gamma, unknown",
                "8 source: attach delta, unknown",
                "9 f: attach gamma, unconditional",
                "10 f: attach delta, unconditional",
                "11 f: attach gamma, unknown",
                "12 f: attach delta, unknown",
                "13 f: attach gamma, unknown",
                "14 f: attach delta, unknown",
                "15 base::source: source probe.R -> probe.R, operation 0.0",
                "input 0: selected [10, 9], possible [11, 12, 13, 14]",
            ],
        ),
    ]);
}

#[test]
fn test_eager_local_source_is_an_operation() {
    let source = "local({ library(p); source('h.R') })";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["p#0"]), vec![])
    );
}

#[test]
fn test_lazy_source_has_no_operation() {
    let source = "f <- function() { library(p); source('h.R') }";
    let index = build_with(source, attach_resolver());
    assert_eq!(operations_at(&index, offset_of(source, "source(", 0)), [
        None
    ]);
    assert!(index
        .semantic_calls()
        .iter()
        .all(|call| call.source_operation().is_none()));
}

#[test]
fn test_alternating_operations_share_their_prefix() {
    let source = "library(a); source('h.R'); library(b); source('h.R')";
    let index = build_with(source, attach_resolver());
    assert_eq!(
        selection_of(&index, source, "source(", 0),
        (strings(&["a#0"]), vec![])
    );
    assert_eq!(
        selection_of(&index, source, "source(", 1),
        (strings(&["a#0", "b#1"]), vec![])
    );
    assert_eq!(index.selected_links().count(), 2);
}

/// Selected and possible entries the scan held, then those the index stores.
fn counts(index: &SemanticIndex) -> [usize; 4] {
    let (constructed, published) = index.selection_counts();
    [
        constructed.selected,
        constructed.possible,
        published.selected,
        published.possible,
    ]
}

/// An evaluation keeps the attaches it added to the chosen order, not the
/// order the call already had. Each row puts 50 attaches before the
/// helper's definition and calls it 20 times, and states how many attaches
/// each call keeps for the walk.
#[test]
fn test_a_helper_evaluation_keeps_only_its_own_chosen_attaches() {
    let rows = [
        ("f <- function() library(a)", 1),
        ("f <- function() { library(a); library(a) }", 2),
        // A join keeps an attach only if both paths made it.
        ("f <- function() if (k) library(a) else library(b)", 0),
        (
            "f <- function() { if (k) library(a) else library(b); library(c) }",
            1,
        ),
        ("f <- function() { if (k) return(1); library(a) }", 0),
        (
            "f <- function() { library(a); if (k) return(1); library(b) }",
            1,
        ),
        // Attaches forwarded from a sourced file.
        ("f <- function() source('lib.R')", 2),
        // `g()` is entered inside `f()`'s evaluation, so `f()` keeps both
        // its own attach and `g()`'s. The nested entry adds no record of its
        // own.
        (
            "g <- function() library(b); f <- function() { library(a); g() }",
            2,
        ),
    ];
    let attaches: String = (0..50).map(|i| format!("library(p{i}); ")).collect();
    let calls = "f(); ".repeat(20);
    for (helper, per_call) in rows {
        let source = format!("{attaches}{helper}; {calls}");
        let resolver = attach_resolver().with_attaching_source("lib.R", &["a", "b"]);
        let index = build_with(&source, resolver);
        assert_eq!(
            (helper, index.retained_exit_attaches()),
            (helper, 20 * per_call)
        );
    }
}

#[test]
fn test_operations_after_a_common_prefix_store_it_once() {
    let attaches: String = (0..100).map(|i| format!("library(p{i}); ")).collect();
    let calls = "source('h.R'); ".repeat(100);
    let source = format!("if (k) library(c); {attaches}{calls}");
    let index = build_with(&source, attach_resolver());
    // The scan creates a link for `library(c)` inside the `if` arm.
    // After the join, `c` is only possible, so the index omits that link.
    assert_eq!(counts(&index), [101, 1, 100, 1]);
    let (selected, possible) = selection_of(&index, &source, "source(", 99);
    assert_eq!(selected.len(), 100);
    assert_eq!(possible, ["c#0"]);
}

#[test]
fn test_alternating_operations_store_each_attach_once() {
    let source: String = (0..400)
        .map(|i| format!("library(p{i}); source('h.R'); "))
        .collect();
    let index = build_with(&source, attach_resolver());
    assert_eq!(counts(&index), [400, 0, 400, 0]);
    let (selected, _) = selection_of(&index, &source, "source(", 399);
    assert_eq!(selected.len(), 400);
}
