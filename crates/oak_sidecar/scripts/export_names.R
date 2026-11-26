# Write the names that installed packages export.
#
# The first command-line argument names a UTF-8 file with one installed
# package directory per line (`<library>/<package>`). The second names the
# output file and the third names a UTF-8 file with the environment's
# ordered library paths. Results go to a file rather than stdout because loading a
# namespace runs its `.onLoad` hook, which can print anything to stdout.
#
# For each package whose namespace loads, the output has a record with the
# input's zero-based index alone, then one `<index>\t<name>` record per
# export. A package without that first record has unknown exports: its namespace
# failed to load or is shadowed in this environment. Such a package produces
# a message on stderr without stopping other reads.

args <- commandArgs(trailingOnly = TRUE)

if (length(args) != 3L) {
    message("'paths', 'output', and 'libraries' are required arguments.")
    quit(status = 1L)
}

dirs <- readLines(args[[1L]], encoding = "UTF-8", warn = FALSE)
output <- file(args[[2L]], open = "wb")

# Replace startup library paths rather than inheriting site or user libraries.
# R always includes its own .Library, which is normally in the resolved list.
libs <- readLines(args[[3L]], encoding = "UTF-8", warn = FALSE)
.libPaths(libs[nzchar(libs)], include.site = FALSE)

same_path <- function(x, y) {
    x <- normalizePath(x, winslash = "/", mustWork = FALSE)
    y <- normalizePath(y, winslash = "/", mustWork = FALSE)
    identical(x, y)
}

for (i in seq_along(dirs)) {
    dir <- dirs[[i]]
    package <- basename(dir)

    names <- tryCatch(
        {
            # Never force the requested install by prepending dirname(dir):
            # that changes import lookup, and a shadowed namespace would stay
            # cached by name for later packages in this process.
            selected <- find.package(
                package,
                lib.loc = .libPaths(),
                quiet = TRUE
            )
            if (!length(selected)) {
                stop("not found in the environment's libraries")
            }
            if (!same_path(selected, dir)) {
                stop("environment selects '", selected, "'")
            }
            ns <- loadNamespace(package)
            # `getNamespaceInfo()` refuses the base namespace, which always
            # comes from this R's own library.
            path <- if (isBaseNamespace(ns)) {
                file.path(.Library, "base")
            } else {
                getNamespaceInfo(ns, "path")
            }
            if (!same_path(path, dir)) {
                stop("namespace was already loaded from '", path, "'")
            }
            getNamespaceExports(ns)
        },
        error = function(err) {
            message(
                "Can't read exports of '",
                dir,
                "': ",
                conditionMessage(err)
            )
            NULL
        }
    )
    if (!is.character(names)) {
        next
    }

    # `writeBin()` terminates each string with NUL, so names can contain
    # tabs and newlines without splitting a record.
    writeBin(as.character(i - 1L), output)
    if (length(names)) {
        writeBin(enc2utf8(paste0(i - 1L, "\t", names)), output, useBytes = TRUE)
    }
}

close(output)
