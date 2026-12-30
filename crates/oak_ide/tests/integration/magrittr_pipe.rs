//! IDE answers in `x %>% f()`, which magrittr runs as `f(.)` once a lookup
//! shows that `%>%` is its operator.

use aether_path::FilePath;
use aether_syntax::RBinaryExpression;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_db::Db;
use oak_db::File;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::prepare_rename;
use oak_ide::rename;
use oak_ide::static_signature_help;
use oak_ide::ActiveFormal;
use oak_ide::PipePlacement;
use oak_index::magrittr::looked_up_pipe;
use oak_index::signature::Signature;
use oak_package_metadata::namespace::Namespace;
use oak_scan::DbScan;
use oak_semantic::Resolver;
use oak_semantic::SemanticModel;
use salsa::Setter;

use crate::support::add_library_package;
use crate::support::add_workspace_package;
use crate::support::default_package;
use crate::support::edited_text;
use crate::support::offset;
use crate::support::place_in_workspace_scripts;
use crate::support::ranges;
use crate::support::upsert;
use crate::support::upsert_at_cursor;

const FUNCTIONS: &str = "\
h <- function(width, height) NULL
k <- function(a, b, c) NULL
d <- function(x, ..., last) NULL
";

const IMPORT_PIPE: &str = "importFrom(magrittr, \"%>%\")\nexport(\"%>%\")\n";

/// magrittr and packages that give `%>%` to a script in different ways.
fn library() -> OakDatabase {
    let mut db = OakDatabase::new();
    let own = "`%>%` <- function(lhs, rhs) lhs\n";
    let export = "export(\"%>%\")\n";
    for (name, namespace, code) in [
        ("magrittr", export, "`%>%` <- function(lhs, rhs) NULL\n"),
        ("dplyr", IMPORT_PIPE, "NULL\n"),
        ("purrr", IMPORT_PIPE, "NULL\n"),
        ("tidyverse", "", "NULL\n"),
        (
            "relay",
            "importFrom(dplyr, \"%>%\")\nexport(\"%>%\")\n",
            "NULL\n",
        ),
        // Exports the name without importing or defining it.
        ("unknown", export, "NULL\n"),
        ("own", export, own),
        ("importown", IMPORT_PIPE, own),
        (
            "maybeown",
            IMPORT_PIPE,
            "if (flag) `%>%` <- function(lhs, rhs) lhs\n",
        ),
        ("other", "export(other)\n", "other <- function() NULL\n"),
        ("dataset", "", "NULL\n"),
        ("unread", "", "NULL\n"),
        ("dplyrunread", IMPORT_PIPE, "NULL\n"),
        ("pkg", "export(h)\n", "h <- function(width, height) NULL\n"),
    ] {
        add_library_package(&mut db, name, namespace, &[("code.R", code)]);
    }
    // `dataset` has a dataset named `%>%`. The names of the other datasets are
    // unknown.
    package(&db, "dataset").set_lazy_data(&mut db, vec![String::from("%>%")]);
    for name in ["unread", "dplyrunread"] {
        package(&db, name).set_has_lazy_data_index(&mut db).to(true);
    }
    db
}

fn package(db: &OakDatabase, name: &str) -> Package {
    default_package(db, name).unwrap()
}

/// The formal that signature help highlights at the cursor of `code`.
fn formal_in(db: &mut OakDatabase, code: &str) -> Option<String> {
    let (file, cursor) = upsert_at_cursor(db, code);
    let help = static_signature_help(db, file, cursor)?;
    let names: Vec<String> = help
        .parameters?
        .into_iter()
        .map(|parameter| parameter.name)
        .collect();
    let active = help
        .call
        .active_formal(&Signature::from_names(names.clone()))
        .map(ActiveFormal::index)?;
    Some(names[active].clone())
}

/// Placement at the cursor of `code`, after `library(magrittr)`.
fn placement(code: &str) -> Option<PipePlacement> {
    let mut db = library();
    let (file, cursor) = upsert_at_cursor(&mut db, &format!("library(magrittr)\n{code}"));
    static_signature_help(&db, file, cursor).map(|help| help.call.pipe)
}

#[test]
fn test_stages_match_like_the_calls_magrittr_makes() {
    let mut db = library();
    let failures: Vec<String> = [
        ("10 %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("10 %>%\n  h(<|>3)", "h(., <|>3)", Some("height")),
        ("10%>%h(<|>3)", "h(., <|>3)", Some("height")),
        ("y <- 10 %>% h(<|>3)", "h(., <|>3)", Some("height")),
        (
            "10 %>% h(<|>3, height = .)",
            "h(<|>3, height = .)",
            Some("width"),
        ),
        (
            "10 %>% h(<|>3, width = .)",
            "h(<|>3, width = .)",
            Some("height"),
        ),
        // A direct argument that is the symbol `.`, in any spelling, or `!!!.`.
        ("10 %>% h(<|>3, .)", "h(<|>3, .)", Some("width")),
        ("10 %>% h(<|>3, `.`)", "h(<|>3, .)", Some("width")),
        ("10 %>% h(<|>3, `\\x2e`)", "h(<|>3, .)", Some("width")),
        ("10 %>% h(<|>3, !!!.)", "h(<|>3, !!!.)", Some("width")),
        ("10 %>% h(<|>3, !!!`.`)", "h(<|>3, !!!.)", Some("width")),
        ("10 %>% k(., <|>3)", "k(., <|>3)", Some("b")),
        // Other arguments that contain a dot.
        ("10 %>% k(<|>3, g(.))", "k(., <|>3, g(.))", Some("b")),
        ("10 %>% k(<|>3, (.))", "k(., <|>3, (.))", Some("b")),
        ("10 %>% k(<|>3, !!.)", "k(., <|>3, !!.)", Some("b")),
        ("10 %>% k(<|>3, !!!(.))", "k(., <|>3, !!!(.))", Some("b")),
        ("10 %>% k(<|>3, (!!!.))", "k(., <|>3, (!!!.))", Some("b")),
        ("10 %>% k(<|>3, '.')", "k(., <|>3, '.')", Some("b")),
        ("10 %>% d(<|>3, . = 1)", "d(., <|>3, . = 1)", Some("...")),
        ("10 %>% k(<|>3, ~ .)", "k(., <|>3, ~ .)", Some("b")),
        ("10 %>% k(<|>3, .$x)", "k(., <|>3, .$x)", Some("b")),
        // Only the call on the right of the operator gets the dot.
        ("10 %>% { h(<|>3) }", "h(<|>3)", Some("width")),
        ("10 %>% { .; h(<|>3) }", "h(<|>3)", Some("width")),
        ("10 %>% k(h(<|>3))", "h(<|>3)", Some("width")),
        ("10 %>% k(1 %>% h(<|>3))", "h(., <|>3)", Some("height")),
        ("h(<|>3) %>% k(1)", "h(<|>3)", Some("width")),
        // Every stage.
        (
            "1 %>% h(<|>3) %>% k(4) %>% k(5, .)",
            "h(., <|>3)",
            Some("height"),
        ),
        (
            "1 %>% h(3) %>% k(<|>4) %>% k(5, .)",
            "k(., <|>4)",
            Some("b"),
        ),
        (
            "1 %>% h(3) %>% k(4) %>% k(<|>5, .)",
            "k(<|>5, .)",
            Some("a"),
        ),
        ("1 %>% h(<|>3) %>% k", "h(., <|>3)", Some("height")),
        ("1 %>% k %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("(1 %>% h(<|>3)) %>% k(4)", "h(., <|>3)", Some("height")),
        ("(1 %>% h(3)) %>% k(<|>4)", "k(., <|>4)", Some("b")),
        // Heads.
        ("10 %>% pkg::h(<|>3)", "pkg::h(., <|>3)", Some("height")),
        (
            "10 %>% pkg::h(<|>3, height = .)",
            "pkg::h(<|>3, height = .)",
            Some("width"),
        ),
        ("10 %>% `h`(<|>3)", "h(., <|>3)", Some("height")),
        ("10 %>% 'h'(<|>3)", "'h'(., <|>3)", Some("height")),
        // Empty slots, a trailing comma and the slot at the cursor.
        ("10 %>% h(<|>)", "h(., <|>)", Some("height")),
        ("10 %>% h(<|>, .)", "h(<|>, .)", Some("width")),
        ("10 %>% k(, <|>3)", "k(., , <|>3)", Some("c")),
        ("10 %>% k(3, <|>)", "k(., 3, <|>)", Some("c")),
        ("10 %>% k(3, 4, <|>)", "k(., 3, 4, <|>)", None),
        ("10 %>% k(., <|>)", "k(., <|>)", Some("b")),
        ("10 %>% k(., , <|>)", "k(., , <|>)", Some("c")),
        // A name after the cursor reserves its formal.
        ("10 %>% k(<|>3, b = 1)", "k(., <|>3, b = 1)", Some("c")),
        ("10 %>% k(<|>3, a = 1)", "k(., <|>3, a = 1)", Some("c")),
        (
            "10 %>% k(<|>, a = ., b = 1)",
            "k(<|>, a = ., b = 1)",
            Some("c"),
        ),
        // `...` on either side.
        ("10 %>% d(<|>3)", "d(., <|>3)", Some("...")),
        ("10 %>% d(<|>3, x = 1)", "d(., <|>3, x = 1)", Some("...")),
        ("10 %>% d(<|>3, ... = .)", "d(<|>3, ... = .)", Some("x")),
        ("10 %>% d(last = <|>3)", "d(., last = <|>3)", Some("last")),
        ("10 %>% k(..., <|>3)", "k(., ..., <|>3)", Some("c")),
        ("10 %>% k(..., <|>3, .)", "k(..., <|>3, .)", Some("b")),
        // While typing. Signature help describes the `.` as written, though it
        // may become `.foo`.
        ("10 %>% h(.<|>)", "h(.<|>)", Some("width")),
        ("10 %>% h(.f<|>)", "h(., .f<|>)", Some("height")),
        (
            "10 %>% h(height = .<|>)",
            "h(height = .<|>)",
            Some("height"),
        ),
        ("10 %>% h(<|>", "h(., <|>", Some("height")),
        ("10 %>% k(3, <|>", "k(., 3, <|>", Some("c")),
        ("10 %>% h(<|>3) %>%", "h(., <|>3)", Some("height")),
        // Oak matches `h(., 3)` when the pipe is inside the target rather
        // than the whole target. In `names(x %>% h(3)) <- 5`, R also passes
        // `h(3)` as written to `%>%<-`. If the setter evaluates that call,
        // `3` matches `width` instead of `height`.
        ("x %>% h(<|>3) %>% k(2) <- 5", "h(., <|>3)", Some("height")),
        ("5 -> x %>% h(<|>3) %>% k(2)", "h(., <|>3)", Some("height")),
        ("names(x %>% h(<|>3)) <- 5", "h(., <|>3)", Some("height")),
        ("(x %>% h(<|>3)) <- 5", "h(., <|>3)", Some("height")),
        ("x[1 %>% h(<|>3)] <- 5", "h(., <|>3)", Some("height")),
        ("x %>% h(1 %>% h(<|>3)) <- 5", "h(., <|>3)", Some("height")),
        ("y <- 1 %>% h(3) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("1 %>% h(<|>3) -> y", "h(., <|>3)", Some("height")),
        // In a mixed chain, Oak adjusts calls directly on the right of
        // `%>%`, not those on the right of `%<>%` or the other operators.
        ("1 %T>% k(5) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("list(1) %$% k(5) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("x %<>% h(<|>3) %>% k(4)", "h(<|>3)", Some("width")),
        ("x %<>% h(3) %>% k(<|>4)", "k(., <|>4)", Some("b")),
        ("1 %o% k(5) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("1 |> k(5) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("1 %>% h(<|>3) %T>% k(1)", "h(., <|>3)", Some("height")),
        ("1 + 2 %>% h(<|>3)", "h(., <|>3)", Some("height")),
        (". + 1 %>% h(<|>3)", "h(., <|>3)", Some("height")),
        ("(.) %>% h(<|>3)", "h(., <|>3)", Some("height")),
        (". %o% k(1) %>% h(<|>3)", "h(., <|>3)", Some("height")),
    ]
    .into_iter()
    .filter_map(|(piped, ordinary, expected)| {
        let mut formal =
            |code: &str| formal_in(&mut db, &format!("library(magrittr)\n{FUNCTIONS}{code}"));
        let actual = (formal(piped), formal(ordinary));
        let expected = expected.map(str::to_string);
        (actual != (expected.clone(), expected)).then(|| format!("{piped}: {actual:?}"))
    })
    .collect();
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn test_calls_that_are_not_ordinary_stages() {
    let failures: Vec<String> = [
        ("10 %>% h(<|>3)", Some(PipePlacement::PrependedDot)),
        ("10 %>% h(<|>3, .)", Some(PipePlacement::WrittenDot)),
        ("10 |> h(<|>3)", Some(PipePlacement::Prepended)),
        ("h(<|>3)", Some(PipePlacement::None)),
        // Oak excludes computed call heads and a parenthesized right side.
        ("10 %>% (h)(<|>3)", Some(PipePlacement::None)),
        ("10 %>% f(1)(<|>3)", Some(PipePlacement::None)),
        ("10 %>% obj$h(<|>3)", Some(PipePlacement::None)),
        ("10 %>% `(`(<|>h)", Some(PipePlacement::None)),
        ("10 %>% (h(<|>3))", Some(PipePlacement::None)),
        // These make functions.
        (". %>% h(<|>3)", Some(PipePlacement::None)),
        ("`.` %>% h(<|>3)", Some(PipePlacement::None)),
        (". %>% k(1) %>% h(<|>3)", Some(PipePlacement::None)),
        (". %>% h(<|>3) %>% k(1)", Some(PipePlacement::None)),
        (". %T>% k(1) %>% h(<|>3)", Some(PipePlacement::None)),
        // Other operators.
        ("10 %o% h(<|>3)", Some(PipePlacement::None)),
        ("10 %T>% h(<|>3)", Some(PipePlacement::None)),
        ("10 %$% h(<|>3)", Some(PipePlacement::None)),
        ("x %<>% h(<|>3)", Some(PipePlacement::None)),
        ("10 + h(<|>3)", Some(PipePlacement::None)),
        // R evaluates these with `%>%<-`, which gets the call as written.
        ("x %>% h(<|>3) <- 5", Some(PipePlacement::None)),
        ("x %>% h(<|>3) = 5", Some(PipePlacement::None)),
        ("5 -> x %>% h(<|>3)", Some(PipePlacement::None)),
        ("x %>% h(<|>3, .) <- 5", Some(PipePlacement::None)),
        ("y <- x %>% h(<|>3) <- 5", Some(PipePlacement::None)),
        ("x[[1]] %>% h(<|>3) <- 5", Some(PipePlacement::None)),
        ("x %>% h(3) %>% k(<|>2) <- 5", Some(PipePlacement::None)),
        ("5 -> x %>% h(3) %>% k(<|>2)", Some(PipePlacement::None)),
        // An operand is missing.
        // Air parses a statement starting with `%>%` as a bogus expression,
        // so there's no enclosing call for signature help.
        ("%>% h(<|>3)", None),
        ("(%>% h(<|>3))", Some(PipePlacement::None)),
        ("x <- %>% h(<|>3)", Some(PipePlacement::None)),
        ("10 %>% %>% h(<|>3)", Some(PipePlacement::None)),
        ("x <- %>% k(1) %>% h(<|>3)", Some(PipePlacement::None)),
        ("10 %>% %>% k(1) %>% h(<|>3)", Some(PipePlacement::None)),
        ("x <- %T>% k(1) %>% h(<|>3)", Some(PipePlacement::None)),
        (
            "10 %>% k(1) %>% h(<|>3) %>%",
            Some(PipePlacement::PrependedDot),
        ),
    ]
    .into_iter()
    .filter_map(|(code, expected)| {
        let actual = placement(code);
        (actual != expected).then(|| format!("{code}: {actual:?}"))
    })
    .collect();
    assert_eq!(failures, Vec::<String>::new());
}

/// The last `%>%` selected by `looked_up_pipe()` in syntax tree order.
fn last_pipe(db: &dyn Db, file: File) -> RBinaryExpression {
    find_last_pipe(db, file).unwrap()
}

fn find_last_pipe(db: &dyn Db, file: File) -> Option<RBinaryExpression> {
    file.syntax_tree(db)
        .descendants()
        .filter_map(RBinaryExpression::cast)
        .filter(|binary| looked_up_pipe(binary).is_some())
        .last()
}

/// The supplier evidence for `last_pipe()` and whether the model identifies
/// magrittr's operator. Each path gets one entry, followed by an extra entry
/// if the lookup reports an uncertain attach. A missing use gets `no use`.
fn operator_evidence(db: &dyn Db, file: File) -> (Vec<String>, bool) {
    let pipe = last_pipe(db, file);
    let is_magrittr = SemanticModel::new(db, file)
        .pipe_operator(&pipe)
        .is_magrittr;
    let start = pipe.operator().unwrap().text_trimmed_range().start();
    let Some(report) = Resolver::new(db).suppliers_at(file, start) else {
        return (vec![String::from("no use")], is_magrittr);
    };
    let mut evidence: Vec<String> = report
        .paths
        .iter()
        .map(|path| {
            let suppliers: Vec<String> = path
                .suppliers
                .iter()
                .map(|supplier| {
                    let owner = supplier
                        .declared_by
                        .map_or("?", |package| package.name(db).as_str());
                    format!("{owner} {:?}", supplier.outcome)
                })
                .collect();
            suppliers.join(", ")
        })
        .collect();
    if report.uncertain_attach {
        evidence.push(String::from("uncertain attach"));
    }
    (evidence, is_magrittr)
}

/// Each row gives the expected supplier evidence and whether Oak identifies
/// magrittr's `%>%`. If it does, `3` matches `height` in `h(., 3)`. Otherwise
/// it matches `width` in `h(3)`.
#[test]
fn test_which_operators_supply_a_dot() {
    let rows: &[(&str, &[&str], bool)] = &[
        // Attached, directly or through packages that re-export it.
        (
            "library(magrittr)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(dplyr)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(purrr)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(tidyverse)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(relay)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(dplyr)\nlibrary(other)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\nlibrary(dplyr)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(own)\nlibrary(magrittr)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        // A bare call skips values that aren't functions.
        (
            "library(magrittr)\n`%>%` <- 1\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\nif (flag) `%>%` <- 1\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\nlibrary(dataset)\n10 %>% h(<|>3)",
            &["? NonBinding, magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\nlibrary(unread)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        // Code that runs later or in another frame.
        (
            "library(magrittr)\nf <- function(x) x %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "f <- function(x) x %>% h(<|>3)\nlibrary(magrittr)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "f <- function(x) { library(magrittr); x %>% h(<|>3) }",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\nlocal({ 10 %>% h(<|>3) })",
            &["magrittr EndsPath"],
            true,
        ),
        // R finds the operator before it runs an operand.
        (
            "library(magrittr)\n{ `%>%` <- function(l, r) l; 10 } %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\n10 %>% { `%>%` <- function(l, r) l; . } %>% h(<|>3)",
            &["magrittr EndsPath"],
            true,
        ),
        (
            "library(magrittr)\n10 %>% h(<|>3, library(own))",
            &["magrittr EndsPath"],
            true,
        ),
        // No attach, or none before the call.
        ("10 %>% h(<|>3)", &["? NonBinding"], false),
        (
            "10 %>% h(<|>3)\nlibrary(magrittr)",
            &["? NonBinding"],
            false,
        ),
        (
            "10 %>% h(<|>3, library(magrittr))",
            &["? NonBinding"],
            false,
        ),
        // The lookup sees an attach in the input, but R runs it too late.
        (
            "{ library(magrittr); 10 } %>% h(<|>3)",
            &["magrittr EndsPath"],
            false,
        ),
        (
            "library(magrittr)\n{ library(own); 10 } %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        // An attach that may not run, whatever it supplies.
        (
            "if (flag) library(magrittr)\n10 %>% h(<|>3)",
            &[
                "magrittr Possible, ? Possible, ? NonBinding",
                "uncertain attach",
            ],
            false,
        ),
        (
            "library(dplyr)\nif (flag) library(own)\n10 %>% h(<|>3)",
            &[
                "? Possible, ? Possible, magrittr EndsPath",
                "uncertain attach",
            ],
            false,
        ),
        (
            "library(dplyr)\nif (flag) library(other)\n10 %>% h(<|>3)",
            &["? Possible, magrittr EndsPath", "uncertain attach"],
            false,
        ),
        // The lookup treats `library(magrittr)` as uncertain too, although it
        // always runs.
        (
            "if (flag) library(other)\nlibrary(magrittr)\n10 %>% h(<|>3)",
            &[
                "magrittr Possible, ? Possible, ? Possible, ? NonBinding",
                "uncertain attach",
            ],
            false,
        ),
        // Another package's operator, or one that Oak can't identify.
        ("library(unknown)\n10 %>% h(<|>3)", &["? EndsPath"], false),
        ("library(own)\n10 %>% h(<|>3)", &["? EndsPath"], false),
        ("library(importown)\n10 %>% h(<|>3)", &["? EndsPath"], false),
        ("library(maybeown)\n10 %>% h(<|>3)", &["? EndsPath"], false),
        (
            "library(magrittr)\nlibrary(own)\n10 %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        // `dplyrunread` re-exports `%>%`, but its unread data index could
        // contain a dataset that masks the export.
        (
            "library(dplyrunread)\n10 %>% h(<|>3)",
            &["magrittr EndsPath"],
            false,
        ),
        // Another definition in the script.
        (
            "library(magrittr)\n`%>%` <- function(l, r) l\n10 %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        (
            "library(magrittr)\nif (flag) `%>%` <- function(l, r) l\n10 %>% h(<|>3)",
            &["? Possible, magrittr EndsPath"],
            false,
        ),
        (
            "library(magrittr)\n`%>%` <- get('f')\n10 %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        (
            "library(magrittr)\nf <- function(x, `%>%`) x %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        (
            "library(magrittr)\nf <- function(x) x %>% h(<|>3)\n`%>%` <- function(l, r) l",
            &["? Possible, magrittr EndsPath"],
            false,
        ),
        // The supplier of a local alias is the assignment, not magrittr.
        (
            "library(magrittr)\np <- `%>%`\n`%>%` <- p\n10 %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
        (
            "`%>%` <- magrittr::`%>%`\n10 %>% h(<|>3)",
            &["? EndsPath"],
            false,
        ),
    ];
    let failures: Vec<String> = rows
        .iter()
        .filter_map(|&(code, evidence, is_magrittr)| {
            let mut db = library();
            let code = format!("{FUNCTIONS}{code}");
            let formal = formal_in(&mut db, &code);
            let (file, _) = upsert_at_cursor(&mut db, &code);
            let actual = operator_evidence(&db, file);
            let evidence = evidence.iter().map(|path| path.to_string()).collect();
            let expected = match is_magrittr {
                true => "height",
                false => "width",
            };
            (actual != (evidence, is_magrittr) || formal.as_deref() != Some(expected))
                .then(|| format!("{code}: {actual:?} {formal:?}"))
        })
        .collect();
    assert_eq!(failures, Vec::<String>::new());
}

/// The packages that the operator lookup in `code` consults.
fn consulted(db: &mut OakDatabase, code: &str) -> Vec<String> {
    let (file, _) = upsert_at_cursor(db, code);
    let pipe = last_pipe(db, file);
    let operator = SemanticModel::new(db, file).pipe_operator(&pipe);
    operator
        .packages
        .iter()
        .map(|package| package.name(db).clone())
        .collect()
}

/// Pending work in a package that the operator lookup consults keeps the
/// answer of an unresolved `%>%`, whether that work is on facts or sources.
#[test]
fn test_pending_packages_keep_the_unadjusted_match() {
    let code = format!("library(relay)\n{FUNCTIONS}10 %>% h(<|>3)");
    let consults = ["relay", "dplyr", "magrittr"];
    assert_eq!(consulted(&mut library(), &code), consults);

    for pending in consults {
        for fails in [false, true] {
            let mut db = library();
            db.set_facts_may_be_computed(true);
            assert_eq!(formal_in(&mut db, &code).as_deref(), Some("width"));

            for name in consults.iter().filter(|name| **name != pending) {
                let package = package(&db, name);
                db.merge_package_facts(package, Default::default());
            }
            assert_eq!(formal_in(&mut db, &code).as_deref(), Some("width"));

            // `other` and the rest of the library are still pending.
            let package = package(&db, pending);
            if fails {
                let revision = package.description_revision(&db);
                db.record_package_facts_failure(package, revision);
            } else {
                db.merge_package_facts(package, Default::default());
            }
            assert_eq!(formal_in(&mut db, &code).as_deref(), Some("height"));
        }
    }
}

/// `dplyr` exports `%>%` and imports it from magrittr. Its sources can show
/// that it also defines the operator.
#[test]
fn test_fetched_sources_can_mask_the_operator() {
    let code = format!("library(dplyr)\n{FUNCTIONS}10 %>% h(<|>3)");
    for (source, expected) in [
        ("NULL\n", "height"),
        ("`%>%` <- function(lhs, rhs) lhs\n", "width"),
    ] {
        let mut db = library();
        let dplyr = package(&db, "dplyr");
        let revision = dplyr.description_revision(&db);
        db.set_package_fetch_running_after_disable(dplyr, Some(revision));
        assert_eq!(formal_in(&mut db, &code).as_deref(), Some("width"));

        dplyr.files(&db)[0]
            .set_source_text_override(&mut db)
            .to(Some(source.to_string()));
        db.set_package_fetch_running_after_disable(dplyr, None);
        assert_eq!(
            (source, formal_in(&mut db, &code).as_deref()),
            (source, Some(expected))
        );
    }
}

#[test]
fn test_namespace_edits_change_the_operator() {
    let code = format!("library(dplyr)\n{FUNCTIONS}10 %>% h(<|>3)");
    let mut db = library();
    let dplyr = package(&db, "dplyr");
    for (namespace, expected) in [
        (IMPORT_PIPE, "height"),
        ("export(\"%>%\")\n", "width"),
        (IMPORT_PIPE, "height"),
        ("importFrom(magrittr, \"%>%\")\n", "width"),
    ] {
        let parsed = Namespace::parse(namespace).unwrap();
        dplyr.set_namespace_override(&mut db).to(Some(parsed));
        assert_eq!(
            (namespace, formal_in(&mut db, &code).as_deref()),
            (namespace, Some(expected))
        );
    }
}

/// If Oak can't read `own`'s `NAMESPACE` and has no export names, lookup
/// can miss its `%>%`. Signature help must not assume it found magrittr's.
#[test]
fn test_unreadable_exports_rule_the_operator_out() {
    let code = format!("library(magrittr)\nlibrary(own)\n{FUNCTIONS}10 %>% h(<|>3)");
    let unread = || {
        let mut db = library();
        let own = package(&db, "own");
        own.set_index_revision(&mut db)
            .to(Some(FileRevision::zero()));
        own.set_namespace_override(&mut db).to(None);
        assert!(own.read_namespace(&db).is_err());
        (db, own)
    };

    for (namespace, expected) in [
        ("export(\"%>%\")\n", "width"),
        ("export(other)\n", "height"),
    ] {
        let (mut db, own) = unread();
        assert_eq!(formal_in(&mut db, &code).as_deref(), Some("width"));
        let parsed = Namespace::parse(namespace).unwrap();
        own.set_namespace_override(&mut db).to(Some(parsed));
        assert_eq!(
            (namespace, formal_in(&mut db, &code).as_deref()),
            (namespace, Some(expected))
        );
    }

    for (exports, expected) in [("%>%", "width"), ("other", "height")] {
        let (mut db, own) = unread();
        own.set_export_names(&mut db, Some(vec![exports.to_string()]));
        assert_eq!(
            (exports, formal_in(&mut db, &code).as_deref()),
            (exports, Some(expected))
        );
    }

    // The lookup never reaches `own`.
    let (mut db, _) = unread();
    for attach in [
        "library(magrittr)",
        "library(own)\nlibrary(magrittr)",
        "library(dplyr)",
    ] {
        let code = format!("{attach}\n{FUNCTIONS}10 %>% h(<|>3)");
        assert_eq!(
            (attach, formal_in(&mut db, &code).as_deref()),
            (attach, Some("height"))
        );
    }
}

/// The formal highlighted in `10 %>% h(3)` after attaching magrittr and then
/// `own`, which defines `%>%`. `exports` lists the names that R reports for
/// `own`, if known.
fn formal_below_own(namespace: &str, exports: Option<&[&str]>) -> Option<String> {
    let mut db = library();
    let own = package(&db, "own");
    let parsed = Namespace::parse(namespace).unwrap();
    own.set_namespace_override(&mut db).to(Some(parsed));
    let exports = exports.map(|names| names.iter().map(|name| name.to_string()).collect());
    own.set_export_names(&mut db, exports);
    let code = format!("library(magrittr)\nlibrary(own)\n{FUNCTIONS}10 %>% h(<|>3)");
    formal_in(&mut db, &code)
}

const CONDITIONAL_PATTERN: &str = "if (TRUE) exportPattern(\"^%\")\n";

/// Oak can't tell whether `own` exports `%>%` through a conditional
/// `exportPattern()`. Lookup skips `own` and finds magrittr's operator.
#[test]
#[ignore = "known gap: lookup skips a possible export from a conditional `exportPattern()`"]
fn test_an_undecoded_export_pattern_rules_the_operator_out() {
    assert_eq!(
        formal_below_own(CONDITIONAL_PATTERN, None).as_deref(),
        Some("width")
    );
}

#[test]
fn test_export_names_and_readable_patterns_settle_the_operator() {
    let rows: [(&str, Option<&[&str]>, &str); 4] = [
        (CONDITIONAL_PATTERN, Some(&["%>%"]), "width"),
        (CONDITIONAL_PATTERN, Some(&["other"]), "height"),
        ("exportPattern(\"^%\")\n", None, "width"),
        ("exportPattern(\"^[a-z]\")\n", None, "height"),
    ];
    for (namespace, exports, expected) in rows {
        assert_eq!(
            (
                namespace,
                exports,
                formal_below_own(namespace, exports).as_deref()
            ),
            (namespace, exports, Some(expected))
        );
    }
}

/// The workspace package `mine` defines `%>%` and attaches after magrittr.
/// For each version of its `NAMESPACE`, return whether Oak can read it,
/// the formal highlighted in `10 %>% h(3)`, and the installed packages
/// that the operator lookup consults.
fn edited_workspace_namespace(versions: &[&str]) -> Vec<(bool, Option<String>, Vec<String>)> {
    let mut db = library();
    let own = "`%>%` <- function(lhs, rhs) lhs\n";
    let file = add_workspace_package(&mut db, "mine", "", &[("mine.R", own)])[0];
    let mine = file.package(&db).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let description = FilePath::from_path_buf(dir.path().join("DESCRIPTION")).unwrap();
    mine.set_description_path(&mut db).to(description);
    mine.set_namespace_override(&mut db).to(None);

    let code = format!("library(magrittr)\nlibrary(mine)\n{FUNCTIONS}10 %>% h(<|>3)");
    let mut answers = Vec::new();
    for (index, namespace) in versions.iter().enumerate() {
        std::fs::write(dir.path().join("NAMESPACE"), namespace).unwrap();
        let revision = FileRevision::from(index as u128 + 1);
        mine.set_namespace_revision(&mut db).to(revision);
        answers.push((
            mine.read_namespace(&db).is_ok(),
            formal_in(&mut db, &code),
            consulted(&mut db, &code),
        ));
    }
    answers
}

const EXPORT_PIPE: &str = "export(\"%>%\")\n";
const MALFORMED_EXPORT: &str = "export(\"%>%\"\n";

/// While the `NAMESPACE` doesn't parse, lookup ignores `mine` and finds
/// magrittr's `%>%`.
#[test]
#[ignore = "known gap: an unreadable workspace `NAMESPACE` doesn't rule out magrittr's pipe"]
fn test_a_malformed_workspace_namespace_rules_the_operator_out() {
    let answers = edited_workspace_namespace(&[EXPORT_PIPE, MALFORMED_EXPORT, EXPORT_PIPE]);
    let formals: Vec<_> = answers
        .iter()
        .map(|(is_readable, formal, _)| (*is_readable, formal.as_deref()))
        .collect();
    assert_eq!(formals, [
        (true, Some("width")),
        (false, Some("width")),
        (true, Some("width"))
    ]);
}

/// Restoring the export masks magrittr's `%>%` again. As a workspace
/// package, `mine` never appears among the installed packages to wait for.
#[test]
fn test_a_restored_workspace_namespace_masks_the_operator() {
    let answers = edited_workspace_namespace(&[
        EXPORT_PIPE,
        MALFORMED_EXPORT,
        EXPORT_PIPE,
        "export(other)\n",
    ]);
    let formal = |index: usize| (answers[index].0, answers[index].1.as_deref());
    assert_eq!(formal(0), (true, Some("width")));
    assert!(!answers[1].0);
    assert_eq!(formal(2), (true, Some("width")));
    assert_eq!(formal(3), (true, Some("height")));
    for (_, _, packages) in &answers {
        assert!(!packages.contains(&String::from("mine")));
    }
}

/// A file of a workspace package finds the operator through its imports.
#[test]
fn test_operators_in_a_workspace_package() {
    let own = "`%>%` <- function(lhs, rhs) lhs\n";
    for (namespace, sibling, expected) in [
        ("importFrom(magrittr, \"%>%\")\n", "", "height"),
        ("import(magrittr)\n", "", "height"),
        ("import(dplyr)\n", "", "height"),
        ("importFrom(magrittr, \"%>%\")\n", own, "width"),
        ("importFrom(own, \"%>%\")\n", "", "width"),
        ("", "", "width"),
    ] {
        let mut db = library();
        let code = format!("{FUNCTIONS}f <- function(x) x %>% h(3)\n");
        let cursor = offset(code.find("3)").unwrap() as u32);
        let files = add_workspace_package(&mut db, "mine", namespace, &[
            ("a.R", sibling),
            ("b.R", &code),
        ]);
        let help = static_signature_help(&db, files[1], cursor).unwrap();
        let signature = Signature::from_names(["width", "height"]);
        let index = ["width", "height"]
            .iter()
            .position(|name| *name == expected)
            .unwrap();
        assert_eq!(
            (namespace, sibling, help.call.active_formal(&signature)),
            (namespace, sibling, Some(ActiveFormal::Matched(index)))
        );
    }
}

/// Each edit of one document gives the answer of a database that sees only
/// that version.
#[test]
fn test_edits_agree_with_a_fresh_database() {
    let attach = "library(magrittr)\n";
    let mask = "`%>%` <- function(l, r) l\n";
    let mut db = library();
    for (setup, expected) in [
        ("", "width"),
        (attach, "height"),
        ("", "width"),
        (attach, "height"),
        (&format!("{attach}{mask}"), "width"),
        (attach, "height"),
        (&format!("{mask}{attach}"), "width"),
        ("library(own)\n", "width"),
        ("library(dplyr)\n", "height"),
    ] {
        let code = format!("{setup}{FUNCTIONS}10 %>% h(<|>3)");
        let warm = formal_in(&mut db, &code);
        let fresh = formal_in(&mut library(), &code);
        assert_eq!(
            (setup, warm.as_deref(), fresh.as_deref()),
            (setup, Some(expected), Some(expected))
        );
    }
}

/// Lookup steps that signature help takes at the cursor of `code`, and those
/// of a lookup of the last `%>%` alone.
fn steps(code: &str) -> (usize, Option<usize>) {
    let mut db = library();
    let code = format!("library(magrittr)\n{FUNCTIONS}{code}");
    let (file, cursor) = upsert_at_cursor(&mut db, &code);
    let pipe = find_last_pipe(&db, file);

    reset_lookup_counts();
    static_signature_help(&db, file, cursor).unwrap();
    let request = lookup_counts().step_evaluations;

    let operator = pipe.map(|pipe| {
        reset_lookup_counts();
        SemanticModel::new(&db, file).pipe_operator(&pipe);
        lookup_counts().step_evaluations
    });
    (request, operator)
}

/// The callee takes one step. The operator of a stage takes the steps of one
/// lookup, and the operator around any other call takes none.
#[test]
fn test_only_a_stage_looks_its_operator_up() {
    for (code, expected) in [
        ("h(<|>3)", (1, None)),
        ("10 |> h(<|>3)", (1, None)),
        ("10 %o% h(<|>3)", (1, None)),
        ("10 %>% { h(<|>3) }", (1, Some(2))),
        ("10 %>% k(h(<|>3))", (1, Some(2))),
        ("h(<|>3) %>% k(1)", (1, Some(2))),
        (". %>% h(<|>3)", (1, Some(2))),
        ("10 %>% h(<|>3)", (1 + 2, Some(2))),
        ("10 %>% h(<|>3) %>% k(1) %>% k(2)", (1 + 2, Some(2))),
    ] {
        assert_eq!((code, steps(code)), (code, expected));
    }
}

/// The text after renaming the name at the cursor of `code` to `%p%`.
fn renamed(code: &str) -> Result<String, String> {
    let mut db = library();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    rename(&db, file, cursor, "%p%")
        .map(|edits| edited_text(&db, file, &edits))
        .map_err(|error| error.to_string())
}

/// `code` with braces around each reference to the name at its cursor.
fn referenced(code: &str) -> String {
    let mut db = library();
    let (file, cursor) = upsert_at_cursor(&mut db, code);
    let mut text = file.source_text(&db).to_string();
    let references = ranges(&find_references(&db, file, cursor, true));
    for range in references.into_iter().rev() {
        text.insert(range.end().into(), '}');
        text.insert(range.start().into(), '{');
    }
    text
}

/// Even a new name such as `%p%`, which can be an infix operator, is refused.
#[test]
fn test_rename_refuses_an_infix_use() {
    for (code, location, references) in [
        (
            "`%>%<|>` <- function(l, r) l\n1 %>% h()",
            "2:3",
            "{`%>%`} <- function(l, r) l\n1 {%>%} h()",
        ),
        (
            "`%>%` <- function(l, r) l\n`%>%<|>`(1, 2)\n1 %>% h()",
            "3:3",
            "{`%>%`} <- function(l, r) l\n{`%>%`}(1, 2)\n1 {%>%} h()",
        ),
        (
            "g <- function(x, `%>%<|>`) x %>% h()",
            "1:27",
            "g <- function(x, {`%>%`}) x {%>%} h()",
        ),
        (
            "if (flag) `%>%<|>` <- function(l, r) l\n1 %>% h()",
            "2:3",
            "if (flag) {`%>%`} <- function(l, r) l\n1 {%>%} h()",
        ),
        // R evaluates the first link of this target with `%>%`.
        (
            "`%>%<|>` <- function(l, r) l\nx %>% h(3) %>% k(2) <- 5",
            "2:3",
            "{`%>%`} <- function(l, r) l\nx {%>%} h(3) %>% k(2) <- 5",
        ),
        // Oak doesn't list the other links, which a local operator that
        // evaluates its left operand looks up too.
        (
            "`%>%<|>` <- function(l, r) l\n1 %>% h() %>% h(2) %>% h(3)",
            "2:20",
            "{`%>%`} <- function(l, r) l\n1 %>% h() %>% h(2) {%>%} h(3)",
        ),
    ] {
        let message = format!(
            "Can't rename: `%>%` at test.R:{location} is used as an infix operator, which Oak can't rewrite."
        );
        assert_eq!(
            (code, renamed(code), referenced(code).as_str()),
            (code, Err(message), references)
        );
    }
}

#[test]
fn test_renames_without_an_infix_use_of_the_binding() {
    let installed = "Can't rename: symbol is defined in an installed package.";
    for (code, expected) in [
        (
            "`%>%<|>` <- function(l, r) l\n`%>%`(1, 2)",
            Ok("`%p%` <- function(l, r) l\n`%p%`(1, 2)"),
        ),
        (
            "g <- function(x, `%>%<|>`) `%>%`(x, 1)",
            Ok("g <- function(x, `%p%`) `%p%`(x, 1)"),
        ),
        (
            "g <- function() { `%>%<|>` <- function(l, r) l }\n1 %>% h()",
            Ok("g <- function() { `%p%` <- function(l, r) l }\n1 %>% h()"),
        ),
        (
            "x<|> <- 1\nx %>% h(x)",
            Ok("`%p%` <- 1\n`%p%` %>% h(`%p%`)"),
        ),
        // An assignment to the whole pipe calls `%>%<-`.
        (
            "`%>%<|>` <- function(l, r) l\nx %>% h(3) <- 5",
            Ok("`%p%` <- function(l, r) l\nx %>% h(3) <- 5"),
        ),
        (
            "`%>%<|>` <- function(l, r) l\n5 -> x %>% h(3)",
            Ok("`%p%` <- function(l, r) l\n5 -> x %>% h(3)"),
        ),
        // The operator lookup skips the scalar.
        (
            "library(magrittr)\n`%>%<|>` <- 1\n1 %>% h()",
            Ok("library(magrittr)\n`%p%` <- 1\n1 %>% h()"),
        ),
        (
            "library(magrittr)\nif (flag) `%>%<|>` <- function(l, r) l\n1 %>% h()",
            Err(installed),
        ),
        ("library(magrittr)\n`%>%<|>`(1, h())", Err(installed)),
    ] {
        let expected = expected.map(str::to_string).map_err(str::to_string);
        assert_eq!((code, renamed(code)), (code, expected));
    }
}

/// The rename changes the definition and leaves `1 %o% h()` behind, because Oak
/// records infix uses only for `%>%`.
#[test]
#[ignore = "known gap: Rename misses the infix uses of operators other than `%>%`"]
fn test_rename_refuses_an_infix_use_of_another_operator() {
    assert_eq!(
        renamed("`%o%<|>` <- function(l, r) l\n1 %o% h()\n`%o%`(1, 2)"),
        Err(String::from(
            "Can't rename: `%o%` at test.R:2:3 is used as an infix operator, which Oak can't rewrite."
        ))
    );
}

/// Renaming the `%>%` that the workspace package `mine` defines. Returns
/// whether that succeeds, the references in the script `code`, and the
/// placement at its cursor.
fn workspace_operator(code: &str) -> (Result<(), String>, Vec<TextRange>, PipePlacement) {
    let mut db = library();
    let (script, cursor) = upsert_at_cursor(&mut db, code);
    place_in_workspace_scripts(&mut db, vec![script]);
    let mine = add_workspace_package(&mut db, "mine", "export(\"%>%\")\n", &[(
        "mine.R",
        "`%>%` <- function(l, r) r\n",
    )])[0];
    let references = find_references(&db, mine, offset(1), true)
        .into_iter()
        .filter(|reference| reference.file == script)
        .map(|reference| reference.range)
        .collect();
    let renamed = rename(&db, mine, offset(1), "%p%")
        .map(|_| ())
        .map_err(|error| error.to_string());
    let help = static_signature_help(&db, script, cursor).unwrap();
    (renamed, references, help.call.pipe)
}

/// The answer when the only `%>%` of `code`, on its second line, is the one
/// `mine` defines.
fn used_in(code: &str) -> (Result<(), String>, Vec<TextRange>, PipePlacement) {
    let start = code.find("%>%").unwrap();
    let column = start - code.find('\n').unwrap();
    let message = format!(
        "Can't rename: `%>%` at test.R:2:{column} is used as an infix operator, which Oak can't rewrite."
    );
    let range = TextRange::at(offset(start as u32), offset(3));
    (Err(message), vec![range], PipePlacement::None)
}

const INPUT_ATTACHES_MAGRITTR: &str = "library(mine)\n{ library(magrittr); 1 } %>% h(<|>3)";
const INPUT_ATTACHES_MINE: &str = "library(magrittr)\n{ library(mine); 1 } %>% h(<|>3)";

#[test]
fn test_rename_of_a_workspace_operator() {
    let code = "library(mine)\n1 %>% h(<|>3)";
    assert_eq!(workspace_operator(code), used_in(code));
    assert_eq!(
        workspace_operator("library(mine)\nlibrary(magrittr)\n1 %>% h(<|>3)"),
        (Ok(()), vec![], PipePlacement::PrependedDot)
    );
}

/// R finds `%>%` in `mine` before it evaluates the left operand. Oak uses
/// the operator's source offset to determine which attaches are visible,
/// so it finds magrittr's `%>%` instead. The rename succeeds and leaves
/// this use of `mine`'s operator behind.
#[test]
#[ignore = "known gap: the lookup of `%>%` sees an attach in its left operand"]
fn test_rename_refuses_a_pipe_whose_input_attaches_magrittr() {
    let code = INPUT_ATTACHES_MAGRITTR;
    assert_eq!(workspace_operator(code), used_in(code));
}

/// R finds magrittr's `%>%` before the left operand attaches `mine`.
/// Oak counts the pipe as a reference to `mine`'s `%>%` and refuses
/// to rename it.
#[test]
#[ignore = "known gap: the lookup of `%>%` sees an attach in its left operand"]
fn test_rename_allows_a_pipe_whose_input_attaches_the_package() {
    assert_eq!(
        workspace_operator(INPUT_ATTACHES_MINE),
        (Ok(()), vec![], PipePlacement::None)
    );
}

/// An attach in the left operand rules out adjusting the arguments for
/// signature help, even when lookup finds magrittr's `%>%`.
#[test]
fn test_no_adjustment_when_the_input_attaches_a_package() {
    for code in [INPUT_ATTACHES_MAGRITTR, INPUT_ATTACHES_MINE] {
        let (_, _, placement) = workspace_operator(code);
        assert_eq!((code, placement), (code, PipePlacement::None));
    }
}

/// On the second iteration, R finds `%>%` in `own`. Oak misses the attach
/// from the first iteration because it follows the operator in source order.
#[test]
#[ignore = "known gap: the lookup of `%>%` misses an attach later in a loop body"]
fn test_an_attach_later_in_a_loop_masks_the_operator() {
    assert_eq!(
        placement("for (i in 1:2) { 10 %>% h(<|>3); library(own) }"),
        Some(PipePlacement::None)
    );
}

#[test]
fn test_loops_that_settle_the_operator() {
    for (code, expected) in [
        (
            "for (i in 1:2) { 10 %>% h(<|>3) }",
            PipePlacement::PrependedDot,
        ),
        (
            "for (i in 1:2) { library(own); 10 %>% h(<|>3) }",
            PipePlacement::None,
        ),
        (
            "for (i in 1:2) { 10 %>% h(<|>3); `%>%` <- function(l, r) l }",
            PipePlacement::None,
        ),
    ] {
        assert_eq!((code, placement(code)), (code, Some(expected)));
    }
}

/// Rename `%>%` to `%p%` in the workspace package `mine`. The script
/// attaches `mine` and then magrittr, whose `NAMESPACE` and known exports
/// determine whether it masks `mine`'s operator. On success, return the
/// edited package file and script.
fn renamed_below_magrittr(
    namespace: &str,
    exports: Option<&[&str]>,
) -> Result<(String, String), String> {
    let mut db = library();
    let magrittr = package(&db, "magrittr");
    let parsed = Namespace::parse(namespace).unwrap();
    magrittr.set_namespace_override(&mut db).to(Some(parsed));
    let exports = exports.map(|names| names.iter().map(|name| name.to_string()).collect());
    magrittr.set_export_names(&mut db, exports);

    let script = upsert(&mut db, "test.R", BELOW_MAGRITTR);
    place_in_workspace_scripts(&mut db, vec![script]);
    let mine = add_workspace_package(&mut db, "mine", "exportPattern(\"^%\")\n", &[(
        "mine.R",
        "`%>%` <- function(l, r) r\n",
    )])[0];
    let edits = rename(&db, mine, offset(1), "%p%").map_err(|error| error.to_string())?;
    Ok((
        edited_text(&db, mine, &edits),
        edited_text(&db, script, &edits),
    ))
}

const BELOW_MAGRITTR: &str = "library(mine)\nlibrary(magrittr)\n`%>%`(1, 2)\n";
const CONDITIONAL_EXPORT: &str = "if (FALSE) export(\"%>%\")\n";
const OTHER_PATTERN: &str = "exportPattern(\"^[a-z]\")\n";

/// The expected result of a successful rename. The definition always
/// changes, but the script's call changes only if it resolves to `mine`.
fn edit_below_magrittr(script: &str) -> Result<(String, String), String> {
    Ok((
        String::from("`%p%` <- function(l, r) r\n"),
        script.to_string(),
    ))
}

/// Oak can't tell whether magrittr exports `%>%`, so Rename should refuse
/// rather than risk leaving a call to `mine`'s operator unchanged.
#[test]
#[ignore = "known bug: Oak treats magrittr's shipped declaration as proof of a conditional export"]
fn test_rename_refuses_below_a_conditional_export() {
    assert_eq!(
        renamed_below_magrittr(CONDITIONAL_EXPORT, None),
        Err(String::from(
            "Can't rename: symbol is defined in an installed package."
        ))
    );
}

/// Magrittr's export pattern doesn't match `%>%`, so the script calls
/// `mine`'s operator. Rename should edit both the definition and the call.
#[test]
#[ignore = "known bug: magrittr's shipped declaration masks `mine` despite the nonmatching export pattern"]
fn test_rename_edits_a_call_below_an_unrelated_export_pattern() {
    assert_eq!(
        renamed_below_magrittr(OTHER_PATTERN, None),
        edit_below_magrittr(&BELOW_MAGRITTR.replace("%>%", "%p%"))
    );
}

#[test]
fn test_rename_when_the_exports_of_magrittr_are_settled() {
    // From the `NAMESPACE` of magrittr 2.0.5.
    let released = "export(\"%$%\")\nexport(\"%<>%\")\nexport(\"%>%\")\nexport(add)\n\
        useDynLib(magrittr, .registration = TRUE)\n";
    let left_as_written = BELOW_MAGRITTR.to_string();
    let edited = BELOW_MAGRITTR.replace("%>%", "%p%");
    let rows: [(&str, Option<&[&str]>, &String); 7] = [
        ("export(\"%>%\")\n", None, &left_as_written),
        (released, None, &left_as_written),
        (
            released,
            Some(&["%$%", "%<>%", "%>%", "add"]),
            &left_as_written,
        ),
        (CONDITIONAL_EXPORT, Some(&["%>%"]), &left_as_written),
        (CONDITIONAL_EXPORT, Some(&["add"]), &edited),
        (OTHER_PATTERN, Some(&["add"]), &edited),
        ("export(add)\n", None, &edited),
    ];
    for (namespace, exports, script) in rows {
        assert_eq!(
            (
                namespace,
                exports,
                renamed_below_magrittr(namespace, exports)
            ),
            (namespace, exports, edit_below_magrittr(script))
        );
    }
}

/// `\x25` is `%` in a backticked name and in a string, so each of these defines
/// `%>%`.
#[test]
#[ignore = "known gap: the index doesn't decode escapes in names"]
fn test_an_escaped_definition_masks_the_operator() {
    for name in [r"`\x25>\x25`", r"'\x25>\x25'"] {
        let code = format!("{name} <- function(a, b) b\n10 %>% h(<|>3)");
        assert_eq!(
            (&code, placement(&code)),
            (&code, Some(PipePlacement::None))
        );
    }
}

#[test]
fn test_a_definition_masks_the_operator_in_either_quoting() {
    for name in ["`%>%`", "'%>%'"] {
        let code = format!("{name} <- function(a, b) b\n10 %>% h(<|>3)");
        assert_eq!(
            (&code, placement(&code)),
            (&code, Some(PipePlacement::None))
        );
    }
}

/// Assignments to a whole pipe, `x %>% h(3) <- 5`, written as calls of the
/// operator by name. `{}` is the cursor.
const NAMED_ASSIGNMENTS: [&str; 3] = [
    "base::`<-`(x %>% h({}3), 5)",
    "x %>% h({}3) |> base::`<-`(5)",
    "5 |> base::`<-`(x %>% h({}3), value = _)",
];

/// Like `x %>% h(3) <- 5`, these pass `h(3)` as written to `%>%<-`.
#[test]
#[ignore = "known gap: an assignment operator called by name doesn't make its first operand a target"]
fn test_named_assignments_to_a_pipe_are_not_stages() {
    for code in NAMED_ASSIGNMENTS {
        let code = code.replace("{}", "<|>");
        assert_eq!(
            (&code, placement(&code)),
            (&code, Some(PipePlacement::None))
        );
    }
}

/// A local `<-` can evaluate its first argument, which then calls `%>%`.
#[test]
fn test_rebound_assignment_operator_evaluates_a_stage() {
    assert_eq!(
        placement("`<-` = function(target, value) target\n`<-`(x %>% h(<|>3), 5)"),
        Some(PipePlacement::PrependedDot)
    );
}

/// Oak records a use of `%>%` in the first argument of a call to `<-`
/// by name. That makes rename refuse even for base `<-`, which calls
/// `%>%<-` instead. A local `<-` that evaluates the argument does use `%>%`.
#[test]
fn test_rename_refuses_a_pipe_in_a_named_assignment() {
    for code in NAMED_ASSIGNMENTS
        .into_iter()
        .chain(["`<-`(x %>% h({}3), 5)"])
    {
        let code = format!("`%>%<|>` <- function(l, r) l\n{}", code.replace("{}", ""));
        let column = code.lines().last().unwrap().find("%>%").unwrap() + 1;
        let message = format!(
            "Can't rename: `%>%` at test.R:2:{column} is used as an infix operator, which Oak can't rewrite."
        );
        assert_eq!((&code, renamed(&code)), (&code, Err(message)));
    }
}

/// An assignment to a whole pipe calls `%>%<-`, so it isn't a reference to
/// `%>%`.
#[test]
fn test_no_reference_from_an_assignment_to_a_pipe() {
    for code in ["x %>% h(3) <- 5", "5 -> x %>% h(3)"] {
        let setter = "`%>%<-` <- function(lhs, rhs, value) value\n";
        assert_eq!(
            referenced(&format!("`%>%<|>` <- function(l, r) l\n{setter}{code}")),
            format!("{{`%>%`}} <- function(l, r) l\n{setter}{code}")
        );
    }
}

#[test]
fn test_no_answer_on_the_infix_operator() {
    let mut db = library();
    let (file, cursor) = upsert_at_cursor(&mut db, "`%>%` <- function(l, r) l\n1 %><|>% h()");
    assert_eq!(find_references(&db, file, cursor, true), vec![]);
    assert_eq!(goto_definition(&db, file, cursor), vec![]);
    assert_eq!(prepare_rename(&db, file, cursor).unwrap(), None);
    assert_eq!(
        rename(&db, file, cursor, "%p%").unwrap_err().to_string(),
        "Can't rename identifier at cursor."
    );
}

/// `helper.R` runs on its own and from `main.R`, so the operator must be
/// magrittr's in both. If only `main.R` attaches magrittr, Oak declines.
#[test]
fn test_operators_across_sourced_files() {
    let source = "source(\"helper.R\")\n";
    let call = "10 %>% h(<|>3)";
    let attach = "library(magrittr)\n";
    let own = "library(own)\n";
    let mask = "`%>%` <- function(l, r) l\n";
    let rows: [(String, String, &[&str], PipePlacement); 7] = [
        (
            format!("{own}{source}"),
            format!("{attach}{call}"),
            &["magrittr EndsPath", "magrittr EndsPath"],
            PipePlacement::PrependedDot,
        ),
        (
            format!("{attach}{source}"),
            call.to_string(),
            &["? NonBinding", "magrittr EndsPath"],
            PipePlacement::None,
        ),
        (
            format!("{mask}{source}"),
            format!("{attach}{call}"),
            &["magrittr EndsPath", "? EndsPath"],
            PipePlacement::None,
        ),
        (
            format!("{source}{call}"),
            attach.to_string(),
            &["magrittr EndsPath"],
            PipePlacement::PrependedDot,
        ),
        (
            format!("{attach}{source}{call}"),
            mask.to_string(),
            &["? EndsPath"],
            PipePlacement::None,
        ),
        // The attach in the input runs too late.
        (
            String::from("{ source(\"helper.R\"); 10 } %>% h(<|>3)"),
            attach.to_string(),
            &["magrittr EndsPath"],
            PipePlacement::None,
        ),
        (
            format!("{attach}{{ if (flag) library(own); 10 }} %>% h(<|>3)"),
            String::new(),
            &["magrittr EndsPath"],
            PipePlacement::None,
        ),
    ];
    for (main, helper, evidence, placement) in rows {
        let mut db = library();
        let mut site = None;
        let mut files = Vec::new();
        for (name, code) in [("main.R", &main), ("helper.R", &helper)] {
            let file = upsert(&mut db, name, &code.replace("<|>", ""));
            if let Some(cursor) = code.find("<|>") {
                site = Some((file, offset(cursor as u32)));
            }
            files.push(file);
        }
        place_in_workspace_scripts(&mut db, files);

        let (file, cursor) = site.unwrap();
        let help = static_signature_help(&db, file, cursor).unwrap();
        let evidence = evidence.iter().map(|path| path.to_string()).collect();
        assert_eq!(
            (
                &main,
                &helper,
                operator_evidence(&db, file).0,
                help.call.pipe
            ),
            (&main, &helper, evidence, placement)
        );
    }
}
