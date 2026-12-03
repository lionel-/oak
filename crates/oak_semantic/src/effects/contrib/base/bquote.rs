use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use biome_rowan::WalkEvent;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::inert_argument_effects;
use crate::effects::BoundArguments;
use crate::effects::CallContext;
use crate::effects::EffectHandler;
use crate::effects::Formals;
use crate::effects::QuoteHole;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::ResolvedArgumentEffects;

/// Handler for `bquote()`. It quotes its `expr` argument like `quote()`, but a
/// `.(X)` inside escapes back to evaluation, so `X` is a live sub-expression.
/// Recognizing `.()` is specific to bquote, so it lives in this handler rather
/// than in the shared [`ArgumentEffect`] vocabulary.
///
/// Holes run eagerly in `where`, which defaults to the caller's frame.
/// If `where` is supplied, the handler marks `expr` so its holes cannot read
/// the caller's tracked values (see [`EffectHandler::supplied_env_arguments()`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BquoteHandler;

const FORMALS: Formals = &["expr", "where", "splice"];

impl EffectHandler for BquoteHandler {
    type Output = ResolvedArgumentEffects;

    fn resolve(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<ResolvedArgumentEffects> {
        let Some(bound) = BoundArguments::new(call, FORMALS) else {
            return Some(inert_argument_effects(call));
        };

        // `..()` only splices under `splice = TRUE`. A flag that isn't a
        // static logical may be `TRUE`, so its `..()` holes count as
        // evaluated, and writes inside them as possible writes.
        let splice = match bound.get("splice") {
            None => Some(false),
            Some(value) => ctx.resolve_static_bool(value),
        };

        Some(
            bound
                .arguments()
                .map(|argument| {
                    if argument.formal != Some("expr") {
                        return None;
                    }
                    let holes = argument
                        .value
                        .map(|expr| unquote_holes(expr, splice))
                        .unwrap_or_default();
                    Some(ResolvedArgumentEffect::Quote { holes })
                })
                .collect(),
        )
    }

    fn placement_formals(&self) -> Option<Formals> {
        Some(FORMALS)
    }

    fn supplied_env_arguments(&self, call: &RCall) -> Vec<TextRange> {
        let Some(bound) = BoundArguments::new(call, FORMALS) else {
            return Vec::new();
        };
        if bound.get("where").is_none() {
            return Vec::new();
        }
        bound
            .get("expr")
            .map(|expr| expr.syntax().text_trimmed_range())
            .into_iter()
            .collect()
    }
}

/// The unquote holes inside a bquote-quoted expression: the escaped argument of
/// each `.(foo)` call, plus each `..(foo)` when `splice` is on.
fn unquote_holes(expr: &AnyRExpression, splice: Option<bool>) -> Vec<QuoteHole> {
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
