//! A declared function lookup at an argument doesn't change the type of the
//! argument expression: the value read types a bare name, and a string keeps
//! its literal type even when it names a function. Each row runs at file
//! scope, in a function and in a nested function.

use oak_db::OakDatabase;

use crate::support::install_package;
use crate::support::type_at;
use crate::support::upsert;

#[test]
fn test_argument_lookups_keep_the_expression_type() {
    for (body, needle, expected) in [
        // `lapply()` calls base `t()`, but the argument reads the local 5.
        ("t <- 5; lapply(xs, t)", "t)", "5"),
        ("t <- 5; match.fun(t)", "t)", "5"),
        ("f <- 'toupper'; lapply('a', f)", "f)", "\"toupper\""),
        ("f <- function(x) x; lapply(xs, f)", "f)", "function(x)"),
        (
            "if (k) f <- 5 else f <- 'a'; lapply(xs, f)",
            "f)",
            "5 | \"a\"",
        ),
        ("f <- 5; lapply(xs, f); g(f)", "f)", "5"),
        // A conditional binding, and a character vector of unknown length.
        (
            "f <- 'toupper'; if (k) f <- 5; lapply(xs, f)",
            "f)",
            "\"toupper\" | 5",
        ),
        (
            "f <- 'toupper'; for (i in xs) f <- c(f, 'a'); lapply(xs, f)",
            "f)",
            "character[?]",
        ),
        // A string that names a function is still a string.
        (
            "f <- function() 1; do.call(\"f\", list())",
            "\"f\"",
            "\"f\"",
        ),
        ("f <- function(x) x; lapply(xs, ('f'))", "'f'", "\"f\""),
        ("f <- function(x) x; lapply(xs, ('f'))", "('f')", "\"f\""),
        (
            "f <- function(x) x; base::lapply(FUN = 'f', X = xs)",
            "'f'",
            "\"f\"",
        ),
    ] {
        for code in [
            body.to_string(),
            format!("outer <- function() {{ {body} }}"),
            format!("outer <- function() {{ inner <- function() {{ {body} }} }}"),
        ] {
            let mut db = OakDatabase::new();
            install_package(&mut db, "base", None, &[(
                "base.R",
                "t <- function(x) NULL\nlapply <- function(X, FUN, ...) NULL\n\
                 match.fun <- function(FUN, descend = TRUE) NULL\n\
                 do.call <- function(what, args, quote = FALSE, envir = parent.frame()) NULL\n\
                 toupper <- function(x) NULL\nlist <- function(...) NULL\n\
                 c <- function(...) NULL\n",
            )]);
            let file = upsert(&mut db, "main.R", &code);
            let actual = type_at(&db, file, needle);
            assert_eq!((&code, actual.as_deref()), (&code, Some(expected)));
        }
    }
}
