//! Compare [`File::value_capture_after_edits()`] with name lookup in a fresh
//! database containing the edited text.

use std::ops::Range;
use std::panic::AssertUnwindSafe;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::RName;
use oak_index::semantic_index::OccurrenceUses;
use oak_index::semantic_index::UseKind;
use oak_package_metadata::namespace::Namespace;
use salsa::Database;
use salsa::Setter;

use crate::testing::install_packages;
use crate::testing::make_package;
use crate::testing::value_capture::render;
use crate::testing::value_capture::Answer;
use crate::testing::value_capture::Place;
use crate::testing::value_capture::RenderedProgram;
use crate::testing::value_capture::PROGRAMS;
use crate::testing::workspace_root;
use crate::testing::workspace_scripts;
use crate::testing::TestDb;
use crate::tests::helper_invocation::padded_body;
use crate::tests::helper_invocation::ALLOWANCE;
use crate::value_capture::CANCEL_AT_CHECKPOINT;
use crate::CaptureCheckError;
use crate::DbInputs;
use crate::File;
use crate::ProposedEdit;
use crate::ValueCapture;

fn byte_range(range: Range<usize>) -> TextRange {
    TextRange::new(
        TextSize::from(range.start as u32),
        TextSize::from(range.end as u32),
    )
}

fn place(db: &mut TestDb, place: Place, source: &str) -> File {
    match place {
        Place::Script => workspace_scripts(db, &[("test.R", source)])[0],
        Place::Sourced => workspace_scripts(db, &[
            ("test.R", source),
            ("main.R", "source(\"test.R\")\n"),
        ])[0],
        Place::Package => package_files(db, &[
            ("ws/pkg/R/test.R", source),
            ("ws/pkg/R/zzz.R", "other <- 1\n"),
        ])[0],
    }
}

fn package_files(db: &mut TestDb, files: &[(&str, &str)]) -> Vec<File> {
    let (package, files) = make_package(db, "pkg", Namespace::default(), files);
    let root = workspace_root(&*db, "ws");
    root.set_packages(db).to(vec![package]);
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// The read's byte offset and name, the first write's byte offset and
/// whether other writes reach the read. Offsets refer to the original text.
type Capture = (usize, String, usize, bool);

fn describe(capture: ValueCapture) -> Capture {
    (
        capture.read.start().into(),
        capture.read_name.to_string(),
        capture.write.start().into(),
        capture.has_other_writes,
    )
}

/// Skipping files without the new name must give the same answer as
/// indexing the proposed text in these examples.
fn check(
    db: &TestDb,
    file: File,
    old: &str,
    new: &str,
    edits: &[(Range<usize>, &str)],
) -> Result<Option<Capture>, CaptureCheckError> {
    let edits: Vec<ProposedEdit> = edits
        .iter()
        .map(|(range, text)| ProposedEdit {
            range: byte_range(range.clone()),
            text,
        })
        .collect();
    let old = RName::parse(old).unwrap();
    let new = RName::parse(new).unwrap();
    let filtered = file.value_capture_after_edits(db, old.semantic(), new.semantic(), &edits);
    let unfiltered = file.unfiltered_value_capture(db, old.semantic(), new.semantic(), &edits);
    assert_eq!(filtered, unfiltered);
    filtered.map(|capture| capture.map(describe))
}

fn check_program(
    db: &TestDb,
    file: File,
    program: &RenderedProgram,
    old: &str,
    new: &str,
) -> Result<Option<Capture>, CaptureCheckError> {
    let edits: Vec<_> = program
        .edits
        .iter()
        .map(|range| (range.clone(), new))
        .collect();
    check(db, file, old, new, &edits)
}

fn marked(program: &RenderedProgram, old: &str, new: &str) -> Option<Capture> {
    let &read = program.reads.first()?;
    let is_edited = program.edits.iter().any(|edit| edit.start == read);
    let name = RName::parse(if is_edited { old } else { new }).unwrap();
    Some((
        read,
        name.semantic().to_string(),
        program.writes[0],
        program.writes.len() > 1,
    ))
}

fn script(source: &str) -> (TestDb, File) {
    let mut db = TestDb::new();
    let file = place(&mut db, Place::Script, source);
    (db, file)
}

/// The actual and expected captures for a rename from `width` to `size`.
fn script_answers(template: &str) -> (Option<Capture>, Option<Capture>) {
    let program = render(template, "width", "size");
    let (db, file) = script(&program.source);
    let actual = check_program(&db, file, &program, "width", "size").unwrap();
    (actual, marked(&program, "width", "size"))
}

/// Where the read at `offset` finds its writes in an ordinary index.
fn supplying_writes(db: &TestDb, file: File, offset: usize) -> Vec<usize> {
    let mut writes: Vec<usize> = file
        .resolve_at(db, TextSize::from(offset as u32))
        .into_iter()
        .filter(|write| write.file(db) == file)
        .filter_map(|write| Some(write.name_range(db)?.start().into()))
        .collect();
    writes.sort();
    writes
}

/// Reads of `new` that can reach at least one write with a different
/// original name. A safe example must mark every such read, even if another
/// path still reaches the original binding.
fn changed_reads(db: &TestDb, file: File, program: &RenderedProgram, new: &str) -> Vec<usize> {
    let new = RName::parse(new).unwrap();
    let is_edited = |offset: &usize| program.edited_sites.contains(offset);
    file.semantic_index(db)
        .occurrences_of(new.semantic())
        .into_iter()
        .filter(|read| {
            matches!(read.uses(), OccurrenceUses::Expression {
                kind: UseKind::Value,
                ..
            })
        })
        .map(|read| usize::from(read.range().start()))
        .filter(|read| {
            supplying_writes(db, file, *read)
                .iter()
                .any(|write| is_edited(write) != is_edited(read))
        })
        .collect()
}

/// Rows that disagree with their marks or with an ordinary index of the edited
/// text, for one pair of names as written and one line ending.
fn mismatches(old: &str, new: &str, prefix: &str, newline: &str) -> Vec<String> {
    let mut mismatches = Vec::new();
    for row in PROGRAMS {
        let template = format!("{prefix}{}", row.template).replace('\n', newline);
        let program = render(&template, old, new);
        let mut db = TestDb::new();
        let file = place(&mut db, row.place, &program.source);
        let actual = check_program(&db, file, &program, old, new);

        let mut edited_db = TestDb::new();
        let edited = place(&mut edited_db, row.place, &program.edited);
        let supplied: Vec<_> = program
            .edited_reads
            .iter()
            .map(|&read| supplying_writes(&edited_db, edited, read))
            .collect();
        let changed = changed_reads(&edited_db, edited, &program, new);
        let (expected, agrees) = match row.answer {
            Answer::Captured | Answer::NeedlessRefusal(_) => (
                marked(&program, old, new),
                !supplied.is_empty() &&
                    supplied
                        .iter()
                        .all(|writes| *writes == program.edited_writes),
            ),
            // Neither the capture check nor lookup in the edited file
            // detects the change of binding.
            Answer::KnownLimit(_) if program.edited_writes.is_empty() => {
                (None, !supplied.is_empty() && changed.is_empty())
            },
            Answer::KnownLimit(_) => (
                None,
                !supplied.is_empty() &&
                    supplied.iter().all(|writes| {
                        program
                            .edited_writes
                            .iter()
                            .all(|write| writes.contains(write))
                    }),
            ),
            Answer::Safe => (None, changed == program.edited_reads),
        };
        if actual != Ok(expected.clone()) || !agrees {
            mismatches.push(format!(
                "{}: {actual:?}, expected {expected:?}, supplied {supplied:?}",
                row.label
            ));
        }
    }
    mismatches
}

#[test]
fn test_programs_match_their_marks_and_an_index_of_the_edited_text() {
    assert_eq!(mismatches("width", "size", "", "\n"), Vec::<String>::new());
}

/// The edits change the length of the file in both directions, and the text
/// before each site has characters of several bytes.
#[test]
fn test_ranges_map_across_edits_of_any_length() {
    let comment = "# \u{e9}\u{1F600} \u{4e2d}\n";
    for (old, new) in [
        ("w", "much_longer"),
        ("much_longer", "z"),
        ("width", "`my size`"),
        ("`my width`", "size"),
        ("\u{e9}t\u{e9}", "size"),
    ] {
        assert_eq!(
            (new, mismatches(old, new, comment, "\n")),
            (new, Vec::new())
        );
        assert_eq!(
            (new, mismatches(old, new, comment, "\r\n")),
            (new, Vec::new())
        );
    }
}

#[test]
fn test_all_writes_must_have_had_the_other_name() {
    let mut mismatches = Vec::new();
    for template in [
        // The later write reaches the read alone, in either order.
        "h <- function() { @ <- 5; ~size <- 8; ^@ }",
        "h <- function() { size <- 8; ~@ <- 5; ^size }",
        "h <- function() { size <- 8; @ <- 5; @ }",
        "h <- function() { @ <- 5; size <- 8; size }",
        // Every path has a write of the other name.
        "h <- function(@, p) { if (p) ~size <- 8 else ~size <- 9; ^@ }",
        "h <- function(size, p) { if (p) ~@ <- 8 else ~@ <- 9; @; ^size }",
        // One path still finds a write of the read's own name.
        "h <- function(@, p) { if (p) size <- 8; @ }",
        "h <- function(@, p) { if (p) size <- 8 else @ <- 9; @ }",
        // One path finds no write in the file.
        "h <- function(p) { if (p) @ <- 8; size }",
        "f <- function(@) @; if (p) size <- 8; size",
        "if (p) @ <- 8; size",
        "if (p) ~@ <- 8 else ~@ <- 9; ^size",
        // Oak allows `for` and `while` to skip the body, even for `1:2`.
        // A `repeat` loop enters the body at least once.
        "h <- function(@) { for (i in 1:2) size <- 8; @ }",
        "h <- function(@) { while (p()) { @; size <- 8 } }",
        "h <- function(@) { repeat { ~size <- 8; ^@; if (p()) break } }",
        // A closure sees what its frame can hold whenever it runs.
        "h <- function(@) { g <- function() @; size <- 8; g() }",
        "h <- function(@) { ~size <- 8; g <- function() ^@; g() }",
        "h <- function() { g <- function() size; ~@ <- 8; g(); ^size }",
        // The inner parameter hides both possible outer bindings.
        "h <- function(@, p) { if (p) size <- 8; f <- function(~size) ^@; f(1); @ }",
        // If the inner assignment doesn't run, lookup reaches the outer
        // parameter. Both writes must have had the other name.
        "h <- function(~@) { f <- function(p) { if (p) ~@ <- 1; ^size }; f(TRUE) }",
        "h <- function(@) { f <- function(p) { if (p) size <- 1; @ }; f(TRUE) }",
    ] {
        let (actual, expected) = script_answers(template);
        if actual != expected {
            mismatches.push((template, actual, expected));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// Oak keeps looking after a read whose binding it can't determine.
#[test]
fn test_the_first_established_conflict_is_returned() {
    for template in [
        // Safe, then captured.
        "h <- function(@) { a <- @; ~size <- 8; a + ^@ }",
        // Unsettled, then captured.
        "h <- function(@, p) { if (p) size <- 8; a <- @; ~size <- 9; a + ^@ }",
        "h <- function(@) { assign('size', 1); a <- @; ~size <- 9; a + ^@ }",
        // Both reads are captured. Oak reports the first in source order.
        "h <- function(@) { ~size <- 8; ^@ + @ }",
        // The scope of the second literal comes first in the index.
        "h <- function(~@) (function(a = ^size) a) |> f(function() size, g = _)",
    ] {
        let (actual, expected) = script_answers(template);
        assert_eq!((template, actual), (template, expected));
    }
}

#[test]
fn test_other_kinds_of_write_give_no_evidence() {
    let mut mismatches = Vec::new();
    for body in [
        "assign('size', 8); @",
        "delayedAssign('size', 8); @",
        "f <- function() size <<- 8; f(); @",
        "names(size) <- 'a'; @",
        "size[1] <- 8; @",
        "source('other.R', local = TRUE); @",
    ] {
        let template = format!("h <- function(@) {{ {body} }}");
        let program = render(&template, "width", "size");
        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, &[
            ("test.R", program.source.as_str()),
            ("other.R", "size <- 8\n"),
        ]);
        let actual = check_program(&db, files[0], &program, "width", "size").unwrap();

        // Check that the edited read can find a write other than the parameter.
        let mut edited_db = TestDb::new();
        let edited = workspace_scripts(&mut edited_db, &[
            ("test.R", program.edited.as_str()),
            ("other.R", "size <- 8\n"),
        ])[0];
        let read = TextSize::from(program.edited_sites[1] as u32);
        let writes = edited.resolve_at(&edited_db, read);
        let parameter = program.edited_sites[0];
        let is_other = writes.iter().any(|write| {
            write.file(&edited_db) != edited ||
                write
                    .name_range(&edited_db)
                    .map(|range| range.start().into()) !=
                    Some(parameter)
        });
        if actual.is_some() || !is_other {
            mismatches.push((body, actual, is_other));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// The read of `size` in `names(size) <- v` is part of the replacement.
/// With `<<-`, R also skips the current frame when looking up `size`.
/// In `x[i] <- v`, only `x` is the replacement root. The read of `i` counts.
#[test]
fn test_the_root_of_a_replacement_is_not_an_ordinary_read() {
    for template in [
        "h <- function(@) { names(size) <- 'a'; 1 }",
        "h <- function(@) { size[1]$b <- 'a'; 1 }",
        "h <- function(@) { 'a' -> names(size); 1 }",
        "h <- function(@) { names(size) <<- 'a'; @ }",
        "h <- function(@) { size$a[1] <<- 'a'; @ }",
        "h <- function(@) { 'a' ->> size[1]; @ }",
        "h <- function(@) { size |> names() <<- 'a'; @ }",
        "h <- function(@) { size |> _[1] <<- 1; @ }",
        "h <- function(@) { size |> f(y = _) <<- 1; @ }",
        "h <- function(@) { `<<-`(size[1], 1); @ }",
        "h <- function(@) { '<<-'(size[1], 1); @ }",
        "h <- function(@) { base::`<<-`(names(size), 'a'); @ }",
        "h <- function(@) { `<-`(size[1], 1); 1 }",
        // Oak records no definition for `` `<-`(size, 8) ``, so it misses
        // the capture of `@`. The rename makes `h(5)` return 8 instead of 5.
        "h <- function(@) { `<-`(size, 8); @ }",
        "h <- function(~@) { x[^size] <- 1 }",
        "h <- function(~@) { x[^size] <<- 1 }",
        "h <- function(~@) { size[^size] <- 1 }",
        "h <- function(~@) { names(x) <<- ^size }",
        "h <- function(~@) { x[f({ y <- ^size })] <<- 1 }",
        "h <- function(~@) { size[^size] <<- 1 }",
        "h <- function(~@) { x |> _[^size] <<- 1 }",
        "h <- function(~@) { x |> f(^size) <<- 1 }",
        "h <- function(~@) { `<<-`(x[^size], 1) }",
        "h <- function(~@) { `<<-`(x, ^size) }",
        // Calling `` `names<-`() `` directly reads `size` without rebinding it.
        "h <- function(~@) { `names<-`(^size, 'a') }",
    ] {
        let (actual, expected) = script_answers(template);
        assert_eq!((template, actual), (template, expected));
    }
}

/// The check skips `x` in `x %<>% f()` but counts `nm` in `assign(nm, v)`.
/// Both reads can share a range with a write, but `nm` supplies the name
/// of the variable to write.
#[test]
fn test_the_left_side_of_a_binding_operator_is_not_an_ordinary_read() {
    for template in [
        "h <- function(@) { size %<>% f(); 1 }",
        "h <- function(~@) { x %<>% f(^size) }",
        // Oak records no write of `size` for `size[1] %<>% f()`, so the read
        // is an ordinary one.
        "h <- function(~@) { ^size[1] %<>% f(); 1 }",
        "h <- function(~@) { x[^size] %<>% f() }",
        "h <- function(~@) ^size %in% 1",
        "h <- function() { @ <- 'old'; ~size <- 'size'; assign(^@, 1) }",
        "h <- function() { @ <- 'old'; ~size <- 'size'; delayedAssign(^@, 1) }",
        "h <- function() { size <- 'old'; ~@ <- 'size'; assign(^size, 1) }",
    ] {
        let program = render(&format!("library(magrittr)\n{template}"), "width", "size");
        let (mut db, file) = script(&program.source);
        install_packages(&mut db, &["magrittr"]);
        let actual = check_program(&db, file, &program, "width", "size");
        let expected = marked(&program, "width", "size");
        assert_eq!((template, actual), (template, Ok(expected)));
    }
}

/// When lookup in a default reaches the function that declares it, Oak
/// checks every definition of `size` in that scope after the rename.
#[test]
fn test_a_read_in_a_default_considers_every_write_of_its_function() {
    let mut mismatches = Vec::new();
    for template in [
        "h <- function(~@, n = ^size) n",
        "h <- function(@, n = size) { size <- 3; n }",
        "h <- function(@, n = size) { if (p()) size <- 3; n }",
        "h <- function(@, n = size) { assign('size', 3); n }",
        "h <- function(@, n = size) { for (size in 1:3) NULL; n }",
        "h <- function(@, n = size) { g <- function() size <<- 3; g(); n }",
        "h <- function(@) { f <- function(a = size, size = 8) a; f() }",
        // The assignment to `@` would capture the read of `size`, but
        // the assignment to `size` wouldn't.
        "h <- function(@, n = size) { @ <- 3; size <- 4; n }",
        // The index keeps a write that never runs.
        "h <- function(@, n = size) { return(n); size <- 3 }",
        // A local `size` in a separate function doesn't affect the default.
        "h <- function(~@, n = ^size) { f <- function() { size <- 3; size }; n }",
        "h <- function(~@, n = ^size) { f <- function(size) size; n }",
        "f <- function() { size <- 3; size }; h <- function(~@, n = ^size) n",
        "h <- function(~@) { f <- function(n = ^size) n; f() }",
        // `local()` runs when R evaluates the default.
        "h <- function(~@, n = local(^size)) n",
        "h <- function(@, n = local(size)) { size <- 3; n }",
        // The binding in `local()` or the inner function hides the
        // assignment in the outer function.
        "h <- function(@, n = local({ ~size <- 2; ^@ })) { size <- 3; n }",
        "h <- function(@, n = function(~size) ^@) { size <- 3; n(2) }",
        // A closure in a default can run after any write in the body.
        "h <- function(~@, n = function() ^size) n()",
        "h <- function(~@, n = function() ^size) { ~@ <- 3; n() }",
        "h <- function(@, n = function() size) { size <- 3; n() }",
        // The body never forces `a`, so its assignment doesn't hide the
        // parameter from the closure.
        "h <- function(size, a = { @ <- 1 }, n = function() size) n()",
        "h <- function(size, a = { @ <- 1 }, n = function(m = size) m) n()",
        // For a read in the body, only the writes that reach it count.
        "h <- function(size, n = 1) { ~@ <- 2; ^size }",
    ] {
        let (actual, expected) = script_answers(template);
        if actual != expected {
            mismatches.push((template, actual, expected));
        }
    }
    // Both writes originally named `@`. The index resolves the default
    // only to the write marked `~`, but the capture check counts both,
    // even when one follows `return()`.
    for template in [
        "h <- function(~@, n = ^size) { @ <- 3; n }",
        "h <- function(~@, n = ^size) { if (p()) @ <- 3; n }",
        "h <- function(~@, n = ^size) { return(n); @ <- 3 }",
        "h <- function(@, a = { ~@ <- 1 }, n = ^size) n",
    ] {
        let (actual, expected) = script_answers(template);
        let expected = expected.map(|(read, name, write, _)| (read, name, write, true));
        if actual != expected {
            mismatches.push((template, actual, expected));
        }
    }
    assert_eq!(mismatches, Vec::new());
}

/// The `rlang` operator `%<~%` binds `size` without reading its value.
/// Oak treats even `if (TRUE) library(rlang)` as a conditional attach,
/// so it counts `size` as a read and refuses the rename.
#[test]
fn test_a_binding_operator_from_a_conditional_attach_is_needlessly_refused() {
    let function = "h <- function(width) { size %<~% 4; 1 }";
    for (attach, is_refused) in [
        ("library(rlang)", false),
        ("if (TRUE) library(rlang)", true),
    ] {
        let source = format!("{attach}\n{function}");
        let (mut db, file) = script(&source);
        install_packages(&mut db, &["rlang"]);
        let write = source.find("width").unwrap();
        let read = source.find("size").unwrap();
        let actual = check(&db, file, "width", "size", &[(write..write + 5, "size")]);
        let expected = is_refused.then(|| (read, "size".to_string(), write, false));
        assert_eq!((attach, actual), (attach, Ok(expected)));
    }
}

/// `with()` can find any name in its data, even if the block writes nothing.
#[test]
fn test_an_unidentified_environment_gives_no_evidence() {
    for template in [
        "h <- function(@, d) with(d, size)",
        "h <- function(@, d) with(d, (function() size)())",
        "h <- function(@, d) { size <- 8; with(d, @) }",
        "h <- function(@, d, p) with(d, { if (p) size <- 8; @ })",
        // The block's own write settles the read before the data matters.
        "h <- function(@, d) with(d, { ~size <- 8; ^@ })",
    ] {
        let (actual, expected) = script_answers(template);
        assert_eq!((template, actual), (template, expected));
    }
}

/// The check skips bare call heads such as `size()` and arguments with a
/// second lookup such as `size` in `lapply(1, size)`. The `size` in `(size)()`
/// is an ordinary value read.
#[test]
fn test_only_ordinary_value_reads_give_evidence() {
    for template in [
        "h <- function(@) lapply(1, size)",
        "h <- function(@) size()",
        "h <- function(@) x$size",
        "h <- function(@) size::size",
        "h <- function(@) f(size = 1)",
        "h <- function(@) quote(size)",
        "h <- function(~@) (^size)()",
    ] {
        let (actual, expected) = script_answers(template);
        assert_eq!((template, actual), (template, expected));
    }
}

/// Both `..1` and `` `..+1` `` read the first element of `...`, even if
/// the function assigns to a variable of the same name.
#[test]
fn test_a_read_of_a_dots_element_gives_no_evidence() {
    for name in ["`..1`", "`..+1`"] {
        for (template, old, new) in [
            ("h <- function(...) { @ <- 1; size }", "width", name),
            ("h <- function(...) { @ <- 1; size <- 2; @ }", "width", name),
            ("h <- function(...) { @ <- 1; size <- 2; @ }", name, "size"),
        ] {
            let program = render(template, old, new);
            let (db, file) = script(&program.source);
            let actual = check_program(&db, file, &program, old, new);
            assert_eq!((template, name, actual), (template, name, Ok(None)));
        }
    }
}

/// An eager read doesn't see a sibling that loads later, but the sibling still
/// shares the environment.
#[test]
fn test_the_top_level_counts_only_in_a_file_alone_in_its_environments() {
    let program = render("@ <- 5\n~size <- 8\n^@\n", "width", "size");
    let expected = marked(&program, "width", "size");
    let source = program.source.as_str();

    let mut db = TestDb::new();
    let files = package_files(&mut db, &[("ws/pkg/R/a.R", source)]);
    let alone = check_program(&db, files[0], &program, "width", "size");
    assert_eq!(alone, Ok(expected.clone()));

    for siblings in [[("ws/pkg/R/a.R", source), ("ws/pkg/R/b.R", "")], [
        ("ws/pkg/R/c.R", source),
        ("ws/pkg/R/b.R", ""),
    ]] {
        let mut db = TestDb::new();
        let files = package_files(&mut db, &siblings);
        let shared = check_program(&db, files[0], &program, "width", "size");
        assert_eq!(shared, Ok(None));
    }

    for main in ["source('test.R')", "f <- function() source('test.R')"] {
        let mut db = TestDb::new();
        let files = workspace_scripts(&mut db, &[("test.R", source), ("main.R", main)]);
        let sourced = check_program(&db, files[0], &program, "width", "size");
        assert_eq!((main, sourced), (main, Ok(None)));
    }
    let (db, file) = script(source);
    assert_eq!(
        check_program(&db, file, &program, "width", "size"),
        Ok(expected)
    );
}

/// `[old|new]` gives the exact text to replace and its replacement,
/// including quotes and spaces.
#[test]
fn test_edits_keep_the_way_a_site_is_written() {
    for (old, template) in [
        // The edit of a string keeps its quotes.
        (
            "width",
            "h <- function() { ['width'|'size'] <- 5; ~\"size\" <- 8; ^[width|size] }",
        ),
        (
            "width",
            "h <- function() { size <- 5; ~['width'|'size'] <- 8; ^size }",
        ),
        // Spaces keep the new name apart from the keywords around it.
        (
            "w",
            "h <- function([w|size]) { ~size <- 8; if (p)^[`w`| size ]else[`w`| size] }",
        ),
        // The inner function ends at the new name, before the added space.
        (
            "w",
            "h <- function([w|size]) if (p) function(~size)^[`w`|size ]else 1",
        ),
        (
            "w",
            "h <- function(size) { if (p) function(~[w|size])^size else[`w`| size]; size }",
        ),
        // An abbreviated argument name isn't a site of the old name.
        (
            "width",
            "size <- 10\nh([wid|size] = 5)\nh <- function(~[width|size]) ^size",
        ),
    ] {
        let mut source = String::new();
        let mut edits = Vec::new();
        let (mut read, mut write) = (None, None);
        for (index, part) in template.split(['[', ']']).enumerate() {
            let is_edit = index % 2 == 1;
            let (text, replacement) = match part.split_once('|') {
                Some((text, replacement)) if is_edit => (text, Some(replacement)),
                _ => (part, None),
            };
            let start = source.len();
            for character in text.chars() {
                match character {
                    '^' => read = Some(source.len()),
                    '~' => write = Some(source.len()),
                    _ => source.push(character),
                }
            }
            if let Some(replacement) = replacement {
                edits.push((start..source.len(), replacement));
            }
        }
        let (read, write) = (read.unwrap(), write.unwrap());
        let is_edited = edits.iter().any(|(range, _)| range.start == read);
        let name = if is_edited { old } else { "size" };
        let (db, file) = script(&source);
        assert_eq!(
            (template, check(&db, file, old, "size", &edits)),
            (template, Ok(Some((read, name.to_string(), write, false))))
        );
    }
}

#[test]
fn test_a_proposal_with_parse_errors_gives_no_evidence() {
    let source = "h <- function(width) size";
    let (db, file) = script(source);
    assert_eq!(check(&db, file, "width", "size", &[(14..19, "size")]), {
        Ok(Some((21, String::from("size"), 14, false)))
    });
    assert_eq!(
        check(&db, file, "width", "size", &[(14..19, "size) (")]),
        Ok(None)
    );

    let program = render("h <- function(@) size\nx <- (", "width", "size");
    let (db, file) = script(&program.source);
    assert_eq!(
        check_program(&db, file, &program, "width", "size"),
        Ok(None)
    );
}

/// Edits that do more than rename, so that a write in the proposed text has no
/// counterpart of the same kind.
#[test]
fn test_a_write_without_a_counterpart_gives_no_evidence() {
    for (source, needle, text) in [
        ("h <- function(width) { size <<- 8; width }", "<<-", "<-"),
        ("size; h <- function(width) { 1; width }", "1", "size <- 8"),
    ] {
        let start = source.find(needle).unwrap();
        let (db, file) = script(source);
        let parameter = source.find("width").unwrap();
        let read = source.rfind("width").unwrap();
        let edits = [
            (parameter..parameter + 5, "size"),
            (start..start + needle.len(), text),
            (read..read + 5, "size"),
        ];
        assert_eq!(
            (source, check(&db, file, "width", "size", &edits)),
            (source, Ok(None))
        );
    }
}

#[test]
fn test_the_filter_skips_only_files_without_the_new_name() {
    // A name that is only read or only written is in the tables.
    for template in [
        "h <- function(~@) ^size",
        "h <- function(@) { ~size <- 8; ^@ }",
    ] {
        let (actual, expected) = script_answers(template);
        assert_eq!(actual, expected);
    }

    // The longer name pushes the helper over the byte limit. Only the
    // unfiltered check indexes the proposal and encounters that limit.
    let program = render(&oversized("@"), "w", "size");
    let (db, file) = script(&program.source);
    let edits: Vec<_> = program
        .edits
        .iter()
        .map(|range| ProposedEdit {
            range: byte_range(range.clone()),
            text: "size",
        })
        .collect();
    assert_eq!(
        file.value_capture_after_edits(&db, "w", "size", &edits),
        Ok(None)
    );
    let unfiltered = file.unfiltered_value_capture(&db, "w", "size", &edits);
    assert!(matches!(unfiltered, Err(CaptureCheckError::Denied { .. })));
}

/// Pad the helper body to the byte limit with `@` standing for a
/// one-byte name.
fn oversized(statements: &str) -> String {
    let body = padded_body(ALLOWANCE, &format!("{statements}; source('a.R')"));
    format!("@ <- 1\nf <- function() {body}\nf()\n")
}

/// The rename makes the body of `f()` exceed the byte limit. Oak reports
/// that limit rather than the capture in `g()`.
#[test]
fn test_a_denial_in_the_proposal_is_an_error_at_the_original_call() {
    let template = format!("{}g <- function(@) size\n", oversized("@"));
    let program = render(&template, "w", "size");
    let (db, file) = script(&program.source);
    assert_eq!(file.semantic_index(&db).resource_denial(), None);
    let call = program.source.rfind("f()").unwrap();
    assert_eq!(
        check_program(&db, file, &program, "w", "size"),
        Err(CaptureCheckError::Denied {
            call: Some(byte_range(call..call + 3))
        })
    );
}

/// After the rename, `source(size)` would load `test.R` instead of `a.R`.
/// Oak skips this reload of the file that contains the call.
#[test]
fn test_a_reload_in_the_proposal_is_an_error_at_the_original_call() {
    let program = render(
        "f <- function() { size <- 'a.R'; @ <- 'test.R'; @; source(size) }",
        "width",
        "size",
    );
    let (db, file) = script(&program.source);
    assert_eq!(file.semantic_index(&db).deferred_self_reload(), None);
    let call = program.source.find("source(size)").unwrap();
    assert_eq!(
        check_program(&db, file, &program, "width", "size"),
        Err(CaptureCheckError::SkippedReload {
            call: Some(byte_range(call..call + "source(size)".len()))
        })
    );
}

/// A call that the edits themselves write has no original position.
#[test]
fn test_an_error_without_an_original_call_has_no_position() {
    let source = "f <- function() { size <- 'a.R'; width }";
    let (db, file) = script(source);
    assert_eq!(
        check(&db, file, "width", "size", &[(
            33..38,
            "{ 1; source('test.R'); 2 }"
        )]),
        Err(CaptureCheckError::SkippedReload { call: None })
    );
}

#[test]
fn test_cancellation_unwinds() {
    let program = render("h <- function(@) size", "width", "size");
    let (db, file) = script(&program.source);
    file.semantic_index(&db);
    db.cancellation_token().cancel();
    let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| {
        check_program(&db, file, &program, "width", "size")
    }));
    assert!(matches!(outcome, Err(salsa::Cancelled::Local)));
}

/// Cancellation must unwind before the check returns a capture, no capture
/// or an error, even if no further query runs.
#[test]
fn test_cancellation_between_queries_unwinds() {
    let capture = "h <- function(@) size\n";
    let denied = oversized("@") + capture;
    let reload = "size\nf <- function() { size <- 'a.R'; @ <- 'test.R'; @; source(size) }";
    let malformed = format!("{capture}x <- (");
    for (template, old, checkpoint) in [
        (malformed.as_str(), "width", 0),
        (capture, "width", 0),
        (denied.as_str(), "w", 1),
        (reload, "width", 1),
        (capture, "width", 1),
        (capture, "width", 2),
        ("h <- function(@) @; size", "width", 2),
    ] {
        let program = render(template, old, "size");
        let (db, file) = script(&program.source);
        let edits: Vec<_> = program
            .edits
            .iter()
            .map(|range| ProposedEdit {
                range: byte_range(range.clone()),
                text: "size",
            })
            .collect();
        CANCEL_AT_CHECKPOINT.set(Some(checkpoint));
        // `check()` would run a second check, which could notice a cancellation
        // that the first one missed.
        let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| {
            file.value_capture_after_edits(&db, old, "size", &edits)
        }));
        let is_cancelled = matches!(outcome, Err(salsa::Cancelled::Local));
        assert_eq!(
            (template, checkpoint, is_cancelled),
            (template, checkpoint, true)
        );
    }
}
