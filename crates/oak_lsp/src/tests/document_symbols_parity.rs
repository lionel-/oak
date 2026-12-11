//! Compares native and legacy tree-sitter `DocumentSymbol` trees on the
//! legacy collector's test inputs and the dplyr corpus, with
//! `oak.symbols.includeAssignmentsInBlocks` off and on. The trees must match
//! after the following exclusions and normalizations.
//!
//! - Native `selection_range` covers the name rather than the full entry.
//!   `check_selection_ranges()` checks it separately, and the tree comparison
//!   ignores `selection_range`.
//! - Headings after code on the same line, roxygen headings and knitr chunk
//!   headers are not sections. The legacy collector runs on a copy of the
//!   source with those of them that are legacy headings blanked out
//!   (`blank_non_headings()`), which keeps every line and every position
//!   before a comment intact.
//! - Native bound names use backticks only when not syntactic.
//!   `display_name()` converts legacy names to the same form.
//! - `->`, `->>`, `<<-` and effect-based bindings such as `assign()` are
//!   listed. `Outline::extensions()` finds the sites where they can occur
//!   from the syntax tree alone, without reading `File::outline()`:
//!   - Calls whose callee names `assign` or `delayedAssign`, written as an
//!     identifier or a string, in parentheses or namespace-qualified. These
//!     are the functions with an assign handler in `oak_semantic`'s effect
//!     registry.
//!   - Binary expressions whose operator is `%<>%` (magrittr), `%<~%`
//!     (rlang) or `:=` (S7), the registry's binding operators.
//!
//!   Whether such a site binds depends on the semantic index: an explicit
//!   environment, a name that doesn't resolve to a string or a package that
//!   isn't attached all prevent the binding. So a site without a native
//!   binding entry is accepted. A native binding entry at any other call or
//!   binary expression is reported as a mismatch. These lists mirror the
//!   registry by hand, so a new registry entry is reported this way until
//!   it's added here.
//!
//!   The comparison follows what the legacy collector does at each site:
//!   - It doesn't descend into binary expressions other than `<-` and `=`,
//!     so it lists nothing inside `->`, `->>`, `<<-` or a binding operator
//!     such as `x %<>% f()`. The native side drops every symbol inside them.
//!   - It walks an effect-based binding call such as `assign("f", ...)` as an
//!     ordinary call. The native side drops the binding entry and keeps its
//!     children in its place. When the call binds and its value argument is
//!     a function literal passed by name (`value = function() ...`), the
//!     legacy collector lists it as a method, and the legacy side likewise
//!     drops that method and keeps its children.
//!
//!   The selection range of an effect-based binding is checked against its
//!   name argument, matched by `oak_semantic`'s `match_arguments()` against
//!   formals listed here, or its left
//!   operand, since the name may be resolved (`nm <- "x"; assign(nm, 1)`
//!   binds `x`).
//! - A native method's range starts at its name, while a legacy method's
//!   range starts at its function. The tree comparison checks only the end.
//!   `check_selection_ranges()` checks the native start against the name.
//! - A native section still open at the end of its list extends to the end
//!   of the list's last element, which can share the list's last line with
//!   the closing token (`x <- 1 }`, or a file without a final newline). The
//!   legacy section ends at the end of the line before. `Outline::extensions()`
//!   records each list's legacy end and extended end from the syntax tree,
//!   and the legacy section is extended to match.
//!
//! The inputs leave out these parser and collector differences:
//!
//! - A `test_that()` call whose first argument has a string tag
//!   (`test_that("desc" = "a test", ...)`). The native outline lists nothing
//!   there, while the legacy collector takes the tag as the description.
//! - A comment before a `test_that()` description, as in `test_that(` +
//!   newline + `# why` + newline + `"desc", 1)`. Tree-sitter makes the
//!   comment a node of the argument list, so the legacy collector lists
//!   nothing. In Rowan the comment is trivia, so the native outline lists
//!   the test.
//! - Mixed assignment precedence such as `a = b <- function(x) x`. R and
//!   Rowan parse the outer assignment as `=`, so the native outline lists
//!   variable `a` with function `b` as its child. Tree-sitter groups the
//!   operators differently, and the legacy collector lists one variable
//!   named `a = b`.

use std::fs::read_to_string;

use aether_lsp_utils::proto::from_proto;
use aether_lsp_utils::proto::to_proto;
use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRSelector;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RBracedStatements;
use aether_syntax::RCall;
use aether_syntax::RCallArguments;
use aether_syntax::RParameters;
use aether_syntax::RRoot;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use biome_line_index::LineIndex;
use biome_rowan::AstNode;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use legacy_ide::indexer::RE_COMMENT_SECTION;
use legacy_ide::symbols::document_symbols as legacy_document_symbols;
use oak_core::identifier::sym_quote_invalid;
use oak_core::syntax_ext::RIdentifierExt;
use oak_db::File;
use oak_db::OutlineSymbolKind;
use oak_semantic::signature::match_arguments;
use oak_semantic::signature::Formal;
use oak_semantic::signature::Signature;
use tower_lsp_server::ls_types::DocumentSymbol;
use tower_lsp_server::ls_types::DocumentSymbolParams;
use tower_lsp_server::ls_types::DocumentSymbolResponse;
use tower_lsp_server::ls_types::Position;
use tower_lsp_server::ls_types::Range;
use tower_lsp_server::ls_types::SymbolKind;
use tower_lsp_server::ls_types::TextDocumentIdentifier;
use tower_lsp_server::ls_types::Uri;
use walkdir::WalkDir;

use crate::document_symbols::document_symbols;
use crate::state::WorldState;
use crate::tests::fixtures;
use crate::tests::utils::make_state;
use crate::tests::utils::test_path;
use crate::traits::url::UriExt;

/// The inputs of the legacy collector's document-symbol tests in
/// `legacy_ide::symbols::tests`, by test name.
const LEGACY_INPUTS: &[(&str, &str)] = &[
    (
        "if_statement",
        "
            if (TRUE) {
              # section in if ----
              x <- 1
            } else {
              # section in else ----
              y <- 2
            }
            ",
    ),
    (
        "for_statement",
        "
            for (i in 1:10) {
              # section in for ----
              x <- i
            }
            ",
    ),
    (
        "while_statement",
        "
            while (i < 10) {
              # section in while ----
              x <- i
            }
            ",
    ),
    (
        "repeat_statement",
        "
            repeat {
              # section in repeat ----
              x <- i
              if (TRUE) {
                y <- i
              }
            }
            ",
    ),
    (
        "nested_control_flow",
        "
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
            ",
    ),
    ("comment_sections_1", "# foo"),
    ("comment_sections_2", "# foo ---"),
    ("comment_sections_3", "########"),
    ("comment_sections_4", "# foo ----"),
    ("assignment", "foo <- 1"),
    ("assignment_function", "foo <- function() {}"),
    (
        "assignment_function_nested",
        "foo <- function() { bar <- function() 1 }",
    ),
    (
        "assignment_function_nested_section",
        "
## title0 ----
foo <- function() {
  # title1 ----
  ### title2 ----
  ## title3 ----
  # title4 ----
}
# title5 ----",
    ),
    (
        "section_ranges_extend",
        "# Section 1 ----
x <- 1
y <- 2
# Section 2 ----
z <- 3",
    ),
    (
        "section_ranges_in_function",
        "foo <- function() {
  # Section A ----
  x <- 1
  y <- 2
  # Section B ----
  z <- 3
}",
    ),
    (
        "call_test_that",
        "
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
",
    ),
    (
        "call_methods",
        "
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
",
    ),
    (
        "call_arguments",
        "
# section ----
local({
    a <- function() {
        1
    }
})
",
    ),
    (
        "rhs_braced_list",
        "
foo <- {
    bar <- function() {}
}
",
    ),
    (
        "rhs_methods",
        "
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
",
    ),
    (
        "nested_assignments",
        "
local({
  inner1 <- 1            # Not a symbol
})
a <- function() {
  inner2 <- 2            # Not a symbol
  inner3 <- function() 3 # Symbol
}
outer <- 4
",
    ),
    ("nested_assignments_call", "call({ foo <- 1 })"),
    (
        "nested_assignments_enabled",
        "
local({
  inner1 <- 1
})
a <- function() {
  inner2 <- 2
  inner3 <- function() 3
}
outer <- 4
",
    ),
    (
        "section_in_blocks",
        "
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
",
    ),
    (
        "section_in_calls",
        "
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
",
    ),
    (
        "function_definition",
        "
function(
  X,
  # Section in parameters ----
  y
) {
  # Section in body ----
  x <- 1
}
",
    ),
];

/// Inputs beyond the legacy tests, mostly bindings that the native outline
/// lists and the legacy collector doesn't, to exercise the checks and
/// normalizations in the module docs.
const EXTENSION_INPUTS: &[(&str, &str)] = &[
    ("test_that_raw_string", "test_that(r\"(my test)\", 1)\n"),
    (
        "assign_callee_spellings",
        "
\"assign\"(\"a\", 1)
(assign)(\"b\", function() 2)
base::assign(\"c\", 3)
delayedAssign(\"d\", 4)
",
    ),
    (
        "assign_matched_arguments",
        "assign(value = function() { h <- function() 1 }, x = \"f\")\n",
    ),
    (
        "assign_not_binding",
        "assign(\"x\", envir = e, value = function() 1)\nassign(nm, 2)\n",
    ),
    (
        "binding_operators_detached",
        "x %<>% f()\ny := 1\nz %<~% g()\n",
    ),
    (
        "assign_heading_in_arguments",
        "
assign(
  # Which definition ----
  \"f\", function() { g <- function() 2 })
",
    ),
    (
        "assign_other_arguments",
        "assign(\"f\", 42, inherits = {g <- function() 2; FALSE})\n",
    ),
    (
        "assign_named_value",
        "assign(\"f\", value = function() {\n  h <- function() 1\n})\n",
    ),
    ("assign_resolved_name", "nm <- \"actual\"; assign(nm, 1)\n"),
    (
        "right_and_super_assignments",
        "
(function() { g <- function() 1 }) -> f
h <<- function() {
  # Inside ----
  2
}
list(a = function() 3) ->> x
",
    ),
    ("comment_in_complex_target", "x[ # pick a row\n  1] <- 42\n"),
    ("heading_after_bom", "\u{feff}# Title ----\nx <- 1\n"),
];

#[test]
fn test_document_symbols_match_legacy_on_legacy_inputs() {
    let mismatches: Vec<String> = LEGACY_INPUTS
        .iter()
        .flat_map(|(name, source)| mismatches(name, source))
        .collect();
    assert_eq!(mismatches, Vec::<String>::new());
}

#[test]
fn test_document_symbols_match_legacy_on_extension_inputs() {
    let mismatches: Vec<String> = EXTENSION_INPUTS
        .iter()
        .flat_map(|(name, source)| mismatches(name, source))
        .collect();
    assert_eq!(mismatches, Vec::<String>::new());
}

/// The bound name is resolved, while the selection stays on the name
/// argument.
#[test]
fn test_document_symbols_assign_resolved_name() {
    let native = Outline::native("nm <- \"actual\"; assign(nm, 1)\n", false);
    let symbols: Vec<(&str, Range)> = native
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.selection_range))
        .collect();
    let range = |start: u32, end: u32| Range {
        start: Position::new(0, start),
        end: Position::new(0, end),
    };
    assert_eq!(symbols, vec![
        ("nm", range(0, 2)),
        ("actual", range(23, 25))
    ]);
}

#[test]
fn test_document_symbols_match_legacy_on_dplyr() {
    let Some(dplyr) = fixtures::dplyr_for_test() else {
        return;
    };

    let mut paths: Vec<_> = WalkDir::new(&dplyr)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.into_path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "R"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());

    let mismatches: Vec<String> = paths
        .iter()
        .flat_map(|path| {
            let Ok(source) = read_to_string(path) else {
                panic!("Can't read {}", path.display());
            };
            let name = path
                .strip_prefix(&dplyr)
                .unwrap_or(path)
                .display()
                .to_string();
            mismatches(&name, &source)
        })
        .collect();
    assert_eq!(mismatches, Vec::<String>::new());
}

/// One line per setting under which the outlines of `source` differ, naming
/// the first differing symbol, and one line per native binding entry outside
/// the effect-based binding sites.
fn mismatches(name: &str, source: &str) -> Vec<String> {
    let mut out = Vec::new();

    for include_assignments_in_blocks in [false, true] {
        let native = Outline::native(source, include_assignments_in_blocks);
        let extensions = native.extensions();
        // `File::outline()` doesn't depend on the setting, so report its
        // entries once.
        if !include_assignments_in_blocks {
            out.extend(
                extensions
                    .unexpected
                    .iter()
                    .map(|binding| format!("{name}: {binding}")),
            );
        }
        native.check_selection_ranges(&extensions);
        let native_symbols = normalize(native.symbols.clone(), &extensions, Side::Native);

        let legacy = legacy_symbols(&native.blank_non_headings(), include_assignments_in_blocks);
        let legacy_symbols = normalize(legacy, &extensions, Side::Legacy);

        if let Some(difference) = first_difference(&legacy_symbols, &native_symbols, "") {
            out.push(format!(
                "{name} (includeAssignmentsInBlocks = {include_assignments_in_blocks}): {difference}"
            ));
        }
    }

    out
}

struct Outline {
    state: WorldState,
    uri: Uri,
    symbols: Vec<DocumentSymbol>,
}

impl Outline {
    fn native(source: &str, include_assignments_in_blocks: bool) -> Self {
        let (mut state, uri) = make_state(test_path("native.R").as_str(), source);
        state.config.symbols.include_assignments_in_blocks = include_assignments_in_blocks;

        let params = DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let symbols = match document_symbols(&params, &state, true) {
            Ok(DocumentSymbolResponse::Nested(symbols)) => symbols,
            other => panic!("Expected nested document symbols, got {other:?}"),
        };

        Self {
            state,
            uri,
            symbols,
        }
    }

    fn file(&self) -> File {
        let Ok(path) = self.uri.to_document_path() else {
            panic!("Invalid test URI {:?}", self.uri);
        };
        match self.state.open_file(&path) {
            Ok(open) => open.file(),
            Err(err) => panic!("{err:?}"),
        }
    }

    fn line_index(&self) -> &LineIndex {
        self.file().line_index(self.state.db())
    }

    fn text(&self) -> &str {
        self.file().source_text(self.state.db()).as_str()
    }

    fn to_range(&self, range: TextRange) -> Range {
        let encoding = self.state.config.position_encoding;
        match to_proto::range(range, self.line_index(), encoding) {
            Ok(range) => range,
            Err(err) => panic!("{err:?}"),
        }
    }

    fn to_text_range(&self, range: Range) -> TextRange {
        let encoding = self.state.config.position_encoding;
        let offset = |position| match from_proto::offset_from_position(
            position,
            self.text(),
            self.line_index(),
            encoding,
        ) {
            Ok(offset) => offset,
            Err(err) => panic!("{err:?}"),
        };
        TextRange::new(offset(range.start), offset(range.end))
    }

    /// Checks that each selection range lies within the symbol's range and
    /// covers its name. For sections, this is the heading comment, for
    /// tests, the description string, and for effect-based bindings, the name
    /// argument or operand. A method's range must start at its name. Also
    /// checks that each child's range lies within its parent's, since clients
    /// find the symbol under the cursor by range.
    fn check_selection_ranges(&self, extensions: &Extensions) {
        fn check(outline: &Outline, extensions: &Extensions, symbols: &[DocumentSymbol]) {
            for symbol in symbols {
                assert!(contains(symbol.range, symbol.selection_range));
                let text = &outline.text()[outline.to_text_range(symbol.selection_range)];
                let effect_name = extensions
                    .effect_names
                    .iter()
                    .find(|(range, _)| *range == symbol.range)
                    .map(|(_, name)| *name);

                match symbol.kind {
                    SymbolKind::FUNCTION | SymbolKind::VARIABLE if effect_name.is_some() => {
                        assert_eq!(Some(symbol.selection_range), effect_name.flatten());
                    },
                    SymbolKind::STRING => {
                        assert!(text.starts_with('#'));
                        assert!(text.contains(&symbol.name));
                    },
                    SymbolKind::FUNCTION if symbol.detail.is_none() => {
                        assert_eq!(spelled_name(text), Some(symbol.name.clone()));
                    },
                    _ => assert_eq!(display_name(text), symbol.name),
                }
                if symbol.kind == SymbolKind::METHOD {
                    assert_eq!(symbol.range.start, symbol.selection_range.start);
                }

                let children = symbol.children.as_deref().unwrap_or_default();
                for child in children {
                    assert!(contains(symbol.range, child.range));
                }
                check(outline, extensions, children);
            }
        }
        check(self, extensions, &self.symbols);
    }

    /// Blanks comments that are headings by the legacy rule
    /// (`RE_COMMENT_SECTION` with a nonempty title) but that the native
    /// outline excludes from headings. These are headings after code on the
    /// same line, roxygen comments (`#'`) and knitr chunk headers
    /// (`## ----name----`). Other comments are kept, since the legacy
    /// collector may use them as text, as in the target name of
    /// `x[ # pick a row` + newline + `1] <- 42`. A byte order mark before a
    /// first-line comment is not code. Each character becomes one space to
    /// preserve the line length in characters, which the legacy collector
    /// uses to place section ends.
    fn blank_non_headings(&self) -> String {
        let text = self.text();

        let comments: Vec<TextRange> = self
            .file()
            .syntax_tree(self.state.db())
            .descendants_tokens(Direction::Next)
            .flat_map(|token| {
                let leading = token.leading_trivia().pieces();
                let trailing = token.trailing_trivia().pieces();
                leading.chain(trailing).collect::<Vec<_>>()
            })
            .filter(|piece| piece.is_comments())
            .map(|comment| comment.text_range())
            .collect();

        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        for comment in comments {
            let start = usize::from(comment.start());
            let content = &text[comment];
            if !is_legacy_heading(content) {
                continue;
            }

            let line_start = text[..start].rfind('\n').map_or(0, |newline| newline + 1);
            let before = &text[line_start..start];
            let before = match line_start {
                0 => before.strip_prefix('\u{feff}').unwrap_or(before),
                _ => before,
            };

            let after_code = !before.trim().is_empty();
            let roxygen = content.starts_with("#'");
            let knitr = content
                .trim_start_matches('#')
                .trim_start()
                .starts_with("----");
            if !(after_code || roxygen || knitr) {
                continue;
            }

            out.push_str(&text[copied..start]);
            out.push_str(&" ".repeat(content.chars().count()));
            copied = usize::from(comment.end());
        }
        out.push_str(&text[copied..]);

        out
    }

    /// Finds the sites where the native outline lists bindings that the
    /// legacy collector doesn't, from syntax alone (see the module docs).
    /// `File::outline()` is read only to tell whether a site binds, which
    /// decides whether the legacy collector's method for its value is
    /// dropped, and to report native binding entries outside these sites.
    fn extensions(&self) -> Extensions {
        let db = self.state.db();
        let file = self.file();
        let binding_ranges: Vec<TextRange> = file
            .outline(db)
            .iter()
            .filter(|symbol| {
                matches!(
                    symbol.kind,
                    OutlineSymbolKind::Function | OutlineSymbolKind::Variable { .. }
                )
            })
            .map(|symbol| symbol.range)
            .collect();

        let mut extensions = Extensions::default();
        // Calls and binary expressions other than assignments that are not
        // effect-based binding sites.
        let mut non_sites: Vec<TextRange> = Vec::new();

        for node in file.syntax_tree(db).descendants() {
            let range = node.text_trimmed_range();

            if let Some(tail) = self.list_tail(&node) {
                extensions.list_tails.push(tail);
                continue;
            }

            if let Some(binary) = RBinaryExpression::cast_ref(&node) {
                let Ok(operator) = binary.operator() else {
                    continue;
                };
                match operator.kind() {
                    RSyntaxKind::ASSIGN | RSyntaxKind::EQUAL => {},
                    RSyntaxKind::ASSIGN_RIGHT |
                    RSyntaxKind::SUPER_ASSIGN |
                    RSyntaxKind::SUPER_ASSIGN_RIGHT => {
                        extensions.silent.push(self.to_range(range));
                    },
                    _ if BINDING_OPERATORS.contains(&operator.text_trimmed()) => {
                        extensions.silent.push(self.to_range(range));
                        let name = binary
                            .left()
                            .ok()
                            .map(|left| self.to_range(left.syntax().text_trimmed_range()));
                        extensions.effect_names.push((self.to_range(range), name));
                    },
                    _ => non_sites.push(range),
                }
                continue;
            }

            let Some(call) = RCall::cast_ref(&node) else {
                continue;
            };
            let Some(signature) = assign_signature(&call) else {
                non_sites.push(range);
                continue;
            };
            // `None` when named arguments match the same formal twice. R
            // rejects the call and `oak_semantic` records no binding, so the
            // expected name is never read.
            let bound =
                Some(match_arguments(signature, &call)).filter(|bound| !bound.is_rejected());
            let (name_formal, value_formal) =
                (signature.formals()[0].name(), signature.formals()[1].name());

            extensions.calls.push(self.to_range(range));
            let name = bound
                .as_ref()
                .and_then(|bound| bound.get(name_formal))
                .map(|name| self.to_range(name.syntax().text_trimmed_range()));
            extensions.effect_names.push((self.to_range(range), name));

            if !binding_ranges.contains(&range) {
                continue;
            }
            let Some(bound) = bound else {
                continue;
            };
            let Some(value) = bound
                .arguments()
                .find(|argument| argument.formal == Some(value_formal))
            else {
                continue;
            };
            let (true, Some(AnyRExpression::RFunctionDefinition(function))) =
                (value.is_named, value.value)
            else {
                continue;
            };
            extensions
                .value_methods
                .push(self.to_range(function.syntax().text_trimmed_range()));
        }

        for symbol in file.outline(db) {
            if binding_ranges.contains(&symbol.range) && non_sites.contains(&symbol.range) {
                extensions.unexpected.push(format!(
                    "native binding {:?} at {:?} is not an effect-based binding site",
                    symbol.name,
                    self.to_range(symbol.range)
                ));
            }
        }

        extensions
    }

    /// The end of a section still open at the end of the list `node` holds,
    /// in the legacy collector and in the native outline. `None` when `node`
    /// doesn't hold a list that can hold sections.
    fn list_tail(&self, node: &RSyntaxNode) -> Option<ListTail> {
        let (list, container) = if let Some(root) = RRoot::cast_ref(node) {
            (
                root.statements().into_syntax(),
                node.text_range_with_trivia(),
            )
        } else if let Some(braced) = RBracedStatements::cast_ref(node) {
            (braced.statements().into_syntax(), node.text_trimmed_range())
        } else if let Some(arguments) = RCallArguments::cast_ref(node) {
            (arguments.items().into_syntax(), node.text_trimmed_range())
        } else {
            let parameters = RParameters::cast_ref(node)?;
            (parameters.items().into_syntax(), node.text_trimmed_range())
        };
        let end = container.end();

        let legacy_end = end_of_previous_line(self.text(), end);
        let native_end = legacy_end.max(list.text_trimmed_range().end());
        Some(ListTail {
            container: self.to_range(container),
            legacy_end: self.to_range(TextRange::empty(legacy_end)).start,
            native_end: self.to_range(TextRange::empty(native_end)).start,
        })
    }
}

/// The end of the line before the one holding `offset`, before any `\r`, or
/// 0 on the first line.
fn end_of_previous_line(text: &str, offset: TextSize) -> TextSize {
    let before = &text[..usize::from(offset)];
    let Some(newline) = before.rfind('\n') else {
        return TextSize::from(0);
    };
    let line = &before[..newline];
    TextSize::of(line.strip_suffix('\r').unwrap_or(line))
}

/// Whether the legacy collector takes `comment` as a section heading, as
/// `parse_comment_as_section()` in `legacy_ide::symbols` does.
fn is_legacy_heading(comment: &str) -> bool {
    RE_COMMENT_SECTION
        .captures(comment)
        .and_then(|captures| captures.get(2))
        .is_some_and(|title| !title.as_str().trim().is_empty())
}

/// Sites where the native outline lists bindings that the legacy collector
/// doesn't, from [`Outline::extensions()`].
#[derive(Default)]
struct Extensions {
    /// `->`, `->>` and `<<-` expressions and binding operators such as
    /// `x %<>% f()`, inside which the legacy collector lists nothing.
    silent: Vec<Range>,
    /// Effect-based binding call sites such as `assign("x", 1)`, which the
    /// legacy collector walks as ordinary calls.
    calls: Vec<Range>,
    /// The function value of an effect-based binding call that binds, passed
    /// as a named argument, which the legacy collector lists as a method.
    value_methods: Vec<Range>,
    /// The name argument or left operand of each effect-based binding site,
    /// by the site's range. `None` when a call has no name argument.
    effect_names: Vec<(Range, Option<Range>)>,
    /// Native binding entries at calls or binary expressions that are not
    /// effect-based binding sites.
    unexpected: Vec<String>,
    /// Every list that can hold sections, with where a section still open at
    /// its end ends on each side.
    list_tails: Vec<ListTail>,
}

struct ListTail {
    /// The list with its delimiters, which contains its headings.
    container: Range,
    legacy_end: Position,
    native_end: Position,
}

impl Extensions {
    /// The native end of a legacy section still open at the end of its list.
    /// The section belongs to the innermost list containing its heading.
    fn section_end(&self, section: Range) -> Position {
        let heading = Range::new(section.start, section.start);
        let tail = self
            .list_tails
            .iter()
            .filter(|tail| contains(tail.container, heading))
            .reduce(|inner, tail| {
                if contains(inner.container, tail.container) {
                    tail
                } else {
                    inner
                }
            });
        match tail {
            Some(tail) if tail.legacy_end == section.end => tail.native_end,
            _ => section.end,
        }
    }
}

/// The binding operators of `oak_semantic`'s effect registry: `%<>%` from
/// magrittr, `%<~%` from rlang and `:=` from S7.
const BINDING_OPERATORS: &[&str] = &["%<>%", "%<~%", ":="];

/// The formals of `assign()`, from base R.
static ASSIGN_FORMALS: [Formal; 6] = [
    Formal::name_only("x"),
    Formal::name_only("value"),
    Formal::name_only("pos"),
    Formal::name_only("envir"),
    Formal::name_only("inherits"),
    Formal::name_only("immediate"),
];
static ASSIGN_SIGNATURE: Signature = Signature::prefix(&ASSIGN_FORMALS);

/// The formals of `delayedAssign()`, from base R.
static DELAYED_ASSIGN_FORMALS: [Formal; 4] = [
    Formal::name_only("x"),
    Formal::name_only("value"),
    Formal::name_only("eval.env"),
    Formal::name_only("assign.env"),
];
static DELAYED_ASSIGN_SIGNATURE: Signature = Signature::prefix(&DELAYED_ASSIGN_FORMALS);

/// The signature of the function `call` calls, if it is an assign function of
/// `oak_semantic`'s effect registry. Each starts with the name and value
/// formals.
fn assign_signature(call: &RCall) -> Option<&'static Signature> {
    let callee = call.function().ok()?;
    match callee_name(callee)?.as_str() {
        "assign" => Some(&ASSIGN_SIGNATURE),
        "delayedAssign" => Some(&DELAYED_ASSIGN_SIGNATURE),
        _ => None,
    }
}

/// The function name a callee spells as an identifier or string, possibly in
/// parentheses or after `pkg::`, since R calls the same function for each.
fn callee_name(mut callee: AnyRExpression) -> Option<String> {
    while let AnyRExpression::RParenthesizedExpression(parenthesized) = &callee {
        callee = parenthesized.body().ok()?;
    }
    match callee {
        AnyRExpression::RIdentifier(identifier) => Some(identifier.name_text()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
            Some(string.inner_string_text().ok()?.to_string())
        },
        AnyRExpression::RNamespaceExpression(namespace) => match namespace.right().ok()? {
            AnyRSelector::RIdentifier(identifier) => Some(identifier.name_text()),
            AnyRSelector::RStringValue(string) => {
                Some(string.inner_string_text().ok()?.to_string())
            },
            _ => None,
        },
        _ => None,
    }
}

fn legacy_symbols(source: &str, include_assignments_in_blocks: bool) -> Vec<DocumentSymbol> {
    let (state, uri) = make_state(test_path("legacy.R").as_str(), source);
    let Ok(path) = uri.to_document_path() else {
        panic!("Invalid test URI {uri:?}");
    };
    let file = match state.open_file(&path) {
        Ok(open) => open.file(),
        Err(err) => panic!("{err:?}"),
    };
    match legacy_document_symbols(
        state.db(),
        file,
        state.config.position_encoding,
        include_assignments_in_blocks,
    ) {
        Ok(symbols) => symbols,
        Err(err) => panic!("{err:?}"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Native,
    Legacy,
}

/// Applies the exclusions and normalizations listed in the module docs.
fn normalize(
    symbols: Vec<DocumentSymbol>,
    extensions: &Extensions,
    side: Side,
) -> Vec<DocumentSymbol> {
    let mut out = Vec::new();

    for mut symbol in symbols {
        let binding = matches!(symbol.kind, SymbolKind::VARIABLE | SymbolKind::METHOD) ||
            (symbol.kind == SymbolKind::FUNCTION && symbol.detail.is_some());

        let spliced = match side {
            Side::Native => {
                if extensions
                    .silent
                    .iter()
                    .any(|silent| contains(*silent, symbol.range))
                {
                    continue;
                }
                binding && extensions.calls.contains(&symbol.range)
            },
            Side::Legacy => {
                symbol.kind == SymbolKind::METHOD &&
                    extensions.value_methods.contains(&symbol.range)
            },
        };
        if spliced {
            let children = symbol.children.unwrap_or_default();
            out.extend(normalize(children, extensions, side));
            continue;
        }

        if side == Side::Legacy && binding {
            symbol.name = display_name(&symbol.name);
        }
        if side == Side::Legacy && symbol.kind == SymbolKind::STRING {
            symbol.range.end = extensions.section_end(symbol.range);
        }
        if symbol.kind == SymbolKind::METHOD {
            symbol.range.start = Position::default();
        }
        symbol.selection_range = symbol.range;
        symbol.children = symbol
            .children
            .map(|children| normalize(children, extensions, side));
        out.push(symbol);
    }

    out
}

/// A bound name as R prints it. `"foo"` and `` `foo` `` show `foo`, and
/// `"my fun"` shows `` `my fun` ``. Other text, such as `x$y`, is unchanged.
fn display_name(text: &str) -> String {
    match spelled_name(text) {
        Some(name) => sym_quote_invalid(&name),
        None => text.to_string(),
    }
}

/// The name that `text` spells when it parses as a single identifier or
/// string literal, without backticks, quotes or raw string delimiters.
fn spelled_name(text: &str) -> Option<String> {
    let parsed = parse(text, RParserOptions::default());
    let expression = parsed
        .tree()
        .syntax()
        .descendants()
        .find_map(AnyRExpression::cast)?;
    if expression.syntax().text_trimmed_range() != TextRange::up_to(TextSize::of(text)) {
        return None;
    }
    match expression {
        AnyRExpression::RIdentifier(identifier) => Some(identifier.name_text()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
            Some(string.inner_string_text().ok()?.to_string())
        },
        _ => None,
    }
}

fn contains(outer: Range, inner: Range) -> bool {
    let key = |position: Position| (position.line, position.character);
    key(outer.start) <= key(inner.start) && key(inner.end) <= key(outer.end)
}

fn first_difference(
    legacy: &[DocumentSymbol],
    native: &[DocumentSymbol],
    path: &str,
) -> Option<String> {
    for (index, (legacy, native)) in legacy.iter().zip(native).enumerate() {
        let path = format!("{path}/{index}:{}", legacy.name);
        let mut legacy_head = legacy.clone();
        let mut native_head = native.clone();
        legacy_head.children = None;
        native_head.children = None;
        if legacy_head != native_head {
            return Some(format!(
                "at {path}: legacy {legacy_head:?}, native {native_head:?}"
            ));
        }

        let legacy_children = legacy.children.as_deref().unwrap_or_default();
        let native_children = native.children.as_deref().unwrap_or_default();
        if let Some(difference) = first_difference(legacy_children, native_children, &path) {
            return Some(difference);
        }
    }

    if legacy.len() != native.len() {
        let names = |symbols: &[DocumentSymbol]| -> Vec<String> {
            symbols.iter().map(|symbol| symbol.name.clone()).collect()
        };
        return Some(format!(
            "under {path:?}: legacy lists {:?}, native lists {:?}",
            names(legacy),
            names(native)
        ));
    }

    None
}
