use biome_rowan::TextSize;
use oak_semantic::effects::DirWalk;
use oak_semantic::semantic_index::DefinitionId;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::use_def_map::Bindings;

use crate::common::build_with;
use crate::resolvers::TestImportsResolver;

/// Index `source` with base attached and `h.R` resolving to a file that
/// exports nothing, so `source('h.R')` is a recorded call that adds no
/// definitions.
fn index(source: &str) -> SemanticIndex {
    build_with(
        source,
        TestImportsResolver::with_base().with_source("h.R", &[]),
    )
}

/// The definitions reaching `name` at the `source()` call that starts at the
/// `nth` occurrence of `call` in `source`, as `(lines, may_be_unbound)`. A name
/// no definition reaches is unbound on every path.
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

/// What the file-scope read of `name` that ends right before `marker` sees,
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

fn rank_of(index: &SemanticIndex, source: &str, call: &str, nth: usize) -> SourceRank {
    let offset = offset_of(source, call, nth);
    match index.source_rank(offset) {
        Some(rank) => rank,
        None => panic!("no load-time `source()` call at `{call}`"),
    }
}

fn offset_of(source: &str, needle: &str, nth: usize) -> TextSize {
    let Some((offset, _)) = source.match_indices(needle).nth(nth) else {
        panic!("`{needle}` not found");
    };
    TextSize::from(offset as u32)
}

/// Each definition as its one-based line, or `import <path>` for a `source()`
/// import, which has no text of its own.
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
    assert_eq!(index.source_rank(offset_of(source, "source(", 0)), None);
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
    // The write still reaches the end of the file.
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
    // The targets of one `sourceDir()` call share the call's observation: the
    // second target reading what the first overwrote is ordered across files,
    // not by the index.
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
    // A read after the call sees the first target's import.
    assert_eq!(
        at_read(&index, source, "end <- 0", "x"),
        (lines(&["import /dir/a.R"]), false)
    );
}

// --- `ExportsAtSource` ---

#[test]
fn test_exports_at_sources_counts_conditional_bindings_as_bound() {
    let source = "\
if (cond) x <- 1
source('h.R')
";
    let index = index(source);
    let Some(exports) = index.exports_at_sources(&[offset_of(source, "source(", 0)]) else {
        panic!("expected a load-time `source()` call");
    };

    assert!(exports.contains("x"));
    assert!(exports.contains_at_every_source("x"));
}

#[test]
fn test_exports_at_sources_merges_calls() {
    let source = "\
source('h.R')
x <- 1
source('h.R')
";
    let index = index(source);
    let offsets = [
        offset_of(source, "source(", 0),
        offset_of(source, "source(", 1),
    ];
    let Some(exports) = index.exports_at_sources(&offsets) else {
        panic!("expected load-time `source()` calls");
    };

    assert_eq!(exports.names().collect::<Vec<_>>(), ["x"]);
    assert!(exports.contains("x"));
    assert!(!exports.contains_at_every_source("x"));
    assert!(!exports.contains("y"));
    assert_eq!(index.exports_at_sources(&[]), None);
    assert_eq!(index.exports_at_sources(&[TextSize::from(1)]), None);
}
