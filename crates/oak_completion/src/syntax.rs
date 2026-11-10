//! Helpers over Air's tree for recognition.

use aether_syntax::AnyRSelector;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::TextSize;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::delimiters_contain;

/// Whether a newline lies between the end of `token` and `offset`. Only
/// trivia lies there, since `token` is the last token before `offset`.
pub(crate) fn newline_before(token: &RSyntaxToken, offset: TextSize) -> bool {
    let trailing = token.trailing_trivia().pieces();
    let leading = token
        .next_token()
        .into_iter()
        .flat_map(|next| next.leading_trivia().pieces());

    trailing
        .chain(leading)
        .any(|piece| piece.is_newline() && piece.text_range().start() < offset)
}

/// The name `selector` stands for, without backquotes or quotes, as `utils`
/// in `` `utils`::head `` or `"utils"::head`. `...`, `..1` and a bogus
/// selector keep their source text.
pub(crate) fn selector_name(selector: &AnyRSelector) -> String {
    match selector.identifier_text() {
        Some(name) => name,
        None => selector.syntax().text_trimmed().to_string(),
    }
}

/// The innermost ancestor of `token` whose delimiters contain `offset`, or
/// the root when none does.
pub(crate) fn innermost_container(token: &RSyntaxToken, offset: TextSize) -> Option<RSyntaxNode> {
    token
        .parent()?
        .ancestors()
        .find(|node| node.kind() == RSyntaxKind::R_ROOT || delimiters_contain(node, offset))
}
