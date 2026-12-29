//! Visits to call arguments, the values they supply and the returns that leave
//! them.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::call::evaluated_call;
use oak_core::call::CallView;
use oak_core::syntax_ext::strip_parentheses;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::bindings::BindingSites;
use super::calls::ResultUse;
#[cfg(feature = "testing")]
use super::calls::ScanBindings;
use super::flow::within_value_budget;
use super::flow::FlowValue;
use super::flow::KnownFunction;
use super::flow::ScanPredecessor;
use super::flow::WrittenScope;
use super::DeferredBody;
use super::LivePromise;
use super::OpenScope;
use super::Visit;
use crate::effects::ArgumentEffect;
use crate::effects::ArgumentOrder;
use crate::effects::ResolvedArgumentEffect;
#[cfg(feature = "testing")]
use crate::effects::ScopeContext;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::control::ActualPlacement;
use crate::semantic_index::builder::control::Evaluation;
use crate::semantic_index::builder::control::LoopVisitor;
use crate::semantic_index::builder::control::Scan;
use crate::semantic_index::builder::control::Transfer;
use crate::semantic_index::builder::effects_resolve::EffectSelection;
use crate::semantic_index::builder::head::variable_name;
use crate::semantic_index::builder::records::Actual;
use crate::semantic_index::builder::records::ArgumentEffects;
use crate::semantic_index::builder::written_names::frame_writes;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Scan an `Eval` call whose expression, `expr`, is returned as syntax by
    /// `quoted`, the call's `argument`, and evaluated in the caller's frame,
    /// as in `eval(quote(x <- 1), environment())`. `quoted` is recorded as a
    /// block that runs in the current frame, so the walk indexes `expr`
    /// there.
    ///
    /// The other arguments are inert (`CallMatch::eval_env()`),
    /// but their uses still precede any attaches or exits in the block.
    pub(super) fn scan_evaluated_in_caller(
        &mut self,
        call: &RCall,
        quoted: &RCall,
        expr: &AnyRExpression,
        argument: TextRange,
    ) {
        let view = CallView::from_call(call);
        let actuals: Vec<_> = view
            .arguments()
            .map(|supplied| Actual {
                uncertain: false,
                delayed_value: false,
                unplaced: false,
                effect: None,
                placement: ActualPlacement::Selected,
                competitor_catches_return: false,
                also_captured: false,
                before_code: supplied
                    .expression()
                    .is_some_and(|value| value.syntax().text_trimmed_range() != argument),
            })
            .collect();
        for (value, actual) in Actual::in_order(&view, &actuals) {
            if actual.before_code {
                self.scan_ordinary_argument(&value, ResultUse::Discarded);
            } else {
                self.scan_quoted_block_in_caller(quoted, expr);
            }
        }
        self.records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default()
            .arguments = ArgumentEffects::Scanned(actuals);
    }

    /// A helper evaluation also observes that `quoted` evaluated the block
    /// rather than capturing it, so the body's own scan can compare this
    /// evaluation with one that captures the block (see
    /// [`ObservedCallee::EvaluatedBlock`]).
    fn scan_quoted_block_in_caller(&mut self, quoted: &RCall, expr: &AnyRExpression) {
        let block = expr.syntax().text_trimmed_range();
        let arguments = evaluated_block_arguments(quoted, block);
        self.observe_evaluated_block(quoted, block);
        self.scan_call_arguments(
            quoted,
            Some(arguments),
            EffectSelection::Settled,
            &FxHashSet::default(),
            &[],
        );
    }

    /// Scan eager arguments now. Defer `Current + Lazy` bodies (`on_load()`)
    /// until this scan unit's drain, when the owner's bindings are complete.
    /// Defer `Nested + Lazy` bodies (`reactive()`) to the walk, where each child
    /// has its own flow context for effect resolution.
    ///
    /// Ordinary arguments can read values but cannot establish them. An
    /// eager body (`local()`, `evalq()`) may establish values when the call's
    /// match identifies its frame, subject to the enclosing evaluation order.
    /// Arguments evaluated elsewhere (see [`ArgumentEffect::elsewhere`]) read
    /// no values. Their environment could be the global environment or any
    /// enclosing frame, so the scan treats writes there as untracked. Writes
    /// private to a nested block still end with that block. Unless the
    /// environment is the global one or new, a file sourcing this one also
    /// learns of these writes (see [`ArgumentEffect::unplaced`]).
    ///
    /// Where candidates disagree, treat eager bodies as ordinary arguments.
    /// Quoted or deferred bodies may instead execute at an unknown time, so
    /// veto the names they may write.
    ///
    /// If Oak treats an argument as ordinary on every path and scans it
    /// at this call, a helper call in it can have effects even when the
    /// scan discards its value (see [`ResultUse::Argument`]). Only calls and
    /// identifiers requested in `visited` supply results, keyed by their
    /// ranges without surrounding parentheses. A delayed or disputed
    /// argument supplies no operand and doesn't qualify for this exception
    /// to delayed writes.
    ///
    /// `lookup_sites` are the arguments the callee's candidates look up as
    /// functions (see `match_with_observations()`).
    pub(super) fn scan_call_arguments(
        &mut self,
        call: &RCall,
        arguments: Option<Vec<ArgumentEffect>>,
        selection: EffectSelection,
        visited: &FxHashSet<TextRange>,
        lookup_sites: &[TextRange],
    ) -> VisitedOperands {
        let mut operands = VisitedOperands::default();
        // Most calls read no result, so skip the range computation.
        let wanted = |value: &AnyRExpression| {
            if visited.is_empty() {
                return None;
            }
            let range = strip_parentheses(value.clone())
                .syntax()
                .text_trimmed_range();
            visited.contains(&range).then_some(range)
        };
        let view = CallView::from_call(call);
        let Some(arguments) = arguments else {
            for value in view.expressions() {
                let wanted = wanted(&value);
                let target = match wanted {
                    Some(_) => ResultUse::Operand,
                    None => ResultUse::Argument,
                };
                let result = self.scan_ordinary_argument(&value, target);
                if let (Some(range), Some(result)) = (wanted, result) {
                    operands.insert(range, result);
                }
                self.record_string_lookup(&value, lookup_sites);
            }
            return operands;
        };
        let actuals: Vec<_> = arguments
            .into_iter()
            .map(|argument| {
                let placement = if argument.elsewhere {
                    ActualPlacement::Unidentified
                } else if argument.uncertain &&
                    (selection == EffectSelection::Disputed ||
                        argument.order == ArgumentOrder::AfterEnvironment)
                {
                    ActualPlacement::Disputed
                } else {
                    ActualPlacement::Selected
                };
                Actual {
                    uncertain: argument.uncertain,
                    delayed_value: argument.delayed_value,
                    unplaced: argument.unplaced,
                    effect: argument.effect,
                    placement,
                    before_code: !argument.uncertain && argument.order == ArgumentOrder::BeforeCode,
                    competitor_catches_return: argument.competitor_catches_return,
                    also_captured: argument.also_captured,
                }
            })
            .collect();
        for (value, actual) in Actual::in_order(&view, &actuals) {
            let elsewhere = actual.placement == ActualPlacement::Unidentified;
            let effect = &actual.effect;
            // A lazy body in an environment Oak doesn't identify is analyzed
            // in a nested scope, but R may run it later in the caller's frame,
            // as `withr::defer(x <- 1, envir = e)` does when `e` is that frame.
            let unplaced_lazy_body = elsewhere &&
                matches!(
                    effect,
                    Some(ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Lazy,
                        ..
                    })
                );
            // Lookups in an eager body that runs in an environment Oak doesn't
            // identify start in that environment, which may bind any function
            // to a name the body calls, so the body may write names Oak can't
            // identify.
            let unplaced_eager_body = elsewhere &&
                matches!(
                    effect,
                    Some(ResolvedArgumentEffect::EvalQ {
                        timing: EvalTiming::Eager,
                        ..
                    })
                );
            let enter = |visit: Visit| visit.actual(actual, selection);
            self.visiting(enter, |this| {
                LoopVisitor::<Scan>::in_treatment(this, actual.treatment(), &value, |this| {
                    if elsewhere {
                        this.scan.write_summaries.push(NameSet::default());
                        let returned = this.visiting(Visit::unordered, |this| {
                            this.scan_argument(&value, actual, ResultUse::Discarded, &mut None)
                        });
                        if unplaced_eager_body {
                            this.unknown_write();
                        }
                        if unplaced_lazy_body {
                            this.veto_argument_writes(&value);
                            this.record_unplaced_lazy_bindings(&value);
                        }
                        let writes = this.scan.write_summaries.pop().unwrap_or_default();
                        if actual.unplaced {
                            this.note_unplaced_writes(&writes);
                        }
                        this.invalidate_writes(&writes);
                        // Without a lookup point, the body's writes may affect
                        // the caller on either path. Invalidate the same names
                        // on early return as on fallthrough.
                        if let Some(mut returned) = returned {
                            let live =
                                std::mem::replace(&mut this.scan.bound_so_far, returned.bindings);
                            this.invalidate_writes(&writes);
                            returned.bindings =
                                std::mem::replace(&mut this.scan.bound_so_far, live);
                            this.forward_return(returned);
                        }
                    } else {
                        // Another candidate may run the argument elsewhere. The
                        // writes it would make there are those of its syntax.
                        if actual.unplaced {
                            this.note_unplaced_writes(&frame_writes(&value, &this.resolver));
                        }
                        let (operand, target) = if actual.supplies_operand() {
                            match wanted(&value) {
                                Some(range) => (Some(range), ResultUse::Operand),
                                None => (None, ResultUse::Argument),
                            }
                        } else {
                            (None, ResultUse::Discarded)
                        };
                        let mut result = None;
                        let returned = this.scan_argument(&value, actual, target, &mut result);
                        if let (Some(range), Some(result)) = (operand, result) {
                            operands.insert(range, result);
                        }
                        stdext::soft_assert!(returned.is_none());
                        // The walk records lookups only at ordinary arguments.
                        if actual.effect.is_none() {
                            this.record_string_lookup(&value, lookup_sites);
                        }
                    }
                    this.exit_if_competitor_forces(&value, actual);
                })
            });
        }
        let record = self
            .records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        record.arguments = ArgumentEffects::Scanned(actuals);
        operands
    }

    /// After `if (k) quote <- identity`, `quote(return(1))` may leave the
    /// enclosing function or evaluated body. The scan indexes the argument
    /// as quoted, so it would miss the exit through `identity()`.
    ///
    /// For a disputed quoted or deferred argument, keep both fallthrough
    /// and a possible exit from the call site after applying the argument's
    /// write vetoes. Neither pass needs to visit the argument a second time.
    ///
    /// With a return target, `has_no_transfer_syntax()` rules out an exit
    /// only when it finds neither a call nor a `repeat`. Even `quote(g())`
    /// gets a possible exit because syntax alone can't rule out `g()` as
    /// an alias for `return()`. This check assumes no particular binding
    /// for `g()`, so it reports no ambiguity about that binding.
    fn exit_if_competitor_forces(&mut self, value: &AnyRExpression, actual: &Actual) {
        if !actual.uncertain ||
            !actual.is_unvisited_at_call() ||
            self.scan.cursor.dead ||
            !LoopVisitor::<Scan>::has_return_target(self) ||
            LoopVisitor::<Scan>::has_no_transfer_syntax(self, value)
        {
            return;
        }
        self.records
            .competitor_exits
            .insert(value.syntax().text_trimmed_range());
        self.include_returned_value(FlowValue::unknown());
        LoopVisitor::<Scan>::return_early(self, Transfer::Possible);
    }

    /// A lookup at a string needs the attach candidates at its position, as
    /// an identifier records them when scanned.
    fn record_string_lookup(&mut self, value: &AnyRExpression, sites: &[TextRange]) {
        let site = strip_parentheses(value.clone());
        if matches!(site, AnyRExpression::AnyRValue(AnyRValue::RStringValue(_))) &&
            sites.contains(&site.syntax().text_trimmed_range())
        {
            self.record_attach_candidates(site.syntax().text_trimmed_range());
        }
    }

    /// Return the argument's result when `target` is
    /// [`ResultUse::Operand`].
    fn scan_ordinary_argument(
        &mut self,
        value: &AnyRExpression,
        target: ResultUse,
    ) -> Option<FlowValue> {
        LoopVisitor::<Scan>::in_region(self, Evaluation::PossibleArgument, value, |this| {
            this.scan_operand(value, target)
        })
    }

    /// Both [`ResultUse::Argument`] and [`ResultUse::Operand`] make the
    /// argument live at the call site without making its writes eager.
    /// Oak can enter `g()` for its effects in `h(g())`, `h({ g() })` or
    /// `h(1 + g())` even when it discards the result.
    ///
    /// Only [`ResultUse::Operand`] keeps a value from this visit. A direct
    /// call supplies its result and an identifier supplies its value after
    /// the preceding arguments run. Either can be parenthesized.
    fn scan_operand(&mut self, value: &AnyRExpression, target: ResultUse) -> Option<FlowValue> {
        if !target.runs_at_call() {
            let enter = |visit: Visit| visit.promise().live(None);
            self.visiting(enter, |this| this.scan_expression(value));
            return None;
        }
        let enter = |visit: Visit| visit.promise().live(Some(LivePromise::Argument));
        self.visiting(enter, |this| {
            let operand = strip_parentheses(value.clone());
            if let Some(result) = this.scan_evaluated_call(&operand, target) {
                return matches!(target, ResultUse::Operand).then_some(result);
            }
            this.scan_expression(value);
            match operand {
                AnyRExpression::RIdentifier(_) if matches!(target, ResultUse::Operand) => {
                    Some(this.operand_value(&operand))
                },
                _ => None,
            }
        })
    }

    /// The value of `identifier` where its argument runs, after the writes
    /// of the arguments visited before it. As for a call's result, keep
    /// only the lookups where scan order or reachability rules out the
    /// value. The reader that consumes the value records the read (see
    /// `take_actual()` and `ScopeContext::visited_operand()`), so a visit
    /// whose value is discarded reads nothing.
    fn operand_value(&self, identifier: &AnyRExpression) -> FlowValue {
        let Some(name) = variable_name(identifier) else {
            return FlowValue::unknown();
        };
        let value = within_value_budget(self.scan.bound_so_far.alias(&name, self.scan.visit.order));
        if self.can_store_result(ResultUse::Operand) {
            return value;
        }
        FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
    }

    /// Only a disputed return in an unidentified environment needs more
    /// work from the caller. See [`Self::pass_on_return()`].
    ///
    /// `result` receives the argument's result if it is a certain,
    /// ordinary argument that `target` reads (see `scan_operand()`).
    fn scan_argument(
        &mut self,
        value: &AnyRExpression,
        actual: &Actual,
        target: ResultUse,
        result: &mut Option<FlowValue>,
    ) -> Option<ScanPredecessor> {
        if !actual.uncertain {
            return self.scan_chosen_argument(value, actual, target, result);
        }
        // If another callee might receive a promise, its writes can outlive
        // this call. For a selected capture or deferred body whose syntax is
        // not visited now, also account for the alternate's named targets.
        if actual.is_unvisited_at_call() {
            self.veto_argument_writes(value);
        }
        self.visiting(Visit::promise, |this| {
            this.scan_chosen_argument(value, actual, ResultUse::Discarded, &mut None)
        })
    }

    fn scan_chosen_argument(
        &mut self,
        value: &AnyRExpression,
        actual: &Actual,
        target: ResultUse,
        result: &mut Option<FlowValue>,
    ) -> Option<ScanPredecessor> {
        let end = value.syntax().text_trimmed_range().end();
        let boundary = LoopVisitor::<Scan>::boundary_at_call(self, actual.return_boundary());
        match &actual.effect {
            // A delayed value has no scope of its own. Nested `source()`
            // calls still need to know their imports may never take effect.
            None => {
                let enter = |visit: Visit| visit.value(actual.delayed_value);
                self.visiting(enter, |this| {
                    LoopVisitor::<Scan>::in_region(
                        this,
                        Evaluation::PossibleArgument,
                        value,
                        |this| {
                            let (value, returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_operand(value, target),
                            );
                            *result = value;
                            this.pass_on_argument_return(returned, actual)
                        },
                    )
                })
            },
            // Quoted argument: only the unquoted holes are live. Scan these,
            // suppress the rest.
            Some(ResolvedArgumentEffect::Quote { holes }) => {
                for hole in holes {
                    LoopVisitor::<Scan>::visit_hole(self, hole);
                }
                None
            },
            Some(ResolvedArgumentEffect::EvalQ { env, timing }) => match (env, timing) {
                // Calls like `evalq()`. `evalq(expr)` runs its body at
                // the call site in the current frame, so the body
                // continues the frame's statements. Its writes are the
                // frame's own and outlive the call, unlike those of
                // `local()`. The body catches `return()`, as `eval()`
                // does, but a `break` in it reaches a loop around the
                // call. An `on.exit()` hook registered in the body runs
                // when the evaluation returns (see
                // `invalidate_exit_hook_writes()`).
                //
                // Other shapes may select another environment, so
                // withhold reads inside and record that the write set may be incomplete.
                //
                // If a competing callee forces an ordinary argument,
                // `return()` leaves the enclosing target instead. Neither
                // treatment adds a frame to remove before forwarding.
                (EvalEnv::Current, EvalTiming::Eager) => {
                    let watermark = self.scan.deferred_bodies.len();
                    LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| {
                            let ((), mut returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_expression(value),
                            );
                            this.invalidate_exit_hook_writes(
                                watermark,
                                returned.as_mut().map(|returned| &mut returned.bindings),
                            );
                            this.pass_on_argument_return(returned, actual)
                        },
                    )
                },

                // Calls like `on_load()`. Its body runs later and binds
                // into the owner scope, so we queue it and scan it at the
                // end of this scan unit, once the owner's lexical
                // environment is fully known. See `scan_deferred_bodies()`.
                // Withhold inherited values because names may be rebound
                // before execution. Preserve the call site's evaluation order.
                (EvalEnv::Current, EvalTiming::Lazy) => {
                    let entry = self.body_scan(value.syntax());
                    self.scan.deferred_bodies.push(DeferredBody {
                        dead: self.scan.cursor.dead,
                        body: value.clone(),
                        entry,
                        visit: self.scan.visit,
                    });
                    None
                },

                // Calls like `local()`. Its body runs eagerly at the call
                // site. The scan pushes a child frame onto `bound_so_far`
                // so lookup can continue in the caller's frame for names
                // the body doesn't bind. The walk gets the body's binding
                // sites from `eager_bindings`.
                // No `record_enclosing_flow()`: eager `Nested` bodies are
                // never scanned at walk time, so nothing would read it.
                //
                // A fresh child frame can read the caller's bindings without
                // overwriting them. `leave_block()` drops private writes but
                // invalidates caller values that `<<-` or another untracked
                // write may have changed.
                //
                // Otherwise the block may run in the caller's frame.
                // `leave_shared_block()` then invalidates even values an
                // ordinary `<-` in the block may have overwritten. If the
                // environment is unidentified, the scan also withholds
                // values inside the block.
                (EvalEnv::Nested, EvalTiming::Eager) => {
                    let fresh_frame =
                        actual.placement == ActualPlacement::Selected && !actual.uncertain;
                    let range = value.syntax().text_trimmed_range();
                    // Even a block that may share the caller's frame has
                    // its own written scope, in which the walk indexes its
                    // bindings.
                    let id = self.scan.frames.fresh();
                    self.scan
                        .bound_so_far
                        .push_frame(fresh_frame, id, WrittenScope::Block(range));
                    self.scan.write_summaries.push(NameSet::default());

                    let watermark = self.scan.deferred_bodies.len();
                    self.scan.open_scopes.push(OpenScope {
                        kind: actual.placement.nested_scope(EvalTiming::Eager),
                        bindings: BindingSites::new(),
                        frame: fresh_frame.then_some(range),
                    });
                    // Join the block's returns before running exit hooks.
                    // If a competing callee forces an ordinary argument,
                    // keep a copy for the enclosing target. It must include
                    // the hooks' effects but not the block's frame.
                    let returned = LoopVisitor::<Scan>::in_region(
                        self,
                        actual.evaluation(*env, *timing),
                        value,
                        |this| {
                            let ((), mut returned) = LoopVisitor::<Scan>::in_return_boundary(
                                this,
                                boundary,
                                end,
                                |this| this.scan_expression(value),
                            );

                            // Drain deferred bodies before popping this frame
                            // so their bindings belong to it, not its parent.
                            this.scan_deferred_bodies_reaching(
                                watermark,
                                returned.as_mut().map(|returned| &mut returned.bindings),
                            );
                            returned
                        },
                    );

                    let returned = if fresh_frame {
                        stdext::soft_assert!(returned.is_none());
                        self.leave_block();
                        None
                    } else {
                        let returned = self.leave_shared_block(
                            actual.placement == ActualPlacement::Unidentified,
                            returned,
                        );
                        self.pass_on_return(returned, actual)
                    };
                    if let Some(scope) = self.scan.open_scopes.pop() {
                        // A block whose environment Oak doesn't identify may
                        // run in the caller's frame, so each name it binds is
                        // a possible binding of the caller, with its site as
                        // evidence for ambiguity diagnostics.
                        if actual.placement == ActualPlacement::Unidentified {
                            for (name, site, competitor) in scope.bindings.sites() {
                                self.record_sites(name.clone(), site, competitor);
                            }
                        }
                        self.records.eager_bindings.insert(range, scope.bindings);
                    }
                    returned
                },

                // Calls like `reactive()`. Its body runs at an unknown
                // later time, so it's a child scope scanned when the walk
                // enters it. Record the names it inherits for its callee
                // resolution, same as a function body.
                (EvalEnv::Nested, EvalTiming::Lazy) => {
                    self.record_enclosing_flow(value.syntax());
                    None
                },
            },
        }
    }

    /// Forward a disputed return to the enclosing target unless the body's
    /// environment is unidentified. In that case [`Self::scan_call_arguments()`]
    /// must first invalidate the values the body may have overwritten.
    fn pass_on_return(
        &mut self,
        returned: Option<ScanPredecessor>,
        actual: &Actual,
    ) -> Option<ScanPredecessor> {
        let returned = returned?;
        if actual.placement == ActualPlacement::Unidentified {
            return Some(returned);
        }
        self.forward_return(returned);
        None
    }

    /// Send a copy of the returns from a disputed argument to the enclosing
    /// target. The scan doesn't keep the values the copied paths return, so
    /// the helper being evaluated returns an unknown value on them.
    fn forward_return(&mut self, returned: ScanPredecessor) {
        self.include_returned_value(FlowValue::unknown());
        LoopVisitor::<Scan>::forward_return(self, returned);
    }

    /// Whether a value returned here reaches the return target of the
    /// helper being evaluated. An isolated region such as a hook replaces
    /// the target without opening one, and a nested target sets the values
    /// aside (see `open_return_target()`).
    pub(super) fn collects_returned_values(&mut self) -> bool {
        self.scan.returned_values.is_some() &&
            !self.scan.cursor.dead &&
            LoopVisitor::<Scan>::has_return_target(self)
    }

    pub(super) fn include_returned_value(&mut self, value: FlowValue) {
        if !self.collects_returned_values() {
            return;
        }
        if let Some(returned) = &mut self.scan.returned_values {
            returned.include(value);
        }
    }

    /// For a call, use its visit's result so its effects run only once.
    /// Read an identifier at its visit too. In `h(g(), p)` and
    /// `p |> h(g(), y = _)`, `p` sees what `g()` writes.
    /// Read any other argument, such as a constant or a function literal,
    /// at the start of the call.
    ///
    /// In `source(h(function() ...))` the argument's writes are delayed,
    /// but the literal still captures the caller's frame. If invoked, its
    /// body runs under that frame. In contrast, an assignment identifies
    /// a literal only in an ordered frame (see `assignment_value()`).
    pub(in crate::semantic_index::builder) fn read_actual(
        &mut self,
        value: &AnyRExpression,
    ) -> ActualValue {
        match strip_parentheses(value.clone()) {
            value if evaluated_call(&value).is_some() => {
                ActualValue::Visited(value.syntax().text_trimmed_range())
            },
            AnyRExpression::RIdentifier(identifier) => {
                ActualValue::VisitedName(identifier.syntax().text_trimmed_range())
            },
            AnyRExpression::RFunctionDefinition(function) => {
                ActualValue::Read(FlowValue::Function(KnownFunction {
                    range: function.syntax().text_trimmed_range(),
                    frame: self.scan.bound_so_far.current_frame(),
                }))
            },
            value => ActualValue::Read(self.assignment_value(&value)),
        }
    }

    /// The value of `actual`. An actual the arguments didn't visit as an
    /// operand, because it may not run at the call, gives an unknown value.
    /// An identifier's read counts here, where its value is used.
    pub(in crate::semantic_index::builder) fn take_actual(
        &mut self,
        actual: ActualValue,
        operands: &mut VisitedOperands,
    ) -> FlowValue {
        let range = match actual {
            ActualValue::Read(value) => return value,
            ActualValue::Visited(range) => {
                return operands.take(range).unwrap_or_else(FlowValue::unknown);
            },
            ActualValue::VisitedName(range) => range,
        };
        let value = operands.take(range).unwrap_or_else(FlowValue::unknown);
        #[cfg(feature = "testing")]
        if let FlowValue::Static(data) = &value {
            ScanBindings::new(self).record_static_read(range, data.value());
        }
        value
    }

    /// Inside a possible argument, even a return that [`Self::pass_on_return()`]
    /// defers must count as a transfer so the unforced path survives.
    fn pass_on_argument_return(
        &mut self,
        returned: Option<ScanPredecessor>,
        actual: &Actual,
    ) -> Option<ScanPredecessor> {
        let deferred = self.pass_on_return(returned, actual);
        if deferred.is_some() {
            LoopVisitor::<Scan>::defer_forward(self);
        }
        deferred
    }
}

/// Whether the enclosing call can read `operand`'s value from its visit.
/// This applies to identifiers and calls, including native pipes that
/// [`evaluated_call()`] recognizes. Strip surrounding parentheses before
/// the check. For a pipe, the key in [`VisitedOperands`] is the range of
/// the whole pipe.
pub(super) fn is_visited_operand(operand: &AnyRExpression) -> bool {
    matches!(operand, AnyRExpression::RIdentifier(_)) || evaluated_call(operand).is_some()
}

/// The treatment of `quoted`'s arguments when an enclosing `eval()` runs
/// `block`, the expression `quoted` returns, in the caller's frame. The
/// other arguments are ordinary.
pub(in crate::semantic_index::builder) fn evaluated_block_arguments(
    quoted: &RCall,
    block: TextRange,
) -> Vec<ArgumentEffect> {
    CallView::from_call(quoted)
        .arguments()
        .map(|supplied| {
            let is_block = supplied
                .expression()
                .is_some_and(|value| value.syntax().text_trimmed_range() == block);
            ArgumentEffect {
                uncertain: false,
                delayed_value: false,
                effect: is_block.then_some(ResolvedArgumentEffect::EvalQ {
                    env: EvalEnv::Current,
                    timing: EvalTiming::Eager,
                }),
                elsewhere: false,
                unplaced: false,
                order: ArgumentOrder::Written,
                competitor_catches_return: false,
                also_captured: false,
            }
        })
        .collect()
}

/// Argument values for one call's effects and helper entry, keyed by the
/// operand's range without surrounding parentheses (see
/// [`is_visited_operand()`]). Each value comes from the argument's visit.
/// Discard the set with the enclosing call so a later visit to the same
/// syntax can't reuse an earlier result.
#[derive(Default)]
pub(in crate::semantic_index::builder) struct VisitedOperands(FxHashMap<TextRange, FlowValue>);

impl VisitedOperands {
    fn insert(&mut self, range: TextRange, value: FlowValue) {
        self.0.insert(range, value);
    }

    pub(super) fn take(&mut self, range: TextRange) -> Option<FlowValue> {
        self.0.remove(&range)
    }

    pub(super) fn get(&self, range: TextRange) -> Option<&FlowValue> {
        self.0.get(&range)
    }
}

/// An argument's value at the start of the call, or the site of a call or
/// identifier whose visit supplies the value.
pub(in crate::semantic_index::builder) enum ActualValue {
    Read(FlowValue),
    /// A call, matched by its range without parentheses.
    Visited(TextRange),
    /// An identifier, matched by its range without parentheses. Taking
    /// its value records the read (see `take_actual()`).
    VisitedName(TextRange),
}

impl ActualValue {
    pub(in crate::semantic_index::builder) fn visited(&self) -> Option<TextRange> {
        match self {
            Self::Read(_) => None,
            Self::Visited(range) | Self::VisitedName(range) => Some(*range),
        }
    }
}
