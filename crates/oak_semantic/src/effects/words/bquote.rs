use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::QuoteHole;

/// The unquote holes of an argument that the `Bquote` word captures, as
/// `bquote()` does: the escaped argument of each `.(foo)` call, plus each
/// `..(foo)` when `splice` is on. A `splice` flag that isn't a known logical
/// may be `TRUE`, so its `..()` holes are possible.
pub(crate) fn unquote_holes(expr: &AnyRExpression, splice: Option<bool>) -> Vec<QuoteHole> {
    let mut holes = Vec::new();
    let mut preorder = expr.syntax().preorder();
    while let Some(event) = preorder.next() {
        let WalkEvent::Enter(node) = event else {
            continue;
        };
        let Some(call) = RCall::cast(node) else {
            continue;
        };
        if let Some(hole) = unquote_hole(&call, splice) {
            holes.push(hole);
            preorder.skip_subtree();
        }
    }
    holes
}

/// The escaped expression of a `.(foo)` unquote call, or a `..(foo)` splice
/// unquote when `splice` is on, or `None` when `call` isn't one. bquote's
/// unquote operator is the function `.`, and its splice unquote is `..`.
fn unquote_hole(call: &RCall, splice: Option<bool>) -> Option<QuoteHole> {
    let AnyRExpression::RIdentifier(func) = call.function().ok()? else {
        return None;
    };
    let wrap = match (func.name_text().as_str(), splice) {
        (".", _) | ("..", Some(true)) => QuoteHole::Eager,
        ("..", None) => QuoteHole::Possible,
        _ => return None,
    };
    call.arguments()
        .ok()?
        .items()
        .iter()
        .next()?
        .ok()?
        .value()
        .map(wrap)
}
