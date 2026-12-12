//! Named scenarios whose type answers reach a fixpoint cycle in `oak_types`
//! without a source cycle, so no `oak_db` cycle handler fires.
//!
//! Salsa reports a cycle under the query entered first, which depends on the
//! order the `oak_types` driver reads its answers in. The first edits of each
//! scenario keep the cycle and change a constant, so consecutive checkpoints
//! converge it again from another entry. The last two break and restore it.

use oak_semantic::fuzz::Expr;
use oak_semantic::fuzz::LoopForm;
use oak_semantic::fuzz::Stmt;

use super::program;
use super::replace;
use super::scripts;
use crate::fuzz::build::call;
use crate::fuzz::build::source;
use crate::fuzz::scenario::Query;
use crate::fuzz::scenario::Scenario;
use crate::fuzz::spec::FileId;

fn read(name: &str) -> Expr {
    Expr::Ident(name.to_string())
}

/// `c(name, constant)`.
fn fold(name: &str, constant: &str) -> Expr {
    Expr::Apply {
        package: None,
        name: "c".to_string(),
        args: vec![read(name), Expr::Str(constant.to_string())],
    }
}

/// `a.R` grows `val_0` in a loop, so the definition in the loop body reads
/// itself through the loop's back edge. `b.R` sources `a.R` and reads the
/// grown value. Binding a constant in the body breaks the cycle.
pub(super) fn loop_definition_reaches_itself() -> Scenario {
    let growing = |form: LoopForm, value: Expr| {
        program(vec![
            Stmt::bind("val_0", Expr::Str("a".to_string())),
            Stmt::Loop {
                form,
                body: vec![Stmt::bind("val_0", value)],
            },
        ])
    };
    let initial = scripts(vec![
        ("a.R", growing(LoopForm::For, fold("val_0", "b"))),
        (
            "b.R",
            program(vec![source("a.R"), Stmt::bind("val_1", read("val_0"))]),
        ),
    ]);
    let ops = vec![
        replace(FileId(0), growing(LoopForm::For, fold("val_0", "c"))),
        replace(
            FileId(0),
            growing(
                LoopForm::While {
                    condition: Expr::Logical(None),
                },
                fold("val_0", "c"),
            ),
        ),
        replace(FileId(0), growing(LoopForm::For, Expr::Num(1))),
        replace(FileId(0), growing(LoopForm::For, fold("val_0", "b"))),
    ];
    Scenario::cold(initial, Query::Diagnostics(FileId(1)), ops)
}

/// `main.R` sources `a.R` twice with `val_x` bound between the calls, and
/// `a.R` binds `val_y` to `val_x`. `main.R`'s `val_x` reads `a.R`'s `val_y`
/// from the first call, whose definition reads `val_x` as of the second call,
/// which is `main.R`'s `val_x` again.
pub(super) fn source_call_value_reaches_itself() -> Scenario {
    let main = |constant: &str, value: Expr| {
        program(vec![
            source("a.R"),
            Stmt::If {
                condition: read("val_k"),
                then: vec![Stmt::bind("val_x", Expr::Str(constant.to_string()))],
                otherwise: vec![Stmt::bind("val_x", value)],
            },
            source("a.R"),
        ])
    };
    let initial = scripts(vec![
        ("main.R", main("a", fold("val_y", "a"))),
        ("a.R", program(vec![Stmt::bind("val_y", read("val_x"))])),
    ]);
    let ops = vec![
        replace(FileId(0), main("c", fold("val_y", "a"))),
        replace(FileId(0), main("d", fold("val_y", "a"))),
        replace(FileId(0), main("d", Expr::Num(1))),
        replace(FileId(0), main("d", fold("val_y", "a"))),
    ];
    Scenario::cold(initial, Query::Diagnostics(FileId(0)), ops)
}

/// `app.R` is a Shiny entry file, so it reads its `R/` sibling's bindings at
/// the sibling's end. Its `val_x` reads `R/a.R`'s `val_y`, whose definition
/// reads `val_x` as of `app.R`'s `source("R/a.R")`, which is `app.R`'s
/// `val_x` again.
pub(super) fn shiny_sibling_reads_reach_each_other() -> Scenario {
    shiny_support_reads_reach_each_other("R/a.R")
}

/// [`shiny_sibling_reads_reach_each_other()`] with `global.R`, which the Shiny
/// loader also runs before `app.R`, in place of the `R/` sibling.
pub(super) fn shiny_global_reads_reach_each_other() -> Scenario {
    shiny_support_reads_reach_each_other("global.R")
}

/// `app.R` binds `val_x` from `support`'s `val_y` and then sources `support`,
/// whose `val_y` reads `val_x` back as of that call.
fn shiny_support_reads_reach_each_other(support: &str) -> Scenario {
    let app = |constant: &str, otherwise: Expr| {
        program(vec![
            Stmt::If {
                condition: read("val_k"),
                then: vec![Stmt::bind("val_x", Expr::Str(constant.to_string()))],
                otherwise: vec![Stmt::bind("val_x", otherwise)],
            },
            source(support),
            call("shinyApp"),
        ])
    };
    let initial = scripts(vec![
        ("app.R", app("a", fold("val_y", "a"))),
        (
            support,
            program(vec![Stmt::If {
                condition: read("val_k"),
                then: vec![Stmt::bind("val_y", Expr::Str("b".to_string()))],
                otherwise: vec![Stmt::bind("val_y", fold("val_x", "b"))],
            }]),
        ),
    ]);
    let ops = vec![
        replace(FileId(0), app("c", fold("val_y", "a"))),
        replace(FileId(0), app("d", fold("val_y", "a"))),
        replace(FileId(0), app("d", Expr::Num(1))),
        replace(FileId(0), app("d", fold("val_y", "a"))),
    ];
    Scenario::cold(initial, Query::Diagnostics(FileId(0)), ops)
}
