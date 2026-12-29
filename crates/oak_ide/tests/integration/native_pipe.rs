//! IDE answers in `x |> f()`, which R parses as `f(x)`.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;

use crate::support::add_library_package;
use crate::support::edit_ranges;
use crate::support::offset;
use crate::support::place_in_workspace_scripts;
use crate::support::ranges;
use crate::support::upsert;

/// Each name marked with braces, in source order.
fn marked(code: &str) -> (String, Vec<TextSize>) {
    let mut source = String::new();
    let mut names = Vec::new();
    for char in code.chars() {
        match char {
            '{' => names.push(offset(source.len() as u32)),
            '}' => {},
            char => source.push(char),
        }
    }
    (source, names)
}

/// References and rename from each marked name of `code` give exactly the
/// marked names.
fn assert_linked(code: &str) {
    let (source, names) = marked(code);
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    for &name in &names {
        let refs = starts(ranges(&find_references(&db, file, name, true)));
        assert_eq!((code, refs), (code, names.clone()));
    }
    assert_renamed_together(code);
}

/// Rename from each marked name of `code` edits exactly the marked names.
/// References can give fewer names, because they don't go from one binding to
/// another through a shared use.
fn assert_renamed_together(code: &str) {
    let (source, names) = marked(code);
    let mut db = OakDatabase::new();
    let file = upsert(&mut db, "test.R", &source);
    for &name in &names {
        let edits = rename(&db, file, name, "zq")
            .map(|edits| starts(edit_ranges(&edits)))
            .map_err(|err| err.to_string());
        assert_eq!((code, edits), (code, Ok(names.clone())));
    }
}

fn starts(found: Vec<TextRange>) -> Vec<TextSize> {
    found.iter().map(|range| range.start()).collect()
}

/// `quote(x) <- 2` calls only the function `quote<-`, with the value of `x`,
/// and assigns its result to `x`.
#[test]
fn test_replacement_through_a_captured_argument_links_its_root() {
    for head in ["quote", "source"] {
        let setter = format!("`{head}<-` <- function(x, value) value; ");
        for target in [format!("{head}({{x}})"), format!("{{x}} |> {head}()")] {
            assert_linked(&format!("{setter}{{x}} <- 1; {target} <- 2; {{x}}"));
        }
    }
    // R reads `x` before it calls the nested getter, so even `quote()`, which
    // captures its argument, needs `x` to exist.
    for nested in [
        "names(quote({x}))",
        "quote({x})[1]",
        "{x} |> quote() |> names()",
        "take(quote({x}))",
        "{x} |> quote() |> take()",
        "names(source({x}))",
        "{x} |> source() |> names()",
        "take(identity({x}))",
        "{x} |> identity() |> take()",
        // Oak records the use of `x` in the child scope of `local()`.
        "local({x})[1]",
        "{x} |> local() |> names()",
        // Oak records the use of `x` when it visits the hole.
        "names(bquote(.({x})))",
        ".({x}) |> bquote() |> names()",
    ] {
        assert_linked(&format!("{{x}} <- 1; {nested} <- 2; {{x}}"));
        assert_linked(&format!("f <- function({{x}}) {{x}} + ({nested} <- 2)"));
    }
    assert_linked("{x} <- 1; names(quote({x})) <- {x}; {x}");
    // Inside the capture, Oak records only the root as a use.
    assert_linked("{x} <- 1; names(quote(y, x)) <- 2; quote(x); x |> quote(); {x}");
    assert_linked("{x} <- 1; names(quote(c({x}, x))) <- 2; {x}");
}

/// Oak records the replacement after the target's other writes, so the
/// final `x` links to the original binding through the replacement, not
/// to the assignment in another argument.
#[test]
fn test_read_after_a_captured_root_follows_the_replacement() {
    for [linked, inner] in [
        [
            "{x} <- 1; take(quote({x}), (x <- 2)) <- 3; {x}",
            "x <- 1; take(quote(x), ({x} <- 2)) <- 3; x",
        ],
        [
            "{x} <- 1; {x} |> quote() |> take((x <- 2)) <- 3; {x}",
            "x <- 1; x |> quote() |> take(({x} <- 2)) <- 3; x",
        ],
        [
            "x <- 0; f <- function({x}) (take(quote({x}), (x <- 2)) <- 3) + {x}; x",
            "x <- 0; f <- function(x) (take(quote(x), ({x} <- 2)) <- 3) + x; x",
        ],
        [
            "x <- 0; f <- function({x}) ({x} |> quote() |> take((x <- 2)) <- 3) + {x}; x",
            "x <- 0; f <- function(x) (x |> quote() |> take(({x} <- 2)) <- 3) + x; x",
        ],
        [
            "{x} <- 1; quote({x})[(x <- 2)] <- 3; {x}",
            "x <- 1; quote(x)[({x} <- 2)] <- 3; x",
        ],
        // The same links when the getter evaluates its argument.
        [
            "{x} <- 1; take(identity({x}), (x <- 2)) <- 3; {x}",
            "x <- 1; take(identity(x), ({x} <- 2)) <- 3; x",
        ],
    ] {
        assert_linked(linked);
        assert_linked(inner);
    }
}

/// `<<-` skips the local `p`, so renaming it must leave the target alone.
#[test]
fn test_captured_super_root_is_not_the_local_variable() {
    for target in ["take(quote(p))", "p |> quote() |> take()"] {
        assert_linked(&format!(
            "p <- 1; f <- function({{p}}) ({target} <<- 3) + {{p}}"
        ));
    }
}

#[test]
#[ignore = "D6 owns the enclosing-scope lookup for `<<-` replacement forms"]
fn test_captured_super_root_links_the_outer_variable() {
    for target in ["take(quote({p}))", "{p} |> quote() |> take()"] {
        assert_linked(&format!(
            "{{p}} <- 1; f <- function() {target} <<- 3; {{p}}"
        ));
        assert_linked(&format!(
            "{{p}} <- 1; f <- function(p) ({target} <<- 3) + p; {{p}}"
        ));
    }
}

/// R reads `x` in the current frame before calling `local()`. Oak puts
/// its position in the child scope, where `quote()` captures it.
#[test]
#[ignore = "a root captured in a child scope has no use"]
fn test_root_captured_in_a_child_scope_links_its_variable() {
    for target in [
        "take(local(quote({x})))",
        "{x} |> quote() |> local() |> take()",
    ] {
        assert_linked(&format!("{{x}} <- 1; {target} <- 2; {{x}}"));
    }
}

/// A replacement needs an existing binding. An unbound `p` has no binding
/// to rename, and the string literal `'p'` isn't a reference to `p`.
#[test]
fn test_captured_root_without_a_binding() {
    let missing = "Can't rename: symbol has no binding in the workspace.";
    let no_name = "Can't rename identifier at cursor.";
    for (code, message) in [
        ("print({p})", missing),
        ("take(quote({p})) <- 1", missing),
        ("{p} |> quote() |> take() <- 1", missing),
        ("take(quote({'p'})) <- 1", no_name),
        ("{'p'} |> quote() |> take() <- 1", no_name),
    ] {
        let (source, names) = marked(code);
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        let error = rename(&db, file, names[0], "zq").unwrap_err();
        assert_eq!((code, error.to_string().as_str()), (code, message));
    }
    // The string is not a reference to the variable.
    for target in ["take(quote('p'))", "'p' |> quote() |> take()"] {
        assert_linked(&format!("{{p}} <- 1; {target} <- 2; {{p}}"));
    }
}

/// `lapply(x, "f") <- 1` calls only `lapply<-`, which can use the string for
/// anything. A call to `lapply()` itself looks up `f`.
#[test]
fn test_only_a_getter_that_runs_looks_up_its_function_argument() {
    let functions = "`lapply<-` <- function(x, FUN, value) FUN; x <- list(1); ";
    for target in ["lapply(x, FUN = 'f')", "'f' |> lapply(x, FUN = _)"] {
        assert_linked(&format!(
            "{functions}{{f}} <- function(v) v; {target} <- 1; {{f}}(1)"
        ));
    }
    for code in [
        "lapply(x, FUN = {'f'})",
        "{'f'} |> lapply(x, FUN = _)",
        "names(lapply(x, FUN = {'f'})) <- 1",
        "{'f'} |> lapply(x, FUN = _) |> names() <- 1",
        // The setter receives the value of `f`.
        "lapply(x, FUN = {f}) <- 1",
        "{f} |> lapply(x, FUN = _) <- 1",
    ] {
        assert_linked(&format!("{functions}{{f}} <- function(v) v; {code}"));
    }
}

/// In `names(h(x)) <- v`, R calls `h()`, then `` `names<-`() `` and
/// finally `` `h<-`() ``. Renaming `h` alone leaves the call without its
/// setter, so rename must refuse.
#[test]
#[ignore = "rename doesn't link a nested getter to its replacement function"]
fn test_rename_refuses_a_getter_with_a_replacement_function() {
    let mut refused = Vec::new();
    for target in ["x |> {h}() |> names()", "names({h}(x))"] {
        let (source, names) = marked(&format!(
            "`h<-` <- function(x, value) x; {{h}} <- function(x) x; x <- 1; {target} <- 'test'"
        ));
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", &source);
        for name in names {
            refused.push(rename(&db, file, name, "zq").is_err());
        }
    }
    assert_eq!(refused, [true; 4]);
}

/// The index visits `h`, `a`, the second function and then the input. The editor
/// still finds each name at its position and lists sites in source order.
#[test]
fn test_sites_are_in_source_order_when_the_input_runs_last() {
    assert_linked("{a} <- 1; (\\(x) {a} + x) |> h({a}, \\(x) {a}, later = _); {a}");
    assert_linked("(\\({x}) a + {x}) |> h(a, \\(x) x, later = _)");
    assert_linked("(\\(x) x) |> h(a, \\({x}) a + {x}, later = _)");
    assert_linked("({a} <- 1) |> h(b, later = _); {a}");
}

/// The `_` of a pipe stands for its input. A variable can have the same name
/// when it is written with backticks.
#[test]
fn test_placeholder_is_not_a_reference_to_a_backticked_underscore() {
    for code in [
        "f <- function() (`_` <- 42) + (1 |> quote(expr = _) |> substitute())",
        "f <- function() (`_` <- 42) + substitute(1 |> quote(expr = _))",
        "f <- function() (`_` <- 42) + (1 |> list(value = _))",
    ] {
        let at = offset(code.find("`_`").unwrap() as u32);
        let mut db = OakDatabase::new();
        let file = upsert(&mut db, "test.R", code);
        let refs = ranges(&find_references(&db, file, at, true));
        assert_eq!((code, refs.len()), (code, 1));
        let edits = edit_ranges(&rename(&db, file, at, "zq").unwrap());
        assert_eq!((code, edits), (code, refs));

        let placeholder = offset(code.find("= _").unwrap() as u32 + 2);
        let refs = find_references(&db, file, placeholder, true);
        assert_eq!((code, refs.len()), (code, 0));
        assert!(rename(&db, file, placeholder, "zq").is_err());
    }
    assert_linked("f <- function() ({`_`} <- 42) + substitute(g({`_`}))");
}

/// Even when Oak can't place the pipe input, the bare `_` isn't a reference
/// to the variable named `_`. Renaming the variable must leave the placeholder
/// alone. There is nothing to rename at the placeholder itself.
#[test]
fn test_placeholder_of_an_extraction_is_not_a_variable() {
    let stages = [
        "_[{`_`}]",
        "_[[{`_`}]]",
        "_$a[{`_`}]",
        "_@a[{`_`}]",
        "`[`(_, {`_`})",
        "`[[`(_, {`_`})",
        "`$`(_, {`_`})",
        "`@`(_, {`_`})",
        "_$a",
        "_@a",
        "_[1]",
        "_[[1]]",
        "`[`(_, 1)",
        // R rejects this stage.
        "g(_, {`_`})",
    ];
    for stage in stages {
        for code in [
            format!("f <- function({{`_`}}) c(7, 9) |> {stage}"),
            format!("f <- function({{`_`}}) (y <- c(7, 9) |> {stage}) + {{`_`}}"),
            format!("f <- function({{`_`}}, x) (x |> {stage} <- 3)"),
            format!("f <- function(x) ({{`_`}} <- 2) + (x |> {stage})"),
        ] {
            assert_linked(&code);

            let (source, _) = marked(&code);
            let mut db = OakDatabase::new();
            let file = upsert(&mut db, "test.R", &source);
            let start = source.find("|> ").unwrap();
            let bare = source[start..].find('_').unwrap() + start;
            let bare = offset(bare as u32);
            assert_eq!(
                (&code, find_references(&db, file, bare, true)),
                (&code, vec![])
            );
            assert_eq!(
                (&code, prepare_rename(&db, file, bare).unwrap()),
                (&code, None)
            );
            assert!(rename(&db, file, bare, "zq").is_err());
        }
    }

    // A bare `_` names no function, even where `lapply()` can look one up.
    assert_linked("{`_`} <- function(x) x; lapply(1, {`_`}); lapply(1, _); _()");
    // R rejects this target. The index records no definition at the bare `_`.
    assert_linked("{`_`} <- 1; _[1] <- 7; {`_`}");
}

/// With `splice = TRUE`, the write in `..()` runs before `.(p)`. With `FALSE`,
/// `bquote()` captures it. An unknown flag links the read to both bindings.
#[test]
fn test_possible_splice_links_both_bindings() {
    for (splice, first, read, write) in [
        ("TRUE", "p", "{p}", "{p}"),
        ("FALSE", "{p}", "{p}", "p"),
        ("k", "{p}", "{p}", "{p}"),
    ] {
        for body in [
            format!("list(.({read}), tail = ..({write} <- 'b.R'))"),
            format!("..({write} <- 'b.R') |> list(.({read}), tail = _)"),
        ] {
            assert_renamed_together(&format!(
                "{first} <- 'a.R'; bquote({body}, splice = {splice})"
            ));
        }
    }

    // With `FALSE`, the hole reads the preceding write in call order,
    // even when the pipe puts the read first in the source.
    for body in [
        "list(.({p} <- 'b.R'), tail = ..(.({p})))",
        "..(.({p})) |> list(.({p} <- 'b.R'), tail = _)",
    ] {
        assert_renamed_together(&format!("p <- 'a.R'; bquote({body}, splice = FALSE)"));
        assert_renamed_together(&format!("p <- 'a.R'; bquote({body}, splice = k)"));
    }
}

/// With `TRUE`, R evaluates the operand of `..()` before the preceding
/// hole, so the first `p` in the list reads the second binding. With
/// `FALSE`, it evaluates only the nested hole, after the preceding one,
/// so `p` reads the first binding. Oak visits the splice in the `FALSE`
/// order.
#[test]
#[ignore = "known gap: a splice that contains a hole runs in two orders, and the index records one"]
fn test_possible_splice_with_a_hole_links_both_orders() {
    for code in [
        "{p} <- 'a.R'; bquote(list(.({p}), ..(if (TRUE) ({p} <- 'b.R') else .(1))), splice = k)",
        ". <- function(x) x; {p} <- 'a.R'; bquote(list(.({p}), ..(.({p} <- 'b.R'))), splice = k)",
    ] {
        assert_renamed_together(code);
    }
}

/// The assignment modifies the first operand that R supplies.
#[test]
fn test_replacement_through_placed_stages_links_the_modified_variable() {
    for code in [
        "{x} <- 1; {x} |> h(width = 5) |> names() <- 'a'; {x}",
        "{x} <- 1; {x} |> h(width = _, 5) |> names() <- 'a'; {x}",
        "x <- 1; {z} <- 2; x |> h(width = 5) |> take({z}, i = _) <- 3; {z}",
        "{x} <- 1; z <- 2; z |> take({x} |> h(width = 5), i = _) <- 3; {x}",
    ] {
        assert_linked(code);
    }
}

/// Run the code at file scope, inside a function, or at file scope with
/// another file sourcing `main.R`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Context {
    File,
    Function,
    Sourced,
}

fn setup(code: &str, context: Context) -> (OakDatabase, File, usize) {
    let mut db = OakDatabase::new();
    let before = match context {
        Context::Function => "f <- function() { ",
        Context::File | Context::Sourced => "",
    };
    let after = match context {
        Context::Function => " }\n",
        Context::File | Context::Sourced => "\n",
    };
    let main = upsert(&mut db, "main.R", &format!("{before}{code}{after}"));
    let mut files = vec![main];
    for name in ["a.R", "b.R"] {
        files.push(upsert(&mut db, name, "v <- 1\n"));
    }
    if matches!(context, Context::Sourced) {
        files.push(upsert(&mut db, "loader.R", "source(\"main.R\")\n"));
    }
    place_in_workspace_scripts(&mut db, files);
    for (name, export) in [("pkg", "exported"), ("shade", "quote")] {
        let contents = format!("{export} <- function(x) x\n");
        add_library_package(&mut db, name, &format!("export({export})"), &[(
            "x.R", &contents,
        )]);
    }
    (db, main, before.len())
}

const CONTEXTS: [Context; 3] = [Context::File, Context::Function, Context::Sourced];

/// R reads the root before the target attaches a package.
#[test]
fn test_captured_root_sees_the_packages_attached_before_the_target() {
    for (code, found) in [
        ("library(pkg); names(quote({exported})) <- 1", true),
        ("library(pkg); {exported} |> quote() |> names() <- 1", true),
        ("quote({exported})[library(pkg)] <- 1", false),
        ("names(quote({exported}), library(pkg)) <- 1", false),
        ("{exported} |> quote() |> names(library(pkg)) <- 1", false),
    ] {
        let (source, names) = marked(code);
        for context in [Context::File, Context::Sourced] {
            let (db, file, before) = setup(&source, context);
            let at = names[0] + offset(before as u32);
            let targets = goto_definition(&db, file, at);
            assert_eq!((code, context, !targets.is_empty()), (code, context, found));
        }
    }
}

/// R evaluates `library(pkg) |> f(use, later = _)` as
/// `f(use, later = library(pkg))`, so the use comes before the attach although
/// its text comes after.
///
/// The scan visits the arguments of `list()` in call order. Base `quote()`
/// captures the assignment, while `shade::quote()` evaluates it.
///
/// Known gap: typed lookup uses source offsets for attach visibility.
/// When `_` puts the input after the other argument, it finds the wrong
/// `quote()` in both rows.
#[test]
fn test_attach_in_the_same_expression_as_a_captured_write() {
    // Whether R attaches `shade` before it looks up `quote()`, and whether
    // typed lookup finds the `quote()` from `shade`.
    for (call, masked, found) in [
        (
            "list(quote(p <- \"b.R\"), later = library(shade))",
            false,
            false,
        ),
        (
            "list(library(shade), value = quote(p <- \"b.R\"))",
            true,
            true,
        ),
        ("library(shade) |> list(quote(p <- \"b.R\"))", true, true),
        ("quote(p <- \"b.R\") |> list(library(shade))", false, false),
        // Known gap
        (
            "library(shade) |> list(quote(p <- \"b.R\"), later = _)",
            false,
            true,
        ),
        (
            "quote(p <- \"b.R\") |> list(library(shade), value = _)",
            true,
            false,
        ),
    ] {
        for context in CONTEXTS {
            let code = format!("p <- \"a.R\"; {call}; source(p)");
            let (db, main, start) = setup(&code, context);
            let message = (call, context);
            let at =
                |text: &str| -> TextSize { offset((start + code.rfind(text).unwrap()) as u32) };

            let sources: Vec<_> = main
                .source_sites(&db)
                .iter()
                .map(|site| site.path())
                .collect();
            let exact: &[&str] = if masked { &[] } else { &["a.R"] };
            assert_eq!((message, sources.as_slice()), (message, exact));

            // The later read and the binding it reads are renamed together.
            // The other `p` is a separate binding or not a binding at all.
            let write = at("p <- \"b.R\"");
            let first = at("p <- \"a.R\"");
            let read = at("p)");
            let binding = if masked { write } else { first };
            let linked = [binding, read];
            let refs = ranges(&find_references(&db, main, read, true));
            let edits = edit_ranges(&rename(&db, main, read, "q").unwrap());
            for found in [refs, edits] {
                let starts: Vec<_> = found.iter().map(|range| range.start()).collect();
                assert_eq!((message, starts.as_slice()), (message, &linked[..]));
            }
            assert_eq!(
                (message, rename(&db, main, write, "q").is_ok()),
                (message, masked)
            );

            // No edit for the head itself: neither package is in the workspace.
            let head = at("quote(p");
            let targets = goto_definition(&db, main, head);
            assert_eq!((message, targets.len()), (message, usize::from(found)));
            assert!(rename(&db, main, head, "q").is_err());
        }
    }
}

/// In these examples, go-to-definition finds `exported` when the text of
/// `library(pkg)` precedes the use, even when the call order is reversed.
#[test]
fn test_attach_in_the_same_expression_as_a_use() {
    // Whether R finds the export, and whether Oak does.
    for (code, bound, found) in [
        ("list(exported, later = library(pkg))", false, false),
        ("list(library(pkg), value = exported)", true, true),
        ("library(pkg) |> list(exported)", true, true),
        ("exported |> list(library(pkg))", false, false),
        ("exported(library(pkg))", false, false),
        ("library(pkg) |> list(); exported", true, true),
        // Known gap: R looks up the head and the first argument before the
        // attach, and the piped `exported` after it.
        ("library(pkg) |> exported()", false, true),
        ("library(pkg) |> list(exported, later = _)", false, true),
        ("exported |> list(library(pkg), value = _)", true, false),
    ] {
        for context in CONTEXTS {
            let (db, main, start) = setup(code, context);
            let at = offset((start + code.find("exported").unwrap()) as u32);
            let targets = goto_definition(&db, main, at);
            let message = (code, context, bound);
            assert_eq!((message, targets.len()), (message, usize::from(found)));
            assert!(rename(&db, main, at, "q").is_err());
        }
    }
}
