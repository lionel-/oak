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

/// Starting the rename at any edited variable must give the same result.
/// Oak refuses the rename for [`Answer::Captured`] and
/// [`Answer::NeedlessRefusal`]. It returns the edits for [`Answer::Safe`]
/// and [`Answer::KnownLimit`], even though the latter change the result.
#[test]
fn test_rename_from_every_variable_of_the_shared_programs() {
    let mismatches: Vec<_> = SPELLINGS
        .into_iter()
        .flat_map(|spelling| {
            PROGRAMS
                .iter()
                .flat_map(move |row| mismatches(row, spelling))
        })
        .collect();
    assert_eq!(mismatches, Vec::<String>::new());
}

fn mismatches(row: &Program, (old, new, prefix, newline): Spelling) -> Vec<String> {
    let mut mismatches = Vec::new();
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
    mismatches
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

/// When checking the edits to `a.R`, Oak sees the original text of the
/// files it sources. Starting the rename at any occurrence of `width`
/// in any of the files must give the same edits or the same refusal.
#[test]
fn test_rename_of_a_variable_that_a_sourced_file_defines() {
    let refused = |read: &str, write: &str| {
        Err(format!(
            "Can't rename `width` to `size`: `width` at a.R:{read} would refer to `size` at a.R:{write}."
        ))
    };
    let edits = |a: &str| Ok(a.replace("width", "size"));
    let assign = "width <- 5\n";
    for (a, sourced, expected) in [
        // After the rename, `b.R` overwrites `size` with 5, so the read
        // still gives 5.
        ("size <- 1\nsource('b.R')\nwidth\n", [assign, ""], None),
        (
            "size <- 1\nf <- function() width\nsource('b.R')\nf()\n",
            [assign, ""],
            None,
        ),
        (
            "size <- 1\nsource('c.R')\nwidth\n",
            [assign, "source('b.R')\n"],
            None,
        ),
        (
            "f <- function() {\n  size <- 1\n  source('b.R', local = TRUE)\n  width\n}\n",
            [assign, ""],
            None,
        ),
        // Oak misses the capture when `size <- 1` runs after `source()`.
        // The read changes from 5 to 1.
        ("source('b.R')\nsize <- 1\nwidth\n", [assign, ""], None),
        (
            "f <- function() {\n  source('b.R', local = TRUE)\n  size <- 1\n  width\n}\n",
            [assign, ""],
            None,
        ),
        // After the rename, the read finds the parameter instead of the
        // variable from `b.R`.
        (
            "source('b.R')\nf <- function(size) width\nf(9)\n",
            [assign, ""],
            Some(("2:21", "2:15")),
        ),
        // An inconclusive read doesn't hide a conflict at a later one.
        (
            "size <- 1\nsource('b.R')\nwidth\nf <- function(size) width\nf(9)\n",
            [assign, ""],
            Some(("4:21", "4:15")),
        ),
        // Sourcing `other` doesn't prevent Oak from detecting a capture
        // of the parameter `width`.
        (
            "source('b.R')\nf <- function(width) { size <- 1; width + other }\nf(9)\n",
            ["other <- 5\n", ""],
            Some(("2:35", "2:24")),
        ),
        // The function spans the whole file, but the top-level `width` from
        // `b.R` is still outside it.
        (
            "function(size) {source('b.R'); width}",
            [assign, ""],
            Some(("1:32", "1:10")),
        ),
        (
            "function(size) {source('b.R'); width}\n",
            [assign, ""],
            Some(("1:32", "1:10")),
        ),
        (
            "function(size) {source('b.R'); width};",
            [assign, ""],
            Some(("1:32", "1:10")),
        ),
        (
            "function(size) {source('b.R', local = TRUE); width}",
            [assign, ""],
            None,
        ),
        // The block of `local()` spans the same text as the function.
        (
            "local(function(size) {source('b.R'); width})",
            [assign, ""],
            Some(("1:38", "1:16")),
        ),
    ] {
        let mut db = OakDatabase::new();
        let sources = [a, sourced[0], sourced[1]];
        let files = ["a.R", "b.R", "c.R"].map(|name| {
            let index = usize::from(name.as_bytes()[0] - b'a');
            upsert(&mut db, name, sources[index])
        });
        place_in_workspace_scripts(&mut db, files.to_vec());
        let expected = match expected {
            Some((read, write)) => refused(read, write),
            None => edits(&sources.join("|")),
        };
        for (file, source) in files.into_iter().zip(sources) {
            for (start, _) in source.match_indices("width") {
                let actual = renamed(&db, &files, file, TextSize::from(start as u32), "size")
                    .map(|texts| texts.join("|"));
                assert_eq!((a, start, &actual), (a, start, &expected));
            }
        }
    }
}

/// Renaming `width` to `size` makes the unchanged read of `size` find
/// the assignment in `a.R` instead of the one in `b.R`.
#[test]
fn test_rename_captures_a_read_of_a_sourced_variable() {
    let mut db = OakDatabase::new();
    let source = "source('b.R')\nwidth <- 1\nsize + width\n";
    let a = upsert(&mut db, "a.R", source);
    let b = upsert(&mut db, "b.R", "size <- 5\n");
    place_in_workspace_scripts(&mut db, vec![a, b]);
    for (start, _) in source.match_indices("width") {
        assert_eq!(
            renamed(&db, &[a, b], a, TextSize::from(start as u32), "size"),
            Err("Can't rename `width` to `size`: `size` at a.R:3:1 would refer to the renamed variable at a.R:2:1.".to_string())
        );
    }
}

/// `..1` reads the first element of `...`, never a variable of that name.
#[test]
fn test_rename_ignores_reads_of_dots_elements() {
    for (source, needle, new_name, expected) in [
        (
            "h <- function(...) { width <- 1; ..1 }\n",
            "width",
            "`..1`",
            Ok("h <- function(...) { `..1` <- 1; ..1 }\n"),
        ),
        (
            "h <- function(...) { width <- 1; `..+1` }\n",
            "width",
            "`..+1`",
            Ok("h <- function(...) { `..+1` <- 1; `..+1` }\n"),
        ),
        // The write is an ordinary one, so it can capture `size`.
        (
            "size <- 10\nf <- function(...) { `..1` <- 1; size }\n",
            "`..1`",
            "size",
            Err("Can't rename `..1` to `size`: `size` at test.R:2:34 would refer to the renamed variable at test.R:2:22."),
        ),
        (
            "size <- 10\nf <- function(...) { `..+1` <- 1; size }\n",
            "`..+1`",
            "size",
            Err("Can't rename `..+1` to `size`: `size` at test.R:2:35 would refer to the renamed variable at test.R:2:22."),
        ),
        // Oak refuses the rename before checking for capture because
        // it can't rewrite the bare `..1` as an identifier.
        (
            "f <- function(...) { `..1` <- 1; size <- 2; ..1 }\n",
            "`..1`",
            "size",
            Err("Can't rename: the symbol is bound by a computed name (`..1`) at test.R:1:45."),
        ),
    ] {
        assert_eq!(
            (source, script_rename(source, needle, new_name)),
            (source, expected.map(String::from).map_err(String::from))
        );
    }
}

/// R decodes `\x73` as `s` in both quoted assignment targets. Oak
/// doesn't recognize either assignment as a write to `size`.
/// It refuses the rename when `h()` returns 8 either way, but allows
/// it when the rename makes `h()` return 8 instead of its argument.
#[test]
fn test_rename_beside_an_escaped_name() {
    for name in [r#""\x73ize""#, r"`\x73ize`"] {
        let source = format!("h <- function(width) {{ {name} <- 8; size }}\n");
        let read = source.rfind("size").unwrap() + 1;
        assert_eq!(
            script_rename(&source, "width", "size"),
            Err(format!("Can't rename `width` to `size`: `size` at test.R:1:{read} would refer to the renamed variable at test.R:1:15."))
        );
        let source = format!("h <- function(width) {{ {name} <- 8; width }}\n");
        assert_eq!(
            script_rename(&source, "width", "size"),
            Ok(source.replace("width", "size"))
        );
    }
}

/// The refusal cites a definition that the index finds for the default.
/// If the function's scope contains another definition of the new name,
/// the message mentions multiple possible definitions, even when the
/// other definition follows `return()`.
#[test]
fn test_rename_mentions_other_writes_that_may_supply_a_default() {
    let one = "`size` at test.R:2:1";
    let several = |write: &str| {
        format!(
            "a different variable, with possible definitions including the one at test.R:{write}"
        )
    };
    let outer = "width <- 5\nsize <- 8\n";
    for (source, read, supplier) in [
        (
            format!("{outer}h <- function(n = width) n\n"),
            "`width` at test.R:3:19",
            one.to_string(),
        ),
        (
            format!("{outer}h <- function(n = width) {{ size <- 3; n }}\n"),
            "`width` at test.R:3:19",
            several("2:1"),
        ),
        (
            format!("{outer}h <- function(n = width, p) {{ if (p) size <- 9; n }}\n"),
            "`width` at test.R:3:19",
            several("2:1"),
        ),
        (
            format!("{outer}h <- function(n = width) {{ return(n); size <- 3 }}\n"),
            "`width` at test.R:3:19",
            several("2:1"),
        ),
        (
            format!(
                "{outer}h <- function(n = width) {{ f <- function() {{ size <- 3; size }}; n }}\n"
            ),
            "`width` at test.R:3:19",
            one.to_string(),
        ),
    ] {
        let expected = format!("Can't rename `width` to `size`: {read} would refer to {supplier}.");
        assert_eq!(
            (&source, script_rename(&source, "width", "size")),
            (&source, Err(expected))
        );
    }
}

/// If `df` has a `size` column, `lm()` uses that column even after the
/// rename. Oak treats `size` as a variable read and refuses the rename.
#[test]
fn test_rename_needlessly_refuses_a_column_in_a_formula() {
    assert_eq!(
        script_rename("h <- function(width, df) lm(y ~ size, df)\n", "width", "size"),
        Err("Can't rename `width` to `size`: `size` at test.R:1:33 would refer to the renamed variable at test.R:1:15.".to_string())
    );
}

/// The capture check considers `FUN = (width)`, which has only a value
/// read. It skips `FUN = width`, which also has a fallback function
/// lookup, and `FUN = "width"`, which has only a function lookup.
/// Forwarding `...` doesn't change these results.
/// Before the rename, `f()` returns `list(2)` in R 4.5.2.
#[test]
fn test_rename_of_a_function_argument_beside_dots() {
    let program = |local: &str, argument: &str, dots: &str| {
        format!("@ <- function(x, ...) x + 1\nf <- function(...) {{ {local}; lapply(1, FUN = {argument}{dots}) }}\nf()\n")
    };
    let mut mismatches = Vec::new();
    for (local, argument, answer) in [
        // Known gap: the edited argument reads the local variable, and `f()`
        // gives `list(1)`. Rename should refuse.
        ("size <- \"identity\"", "@", CAPTURE_GAP),
        ("size <- identity", "@", CAPTURE_GAP),
        // Known gap: the edited string finds the local function, and `f()`
        // gives `list(1)`. Rename should refuse.
        ("size <- identity", "\"@\"", CAPTURE_GAP),
        // A lookup by function name skips non-functions. A bare argument
        // that evaluates to a string instead names the function to find.
        ("size <- 4", "@", Answer::Safe),
        ("size <- \"identity\"", "\"@\"", Answer::Safe),
        ("size <- 4", "\"@\"", Answer::Safe),
        ("@ <- 4", "@", Answer::Safe),
        ("width <- 4", "\"@\"", Answer::Safe),
        ("~size <- \"identity\"", "(^@)", Answer::Captured),
        ("~size <- identity", "(^@)", Answer::Captured),
        ("~size <- 4", "(^@)", Answer::Captured),
    ] {
        for dots in ["", ", ...", ", `...`", ", `\\x2e..`"] {
            let program = render(&program(local, argument, dots), "width", "size");
            let expected = match answer {
                Answer::Captured => {
                    let read = location("test.R", &program.source, program.reads[0]);
                    let write = location("test.R", &program.source, program.writes[0]);
                    Err(format!(
                        "Can't rename `width` to `size`: `width` at {read} would refer to `size` at {write}."
                    ))
                },
                _ => Ok(program.edited.clone()),
            };
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &program.source);
            place_in_workspace_scripts(&mut db, vec![file]);
            for edit in &program.edits {
                let start = TextSize::from(edit.start as u32);
                let actual = renamed(&db, &[file], file, start, "size").map(|texts| texts.concat());
                if actual != expected {
                    let source = &program.source;
                    mismatches.push(format!(
                        "{source}from {start:?}: {actual:?}, expected {expected:?}"
                    ));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}

const CAPTURE_GAP: Answer =
    Answer::KnownLimit("the capture check skips every argument with a function lookup");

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
