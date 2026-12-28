# Oak's declarations for functions of shiny. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and shiny 1.14.0 by
# `scripts/stub-signatures.R`.
#
# Checked against every release from shiny 1.7.1 to 1.16.0: the signatures are
# the same in all of them.
#
# Each function captures its expression and runs it later, each time it
# reacts, in a new frame whose parent is the caller.

observe <- function(
    x,
    env = parent.frame(),
    quoted = FALSE,
    ...,
    label = NULL,
    suspended = FALSE,
    priority = 0,
    domain = getDefaultReactiveDomain(),
    autoDestroy = TRUE,
    ..stacktraceon = TRUE
) {
    declare(oak({
        Eval(
            .(substitute(x)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

reactive <- function(
    x,
    env = parent.frame(),
    quoted = FALSE,
    ...,
    label = NULL,
    domain = getDefaultReactiveDomain(),
    ..stacktraceon = TRUE
) {
    declare(oak({
        Eval(
            .(substitute(x)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

renderPlot <- function(
    expr,
    width = "auto",
    height = "auto",
    res = 72,
    ...,
    alt = NA,
    env = parent.frame(),
    quoted = FALSE,
    execOnResize = FALSE,
    outputArgs = list()
) {
    declare(oak({
        Eval(
            .(substitute(expr)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

renderPrint <- function(
    expr,
    env = parent.frame(),
    quoted = FALSE,
    width = getOption("width"),
    outputArgs = list()
) {
    declare(oak({
        Eval(
            .(substitute(expr)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

renderTable <- function(
    expr,
    striped = FALSE,
    hover = FALSE,
    bordered = FALSE,
    spacing = c("s", "xs", "m", "l"),
    width = "auto",
    align = NULL,
    rownames = FALSE,
    colnames = TRUE,
    digits = NULL,
    na = "NA",
    ...,
    env = parent.frame(),
    quoted = FALSE,
    outputArgs = list()
) {
    declare(oak({
        Eval(
            .(substitute(expr)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

renderText <- function(
    expr,
    env = parent.frame(),
    quoted = FALSE,
    outputArgs = list(),
    sep = " "
) {
    declare(oak({
        Eval(
            .(substitute(expr)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}

renderUI <- function(
    expr,
    env = parent.frame(),
    quoted = FALSE,
    outputArgs = list()
) {
    declare(oak({
        Eval(
            .(substitute(expr)),
            envir = .(new.env(parent = parent.frame())),
            eager = FALSE
        )
    }))
}
