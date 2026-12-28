//! Walks the arguments of calls and subsets. Each runs in the current scope or in
//! one of its own, or is captured as code with holes that run.

use aether_syntax::AnyRExpression;
use aether_syntax::RArgumentList;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;

use super::OwnerSnapshot;
use crate::effects::QuoteHole;
use crate::effects::ResolvedArgumentEffect;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::control::Evaluation;
use crate::semantic_index::builder::control::LoopVisitor;
use crate::semantic_index::builder::control::ReturnBoundary;
use crate::semantic_index::builder::control::Scan;
use crate::semantic_index::builder::control::Transfer;
use crate::semantic_index::builder::control::Walk;
use crate::semantic_index::builder::records::Actual;
use crate::semantic_index::builder::records::PublishedLookup;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::CapturedRegion;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::ScopeKind;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    pub(super) fn walk_arguments(&mut self, args: &RArgumentList) {
        self.walk_call_arguments(args, &[]);
    }

    pub(super) fn walk_call_arguments(
        &mut self,
        args: &RArgumentList,
        lookups: &[PublishedLookup],
    ) {
        for item in args.iter() {
            let Ok(arg) = item else { continue };
            if let Some(value) = arg.value() {
                self.walk_ordinary_argument(&value, lookups, ReturnBoundary::Passes);
            }
        }
    }

    /// Record the argument's ordinary uses, then any lookup the callee adds
    /// at the same flow position. Even an ordinary argument needs a
    /// `boundary` if a competing callee catches `return()`.
    fn walk_ordinary_argument(
        &mut self,
        value: &AnyRExpression,
        lookups: &[PublishedLookup],
        boundary: ReturnBoundary,
    ) {
        let range = value.syntax().text_trimmed_range();
        LoopVisitor::<Walk>::in_region(self, Evaluation::PossibleArgument, value, |this| {
            // The ordinary argument walk adds no scope to remove before
            // forwarding a disputed return.
            let ((), returned) =
                LoopVisitor::<Walk>::in_return_boundary(this, boundary, range.end(), |this| {
                    this.walk_expression(value)
                });
            if let Some(returned) = returned {
                LoopVisitor::<Walk>::forward_return(this, returned);
            }
            for lookup in lookups {
                if range.contains_range(lookup.site) {
                    this.add_argument_lookup(lookup);
                }
            }
        });
    }

    /// Process a call the scan pass decided is NSE, using the resolved argument
    /// scoping the scan cached. Handle each scoped argument, pushing NSE scopes
    /// inline.
    pub(super) fn walk_nse_call(
        &mut self,
        call: &RCall,
        effects: Vec<Actual>,
        lookups: &[PublishedLookup],
    ) {
        let Ok(args) = call.arguments() else {
            return;
        };
        let items = args.items();

        // In `evalq(e <- 3, e)` the environment use reaches the definition
        // from before the block. Only inert arguments move, so scopes
        // and definitions stay in source order.
        for (value, actual) in Actual::in_order(&items, &effects) {
            if actual.also_captured {
                self.walk
                    .also_captured
                    .push(value.syntax().text_trimmed_range());
            }
            LoopVisitor::<Walk>::in_treatment(self, actual.treatment(), &value, |this| {
                let boundary =
                    LoopVisitor::<Walk>::boundary_at_call(this, actual.return_boundary());
                let Some(effect) = &actual.effect else {
                    // A delayed value has no scope of its own. Preserve the
                    // ordinary argument walk, but not its publication time.
                    let outer = this.walk.in_delayed_value;
                    this.walk.in_delayed_value |= actual.delayed_value;
                    this.walk_ordinary_argument(&value, lookups, boundary);
                    this.walk.in_delayed_value = outer;
                    return;
                };
                match effect {
                    ResolvedArgumentEffect::EvalQ { env, timing } => {
                        let returned = LoopVisitor::<Walk>::in_region(
                            this,
                            actual.evaluation(*env, *timing),
                            &value,
                            |this| this.walk_nse_argument(*env, *timing, actual, boundary, &value),
                        );
                        if let Some(returned) = returned {
                            LoopVisitor::<Walk>::forward_return(this, returned);
                        }
                    },
                    // Quoted argument: only the unquote holes are live.
                    ResolvedArgumentEffect::Quote { holes } => {
                        let scope = this.current_scope;
                        this.walk
                            .captures
                            .entry(scope)
                            .or_default()
                            .push(CapturedRegion::new(
                                &value,
                                holes.iter().map(|hole| {
                                    let (QuoteHole::Eager(expression) |
                                    QuoteHole::Possible(expression)) = hole;
                                    expression
                                }),
                            ));
                        for hole in holes {
                            LoopVisitor::<Walk>::visit_hole(this, hole);
                        }
                    },
                }
                // Replay the exit before `in_actual()` joins the path
                // where the argument didn't run, just as the scan does.
                let range = value.syntax().text_trimmed_range();
                if this.records.competitor_exits.contains(&range) {
                    LoopVisitor::<Walk>::return_early(this, Transfer::Possible);
                }
            });
        }
    }

    /// Walk a single NSE argument body, pushing a scope when appropriate.
    ///
    /// Each body catches `return()`. If a competing callee may force an
    /// ordinary argument instead, the enclosing target also needs a copy
    /// of the returned states.
    ///
    /// In the caller's scope, forward the copy inside the region so
    /// `possible_argument()` keeps the unforced path. For an isolated block,
    /// remove its scope and give the copy to the caller to forward once
    /// the enclosing cursor is restored.
    fn walk_nse_argument(
        &mut self,
        env: EvalEnv,
        timing: EvalTiming,
        actual: &Actual,
        boundary: ReturnBoundary,
        value: &AnyRExpression,
    ) -> Option<OwnerSnapshot> {
        let placement = actual.placement;
        let end = value.syntax().text_trimmed_range().end();
        match (env, timing) {
            // Calls like `evalq()`
            (EvalEnv::Current, EvalTiming::Eager) => {
                let ((), returned) =
                    LoopVisitor::<Walk>::in_return_boundary(self, boundary, end, |this| {
                        this.walk_expression(value)
                    });
                if let Some(returned) = returned {
                    LoopVisitor::<Walk>::forward_return(self, returned);
                }
                None
            },

            // Calls like `local()`. A block whose environment Oak doesn't
            // identify is analyzed in this scope too, but R may run it in
            // the caller's frame, so each of its definitions that reaches
            // its end is also a possible definition of the caller (see
            // `add_possible_caller_exit_definitions()`).
            (EvalEnv::Nested, EvalTiming::Eager) => {
                let range = value.syntax().text_trimmed_range();
                let kind = placement.nested_scope(timing);
                let scope = self.push_scope(kind, range);

                // Install the scanned names the descent recorded for this body,
                // before collecting so lazy children inside can see them via
                // `scope_binds_anywhere()`.
                match self.records.eager_bindings.remove(&range) {
                    Some(bound) => self.scan.bound_anywhere[scope] = bound,
                    None => {
                        // An eager NSE scope is reachable only through the scan
                        // unit that descended into it, so its scanned entry must
                        // exist. If not this is a builder bug. In release
                        // builds we still scan the body here so the walk can
                        // proceed. This fallback runs with an empty eager
                        // environment and its shadow decisions are more
                        // degraded than a real lazy unit's.
                        stdext::debug_panic!(
                            "Missing scanned bound names for eager NSE body at {range:?}"
                        );
                        self.begin_scan();
                        self.scan_expression(value);
                    },
                }

                // Collecting definitions before the join would miss writes
                // that reach the caller only on an early return.
                let ((), returned) =
                    LoopVisitor::<Walk>::in_return_boundary(self, boundary, end, |this| {
                        this.walk_expression(value)
                    });
                let exits = if kind.unidentified_environment() {
                    self.add_possible_caller_exit_definitions(scope)
                } else {
                    Vec::new()
                };
                self.pop_scope(scope);
                returned.map(|returned| returned.leave_block(scope, &exits))
            },

            // Calls like `on_load()`. The deferred drain already scanned this
            // body. Its owner, the file or a lazy unit, has already merged
            // its hooks' masks for all its children.
            (EvalEnv::Current, EvalTiming::Lazy) => {
                let kind = ScopeKind::Nse(EvalEnv::Current, EvalTiming::Lazy);
                let range = value.syntax().text_trimmed_range();
                let scope = self.push_scope(kind, range);
                LoopVisitor::<Walk>::in_return_target(self, end, |this| {
                    this.walk_expression(value)
                });
                self.pop_scope(scope);
                None
            },

            // Calls like `reactive()`. Its own scan unit, scanned here on entry
            // in the child's flow context. Its body can queue `on_load()`s that
            // own the `reactive()` scope, so drain them before walking. As for
            // `local()`, the definitions of a block whose environment Oak
            // doesn't identify are possible definitions of the caller.
            (EvalEnv::Nested, EvalTiming::Lazy) => {
                let kind = placement.nested_scope(timing);
                let scope = self.push_scope(kind, value.syntax().text_trimmed_range());

                let parent_attaches = self.scan.attached_so_far.enter_lazy();

                self.begin_scan();
                let watermark = self.scan.deferred_bodies.len();
                LoopVisitor::<Scan>::in_return_target(self, end, |this| {
                    this.scan_expression(value)
                });
                self.scan_deferred_bodies(watermark);
                self.end_scan();
                LoopVisitor::<Walk>::in_return_target(self, end, |this| {
                    this.walk_expression(value)
                });

                // Discard attaches made in the lazy context.
                self.scan.attached_so_far.leave_lazy(parent_attaches);
                self.pop_scope(scope);
                None
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::SemanticIndexBuilder;
    use crate::stubs::bundled_declarations;
    use crate::NoopImportsResolver;

    #[test]
    #[should_panic(expected = "missing argument treatment")]
    fn test_missing_argument_treatment_is_not_silently_skipped() {
        let root = parse("f(x)", RParserOptions::default()).tree();
        let Some(call) = root.syntax().descendants().find_map(RCall::cast) else {
            panic!("missing call")
        };
        let mut builder = SemanticIndexBuilder::new(
            root.syntax().text_trimmed_range(),
            NoopImportsResolver::new(bundled_declarations()),
        );
        builder.walk_nse_call(&call, vec![], &[]);
    }
}
