# Oak's declarations for functions of S7. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures written by hand from the sources of S7 1.0.1. Checked against
# every release from S7 0.1.0 to 1.0.1: `:=` exists from S7 1.0.0, with the
# same signature since.

`:=` <- function(lhs, rhs) {
    declare(oak({
        BindingOperator
    }))
}
