# Oak's declarations for functions of magrittr. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and magrittr 2.0.5 by
# `scripts/stub-signatures.R`.

`%<>%` <- function(lhs, rhs) {
    declare(oak(BindingOperator(read = TRUE)))
}
