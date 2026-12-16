//! A call matched to its callee's declaration. It is the one place that
//! decides whether R rejects the call and whether the scan can trust where
//! the arguments go. Each word of the declaration reads its operands through
//! it (see `words.rs`).

use aether_syntax::RCall;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RCallExt;

use crate::declaration::Declaration;
use crate::effects::operand::CallOperands;
use crate::effects::ResolvedArgumentEffect;
use crate::signature::match_arguments;
use crate::signature::MatchedArguments;

/// A call's arguments matched to the signature of a declaration.
pub struct CallMatch<'a> {
    pub(crate) call: &'a RCall,
    pub(crate) declaration: &'a Declaration,
    pub(crate) matched: MatchedArguments<'a>,
    placement: Placement,
}

/// How far the match places the arguments as R does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// R places every argument as the match does.
    Certain,
    /// R may place the arguments differently: a native pipe splices its
    /// left-hand side in as the first argument (`d |> with(body)` is
    /// `with(d, body)`), a forwarded `...` holds arguments the match doesn't
    /// see (`assign("b.R", ...)` writes `p` when `...` holds `x = "p"`), or
    /// an incomplete signature can't place a name. Also a call to a
    /// primitive whose match a closure would reject (see
    /// [`Declaration::matches_after_evaluation()`]).
    Uncertain,
    /// R rejects the call while matching its arguments, before it forces
    /// any of them, for every expansion of a forwarded `...` (see
    /// [`MatchedArguments::is_rejected()`]). The call has no effect, and its
    /// arguments are never evaluated.
    Rejected,
}

/// What a call does with one of its arguments.
#[derive(Debug, Clone, Default)]
pub struct ArgumentEffect {
    /// The argument's evaluation rule, or `None` for an ordinary argument.
    pub effect: Option<ResolvedArgumentEffect>,
    /// Whether R may evaluate the argument in an environment other than the
    /// caller's frame. Such an argument reads no tracked value.
    pub elsewhere: bool,
    /// A captured assignment value can run when the binding is forced.
    pub(crate) delayed_value: bool,
    /// Read this inert environment before the code it places.
    pub(crate) before_code: bool,
}

impl<'a> CallMatch<'a> {
    pub fn new(declaration: &'a Declaration, call: &'a RCall) -> Self {
        let matched = match_arguments(declaration.signature(), call);
        // A primitive that checks its arguments after evaluating them, such
        // as `c()`, evaluates every argument of a call that a closure with
        // its signature would reject, and then fails.
        let rejected = matched.is_rejected();
        let placement = if rejected && !declaration.matches_after_evaluation() {
            Placement::Rejected
        } else if rejected ||
            call.pipe() == Some(Pipe::Native) ||
            matched.forwards_dots() ||
            matched.has_unplaced_name()
        {
            Placement::Uncertain
        } else {
            Placement::Certain
        };
        Self {
            call,
            declaration,
            matched,
            placement,
        }
    }

    pub fn declaration(&self) -> &'a Declaration {
        self.declaration
    }

    pub fn matched(&self) -> &MatchedArguments<'a> {
        &self.matched
    }

    pub fn placement(&self) -> Placement {
        self.placement
    }

    pub fn is_rejected(&self) -> bool {
        self.placement == Placement::Rejected
    }

    /// Whether the declaration's effects depend on placement (see
    /// [`Declaration::depends_on_placement()`]) and R may place the arguments
    /// differently than the match does. The scan then drops the source and
    /// assign effects and withholds values in every argument.
    pub fn is_misplaced(&self) -> bool {
        self.placement == Placement::Uncertain && self.declaration.depends_on_placement()
    }

    pub(crate) fn operands(&self) -> CallOperands<'_> {
        CallOperands::new(self.declaration, &self.matched)
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::CallMatch;
    use crate::effects::DeclaredResult;
    use crate::stubs::bundled_declarations;

    #[test]
    fn uncertain_placement_is_not_an_absent_result_rule() {
        let parsed = parse("f(...)", RParserOptions::default());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let matched = |name| {
            let Some(declaration) = bundled_declarations().lookup_declaration("base", name) else {
                panic!("Missing declaration for {name}")
            };
            CallMatch::new(declaration, &call)
        };
        for name in ["c", "environment"] {
            assert!(matches!(
                matched(name).declared_result(|_| None),
                DeclaredResult::Withheld
            ));
        }
        assert!(matches!(
            matched("with").declared_result(|_| None),
            DeclaredResult::NoRule
        ));
    }
}
