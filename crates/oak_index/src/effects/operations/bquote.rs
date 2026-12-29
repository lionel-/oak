use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::WalkEvent;
use oak_core::call::evaluated_call;
use oak_core::call::CallView;
use oak_core::syntax_ext::RCallExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::QuoteHole;

/// The unquote holes of an argument that `Bquote()` reads, as
/// `bquote()` does: the escaped argument of each `.(foo)` call, plus each
/// `..(foo)` when `splice` is on. A `splice` flag that isn't a known logical
/// may be `TRUE`, so its `..()` holes are possible.
///
/// `bquote()` receives `x |> f(y)` as the call `f(x, y)`, so the holes are in the
/// order of that call's arguments, and `x |> .()` is the hole `x`.
pub(crate) fn unquote_holes(expr: &AnyRExpression, splice: Option<bool>) -> Vec<QuoteHole> {
    let mut holes = Vec::new();
    let mut pending = vec![expr.clone()];
    while let Some(expr) = pending.pop() {
        let call = evaluated_call(&expr);
        if let Some(hole) = call.as_ref().and_then(|call| unquote_hole(call, splice)) {
            holes.push(hole);
            continue;
        }
        let operands = match call {
            Some(call) => call
                .function()
                .ok()
                .into_iter()
                .chain(CallView::from_call(&call).expressions())
                .collect(),
            None => child_expressions(expr.syntax()),
        };
        pending.extend(evaluation_order(operands, splice).into_iter().rev());
    }
    holes
}

/// The nearest expressions below `node`, such as the statements of a block.
fn child_expressions(node: &RSyntaxNode) -> Vec<AnyRExpression> {
    let mut found = Vec::new();
    let mut events = node.preorder();
    // Skip `node` itself
    events.next();
    while let Some(event) = events.next() {
        let WalkEvent::Enter(child) = event else {
            continue;
        };
        if let Some(expr) = AnyRExpression::cast(child) {
            found.push(expr);
            events.skip_subtree();
        }
    }
    found
}

/// The order in which `bquote()` processes the `operands` of one call. With
/// `splice = TRUE`, it looks for the first `..()` among them and evaluates it
/// before the operands to its left, then repeats this on the rest:
/// `f(.(a), ..(b), .(c), ..(d))` runs `b`, `a`, `d`, `c`.
fn evaluation_order(operands: Vec<AnyRExpression>, splice: Option<bool>) -> Vec<AnyRExpression> {
    if splice != Some(true) {
        return operands;
    }
    let mut ordered = Vec::with_capacity(operands.len());
    let mut rest = 0;
    for operand in operands {
        if evaluated_call(&operand).is_some_and(|call| unquote_name(&call).as_deref() == Some(".."))
        {
            ordered.insert(rest, operand);
            rest = ordered.len();
        } else {
            ordered.push(operand);
        }
    }
    ordered
}

/// The escaped expression of a `.(foo)` unquote call, or a `..(foo)` splice
/// unquote when `splice` is on, or `None` when `call` isn't one. bquote's
/// unquote operator is the function `.`, and its splice unquote is `..`.
fn unquote_hole(call: &RCall, splice: Option<bool>) -> Option<QuoteHole> {
    let wrap = match (unquote_name(call)?.as_str(), splice) {
        (".", _) | ("..", Some(true)) => QuoteHole::Eager,
        ("..", None) => QuoteHole::Possible,
        _ => return None,
    };
    call.argument_value(0).map(wrap)
}

/// The function that `call` calls, if it is a symbol.
fn unquote_name(call: &RCall) -> Option<String> {
    match call.function().ok()? {
        AnyRExpression::RIdentifier(function) => Some(function.name_text()),
        _ => None,
    }
}
