//! Each row runs at file scope, in a function, and in a nested function.
//! The file-scope program also runs as a sourced file with the same expected
//! answer. `before` stays in the enclosing function for the nested run.
//! `after` always runs at file scope, so a later binding can shadow a call.
//! Add a `row` with the exports of `mask`, the fragment, the three expected
//! answers and the attach coverage in the order of `semantic_calls()`.
//! Use `[answer; 3]` unless
//! an `Exception` permits the differing fields. A `KnownGap` states the
//! correct answer even when all runs agree on the wrong one. Neither can
//! allow a lazy run more certainty than the file run.
//!
//! Pin the reads under test. Other reads must agree with the file run in
//! order, use kind and boundness, but have no fixed expectations.

use std::ops::Range;

use biome_rowan::TextRange;
use oak_index::semantic_index::AmbiguityReason;
use oak_index::semantic_index::SemanticDiagnostic;
use salsa::Setter;

use self::Boundness::Bound;
use self::Boundness::Possible;
use self::Boundness::Unbound;
use self::Coverage::Branch;
use self::Coverage::Full;
use self::Coverage::Unknown;
use self::Exception::*;
use self::Warning::Attach;
use self::Warning::Conditional;
use self::Warning::Shadow;
use super::install_library;
use super::setup_workspace;
use super::source_paths;
use super::AttachRegion;
use super::SemanticCallKind;
use super::TestDb;
use crate::tests::finding_kind;
use crate::DbInputs;
use crate::File;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Warning<'a> {
    Attach(&'a str, &'a str, Witness<'a>),
    Shadow(&'a str, Witness<'a>),
    Conditional(&'a str, Witness<'a>),
}

/// The reported text and its zero-based occurrence in the program.
/// For a shadow, the overwrite range covers the target name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Witness<'a>(&'a str, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boundness {
    Bound,
    Possible,
    Unbound,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Answer<'a> {
    paths: &'a [&'a str],
    reads: &'a [(&'a str, Boundness)],
    warnings: &'a [Warning<'a>],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage<'a> {
    Full(&'a str),
    Branch(&'a str),
    Unknown(&'a str),
}

#[derive(Clone, Copy, Debug)]
enum Exception {
    /// With a selected handler, only a branch in the same unit can witness a warning.
    SameUnitWitness,
    /// A later binding can shadow a lazy call but not an earlier eager one.
    LazyShadow,
    /// A lazy source can mask a declaration but cannot supply a new one.
    /// Losing the handler can also remove the warning about its argument treatment.
    MaskOnlySource,
    /// With no selected handler, a branch across a boundary can witness a warning
    /// only if the file scan saw it, not just an enclosing function.
    FileWitness,
}

#[derive(Clone, Copy, Debug)]
enum KnownGap {
    /// A hook's own earlier write to `quote` should not warn about a lazy shadow.
    FileHookShadow,
    /// `on.exit()` fires on return from `local()`, so `mask` should block `a.R`.
    LocalExit,
    /// A lazy body inherits enclosing names with their boundness but not
    /// what they hold, so an enclosing `lapply <- 1` counts as a possibly
    /// callable binding that ends the lookup of `lapply()` in a nested body.
    /// The nested run should reach base `lapply()` and read the string as
    /// the file and function runs do. Only the nested run may drop reads.
    LazySeedCallee,
    /// In `if (k) library(mask) else { library(mask); return() }`, every
    /// path that continues past the `if` has attached `mask` in the first
    /// arm. An attach interval can't skip the returning arm, so the first
    /// arm's interval ends at its close and `mask` is only possible after
    /// the body. Oak should not warn.
    ReturnInterruptsInterval,
}

#[test]
fn test_conditional_attach_parity() {
    const MASK_SITE: Witness<'static> = Witness("library(mask)", 0);
    const SHINY_SITE: Witness<'static> = Witness("library(shiny)", 0);
    const OPERATOR_SITE: Witness<'static> = Witness("library(magrittr)", 0);

    let none = Answer::default();
    let source_a = Answer {
        paths: &["a.R"],
        ..none
    };
    let bound_p = Answer {
        reads: &[("p", Bound)],
        ..none
    };
    let exact = Answer {
        paths: source_a.paths,
        ..bound_p
    };
    let operator = Answer {
        reads: &[("p", Bound), ("p", Bound)],
        ..none
    };
    let sibling = Answer {
        paths: source_a.paths,
        ..operator
    };
    let helper = Answer {
        reads: &[("helper", Possible)],
        ..source_a
    };
    let possible_x = Answer {
        reads: &[("x", Possible)],
        ..none
    };
    let local = Answer {
        warnings: &[Attach("local", "mask", MASK_SITE)],
        ..none
    };
    let bound_x = Answer {
        reads: &[("x", Bound)],
        ..none
    };
    let evalq = Answer {
        warnings: &[Attach("evalq", "mask", MASK_SITE)],
        ..bound_x
    };
    let reactive = Answer {
        warnings: &[Attach("reactive", "shiny", SHINY_SITE)],
        ..none
    };
    let second_shiny = Answer {
        warnings: &[Attach("reactive", "shiny", Witness("library(shiny)", 1))],
        ..none
    };
    let sourced_shiny = Answer {
        warnings: &[Attach("reactive", "shiny", Witness("source('shiny.R')", 0))],
        ..none
    };
    let attached = Answer {
        paths: &["attach.R"],
        ..none
    };
    let shiny = Answer {
        paths: &["shiny.R"],
        ..none
    };
    let rlang = Answer {
        paths: &["rlang.R"],
        ..bound_p
    };
    let hook_source = Answer {
        reads: &[("p", Possible)],
        ..rlang
    };
    let supplied = Answer {
        paths: &["rlang.R", "a.R"],
        ..bound_p
    };
    let bound_y = Answer {
        reads: &[("y", Bound)],
        ..none
    };
    let possible_x_bound_y = Answer {
        reads: &[("x", Possible), ("y", Bound)],
        ..none
    };
    let producer = "quote <- current_env(); p <- 'a.R'; quote(p <- 'b.R'); source(p)";
    let library_call = format!("library(rlang); {producer}");
    let later_library = lazy(
        Answer {
            reads: &[("library", Unbound), ("library", Unbound), ("p", Bound)],
            ..none
        },
        Answer {
            reads: &[("library", Possible), ("library", Possible), ("p", Bound)],
            warnings: &[
                Shadow("library", Witness("library", 2)),
                Shadow("library", Witness("library", 2)),
            ],
            ..none
        },
    );
    let later_qualified = lazy(
        Answer {
            reads: &[("library", Unbound), ("p", Bound)],
            ..none
        },
        Answer {
            reads: &[("library", Possible), ("p", Bound)],
            warnings: &[Shadow("library", Witness("library", 2))],
            ..none
        },
    );
    let later_assign = lazy(
        Answer {
            reads: &[("assign", Unbound), ("x", Possible)],
            ..none
        },
        Answer {
            reads: &[("assign", Possible), ("x", Possible)],
            warnings: &[Shadow("assign", Witness("assign", 1))],
            ..none
        },
    );
    // Base `evalq`, the undeclared export and the later `identity` all
    // evaluate `x <- 1` in the caller, so `x` is bound in every context.
    // The lazy warning remains on a call whose answer is certain. When the
    // ambiguity warning should fire in that case is an open question.
    let later_evalq = lazy(
        Answer {
            reads: &[("evalq", Unbound), ("x", Bound)],
            ..evalq
        },
        Answer {
            reads: &[("evalq", Possible), ("x", Bound)],
            warnings: &[Shadow("evalq", Witness("evalq", 1))],
            ..none
        },
    );
    let guard = "if (k) library(mask); ";
    let environment = "p <- 'a.R'; quote <- environment(); quote(p <- 'b.R'); source(p)";
    let writer = "p <- 'a.R'; p %<>% toupper; source(p)";
    let repeat = "if (m) library(mask); y <- 'a.R'; reactive({ y <- 'b.R' }); \
                base::source(y)";
    let later = "; library(mask); library(shiny)";
    let operator_warning = Answer {
        warnings: &[Attach("%<>%", "magrittr", OPERATOR_SITE)],
        ..operator
    };
    let disputed_reactive = Answer {
        warnings: reactive.warnings,
        ..bound_p
    };
    let disputed_helper = Answer {
        warnings: reactive.warnings,
        ..helper
    };
    let masked =
        |export, body, answers, attaches| row(export, body, answers, attaches).preceded_by(guard);
    let mut rows = Vec::new();
    // Both definitions of identity force x in R, as does mask's export.
    // The assignment binds x, library attaches rlang, and source binds
    // helper in the caller's frame, regardless of k.
    for (guard, reads, attaches, with_rlang) in [
        (
            "if (k) identity <- function(x) x",
            &[("x", Bound), ("x", Bound)][..],
            &[][..],
            &[Full("rlang")][..],
        ),
        (
            "if (k) library(mask)",
            &[("x", Bound)][..],
            &[Branch("mask")][..],
            &[Branch("mask"), Full("rlang")][..],
        ),
    ] {
        rows.extend([
            row(
                "identity",
                &format!("{guard}; identity(x <- 1); x"),
                [Answer { reads, ..none }; 3],
                attaches,
            ),
            row(
                "identity",
                &format!("{guard}; identity(base::library(rlang))"),
                [none; 3],
                with_rlang,
            ),
            row(
                "identity",
                &format!("{guard}; identity(source('a.R', local = TRUE)); helper"),
                [Answer {
                    reads: &[("helper", Bound)],
                    ..source_a
                }; 3],
                attaches,
            ),
        ]);
    }
    // R parses `x |> f(y)` as `f(x, y)`. Base `quote()` keeps the assignment
    // from running and mask's `quote()` may run it.
    for (piped, ordinary, answer, attaches) in [
        (
            "library(mask) |> f(); quote(p <- 'b.R')",
            "f(library(mask)); quote(p <- 'b.R')",
            bound_p,
            &[Full("mask")][..],
        ),
        (
            "library(mask) |> quote(); quote(p <- 'b.R')",
            "quote(library(mask)); quote(p <- 'b.R')",
            exact,
            &[],
        ),
        (
            "library(mask) |> f(quote(p <- 'b.R'))",
            "f(library(mask), quote(p <- 'b.R'))",
            bound_p,
            &[Full("mask")],
        ),
        (
            "library(mask) |> f(quote(p <- 'b.R'), later = _)",
            "f(quote(p <- 'b.R'), later = library(mask))",
            exact,
            &[Full("mask")],
        ),
        (
            "quote(p <- 'b.R') |> f(library(mask), value = _)",
            "f(library(mask), value = quote(p <- 'b.R'))",
            bound_p,
            &[Full("mask")],
        ),
    ] {
        rows.extend([piped, ordinary].map(|call| {
            let body = format!("p <- 'a.R'; {call}; source(p)");
            row("quote", &body, [answer; 3], attaches)
        }));
    }
    rows.extend([
        row(
            "evalq",
            "if (k) library(same); evalq(y <- 1); y",
            [bound_y; 3],
            &[Branch("same")],
        )
        .with_same_evalq(),
        // In R only base::source runs a.R. The local identity returns the path.
        row(
            "source",
            "if (k) source <- identity; source('a.R'); helper",
            [Answer {
                warnings: &[Conditional("source", Witness("source", 0))],
                ..helper
            }; 3],
            &[],
        ),
        // Both packages export an undeclared reactive, so either winner
        // evaluates the assignment in the caller.
        row("reactive", "reactive(x <- 1); x", [bound_x; 3], &[
            Full("other"),
            Branch("mask"),
        ])
        .preceded_by("library(other); if (k) library(mask); "),
        // The ordinary reactive forces x in the caller. Shiny captures it
        // for a different frame, so R binds x here only without the attach.
        row(
            "reactive",
            "library(other); if (k) library(shiny); reactive(x <- 1); x",
            [Answer {
                warnings: reactive.warnings,
                ..possible_x
            }; 3],
            &[Full("other"), Branch("shiny")],
        ),
        // front attaches shiny, then its own ordinary reactive, which wins.
        // relay attaches shiny, then other, whose ordinary reactive wins.
        row(
            "reactive",
            "library(other); if (k) library(front); reactive(x <- 1); x",
            [bound_x; 3],
            &[Full("other"), Branch("front")],
        ),
        row(
            "reactive",
            "library(mask); if (k) library(relay); reactive(x <- 1); x",
            [bound_x; 3],
            &[Full("mask"), Branch("relay")],
        ),
        // With flag true, the call attaches the package named by the value
        // of mask, which Oak cannot fold, so shiny's reactive may run.
        // There is no site to cite for that reading.
        row(
            "reactive",
            "library(other); mask <- paste0('shi', 'ny'); \
                library(mask, character.only = flag); reactive(x <- 1); x",
            [possible_x; 3],
            &[Full("other")],
        ),
        // Attaching mask again proves nothing about the other reading.
        row(
            "reactive",
            "library(mask); mask <- paste0('shi', 'ny'); \
                library(mask, character.only = flag); reactive(x <- 1); x",
            [possible_x; 3],
            &[Full("mask")],
        ),
        masked("local", "local({ x <- 1 })", [local, local, none], &[
            Branch("mask"),
        ])
        .exception(SameUnitWitness),
        masked("source", "source('a.R'); helper", [helper; 3], &[Branch(
            "mask",
        )]),
        masked(
            "source",
            "source('a.R', local = TRUE); base::source(helper)",
            [helper; 3],
            &[Branch("mask")],
        ),
        masked("c", "source(c('a.R'))", [none; 3], &[Branch("mask")]),
        masked("environment", environment, [bound_p; 3], &[Branch("mask")]),
        masked("library", "library(other); source(c('a.R'))", [none; 3], &[
            Branch("mask"),
            Unknown("other"),
        ]),
        masked(
            "source",
            "source('attach.R', local = TRUE); base::source(c('a.R'))",
            [attached; 3],
            &[Branch("mask"), Unknown("other")],
        ),
        row("environment", environment, [bound_p; 3], &[Full("mask")])
            .preceded_by("library(mask); "),
        row(
            "c",
            "while (k) library(mask); source(c('a.R'))",
            [none; 3],
            &[Branch("mask")],
        ),
        row(
            "c",
            "while (k) library(mask); base::source(c('a.R'))",
            [none; 3],
            &[Branch("mask")],
        ),
        row(
            "c",
            "if (k) library(mask); f <- function() source(c('a.R'))",
            [none; 3],
            &[Branch("mask")],
        ),
        // `f()` precedes the attach and sources `a.R`. The body's own scan
        // also considers later calls where `mask` could supply `c()`.
        row(
            "c",
            "f <- function() source(c('a.R')); f(); if (k) library(mask)",
            [source_a; 3],
            &[Branch("mask")],
        ),
        row(
            "c",
            "shiny::reactive({ if (k) library(mask); source(c('a.R')) })",
            [none; 3],
            &[Branch("mask")],
        ),
        row(
            "c",
            "f <- function() { if (k) library(magrittr) }; \
                g <- function() { p <- 'a.R'; p %<>% toupper; source(p) }",
            [sibling; 3],
            &[Branch("magrittr")],
        ),
        row(
            "c",
            "f <- function() { library(magrittr) }; \
                g <- function() { p <- 'a.R'; p %<>% toupper; source(p) }",
            [sibling; 3],
            &[Full("magrittr")],
        ),
        masked("library", &library_call, [bound_p; 3], &[
            Branch("mask"),
            Unknown("rlang"),
        ]),
        masked("assign", "assign('x', 1); x", [possible_x; 3], &[Branch(
            "mask",
        )]),
        masked("evalq", "evalq(x <- 1); x", [evalq, evalq, bound_x], &[
            Branch("mask"),
        ])
        .exception(SameUnitWitness),
        masked("library", &library_call, later_library, &[
            Branch("mask"),
            Unknown("rlang"),
        ])
        .followed_by("; library <- identity")
        .exception(LazyShadow),
        row("library", &library_call, later_qualified, &[
            Branch("mask"),
            Unknown("rlang"),
        ])
        .preceded_by("if (k) base::library(mask); ")
        .followed_by("; library <- identity")
        .exception(LazyShadow),
        masked("assign", "assign('x', 1); x", later_assign, &[Branch(
            "mask",
        )])
        .followed_by("; assign <- identity")
        .exception(LazyShadow),
        masked("evalq", "evalq(x <- 1); x", later_evalq, &[Branch("mask")])
            .followed_by("; evalq <- identity")
            .exception(LazyShadow),
        row(
            "c",
            "source('attach.R'); source(c('a.R'))",
            [attached; 3],
            &[Full("other")],
        ),
        row(
            "c",
            "if (k) source('attach.R'); source(c('a.R'))",
            [attached; 3],
            &[Branch("other")],
        ),
        row(
            "c",
            "source('attach.R', local = TRUE); base::source(c('a.R'))",
            [attached; 3],
            &[Full("other")],
        ),
        row(
            "c",
            "if (k) source('attach.R', local = TRUE); base::source(c('a.R'))",
            [attached; 3],
            &[Branch("other")],
        ),
        row(
            "c",
            "if (k) source('attach.R') else library(other); \
                base::source(c('a.R'))",
            [attached; 3],
            &[Branch("other"), Full("other")],
        ),
        row("c", producer, lazy(supplied, rlang), &[Full("rlang")])
            .preceded_by("source('rlang.R'); ")
            .exception(MaskOnlySource),
        row(
            "c",
            &format!("source('rlang.R'); f <- function() {{ {producer} }}"),
            lazy(supplied, rlang),
            &[Full("rlang")],
        )
        .exception(MaskOnlySource),
        row(
            "c",
            "if (k) library(shiny); source('shiny.R'); reactive({ x <- 1 })",
            [shiny; 3],
            &[Branch("shiny"), Full("shiny")],
        ),
        // The body exists only after the attach in its defining branch,
        // which cannot move mask. Its undeclared operator writes nothing.
        row(
            "'%<>%'",
            &format!("if (k) {{ library(mask); f <- function() {{ {writer} }} }}"),
            [sibling; 3],
            &[Branch("mask")],
        ),
        row(
            "c",
            &format!(
                "if (k) source('rlang.R') else library(rlang); \
                f <- function() {{ {producer} }}"
            ),
            [supplied, rlang, rlang],
            &[Branch("rlang"), Full("rlang")],
        )
        .exception(MaskOnlySource),
        row(
            "c",
            &format!(
                "if (k) library(rlang) else source('rlang.R'); \
                f <- function() {{ {producer} }}"
            ),
            [supplied, rlang, rlang],
            &[Branch("rlang"), Full("rlang")],
        )
        .exception(MaskOnlySource),
        // As at an `if`, the lazy source returning from the block keeps
        // the attach from supplying a declaration in a function.
        row(
            "c",
            &format!(
                "base::evalq({{ if (k) {{ source('rlang.R'); base::return() }} \
                    else library(rlang) }}); {producer}"
            ),
            [supplied, rlang, rlang],
            &[Branch("rlang"), Full("rlang")],
        )
        .exception(MaskOnlySource),
        row(
            "c",
            "if (k) library(shiny); f <- function() { source('shiny.R'); \
                reactive({ x <- 1 }) }",
            lazy(
                Answer {
                    warnings: reactive.warnings,
                    ..shiny
                },
                shiny,
            ),
            &[Branch("shiny"), Full("shiny")],
        )
        .exception(FileWitness),
        row(
            "c",
            "source('shiny.R'); if (k) library(other); reactive({ x <- 1 })",
            lazy(
                Answer {
                    warnings: &[Attach("reactive", "other", Witness("library(other)", 0))],
                    ..shiny
                },
                shiny,
            ),
            &[Full("shiny"), Branch("other")],
        )
        .exception(MaskOnlySource),
        masked(
            "local",
            &format!("local({{ library(rlang) }}); {producer}"),
            [
                Answer {
                    warnings: local.warnings,
                    ..bound_p
                },
                Answer {
                    warnings: local.warnings,
                    ..bound_p
                },
                bound_p,
            ],
            &[Branch("mask"), Unknown("rlang")],
        )
        .exception(SameUnitWitness),
        masked(
            "local",
            "local({ source('a.R', local = TRUE); base::source(helper) })",
            [
                Answer {
                    warnings: local.warnings,
                    ..helper
                },
                Answer {
                    warnings: local.warnings,
                    ..helper
                },
                helper,
            ],
            &[Branch("mask")],
        )
        .exception(SameUnitWitness),
        masked(
            "local",
            "local({ library(other) }); source(c('a.R'))",
            [local, local, none],
            &[Branch("mask"), Unknown("other")],
        )
        .exception(SameUnitWitness),
        row(
            "local",
            "if (k) library(mask); local({ if (z) local <- identity; \
                local({x <- 1}) })",
            [Answer {
                warnings: &[
                    Attach("local", "mask", MASK_SITE),
                    Attach("local", "mask", MASK_SITE),
                ],
                ..none
            }; 3],
            &[Branch("mask")],
        ),
        // Reattaching an attached package cannot change the winner.
        row(
            "reactive",
            &format!("library(mask); library(shiny); {repeat}"),
            [Answer {
                paths: source_a.paths,
                ..bound_y
            }; 3],
            &[Full("mask"), Full("shiny"), Branch("mask")],
        ),
        // When k is true, the second attach of mask does not move it, so
        // shiny's reactive wins. Both functions evaluate y in the caller.
        row(
            "reactive",
            "if (k) library(mask); library(shiny); library(mask); \
                reactive(x <- 1, y <- 2); x; y",
            [Answer {
                reads: &[("x", Possible), ("y", Bound)],
                warnings: &[Attach("reactive", "mask", MASK_SITE)],
                ..none
            }; 3],
            &[Branch("mask"), Full("shiny"), Full("mask")],
        ),
        // pattern may bind reactive, but Oak cannot establish it, so it
        // establishes no winner. When k is true, shiny's reactive may win
        // below it.
        row(
            "reactive",
            "if (k) library(mask); library(shiny); library(mask); library(pattern); \
                reactive(x <- 1); x",
            [possible_x; 3],
            &[Branch("mask"), Full("shiny"), Full("mask"), Full("pattern")],
        ),
        row(
            "reactive",
            "while (k) library(mask); library(shiny); library(mask); \
                reactive(x <- 1, y <- 2); x; y",
            [Answer {
                reads: &[("x", Possible), ("y", Bound)],
                ..none
            }; 3],
            &[Branch("mask"), Full("shiny"), Full("mask")],
        ),
        row(
            "reactive",
            &format!("library(mask); library(shiny); f <- function() {{ {repeat} }}"),
            [Answer {
                paths: source_a.paths,
                ..bound_y
            }; 3],
            &[Full("mask"), Full("shiny"), Branch("mask")],
        ),
        row("reactive", repeat, [bound_y; 3], &[
            Branch("mask"),
            Full("mask"),
            Full("shiny"),
        ])
        .followed_by(later),
        // The branch ends inside the helper, not at an offset in the
        // caller, so the attach of `mask` has unknown coverage at `g()`.
        row(
            "reactive",
            &format!("g <- function() {{ {repeat} }}; g()"),
            [bound_y; 3],
            &[Branch("mask"), Unknown("mask"), Full("mask"), Full("shiny")],
        )
        .followed_by(later),
        row(
            "reactive",
            &format!("if (k) {{ library(rlang); g <- function() {{ {producer} }} }}"),
            [exact; 3],
            &[Branch("rlang")],
        ),
        row(
            "reactive",
            &format!(
                "if (k) {{ library(rlang); \
                g <- function() {{ h <- function() {{ {producer} }} }} }}"
            ),
            [exact; 3],
            &[Branch("rlang")],
        ),
        row(
            "reactive",
            "reactive({ x <- 1 })",
            [reactive, reactive, none],
            &[Branch("shiny")],
        )
        .preceded_by("if (k) library(shiny); ")
        .exception(FileWitness),
        row(
            "reactive",
            "library(mask); if (k) library(shiny); reactive({ x <- 1 })",
            [reactive; 3],
            &[Full("mask"), Branch("shiny")],
        ),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() reactive({ x <- 1 })",
            lazy(reactive, none),
            &[Branch("shiny")],
        )
        .exception(FileWitness),
        row(
            "c",
            "if (k) library(magrittr); x %<>% identity()",
            [Answer {
                warnings: &[Attach("%<>%", "magrittr", OPERATOR_SITE)],
                reads: &[("x", Unbound)],
                ..none
            }; 3],
            &[Branch("magrittr")],
        ),
        row(
            "c",
            writer,
            [operator_warning, operator_warning, operator],
            &[Branch("magrittr")],
        )
        .preceded_by("if (k) library(magrittr); ")
        .exception(FileWitness),
        row(
            "reactive",
            &format!("if (k) library(shiny); reactive({{ library(rlang) }}); {producer}"),
            [disputed_reactive; 3],
            &[Branch("shiny"), Unknown("rlang")],
        ),
        row(
            "reactive",
            "if (k) library(shiny); reactive({ source('a.R', local = TRUE); \
                base::source(helper) })",
            [disputed_helper; 3],
            &[Branch("shiny")],
        ),
        row(
            "c",
            &format!("on.exit({{ source('rlang.R'); {producer} }})"),
            lazy(
                Answer {
                    warnings: &[Shadow("quote", Witness("quote", 0))],
                    ..hook_source
                },
                hook_source,
            ),
            &[Full("rlang")],
        )
        .known_gap(KnownGap::FileHookShadow),
        row(
            "c",
            "on.exit({ if (k) library(shiny) }); \
                f <- function() reactive({x <- 1})",
            lazy(reactive, none),
            &[Branch("shiny")],
        )
        .exception(FileWitness),
        row(
            "local",
            "if (k) source('mask.R'); local({ x <- 1 })",
            [Answer {
                paths: &["mask.R"],
                warnings: &[Attach("local", "mask", Witness("source('mask.R')", 0))],
                ..none
            }; 3],
            &[Branch("mask")],
        ),
        row(
            "reactive",
            "if (k) library(shiny); reactive({ x <- 1 })",
            [reactive; 3],
            &[Branch("shiny")],
        ),
        row(
            "reactive",
            "if (k) source('shiny.R'); reactive({ x <- 1 })",
            [Answer {
                warnings: sourced_shiny.warnings,
                ..shiny
            }; 3],
            &[Branch("shiny")],
        ),
        row(
            "reactive",
            &format!(
                "while (k) library(shiny); reactive({{ library(rlang) }}); \
                {producer}"
            ),
            [bound_p; 3],
            &[Branch("shiny"), Unknown("rlang")],
        ),
        row(
            "reactive",
            &format!(
                "if (k) library(shiny); \
                f <- function() {{ reactive({{ library(rlang) }}); {producer} }}"
            ),
            lazy(disputed_reactive, bound_p),
            &[Branch("shiny"), Unknown("rlang")],
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); \
                f <- function() { reactive({ source('a.R', local = TRUE); \
                base::source(helper) }) }",
            lazy(disputed_helper, helper),
            &[Branch("shiny")],
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { if (m) library(mask); \
                reactive({ x <- 1 }) }",
            lazy(reactive, none),
            &[Branch("shiny"), Branch("mask")],
        )
        .exception(FileWitness),
        row(
            "reactive",
            "on.exit({ if (k) library(shiny); reactive({ x <- 1 }) })",
            [reactive; 3],
            &[Branch("shiny")],
        ),
        row(
            "c",
            "if (k) library(magrittr); p <- 'a.R'; p %<>% paste0('x'); source(p)",
            [operator_warning; 3],
            &[Branch("magrittr")],
        ),
        row(
            "reactive",
            "while (k) library(shiny); reactive({ source('a.R', local = TRUE); \
                base::source(helper) })",
            [helper; 3],
            &[Branch("shiny")],
        ),
        row(
            "reactive",
            &format!("if (k) source('shiny.R'); reactive({{ library(rlang) }}); {producer}"),
            [Answer {
                paths: shiny.paths,
                warnings: sourced_shiny.warnings,
                ..bound_p
            }; 3],
            &[Branch("shiny"), Unknown("rlang")],
        ),
        row(
            "reactive",
            "if (k) source('shiny.R'); reactive({ source('a.R', local = TRUE); \
                base::source(helper) })",
            [Answer {
                paths: &["shiny.R", "a.R"],
                warnings: sourced_shiny.warnings,
                ..helper
            }; 3],
            &[Branch("shiny")],
        ),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { if (m) library(shiny); \
                reactive({ x <- 1 }) }",
            [second_shiny; 3],
            &[Branch("shiny"), Branch("shiny")],
        ),
    ]);
    for (hook, local_exit) in [
        ("on.exit", Some(KnownGap::LocalExit)),
        ("rlang::on_load", None),
    ] {
        for inner in [
            "f <- function() source(c('a.R'))",
            "shiny::reactive({ source(c('a.R')) })",
        ] {
            for (attach, coverage) in [
                ("if (k) library(mask)", &[Branch("mask")]),
                ("library(mask)", &[Full("mask")]),
            ] {
                for body in [
                    format!("{hook}({{ {attach}; {inner} }})"),
                    format!("{hook}({{ {inner}; {attach} }})"),
                    format!("{hook}({{ {attach} }}); {inner}"),
                    format!("{inner}; {hook}({{ {attach} }})"),
                ] {
                    rows.push(row("c", &body, [none; 3], coverage));
                }
            }
        }
        for inner in ["source(c('a.R'))", "on.exit(source(c('a.R')))"] {
            rows.push(row(
                "c",
                &format!("{hook}({{ if (k) library(mask); {inner} }})"),
                [none; 3],
                &[Branch("mask")],
            ));
        }
        rows.push(row(
            "library",
            &format!(
                "{hook}({{ if (k) library(mask); library(other); \
                f <- function() source(c('a.R')) }})"
            ),
            [none; 3],
            &[Branch("mask"), Unknown("other")],
        ));
        rows.push(row(
            "c",
            &format!("{hook}({{ library(mask) }}); source(c('a.R'))"),
            [source_a; 3],
            &[Full("mask")],
        ));
        let mut after_local = row(
            "c",
            &format!("local({{ {hook}({{ library(mask) }}) }}); source(c('a.R'))"),
            [source_a; 3],
            &[Full("mask")],
        );
        after_local.gap = local_exit;
        rows.push(after_local);
        rows.push(row(
            "c",
            &format!(
                "local({{ {hook}({{ library(mask) }}) }}); \
                f <- function() source(c('a.R'))"
            ),
            [none; 3],
            &[Full("mask")],
        ));
        rows.push(row(
            "c",
            &format!(
                "f <- function() {{ {hook}({{ library(mask) }}) }}; \
                g <- function() source(c('a.R'))"
            ),
            [source_a; 3],
            &[Full("mask")],
        ));
    }
    // `local()` catches the `return()` in every context, so the attach after
    // it runs on some paths only, as if it were under `if (!k)`.
    rows.push(row(
        "c",
        "local({ if (k) return(NULL); library(mask) }); source(c('a.R'))",
        [none; 3],
        &[Branch("mask")],
    ));
    // In every context, `base::return(1)` leaves `evalq()` before
    // `source('a.R')`, but Oak treats `mask::return(1)` as an ordinary
    // call. With two arguments, `base::return()` rejects the call, so
    // neither callee gives Oak an early exit to warn about.
    rows.push(row(
        "return",
        "base::evalq({ if (k) library(mask); return(1); source('a.R') })",
        [Answer {
            warnings: &[Attach("return", "mask", MASK_SITE)],
            ..source_a
        }; 3],
        &[Branch("mask")],
    ));
    rows.push(row(
        "return",
        "base::evalq({ if (k) library(mask); return(1, 2); source('a.R') })",
        [source_a; 3],
        &[Branch("mask")],
    ));
    // Every path that reaches `return(1)` has attached `mask`, whichever
    // arm returns, so `mask::return()` is the only callee. When the first
    // arm attaches, the scan agrees, but typed lookup sees `mask` only as
    // possible: see `test_return_in_a_sibling_arm_keeps_the_first_arm_attached()`
    // in `oak_semantic`.
    for arms in ["library(mask) else return()", "return() else library(mask)"] {
        rows.push(row(
            "return",
            &format!("base::evalq({{ if (k) {arms}; return(1); source('a.R') }})"),
            [source_a; 3],
            &[Branch("mask")],
        ));
    }
    rows.push(row(
        "return",
        "base::evalq({ if (k) library(mask) else if (m) return(); return(1); source('a.R') })",
        [Answer {
            warnings: &[Attach("return", "mask", MASK_SITE)],
            ..source_a
        }; 3],
        &[Branch("mask")],
    ));
    // The first body attaches `mask` on both paths, through different
    // calls, so the second body can only call `mask::return()`.
    let return_after = "; base::evalq({ return(1); source('a.R') })";
    for (first, answer, attaches) in [
        (
            "if (k) { library(mask); base::return() } else library(mask)",
            source_a,
            &[Branch("mask"), Full("mask")],
        ),
        (
            "if (k) { library(mask); base::return() } else if (m) library(mask)",
            Answer {
                warnings: &[Attach("return", "mask", Witness("library(mask)", 1))],
                ..source_a
            },
            &[Branch("mask"), Branch("mask")],
        ),
    ] {
        rows.push(row(
            "return",
            &format!("base::evalq({{ {first} }}){return_after}"),
            [answer; 3],
            attaches,
        ));
    }
    rows.push(
        row(
            "return",
            &format!(
                "base::evalq({{ if (k) library(mask) else {{ library(mask); base::return() }} }})\
                    {return_after}"
            ),
            [Answer {
                warnings: &[Attach("return", "mask", MASK_SITE)],
                ..source_a
            }; 3],
            &[Branch("mask"), Branch("mask")],
        )
        .known_gap(KnownGap::ReturnInterruptsInterval),
    );
    let read_x = Answer {
        reads: &[("x", Bound)],
        ..none
    };
    for (body, expected, unmasked) in [
        ("local({ x <- 1 })", none, none),
        ("local({ x <- 'a.R'; source(x) })", read_x, Answer {
            paths: source_a.paths,
            ..read_x
        }),
        ("source(c('a.R'))", none, source_a),
    ] {
        let definition = format!("f <- function() {{ {body} }}");
        rows.push(row(
            "local, c",
            &format!("{guard}{definition}"),
            [expected; 3],
            &[Branch("mask")],
        ));
        // At `f()` the conditional attach hasn't run, so the call gets
        // the same answer as the definition without the attach.
        rows.push(row(
            "local, c",
            &format!("{definition}; f(); if (k) library(mask)"),
            [unmasked; 3],
            &[Branch("mask")],
        ));
        rows.push(row("local, c", &definition, [unmasked; 3], &[]));
    }
    // The branch ends inside the helper, so the attach of `mask` has
    // unknown coverage at `f()`. The following code gets the same answers
    // as if the conditional attach were written before it.
    for (call, attaches, answers) in [
        ("", &[Branch("mask")][..], [source_a, source_a]),
        ("f(); ", &[Branch("mask"), Unknown("mask")][..], [
            local, none,
        ]),
    ] {
        for (body, expected) in [
            "local({ x <- 1 }); source(c('a.R'))",
            "g <- function() { local({ x <- 1 }); source(c('a.R')) }",
        ]
        .into_iter()
        .zip(answers)
        {
            rows.push(row(
                "local, c",
                &format!("f <- function() {{ if (k) library(mask) }}; {call}{body}"),
                [expected; 3],
                attaches,
            ));
        }
    }
    let shiny_branch = &[Branch("shiny")];
    let both_branches = &[Branch("shiny"), Branch("shiny")];
    let guarded_source = "reactive({ source('a.R', local = TRUE); base::source(helper) })";
    let guarded_library = format!("reactive({{ library(rlang) }}); {producer}");
    let possible_write = lazy(
        Answer {
            warnings: reactive.warnings,
            ..possible_x
        },
        possible_x,
    );
    rows.extend([
        row(
            "reactive",
            &format!("on.exit(if (k) library(shiny)); f <- function() {guarded_source}"),
            lazy(disputed_helper, helper),
            shiny_branch,
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); local({ if (m) library(shiny); \
            reactive({ x <- 1 }) })",
            [second_shiny; 3],
            both_branches,
        ),
        row(
            "reactive",
            "library(shiny); if (m) library(shiny); y <- 'a.R'; \
            reactive({ y <- 'b.R' }); base::source(y)",
            [Answer {
                paths: source_a.paths,
                ..bound_y
            }; 3],
            &[Full("shiny"), Branch("shiny")],
        ),
        row(
            "c",
            "local({ on.exit(library(mask)) }); source(c('a.R'))",
            [source_a; 3],
            &[Full("mask")],
        )
        .known_gap(KnownGap::LocalExit),
        row(
            "reactive",
            &format!(
                "if (k) library(shiny); f <- function() {{ if (m) library(mask); \
                    {guarded_source} }}"
            ),
            lazy(disputed_helper, helper),
            &[Branch("shiny"), Branch("mask")],
        )
        .exception(FileWitness),
        row(
            "reactive",
            &format!(
                "if (k) library(shiny); f <- function() {{ while (m) library(shiny); \
                    {guarded_source} }}"
            ),
            lazy(disputed_helper, helper),
            both_branches,
        )
        .exception(FileWitness),
        row(
            "reactive",
            &format!(
                "if (k) library(shiny); f <- function() {{ if (m) source('shiny.R'); \
                    {guarded_source} }}"
            ),
            [Answer {
                paths: &["shiny.R", "a.R"],
                warnings: sourced_shiny.warnings,
                ..helper
            }; 3],
            both_branches,
        ),
        row(
            "reactive",
            &format!("f <- function() {{ {guarded_source} }}; if (k) library(shiny)"),
            lazy(disputed_helper, helper),
            shiny_branch,
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { reactive({ x <- 1 }); x }",
            possible_write,
            shiny_branch,
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { reactive({ assign('x', 1) }); x }",
            possible_write,
            shiny_branch,
        )
        .exception(FileWitness),
        row(
            "reactive",
            "if (k) library(shiny); on.exit({ if (m) library(shiny); reactive({x <- 1}) })",
            [second_shiny; 3],
            both_branches,
        ),
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { if (m) library(shiny); reactive({}) }",
            [second_shiny; 3],
            both_branches,
        ),
        // With no actual argument, the local branch cannot change its treatment.
        row(
            "reactive",
            "if (k) library(shiny); f <- function() { if (m) library(shiny); reactive() }",
            lazy(reactive, none),
            both_branches,
        )
        .exception(FileWitness),
        row(
            "reactive",
            &guarded_library,
            [disputed_reactive, disputed_reactive, bound_p],
            &[Branch("shiny"), Unknown("rlang")],
        )
        .preceded_by("if (k) library(shiny); ")
        .exception(FileWitness),
        row(
            "reactive",
            guarded_source,
            [disputed_helper, disputed_helper, helper],
            shiny_branch,
        )
        .preceded_by("if (k) library(shiny); ")
        .exception(FileWitness),
        row(
            "reactive",
            "on.exit({ if (k) library(shiny); reactive() })",
            [none; 3],
            shiny_branch,
        ),
        row(
            "reactive",
            "on.exit({ while (k) library(shiny); reactive({ x <- 1 }) })",
            [none; 3],
            shiny_branch,
        ),
        row(
            "reactive",
            &format!("on.exit({{ if (k) library(shiny); f <- function() {guarded_source} }})"),
            lazy(disputed_helper, helper),
            shiny_branch,
        )
        .exception(FileWitness),
        row(
            "reactive",
            &format!("on.exit(if (k) library(shiny)); f <- function() {{ {guarded_library} }}"),
            lazy(disputed_reactive, bound_p),
            &[Branch("shiny"), Unknown("rlang")],
        )
        .exception(FileWitness),
        // Both arms attach shiny in the same place, so mask wins either way.
        row(
            "reactive",
            "run <- function() { reactive(x <- 1); x }; \
                if (k) library(shiny) else library(shiny); library(mask); run()",
            [bound_x; 3],
            &[Branch("shiny"), Full("shiny"), Full("mask")],
        ),
        row(
            "reactive",
            "run <- function() { reactive(x <- 1); x }; library(shiny); library(mask); run()",
            [bound_x; 3],
            &[Full("shiny"), Full("mask")],
        ),
        // Both arms attach mask before the body's attaches, so shiny wins.
        // The body's attaches are recorded where they are written and again
        // at the call.
        row(
            "reactive",
            "run <- function() { library(shiny); library(mask); reactive(x <- 1, y <- 2); x; y }; \
                if (k) library(mask) else library(mask); run()",
            [Answer {
                reads: &[("x", Unbound), ("y", Bound)],
                ..none
            }; 3],
            &[
                Full("shiny"),
                Full("mask"),
                Branch("mask"),
                Full("mask"),
                Full("shiny"),
                Full("mask"),
            ],
        ),
        // When k is true, the later attach of mask does not move it, so
        // shiny wins.
        row(
            "reactive",
            "run <- function() { reactive(x <- 1, y <- 2); x; y }; \
                if (k) library(mask); library(shiny); library(mask); run()",
            [possible_x_bound_y; 3],
            &[Branch("mask"), Full("shiny"), Full("mask")],
        ),
        // When k is true, the body's attach of mask does not move it.
        row(
            "reactive",
            "run <- function() { library(shiny); library(mask); reactive(x <- 1, y <- 2); x; y }; \
                if (k) library(mask); run()",
            [possible_x_bound_y; 3],
            &[
                Full("shiny"),
                Full("mask"),
                Branch("mask"),
                Full("shiny"),
                Full("mask"),
            ],
        ),
        // With flag true, the call may attach shiny above mask.
        row(
            "reactive",
            "run <- function() { reactive(x <- 1); x }; library(mask); \
                m <- paste0('shi', 'ny'); library(m, character.only = flag); run()",
            [possible_x; 3],
            &[Full("mask")],
        ),
        row(
            "reactive",
            "run <- function() { reactive(x <- 1); x }; library(mask); \
                on.exit(if (k) library(shiny)); run()",
            lazy(
                Answer {
                    warnings: &[Attach("reactive", "shiny", SHINY_SITE)],
                    ..possible_x
                },
                possible_x,
            ),
            &[Full("mask"), Branch("shiny")],
        )
        .exception(FileWitness),
        // The first hook can change which library the second one calls.
        row(
            "library",
            "on.exit(if (k) base::library(mask), add = TRUE); \
                on.exit(library(other), add = TRUE, after = TRUE)",
            [none; 3],
            &[Branch("mask"), Unknown("other")],
        ),
        row(
            "library",
            "on.exit(library(other), add = TRUE); \
                on.exit(if (k) base::library(mask), add = TRUE)",
            [none; 3],
            &[Full("other"), Branch("mask")],
        ),
        // Hooks are scanned in registration order, which need not be the
        // order they run in. R runs the second hook first here, so other
        // is attached on every path, but Oak treats the first hook's attach
        // as possible.
        row(
            "library",
            "on.exit(if (k) base::library(mask), add = TRUE); \
                on.exit(library(other), add = TRUE, after = FALSE)",
            [none; 3],
            &[Branch("mask"), Unknown("other")],
        ),
        // Known limit: R runs the second hook first here, so mask may supply
        // library to the first. Oak does not model `after = FALSE`.
        row(
            "library",
            "on.exit(library(other), add = TRUE); \
                on.exit(if (k) base::library(mask), add = TRUE, after = FALSE)",
            [none; 3],
            &[Full("other"), Branch("mask")],
        ),
        // shiny does not export library.
        row(
            "library",
            "on.exit(if (k) library(shiny), add = TRUE); on.exit(library(other), add = TRUE)",
            [none; 3],
            &[Branch("shiny"), Full("other")],
        ),
        // The hook runs after the eager attach.
        row(
            "library",
            "on.exit(if (k) base::library(mask), add = TRUE); library(other)",
            [none; 3],
            &[Branch("mask"), Full("other")],
        ),
    ]);
    // Declared function lookups at arguments. A bare `MatchFun` argument
    // reads the name twice: the value and the function lookup. A string a
    // callee looks up reads `f` before the final read.
    let two_t = Answer {
        reads: &[("t", Bound), ("t", Bound)],
        ..none
    };
    let one_f = Answer {
        reads: &[("f", Bound)],
        ..none
    };
    let two_f = Answer {
        reads: &[("f", Bound), ("f", Bound)],
        ..none
    };
    let function = "f <- function(x) x; ";
    rows.extend([
        row("lapply", "t <- 5; lapply(xs, t)", [two_t; 3], &[]),
        row("lapply", "f <- 'toupper'; lapply('a', f)", [two_f; 3], &[]),
        row("lapply", "lapply(xs, f)", [two_f; 3], &[]).preceded_by(function),
        // Parentheses hide the symbol from `match.fun()`.
        row("lapply", "lapply(xs, (f))", [one_f; 3], &[]).preceded_by(function),
        row(
            "do.call",
            "f <- function() 1; do.call('f', list()); f",
            [two_f; 3],
            &[],
        ),
        row("lapply", "lapply(xs, ('f')); f", [two_f; 3], &[]).preceded_by(function),
        row(
            "lapply",
            "base::lapply(FUN = 'f', X = xs); f",
            [two_f; 3],
            &[],
        )
        .preceded_by(function),
        // `paste` and `attr` match `FUN`, so both calls pass `'f'` as data.
        row("lapply", "lapply(1, 'f', FU = paste); f", [one_f; 3], &[]).preceded_by(function),
        row("lapply", "xs |> lapply(attr, 'f'); f", [one_f; 3], &[]).preceded_by(function),
        // mask's lapply declares nothing, so the read at the string is
        // possible.
        row("lapply", "lapply(xs, 'f'); f", [two_f; 3], &[Branch(
            "mask",
        )])
        .preceded_by("if (k) library(mask); f <- function(x) x; "),
        row("lapply", "lapply(xs, 'f'); f", [one_f; 3], &[])
            .preceded_by("lapply <- function(X, FUN) NULL; f <- function(x) x; "),
        row("lapply", "lapply(xs, 'f'); f", [two_f; 3], &[])
            .preceded_by("if (k) lapply <- function(X, FUN) NULL; f <- function(x) x; "),
        // A later binding may replace `lapply()` before `run()` runs: the
        // lookup is possible, which the reads don't tell apart.
        row(
            "lapply",
            "f <- function(x) \"outer\"; run <- function() { f <- 5; lapply(1, f) }",
            [two_f; 3],
            &[],
        )
        .followed_by("; if (flag) lapply <- function(X, FUN) FUN"),
        // A bare call skips the number and reaches base `lapply()`. In the
        // nested run the number is in the enclosing function.
        row("lapply", "lapply(xs, 'f'); f", [two_f, two_f, one_f], &[])
            .preceded_by("lapply <- 1; f <- function(x) x; ")
            .known_gap(KnownGap::LazySeedCallee),
    ]);
    // `set.R` binds `p` only inside `local()`, so every enclosing scope
    // still sources `a.R`.
    rows.push(row(
        "",
        "p <- 'a.R'; local(source('set.R', local = TRUE)); source(p)",
        [Answer {
            paths: &["set.R", "a.R"],
            reads: &[("p", Bound)],
            ..none
        }; 3],
        &[],
    ));
    for case in rows {
        case.check();
    }
}

/// Unlike the cases in `test_conditional_attach_parity()`, these programs
/// differ in whether `outer()` runs `g()`. Only the single wrapper does.
/// At file scope Oak finds no binding for `outer`, and in the nested
/// program `outer()` only defines `inner()`.
#[test]
fn test_a_wrapper_call_records_the_attaches_of_the_helper_it_runs() {
    let repeat = "if (m) library(mask); y <- 'a.R'; reactive({ y <- 'b.R' }); base::source(y)";
    let body = format!("g <- function() {{ {repeat} }}; g()");
    let after = "; outer(); library(mask); library(shiny)";
    let programs = [
        format!("{body}{after}"),
        format!("outer <- function() {{ {body} }}{after}"),
        format!("outer <- function() {{ inner <- function() {{ {body} }} }}{after}"),
    ];
    // The branch in `g()` has no corresponding range at the call site,
    // so the replayed attach has unknown coverage. All three programs
    // record it at `g()`, but only the single wrapper also records it
    // at `outer()`.
    let attaches = |outer: bool| {
        let mut attaches = vec![
            "Branch(mask) at library(mask) #0",
            "Unknown(mask) at g() #0",
        ];
        if outer {
            attaches.push("Unknown(mask) at outer() #0");
        }
        attaches.extend([
            "Full(mask) at library(mask) #1",
            "Full(shiny) at library(shiny) #0",
        ]);
        attaches.into_iter().map(str::to_string).collect()
    };
    let reads = |outer| {
        [
            ("m", Unbound),
            ("library", Unbound),
            ("mask", Unbound),
            ("reactive", Unbound),
            ("y", Bound),
            ("g", Bound),
            ("outer", outer),
            ("library", Unbound),
            ("mask", Unbound),
            ("library", Unbound),
            ("shiny", Unbound),
        ]
        .into_iter()
        .map(|(name, binding)| (name.to_string(), binding))
        .collect()
    };
    let expected = [(false, Unbound), (true, Bound), (false, Bound)].map(|(runs_g, outer)| {
        WrapperObservation {
            attaches: attaches(runs_g),
            reads: reads(outer),
            warnings: Vec::new(),
            paths: Vec::new(),
        }
    });
    let actual = programs
        .each_ref()
        .map(|code| wrapper_observation(code, None));
    assert_eq!(actual, expected);

    // As in `test_conditional_attach_parity()`, a loader that binds only
    // unrelated names changes no answer of the file-scope program.
    let loader = "oak_before_source <- 1; source('main.R'); oak_after_source <- 2";
    let [top, ..] = &expected;
    assert_eq!(&wrapper_observation(&programs[0], Some(loader)), top);
}

#[derive(Debug, Default, PartialEq)]
struct WrapperObservation {
    attaches: Vec<String>,
    reads: Vec<(String, Boundness)>,
    warnings: Vec<String>,
    paths: Vec<String>,
}

fn wrapper_observation(code: &str, loader: Option<&str>) -> WrapperObservation {
    let (db, file) = parity_workspace(TestDb::new(), code, loader, "reactive", false);
    let index = file.semantic_index(&db);
    let attaches = index
        .semantic_calls()
        .iter()
        .filter_map(|call| {
            let SemanticCallKind::Attach { package, region } = call.kind() else {
                return None;
            };
            let region = match region {
                AttachRegion::Unconditional => "Full",
                AttachRegion::Conditional { .. } => "Branch",
                AttachRegion::Unknown => "Unknown",
            };
            let Witness(text, occurrence) = witness(code, call.range());
            Some(format!("{region}({package}) at {text} #{occurrence}"))
        })
        .collect();
    let mut reads = Vec::new();
    for scope in index.scope_ids() {
        for (site, read) in index.uses(scope).iter() {
            let name = index.symbols(scope).symbol(read.symbol()).name();
            let binding = if index.use_is_bound(scope, site) {
                Bound
            } else if index
                .reaching_bindings(scope, site)
                .any(|(_, bindings)| bindings.definition_count() > 0)
            {
                Possible
            } else {
                Unbound
            };
            reads.push((read.range().start(), name.to_string(), binding));
        }
    }
    reads.sort_by_key(|(start, ..)| *start);
    WrapperObservation {
        attaches,
        reads: reads
            .into_iter()
            .map(|(_, name, binding)| (name, binding))
            .collect(),
        warnings: index
            .diagnostics()
            .iter()
            .map(|diagnostic| format!("{diagnostic:?}"))
            .collect(),
        paths: source_paths(&db, file)
            .into_iter()
            .map(str::to_string)
            .collect(),
    }
}

struct Case<'a> {
    exports: &'a str,
    same_evalq: bool,
    before: &'a str,
    body: String,
    after: &'a str,
    answers: [Answer<'a>; 3],
    attaches: &'a [Coverage<'a>],
    exception: Option<Exception>,
    gap: Option<KnownGap>,
}

fn row<'a>(
    exports: &'a str,
    body: &str,
    answers: [Answer<'a>; 3],
    attaches: &'a [Coverage<'a>],
) -> Case<'a> {
    Case {
        exports,
        same_evalq: false,
        body: body.to_string(),
        before: "",
        after: "",
        answers,
        attaches,
        exception: None,
        gap: None,
    }
}

fn lazy<'a>(file: Answer<'a>, function: Answer<'a>) -> [Answer<'a>; 3] {
    [file, function, function]
}

impl<'a> Case<'a> {
    fn with_same_evalq(mut self) -> Self {
        self.same_evalq = true;
        self
    }

    fn exception(mut self, rule: Exception) -> Self {
        self.exception = Some(rule);
        self
    }

    fn known_gap(mut self, gap: KnownGap) -> Self {
        self.gap = Some(gap);
        self
    }

    fn preceded_by(mut self, before: &'a str) -> Self {
        self.before = before;
        self
    }

    fn followed_by(mut self, after: &'a str) -> Self {
        self.after = after;
        self
    }

    fn check(self) {
        self.check_contract();
        let Self {
            exports,
            same_evalq,
            before,
            body,
            after,
            answers: [file_answer, function_answer, nested_answer],
            attaches,
            ..
        } = self;
        let top = format!("{before}{body}{after}");
        let function = format!("outer <- function() {{ {before}{body} }}{after}");
        let nested =
            format!("outer <- function() {{ {before}inner <- function() {{ {body} }} }}{after}");
        let prior = "oak_before_source";
        let later = "oak_after_source";
        assert!(!top.contains(prior));
        assert!(!top.contains(later));
        let loader = format!("{prior} <- 1; source('main.R'); {later} <- 2");
        let programs = [
            (&top, file_answer, None),
            (&function, function_answer, None),
            (&nested, nested_answer, None),
            (&top, file_answer, Some(loader.as_str())),
        ];
        let mut file_reads = None;
        for (code, expected, loader) in programs {
            let context = (code, loader);
            let setup = |db: TestDb| parity_workspace(db, code, loader, exports, same_evalq);
            let (db, file) = setup(TestDb::new());
            let index = file.semantic_index(&db);
            let mut uses = Vec::new();
            for scope in index.scope_ids() {
                for (site, read) in index.uses(scope).iter() {
                    let name = index.symbols(scope).symbol(read.symbol()).name();
                    // The wrapper call has no counterpart in the file fragment.
                    if name == "outer" {
                        continue;
                    }
                    let binding = if index.use_is_bound(scope, site) {
                        Bound
                    } else if index
                        .reaching_bindings(scope, site)
                        .any(|(_, bindings)| bindings.definition_count() > 0)
                    {
                        Possible
                    } else {
                        Unbound
                    };
                    uses.push((read.range().start(), read.kind(), name, binding));
                }
            }
            uses.sort_by_key(|(start, ..)| *start);
            let mut reads = Vec::new();
            let mut other_reads = Vec::new();
            for (_, kind, name, binding) in uses {
                if expected.reads.iter().any(|(target, _)| *target == name) {
                    reads.push((name, binding));
                } else {
                    other_reads.push((name.to_string(), kind, binding));
                }
            }
            if let Some(top) = &file_reads {
                assert_eq!((context, &other_reads), (context, top));
            } else {
                file_reads = Some(other_reads);
            }
            let warnings: Vec<_> = index
                .diagnostics()
                .iter()
                .map(|diagnostic| match diagnostic {
                    SemanticDiagnostic::AmbiguousCalleeResolution {
                        name,
                        reason:
                            AmbiguityReason::ConditionalAttach {
                                package,
                                attach_range,
                            },
                        ..
                    } => Attach(name, package, witness(code, *attach_range)),
                    SemanticDiagnostic::AmbiguousCalleeResolution {
                        name,
                        reason: AmbiguityReason::LazyShadow { overwrite_range },
                        ..
                    } => Shadow(name, witness(code, *overwrite_range)),
                    SemanticDiagnostic::AmbiguousCalleeResolution {
                        name,
                        reason: AmbiguityReason::ConditionalShadow { binding_range },
                        ..
                    } => Conditional(name, witness(code, *binding_range)),
                    _ => panic!("Unexpected diagnostic: {diagnostic:?} for {code}"),
                })
                .collect();
            let coverage: Vec<_> = index
                .semantic_calls()
                .iter()
                .filter_map(|call| {
                    let SemanticCallKind::Attach { package, region } = call.kind() else {
                        return None;
                    };
                    Some(match region {
                        AttachRegion::Unconditional => Full(package),
                        AttachRegion::Conditional { .. } => Branch(package),
                        AttachRegion::Unknown => Unknown(package),
                    })
                })
                .collect();
            assert_eq!((context, coverage.as_slice()), (context, attaches));
            let paths = source_paths(&db, file);
            let actual = Answer {
                paths: &paths,
                reads: &reads,
                warnings: &warnings,
            };
            assert_eq!((context, actual), (context, expected));
            let kinds: Vec<_> = file.diagnostics(&db).iter().map(finding_kind).collect();
            let expected_kinds = vec!["AmbiguousCalleeResolution"; warnings.len()];
            assert_eq!((context, kinds), (context, expected_kinds));

            let (full, other) = setup(TestDb::with_full_package_lookup());
            super::package_lookup::assert_same_index(&db, file, &full, other);
        }
    }

    fn check_contract(&self) {
        let file = self.answers[0];
        if matches!(self.gap, Some(KnownGap::LazySeedCallee)) {
            // The function run stays strict. The nested run may only lose
            // reads.
            let [_, function, nested] = self.answers;
            assert_eq!((&self.body, function), (&self.body, file));
            let mut reads = file.reads.iter();
            for read in nested.reads {
                assert!(reads.any(|candidate| candidate == read));
            }
            assert!(nested.reads.len() < file.reads.len());
            assert_eq!(
                (&self.body, Answer {
                    reads: file.reads,
                    ..nested
                }),
                (&self.body, file)
            );
            return;
        }
        let file_hook_shadow = matches!(self.gap, Some(KnownGap::FileHookShadow));
        assert_eq!(
            self.answers != [file; 3],
            self.exception.is_some() || file_hook_shadow
        );
        for lazy in &self.answers[1..] {
            // A tag cannot justify extra paths or more definite bindings.
            let mut paths = file.paths.iter();
            for path in lazy.paths {
                assert!(paths.any(|candidate| candidate == path));
            }
            assert_eq!(lazy.reads.len(), file.reads.len());
            for ((name, binding), (top_name, top_binding)) in lazy.reads.iter().zip(file.reads) {
                assert_eq!(name, top_name);
                assert!(*binding != Bound || *top_binding == Bound);
            }
            let permitted = match self.exception {
                Some(SameUnitWitness | FileWitness) => Answer {
                    warnings: lazy.warnings,
                    ..file
                },
                Some(LazyShadow) => Answer {
                    reads: lazy.reads,
                    warnings: lazy.warnings,
                    ..file
                },
                Some(MaskOnlySource) => Answer {
                    paths: lazy.paths,
                    warnings: lazy.warnings,
                    ..file
                },
                None if file_hook_shadow => Answer {
                    warnings: lazy.warnings,
                    ..file
                },
                None => file,
            };
            assert_eq!((&self.body, *lazy), (&self.body, permitted));
        }
    }
}

/// The workspace each parity program runs in, with `code` as `main.R` and,
/// if given, a `loader.R` that sources it.
fn parity_workspace(
    mut db: TestDb,
    code: &str,
    loader: Option<&str>,
    exports: &str,
    same_evalq: bool,
) -> (TestDb, File) {
    if same_evalq {
        // The package exports `evalq()` with base's treatment of `expr`.
        let stubs = db.stub_files();
        let mut files = stubs.files(&db).clone();
        let Some((_, base)) = files.iter().find(|(name, _)| name == "base") else {
            panic!("Missing base stub")
        };
        files.push(("same".into(), *base));
        stubs.set_files(&mut db).to(files);
    }
    install_library(&mut db, &[
        ("mask", &format!("export({exports})"), None, ""),
        ("same", "export(evalq)", None, ""),
        ("other", "export(c, reactive)", None, ""),
        ("rlang", "export(current_env, on_load)", None, ""),
        ("shiny", "export(reactive)", None, ""),
        ("magrittr", "export('%<>%')", None, ""),
        ("front", "export(reactive)", None, "shiny"),
        ("relay", "", None, "shiny, other"),
        ("pattern", "exportPattern('^reactive$')", None, ""),
    ]);
    let mut scripts = vec![
        ("main.R", code),
        ("a.R", "helper <- 'b.R'"),
        ("b.R", "v <- 1"),
        ("attach.R", "library(other)"),
        ("rlang.R", "library(rlang)"),
        ("shiny.R", "library(shiny)"),
        ("mask.R", "library(mask)"),
        ("set.R", "p <- 'b.R'"),
    ];
    let loader_index = scripts.len();
    if let Some(loader) = loader {
        scripts.push(("loader.R", loader));
    }
    let (_, files) = setup_workspace(&mut db, &scripts);
    let file = files[0];
    assert_eq!(file.sourced_by(&db), &files[loader_index..]);
    (db, file)
}

fn witness(code: &str, range: TextRange) -> Witness<'_> {
    let range = Range::<usize>::from(range);
    let text = &code[range.clone()];
    Witness(text, code[..range.start].matches(text).count())
}
