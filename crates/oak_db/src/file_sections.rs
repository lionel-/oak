use std::sync::LazyLock;

use aether_syntax::RLanguage;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::NodeOrToken;
use biome_rowan::SyntaxTriviaPiece;
use biome_rowan::TextRange;
use regex::Regex;

use crate::File;
use crate::SourceDb;

/// A comment heading such as `# Section ----` from
/// [`File::top_level_sections()`].
///
/// Contains no syntax nodes, so it remains usable after the file's parse tree
/// is evicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentSection {
    /// The text between the leading `#`s and trailing rule, with surrounding
    /// whitespace removed.
    pub title: String,
    /// The range of the whole comment.
    pub range: TextRange,
}

#[salsa::tracked]
impl File {
    /// Comment headings such as `# Section ----` at the top level of this
    /// file, in source order.
    ///
    /// A comment is top-level when it is in the leading trivia of a root
    /// statement's first token or the end-of-file token, which means on its
    /// own line between top-level expressions. This excludes any comment
    /// nested in a top-level expression, such as in a function body, call
    /// arguments or a multi-line pipe chain, as well as trailing comments
    /// after code on the same line.
    ///
    /// A byte order mark is a token of its own, and a comment on the first
    /// line after it is the mark's trailing trivia rather than the leading
    /// trivia of the next token, so that trivia is scanned too.
    ///
    /// Depends only on `File::parse()`, with no dependency on semantic queries.
    #[salsa::tracked(returns(ref))]
    pub fn top_level_sections(self, db: &dyn SourceDb) -> Vec<CommentSection> {
        let root = self.parse(db).tree();

        let after_bom = root
            .bom_token()
            .into_iter()
            .flat_map(|bom| trivia_headings(bom.trailing_trivia().pieces()));

        let in_statements = list_entries(root.statements().syntax())
            .map(|(token, _element)| token)
            .chain(root.eof_token().ok())
            .flat_map(|token| trivia_headings(token.leading_trivia().pieces()));

        after_bom
            .chain(in_statements)
            .map(|heading| CommentSection {
                title: heading.title,
                range: heading.range,
            })
            .collect()
    }
}

/// A section heading comment found by [`trivia_headings()`].
#[derive(Debug)]
pub(crate) struct SectionHeading {
    /// The number of leading `#`s.
    pub(crate) level: usize,
    pub(crate) title: String,
    /// The range of the whole comment.
    pub(crate) range: TextRange,
}

/// Yields elements and separators of a syntactic list in source order.
/// Elements yield their first token and node. Separators such as `,` yield
/// the token and no node. Elements without tokens, such as the hole in
/// `f(, x)`, are skipped.
///
/// To find headings between elements, scan these tokens' leading trivia and
/// the closing token's leading trivia (`}`, `)` or end-of-file). Comments
/// on other tokens belong inside an element. Trailing trivia contains
/// comments after code on the same line, which are not headings.
pub(crate) fn list_entries(
    list: &RSyntaxNode,
) -> impl Iterator<Item = (RSyntaxToken, Option<RSyntaxNode>)> {
    list.children_with_tokens().filter_map(|child| match child {
        NodeOrToken::Node(node) => Some((node.first_token()?, Some(node))),
        NodeOrToken::Token(token) => Some((token, None)),
    })
}

/// The section headings among the comments of `trivia`, in source order.
pub(crate) fn trivia_headings(
    trivia: impl IntoIterator<Item = SyntaxTriviaPiece<RLanguage>>,
) -> Vec<SectionHeading> {
    trivia
        .into_iter()
        .filter(|piece| piece.is_comments())
        .filter_map(|comment| {
            let (level, title) = section_title(comment.text())?;
            Some(SectionHeading {
                level,
                title: title.to_string(),
                range: comment.text_range(),
            })
        })
        .collect()
}

static SECTION_HEADING: LazyLock<Regex> =
    LazyLock::new(|| match Regex::new(r"^\s*(#+)\s*(.*?)\s*[#=-]{4,}\s*$") {
        Ok(regex) => regex,
        Err(err) => panic!("Invalid section heading regex: {err}"),
    });

/// The level and title of `comment` if it is a section heading such as
/// `# Section ----`, `## Section ====` or `### Section ####`. The level is the
/// number of leading `#`s.
///
/// Headings with an empty title, such as a line of `#`s, are not sections.
/// Neither are titles starting with `----`, which knitr writes for chunk
/// headers when spinning a document (`## ----chunk-name----`).
///
/// Roxygen comments (`#'`) are not sections either. Their documentation can
/// contain lines such as `#' # Example ----`, which the regex would otherwise
/// accept because `#+` stops before the `'` and the title absorbs it.
pub(crate) fn section_title(comment: &str) -> Option<(usize, &str)> {
    if comment.trim_start().starts_with("#'") {
        return None;
    }

    let captures = SECTION_HEADING.captures(comment)?;
    let level = captures.get(1)?.as_str().len();
    let title = captures.get(2)?.as_str().trim();

    if title.is_empty() || title.starts_with("----") {
        return None;
    }
    Some((level, title))
}
