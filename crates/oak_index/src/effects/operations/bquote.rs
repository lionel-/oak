use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::WalkEvent;
use oak_core::call::evaluated_call;
use oak_core::call::head_name;
use oak_core::call::CallView;
use oak_core::syntax_ext::RCallExt;

use crate::effects::QuoteHole;

/// The unquote holes of an argument that `Bquote()` reads, as
/// `bquote()` does: the escaped argument of each `.(foo)` call, plus each
/// `..(foo)` when `splice` is on. A `splice` flag that isn't a known logical
/// may be `TRUE`, so its `..()` holes are possible.
///
/// `bquote()` receives `x |> f(y)` as `f(x, y)`, so `evaluation_order()`
/// sees `x` before `y`. In `x |> .()`, the hole is `x`.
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
///
/// When `splice` is unknown, Oak visits `b` before `a` but keeps the path
/// where `b` doesn't run. That covers both values of `splice` for `..(b)`.
///
/// If the splice contains a hole, the two orders can disagree. In
/// `f(.(a), ..(.(b)))`, `FALSE` evaluates `b` after `a`, but `TRUE` evaluates
/// `.(b)` before `a`. Oak keeps the splice in place and doesn't move later
/// splices ahead of it, so it can miss effects of the `TRUE` order.
fn evaluation_order(operands: Vec<AnyRExpression>, splice: Option<bool>) -> Vec<AnyRExpression> {
    if splice == Some(false) {
        return operands;
    }
    let mut ordered = Vec::with_capacity(operands.len());
    let mut rest = 0;
    for operand in operands {
        let spliced = evaluated_call(&operand)
            .filter(|call| head_name(call).as_deref() == Some(".."))
            .map(|call| call.argument_value(0));
        let Some(spliced) = spliced else {
            ordered.push(operand);
            continue;
        };
        let has_own_hole = splice.is_none() &&
            spliced.is_some_and(|value| !unquote_holes(&value, Some(false)).is_empty());
        let position = if has_own_hole { ordered.len() } else { rest };
        ordered.insert(position, operand);
        rest = ordered.len();
    }
    ordered
}

/// The first argument of a call headed by the symbol `.`, or by `..` when
/// `splice` is on. If `splice` is unknown, the `..()` hole is possible.
/// Returns `None` without a matching head or a first argument value.
fn unquote_hole(call: &RCall, splice: Option<bool>) -> Option<QuoteHole> {
    let wrap = match (head_name(call)?.as_str(), splice) {
        (".", _) | ("..", Some(true)) => QuoteHole::Eager,
        ("..", None) => QuoteHole::Possible,
        _ => return None,
    };
    call.argument_value(0).map(wrap)
}
