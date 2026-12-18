//! Hover, go-to-definition, references and rename at the arguments a
//! callee looks up by declaration (`MatchFun`, `GetFunction`).
//!
//! `^` marks sites in `main.R`, named `^0`, `^1`, ... in answers. `base:t`
//! is the definition of `t` in the installed base package and `pkg:f` the
//! one of `f` in `pkg`, which `library(pkg)` attaches. Each program runs at
//! file scope, in a function, nested in two functions, and sourced by a
//! file that binds only unrelated names, with the same expected answer.
//!
//! A probe with a known gap pins today's answer and states the right one.

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::File;
use oak_db::OakDatabase;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::rename;
use oak_ide::static_hover;
use oak_ide::BindingOwner;

use self::From::Base;
use self::From::Mark;
use self::From::Pkg;
use self::KnownGap::DeclaredLookup;
use crate::support::default_package;
use crate::support::install_library_package;
use crate::support::place_in_workspace_scripts;
use crate::support::upsert;

const BASE: &str = "\
t <- function(x) NULL
lapply <- function(X, FUN, ...) NULL
do.call <- function(what, args, quote = FALSE, envir = parent.frame()) NULL
match.fun <- function(FUN, descend = TRUE) NULL
get <- function(x, pos = -1L, envir = as.environment(pos), mode = \"any\", inherits = TRUE) NULL
toupper <- function(x) NULL
assign <- function(x, value, pos = -1, envir = as.environment(pos), inherits = FALSE, immediate = TRUE) NULL
sum <- function(..., na.rm = FALSE) NULL
paste <- function(..., sep = \" \", collapse = NULL, recycle0 = FALSE) NULL
attr <- function(x, which, exact = FALSE) NULL
list <- function(...) NULL
c <- function(...) NULL
";

const BASE_EXPORTS: &[&str] = &[
    "t",
    "lapply",
    "do.call",
    "match.fun",
    "get",
    "toupper",
    "assign",
    "sum",
    "paste",
    "attr",
    "list",
    "c",
];

#[derive(Clone, Copy, Debug)]
enum From {
    Mark(usize),
    Base(&'static str),
    Pkg,
}

#[derive(Clone, Copy, Debug)]
enum Query {
    Goto,
    References,
    Rename(&'static str),
    Hover,
}

#[derive(Clone, Copy, Debug)]
enum KnownGap {
    /// Item 2 of the declared function lookup plan: the function lookups a
    /// `MatchFun` or `GetFunction` declaration adds at an argument with
    /// proven placement. Today every reader sees only the ordinary reading
    /// of the argument: a value read of a bare name and nothing at a string.
    DeclaredLookup,
}

#[derive(Debug)]
struct Probe {
    from: From,
    query: Query,
    expected: &'static [&'static str],
    gap: Option<(KnownGap, &'static [&'static str])>,
}

fn probe(from: From, query: Query, expected: &'static [&'static str]) -> Probe {
    Probe {
        from,
        query,
        expected,
        gap: None,
    }
}

fn goto(from: From, expected: &'static [&'static str]) -> Probe {
    probe(from, Query::Goto, expected)
}

fn refs(from: From, expected: &'static [&'static str]) -> Probe {
    probe(from, Query::References, expected)
}

fn rename_to(from: From, name: &'static str, expected: &'static [&'static str]) -> Probe {
    probe(from, Query::Rename(name), expected)
}

fn hover(from: From, expected: &'static [&'static str]) -> Probe {
    probe(from, Query::Hover, expected)
}

impl Probe {
    fn today(mut self, gap: KnownGap, today: &'static [&'static str]) -> Self {
        self.gap = Some((gap, today));
        self
    }
}

const REFUSED: &[&str] = &["refused"];

#[test]
fn declared_lookups_at_arguments_for_navigation_and_rename() {
    let programs: Vec<(&str, Vec<Probe>)> = vec![
        // Hover and go-to-definition on the argument reach base `t()`. The
        // argument is one reference of each binding. Renaming the local
        // alone would change the function `lapply()` calls.
        ("^t <- 5; lapply(xs, ^t)", vec![
            goto(Mark(1), &["base:t"]).today(DeclaredLookup, &["^0"]),
            hover(Mark(1), &["t base"]).today(DeclaredLookup, &[]),
            refs(Mark(0), &["^0", "^1"]),
            refs(Base("t"), &["^1", "base:t"]).today(DeclaredLookup, &["base:t"]),
            rename_to(Mark(0), "g", REFUSED).today(DeclaredLookup, &["^0=>g", "^1=>g"]),
            rename_to(Mark(1), "g", REFUSED).today(DeclaredLookup, &["^0=>g", "^1=>g"]),
        ]),
        // A scalar string is not looked up through the spelling `f`, and
        // the string `"toupper"` is not followed.
        ("^f <- \"toupper\"; lapply(\"a\", ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Base("toupper"), &["base:toupper"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        ("^f <- function(x) x; lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        // Parentheses hide the symbol from `match.fun()`.
        ("^t <- 5; lapply(xs, (^t))", vec![
            goto(Mark(1), &["^0"]),
            refs(Base("t"), &["base:t"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        // A string names the binding, and rename rewrites it inside its
        // quotes.
        ("^f <- function() 1; do.call(^\"f\", list())", vec![
            goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
            refs(Mark(0), &["^0", "^1"]).today(DeclaredLookup, &["^0"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]).today(DeclaredLookup, &["^0=>g"]),
            rename_to(Mark(0), "a\"b", &["^0=>`a\"b`", "^1=>\"a\\\"b\""])
                .today(DeclaredLookup, &["^0=>`a\"b`"]),
            rename_to(Mark(1), "g", &["^0=>g", "^1=>\"g\""]).today(DeclaredLookup, REFUSED),
        ]),
        ("^f <- function() 1; do.call(^'f', list())", vec![
            rename_to(Mark(0), "g", &["^0=>g", "^1=>'g'"]).today(DeclaredLookup, &["^0=>g"]),
        ]),
        ("^f <- function(x) x; lapply(xs, (^\"f\"))", vec![goto(
            Mark(1),
            &["^0"],
        )
        .today(DeclaredLookup, &[])]),
        ("^f <- function() 1; do.call((^\"f\"), list())", vec![
            goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]).today(DeclaredLookup, &["^0=>g"]),
        ]),
        ("^f <- function() 1; do.call(^f, list())", vec![
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
        ]),
        // A raw string is a reference, but rename refuses rather than
        // leave it behind.
        ("^f <- function() 1; do.call(^r\"(f)\", list())", vec![
            goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
            refs(Mark(0), &["^0", "^1"]).today(DeclaredLookup, &["^0"]),
            rename_to(Mark(0), "g", REFUSED).today(DeclaredLookup, &["^0=>g"]),
        ]),
        // R gives `FUN` to `paste`, so the string is data.
        ("^f <- function(x) x; lapply(1, ^\"f\", FU = paste)", vec![
            goto(Mark(1), &[]),
            refs(Mark(0), &["^0"]),
        ]),
        (
            "^f <- function(x) x; base::lapply(FUN = ^\"f\", X = xs)",
            vec![
                goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
                refs(Mark(0), &["^0", "^1"]).today(DeclaredLookup, &["^0"]),
            ],
        ),
        // The pipe makes placement unproven, and in R the string is data
        // for `attr()`.
        ("^f <- function(x) x; xs |> lapply(attr, ^\"f\")", vec![
            goto(Mark(1), &[]),
            rename_to(Mark(0), "g", &["^0=>g"]),
        ]),
        (
            "library(magrittr); ^f <- function(x) x; xs %>% lapply(attr, ^\"f\")",
            vec![goto(Mark(1), &[]), rename_to(Mark(0), "g", &["^0=>g"])],
        ),
        // A local `lapply()` declares nothing. A possible one makes the
        // lookup possible, which navigation and rename follow. A bare call
        // skips a number and reaches base `lapply()`.
        (
            "lapply <- function(X, FUN) NULL; ^f <- function(x) x; lapply(xs, ^\"f\")",
            vec![goto(Mark(1), &[]), rename_to(Mark(0), "g", &["^0=>g"])],
        ),
        (
            "if (k) lapply <- function(X, FUN) NULL; ^f <- function(x) x; lapply(xs, ^\"f\")",
            vec![
                goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
                refs(Mark(0), &["^0", "^1"]).today(DeclaredLookup, &["^0"]),
                rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]).today(DeclaredLookup, &["^0=>g"]),
            ],
        ),
        (
            "lapply <- 1; ^f <- function(x) x; lapply(xs, ^\"f\")",
            vec![goto(Mark(1), &["^0"]).today(DeclaredLookup, &[])],
        ),
        // The fallback follows the ordinary value of the argument. A
        // function or a scalar string needs none.
        ("library(pkg); ^f <- function(x) x; lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Pkg, &["pkg:f"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        ("library(pkg); ^f <- \"toupper\"; lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Pkg, &["pkg:f"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        ("library(pkg); ^f <- 5; lapply(xs, ^f)", vec![
            goto(Mark(1), &["pkg:f"]).today(DeclaredLookup, &["^0"]),
            hover(Mark(1), &["f pkg"]).today(DeclaredLookup, &[]),
            refs(Pkg, &["^1", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "g", REFUSED).today(DeclaredLookup, &["^0=>g", "^1=>g"]),
        ]),
        // A vector of two strings is not a function name, so R's
        // `match.fun()` looks up the function `f` (checked in R 4.5.2).
        ("library(pkg); ^f <- c(\"a\", \"b\"); lapply(xs, ^f)", vec![
            goto(Mark(1), &["pkg:f"]).today(DeclaredLookup, &["^0"]),
            refs(Pkg, &["^1", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
        ]),
        // The function is preferred only when every returning alternative
        // needs the fallback and every candidate declares the lookup. Mixed
        // values join both answers.
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]).today(DeclaredLookup, &["^0", "^1"]),
                refs(Pkg, &["^2", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
                rename_to(Mark(0), "g", REFUSED)
                    .today(DeclaredLookup, &["^0=>g", "^1=>g", "^2=>g"]),
            ],
        ),
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- function(x) x; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]).today(DeclaredLookup, &["^0", "^1"]),
                refs(Pkg, &["^2", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
            ],
        ),
        // A conditional binding leaves `5 | "toupper"`: R calls `toupper()`
        // when `k` is false and `pkg::f()` when it is true.
        (
            "library(pkg); ^f <- \"toupper\"; if (k) ^f <- 5; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]).today(DeclaredLookup, &["^0", "^1"]),
                refs(Pkg, &["^2", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
                rename_to(Mark(0), "g", REFUSED)
                    .today(DeclaredLookup, &["^0=>g", "^1=>g", "^2=>g"]),
            ],
        ),
        // A character vector of unknown length may be scalar. In R 4.5.2,
        // `rep("toupper", n)` calls `toupper()` for `n = 1` and the outer
        // function for `n = 2`.
        (
            "library(pkg); ^f <- \"toupper\"; for (i in xs) ^f <- c(f, \"a\"); lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]).today(DeclaredLookup, &["^0", "^1"]),
                refs(Pkg, &["^2", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
            ],
        ),
        // An unknown value may be a function, so the function walk stops at
        // the local binding as it does for a call.
        ("library(pkg); ^f <- h(); lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Pkg, &["pkg:f"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
        ]),
        ("library(pkg); run <- function(^f) lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Pkg, &["pkg:f"]),
        ]),
        // `match.fun()` recovers the caller's spelling of a parameter and
        // looks it up from the caller's caller. Oak doesn't recover it: the
        // parameter's value is unknown, so lookup stops at the parameter.
        ("library(pkg); run <- function(^f) match.fun(^f)", vec![
            goto(Mark(1), &["^0"]),
        ]),
        // Called directly in a function, `match.fun()` evaluates
        // `substitute(f)` in the caller's frame, which gives the local value
        // 5, and R 4.5.2 fails with "'5' is not a function, character or
        // symbol" before looking anything up in `parent.frame(2)`. Only the
        // ordinary read happens. Item 2 publishes the `MatchFun` fallback
        // here all the same, which makes this a known gap to pin then: Oak
        // will reach the outer `f()`.
        (
            "^f <- function(x) \"outer\"; g <- function() { ^f <- 5; match.fun(^f) }",
            vec![goto(Mark(2), &["^1"])],
        ),
        // Two sites share the value lookup but not the convention.
        ("library(pkg); ^f <- 5; lapply(xs, ^f); g(^f)", vec![
            goto(Mark(1), &["pkg:f"]).today(DeclaredLookup, &["^0"]),
            goto(Mark(2), &["^0"]),
            refs(Pkg, &["^1", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
            refs(Mark(0), &["^0", "^1", "^2"]),
        ]),
        // The scalar-string decision reads only the ordinary value, the
        // local 5. The function walk then skips the enclosing string, which
        // is not a function. R 4.5.2 calls the outer function.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- \"toupper\"; \
                inner <- function() { ^f <- 5; lapply(1, ^f) } }",
            vec![
                goto(Mark(3), &["^0"]).today(DeclaredLookup, &["^2"]),
                refs(Mark(0), &["^0", "^3"]).today(DeclaredLookup, &["^0"]),
            ],
        ),
        // R 4.5.2 calls the outer function.
        (
            "^f <- function(x) x; run <- function() { ^f <- 5; lapply(xs, ^f) }",
            vec![
                goto(Mark(2), &["^0"]).today(DeclaredLookup, &["^1"]),
                refs(Mark(0), &["^0", "^2"]).today(DeclaredLookup, &["^0"]),
                rename_to(Mark(1), "g", &["^0=>g", "^1=>g", "^2=>g"])
                    .today(DeclaredLookup, &["^1=>g", "^2=>g"]),
            ],
        ),
        // The call head walks past the local number the same way. Unlike
        // the argument, it doesn't read the number, so renaming the number
        // leaves the call alone.
        (
            "^f <- function(x) x; run <- function() { ^f <- 5; ^f(2) }",
            vec![
                goto(Mark(2), &["^0"]),
                refs(Mark(0), &["^0", "^2"]),
                rename_to(Mark(1), "g", &["^1=>g"]),
            ],
        ),
        // The function lookup reaches base `assign()` past the dataset,
        // whose value read stays.
        (
            "library(front); lapply(xs, ^assign); ^assign('x', 1)",
            vec![
                goto(Mark(0), &["base:assign"]).today(DeclaredLookup, &[]),
                refs(Base("assign"), &["^0", "^1", "base:assign"])
                    .today(DeclaredLookup, &["^1", "base:assign"]),
            ],
        ),
        ("^assign <- 5; lapply(xs, ^assign)", vec![
            goto(Mark(1), &["base:assign"]).today(DeclaredLookup, &["^0"]),
            hover(Mark(1), &["assign base"]).today(DeclaredLookup, &[]),
        ]),
        // Call heads, with a string head spelled as an identifier.
        ("^f <- function() 1; ^f(); ^\"f\"(); (^f)()", vec![
            refs(Mark(0), &["^0", "^1", "^2", "^3"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g", "^2=>g", "^3=>g"]),
        ]),
        // `Get` declarations stay gated in item 2, so `get()` publishes
        // nothing. Item 3 decides its environment first.
        ("^x <- 1; get(^\"x\")", vec![goto(Mark(1), &[])]),
    ];
    for (code, probes) in programs {
        for (context, main, loader) in contexts(code) {
            check(&main, loader, &probes, &format!("{code} [{context}]"));
        }
    }
    // At file scope `substitute(sum)` gives the symbol, and `match.fun()`
    // looks up the function `sum` from the global environment. Inside a
    // function it gives the local value and R fails (see above).
    let file_scope: Vec<(&str, Vec<Probe>)> =
        vec![("^sum <- 5; match.fun(^sum)", vec![goto(Mark(1), &[
            "base:sum",
        ])
        .today(DeclaredLookup, &["^0"])])];
    for (code, probes) in file_scope {
        for (context, main, loader) in contexts(code) {
            if matches!(context, "file" | "sourced") {
                check(&main, loader, &probes, &format!("{code} [{context}]"));
            }
        }
    }
}

// Known gap: following a name computed from a string value. R reads the
// local `f` (the ordinary read), and `match.fun()` then looks up the
// function the string names, skipping the local string. In R 4.5.2 both
// programs call the outer function. Oak doesn't follow string values: the
// ordinary read is the only answer, today and after item 2, and the outer
// function is not a reference of the argument.
#[test]
fn a_string_value_naming_a_function_is_a_known_gap() {
    let programs: Vec<(&str, Vec<Probe>)> = vec![
        // R's function target: `pkg:f`. The ordinary read: `^0`.
        ("library(pkg); ^f <- \"f\"; lapply(xs, ^f)", vec![
            goto(Mark(1), &["^0"]),
            refs(Pkg, &["pkg:f"]),
        ]),
        // R's function target: `^0`. The ordinary read: `^1`.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- \"f\"; lapply(1, ^f) }",
            vec![goto(Mark(2), &["^1"]), refs(Mark(0), &["^0"])],
        ),
    ];
    for (code, probes) in programs {
        for (context, main, loader) in contexts(code) {
            check(&main, loader, &probes, &format!("{code} [{context}]"));
        }
    }
}

// The file's own scan decides the lookup: base `lapply()`, not the
// sourcing file's.
#[test]
fn a_sourcing_file_that_rebinds_lapply_keeps_the_files_own_lookup() {
    let code = "^f <- function(x) x; lapply(xs, ^\"f\")";
    let loader = "lapply <- function(X, FUN) NULL; source('main.R')";
    let probes = [
        goto(Mark(1), &["^0"]).today(DeclaredLookup, &[]),
        refs(Mark(0), &["^0", "^1"]).today(DeclaredLookup, &["^0"]),
    ];
    check(code, Some(loader.to_string()), &probes, code);
}

// Editing the local value changes the cursor and whole-file answers, in
// either query order.
#[test]
fn editing_the_value_changes_both_routes() {
    let code = |value: &str| format!("library(pkg); ^f <- {value}; lapply(xs, ^f)");
    let scalar = [
        goto(Mark(1), &["pkg:f"]).today(DeclaredLookup, &["^0"]),
        refs(Pkg, &["^1", "pkg:f"]).today(DeclaredLookup, &["pkg:f"]),
    ];
    let string = [goto(Mark(1), &["^0"]), refs(Pkg, &["pkg:f"])];
    for (first, second) in [("5", "\"toupper\""), ("\"toupper\"", "5")] {
        for reversed in [false, true] {
            let mut setup = Setup::new(&code(first), None);
            for value in [first, second] {
                if value == second {
                    setup.edit(&code(second));
                }
                let probes = if value == "5" { &scalar } else { &string };
                let order: Vec<_> = if reversed {
                    probes.iter().rev().collect()
                } else {
                    probes.iter().collect()
                };
                for probe in order {
                    setup.check(probe, &code(value));
                }
            }
        }
    }
}

fn contexts(code: &str) -> Vec<(&'static str, String, Option<String>)> {
    vec![
        ("file", code.to_string(), None),
        (
            "function",
            format!("outer <- function() {{ {code} }}"),
            None,
        ),
        (
            "nested",
            format!("outer <- function() {{ inner <- function() {{ {code} }} }}"),
            None,
        ),
        (
            "sourced",
            code.to_string(),
            Some("oak_before_source <- 1; source('main.R'); oak_after_source <- 2".to_string()),
        ),
    ]
}

fn check(code: &str, loader: Option<String>, probes: &[Probe], context: &str) {
    let setup = Setup::new(code, loader);
    for probe in probes {
        setup.check(probe, context);
    }
}

struct Setup {
    db: OakDatabase,
    main: File,
    marks: Vec<TextSize>,
    base: File,
    pkg: File,
    scripts: Vec<File>,
}

impl Setup {
    fn new(code: &str, loader: Option<String>) -> Self {
        let mut db = OakDatabase::new();
        let base = install_library_package(&mut db, "base", BASE_EXPORTS, "base.R", BASE);
        let pkg = install_library_package(&mut db, "pkg", &["f"], "pkg.R", "f <- function(x) x\n");
        install_library_package(&mut db, "front", &[], "front.R", "");
        install_library_package(
            &mut db,
            "magrittr",
            &["%>%"],
            "magrittr.R",
            "`%>%` <- function(lhs, rhs) NULL\n",
        );
        let Some(front) = default_package(&db, "front") else {
            panic!("Missing front package")
        };
        front.set_lazy_data(&mut db, vec![String::from("assign")]);
        let (text, marks) = strip_markers(code);
        let main = upsert(&mut db, "main.R", &text);
        let mut scripts = vec![main];
        if let Some(loader) = loader {
            scripts.push(upsert(&mut db, "loader.R", &loader));
        }
        place_in_workspace_scripts(&mut db, scripts.clone());
        Self {
            db,
            main,
            marks,
            base,
            pkg,
            scripts,
        }
    }

    fn edit(&mut self, code: &str) {
        let (text, marks) = strip_markers(code);
        self.main = upsert(&mut self.db, "main.R", &text);
        self.scripts[0] = self.main;
        self.marks = marks;
    }

    fn check(&self, probe: &Probe, context: &str) {
        let db = &self.db;
        let (file, offset) = match probe.from {
            Mark(index) => (self.main, self.marks[index]),
            Base(name) => {
                let Some(offset) = definition_offset(db, self.base, name) else {
                    panic!("Missing base definition of {name}")
                };
                (self.base, offset)
            },
            Pkg => (self.pkg, TextSize::from(0)),
        };
        let mut actual: Vec<String> = match probe.query {
            Query::Goto => goto_definition(db, file, offset)
                .into_iter()
                .map(|target| self.label(target.file, target.focus_range))
                .collect(),
            Query::References => find_references(db, file, offset, true)
                .into_iter()
                .map(|reference| self.label(reference.file, reference.range))
                .collect(),
            Query::Rename(name) => match rename(db, file, offset, name) {
                Ok(edits) => edits
                    .into_iter()
                    .map(|edit| format!("{}=>{}", self.label(edit.file, edit.range), edit.new_text))
                    .collect(),
                Err(_) => vec!["refused".to_string()],
            },
            Query::Hover => static_hover(db, file, offset)
                .map(|hover| {
                    let owner = match hover.documentation.owner() {
                        BindingOwner::Packages(packages) => packages.join(","),
                        BindingOwner::UserCode => "user".to_string(),
                        other => format!("{other:?}"),
                    };
                    format!("{} {owner}", hover.topic.name)
                })
                .into_iter()
                .collect(),
        };
        actual.sort();
        let sorted = |answer: &[&str]| {
            let mut answer: Vec<String> = answer.iter().map(|item| item.to_string()).collect();
            answer.sort();
            answer
        };
        let expected = sorted(probe.expected);
        let query = format!("{:?} at {:?}", probe.query, probe.from);
        let pinned = match probe.gap {
            Some((_, today)) => {
                let today = sorted(today);
                assert_ne!((context, &query, &today), (context, &query, &expected));
                today
            },
            None => expected,
        };
        assert_eq!((context, &query, actual), (context, &query, pinned));
    }

    /// `^k` for a marked site, `base:name` and `pkg:f` for a package
    /// definition, otherwise the file and offset.
    fn label(&self, file: File, range: TextRange) -> String {
        let db = &self.db;
        if file == self.main {
            if let Some(index) = self.marks.iter().position(|&mark| mark == range.start()) {
                return format!("^{index}");
            }
        }
        let text = file.source_text(db);
        let name = &text[usize::from(range.start())..usize::from(range.end())];
        if file == self.base && definition_offset(db, file, name) == Some(range.start()) {
            return format!("base:{name}");
        }
        if file == self.pkg && range.start() == TextSize::from(0) {
            return format!("pkg:{name}");
        }
        let index = self.scripts.iter().position(|&script| script == file);
        format!("{index:?}@{:?}", range.start())
    }
}

fn definition_offset(db: &OakDatabase, file: File, name: &str) -> Option<TextSize> {
    let text = file.source_text(db);
    let start = if text.starts_with(&format!("{name} <- ")) {
        Some(0)
    } else {
        text.find(&format!("\n{name} <- ")).map(|start| start + 1)
    };
    start.map(|start| TextSize::from(start as u32))
}

fn strip_markers(code: &str) -> (String, Vec<TextSize>) {
    let mut text = String::new();
    let mut marks = Vec::new();
    for ch in code.chars() {
        if ch == '^' {
            marks.push(TextSize::of(text.as_str()));
        } else {
            text.push(ch);
        }
    }
    (text, marks)
}
