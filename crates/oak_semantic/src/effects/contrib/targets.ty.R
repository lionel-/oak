# Oak's declarations for functions of targets. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and targets 1.12.0 by
# `scripts/stub-signatures.R`.

# `files` names scripts or directories, and directories are listed with
# `list.files(recursive = TRUE)`.
tar_source <- function(
    files = "R",
    envir = targets::tar_option_get("envir"),
    change_directory = FALSE
) {
    declare(oak(Source(
        .(files),
        envir = .(envir),
        target = "file_or_dir",
        recursive = TRUE
    )))
}
