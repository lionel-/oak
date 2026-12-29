use aether_syntax::AnyRExpression;
use aether_syntax::RArgumentNameClause;
use aether_syntax::RIdentifier;
use aether_syntax::RParameter;
use biome_rowan::AstNode;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::is_pipe_placeholder;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::CallContext;
use crate::effects::QuoteHole;

/// The symbols of an argument that `Substitute()` reads which name
/// a binding in the current frame, as `substitute()` replaces them when its
/// environment is the caller's frame. Those substituted symbols are live uses
/// of the frame binding. The rest of the expression stays quoted and
/// resolves wherever the result is later evaluated.
///
/// R walks the whole parse tree and replaces every symbol the frame binds,
/// `$`/`@` members and both sides of `::` included, but never the tags that
/// name an argument (`f(x = .)`) or a formal (`function(x) .`). So we collect
/// every frame-bound `RIdentifier` outside those two tag positions. The `_` of
/// a native pipe isn't a symbol: R's parser puts the input in its place.
pub(crate) fn substituted_symbols(expr: &AnyRExpression, ctx: &CallContext<'_>) -> Vec<QuoteHole> {
    let mut holes = Vec::new();
    for event in expr.syntax().preorder() {
        let WalkEvent::Enter(node) = event else {
            continue;
        };
        let Some(ident) = RIdentifier::cast(node) else {
            continue;
        };
        if is_protected_name(&ident) || !ctx.is_bound(&ident.name_text(), false) {
            continue;
        }
        let symbol = AnyRExpression::RIdentifier(ident);
        if !is_pipe_placeholder(&symbol) {
            holes.push(QuoteHole::Eager(symbol));
        }
    }
    holes
}

/// Whether `ident` is a tag naming an argument (`f(x = .)`) or a formal
/// parameter (`function(x) .`), the two positions R's `substitute` leaves
/// untouched. Each is the sole identifier child of its clause node, so the
/// parent kind identifies it.
fn is_protected_name(ident: &RIdentifier) -> bool {
    ident.syntax().parent().is_some_and(|parent| {
        RArgumentNameClause::can_cast(parent.kind()) || RParameter::can_cast(parent.kind())
    })
}
