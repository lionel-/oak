//! Edits that replace an abbreviated argument name with the full parameter
//! name.

use std::ops::Range;
use std::slice;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::full_argument_name_edits;
use oak_ide::FullArgumentNameEdit;
use oak_index::builder::limit_expansion_allowance;
use oak_semantic::SemanticModel;

use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

const SETUP: &str = "h <- function(width) width
plain <- function(width = 0, ...) width
two <- function(width, height) width - height
relay <- function(...) h(...)
intercept <- function(..., width = 99) h(...)
";

/// For each partial match, the name's range, the name R reads and the full
/// parameter name.
fn warnings(db: &OakDatabase, file: File) -> Vec<(TextRange, String, String)> {
    SemanticModel::new(db, file)
        .partial_argument_matches()
        .into_iter()
        .map(|matched| {
            (
                matched.range,
                matched.argument,
                matched.parameter.to_string(),
            )
        })
        .collect()
}

fn applied(text: &str, edit: &FullArgumentNameEdit) -> String {
    let mut text = text.to_string();
    text.replace_range(Range::<usize>::from(edit.range), &edit.new_text);
    text
}

fn whole(text: &str) -> TextRange {
    TextRange::up_to(TextSize::of(text))
}

/// Return the warning count and the result of applying each edit separately.
/// Each edit must remove only its own warning and also be available with the
/// cursor at the start of the name.
fn offered(source: &str) -> (usize, Vec<String>) {
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", source);
    let before = warnings(&db, file);
    let edits = full_argument_name_edits(&db, file, whole(source));

    let texts = edits.iter().map(|edit| {
        let cursor = TextRange::empty(edit.range.start());
        let at_cursor = full_argument_name_edits(&db, file, cursor);
        assert_eq!(at_cursor, slice::from_ref(edit));

        let text = applied(source, edit);
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &text);
        let names = |warnings: Vec<(TextRange, String, String)>| -> Vec<(String, String)> {
            let names = warnings.into_iter();
            names.map(|(_, name, full)| (name, full)).collect()
        };
        let others = before.iter().filter(|(range, ..)| *range != edit.range);
        assert_eq!(names(warnings(&db, file)), names(others.cloned().collect()));
        text
    });
    let texts = texts.collect();
    (before.len(), texts)
}

/// Each row is a line of code and the same line after the only edit.
fn check_fixed(rows: &[(&str, &str)]) {
    for (code, expected) in rows {
        let source = |code: &str| format!("{SETUP}{code}\n");
        assert_eq!(
            (code, offered(&source(code))),
            (code, (1, vec![source(expected)]))
        );
    }
}

/// Oak warns about one name in each row but offers no edit.
fn check_withheld(rows: &[&str]) {
    for code in rows {
        let source = format!("{SETUP}{code}\n");
        assert_eq!((code, offered(&source)), (code, (1, vec![])));
    }
}

/// Oak neither warns nor offers an edit.
fn check_quiet(rows: &[&str]) {
    for code in rows {
        let source = format!("{SETUP}{code}\n");
        assert_eq!((code, offered(&source)), (code, (0, vec![])));
    }
}

#[test]
fn test_writes_the_full_name() {
    check_fixed(&[
        ("h(w = 10)", "h(width = 10)"),
        ("h(w = )", "h(width = )"),
        ("two(1, w = 2)", "two(1, width = 2)"),
        ("g <- h; g(wid = 1)", "g <- h; g(width = 1)"),
        (
            "plain(1 + 1, w = 2, other = 3)",
            "plain(1 + 1, width = 2, other = 3)",
        ),
        // `relay()` forwards both spellings. `keep()` takes both for itself.
        ("relay(w = 10)", "relay(width = 10)"),
        (
            "keep <- function(width, ...) { if (u) unknown(...); width }; keep(1, w = 2)",
            "keep <- function(width, ...) { if (u) unknown(...); width }; keep(1, width = 2)",
        ),
        ("1 |> h(w = _)", "1 |> h(width = _)"),
        ("1 |> plain(w = 2)", "1 |> plain(width = 2)"),
        ("1 |> two(w = 2)", "1 |> two(width = 2)"),
        ("1 |> relay(w = _)", "1 |> relay(width = _)"),
    ]);
}

#[test]
fn test_keeps_the_spelling() {
    check_fixed(&[
        ("h(\"w\" = 1)", "h(\"width\" = 1)"),
        ("h('w' = 1)", "h('width' = 1)"),
        ("h(\"\\x77\" = 1)", "h(\"width\" = 1)"),
        ("h(`w` = 1)", "h(width = 1)"),
        (
            "f <- function(`été`) 1; f(ét = 1)",
            "f <- function(`été`) 1; f(`été` = 1)",
        ),
        (
            "f <- function(été) 1; 'é'; f(é = 1)",
            "f <- function(été) 1; 'é'; f(`été` = 1)",
        ),
        // Rust classifies U+24B6 and U+093E as alphabetic, but R can
        // require backticks for names containing them.
        (
            "f <- function(`a\u{24b6}`) 1; f(a = 1)",
            "f <- function(`a\u{24b6}`) 1; f(`a\u{24b6}` = 1)",
        ),
        (
            "f <- function(`a\u{93e}`) 1; f(`a` = 1)",
            "f <- function(`a\u{93e}`) 1; f(`a\u{93e}` = 1)",
        ),
        (
            "f <- function(`a\u{24b6}`) 1; f(\"a\" = 1)",
            "f <- function(`a\u{24b6}`) 1; f(\"a\u{24b6}\" = 1)",
        ),
        (
            "f <- function(été) 1; f('ét' = 1)",
            "f <- function(été) 1; f('été' = 1)",
        ),
        (
            "f <- function(`my par`) 1; f(my = 1)",
            "f <- function(`my par`) 1; f(`my par` = 1)",
        ),
        (
            "f <- function(`my par`) 1; f('my' = 1)",
            "f <- function(`my par`) 1; f('my par' = 1)",
        ),
        (
            "f <- function(`it's`) 1; f('it' = 1)",
            "f <- function(`it's`) 1; f('it\\'s' = 1)",
        ),
        (
            "f <- function(`if`) 1; f(i = 1)",
            "f <- function(`if`) 1; f(`if` = 1)",
        ),
    ]);
    // Oak doesn't rewrite these tokens in place.
    check_withheld(&[
        "h(r\"(w)\" = 1)",
        "f <- function(`NULLable`) 1; f(NULL = 1)",
    ]);
}

#[test]
fn test_offers_nothing_without_a_warning() {
    check_quiet(&[
        "h(width = 1)",
        "f <- if (u) h else plain; f(w = 1)",
        "h(w = 1, 2)",
        "h(w = 1, width = 2)",
        "f <- function(width, weight) 1; f(w = 1)",
        "1 %>% plain(w = 2)",
        "quote(h(w = 1))",
        // The caller's `...` can supply `width`.
        "g <- function(...) h(w = 1, ...)",
    ]);
}

/// `intercept()` passes `w` on but keeps `width` for itself.
#[test]
fn test_withholds_a_name_that_the_wrapper_would_take() {
    check_withheld(&[
        "intercept(w = 10)",
        "f <- function(width, ...) 1; r <- function(..., width) f(...); r(1, w = 2)",
    ]);
}

/// A method can have different parameter names from `f()`. Oak withholds
/// the edit when it recognizes a call to `UseMethod()` or `NextMethod()`
/// in the frame of `f()`, even when `w` reaches `f()` through `r()`.
#[test]
fn test_withholds_a_name_that_recognized_dispatch_passes_on() {
    let bodies = [
        "UseMethod('f')",
        "{ x <- 1; if (x) UseMethod('f') }",
        "NextMethod()",
        "{ d <- UseMethod; d('f') }",
        "base::UseMethod('f')",
    ];
    for body in bodies {
        let function = format!("f <- function(x, width) {body}");
        check_withheld(&[
            &format!("{function}; f(1, w = 2)"),
            &format!("{function}; r <- function(...) f(...); r(1, w = 2)"),
        ]);
    }
    // A nested function forwards its own arguments, not those of `f()`.
    check_fixed(&[(
        "f <- function(x, width) { g <- function(y) UseMethod('g'); g(x) }; f(1, w = 2)",
        "f <- function(x, width) { g <- function(y) UseMethod('g'); g(x) }; f(1, width = 2)",
    )]);
}

/// Oak misses dispatch through an infix alias of `UseMethod()` or through
/// `get()` or `match.fun()`. With `f.default <- function(x, wide = 0, ...) wide`,
/// `f(1, w = 2)` returns 2 but `f(1, width = 2)` returns 0.
///
/// This is a known gap. Oak should withhold the edit for every spelling of
/// the call to `UseMethod()`.
#[test]
fn test_edits_a_call_of_a_generic_with_unrecognized_dispatch_is_a_known_gap() {
    for function in [
        "`%u%` <- UseMethod; f <- function(x, width) 'f' %u% x",
        "f <- function(x, width) get('UseMethod')('f')",
        "f <- function(x, width) match.fun('UseMethod')('f')",
    ] {
        check_fixed(&[(
            &format!("{function}; f(1, w = 2)"),
            &format!("{function}; f(1, width = 2)"),
        )]);
    }
    check_withheld(&["`%u%` <- UseMethod; f <- function(x, width) `%u%`('f', x); f(1, w = 2)"]);
}

/// Expanding `w` can change a coefficient's name and break a lookup
/// such as `coef(fit)["h(w = x)"]`.
#[test]
fn test_withholds_a_name_in_a_formula() {
    check_withheld(&[
        "y ~ h(w = x)",
        "h(w = x) ~ y",
        "~ h(w = x)",
        "y ~ x + log(h(w = x))",
        "a ~ b ~ h(w = x)",
        "lm(y ~ (h)(w = x))",
        "plain(~ { function(x) h(w = x) })",
        "y ~ relay(w = x)",
        "y ~ h('w' = x)",
    ]);
    check_quiet(&["y ~ h(width = x)"]);
}

/// The formula can be an argument or a neighbor of the edited call. In
/// `h(w = y ~ h(w = x))`, Oak warns about both names but offers to expand
/// only the outer `w`.
#[test]
fn test_edits_a_name_outside_a_formula() {
    check_fixed(&[
        ("h(w = y ~ x)", "h(width = y ~ x)"),
        ("h(w = ~ x)", "h(width = ~ x)"),
        ("two(y ~ x, h = 1)", "two(y ~ x, height = 1)"),
        ("y ~ x; h(w = 1)", "y ~ x; h(width = 1)"),
        ("list(y ~ x, h(w = 1))", "list(y ~ x, h(width = 1))"),
        ("-h(w = 1) + 1", "-h(width = 1) + 1"),
    ]);

    let source = |code: &str| format!("{SETUP}{code}\n");
    assert_eq!(
        offered(&source("h(w = y ~ h(w = x))")),
        (2, vec![source("h(width = y ~ h(w = x))")])
    );
}

/// In one call to `f()`, `quote` resolves to `identity()` and evaluates
/// `h(w = 1)`. In the other, `base::quote()` captures the same expression.
/// Editing `w` would change the captured code.
#[test]
fn test_withholds_a_name_that_an_evaluation_may_capture() {
    check_withheld(&[
        "f <- function() quote(h(w = 1)); f(); quote <- identity; f()",
        "quote <- identity; f <- function() quote(h(w = 1)); f(); quote <- 1L; f()",
    ]);
}

/// In the second call to `f()`, `bquote()` evaluates `.(1)` but captures
/// `h(w = 1)`. Oak records only arguments captured whole, so it misses this
/// capture and offers an edit. This is a known gap. Oak should withhold it.
#[test]
fn test_edits_a_name_beside_a_hole_is_a_known_gap() {
    let source = |name: &str| {
        format!(". <- identity; bquote <- identity; f <- function() bquote(.(1) + h({name} = 1)); f(); bquote <- 1L; f()")
    };
    check_fixed(&[(&source("w"), &source("width"))]);
}

/// With `splice = TRUE`, `bquote()` evaluates `h(w = 1)`, so the warning
/// is right. With `splice = FALSE`, it captures `..(h(w = 1))`, so the
/// edit changes the expression that `bquote()` returns.
///
/// This is a known gap. Oak should withhold the edit when it can't tell
/// which value `splice` has.
#[test]
fn test_edits_a_possible_splice_is_a_known_gap() {
    let source =
        |splice: &str, name: &str| format!("bquote(list(..(h({name} = 1))), splice = {splice})");
    for splice in ["flag", "TRUE"] {
        check_fixed(&[(&source(splice, "w"), &source(splice, "width"))]);
    }
    check_quiet(&[&source("FALSE", "w")]);
}

/// Oak finds an `h()` with a `width` parameter. R calls a different `h()`
/// that matches `w` exactly and takes `width` in `...`. The edit changes
/// the result from 1 to 0.
///
/// - By the time R evaluates the default or the delayed value, a later
///   assignment has bound `h` to a different function.
/// - `bquote()` and `delayedAssign()` evaluate the call in the environment
///   specified by `where` and `eval.env`, respectively.
///
/// These are known gaps. Oak should neither warn nor offer an edit.
#[test]
fn test_edits_a_call_that_runs_later_or_elsewhere_is_a_known_gap() {
    let exact = "h <- function(w = 0, ...) w";
    let gaps = [
        format!("f <- function(x = h(@ = 1)) {{ {exact}; x }}; f()"),
        format!("delayedAssign('x', h(@ = 1)); {exact}; x"),
        "bquote(.(h(@ = 1)), where = list(h = function(w = 0, ...) w))".to_string(),
        format!("{exact}; f <- function() {{ h <- function(width) 1; delayedAssign('x', h(@ = 1), eval.env = globalenv()); x }}; f()"),
    ];
    // `h()` has the parameter `width` where and when the call runs.
    let right = [
        "f <- function(x = h(@ = 1)) { y <- 1; x }; f()",
        "delayedAssign('x', h(@ = 1)); x",
        "bquote(.(h(@ = 1)))",
    ];
    for source in gaps.iter().map(String::as_str).chain(right) {
        check_fixed(&[(&source.replace('@', "w"), &source.replace('@', "width"))]);
    }
    check_quiet(&[
        &format!("f <- function() {{ {exact}; h(w = 1) }}; f()"),
        &format!("{exact}; delayedAssign('x', h(w = 1)); x"),
    ]);
}

/// The lookup misses the assignment to the global `h` inside `local()`. The new
/// `h()` matches `w` exactly and takes `width` in `...`, so the edit changes
/// the result from 1 to 0.
///
/// This is a known gap. Oak should neither warn nor offer an edit.
#[test]
fn test_edits_a_call_after_a_global_write_from_a_block_is_a_known_gap() {
    let exact = "function(w = 0, ...) w";
    let local =
        |name: &str| format!("local(assign('h', {exact}, envir = globalenv())); h({name} = 1)");
    check_fixed(&[(&local("w"), &local("width"))]);
    check_quiet(&[&format!("assign('h', {exact}); h(w = 1)")]);
}

/// Oak matches the arguments to `f()`. Since `set()` is an alias for `<-`,
/// R calls `f<-()` instead. It matches `w` exactly but takes `width` in
/// `...`, so the edit changes `x` from 5 to 0.
///
/// Rename shares this known gap. Oak should neither warn nor offer an edit.
#[test]
fn test_edits_the_target_of_an_assignment_alias_is_a_known_gap() {
    let functions = "f <- function(x, width) width; `f<-` <- function(x, w = 0, ..., value) w";
    let set = |name: &str| format!("{functions}; set <- `<-`; x <- 0; set(f(x, {name} = 5), 0); x");
    check_fixed(&[(&set("w"), &set("width"))]);
    check_quiet(&[&format!("{functions}; x <- 0; f(x, w = 5) <- 0; x")]);
}

/// The index binds parameters in order, so it finds the outer `h()` in
/// the default for `x`. R calls the function supplied by the later parameter
/// `h`, which takes `w` exactly but sends `width` to `...`. The edit changes
/// the result of `g()` from 1 to 0.
///
/// This is a known gap. Oak should neither warn nor offer an edit, regardless
/// of the order of the parameters.
#[test]
fn test_edits_a_default_that_calls_a_later_parameter_is_a_known_gap() {
    let later =
        |name: &str| format!("g <- function(x = h({name} = 1), h = function(w = 0, ...) w) x; g()");
    check_fixed(&[
        (&later("w"), &later("width")),
        // No parameter hides `h()`.
        (
            "g <- function(x = h(w = 1), y = 2) x; g()",
            "g <- function(x = h(width = 1), y = 2) x; g()",
        ),
    ]);
    check_quiet(&["g <- function(h = function(w = 0, ...) w, x = h(w = 1)) x; g()"]);
}

/// The index misses that `q()` is an alias of `base::quote()`. The edit
/// changes the expression that `q()` returns without ever calling `h()`.
///
/// This is a known gap. Oak should neither warn nor offer an edit, just
/// as for a direct call to `base::quote()`.
#[test]
fn test_edits_a_call_captured_by_an_alias_is_a_known_gap() {
    check_fixed(&[
        (
            "q <- base::quote; q(h(w = 1))",
            "q <- base::quote; q(h(width = 1))",
        ),
        // `identity()` evaluates its argument.
        (
            "q <- base::identity; q(h(w = 1))",
            "q <- base::identity; q(h(width = 1))",
        ),
    ]);
    check_quiet(&["base::quote(h(w = 1))"]);
}

/// `alist()` and `` `~`() `` capture `h(w = 1)` as code. Oak treats it
/// as an evaluated call and offers an edit that changes the captured code.
/// The check for the `~` operator misses the explicit function call.
///
/// This is a known gap. Oak should withhold both edits.
#[test]
fn test_edits_a_call_captured_by_an_unmarked_function_is_a_known_gap() {
    check_fixed(&[
        ("alist(h(w = 1))", "alist(h(width = 1))"),
        ("`~`(h(w = 1))", "`~`(h(width = 1))"),
    ]);
}

/// R reads `\x68` as `h`, but the index misses the assignment to `h`.
/// The replacement function takes `w` exactly and sends `width` to `...`,
/// so the edit changes the result from 1 to 0.
///
/// This is a known gap. Oak should neither warn nor offer an edit, as
/// when the assignment spells the name `h`.
#[test]
fn test_edits_a_call_after_an_escaped_assignment_is_a_known_gap() {
    let assigned =
        |target: &str, name: &str| format!("{target} <- function(w = 0, ...) w; h({name} = 1)");
    // `\x69` is `i`, so the last assignment leaves `h()` alone.
    for target in ["\"\\x68\"", "`\\x68`", "\"\\x69\""] {
        check_fixed(&[(&assigned(target, "w"), &assigned(target, "width"))]);
    }
    check_quiet(&[&assigned("\"h\"", "w"), &assigned("`h`", "w")]);
}

#[test]
fn test_edits_several_names_alone_or_in_turn() {
    let source = |arguments: &str| format!("{SETUP}two({arguments})\n");
    let text = source("w = 1, he = 2");
    assert_eq!(
        offered(&text),
        (2, vec![
            source("width = 1, he = 2"),
            source("w = 1, height = 2")
        ])
    );
    for index in [0, 1] {
        let mut text = text.clone();
        for remaining in [2, 1] {
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &text);
            let edits = full_argument_name_edits(&db, file, whole(&text));
            assert_eq!(edits.len(), remaining);
            text = applied(&text, &edits[index.min(remaining - 1)]);
        }
        assert_eq!(text, source("width = 1, height = 2"));
    }
}

/// `[` and `]` mark the requested range. `|` marks a cursor.
#[test]
fn test_offers_names_that_touch_the_range() {
    let rows: &[(&str, &[&str])] = &[
        ("h(|wid = 1)", &["wid"]),
        ("h(w|id = 1)", &["wid"]),
        ("h(wid| = 1)", &["wid"]),
        ("h|(wid = 1)", &[]),
        ("h(wid |= 1)", &[]),
        ("h(wid = 1|)", &[]),
        ("h([wid = 1]); h(w = 2)", &["wid"]),
        ("[h(wid = 1); h(w = 2)]", &["wid", "w"]),
        ("h(wid = [1); h](w = 2)", &[]),
        // The range touches `wid` but not the outer argument name `wi`.
        ("plain(wi = h([wid] = 1))", &["wid"]),
        ("plain(1, wi = h(1)[, x], [w = 2)]", &[]),
    ];
    for (marked, expected) in rows {
        let marked = format!("{SETUP}{marked}\n");
        let start = marked.rfind(['[', '|']).unwrap();
        let is_cursor = marked[start..].starts_with('|');
        let mut text = marked.clone();
        text.remove(start);
        let end = match is_cursor {
            true => start,
            false => {
                let end = text.rfind(']').unwrap();
                text.remove(end);
                end
            },
        };
        let range = TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32));
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &text);
        let edits = full_argument_name_edits(&db, file, range);
        let names: Vec<_> = edits.iter().map(|edit| &text[edit.range]).collect();
        assert_eq!((&marked, names.as_slice()), (&marked, *expected));
    }
}

/// An analysis limit in `main.R` suppresses the edit even in `test.R`.
/// Missing imports in one file can hide definitions in another.
#[test]
fn test_withholds_every_edit_under_an_analysis_limit() {
    for (allowance, expected) in [(4, 0), (100, 1)] {
        let _allowance = limit_expansion_allowance(allowance);
        let mut db = OakDatabase::new();
        let source = "h <- function(width) width\nh(w = 1)\n";
        let file = upsert(&mut db, "test.R", source);
        let main = "boot <- function(f) source(f)\nboot('a.R')\nboot('config.R')\n";
        let main = upsert(&mut db, "main.R", main);
        let a = upsert(&mut db, "a.R", "x <- 1\ny <- 2\n");
        let config = upsert(&mut db, "config.R", "p <- 1\n");
        place_in_workspace_scripts(&mut db, vec![file, main, a, config]);
        let edits = full_argument_name_edits(&db, file, whole(source));
        assert_eq!((allowance, edits.len()), (allowance, expected));
    }
}

/// In `run()`, `source()` replaces the local `h()` with one that takes `w`
/// instead of `width`. So `h(w = 2)` returns 2 but `h(width = 2)` returns 0.
/// Oak skips the reload and warns about an exact match. This is a known gap.
///
/// Oak withholds the edit in both `main.R` and `connected.R`, even though
/// `connected.R` defines its own `h()` after sourcing `main.R`.
#[test]
fn test_withholds_an_edit_that_a_skipped_reload_may_affect() {
    let main = "h <- function(w = 0, ...) w
run <- function() {
  h <- function(width = 0, ...) width
  source('main.R', local = TRUE)
  h(w = 2)
}
";
    let code = "h <- function(width) width\nh(w = 1)\n";
    let sources = [
        ("main.R", main.to_string(), 0),
        ("connected.R", format!("source('main.R')\n{code}"), 0),
        ("other.R", code.to_string(), 1),
    ];
    let mut db = OakDatabase::new();
    let files = sources
        .iter()
        .map(|(name, source, _)| upsert(&mut db, name, source))
        .collect();
    place_in_workspace_scripts(&mut db, files);
    for (name, source, expected) in &sources {
        let file = upsert(&mut db, name, source);
        let edits = full_argument_name_edits(&db, file, whole(source));
        let counts = (warnings(&db, file).len(), edits.len());
        assert_eq!((name, counts), (name, (1, *expected)));
    }
}
