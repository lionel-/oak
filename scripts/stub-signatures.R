# Print stub skeletons for functions of an installed package, to start or
# refresh a `.ty.R` stub.
#
# Usage: Rscript scripts/stub-signatures.R <package> <function>...
#
# Each skeleton is `name <- function(<formals>) {}` with the formals the
# installed function has. A primitive has no R formals, so its formals come
# from `args()`, as `crates/oak_sidecar/scripts/primitives.R` does. The first
# line names the R and package versions, for the stub's header.

args <- commandArgs(trailingOnly = TRUE)

if (length(args) < 2L) {
    message("Usage: Rscript scripts/stub-signatures.R <package> <function>...")
    quit(status = 1L)
}

package <- args[[1L]]
functions <- args[-1L]
namespace <- asNamespace(package)

quote_name <- function(name) {
    deparse(as.name(name), backtick = TRUE)
}

format_formal <- function(name, value) {
    if (identical(value, quote(expr = ))) {
        return(quote_name(name))
    }
    value <- paste(deparse(value, width.cutoff = 500L), collapse = "\n")
    paste0(quote_name(name), " = ", value)
}

format_skeleton <- function(name) {
    fn <- get(name, envir = namespace)
    if (is.primitive(fn)) {
        fn <- args(fn)
        if (is.null(fn)) {
            stop("`", name, "` is a primitive without formals.")
        }
    }

    formals <- formals(fn)
    formatted <- vapply(
        seq_along(formals),
        function(i) format_formal(names(formals)[[i]], formals[[i]]),
        character(1)
    )
    paste0(
        quote_name(name),
        " <- function(",
        paste(formatted, collapse = ", "),
        ") {}"
    )
}

header <- paste0(
    "# Signatures generated from ",
    R.version.string,
    " and ",
    package,
    " ",
    as.character(packageVersion(package)),
    "."
)

writeLines(c(header, "", vapply(functions, format_skeleton, character(1))))
