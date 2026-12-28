# Oak's declarations for functions of withr. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and withr 3.0.3 by
# `scripts/stub-signatures.R`.
#
# Checked against every release from withr 2.5.0 to 3.0.3: the signatures are
# the same in all of them.

# `expr` runs in `envir` when that frame exits.
defer <- function(expr, envir = parent.frame(), priority = c("first", "last")) {
    declare(oak({
        Eval(.(substitute(expr)), envir = .(envir), eager = FALSE)
    }))
}
