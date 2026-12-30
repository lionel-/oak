//! Renames after which a value read would refer to a different variable.

use std::panic::AssertUnwindSafe;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::RName;
use oak_db::testing::value_capture::render;
use oak_db::testing::value_capture::Answer;
use oak_db::testing::value_capture::Place;
use oak_db::testing::value_capture::Program;
use oak_db::testing::value_capture::RenderedProgram;
use oak_db::testing::value_capture::PROGRAMS;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::prepare_rename;
use oak_ide::rename;
use salsa::Database;

use crate::support::add_workspace_package;
use crate::support::edit_pairs;
use crate::support::edited_text;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

/// The names as written, the text before the program and the line ending.
type Spelling = (&'static str, &'static str, &'static str, &'static str);

const SPELLINGS: [Spelling; 4] = [
    ("width", "size", "", "\n"),
    ("w", "much_longer", "# \u{e9}\u{1F600}\n", "\r\n"),
    ("much_longer", "z", "# \u{4e2d}\n", "\n"),
    ("`my width`", "`my size`", "", "\r\n"),
];

#[test]
fn test_rename_refuses_the_captures_in_the_shared_programs() {
    let is_captured = |answer| matches!(answer, Answer::Captured);
    for spelling in SPELLINGS {
        assert_eq!(check_programs(is_captured, spelling), (33, vec![]));
    }
}

#[test]
fn test_rename_returns_the_edits_of_the_safe_shared_programs() {
    let is_safe = |answer| matches!(answer, Answer::Safe);
    for spelling in SPELLINGS {
        assert_eq!(check_programs(is_safe, spelling), (14, vec![]));
    }
}

/// These renames change the program's result, but Oak returns the edits.
/// Each [`Answer::KnownLimit`] explains which conflict the check misses.
#[test]
fn test_rename_misses_the_known_limits_in_the_shared_programs() {
    let is_limit = |answer| matches!(answer, Answer::KnownLimit(_));
    for spelling in SPELLINGS {
        assert_eq!(check_programs(is_limit, spelling), (7, vec![]));
    }
}

/// These renames leave the program's result alone, but Oak refuses them. Each
/// [`Answer::NeedlessRefusal`] explains why.
#[test]
fn test_rename_refuses_the_needless_refusals_in_the_shared_programs() {
    let is_needless = |answer| matches!(answer, Answer::NeedlessRefusal(_));
    for spelling in SPELLINGS {
        assert_eq!(check_programs(is_needless, spelling), (4, vec![]));
    }
}

/// Try the rename from every edited variable in each selected program.
/// Return the number of programs and any mismatches.
fn check_programs(
    selected: impl Fn(Answer) -> bool,
    (old, new, prefix, newline): Spelling,
) -> (usize, Vec<String>) {
    let mut mismatches = Vec::new();
    let mut count = 0;
    for row in PROGRAMS.iter().filter(|row| selected(row.answer)) {
        count += 1;
        let template = format!("{prefix}{}", row.template).replace('\n', newline);
        let program = render(&template, old, new);
        let mut db = OakDatabase::new();
        let (file, path) = place(&mut db, row.place, &program.source);
        let expected = expected(row, &program, path, old, new);

        for edit in &program.edits {
            let start = TextSize::from(edit.start as u32);
            // A caller's argument name changes with the parameter but isn't a
            // variable, so it can't start a rename.
            if program.source[edit.end..].starts_with(" = ") {
                assert_eq!(prepare_rename(&db, file, start).unwrap(), None);
                continue;
            }
            let actual = renamed(&db, &[file], file, start, new).map(|texts| texts.concat());
            if actual != expected {
                let label = row.label;
                mismatches.push(format!("{label}: {actual:?}, expected {expected:?}"));
            }
        }
    }
    (count, mismatches)
}

fn place(db: &mut OakDatabase, place: Place, source: &str) -> (File, &'static str) {
    if place == Place::Package {
        let files = add_workspace_package(db, "pkg", "", &[
            ("test.R", source),
            ("zzz.R", "other <- 1\n"),
        ]);
        return (files[0], "R/test.R");
    }
    let file = upsert(db, "test.R", source);
    let mut scripts = vec![file];
    if place == Place::Sourced {
        scripts.push(upsert(db, "main.R", "source(\"test.R\")\n"));
    }
    place_in_workspace_scripts(db, scripts);
    (file, "test.R")
}

/// The edited text, or the message that the marks of `program` describe.
fn expected(
    row: &Program,
    program: &RenderedProgram,
    path: &str,
    old: &str,
    new: &str,
) -> Result<String, String> {
    if matches!(row.answer, Answer::Safe | Answer::KnownLimit(_)) {
        return Ok(program.edited.clone());
    }
    let read = program.reads[0];
    let is_edited = program.edits.iter().any(|edit| edit.start == read);
    let [old, new] = [old, new].map(|name| RName::parse(name).unwrap());
    let (old, new) = (old.semantic(), new.semantic());
    let name = if is_edited { old } else { new };
    let read = location(path, &program.source, read);
    let write = location(path, &program.source, program.writes[0]);
    let supplier = if program.writes.len() > 1 {
        format!("a different variable, with possible definitions including the one at {write}")
    } else if is_edited {
        format!("`{new}` at {write}")
    } else {
        format!("the renamed variable at {write}")
    };
    Err(format!(
        "Can't rename `{old}` to `{new}`: `{name}` at {read} would refer to {supplier}."
    ))
}

fn location(path: &str, source: &str, offset: usize) -> String {
    let before = &source[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line = before.matches('\n').count() + 1;
    let column = before[line_start..].encode_utf16().count() + 1;
    format!("{path}:{line}:{column}")
}

/// The text of `files` after the rename, which must not edit any other file.
fn renamed(
    db: &OakDatabase,
    files: &[File],
    file: File,
    start: TextSize,
    new_name: &str,
) -> Result<Vec<String>, String> {
    let edits = rename(db, file, start, new_name).map_err(|err| err.to_string())?;
    assert!(edits.iter().all(|edit| files.contains(&edit.file)));
    let texts = files.iter().map(|&file| edited_text(db, file, &edits));
    Ok(texts.collect())
}

/// Rename from the first `needle` in `source`.
fn script_rename(source: &str, needle: &str, new_name: &str) -> Result<String, String> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    place_in_workspace_scripts(&mut db, vec![file]);
    let Some(start) = source.find(needle) else {
        panic!("no `{needle}` in `{source}`");
    };
    let start = TextSize::from(start as u32);
    renamed(&db, &[file], file, start, new_name).map(|texts| texts.concat())
}

/// R evaluates the sequence before it assigns the loop variable. A loop over
/// an empty sequence still sets the variable to `NULL`.
#[test]
fn test_rename_beside_a_loop_variable() {
    assert_eq!(
        script_rename(
            "h <- function(width) {\n  for (size in width) print(size)\n}\n",
            "width",
            "size"
        ),
        Ok("h <- function(size) {\n  for (size in size) print(size)\n}\n".to_string())
    );
    assert_eq!(
        script_rename(
            "h <- function(width) {\n  for (size in integer()) NULL\n  width\n}\n",
            "width",
            "size"
        ),
        Err("Can't rename `width` to `size`: `width` at test.R:3:3 would refer to `size` at test.R:2:8.".to_string())
    );
}

#[test]
fn test_rename_reports_original_locations_for_any_spelling() {
    for (source, old, new_name, expected) in [
        // Each emoji has two UTF-16 units and four bytes.
        (
            "'\u{1F600}\u{1F600}'; h <- function(width) width + size\n",
            "width",
            "size",
            "Can't rename `width` to `size`: `size` at test.R:1:38 would refer to the renamed variable at test.R:1:23.",
        ),
        (
            "size <- 1\r\nh <- function(width) {\r\n  size\r\n}\r\n",
            "width",
            "size",
            "Can't rename `width` to `size`: `size` at test.R:3:3 would refer to the renamed variable at test.R:2:15.",
        ),
        (
            "h <- function(width) {\n  width; `my size`\n}\n",
            "width",
            "my size",
            "Can't rename `width` to `my size`: `my size` at test.R:2:10 would refer to the renamed variable at test.R:1:15.",
        ),
        // Both writes are strings, which keep their quotes.
        (
            "h <- function() {\n  'width' <- 5; \"size\" <- 8\n  width\n}\n",
            "width\n",
            "size",
            "Can't rename `width` to `size`: `width` at test.R:3:3 would refer to `size` at test.R:2:17.",
        ),
        // The edits add spaces between the new name and the keywords.
        (
            "h <- function(w) {\n  if (p)`w`else`w`; size\n}\n",
            "w)",
            "size",
            "Can't rename `w` to `size`: `size` at test.R:2:21 would refer to the renamed variable at test.R:1:15.",
        ),
        // The edit of `wid` makes the text before the read longer.
        (
            "g <- function() h(wid = 5); h <- function(width) size\n",
            "width",
            "size",
            "Can't rename `width` to `size`: `size` at test.R:1:50 would refer to the renamed variable at test.R:1:43.",
        ),
        (
            "h <- function(width, p) {\n  if (p) size <- 1 else size <- 2\n  width\n}\n",
            "width",
            "size",
            "Can't rename `width` to `size`: `width` at test.R:3:3 would refer to a different variable, with possible definitions including the one at test.R:2:10.",
        ),
    ] {
        assert_eq!(
            (source, script_rename(source, old, new_name)),
            (source, Err(expected.to_string()))
        );
    }
}

#[test]
fn test_rename_keeps_every_spelling_of_a_safe_program() {
    for (source, old, new_name, expected) in [
        (
            "h <- function() {\n  'width' <- 5; print(width); \"size\" <- 8\n  size\n}\n",
            "width)",
            "size",
            "h <- function() {\n  'size' <- 5; print(size); \"size\" <- 8\n  size\n}\n",
        ),
        (
            "h <- function(w) {\n  if (p)`w`else`w`; size <- 1; size\n}\n",
            "w)",
            "size",
            "h <- function(size) {\n  if (p)size else size; size <- 1; size\n}\n",
        ),
        (
            "g <- function(size) h(wid = size); h <- function(width) width\n",
            "width",
            "size",
            "g <- function(size) h(size = size); h <- function(size) size\n",
        ),
        (
            "h <- function(width) {\r\n  `my size` <- width; `my size`\r\n}\r\n",
            "width",
            "my size",
            "h <- function(`my size`) {\r\n  `my size` <- `my size`; `my size`\r\n}\r\n",
        ),
    ] {
        assert_eq!(
            (source, script_rename(source, old, new_name)),
            (source, Ok(expected.to_string()))
        );
    }
}

/// Oak checks the cursor's file first. The conflict in `b.R` must block
/// edits to both files whichever one contains the cursor.
#[test]
fn test_rename_returns_nothing_if_any_file_has_a_capture() {
    for (b, expected) in [
        (
            "f <- function(size) width + size\n",
            Err("Can't rename `width` to `size`: `width` at R/b.R:1:21 would refer to `size` at R/b.R:1:15.".to_string()),
        ),
        (
            "f <- function(size) size\ng <- function() width\n",
            Ok(vec![
                "size <- 5\n".to_string(),
                "f <- function(size) size\ng <- function() size\n".to_string(),
            ]),
        ),
    ] {
        let mut db = OakDatabase::new();
        let a = "width <- 5\n";
        let files = add_workspace_package(&mut db, "pkg", "", &[("a.R", a), ("b.R", b)]);
        for (file, source) in [(files[0], a), (files[1], b)] {
            let start = TextSize::from(source.find("width").unwrap() as u32);
            assert_eq!(renamed(&db, &files, file, start, "size"), expected);
        }
    }
}

/// Maximum total bytes of trimmed helper bodies for one outer call,
/// including nested calls.
const HELPER_LIMIT: usize = 32 * 1024;

/// The body of `f()` leaves one byte for the body of `h()`. Together they
/// reach the byte limit. A longer argument name in `h(w = 1)` exceeds it.
fn script_at_the_limit() -> String {
    let open = "{ h(w = 1); source('other.R')\n#";
    let close = "\n}";
    let padding = "x".repeat(HELPER_LIMIT - 1 - open.len() - close.len());
    format!("size <- 1\nf <- function() {open}{padding}{close}\nf()\n")
}

/// Oak skips the capture check in a file where only an argument name changes.
/// If the same file also contains the parameter, the check finds that the
/// renamed helper exceeds the byte limit.
#[test]
fn test_rename_checks_only_files_where_a_variable_changes() {
    let definition = "h <- function(w) w\n";
    let caller = script_at_the_limit();
    let mut db = OakDatabase::new();
    let helpers = upsert(&mut db, "helpers.R", definition);
    let script = format!("source('helpers.R')\n{caller}");
    let script = upsert(&mut db, "script.R", &script);
    place_in_workspace_scripts(&mut db, vec![helpers, script]);
    let edits = rename(&db, helpers, TextSize::from(14), "size").unwrap();
    let tag = script.source_text(&db).find("w = 1").unwrap() as u32;
    assert_eq!(edit_pairs(&edits), vec![
        (
            helpers,
            TextRange::at(TextSize::from(14), TextSize::from(1))
        ),
        (
            helpers,
            TextRange::at(TextSize::from(17), TextSize::from(1))
        ),
        (
            script,
            TextRange::at(TextSize::from(tag), TextSize::from(1))
        ),
    ]);

    assert_eq!(
        script_rename(&format!("{definition}{caller}"), "w)", "size"),
        Err("Can't rename `w` to `size`: Oak couldn't check the renamed code because it reached a helper evaluation limit at test.R:6:1.".to_string())
    );
}

/// After the rename, `source(size)` in `f()` would reload the file that
/// defines `f()`.
#[test]
fn test_rename_refuses_if_the_renamed_code_has_a_skipped_reload() {
    assert_eq!(
        script_rename(
            "f <- function() {\n  size <- 'a.R'\n  width <- 'test.R'\n  width; source(size)\n}\n",
            "width",
            "size"
        ),
        Err("Can't rename `width` to `size`: Oak couldn't check the renamed code because it skipped a reload at test.R:4:10.".to_string())
    );
}

/// Both endings leave the capture in place. With the first, another check
/// refuses the rename before Oak checks for capture.
#[test]
fn test_other_refusals_come_before_a_capture() {
    for (program, [refused, accepted], [other, capture]) in [
        (
            "h <- function(width, ...) width + size\n",
            ["h(size = 2)\n", "h(1)\n"],
            [
                "Can't rename `width` to `size`: `size =` at test.R:2:3 would supply the renamed parameter instead of `...`.",
                "Can't rename `width` to `size`: `size` at test.R:1:35 would refer to the renamed variable at test.R:1:15.",
            ],
        ),
        (
            "h <- function(p) { width <- 5; size; ",
            ["if (p) assign(r\"(width)\", 6); width }\n", "width }\n"],
            [
                "Can't rename: the symbol at test.R:1:52 is written as a raw string (`r\"(width)\"`).",
                "Can't rename `width` to `size`: `size` at test.R:1:32 would refer to the renamed variable at test.R:1:20.",
            ],
        ),
        (
            "width <- 5\nsize <- 8\nwidth\nf <- function() quote(width)\n",
            ["f()\nquote <- identity\nf()\n", "quote <- identity\nf()\n"],
            [
                "Can't rename: `width` at test.R:4:23 may be captured as code rather than evaluated, so renaming it would change the captured expression.",
                "Can't rename `width` to `size`: `width` at test.R:3:1 would refer to `size` at test.R:2:1.",
            ],
        ),
    ] {
        for (end, expected) in [(refused, other), (accepted, capture)] {
            assert_eq!(
                (end, script_rename(&format!("{program}{end}"), "width", "size")),
                (end, Err(expected.to_string()))
            );
        }
    }
}

/// The capture is in the first file and the uneditable site in the second.
#[test]
fn test_an_uneditable_site_in_a_later_file_comes_before_a_capture() {
    for (b, expected) in [
        (
            "if (p) assign(r\"(width)\", 6)\n",
            "Can't rename: the symbol at R/b.R:1:15 is written as a raw string (`r\"(width)\"`).",
        ),
        (
            "if (p) assign(\"width\", 6)\n",
            "Can't rename `width` to `size`: `width` at R/a.R:2:21 would refer to `size` at R/a.R:2:15.",
        ),
    ] {
        let mut db = OakDatabase::new();
        let files = add_workspace_package(&mut db, "pkg", "", &[
            ("a.R", "width <- 5\nh <- function(size) width\n"),
            ("b.R", b),
        ]);
        assert_eq!(
            (b, renamed(&db, &files, files[0], TextSize::from(0), "size")),
            (b, Err(expected.to_string()))
        );
    }
}

#[test]
fn test_cancellation_gives_no_answer() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "h <- function(width) size\n");
    db.cancellation_token().cancel();
    let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| {
        rename(&db, file, TextSize::from(14), "size")
    }));
    assert!(matches!(outcome, Err(salsa::Cancelled::Local)));
}
