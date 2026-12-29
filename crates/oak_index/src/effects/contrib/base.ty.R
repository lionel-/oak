# Oak's declarations for functions of base R. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and base 4.5.2 by
# `scripts/stub-signatures.R`, except those of `c()` and `return()`, which are
# written by hand. `args(c)` reports only `...`, so the signature of `c()`
# comes from `?c`. The primitive `return()` has no formals, so its signature
# is synthetic (see its declaration).
#
# The generated signatures are checked against every release from R 4.2.0 to
# 4.6.2, except those with `BareName` tags, which are checked against R 4.3.1,
# 4.4.1 and 4.5.2. The formals the declarations read have the same names,
# positions and defaults in all of them.
# In R 4.4.0, `source()` gained `catch.aborts` and `Reduce()` gained
# `simplify`, both after the formals read here.

environment <- function(fun = NULL) {
    declare(oak({
        Returns(if (.(missing(fun))) Environment(.(parent.frame())))
    }))
}

globalenv <- function() {
    declare(oak({
        Returns(Environment(.(globalenv())))
    }))
}

parent.frame <- function(n = 1) {
    declare(oak({
        Returns(
            if (.(missing(n))) Environment(.(parent.frame(2))) else Environment
        )
    }))
}

new.env <- function(hash = TRUE, parent = parent.frame(), size = 29L) {
    declare(oak({
        Returns(Environment(.(new.env(parent = parent))))
    }))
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
    declare(oak({
        Returns(Eval(
            .(substitute(expr)),
            envir = .(envir),
            enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos)
        ))
    }))
}

# `expr` runs in the frame that calls `on.exit()`, when that frame exits.
on.exit <- function(expr = NULL, add = FALSE, after = TRUE) {
    declare(oak({
        Eval(.(substitute(expr)), eager = FALSE)
    }))
}

# R evaluates the default `new.env()` in the caller, so its parent is the
# caller's frame.
local <- function(expr, envir = new.env()) {
    declare(oak({
        Returns(Eval(
            .(substitute(expr)),
            envir = if (.(missing(envir))) {
                .(new.env(parent = parent.frame()))
            } else {
                .(envir)
            }
        ))
    }))
}

with <- function(data, expr, ...) {
    declare(oak({
        Returns(Eval(
            .(substitute(expr)),
            envir = .(data),
            enclos = .(parent.frame())
        ))
    }))
}

with.default <- function(data, expr, ...) {
    declare(oak({
        Returns(Eval(
            .(substitute(expr)),
            envir = .(data),
            enclos = .(parent.frame())
        ))
    }))
}

# `within()` returns the modified data, not the value of `expr`.
within <- function(data, expr, ...) {
    declare(oak({
        Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame()))
    }))
}

within.data.frame <- function(data, expr, ...) {
    declare(oak({
        Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame()))
    }))
}

quote <- function(expr) {
    declare(oak({
        Returns(.(substitute(expr)))
    }))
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
    declare(oak({
        Returns(Eval(
            .(expr),
            envir = .(envir),
            enclos = if (.(missing(enclos))) .(parent.frame()) else .(enclos)
        ))
    }))
}

bquote <- function(expr, where = parent.frame(), splice = FALSE) {
    declare(oak({
        Returns(Bquote(
            .(substitute(expr)),
            where = .(where),
            splice = .(splice)
        ))
    }))
}

# `env` has no default. R reads a missing `env` as the caller's frame.
substitute <- function(expr, env) {
    declare(oak({
        Returns(Substitute(
            .(substitute(expr)),
            env = if (.(missing(env))) .(parent.frame()) else .(env)
        ))
    }))
}

get <- function(
    x,
    pos = -1L,
    envir = as.environment(pos),
    mode = "any",
    inherits = TRUE
) {
    declare(oak({
        Returns(Get(.(x)))
    }))
}

# `get0()` returns `ifnotfound` when the lookup finds nothing, so the
# lookup doesn't supply its whole result.
get0 <- function(
    x,
    envir = pos.to.env(-1L),
    mode = "any",
    inherits = TRUE,
    ifnotfound = NULL
) {
    declare(oak({
        Get(.(x))
    }))
}

# `do.call()` looks a string up in `envir`, by default the caller's frame.
do.call <- function(what, args, quote = FALSE, envir = parent.frame()) {
    declare(oak({
        if (.(is.character(what))) GetFunction(.(what), envir = .(envir))
    }))
}

match.fun <- function(FUN, descend = TRUE) {
    declare(oak({
        Returns(MatchFun(.(FUN)))
    }))
}

lapply <- function(X, FUN, ...) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

sapply <- function(X, FUN, ..., simplify = TRUE, USE.NAMES = TRUE) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

vapply <- function(X, FUN, FUN.VALUE, ..., USE.NAMES = TRUE) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

mapply <- function(
    FUN,
    ...,
    MoreArgs = NULL,
    SIMPLIFY = TRUE,
    USE.NAMES = TRUE
) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

.mapply <- function(FUN, dots, MoreArgs) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

apply <- function(X, MARGIN, FUN, ..., simplify = TRUE) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

outer <- function(X, Y, FUN = "*", ...) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

# `kronecker()` calls `.kronecker()`, which calls `outer()`. Its `match.fun()`
# recovers the symbol `FUN`, not the one written at the call, so only a string
# names a function. It looks the string up from `.kronecker()`'s frame,
# enclosed by namespace:base, whose parent is the global environment: the
# caller's local frames are never searched. Bindings inside the execution
# frames are ignored, which is an approximation.
kronecker <- function(X, Y, FUN = "*", make.dimnames = FALSE, ...) {
    declare(oak({
        if (.(is.character(FUN))) {
            GetFunction(.(FUN), envir = .(asNamespace("base")))
        }
    }))
}

tapply <- function(X, INDEX, FUN = NULL, ..., default = NA, simplify = TRUE) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

sweep <- function(x, MARGIN, STATS, FUN = "-", check.margin = TRUE, ...) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

eapply <- function(env, FUN, ..., all.names = FALSE, USE.NAMES = TRUE) {
    declare(oak({
        MatchFun(.(FUN))
    }))
}

Map <- function(f, ...) {
    declare(oak({
        MatchFun(.(f))
    }))
}

Reduce <- function(
    f,
    x,
    init,
    right = FALSE,
    accumulate = FALSE,
    simplify = TRUE
) {
    declare(oak({
        MatchFun(.(f))
    }))
}

Filter <- function(f, x) {
    declare(oak({
        MatchFun(.(f))
    }))
}

Find <- function(f, x, right = FALSE, nomatch = NULL) {
    declare(oak({
        MatchFun(.(f))
    }))
}

Position <- function(f, x, right = FALSE, nomatch = NA_integer_) {
    declare(oak({
        MatchFun(.(f))
    }))
}

Negate <- function(f) {
    declare(oak({
        MatchFun(.(f))
    }))
}

# `Vectorize()` never hands `FUN` to `match.fun()`. `formals(FUN)` looks a
# string up as a function and finds no formals for any other non-function, and
# the wrapper passes the value to `mapply()` through `do.call()`. Only a string
# names a function. `formals()` looks it up from Vectorize's own frame,
# enclosed by namespace:base, whose parent is the global environment: the
# caller's local frames are never searched. Bindings inside the execution
# frames are ignored, which is an approximation.
Vectorize <- function(
    FUN,
    vectorize.args = arg.names,
    SIMPLIFY = TRUE,
    USE.NAMES = TRUE
) {
    declare(oak({
        if (.(is.character(FUN))) {
            GetFunction(.(FUN), envir = .(asNamespace("base")))
        }
    }))
}

.S3method <- function(generic, class, method) {
    declare(oak({
        MatchFun(.(method))
    }))
}

args <- function(name) {
    declare(oak(name = BareName))
}

formals <- function(fun = sys.function(sys.parent()), envir = parent.frame()) {
    declare(oak(fun = BareName))
}

debug <- function(fun, text = "", condition = NULL, signature = NULL) {
    declare(oak(fun = BareName))
}

debugonce <- function(fun, text = "", condition = NULL, signature = NULL) {
    declare(oak(fun = BareName))
}

# `tracer` and `exit` take a function or an unevaluated expression.
trace <- function(
    what,
    tracer,
    exit,
    at,
    print,
    signature,
    where = topenv(parent.frame()),
    edit = FALSE
) {
    declare(oak(what = BareName, tracer = BareName, exit = BareName))
}

UseMethod <- function(generic, object) {
    declare(oak({
        ForwardCallerArguments
    }))
}

NextMethod <- function(generic = NULL, object = NULL, ...) {
    declare(oak({
        ForwardCallerArguments
    }))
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
        package = PackageName,
        {
            Attach(
                if (.(character.only)) .(package) else .(substitute(package))
            )
        }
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
        package = PackageName,
        {
            Attach(
                if (.(character.only)) .(package) else .(substitute(package))
            )
        }
    ))
}

requireNamespace <- function(package, ..., quietly = FALSE) {
    declare(oak(package = PackageName))
}

loadNamespace <- function(
    package,
    lib.loc = NULL,
    keep.source = getOption("keep.source.pkgs"),
    partial = FALSE,
    versionCheck = NULL,
    keep.parse.data = getOption("keep.parse.data.pkgs")
) {
    declare(oak(package = PackageName))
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
    declare(oak({
        Source(
            .(file),
            envir = if (.(is.environment(local))) {
                .(local)
            } else if (.(local)) {
                .(parent.frame())
            } else {
                .(globalenv())
            }
        )
    }))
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
    declare(oak({
        Assign(
            .(x),
            .(value),
            envir = if (.(missing(envir))) {
                if (.(missing(pos))) .(parent.frame()) else .(envir)
            } else {
                .(envir)
            },
            inherits = .(inherits)
        )
    }))
}

delayedAssign <- function(
    x,
    value,
    eval.env = parent.frame(1),
    assign.env = parent.frame(1)
) {
    declare(oak({
        Assign(
            .(x),
            .(substitute(value)),
            envir = .(assign.env),
            value_envir = .(eval.env)
        )
    }))
}

c <- function(..., recursive = FALSE, use.names = TRUE) {
    declare(oak({
        Returns(Combine(
            ...,
            recursive = .(recursive),
            use.names = .(use.names)
        ))
    }))
}

stop <- function(..., call. = TRUE, domain = NULL) {
    declare(oak({
        Returns(Never)
    }))
}

# The primitive `return()` has no formals. The synthetic `value` names the
# operand and gives its default, `NULL`, for `return()` with no argument.
# Oak matches the single argument by position, ignoring its tag as R does.
return <- function(value = NULL) {
    declare(oak({
        ReturnEarly(.(value))
    }))
}
