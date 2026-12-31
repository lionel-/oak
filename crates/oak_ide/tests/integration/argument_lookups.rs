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

use std::cmp::Reverse;
use std::ops::Range;

use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::lookup_counts;
use oak_db::reset_lookup_counts;
use oak_db::File;
use oak_db::OakDatabase;
use oak_db::SupplierEvidence;
use oak_ide::documentation_target;
use oak_ide::find_references;
use oak_ide::goto_definition;
use oak_ide::rename;
use oak_ide::static_hover;
use oak_ide::type_hover;
use oak_ide::BindingOwner;
use oak_semantic::ResolvedName;
use oak_semantic::Resolver;

use self::From::Base;
use self::From::Mark;
use self::From::Pkg;
use self::KnownGap::CharacterOnlyAttach;
use self::KnownGap::DirectMatchFun;
use self::KnownGap::DirectMatchFunString;
use self::KnownGap::DoCallEnvir;
use self::KnownGap::GetterFirstName;
use self::KnownGap::InheritedFrameFunction;
use self::KnownGap::KroneckerFrame;
use self::KnownGap::NullFunction;
use self::KnownGap::OuterProduct;
use self::KnownGap::ParenthesizedGetter;
use self::KnownGap::ReboundOperator;
use self::KnownGap::RejectedPartialNames;
use self::KnownGap::SetterOnly;
use self::KnownGap::UncoveredSkipOverRefusal;
use self::KnownGap::UnrecognizedOperator;
use self::KnownGap::VectorizeFrame;
use crate::support::default_package;
use crate::support::edited_text;
use crate::support::install_library_package;
use crate::support::install_library_package_files;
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
choose <- function(n, k) NULL
globalenv <- function() NULL
environment <- function(fun = NULL) NULL
kronecker <- function(X, Y, FUN = \"*\", make.dimnames = FALSE, ...) NULL
Vectorize <- function(FUN, vectorize.args = arg.names, SIMPLIFY = TRUE, USE.NAMES = TRUE) NULL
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
    "choose",
    "globalenv",
    "environment",
    "kronecker",
    "Vectorize",
    "outer",
    "tapply",
    "vapply",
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
    /// Called directly in a function, `match.fun(f)` evaluates
    /// `substitute(f)` in the caller's frame, which gives the value of a
    /// local `f`. When that value is not a function or a string, R 4.5.2
    /// stops with "'5' is not a function, character or symbol" before it
    /// searches any frame. `MatchFun` describes `match.fun()` as called by a
    /// mapper such as `lapply()`, so Oak looks the function up anyway.
    DirectMatchFun,
    /// In `f()`, a direct call to `match.fun("g")` starts the lookup in
    /// the caller of `f()`. Oak starts in `f()`, as `lapply(1, "g")` does,
    /// so renaming a local `g` also changes the string.
    DirectMatchFunString,
    /// `base::outer(2, 3, FUN = "*")` multiplies without looking up `"*"`.
    /// Oak links the string to the user's `*` function. Renaming it to `g`
    /// changes the string to `"g"`, so `outer()` calls `g()` instead.
    OuterProduct,
    /// In `lapply(FUN = g, h)[2] <- 1`, R drops the name `FUN` when it
    /// calls `lapply()`, so `g` supplies `X` and `h` supplies `FUN`.
    /// Oak keeps the name and links the local value of `g` to an unrelated
    /// outer function `g()`.
    GetterFirstName,
    /// In `(lapply(FUN = g, h))[2] <- 1`, R drops the name `FUN` when it
    /// calls `lapply()`, before it needs the setter `` `(<-`() ``, which
    /// base doesn't define. Oak misses the assignment through parentheses
    /// and links `g` to the outer `g()` even with forwarded `...`.
    ParenthesizedGetter,
    /// In `` `<-`(lapply(x, FUN = "g"), 1) ``, base assignment calls the
    /// setter `` `lapply<-`() ``, not `lapply()`. Without forwarded `...`,
    /// Oak applies the declaration for `lapply()` and links `"g"` to `g()`.
    SetterOnly,
    /// Oak misses the assignment when the operator's name contains an
    /// escape, as in `` `\x3c-`(lapply(x, FUN = "g"), 1) ``, or when
    /// `set()` calls the operator through the alias `` set <- `<-` ``.
    /// R looks for the setter `` `lapply<-`() ``, not `lapply()`.
    /// Oak links `"g"` to `g()` even with forwarded `...`.
    UnrecognizedOperator,
    /// The user's `` `<-`() `` returns its first argument, so
    /// `` `<-`(lapply(x, FUN = "g", ...), 1) `` calls `lapply()`.
    /// With forwarded `...`, Oak treats the call as an assignment and
    /// leaves `"g"` unlinked.
    ReboundOperator,
    /// `base::tapply()` skips `match.fun()` when `FUN` is `NULL`. Its
    /// declaration applies `MatchFun()` unconditionally, so Oak looks past
    /// the local `width <- NULL` and links `width` to the outer `width()`.
    NullFunction,
    /// The sourcing file defines `environment()` to return `globalenv()`,
    /// so `do.call()` can't find the local `target()`. The scan doesn't
    /// inherit that definition and links `"target"` to the local function.
    InheritedFrameFunction,
    /// In `do.call(what = "g", args = list(), envir = environment(),
    /// q = TRUE, qu = FALSE, ...)`, both `q` and `qu` abbreviate `quote`.
    /// If `...` supplies `quote` by its full name, both are unused. R
    /// rejects the call either way, but Oak detects this only without dots
    /// (see `ArgumentMap::is_rejected()`).
    RejectedPartialNames,
    /// `base::kronecker()` calls `.kronecker()`, which passes `FUN` to
    /// `outer()`, whose `match.fun()` looks a string up from `.kronecker()`'s
    /// frame, enclosed by namespace:base and then the global environment.
    /// R 4.5.2 never finds a function local to the caller: it selects base's
    /// function of that name, or a global one. Oak builds no namespace or
    /// global lookup walk, so it records no lookup: the string links to
    /// nothing, and renaming a global `g` leaves the string behind.
    KroneckerFrame,
    /// `base::Vectorize()` reads the formals of a string's function with
    /// `formals()`, from its own frame, enclosed by namespace:base and then
    /// the global environment. As for `KroneckerFrame`, R 4.5.2 selects base's
    /// function or a global one, and Oak records no lookup.
    VectorizeFrame,
    /// `do.call()` looks a string up in its `envir`. With
    /// `envir = globalenv()` inside a function, that is not the caller's
    /// frame: R 4.5.2 calls a global `g` past a local one. Oak builds no
    /// global lookup walk, so it records no lookup: the string links to
    /// nothing, and renaming the global `g` leaves the string behind.
    DoCallEnvir,
    /// `library(nm, character.only = TRUE)` and its `require()` form attach a
    /// package Oak can't name. Neither the value walk nor the function walk
    /// records a gap for it: only the file-level checks do
    /// (`File::unknown_names_complete()` and
    /// `SemanticIndex::has_dynamic_attach()`). The function lookup then has
    /// no supplier on the modeled paths, so navigation falls back to the
    /// read. The attach may supply the function, so navigation should prefer
    /// the function lookup and show no site.
    CharacterOnlyAttach,
    /// When the function lookup reports a write that can hide a function,
    /// rename checks every write the lookup skips, in any frame, against the
    /// argument's read, even one that can't hide a function. Leaving such a
    /// write behind is harmless in R, so the rename should go ahead. Telling
    /// the writes apart needs every masking write of the walk, and its
    /// per-frame state keeps only one.
    UncoveredSkipOverRefusal,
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

/// A possible lookup of `'target'` (`^1`) that reaches `target <-` (`^0`).
fn helper_lookup() -> Vec<Probe> {
    vec![
        goto(Mark(1), &["^0"]),
        refs(Mark(0), &["^0", "^1"]),
        rename_to(Mark(0), "g", &["^0=>g", "^1=>'g'"]),
        rename_to(Mark(1), "g", &["^0=>g", "^1=>'g'"]),
    ]
}

#[test]
fn declared_lookups_at_arguments_for_navigation_and_rename() {
    let programs: Vec<(&str, Vec<Probe>)> = vec![
        // Hover and go-to-definition on the argument reach base `t()`. The
        // argument is one reference of each binding. Renaming the local
        // alone would change the function `lapply()` calls.
        ("^t <- 5; lapply(xs, ^t)", vec![
            goto(Mark(1), &["base:t"]),
            hover(Mark(1), &["t base"]),
            refs(Mark(0), &["^0", "^1"]),
            refs(Base("t"), &["^1", "base:t"]),
            rename_to(Mark(0), "g", REFUSED),
            rename_to(Mark(1), "g", REFUSED),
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
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]),
            rename_to(Mark(0), "a\"b", &["^0=>`a\"b`", "^1=>\"a\\\"b\""]),
            rename_to(Mark(1), "g", &["^0=>g", "^1=>\"g\""]),
        ]),
        ("^f <- function() 1; do.call(^'f', list())", vec![
            rename_to(Mark(0), "g", &["^0=>g", "^1=>'g'"]),
        ]),
        ("^f <- function(x) x; lapply(xs, (^\"f\"))", vec![goto(
            Mark(1),
            &["^0"],
        )]),
        ("^f <- function() 1; do.call((^\"f\"), list())", vec![
            goto(Mark(1), &["^0"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]),
        ]),
        ("^f <- function() 1; do.call(^f, list())", vec![
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
        ]),
        // A raw string is a reference, but rename refuses rather than
        // leave it behind.
        ("^f <- function() 1; do.call(^r\"(f)\", list())", vec![
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "g", REFUSED),
        ]),
        // R gives `FUN` to `paste`, so the string is data.
        ("^f <- function(x) x; lapply(1, ^\"f\", FU = paste)", vec![
            goto(Mark(1), &[]),
            refs(Mark(0), &["^0"]),
        ]),
        (
            "^f <- function(x) x; base::lapply(FUN = ^\"f\", X = xs)",
            vec![goto(Mark(1), &["^0"]), refs(Mark(0), &["^0", "^1"])],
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
                goto(Mark(1), &["^0"]),
                refs(Mark(0), &["^0", "^1"]),
                rename_to(Mark(0), "g", &["^0=>g", "^1=>\"g\""]),
            ],
        ),
        (
            "lapply <- 1; ^f <- function(x) x; lapply(xs, ^\"f\")",
            vec![goto(Mark(1), &["^0"])],
        ),
        // One evaluation of `run()` calls base `lapply()`, which looks the
        // string up, and the other calls a function without a declaration.
        // The lookup is possible, from either end.
        (
            "^target <- function(x) x; lapply <- function(X, FUN) NULL; \
                run <- function() lapply(1, ^'target'); run(); lapply <- 1L; run()",
            helper_lookup(),
        ),
        (
            "^target <- function(x) x; lapply <- 1L; \
                run <- function() lapply(1, ^'target'); run(); \
                lapply <- function(X, FUN) NULL; run()",
            helper_lookup(),
        ),
        (
            "^target <- function(x) x; run <- function() lapply(1, ^'target'); \
                run(); library(mask); run()",
            helper_lookup(),
        ),
        // `environment()` selects the frame of `run()`. Lookup starts
        // there and reaches `target` in the enclosing global frame.
        (
            "^target <- function(x) x; do.call <- function(what, args, envir) NULL; \
                run <- function() do.call(^'target', list(1), envir = environment()); \
                run(); do.call <- 1L; run()",
            helper_lookup(),
        ),
        // Controls: every evaluation calls `mask::lapply()`, or none runs
        // after the attach.
        (
            "^target <- function(x) x; run <- function() lapply(1, ^'target'); \
                library(mask); run()",
            vec![
                goto(Mark(1), &[]),
                refs(Mark(0), &["^0"]),
                rename_to(Mark(0), "g", &["^0=>g"]),
            ],
        ),
        (
            "^target <- function(x) x; run <- function() lapply(1, ^'target'); library(mask)",
            vec![
                goto(Mark(1), &[]),
                refs(Mark(0), &["^0"]),
                rename_to(Mark(0), "g", &["^0=>g"]),
            ],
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
            goto(Mark(1), &["pkg:f"]),
            hover(Mark(1), &["f pkg"]),
            refs(Pkg, &["^1", "pkg:f"]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "g", REFUSED),
        ]),
        // A vector of two strings is not a function name, so R's
        // `match.fun()` looks up the function `f` (checked in R 4.5.2).
        ("library(pkg); ^f <- c(\"a\", \"b\"); lapply(xs, ^f)", vec![
            goto(Mark(1), &["pkg:f"]),
            refs(Pkg, &["^1", "pkg:f"]),
        ]),
        // The function is preferred only when every returning alternative
        // needs the fallback and every candidate declares the lookup. Mixed
        // values join both answers.
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]),
                refs(Pkg, &["^2", "pkg:f"]),
                rename_to(Mark(0), "g", REFUSED),
            ],
        ),
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- function(x) x; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]),
                refs(Pkg, &["^2", "pkg:f"]),
            ],
        ),
        // A conditional binding leaves `5 | "toupper"`: R calls `toupper()`
        // when `k` is false and `pkg::f()` when it is true.
        (
            "library(pkg); ^f <- \"toupper\"; if (k) ^f <- 5; lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]),
                refs(Pkg, &["^2", "pkg:f"]),
                rename_to(Mark(0), "g", REFUSED),
            ],
        ),
        // A character vector of unknown length may be scalar. In R 4.5.2,
        // `rep("toupper", n)` calls `toupper()` for `n = 1` and the outer
        // function for `n = 2`.
        (
            "library(pkg); ^f <- \"toupper\"; for (i in xs) ^f <- c(f, \"a\"); lapply(xs, ^f)",
            vec![
                goto(Mark(2), &["^0", "^1", "pkg:f"]),
                refs(Pkg, &["^2", "pkg:f"]),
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
        // R reads the local 5 and fails, so only the ordinary read
        // happens.
        (
            "^f <- function(x) \"outer\"; g <- function() { ^f <- 5; match.fun(^f) }",
            vec![goto(Mark(2), &["^1"]).today(DirectMatchFun, &["^0"])],
        ),
        // Two sites share the value lookup but not the convention.
        ("library(pkg); ^f <- 5; lapply(xs, ^f); g(^f)", vec![
            goto(Mark(1), &["pkg:f"]),
            goto(Mark(2), &["^0"]),
            refs(Pkg, &["^1", "pkg:f"]),
            refs(Mark(0), &["^0", "^1", "^2"]),
        ]),
        // A later binding may replace `lapply()` before `run()` runs. With
        // `flag` true R returns 5, otherwise it calls the outer `f()`: the
        // lookup is possible, so the argument navigates to both.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- 5; lapply(1, ^f) }; \
                if (flag) lapply <- function(X, FUN) FUN",
            vec![
                goto(Mark(2), &["^0", "^1"]),
                refs(Mark(0), &["^0", "^2"]),
                rename_to(Mark(1), "g", &["^0=>g", "^1=>g", "^2=>g"]),
            ],
        ),
        // The bare-call analogue keeps D's answers: renaming either function
        // or the call refuses, because the call skips `f <- 5` where it hides
        // the inner function, and renaming the number alone edits only it.
        (
            "^f <- function(x) \"outer\"; run <- function() { \
                if (k) ^f <- 5 else ^f <- function(x) \"inner\"; ^f(1) }",
            vec![
                rename_to(Mark(0), "g", REFUSED),
                rename_to(Mark(1), "g", &["^1=>g"]),
                rename_to(Mark(2), "g", REFUSED),
                rename_to(Mark(3), "g", REFUSED),
            ],
        ),
        // No function named `zz` exists, so the function lookup has no
        // supplier: navigation keeps the value. R 4.5.2 stops ("object 'zz'
        // of mode 'function' was not found"). Renaming `zz` to `t` would make
        // the lookup find base `t()`, so rename refuses.
        ("^zz <- 5; lapply(1, ^zz)", vec![
            goto(Mark(1), &["^0"]),
            hover(Mark(1), &[]),
            refs(Mark(0), &["^0", "^1"]),
            rename_to(Mark(0), "t", REFUSED),
            rename_to(Mark(1), "t", REFUSED),
        ]),
        // Both reads of `f` share one lookup, so the bulk route shares their
        // answer and type. Each occurrence still decides on its own: the
        // first call's lookup is definite, so it prefers the function, and
        // the second may call the local `lapply()`, so it joins.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- 5; lapply(1, ^f); \
                if (k) lapply <- function(X, FUN) X; lapply(1, ^f) }",
            vec![
                goto(Mark(2), &["^0"]),
                goto(Mark(3), &["^0", "^1"]),
                refs(Mark(0), &["^0", "^2", "^3"]),
                refs(Mark(1), &["^1", "^2", "^3"]),
                rename_to(Mark(2), "g", &["^0=>g", "^1=>g", "^2=>g", "^3=>g"]),
            ],
        ),
        // Rename refuses either way: the function lookup has no site.
        (
            "^zz <- 5; library(nm, character.only = TRUE); lapply(1, ^zz)",
            vec![
                goto(Mark(1), &[]).today(CharacterOnlyAttach, &["^0"]),
                rename_to(Mark(1), "t", REFUSED),
            ],
        ),
        (
            "^zz <- 5; require(nm, character.only = TRUE); lapply(1, ^zz)",
            vec![
                goto(Mark(1), &[]).today(CharacterOnlyAttach, &["^0"]),
                rename_to(Mark(1), "t", REFUSED),
            ],
        ),
        // b1: R 4.5.2 calls the outer function when `k` is true and the
        // inner one otherwise, before and after renaming every `f` but
        // `f <- 1`, which `match.fun()` skips in `mid()` either way. Rename
        // refuses today, citing `f <- 1`.
        (
            "^f <- function(x) \"outer\"; mid <- function() { ^f <- 1; run <- function() { \
                if (k) ^f <- 5 else ^f <- function(x) \"inner\"; lapply(1, ^f) } }",
            vec![
                rename_to(Mark(4), "g", &["^0=>g", "^2=>g", "^3=>g", "^4=>g"])
                    .today(UncoveredSkipOverRefusal, REFUSED),
                rename_to(Mark(0), "g", &["^0=>g", "^2=>g", "^3=>g", "^4=>g"])
                    .today(UncoveredSkipOverRefusal, REFUSED),
                rename_to(Mark(1), "g", &["^1=>g"]),
            ],
        ),
        // b5: no frame holds both a function and a non-function, so no
        // write can hide a function and rename leaves `f <- 1` behind, which
        // R 4.5.2 skips either way: it calls the outer function.
        (
            "^f <- function(x) \"outer\"; mid <- function() { ^f <- 1; \
                run <- function() { ^f <- 5; lapply(1, ^f) } }",
            vec![
                rename_to(Mark(3), "g", &["^0=>g", "^2=>g", "^3=>g"]),
                rename_to(Mark(1), "g", &["^1=>g"]),
            ],
        ),
        // The bare-call counterpart keeps D's answers. The call skips the
        // number and finds no function, so it links to no binding: renaming
        // the number edits it alone, and the call still reads `zz`. From the
        // call, rename refuses because nothing binds a function `zz`.
        ("^zz <- 5; ^zz(1)", vec![
            goto(Mark(1), &[]),
            refs(Mark(0), &["^0"]),
            rename_to(Mark(0), "t", &["^0=>t"]),
            rename_to(Mark(1), "t", REFUSED),
        ]),
        // The scalar-string decision reads only the ordinary value, the
        // local 5. The function walk then skips the enclosing string, which
        // is not a function. R 4.5.2 calls the outer function.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- \"toupper\"; \
                inner <- function() { ^f <- 5; lapply(1, ^f) } }",
            vec![goto(Mark(3), &["^0"]), refs(Mark(0), &["^0", "^3"])],
        ),
        // R 4.5.2 calls the outer function.
        (
            "^f <- function(x) x; run <- function() { ^f <- 5; lapply(xs, ^f) }",
            vec![
                goto(Mark(2), &["^0"]),
                refs(Mark(0), &["^0", "^2"]),
                rename_to(Mark(1), "g", &["^0=>g", "^1=>g", "^2=>g"]),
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
                goto(Mark(0), &["base:assign"]),
                refs(Base("assign"), &["^0", "^1", "base:assign"]),
            ],
        ),
        ("^assign <- 5; lapply(xs, ^assign)", vec![
            goto(Mark(1), &["base:assign"]),
            hover(Mark(1), &["assign base"]),
        ]),
        // Call heads, with a string head spelled as an identifier.
        ("^f <- function() 1; ^f(); ^\"f\"(); (^f)()", vec![
            refs(Mark(0), &["^0", "^1", "^2", "^3"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g", "^2=>g", "^3=>g"]),
        ]),
        // R finds no `g` (R 4.5.2: "object 'g' of mode 'function' was not
        // found"): it never searches the caller's frames. Oak records no
        // lookup from base's namespace, so the string links to nothing.
        (
            "run <- function() { ^g <- function(x, y) x; base::kronecker(1, 2, ^\"g\") }",
            vec![
                goto(Mark(1), &[]),
                rename_to(Mark(1), "h", REFUSED),
                rename_to(Mark(0), "h", &["^0=>h"]),
            ],
        ),
        // `formals()` looks the string up from `Vectorize()`'s frame,
        // enclosed by namespace:base, so R 4.5.2 selects base `assign()`.
        // Oak records no lookup from the namespace, so the string gives
        // nothing.
        ("base::Vectorize(^\"assign\")", vec![
            hover(Mark(0), &["assign base"]).today(VectorizeFrame, &[]),
            goto(Mark(0), &["base:assign"]).today(VectorizeFrame, &[]),
            refs(Mark(0), &["^0", "base:assign"]).today(VectorizeFrame, &[]),
            refs(Base("assign"), &["^0", "base:assign"]).today(VectorizeFrame, &["base:assign"]),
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
    // A global `choose` or `g` must be a global binding, so these programs
    // run at file scope and sourced only.
    let file_scope: Vec<(&str, Vec<Probe>)> = vec![
        ("^sum <- 5; match.fun(^sum)", vec![goto(Mark(1), &[
            "base:sum",
        ])]),
        // With a global and a local `choose`, R 4.5.2 gives 3 from both:
        // the string selects base `choose()`. Renaming either binding
        // edits it alone.
        (
            "^choose <- function(n, k) 44; \
                run <- function() { ^choose <- function(n, k) 66; base::kronecker(3, 2, ^\"choose\") }",
            vec![
                goto(Mark(2), &["base:choose"]).today(KroneckerFrame, &[]),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(0), "h", &["^0=>h"]),
            ],
        ),
        (
            "^choose <- function(n, k) 44; \
                run <- function() { ^choose <- function(n, k) 66; base::Vectorize(^\"choose\")(3, 2) }",
            vec![
                goto(Mark(2), &["base:choose"]).today(VectorizeFrame, &[]),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(0), "h", &["^0=>h"]),
            ],
        ),
        // `do.call()` looks up from its `envir`. R 4.5.2 gives 66 from the
        // caller's frame (the default and `environment()`) and 44 from
        // `globalenv()`. An environment Oak can't identify withholds the
        // lookup.
        (
            "^choose <- function(n, k) 44; \
                run <- function() { ^choose <- function(n, k) 66; do.call(^\"choose\", list(3, 2)) }",
            vec![goto(Mark(2), &["^1"])],
        ),
        (
            "^choose <- function(n, k) 44; \
                run <- function() { ^choose <- function(n, k) 66; do.call(^\"choose\", list(3, 2), envir = environment()) }",
            vec![goto(Mark(2), &["^1"])],
        ),
        // R reads the global `choose`. Oak withholds the lookup, so nothing
        // links the string, and renaming the global edits it alone: R 4.5.2
        // then continues past the global environment and silently selects
        // base `choose()`, giving 3 instead of 44. A lookup Oak withholds may
        // read this binding, so the rename should edit the string too (or
        // refuse). The local is never read, so renaming it alone is right.
        // From the string, rename should edit the global and the string; it
        // refuses today, which is safe.
        (
            "^choose <- function(n, k) 44; \
                run <- function() { ^choose <- function(n, k) 66; do.call(^\"choose\", list(3, 2), envir = globalenv()) }",
            vec![
                goto(Mark(2), &["^0"]).today(DoCallEnvir, &[]),
                rename_to(Mark(0), "h", &["^0=>h", "^2=>\"h\""]).today(DoCallEnvir, &["^0=>h"]),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(2), "h", &["^0=>h", "^2=>\"h\""]).today(DoCallEnvir, REFUSED),
            ],
        ),
        (
            "^choose <- function(n, k) 44; \
                run <- function(e) { ^choose <- function(n, k) 66; do.call(^\"choose\", list(3, 2), envir = e) }",
            vec![goto(Mark(2), &[])],
        ),
        (
            "^choose <- function(n, k) 44; do.call(^\"choose\", list(3, 2), envir = globalenv())",
            vec![goto(Mark(1), &["^0"])],
        ),
        // With a global `g`, R 4.5.2 calls it from the string, so a rename
        // must edit both or neither. Oak records no lookup, so the string
        // links to nothing and renaming the global `g` leaves it behind.
        (
            "^g <- function(x, y) \"global\"; \
                run <- function() { ^g <- function(x, y) x; base::kronecker(1, 2, ^\"g\") }",
            vec![
                goto(Mark(2), &["^0"]).today(KroneckerFrame, &[]),
                rename_to(Mark(2), "h", &["^0=>h", "^2=>\"h\""]).today(KroneckerFrame, REFUSED),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(0), "h", &["^0=>h", "^2=>\"h\""]).today(KroneckerFrame, &["^0=>h"]),
            ],
        ),
        (
            "^g <- function(x) \"global\"; run <- function() { ^g <- function(x) \"local\"; base::Vectorize(^\"g\") }",
            vec![
                goto(Mark(2), &["^0"]).today(VectorizeFrame, &[]),
                rename_to(Mark(2), "h", &["^0=>h", "^2=>\"h\""]).today(VectorizeFrame, REFUSED),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(0), "h", &["^0=>h", "^2=>\"h\""]).today(VectorizeFrame, &["^0=>h"]),
            ],
        ),
        // Only a global `g`: R 4.5.2 calls it. Renaming the global edits it
        // alone and leaves `"g"` behind, an incomplete edit after which R
        // finds no `g` ("object 'g' of mode 'function' was not found"). It
        // should edit the string too (or refuse). From the string it refuses, which is
        // safe; it should edit both.
        (
            "^g <- function(x, y) \"global g\"; base::Vectorize(^\"g\")",
            vec![
                goto(Mark(1), &["^0"]).today(VectorizeFrame, &[]),
                rename_to(Mark(0), "h", &["^0=>h", "^1=>\"h\""]).today(VectorizeFrame, &["^0=>h"]),
                rename_to(Mark(1), "h", &["^0=>h", "^1=>\"h\""]).today(VectorizeFrame, REFUSED),
            ],
        ),
        // R 4.5.2 calls the global `g`, looked up in `envir`.
        (
            "^g <- function(x) \"global\"; run <- function() { ^g <- function(x) \"local\"; do.call(^\"g\", list(1), envir = globalenv()) }",
            vec![
                goto(Mark(2), &["^0"]).today(DoCallEnvir, &[]),
                rename_to(Mark(2), "h", &["^0=>h", "^2=>\"h\""]).today(DoCallEnvir, REFUSED),
                rename_to(Mark(1), "h", &["^1=>h"]),
                rename_to(Mark(0), "h", &["^0=>h", "^2=>\"h\""]).today(DoCallEnvir, &["^0=>h"]),
            ],
        ),
        // Controls: `do.call()` looks the string up in its `envir`. The
        // default `parent.frame()` and `environment()` supplied at the call
        // are both the caller's frame, so R 4.5.2 calls the local `g`.
        (
            "^g <- function(x) \"global\"; run <- function() { ^g <- function(x) \"local\"; do.call(^\"g\", list(1)) }",
            vec![
                goto(Mark(2), &["^1"]),
                rename_to(Mark(2), "h", &["^1=>h", "^2=>\"h\""]),
                rename_to(Mark(1), "h", &["^1=>h", "^2=>\"h\""]),
                rename_to(Mark(0), "h", &["^0=>h"]),
            ],
        ),
        (
            "^g <- function(x) \"global\"; run <- function() { ^g <- function(x) \"local\"; do.call(^\"g\", list(1), envir = environment()) }",
            vec![
                goto(Mark(2), &["^1"]),
                rename_to(Mark(2), "h", &["^1=>h", "^2=>\"h\""]),
                rename_to(Mark(1), "h", &["^1=>h", "^2=>\"h\""]),
                rename_to(Mark(0), "h", &["^0=>h"]),
            ],
        ),
        // At top level the global environment is the caller's frame, and R
        // 4.5.2 calls the global `g`.
        (
            "^g <- function(x) \"global\"; do.call(^\"g\", list(1), envir = globalenv())",
            vec![
                goto(Mark(1), &["^0"]),
                rename_to(Mark(1), "h", &["^0=>h", "^1=>\"h\""]),
                rename_to(Mark(0), "h", &["^0=>h", "^1=>\"h\""]),
            ],
        ),
    ];
    for (code, probes) in file_scope {
        for (context, main, loader) in contexts(code) {
            if matches!(context, "file" | "sourced") {
                check(&main, loader, &probes, &format!("{code} [{context}]"));
            }
        }
    }
}

/// Three spellings of `...` that R expands in a call to a closure.
const DOTS: [&str; 3] = ["...", "`...`", "`\\x2e..`"];

/// In `lapply(xs, FUN = "target", ...)`, the string names the function
/// whenever the call succeeds. If the dots contain `FUN` too, R rejects the
/// call.
#[test]
fn function_lookups_beside_forwarded_dots() {
    let program =
        |call: &str| format!("^target <- function(x) x; f <- function(...) lapply(xs, {call})");
    let check_all = |call: &str, probes: Vec<Probe>| {
        for (context, main, loader) in contexts(&program(call)) {
            check(&main, loader, &probes, &format!("{call} [{context}]"));
        }
    };
    let bare_lookup = || {
        vec![
            goto(Mark(1), &["^0"]),
            refs(Mark(0), &["^0", "^1"]),
            refs(Mark(1), &["^0", "^1"]),
            rename_to(Mark(0), "g", &["^0=>g", "^1=>g"]),
            rename_to(Mark(1), "g", &["^0=>g", "^1=>g"]),
        ]
    };
    check_all("FUN = ^'target'", helper_lookup());
    check_all("FUN = ^target", bare_lookup());
    for dots in DOTS {
        check_all(&format!("FUN = ^'target', {dots}"), helper_lookup());
        check_all(&format!("{dots}, FUN = ^'target'"), helper_lookup());
        check_all(&format!("FUN = ^target, {dots}"), bare_lookup());
    }
}

/// Evaluating `target` reads the local `4`. The subsequent function
/// lookup skips that binding and finds the outer `target()`.
#[test]
fn a_function_lookup_past_a_local_value_beside_dots() {
    for dots in ["", ", ...", ", `...`", ", `\\x2e..`"] {
        let code = format!(
            "^target <- function(x) x; f <- function(...) {{ ^target <- 4; lapply(xs, FUN = ^target{dots}) }}"
        );
        let all = &["^0=>g", "^1=>g", "^2=>g"];
        let probes = [
            goto(Mark(2), &["^0"]),
            refs(Mark(0), &["^0", "^2"]),
            refs(Mark(1), &["^1", "^2"]),
            rename_to(Mark(0), "g", all),
            rename_to(Mark(1), "g", all),
            rename_to(Mark(2), "g", all),
        ];
        for (context, main, loader) in contexts(&code) {
            check(&main, loader, &probes, &format!("{code} [{context}]"));
        }
    }
}

/// In `f <- function(...) lapply(xs, "target", ...)`, the string supplies
/// `FUN` in `f()` but goes to `list()` as data in `f(FUN = list)`.
/// Renaming only the definition loses the function lookup in the first
/// call. Renaming the string too changes the data in the second.
///
/// Oak doesn't check what the callers supply. It leaves the string
/// unlinked and renames only the definition.
#[test]
fn a_positional_string_beside_dots_is_a_known_gap() {
    for dots in DOTS {
        for calls in ["", "; f()", "; f(FUN = list)", "; f(); f(FUN = list)"] {
            let code = format!(
                "^target <- function(x) x; f <- function(...) lapply(xs, ^'target', {dots}){calls}"
            );
            let probes = [
                goto(Mark(1), &[]),
                refs(Mark(0), &["^0"]),
                rename_to(Mark(0), "g", &["^0=>g"]),
                rename_to(Mark(1), "g", REFUSED),
            ];
            for (context, main, loader) in contexts(&code) {
                check(&main, loader, &probes, &format!("{code} [{context}]"));
            }
        }
    }
}

/// In `lapply(FUN = width, ...)[2] <- 1`, R drops the name `FUN` when
/// it calls `lapply()`. The assignment modifies the local `width`, so
/// renaming it must leave the outer `width()` alone.
#[test]
fn the_first_argument_of_a_replacement_beside_dots() {
    for dots in DOTS {
        for call in [
            format!("lapply(FUN = ^width, {dots})[2] <- 1"),
            format!("names(lapply(FUN = ^width, {dots})) <- 1"),
            format!("^width |> lapply(FUN = _, {dots}) |> names() <- 1"),
        ] {
            check_getter(&call, |probe, _| probe);
        }
    }
    check_getter("lapply(FUN = ^width, identity)[2] <- 1", |probe, today| {
        probe.today(GetterFirstName, today)
    });
    for call in [
        "(lapply(FUN = ^width, ...))[2] <- 1",
        "(lapply(FUN = ^width, identity))[2] <- 1",
        "(^width |> lapply(FUN = _, ...))[2] <- 1",
    ] {
        check_getter(call, |probe, today| probe.today(ParenthesizedGetter, today));
    }
}

fn check_getter(call: &str, adjust: impl Fn(Probe, &'static [&'static str]) -> Probe) {
    let code =
        format!("^width <- function(x) x; f <- function(...) {{ ^width <- 4; {call}; ^width }}");
    let all = &["^0=>g", "^1=>g", "^2=>g", "^3=>g"];
    let local = &["^1=>g", "^2=>g", "^3=>g"];
    let probes = [
        adjust(rename_to(Mark(0), "g", &["^0=>g"]), all),
        adjust(rename_to(Mark(1), "g", local), all),
        adjust(rename_to(Mark(3), "g", local), all),
    ];
    for (context, main, loader) in contexts(&code) {
        check(&main, loader, &probes, &format!("{code} [{context}]"));
    }
}

/// The getter keeps the name `FUN` after the first argument. In
/// `lapply(x, FUN = 'target') <- 9`, R calls only the setter
/// `` `lapply<-`() ``, so the declaration for `lapply()` doesn't apply.
#[test]
fn other_function_arguments_near_an_assignment() {
    for dots in ["", ", ...", ", `...`"] {
        for (call, is_looked_up) in [
            (format!("lapply(x, FUN = ^'target'{dots})[2] <- 1"), true),
            (
                format!("x |> lapply(FUN = ^'target'{dots}) |> names() <- 1"),
                true,
            ),
            (format!("x[lapply(FUN = ^'target', 1{dots})] <- 1"), true),
            (format!("lapply(x, FUN = ^'target'{dots}) <- 9"), false),
        ] {
            let code = format!("^target <- function(x) x; f <- function(...) {{ x <- 1; {call} }}");
            let probes = match is_looked_up {
                true => helper_lookup(),
                false => vec![
                    goto(Mark(1), &[]),
                    refs(Mark(0), &["^0"]),
                    rename_to(Mark(0), "g", &["^0=>g"]),
                ],
            };
            for (context, main, loader) in contexts(&code) {
                check(&main, loader, &probes, &format!("{code} [{context}]"));
            }
        }
        let code = format!(
            "^target <- function(x) x; f <- function(...) {{ x <- 1; ^target <- 4; lapply(x, FUN = ^target{dots}) <- 9 }}"
        );
        let probes = [
            goto(Mark(2), &["^1"]),
            rename_to(Mark(0), "g", &["^0=>g"]),
            rename_to(Mark(1), "g", &["^1=>g", "^2=>g"]),
        ];
        for (context, main, loader) in contexts(&code) {
            check(&main, loader, &probes, &format!("{code} [{context}]"));
        }
    }
}

/// When `lapply()` is the whole assignment target, base assignment needs
/// only the setter `` `lapply<-`() ``. When the target is `lapply(...)[2]`,
/// R also calls `lapply()` to get the value to modify.
#[test]
fn function_arguments_in_an_assignment_by_name() {
    let code =
        |call: &str| format!("^target <- function(x) x; f <- function(...) {{ x <- 1; {call} }}");
    let unlinked = [
        (goto(Mark(1), &[]), &["^0"][..]),
        (refs(Mark(0), &["^0"]), &["^0", "^1"]),
        (rename_to(Mark(0), "g", &["^0=>g"]), &["^0=>g", "^1=>'g'"]),
        (rename_to(Mark(1), "g", REFUSED), &["^0=>g", "^1=>'g'"]),
    ];
    for operator in ["`<-`", "'<-'", "base::`<-`"] {
        for dots in ["", ", ...", ", `...`"] {
            for call in [
                format!("{operator}(lapply(x, FUN = ^'target'{dots}), 9)"),
                format!("x |> lapply(FUN = ^'target'{dots}) |> {operator}(9)"),
            ] {
                // R doesn't parse `` x |> `<-`(9) ``.
                if operator != "base::`<-`" && call.contains("|>") {
                    continue;
                }
                let code = code(&call);
                let setup = Setup::new(&code, None);
                for (probe, today) in &unlinked {
                    let gap = dots.is_empty().then_some((SetterOnly, *today));
                    setup.check(&Probe { gap, ..*probe }, &code);
                }
            }
            for call in [
                format!("{operator}(names(lapply(x, FUN = ^'target'{dots})), 9)"),
                format!("{operator}(lapply(x, FUN = ^'target'{dots})[2], 9)"),
                format!("{operator}(x[lapply(1, FUN = ^'target'{dots})], 9)"),
                format!("{operator}(x, lapply(1, FUN = ^'target'{dots}))"),
            ] {
                let code = code(&call);
                check(&code, None, &helper_lookup(), &code);
            }
        }
    }
    for dots in ["", ", ...", ", `...`"] {
        for call in [
            format!(r"`\x3c-`(lapply(x, FUN = ^'target'{dots}), 9)"),
            format!("set <- `<-`; set(lapply(x, FUN = ^'target'{dots}), 9)"),
        ] {
            let code = code(&call);
            let setup = Setup::new(&code, None);
            for (probe, today) in &unlinked {
                let gap = Some((UnrecognizedOperator, *today));
                setup.check(&Probe { gap, ..*probe }, &code);
            }
        }
    }
    let rebound = code("`<-` <- function(x, value) x; `<-`(lapply(x, FUN = ^'target', ...), 9)");
    let probes = [
        goto(Mark(1), &["^0"]).today(ReboundOperator, &[]),
        rename_to(Mark(0), "g", &["^0=>g", "^1=>'g'"]).today(ReboundOperator, &["^0=>g"]),
    ];
    check(&rebound, None, &probes, &rebound);
}

/// With `envir = environment()`, `do.call()` finds the local `target()`
/// when `environment()` resolves to base, but not when it returns
/// `globalenv()`.
#[test]
fn a_rebound_environment_near_a_function_lookup() {
    for dots in ["", ", ...", ", `...`"] {
        let code = format!(
            "f <- function(...) {{ ^target <- function() 1; do.call(what = ^'target', args = list(), envir = environment(){dots}) }}"
        );
        check(
            &code,
            Some(String::from("other <- 1; source('main.R')")),
            &helper_lookup(),
            &code,
        );
        let unlinked = || [refs(Mark(0), &["^0"]), rename_to(Mark(0), "g", &["^0=>g"])];
        let [references, edits] = unlinked();
        let inherited = [
            references.today(InheritedFrameFunction, &["^0", "^1"]),
            edits.today(InheritedFrameFunction, &["^0=>g", "^1=>'g'"]),
        ];
        let rebound = "environment <- function() globalenv()";
        check(
            &code,
            Some(format!("{rebound}; source('main.R')")),
            &inherited,
            &code,
        );
        // The scan sees the same definition of `environment()` in `main.R`.
        check(&format!("{rebound}; {code}"), None, &unlinked(), &code);
    }
}

#[test]
fn a_null_function_argument() {
    for dots in ["", ", ...", ", `...`"] {
        let code = format!(
            "^width <- function(x) x; f <- function(...) {{ ^width <- NULL; tapply(1, 1, FUN = ^width{dots}) }}"
        );
        let all = &["^0=>g", "^1=>g", "^2=>g"];
        let probes = [
            rename_to(Mark(0), "g", &["^0=>g"]).today(NullFunction, all),
            rename_to(Mark(1), "g", &["^1=>g", "^2=>g"]).today(NullFunction, all),
        ];
        check(&code, None, &probes, &code);
    }
}

/// The declarations for `match.fun()` and `outer()` both use `MatchFun()`.
/// In these calls, R starts the lookup in a different frame or skips it.
#[test]
fn strings_that_a_declaration_describes_wrongly() {
    for dots in ["", ", ...", ", `...`"] {
        for (code, gap, binding) in [
            (
                format!("f <- function(...) {{ ^target <- function(x) x; match.fun(FUN = ^'target'{dots})(1) }}"),
                DirectMatchFunString,
                "target",
            ),
            (
                format!("^`*` <- function(a, b) 999; f <- function(...) outer(2, 3, FUN = ^'*'{dots})"),
                OuterProduct,
                "`*`",
            ),
        ] {
            let probes = [
                goto(Mark(1), &[]).today(gap, &["^0"]),
                refs(Mark(0), &["^0"]).today(gap, &["^0", "^1"]),
                rename_to(Mark(0), "g", &["^0=>g"]).today(gap, &["^0=>g", "^1=>'g'"]),
                rename_to(Mark(1), "g", REFUSED).today(gap, &["^0=>g", "^1=>'g'"]),
            ];
            check(&code, None, &probes, &format!("{code} [{binding}]"));
        }
    }
}

/// `do.call()` rejects every expansion. In `vapply()`, an exact
/// `FUN.VALUE` in the dots sends `FUN.V` and `FUN.VA` to `...`, so
/// argument matching succeeds and `vapply()` looks up `"target"`.
#[test]
fn competing_partial_names_beside_dots() {
    for (dots, today) in [("", None), (", ...", Some(&["^0=>g", "^1=>'g'"]))] {
        let code = format!(
            "^target <- identity; f <- function(...) do.call(what = ^'target', args = list(1), envir = environment(), q = TRUE, qu = FALSE{dots})"
        );
        let probe = rename_to(Mark(0), "g", &["^0=>g"]);
        let probe = match today {
            Some(today) => probe.today(RejectedPartialNames, today),
            None => probe,
        };
        check(&code, None, &[probe], &code);
    }
    let code = "^target <- identity; f <- function(...) vapply(1, FUN = ^'target', FUN.V = 1, FUN.VA = 2, ...)";
    check(code, None, &helper_lookup(), code);
}

/// Renaming the parameter `width` must also edit the argument name in
/// `h(width = function(x) x + 1)` and the reference in `FUN = width` or `FUN = "width"`.
/// A reference search finds both.
#[test]
fn a_parameter_named_in_a_string_beside_dots() {
    for quote in ["\"", ""] {
        for dots in DOTS {
            let source = |name: &str| {
                format!("h <- function({name}, ...) lapply(1, FUN = {quote}{name}{quote}, {dots})\nh({name} = function(x) x + 1)\n")
            };
            let mut db = OakDatabase::new();
            let text = source("width");
            let file = upsert(&mut db, "test.R", &text);
            let argument = text.find("FUN = ").unwrap() + "FUN = ".len();
            let sites = [14, argument as u32].map(TextSize::from);
            let caller = TextSize::from(text.rfind("width = function").unwrap() as u32);
            assert_eq!(
                goto_definition(&db, file, sites[1])
                    .iter()
                    .map(|target| target.focus_range.start())
                    .collect::<Vec<_>>(),
                [sites[0]]
            );
            for site in sites {
                let references: Vec<_> = find_references(&db, file, site, true)
                    .iter()
                    .map(|reference| reference.range.start())
                    .collect();
                assert_eq!(references, [sites[0], sites[1], caller]);
                let edits = rename(&db, file, site, "size").unwrap();
                assert_eq!(edited_text(&db, file, &edits), source("size"));
            }
        }
    }
}

// The function lookup has no supplier when no function `zz` exists
// anywhere, and navigation and help keep the value. A package function
// without a definition site is still a supplier, so the argument prefers it
// even though there is no site to navigate to.
#[test]
fn prefer_follows_the_function_suppliers_not_their_sites() {
    for (code, goto_sites, help, supplier_sites, value_text) in [
        (
            "^zz <- 5; lapply(1, ^zz)",
            &["^0"][..],
            "user",
            &["^0"][..],
            "5",
        ),
        (
            "library(bare); ^nosite <- 5; lapply(1, ^nosite)",
            &[][..],
            "bare",
            &[][..],
            "Unknown",
        ),
    ] {
        for (context, main, loader) in contexts(code) {
            let mut setup = Setup::new(&main, loader);
            install_library_package(&mut setup.db, "bare", &["nosite"], "bare.R", "");
            let db = &setup.db;
            let context = format!("{code} [{context}]");
            let argument = setup.marks[1];
            setup.check(&goto(Mark(1), goto_sites), &context);
            let text = setup.main.source_text(db);
            let range = TextRange::at(argument, site_len(text, argument));
            let owner = match documentation_target(db, setup.main, range).owner() {
                BindingOwner::Packages(packages) => packages.join(","),
                BindingOwner::UserCode => "user".to_string(),
                other => format!("{other:?}"),
            };
            assert_eq!((&context, owner.as_str()), (&context, help));
            let Some(ResolvedName::Bare { report, value }) =
                Resolver::new(db).resolve_name(setup.main, range)
            else {
                panic!("No resolution at the argument in {context}")
            };
            let mut sites: Vec<_> = report
                .paths
                .iter()
                .flat_map(|path| &path.suppliers)
                .flat_map(|supplier| match &supplier.evidence {
                    SupplierEvidence::Definitions { definitions, .. } => definitions.clone(),
                    _ => Vec::new(),
                })
                .filter_map(|definition| {
                    let range = definition.name_range(db)?;
                    Some(setup.label(definition.file(db), range))
                })
                .collect();
            sites.sort();
            let sites: Vec<_> = sites.iter().map(String::as_str).collect();
            assert_eq!((&context, sites.as_slice()), (&context, supplier_sites));
            assert_eq!(
                (&context, value.display(db).to_string()),
                (&context, value_text.to_string())
            );
        }
    }
}

// The bulk route shares a lookup's answer, its read's type and the evidence
// from its function walk between uses whose lookups are the same: whether a
// supplier may bind the name, and the writes the walk skips. Each use still
// decides on its own. So more of the same uses walk no more steps.
#[test]
fn repeated_uses_share_their_walks() {
    for program in [
        // The function walk skips `f <- 5` where it can hide the inner
        // function, so each use checks the skipped writes.
        "^f <- function(x) \"outer\"; run <- function() { if (k) f <- 5 else f <- function(x) \"inner\"; CALLS }",
        // The function lookup reaches only an export without sources, so
        // each use asks whether a supplier may bind the name.
        "library(bare); run <- function() { ^f <- 5; CALLS }",
        // Control: one definite write, and an outer function with a site.
        "^f <- function(x) \"outer\"; run <- function() { f <- 5; CALLS }",
    ] {
        let steps = |calls: usize| {
            let code = program.replace("CALLS", &"lapply(1, f); ".repeat(calls));
            let mut setup = Setup::new(&code, None);
            install_library_package(&mut setup.db, "bare", &["f"], "bare.R", "");
            let db = &setup.db;
            find_references(db, setup.main, setup.marks[0], true);
            reset_lookup_counts();
            let references = find_references(db, setup.main, setup.marks[0], true);
            (references.len(), lookup_counts().step_evaluations)
        };
        let (few_references, few) = steps(2);
        let (many_references, many) = steps(20);
        assert_eq!(many_references, few_references + 18, "{program}");
        assert_eq!((program, many), (program, few));
    }
}

// The function lookup reaches no site. Rename refuses in every row: a new
// name could change which function the call selects. Navigation from the
// argument depends on the suppliers:
// - An export without sources and a base whose exports Oak doesn't know may
//   supply `zz`, so navigation prefers the function lookup and shows no site.
// - An attach of a package that isn't installed or whose exports list no
//   `zz` supplies nothing on the modeled paths, so navigation shows the
//   read. An attach of a package Oak can't name is a known gap
//   (`CharacterOnlyAttach`).
// - A data mask makes the read `Unknown`, so both lookups apply.
#[test]
fn function_lookups_without_a_site() {
    type Answers = [(&'static str, Vec<&'static str>); 6];
    let probes = |main: File, marks: &[TextSize], db: &OakDatabase| {
        let label = |file: File, range: TextRange| match marks
            .iter()
            .position(|&mark| file == main && mark == range.start())
        {
            Some(index) => format!("^{index}"),
            None => "other".to_string(),
        };
        let mut answers = Vec::new();
        for (index, &offset) in marks.iter().enumerate() {
            let mut goto: Vec<_> = goto_definition(db, main, offset)
                .into_iter()
                .map(|target| label(target.file, target.focus_range))
                .collect();
            goto.sort();
            let mut references: Vec<_> = find_references(db, main, offset, true)
                .into_iter()
                .map(|reference| label(reference.file, reference.range))
                .collect();
            references.sort();
            let rename = match rename(db, main, offset, "t") {
                Ok(edits) => {
                    let mut edits: Vec<_> = edits
                        .into_iter()
                        .map(|edit| label(edit.file, edit.range))
                        .collect();
                    edits.sort();
                    edits
                },
                Err(_) => vec!["refused".to_string()],
            };
            answers.push((format!("goto ^{index}"), goto));
            answers.push((format!("references ^{index}"), references));
            answers.push((format!("rename ^{index}"), rename));
        }
        answers
    };
    let expected = |argument_goto: Vec<&'static str>| -> Answers {
        [
            ("goto ^0", vec!["^0"]),
            ("references ^0", vec!["^0", "^1"]),
            ("rename ^0", vec!["refused"]),
            ("goto ^1", argument_goto),
            ("references ^1", vec!["^0", "^1"]),
            ("rename ^1", vec!["refused"]),
        ]
    };
    let check = |db: &OakDatabase, main: File, marks: &[TextSize], context: &str, want: Answers| {
        let actual = probes(main, marks, db);
        let want: Vec<_> = want
            .into_iter()
            .map(|(query, answer)| {
                let answer: Vec<String> = answer.into_iter().map(String::from).collect();
                (query.to_string(), answer)
            })
            .collect();
        assert_eq!((context, actual), (context, want));
    };

    for (code, argument_goto) in [
        ("library(bare); ^zz <- 5; lapply(1, ^zz)", vec![]),
        ("^zz <- 5; library(unknownpkg); lapply(1, ^zz)", vec!["^0"]),
        ("^zz <- 5; library(front); lapply(1, ^zz)", vec!["^0"]),
        ("^zz <- 5; with(df, lapply(1, ^zz))", vec!["^0"]),
    ] {
        let mut setup = Setup::new(code, None);
        install_library_package(&mut setup.db, "bare", &["zz"], "bare.R", "");
        check(
            &setup.db,
            setup.main,
            &setup.marks,
            code,
            expected(argument_goto),
        );
    }

    let code = "^zz <- 5; lapply(1, ^zz)";
    let mut db = OakDatabase::new();
    install_library_package_files(&mut db, "base", &[], &[]);
    let (text, marks) = strip_markers(code);
    let main = upsert(&mut db, "main.R", &text);
    place_in_workspace_scripts(&mut db, vec![main]);
    check(&db, main, &marks, "unindexed base", expected(vec![]));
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

// Help follows navigation: a string argument shows the help of the function
// it names, while its type stays the string. A joined answer, where either
// lookup can apply, takes its suppliers from both: the read's bindings and
// the function lookup's. A local binding can then supply the name, so help
// offers no package page.
#[test]
fn help_follows_the_lookups_that_apply() {
    for (code, mark, help, suppliers, value_text, ty) in [
        (
            "^f <- function(x) x; do.call(^\"f\", list())",
            1,
            "f(x) user",
            &["^0"][..],
            "function(x)",
            "\"f\"",
        ),
        (
            "lapply(xs, ^\"toupper\")",
            0,
            "toupper(x) base",
            &["base:toupper"][..],
            "function(x)",
            "\"toupper\"",
        ),
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f)",
            2,
            "f(x) user",
            &["^0", "^1", "pkg:f"][..],
            "5 | \"toupper\" | function(x)",
            "5 | \"toupper\"",
        ),
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- function(x) x; lapply(xs, ^f)",
            2,
            "f(x) user",
            &["^0", "^1", "pkg:f"][..],
            "5 | function(x) | function(x)",
            "5 | function(x)",
        ),
    ] {
        for (context, main, loader) in contexts(code) {
            let setup = Setup::new(&main, loader);
            let db = &setup.db;
            let offset = setup.marks[mark];
            let context = format!("{code} [{context}]");
            let Some(hover) = static_hover(db, setup.main, offset) else {
                panic!("No help at the argument in {context}")
            };
            let parameters: Vec<_> = hover
                .parameters
                .into_iter()
                .flatten()
                .map(|parameter| parameter.label)
                .collect();
            let owner = match hover.documentation.owner() {
                BindingOwner::Packages(packages) => packages.join(","),
                BindingOwner::UserCode => "user".to_string(),
                other => format!("{other:?}"),
            };
            let actual = format!("{}({}) {owner}", hover.topic.name, parameters.join(", "));
            assert_eq!((&context, actual.as_str()), (&context, help));
            let text = setup.main.source_text(db);
            let range = TextRange::at(offset, site_len(text, offset));
            let Some(ResolvedName::Bare { report, value }) =
                Resolver::new(db).resolve_name(setup.main, range)
            else {
                panic!("No resolution at the argument in {context}")
            };
            let mut sites: Vec<_> = report
                .paths
                .iter()
                .flat_map(|path| &path.suppliers)
                .flat_map(|supplier| match &supplier.evidence {
                    SupplierEvidence::Definitions { definitions, .. } => definitions.clone(),
                    _ => Vec::new(),
                })
                .filter_map(|definition| {
                    let range = definition.name_range(db)?;
                    Some(setup.label(definition.file(db), range))
                })
                .collect();
            sites.sort();
            sites.dedup();
            let sites: Vec<_> = sites.iter().map(String::as_str).collect();
            assert_eq!((&context, sites.as_slice()), (&context, suppliers));
            assert_eq!(
                (&context, value.display(db).to_string()),
                (&context, value_text.to_string())
            );
            let shown = type_hover(db, setup.main, offset);
            assert_eq!((&context, shown.as_deref()), (&context, Some(ty)));
        }
    }
}

// Rename started at the argument or at any binding either of its lookups may
// reach gives the same full edit or the same refusal, never a partial edit.
#[test]
fn rename_agrees_from_the_argument_and_every_binding() {
    let full_three: &[&str] = &["^0=>g", "^1=>g", "^2=>g"];
    let programs: Vec<(&str, Vec<From>, &[&str])> = vec![
        // Prefer: only the function applies at the argument.
        (
            "library(pkg); ^f <- 5; lapply(xs, ^f)",
            vec![Mark(0), Mark(1), Pkg],
            REFUSED,
        ),
        (
            "^f <- function(x) x; run <- function() { ^f <- 5; lapply(xs, ^f) }",
            vec![Mark(0), Mark(1), Mark(2)],
            full_three,
        ),
        // Join: the read and the function both apply.
        (
            "library(pkg); if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f)",
            vec![Mark(0), Mark(1), Mark(2), Pkg],
            REFUSED,
        ),
        (
            "^f <- function(x) x; run <- function() { \
                if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f) }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3)],
            &["^0=>g", "^1=>g", "^2=>g", "^3=>g"],
        ),
        (
            "^f <- function(x) x; run <- function() { ^f <- \"toupper\"; \
                for (i in xs) ^f <- c(^f, \"a\"); lapply(xs, ^f) }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3), Mark(4)],
            &["^0=>g", "^1=>g", "^2=>g", "^3=>g", "^4=>g"],
        ),
        // No fallback: only the read applies, so the outer function is not
        // linked.
        (
            "^f <- function(x) x; run <- function() { ^f <- \"toupper\"; lapply(xs, ^f) }",
            vec![Mark(1), Mark(2)],
            &["^1=>g", "^2=>g"],
        ),
        (
            "library(pkg); ^f <- h(); lapply(xs, ^f)",
            vec![Mark(0), Mark(1)],
            &["^0=>g", "^1=>g"],
        ),
        // The ordinary read covers every write the function lookup skips,
        // and the rename edits them all.
        (
            "^f <- function(x) \"outer\"; run <- function() { \
                if (k) ^f <- 5 else ^f <- function(x) \"inner\"; lapply(1, ^f) }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3)],
            &["^0=>g", "^1=>g", "^2=>g", "^3=>g"],
        ),
        (
            "^f <- function(x) \"outer\"; run <- function() { \
                if (k) ^f <- 5 else if (j) ^f <- \"a\" else ^f <- function(x) \"inner\"; \
                lapply(1, ^f) }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3), Mark(4)],
            &["^0=>g", "^1=>g", "^2=>g", "^3=>g", "^4=>g"],
        ),
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- function(x) \"mid\"; \
                if (j) ^f <- 6; inner <- function() { if (k) ^f <- 5; lapply(1, ^f) } }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3), Mark(4)],
            &["^0=>g", "^1=>g", "^2=>g", "^3=>g", "^4=>g"],
        ),
        // The function lookup skips `f <- 6` in `run()`, where it hides
        // `f <- function(x) "mid"`, but the argument's read stops at the
        // local 5. Leaving `f <- 6` behind would change which function is
        // called when `j` is true.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- function(x) \"mid\"; \
                if (j) f <- 6; inner <- function() { ^f <- 5; lapply(1, ^f) } }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3)],
            REFUSED,
        ),
        // `f <- 5` overwrites the inner function in `run()` when `k` is
        // true, and the argument's read stops at the local 1. R 4.5.2 calls
        // the outer function when `k` is true. Renaming every `f` but
        // `f <- 5` would make it call the inner one, so rename refuses.
        (
            "^f <- function(x) \"outer\"; run <- function() { ^f <- function(x) \"inner\"; \
                if (k) f <- 5; g <- function() { ^f <- 1; lapply(1, ^f) } }",
            vec![Mark(0), Mark(1), Mark(2), Mark(3)],
            REFUSED,
        ),
        // Strings.
        (
            "^f <- function() 1; do.call(^\"f\", list())",
            vec![Mark(0), Mark(1)],
            &["^0=>g", "^1=>\"g\""],
        ),
        (
            "if (k) lapply <- function(X, FUN) NULL; ^f <- function(x) x; lapply(xs, ^\"f\")",
            vec![Mark(0), Mark(1)],
            &["^0=>g", "^1=>\"g\""],
        ),
        (
            "^f <- function() 1; do.call(^r\"(f)\", list())",
            vec![Mark(0), Mark(1)],
            REFUSED,
        ),
        (
            "lapply(xs, ^\"toupper\")",
            vec![Mark(0), Base("toupper")],
            REFUSED,
        ),
    ];
    for (code, starts, expected) in programs {
        let probes: Vec<_> = starts
            .into_iter()
            .map(|from| rename_to(from, "g", expected))
            .collect();
        for (context, main, loader) in contexts(code) {
            check(&main, loader, &probes, &format!("{code} [{context}]"));
        }
    }

    // Applying a full edit keeps the function each call selects: from the
    // renamed argument or string, go-to-definition reaches the same
    // bindings, now spelled `g`. `f` and `g` have the same length, so the
    // marks still point at the renamed sites.
    for (code, start, argument, expected) in [
        (
            "^f <- function(x) x; run <- function() { ^f <- 5; lapply(xs, ^f) }",
            1,
            2,
            &["^0"][..],
        ),
        (
            "^f <- function(x) x; run <- function() { \
                if (k) ^f <- 5 else ^f <- \"toupper\"; lapply(xs, ^f) }",
            3,
            3,
            &["^0", "^1", "^2"][..],
        ),
        (
            "^f <- function() 1; do.call(^\"f\", list())",
            1,
            1,
            &["^0"][..],
        ),
        (
            "if (k) lapply <- function(X, FUN) NULL; ^f <- function(x) x; lapply(xs, ^\"f\")",
            0,
            1,
            &["^0"][..],
        ),
    ] {
        for (context, main, loader) in contexts(code) {
            let context = format!("{code} [{context}]");
            let mut setup = Setup::new(&main, loader);
            let Ok(mut edits) = rename(&setup.db, setup.main, setup.marks[start], "g") else {
                panic!("Rename refused in {context}")
            };
            assert!(edits.iter().all(|edit| edit.file == setup.main));
            edits.sort_by_key(|edit| Reverse(edit.range.start()));
            let mut text = setup.main.source_text(&setup.db).to_string();
            for edit in edits {
                text.replace_range(Range::<usize>::from(edit.range), &edit.new_text);
            }
            setup.main = upsert(&mut setup.db, "main.R", &text);
            setup.check(&goto(Mark(argument), expected), &context);
        }
    }
}

// The file's own scan decides the lookup: base `lapply()`, not the
// sourcing file's.
#[test]
fn a_sourcing_file_that_rebinds_lapply_keeps_the_files_own_lookup() {
    let code = "^f <- function(x) x; lapply(xs, ^\"f\")";
    let loader = "lapply <- function(X, FUN) NULL; source('main.R')";
    let probes = [goto(Mark(1), &["^0"]), refs(Mark(0), &["^0", "^1"])];
    check(code, Some(loader.to_string()), &probes, code);
}

// Editing the local value changes the cursor and whole-file answers, in
// either query order.
#[test]
fn editing_the_value_changes_both_routes() {
    let code = |value: &str| format!("library(pkg); ^f <- {value}; lapply(xs, ^f)");
    let scalar = [goto(Mark(1), &["pkg:f"]), refs(Pkg, &["^1", "pkg:f"])];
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
        install_library_package(
            &mut db,
            "mask",
            &["lapply"],
            "mask.R",
            "lapply <- function(X, FUN, ...) NULL\n",
        );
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

/// The length of the identifier or quoted string at `offset`.
fn site_len(text: &str, offset: TextSize) -> TextSize {
    let rest = &text[usize::from(offset)..];
    let len = match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => rest[1..].find(quote).map_or(rest.len(), |end| end + 2),
        _ => rest
            .find(|c: char| !(c.is_alphanumeric() || c == '.' || c == '_'))
            .unwrap_or(rest.len()),
    };
    TextSize::of(&rest[..len])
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
