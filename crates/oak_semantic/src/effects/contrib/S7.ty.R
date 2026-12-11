# Oak's declarations for functions of S7. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures written by hand: S7 0.2.2, installed on the machine that generated
# the other stubs with R version 4.5.2 (2025-10-31), doesn't define `:=`. A
# binary operator takes two formals, and their names are not checked against a
# release of S7 that defines it.

`:=` <- function(left, right) {
    declare(oak(BindingOperator))
}
