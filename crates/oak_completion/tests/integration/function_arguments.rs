//! Whether a function completes as `mean` or `mean($0)` inside a call, which
//! depends on the formal the argument matches.
//!
//! `check()` compares the insertion of a static item, the item found again
//! on resolve, and an item a host builds from the recognized context.
//! Host-only cases use `Fixture::host_function()` directly.

use oak_completion::Candidates;
use oak_completion::CompletionData;
use oak_completion::ContextKind;
use oak_completion::Dispatch;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_scan::DbScan;
use oak_scan::SuppliedFacts;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::InsertTextFormat;

use crate::support::Fixture;
use crate::support::LibraryPackage;
use crate::support::documenting_packages;
use crate::support::item;

/// Local functions available to the static completions in `insertion_at()`.
const DEFINITIONS: &str = "\
mean <- function(x, ...) x
fetch <- function() list(id = 1L)
";

/// What accepting an item does.
#[derive(Clone, Debug, PartialEq)]
struct Insertion {
    text: Option<String>,
    format: Option<InsertTextFormat>,
    /// The text of the item's edit.
    edit: Option<String>,
    command: Option<String>,
}

fn insertion(item: &CompletionItem) -> Insertion {
    Insertion {
        text: item.insert_text.clone(),
        format: item.insert_text_format,
        edit: item.text_edit.as_ref().map(|edit| match edit {
            CompletionTextEdit::Edit(edit) => edit.new_text.clone(),
            edit => panic!("unexpected edit {edit:?}"),
        }),
        command: item.command.as_ref().map(|command| command.command.clone()),
    }
}

fn hint() -> Option<String> {
    Some(String::from("editor.action.triggerParameterHints"))
}

/// `mean`, without parameter hints.
fn plain(name: &str) -> Insertion {
    Insertion {
        text: Some(name.to_string()),
        format: Some(InsertTextFormat::PLAIN_TEXT),
        edit: None,
        command: None,
    }
}

/// `mean($0)`, with parameter hints.
fn called(name: &str) -> Insertion {
    Insertion {
        text: Some(format!("{name}($0)")),
        format: Some(InsertTextFormat::SNIPPET),
        edit: None,
        command: hint(),
    }
}

/// An edit that replaces a written name.
fn replaced(text: &str, command: Option<String>) -> Insertion {
    Insertion {
        text: None,
        format: None,
        edit: Some(text.to_string()),
        command,
    }
}

/// `pkg` exports a function `mean`. `utils` is on the default search path
/// once installed. `base` needs no installed package.
fn fixture() -> Fixture {
    Fixture::with_library(&[
        LibraryPackage {
            name: "pkg",
            namespace: "export(mean)\n",
            sources: &[("pkg.R", "mean <- function(x, ...) x\n")],
            ..Default::default()
        },
        LibraryPackage {
            name: "utils",
            namespace: "export(help, str)\n",
            sources: &[(
                "utils.R",
                "help <- function(topic, package = NULL) NULL\nstr <- function(object, ...) NULL\n",
            )],
            ..Default::default()
        },
    ])
}

/// The insertion of `name` at the cursor of `code`, which every route to the
/// item must agree on.
fn insertion_at(name: &str, code: &str) -> Insertion {
    insertion_in(&mut fixture(), name, &format!("{DEFINITIONS}{code}"))
}

fn insertion_in(fixture: &mut Fixture, name: &str, code: &str) -> Insertion {
    let data = CompletionData::Function {
        name: name.to_string(),
    };
    let kind = Some(CompletionItemKind::FUNCTION);
    let offered = insertion(item(&fixture.complete("test.R", code), name));
    let found = insertion(&fixture.find_item("test.R", code, name, kind).unwrap().item);
    let host = insertion(&fixture.host_function("test.R", code, name, data));
    assert_eq!(offered, found, "{code}");
    assert_eq!(offered, host, "{code}");
    offered
}

#[track_caller]
fn check(rows: &[&str], name: &str, expected: Insertion) {
    let mut failures = Vec::new();
    for code in rows {
        let actual = insertion_at(name, code);
        if actual != expected {
            failures.push(format!("{code}: {actual:?}"));
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn test_formal_read_by_match_fun_takes_a_name() {
    check(
        &[
            "lapply(xs, me<|>)",
            "lapply(xs, FUN = me<|>)",
            "lapply(xs, FU = me<|>)",
            "lapply(FUN = me<|>, xs)",
            "lapply(xs, (me<|>))",
            "base::lapply(xs, me<|>)",
            "f <- base::lapply; f(xs, me<|>)",
            "Map(me<|>, xs)",
            "lapply(xs, FUN = <|>)",
            // The `)` can be missing while typing
            "lapply(xs, me<|>",
            "lapply(xs, FUN = `me<|>)",
            "lapply(xs, FUN = `me<|>`)",
        ],
        "mean",
        plain("mean"),
    );
}

#[test]
fn test_other_formals_take_a_call() {
    check(
        &[
            "lapply(me<|>)",
            "lapply(X = me<|>, FUN = f)",
            // The name reserves `FUN`, wherever it is written
            "lapply(FUN = f, me<|>)",
            "lapply(me<|>, FUN = f)",
            // Goes to `...`
            "lapply(xs, me<|>, FUN = f)",
            "lapply(xs, f, me<|>)",
            // `kronecker()` looks up only a string
            "kronecker(x, y, me<|>)",
            "lapply(xs, FUN = g(me<|>))",
            "lapply(xs, FUN = function(x) me<|>)",
            "lapply(xs, FUN = { me<|> })",
            "lapply(xs, FUN = !me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

#[test]
fn test_bare_name_formals_take_a_name() {
    check(
        &[
            "args(me<|>)",
            "args(name = me<|>)",
            "debug(me<|>)",
            "debug((me<|>))",
            "debug(pkg::me<|>)",
            "debug((pkg::me<|>))",
            "debug(pkg::<|>)",
            "debug(`me<|>)",
            "debug(pkg::`me<|>)",
            "debug(fun = <|>)",
            "base::debug(me<|>)",
            "debugonce(me<|>)",
            "formals(me<|>)",
            "trace(me<|>)",
            "trace(f, me<|>)",
            "trace(f, tracer = me<|>)",
            "trace(f, , me<|>)",
            "trace(f, exit = me<|>)",
            "help(me<|>)",
            "help(topic = me<|>)",
            "utils::help(me<|>)",
        ],
        "mean",
        plain("mean"),
    );
    check(
        &["debug(fet<|>)", "debug((fet<|>))"],
        "fetch",
        plain("fetch"),
    );
}

#[test]
fn test_other_formals_of_the_same_functions_take_a_call() {
    check(
        &[
            "debug(g(me<|>))",
            "debug(f, me<|>)",
            "debug(text = me<|>)",
            "debug(text = pkg::me<|>)",
            "formals(envir = me<|>)",
            "help(package = me<|>)",
            "help(x, me<|>)",
            "trace(f, at = me<|>)",
            "trace(f, where = me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

/// A matching name alone doesn't establish a preference. The call head
/// must resolve to a single function with a declaration.
#[test]
fn test_shadowed_and_ambiguous_callees_take_a_call() {
    check(
        &[
            "debug <- function(fun) fun; debug(me<|>)",
            "lapply <- function(X, FUN, ...) X; lapply(xs, me<|>)",
            "pkg::lapply(xs, me<|>)",
            "unknown(me<|>)",
            "if (flag) lapply <- function(X, FUN) X\nlapply(xs, me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

/// R rejects these arguments. The formal Oak recovers for signature help
/// doesn't determine how to insert a function.
#[test]
fn test_recovered_arguments_take_a_call() {
    check(
        &[
            "lapply(xs, FUN = f, FUN = me<|>)",
            "debug(fun = f, fun = me<|>)",
            "debug(unknown = me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

/// A named argument in `...` can change which formal a positional argument
/// matches, even when `...` comes last. With forwarded `...`, completion
/// trusts only exact name matches.
#[test]
fn test_spliced_dots_leave_only_exact_names_certain() {
    check(
        &[
            "h <- function(...) lapply(..., me<|>)",
            "h <- function(...) lapply(me<|>, ...)",
            "h <- function(...) lapply(xs, me<|>, ...)",
            "h <- function(...) lapply(xs, `...`, me<|>)",
            // R ignores the name on `...`
            "h <- function(...) lapply(X = ..., me<|>)",
            // The dots can hold `FUN = `, which leaves the partial name to `...`
            "h <- function(...) lapply(..., FU = me<|>)",
            "h <- function(...) debug(me<|>, ...)",
        ],
        "mean",
        called("mean"),
    );
    check(
        &[
            "h <- function(...) lapply(..., FUN = me<|>)",
            "h <- function(...) lapply(FUN = me<|>, ...)",
            "h <- function(...) lapply(..., FUN = <|>)",
            // The ignored name doesn't make `FUN` a repeated argument
            "h <- function(...) lapply(xs, FUN = ..., FUN = me<|>)",
            "h <- function(...) lapply(xs, FUN = me<|>, FUN = ...)",
            "h <- function(...) debug(fun = ..., fun = me<|>)",
            "h <- function(...) debug(fun = me<|>, fun = ...)",
            "h <- function(...) xs |> lapply(FUN = ..., FUN = me<|>)",
            "h <- function(...) xs |> lapply(FUN = me<|>, FUN = ...)",
        ],
        "mean",
        plain("mean"),
    );
    check(
        &[
            "h <- function(...) lapply(FUN = ..., FUN = f, FUN = me<|>)",
            "h <- function(...) lapply(xs, FUN = ..., me<|>)",
            "h <- function(...) debug(fun = ..., unknown = me<|>)",
            "h <- function(...) xs |> lapply(FUN = ..., me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

/// R parses `x |> f(y)` as `f(x, y)`, so each piped call must complete like the
/// ordinary call beside it.
#[test]
fn test_native_pipes_complete_like_ordinary_calls() {
    let name = [
        ("xs |> lapply(me<|>)", "lapply(xs, me<|>)"),
        ("xs |> lapply(FUN = me<|>)", "lapply(xs, FUN = me<|>)"),
        ("xs |> lapply(FU = me<|>)", "lapply(xs, FU = me<|>)"),
        ("xs |> lapply(me<|>, X = _)", "lapply(me<|>, X = xs)"),
        ("xs |> g() |> lapply(me<|>)", "lapply(g(xs), me<|>)"),
        ("xs |> base::lapply(me<|>)", "base::lapply(xs, me<|>)"),
        (
            "f <- base::lapply; xs |> f(me<|>)",
            "f <- base::lapply; f(xs, me<|>)",
        ),
        ("x |> debug(fun = me<|>)", "debug(x, fun = me<|>)"),
        ("xs |> lapply(me<|>", "lapply(xs, me<|>"),
        // Only an exact name is certain beside a splice
        (
            "h <- function(...) xs |> lapply(..., FUN = me<|>)",
            "h <- function(...) lapply(xs, ..., FUN = me<|>)",
        ),
        (
            "h <- function(...) ... |> lapply(FUN = me<|>)",
            "h <- function(...) lapply(..., FUN = me<|>)",
        ),
        (
            "h <- function(...) ... |> lapply(xs, FUN = _, FUN = me<|>)",
            "h <- function(...) lapply(xs, FUN = ..., FUN = me<|>)",
        ),
    ];
    let call = [
        ("f |> lapply(me<|>, FUN = _)", "lapply(me<|>, FUN = f)"),
        ("xs |> lapply(f, me<|>)", "lapply(xs, f, me<|>)"),
        ("xs |> lapply(, me<|>)", "lapply(xs, , me<|>)"),
        ("xs |> lapply(*, me<|>)", "lapply(xs, *, me<|>)"),
        ("x |> debug(me<|>)", "debug(x, me<|>)"),
        (
            "xs |> lapply(FUN = f, FUN = me<|>)",
            "lapply(xs, FUN = f, FUN = me<|>)",
        ),
        (
            "lapply <- function(X, FUN, ...) X; xs |> lapply(me<|>)",
            "lapply <- function(X, FUN, ...) X; lapply(xs, me<|>)",
        ),
        (
            "h <- function(...) xs |> lapply(..., me<|>)",
            "h <- function(...) lapply(xs, ..., me<|>)",
        ),
        (
            "h <- function(...) ... |> lapply(me<|>)",
            "h <- function(...) lapply(..., me<|>)",
        ),
        (
            "h <- function(...) ... |> lapply(me<|>, X = _)",
            "h <- function(...) lapply(me<|>, X = ...)",
        ),
        ("debug(x |> f(me<|>))", "debug(f(x, me<|>))"),
    ];
    for (rows, expected) in [
        (name.as_slice(), plain("mean")),
        (call.as_slice(), called("mean")),
    ] {
        let mut failures = Vec::new();
        for (piped, ordinary) in rows {
            let actual = (insertion_at("mean", piped), insertion_at("mean", ordinary));
            if actual != (expected.clone(), expected.clone()) {
                failures.push(format!("{piped}: {actual:?}"));
            }
        }
        assert_eq!(failures, Vec::<String>::new());
    }

    check(
        &["lapply(xs, me<|>())", "xs |> lapply(me<|>())"],
        "mean",
        replaced("mean(", hint()),
    );
    check(
        &[
            "str(x, fet<|>)",
            "x |> str(fet<|>)",
            "x |> str(fet<|>, object = _)",
        ],
        "fetch",
        called("fetch"),
    );
}

/// When Oak can't place the pipe input, completion inserts a call even if
/// the argument at the cursor names a formal exactly.
#[test]
fn test_unplaced_pipe_inputs_take_a_call() {
    check(
        &[
            "xs |> lapply(_, me<|>)",
            "xs |> lapply(FUN = me<|>, _)",
            "xs |> lapply(FUN = me<|>, X = _, b = _)",
            "xs |> lapply(FUN = me<|>, g(_))",
            "xs |> lapply(FUN = me<|>, X = (_))",
            "(|> lapply(xs, me<|>))",
            "(|> lapply(xs, FUN = me<|>))",
        ],
        "mean",
        called("mean"),
    );
}

/// When Oak can't identify magrittr's `%>%`, completion inserts a call
/// even if the argument names a formal exactly.
#[test]
fn test_magrittr_pipes_take_a_call() {
    check(
        &[
            "x %>% debug(me<|>)",
            "x %>% debug(fun = me<|>)",
            "xs %>% lapply(me<|>)",
            "xs %>% lapply(FUN = me<|>)",
        ],
        "mean",
        called("mean"),
    );
}

/// `pkg` exports a function `mean`. `dplyr` re-exports magrittr's operator.
fn piped_fixture() -> Fixture {
    piped_fixture_with(LibraryPackage {
        name: "other",
        ..Default::default()
    })
}

fn piped_fixture_with(package: LibraryPackage) -> Fixture {
    Fixture::with_library(&[
        package,
        LibraryPackage {
            name: "magrittr",
            namespace: "export(\"%>%\")\n",
            sources: &[("pipe.R", "`%>%` <- function(lhs, rhs) NULL\n")],
            ..Default::default()
        },
        LibraryPackage {
            name: "dplyr",
            namespace: "importFrom(magrittr, \"%>%\")\nexport(\"%>%\")\n",
            ..Default::default()
        },
        LibraryPackage {
            name: "pkg",
            namespace: "export(mean)\n",
            sources: &[("pkg.R", "mean <- function(x, ...) x\n")],
            ..Default::default()
        },
    ])
}

fn settled_piped_fixture() -> Fixture {
    let mut fixture = piped_fixture();
    for name in ["magrittr", "dplyr", "pkg"] {
        fixture.settle(name);
    }
    fixture
}

/// Each stage completes like the call that magrittr makes.
#[test]
fn test_resolved_magrittr_pipes_complete_like_the_calls_they_make() {
    let mut failures = Vec::new();
    for (piped, ordinary, expected) in [
        ("xs %>% lapply(me<|>)", "lapply(., me<|>)", plain("mean")),
        (
            "xs %>% lapply(me<|>, FUN = .)",
            "lapply(me<|>, FUN = .)",
            called("mean"),
        ),
        (
            "xs %>% lapply(FUN = me<|>)",
            "lapply(., FUN = me<|>)",
            plain("mean"),
        ),
        (
            "xs %>% lapply(X = me<|>)",
            "lapply(., X = me<|>)",
            called("mean"),
        ),
        ("xs %>% lapply(., me<|>)", "lapply(., me<|>)", plain("mean")),
        (
            "xs %>% lapply(me<|>, .)",
            "lapply(me<|>, .)",
            called("mean"),
        ),
        (
            "xs %>% lapply(me<|>, !!!.)",
            "lapply(me<|>, !!!.)",
            called("mean"),
        ),
        (
            "xs %>% lapply(me<|>, (.))",
            "lapply(., me<|>, (.))",
            plain("mean"),
        ),
        (
            "xs %>% lapply(me<|>, FUN = f)",
            "lapply(., me<|>, FUN = f)",
            called("mean"),
        ),
        (
            "xs %>% lapply(me<|>, X = 1)",
            "lapply(., me<|>, X = 1)",
            called("mean"),
        ),
        (
            "xs %>% lapply(, me<|>)",
            "lapply(., , me<|>)",
            called("mean"),
        ),
        (
            "xs %>% lapply(me<|>, )",
            "lapply(., me<|>, )",
            plain("mean"),
        ),
        ("x %>% debug(me<|>)", "debug(., me<|>)", called("mean")),
        ("x %>% debug(me<|>, .)", "debug(me<|>, .)", plain("mean")),
        (
            "x %>% debug(fun = me<|>)",
            "debug(., fun = me<|>)",
            plain("mean"),
        ),
        // Only the call on the right of the operator gets the dot.
        ("xs %>% { lapply(me<|>) }", "lapply(me<|>)", called("mean")),
        (
            "xs %>% { lapply(., me<|>) }",
            "lapply(., me<|>)",
            plain("mean"),
        ),
        ("xs %>% lapply(debug(me<|>))", "debug(me<|>)", plain("mean")),
        ("xs %>% lapply(k(me<|>))", "k(me<|>)", called("mean")),
        // Every stage.
        (
            "xs %>% lapply(me<|>) %>% k(1)",
            "lapply(., me<|>)",
            plain("mean"),
        ),
        (
            "xs %>% k(1) %>% lapply(me<|>)",
            "lapply(., me<|>)",
            plain("mean"),
        ),
        (
            "xs %>% debug(me<|>) %>% k(1)",
            "debug(., me<|>)",
            called("mean"),
        ),
        // Only an exact name is certain after `...`.
        (
            "xs %>% lapply(..., me<|>)",
            "lapply(., ..., me<|>)",
            called("mean"),
        ),
        (
            "xs %>% lapply(..., FUN = me<|>)",
            "lapply(., ..., FUN = me<|>)",
            plain("mean"),
        ),
        // Qualified heads and qualified candidates.
        (
            "xs %>% base::lapply(me<|>)",
            "base::lapply(., me<|>)",
            plain("mean"),
        ),
        (
            "xs %>% lapply(pkg::me<|>)",
            "lapply(., pkg::me<|>)",
            plain("mean"),
        ),
        (
            "xs %>% lapply(pkg::me<|>, FUN = .)",
            "lapply(pkg::me<|>, FUN = .)",
            called("mean"),
        ),
        (
            "xs %>% lapply(me<|>())",
            "lapply(., me<|>())",
            replaced("mean(", hint()),
        ),
        // While typing.
        ("xs %>% lapply(me<|>", "lapply(., me<|>", plain("mean")),
        (
            "xs %>% lapply(me<|>) %>%",
            "lapply(., me<|>)",
            plain("mean"),
        ),
    ] {
        let insertion = |code| {
            let code = format!("library(magrittr)\n{DEFINITIONS}{code}");
            insertion_in(&mut settled_piped_fixture(), "mean", &code)
        };
        let actual = [insertion(piped), insertion(ordinary)];
        if actual != [expected.clone(), expected] {
            failures.push(format!("{piped}: {actual:?}"));
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The item replaces a `.` at the cursor, so that `.` isn't magrittr's
/// placeholder. `.` and `.f` take the same insertion of `.foo`.
#[test]
fn test_replaced_dot_is_not_a_placeholder() {
    for (template, completed, expected) in [
        ("xs %>% lapply({})", "lapply(., {})", plain(".foo")),
        (
            "xs %>% lapply(FUN = {})",
            "lapply(., FUN = {})",
            plain(".foo"),
        ),
        ("xs %>% lapply(X = {})", "lapply(., X = {})", called(".foo")),
        ("x %>% debug({})", "debug(., {})", called(".foo")),
        ("x %>% debug(fun = {})", "debug(., fun = {})", plain(".foo")),
        // Another `.` is still a placeholder.
        ("xs %>% lapply(., {})", "lapply(., {})", plain(".foo")),
        ("xs %>% lapply({}, .)", "lapply({}, .)", called(".foo")),
        (
            "xs %>% lapply({}, FUN = .)",
            "lapply({}, FUN = .)",
            called(".foo"),
        ),
        (
            "xs %>% lapply({}, X = .)",
            "lapply({}, X = .)",
            plain(".foo"),
        ),
        (
            "xs %>% lapply({}, !!!.)",
            "lapply({}, !!!.)",
            called(".foo"),
        ),
        ("x %>% debug({}, .)", "debug({}, .)", plain(".foo")),
    ] {
        for typed in [".<|>", ".f<|>"] {
            for code in [template, completed] {
                let code = code.replace("{}", typed);
                let code = format!("library(magrittr)\n.foo <- function(x) x\n{code}");
                assert_eq!(
                    (
                        &code,
                        insertion_in(&mut settled_piped_fixture(), ".foo", &code)
                    ),
                    (&code, expected.clone())
                );
            }
        }
    }
}

/// The input isn't a supplied argument, or Oak can't tell whether it is one.
#[test]
fn test_magrittr_calls_that_are_not_ordinary_stages_take_a_call() {
    let mut failures = Vec::new();
    for code in [
        ". %>% lapply(me<|>)",
        ". %>% k(1) %>% lapply(me<|>)",
        "x <- %>% lapply(me<|>)",
        "x <- %>% k(1) %>% lapply(me<|>)",
        "xs %T>% lapply(me<|>)",
        "xs %o% lapply(me<|>)",
        "`%>%` <- function(l, r) l\nxs %>% lapply(me<|>)",
        // These call `%>%<-`.
        "xs %>% lapply(me<|>) <- 5",
        "5 -> xs %>% lapply(me<|>)",
    ] {
        let code = format!("library(magrittr)\n{DEFINITIONS}{code}");
        let actual = insertion_in(&mut settled_piped_fixture(), "mean", &code);
        if actual != called("mean") {
            failures.push(format!("{code}: {actual:?}"));
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn test_arbitrary_object_takes_a_call() {
    check(
        &["str(fet<|>)", "utils::str(fet<|>)"],
        "fetch",
        called("fetch"),
    );
    // The written argument list is kept
    check(&["str(fet<|>())"], "fetch", replaced("fetch(", hint()));
    check(&["str(fet<|>(x))"], "fetch", replaced("fetch(", None));
}

#[test]
fn test_written_calls_and_existing_names_are_replaced() {
    check(
        &[
            "lapply(xs, me<|>())",
            "debug(me<|>())",
            "debug(pkg::me<|>())",
        ],
        "mean",
        replaced("mean(", hint()),
    );
    check(
        &["lapply(xs, me<|>(x))", "debug(me<|>(x))"],
        "mean",
        replaced("mean(", None),
    );
    check(
        &[
            "lapply(xs, pkg::<|>mean)",
            "debug(pkg::<|>mean)",
            "debug(g(pkg::<|>mean))",
            "lapply(xs, me<|>an)",
        ],
        "mean",
        replaced("mean", None),
    );
}

#[test]
fn test_help_operand_takes_a_name() {
    check(
        &["?me<|>", "method?me<|>", "?pkg::me<|>", "g(?me<|>)"],
        "mean",
        plain("mean"),
    );
}

/// A host can offer functions where Oak offers no static function items,
/// including at an empty argument and after `$`.
#[test]
fn test_empty_argument_of_a_host_item() {
    for (code, expected) in [
        ("lapply(xs, <|>)", plain("mean")),
        ("lapply(<|>, FUN = f)", called("mean")),
        ("lapply(<|>)", called("mean")),
        ("debug(<|>)", plain("mean")),
        ("debug((<|>))", plain("mean")),
        ("debug(foo$<|>)", plain("mean")),
        ("debug(foo$me<|>)", plain("mean")),
        ("lapply(xs, foo$me<|>)", plain("mean")),
        ("lapply(foo$me<|>, f)", called("mean")),
        ("debug(g(<|>))", called("mean")),
        ("trace(f, <|>)", plain("mean")),
        ("trace(f, g, h, <|>)", called("mean")),
    ] {
        let mut fixture = fixture();
        let data = CompletionData::Function {
            name: String::from("mean"),
        };
        let item = fixture.host_function("test.R", code, "mean", data);
        assert_eq!(insertion(&item), expected, "{code}");
    }
}

/// `ready` exports a function `mean`. `wrap` can export any name until its
/// facts list its exports, so it can mask `base::debug()`.
fn maskable_fixture() -> Fixture {
    Fixture::with_library(&[
        LibraryPackage {
            name: "ready",
            namespace: "export(mean)\n",
            sources: &[("ready.R", "mean <- function(x, ...) x\n")],
            ..Default::default()
        },
        LibraryPackage {
            name: "wrap",
            namespace: "exportPattern(\".\")\n",
            ..Default::default()
        },
    ])
}

/// Supplies the exports of `wrap`, which settles it.
fn supply_exports(fixture: &mut Fixture, exports: &[&str]) {
    let wrap = fixture.package("wrap");
    fixture.db.merge_package_facts(wrap, SuppliedFacts {
        export_names: Some(exports.iter().map(|name| name.to_string()).collect()),
        ..Default::default()
    });
}

/// The insertion of `mean` and whether the answer reports unsettled packages.
/// The combined request and the separate steps a host takes must agree, and no
/// library resolution is pending.
fn unsettled_insertion(fixture: &mut Fixture, code: &str) -> (Insertion, bool) {
    let answer = fixture.complete("test.R", code);
    let split = fixture.candidates("test.R", code);
    assert_eq!(answer.retry, split.retry, "{code}");
    assert!(!answer.retry.libraries_pending);

    let combined = insertion(item(&answer, "mean"));
    assert_eq!(combined, mean_candidate(&split), "{code}");
    (combined, answer.retry.packages_unsettled)
}

fn mean_candidate(candidates: &Candidates) -> Insertion {
    let found = candidates
        .candidates()
        .iter()
        .find(|candidate| candidate.item.label == "mean");
    insertion(&found.unwrap().item)
}

#[test]
fn test_unsettled_callee_package_can_change_the_insertion() {
    for code in [
        "library(wrap)\ndebug(ready::me<|>)",
        "library(wrap)\ndebug((ready::me<|>))",
    ] {
        for (exports, settled) in [(["debug"], called("mean")), (["other"], plain("mean"))] {
            let mut fixture = maskable_fixture();
            fixture.settle("ready");
            assert_eq!(
                unsettled_insertion(&mut fixture, code),
                (plain("mean"), true)
            );

            supply_exports(&mut fixture, &exports);
            assert_eq!(unsettled_insertion(&mut fixture, code), (settled, false));
        }
    }
}

/// The lookup of `f` stops at its assignment. The packages consulted to infer
/// the assigned value aren't reported, so nothing marks the answer incomplete
/// when `wrap` can still mask `debug()`.
#[test]
#[ignore = "known gap: an answer doesn't report packages consulted to infer an alias of the callee"]
fn test_unsettled_package_behind_a_callee_alias_can_change_the_insertion() {
    for code in [
        "library(wrap)\nf <- debug\nf(ready::me<|>)",
        "library(wrap)\ng <- debug\nf <- g\nf(ready::me<|>)",
    ] {
        let mut fixture = maskable_fixture();
        fixture.settle("ready");
        let pending = unsettled_insertion(&mut fixture, code);
        supply_exports(&mut fixture, &["debug"]);
        let settled = unsettled_insertion(&mut fixture, code);
        assert_eq!(
            (pending, settled),
            ((plain("mean"), true), (called("mean"), false)),
            "{code}"
        );
    }
}

#[test]
fn test_unsettled_package_that_cannot_change_a_callee_alias() {
    let mut fixture = maskable_fixture();
    fixture.settle("ready");
    for code in [
        "library(wrap)\nf <- base::debug\nf(ready::me<|>)",
        // `wrap` isn't attached
        "f <- debug\nf(ready::me<|>)",
    ] {
        assert_eq!(
            unsettled_insertion(&mut fixture, code),
            (plain("mean"), false),
            "{code}"
        );
    }
}

#[test]
fn test_unsettled_packages_that_recognition_does_not_consult() {
    // Only the namespace that lists `mean` is unsettled
    let mut fixture = maskable_fixture();
    supply_exports(&mut fixture, &["other"]);
    let code = "library(wrap)\ndebug(ready::me<|>)";
    assert_eq!(
        unsettled_insertion(&mut fixture, code),
        (plain("mean"), true)
    );

    // Only `wrap` is unsettled, and no callee decides how `mean` completes
    let mut fixture = maskable_fixture();
    fixture.settle("ready");
    for code in [
        "library(wrap)\nready::me<|>",
        "library(wrap)\ndebug(1 + ready::me<|>)",
        "library(wrap)\nready::mean(ready::me<|>)",
    ] {
        assert_eq!(
            unsettled_insertion(&mut fixture, code),
            (called("mean"), false),
            "{code}"
        );
    }
}

/// Oak offers no items after `$`, so only an answer that a host can add to
/// reports the unsettled callee.
#[test]
fn test_unsettled_callee_package_of_an_extraction() {
    let mut fixture = maskable_fixture();
    let code = "library(wrap)\ndebug(foo$me<|>)";
    let answer = fixture.complete("test.R", code);
    assert!(answer.documented_items().is_empty());
    assert!(!answer.retry.packages_unsettled);
    assert!(fixture.candidates("test.R", code).retry.packages_unsettled);
}

/// Building the items of a namespace doesn't look the callee up again.
#[test]
fn test_one_callee_lookup_for_a_namespace_argument() {
    for code in [
        "my_fun <- function(x) x; my_fun(ready::me<|>)",
        "my_fun <- function(x, y) x; 1 |> my_fun(ready::me<|>)",
        "my_fun <- function(x, y) x; 1 |> my_fun(ready::me<|>, y = _)",
    ] {
        let mut fixture = maskable_fixture();
        reset_lookup_counts();
        fixture.complete("test.R", code);
        assert_eq!((code, lookup_counts().step_evaluations), (code, 1));

        let mut fixture = maskable_fixture();
        reset_lookup_counts();
        fixture.candidates("test.R", code);
        assert_eq!((code, lookup_counts().step_evaluations), (code, 1));
    }
}

/// The packages behind `%>%` can still change the formal at the cursor, and
/// with it the insertion. The callee is qualified, so it consults none of them.
#[test]
fn test_unsettled_operator_package_can_change_the_insertion() {
    let mask = "`%>%` <- function(lhs, rhs) lhs\n";
    for (code, adjusted) in [
        (
            "library(dplyr)\nxs %>% base::lapply(pkg::me<|>)",
            plain("mean"),
        ),
        (
            "library(dplyr)\nxs %>% base::lapply((pkg::me<|>))",
            plain("mean"),
        ),
        (
            "library(dplyr)\nmean <- function(x) x\nxs %>% base::lapply(me<|>)",
            plain("mean"),
        ),
        (
            "library(dplyr)\nxs %>% base::lapply(FUN = pkg::me<|>)",
            plain("mean"),
        ),
    ] {
        for last in ["dplyr", "magrittr"] {
            let mut fixture = piped_fixture();
            fixture.settle("pkg");
            assert_eq!(
                (code, unsettled_insertion(&mut fixture, code)),
                (code, (called("mean"), true))
            );
            let first = ["dplyr", "magrittr"].into_iter().find(|name| *name != last);
            fixture.settle(first.unwrap());
            assert_eq!(
                (code, unsettled_insertion(&mut fixture, code)),
                (code, (called("mean"), true))
            );
            fixture.settle(last);
            assert_eq!(
                (code, unsettled_insertion(&mut fixture, code)),
                (code, (adjusted.clone(), false))
            );
        }

        // A failed job settles its package too.
        let mut fixture = piped_fixture();
        fixture.settle("pkg");
        fixture.settle("magrittr");
        let dplyr = fixture.package("dplyr");
        let revision = dplyr.description_revision(&fixture.db);
        fixture.db.record_package_facts_failure(dplyr, revision);
        assert_eq!(
            (code, unsettled_insertion(&mut fixture, code)),
            (code, (adjusted, false))
        );

        // The sources of `dplyr` show that it defines its own operator.
        let mut fixture = piped_fixture();
        for name in ["pkg", "magrittr"] {
            fixture.settle(name);
        }
        assert_eq!(
            (code, unsettled_insertion(&mut fixture, code)),
            (code, (called("mean"), true))
        );
        fixture.write("dplyr/pipe.R", mask);
        let sources = fixture.project_dir().join("dplyr");
        let dplyr = fixture.package("dplyr");
        fixture.db.set_package_sources(dplyr, &sources);
        fixture.settle("dplyr");
        assert_eq!(
            (code, unsettled_insertion(&mut fixture, code)),
            (code, (called("mean"), false))
        );
    }
}

/// While `wrap` can mask `c()`, Oak can't tell that the local `%>%` isn't a
/// function. The packages consulted to infer its value aren't reported, so
/// nothing marks the answer incomplete.
#[test]
#[ignore = "known gap: an answer doesn't report packages consulted to infer a local `%>%`"]
fn test_unsettled_package_behind_a_local_operator_can_change_the_insertion() {
    let mut fixture = fixture_with_wrap();
    let code = local_operator("c(1)");
    let pending = unsettled_insertion(&mut fixture, &code);
    supply_exports(&mut fixture, &["other"]);
    let settled = unsettled_insertion(&mut fixture, &code);
    assert_eq!(
        (pending, settled),
        ((called("mean"), true), (plain("mean"), false))
    );
}

#[test]
fn test_unsettled_package_that_cannot_change_a_local_operator() {
    let mut fixture = fixture_with_wrap();
    for value in ["1", "base::c(1)"] {
        let code = local_operator(value);
        assert_eq!(
            (value, unsettled_insertion(&mut fixture, &code)),
            (value, (plain("mean"), false))
        );
    }
}

fn local_operator(value: &str) -> String {
    format!("library(wrap)\nlibrary(magrittr)\n`%>%` <- {value}\nxs %>% base::lapply(pkg::me<|>)")
}

/// `wrap` can export any name until its facts list its exports.
fn fixture_with_wrap() -> Fixture {
    let mut fixture = piped_fixture_with(LibraryPackage {
        name: "wrap",
        namespace: "exportPattern(\".\")\n",
        ..Default::default()
    });
    for name in ["magrittr", "pkg"] {
        fixture.settle(name);
    }
    fixture
}

/// `broken` may export its own `%>%`, but its `NAMESPACE` can't be parsed. That
/// isn't pending work, so nothing asks for a retry.
#[test]
fn test_package_with_unreadable_exports_can_mask_the_operator() {
    let code = "library(magrittr)\nlibrary(broken)\nxs %>% base::lapply(pkg::me<|>)";
    for (exports, expected) in [
        (None, called("mean")),
        (Some("%>%"), called("mean")),
        (Some("other"), plain("mean")),
    ] {
        let mut fixture = piped_fixture_with(LibraryPackage {
            name: "broken",
            namespace: "export(\"%>%\"\n",
            ..Default::default()
        });
        for name in ["magrittr", "pkg"] {
            fixture.settle(name);
        }
        let broken = fixture.package("broken");
        assert!(broken.read_namespace(&fixture.db).is_err());
        fixture.db.merge_package_facts(broken, SuppliedFacts {
            export_names: exports.map(|name| vec![name.to_string()]),
            ..Default::default()
        });
        assert_eq!(
            (exports, unsettled_insertion(&mut fixture, code)),
            (exports, (expected, false))
        );
    }
}

/// `dplyr` is unsettled, but `%>%` doesn't decide how `mean` completes.
#[test]
fn test_unsettled_operator_package_that_recognition_does_not_consult() {
    let mut fixture = piped_fixture();
    fixture.settle("pkg");
    for (code, expected) in [
        ("library(dplyr)\nbase::lapply(., pkg::me<|>)", plain("mean")),
        (
            "library(dplyr)\nxs %>% { base::lapply(., pkg::me<|>) }",
            plain("mean"),
        ),
        (
            "library(dplyr)\nxs %o% base::lapply(pkg::me<|>)",
            called("mean"),
        ),
        // No formal of these prefers a bare name.
        (
            "library(dplyr)\nxs %>% base::paste(pkg::me<|>)",
            called("mean"),
        ),
        (
            "library(dplyr)\nxs %>% pkg::mean(pkg::me<|>)",
            called("mean"),
        ),
        // `dplyr` isn't attached.
        ("xs %>% base::lapply(pkg::me<|>)", called("mean")),
    ] {
        assert_eq!(
            (code, unsettled_insertion(&mut fixture, code)),
            (code, (expected, false))
        );
    }
}

/// Dispatch uses the input of the pipe, even at a stage where magrittr places
/// it later in the call.
#[test]
fn test_dispatch_at_a_resolved_stage() {
    for code in [
        "library(magrittr)\ndf %>% base::lapply(o, me<|>)",
        "library(magrittr)\ndf %>% base::lapply(o, me<|>, X = .)",
    ] {
        let mut fixture = settled_piped_fixture();
        let context = fixture.context("test.R", code).unwrap();
        let ContextKind::General(general) = &context.kind else {
            panic!("{code}: {context:?}");
        };
        assert_eq!((code, general.dispatch()), (code, Dispatch::PipeRoot("df")));
    }
}

/// The page of the completed function doesn't come from the packages behind
/// the operator.
#[test]
fn test_operator_packages_do_not_document_the_item() {
    let mut fixture = piped_fixture();
    for piped in [
        "library(dplyr)\nxs %>% base::lapply(pkg::me<|>)",
        "library(dplyr)\nbase::lapply(., pkg::me<|>)",
    ] {
        let answer = fixture.complete("test.R", piped);
        let names: Vec<&str> = documenting_packages(&answer, "mean")
            .unwrap()
            .iter()
            .map(|package| package.package().name(&fixture.db).as_str())
            .collect();
        assert_eq!((piped, names), (piped, vec!["pkg"]));
    }
}

/// Building the items doesn't look the operator up again.
#[test]
fn test_one_operator_lookup_for_a_stage() {
    // The lookup in the script and in `dplyr` takes two steps.
    for (code, steps) in [
        ("library(dplyr)\nbase::lapply(., pkg::me<|>)", 0),
        ("library(dplyr)\nxs %>% { base::lapply(., pkg::me<|>) }", 0),
        ("library(dplyr)\nxs %>% base::lapply(pkg::me<|>)", 2),
        (
            "library(dplyr)\nxs %>% base::lapply(pkg::me<|>) %>% k(1)",
            2,
        ),
    ] {
        let mut fixture = piped_fixture();
        reset_lookup_counts();
        fixture.complete("test.R", code);
        assert_eq!((code, lookup_counts().step_evaluations), (code, steps));

        let mut fixture = piped_fixture();
        reset_lookup_counts();
        fixture.candidates("test.R", code);
        assert_eq!((code, lookup_counts().step_evaluations), (code, steps));

        let mut fixture = piped_fixture();
        let kind = Some(CompletionItemKind::FUNCTION);
        reset_lookup_counts();
        fixture.find_item("test.R", code, "mean", kind).unwrap();
        assert_eq!((code, lookup_counts().step_evaluations), (code, steps));
    }
}
