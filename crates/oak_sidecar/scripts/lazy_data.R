# Write the object names of installed packages' lazy data.
#
# Each `data/Rdata.rds` is a named list from dataset names to the names of the
# objects the dataset creates. `pkg::name` reaches objects, not datasets, so
# only the object names are written.
#
# The first command-line argument names a UTF-8 file with one `Rdata.rds`
# path per line, and the second names the output file. For each successful
# read, the output has a record with the input's zero-based index alone, then
# one `<index>\t<name>` record per object. An unreadable index file produces a
# message on stderr and no records, without stopping other reads. Exit with
# code 1 unless exactly two arguments are supplied.

args <- commandArgs(trailingOnly = TRUE)

if (length(args) != 2L) {
    message("'paths' and 'output' are required arguments.")
    quit(status = 1L)
}

paths <- readLines(args[[1L]], encoding = "UTF-8", warn = FALSE)
output <- file(args[[2L]], open = "wb")

for (i in seq_along(paths)) {
    path <- paths[[i]]

    names <- tryCatch(
        {
            index <- readRDS(path)
            stopifnot(
                is.list(index),
                all(vapply(index, is.character, logical(1)))
            )
            as.character(unlist(index, use.names = FALSE))
        },
        error = function(err) {
            message("Can't read '", path, "': ", conditionMessage(err))
            NULL
        }
    )
    if (!is.character(names)) {
        next
    }

    # A partial list cannot establish absence.
    if (anyNA(names)) {
        message("Can't represent all names in '", path, "'")
        next
    }

    # `writeBin()` terminates each string with NUL, so names can contain
    # tabs and newlines without splitting a record.
    writeBin(as.character(i - 1L), output)
    if (length(names)) {
        writeBin(enc2utf8(paste0(i - 1L, "\t", names)), output, useBytes = TRUE)
    }
}

close(output)
