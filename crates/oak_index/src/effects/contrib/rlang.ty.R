# Oak's declarations for functions of rlang. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and rlang 1.3.0.9000 by
# `scripts/stub-signatures.R`.
#
# Checked against every release from rlang 1.0.2 to 1.3.0: the signatures are
# the same in all of them.

current_env <- function() {
    declare(oak({
        Returns(Environment(.(parent.frame())))
    }))
}

global_env <- function() {
    declare(oak({
        Returns(Environment(.(globalenv())))
    }))
}

caller_env <- function(n = 1) {
    declare(oak({
        Returns(
            if (.(missing(n))) Environment(.(parent.frame(2))) else Environment
        )
    }))
}

env <- function(...) {
    declare(oak({
        Returns(Environment)
    }))
}

`%<~%` <- function(lhs, rhs) {
    declare(oak({
        BindingOperator
    }))
}

# `expr` runs in `env` when the package that calls `on_load()` is loaded.
on_load <- function(expr, env = parent.frame(), ns = topenv(env)) {
    declare(oak({
        Eval(.(substitute(expr)), envir = .(env), eager = FALSE)
    }))
}
