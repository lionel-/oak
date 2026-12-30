//! Rename examples shared by the capture tests in `oak_db` and the rename
//! tests in `oak_ide`.
//!
//! A rename captures a read if every write that reaches it after the edits
//! had a different name from the read before the edits. For example, renaming
//! `width` to `size` in `function(width) width + size` makes the second read
//! refer to the parameter. That counts even if both variables hold the same
//! value or nobody calls the function.

use std::ops::Range;

/// A rename template. For example, `function(~@) @ + ^size` marks the
/// parameter that would capture the read of `size`.
///
/// - `@` stands for the old name at each site to edit.
/// - `size` stands for the new name at sites that stay unchanged.
/// - `^` precedes a read that can find a different binding after the edits.
/// - `~` precedes a write that can supply that binding.
///
/// [`Program::render()`] supplies both names.
pub struct Program {
    pub label: &'static str,
    pub place: Place,
    pub template: &'static str,
    pub answer: Answer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A script that no other file sources.
    Script,
    /// A file of a package with other files.
    Package,
    /// A script that another script sources at its top level.
    Sourced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Rename must refuse.
    Captured,
    /// Rename must return its edits.
    Safe,
    /// Refusing would be right, but Oak returns the edits for this reason.
    KnownLimit(&'static str),
}

/// A program for one pair of names. Offsets are in bytes.
pub struct RenderedProgram {
    pub source: String,
    /// The ranges in `source` to replace with the new name.
    pub edits: Vec<Range<usize>>,
    /// The starts of the captured reads and of the writes that supply them.
    pub reads: Vec<usize>,
    pub writes: Vec<usize>,
    /// The edited text. The `edited_*` offsets refer to this text.
    pub edited: String,
    pub edited_sites: Vec<usize>,
    pub edited_reads: Vec<usize>,
    pub edited_writes: Vec<usize>,
}

impl Program {
    /// `old` and `new` are the names as written, with any backticks.
    pub fn render(&self, old: &str, new: &str) -> RenderedProgram {
        render(self.template, old, new)
    }
}

pub fn render(template: &str, old: &str, new: &str) -> RenderedProgram {
    let mut program = RenderedProgram {
        source: String::new(),
        edits: Vec::new(),
        reads: Vec::new(),
        writes: Vec::new(),
        edited: String::new(),
        edited_sites: Vec::new(),
        edited_reads: Vec::new(),
        edited_writes: Vec::new(),
    };
    for character in template.replace("size", new).chars() {
        let start = program.source.len();
        match character {
            '@' => {
                program.source.push_str(old);
                program.edits.push(start..program.source.len());
                program.edited_sites.push(program.edited.len());
                program.edited.push_str(new);
            },
            '^' => {
                program.reads.push(start);
                program.edited_reads.push(program.edited.len());
            },
            '~' => {
                program.writes.push(start);
                program.edited_writes.push(program.edited.len());
            },
            _ => {
                program.source.push(character);
                program.edited.push(character);
            },
        }
    }
    program
}

pub const PROGRAMS: &[Program] = &[
    Program {
        label: "untouched read, named",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ + ^size\nh(@ = 5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "untouched read, positional",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ + ^size\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "ignored test: size defined later",
        place: Place::Script,
        template: "h <- function(~@) @ + ^size\nsize <- 10\nh(@ = 5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "untouched read, unused parameter",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) ^size\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "untouched read in a closure",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) function() @ + ^size\nh(5)()\n",
        answer: Answer::Captured,
    },
    Program {
        label: "untouched read, reverse writes",
        place: Place::Script,
        template: "h <- function() {\n  size <- 8\n  ~@ <- 5\n  ^size\n}\nh()\n",
        answer: Answer::Captured,
    },
    Program {
        label: "edited read, nested parameter",
        place: Place::Script,
        template: "h <- function(@) {\n  f <- function(~size) ^@ + size\n  f(8)\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "edited read, later local write",
        place: Place::Script,
        template: "h <- function(@) {\n  ~size <- 8\n  ^@\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "edited read, no parameters",
        place: Place::Script,
        template: "h <- function() {\n  @ <- 5\n  ~size <- 8\n  ^@\n}\nh()\n",
        answer: Answer::Captured,
    },
    Program {
        label: "both arms write",
        place: Place::Script,
        template: "h <- function(@, p) {\n  if (p) ~size <- 8 else ~size <- 9\n  ^@\n}\nc(h(5, TRUE), h(5, FALSE))\n",
        answer: Answer::Captured,
    },
    Program {
        label: "equal values hide it",
        place: Place::Script,
        template: "size <- 5\nh <- function(~@) @ + ^size\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "loop variable read after the loop",
        place: Place::Script,
        template: "h <- function(@) {\n  for (~size in 8) NULL\n  ^@\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "read in the loop body",
        place: Place::Script,
        template: "h <- function(@) {\n  out <- 0\n  for (~size in 8) out <- ^@\n  out\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "file level, both writes",
        place: Place::Script,
        template: "@ <- 5\n~size <- 8\n^@\n",
        answer: Answer::Captured,
    },
    Program {
        label: "file level, function body",
        place: Place::Script,
        template: "@ <- 5\n~size <- 8\nh <- function() ^@\nh()\n",
        answer: Answer::Captured,
    },
    Program {
        label: "closure before a later write",
        place: Place::Script,
        template: "h <- function(@) {\n  g <- function() ^@\n  ~size <- 8\n  g()\n}\nh(5)\n",
        answer: Answer::KnownLimit(
            "`g()` could also run before the later write",
        ),
    },
    Program {
        label: "closure after both writes",
        place: Place::Script,
        template: "h <- function(@) {\n  ~size <- 8\n  g <- function() ^@\n  g()\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "no caller",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ + ^size\n",
        answer: Answer::Captured,
    },
    Program {
        label: "forwarded tag",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ + ^size\nw <- function(...) h(...)\nw(@ = 5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "tag and value, captured body",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ + ^size\nh(@ = size)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "caller value",
        place: Place::Script,
        template: "size <- 10\n~@ <- 5\nh <- function(x) x\nh(^size)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "native pipe",
        place: Place::Script,
        template: "size <- 10\nh <- function(~@) @ |> sum(^size)\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "near miss, edited read first",
        place: Place::Script,
        template: "h <- function(@) {\n  size <- @ + 1\n  size\n}\nh(5)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "near miss, untouched read first",
        place: Place::Script,
        template: "h <- function() {\n  size <- 8\n  @ <- size + 1\n  @\n}\nh()\n",
        answer: Answer::Safe,
    },
    Program {
        label: "caller tag and value",
        place: Place::Script,
        template: "size <- 10\nh <- function(@) @\nh(@ = size)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "independent inner binding",
        place: Place::Script,
        template: "h <- function(@) {\n  f <- function(size) size\n  @ + f(8)\n}\nh(5)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "disjoint arms",
        place: Place::Script,
        template: "h <- function(@, p) {\n  if (p) @ else {\n    size <- 8\n    size\n  }\n}\nc(h(5, TRUE), h(5, FALSE))\n",
        answer: Answer::Safe,
    },
    Program {
        label: "member and tag",
        place: Place::Script,
        template: "h <- function(@) list(size = @)$size\nh(5)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "one arm writes",
        place: Place::Script,
        template: "h <- function(@, p) {\n  if (p) ~size <- 8\n  ^@\n}\nc(h(5, TRUE), h(5, FALSE))\n",
        answer: Answer::KnownLimit(
            "the parameter still supplies the read when `p` is false",
        ),
    },
    Program {
        label: "bare call skips a scalar",
        place: Place::Script,
        template: "size <- function() 11\nh <- function() {\n  @ <- 5\n  @ + size()\n}\nh()\n",
        answer: Answer::Safe,
    },
    Program {
        label: "parenthesized head",
        place: Place::Script,
        template: "size <- function() 11\nh <- function() {\n  ~@ <- 5\n  tryCatch((^size)(), error = function(e) -1)\n}\nh()\n",
        answer: Answer::Captured,
    },
    Program {
        label: "bare call takes a function",
        place: Place::Script,
        template: "size <- function() 11\nh <- function() {\n  ~@ <- function() 5\n  ^size()\n}\nh()\n",
        answer: Answer::KnownLimit(
            "a bare call looks for a function, not for a value",
        ),
    },
    Program {
        label: "quoted code",
        place: Place::Script,
        template: "h <- function(@) {\n  quote(size)\n  @\n}\nh(5)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "safe reads with an unrelated outer read",
        place: Place::Script,
        template: "size <- 10\nh <- function(@) {\n  size <- @ + 1\n  size\n}\ng <- function(b) size\nh(5)\n",
        answer: Answer::Safe,
    },
    Program {
        label: "safe read, then a captured one",
        place: Place::Script,
        template: "h <- function(@) {\n  a <- @\n  ~size <- 8\n  a + ^@\n}\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "inconclusive read, then a captured one",
        place: Place::Script,
        template: "h <- function(@, p) {\n  if (p) size <- 8\n  a <- @\n  ~size <- 9\n  a + ^@\n}\nc(h(5, TRUE), h(5, FALSE))\n",
        answer: Answer::Captured,
    },
    Program {
        label: "package, local conflict",
        place: Place::Package,
        template: "size <- 10\nh <- function(~@) @ + ^size\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "package, file-level conflict",
        place: Place::Package,
        template: "@ <- 5\n~size <- 8\nh <- function() ^@\nh()\n",
        answer: Answer::KnownLimit(
            "another file of the package could bind the name",
        ),
    },
    Program {
        label: "sourced, local conflict",
        place: Place::Sourced,
        template: "size <- 10\nh <- function(~@) @ + ^size\nh(5)\n",
        answer: Answer::Captured,
    },
    Program {
        label: "sourced, file-level conflict",
        place: Place::Sourced,
        template: "@ <- 5\n~size <- 8\n^@\n",
        answer: Answer::KnownLimit(
            "the file that sources this one could bind the name",
        ),
    },
];
