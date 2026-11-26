# Write the names that installed packages export.
#
# The first command-line argument names a UTF-8 file with one installed
# package directory per line (`<library>/<package>`). The second names the
# output file. Results go to a file rather than stdout because loading a
# namespace runs its `.onLoad` hook, which can print anything to stdout.
#
# For each package whose namespace loads, the output has a line with the
# input's zero-based line number alone, then one `<index>\t<name>` line per
# export. A package without that first line has unknown exports: its namespace
# failed to load, or the loaded namespace came from another directory (an
# earlier input or dependency with the same name was loaded first). Such a
# package produces a message on stderr without stopping other reads.
# Exit with code 1 unless exactly two arguments are supplied.

args <- commandArgs(trailingOnly = TRUE)

if (length(args) != 2L) {
    message("'paths' and 'output' are required arguments.")
    quit(status = 1L)
}

dirs <- readLines(args[[1L]], encoding = "UTF-8", warn = FALSE)
output <- file(args[[2L]], open = "w", encoding = "UTF-8")

# Dependencies are looked up in `lib.loc` and then `.libPaths()`. Put the
# requested packages' libraries first so their dependencies are found where
# the packages themselves live.
libs <- unique(dirname(dirs[nzchar(dirs)]))
.libPaths(c(libs, .libPaths()))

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
            ns <- loadNamespace(package, lib.loc = dirname(dir))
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
            message("Can't read exports of '", dir, "': ", conditionMessage(err))
            NULL
        }
    )
    if (!is.character(names)) {
        next
    }

    # Omit names that would be split into multiple output fields or records.
    names <- enc2utf8(names)
    names <- names[!grepl("[\t\r\n]", names)]

    writeLines(as.character(i - 1L), output, useBytes = TRUE)
    if (length(names)) {
        writeLines(paste0(i - 1L, "\t", names), output, useBytes = TRUE)
    }
}

close(output)
