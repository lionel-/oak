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
        let refs = ranges(&find_references(&db, file, name, true));
        let edits = rename(&db, file, name, "zq").map(|edits| edit_ranges(&edits));
        let starts =
            |found: Vec<TextRange>| -> Vec<_> { found.iter().map(|range| range.start()).collect() };
        assert_eq!((code, starts(refs)), (code, names.clone()));
        let edits = edits.map(starts).map_err(|err| err.to_string());
        assert_eq!((code, edits), (code, Ok(names.clone())));
    }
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
    // The nested getter does run: `quote()` captures its `x`, which is not a
    // use, and `source()` reads it.
    for nested in ["names(quote(x))", "quote(x)[1]", "x |> quote() |> names()"] {
        assert_linked(&format!("{{x}} <- 1; {nested} <- 2; {{x}}"));
    }
    for nested in ["names(source({x}))", "{x} |> source() |> names()"] {
        assert_linked(&format!("{{x}} <- 1; {nested} <- 2; {{x}}"));
    }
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
