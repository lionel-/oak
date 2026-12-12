# Oak's declarations for functions of base R. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and base 4.5.2 by
# `scripts/stub-signatures.R`, except `c()`. `args(c)` reports only `...`, so
# its signature is written by hand from `?c`.
#
# Checked against every release from R 4.2.0 to 4.6.2. The formals the
# declarations read have the same names, positions and defaults in all of them.
# `source()` gained `catch.aborts` in R 4.4.0, after the formals read here.

evalq <- function(
    expr,
    envir = parent.frame(),
    enclos = if (is.list(envir) || is.pairlist(envir)) {
        parent.frame()
    } else {
        baseenv()
    }
) {
    declare(oak(expr = EvalQ(.(envir))))
}

# `expr` runs in the frame that calls `on.exit()`, when that frame exits.
on.exit <- function(expr = NULL, add = FALSE, after = TRUE) {
    declare(oak(expr = EvalQ(.(parent.frame()), eager = FALSE)))
}

local <- function(expr, envir = new.env()) {
    declare(oak(expr = EvalQ(.(envir))))
}

with <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data))))
}

with.default <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data))))
}

within <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data))))
}

within.data.frame <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data))))
}

quote <- function(expr) {
    declare(oak(expr = Quote, Returns(.(substitute(expr)))))
}

eval <- function(
    expr,
    envir = parent.frame(),
    enclos = if (is.list(envir) || is.pairlist(envir)) {
        parent.frame()
    } else {
        baseenv()
    }
) {
    declare(oak(Eval(.(expr), envir = .(envir))))
}

bquote <- function(expr, where = parent.frame(), splice = FALSE) {
    declare(oak(expr = Bquote))
}

substitute <- function(expr, env) {
    declare(oak(expr = Substitute))
}

library <- function(
    package,
    help,
    pos = 2,
    lib.loc = NULL,
    character.only = FALSE,
    logical.return = FALSE,
    warn.conflicts,
    quietly = FALSE,
    verbose = getOption("verbose"),
    mask.ok,
    exclude,
    include.only,
    attach.required = missing(include.only)
) {
    declare(oak(
        Attach(if (.(character.only)) .(package) else .(substitute(package))),
        PackageName(
            if (.(character.only)) .(package) else .(substitute(package))
        )
    ))
}

require <- function(
    package,
    lib.loc = NULL,
    quietly = FALSE,
    warn.conflicts,
    character.only = FALSE,
    mask.ok,
    exclude,
    include.only,
    attach.required = missing(include.only)
) {
    declare(oak(
        Attach(if (.(character.only)) .(package) else .(substitute(package))),
        PackageName(
            if (.(character.only)) .(package) else .(substitute(package))
        )
    ))
}

requireNamespace <- function(package, ..., quietly = FALSE) {
    declare(oak(PackageName(.(package))))
}

loadNamespace <- function(
    package,
    lib.loc = NULL,
    keep.source = getOption("keep.source.pkgs"),
    partial = FALSE,
    versionCheck = NULL,
    keep.parse.data = getOption("keep.parse.data.pkgs")
) {
    declare(oak(PackageName(.(package))))
}

source <- function(
    file,
    local = FALSE,
    echo = verbose,
    print.eval = echo,
    exprs,
    spaced = use_file,
    verbose = getOption("verbose"),
    prompt.echo = getOption("prompt"),
    max.deparse.length = 150,
    width.cutoff = 60L,
    deparseCtrl = "showAttributes",
    chdir = FALSE,
    catch.aborts = FALSE,
    encoding = getOption("encoding"),
    continue.echo = getOption("continue"),
    skip.echo = 0,
    keep.source = getOption("keep.source")
) {
    declare(oak(Source(
        .(file),
        envir = if (.(local)) .(parent.frame()) else .(globalenv())
    )))
}

assign <- function(
    x,
    value,
    pos = -1,
    envir = as.environment(pos),
    inherits = FALSE,
    immediate = TRUE
) {
    declare(oak(Assign(
        .(x),
        .(value),
        envir = .(envir),
        inherits = .(inherits)
    )))
}

delayedAssign <- function(
    x,
    value,
    eval.env = parent.frame(1),
    assign.env = parent.frame(1)
) {
    declare(oak(Assign(
        .(x),
        .(substitute(value)),
        envir = .(assign.env),
        value_envir = .(eval.env)
    )))
}

c <- function(..., recursive = FALSE, use.names = TRUE) {
    declare(oak(Combine))
}

stop <- function(..., call. = TRUE, domain = NULL) {
    declare(oak(Returns(Never)))
}
