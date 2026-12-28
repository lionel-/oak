# Oak's declarations for functions of targets. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and targets 1.12.0 by
# `scripts/stub-signatures.R`.
#
# Checked against every release from targets 0.12.0 to 1.12.1. `tar_source()`
# exists from targets 0.13.1 and gained `change_directory`, its last formal, in
# targets 1.0.0. The formals the declaration reads are the same in all of them.

# `files` names scripts or directories, and directories are listed with
# `list.files(recursive = TRUE)`. The default `envir` is uninterpretable. Under
# the default targets configuration it is the global environment.
tar_source <- function(
    files = "R",
    envir = targets::tar_option_get("envir"),
    change_directory = FALSE
) {
    declare(oak({
        Source(
            .(files),
            envir = if (.(missing(envir))) .(globalenv()) else .(envir),
            target = "file_or_dir",
            recursive = TRUE
        )
    }))
}
