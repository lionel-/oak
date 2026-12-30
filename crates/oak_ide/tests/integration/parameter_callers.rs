//! Renaming a parameter when calls of its function match arguments by name.

use aether_path::FilePath;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::identifier::RName;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::parameter_rename_calls;
use oak_ide::prepare_rename;
use oak_ide::rename;
use oak_ide::RenameEdit;
use salsa::Setter;

use crate::support::add_library_package;
use crate::support::add_workspace_package;
use crate::support::edit_pairs;
use crate::support::edit_ranges;
use crate::support::edited_text;
use crate::support::install_workspace_package_files;
use crate::support::offset_of;
use crate::support::place_in_workspace_scripts;
use crate::support::ranges;
use crate::support::upsert;
use crate::support::workspace_url;

const EXAMPLE: &str = "width = 1, height = 2, ...";

/// The expected call text or the location of the first call that blocks rename.
#[derive(Clone, Copy)]
enum Calls<'a> {
    Same,
    Edited(&'a str),
    Refused(&'a str),
}

impl<'a> Calls<'a> {
    fn of(self, source: &'a str) -> Result<String, String> {
        match self {
            Calls::Same => Ok(source.to_string()),
            Calls::Edited(text) => Ok(text.to_string()),
            Calls::Refused(location) => Err(location.to_string()),
        }
    }
}

/// For rows where a successful rename must leave `calls` unchanged.
/// Returns the reason if Oak refuses the rename.
fn blocker(formals: &str, calls: &str, new_name: &str) -> Option<String> {
    match renamed_calls(formals, calls, new_name) {
        Ok(text) => {
            assert_eq!(text, calls);
            None
        },
        Err(reason) => Some(reason),
    }
}

/// Check that renaming `width` from the parameter list and from the body of
/// `h()` gives the same result. Return the edited calls without the function
/// definition, or the error without the `Can't rename` prefix.
fn renamed_calls(formals: &str, calls: &str, new_name: &str) -> Result<String, String> {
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

    let [formal, body] = sites.map(|site| renamed(&db, &[file], file, site, new_name));
    assert_eq!(formal, body);
    let text = match formal {
        Ok(texts) => texts.concat(),
        Err(message) => {
            let Some(reason) = message.strip_prefix("Can't rename ") else {
                panic!("unexpected `{message}`");
            };
            return Err(reason.to_string());
        },
    };

    let [formal, body] = sites.map(|site| usize::from(site.start()));
    let new_name = RName::parse(new_name).unwrap();
    let new_name = new_name.identifier();
    let between = &header[formal + 5..body];
    let header = format!("{}{new_name}{between}{new_name}\n", &header[..formal]);
    let calls = text
        .strip_prefix(&header)
        .and_then(|calls| calls.strip_suffix('\n'));
    let Some(calls) = calls else {
        panic!("`{text}` doesn't start with `{header}`");
    };
    Ok(calls.to_string())
}

/// Return the edited texts in `files` order and check that no other file
/// needs an edit.
fn renamed(
    db: &OakDatabase,
    files: &[File],
    file: File,
    cursor: TextRange,
    new_name: &str,
) -> Result<Vec<String>, String> {
    let edits = edits(db, file, cursor, new_name)?;
    assert!(edits.iter().all(|edit| files.contains(&edit.file)));
    let texts = files.iter().map(|&file| edited_text(db, file, &edits));
    Ok(texts.collect())
}

fn answer(
    db: &OakDatabase,
    file: File,
    cursor: TextRange,
    new_name: &str,
) -> Result<Vec<(File, TextRange)>, String> {
    edits(db, file, cursor, new_name).map(|edits| edit_pairs(&edits))
}

/// Skipping head lookups must not hide an edit or a reason to refuse.
fn edits(
    db: &OakDatabase,
    file: File,
    cursor: TextRange,
    new_name: &str,
) -> Result<Vec<RenameEdit>, String> {
    let calls = |filter| {
        parameter_rename_calls(db, file, cursor.start(), new_name, filter)
            .map_err(|err| err.to_string())
    };
    assert_eq!(calls(true), calls(false));
    rename(db, file, cursor.start(), new_name).map_err(|err| err.to_string())
}

/// The first `file:line:column` in a refusal.
fn refused_at(reason: &str) -> String {
    let location = reason
        .split_whitespace()
        .map(|word| word.trim_end_matches(['.', ',']))
        .find(|word| {
            let mut parts = word.rsplit(':');
            let mut is_number = || parts.next().is_some_and(|part| part.parse::<u32>().is_ok());
            is_number() && is_number() && parts.next().is_some()
        });
    let Some(location) = location else {
        panic!("no location in `{reason}`");
    };
    location.to_string()
}

/// Each row gives the parameters, the original calls, the new name and the
/// expected calls. Each argument must still go to the same parameter or `...`.
#[test]
fn test_rename_edits_the_argument_name() {
    let comments = "h( # one\n  w # two\n  = # three\n  10, # four\n  20\n)";
    let rows: &[(&str, &str, &str, &str)] = &[
        (EXAMPLE, "h(width = 10)", "size", "h(size = 10)"),
        (EXAMPLE, "h(w = 10, 20)", "size", "h(size = 10, 20)"),
        (EXAMPLE, "h(20, w = 10)", "size", "h(20, size = 10)"),
        (
            EXAMPLE,
            "h(1, height = 2, wi = 3, 4)",
            "size",
            "h(1, height = 2, size = 3, 4)",
        ),
        // Oak writes the full new name even when the old spelling still matches.
        (EXAMPLE, "h(w = 10)", "wide", "h(wide = 10)"),
        (EXAMPLE, "h(width = 10)", "width_cm", "h(width_cm = 10)"),
        // If the abbreviation is the new name, even a raw string can stay.
        (EXAMPLE, "h(wid = 10)", "wid", "h(wid = 10)"),
        (EXAMPLE, "h(r\"(wid)\" = 10)", "wid", "h(r\"(wid)\" = 10)"),
        // Quotes stay, and an identifier gets backticks only if needed.
        (EXAMPLE, "h('width' = 10)", "size", "h('size' = 10)"),
        (EXAMPLE, "h(\"w\" = 10)", "size", "h(\"size\" = 10)"),
        (EXAMPLE, "h(`width` = 10)", "size", "h(size = 10)"),
        (EXAMPLE, r"h('\x77idth' = 10)", "size", "h('size' = 10)"),
        (
            EXAMPLE,
            "h(width = 1); h('width' = 2)",
            "new name",
            "h(`new name` = 1); h('new name' = 2)",
        ),
        (
            EXAMPLE,
            "h(width = 1); h('width' = 2)",
            "it's",
            r"h(`it's` = 1); h('it\'s' = 2)",
        ),
        (
            EXAMPLE,
            "h(width = 1); h('width' = 2)",
            "`if`",
            "h(`if` = 1); h('if' = 2)",
        ),
        (EXAMPLE, "h(width = '...')", "size", "h(size = '...')"),
        // An empty argument still names the parameter even when `42` supplies it.
        (EXAMPLE, "h(width = , 42)", "size", "h(size = , 42)"),
        (EXAMPLE, "h(w = , 42)", "size", "h(size = , 42)"),
        (EXAMPLE, "h(42, w = )", "size", "h(42, size = )"),
        (EXAMPLE, "h(width = )", "size", "h(size = )"),
        // The other name goes to `...` before and after.
        (EXAMPLE, "h(width = 4, w = 5)", "size", "h(size = 4, w = 5)"),
        (EXAMPLE, "h(w = 5, width = 4)", "wide", "h(w = 5, wide = 4)"),
        (
            EXAMPLE,
            "h(width = 4, si = 5)",
            "size",
            "h(size = 4, si = 5)",
        ),
        // `w` can abbreviate either `width` or `weight`.
        ("width, weight", "h(wi = 1, 2)", "size", "h(size = 1, 2)"),
        (
            "width, weight",
            "h(we = 1, wi = 2)",
            "size",
            "h(we = 1, size = 2)",
        ),
        (
            "width, weight",
            "h(w = 1, width = 2)",
            "size",
            "h(w = 1, size = 2)",
        ),
        ("width, height", "h(width = 1, 2)", "size", "h(size = 1, 2)"),
        // Without the exact `hue`, `h` would abbreviate both parameters.
        (
            "width, height",
            "h(width = 1, h = 2)",
            "hue",
            "h(hue = 1, h = 2)",
        ),
        // A formal after `...` takes only its exact name.
        (
            "..., width = 1",
            "h(1, width = 10)",
            "size",
            "h(1, size = 10)",
        ),
        (
            "..., width = 1",
            "h(w = 1, width = 10)",
            "size",
            "h(w = 1, size = 10)",
        ),
        // The second `width` reads a variable outside `h()`.
        (EXAMPLE, "h(width = width)", "size", "h(size = width)"),
        (
            EXAMPLE,
            "h(width = h(width = 1))",
            "size",
            "h(size = h(size = 1))",
        ),
        (
            EXAMPLE,
            "h(w = h(2, w = 1), 3)",
            "size",
            "h(size = h(2, size = 1), 3)",
        ),
        (EXAMPLE, "h(width=10)", "size", "h(size=10)"),
        (
            EXAMPLE,
            comments,
            "size",
            &comments.replace("w # two", "size # two"),
        ),
        // Forwarding `...` in one call doesn't prevent edits in another.
        (
            EXAMPLE,
            "f <- function(...) { h(...); h(width = 1) }",
            "size",
            "f <- function(...) { h(...); h(size = 1) }",
        ),
    ];
    for (formals, calls, new_name, expected) in rows {
        assert_eq!(
            (
                formals,
                calls,
                new_name,
                renamed_calls(formals, calls, new_name)
            ),
            (formals, calls, new_name, Ok(expected.to_string()))
        );
    }
}

/// `a()` might call a function that still expects `width`, so Oak can't edit
/// the call. `w` works unchanged because it abbreviates both `width` and `wide`.
#[test]
fn test_rename_keeps_a_name_when_the_function_is_uncertain() {
    let g = "g <- function(width = 1) width";
    for head in ["if (k) h else g", "if (k) h else unknown()"] {
        let calls = |argument: &str| format!("{g}; a <- {head}; a({argument})");
        assert_eq!(blocker(EXAMPLE, &calls("w = 1"), "wide"), None);
        let column = calls("").len();
        assert_eq!(
            blocker(EXAMPLE, &calls("width = 1"), "wide"),
            Some(format!("`width` to `wide`: `width =` at test.R:2:{column} would supply `...` instead of the renamed parameter."))
        );
        assert_eq!(
            blocker(EXAMPLE, &calls("width = 1"), "width_cm"),
            Some(format!("`width` to `width_cm`: `width =` at test.R:2:{column} would match the renamed parameter only partially."))
        );
        assert_eq!(
            blocker(EXAMPLE, &calls("wid = 1"), "wid"),
            Some(format!("`width` to `wid`: `wid =` at test.R:2:{column} would match the renamed parameter exactly instead of partially."))
        );
    }
}

/// `UseMethod()` and `NextMethod()` can pass an argument name on to a method.
/// In `h(width = 1)`, the method still matches `width` against its own
/// parameters even if the generic calls its parameter `wide`.
#[test]
fn test_rename_keeps_a_name_that_the_function_passes_on() {
    let rows = [
        // An alias can call `base::UseMethod()`, and a local function can hide it.
        ("", "UseMethod('h')", true),
        ("", "{ x <- 1; if (x) UseMethod('h') }", true),
        ("", "NextMethod()", true),
        ("", "base::UseMethod('h')", true),
        ("", "(UseMethod)('h')", true),
        ("", "'UseMethod'('h')", true),
        ("u <- UseMethod", "u('h')", true),
        ("", "{ u <- UseMethod; u('h') }", true),
        ("`%u%` <- UseMethod", "`%u%`('h')", true),
        ("", "{ u <- if (k) UseMethod else print; u('h') }", true),
        ("UseMethod <- 1", "UseMethod('h')", true),
        ("UseMethod <- function(x) x", "UseMethod('h')", false),
        ("", "{ UseMethod <- function(x) x; UseMethod('h') }", false),
        ("", "other::UseMethod('h')", false),
        // Only calls that Oak analyzes and that run in the frame of `h()` count.
        ("", "print(UseMethod('h'))", true),
        // `on.exit()` runs its argument in the frame of `h()`.
        ("", "on.exit(UseMethod('h'))", true),
        ("u <- UseMethod", "on.exit(u('h'))", true),
        ("", "on.exit(local(UseMethod('h')))", false),
        ("", "quote(UseMethod('h'))", false),
        ("", "{ g <- function(x) UseMethod('g'); g(width) }", false),
        ("", "{ f <- UseMethod; width }", false),
        // `local()` evaluates its argument in a separate environment.
        ("", "local(UseMethod('h'))", false),
        ("", "width", false),
    ];
    let loses =
        "Can't rename `width` to `wide`: `width =` at test.R:3:3 would supply `...` instead of the renamed parameter.";
    for (setup, body, forwards) in rows {
        for function in [
            format!("function(width, ...) {body}"),
            format!("function(width, ..., y = {body}) y"),
        ] {
            // If `h()` may forward its arguments, Oak must leave `w` alone
            // and refuse the rename for `width`.
            for (argument, kept) in [
                ("w = 1", Ok("w = 1")),
                ("width = 1", Err(loses.to_string())),
            ] {
                let source = |function: &str, argument: &str| {
                    format!("{setup}\nh <- {function}\nh({argument})\n")
                };
                let mut db = OakDatabase::new();
                let text = source(&function, argument);
                let file = upsert(&mut db, "test.R", &text);
                let formal = text.find("width").unwrap();
                let cursor = TextRange::at(TextSize::from(formal as u32), TextSize::from(5));
                let expected = match forwards {
                    true => kept,
                    false => Ok("wide = 1"),
                };
                let expected = expected
                    .map(|argument| vec![source(&function.replace("width", "wide"), argument)]);
                assert_eq!(
                    (
                        &function,
                        argument,
                        renamed(&db, &[file], file, cursor, "wide")
                    ),
                    (&function, argument, expected)
                );
            }
        }
    }
}

#[test]
fn test_rename_refuses_an_argument_name_it_cannot_write() {
    let raw = "Can't rename: the symbol at test.R:2:3 is written as a raw string (`r\"(width)\"`).";
    let special = |old: &str| {
        format!("Can't rename `{old}` to `size`: Oak can't rewrite the argument name at test.R:2:3, which is written as a special token.")
    };
    let rows = [
        ("width", "width", "r\"(width)\"", Err(raw.to_string())),
        ("`NULL`", "NULL", "NULL", Err(special("NULL"))),
        ("NULLs", "NULLs", "NULL", Err(special("NULLs"))),
        ("..1st", "..1st", "..1", Err(special("..1st"))),
        ("...x", "...x", "...", Err(special("...x"))),
        // Backticks and quotes make these ordinary names.
        ("`NULL`", "NULL", "`NULL`", Ok("size")),
        ("`NULL`", "NULL", "'NULL'", Ok("'size'")),
        ("..1st", "..1st", "'..1'", Ok("'size'")),
    ];
    for (formal, name, argument, expected) in rows {
        let mut db = OakDatabase::new();
        let source = |formal: &str, argument: &str| {
            format!("h <- function({formal}) 1\nh({argument} = 10)\n")
        };
        let file = upsert(&mut db, "test.R", &source(formal, argument));
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(name.len() as u32));
        let expected = expected.map(|argument| vec![source("size", argument)]);
        assert_eq!(
            (
                formal,
                argument,
                renamed(&db, &[file], file, cursor, "size")
            ),
            (formal, argument, expected)
        );
    }
}

/// Rows of formals, a call at line 2, the new name and the reason to refuse.
/// In these rows, a successful rename leaves the call unchanged. Oak refuses
/// if the rename changes a match, even from partial to exact, or if Oak can't
/// check the definition or call.
#[test]
fn test_rename_compares_the_whole_match() {
    let gains = "would supply the renamed parameter instead of `...`.";
    let loses = "would supply `...` instead of the renamed parameter.";
    let taken = "would name a parameter that already has an argument.";
    let incomplete =
        "Oak can't read all the parameters of the function of the parameter at test.R:1:15.";
    let rows: &[(&str, &str, &str, Option<String>)] = &[
        // An argument that went to `...` can now match the renamed parameter.
        (EXAMPLE, "h(size = 10)", "size", Some(format!("`size =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h(si = 10)", "size", Some(format!("`si =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h(width = 1, size = 2)", "size", Some(format!("`size =` at test.R:2:14 {taken}"))),
        (EXAMPLE, "h(size = 2, w = 1)", "size", Some(format!("`size =` at test.R:2:3 {gains}"))),
        (EXAMPLE, "h(wid = 10)", "width", None),
        // R rejects both duplicate exact matches and competing abbreviations.
        (EXAMPLE, "h(w = 1, wi = 2)", "size", Some(format!("`w =` at test.R:2:3 {loses}"))),
        (
            EXAMPLE,
            "h(w = 1, wi = 2)",
            "wide",
            Some("R rejects the arguments of the call at test.R:2:1, so Oak can't check it.".to_string()),
        ),
        (EXAMPLE, "h(width = 1, width = 2)", "size", Some(format!("`width =` at test.R:2:3 {loses}"))),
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
        ("..., width = 1", "h(size = 10)", "size", Some(format!("`size =` at test.R:2:3 {gains}"))),
        // R rejects an empty name, but not an empty value.
        (EXAMPLE, "h('' = 10)", "size", Some("the argument at test.R:2:3 has an empty name.".to_string())),
        (EXAMPLE, "h(1, `` = 10)", "size", Some("the argument at test.R:2:6 has an empty name.".to_string())),
        (EXAMPLE, "h(r\"()\" = 10)", "size", Some("the argument at test.R:2:3 has an empty name.".to_string())),
        (EXAMPLE, "h(1, )", "size", None),
        (EXAMPLE, "h(height = )", "size", None),
        // Oak doesn't decode the escapes of a backticked name.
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
/// can match differently. Oak never edits the other argument names in that
/// call. It says "could" because it checks those arguments as if `...`
/// were empty.
#[test]
fn test_rename_checks_the_arguments_beside_dots() {
    let ambiguous = "width, weight, ...";
    let set = "could abbreviate a different set of parameters.";
    let gains = "could supply the renamed parameter instead of `...`.";
    let loses = "could supply `...` instead of the renamed parameter.";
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
        (EXAMPLE, "'...' |> h(size = _)", "size", Some("`size =` at test.R:2:31 would supply the renamed parameter instead of `...`.".to_string())),
        (EXAMPLE, "... |> h(width = `_`)", "size", Some(format!("`width =` at test.R:2:29 {loses}"))),
        // R rejects the empty name, but Oak ignores any name on forwarded
        // `...`, so it doesn't block the rename.
        (EXAMPLE, "h('' = ...)", "size", None),
        // Other arguments written in the call.
        (EXAMPLE, "h(10, ...)", "size", None),
        (EXAMPLE, "h(height = 10, ...)", "size", None),
        (EXAMPLE, "h(w = 2, ...)", "wide", None),
        (EXAMPLE, "h(width = 10, ...)", "size", Some(format!("`width =` at test.R:2:22 {loses}"))),
        (EXAMPLE, "h(w = 2, ...)", "size", Some(format!("`w =` at test.R:2:22 {loses}"))),
        (EXAMPLE, "h(..., size = 10)", "size", Some(format!("`size =` at test.R:2:27 {gains}"))),
        (EXAMPLE, "h(width = `...`, size = 3)", "size", Some(format!("`size =` at test.R:2:37 {gains}"))),
        (EXAMPLE, "h(junk = ..., w = 3)", "size", Some(format!("`w =` at test.R:2:34 {loses}"))),
        (EXAMPLE, "... |> h(width = 3)", "size", Some(format!("`width =` at test.R:2:29 {loses}"))),
        (EXAMPLE, "... |> h(w = 2)", "wide", None),
        (EXAMPLE, "... |> h(width = _, size = 3)", "size", Some(format!("`size =` at test.R:2:40 {gains}"))),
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

/// Oak checks calls that may run `h()` but edits argument names only when
/// the call head has exactly the type of `h()`.
#[test]
fn test_rename_finds_the_calls_of_the_function() {
    let rows = [
        // The value of the head decides, not its spelling.
        ("a <- h; a(width = 1)", Calls::Edited("a <- h; a(size = 1)")),
        (
            "g <- function(width) 0; a <- if (k) h else g; a(width = 1)",
            Calls::Refused("test.R:2:49"),
        ),
        (
            "if (k) h <- function(width) 0; h(width = 1)",
            Calls::Refused("test.R:2:34"),
        ),
        (
            "g <- function(width = 1, height = 2, ...) 0; g(width = 1)",
            Calls::Same,
        ),
        (
            "local({ h <- function(width) 0; h(width = 1) })",
            Calls::Same,
        ),
        ("f <- function(h) h(width = 1)", Calls::Same),
        ("unknown(width = 1)", Calls::Same),
        (
            "a <- if (k) h else unknown(); a(width = 1)",
            Calls::Refused("test.R:2:33"),
        ),
        // Heads that aren't a bare name.
        ("(h)(width = 1)", Calls::Edited("(h)(size = 1)")),
        ("'h'(width = 1)", Calls::Edited("'h'(size = 1)")),
        (
            "f <- function() ((h))(width = 1)",
            Calls::Edited("f <- function() ((h))(size = 1)"),
        ),
        ("h(1)(width = 1)", Calls::Same),
        ("env$h(width = 1)", Calls::Same),
        // A nested call can block the rename even if an earlier call is editable.
        ("print(h(width = 1))", Calls::Edited("print(h(size = 1))")),
        (
            "f <- function(a = h(width = 1)) a",
            Calls::Edited("f <- function(a = h(size = 1)) a"),
        ),
        ("local(h(width = 1))", Calls::Edited("local(h(size = 1))")),
        (
            "h(width = 1); h(2, h(size = 3)); h(size = 4)",
            Calls::Refused("test.R:2:22"),
        ),
        ("print(width = h(1))", Calls::Same),
        // Value uses.
        (
            "is.function(h); lapply(1, h); list(width = h); h",
            Calls::Same,
        ),
        // Oak doesn't see the calls to `h()` that these functions make.
        (
            "do.call(h, list(width = 1)); lapply(1, h, width = 1)",
            Calls::Same,
        ),
        // Captured code counts only in a hole or where a known call evaluates it.
        ("quote(h(width = 1))", Calls::Same),
        ("substitute(h(width = 1, ...))", Calls::Same),
        (
            "bquote(.(h(width = 1)))",
            Calls::Edited("bquote(.(h(size = 1)))"),
        ),
        (
            "bquote(h(width = .(h(width = 1))))",
            Calls::Edited("bquote(h(width = .(h(size = 1))))"),
        ),
        (
            "bquote(h(width = .(h(size = 1))))",
            Calls::Refused("test.R:2:22"),
        ),
        (
            "eval(quote(h(width = 1)))",
            Calls::Edited("eval(quote(h(size = 1)))"),
        ),
        // Arguments that Oak can't read.
        ("h(1", Calls::Refused("test.R:2:1")),
        ("h(1 2)", Calls::Refused("test.R:2:1")),
        ("h(1 = 2)", Calls::Refused("test.R:2:1")),
        ("h(= 2)", Calls::Refused("test.R:2:1")),
        ("h(width = 1, 2 3)", Calls::Refused("test.R:2:1")),
        ("unknown(1", Calls::Same),
        // When Oak can place the input, it checks the stage like an
        // ordinary call.
        ("obj |> h(height = 2)", Calls::Same),
        ("1 |> h(junk = _)", Calls::Same),
        ("1 |> h(width = 2)", Calls::Edited("1 |> h(size = 2)")),
        ("1 |> h(width = _)", Calls::Edited("1 |> h(size = _)")),
        // Oak doesn't know where these inputs go, and doesn't check the calls
        // that an assignment modifies.
        ("1 |> h(_, width = 2)", Calls::Refused("test.R:2:11")),
        ("1 %>% h(width = 2)", Calls::Refused("test.R:2:9")),
        ("1 %>% h(size = 2)", Calls::Refused("test.R:2:9")),
        ("1 %>% h(height = 2)", Calls::Same),
        (
            "h(width = 1) |> print()",
            Calls::Edited("h(size = 1) |> print()"),
        ),
        ("h(obj)[1] <- 3", Calls::Same),
        // R only calls `h<-` here. Oak records a use of `h`, so the refusal is
        // conservative.
        ("h(obj, width = 2) <- 3", Calls::Refused("test.R:2:8")),
        ("h(obj, width = 2)[1] <- 3", Calls::Refused("test.R:2:8")),
        (
            "names(h(obj, width = 2)$a) <- 3",
            Calls::Refused("test.R:2:14"),
        ),
        ("3 -> h(obj, width = 2)[1]", Calls::Refused("test.R:2:13")),
        (
            "obj[h(width = 2)] <- 3",
            Calls::Edited("obj[h(size = 2)] <- 3"),
        ),
        ("obj <- h(width = 2)", Calls::Edited("obj <- h(size = 2)")),
        // The operator is called by name.
        ("`<-`(h(obj, width = 2), 3)", Calls::Refused("test.R:2:13")),
        (
            "base::`<-`(h(obj, width = 2)[1], 3)",
            Calls::Refused("test.R:2:19"),
        ),
        ("`<-`(h(obj, height = 2), 3)", Calls::Same),
        (
            "`<-`(obj, h(width = 2))",
            Calls::Edited("`<-`(obj, h(size = 2))"),
        ),
        (
            "`<-`(obj[h(width = 2)], 3)",
            Calls::Edited("`<-`(obj[h(size = 2)], 3)"),
        ),
        // A pipe can supply the first operand of what an assignment modifies.
        (
            "h(obj, width = 2) |> names() <- 'a'",
            Calls::Refused("test.R:2:8"),
        ),
        (
            "h(obj, width = 2) |> _[1] <- 3",
            Calls::Refused("test.R:2:8"),
        ),
        (
            "h(obj, width = 2) |> base::`<-`(3)",
            Calls::Refused("test.R:2:8"),
        ),
        (
            "obj |> take(h(z, width = 2), i = _) <- 3",
            Calls::Refused("test.R:2:18"),
        ),
        (
            "h(obj, width = 2) |> take(z, i = _) <- 3",
            Calls::Edited("h(obj, size = 2) |> take(z, i = _) <- 3"),
        ),
    ];
    for (calls, expected) in rows {
        let actual = renamed_calls(EXAMPLE, calls, "size").map_err(|reason| refused_at(&reason));
        assert_eq!((calls, actual), (calls, expected.of(calls)));
    }

    assert_eq!(
        blocker(EXAMPLE, "1 %>% h(width = 2)", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:9 is in a pipe stage, which can receive arguments that aren't written in the call.")
    );
    assert_eq!(
        blocker(EXAMPLE, "h(obj, width = 2)[1] <- 3", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:8 is in the target of an assignment, which Oak doesn't check.")
    );
    // `<-` can also be a function that evaluates its arguments.
    assert_eq!(
        blocker(EXAMPLE, "`<-`(h(obj, width = 2), 3)", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:13 may be in the target of an assignment, which Oak doesn't check.")
    );
    assert_eq!(
        blocker(EXAMPLE, "h(1", "size").as_deref(),
        Some("`width` to `size`: Oak can't read the arguments of the call at test.R:2:1.")
    );
}

/// Known gap. `h()` evaluates its own call again as a call to `other()`, which
/// still has the parameter `width`. Oak should refuse because the result changes
/// from 10 to 1. The new name is harmless if `h()` only records its call.
///
/// `match.call()` names the positional argument, so even `h(10)` changes
/// from 10 to 1 without an edit to the call. With `sys.call()`, the argument
/// stays positional and `h(10)` still returns 10.
#[test]
fn test_rename_ignores_a_call_that_the_function_evaluates_again_is_a_known_gap() {
    for (reader, argument) in [
        ("match.call()", "width = 10"),
        ("match.call()", "10"),
        ("sys.call()", "width = 10"),
    ] {
        for (wrapper, callee) in [("", "h"), ("relay <- function(...) h(...)\n", "relay")] {
            let source = |formal: &str| {
                let argument = argument.replace("width", formal);
                format!("h <- function({formal} = 1, ...) {{ call <- {reader}; call[[1]] <- quote(other); eval(call, parent.frame()) }}\nother <- function(width = 1, ...) width\n{wrapper}{callee}({argument})\n")
            };
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &source("width"));
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
            assert_eq!(
                renamed(&db, &[file], file, cursor, "size"),
                Ok(vec![source("size")])
            );
        }
    }
}

/// Only the anonymous function's own call can need an edit. The same
/// argument name in a separate call to `h()` doesn't refer to its parameter.
#[test]
fn test_rename_edits_an_immediately_called_literal() {
    for (source, expected) in [
        (
            "(function(width) width)(width = 1)\n",
            "(function(size) size)(size = 1)\n",
        ),
        (
            "(function(width) width)(1); h(width = 1)\n",
            "(function(size) size)(1); h(width = 1)\n",
        ),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        for cursor in [10, 17] {
            let cursor = TextRange::at(TextSize::from(cursor), TextSize::from(5));
            assert_eq!(
                renamed(&db, &[file], file, cursor, "size"),
                Ok(vec![expected.to_string()])
            );
        }
    }
}

/// In `h(w = width)`, `w` names the argument and `width` reads the parameter.
/// A recursive call needs both edits.
#[test]
fn test_rename_edits_a_recursive_call() {
    for (source, expected) in [
        (
            "h <- function(width) h(width = width - 1)\n",
            "h <- function(size) h(size = size - 1)\n",
        ),
        (
            "h <- function(width, k = h(w = width)) width\n",
            "h <- function(size, k = h(size = size)) size\n",
        ),
        (
            "h <- function(width) h(width - 1)\n",
            "h <- function(size) h(size - 1)\n",
        ),
    ] {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        assert_eq!(
            renamed(&db, &[file], file, cursor, "size"),
            Ok(vec![expected.to_string()])
        );
    }
}

/// The sites include writes and the read in a default. Every cursor gives the
/// same edits or the same refusal. An argument name can be edited but can't
/// start a rename.
#[test]
fn test_rename_checks_callers_from_every_cursor() {
    const FUNCTION: &str = "h <- function(width, height = width, ...) {\n  if (k) width <- width + 1\n  g <- function() width <<- 2\n  width\n}\n";
    let refusal = "Can't rename `width` to `size`: `size =` at test.R:7:14 would name a parameter that already has an argument.";
    for (calls, expected) in [
        ("h(1, height = 2)\n", Ok("h(1, height = 2)\n")),
        (
            "h(1)\nh(width = 1, 2)\nh(w = 1)\n",
            Ok("h(1)\nh(size = 1, 2)\nh(size = 1)\n"),
        ),
        ("h(width = 1)\nh(width = 1, size = 2)\n", Err(refusal)),
    ] {
        let mut db = OakDatabase::new();
        let source = format!("{FUNCTION}{calls}");
        let file = upsert(&mut db, "test.R", &source);
        let sites: Vec<_> = FUNCTION
            .match_indices("width")
            .map(|(start, _)| TextRange::at(TextSize::from(start as u32), TextSize::from(5)))
            .collect();
        assert_eq!(sites.len(), 6);
        let expected = expected
            .map(|calls| vec![format!("{}{calls}", FUNCTION.replace("width", "size"))])
            .map_err(str::to_string);
        for &site in &sites {
            assert_eq!(renamed(&db, &[file], file, site, "size"), expected);
            // The client can still ask for a new name.
            assert!(prepare_rename(&db, file, site.start()).unwrap().is_some());
        }

        for (start, _) in source.match_indices("(width =") {
            let name = TextRange::at(TextSize::from(start as u32 + 1), TextSize::from(5));
            assert_eq!(prepare_rename(&db, file, name.start()).unwrap(), None);
            assert!(rename(&db, file, name.start(), "size").is_err());
            assert_eq!(find_references(&db, file, name.start(), true), []);
        }
        let references = find_references(&db, file, sites[0].start(), true);
        // References include the formal, its reads and the argument names, but
        // not the later writes that rename also edits. A refused rename doesn't
        // hide the argument names.
        let mut expected = vec![sites[0], sites[1], sites[3], sites[5]];
        for (start, _) in calls.match_indices("(w") {
            let name = calls[start + 1..].split(' ').next().unwrap();
            let start = TextSize::of(FUNCTION) + TextSize::from(start as u32 + 1);
            expected.push(TextRange::at(start, TextSize::of(name)));
        }
        assert_eq!(ranges(&references), expected);
    }
}

/// Edits start with the cursor's file, followed by the other files in URL
/// order. A refusal reports the first blocking call in URL order, regardless
/// of the cursor, and returns no edits.
#[test]
fn test_rename_edits_callers_in_other_files() {
    let mut db = OakDatabase::new();
    let main = upsert(
        &mut db,
        "main.R",
        "h <- function(width) width\nh(width = 1)\n",
    );
    let second = upsert(&mut db, "b.R", "source('main.R')\nh(w = 2)\nh(width = 3)\n");
    let first = upsert(&mut db, "a.R", "source('main.R')\nh(width = 4)\n");
    let other = upsert(&mut db, "c.R", "h <- function(width) 0\nh(width = 5)\n");
    place_in_workspace_scripts(&mut db, vec![main, second, first, other]);
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    let site = |start: u32, len: u32| TextRange::at(TextSize::from(start), TextSize::from(len));

    assert_eq!(
        answer(&db, main, cursor, "size"),
        Ok(vec![
            (main, cursor),
            (main, site(21, 5)),
            (main, site(29, 5)),
            (first, site(19, 5)),
            (second, site(19, 1)),
            (second, site(28, 5)),
        ])
    );
    assert_eq!(
        renamed(&db, &[main, first, second], main, cursor, "size"),
        Ok(vec![
            "h <- function(size) size\nh(size = 1)\n".to_string(),
            "source('main.R')\nh(size = 4)\n".to_string(),
            "source('main.R')\nh(size = 2)\nh(size = 3)\n".to_string(),
        ])
    );

    let refusal = |location: &str| {
        Err(format!("Can't rename `width` to `size`: `width =` at {location} would not match any parameter."))
    };
    // `mixed()` might call `identity()`, so Oak can't edit `width =`.
    let mixed = "source('main.R')\nmixed <- if (k) h else identity\nmixed(width = 2)\n";
    second
        .set_source_text_override(&mut db)
        .to(Some(mixed.to_string()));
    assert_eq!(answer(&db, main, cursor, "size"), refusal("b.R:3:7"));

    first
        .set_source_text_override(&mut db)
        .to(Some(mixed.to_string()));
    assert_eq!(answer(&db, main, cursor, "size"), refusal("a.R:3:7"));
}

/// If `quote()` resolves to `base::quote()` on either invocation of `f()`,
/// editing the argument name also changes the captured expression.
#[test]
fn test_rename_refuses_an_argument_name_that_an_evaluation_may_capture() {
    for (first, second, captured) in [
        ("", "quote <- identity", true),
        ("quote <- identity", "quote <- 1L", true),
        ("quote <- identity", "quote <- function(x) x", false),
    ] {
        for name in ["width", "w"] {
            let mut db = OakDatabase::new();
            let source = |formal: &str, argument: &str| {
                format!("h <- function({formal}) 1\n{first}\nf <- function() quote(h({argument}))\nf()\n{second}\nf()\n")
            };
            let file = upsert(&mut db, "test.R", &source("width", &format!("{name} = 1")));
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
            let expected = match captured {
                true => Err(format!("Can't rename: `{name}` at test.R:3:25 may be captured as code rather than evaluated, so renaming it would change the captured expression.")),
                false => Ok(vec![source("size", "size = 1")]),
            };
            assert_eq!(renamed(&db, &[file], file, cursor, "size"), expected);
        }
    }
}

/// In `bquote(.(y) + h(width = 5))`, `base::bquote()` captures the call to
/// `h()`, but `identity()` evaluates it. When the two calls to `f()` use
/// different definitions of `bquote()`, Oak should refuse the rename.
///
/// Instead, if capture comes first, Oak leaves `width = 5` unchanged.
/// The argument goes to `...` and `size` takes its default of 0. If
/// evaluation comes first, Oak edits the argument name and changes the
/// captured expression.
///
/// Inside the hole, both functions evaluate the call to `h()`, so the
/// edit is correct. Without a hole, Oak refuses the rename in either order.
#[test]
fn test_rename_of_an_argument_name_beside_a_hole_is_a_known_gap() {
    let capture_first = ("", "bquote <- identity");
    let evaluation_first = ("bquote <- identity", "bquote <- 1L");
    let refusal = "Can't rename: `width` at test.R:5:26 may be captured as code rather than evaluated, so renaming it would change the captured expression.";
    let kept = ".(y) + h(width = 5)";
    let edited = ".(y) + h(size = 5)";
    for ((first, second), body, expected) in [
        (capture_first, kept, Ok(kept)),
        (evaluation_first, kept, Ok(edited)),
        (
            capture_first,
            ".(y + h(width = 5))",
            Ok(".(y + h(size = 5))"),
        ),
        (
            evaluation_first,
            ".(y + h(width = 5))",
            Ok(".(y + h(size = 5))"),
        ),
        (capture_first, "h(width = 5)", Err(refusal)),
        (evaluation_first, "h(width = 5)", Err(refusal)),
    ] {
        let mut db = OakDatabase::new();
        let source = |formal: &str, body: &str| {
            format!("h <- function({formal} = 0, ...) {formal}\n. <- identity\ny <- 1L\n{first}\nf <- function() bquote({body})\nf()\n{second}\nf()\n")
        };
        let file = upsert(&mut db, "test.R", &source("width", body));
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        let expected = expected
            .map(|body| vec![source("size", body)])
            .map_err(str::to_string);
        assert_eq!(
            (first, renamed(&db, &[file], file, cursor, "size")),
            (first, expected)
        );
    }
}

/// Oak renames `width` in the first definition of `h()` and incorrectly
/// edits `h(width = 5)` too. R either captures that call as code or calls
/// a different function. Oak should leave the argument name unchanged.
#[test]
fn test_rename_edits_a_call_of_another_function_is_a_known_gap() {
    let rows = [
        // The scan doesn't know that `hold()` is `quote()`, so it analyzes the
        // captured call.
        ("hold <- base::quote", "hold(h(width = 5))"),
        // R reads the name as `h`, so the call runs this second function.
        (r"`\x68` <- function(width = 2, ...) width", "h(width = 5)"),
        // R evaluates the default when the body reads `x`, after the body has
        // assigned another `h()`. The scan resolves the default first.
        (
            "",
            "f <- function(x = h(width = 5)) { h <- function(width = 3, ...) width; x }; f()",
        ),
    ];
    for (setup, call) in rows {
        let mut db = OakDatabase::new();
        let source = |formal: &str, call: &str| {
            format!("h <- function({formal} = 1, ...) 1\n{setup}\n{call}\n")
        };
        let file = upsert(&mut db, "test.R", &source("width", call));
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        let edited = call.replacen("width", "size", 1);
        assert_eq!(
            renamed(&db, &[file], file, cursor, "size"),
            Ok(vec![source("size", &edited)])
        );
    }
}

/// Oak edits `h(0, width = 5)` because it doesn't know that `%u%` is
/// `UseMethod()`. The method then gets `size = 5`, which matches its own
/// parameter `size`, and returns 1 instead of 5. Oak should leave the argument
/// name unchanged and refuse, as it does for `` `%u%`("h", x) ``.
#[test]
fn test_rename_edits_a_call_of_a_generic_with_an_operator_is_a_known_gap() {
    let source = |formal: &str, body: &str| {
        format!(
            "h <- function(x, {formal}, ...) {body}
`%u%` <- UseMethod
h.default <- function(x, size = 1, width = 1, ...) width
h(0, {formal} = 5)
"
        )
    };
    let operator = r#""h" %u% x"#;
    let call = r#"`%u%`("h", x)"#;
    let refused = "Can't rename `width` to `size`: `width =` at test.R:4:6 would supply `...` instead of the renamed parameter.";
    let rows = [
        (operator, Ok(vec![source("size", operator)])),
        (call, Err(refused.to_string())),
    ];
    for (body, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source("width", body));
        let cursor = TextRange::at(TextSize::from(17), TextSize::from(5));
        assert_eq!(renamed(&db, &[file], file, cursor, "size"), expected);
    }
}

/// The renamed parameter hides the variable `size` that the body reads, so
/// both calls would return 10 instead of 15.
#[test]
fn test_rename_refuses_a_new_name_that_the_function_reads() {
    for call in ["h(width = 5)", "h(5)"] {
        let source = format!("h <- function(width) width + size\nsize <- 10\n{call}\n");
        let expected = "Can't rename `width` to `size`: `size` at test.R:1:30 would refer to the renamed variable at test.R:1:15.";
        assert_eq!(
            (call, from_each_variable(&source)),
            (call, Err(expected.to_string()))
        );
    }

    // In `size <- size + 1`, the right side still reads the earlier `size`.
    assert_eq!(
        from_each_variable("h <- function() {\n  size <- 8\n  width <- size + 1\n  width\n}\n"),
        Ok("h <- function() {\n  size <- 8\n  size <- size + 1\n  size\n}\n".to_string())
    );
}

/// After the rename, the read of `width` would get 8 instead of 5, either
/// from a later assignment or from the inner function's parameter.
#[test]
fn test_rename_refuses_a_new_name_that_hides_the_parameter() {
    for (source, expected) in [
        (
            "h <- function(width) {\n  size <- 8\n  width\n}\nh(5)\n",
            "Can't rename `width` to `size`: `width` at test.R:3:3 would refer to `size` at test.R:2:3.",
        ),
        (
            "h <- function(width) {\n  f <- function(size) width + size\n  f(8)\n}\nh(width = 5)\n",
            "Can't rename `width` to `size`: `width` at test.R:2:23 would refer to `size` at test.R:2:17.",
        ),
    ] {
        assert_eq!(
            (source, from_each_variable(source)),
            (source, Err(expected.to_string()))
        );
    }

    // The renamed read comes before the body binds `size`.
    assert_eq!(
        from_each_variable("h <- function(width) {\n  size <- width + 1\n  size\n}\nh(5)\n"),
        Ok("h <- function(size) {\n  size <- size + 1\n  size\n}\nh(5)\n".to_string())
    );
}

/// Rename `width` to `size` from each `width` in `source` that isn't an
/// argument name. All must give the same text or the same error.
fn from_each_variable(source: &str) -> Result<String, String> {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let mut answers: Vec<_> = source
        .match_indices("width")
        .filter(|(start, _)| !source[*start..].starts_with("width = "))
        .map(|(start, _)| {
            let cursor = TextRange::at(TextSize::from(start as u32), TextSize::from(5));
            renamed(&db, &[file], file, cursor, "size").map(|texts| texts.concat())
        })
        .collect();
    let Some(answer) = answers.pop() else {
        panic!("no variable `width` in `{source}`");
    };
    assert!(answers.iter().all(|other| *other == answer));
    answer
}

/// Oak skips a reload of `caller.R`. That blocks the whole rename if it
/// would edit `caller.R`, but a positional call needs no edit.
#[test]
fn test_rename_refuses_a_caller_beside_a_skipped_reload() {
    let reload = "setHook(\"x\", function(...) source(\"caller.R\"))\n";
    for (call, expected) in [
        (
            "pkg::h(width = 1)\n",
            Some("Can't rename: the edit touches caller.R, which can be affected by a reload at caller.R:2:28 that Oak skipped. Oak may have missed what the reload changes and which definitions the reloaded code reads.".to_string()),
        ),
        ("pkg::h(1)\n", None),
    ] {
        let mut db = OakDatabase::new();
        let caller = upsert(&mut db, "caller.R", &format!("{call}{reload}"));
        place_in_workspace_scripts(&mut db, vec![caller]);
        let files = add_workspace_package(&mut db, "pkg", "export(h)", &[(
            "h.R",
            "h <- function(width = 1, ...) width\n",
        )]);
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        assert_eq!(
            (call, answer(&db, files[0], cursor, "size").err()),
            (call, expected)
        );
    }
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
        ("h(width = 1)", "h(size = 1)"),
        ("h(1)", "h(1)"),
        ("pkg::h(width = 1)", "pkg::h(size = 1)"),
        ("pkg:::h(w = 1)", "pkg:::h(size = 1)"),
        ("pkg::h(1)", "pkg::h(1)"),
        ("other::h(width = 1)", "other::h(width = 1)"),
        ("quote(pkg::h(width = 1))", "quote(pkg::h(width = 1))"),
        ("bquote(pkg::h(width = 1))", "bquote(pkg::h(width = 1))"),
        (
            "bquote(.(pkg::h(width = 1)))",
            "bquote(.(pkg::h(size = 1)))",
        ),
    ];
    for (call, expected) in rows {
        files[1]
            .set_source_text_override(&mut db)
            .to(Some(format!("f <- function() {call}\n")));
        assert_eq!(
            renamed(&db, &files, files[0], cursor, "size"),
            Ok(vec![
                "h <- function(size) size\n".to_string(),
                format!("f <- function() {expected}\n"),
            ])
        );
    }
}

/// Oak ships a declaration of `withr::defer()`, which gives these heads their
/// type. The arguments still match the parameters in the source: `later` isn't
/// a parameter in the declaration. Because the declaration can represent
/// several functions, Oak checks these calls without editing them.
#[test]
fn test_rename_checks_callers_of_a_package_with_a_shipped_declaration() {
    let rows = [
        ("library(withr)\ndefer(1, later = 2)\n", "prio", true),
        ("library(withr)\ndefer(1, 2)\n", "prio", false),
        ("withr::defer(1, later = 2)\n", "prio", true),
        ("withr:::defer(1, later = 2)\n", "prio", true),
        ("withr::defer(1, prio = 2)\n", "prio", true),
        ("withr::defer(1, 2)\n", "prio", false),
        ("withr::defer(1, priority = 2)\n", "prio", false),
        ("d <- withr::defer; d(1, later = 2)\n", "prio", true),
        // The abbreviation matches before and after.
        ("withr::defer(1, l = 2)\n", "late", false),
        // One of the values is unknown.
        (
            "d <- if (k) withr::defer else unknown(); d(1, later = 2)\n",
            "prio",
            true,
        ),
        // Other functions.
        ("withr::with_dir(1, later = 2)\n", "prio", false),
        (
            "defer <- function(later) 1; defer(later = 2)\n",
            "prio",
            false,
        ),
    ];
    for (source, new_name, refused) in rows {
        let mut db = OakDatabase::new();
        let script = upsert(&mut db, "script.R", source);
        place_in_workspace_scripts(&mut db, vec![script]);
        let files = add_workspace_package(&mut db, "withr", "export(defer, with_dir)", &[
            ("defer.R", "defer <- function(expr, later = 1, ...) expr\n"),
            ("with.R", "with_dir <- function(new, code) code\nf <- function() {\n  defer <- function(later) 1\n  defer(1)\n}\n"),
        ]);
        let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
        let actual = renamed(&db, &[script, files[0]], files[0], cursor, new_name);
        assert_eq!(
            (source, actual.ok().map(|texts| texts[0].clone())),
            (source, (!refused).then(|| source.to_string()))
        );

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
            let actual = renamed(&db, &[script, donor[0]], donor[0], cursor, "size");
            assert_eq!(
                (
                    source,
                    namespace,
                    installed,
                    actual.ok().map(|texts| texts[0].clone())
                ),
                (
                    source,
                    namespace,
                    installed,
                    (!refused).then(|| source.to_string())
                )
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
        let callers = |db: &OakDatabase| {
            scripts.map(|script| {
                renamed(db, &[caller, script], script, cursor, "size")
                    .map(|texts| texts[0].clone())
                    .map_err(|reason| refused_at(&reason))
            })
        };
        let same = Ok(call.clone());
        // The shipped declaration identifies `withr::defer()` but doesn't
        // tell Oak which definition the call uses.
        let concerned = match package {
            "withr" => Err("caller.R:1:17".to_string()),
            _ => Ok(call.replace("width", "size")),
        };
        assert_eq!(callers(&db), [concerned.clone(), same.clone()]);

        // Both scripts define the same signature, so only the sites change.
        let load = source(scripts[1], &db);
        files[0].set_source_text_override(&mut db).to(Some(load));
        assert_eq!(callers(&db), [same.clone(), concerned]);

        let own = "defer <- function(expr, width) 1\n".to_string();
        files[0].set_source_text_override(&mut db).to(Some(own));
        assert_eq!(callers(&db), [same.clone(), same]);
    }
}

/// `g()` runs later, when `library(pkg)` may not have run. Lookup keeps `h()`
/// as a place to navigate to, but gives the call an unknown type.
#[test]
#[ignore = "a call in a function has an unknown type when `library()` may not have run"]
fn test_rename_checks_a_caller_after_a_conditional_attach() {
    for source in [
        "if (k) library(pkg)\ng <- function() h(1, width = 10)\ng()\n",
        "f <- function() library(pkg)\ng <- function() h(1, width = 10)\nf()\ng()\n",
    ] {
        assert_ne!(attached_caller(source), Ok(source.to_string()));
    }
}

/// If `library(pkg)` might not run, Oak can't assume `h()` calls `pkg::h()`.
#[test]
fn test_rename_checks_a_caller_after_an_attach() {
    for (source, expected) in [
        (
            "if (k) library(pkg)\nh(1, width = 10)\n",
            Calls::Refused("script.R:2:6"),
        ),
        (
            "library(pkg)\ng <- function() h(1, width = 10)\n",
            Calls::Edited("library(pkg)\ng <- function() h(1, size = 10)\n"),
        ),
        (
            "g <- function() { library(pkg); h(1, width = 10) }\n",
            Calls::Edited("g <- function() { library(pkg); h(1, size = 10) }\n"),
        ),
        ("if (k) library(pkg)\nh(1, 10)\n", Calls::Same),
    ] {
        assert_eq!(attached_caller(source), expected.of(source));
    }
}

/// The script after renaming `width` in `pkg::h()`, or the location of the
/// call that blocks the rename.
fn attached_caller(source: &str) -> Result<String, String> {
    let mut db = OakDatabase::new();
    let script = upsert(&mut db, "script.R", source);
    place_in_workspace_scripts(&mut db, vec![script]);
    let files = add_workspace_package(&mut db, "pkg", "export(h)", &[(
        "h.R",
        "h <- function(expr, width = 1, ...) width\n",
    )]);
    let cursor = TextRange::at(TextSize::from(20), TextSize::from(5));
    renamed(&db, &[script, files[0]], files[0], cursor, "size")
        .map(|texts| texts[0].clone())
        .map_err(|reason| refused_at(&reason))
}

/// Oak follows this alias in a script, but not from an exported binding to the
/// function. The call has an unknown type for `front`. For `withr` it has the
/// type of the shipped declaration, which stands for no function here.
#[test]
#[ignore = "package lookup doesn't follow a binding whose value isn't a function literal"]
fn test_rename_checks_callers_of_an_aliased_export() {
    let text = "impl <- function(expr, width = 1, ...) width\ndefer <- impl\n";
    let cursor = TextRange::at(TextSize::from(23), TextSize::from(5));
    let concerns_caller = |db: &OakDatabase, file: File, caller: File| {
        edits(db, file, cursor, "size")
            .map_or(true, |edits| edits.iter().any(|edit| edit.file == caller))
    };

    for package in ["withr", "front"] {
        let mut db = OakDatabase::new();
        let call = format!("{package}::defer(1, width = 10)\n");
        let caller = upsert(&mut db, "caller.R", &call);
        place_in_workspace_scripts(&mut db, vec![caller]);
        let files = add_workspace_package(&mut db, package, "export(defer)", &[("a.R", text)]);
        assert!(concerns_caller(&db, files[0], caller));
    }
}

/// Callers inside the package itself, in `R/` and in `tests/testthat/`.
#[test]
fn test_rename_checks_callers_in_the_package() {
    for package in ["withr", "pkg"] {
        for (call, expected) in [
            ("defer(1, width = 10)", "defer(1, size = 10)"),
            ("defer(1, 10)", "defer(1, 10)"),
        ] {
            for in_tests in [false, true] {
                let mut db = OakDatabase::new();
                let user = format!("g <- function() {call}\n");
                let user = if in_tests { "" } else { user.as_str() };
                let mut files = add_workspace_package(&mut db, package, "export(defer)", &[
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
                    files[1] = test;
                }
                let cursor = TextRange::at(TextSize::from(24), TextSize::from(5));
                let expected = match in_tests {
                    true => format!("{expected}\n"),
                    false => format!("g <- function() {expected}\n"),
                };
                assert_eq!(
                    renamed(&db, &files, files[0], cursor, "size"),
                    Ok(vec![
                        "defer <- function(expr, size = 1, ...) size\n".to_string(),
                        expected,
                    ])
                );
            }
        }
    }
}

#[test]
fn test_rename_checks_a_caller_that_sources_the_function_twice() {
    for (call, expected) in [
        ("h(1, width = 10)", "h(1, size = 10)"),
        ("h(1, 10)", "h(1, 10)"),
    ] {
        let mut db = OakDatabase::new();
        let text = "h <- function(expr, width = 1, ...) width\n";
        let helper = upsert(&mut db, "helper.R", text);
        let source = |call: &str| format!("source(\"helper.R\")\nsource(\"helper.R\")\n{call}\n");
        let script = upsert(&mut db, "script.R", &source(call));
        place_in_workspace_scripts(&mut db, vec![helper, script]);
        let cursor = TextRange::at(TextSize::from(20), TextSize::from(5));
        assert_eq!(
            renamed(&db, &[helper, script], helper, cursor, "size"),
            Ok(vec![text.replace("width", "size"), source(expected)])
        );
    }
}

#[test]
fn test_rename_checks_callers_in_other_packages() {
    let rows = [
        (
            "importFrom(pkg, h)",
            "f <- function() h(width = 1)\n",
            "f <- function() h(size = 1)\n",
        ),
        (
            "import(pkg)",
            "f <- function() h(width = 1)\n",
            "f <- function() h(size = 1)\n",
        ),
        (
            "importFrom(pkg, h)",
            "a <- (h)(width = 1)\n",
            "a <- (h)(size = 1)\n",
        ),
        (
            "",
            "a <- (pkg::h)(width = 1)\n",
            "a <- (pkg::h)(size = 1)\n",
        ),
        (
            "",
            "f <- function() h(width = 1)\n",
            "f <- function() h(width = 1)\n",
        ),
    ];
    let source = [("h.R", "h <- function(width = 1, ...) width\n")];
    for (namespace, caller, expected) in rows {
        for installed in [false, true] {
            let mut db = OakDatabase::new();
            if installed {
                add_library_package(&mut db, "pkg", "export(h)", &source);
            }
            let files = add_workspace_package(&mut db, "pkg", "export(h)", &source);
            let user = add_workspace_package(&mut db, "user", namespace, &[("user.R", caller)]);
            let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
            assert_eq!(
                renamed(&db, &[files[0], user[0]], files[0], cursor, "size"),
                Ok(vec![
                    "h <- function(size = 1, ...) size\n".to_string(),
                    expected.to_string(),
                ])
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

const RELAY: &str = "relay <- function(...) h(...)\n";
const WEIGHT: &str = "width = 1, weight = 2, ...";

/// Rows of formals of `h()`, the code after its definition, the new name of
/// `width`, and the expected code or the whole reason to refuse. `h()` is on
/// line 1. A rename from the use of `width` in its body gives the same answer.
fn check_forwarding(rows: &[(&str, &str, &str, Calls)]) {
    for (formals, calls, new_name, expected) in rows {
        let prefix = format!("`width` to `{new_name}`: ");
        let actual = renamed_calls(formals, calls, new_name)
            .map_err(|reason| reason.strip_prefix(&prefix).unwrap_or(&reason).to_string());
        assert_eq!(
            (calls, new_name, actual),
            (calls, new_name, expected.of(calls))
        );
    }
}

/// Like [`check_forwarding()`] for a whole file whose first `width` is the
/// parameter to rename. Each row gives the file, the new name, and the expected
/// file or the whole error.
fn check_files(rows: &[(&str, &str, Result<&str, &str>)]) {
    for (source, new_name, expected) in rows {
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", source);
        let start = TextSize::from(source.find("width").unwrap() as u32);
        let cursor = TextRange::at(start, TextSize::from(5));
        let actual = renamed(&db, &[file], file, cursor, new_name).map(|texts| texts.concat());
        let expected = expected.map(str::to_string).map_err(str::to_string);
        assert_eq!((source, actual), (source, expected));
    }
}

/// `relay(width = 10)` supplies `width` to `h()`, so the name to edit is the one
/// in the call to `relay()`.
#[test]
fn test_rename_edits_an_argument_that_a_wrapper_passes_on() {
    let rows = [
        ("relay(width = 10)", "size", "relay(size = 10)"),
        ("relay(w = 10, 20)", "size", "relay(size = 10, 20)"),
        ("relay(20, w = 10)", "size", "relay(20, size = 10)"),
        // Oak writes the full new name, as in a direct call.
        ("relay(w = 10)", "wide", "relay(wide = 10)"),
        ("relay(wid = 10)", "wid", "relay(wid = 10)"),
        ("relay(r\"(wid)\" = 10)", "wid", "relay(r\"(wid)\" = 10)"),
        ("relay('w' = 10)", "size", "relay('size' = 10)"),
        ("relay(`width` = 10)", "size", "relay(size = 10)"),
        (
            "relay(width = 1); relay('width' = 2)",
            "new name",
            "relay(`new name` = 1); relay('new name' = 2)",
        ),
        // The new name contains a backslash.
        (
            "relay(width = 1); relay('width' = 2)",
            r"a\n",
            r"relay(`a\\n` = 1); relay('a\\n' = 2)",
        ),
        // The name and the value are different arguments.
        ("relay(w = , 42)", "size", "relay(size = , 42)"),
        ("relay(, 42)", "size", "relay(, 42)"),
        ("relay(10, height = 2)", "size", "relay(10, height = 2)"),
        ("relay(width = 4, w = 5)", "size", "relay(size = 4, w = 5)"),
        (
            "relay(width = relay(w = 1)); relay(w = 2)",
            "size",
            "relay(size = relay(size = 1)); relay(size = 2)",
        ),
        (
            "a <- relay; a(width = 10)",
            "size",
            "a <- relay; a(size = 10)",
        ),
        (
            "h(width = 1); relay(w = 2)",
            "size",
            "h(size = 1); relay(size = 2)",
        ),
    ];
    for (calls, new_name, expected) in rows {
        assert_eq!(
            (
                calls,
                renamed_calls(EXAMPLE, &format!("{RELAY}{calls}"), new_name)
            ),
            (calls, Ok(format!("{RELAY}{expected}")))
        );
    }
}

/// Each wrapper passes its `...` to a single call of `h()`.
#[test]
fn test_rename_edits_the_calls_of_different_wrappers() {
    let rows = [
        (EXAMPLE, "relay <- function(...) { h(...) }", "w = 10"),
        (
            EXAMPLE,
            "relay <- function(...) h(height = 3, ...)",
            "w = 10",
        ),
        (
            EXAMPLE,
            "relay <- function(...) h(..., height = 3)",
            "20, w = 10",
        ),
        (EXAMPLE, "relay <- function(...) h(20, ...)", "width = 10"),
        (
            EXAMPLE,
            "relay <- function(...) h(width = ...)",
            "width = 10",
        ),
        (
            EXAMPLE,
            "g <- h; relay <- function(...) g(...)",
            "width = 10",
        ),
        (
            EXAMPLE,
            "relay <- function(debug = FALSE, ...) h(height = 20, ...)",
            "debug = TRUE, w = 10, 'red', extra = 4",
        ),
        // `sizes = 5` already supplies `sizes`, so `size = 10` goes to `...`
        // rather than abbreviating `sizes`.
        (
            EXAMPLE,
            "relay <- function(sizes = 0, ...) h(...)",
            "sizes = 5, width = 10",
        ),
        // `width = 10` leaves only `weight` for the `w` of the wrapper.
        (WEIGHT, "relay <- function(...) h(w = 3, ...)", "width = 10"),
    ];
    for (formals, relay, arguments) in rows {
        // With `size`, the `w` of the last wrapper could change its match in
        // another call.
        let new_name = if formals == WEIGHT { "wide" } else { "size" };
        let edited = match arguments.contains("width") {
            true => arguments.replace("width", new_name),
            false => arguments.replace("w =", &format!("{new_name} =")),
        };
        let calls = |arguments: &str| format!("{relay}\nrelay({arguments})");
        assert_eq!(
            renamed_calls(formals, &calls(arguments), new_name),
            Ok(calls(&edited))
        );
    }
}

/// The wrapper has a parameter that takes the new name, so the edit would keep
/// the argument from reaching `h()`.
#[test]
fn test_rename_checks_the_match_of_the_wrapper() {
    let loses = |site: &str| {
        format!("`width =` at test.R:3:7 would supply `...` instead of the renamed parameter when the call at {site} passes it on.")
    };
    let exact = loses("test.R:2:34");
    let partial = loses("test.R:2:35");
    let after = loses("test.R:2:34");
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(size = 0, ...) h(...)\nrelay(width = 10)",
            "size",
            Calls::Refused(&exact),
        ),
        (
            EXAMPLE,
            "relay <- function(sizes = 0, ...) h(...)\nrelay(width = 10)",
            "size",
            Calls::Refused(&partial),
        ),
        (
            EXAMPLE,
            "relay <- function(..., size = 0) h(...)\nrelay(width = 10)",
            "size",
            Calls::Refused(&after),
        ),
        // `w` still abbreviates the new name at `h()`, but the wrapper would
        // take the full one.
        (
            EXAMPLE,
            "relay <- function(wide = 0, ...) h(...)\nrelay(wide = 5, w = 10)",
            "wide",
            Calls::Same,
        ),
        (
            EXAMPLE,
            "relay <- function(..., wide = 0) h(...)\nrelay(w = 10)",
            "wide",
            Calls::Same,
        ),
        // The wrapper takes `w` for itself.
        (
            EXAMPLE,
            "relay <- function(wides = 0, ...) h(...)\nrelay(w = 10)",
            "wide",
            Calls::Same,
        ),
        (
            EXAMPLE,
            "relay <- function(width = 0, ...) h(...)\nrelay(width = 10)",
            "size",
            Calls::Same,
        ),
        // An argument that went to `...` can now match the renamed parameter.
        (
            EXAMPLE,
            "relay <- function(...) h(...)\nrelay(size = 10)",
            "size",
            Calls::Refused("`size =` at test.R:3:7 would supply the renamed parameter instead of `...` when the call at test.R:2:24 passes it on."),
        ),
    ]);
}

/// Oak can't establish that the arguments go to just one call of `h()`. It
/// still checks each call of `h()` that it can follow.
#[test]
fn test_rename_checks_a_wrapper_with_several_calls() {
    let other = "other <- function(width = 8, ...) width\n";
    let bodies = [
        ("c(h(...), other(...))", true),
        ("c(other(...), h(...))", true),
        ("{ h(...); h(...) }", true),
        ("c(h(...), unknown(...))", true),
        ("{ print(...names()); h(...) }", true),
        ("if (k) h(...)", true),
        ("h(..., ...elt(1))", true),
        ("unknown(...)", false),
        ("other(...)", false),
        ("unknown(h, ...)", false),
        // R never runs this call.
        ("quote(h(...))", false),
        // Oak follows one wrapper.
        ("(function(...) h(...))(...)", false),
        // The first inner function reads the wrapper's `...`. The second has
        // its own.
        ("lapply(1:2, function(i) h(i, ...))", true),
        ("lapply(1:2, function(i, ...) h(i, ...))", false),
    ];
    for (body, reaches) in bodies {
        let start = format!("{other}relay <- function(...) ");
        let calls = |argument: &str| format!("{start}{body}\nrelay({argument})");
        let column = 24 + body.find("h(").unwrap_or_default();
        let reason = format!("`width =` at test.R:4:7 would supply `...` instead of the renamed parameter when the call at test.R:3:{column} passes it on.");
        check_forwarding(&[
            (EXAMPLE, &calls("width = 10"), "size", match reaches {
                true => Calls::Refused(&reason),
                false => Calls::Same,
            }),
            // Both names match alike, so nothing needs an edit.
            (EXAMPLE, &calls("w = 10"), "wide", Calls::Same),
        ]);
    }
}

/// A known candidate is enough to check the match, but not to edit the name.
#[test]
fn test_rename_checks_uncertain_wrappers_and_receivers() {
    let other = "other <- function(width = 8, ...) width\n";
    for (start, column, arguments) in [
        (
            "relay <- function(...) h(...)\nf <- if (k) relay else other\nf(",
            24,
            3,
        ),
        (
            "relay <- function(...) h(...)\nf <- if (k) other else relay\nf(",
            24,
            3,
        ),
        (
            "relay <- function(...) h(...)\nf <- if (k) relay else unknown()\nf(",
            24,
            3,
        ),
        (
            "relay <- function(...) h(...)\nf <- if (k) unknown() else relay\nf(",
            24,
            3,
        ),
        (
            "relay <- function(...) r(...)\nr <- if (k) h else other\nrelay(",
            24,
            7,
        ),
        (
            "relay <- function(...) r(...)\nr <- if (k) other else h\nrelay(",
            24,
            7,
        ),
        (
            "relay <- function(...) r(...)\nr <- if (k) h else unknown()\nrelay(",
            24,
            7,
        ),
        (
            "relay <- function(...) r(...)\nr <- if (k) unknown() else h\nrelay(",
            24,
            7,
        ),
    ] {
        let reason = format!("`width =` at test.R:5:{arguments} would supply `...` instead of the renamed parameter when the call at test.R:3:{column} passes it on.");
        check_forwarding(&[
            (
                EXAMPLE,
                &format!("{other}{start}width = 10)"),
                "size",
                Calls::Refused(&reason),
            ),
            (
                EXAMPLE,
                &format!("{other}{start}w = 10)"),
                "wide",
                Calls::Same,
            ),
        ]);
    }
}

/// Renaming `width` to `wide` preserves the match of `w` in a direct call. If
/// `relay()` also supplies `wide = 3`, that exact name takes the renamed
/// parameter and `w` goes to `...`.
#[test]
fn test_rename_checks_the_owner_and_its_wrapper_in_one_call() {
    let calls = |fixed: &str| {
        format!("user <- function() f(w = 10)\nrelay <- function(...) h({fixed}...)\nf <- if (k) h else relay")
    };
    check_forwarding(&[
        (EXAMPLE, &calls(""), "wide", Calls::Same),
        (
            EXAMPLE,
            &calls("wide = 3, "),
            "wide",
            Calls::Refused("`w =` at test.R:2:22 would supply `...` instead of the renamed parameter when the call at test.R:3:24 passes it on."),
        ),
    ]);

    let mut db = OakDatabase::new();
    let source = format!("h <- function({EXAMPLE}) width\n{}\n", calls("wide = 3, "));
    let file = upsert(&mut db, "test.R", &source);
    let reasons: Vec<_> = parameter_rename_calls(&db, file, TextSize::from(14), "wide", true)
        .unwrap()
        .into_iter()
        .map(Result::unwrap_err)
        .collect();
    assert_eq!(reasons, [
        "`w =` at test.R:2:22 would supply `...` instead of the renamed parameter when the call at test.R:3:24 passes it on.",
        "`wide =` at test.R:3:26 could supply the renamed parameter instead of `...`.",
    ]);
}

/// When the call to `relay()` forwards `...`, Oak refuses a rename that
/// changes an established match or could change how a name written alongside
/// `...` matches. Oak never edits that name.
#[test]
fn test_rename_checks_a_wrapper_called_with_dots() {
    let user =
        |relay: &str, arguments: &str| format!("{relay}\nuser <- function(...) relay({arguments})");
    let plain = "relay <- function(...) h(...)";
    let refused = |text: &str, column: usize| {
        format!("{text} when the call at test.R:2:{column} passes it on.")
    };
    let loses = "`width =` at test.R:3:29 would supply `...` instead of the renamed parameter";
    let row = |formals, relay, arguments, new_name, reason: Option<(&str, usize)>| {
        let calls = user(relay, arguments);
        let reason = reason.map(|(text, column)| refused(text, column));
        let expected = match &reason {
            Some(reason) => Calls::Refused(reason),
            None => Calls::Same,
        };
        check_forwarding(&[(formals, calls.as_str(), new_name, expected)]);
    };
    row(EXAMPLE, plain, "width = 10, ...", "size", Some((loses, 24)));
    row(EXAMPLE, plain, "width = , ...", "size", Some((loses, 24)));
    row(EXAMPLE, plain, "...", "size", None);
    row(EXAMPLE, plain, "10, ...", "size", None);
    // Before `...`, `widths` takes `width` unless the caller supplies
    // `widths` exactly. After `...`, `widths` requires an exact name,
    // so `relay()` always forwards `width`.
    let before = "relay <- function(widths = 0, ...) h(...)";
    let after = "relay <- function(..., widths = 0) h(...)";
    let could = "`width =` at test.R:3:29 could supply `...` instead of the renamed parameter";
    row(
        EXAMPLE,
        before,
        "width = 10, ...",
        "size",
        Some((could, 36)),
    );
    row(EXAMPLE, after, "width = 10, ...", "size", Some((loses, 36)));
    // The new name matches exactly whatever `...` contains.
    row(
        EXAMPLE,
        plain,
        "size = 10, ...",
        "size",
        Some((
            "`size =` at test.R:3:29 would supply the renamed parameter instead of `...`",
            24,
        )),
    );
    row(
        EXAMPLE,
        plain,
        "w = 10, ...",
        "w",
        Some((
            "`w =` at test.R:3:29 would match the renamed parameter exactly",
            24,
        )),
    );
    // `width` abbreviates `widths` unless `...` contains `widths`, so its new
    // destination isn't known.
    row(
        EXAMPLE,
        plain,
        "width = 10, ...",
        "widths",
        Some((
            "`width =` at test.R:3:29 would no longer match the renamed parameter exactly",
            24,
        )),
    );
    // `w` goes to `...` if the outer `...` contains `width`, before the rename.
    let could = "`w =` at test.R:3:29 could supply `...` instead of the renamed parameter";
    row(EXAMPLE, plain, "w = 10, ...", "size", Some((could, 24)));
    row(EXAMPLE, plain, "w = 10, ...", "wide", None);
    // Without a `...` in `h()`, nothing can take `w` after the rename.
    row(
        "width = 1",
        plain,
        "w = 10, ...",
        "size",
        Some(("`w =` at test.R:3:29 would be rejected by R as unused", 24)),
    );
    row("width = 1", plain, "w = 10, ...", "wide", None);
}

/// Each row gives the parameters of `h()`, the code after its definition,
/// the new name of `width` and the expected refusal, if any. Both searches
/// must give the same reasons and leave the argument names unchanged.
fn check_beside_dots(rows: &[(&str, &str, &str, Option<&str>)]) {
    for (formals, calls, new_name, reason) in rows {
        let expected = reason.map_or(Calls::Same, Calls::Refused);
        check_forwarding(&[(formals, calls, new_name, expected)]);

        let source = format!("h <- function({formals}) width\n{calls}\n");
        let reasons: Vec<_> = reason.iter().map(|reason| reason.to_string()).collect();
        assert_eq!(
            (calls, refusals(&source, new_name)),
            (calls, [reasons.clone(), reasons])
        );
    }
}

/// Oak checks a name written alongside the outer `...` even when the
/// contents of `...` determine whether the wrapper forwards it.
#[test]
fn test_rename_checks_what_a_wrapper_may_pass_on() {
    let user =
        |relay: &str, arguments: &str| format!("{relay}\nuser <- function(...) relay({arguments})");
    let could = |name: &str, change: &str, column: usize| {
        format!("`{name} =` at test.R:3:29 could {change} when the call at test.R:2:{column} passes it on.")
    };
    let loses = "supply `...` instead of the renamed parameter";
    let gains = "supply the renamed parameter instead of `...`";
    let plain = "relay <- function(...) h(...)";

    // No relevant name reaches `h()` with a different match.
    let named = "relay <- function(w = 0, ...) h(...)";
    let proposed = "relay <- function(size = 0, ...) h(...)";
    let rejects = "relay <- function(x, ...) h(...)";
    check_beside_dots(&[
        (EXAMPLE, &user(plain, "..."), "size", None),
        (EXAMPLE, &user(plain, "10, ..."), "size", None),
        (EXAMPLE, &user(plain, "height = 10, ..."), "size", None),
        (EXAMPLE, &user(plain, "w = 10, ..."), "wide", None),
        (EXAMPLE, &user(named, "w = 10, ..."), "size", None),
        (EXAMPLE, &user(proposed, "size = 10, ..."), "size", None),
        (
            EXAMPLE,
            &user(rejects, "x = 1, x = 2, w = 10, ..."),
            "size",
            None,
        ),
    ]);

    // `relay()` passes the name on if `...` contains `widths`.
    let widths = "relay <- function(widths = 0, ...) h(...)";
    let partial = "match the renamed parameter only partially";
    check_beside_dots(&[
        (
            EXAMPLE,
            &user(widths, "w = 10, ..."),
            "size",
            Some(&could("w", loses, 36)),
        ),
        (
            EXAMPLE,
            &user(widths, "width = 10, ..."),
            "widths",
            Some(&could("width", partial, 36)),
        ),
        (EXAMPLE, &user(widths, "w = 10, ..."), "wide", None),
        // If `...` supplies `size` exactly, `relay()` forwards `si` to `h()`.
        (
            EXAMPLE,
            &user(proposed, "si = 10, ..."),
            "size",
            Some(&could("si", gains, 34)),
        ),
        (
            EXAMPLE,
            &user(proposed, "w = 10, ..."),
            "size",
            Some(&could("w", loses, 34)),
        ),
    ]);

    // If `...` supplies `weight` and, where present, `wool` by their full
    // names, only `width` remains for `w` to match.
    let wool = "width = 1, weight = 2, wool = 3, ...";
    check_beside_dots(&[
        (
            WEIGHT,
            &user(plain, "w = 10, ..."),
            "size",
            Some(&could("w", "supply `weight`", 24)),
        ),
        (
            wool,
            &user(plain, "w = 10, ..."),
            "size",
            Some(&could("w", "abbreviate a different set of parameters", 24)),
        ),
        (WEIGHT, &user(plain, "w = 10, ..."), "wide", None),
        (wool, &user(plain, "w = 10, ..."), "wide", None),
    ]);
}

/// The value of `width` isn't all that can change. In the first row,
/// `user(start = 5)` returns 0 before the rename and fails after it. In the
/// second, `user(weight = 5)` fails before the rename and returns 0 after it.
#[test]
fn test_rename_checks_an_ambiguity_beside_dots() {
    check_beside_dots(&[
        (
            "width = 0, start = 0, ...",
            "relay <- function(start = 0, ...) h(...)\nuser <- function(...) relay(s = 10, ...)",
            "size",
            Some("`s =` at test.R:3:29 could abbreviate several parameters when the call at test.R:2:35 passes it on."),
        ),
        (
            "width = 0, weight = 0, ...",
            "relay <- function(weight = 0, ...) h(...)\nuser <- function(...) relay(w = 10, ...)",
            "size",
            Some("`w =` at test.R:3:29 could supply `weight` when the call at test.R:2:36 passes it on."),
        ),
    ]);
}

/// If `...` supplies `start` exactly, `st` can match only `stop`.
/// Oak must still detect a change to `w` when `st` is ambiguous, but the
/// ambiguity alone doesn't block the rename.
#[test]
fn test_rename_checks_two_abbreviations_beside_dots() {
    let formals = "width = 0, start = 0, stop = 0, ...";
    let user = |arguments: &str| {
        format!("relay <- function(...) h(...)\nuser <- function(...) relay({arguments})")
    };
    let loses = |column: usize| {
        format!("`w =` at test.R:3:{column} could supply `...` instead of the renamed parameter when the call at test.R:2:24 passes it on.")
    };
    check_beside_dots(&[
        (
            formals,
            &user("w = 10, st = 2, ..."),
            "size",
            Some(&loses(29)),
        ),
        (
            formals,
            &user("st = 2, w = 10, ..."),
            "size",
            Some(&loses(37)),
        ),
        (formals, &user("st = 2, ..."), "size", None),
        (formals, &user("w = 10, st = 2, ..."), "wide", None),
        // Oak refuses the rename even though R rejects every expansion.
        // Resolving `st` requires an exact `start` or `stop` in `...`,
        // and the two splices supply that name twice.
        (
            formals,
            &user("w = 10, st = 2, ..., ..."),
            "size",
            Some(&loses(29)),
        ),
        // R accepts this one if `...` has no names.
        (formals, &user("w = 10, ..., ..."), "size", Some(&loses(29))),
    ]);
}

/// Arguments written in the wrapper affect how forwarded names match.
/// Oak reports a possible change at the outer call only for a name written
/// there.
#[test]
fn test_rename_checks_the_sites_of_a_wrapper_called_with_dots() {
    let user = |relay: &str| format!("{relay}\nuser <- function(...) relay(w = 10, ...)");
    let loses = |column: usize| {
        format!("`w =` at test.R:3:29 could supply `...` instead of the renamed parameter when the call at test.R:2:{column} passes it on.")
    };
    check_beside_dots(&[
        // `weight` is taken, so `w` can match only `width`.
        (
            WEIGHT,
            &user("relay <- function(...) h(weight = 2, ...)"),
            "size",
            Some(&loses(24)),
        ),
        // Both copies of `w` compete for `width` before the rename.
        // After the rename, both go to `...`.
        (
            EXAMPLE,
            &user("relay <- function(...) h(..., ...)"),
            "size",
            Some(&loses(24)),
        ),
        (
            EXAMPLE,
            &user("relay <- function(...) h(..., ...)"),
            "wide",
            None,
        ),
        (
            EXAMPLE,
            &user("relay <- function(...) c(h(...), h(3, ...))"),
            "size",
            Some(&loses(26)),
        ),
        (
            EXAMPLE,
            &user("relay <- function(...) c(other(...), h(3, ...))"),
            "size",
            Some(&loses(38)),
        ),
        (
            EXAMPLE,
            &user("relay <- function(...) other(...)"),
            "size",
            None,
        ),
        (
            EXAMPLE,
            &user("relay <- function(...) { relay(...); h(...) }"),
            "size",
            Some(&loses(38)),
        ),
        // `relay()` may pass its arguments to another function too.
        (
            EXAMPLE,
            "r <- if (k) h else identity\nrelay <- function(...) r(...)\nuser <- function(...) relay(w = 10, ...)",
            "size",
            Some("`w =` at test.R:4:29 could supply `...` instead of the renamed parameter when the call at test.R:3:24 passes it on."),
        ),
        // The call may run `h()` itself, so its own match comes first.
        (
            EXAMPLE,
            "relay <- function(...) h(...)\nf <- if (k) h else relay\nuser <- function(...) f(w = 10, ...)",
            "size",
            Some("`w =` at test.R:4:25 could supply `...` instead of the renamed parameter."),
        ),
        // `f()` may run either wrapper, and only the second passes `w` on.
        (
            EXAMPLE,
            "keep <- function(w = 0, ...) h(...); relay <- function(...) h(...)\nf <- if (k) keep else relay\nuser <- function(...) f(w = 10, ...)",
            "size",
            Some("`w =` at test.R:4:25 could supply `...` instead of the renamed parameter when the call at test.R:2:61 passes it on."),
        ),
    ]);

    // Oak reports the change to `w` at `h()`, not at `relay()`.
    let fixed =
        "relay <- function(...) h(w = 3, ...)\nuser <- function(...) relay(height = 10, ...)";
    let reason = "`w =` at test.R:2:26 could supply `...` instead of the renamed parameter.";
    let source = format!("h <- function({EXAMPLE}) width\n{fixed}\n");
    assert_eq!(refusals(&source, "size")[0], [reason]);
    check_beside_dots(&[(EXAMPLE, fixed, "wide", None)]);
}

/// `h()` passes its `...` to itself, so `w` may reach both calls of `h()`. The
/// call that `user()` makes is reported first.
#[test]
fn test_rename_checks_a_function_that_forwards_dots_to_itself() {
    let source = |new_name: &str| {
        format!("h <- function({new_name} = 1, ...) if ({new_name} == 0) h(...) else {new_name}\nuser <- function(...) h(0, w = 10, ...)\n")
    };
    check_files(&[
        (
            &source("width"),
            "size",
            Err("Can't rename `width` to `size`: `w =` at test.R:2:28 could supply `...` instead of the renamed parameter."),
        ),
        (&source("width"), "wide", Ok(&source("wide"))),
    ]);
}

#[test]
fn test_rename_checks_a_pipe_beside_dots() {
    let loses = "`w =` at <w> could supply `...` instead of the renamed parameter when the call at <h> passes it on.";
    let relay = |body: &str, outer: &str| {
        format!("relay <- function(...) {body}\nuser <- function(...) {outer} ")
    };
    let rows = [
        ("h(...)", "3 |> relay(w = 10, ...)", "relay(3, w = 10, ...)"),
        ("h(...)", "3 |> relay(w = _, ...)", "relay(w = 3, ...)"),
        ("3 |> h(...)", "relay(w = 10, ...)", "relay(w = 10, ...)"),
        (
            "3 |> h(...)",
            "4 |> relay(w = 10, ...)",
            "relay(4, w = 10, ...)",
        ),
    ];
    for (body, piped, ordinary) in rows {
        let [piped, ordinary] = [
            relay(body, piped),
            relay(&body.replace("3 |> h(", "h(3, "), ordinary),
        ];
        check_pairs(&[
            (EXAMPLE, &piped, &ordinary, "size", Some(loses)),
            (EXAMPLE, &piped, &ordinary, "wide", None),
        ]);
    }
}

/// Oak checks the wrapper when an assignment calls its getter. It skips
/// forwarding when only the setter runs or it can't place a `%>%` input.
#[test]
fn test_rename_checks_assignments_and_opaque_pipes_beside_dots() {
    let user = |call: &str| format!("relay <- function(...) h(...)\nuser <- function(...) {call}");
    check_beside_dots(&[
        (
            EXAMPLE,
            &user("relay(x, w = 10, ...)[1] <- 7"),
            "size",
            Some("`w =` at test.R:3:32 could supply `...` instead of the renamed parameter when the call at test.R:2:24 passes it on."),
        ),
        (EXAMPLE, &user("relay(x, w = 10, ...) <- 7"), "size", None),
        (
            EXAMPLE,
            &user("3 %>% relay(w = 10, ...)"),
            "size",
            None,
        ),
        (
            EXAMPLE,
            "relay <- function(...) 3 %>% h(...)\nuser <- function(...) relay(w = 10, ...)",
            "size",
            None,
        ),
    ]);
}

/// When Oak can't check the call to `h()`, it refuses the rename if
/// `relay()` might forward `w`, but not if `relay()` keeps `w` for itself.
#[test]
fn test_rename_refuses_what_a_wrapper_may_pass_to_a_call_it_cannot_check() {
    let user = |formals: &str, body: &str, call: &str| {
        format!("relay <- function({formals}) {body}\nuser <- function(...) {call}")
    };
    let unread = r"h(`\x77idth` = 1, ...)";
    let modified = "`<-`(h(x, ...), 1)";
    let outer = "`<-`(relay(x, w = 10, ...), 1)";
    check_beside_dots(&[
        (
            EXAMPLE,
            &user("widths = 0, ...", modified, "relay(w = 10, ...)"),
            "size",
            Some("Oak can't check `w =` at test.R:3:29 because an assignment may modify the result of the call at test.R:2:41."),
        ),
        (
            EXAMPLE,
            &user("w = 0, ...", modified, "relay(w = 10, ...)"),
            "size",
            None,
        ),
        (
            EXAMPLE,
            &user("widths = 0, ...", "h(...)", outer),
            "size",
            Some("`w =` at test.R:3:37 may be in the target of an assignment, which Oak doesn't check."),
        ),
        (EXAMPLE, &user("w = 0, ...", "h(...)", outer), "size", None),
    ]);

    // The first refusal concerns the unreadable name in `h()`. The second
    // concerns the `w` that `relay()` might forward.
    let first = |calls: &str| {
        let source = format!("h <- function({EXAMPLE}) width\n{calls}\n");
        refusals(&source, "size").map(|reasons| reasons[1].clone())
    };
    let reason = "Oak can't check `w =` at test.R:3:29 because it can't read the other arguments of the call at test.R:2:36.";
    assert_eq!(
        first(&user("widths = 0, ...", unread, "relay(w = 10, ...)")),
        [reason, reason]
    );
}

/// The limit on expansions applies before Oak compares what may pass.
#[test]
fn test_rename_with_too_many_arguments_beside_dots() {
    let splices = vec!["..."; 2000].join(", ");
    let others = vec!["1"; 999].join(", ");
    let calls = |argument: &str| {
        format!("relay <- function(widths = 0, ...) h({splices})\nuser <- function(...) relay({argument}, {others}, ...)")
    };
    let reason = "Oak can't check `w =` at test.R:3:29 because there are too many arguments and parameters to match in the calls that may get it, such as the one at test.R:2:36.";
    check_beside_dots(&[
        (EXAMPLE, &calls("w = 10"), "size", Some(reason)),
        (EXAMPLE, &calls("height = 10"), "size", None),
    ]);
}

/// R rejects these calls before the rename.
#[test]
fn test_rename_checks_rejected_calls_through_a_wrapper() {
    let rejected = |argument: &str| {
        format!("R rejects the arguments of the call at test.R:2:24 when it passes on {argument}, so Oak can't check it.")
    };
    let duplicate = rejected("`width =` at test.R:3:7");
    let ambiguous = rejected("`w =` at test.R:3:7");
    let unused = rejected("`s =` at test.R:3:29");
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(...) h(...)\nrelay(width = 1, width = 2)",
            "size",
            Calls::Refused(&duplicate),
        ),
        (
            WEIGHT,
            "relay <- function(...) h(...)\nrelay(w = 1)",
            "wide",
            Calls::Refused(&ambiguous),
        ),
        // `h()` has no `...`, so nothing can take `s` before the rename.
        (
            "width = 1",
            "relay <- function(...) h(...)\nuser <- function(...) relay(s = 10, ...)",
            "size",
            Calls::Refused(&unused),
        ),
        // The wrapper itself rejects the call, so `h()` never runs.
        (
            EXAMPLE,
            "relay <- function(x, ...) h(...)\nrelay(x = 1, x = 2, width = 3)",
            "size",
            Calls::Same,
        ),
        // `one()` rejects `20`, but the rename doesn't concern it.
        (
            EXAMPLE,
            "one <- function(width) 1\nr <- if (k) h else one\nrelay <- function(...) r(...)\nrelay(w = 10, 20)",
            "wide",
            Calls::Same,
        ),
        // `x` doesn't concern the renamed parameter, and `w` still names it.
        (
            "width = 1, x = 0",
            "relay <- function(...) h(w = 3, ...)\nrelay(x = 1, x = 2)",
            "wide",
            Calls::Same,
        ),
        (
            "width = 1, x = 0",
            "relay <- function(...) h(...)\nuser <- function(...) relay(x = 1, x = 2, ...)",
            "size",
            Calls::Same,
        ),
    ]);
}

/// Which parameter `w` abbreviates in `h(w = 3, ...)` depends on the arguments
/// supplied by the caller. Oak refuses at the call inside the wrapper if the
/// rename changes which parameters `w` can match.
///
/// The full search can also report the changed match at a caller that the
/// filter skips. Both searches must find any argument name to edit. The last
/// entry in each row gives the full search's result at the caller.
#[test]
fn test_rename_checks_a_fixed_argument_name_of_a_wrapper() {
    let set = "could abbreviate a different set of parameters.";
    let loses = "supply `...` instead of the renamed parameter";
    let gains = "supply the renamed parameter instead of `...`";
    for (formals, fixed, arguments, new_name, change, caller) in [
        (
            WEIGHT,
            "w",
            "weight = 20",
            "size",
            "could supply `weight`.",
            Err(loses),
        ),
        (
            WEIGHT,
            "w",
            "width = 10",
            "size",
            "could supply `weight`.",
            Ok("width"),
        ),
        (
            "weight = 0, width = 0, wonder = 0, ...",
            "w",
            "weight = 1, wonder = 2",
            "mass",
            set,
            Err(loses),
        ),
        (
            "width = 0, start = 0, stop = 0, ...",
            "s",
            "start = 3, stop = 2",
            "size",
            set,
            Err(gains),
        ),
        (
            "width = 0, weight = 0, wool = 0, ...",
            "w",
            "weight = 3, wool = 2",
            "size",
            set,
            Err(loses),
        ),
    ] {
        let owner = format!("h <- function({formals}) width\n");
        let relay = format!("relay <- function(...) h({fixed} = 3, ...)\n");
        let user = format!("user <- function() relay({arguments})\n");

        // The wrapper and its caller, in the order of the search.
        let check = |db: &OakDatabase, file: File, relay_at: &str, user_at: &str, user_first| {
            let reason = format!("`{fixed} =` at {relay_at}:26 {change}");
            let at_relay = Err(reason.clone());
            let at_user = caller.map(str::to_string).map_err(|change| {
                format!("`{fixed} =` at {relay_at}:26 would {change} with the arguments of the call at {user_at}:20.")
            });
            let filtered = match (&at_user, user_first) {
                (Err(_), _) => vec![at_relay.clone()],
                (Ok(_), true) => vec![at_user.clone(), at_relay.clone()],
                (Ok(_), false) => vec![at_relay.clone(), at_user.clone()],
            };
            let unfiltered = match user_first {
                true => vec![at_user, at_relay],
                false => vec![at_relay, at_user],
            };

            for start in [owner.find("width"), owner.rfind("width")] {
                let cursor = TextSize::from(start.unwrap() as u32);
                let calls = |filter| {
                    parameter_rename_calls(db, file, cursor, new_name, filter)
                        .unwrap()
                        .into_iter()
                        .map(|call| {
                            call.map(|name| name.file.source_text(db)[name.range].to_string())
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(calls(true), filtered);
                assert_eq!(calls(false), unfiltered);
                assert_eq!(
                    rename(db, file, cursor, new_name)
                        .map_err(|err| err.to_string())
                        .unwrap_err(),
                    format!("Can't rename `width` to `{new_name}`: {reason}")
                );
            }
        };

        for user_first in [false, true] {
            let (calls, relay_at, user_at) = match user_first {
                false => (format!("{relay}{user}"), "test.R:2", "test.R:3"),
                true => (format!("{user}{relay}"), "test.R:3", "test.R:2"),
            };
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &format!("{owner}{calls}"));
            check(&db, file, relay_at, user_at, user_first);

            let [relay_name, user_name] = match user_first {
                false => ["a.R", "b.R"],
                true => ["b.R", "a.R"],
            };
            let mut db = OakDatabase::new();
            let files = install_workspace_package_files(&mut db, "pkg", &["h"], &[
                ("h.R", owner.as_str()),
                (relay_name, relay.as_str()),
                (user_name, user.as_str()),
            ]);
            let [relay_at, user_at] = [relay_name, user_name].map(|name| format!("R/{name}:1"));
            check(&db, files[0], &relay_at, &user_at, user_first);
        }
    }

    // The name in the wrapper keeps its match in every call.
    check_forwarding(&[(
        WEIGHT,
        "relay <- function(...) h(w = 3, ...)\nrelay(width = 10); relay(weight = 20)",
        "wide",
        Calls::Edited("relay <- function(...) h(w = 3, ...)\nrelay(wide = 10); relay(weight = 20)"),
    )]);
}

/// The reasons to refuse from the filtered search and from the full search, in
/// that order. With workspace wrappers, both must give the same edits and both
/// refuse or neither does. The full search can give more reasons for a name
/// written in the wrapper.
///
/// `source` starts with the definition of `h()`, whose first parameter is
/// `width`.
fn refusals(source: &str, new_name: &str) -> [Vec<String>; 2] {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    [true, false].map(|filter| {
        parameter_rename_calls(&db, file, TextSize::from(14), new_name, filter)
            .unwrap()
            .into_iter()
            .map(Result::unwrap_err)
            .collect()
    })
}

/// Only `w = 9` in the wrapper names the renamed parameter. `relay()` keeps the
/// argument that `user()` supplies, so Oak must not edit it. In the second row,
/// changing `wi = 20` to `w = 20` would preserve its match with `wings`, but
/// the edit is still wrong.
#[test]
fn test_rename_never_edits_an_argument_that_the_wrapper_keeps() {
    for (relay, argument, column) in [
        ("function(width = 0, ...) h(10, w = 9, ...)", "width", 41),
        ("function(wings = 0, ...) h(w = 9, ...)", "wi", 37),
    ] {
        let source = format!(
            "h <- function({EXAMPLE}) width\nuser <- function() relay({argument} = 20)\nrelay <- {relay}\n"
        );
        let exact = "match the renamed parameter exactly instead of partially";
        let reasons = vec![
            format!("`w =` at test.R:3:{column} would {exact} with the arguments of the call at test.R:2:20."),
            format!("`w =` at test.R:3:{column} could {exact}."),
        ];
        assert_eq!(refusals(&source, "w"), [reasons.clone(), reasons]);
    }
}

/// Before the rename, `w` abbreviates both `width` and `weight`. Afterwards,
/// `w` and `we` compete for `weight`. R rejects both calls, but for different
/// reasons.
///
/// Both searches report the change to `w` in the wrapper. Only the full search
/// reports the conflict at `we` in the caller, because `we` abbreviates neither
/// `width` nor `size`.
#[test]
fn test_rename_checks_a_name_that_a_fixed_argument_name_displaces() {
    let source = format!(
        "h <- function({WEIGHT}) width\nuser <- function() relay(we = 20)\nrelay <- function(...) h(w = 3, ...)\n"
    );
    let caller = "`we =` at test.R:2:26 would name a parameter that already has an argument when the call at test.R:3:24 passes it on.";
    let fixed = "`w =` at test.R:3:26 could supply `weight`.";
    assert_eq!(refusals(&source, "size"), [vec![fixed], vec![
        caller, fixed
    ]]);
}

/// `h()` can pass the name on to a method that keeps its parameter's name.
#[test]
fn test_rename_keeps_a_forwarded_name_that_the_function_passes_on() {
    let source = |formal: &str, argument: &str| {
        format!("h <- function({formal} = 1, ...) UseMethod('h')\nrelay <- function(...) h(...)\nrelay({argument} = 10)\n")
    };
    check_files(&[
        (
            &source("width", "width"),
            "size",
            Err("Can't rename `width` to `size`: `width =` at test.R:3:7 would supply `...` instead of the renamed parameter when the call at test.R:2:24 passes it on."),
        ),
        (&source("width", "w"), "wide", Ok(&source("wide", "w"))),
    ]);
}

/// With 1,000 arguments and 2,000 splices, Oak doesn't match any argument of the
/// outer call. It refuses only if it knows that `h()` may get a relevant one.
#[test]
fn test_rename_with_too_many_forwarded_arguments() {
    let splices = vec!["..."; 2000].join(", ");
    let others = vec!["1"; 999].join(", ");
    let rows = [
        (format!("h({splices})"), true),
        (format!("{{ other({splices}); h(...) }}"), true),
        (format!("other({splices})"), false),
        (format!("unknown({splices})"), false),
        (format!("{{ unknown({splices}); unknown(...) }}"), false),
    ];
    for (body, reaches) in rows {
        let calls = |argument: &str| {
            format!("other <- function(...) 1\nrelay <- function(...) {body}\nrelay({argument}, {others})")
        };
        let column = 24 + body.find("h(").unwrap_or_default();
        let reason = format!("Oak can't check `width =` at test.R:4:7 because there are too many arguments and parameters to match in the calls that may get it, such as the one at test.R:3:{column}.");
        let expected = match reaches {
            true => Calls::Refused(&reason),
            false => Calls::Same,
        };
        check_forwarding(&[
            (EXAMPLE, &calls("width = 10"), "size", expected),
            (EXAMPLE, &calls("height = 10"), "size", Calls::Same),
            (EXAMPLE, &calls("10"), "size", Calls::Same),
        ]);
    }

    // The arguments of an unknown function don't count.
    let start = format!("relay <- function(...) {{ unknown({splices}); ");
    let calls = |argument: &str| format!("{start}h(...) }}\nrelay({argument}, {others})");
    let reason = format!("`width =` at test.R:3:7 would supply `...` instead of the renamed parameter when the call at test.R:2:{} passes it on.", start.len() + 1);
    check_forwarding(&[
        (
            EXAMPLE,
            &calls("width = 10"),
            "size",
            Calls::Refused(&reason),
        ),
        (EXAMPLE, &calls("w = 10"), "wide", Calls::Same),
    ]);
}

#[test]
fn test_rename_refuses_a_forwarded_name_it_cannot_write() {
    let raw = "Can't rename: the symbol at test.R:3:7 is written as a raw string (`r\"(width)\"`).";
    let special = |old: &str| {
        format!("Can't rename `{old}` to `size`: Oak can't rewrite the argument name at test.R:3:7, which is written as a special token.")
    };
    let rows = [
        ("width", "width", "r\"(width)\"", Err(raw.to_string())),
        ("`NULL`", "NULL", "NULL", Err(special("NULL"))),
        ("..1st", "..1st", "..1", Err(special("..1st"))),
        ("`NULL`", "NULL", "'NULL'", Ok("'size'")),
    ];
    for (formal, name, argument, expected) in rows {
        let mut db = OakDatabase::new();
        let source = |formal: &str, argument: &str| {
            format!("h <- function({formal}) 1\n{RELAY}relay({argument} = 10)\n")
        };
        let file = upsert(&mut db, "test.R", &source(formal, argument));
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(name.len() as u32));
        let expected = expected.map(|argument| vec![source("size", argument)]);
        assert_eq!(
            (argument, renamed(&db, &[file], file, cursor, "size")),
            (argument, expected)
        );
    }
}

/// Oak skips captured calls but checks the call evaluated inside `.(...)` in
/// `bquote()`.
#[test]
fn test_rename_ignores_a_captured_call_of_a_wrapper() {
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(...) h(...)\nquote(relay(width = 10)); bquote(relay(width = .(relay(width = 1))))",
            "size",
            Calls::Edited("relay <- function(...) h(...)\nquote(relay(width = 10)); bquote(relay(width = .(relay(size = 1))))"),
        ),
        (
            EXAMPLE,
            "relay <- function(...) quote(h(...))\nrelay(width = 10)",
            "size",
            Calls::Same,
        ),
    ]);
}

/// `h()` passes its `...` to itself, so one call can match `h()` twice. The
/// second match must hold with the edit that the first one needs.
#[test]
fn test_rename_checks_a_function_that_forwards_to_itself() {
    let source = |formal: &str, arguments: &str| {
        format!(
            "h <- function({formal} = 1, ...) if ({formal}) {formal} else h(...)\nh({arguments})\n"
        )
    };
    check_files(&[
        (
            &source("width", "width = 0, 10"),
            "size",
            Ok(&source("size", "size = 0, 10")),
        ),
        (
            &source("width", "width = 0, w = 10"),
            "wide",
            Ok(&source("wide", "wide = 0, w = 10")),
        ),
        (
            &source("width", "width = 0, w = 10"),
            "size",
            Err("Can't rename `width` to `size`: `w =` at test.R:2:14 would supply `...` instead of the renamed parameter when the call at test.R:1:53 passes it on."),
        ),
    ]);
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(...) { relay(...); h(...) }\nrelay(width = 10)",
            "size",
            Calls::Refused("`width =` at test.R:3:7 would supply `...` instead of the renamed parameter when the call at test.R:2:38 passes it on."),
        ),
        (
            EXAMPLE,
            "relay <- function(...) { relay(...); h(...) }\nrelay(w = 10)",
            "wide",
            Calls::Same,
        ),
        (
            EXAMPLE,
            "relay <- function(...) relay(...)\nrelay(width = 10)",
            "size",
            Calls::Same,
        ),
    ]);
}

#[test]
fn test_rename_edits_callers_of_a_wrapper_in_another_file() {
    let mut db = OakDatabase::new();
    let files = install_workspace_package_files(&mut db, "pkg", &["h"], &[
        (
            "h.R",
            "h <- function(width, ...) width\nother <- function(width) 1\n",
        ),
        ("relay.R", "relay <- function(...) h(...)\n"),
        ("a.R", "user <- function() relay(w = 10)\n"),
    ]);
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    let owner = "h <- function(size, ...) size\nother <- function(width) 1\n";
    let texts =
        |relay: &str, user: &str| Ok(vec![owner.to_string(), relay.to_string(), user.to_string()]);
    let edited = texts(
        "relay <- function(...) h(...)\n",
        "user <- function() relay(size = 10)\n",
    );
    assert_eq!(renamed(&db, &files, files[0], cursor, "size"), edited);

    // The wrapper now calls another function.
    let relay = "relay <- function(...) other(...)\n";
    files[1]
        .set_source_text_override(&mut db)
        .to(Some(relay.to_string()));
    assert_eq!(
        renamed(&db, &files, files[0], cursor, "size"),
        texts(relay, "user <- function() relay(w = 10)\n")
    );

    let relay = "relay <- function(...) c(other(...), h(...))\n";
    files[1]
        .set_source_text_override(&mut db)
        .to(Some(relay.to_string()));
    assert_eq!(
        renamed(&db, &files, files[0], cursor, "size"),
        Err("Can't rename `width` to `size`: `w =` at R/a.R:1:26 would supply `...` instead of the renamed parameter when the call at R/relay.R:1:38 passes it on.".to_string())
    );
}

/// Known gap. Oak should refuse the first two renames. With no arguments
/// in `user()`'s `...`, both `user()` and `relay(width = 10)` return
/// `1` instead of `10` after the rename.
///
/// In R, a default can read a later parameter. The index walks the default
/// of `x` before it records the `...` parameter, so Oak misses the arguments
/// forwarded to `h()`. With `...` before `x`, Oak refuses both renames.
#[test]
fn test_rename_ignores_dots_in_an_earlier_default_is_a_known_gap() {
    let earlier = "relay <- function(x = h(...), ...) x";
    let later = "relay <- function(..., x = h(...)) x";
    let dots = "user <- function(...) relay(w = 10, ...)";
    let plain = "relay(width = 10)";
    let calls = |relay: &str, call: &str| format!("{relay}\n{call}");
    check_beside_dots(&[
        ("width = 1, ...", &calls(earlier, dots), "size", None),
        ("width = 1, ...", &calls(earlier, plain), "size", None),
        (
            "width = 1, ...",
            &calls(later, dots),
            "size",
            Some("`w =` at test.R:3:29 could supply `...` instead of the renamed parameter when the call at test.R:2:28 passes it on."),
        ),
        (
            "width = 1, ...",
            &calls(later, plain),
            "size",
            Some("`width =` at test.R:3:7 would supply `...` instead of the renamed parameter when the call at test.R:2:28 passes it on."),
        ),
    ]);
}

/// Known gap. Oak should refuse these renames. It doesn't follow the arguments
/// when the call to `relay()` or the call to `h()` takes an input from
/// magrittr's `%>%`. In the first two rows, R gives `width` the value 10 and
/// `height` the value 0 before the rename. Afterwards, `size` gets 0 and
/// `height` keeps its default of 2.
///
/// Oak also can't place the input of `` 0 |> `[`(_, ...) ``. Here `` `[` ``
/// is an alias for `h()`. After the rename, `width = 10` goes to `...` and
/// `0` supplies `size` by position, so the call returns 0 instead of 10.
#[test]
fn test_rename_ignores_an_unplaced_input_and_a_wrapper_is_a_known_gap() {
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(...) h(...)\n0 %>% relay(width = 10)",
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            "relay <- function(...) 0 %>% h(...)\nrelay(width = 10)",
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            "`[` <- h\nrelay <- function(...) 0 |> `[`(_, ...)\nrelay(width = 10)",
            "size",
            Calls::Same,
        ),
    ]);
}

/// R parses ``3 |> `[`(_, width = 1)`` as `` `[`(3, width = 1) ``. Oak can't
/// place the input, so it refuses to rename `width` even when `` `[` `` is
/// an alias for `h()`.
#[test]
fn test_rename_refuses_an_extraction_call_with_a_placeholder() {
    for head in ["[", "[[", "$", "@"] {
        let calls = format!("`{head}` <- h\n3 |> `{head}`(_, width = 1)");
        let column = 12 + head.len();
        let reason = format!("`width =` at test.R:3:{column} is in a pipe stage, which can receive arguments that aren't written in the call.");
        check_forwarding(&[(EXAMPLE, &calls, "size", Calls::Refused(&reason))]);
    }
}

/// Check that renaming `width` from its declaration or its use in `h()` gives
/// the same result. On success, the edits outside `h()` must be exactly the
/// names marked with `^`. On refusal, return the reason with each location
/// replaced by the argument name or call head there.
fn check_marked(formals: &str, marked: &str, new_name: &str) -> Result<(), String> {
    let calls = marked.replace('^', "");
    let header = format!("h <- function({formals}) width\n");
    let mut db = OakDatabase::new();
    let source = format!("{header}{calls}\n");
    let file = upsert(&mut db, "test.R", &source);
    let start = |site: Option<usize>| TextSize::from(site.unwrap() as u32);
    let sites = [header.find("width"), header.rfind("width")]
        .map(|site| TextRange::at(start(site), TextSize::from(5)));
    let [formal, body] = sites.map(|site| {
        // The full search can give more reasons for a name written in the
        // wrapper, so compare the edits and whether it refuses.
        let [filtered, full] = [true, false].map(|filter| {
            let calls = parameter_rename_calls(&db, file, site.start(), new_name, filter).unwrap();
            let refuses = calls.iter().any(Result::is_err);
            let names: Vec<_> = calls.into_iter().filter_map(Result::ok).collect();
            (names, refuses)
        });
        assert_eq!((marked, filtered), (marked, full));

        let mut edits = rename(&db, file, site.start(), new_name)
            .map(|edits| edit_ranges(&edits))
            .map_err(|err| err.to_string())?;
        edits.sort_by_key(|range| range.start());
        Ok::<_, String>(edits)
    });
    assert_eq!((marked, &formal), (marked, &body));

    let token = |at: usize| -> &str {
        let rest = &source[at..];
        let end = rest.find([' ', '(']).unwrap();
        &rest[..end]
    };
    let edits = formal.map_err(|message| {
        let words = message.split(' ').map(|word| {
            let Some(location) = word.strip_prefix("test.R:") else {
                return word.to_string();
            };
            let number = location.trim_end_matches([',', '.']);
            let (line, column) = number.split_once(':').unwrap();
            let line: usize = line.parse().unwrap();
            let column: usize = column.parse().unwrap();
            let before = source.split_inclusive('\n').take(line - 1);
            let start: usize = before.map(str::len).sum();
            let name = token(start + column - 1);
            format!("<{name}>{}", &location[number.len()..])
        });
        words.collect::<Vec<_>>().join(" ")
    })?;

    let marks = marked.match_indices('^').enumerate();
    let mut expected: Vec<TextRange> = marks
        .map(|(count, (at, _))| {
            let at = header.len() + at - count;
            TextRange::at(TextSize::from(at as u32), TextSize::of(token(at)))
        })
        .collect();
    expected.splice(0..0, sites);
    assert_eq!((marked, edits), (marked, expected));
    Ok(())
}

/// Each row gives the formals of `h()`, a program with pipes, its counterpart
/// with ordinary calls, the new name of `width` and the reason to refuse, if
/// any. The `^` marks the names to edit. Both programs must give the same
/// answer.
fn check_pairs(rows: &[(&str, &str, &str, &str, Option<&str>)]) {
    for (formals, piped, ordinary, new_name, reason) in rows {
        let expected = match reason {
            Some(reason) => Err(format!("Can't rename `width` to `{new_name}`: {reason}")),
            None => Ok(()),
        };
        for program in [piped, ordinary] {
            assert_eq!(
                (program, check_marked(formals, program, new_name)),
                (program, expected.clone())
            );
        }
    }
}

/// Prefix each program of `rows` with `setup`.
fn check_pairs_after(setup: &str, rows: &[(&str, &str, &str, &str, Option<&str>)]) {
    for (formals, piped, ordinary, new_name, reason) in rows {
        let [piped, ordinary] = [piped, ordinary].map(|program| format!("{setup}{program}"));
        check_pairs(&[(formals, &piped, &ordinary, new_name, *reason)]);
    }
}

/// The tag to edit stays beside the `_`, wherever the input is written.
#[test]
fn test_rename_checks_a_pipe_into_the_function() {
    let loses = "`width =` at <width> would supply `...` instead of the renamed parameter.";
    check_pairs(&[
        (
            EXAMPLE,
            "0 |> h(^width = 10)",
            "h(0, ^width = 10)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "10 |> h(0, ^width = _)",
            "h(0, ^width = 10)",
            "size",
            None,
        ),
        (EXAMPLE, "10 |> h(^wid = _)", "h(^wid = 10)", "size", None),
        (
            EXAMPLE,
            "10 |> h(^'width' = _)",
            "h(^'width' = 10)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "10 |> h(^`width` = _)",
            "h(^`width` = 10)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "width |> h(^width = _)",
            "h(^width = width)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "f <- function(width) width |> h(^width = _)",
            "f <- function(width) h(^width = width)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "0 |> h(^width = 1) |> h(^w = 2)",
            "h(h(0, ^width = 1), ^w = 2)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "0 |> # zero\n  print() |> # shown\n  h(\n    3, # height\n    ^width = _ # input\n  )",
            "h(\n    3, # height\n    ^width = print(0) # input\n  )",
            "size",
            None,
        ),
        (EXAMPLE, "0 |> h(^w = 10)", "h(0, ^w = 10)", "wide", None),
        (
            EXAMPLE,
            "10 |> h(size = _)",
            "h(size = 10)",
            "size",
            Some("`size =` at <size> would supply the renamed parameter instead of `...`."),
        ),
        (
            EXAMPLE,
            "0 |> h(width = 1, width = _)",
            "h(width = 1, width = 0)",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "h(width = 1); 0 |> h(size = 3)",
            "h(width = 1); h(0, size = 3)",
            "size",
            Some("`size =` at <size> would supply the renamed parameter instead of `...`."),
        ),
        (
            EXAMPLE,
            "other <- function(width) 1; f <- if (k) h else other; 0 |> f(width = 10)",
            "other <- function(width) 1; f <- if (k) h else other; f(0, width = 10)",
            "size",
            Some(loses),
        ),
        // `width = 10` takes the only parameter, so R rejects `0` as unused.
        (
            "width = 1",
            "0 |> h(width = 10)",
            "h(0, width = 10)",
            "size",
            Some("`width =` at <width> would not match any parameter."),
        ),
        (
            EXAMPLE,
            r"0 |> h(`\x77idth` = _)",
            r"h(`\x77idth` = 0)",
            "size",
            Some(r"Oak can't tell how R reads the argument name `\x77idth` at <`\x77idth`>."),
        ),
        (
            EXAMPLE,
            "quote(0 |> h(width = 10))",
            "quote(h(0, width = 10))",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "bquote(.(0 |> h(^width = 10)))",
            "bquote(.(h(0, ^width = 10)))",
            "size",
            None,
        ),
    ]);
}

#[test]
fn test_rename_checks_a_pipe_into_a_wrapper() {
    let loses = "`width =` at <width> would supply `...` instead of the renamed parameter when the call at <h> passes it on.";
    let gains = "`size =` at <size> would supply the renamed parameter instead of `...` when the call at <h> passes it on.";
    check_pairs_after(RELAY, &[
        (EXAMPLE, "0 |> relay(^width = 10)", "relay(0, ^width = 10)", "size", None),
        (EXAMPLE, "10 |> relay(0, ^width = _)", "relay(0, ^width = 10)", "size", None),
        (EXAMPLE, "10 |> relay(^w = _)", "relay(^w = 10)", "size", None),
        (EXAMPLE, "0 |> relay(^w = 10)", "relay(0, ^w = 10)", "wide", None),
        (EXAMPLE, "10 |> relay(^'wid' = _, 0)", "relay(^'wid' = 10, 0)", "size", None),
        (EXAMPLE, "width |> relay(^width = _)", "relay(^width = width)", "size", None),
        (EXAMPLE, "10 |> relay(0)", "relay(10, 0)", "size", None),
        (
            EXAMPLE,
            "0 |> relay(^width = 1) |> print() |> relay(3, ^w = _)",
            "relay(3, ^w = print(relay(0, ^width = 1)))",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "10 |> # input\n  relay( # call\n    0,\n    ^width = _\n  )",
            "relay( # call\n    0,\n    ^width = 10\n  )",
            "size",
            None,
        ),
        (EXAMPLE, "a <- relay; 0 |> a(^width = 10)", "a <- relay; a(0, ^width = 10)", "size", None),
        (EXAMPLE, "0 |> relay(size = 10)", "relay(0, size = 10)", "size", Some(gains)),
        (EXAMPLE, "10 |> relay(size = _)", "relay(size = 10)", "size", Some(gains)),
        (
            EXAMPLE,
            "relay(width = 1); 0 |> relay(size = 10)",
            "relay(width = 1); relay(0, size = 10)",
            "size",
            Some(gains),
        ),
        (
            EXAMPLE,
            "0 |> relay(width = 1, width = _)",
            "relay(width = 1, width = 0)",
            "size",
            Some("R rejects the arguments of the call at <h> when it passes on `width =` at <width>, so Oak can't check it."),
        ),
        (
            WEIGHT,
            "0 |> relay(w = 10)",
            "relay(0, w = 10)",
            "size",
            Some("R rejects the arguments of the call at <h> when it passes on `w =` at <w>, so Oak can't check it."),
        ),
        (
            EXAMPLE,
            r"0 |> relay(`\x77idth` = 10)",
            r"relay(0, `\x77idth` = 10)",
            "size",
            Some(r"Oak can't tell how R reads the argument name `\x77idth` at <`\x77idth`>."),
        ),
        (
            EXAMPLE,
            "f <- if (k) relay else unknown(); 0 |> f(width = 10)",
            "f <- if (k) relay else unknown(); f(0, width = 10)",
            "size",
            Some(loses),
        ),
        // The caller passes on a `...` of its own.
        (
            EXAMPLE,
            "user <- function(...) ... |> relay(width = 10)",
            "user <- function(...) relay(..., width = 10)",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "user <- function(...) ... |> relay(w = 10)",
            "user <- function(...) relay(..., w = 10)",
            "wide",
            None,
        ),
        (
            EXAMPLE,
            "user <- function(...) ... |> relay(3, width = _)",
            "user <- function(...) relay(3, width = ...)",
            "size",
            None,
        ),
    ]);

    // The body of `user()` calls `relay()` before its definition in the file.
    check_pairs(&[
        (
            EXAMPLE,
            "user <- function() 10 |> relay(0, ^width = _)\nrelay <- function(...) h(...)",
            "user <- function() relay(0, ^width = 10)\nrelay <- function(...) h(...)",
            "size",
            None,
        ),
        // The wrapper can keep `width` or take the proposed `size` instead,
        // either exactly or as an abbreviation of `sizes`.
        (
            EXAMPLE,
            "relay <- function(width = 0, ...) h(...)\n10 |> relay(0, width = _)",
            "relay <- function(width = 0, ...) h(...)\nrelay(0, width = 10)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "relay <- function(size = 0, ...) h(...)\n0 |> relay(width = 10)",
            "relay <- function(size = 0, ...) h(...)\nrelay(0, width = 10)",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "relay <- function(sizes = 0, ...) h(...)\n10 |> relay(width = _)",
            "relay <- function(sizes = 0, ...) h(...)\nrelay(width = 10)",
            "size",
            Some(loses),
        ),
        // The input supplies a parameter of the wrapper.
        (
            EXAMPLE,
            "relay <- function(x, ...) h(x, ...)\n0 |> relay(^width = 10)",
            "relay <- function(x, ...) h(x, ...)\nrelay(0, ^width = 10)",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "relay <- function(...) { h(...); unknown(...) }\n0 |> relay(width = 10)",
            "relay <- function(...) { h(...); unknown(...) }\nrelay(0, width = 10)",
            "size",
            Some(loses),
        ),
    ]);
}

/// Formals of `h()`, formals of the wrapper, its piped and ordinary bodies,
/// arguments of the wrapper's caller, new name, and the refusal if any.
type WrapperRow = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
);

/// Inside the wrapper, a pipe supplies `h()` with the wrapper's `...` or
/// another argument.
#[test]
fn test_rename_checks_a_pipe_inside_a_wrapper() {
    let loses = "`width =` at <width> would supply `...` instead of the renamed parameter when the call at <h> passes it on.";
    let rejected = "R rejects the arguments of the call at <h> when it passes on `width =` at <width>, so Oak can't check it.";
    let rows: &[WrapperRow] = &[
        (
            EXAMPLE,
            "...",
            "0 |> h(...)",
            "h(0, ...)",
            "^width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "{ 0 |> h(...) }",
            "{ h(0, ...) }",
            "^w = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "3 |> h(height = _, ...)",
            "h(height = 3, ...)",
            "^w = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "... |> h()",
            "h(...)",
            "3, ^width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "... |> h(3)",
            "h(..., 3)",
            "^width = 10",
            "size",
            None,
        ),
        // R ignores the `width` in the wrapper.
        (
            EXAMPLE,
            "...",
            "... |> h(3, width = _)",
            "h(3, width = ...)",
            "^width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "... |> h(3, width = _)",
            "h(3, width = ...)",
            "height = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "x, ...",
            "x |> h(...)",
            "h(x, ...)",
            "5, ^width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "x, ...",
            "x |> h(3, height = _, ...)",
            "h(3, height = x, ...)",
            "5",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "`_`, ...",
            "`_` |> h(...)",
            "h(`_`, ...)",
            "5, ^width = 10",
            "size",
            None,
        ),
        (
            WEIGHT,
            "...",
            "... |> h(w = 3)",
            "h(..., w = 3)",
            "^width = 10",
            "wide",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "... |> h(...)",
            "h(..., ...)",
            "5",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "... |> h(...)",
            "h(..., ...)",
            "width = 10",
            "size",
            Some(rejected),
        ),
        // The call to `h()` isn't the whole body of the wrapper.
        (
            EXAMPLE,
            "...",
            "list(1) |> h(...)",
            "h(list(1), ...)",
            "width = 10",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "...",
            "... |> h() |> print()",
            "print(h(...))",
            "width = 10",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "...",
            "lapply(1:2, function(i) ... |> h(i))",
            "lapply(1:2, function(i) h(..., i))",
            "width = 10",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "...",
            "lapply(1:2, function(i, ...) ... |> h(i))",
            "lapply(1:2, function(i, ...) h(..., i))",
            "width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "...",
            "bquote(.(... |> h()))",
            "bquote(.(h(...)))",
            "width = 10",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "...",
            "quote(... |> h())",
            "quote(h(...))",
            "width = 10",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "..., x = ... |> h()",
            "x",
            "x",
            "width = 10",
            "size",
            Some(loses),
        ),
        (
            EXAMPLE,
            "...",
            "{ h(...); 0 |> other(...) }",
            "{ h(...); other(0, ...) }",
            "width = 10",
            "size",
            Some(loses),
        ),
        // Oak doesn't know that this name reads the wrapper's `...`.
        (
            EXAMPLE,
            "...",
            r"`\x2e..` |> h()",
            r"h(`\x2e..`)",
            "width = 10",
            "size",
            None,
        ),
        // The edit must serve every caller.
        (
            EXAMPLE,
            "...",
            "3 |> h(width = _, ...)",
            "h(width = 3, ...)",
            "5",
            "size",
            Some("`width =` at <width> could supply `...` instead of the renamed parameter."),
        ),
        (
            WEIGHT,
            "...",
            "0 |> h(w = 3, ...)",
            "h(0, w = 3, ...)",
            "weight = 20",
            "size",
            Some("`w =` at <w> could supply `weight`."),
        ),
    ];
    for (formals, parameters, piped, ordinary, arguments, new_name, reason) in rows {
        let ordinary_parameters = parameters.replace("... |> h()", "h(...)");
        // The outer call is an ordinary call, then a pipe too.
        let calls = [
            (format!("relay({arguments})"), format!("relay({arguments})")),
            {
                let last = arguments.rsplit(", ").next().unwrap();
                let input = last.rsplit(" = ").next().unwrap();
                let rest = &arguments[..arguments.len() - input.len()];
                match rest.contains('=') {
                    true => (
                        format!("{input} |> relay({rest}_)"),
                        format!("relay({arguments})"),
                    ),
                    false => (format!("{input} |> relay()"), format!("relay({arguments})")),
                }
            },
        ];
        for (piped_call, ordinary_call) in calls {
            check_pairs(&[(
                formals,
                &format!("relay <- function({parameters}) {piped}\n{piped_call}"),
                &format!("relay <- function({ordinary_parameters}) {ordinary}\n{ordinary_call}"),
                new_name,
                *reason,
            )]);
        }
    }
}

/// A call in an assignment target refuses for the same reason in a pipe. The
/// assignment drops the name of the first operand that R supplies.
#[test]
fn test_rename_checks_a_pipe_in_an_assignment_target() {
    let target = "`width =` at <width> is in the target of an assignment, which Oak doesn't check.";
    let possible =
        "`width =` at <width> may be in the target of an assignment, which Oak doesn't check.";
    let loses = "`width =` at <width> would supply `...` instead of the renamed parameter when the call at <h> passes it on.";
    check_pairs_after(RELAY, &[
        (
            EXAMPLE,
            "x |> h(width = 5) <- 3",
            "h(x, width = 5) <- 3",
            "size",
            Some(target),
        ),
        (
            EXAMPLE,
            "x |> h(width = 5) |> names() <- 'a'",
            "names(h(x, width = 5)) <- 'a'",
            "size",
            Some(target),
        ),
        (
            EXAMPLE,
            "x |> h(width = _, 5) |> names() <- 'a'",
            "names(h(width = x, 5)) <- 'a'",
            "size",
            Some(target),
        ),
        (
            EXAMPLE,
            "z |> take(x |> h(width = 5), i = _) <- 3",
            "take(h(x, width = 5), i = z) <- 3",
            "size",
            Some(target),
        ),
        (
            EXAMPLE,
            "x |> h(^width = 5) |> take(z, i = _) <- 3",
            "take(z, i = h(x, ^width = 5)) <- 3",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "`<-`(x |> h(width = 5), 1)",
            "`<-`(h(x, width = 5), 1)",
            "size",
            Some(possible),
        ),
        (
            EXAMPLE,
            "x |> h(width = 5) |> `<-`(1)",
            "`<-`(h(x, width = 5), 1)",
            "size",
            Some(possible),
        ),
        (
            EXAMPLE,
            "`<-`(x |> relay(width = 5), 1)",
            "`<-`(relay(x, width = 5), 1)",
            "size",
            Some(possible),
        ),
        // Only `relay<-` runs.
        (
            EXAMPLE,
            "x |> relay(width = 5) <- 3",
            "relay(x, width = 5) <- 3",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "x |> relay(width = 5) |> names() <- 'a'",
            "names(relay(x, width = 5)) <- 'a'",
            "size",
            Some(loses),
        ),
        // `x` supplies the parameter by position before and after.
        (
            EXAMPLE,
            "x |> relay(width = _, 5) |> names() <- 'a'",
            "names(relay(width = x, 5)) <- 'a'",
            "size",
            None,
        ),
        (
            EXAMPLE,
            "x |> relay(^width = 5) |> take(z, i = _) <- 3",
            "take(z, i = relay(x, ^width = 5)) <- 3",
            "size",
            None,
        ),
    ]);

    // Without its name, the first `tag` leaves `tag = 5` for the parameter.
    let tag = "relay <- function(tag, ...) h(...)\n";
    check_pairs_after(tag, &[(
        EXAMPLE,
        "x |> relay(tag = _, tag = 5, width = 10) |> names() <- 'a'",
        "names(relay(tag = x, tag = 5, width = 10)) <- 'a'",
        "size",
        Some(loses),
    )]);
    check_pairs(&[
        (
            EXAMPLE,
            "relay <- function(x, ...) { x |> h(...) |> names() <- 'a'; x }\nrelay(2, width = 9)",
            "relay <- function(x, ...) { names(h(x, ...)) <- 'a'; x }\nrelay(2, width = 9)",
            "size",
            Some(loses),
        ),
        // The interpreter fails before it calls `h()`.
        (
            EXAMPLE,
            "relay <- function(...) ... |> h() |> names() <- 'a'\nrelay(width = 9)",
            "relay <- function(...) names(h(...)) <- 'a'\nrelay(width = 9)",
            "size",
            None,
        ),
    ]);
}

/// A placed stage is followed with the filter and through an installed wrapper.
#[test]
fn test_rename_checks_a_pipe_across_files() {
    let mut db = OakDatabase::new();
    let texts = [
        "h <- function(width = 1, ...) width\n",
        "relay <- function(...) ... |> h()\n",
        "user <- function() 10 |> relay(0, w = _)\n",
    ];
    let files = install_workspace_package_files(&mut db, "pkg", &["h"], &[
        ("h.R", texts[0]),
        ("relay.R", texts[1]),
        ("a.R", texts[2]),
    ]);
    let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
    assert_eq!(
        renamed(&db, &files, files[0], cursor, "size"),
        Ok(vec![
            texts[0].replace("width", "size"),
            texts[1].to_string(),
            texts[2].replace("w =", "size ="),
        ])
    );

    for relay in [
        "relay <- function(...) pkg::h(...)\n",
        "relay <- function(...) ... |> pkg::h()\n",
        "relay <- function(...) 3 |> pkg::h(height = _, ...)\n",
    ] {
        for installed in [false, true] {
            assert_eq!(
                renamed_through_a_package(
                    EXAMPLE,
                    relay,
                    "10 |> front::relay(width = _)\n",
                    installed
                ),
                (Ok("10 |> front::relay(size = _)\n".to_string()), vec![Ok(
                    "width".to_string()
                )])
            );
        }
    }
}

/// When `x` is bound, R calls `h()` with `width = 5` before `quote()` in
/// both assignments. Renaming only the parameter leaves `width = 5` as
/// an unused argument.
#[test]
#[ignore = "known gap: a capturing getter hides the call of the getter it reads"]
fn test_rename_checks_a_getter_below_a_capture() {
    let target = "`width =` at <width> is in the target of an assignment, which Oak doesn't check.";
    check_pairs(&[(
        "x, width = 1",
        "x |> h(width = 5) |> quote() |> take() <- 3",
        "take(quote(h(x, width = 5))) <- 3",
        "size",
        Some(target),
    )]);
}

/// `relay(x, width = 10)[1] <- v` calls `relay()` with `width` and then `relay<-`
/// with the same name. Oak can't edit a name that both get.
#[test]
fn test_rename_checks_a_wrapper_that_an_assignment_calls() {
    let outer = |call: &str| format!("relay <- function(...) h(...)\n{call}");
    let inner = |body: &str| format!("relay <- function(x, ...) {body}\nrelay(2, width = 10)");
    let refused = |from: &str, at: &str| {
        format!("`width =` at test.R:{from} would supply `...` instead of the renamed parameter when the call at test.R:{at} passes it on.")
    };
    let rows = [
        (
            outer("relay(x, width = 10)[1] <- 1"),
            Some(("3:10", "2:24")),
        ),
        (
            outer("1 -> relay(x, width = 10)[1]"),
            Some(("3:15", "2:24")),
        ),
        (outer("relay(x, width = 10)$a <- 1"), Some(("3:10", "2:24"))),
        (
            outer("names(relay(x, width = 10)) <- 'a'"),
            Some(("3:16", "2:24")),
        ),
        // Only `relay<-` runs.
        (outer("relay(x, width = 10) <- 1"), None),
        (outer("relay(x, height = 10)[1] <- 1"), None),
        // A pipe can supply what the assignment modifies.
        (
            outer("relay(x, width = 10) |> names() <- 'a'"),
            Some(("3:10", "2:24")),
        ),
        (
            outer("relay(x, width = 10) |> _[1] <- 1"),
            Some(("3:10", "2:24")),
        ),
        (
            outer("z |> take(relay(x, width = 10), i = _) <- 1"),
            Some(("3:20", "2:24")),
        ),
        (inner("h(x, ...)[1] <- 1"), Some(("3:10", "2:27"))),
        // The interpreter fails before it calls `h()`.
        (inner("h(...)[1] <- 1"), None),
    ];
    for (calls, expected) in rows {
        let reason = expected.map(|(from, at)| refused(from, at));
        let expected = match &reason {
            Some(reason) => Calls::Refused(reason),
            None => Calls::Same,
        };
        check_forwarding(&[(EXAMPLE, &calls, "size", expected)]);
    }

    // R drops the first operand's name. Otherwise `w` would match both `what`
    // and `where`, and the second call would supply `tag` twice. Oak would then
    // skip the arguments forwarded to `h()`.
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(what = 0, where = 0, ...) h(...)\nrelay(w = x, width = 10)[1] <- 1",
            "size",
            Calls::Refused(&refused("3:14", "2:45")),
        ),
        (
            EXAMPLE,
            "relay <- function(tag, ...) h(...)\nrelay(tag = x, tag = 5, width = 10)[1] <- 1",
            "size",
            Calls::Refused(&refused("3:25", "2:29")),
        ),
        // `x` still supplies the renamed parameter, by position.
        (
            EXAMPLE,
            &outer("relay(width = x, 10)[1] <- 1"),
            "size",
            Calls::Same,
        ),
    ]);

    // A call that computes an index is an ordinary call.
    check_forwarding(&[(
        EXAMPLE,
        &outer("x[relay(width = 10)] <- 1"),
        "size",
        Calls::Edited(&outer("x[relay(size = 10)] <- 1")),
    )]);

    // So is one that a pipe supplies to a later argument.
    check_forwarding(&[(
        EXAMPLE,
        &outer("relay(width = 10) |> take(x, i = _) <- 1"),
        "size",
        Calls::Edited(&outer("relay(size = 10) |> take(x, i = _) <- 1")),
    )]);
}

/// An unreadable argument or wrapper signature prevents the rename only when
/// Oak knows that a relevant or unreadable name may reach `h()`.
#[test]
fn test_rename_refuses_a_forwarded_call_it_cannot_read() {
    // The arguments of the outer call.
    let name = r"Oak can't tell how R reads the argument name `\x77idth` at test.R:3:7.";
    let outer = |body: &str, call: &str| format!("relay <- function(...) {body}\n{call}");
    let unread = r"relay(`\x77idth` = 10)";
    let rows = [
        (outer("h(...)", unread), Some(name)),
        (outer("{ unknown(...); h(...) }", unread), Some(name)),
        (
            outer("h(...)", "relay('' = 10)"),
            Some("the argument at test.R:3:7 has an empty name."),
        ),
        (
            outer("h(...)", "relay(width = 10"),
            Some("Oak can't read the arguments of the call at test.R:3:1."),
        ),
        // An unknown destination doesn't block the rename. With `1 |> h(...)`,
        // Oak knows that `h()` receives the forwarded arguments, so the
        // unreadable name does block it.
        (outer("unknown(...)", unread), None),
        (outer("unknown(...)", "relay(width = 10"), None),
        (outer("1", unread), None),
        (outer("{ if (k) `...` <- 1; h(...) }", unread), None),
        (outer("1 |> h(...)", unread), Some(name)),
        (outer("1 %>% h(...)", unread), None),
        (outer("h(...)", &format!("1 %>% {unread}")), None),
        (outer("h(...)", &format!("{unread} <- 1")), None),
    ];
    for (calls, expected) in rows {
        let expected = expected.map_or(Calls::Same, Calls::Refused);
        check_forwarding(&[(EXAMPLE, &calls, "size", expected)]);
    }

    // Oak stops reading the parameters at an unfinished default. Whether it
    // comes before or after `...`, Oak refuses only if `width` may reach `h()`.
    for formals in ["dummy = , ...", "..., dummy = "] {
        let calls = |body: &str, call: &str| format!("relay <- function({formals}) {body}\n{call}");
        let reason = "Oak can't check `width =` at test.R:3:7 because it can't read all the parameters of the function that makes the call at test.R:2:34.";
        check_forwarding(&[
            (
                EXAMPLE,
                &calls("h(...)", "relay(width = 10)"),
                "size",
                Calls::Refused(reason),
            ),
            (
                EXAMPLE,
                &calls("h(...)", "relay(height = 10)"),
                "size",
                Calls::Same,
            ),
            (
                EXAMPLE,
                &calls("unknown(...)", "relay(width = 10)"),
                "size",
                Calls::Same,
            ),
        ]);
    }

    // The parameters of the wrapper. `relay()` may keep `width` for itself.
    let reason = |argument: &str| {
        format!("Oak can't check `{argument} =` at test.R:3:7 because it can't read all the parameters of the function that makes the call at test.R:2:36.")
    };
    let calls =
        |body: &str, call: &str| format!("relay <- function(`\\x77idth`, ...) {body}\n{call}");
    let (width, abbreviated) = (reason("width"), reason("w"));
    check_forwarding(&[
        (
            EXAMPLE,
            &calls("h(...)", "relay(width = 10)"),
            "size",
            Calls::Refused(&width),
        ),
        (
            EXAMPLE,
            &calls("h(...)", "relay(w = 10)"),
            "size",
            Calls::Refused(&abbreviated),
        ),
        (
            EXAMPLE,
            &calls("h(...)", "relay(height = 10, 5)"),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &calls("h(...)", "function(...) relay(...)"),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &calls("unknown(...)", "relay(width = 10)"),
            "size",
            Calls::Same,
        ),
    ]);
}

/// An unreadable signature or argument on another path doesn't prevent Oak from
/// checking the match at `h()`.
#[test]
fn test_rename_ignores_what_it_cannot_read_on_another_path() {
    let rows = [
        // Another function that the outer call may run.
        r"relay <- function(...) h(...)
other <- function(`\x77idth`, ...) unknown(...)
f <- if (k) relay else other
f(ARGUMENT)",
        // An unreadable argument in a separate call to `other()`.
        r"other <- function(...) 1
relay <- function(...) { other(`\x77idth` = 1, ...); h(...) }
relay(ARGUMENT)",
        // An unreadable signature of `other()`, which `r()` may call instead of
        // `h()`.
        r"other <- function(`\x77idth`) 1
r <- if (k) other else h
relay <- function(...) r(...)
relay(ARGUMENT)",
    ];
    for row in rows {
        let calls = row.replace("ARGUMENT", "w = 10");
        check_forwarding(&[(EXAMPLE, &calls, "wide", Calls::Same)]);
        let reason = renamed_calls(EXAMPLE, &row.replace("ARGUMENT", "width = 10"), "size");
        assert!(reason
            .unwrap_err()
            .contains("would supply `...` instead of the renamed parameter when"));
    }
}

/// The unreadable name is written in an installed wrapper, where Oak doesn't
/// check the call to `h()` itself. Only a relevant name that reaches this call
/// prevents the rename.
#[test]
fn test_rename_with_an_unreadable_name_in_an_installed_wrapper() {
    let unread = r"pkg::h(`\x77idth` = 3, ...)";
    let reason = |column: usize| {
        format!("Oak can't check `width =` at script.R:1:14 because it can't read the other arguments of the call at relay.R:1:{column}.")
    };
    for (formals, call, column) in [
        ("...", "front::relay(width = 10)\n", Some(24)),
        ("...", "front::relay(height = 10)\n", None),
        ("...", "front::relay(10)\n", None),
        // The wrapper keeps the argument.
        ("width, ...", "front::relay(width = 10)\n", None),
        // R rejects the call before it runs the wrapper.
        ("x, ...", "front::relay(width = 10, x = 1, x = 2)\n", None),
    ] {
        let relay = format!("relay <- function({formals}) {unread}\n");
        let expected = match column.map(reason) {
            Some(reason) => (
                Err(format!("Can't rename `width` to `size`: {reason}")),
                vec![Err(reason)],
            ),
            None => (Ok(call.to_string()), vec![]),
        };
        assert_eq!(
            (call, renamed_through_a_package(EXAMPLE, &relay, call, true)),
            (call, expected)
        );
    }
}

/// In `` `<-`(relay(x, width = 10), 1) ``, R's own operator passes `width` to
/// `relay<-`. A local function named `<-` may evaluate `relay()` instead, which
/// passes `width` to `h()`. Oak refuses if `width` may reach `h()`, whether the
/// call to `relay()` or the call to `h()` is in such a target.
#[test]
fn test_rename_checks_a_wrapper_that_an_assignment_may_call() {
    let outer = |call: &str| format!("relay <- function(x, ...) h(x, ...)\n{call}");
    let reason = |at: &str| {
        format!("`width =` at test.R:{at} may be in the target of an assignment, which Oak doesn't check.")
    };
    for (call, at) in [
        ("`<-`(relay(x, width = 10), 1)", "3:15"),
        ("base::`=`(names(relay(x, width = 10)), 'a')", "3:26"),
        ("relay(x, width = 10) |> base::`<-`(1)", "3:10"),
        ("`<-`(x |> relay(width = 10), 1)", "3:17"),
        ("0 |> relay(width = 10) |> `<-`(1)", "3:12"),
        (
            "`<-` <- function(x, value) x; `<-`(relay(x, width = 10), 1)",
            "3:45",
        ),
    ] {
        check_forwarding(&[(EXAMPLE, &outer(call), "size", Calls::Refused(&reason(at)))]);
    }
    for call in [
        "`<-`(relay(x, height = 10), 1)",
        "`<-`(relay(x, ...), 1)",
        "`<-`(x %>% relay(width = 10), 1)",
    ] {
        check_forwarding(&[(EXAMPLE, &outer(call), "size", Calls::Same)]);
    }

    // `relay()` keeps `width`.
    check_forwarding(&[(
        EXAMPLE,
        "relay <- function(x, width, ...) h(x, ...)\n`<-`(relay(x, width = 10), 1)",
        "size",
        Calls::Same,
    )]);

    // Oak can't read the escaped parameter name in `relay()`, so `width`
    // may reach `h()`. Forwarding `height` wouldn't affect the rename.
    check_forwarding(&[
        (
            EXAMPLE,
            "relay <- function(`\\x78` = 1, ...) h(...)\n`<-`(relay(width = 10), 1)",
            "size",
            Calls::Refused(&reason("3:12")),
        ),
        (
            EXAMPLE,
            "relay <- function(`\\x78` = 1, ...) h(...)\n`<-`(relay(height = 10), 1)",
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &outer("`<-`(relay(x, width = 10, `\\x77` = 1), 1)"),
            "size",
            Calls::Refused("Oak can't tell how R reads the argument name `\\x77` at test.R:3:27."),
        ),
    ]);

    // Inside the wrapper.
    let inner = |formals: &str, body: &str, call: &str| {
        format!("relay <- function({formals}) {body}\n{call}")
    };
    let reason = "Oak can't check `width =` at test.R:3:10 because an assignment may modify the result of the call at test.R:2:32.";
    check_forwarding(&[
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(h(x, ...), 1)", "relay(2, width = 10)"),
            "size",
            Calls::Refused(reason),
        ),
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(h(x, ...), 1)", "relay(2, height = 10)"),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &inner(
                "x, width, ...",
                "`<-`(h(x, ...), 1)",
                "relay(2, width = 10)",
            ),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(unknown(x, ...), 1)", "relay(2, width = 10)"),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &inner(
                "x, ...",
                "`<-`(h(x, ...), 1)",
                "user <- function(...) relay(2, ...)",
            ),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(h(x, ...), 1)", "0 %>% relay(width = 10)"),
            "size",
            Calls::Same,
        ),
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(0 %>% h(...), 1)", "relay(2, width = 10)"),
            "size",
            Calls::Same,
        ),
    ]);
    // The same calls in a native pipe.
    let reason = |argument: &str, site: &str| {
        format!("Oak can't check `width =` at test.R:3:{argument} because an assignment may modify the result of the call at test.R:2:{site}.")
    };
    check_forwarding(&[
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(h(x, ...), 1)", "0 |> relay(width = 10)"),
            "size",
            Calls::Refused(&reason("12", "32")),
        ),
        (
            EXAMPLE,
            &inner("x, ...", "`<-`(0 |> h(...), 1)", "relay(2, width = 10)"),
            "size",
            Calls::Refused(&reason("10", "37")),
        ),
    ]);
}

/// Known limitation in the first row, where Oak should allow the rename as in
/// the last row. `relay()` rejects the two arguments named `x`, even if R drops
/// the name of the first argument, so it never passes `w` on. Oak refuses
/// because it can't resolve the assignment operator.
///
/// The refusal of the second row avoids relying on a rejection that may not
/// hold. R's assignment operator calls only `relay<-()` there. But a nested
/// target such as `relay(x = z, x = 1, w = 10, ...)[1] <- 1` also calls
/// `relay()` and drops the name of `x = z`. With only one argument named `x`,
/// `relay()` can forward `w` to `h()` if `...` supplies `widths` by its full
/// name.
#[test]
fn test_rename_refuses_a_rejected_call_that_an_assignment_may_modify() {
    let user = |call: &str| {
        format!("relay <- function(x, widths = 0, ...) h(...)\n`relay<-` <- function(obj, ..., value) value\nuser <- function(...) {{ z <- 9; {call} }}")
    };
    let reason = |column: usize| {
        format!("`w =` at test.R:4:{column} may be in the target of an assignment, which Oak doesn't check.")
    };
    check_beside_dots(&[
        (
            "width = 1, ...",
            &user("`<-`(relay(z, x = 1, x = 2, w = 10, ...), 1)"),
            "size",
            Some(&reason(61)),
        ),
        (
            "width = 1, ...",
            &user("`<-`(relay(x = z, x = 1, w = 10, ...), 1)"),
            "size",
            Some(&reason(58)),
        ),
        (
            "width = 1, ...",
            &user("relay(z, x = 1, x = 2, w = 10, ...)"),
            "size",
            None,
        ),
    ]);
}

/// Known gap. `set()` is another name for `<-`, and so is an escaped spelling.
/// `h<-` gets `width`, not `h()`. Oak should refuse because `x` becomes 1
/// instead of 5 after the rename.
#[test]
fn test_rename_edits_the_target_of_an_operator_alias_is_a_known_gap() {
    for operator in ["set", r"`\x3c-`", r"base::`\x3c-`"] {
        let calls = |name: &str| {
            format!("`h<-` <- function(x, width = 1, ..., value) width\nset <- `<-`\nx <- 0\n{operator}(h(x, {name} = 5), 0)")
        };
        check_forwarding(&[(
            EXAMPLE,
            &calls("width"),
            "size",
            Calls::Edited(&calls("size")),
        )]);
    }
}

/// Known gap. The interpreter rejects both assignments because it can't modify
/// `...`. Compiled code replaces only the first `...`. In the first example,
/// `relay()` forwards `width = 9`. In the second, the remaining `...` supplies
/// it. Oak should refuse because the renamed parameter gets its default of 1
/// in the first example and the positional argument 3 in the second.
///
/// To observe this in R, record `width` in `h()` and return `value` from the
/// setter, because the assignment can still fail later.
#[test]
fn test_rename_ignores_a_compiled_assignment_to_dots_is_a_known_gap() {
    for calls in [
        "relay <- function(x, ...) h(...)\nrun <- function(...) relay(..., width = 9)[1] <- 42",
        "run <- function(...) h(..., ...)[1] <- 42\nrun(3, width = 9)",
    ] {
        check_forwarding(&[("x, width = 1, ...", calls, "size", Calls::Same)]);
    }
}

/// Known gap. The assignment calls `relay<-`, which passes `width` on to `h()`.
/// Oak should refuse because `x` becomes 1 instead of 10 after the rename.
#[test]
fn test_rename_ignores_a_replacement_wrapper_is_a_known_gap() {
    let calls = "`relay<-` <- function(x, ..., value) h(...)\nx <- 0\nrelay(x, width = 10) <- 5";
    check_forwarding(&[(EXAMPLE, calls, "size", Calls::Same)]);
}

/// The wrapper takes `width` for itself, so there is nothing to refuse.
#[test]
fn test_rename_allows_a_pipe_into_a_wrapper_that_keeps_the_name() {
    check_forwarding(&[(
        EXAMPLE,
        "relay <- function(width, ...) h(...)\n0 |> relay(width = 10)",
        "size",
        Calls::Same,
    )]);
}

/// Rename a parameter of `pkg::h()`, a workspace function, which `relay()` in
/// the package `front` calls. Return the edited script or the error, and the
/// calls that the search finds without the filter.
fn renamed_through_a_package(
    formals: &str,
    relay: &str,
    call: &str,
    installed: bool,
) -> (Result<String, String>, Vec<Result<String, String>>) {
    let mut db = OakDatabase::new();
    let script = upsert(&mut db, "script.R", call);
    place_in_workspace_scripts(&mut db, vec![script]);
    let owner = format!("h <- function({formals}) c(width)\n");
    let owner = add_workspace_package(&mut db, "pkg", "export(h)", &[("h.R", &owner)]);
    let files = [("relay.R", relay)];
    if installed {
        add_library_package(&mut db, "front", "export(relay)", &files);
    } else {
        add_workspace_package(&mut db, "front", "export(relay)", &files);
    }
    let cursor = TextSize::from(14);
    let calls = |filter| parameter_rename_calls(&db, owner[0], cursor, "size", filter).unwrap();
    let edits = rename(&db, owner[0], cursor, "size");
    let filtered = calls(true);
    assert_eq!(
        edits.as_ref().err().map(|err| err.to_string()),
        filtered
            .iter()
            .find_map(|call| call.as_ref().err())
            .map(|reason| format!("Can't rename `width` to `size`: {reason}"))
    );
    let text = edits
        .map(|edits| {
            // The package that has the wrapper is never edited.
            assert!(edits
                .iter()
                .all(|edit| [script, owner[0]].contains(&edit.file)));
            edited_text(&db, script, &edits)
        })
        .map_err(|err| err.to_string());
    let mut unfiltered: Vec<_> = calls(false)
        .into_iter()
        .map(|call| call.map(|name| name.file.source_text(&db)[name.range].to_string()))
        .collect();
    // The script is also an open file without a root, so it is searched twice.
    unfiltered.dedup();
    (text, unfiltered)
}

/// Oak can edit the call in the script but not the installed wrapper. The edit
/// must preserve the matches of arguments written in the wrapper.
#[test]
fn test_rename_checks_callers_of_an_installed_wrapper() {
    let relay = "relay <- function(...) pkg::h(...)\n";
    assert_eq!(
        renamed_through_a_package(EXAMPLE, relay, "front::relay(width = 10)\n", true),
        (Ok("front::relay(size = 10)\n".to_string()), vec![Ok(
            "width".to_string()
        )])
    );

    // With the edit, `h()` would get two arguments called `size`.
    let relay = "relay <- function(...) pkg::h(size = 3, ...)\n";
    let reason = "`width =` at script.R:1:14 would supply `...` instead of the renamed parameter when the call at relay.R:1:24 passes it on.";
    assert_eq!(
        renamed_through_a_package(EXAMPLE, relay, "front::relay(width = 10)\n", true),
        (
            Err(format!("Can't rename `width` to `size`: {reason}")),
            vec![Err(reason.to_string())]
        )
    );
}

/// Known gap. Oak should refuse both renames because `w = 3` in the installed
/// wrapper stops supplying the renamed parameter.
///
/// - In `relay(weight = 20)`, `size` gets its default of 1 instead of 3.
/// - In `relay(42)`, `42` supplies `size` instead of `height`, which gets its
///   default of 2.
///
/// The full search catches both changes at the calls in the script. The filter
/// skips those calls because neither has a name that could match `width` or
/// `size`. Only a workspace wrapper gets a separate check at `w = 3`.
#[test]
fn test_rename_ignores_a_fixed_name_of_an_installed_wrapper_is_a_known_gap() {
    let relay = "relay <- function(...) pkg::h(w = 3, ...)\n";
    let missed = "`w =` at relay.R:1:31 would supply `...` instead of the renamed parameter with the arguments of the call at script.R:1:1.";
    for (formals, call, in_workspace) in [
        (
            WEIGHT,
            "front::relay(weight = 20)\n",
            "`w =` at R/relay.R:1:31 could supply `weight`.",
        ),
        (
            EXAMPLE,
            "front::relay(42)\n",
            "`w =` at R/relay.R:1:31 could supply `...` instead of the renamed parameter.",
        ),
    ] {
        assert_eq!(
            renamed_through_a_package(formals, relay, call, true),
            (Ok(call.to_string()), vec![Err(missed.to_string())])
        );
        let (text, _) = renamed_through_a_package(formals, relay, call, false);
        assert_eq!(
            text,
            Err(format!("Can't rename `width` to `size`: {in_workspace}"))
        );
    }
}
