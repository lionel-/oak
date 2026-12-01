# Render the Rd topics of an installed R package to HTML files.
#
# Arguments are read by `commandArgs()` in this order.
#   1. package - Package name
#   2. dir     - Installed package directory, `<library>/<package>`
#   3...       - The caller's library paths in search order
#
# The caller starts R with `R_DEFAULT_PACKAGES`, `R_LIBS_USER` and
# `R_LIBS_SITE` set to "NULL" and `R_LIBS` empty, so startup loads no package
# and the library paths are only `.Library`. The script then sets the library
# paths to the package's library `dirname(dir)`, arguments 3 and later, and
# `.Library`, and attaches the default packages from there. The package's
# library comes first so namespace loads use the same installed copy as the Rd
# database.
#
# The working directory is the output directory. Write the HTML files and
# `manifest.tsv` there, with one tab-separated line per topic.
#
#   html    <stem>  <file>     rendered into `<file>`
#   failed  <stem>  <message>  `Rd2HTML()` failed, or the topic has
#                              render-stage code and the package can't be
#                              attached
#
# `<stem>` is the Rd file name without directory or extension, with the same
# bytes as in `help/AnIndex`. `<message>` is UTF-8. Exits with status 10 when
# the package can't be rendered as requested, with the reason on stderr: the
# library paths don't come out as requested, or R would read the package from
# another directory than `dir`. Exits with another nonzero status on any other
# failure. R itself never exits with 10, while it exits with 2 on a fatal error.
#
# The script runs in a private environment whose parent is the base namespace,
# and calls functions outside base with `::`. Attaching the package puts its
# exports on the search path, where an export such as `setwd()` would
# otherwise mask the function the script calls. `local()`, `new.env()` and
# `baseenv()` are looked up before anything is attached.

local(envir = new.env(parent = baseenv()), {
    args <- commandArgs(trailingOnly = TRUE)

    if (length(args) < 2L) {
        message("'package' and 'dir' are required arguments.")
        quit(status = 1L)
    }

    package <- args[[1L]]
    dir <- args[[2L]]
    package_library <- dirname(dir)
    paths <- args[-(1:2)]
    output <- getwd()

    unavailable <- function(reason) {
        message(reason)
        quit(status = 10L)
    }

    # `.libPaths()` expands glob patterns, so a path with a literal `[` needs
    # it quoted. Normalized paths use `/` on every platform, so escaping `\`
    # doesn't touch Windows separators.
    glob_escape <- function(paths) gsub("([][{}*?\\\\])", "\\\\\\1", paths)

    # `.libPaths()` appends `.Library` and drops missing directories. The
    # caller's paths can end with another library standing in for `.Library`,
    # as an renv sandbox does, and can repeat the package's library.
    paths <- unique(normalizePath(
        c(package_library, paths[dir.exists(paths)], .Library),
        "/"
    ))
    .libPaths(glob_escape(paths), include.site = FALSE)
    if (!identical(.libPaths(), paths)) {
        unavailable(paste0(
            "R's library paths are '",
            paste(.libPaths(), collapse = "', '"),
            "', not '",
            paste(paths, collapse = "', '"),
            "'"
        ))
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

    # For a base package such as `stats`, `find.package()` selects this R's
    # copy in `.Library` regardless of `lib.loc`. Reject a different `dir` so
    # package attachment for render-stage code uses the same installed copy
    # as the Rd database.
    found <- find.package(package, lib.loc = package_library, quiet = TRUE)
    if (
        length(found) != 1L ||
            normalizePath(found, "/") !=
                normalizePath(dir, "/", mustWork = FALSE)
    ) {
        unavailable(paste0(
            "R reads '",
            package,
            "' from '",
            paste(found, collapse = "', '"),
            "', not '",
            dir,
            "'"
        ))
    }

    # The manifest needs the exact stems in `help/AnIndex`, which are the
    # keys returned by `tools:::fetchRdDB()`. `tools::Rd_db()` replaces these
    # keys with source paths from `help/paths.rds`, such as `unix/Signals.Rd`.
    db <- tools:::fetchRdDB(file.path(dir, "help", package))

    # Mark the stems as "bytes" so `paste()` preserves their `help/AnIndex`
    # bytes even when a manifest line includes a UTF-8 message. A name
    # installed under `LC_ALL=C` is marked native, and translating it to
    # UTF-8 in that locale escapes each non-ASCII byte as `<xx>`.
    stems <- names(db)
    Encoding(stems) <- "bytes"

    render_topic <- function(rd, file) {
        # `package` must be a single name. With `c(name, version)`,
        # `Rd2HTML()` writes alias redirect files beside its output.
        tools::Rd2HTML(
            rd,
            out = file.path(output, file),
            package = package,
            no_links = TRUE,
            dynamic = FALSE
        )
    }

    # Seconds. The largest packages render all their topics in a few seconds.
    topic_time_limit <- 10

    # Topics share one R session. Render-stage code that changes the library
    # paths or the working directory would affect later topics, including
    # through a namespace's `.onLoad()`, so both are restored after each topic
    # to the library paths checked above and the starting directory. Other
    # state, such as options or loaded namespaces, carries over.
    restore_state <- function(paths, wd) {
        .libPaths(glob_escape(paths), include.site = FALSE)
        setwd(wd)
        if (!identical(.libPaths(), paths) || !identical(getwd(), wd)) {
            stop("Can't restore the library paths or the working directory")
        }
    }

    # Installation processes the build and install stages, leaving the
    # `render` flag on topics with a render-stage `\Sexpr`. If the internal
    # flag reader fails, assume every topic has render-stage code.
    has_render_stage <- tryCatch(
        vapply(
            db,
            function(rd) tools:::getDynamicFlags(rd)[["render"]],
            logical(1L)
        ),
        error = function(err) rep(TRUE, length(db))
    )

    # Render-stage code such as `dplyr:::methods_rd()` reports only the
    # methods it finds on the search path, so attach the package as `help()`
    # would see it. When the attach fails or hangs, that code can still reach
    # the namespace through `:::` and render degraded output, such as "no
    # methods found", so its topics are recorded as failed instead. The
    # package's `.onLoad()` can change the state the topics start from. When
    # no topic has a render-stage flag, skip attachment to avoid loading the
    # namespace and its imports, running `.onLoad()`, or blocking in C code
    # that the time limit can't interrupt.
    attach_error <- NULL
    if (any(has_render_stage)) {
        attach_error <- tryCatch(
            {
                setTimeLimit(elapsed = topic_time_limit, transient = TRUE)
                suppressPackageStartupMessages(
                    library(
                        package,
                        lib.loc = package_library,
                        character.only = TRUE
                    )
                )
                NULL
            },
            error = function(err) {
                paste0("Can't attach '", package, "': ", conditionMessage(err))
            },
            finally = setTimeLimit(elapsed = Inf)
        )
        restore_state(paths, output)
    }

    manifest <- character()

    for (i in seq_along(db)) {
        stem <- stems[[i]]

        # Rd stems are not guaranteed to be valid file names on every platform.
        file <- sprintf("%d.html", i)

        if (has_render_stage[[i]] && !is.null(attach_error)) {
            error <- attach_error
        } else {
            # The limit turns a render-stage `\Sexpr` that runs too long into
            # a failed topic instead of a timeout of the whole process. R
            # checks it only between evaluation steps, so code blocked in C
            # runs on until the caller's process timeout.
            error <- tryCatch(
                {
                    setTimeLimit(elapsed = topic_time_limit, transient = TRUE)
                    render_topic(db[[i]], file)
                    NULL
                },
                error = function(err) conditionMessage(err),
                finally = setTimeLimit(elapsed = Inf)
            )

            # Outside the `tryCatch()`, so a failure to restore stops the
            # script before it writes a manifest
            restore_state(paths, output)
        }

        if (is.null(error)) {
            manifest <- c(manifest, paste("html", stem, file, sep = "\t"))
        } else {
            unlink(file.path(output, file))
            error <- gsub("[\t\r\n]+", " ", enc2utf8(error), useBytes = TRUE)
            manifest <- c(manifest, paste("failed", stem, error, sep = "\t"))
        }
    }

    writeLines(manifest, file.path(output, "manifest.tsv"), useBytes = TRUE)
})
