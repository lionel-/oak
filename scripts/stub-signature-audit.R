# Check the `.ty.R` stubs against R releases for packages that ship with R
# and against CRAN releases for other packages. Compare the formals each
# declaration reads across releases and the full signature against the newest
# release, except for hand-written signatures.
#
# Usage: Rscript scripts/stub-signature-audit.R <cache-dir>
#
# Run from the repository root. Sources are downloaded into `<cache-dir>` and
# reused; release lists are fetched on every run. Formals come from parsing the
# sources, nothing is installed or loaded.
#
# Releases: R from the `tags/R-x-y-z` branches of the `wch/r-source` mirror, and
# every CRAN release of each other package since R 4.2.0's release date plus the
# last one before it. CRAN package sources come from the `cran/<package>` mirror
# on GitHub, or from CRAN when the mirror's tag holds another version.
#
# A release's function is the last `function` its build assigns to the name:
# files in `Collate` order, assignments under `if` or `local()` included,
# function bodies excluded. Primitives get their formals from the
# `assign(<name>, function(...) NULL, envir = .ArgsEnv)` entries in `zzz.R`.
#
# Exits with status 1 when a formal that a `declare(oak(...))` reads changes
# name, position or default within the range, or when a stub's signature
# differs from the newest release, braces aside.

args <- commandArgs(trailingOnly = TRUE)
if (length(args) != 1L) {
    message("Usage: Rscript scripts/stub-signature-audit.R <cache-dir>")
    quit(status = 1L)
}
cache <- args[[1L]]

stubs_dir <- "crates/oak_index/src/effects/contrib"
since <- as.Date("2022-04-22")

# `args(c)` reports only `...`, and the stub has the documented default
# method's signature, so the sources have nothing to compare it with.
# The primitive `return()` has no R formals to compare with the stub's
# synthetic `value = NULL`.
hand_written <- c("base::c", "base::return")

# For each stubbed package that ships with R, the files of
# `src/library/<package>/R` that define the stubbed functions. Any other package
# comes from CRAN. Listing the directory needs the rate-limited GitHub API, so a
# newly stubbed function that none of them defines is an error: add its file here.
shipped_files <- list(
    base = c(
        "apply",
        "assign",
        "backquote",
        "debug",
        "delay",
        "eapply",
        "environment",
        "eval",
        "formals",
        "funprog",
        "get",
        "kronecker",
        "lapply",
        "library",
        "mapply",
        "match.fun",
        "methodsSupport",
        "namespace",
        "New-Internal",
        "outer",
        "sapply",
        "source",
        "stop",
        "sweep",
        "tapply",
        "zzz"
    ),
    utils = "help"
)

download <- function(url, dest) {
    part <- paste0(dest, ".part")
    curl <- c("-sfL", "-A", "stub-signature-audit", "-o", shQuote(part))
    system2("curl", c(curl, shQuote(url))) == 0L && file.rename(part, dest)
}

r_releases <- function() {
    remote <- "https://github.com/wch/r-source"
    refs <- system2("git", c("ls-remote", remote, "tags/R-*"), stdout = TRUE)
    tags <- grep("/tags/R-\\d+-\\d+-\\d+$", refs, value = TRUE)
    tags <- sub(".*/tags/R-", "", tags)
    if (!length(tags)) {
        stop("Can't list the release branches of `wch/r-source`.")
    }
    versions <- sort(unique(numeric_version(gsub("-", ".", tags))))
    as.character(versions[versions >= "4.2.0"])
}

# `timeline` is a flat object of version-to-date strings, so a regular
# expression reads it without a JSON parser.
package_releases <- function(package) {
    path <- tempfile()
    if (!download(paste0("https://crandb.r-pkg.org/", package, "/all"), path)) {
        stop("Can't fetch the CRAN timeline of ", package, ".")
    }
    json <- paste(readLines(path, warn = FALSE), collapse = "")
    timeline <- regmatches(json, regexpr('"timeline":\\s*\\{[^}]*\\}', json))
    pairs <- regmatches(timeline, gregexpr('"[^"]+":\\s*"[^"]+"', timeline))
    pairs <- pairs[[1L]]

    dates <- as.Date(substr(sub('^.*"([^"]+)"$', "\\1", pairs), 1L, 10L))
    versions <- sub('^"([^"]+)".*$', "\\1", pairs)[order(dates)]
    dates <- sort(dates)
    versions[dates >= since | seq_along(dates) == sum(dates < since)]
}

# The directory holding `files`, given relative to the sources of a package that
# ships with R.
shipped_source <- function(package, version, files) {
    dir <- file.path(cache, "r-source", version, package)
    for (file in files) {
        dest <- file.path(dir, file)
        url <- sprintf(
            "https://raw.githubusercontent.com/wch/r-source/tags/R-%s/src/library/%s/%s",
            gsub(".", "-", version, fixed = TRUE),
            package,
            file
        )
        dir.create(dirname(dest), recursive = TRUE, showWarnings = FALSE)
        if (!file.exists(dest) && !download(url, dest)) {
            stop("Can't fetch ", url, ".")
        }
    }
    dir
}

# A release is cached as its `DESCRIPTION`, `NAMESPACE` and `R/`, plus a
# `.complete` file naming the URL it came from, written last so that an
# interrupted download is fetched again.
package_source <- function(package, version) {
    dir <- file.path(cache, "cran", package, version)
    complete <- file.path(dir, ".complete")
    tarball <- sprintf("%s_%s.tar.gz", package, version)
    github <- "https://github.com/cran"
    cran <- "https://cran.r-project.org/src/contrib"
    urls <- c(
        sprintf("%s/%s/archive/refs/tags/%s.tar.gz", github, package, version),
        file.path(cran, tarball),
        file.path(cran, "Archive", package, tarball)
    )

    for (url in urls) {
        if (file.exists(complete)) {
            break
        }
        path <- tempfile()
        exdir <- tempfile()
        if (!download(url, path)) {
            next
        }
        utils::untar(path, exdir = exdir)
        top <- list.dirs(exdir, recursive = FALSE)[[1L]]
        found <- read.dcf(file.path(top, "DESCRIPTION"), "Version")[[1L]]
        if (!identical(found, version)) {
            message(url, " holds ", package, " ", found, ", not ", version, ".")
            next
        }
        dir.create(dir, recursive = TRUE)
        kept <- file.path(top, c("DESCRIPTION", "NAMESPACE", "R"))
        file.copy(kept, dir, recursive = TRUE)
        writeLines(url, complete)
    }
    if (!file.exists(complete)) {
        stop("Can't fetch ", package, " ", version, ".")
    }

    url <- readLines(complete)
    if (!startsWith(url, "https://github.com/")) {
        notes <<- c(notes, paste0(package, " ", version, ": from ", url))
    }
    dir
}

# Returns the formals of the last `function` assigned to each of `names`, and
# for packages whether the namespace exports it.
definitions <- function(version, package, names) {
    shipped <- package %in% names(shipped_files)
    if (shipped) {
        files <- paste0("R/", shipped_files[[package]], ".R")
        # `base` exports everything and has no `NAMESPACE` file.
        namespace <- if (package != "base") "NAMESPACE"
        dir <- shipped_source(package, version, c(files, namespace))
        files <- file.path(dir, files)
    } else {
        dir <- package_source(package, version)
        collate <- read.dcf(file.path(dir, "DESCRIPTION"), "Collate")[[1L]]
        files <- sort(
            list.files(file.path(dir, "R"), "\\.[RrSsq]$"),
            method = "radix"
        )
        if (!is.na(collate)) {
            files <- scan(text = collate, what = "", quiet = TRUE)
        }
        files <- file.path(dir, "R", files)
    }
    if (package != "base") {
        ns <- parseNamespaceFile(basename(dir), dirname(dir))
    }

    defs <- list()
    walk <- function(node) {
        if (!is.call(node) || calls(node, "function")) {
            return()
        }
        if (calls(node, c(assignments, "assign")) && length(node) >= 3L) {
            target <- node[[2L]]
            value <- node[[3L]]
            while (calls(value, assignments)) {
                value <- value[[3L]]
            }
            named <- is.character(target) ||
                (is.name(target) && !calls(node, "assign"))
            if (
                named &&
                    as.character(target) %in% names &&
                    calls(value, "function")
            ) {
                defs[[as.character(target)]] <<- list(formals = value[[2L]])
            }
        }
        lapply(as.list(node)[-1L], walk)
    }
    for (file in files) {
        lapply(parse(file, keep.source = FALSE, encoding = "UTF-8"), walk)
    }

    checked <- names[!paste0(package, "::", names) %in% hand_written]
    missing <- setdiff(checked, names(defs))
    if (shipped && length(missing)) {
        stop("Add the file defining `", missing[[1L]], "` to `shipped_files`.")
    }
    for (name in names(defs)) {
        defs[[name]]$exported <- package == "base" ||
            name %in% ns$exports ||
            any(vapply(ns$exportPatterns, grepl, logical(1), x = name))
    }
    defs
}

assignments <- c("<-", "=", "<<-")

calls <- function(node, fns) {
    is.call(node) && is.name(node[[1L]]) && as.character(node[[1L]]) %in% fns
}

# Deparses formals without single-expression braces, which the formatter adds
# to stubs without changing the meaning of a default.
signature <- function(fmls) {
    strip <- function(node) {
        if (calls(node, "{") && length(node) == 2L) {
            return(strip(node[[2L]]))
        }
        for (i in seq_along(node)) {
            if (is.call(node[[i]])) node[[i]] <- strip(node[[i]])
        }
        node
    }
    text <- deparse(
        call("function", strip(as.pairlist(fmls)), NULL),
        width.cutoff = 500L
    )
    sub("^function\\((.*)\\) NULL$", "\\1", paste(trimws(text), collapse = " "))
}

# The formals a declaration reads: `oak()` entry names and symbols in `.()`.
declaration_reads <- function(node) {
    if (!is.call(node)) {
        return(character())
    }
    own <- if (calls(node, ".")) {
        all.names(node)
    } else if (calls(node, "oak")) {
        names(node)
    }
    c(own, unlist(lapply(as.list(node)[-1L], declaration_reads)))
}

# Describes a definition's signature, or with `formal` that formal's default
# and position.
describe <- function(def, formal = NULL) {
    if (is.null(def)) {
        return("not defined")
    }
    if (is.null(formal)) {
        return(paste0("(", signature(def$formals), ")"))
    }
    i <- match(formal, names(def$formals))
    if (is.na(i)) {
        "absent"
    } else {
        sprintf("`%s` at position %d", signature(def$formals[i]), i)
    }
}

runs <- function(versions, keys) {
    run <- rle(keys)
    end <- cumsum(run$lengths)
    start <- end - run$lengths + 1L
    range <- ifelse(
        start == end,
        versions[end],
        paste(versions[start], "to", versions[end])
    )
    data.frame(key = run$values, range = range)
}

problems <- character()
differences <- character()
warnings <- character()
notes <- character()

for (path in sort(Sys.glob(file.path(stubs_dir, "*.ty.R")))) {
    package <- sub("\\.ty\\.R$", "", basename(path))
    shipped <- package %in% names(shipped_files)
    label <- if (shipped) "R" else package

    stub <- list()
    for (expr in parse(path, keep.source = FALSE)) {
        if (calls(expr, assignments) && calls(expr[[3L]], "function")) {
            fmls <- expr[[3L]][[2L]]
            reads <- intersect(names(fmls), declaration_reads(expr[[3L]][[3L]]))
            stub[[as.character(expr[[2L]])]] <- list(
                formals = fmls,
                reads = reads
            )
        }
    }

    versions <- if (shipped) {
        r_releases()
    } else {
        package_releases(package)
    }
    found <- lapply(versions, definitions, package, names(stub))
    newest <- paste(label, versions[[length(versions)]])
    range <- paste(label, versions[[1L]], "to", versions[[length(versions)]])
    cat(sprintf(
        "\n%s: %s (%d releases)\n",
        basename(path),
        range,
        length(versions)
    ))

    constant <- character()
    for (name in names(stub)) {
        qualified <- paste0(package, "::", name)
        defs <- lapply(found, `[[`, name)
        latest <- defs[[length(defs)]]

        signatures <- vapply(defs, describe, "")
        changes <- runs(versions, signatures)
        if (nrow(changes) == 1L) {
            constant <- c(constant, name)
        } else {
            cat(
                sprintf("  %s:\n", name),
                sprintf("    %s: %s\n", changes$range, changes$key),
                sep = ""
            )
        }

        for (formal in stub[[name]]$reads) {
            expected <- describe(stub[[name]], formal)
            changed <- runs(versions, vapply(defs, describe, "", formal))
            changed <- changed[!changed$key %in% c(expected, "not defined"), ]
            problems <- c(
                problems,
                sprintf(
                    "%s: `%s` is %s in %s %s, %s in the stub",
                    qualified,
                    formal,
                    changed$key,
                    label,
                    changed$range,
                    expected
                )
            )
        }

        if (qualified %in% hand_written) {
            next
        }
        if (describe(stub[[name]]) != describe(latest)) {
            differences <- c(
                differences,
                sprintf(
                    "%s: %s in the stub, %s in %s",
                    qualified,
                    describe(stub[[name]]),
                    describe(latest),
                    newest
                )
            )
        }
        if (!is.null(latest) && !latest$exported) {
            warnings <- c(
                warnings,
                sprintf("%s: not exported by %s", qualified, newest)
            )
        }
    }
    if (length(constant)) {
        cat(
            "  one signature: ",
            paste(constant, collapse = ", "),
            "\n",
            sep = ""
        )
    }
}

section <- function(title, lines) {
    cat("\n", title, ":\n", sep = "")
    cat(if (length(lines)) paste0("- ", lines) else "none", sep = "\n")
}
section("Formals read by declarations that change within the range", problems)
section("Stubs that differ from the newest release", differences)
section("Warnings: not exported by the newest release", warnings)
section("Sources other than the GitHub mirror", notes)

if (length(problems) || length(differences)) {
    quit(status = 1L)
}
