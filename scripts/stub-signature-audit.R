# Check the signatures in the `.ty.R` stubs against every release of base R
# and of each stubbed package since R 4.2.0, to tell whether a stub needs a
# version guard or a refresh.
#
# Usage: Rscript scripts/stub-signature-audit.R <cache-dir>
#
# Run from the repository root. Sources are downloaded into `<cache-dir>` and
# reused by later runs. The release lists are fetched on every run, so a new
# release is picked up. Nothing is installed or loaded: formals come from
# parsing the R sources of each release.
#
# Releases in scope: base R from 4.2.0, read from the `tags/R-x-y-z` branches
# of the `wch/r-source` mirror, and for each package every CRAN release since
# R 4.2.0's release date plus the last release before it. Package sources come
# from the `cran/<package>` mirror on GitHub, or from CRAN when the mirror's
# tag holds another version.
#
# The function a release defines is the last definition its build runs: files
# are taken in `Collate` order (C-locale order without one), and assignments
# under `if` or `local()` count as run. Primitives have no R definition, so
# their formals come from the `.ArgsEnv` and `.GenericArgsEnv` entries in
# base's `zzz.R`, as `args()` reports them.
#
# Exits with status 1 when a formal that a `declare(oak(...))` reads changes
# name, position or default within the range, or when a stub's signature
# differs from the newest release, ignoring braces. Functions that the newest
# release defines but doesn't export are reported as warnings.

args <- commandArgs(trailingOnly = TRUE)

if (length(args) != 1L) {
    message("Usage: Rscript scripts/stub-signature-audit.R <cache-dir>")
    quit(status = 1L)
}

cache <- args[[1L]]
dir.create(cache, recursive = TRUE, showWarnings = FALSE)
cache <- normalizePath(cache, mustWork = TRUE)

stubs_dir <- "crates/oak_semantic/src/effects/contrib"
min_r_version <- numeric_version("4.2.0")
since <- as.Date("2022-04-22")
user_agent <- "stub-signature-audit"

# `args(c)` reports only `...`. The stub's signature is the documented default
# method's, so the sources have nothing to compare it with.
hand_written <- "base::c"

# Files of `src/library/base/R` that define the stubbed base functions.
# Listing that directory needs the GitHub API, which rate-limits
# unauthenticated clients, so a release's full listing is fetched only when
# these files lack one of the stubbed functions.
base_files <- c(
    "assign.R",
    "backquote.R",
    "delay.R",
    "eval.R",
    "library.R",
    "namespace.R",
    "source.R",
    "stop.R",
    "zzz.R"
)

primitive_envs <- c(".ArgsEnv", ".GenericArgsEnv")

main <- function() {
    paths <- sort(Sys.glob(file.path(stubs_dir, "*.ty.R")))
    if (!length(paths)) {
        stop("No stubs in `", stubs_dir, "`. Run from the repository root.")
    }
    stubs <- lapply(paths, read_stub)

    problems <- character()
    differences <- character()
    warnings <- character()
    notes <- character()

    cat("Stub signature audit of ", stubs_dir, "\n", sep = "")

    for (stub in stubs) {
        audit <- audit_stub(stub)
        print_audit(audit)
        problems <- c(problems, audit$problems)
        differences <- c(differences, audit$differences)
        warnings <- c(warnings, audit$warnings)
        notes <- c(notes, audit$notes)
    }

    print_section(
        "Formals read by declarations that change within the range",
        problems
    )
    print_section("Stubs that differ from the newest release", differences)
    print_section("Warnings", warnings)
    print_section("Sources", notes)

    failures <- length(problems) + length(differences)
    if (failures) {
        cat("\nFAIL: ", failures, " problem(s).\n", sep = "")
        quit(status = 1L)
    }
    cat("\nOK\n")
}

# Stubs ------------------------------------------------------------------------

read_stub <- function(path) {
    package <- sub("\\.ty\\.R$", "", basename(path))
    functions <- list()

    for (expr in parse(path, keep.source = FALSE)) {
        if (!is_assignment(expr) || !is_function(expr[[3L]])) {
            next
        }
        name <- assigned_name(expr)
        fmls <- expr[[3L]][[2L]]
        functions[[name]] <- list(
            name = name,
            formals = fmls,
            reads = declaration_reads(expr[[3L]][[3L]], names(fmls))
        )
    }

    list(package = package, path = path, functions = functions)
}

# The formals a declaration reads: the names of `oak()` entries and the
# symbols inside `.()` holes.
declaration_reads <- function(body, formal_names) {
    reads <- character()

    visit <- function(node) {
        if (!is.call(node)) {
            return()
        }
        if (identical(node[[1L]], as.name("oak"))) {
            reads <<- c(reads, names(node)[-1L])
        }
        if (identical(node[[1L]], as.name(".")) && length(node) == 2L) {
            reads <<- c(reads, all.names(node[[2L]]))
        }
        for (i in seq_along(node)[-1L]) {
            if (is.call(node[[i]])) visit(node[[i]])
        }
    }
    visit(body)

    intersect(formal_names, reads)
}

# Audit ------------------------------------------------------------------------

audit_stub <- function(stub) {
    package <- stub$package
    names <- names(stub$functions)

    if (package == "base") {
        versions <- r_releases()
        results <- lapply(versions, function(version) {
            base_definitions(version, names)
        })
    } else {
        versions <- package_releases(package)
        results <- lapply(versions, function(version) {
            package_definitions(package, version, names)
        })
    }
    names(results) <- versions
    newest <- versions[[length(versions)]]

    functions <- lapply(stub$functions, function(fn) {
        audit_function(package, fn, versions, results)
    })

    problems <- unlist(lapply(functions, `[[`, "problems"))
    differences <- unlist(lapply(functions, `[[`, "difference"))
    warnings <- unlist(lapply(functions, `[[`, "warning"))
    notes <- unlist(lapply(results, `[[`, "note"))

    list(
        package = package,
        label = if (package == "base") "R" else package,
        versions = versions,
        newest = newest,
        functions = functions,
        problems = problems,
        differences = differences,
        warnings = warnings,
        notes = notes
    )
}

audit_function <- function(package, fn, versions, results) {
    qualified <- paste0(package, "::", fn$name)
    label <- if (package == "base") "R" else package
    defs <- lapply(results, function(result) result$definitions[[fn$name]])
    newest <- versions[[length(versions)]]

    signatures <- vapply(
        defs,
        function(def) if (is.null(def)) "(absent)" else def$signature,
        character(1)
    )

    problems <- character()
    for (formal in fn$reads) {
        expected <- describe_formal(fn$formals, formal)
        found <- vapply(
            defs,
            function(def) {
                if (is.null(def)) {
                    return(expected)
                }
                if (is.null(def$formals)) {
                    return("not a function")
                }
                describe_formal(def$formals, formal)
            },
            character(1)
        )
        for (run in runs(versions, found)) {
            if (run$key != expected) {
                problems <- c(
                    problems,
                    sprintf(
                        "%s: `%s` is %s in %s %s, %s in the stub",
                        qualified,
                        formal,
                        run$key,
                        label,
                        run$range,
                        expected
                    )
                )
            }
        }
    }

    newest_def <- defs[[newest]]
    stub_signature <- format_formals(fn$formals)
    difference <- NULL
    if (qualified %in% hand_written) {
        difference <- NULL
    } else if (is.null(newest_def)) {
        difference <- sprintf(
            "%s: not defined in %s %s",
            qualified,
            label,
            newest
        )
    } else if (
        is.null(newest_def$formals) ||
            !identical(
                format_formals(fn$formals, strip = TRUE),
                format_formals(newest_def$formals, strip = TRUE)
            )
    ) {
        difference <- sprintf(
            "%s:\n    stub:   (%s)\n    %s: (%s)",
            qualified,
            stub_signature,
            newest,
            newest_def$signature
        )
    }

    warning <- NULL
    if (!is.null(newest_def) && identical(newest_def$exported, FALSE)) {
        warning <- sprintf(
            "%s: defined but not exported in %s %s",
            qualified,
            label,
            newest
        )
    }

    exported <- vapply(
        defs,
        function(def) is.null(def) || !identical(def$exported, FALSE),
        logical(1)
    )
    overridden <- unique(unlist(lapply(defs, `[[`, "overridden")))

    list(
        name = fn$name,
        reads = fn$reads,
        stub_signature = stub_signature,
        hand_written = qualified %in% hand_written,
        signature_runs = runs(versions, signatures),
        files = unique(unlist(lapply(defs, `[[`, "file"))),
        unexported = versions[!exported],
        overridden = overridden,
        problems = problems,
        difference = difference,
        warning = warning
    )
}

describe_formal <- function(fmls, formal) {
    position <- match(formal, names(fmls))
    if (is.na(position)) {
        return("absent")
    }
    sprintf(
        "at position %d, default %s",
        position,
        format_default(fmls, position, strip = TRUE)
    )
}

# Groups consecutive versions that share a key.
runs <- function(versions, keys) {
    out <- list()
    start <- 1L
    for (i in seq_along(versions)) {
        if (i == length(versions) || keys[[i + 1L]] != keys[[i]]) {
            range <- if (start == i) {
                versions[[i]]
            } else {
                paste(versions[[start]], "to", versions[[i]])
            }
            out[[length(out) + 1L]] <- list(key = keys[[i]], range = range)
            start <- i + 1L
        }
    }
    out
}

# Report -----------------------------------------------------------------------

print_audit <- function(audit) {
    cat(
        sprintf(
            "\n== %s: %s %s to %s (%d releases)\n",
            audit$package,
            audit$label,
            audit$versions[[1L]],
            audit$newest,
            length(audit$versions)
        )
    )
    cat("   ", paste(audit$versions, collapse = " "), "\n", sep = "")

    for (fn in audit$functions) {
        cat(sprintf(
            "\n-- %s (%s)\n",
            fn$name,
            paste(fn$files, collapse = ", ")
        ))
        reads <- if (length(fn$reads)) {
            paste0("`", fn$reads, "`", collapse = ", ")
        } else {
            "none"
        }
        cat("   declaration reads: ", reads, "\n", sep = "")
        if (fn$hand_written) {
            cat("   stub (hand-written): (", fn$stub_signature, ")\n", sep = "")
        }
        for (run in fn$signature_runs) {
            signature <- if (run$key == "(absent)") {
                "not defined"
            } else {
                paste0("(", run$key, ")")
            }
            cat("   ", run$range, ": ", signature, "\n", sep = "")
        }
        if (length(fn$unexported)) {
            cat(
                "   not exported in: ",
                paste(fn$unexported, collapse = " "),
                "\n",
                sep = ""
            )
        }
        for (other in fn$overridden) {
            cat("   overridden definition: ", other, "\n", sep = "")
        }
    }
}

print_section <- function(title, lines) {
    cat("\n## ", title, "\n", sep = "")
    if (!length(lines)) {
        cat("none\n")
        return(invisible())
    }
    cat(paste0("- ", lines, "\n"), sep = "")
}

# Releases ---------------------------------------------------------------------

r_releases <- function() {
    refs <- system2(
        "git",
        c(
            "ls-remote",
            "https://github.com/wch/r-source",
            "refs/heads/tags/R-*"
        ),
        stdout = TRUE,
        env = "GIT_TERMINAL_PROMPT=0"
    )
    if (!is.null(attr(refs, "status"))) {
        stop("Can't list the branches of `wch/r-source`.")
    }
    branches <- sub("^.*\trefs/heads/tags/", "", refs)
    branches <- grep("^R-[0-9]+-[0-9]+-[0-9]+$", branches, value = TRUE)
    versions <- numeric_version(gsub("-", ".", sub("^R-", "", branches)))
    as.character(sort(versions[versions >= min_r_version]))
}

# `timeline` maps each version to its publication time and holds no nested
# objects, so a regular expression reads it without a JSON parser.
package_releases <- function(package) {
    path <- tempfile(fileext = ".json")
    url <- paste0("https://crandb.r-pkg.org/", package, "/all")
    if (!download(url, path)) {
        stop("Can't fetch the CRAN timeline of ", package, ".")
    }
    json <- paste(readLines(path, warn = FALSE), collapse = "")
    unlink(path)

    timeline <- regmatches(
        json,
        regexpr("\"timeline\"\\s*:\\s*\\{[^}]*\\}", json)
    )
    if (!length(timeline)) {
        stop("No timeline in the CRAN record of ", package, ".")
    }
    pairs <- regmatches(
        timeline,
        gregexpr("\"[^\"]+\"\\s*:\\s*\"[^\"]+\"", timeline)
    )[[1L]]
    versions <- sub("^\"([^\"]+)\".*$", "\\1", pairs)
    dates <- as.Date(substr(sub("^.*\"([^\"]+)\"$", "\\1", pairs), 1L, 10L))

    order <- order(dates)
    versions <- versions[order]
    dates <- dates[order]

    before <- which(dates < since)
    keep <- dates >= since
    if (length(before)) {
        keep[[max(before)]] <- TRUE
    }
    versions[keep]
}

# Base R -----------------------------------------------------------------------

base_definitions <- function(version, names) {
    files <- vapply(
        base_files,
        function(file) fetch_base_file(version, file),
        character(1)
    )
    result <- collect_definitions(files, names)

    if (!all(names %in% names(result$definitions))) {
        listed <- list_base_files(version)
        files <- vapply(
            listed,
            function(file) fetch_base_file(version, file),
            character(1)
        )
        result <- collect_definitions(files, names)
    }
    result
}

fetch_base_file <- function(version, file) {
    dest <- file.path(cache, "r-source", version, file)
    if (file.exists(dest)) {
        return(dest)
    }
    dir.create(dirname(dest), recursive = TRUE, showWarnings = FALSE)
    url <- sprintf(
        "https://raw.githubusercontent.com/wch/r-source/tags/R-%s/src/library/base/R/%s",
        gsub(".", "-", version, fixed = TRUE),
        file
    )
    if (!download(url, dest)) {
        stop("Can't fetch `", file, "` of R ", version, ".")
    }
    dest
}

list_base_files <- function(version) {
    dest <- file.path(cache, "r-source", version, "listing.json")
    if (!file.exists(dest)) {
        url <- sprintf(
            "https://api.github.com/repos/wch/r-source/contents/src/library/base/R?ref=tags/R-%s",
            gsub(".", "-", version, fixed = TRUE)
        )
        if (!download(url, dest)) {
            stop("Can't list the base R files of R ", version, ".")
        }
    }
    json <- paste(readLines(dest, warn = FALSE), collapse = "")
    names <- regmatches(
        json,
        gregexpr("\"name\"\\s*:\\s*\"[^\"]+\\.R\"", json)
    )[[1L]]
    sub("^.*\"([^\"]+)\"$", "\\1", names)
}

# Packages ---------------------------------------------------------------------

package_definitions <- function(package, version, names) {
    dir <- fetch_package(package, version)
    r_dir <- file.path(dir, "R")
    files <- list.files(r_dir, pattern = "\\.[RrSsq]$")

    collate <- read.dcf(file.path(dir, "DESCRIPTION"), fields = "Collate")[[
        1L
    ]]
    if (!is.na(collate)) {
        files <- scan(text = collate, what = "", quiet = TRUE)
    } else {
        files <- sort(files, method = "radix")
    }

    result <- collect_definitions(file.path(r_dir, files), names)

    exports <- parseNamespaceFile(version, file.path(cache, "cran", package))
    for (name in names(result$definitions)) {
        exported <- name %in%
            exports$exports ||
            any(vapply(
                exports$exportPatterns,
                function(pattern) grepl(pattern, name),
                logical(1)
            ))
        result$definitions[[name]]$exported <- exported
    }

    source <- readLines(file.path(dir, ".complete"), warn = FALSE)
    if (length(source) && !startsWith(source[[1L]], "https://github.com/")) {
        result$note <- sprintf(
            "%s %s: fetched from %s because the mirror's tag holds another version",
            package,
            version,
            source[[1L]]
        )
    }
    result
}

# A release is cached as its `DESCRIPTION`, `NAMESPACE` and `R/`, with a
# `.complete` file naming its source, written last so that an interrupted
# download is fetched again.
fetch_package <- function(package, version) {
    dir <- file.path(cache, "cran", package, version)
    if (file.exists(file.path(dir, ".complete"))) {
        return(dir)
    }

    tarball <- paste0(package, "_", version, ".tar.gz")
    urls <- c(
        sprintf(
            "https://github.com/cran/%s/archive/refs/tags/%s.tar.gz",
            package,
            version
        ),
        paste0("https://cran.r-project.org/src/contrib/", tarball),
        sprintf(
            "https://cran.r-project.org/src/contrib/Archive/%s/%s",
            package,
            tarball
        )
    )

    for (url in urls) {
        path <- tempfile(fileext = ".tar.gz")
        exdir <- tempfile()
        on.exit(unlink(c(path, exdir), recursive = TRUE), add = TRUE)

        if (!download(url, path)) {
            next
        }
        utils::untar(path, exdir = exdir)
        top <- list.dirs(exdir, recursive = FALSE)
        if (length(top) != 1L) {
            next
        }
        found <- read.dcf(file.path(top, "DESCRIPTION"), fields = "Version")[[
            1L
        ]]
        if (!identical(found, version)) {
            message(url, " holds ", package, " ", found, ", not ", version, ".")
            next
        }

        unlink(dir, recursive = TRUE)
        dir.create(dir, recursive = TRUE)
        file.copy(
            file.path(top, c("DESCRIPTION", "NAMESPACE", "R")),
            dir,
            recursive = TRUE
        )
        writeLines(url, file.path(dir, ".complete"))
        return(dir)
    }

    stop("Can't fetch ", package, " ", version, ".")
}

download <- function(url, dest) {
    part <- paste0(dest, ".part")
    status <- system2(
        "curl",
        c("-sfL", "-A", user_agent, "-o", shQuote(part), shQuote(url))
    )
    if (status != 0L) {
        unlink(part)
        return(FALSE)
    }
    file.rename(part, dest)
}

# Definitions ------------------------------------------------------------------

# Collects the definitions of `names` that sourcing `files` in order runs, and
# keeps the last of each. A function body doesn't run when its file is
# sourced, so assignments inside one are skipped.
collect_definitions <- function(files, names) {
    found <- list()

    record <- function(name, value, envir, file) {
        found[[length(found) + 1L]] <<- list(
            name = name,
            value = value,
            primitive = envir %in% primitive_envs,
            file = basename(file)
        )
    }

    walk <- function(node, file) {
        if (!is.call(node) || is_function(node)) {
            return()
        }
        if (is_assignment(node)) {
            name <- assigned_name(node)
            if (!is.na(name) && name %in% names) {
                record(name, assigned_value(node[[3L]]), "", file)
            }
        }
        if (is_assign_call(node) && node[[2L]] %in% names) {
            envir <- if (is.null(node$envir)) "" else deparse(node$envir)
            record(node[[2L]], assigned_value(node[[3L]]), envir, file)
        }
        for (i in seq_along(node)[-1L]) {
            if (is.call(node[[i]])) walk(node[[i]], file)
        }
    }

    for (file in files) {
        exprs <- tryCatch(
            parse(file, keep.source = FALSE, encoding = "UTF-8"),
            error = function(err) {
                stop("Can't parse `", file, "`: ", conditionMessage(err))
            }
        )
        for (expr in exprs) {
            walk(expr, file)
        }
    }

    definitions <- list()
    for (name in names) {
        candidates <- Filter(function(def) identical(def$name, name), found)
        ordinary <- Filter(function(def) !def$primitive, candidates)
        if (length(ordinary)) {
            candidates <- ordinary
        }
        if (!length(candidates)) {
            next
        }
        definitions[[name]] <- as_definition(candidates)
    }

    list(definitions = definitions, note = NULL)
}

as_definition <- function(candidates) {
    describe <- function(def) {
        if (is_function(def$value)) {
            format_formals(def$value[[2L]])
        } else {
            paste0(
                "not a function: ",
                paste(deparse(def$value, width.cutoff = 500L), collapse = " ")
            )
        }
    }

    last <- candidates[[length(candidates)]]
    signature <- describe(last)

    others <- candidates[-length(candidates)]
    overridden <- unique(unlist(lapply(others, function(def) {
        other <- describe(def)
        if (identical(other, signature)) {
            NULL
        } else {
            paste0(def$file, ": (", other, ")")
        }
    })))

    list(
        file = last$file,
        formals = if (is_function(last$value)) last$value[[2L]],
        signature = signature,
        overridden = overridden
    )
}

# The value an assignment stores, through chains such as `a <<- a <- value`.
assigned_value <- function(node) {
    while (is_assignment(node)) {
        node <- node[[3L]]
    }
    node
}

is_assignment <- function(node) {
    is.call(node) &&
        length(node) == 3L &&
        is.name(node[[1L]]) &&
        as.character(node[[1L]]) %in% c("<-", "=", "<<-")
}

assigned_name <- function(node) {
    lhs <- node[[2L]]
    if (is.name(lhs)) {
        return(as.character(lhs))
    }
    if (is.character(lhs) && length(lhs) == 1L) {
        return(lhs)
    }
    NA_character_
}

is_assign_call <- function(node) {
    length(node) >= 3L &&
        identical(node[[1L]], as.name("assign")) &&
        is.character(node[[2L]]) &&
        length(node[[2L]]) == 1L
}

is_function <- function(node) {
    is.call(node) && identical(node[[1L]], as.name("function"))
}

# Formals ----------------------------------------------------------------------

format_formals <- function(fmls, strip = FALSE) {
    formatted <- vapply(
        seq_along(fmls),
        function(i) {
            name <- names(fmls)[[i]]
            if (identical(fmls[[i]], quote(expr = ))) {
                return(name)
            }
            paste0(name, " = ", format_default(fmls, i, strip))
        },
        character(1)
    )
    paste(formatted, collapse = ", ")
}

format_default <- function(fmls, i, strip = FALSE) {
    if (identical(fmls[[i]], quote(expr = ))) {
        return("no default")
    }
    value <- fmls[[i]]
    if (strip) {
        value <- strip_braces(value)
    }
    paste(trimws(deparse(value, width.cutoff = 500L)), collapse = " ")
}

# Removes single-expression braces, which the formatter adds to stubs: they
# change the parse tree but not the meaning of a default.
strip_braces <- function(node) {
    if (!is.call(node)) {
        return(node)
    }
    if (identical(node[[1L]], as.name("{")) && length(node) == 2L) {
        return(strip_braces(node[[2L]]))
    }
    for (i in seq_along(node)[-1L]) {
        if (is.call(node[[i]])) node[[i]] <- strip_braces(node[[i]])
    }
    node
}

main()
