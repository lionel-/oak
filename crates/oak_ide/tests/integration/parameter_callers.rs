//! Renaming a parameter when calls of its function match arguments by name.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_ide::parameter_rename_blockers;
use oak_ide::prepare_rename;
use oak_ide::rename;
use salsa::Setter;

use crate::support::add_library_package;
use crate::support::add_workspace_package;
use crate::support::edit_pairs;
use crate::support::install_workspace_package_files;
use crate::support::offset_of;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;
use crate::support::workspace_url;

const EXAMPLE: &str = "width = 1, height = 2, ...";

/// Rename `width` in `h <- function({formals}) width` followed by `calls`,
/// from the formal and from the body. `None` when both sites are edited, else
/// the reason after `Can't rename`.
///
/// Checks that the search without the filter gives the same reasons.
fn blocker(formals: &str, calls: &str, new_name: &str) -> Option<String> {
    let mut db = OakDatabase::new();
    let header = format!("h <- function({formals}) width\n");
    let file = upsert(&mut db, "test.R", &format!("{header}{calls}\n"));
    let site = |start: Option<usize>| {
        let Some(start) = start else {
            panic!("no `width` in `{header}`");
        };
        TextRange::at(TextSize::from(start as u32), TextSize::from(5))
    };
    let sites = [site(header.find("width")), site(header.rfind("width"))];

    let [formal, body] = sites.map(|site| answer(&db, file, site, new_name));
    assert_eq!(formal, body);
    match formal {
        Ok(edits) => {
            assert_eq!(edits, sites.map(|site| (file, site)));
            None
        },
        Err(message) => {
            let Some(reason) = message.strip_prefix("Can't rename ") else {
                panic!("unexpected `{message}`");
            };
            Some(reason.to_string())
        },
    }
}

fn answer(
    db: &OakDatabase,
    file: File,
    cursor: TextRange,
    new_name: &str,
) -> Result<Vec<(File, TextRange)>, String> {
    let reasons = |filter| {
        parameter_rename_blockers(db, file, cursor.start(), new_name, filter)
            .map_err(|err| err.to_string())
    };
    assert_eq!(reasons(true), reasons(false));
    rename(db, file, cursor.start(), new_name)
        .map(|edits| edit_pairs(&edits))
        .map_err(|err| err.to_string())
}

/// Rows of formals, a call at line 2, the new name and the reason to refuse.
/// R gives the same result after each allowed rename. A refused one can change
/// the value, a warning or an error, or has a call that Oak can't check.
#[test]
fn test_rename_compares_the_whole_match() {
    let gains = "would supply the renamed parameter instead of `...`.";
    let loses = "would supply `...` instead of the renamed parameter.";
    let incomplete =
        "Oak can't read all the parameters of the function of the parameter at test.R:1:15.";
    let rows: &[(&str, &str, &str, Option<String>)] = &[
        // Exact, partial and newly captured names.
        (EXAMPLE, "h(width = 10)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
        (EXAMPLE, "h('width' = 10)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
        (EXAMPLE, "h(w = 10, 20)", "size", Some(format!("`w =` at test.R:2:3 {loses}"))),
        (EXAMPLE, "h(20, w = 10)", "size", Some(format!("`w =` at test.R:2:7 {loses}"))),
        (EXAMPLE, "h(size = 10)", "size", Some(format!("`size =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h(si = 10)", "size", Some(format!("`si =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h(w = 10)", "wide", None),
        (EXAMPLE, "h(wid = 10)", "width", None),
        (
            EXAMPLE,
            "h(width = 10)",
            "width_cm",
            Some("`width =` at test.R:2:3 would match the renamed parameter only partially.".to_string()),
        ),
        (
            EXAMPLE,
            "h(wid = 10)",
            "wid",
            Some("`wid =` at test.R:2:3 would match the renamed parameter exactly instead of partially.".to_string()),
        ),
        // Two arguments for one formal.
        (EXAMPLE, "h(width = , 42)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
        // Names that don't concern the parameter, and positions.
        (EXAMPLE, "h(10, 20, 30)", "size", None),
        (EXAMPLE, "h(10, height = 20)", "size", None),
        (EXAMPLE, "h(colour = 10)", "size", None),
        (EXAMPLE, "h(NULL = 10)", "size", None),
        // Names that compete for a sibling.
        (
            "width, weight",
            "h(w = 1, 2)",
            "size",
            Some("`w =` at test.R:2:3 would supply `weight`.".to_string()),
        ),
        (
            "width, height",
            "h(1, h = 2)",
            "hue",
            Some("`h =` at test.R:2:6 would abbreviate several parameters.".to_string()),
        ),
        ("width, w", "h(w = 1, 2)", "size", None),
        (
            "width, height",
            "h(width = 1, 2)",
            "size",
            Some("`width =` at test.R:2:3 would not match any parameter.".to_string()),
        ),
        (
            "width, height, ...",
            "h(1, size = 2, size = 3)",
            "size",
            Some(format!("`size =` at test.R:2:6 {gains}")),
        ),
        (
            "width, height",
            "h(w = 1, zzz = 2)",
            "wide",
            Some("R rejects the arguments of the call at test.R:2:1, so Oak can't check it.".to_string()),
        ),
        ("width, height", "h(1, zzz = 2)", "size", None),
        // R rejects this call before and after.
        (
            "width, start, stop",
            "h(s = 1)",
            "size",
            Some("`s =` at test.R:2:3 would abbreviate a different set of parameters.".to_string()),
        ),
        // A formal after `...` takes only its exact name.
        ("..., width = 1", "h(w = 10, s = 1)", "size", None),
        ("..., width = 1", "h(width = 10)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
        ("..., width = 1", "h(size = 10)", "size", Some(format!("`size =` at test.R:2:3 {gains}"))),
        // R rejects an empty name, but not an empty value.
        (EXAMPLE, "h('' = 10)", "size", Some("the argument at test.R:2:3 has an empty name.".to_string())),
        (EXAMPLE, "h(1, `` = 10)", "size", Some("the argument at test.R:2:6 has an empty name.".to_string())),
        (EXAMPLE, "h(r\"()\" = 10)", "size", Some("the argument at test.R:2:3 has an empty name.".to_string())),
        (EXAMPLE, "h(1, )", "size", None),
        (EXAMPLE, "h(height = )", "size", None),
        // Escapes. A string is decoded, a backticked name isn't.
        (EXAMPLE, r"h('\x77idth' = 10)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
        (
            EXAMPLE,
            r"h(`\x77idth` = 10)",
            "size",
            Some(r"Oak can't tell how R reads the argument name `\x77idth` at test.R:2:3.".to_string()),
        ),
        (r"width, `\x68eight`", "", "size", Some(r"the function of the parameter at test.R:1:15 has a parameter `\x68eight`. Oak can't tell how R reads that name, so the names could clash.".to_string())),
        // R reads `\r\n` as `\n`. A string is normalized, a backticked name
        // isn't.
        (EXAMPLE, "h('a\r\nb' = 10)", "a\nb", Some(format!("`a\nb =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h('a\r\nb' = 10)", "size", None),
        (EXAMPLE, "h(`a\r\nb` = 10)", "a\nb", Some("Oak can't tell how R reads the argument name `a\r\nb` at test.R:2:3.".to_string())),
        ("width, `a\r\nb`", "", "a\nb", Some("the function of the parameter at test.R:1:15 has a parameter `a\r\nb`. Oak can't tell how R reads that name, so the names could clash.".to_string())),
        ("width, `a\nb`", "", "a\nb", Some("the function of the parameter at test.R:1:15 already has a parameter `a\nb`.".to_string())),
        // Names that the definition can't take, even without a call.
        (
            EXAMPLE,
            "",
            "height",
            Some("the function of the parameter at test.R:1:15 already has a parameter `height`.".to_string()),
        ),
        (
            EXAMPLE,
            "",
            "`...`",
            Some("`...` has a special meaning as the name of the parameter at test.R:1:15.".to_string()),
        ),
        (
            EXAMPLE,
            "",
            "`..1`",
            Some("`..1` has a special meaning as the name of the parameter at test.R:1:15.".to_string()),
        ),
        // R reads an element of `...` here too.
        (
            EXAMPLE,
            "",
            "`..+1`",
            Some("`..+1` has a special meaning as the name of the parameter at test.R:1:15.".to_string()),
        ),
        (EXAMPLE, "", "`.. 1`", Some("`.. 1` has a special meaning as the name of the parameter at test.R:1:15.".to_string())),
        // A parameter list that Oak can't read to its end.
        ("width, height = ", "", "size", Some(incomplete.to_string())),
        ("width, height = ", "h(1, 2)", "size", Some(incomplete.to_string())),
        ("width, height = ", "h(width = 1)", "size", Some(incomplete.to_string())),
        ("width, height = ", "h(width = 1)", "width", None),
        ("width, 1, height", "", "height", Some(incomplete.to_string())),
    ];
    for (formals, call, new_name, reason) in rows {
        let expected = reason.as_ref().map(|reason| {
            let new = new_name.trim_matches('`');
            format!("`width` to `{new}`: {reason}")
        });
        assert_eq!(
            (formals, call, new_name, blocker(formals, call, new_name)),
            (formals, call, new_name, expected)
        );
    }
}

/// Arguments that `...` adds don't block the rename, though a forwarded name
/// can then match differently. Only what is written beside `...` counts.
/// Oak says "could" because it checks the written arguments as if `...`
/// were empty.
#[test]
fn test_rename_checks_the_arguments_beside_dots() {
    let ambiguous = "width, weight, ...";
    let set = "could abbreviate a different set of parameters.";
    let gains = "could supply the renamed parameter instead of `...`.";
    let loses = "could supply `...` instead of the renamed parameter.";
    let piped = "is in a pipe stage, which can receive arguments that aren't written in the call.";
    let rows: &[(&str, &str, &str, Option<String>)] = &[
        // R ignores the name given to `...`, however `...` is spelled.
        (EXAMPLE, "h(...)", "size", None),
        (EXAMPLE, "h(junk = ...)", "size", None),
        (EXAMPLE, "h(width = ...)", "size", None),
        (EXAMPLE, "h(size = ...)", "size", None),
        (EXAMPLE, "h(`...`)", "size", None),
        (EXAMPLE, "h(width = `...`)", "size", None),
        (EXAMPLE, r"h(size = `\x2e..`)", "size", None),
        (EXAMPLE, r"h(`\x77idth` = ...)", "size", None),
        (EXAMPLE, "... |> h()", "size", None),
        (EXAMPLE, "... |> h(junk = _)", "size", None),
        (EXAMPLE, "... |> h(width = _)", "size", None),
        (EXAMPLE, r"`\x2e..` |> h(width = _)", "size", None),
        (EXAMPLE, "... |> g() |> h()", "size", None),
        (EXAMPLE, "x %>% h(...)", "size", None),
        (EXAMPLE, "h(obj, ...)[1] <- 3", "size", None),
        // `%>%` takes `...` as its own arguments.
        (EXAMPLE, "... %>% h()", "size", None),
        // A string isn't `...`, and a backticked `_` isn't the placeholder.
        (EXAMPLE, "h('...'); h(junk = '...'); '...' |> h()", "size", None),
        (EXAMPLE, "h(width = '...')", "size", Some("`width =` at test.R:2:22 would supply `...` instead of the renamed parameter.".to_string())),
        (EXAMPLE, "'...' |> h(width = _)", "size", Some(format!("`width =` at test.R:2:31 {piped}"))),
        (EXAMPLE, "... |> h(width = `_`)", "size", Some(format!("`width =` at test.R:2:29 {piped}"))),
        // R rejects the empty name, but Oak ignores any name on forwarded
        // `...`, so it doesn't block the rename.
        (EXAMPLE, "h('' = ...)", "size", None),
        // Other arguments written in the call.
        (EXAMPLE, "h(10, ...)", "size", None),
        (EXAMPLE, "h(height = 10, ...)", "size", None),
        (EXAMPLE, "h(w = 2, ...)", "wide", None),
        (EXAMPLE, "h(width = 10, ...)", "size", Some(format!("`width =` at test.R:2:22 {loses}"))),
        (EXAMPLE, "h(..., size = 10)", "size", Some(format!("`size =` at test.R:2:27 {gains}"))),
        (EXAMPLE, "h(width = `...`, size = 3)", "size", Some(format!("`size =` at test.R:2:37 {gains}"))),
        (EXAMPLE, "h(junk = ..., w = 3)", "size", Some(format!("`w =` at test.R:2:34 {loses}"))),
        (EXAMPLE, "... |> h(width = 3)", "size", Some(format!("`width =` at test.R:2:29 {piped}"))),
        (EXAMPLE, "... |> h(w = 2)", "wide", Some(format!("`w =` at test.R:2:29 {piped}"))),
        (EXAMPLE, "... |> h(width = _, size = 3)", "size", Some(format!("`size =` at test.R:2:40 {piped}"))),
        (
            EXAMPLE,
            "h(obj, width = 2, ...)[1] <- 3",
            "size",
            Some("`width =` at test.R:2:27 is in the target of an assignment, which Oak doesn't check.".to_string()),
        ),
        // `w` matches alike here, so only the assignment is the reason.
        (
            EXAMPLE,
            "h(obj, w = 2, ...)[1] <- 3",
            "wide",
            Some("`w =` at test.R:2:27 is in the target of an assignment, which Oak doesn't check.".to_string()),
        ),
        (EXAMPLE, "{ h(...); h(width = 1) }", "size", Some("`width =` at test.R:2:32 would supply `...` instead of the renamed parameter.".to_string())),
        (EXAMPLE, "h(... 1)", "size", Some("Oak can't read the arguments of the call at test.R:2:20.".to_string())),
        // With empty `...`, `w` is ambiguous both before and after the
        // rename to `wide`. If `...` supplies `width`, R matches it exactly
        // before the rename, leaving only `weight` for `w`.
        (ambiguous, "h(w = 1, ...)", "wide", None),
        // If `...` supplies `weight`, `w` goes to `...` after this rename.
        (ambiguous, "h(w = 1, ...)", "size", Some("`w =` at test.R:2:22 could supply `weight`.".to_string())),
        // With `start = 3, stop = 2` in `...`, `s` goes to `...` before this
        // rename and to `size` after it.
        ("width, start, stop, ...", "h(s = 1, ...)", "size", Some(format!("`s =` at test.R:2:22 {set}"))),
        // If `...` supplies `weight` and `wool`, `w` supplies `width`
        // before the rename and goes to `...` afterwards.
        ("width, weight, wool, ...", "h(w = 1, ...)", "size", Some(format!("`w =` at test.R:2:22 {set}"))),
        ("width, start, stop, ...", "h(s = 1, ...)", "wide", None),
        // R never abbreviates a formal after `...`.
        ("start, stop, ..., width", "h(s = 1, ...)", "size", None),
        // The exact match for `start` leaves it out of the candidates for `s`.
        (
            "width, start, stop, ...",
            "h(start = 3, s = 1, ...)",
            "size",
            Some("`s =` at test.R:2:33 could abbreviate several parameters.".to_string()),
        ),
        ("width, start, stop, step, ...", "h(start = 3, s = 1, ...)", "size", Some(format!("`s =` at test.R:2:33 {set}"))),
        ("width, start, stop, step, ...", "h(start = 3, s = 1, ...)", "wide", None),
        // Before and after the rename, R rejects two arguments for the
        // only parameter. Oak allows the rename because it treats partial
        // matches like these as potentially valid whenever the call
        // forwards `...`, even when the function has no `...` parameter.
        ("width", "h(w = 1, wi = 2, ...)", "wide", None),
        // R accepts the first call when `...` is empty, and never the second.
        ("width, height", "h(w = 1, 2, `...`)", "wide", None),
        (
            "width, height",
            "h(w = 1, 2, 3, ...)",
            "wide",
            Some("R rejects the arguments of the call at test.R:2:20, so Oak can't check it.".to_string()),
        ),
    ];
    for (formals, body, new_name, reason) in rows {
        let calls = format!("f <- function(...) {body}");
        let expected = reason
            .as_ref()
            .map(|reason| format!("`width` to `{new_name}`: {reason}"));
        assert_eq!(
            (formals, body, new_name, blocker(formals, &calls, new_name)),
            (formals, body, new_name, expected)
        );
    }
}

/// The escaped name of the renamed parameter itself. The new name `\x77idth`
/// has a backslash, while the parameter in the source is `width`, so equal
/// texts don't make them the same name.
#[test]
fn test_rename_of_an_escaped_parameter() {
    for call in ["", "h(1)\n", "h(width = 1)\n"] {
        for new_name in ["size", "width", r"\x77idth"] {
            let mut db = OakDatabase::new();
            let source = format!("h <- function(`\\x77idth`) `\\x77idth`\n{call}");
            let file = upsert(&mut db, "test.R", &source);
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(11));
            assert_eq!(
                answer(&db, file, cursor, new_name),
                Err(format!(
                    r"Can't rename `\x77idth` to `{new_name}`: Oak can't tell how R reads the name of the parameter at test.R:1:15."
                ))
            );
        }
    }
}

/// R reads the parameter as `a\nb`, which `h('a\nb' = 1)` supplies.
#[test]
fn test_rename_of_a_parameter_with_a_carriage_return() {
    for call in ["", "h(1)", r"h('a\nb' = 1)"] {
        for new_name in ["size", "a\nb"] {
            let mut db = OakDatabase::new();
            let source = format!("h <- function(`a\r\nb`) `a\r\nb`\n{call}\n");
            let file = upsert(&mut db, "test.R", &source);
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(6));
            assert_eq!(
                answer(&db, file, cursor, new_name),
                Err(format!(
                    "Can't rename `a\r\nb` to `{new_name}`: Oak can't tell how R reads the name of the parameter at test.R:1:15."
                ))
            );
        }
    }
}

#[test]
fn test_rename_of_a_repeated_parameter() {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "h <- function(width, width) 1\n");
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    assert_eq!(
        answer(&db, file, cursor, "size"),
        Err("Can't rename `width` to `size`: the function of the parameter at test.R:1:15 doesn't have exactly one parameter `width`.".to_string())
    );
}

/// `h(obj, w = 2)` supplies `width` by a partial name before and after.
#[test]
#[ignore = "rename refuses every pipe stage with a relevant name, without matching the piped argument"]
fn test_rename_keeps_a_pipe_stage_that_matches_alike() {
    assert_eq!(blocker(EXAMPLE, "obj |> h(w = 2)", "wide"), None);
}

/// Programs that may call `h()` and the location named by the refusal, `None`
/// when no analyzed call concerns the parameter.
#[test]
fn test_rename_finds_the_calls_of_the_function() {
    let rows = [
        // The value of the head decides, not its spelling.
        ("a <- h; a(width = 1)", Some("2:11")),
        (
            "g <- function(width) 0; a <- if (k) h else g; a(width = 1)",
            Some("2:49"),
        ),
        ("if (k) h <- function(width) 0; h(width = 1)", Some("2:34")),
        (
            "g <- function(width = 1, height = 2, ...) 0; g(width = 1)",
            None,
        ),
        ("local({ h <- function(width) 0; h(width = 1) })", None),
        ("f <- function(h) h(width = 1)", None),
        ("unknown(width = 1)", None),
        ("a <- if (k) h else unknown(); a(width = 1)", Some("2:33")),
        // Heads that aren't a bare name.
        ("(h)(width = 1)", Some("2:5")),
        ("'h'(width = 1)", Some("2:5")),
        ("f <- function() ((h))(width = 1)", Some("2:23")),
        ("h(1)(width = 1)", None),
        ("env$h(width = 1)", None),
        // Calls inside other calls, and the first of several.
        ("print(h(width = 1))", Some("2:9")),
        ("f <- function(a = h(width = 1)) a", Some("2:21")),
        ("local(h(width = 1))", Some("2:9")),
        ("h(1); h(2, h(size = 3)); h(width = 4)", Some("2:14")),
        ("print(width = h(1))", None),
        // Value uses.
        ("is.function(h); lapply(1, h); list(width = h); h", None),
        // Captured code counts only in a hole or where a known call evaluates it.
        ("quote(h(width = 1))", None),
        ("substitute(h(width = 1, ...))", None),
        ("bquote(.(h(width = 1)))", Some("2:12")),
        ("bquote(h(width = .(h(size = 1))))", Some("2:22")),
        ("eval(quote(h(width = 1)))", Some("2:14")),
        // Arguments that Oak can't read.
        ("h(1", Some("2:1")),
        ("h(1 2)", Some("2:1")),
        ("h(1 = 2)", Some("2:1")),
        ("h(= 2)", Some("2:1")),
        ("unknown(1", None),
        // A pipe stage and a replacement target can receive arguments that
        // aren't written in the call.
        ("obj |> h(height = 2)", None),
        ("1 |> h(junk = _)", None),
        ("1 |> h(width = 2)", Some("2:8")),
        ("1 %>% h(size = 2)", Some("2:9")),
        ("h(width = 1) |> print()", Some("2:3")),
        ("h(obj)[1] <- 3", None),
        // R only calls `h<-` here. Oak records a use of `h`, so the refusal is
        // conservative.
        ("h(obj, width = 2) <- 3", Some("2:8")),
        ("h(obj, width = 2)[1] <- 3", Some("2:8")),
        ("names(h(obj, width = 2)$a) <- 3", Some("2:14")),
        ("3 -> h(obj, width = 2)[1]", Some("2:13")),
        ("obj[h(width = 2)] <- 3", Some("2:7")),
        ("obj <- h(width = 2)", Some("2:10")),
    ];
    for (calls, location) in rows {
        let found = blocker(EXAMPLE, calls, "size").map(|reason| {
            let Some((_, location)) = reason.split_once(" at test.R:") else {
                panic!("no location in `{reason}`");
            };
            location
                .split(|char: char| !char.is_ascii_digit() && char != ':')
                .next()
                .unwrap_or_default()
                .trim_end_matches(':')
                .to_string()
        });
        assert_eq!((calls, found.as_deref()), (calls, location));
    }

    assert_eq!(
        blocker(EXAMPLE, "1 |> h(width = 2)", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:8 is in a pipe stage, which can receive arguments that aren't written in the call.")
    );
    assert_eq!(
        blocker(EXAMPLE, "h(obj, width = 2)[1] <- 3", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:8 is in the target of an assignment, which Oak doesn't check.")
    );
    assert_eq!(
        blocker(EXAMPLE, "h(1", "size").as_deref(),
        Some("`width` to `size`: Oak can't read the arguments of the call at test.R:2:1.")
    );
}

/// Only the call to the anonymous function can block the rename. The same
/// argument name in a separate call to `h()` doesn't refer to its parameter.
#[test]
fn test_rename_checks_an_immediately_called_literal() {
    for (source, expected) in [
        ("(function(width) width)(width = 1)\n", true),
        ("(function(width) width)(1); h(width = 1)\n", false),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        for cursor in [10, 17] {
            let cursor = TextRange::at(TextSize::from(cursor), TextSize::from(5));
            assert_eq!(
                (source, answer(&db, file, cursor, "size").is_err()),
                (source, expected)
            );
        }
    }
}

#[test]
fn test_rename_checks_a_recursive_call() {
    for (source, expected) in [
        ("h <- function(width) h(width = width - 1)\n", true),
        ("h <- function(width) h(width - 1)\n", false),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        assert_eq!(
            (source, answer(&db, file, cursor, "size").is_err()),
            (source, expected)
        );
    }
}

/// The sites include writes and the read in a default. Every cursor gives the
/// same edits or the same refusal.
#[test]
fn test_rename_checks_callers_from_every_cursor() {
    const FUNCTION: &str = "h <- function(width, height = width) {\n  if (k) width <- width + 1\n  g <- function() width <<- 2\n  width\n}\n";
    for (calls, refused) in [
        ("h(1, height = 2)\n", false),
        ("h(1)\nh(width = 1)\n", true),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &format!("{FUNCTION}{calls}"));
        let sites: Vec<_> = FUNCTION
            .match_indices("width")
            .map(|(start, _)| TextRange::at(TextSize::from(start as u32), TextSize::from(5)))
            .collect();
        assert_eq!(sites.len(), 6);
        let expected = if refused {
            Err("Can't rename `width` to `size`: `width =` at test.R:7:3 would not match any parameter.".to_string())
        } else {
            Ok(sites.iter().map(|&site| (file, site)).collect())
        };
        for &site in &sites {
            assert_eq!(answer(&db, file, site, "size"), expected);
            // The client can still ask for a new name.
            assert!(prepare_rename(&db, file, site.start()).unwrap().is_some());
        }
    }
}

/// A script that sources the file can call the function. The refusal names the
/// first call by file, not by the file of the cursor.
#[test]
fn test_rename_checks_callers_in_other_files() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "h <- function(width) width\nh(width = 1)\n",
    );
    let caller = upsert(&mut db, "a.R", "source('main.R')\nh(width = 2)\n");
    let other = upsert(&mut db, "b.R", "h <- function(width) 0\nh(width = 3)\n");
    place_in_workspace_scripts(&mut db, vec![main, caller, other]);
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    let refusal = |location: &str| {
        Err(format!("Can't rename `width` to `size`: `width =` at {location} would not match any parameter."))
    };

    assert_eq!(answer(&db, main, cursor, "size"), refusal("a.R:2:3"));

    caller
        .set_source_text_override(&mut db)
        .to(Some("source('main.R')\nh(2)\n".to_string()));
    assert_eq!(answer(&db, main, cursor, "size"), refusal("main.R:2:3"));

    main.set_source_text_override(&mut db)
        .to(Some("h <- function(width) width\n".to_string()));
    let body = TextRange::at(TextSize::from(21), TextSize::from(5));
    assert_eq!(
        answer(&db, main, cursor, "size"),
        Ok(vec![(main, cursor), (main, body)])
    );
}

/// Files of a package share one namespace without `source()`.
#[test]
fn test_rename_checks_package_callers() {
    let mut db = OakDatabase::new();
    let files = install_workspace_package_files(&mut db, "pkg", &["h"], &[
        ("h.R", "h <- function(width) width\n"),
        ("z.R", "f <- function() pkg::h(width = 1)\n"),
    ]);
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    let rows = [
        ("h(width = 1)", true),
        ("h(1)", false),
        ("pkg::h(width = 1)", true),
        ("pkg:::h(width = 1)", true),
        ("pkg::h(1)", false),
        ("other::h(width = 1)", false),
        ("quote(pkg::h(width = 1))", false),
        ("bquote(pkg::h(width = 1))", false),
        ("bquote(.(pkg::h(width = 1)))", true),
    ];
    for (call, refused) in rows {
        files[1]
            .set_source_text_override(&mut db)
            .to(Some(format!("f <- function() {call}\n")));
        let actual = answer(&db, files[0], cursor, "size").is_err();
        assert_eq!((call, actual), (call, refused));
    }
}

/// Oak ships a declaration of `withr::defer()`, which gives these heads their
/// type. The arguments still match the parameters in the source: `later` isn't
/// a parameter in the declaration.
#[test]
fn test_rename_checks_callers_of_a_package_with_a_shipped_declaration() {
    let rows = [
        ("library(withr)\ndefer(1, later = 2)\n", true),
        ("library(withr)\ndefer(1, 2)\n", false),
        ("withr::defer(1, later = 2)\n", true),
        ("withr:::defer(1, later = 2)\n", true),
        ("withr::defer(1, prio = 2)\n", true),
        ("withr::defer(1, 2)\n", false),
        ("withr::defer(1, priority = 2)\n", false),
        ("d <- withr::defer; d(1, later = 2)\n", true),
        // One of the values is unknown.
        (
            "d <- if (k) withr::defer else unknown(); d(1, later = 2)\n",
            true,
        ),
        // Other functions.
        ("withr::with_dir(1, later = 2)\n", false),
        ("defer <- function(later) 1; defer(later = 2)\n", false),
    ];
    for (source, refused) in rows {
        let mut db = OakDatabase::new();
        let script = upsert(&mut db, "script.R", source);
        place_in_workspace_scripts(&mut db, vec![script]);
        let files = add_workspace_package(&mut db, "withr", "export(defer, with_dir)", &[
            ("defer.R", "defer <- function(expr, later = 1, ...) expr\n"),
            ("with.R", "with_dir <- function(new, code) code\nf <- function() {\n  defer <- function(later) 1\n  defer(1)\n}\n"),
        ]);
        let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
        let actual = answer(&db, files[0], cursor, "prio").is_err();
        assert_eq!((source, actual), (source, refused));

        // This function isn't the package's `defer()`.
        let local = offset_of(&db, files[1], "later");
        let local = TextRange::at(local, TextSize::from(5));
        assert!(answer(&db, files[1], local, "prio").is_ok());
    }
}

/// `withr::defer` has the type of Oak's shipped declaration even when `withr`
/// re-exports the function of a package without one.
#[test]
fn test_rename_checks_callers_through_a_shipped_reexport() {
    let forward = "importFrom(donor, defer)\nexport(defer)";
    let relay = "importFrom(relay, defer)\nexport(defer)";
    let own = "defer <- function(expr, width) 1\n";
    let call = "withr::defer(1, width = 10)\n";
    let rows = [
        (call, forward, "", true),
        (call, relay, "", true),
        (
            "alias <- withr::defer; alias(1, width = 10)\n",
            forward,
            "",
            true,
        ),
        ("library(withr)\ndefer(1, width = 10)\n", forward, "", true),
        ("withr::defer(1, 10)\n", forward, "", false),
        (
            "defer <- function(width) 1; defer(width = 10)\n",
            forward,
            "",
            false,
        ),
        (call, "importFrom(donor, defer)", "", false),
        (call, "importFrom(other, defer)\nexport(defer)", "", false),
        (call, "export(defer)", own, false),
        (call, forward, own, false),
    ];
    for (source, namespace, withr, refused) in rows {
        for installed in [false, true] {
            let mut db = OakDatabase::new();
            let script = upsert(&mut db, "script.R", source);
            place_in_workspace_scripts(&mut db, vec![script]);
            let donor = add_workspace_package(&mut db, "donor", "export(defer)", &[(
                "defer.R",
                "defer <- function(expr, width = 1, ...) width\n",
            )]);
            add_workspace_package(&mut db, "relay", forward, &[]);
            let files = [("withr.R", withr)];
            if installed {
                add_library_package(&mut db, "withr", namespace, &files);
            } else {
                add_workspace_package(&mut db, "withr", namespace, &files);
            }
            let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
            let actual = answer(&db, donor[0], cursor, "size").is_err();
            assert_eq!(
                (source, namespace, installed, actual),
                (source, namespace, installed, refused)
            );
        }
    }
}

/// A package can define an exported function by sourcing a workspace script.
/// `front` has no shipped declaration, so its call has the type of the real
/// function.
#[test]
fn test_rename_checks_callers_of_a_sourced_definition() {
    let source = |script: File, db: &OakDatabase| {
        let path = script.path(db).to_url().path().to_string();
        format!("source(\"{path}\", local = TRUE)\n")
    };
    for package in ["withr", "front"] {
        let mut db = OakDatabase::new();
        let call = format!("{package}::defer(1, width = 10)\n");
        let caller = upsert(&mut db, "caller.R", &call);
        let text = "defer <- function(expr, width = 1, ...) width\n";
        let scripts = ["first.R", "second.R"].map(|name| upsert(&mut db, name, text));
        place_in_workspace_scripts(&mut db, vec![caller, scripts[0], scripts[1]]);
        let load = source(scripts[0], &db);
        let files = add_workspace_package(&mut db, package, "export(defer)", &[("load.R", &load)]);

        let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
        let refused =
            |db: &OakDatabase| scripts.map(|script| answer(db, script, cursor, "size").is_err());
        assert_eq!((package, refused(&db)), (package, [true, false]));

        // Both scripts define the same signature, so only the sites change.
        let load = source(scripts[1], &db);
        files[0].set_source_text_override(&mut db).to(Some(load));
        assert_eq!((package, refused(&db)), (package, [false, true]));

        let own = "defer <- function(expr, width) 1\n".to_string();
        files[0].set_source_text_override(&mut db).to(Some(own));
        assert_eq!((package, refused(&db)), (package, [false, false]));
    }
}

/// `g()` runs later, when `library(pkg)` may not have run. Lookup keeps `h()`
/// as a place to navigate to, but gives the call an unknown type.
#[test]
#[ignore = "a call in a function has an unknown type when `library()` may not have run"]
fn test_rename_checks_a_caller_after_a_conditional_attach() {
    for source in [
        // These are refused already.
        "if (k) library(pkg)\nh(1, width = 10)\n",
        "library(pkg)\ng <- function() h(1, width = 10)\n",
        "if (k) library(pkg)\ng <- function() h(1, width = 10)\ng()\n",
        "f <- function() library(pkg)\ng <- function() h(1, width = 10)\nf()\ng()\n",
    ] {
        assert!(attached_caller_is_refused(source), "{source}");
    }
}

#[test]
fn test_rename_checks_a_caller_after_an_attach() {
    for (source, refused) in [
        ("if (k) library(pkg)\nh(1, width = 10)\n", true),
        ("library(pkg)\ng <- function() h(1, width = 10)\n", true),
        ("g <- function() { library(pkg); h(1, width = 10) }\n", true),
        ("if (k) library(pkg)\nh(1, 10)\n", false),
    ] {
        assert_eq!(
            (source, attached_caller_is_refused(source)),
            (source, refused)
        );
    }
}

fn attached_caller_is_refused(source: &str) -> bool {
    let mut db = OakDatabase::new();
    let script = upsert(&mut db, "script.R", source);
    place_in_workspace_scripts(&mut db, vec![script]);
    let files = add_workspace_package(&mut db, "pkg", "export(h)", &[(
        "h.R",
        "h <- function(expr, width = 1, ...) width\n",
    )]);
    let cursor = TextRange::at(TextSize::from(20), TextSize::from(5));
    answer(&db, files[0], cursor, "size").is_err()
}

/// Oak follows this alias in a script, but not from an exported binding to the
/// function. The call has an unknown type for `front`. For `withr` it has the
/// type of the shipped declaration, which stands for no function here.
#[test]
#[ignore = "package lookup doesn't follow a binding whose value isn't a function literal"]
fn test_rename_checks_callers_of_an_aliased_export() {
    let text = "impl <- function(expr, width = 1, ...) width\ndefer <- impl\n";
    let cursor = TextRange::at(TextSize::from(23), TextSize::from(5));
    let mut db = OakDatabase::new();
    // This is refused already.
    let script = upsert(
        &mut db,
        "script.R",
        &format!("{text}defer(1, width = 10)\n"),
    );
    assert!(answer(&db, script, cursor, "size").is_err());

    for package in ["withr", "front"] {
        let mut db = OakDatabase::new();
        let call = format!("{package}::defer(1, width = 10)\n");
        let caller = upsert(&mut db, "caller.R", &call);
        place_in_workspace_scripts(&mut db, vec![caller]);
        let files = add_workspace_package(&mut db, package, "export(defer)", &[("a.R", text)]);
        assert!(answer(&db, files[0], cursor, "size").is_err(), "{package}");
    }
}

/// Callers inside the package itself, in `R/` and in `tests/testthat/`.
#[test]
fn test_rename_checks_callers_in_the_package() {
    for package in ["withr", "pkg"] {
        for (call, refused) in [("defer(1, width = 10)", true), ("defer(1, 10)", false)] {
            for in_tests in [false, true] {
                let mut db = OakDatabase::new();
                let user = format!("g <- function() {call}\n");
                let user = if in_tests { "" } else { user.as_str() };
                let files = add_workspace_package(&mut db, package, "export(defer)", &[
                    ("defer.R", "defer <- function(expr, width = 1, ...) width\n"),
                    ("user.R", user),
                ]);
                if in_tests {
                    let owner = files[0].package(&db).unwrap();
                    let path = format!("{package}/tests/testthat/test-defer.R");
                    let test = File::new(
                        &db,
                        FilePath::from_url(&workspace_url(&path)),
                        FileRevision::zero(),
                        Some(format!("{call}\n")),
                        Some(owner),
                    );
                    owner.set_scripts(&mut db).to(vec![test]);
                }
                let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
                let actual = answer(&db, files[0], cursor, "size").is_err();
                assert_eq!(
                    (package, call, in_tests, actual),
                    (package, call, in_tests, refused)
                );
            }
        }
    }
}

#[test]
fn test_rename_checks_a_caller_that_sources_the_function_twice() {
    for (call, refused) in [("h(1, width = 10)", true), ("h(1, 10)", false)] {
        let mut db = OakDatabase::new();
        let text = "h <- function(expr, width = 1, ...) width\n";
        let helper = upsert(&mut db, "helper.R", text);
        let source = format!("source(\"helper.R\")\nsource(\"helper.R\")\n{call}\n");
        let script = upsert(&mut db, "script.R", &source);
        place_in_workspace_scripts(&mut db, vec![helper, script]);
        let cursor = TextRange::at(TextSize::from(20), TextSize::from(5));
        let actual = answer(&db, helper, cursor, "size").is_err();
        assert_eq!((call, actual), (call, refused));
    }
}

#[test]
fn test_rename_checks_callers_in_other_packages() {
    let rows = [
        ("importFrom(pkg, h)", "f <- function() h(width = 1)\n", true),
        ("import(pkg)", "f <- function() h(width = 1)\n", true),
        ("importFrom(pkg, h)", "a <- (h)(width = 1)\n", true),
        ("", "a <- (pkg::h)(width = 1)\n", true),
        ("", "f <- function() h(width = 1)\n", false),
    ];
    let source = [("h.R", "h <- function(width = 1, ...) width\n")];
    for (namespace, caller, refused) in rows {
        for installed in [false, true] {
            let mut db = OakDatabase::new();
            if installed {
                add_library_package(&mut db, "pkg", "export(h)", &source);
            }
            let files = add_workspace_package(&mut db, "pkg", "export(h)", &source);
            add_workspace_package(&mut db, "user", namespace, &[("user.R", caller)]);
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
            let actual = answer(&db, files[0], cursor, "size").is_err();
            assert_eq!(
                (namespace, caller, installed, actual),
                (namespace, caller, installed, refused)
            );
        }
    }
}

/// `h(x) <- v` calls `h<-` with `value = v`, which no written call shows. Oak
/// doesn't follow an alias or a computed value to the function it binds.
#[test]
fn test_rename_refuses_a_replacement_function_at_its_definition() {
    let rows = [
        ("`h<-` <- function(x, value) x\n", true),
        ("'h<-' = (function(x, value) x)\n", true),
        ("(function(x, value) x) -> `h<-`\n", true),
        ("assign('h<-', function(x, value) x)\n", true),
        ("f <- function() `h<-` <<- function(x, value) x\n", true),
        // R reads `\x3c` as `<` in backticks and in a string.
        (r"`h\x3c-` <- function(x, value) x", true),
        (r"'h\x3c-' <- function(x, value) x", true),
        (r"`h\x3d-` <- function(x, value) x", false),
        (r"`h\x3c-` <- identity; g <- function(x, value) x", false),
        ("`g<-` <- identity; h <- function(x, value) x", false),
        ("h <- function(x, value) x\nh(obj) <- 1\n", false),
        (
            "h <- function(x, value) x\n`h<-` <- function(x, value) x\nh(obj) <- 1\n",
            false,
        ),
        ("h <- function(x, value) x\n`h<-` <- h\n", false),
        ("`h<-` <- identity(function(x, value) x)\n", false),
        ("`h<-` <- { function(x, value) x }\n", false),
        ("`h<-` <- g <- function(x, value) x\n", false),
    ];
    for (source, refused) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        for (needle, new_name) in [("value) x", "val"), ("x, value", "obj")] {
            let Some(cursor) = source.find(needle) else {
                panic!("no `{needle}` in `{source}`");
            };
            let cursor = TextRange::at(TextSize::from(cursor as u32), TextSize::from(1));
            let actual = answer(&db, file, cursor, new_name).is_err();
            assert_eq!((source, needle, actual), (source, needle, refused));
        }
    }

    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", "`h<-` <- function(x, value) x\n");
    let value = offset_of(&db, file, "value");
    let err = rename(&db, file, value, "val").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Can't rename `value` to `val`: `h<-` at test.R:1:1 is a replacement function, and Oak doesn't check the assignments that call it."
    );
    assert_eq!(rename(&db, file, value, "value").unwrap().len(), 1);
}
