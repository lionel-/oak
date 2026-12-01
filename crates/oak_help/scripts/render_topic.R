# Render one saved Rd topic of a workspace package to HTML.
#
# Arguments are read by `commandArgs()` in this order.
#   1. package  - Package name, from the workspace `DESCRIPTION`
#   2. version  - Package version, from the workspace `DESCRIPTION`
#   3. encoding - `Encoding` field of `DESCRIPTION`, or "unknown"
#   4. dir      - Staged package directory holding `DESCRIPTION`, the topic
#                 and local macros in their package-relative layout
#   5. topic    - Absolute path of the staged topic
#   6. output   - Directory to write the result into, separate from the
#                 directory holding `dir`, so a package name can't collide
#                 with a result file
#   7...        - The caller's library paths in search order
#
# The caller starts R with `R_DEFAULT_PACKAGES`, `R_LIBS_USER` and
# `R_LIBS_SITE` set to "NULL" and `R_LIBS` empty, so startup loads no package
# and the library paths are only `.Library`. The script sets the library paths
# to arguments 7 and later followed by `.Library`, and attaches the default
# packages from there. Installed `RdMacros` packages are found on these paths.
#
# The working directory is the workspace package's directory, as when pkgload
# renders development help, so render-stage code can read files relative to
# the package. The workspace package itself isn't loaded.
#
# On success, writes `topic.html` into `output`. When `Rd2HTML()` signals an
# error, writes the error message in UTF-8 to `failure.txt` instead, and still
# exits with status 0. The script sets no time limit: the caller's process
# timeout stops render-stage code that runs too long, so that a slow render is
# retried rather than reported as a failure. Exits with status 10 when the
# library paths don't come out as requested, with the reason on stderr, and
# with another nonzero status on any other failure. R itself never exits with
# 10, while it exits with 2 on a fatal error.
#
# The script runs in a private environment whose parent is the base namespace,
# and calls functions outside base with `::`, so render-stage code that
# attaches packages can't mask the functions it calls.

local(envir = new.env(parent = baseenv()), {
    args <- commandArgs(trailingOnly = TRUE)

    if (length(args) < 6L) {
        message(
            "'package', 'version', 'encoding', 'dir', 'topic' and 'output' are required arguments."
        )
        quit(status = 1L)
    }

    package <- args[[1L]]
    version <- args[[2L]]
    encoding <- args[[3L]]
    dir <- args[[4L]]
    topic <- args[[5L]]
    output <- args[[6L]]
    paths <- args[-(1:6)]

    # `.libPaths()` expands glob patterns, so a path with a literal `[` needs
    # it quoted. Normalized paths use `/` on every platform, so escaping `\`
    # doesn't touch Windows separators.
    glob_escape <- function(paths) gsub("([][{}*?\\\\])", "\\\\\\1", paths)

    paths <- unique(normalizePath(c(paths[dir.exists(paths)], .Library), "/"))
    .libPaths(glob_escape(paths), include.site = FALSE)
    if (!identical(.libPaths(), paths)) {
        message(paste0(
            "R's library paths are '",
            paste(.libPaths(), collapse = "', '"),
            "', not '",
            paste(paths, collapse = "', '"),
            "'"
        ))
        quit(status = 10L)
    }

    # Attached in this order, they end up on the search path in the order R
    # attaches them at startup when `R_DEFAULT_PACKAGES` is unset
    for (default in c(
        "methods",
        "datasets",
        "utils",
        "grDevices",
        "graphics",
        "stats"
    )) {
        suppressPackageStartupMessages(library(default, character.only = TRUE))
    }

    error <- tryCatch(
        {
            # A file path rather than a parsed Rd object, so `Rd2HTML()`
            # writes no alias redirects beside the output even though
            # `package` has a version.
            tools::Rd2HTML(
                topic,
                out = file.path(output, "topic.html"),
                package = c(package, version),
                stages = "render",
                no_links = TRUE,
                dynamic = FALSE,
                encoding = encoding,
                macros = tools::loadPkgRdMacros(dir)
            )
            NULL
        },
        error = function(err) conditionMessage(err)
    )

    if (!is.null(error)) {
        unlink(file.path(output, "topic.html"))
        writeLines(
            enc2utf8(error),
            file.path(output, "failure.txt"),
            useBytes = TRUE
        )
    }
})
