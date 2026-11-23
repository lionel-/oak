//! The help topic under the cursor, for hover and signature help.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenAtOffset;
use oak_core::syntax_ext::is_name_token;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_db::Db;
use oak_db::File;

use crate::callee_description;

/// A function name and package candidates for finding its help page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpTopic {
    /// The function name without backquotes or quotes, `f` in `f(x)` or
    /// `pkg::f`.
    pub name: String,
    /// The package written in `pkg::f`. `None` for a bare name.
    pub written_package: Option<String>,
    /// The defining package found by [`callee_description()`], such as
    /// `dplyr` for `mutate()` after `library(dplyr)`. For a re-export, this
    /// can differ from `written_package`. `None` when the expression is not
    /// a call's callee or static analysis cannot describe it.
    pub resolved_package: Option<String>,
}

impl HelpTopic {
    /// Packages to search for the topic's help page, in order: the package
    /// written in `pkg::f`, then the statically resolved package unless it is
    /// the same.
    ///
    /// The written package comes first because it is what the code names. A
    /// package that re-exports a function documents it on a page that isn't
    /// the function's own, so the resolved defining package is the fallback.
    pub fn packages(&self) -> impl Iterator<Item = &str> {
        let written = self.written_package.as_deref();
        let resolved = self
            .resolved_package
            .as_deref()
            .filter(|resolved| Some(*resolved) != written);
        written.into_iter().chain(resolved)
    }
}

/// A help topic recognized under the cursor by [`hover_topic()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverTopic {
    pub topic: HelpTopic,
    /// The name's byte range, such as `f` in `pkg::f`. This can differ from
    /// the cursor's location, as in `f  (x)` with the cursor before `(`.
    pub range: TextRange,
}

/// Recognizes a namespace-qualified name or a call's callee at or beside
/// `offset`.
///
/// Returns `None` for bare identifiers outside calls, incomplete names such
/// as `utils::`, and offsets past the end of the file.
pub fn hover_topic(db: &dyn Db, file: File, offset: TextSize) -> Option<HoverTopic> {
    let root = file.syntax_tree(db);
    if offset > root.text_range_with_trivia().end() {
        return None;
    }

    let token = hovered_token(&root, offset)?;

    // Use the whole namespace expression so hovering either `pkg` or `f`
    // in `pkg::f` identifies the same topic.
    let mut node = token.parent()?;
    if let Some(parent) = node.parent() {
        if parent.kind() == RSyntaxKind::R_NAMESPACE_EXPRESSION {
            node = parent;
        }
    }
    let expression = AnyRExpression::cast(node)?;

    let is_function = is_call_function(&expression);
    if !is_function && !matches!(expression, AnyRExpression::RNamespaceExpression(_)) {
        return None;
    }

    let (mut topic, range) = expression_topic(&expression)?;
    if is_function {
        let callee_range = expression.syntax().text_trimmed_range();
        topic.resolved_package = resolved_package(db, file, callee_range);
    }

    Some(HoverTopic { topic, range })
}

/// The help topic named by a call's function expression, without its
/// resolved package, and the range of the name. `None` for expressions that
/// name no topic, such as `obj$f` or an incomplete `utils::`.
pub(crate) fn expression_topic(expression: &AnyRExpression) -> Option<(HelpTopic, TextRange)> {
    let (name, written_package, range) = match expression {
        AnyRExpression::RNamespaceExpression(namespace) => {
            let package = namespace.left().ok()?.identifier_text()?;
            let selector = namespace.right().ok()?;
            let name = selector.identifier_text()?;
            (name, Some(package), selector.syntax().text_trimmed_range())
        },
        AnyRExpression::RIdentifier(identifier) => (
            identifier.name_text(),
            None,
            identifier.syntax().text_trimmed_range(),
        ),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => (
            string.inner_string_text().ok()?.to_string(),
            None,
            string.syntax().text_trimmed_range(),
        ),
        // Keywords can also be callees, as in `next()`.
        _ => {
            let token = single_token(expression.syntax())?;
            if !is_name_token(&token) {
                return None;
            }
            (
                token.text_trimmed().to_string(),
                None,
                token.text_trimmed_range(),
            )
        },
    };

    let topic = HelpTopic {
        name,
        written_package,
        resolved_package: None,
    };
    Some((topic, range))
}

pub(crate) fn resolved_package(db: &dyn Db, file: File, callee: TextRange) -> Option<String> {
    let package = callee_description(db, file, callee).description?.package?;
    Some(package.name(db).clone())
}

/// At token boundaries, prefers the name on the left. Namespace operators
/// select the name on their right in the same namespace expression, matching
/// [`oak_db::Identifier::classify()`].
///
/// After a name, allows only spaces and tabs up to the cursor. The gap in
/// `f  (x)` still identifies `f` without carrying hover across a newline.
fn hovered_token(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    let left = last_token_before(root, offset);

    if let Some(left) = &left {
        if is_topic_token(left) && left.text_trimmed_range().end() >= offset {
            return Some(left.clone());
        }
        if matches!(left.kind(), RSyntaxKind::COLON2 | RSyntaxKind::COLON3) {
            // The next token can lie outside the operator's expression, as
            // `head` does in an incomplete `utils::` followed by a newline
            // and `head()`.
            let namespace = left.parent().and_then(RNamespaceExpression::cast)?;
            let selector = namespace.right().ok()?;
            return single_token(selector.syntax()).filter(is_topic_token);
        }
    }

    let right = match root.token_at_offset(offset) {
        TokenAtOffset::None => None,
        TokenAtOffset::Single(token) => Some(token),
        TokenAtOffset::Between(_, right) => Some(right),
    };
    if let Some(right) = right {
        if is_topic_token(&right) && right.text_trimmed_range().start() == offset {
            return Some(right);
        }
    }

    let left = left.filter(is_topic_token)?;
    only_spaces_until(&left, offset).then_some(left)
}

/// Whether only spaces and tabs separate `token`'s trimmed end from `offset`.
/// `false` when `offset` falls inside a character, so callers can pass any
/// offset without slicing at a non-boundary.
fn only_spaces_until(token: &RSyntaxToken, offset: TextSize) -> bool {
    // `token` is the last token starting before `offset`, so the gap lies in
    // its trailing trivia and the next token's leading trivia.
    let mut text = token.text().to_string();
    if let Some(next) = token.next_token() {
        text.push_str(next.text());
    }

    let base = token.text_range().start();
    let start = usize::from(token.text_trimmed_range().end() - base);
    let Some(end) = offset.checked_sub(base).map(usize::from) else {
        return false;
    };

    text.get(start..end)
        .is_some_and(|gap| gap.chars().all(|char| char == ' ' || char == '\t'))
}

// String literals can also be callees, as in `"f"(x)`.
fn is_topic_token(token: &RSyntaxToken) -> bool {
    is_name_token(token) ||
        matches!(
            token.kind(),
            RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_RAW_STRING_LITERAL
        )
}

fn is_call_function(expression: &AnyRExpression) -> bool {
    let Some(call) = expression.syntax().parent().and_then(RCall::cast) else {
        return false;
    };
    call.function()
        .is_ok_and(|function| function.syntax() == expression.syntax())
}

fn single_token(node: &RSyntaxNode) -> Option<RSyntaxToken> {
    let mut tokens = node.descendants_tokens(Direction::Next);
    let token = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    Some(token)
}
