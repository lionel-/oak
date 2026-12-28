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
        (EXAMPLE, "h(w = 2, ...)", "size", Some(format!("`w =` at test.R:2:22 {loses}"))),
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
        // A pipe stage and a replacement target can receive arguments that
        // aren't written in the call.
        ("obj |> h(height = 2)", Calls::Same),
        ("1 |> h(junk = _)", Calls::Same),
        ("1 |> h(width = 2)", Calls::Refused("test.R:2:8")),
        ("1 |> h(width = _)", Calls::Refused("test.R:2:8")),
        ("1 %>% h(size = 2)", Calls::Refused("test.R:2:9")),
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
        blocker(EXAMPLE, "1 |> h(width = 2)", "size").as_deref(),
        Some("`width` to `size`: `width =` at test.R:2:8 is in a pipe stage, which can receive arguments that aren't written in the call.")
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
        let source = |formal: &str| {
            let argument = argument.replace("width", formal);
            format!("h <- function({formal} = 1, ...) {{ call <- {reader}; call[[1]] <- quote(other); eval(call, parent.frame()) }}\nother <- function(width = 1, ...) width\nh({argument})\n")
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
        // References include the formal and its reads, but not the later
        // writes or the argument names that rename also edits.
        assert_eq!(ranges(&references), [
            sites[0], sites[1], sites[3], sites[5]
        ]);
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
/// both calls return 10 instead of 15.
#[test]
#[ignore = "known gap: rename doesn't check whether the new name already refers to another variable"]
fn test_rename_refuses_a_new_name_that_the_function_reads() {
    for call in ["h(width = 5)", "h(5)"] {
        let mut db = OakDatabase::new();
        let source = format!("h <- function(width) width + size\nsize <- 10\n{call}\n");
        let file = upsert(&mut db, "test.R", &source);
        let cursor = TextRange::at(TextSize::from(14), TextSize::from(5));
        assert!(
            renamed(&db, &[file], file, cursor, "size").is_err(),
            "{call}"
        );
    }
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
