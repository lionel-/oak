//! A call matched to its callee's declaration. It is the one place that
//! decides whether R rejects the call and whether the scan can trust where
//! the arguments go. Each word of the declaration reads its operands through
//! it (see `words.rs`).

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RCallExt;
use smallvec::SmallVec;

use crate::declaration::Declaration;
use crate::declaration::FormalRef;
use crate::declaration::Lookup;
use crate::effects::operand::CallOperands;
use crate::effects::ResolvedArgumentEffect;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::UseKind;
use crate::signature::match_arguments;
use crate::signature::ArgumentMatch;
use crate::signature::MatchKind;
use crate::signature::MatchedArgument;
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

/// A use the callee adds to the ordinary reading of an argument. The site
/// is the bare identifier or string literal, without surrounding parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentUse {
    pub site: AnyRExpression,
    pub kind: UseKind,
}

/// One string can name both a value and a function when placement is uncertain.
pub type ArgumentUses = SmallVec<[ArgumentUse; 2]>;

/// What a call does with one of its arguments.
#[derive(Debug, Clone, Default)]
pub struct ArgumentEffect {
    /// A competing callee treats this actual differently. Keep the chosen
    /// scope for the walk but also account for a skipped evaluation.
    pub(crate) uncertain: bool,
    /// The argument's evaluation rule, or `None` for an ordinary argument.
    pub effect: Option<ResolvedArgumentEffect>,
    /// Whether R may evaluate the argument in an environment other than the
    /// caller's frame. Such an argument reads no tracked value.
    pub elsewhere: bool,
    /// A captured assignment value can run when the binding is forced.
    pub(crate) delayed_value: bool,
    pub(crate) order: ArgumentOrder,
}

/// An environment read and the code it places must agree on their order.
/// In `evalq(e <- 3, e)` the read sees the old e, but an ordinary call
/// can read the assignment instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ArgumentOrder {
    #[default]
    Written,
    BeforeCode,
    AfterEnvironment,
}

impl ArgumentEffect {
    /// An ordinary argument and an eager block in the caller agree on
    /// where and when the argument runs. Only the block can establish an
    /// exact value, so keep ordinary evaluation if either candidate uses it.
    pub(crate) fn join_treatment(&mut self, other: &Self) {
        if self.order != other.order ||
            self.elsewhere != other.elsewhere ||
            self.delayed_value != other.delayed_value
        {
            self.uncertain = true;
        } else if self.effect != other.effect {
            if self.eager_in_caller() && other.eager_in_caller() {
                self.effect = None;
            } else {
                self.uncertain = true;
            }
        }
    }

    fn eager_in_caller(&self) -> bool {
        !self.elsewhere &&
            !self.delayed_value &&
            matches!(
                self.effect,
                None | Some(ResolvedArgumentEffect::EvalQ {
                    env: EvalEnv::Current,
                    timing: EvalTiming::Eager
                })
            )
    }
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

    /// The uses this declaration adds for each argument in call order.
    /// A rejected call adds none, but still has one entry per argument.
    pub fn argument_uses(&self) -> impl Iterator<Item = ArgumentUses> + '_ {
        self.matched
            .arguments()
            .zip(self.matched.matches())
            .map(|(argument, matched)| {
                let mut uses = ArgumentUses::new();
                let Some(value) = argument.value else {
                    return uses;
                };
                if self.is_rejected() {
                    return uses;
                }
                for entry in self.declaration.arguments() {
                    let Some(lookup) = entry.lookup() else {
                        continue;
                    };
                    if !self.could_reach(argument, *matched, entry.formal()) {
                        continue;
                    }
                    let Some(usage) = argument_use(value, lookup) else {
                        continue;
                    };
                    if !uses.contains(&usage) {
                        uses.push(usage);
                    }
                }
                uses
            })
    }

    fn could_reach(
        &self,
        argument: MatchedArgument<'_>,
        matched: ArgumentMatch,
        formal: FormalRef,
    ) -> bool {
        let name = self.declaration.formal(formal).name();
        if self.placement == Placement::Certain {
            return argument.formal == Some(name);
        }
        // A pipe or forwarded dots can shift positions. They can't turn a
        // named dots element into a match, or redirect an unambiguous name
        // to a different formal. Only an exactly named argument counts as
        // filling the formal; a partial name is treated as leaving it open.
        // That over-approximates, which is the cautious side: in
        // `lapply(..., FU = print, "source")` the string is still tried as a
        // function name.
        if argument.is_named {
            match matched {
                ArgumentMatch::Formal { index, .. } | ArgumentMatch::Duplicate { index } => {
                    return index == formal.index()
                },
                ArgumentMatch::Dots => return false,
                _ => {},
            }
        }
        // An empty named argument leaves the formal open to a position.
        !matches!(
            self.matched.get_with_kind(name),
            Some((_, MatchKind::Exact))
        )
    }

    pub(crate) fn operands(&self) -> CallOperands<'_> {
        CallOperands::new(self.declaration, &self.matched)
    }
}

fn argument_use(value: &AnyRExpression, lookup: Lookup) -> Option<ArgumentUse> {
    // Parentheses preserve a string's value but hide a symbol from match.fun().
    if matches!(value, AnyRExpression::RIdentifier(_)) {
        return (lookup == Lookup::MatchFun).then(|| ArgumentUse {
            site: value.clone(),
            kind: UseKind::Callee,
        });
    }
    let site = strip_parentheses(value.clone());
    if !matches!(site, AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))) {
        return None;
    }
    let kind = match lookup {
        Lookup::Get => UseKind::Value,
        Lookup::GetFunction | Lookup::MatchFun => UseKind::Callee,
    };
    Some(ArgumentUse { site, kind })
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::CallMatch;
    use crate::builder::CallHead;
    use crate::effects::DeclaredResult;
    use crate::semantic_index::UseKind;
    use crate::semantic_index::UseKind::Callee;
    use crate::semantic_index::UseKind::Value;
    use crate::stubs::bundled_declarations;
    use crate::stubs::parse_stub;

    const APPLY: &str = "function(X, FUN, ...) declare(oak(FUN = MatchFun))";

    #[test]
    fn argument_uses_follow_the_signature_in_call_order() {
        let source = &[("source", Callee)][..];
        assert_uses(APPLY, r#"lapply(FUN = "source", X = "data")"#, &[
            source,
            &[],
        ]);
        assert_uses(APPLY, r#"lapply(xs, FU = "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(X = xs, "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(FUN = , xs, "source")"#, &[
            &[],
            &[],
            source,
        ]);
        assert_uses(APPLY, r#"lapply(1, "source", FU = paste)"#, &[&[], &[], &[
            ("paste", Callee),
        ]]);
        assert_uses(APPLY, r#"lapply(xs, "\x46UN" = "\x73ource")"#, &[
            &[],
            source,
        ]);
    }

    #[test]
    fn argument_uses_distinguish_strings_and_bare_symbols() {
        let declaration = "function(x, y, z) declare(oak(x = Get, y = GetFunction, z = MatchFun))";
        let strings: &[&[(&str, UseKind)]] = &[&[("a", Value)], &[("b", Callee)], &[("c", Callee)]];
        assert_uses(declaration, r#"f("a", "b", "c")"#, strings);
        assert_uses(declaration, r#"f(("a"), ("b"), ("c"))"#, strings);
        assert_uses(declaration, "f(a, b, c)", &[&[], &[], &[("c", Callee)]]);
        assert_uses(declaration, "f((a), (b), (c))", &[&[], &[], &[]]);
        assert_uses(declaration, "f(a(), b$c, pkg::fun)", &[&[], &[], &[]]);
    }

    #[test]
    fn rejected_calls_add_no_argument_uses() {
        let declaration = "function(f) declare(oak(f = MatchFun))";
        assert_uses(declaration, r#"g("source", 1)"#, &[&[], &[]]);
        assert_uses(declaration, r#"g("source", extra = 1)"#, &[&[], &[]]);
        assert_uses(declaration, "g(f = source, f = print, ...)", &[
            &[],
            &[],
            &[],
        ]);
    }

    #[test]
    fn uncertain_arguments_can_reach_only_open_formals() {
        let source = &[("source", Callee)][..];
        let print = &[("print", Callee)][..];
        assert_uses(APPLY, r#"xs |> lapply(FUN = print, "source")"#, &[
            print,
            &[],
        ]);
        assert_uses(APPLY, r#"1 |> lapply(paste, sep = "source")"#, &[
            &[("paste", Callee)],
            &[],
        ]);
        assert_uses(APPLY, r#"files |> lapply("source")"#, &[source]);
        assert_uses(APPLY, r#"xs |> lapply(X = "source", print)"#, &[&[], print]);
        assert_uses(APPLY, r#"lapply(..., "source")"#, &[&[], source]);
        assert_uses(APPLY, r#"lapply(..., FUN = print, "source")"#, &[
            &[],
            print,
            &[],
        ]);
        assert_uses(APPLY, r#"lapply(..., FUN = , "source")"#, &[
            &[],
            &[],
            source,
        ]);
        assert_uses(APPLY, r#"lapply(..., FU = print, "source")"#, &[
            &[],
            print,
            source,
        ]);
        assert_uses(APPLY, r#"lapply(..., X = "source", sep = "source")"#, &[
            &[],
            &[],
            &[],
        ]);
    }

    #[test]
    fn uncertain_argument_uses_include_each_kind_once() {
        let declaration = "function(x, y, z) declare(oak(x = Get, y = GetFunction, z = MatchFun))";
        assert_uses(declaration, r#"f(..., "a")"#, &[&[], &[
            ("a", Value),
            ("a", Callee),
        ]]);
        assert_uses(declaration, r#"f(..., x = "a", "b")"#, &[
            &[],
            &[("a", Value)],
            &[("b", Callee)],
        ]);
    }

    fn assert_uses(declaration: &str, source: &str, expected: &[&[(&str, UseKind)]]) {
        let stub = parse(&format!("f <- {declaration}"), RParserOptions::default());
        let stub = parse_stub(&stub.tree());
        assert!(stub.diagnostics().is_empty());
        let Some(declaration) = stub.declaration("f") else {
            panic!("Missing declaration")
        };
        let parsed = parse(source, RParserOptions::default());
        assert!(!parsed.has_errors());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("Missing call")
        };
        let matched = CallMatch::new(declaration, &call);
        let arguments: Vec<_> = matched.argument_uses().collect();
        assert_eq!(arguments.len(), expected.len());
        for (uses, expected) in arguments.into_iter().zip(expected) {
            let heads: Vec<_> = uses.into_iter().map(CallHead::from).collect();
            let actual: Vec<_> = heads
                .iter()
                .map(|head| match head {
                    CallHead::Bare { name, kind, .. } => (&**name, *kind),
                    _ => panic!("Expected a bare name in `{source}`"),
                })
                .collect();
            assert_eq!(actual, *expected);
        }
    }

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
