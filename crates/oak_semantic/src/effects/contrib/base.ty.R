# Oak's declarations for functions of base R. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and base 4.5.2 by
# `scripts/stub-signatures.R`, except `c()`. `args(c)` reports only `...`, so
# its signature is written by hand from `?c`.
#
# Checked against every release from R 4.2.0 to 4.6.2. The formals the
# declarations read have the same names, positions and defaults in all of them.
# In R 4.4.0, `source()` gained `catch.aborts` and `Reduce()` gained
# `simplify`, both after the formals read here.

environment <- function(fun = NULL) {
    declare(oak(Returns(if (.(missing(fun))) Environment(.(parent.frame())))))
}

globalenv <- function() {
    declare(oak(Returns(Environment(.(globalenv())))))
}

parent.frame <- function(n = 1) {
    declare(oak(Returns(
        if (.(missing(n))) Environment(.(parent.frame(2))) else Environment
    )))
}

new.env <- function(hash = TRUE, parent = parent.frame(), size = 29L) {
    declare(oak(Returns(Environment(.(new.env(parent = parent))))))
}

evalq <- function(
    expr,
    envir = parent.frame(),
    enclos = if (is.list(envir) || is.pairlist(envir)) {
        parent.frame()
    } else {
        baseenv()
    }
) {
    declare(oak(
        expr = EvalQ(
            .(envir),
            enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos)
        )
    ))
}

# `expr` runs in the frame that calls `on.exit()`, when that frame exits.
on.exit <- function(expr = NULL, add = FALSE, after = TRUE) {
    declare(oak(expr = EvalQ(eager = FALSE)))
}

# R evaluates the default `new.env()` in the caller, so its parent is the
# caller's frame.
local <- function(expr, envir = new.env()) {
    declare(oak(
        expr = EvalQ(
            if (.(missing(envir))) {
                .(new.env(parent = parent.frame()))
            } else {
                .(envir)
            }
        )
    ))
}

with <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))
}

with.default <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))
}

within <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))
}

within.data.frame <- function(data, expr, ...) {
    declare(oak(expr = EvalQ(.(data), enclos = .(parent.frame()))))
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
    declare(oak(Eval(
        .(expr),
        envir = .(envir),
        enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos)
    )))
}

bquote <- function(expr, where = parent.frame(), splice = FALSE) {
    declare(oak(expr = Bquote(where = .(where), splice = .(splice))))
}

# `env` has no default. R reads a missing `env` as the caller's frame.
substitute <- function(expr, env) {
    declare(oak(
        expr = Substitute(
            env = if (.(missing(env))) .(parent.frame()) else .(env)
        )
    ))
}

get <- function(
    x,
    pos = -1L,
    envir = as.environment(pos),
    mode = "any",
    inherits = TRUE
) {
    declare(oak(x = Get))
}

get0 <- function(
    x,
    envir = pos.to.env(-1L),
    mode = "any",
    inherits = TRUE,
    ifnotfound = NULL
) {
    declare(oak(x = Get))
}

do.call <- function(what, args, quote = FALSE, envir = parent.frame()) {
    declare(oak(what = GetFunction))
}

match.fun <- function(FUN, descend = TRUE) {
    declare(oak(FUN = MatchFun))
}

lapply <- function(X, FUN, ...) {
    declare(oak(FUN = MatchFun))
}

sapply <- function(X, FUN, ..., simplify = TRUE, USE.NAMES = TRUE) {
    declare(oak(FUN = MatchFun))
}

vapply <- function(X, FUN, FUN.VALUE, ..., USE.NAMES = TRUE) {
    declare(oak(FUN = MatchFun))
}

mapply <- function(
    FUN,
    ...,
    MoreArgs = NULL,
    SIMPLIFY = TRUE,
    USE.NAMES = TRUE
) {
    declare(oak(FUN = MatchFun))
}

.mapply <- function(FUN, dots, MoreArgs) {
    declare(oak(FUN = MatchFun))
}

apply <- function(X, MARGIN, FUN, ..., simplify = TRUE) {
    declare(oak(FUN = MatchFun))
}

outer <- function(X, Y, FUN = "*", ...) {
    declare(oak(FUN = MatchFun))
}

# `match.fun()` runs in `outer()`, two calls down, where the symbol it recovers
# is `FUN`, not the one written at the call. Only a string names a function.
kronecker <- function(X, Y, FUN = "*", make.dimnames = FALSE, ...) {
    declare(oak(FUN = GetFunction))
}

tapply <- function(X, INDEX, FUN = NULL, ..., default = NA, simplify = TRUE) {
    declare(oak(FUN = MatchFun))
}

sweep <- function(x, MARGIN, STATS, FUN = "-", check.margin = TRUE, ...) {
    declare(oak(FUN = MatchFun))
}

eapply <- function(env, FUN, ..., all.names = FALSE, USE.NAMES = TRUE) {
    declare(oak(FUN = MatchFun))
}

Map <- function(f, ...) {
    declare(oak(f = MatchFun))
}

Reduce <- function(
    f,
    x,
    init,
    right = FALSE,
    accumulate = FALSE,
    simplify = TRUE
) {
    declare(oak(f = MatchFun))
}

Filter <- function(f, x) {
    declare(oak(f = MatchFun))
}

Find <- function(f, x, right = FALSE, nomatch = NULL) {
    declare(oak(f = MatchFun))
}

Position <- function(f, x, right = FALSE, nomatch = NA_integer_) {
    declare(oak(f = MatchFun))
}

Negate <- function(f) {
    declare(oak(f = MatchFun))
}

# `Vectorize()` never hands `FUN` to `match.fun()`. `formals(FUN)` looks a
# string up as a function and finds no formals for any other non-function, and
# the wrapper passes the value to `mapply()` through `do.call()`. Only a string
# names a function.
Vectorize <- function(
    FUN,
    vectorize.args = arg.names,
    SIMPLIFY = TRUE,
    USE.NAMES = TRUE
) {
    declare(oak(FUN = GetFunction))
}

.S3method <- function(generic, class, method) {
    declare(oak(method = MatchFun))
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
        envir = if (.(is.environment(local))) {
            .(local)
        } else if (.(local)) {
            .(parent.frame())
        } else {
            .(globalenv())
        }
    )))
}

# The default `envir = as.environment(pos)` is uninterpretable. With `pos`
# omitted too, it is the frame `assign()` is called from. With `pos` alone,
# `.(envir)` reads that default, an environment Oak can't identify.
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
        envir = if (.(missing(envir))) {
            if (.(missing(pos))) .(parent.frame()) else .(envir)
        } else {
            .(envir)
        },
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
    declare(oak(Combine(
        ...,
        recursive = .(recursive),
        use.names = .(use.names)
    )))
}

stop <- function(..., call. = TRUE, domain = NULL) {
    declare(oak(Returns(Never)))
}
