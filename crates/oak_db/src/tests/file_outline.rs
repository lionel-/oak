use biome_rowan::TextRange;
use biome_rowan::TextSize;
use salsa::Setter;

use crate::test_path::file_path;
use crate::tests::resolver::install_packages;
use crate::tests::test_db::workspace_root;
use crate::tests::test_db::TestDb;
use crate::DbInputs;
use crate::File;
use crate::FileRevision;
use crate::OutlineSymbol;
use crate::OutlineSymbolKind;

fn setup_workspace(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(name, contents)| {
            File::new(
                db,
                file_path(name),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

/// Includes bindings inside calls and function bodies.
fn outline_all(contents: &str) -> String {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", contents)]);
    render(contents, files[0].outline(&db), |_| true)
}

/// Applies the default `oak.symbols.includeAssignmentsInBlocks` setting.
/// Omits in-block variables and moves their children to the nearest retained
/// ancestor.
fn outline(contents: &str) -> String {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", contents)]);
    render(contents, files[0].outline(&db), |symbol| {
        !matches!(symbol.kind, OutlineSymbolKind::Variable { in_block: true })
    })
}

/// Renders each retained entry as `Kind name (detail) range @name_range`,
/// indented by depth, with zero-based `line:column` byte positions. A section's
/// `name_range` is checked against its heading comment but not rendered.
fn render(text: &str, symbols: &[OutlineSymbol], keep: impl Fn(&OutlineSymbol) -> bool) -> String {
    // The depth of each entry among kept entries, or `None` if dropped.
    let mut depths: Vec<Option<usize>> = Vec::with_capacity(symbols.len());
    let mut out = String::new();

    for (index, symbol) in symbols.iter().enumerate() {
        // Clients find the symbol under the cursor by `range`, so each entry
        // must lie inside its parent as well as contain its own name.
        if let Some(parent) = symbol.parent {
            assert!(parent < index);
            assert!(symbols[parent].range.contains_range(symbol.range));
        }
        assert!(symbol.range.contains_range(symbol.name_range));

        if !keep(symbol) {
            depths.push(None);
            continue;
        }

        let mut ancestor = symbol.parent;
        let depth = loop {
            match ancestor {
                None => break 0,
                Some(parent) => match depths[parent] {
                    Some(depth) => break depth + 1,
                    None => ancestor = symbols[parent].parent,
                },
            }
        };
        depths.push(Some(depth));

        let kind = match symbol.kind {
            OutlineSymbolKind::Function => "Function",
            OutlineSymbolKind::Variable { in_block: false } => "Variable",
            OutlineSymbolKind::Variable { in_block: true } => "Variable(in block)",
            OutlineSymbolKind::Method => "Method",
            OutlineSymbolKind::Test => "Test",
            OutlineSymbolKind::Section => "Section",
        };
        out.push_str(&"  ".repeat(depth));
        out.push_str(&format!("{kind} {}", symbol.name));
        if let Some(detail) = &symbol.detail {
            out.push_str(&format!(" ({detail})"));
        }
        out.push_str(&format!(" {}", range(text, symbol.range)));
        if symbol.kind == OutlineSymbolKind::Section {
            let heading_end = symbol.range.start() + TextSize::of(heading(text, symbol.range));
            assert_eq!(
                symbol.name_range,
                TextRange::new(symbol.range.start(), heading_end)
            );
        } else {
            out.push_str(&format!(" @{}", range(text, symbol.name_range)));
        }
        out.push('\n');
    }

    out
}

/// The heading comment at the start of a section's range, without its line
/// terminator.
fn heading(text: &str, range: TextRange) -> &str {
    let rest = &text[usize::from(range.start())..];
    let line = rest.split('\n').next().unwrap_or(rest);
    line.strip_suffix('\r').unwrap_or(line)
}

fn range(text: &str, range: TextRange) -> String {
    format!(
        "{}-{}",
        position(text, range.start()),
        position(text, range.end())
    )
}

fn position(text: &str, offset: TextSize) -> String {
    let before = &text[..usize::from(offset)];
    let line = before.matches('\n').count();
    let column = before.len() - before.rfind('\n').map_or(0, |newline| newline + 1);
    format!("{line}:{column}")
}

#[test]
fn test_outline_if_statement() {
    let text = "
if (TRUE) {
  # section in if ----
  x <- 1
} else {
  # section in else ----
  y <- 2
}
";
    assert_eq!(
        outline(text),
        "\
Section section in if 2:2-3:8
  Variable x 3:2-3:8 @3:2-3:3
Section section in else 5:2-6:8
  Variable y 6:2-6:8 @6:2-6:3
"
    );
}

#[test]
fn test_outline_for_statement() {
    let text = "
for (i in 1:10) {
  # section in for ----
  x <- i
}
";
    assert_eq!(
        outline(text),
        "\
Section section in for 2:2-3:8
  Variable x 3:2-3:8 @3:2-3:3
"
    );
}

#[test]
fn test_outline_while_statement() {
    let text = "
while (i < 10) {
  # section in while ----
  x <- i
}
";
    assert_eq!(
        outline(text),
        "\
Section section in while 2:2-3:8
  Variable x 3:2-3:8 @3:2-3:3
"
    );
}

#[test]
fn test_outline_repeat_statement() {
    let text = "
repeat {
  # section in repeat ----
  x <- i
  if (TRUE) {
    y <- i
  }
}
";
    assert_eq!(
        outline(text),
        "\
Section section in repeat 2:2-6:3
  Variable x 3:2-3:8 @3:2-3:3
  Variable y 5:4-5:10 @5:4-5:5
"
    );
}

#[test]
fn test_outline_nested_control_flow() {
    let text = "
# top level section ----
if (TRUE) {
  # section in if ----
  for (i in 1:10) {
    # nested section in for ----
    while (j < i) {
      # deeply nested section ----
      j <- j + 1
    }
  }
}
";
    assert_eq!(
        outline(text),
        "\
Section top level section 1:0-11:1
  Section section in if 3:2-10:3
    Section nested section in for 5:4-9:5
      Section deeply nested section 7:6-8:16
        Variable j 8:6-8:16 @8:6-8:7
"
    );
}

#[test]
fn test_outline_comment_sections() {
    assert_eq!(outline("# foo"), "");
    assert_eq!(outline("# foo ---"), "");
    assert_eq!(outline("########"), "");
    assert_eq!(outline("# foo ----"), "Section foo 0:0-0:10\n");
}

#[test]
fn test_outline_assignment() {
    assert_eq!(outline("foo <- 1"), "Variable foo 0:0-0:8 @0:0-0:3\n");
}

#[test]
fn test_outline_assignment_function() {
    assert_eq!(
        outline("foo <- function() {}"),
        "Function foo (function()) 0:0-0:20 @0:0-0:3\n"
    );
    assert_eq!(
        outline("foo = function(a, b = 1, ...) {}"),
        "Function foo (function(a, b, ...)) 0:0-0:32 @0:0-0:3\n"
    );
    assert_eq!(
        outline("foo <- \\(x) x"),
        "Function foo (function(x)) 0:0-0:13 @0:0-0:3\n"
    );
}

#[test]
fn test_outline_assignment_function_nested() {
    assert_eq!(
        outline("foo <- function() { bar <- function() 1 }"),
        "\
Function foo (function()) 0:0-0:41 @0:0-0:3
  Function bar (function()) 0:20-0:39 @0:20-0:23
"
    );
}

#[test]
fn test_outline_assignment_function_nested_section() {
    let text = "
## title0 ----
foo <- function() {
  # title1 ----
  ### title2 ----
  ## title3 ----
  # title4 ----
}
# title5 ----";
    assert_eq!(
        outline(text),
        "\
Section title0 1:0-7:1
  Function foo (function()) 2:0-7:1 @2:0-2:3
    Section title1 3:2-5:16
      Section title2 4:2-4:17
      Section title3 5:2-5:16
    Section title4 6:2-6:15
Section title5 8:0-8:13
"
    );
}

#[test]
fn test_outline_section_ranges_extend() {
    // With no final newline, the last section still contains `z <- 3`.
    let text = "# Section 1 ----
x <- 1
y <- 2
# Section 2 ----
z <- 3";
    assert_eq!(
        outline(text),
        "\
Section Section 1 0:0-2:6
  Variable x 1:0-1:6 @1:0-1:1
  Variable y 2:0-2:6 @2:0-2:1
Section Section 2 3:0-4:6
  Variable z 4:0-4:6 @4:0-4:1
"
    );
}

#[test]
fn test_outline_section_ranges_in_function() {
    let text = "foo <- function() {
  # Section A ----
  x <- 1
  y <- 2
  # Section B ----
  z <- 3
}";
    assert_eq!(
        outline(text),
        "\
Function foo (function()) 0:0-6:1 @0:0-0:3
  Section Section A 1:2-3:8
  Section Section B 4:2-5:8
"
    );
}

#[test]
fn test_outline_call_test_that() {
    let text = "
test_that_not('foo', {
  1
})

# title ----

test_that('foo', {
  # title1 ----
  1
  # title2 ----
  foo <- function() {
    2
  }
})

# title2 ----
test_that('bar', {
  1
})
";
    assert_eq!(
        outline(text),
        "\
Section title 5:0-15:0
  Test foo 7:0-14:2 @7:10-7:15
    Section title1 8:2-9:3
    Section title2 10:2-13:3
      Function foo (function()) 11:2-13:3 @11:2-11:5
Section title2 16:0-19:2
  Test bar 17:0-19:2 @17:10-17:15
"
    );
}

#[test]
fn test_outline_test_that_needs_a_literal_first_argument() {
    assert_eq!(outline("test_that(desc, { f <- function() 1 })"), "");
    assert_eq!(
        outline("test_that(desc = 'foo', { f <- function() 1 })"),
        ""
    );
    assert_eq!(outline("test_that('', { f <- function() 1 })"), "");
}

/// A string tag still names the first argument, so the call is skipped. The
/// legacy tree-sitter collector lists a test `desc` with child `g` here,
/// taking the tag as the description.
#[test]
fn test_outline_test_that_with_quoted_tag_lists_nothing() {
    assert_eq!(
        outline("test_that(\"desc\" = \"a test\", { g <- function() 1 })"),
        ""
    );
}

#[test]
fn test_outline_test_that_shows_description_as_written() {
    assert_eq!(
        outline("test_that('my test', 1)"),
        "Test my test 0:0-0:23 @0:10-0:19\n"
    );
}

#[test]
fn test_outline_call_methods() {
    let text = "
# section ----
list(
    foo = function() {
        1
        # nested section ----
        nested <- function() {}
    }, # matched
    function() {
        2
        # `nested` is a symbol even if the unnamed method is not
        nested <- function () {
    }
    }, # not matched
    bar = function() {
        3
    }, # matched
    baz = (function() {
        4
    }) # not matched
)
";
    assert_eq!(
        outline(text),
        "\
Section section 1:0-20:1
  Method foo (function()) 3:4-7:5 @3:4-3:7
    Section nested section 5:8-6:31
      Function nested (function()) 6:8-6:31 @6:8-6:14
  Function nested (function()) 11:8-12:5 @11:8-11:14
  Method bar (function()) 14:4-16:5 @14:4-14:7
"
    );
}

#[test]
fn test_outline_call_arguments() {
    let text = "
# section ----
local({
    a <- function() {
        1
    }
})
";
    assert_eq!(
        outline(text),
        "\
Section section 1:0-6:2
  Function a (function()) 3:4-5:5 @3:4-3:5
"
    );
}

#[test]
fn test_outline_rhs_braced_list() {
    let text = "
foo <- {
    bar <- function() {}
}
";
    assert_eq!(
        outline(text),
        "\
Variable foo 1:0-3:1 @1:0-1:3
  Function bar (function()) 2:4-2:24 @2:4-2:7
"
    );
}

#[test]
fn test_outline_rhs_methods() {
    let text = "
# section ----
class <- r6::r6class(
  'class',
  public = list(
    initialize = function() 'initialize',
    foo = function() 'foo'
  ),
  private = list(
    bar = function() 'bar'
  )
)
";
    assert_eq!(
        outline(text),
        "\
Section section 1:0-11:1
  Variable class 2:0-11:1 @2:0-2:5
    Method initialize (function()) 5:4-5:40 @5:4-5:14
    Method foo (function()) 6:4-6:26 @6:4-6:7
    Method bar (function()) 9:4-9:26 @9:4-9:7
"
    );
}

#[test]
fn test_outline_nested_assignments() {
    let text = "
local({
  inner1 <- 1            # Not a symbol
})
a <- function() {
  inner2 <- 2            # Not a symbol
  inner3 <- function() 3 # Symbol
}
outer <- 4
";
    assert_eq!(
        outline(text),
        "\
Function a (function()) 4:0-7:1 @4:0-4:1
  Function inner3 (function()) 6:2-6:24 @6:2-6:8
Variable outer 8:0-8:10 @8:0-8:5
"
    );
    assert_eq!(outline("call({ foo <- 1 })"), "");
}

#[test]
fn test_outline_nested_assignments_enabled() {
    let text = "
local({
  inner1 <- 1
})
a <- function() {
  inner2 <- 2
  inner3 <- function() 3
}
outer <- 4
";
    assert_eq!(
        outline_all(text),
        "\
Variable(in block) inner1 2:2-2:13 @2:2-2:8
Function a (function()) 4:0-7:1 @4:0-4:1
  Variable(in block) inner2 5:2-5:13 @5:2-5:8
  Function inner3 (function()) 6:2-6:24 @6:2-6:8
Variable outer 8:0-8:10 @8:0-8:5
"
    );
}

#[test]
fn test_outline_dropped_in_block_variable_reparents_its_children() {
    let text = "
f <- function() {
  # Section ----
  x <- list(
    g = function() {
      h <- function() 1
    }
  )
}
";
    assert_eq!(
        outline_all(text),
        "\
Function f (function()) 1:0-8:1 @1:0-1:1
  Section Section 2:2-7:3
    Variable(in block) x 3:2-7:3 @3:2-3:3
      Method g (function()) 4:4-6:5 @4:4-4:5
        Function h (function()) 5:6-5:23 @5:6-5:7
"
    );
    assert_eq!(
        outline(text),
        "\
Function f (function()) 1:0-8:1 @1:0-1:1
  Section Section 2:2-7:3
    Method g (function()) 4:4-6:5 @4:4-4:5
      Function h (function()) 5:6-5:23 @5:6-5:7
"
    );
}

#[test]
fn test_outline_section_in_blocks() {
    let text = "
# level 1 ----

{
  ## foo ----
  1
  2 ## bar ----
  3
  4
  {
    ## qux ----
    5
  }
  ## baz ----
}

list({
  ## foo ----
  1
  2 ## bar ----
  3
  4
  {
    ## qux ----
    5
  }
  ## baz ----
})

## level 2 ----

{
  # foo ----
  1
  2 # bar ----
  3
  4
  {
    # qux ----
    5
  }
  # baz ----
}

list({
  # foo ----
  1
  2 # bar ----
  3
  4
  {
    # qux ----
    5
  }
  # baz ----
})
";
    assert_eq!(
        outline(text),
        "\
Section level 1 1:0-55:2
  Section foo 4:2-12:3
    Section qux 10:4-11:5
  Section baz 13:2-13:13
  Section foo 17:2-25:3
    Section qux 23:4-24:5
  Section baz 26:2-26:13
  Section level 2 29:0-55:2
    Section foo 32:2-40:3
      Section qux 38:4-39:5
    Section baz 41:2-41:12
    Section foo 45:2-53:3
      Section qux 51:4-52:5
    Section baz 54:2-54:12
"
    );
}

#[test]
fn test_outline_section_in_calls() {
    let text = "
# level 1 ----

list(
  ## foo ----
  1,
  2, ## bar ----
  3,
  4
  ## baz ----
)

## level 2 ----

list(
  # foo ----
  1,
  2, # bar ----
  3,
  4
  # baz ----
)
";
    assert_eq!(
        outline(text),
        "\
Section level 1 1:0-21:1
  Section foo 4:2-8:3
  Section baz 9:2-9:13
  Section level 2 12:0-21:1
    Section foo 15:2-19:3
    Section baz 20:2-20:12
"
    );
}

#[test]
fn test_outline_function_definition() {
    let text = "
function(
  X,
  # Section in parameters ----
  y
) {
  # Section in body ----
  x <- 1
}
";
    assert_eq!(
        outline(text),
        "\
Section Section in parameters 3:2-4:3
Section Section in body 6:2-7:8
"
    );
}

#[test]
fn test_outline_heading_after_code_is_not_a_section() {
    let text = "
x <- 1 # After code ----
{
  y <- 2 ## After code in block ----
}
f( # After paren ----
  1
)
";
    assert_eq!(
        outline(text),
        "\
Variable x 1:0-1:6 @1:0-1:1
Variable y 3:2-3:8 @3:2-3:3
"
    );
}

#[test]
fn test_outline_roxygen_heading_is_not_a_section() {
    let text = "
#' # Example ----
f <- function() {
  #' # In body ----
  1
}
";
    assert_eq!(outline(text), "Function f (function()) 2:0-5:1 @2:0-2:1\n");
}

#[test]
fn test_outline_knitr_chunk_header_is_not_a_section() {
    assert_eq!(
        outline("## ----chunk-name----\nx <- 1\n"),
        "Variable x 1:0-1:6 @1:0-1:1\n"
    );
}

#[test]
fn test_outline_names_display_as_symbols() {
    let text = "
\"foo\" <- 1
\"my fun\" <- function() 1
`my var` <- 2
`bar` <- 3
list(\"my method\" = function() 1, `other method` = function() 2)
";
    assert_eq!(
        outline(text),
        "\
Variable foo 1:0-1:10 @1:0-1:5
Function `my fun` (function()) 2:0-2:24 @2:0-2:8
Variable `my var` 3:0-3:13 @3:0-3:8
Variable bar 4:0-4:10 @4:0-4:5
Method `my method` (function()) 5:5-5:31 @5:5-5:16
Method `other method` (function()) 5:33-5:62 @5:33-5:47
"
    );
}

#[test]
fn test_outline_complex_targets_show_source_text() {
    assert_eq!(
        outline("x$y <- 1\nnames(x) <- \"a\"\n"),
        "\
Variable x$y 0:0-0:8 @0:0-0:3
Variable names(x) 1:0-1:15 @1:0-1:8
"
    );
}

#[test]
fn test_outline_right_assignment() {
    let text = "
1 -> x
(function(a) a) -> f
g <- function() {
  2 -> y
}
";
    assert_eq!(
        outline_all(text),
        "\
Variable x 1:0-1:6 @1:5-1:6
Function f (function(a)) 2:0-2:20 @2:19-2:20
Function g (function()) 3:0-5:1 @3:0-3:1
  Variable(in block) y 4:2-4:8 @4:7-4:8
"
    );
}

#[test]
fn test_outline_super_assignment() {
    let text = "
x <<- 1
f <<- function() {
  y <<- 2
  h <<- function() 3
}
1 ->> z
";
    assert_eq!(
        outline_all(text),
        "\
Variable x 1:0-1:7 @1:0-1:1
Function f (function()) 2:0-5:1 @2:0-2:1
  Variable(in block) y 3:2-3:9 @3:2-3:3
  Function h (function()) 4:2-4:20 @4:2-4:3
Variable z 6:0-6:7 @6:6-6:7
"
    );
}

#[test]
fn test_outline_assign_call() {
    let text = "
assign(\"x\", 1)
assign(\"f\", function(a) {
  # Body ----
  1
})
assign(\"my var\", list(m = function() 1))
g <- function() {
  assign(\"y\", 2)
}
";
    assert_eq!(
        outline_all(text),
        "\
Variable x 1:0-1:14 @1:7-1:10
Function f (function(a)) 2:0-5:2 @2:7-2:10
  Section Body 3:2-4:3
Variable `my var` 6:0-6:40 @6:7-6:15
  Method m (function()) 6:22-6:38 @6:22-6:23
Function g (function()) 7:0-9:1 @7:0-7:1
  Variable(in block) y 8:2-8:16 @8:9-8:12
"
    );
}

#[test]
fn test_outline_assign_with_explicit_environment_is_not_a_binding() {
    // The semantic index doesn't record a binding for `envir =`, so this is
    // an ordinary call whose named function argument is a method.
    assert_eq!(
        outline("assign(\"x\", envir = e, value = function() 1)\n"),
        "Method value (function()) 0:23-0:43 @0:23-0:28\n"
    );
}

/// `%<>%` binds its left operand only when magrittr supplies it.
#[test]
fn test_outline_binding_operator_needs_its_package_attached() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["magrittr"]);
    let attached = "library(magrittr)\nx %<>% f()\n";
    let detached = "x %<>% f()\n";
    let files = setup_workspace(&mut db, &[("w/a.R", attached), ("w/b.R", detached)]);

    assert_eq!(
        render(attached, files[0].outline(&db), |_| true),
        "Variable x 1:0-1:10 @1:0-1:1\n"
    );
    assert_eq!(render(detached, files[1].outline(&db), |_| true), "");
}

#[test]
fn test_outline_pipe_result_is_a_variable() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["magrittr"]);
    let text = "library(magrittr)\nx %<>% function(y) y\nx %<>% (function(y) y)\n";
    let file = setup_workspace(&mut db, &[("w/a.R", text)])[0];
    // Anonymous functions have no outline entry of their own.
    assert_eq!(
        render(text, file.outline(&db), |_| true),
        "\
Variable x 1:0-1:20 @1:0-1:1
Variable x 2:0-2:22 @2:0-2:1
"
    );
}

#[test]
fn test_outline_walks_the_pipe_stage_without_treating_it_as_the_value() {
    let mut db = TestDb::new();
    install_packages(&mut db, &["magrittr"]);
    let text = "library(magrittr)\nx %<>% f(g <- function() 1)\n";
    let file = setup_workspace(&mut db, &[("w/a.R", text)])[0];
    assert_eq!(
        render(text, file.outline(&db), |_| true),
        "Variable x 1:0-1:27 @1:0-1:1\n  Function g (function()) 1:9-1:26 @1:9-1:10\n"
    );
}

#[test]
fn test_outline_assign_call_keeps_headings_in_arguments() {
    let text = "
assign(
  # Which definition ----
  \"f\", function() { g <- function() 2 })
";
    assert_eq!(
        outline(text),
        "\
Function f (function()) 1:0-3:40 @3:2-3:5
  Section Which definition 2:2-3:39
    Function g (function()) 3:20-3:37 @3:20-3:21
"
    );
}

#[test]
fn test_outline_assign_call_walks_other_arguments() {
    let text = "assign(\"f\", 42, inherits = {g <- function() 2; FALSE})\n";
    assert_eq!(
        outline(text),
        "\
Variable f 0:0-0:54 @0:7-0:10
  Function g (function()) 0:28-0:45 @0:28-0:29
"
    );
}

#[test]
fn test_outline_assign_call_named_value_is_not_a_method() {
    let text = "assign(\"f\", value = function() {\n  h <- function() 1\n})\n";
    assert_eq!(
        outline(text),
        "\
Function f (function()) 0:0-2:2 @0:7-0:10
  Function h (function()) 1:2-1:19 @1:2-1:3
"
    );
}

#[test]
fn test_outline_assignment_without_value() {
    assert_eq!(
        outline("ok <- 1\nx <-"),
        "\
Variable ok 0:0-0:7 @0:0-0:2
Variable x 1:0-1:4 @1:0-1:1
"
    );
}

#[test]
fn test_outline_mixed_assignment_precedence() {
    // R parses the outer assignment as `=`, binding `a` to the value of
    // `b <- function(x) x`. The legacy tree-sitter collector groups the
    // operators differently and lists one variable named `a = b`.
    assert_eq!(
        outline("a = b <- function(x) x"),
        "\
Variable a 0:0-0:22 @0:0-0:1
  Function b (function(x)) 0:4-0:22 @0:4-0:5
"
    );
}

#[test]
fn test_outline_test_that_with_comment_before_description() {
    // The legacy tree-sitter collector lists nothing here because the comment
    // is a node in the argument list. In Rowan, comments are trivia, so the
    // description is still the first argument.
    let text = "test_that(\n  # why\n  \"this works\", 1)\n";
    assert_eq!(outline(text), "Test this works 0:0-2:18 @2:2-2:14\n");
}

#[test]
fn test_outline_section_range_with_cr_line_endings() {
    // Line terminators are `\r` alone, so `end_of_previous_line()` finds no
    // line before the next heading. The section's range still contains its
    // heading.
    let text = "# one ----\rx <- 1\r# two ----\ry <- 2";
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[("w/a.R", text)]);
    let sections: Vec<(String, TextRange, TextRange)> = files[0]
        .outline(&db)
        .iter()
        .filter(|symbol| symbol.kind == OutlineSymbolKind::Section)
        .map(|symbol| (symbol.name.clone(), symbol.range, symbol.name_range))
        .collect();
    assert_eq!(sections, vec![
        (
            String::from("one"),
            TextRange::new(0.into(), 10.into()),
            TextRange::new(0.into(), 10.into()),
        ),
        (
            String::from("two"),
            TextRange::new(18.into(), 35.into()),
            TextRange::new(18.into(), 28.into()),
        ),
    ]);
}

#[test]
fn test_outline_open_section_ends_at_last_element() {
    assert_eq!(
        outline("# S ----\nz <- 3"),
        "\
Section S 0:0-1:6
  Variable z 1:0-1:6 @1:0-1:1
"
    );
    // Ends at the end of `x <- 1`, the list's last element, not at the
    // closing brace.
    assert_eq!(
        outline("{\n  # A ----\n  x <- 1 }"),
        "\
Section A 1:2-2:8
  Variable x 2:2-2:8 @2:2-2:3
"
    );
}

#[test]
fn test_outline_sections_close_at_equal_or_higher_level() {
    let text = "
# A ----
## B ----
### C ----
x <- 1
## D ----
y <- 2
# E ----
### F ----
## G ----
";
    assert_eq!(
        outline(text),
        "\
Section A 1:0-6:6
  Section B 2:0-4:6
    Section C 3:0-4:6
      Variable x 4:0-4:6 @4:0-4:1
  Section D 5:0-6:6
    Variable y 6:0-6:6 @6:0-6:1
Section E 7:0-9:9
  Section F 8:0-8:10
  Section G 9:0-9:9
"
    );
}

#[test]
fn test_outline_section_in_call_arguments() {
    // A `{targets}` script.
    let text = "
list(
  # Data ----
  tar_target(raw, read()),
  # Model ----
  tar_target(fit, model(raw))
)
";
    assert_eq!(
        outline(text),
        "\
Section Data 2:2-3:26
Section Model 4:2-5:29
"
    );
}

#[test]
fn test_outline_section_before_separator() {
    let text = "
list(
  1
  # Before comma ----
  , 2
)
";
    assert_eq!(outline(text), "Section Before comma 3:2-4:5\n");
}

#[test]
fn test_outline_heading_does_not_close_enclosing_list_sections() {
    let text = "
# Outer ----
f <- function() {
  # Inner ----
  1
}
g <- function() 2
";
    assert_eq!(
        outline(text),
        "\
Section Outer 1:0-6:17
  Function f (function()) 2:0-5:1 @2:0-2:1
    Section Inner 3:2-4:3
  Function g (function()) 6:0-6:17 @6:0-6:1
"
    );
}

#[test]
fn test_outline_section_after_byte_order_mark() {
    // U+FEFF takes three bytes.
    assert_eq!(
        outline("\u{FEFF}# Section ----\nx <- 1\n"),
        "\
Section Section 0:3-1:6
  Variable x 1:0-1:6 @1:0-1:1
"
    );
}

#[test]
fn test_outline_section_range_with_crlf() {
    assert_eq!(
        outline("# A ----\r\nx <- 1\r\n# B ----\r\n"),
        "\
Section A 0:0-1:6
  Variable x 1:0-1:6 @1:0-1:1
Section B 2:0-2:8
"
    );
}

#[test]
fn test_outline_is_not_recomputed_when_a_sourced_file_keeps_its_exports() {
    let mut db = TestDb::new();
    let files = setup_workspace(&mut db, &[
        ("w/main.R", "source(\"helpers.R\")\nf <- function() 1\n"),
        ("w/helpers.R", "y <- function() 1\n"),
    ]);
    let (main, helpers) = (files[0], files[1]);

    let before = main.outline(&db).clone();
    assert_eq!(db.executions_for("File::outline", main), 1);

    helpers
        .set_source_text_override(&mut db)
        .to(Some("y <- function() 2\n".to_string()));

    assert_eq!(main.outline(&db), &before);
    assert_eq!(db.executions_for("File::outline", main), 1);

    main.set_source_text_override(&mut db).to(Some(
        "source(\"helpers.R\")\nf <- function() 2\n".to_string(),
    ));
    assert_eq!(main.outline(&db), &before);
    assert_eq!(db.executions_for("File::outline", main), 2);
}
