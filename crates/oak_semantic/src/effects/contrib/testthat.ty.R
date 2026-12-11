# Oak's declarations for functions of testthat. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and testthat 3.3.2 by
# `scripts/stub-signatures.R`.

test_that <- function(desc, code) {
    declare(oak(code = EvalQ(.(new.env(parent = parent.frame())))))
}
