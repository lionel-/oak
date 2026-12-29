# Oak's declarations for functions of utils. Each function has its complete
# signature and a `declare(oak(...))` body, which Oak reads without running.
#
# Signatures generated from R version 4.5.2 (2025-10-31) and utils 4.5.2 by
# `scripts/stub-signatures.R`. They are checked against R 4.3.1, 4.4.1 and
# 4.5.2.

# `help()` first tries to evaluate `topic` as a character scalar. Otherwise
# it uses the written name, as in `help(mean)`, or a reserved word.
help <- function(
    topic,
    package = NULL,
    lib.loc = NULL,
    verbose = getOption("verbose"),
    try.all.packages = getOption("help.try.all.packages"),
    help_type = getOption("help_type")
) {
    declare(oak(topic = BareName))
}
