//! One call, from its head to its result.

use std::borrow::Cow;

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::call::CallView;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RCallExt;
use rustc_hash::FxHashSet;
use smallvec::smallvec;

use super::arguments::is_visited_operand;
use super::arguments::ActualValue;
use super::arguments::VisitedOperands;
use super::flow::names_unknown_binding;
use super::flow::FlowValue;
use super::flow::ScanEnv;
use super::flow::WrittenScope;
use super::ScanOrder;
use crate::declaration::Declaration;
use crate::effects::AssignWrite;
use crate::effects::CallContext;
use crate::effects::CallEnv;
use crate::effects::CalleeResolution;
use crate::effects::Effects;
use crate::effects::FrameReads;
use crate::effects::JoinedUses;
use crate::effects::Lookups;
use crate::effects::ReturnedOperand;
use crate::effects::ScopeContext;
use crate::effects::SelectedEnv;
use crate::effects::StaticValue;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::semantic_index::builder::control::LoopVisitor;
use crate::semantic_index::builder::control::Scan;
use crate::semantic_index::builder::control::Transfer;
use crate::semantic_index::builder::effects_resolve::CallEffects;
use crate::semantic_index::builder::effects_resolve::EffectSelection;
use crate::semantic_index::builder::effects_resolve::EvaluatedExpr;
use crate::semantic_index::builder::head::function_head;
use crate::semantic_index::builder::head::CallHead;
use crate::semantic_index::builder::invocation::HelperEffect;
use crate::semantic_index::builder::records::consumes_effects;
use crate::semantic_index::builder::records::AttachedPackage;
use crate::semantic_index::builder::records::PublishedLookup;
use crate::semantic_index::builder::written_names::frame_writes;
use crate::semantic_index::builder::written_names::insert_call_writes;
use crate::semantic_index::builder::SemanticIndexBuilder;
use crate::semantic_index::CalleeKind;
use crate::semantic_index::PathCoverage;
use crate::semantic_index::UseKind;
#[cfg(feature = "testing")]
use crate::value::Value;
use crate::value_eval::with_evaluated_call;
use crate::value_eval::Produced;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Scan the call that `expr` stands for ([`with_evaluated_call()`]), or return
    /// `None` without scanning if it isn't one.
    pub(super) fn scan_evaluated_call(
        &mut self,
        expr: &AnyRExpression,
        target: ResultUse,
    ) -> Option<FlowValue> {
        with_evaluated_call(expr, |call| self.scan_call(call, target))
    }

    /// R chooses the function before an argument can rebind it. That choice
    /// determines both the effects and the result. A declared result folds
    /// after all arguments have been scanned. It reads each call or
    /// identifier argument from its visit. So effects that run after an
    /// operand's visit, including those of a later argument, can't change
    /// the answer for that earlier operand, and the fold never resolves an
    /// operand's call head again after a helper entered there has run. The
    /// writes of an earlier sibling do reach a later read: in `h(g(), p)`,
    /// `p` sees what `g()` writes. Any other argument with a static value
    /// is a literal.
    ///
    /// Plan helper entry at the call head, which fixes the helper and the
    /// frame of a function literal argument. An argument that is a call or
    /// an identifier supplies its value at its own visit instead, after
    /// earlier arguments in call order (see `scan_call_arguments()`).
    pub(super) fn scan_call(&mut self, call: &RCall, target: ResultUse) -> FlowValue {
        let head = match call.function() {
            Ok(func) => {
                let head = function_head(func.clone());
                if matches!(head, CallHead::Bare {
                    kind: UseKind::Function,
                    ..
                }) {
                    self.record_attach_candidates(func.syntax().text_trimmed_range());
                } else {
                    self.scan_expression(&func);
                }
                head
            },
            Err(_) => CallHead::Dynamic,
        };
        let mut resolution = self.resolve_head(&head, Some(call));
        // In `p(x) <- v`, R looks up `p<-`, not `p`. Recording a skip
        // for `p` could wrongly link the local `p` to an outer function.
        if !matches!(target, ResultUse::Replaced) {
            self.record_skipped_scope(&head, resolution.skipped_scope);
        }
        self.observe_call(call, &resolution);
        let mut lookup_sites = Vec::new();
        let effects =
            self.match_with_observations(call, &head, &mut resolution, &mut lookup_sites, target);
        let plan = self.plan_helper_entry(call, &head, &resolution, target);
        let enters = plan.enters();
        let mut visited = plan.visited_actuals();
        if target.is_used() {
            visited.extend(folded_operands(call, &resolution));
        }
        let (mut operands, consumes_effects) =
            self.scan_call_effects(call, effects, &lookup_sites, visited, enters);
        if consumes_effects {
            self.record_effect_dependency(call, &head, &resolution);
        }

        // `` `<-`(p, v) `` writes `p` like `p <- v`, but the scan
        // records no definition for it. Invalidate the target's value
        // without treating it as definitely bound.
        if head.assignment_operator().is_some() {
            self.invalidate_target(call.argument_value(0).as_ref());
        }

        let result = self.evaluate_helper(call, plan, &mut operands);

        let stored = self.can_store_result(target);
        if !stored && !matches!(target, ResultUse::Operand) {
            return FlowValue::unknown();
        }
        let value = match result {
            Some(result) => result,
            None => self.call_result(call, &resolution, &operands),
        };
        if stored {
            return value;
        }
        // A static probe that defers to this visit publishes no lookups.
        // Keep the operand's dependencies even when scan order or
        // reachability rules out keeping its value.
        FlowValue::Other(CalleeKind::Unknown, value.into_lookups())
    }

    /// Helper evaluations, the body's own scan and loop iterations can all
    /// visit the same call head. Keep only the outermost skip because lookup
    /// must pass every intervening scope to get there.
    ///
    /// Record skips separately from [`Self::observe_call()`], which records
    /// no callees for calls without arguments such as `p()`.
    fn record_skipped_scope(&mut self, head: &CallHead, skipped: Option<WrittenScope>) {
        let CallHead::Bare {
            kind: UseKind::Function,
            range,
            ..
        } = head
        else {
            return;
        };
        let Some(skipped) = skipped else {
            return;
        };
        if self.scan.cursor.dead {
            return;
        }
        self.scan
            .skipped_heads
            .entry(*range)
            .and_modify(|scope| *scope = scope.outermost(skipped))
            .or_insert(skipped);
    }

    /// Match `call` with the callees of `resolution`. If helper evaluations
    /// reached this call before the body's own scan, that scan also matches
    /// the callees they observed. The argument lookups recorded for the walk
    /// and the returned effects use the same callees.
    ///
    /// An active evaluation adds observations but doesn't read them, since a
    /// callee that another evaluation selected isn't an alternative to its
    /// own.
    ///
    /// `lookup_sites` receives the sites of the recorded argument lookups, for
    /// `scan_call_arguments()`. The caller holds them while it scans the
    /// arguments. Returning them together with `CallEffects` would use more
    /// stack at each level of nested calls.
    ///
    /// An observed attach witness explains `resolution`'s attach dispute
    /// only if it supplies an alternative the dispute keeps. The caller goes
    /// on using the `resolution` that the witnesses changed.
    ///
    /// Matching borrows the whole builder, so take the observations out of
    /// `observed_calls` first. Put them back before returning, because
    /// `scan_observed_imports()` reads them and a loop can scan the call
    /// again.
    ///
    /// In `source(p) <- v`, R calls `` `source<-`() ``, not `source()`.
    /// Oak treats the arguments as ordinary and still checks for possible
    /// writes to unknown names. It doesn't record the getter's argument
    /// lookups. For example, `lapply(x, "f") <- v` doesn't call `lapply()`,
    /// so its declaration doesn't establish a lookup of `f`.
    fn match_with_observations(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &mut CalleeResolution,
        lookup_sites: &mut Vec<TextRange>,
        target: ResultUse,
    ) -> CallEffects {
        let range = call.syntax().text_trimmed_range();
        let observed = if self.scan.invocation.is_some() {
            None
        } else {
            self.scan.observed_calls.remove(&range)
        };
        for attach in observed.iter().flat_map(|observed| &observed.witnesses) {
            resolution.explain_attach_dispute(attach);
        }

        let (uses, frame_reads) = self.join_argument_uses(call, resolution, observed.as_ref());
        let effects = if matches!(target, ResultUse::Replaced) {
            CallEffects {
                continuation: resolution.continuation,
                unknown_write: self.may_write_unknown_names(call, head, resolution, &uses),
                ..CallEffects::default()
            }
        } else {
            *lookup_sites = self.record_argument_lookups(call, resolution, &uses, frame_reads);
            self.resolve_effects(call, head, resolution, &uses, observed.as_ref())
        };

        if let Some(observed) = observed {
            self.scan.observed_calls.insert(range, observed);
        }
        effects
    }

    /// Record the function lookups the callee's candidates add at the
    /// arguments, for the walk to publish at the same flow position as the
    /// argument's ordinary use. An undecodable string names nothing. Return
    /// the sites of the recorded lookups.
    fn record_argument_lookups(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
        uses: &JoinedUses,
        frame_reads: FrameReads,
    ) -> Vec<TextRange> {
        let lookups: Vec<_> = uses
            .published()
            .filter_map(|(usage, possible)| match CallHead::from(usage.clone()) {
                CallHead::Bare { name, range, .. } => Some(PublishedLookup {
                    name: name.to_string(),
                    site: range,
                    possible,
                }),
                CallHead::Qualified { .. } | CallHead::Undecodable | CallHead::Dynamic => None,
            })
            .collect();
        if lookups.is_empty() {
            return Vec::new();
        }
        let sites = lookups.iter().map(|lookup| lookup.site).collect();
        let entry = self
            .records
            .call_records
            .entry(call.syntax().text_trimmed_range())
            .or_default();
        entry.lookups = lookups;
        entry.frame_reads = frame_reads;
        entry.continuation = resolution.continuation;
        sites
    }

    /// A declared result reads the values that `operands` holds for the
    /// call's arguments (see `folded_operands()`).
    fn call_result(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
        operands: &VisitedOperands,
    ) -> FlowValue {
        let frame = self.scan.bound_so_far.current_frame();
        let mut bindings = ScanBindings {
            builder: self,
            visited: Some(operands),
        };
        let mut ctx = CallContext::new(&mut bindings);
        if let Some(result) = ctx.produced_environment(call, resolution) {
            let lookups = ctx.into_lookups();
            return match result {
                Produced::Environment(CallEnv::Caller) => {
                    FlowValue::Environment(ScanEnv::Frame(frame), lookups)
                },
                Produced::Environment(CallEnv::Global) => {
                    FlowValue::Environment(ScanEnv::Global, lookups)
                },
                Produced::Environment(CallEnv::NewUnderCaller | CallEnv::Unknown) => {
                    FlowValue::Other(CalleeKind::NonFunction, lookups)
                },
                Produced::Unsettled => FlowValue::Other(CalleeKind::Unknown, lookups),
            };
        }
        let value = ctx.static_call_value(call, resolution);
        StaticValue::from_evaluation(value, ctx.into_lookups()).into()
    }

    /// Apply the effects and record the decisions for the walk to reuse.
    ///
    /// `visited` identifies the calls and identifiers that supply helper
    /// formals by their ranges without surrounding parentheses. Deferred
    /// source paths and `return()` values can use the same mechanism. Visit
    /// these operands once in call order so reading their results doesn't
    /// repeat their effects, and so each reads the writes of the arguments
    /// before it. Return the results left for this call's helper
    /// entry, and whether the call consumed its callee's effects (see
    /// [`consumes_effects()`]).
    ///
    /// If the call `enters` a helper, `evaluate_helper()` adds the imports
    /// observed at the call once the helper has run.
    fn scan_call_effects(
        &mut self,
        call: &RCall,
        effects: CallEffects,
        lookup_sites: &[TextRange],
        mut visited: FxHashSet<TextRange>,
        enters: bool,
    ) -> (VisitedOperands, bool) {
        let CallEffects {
            effects:
                Effects {
                    arguments: arg_effects,
                    attach,
                    source,
                    assign,
                },
            evaluated_expr,
            selected_source,
            dynamic_attach,
            attach_candidates,
            mut unknown_write,
            selection,
            target_lookups,
            continuation,
            return_early,
            transfers_control,
            deferred_source,
            returned,
            deferred_competitor,
        } = effects;
        if source.is_some() || deferred_source.is_some() || attach.is_some() || transfers_control {
            let record = self
                .records
                .call_records
                .entry(call.syntax().text_trimmed_range())
                .or_default();
            record.continuation = continuation;
            record.transfers_control = transfers_control;
        }
        // A placed `eval(quote(...))` returns before ordinary call effects.
        if !self.scan.cursor.dead {
            self.scan.import_dependent_write |= target_lookups;
        }
        let quoted_writes = match evaluated_expr {
            Some(EvaluatedExpr::InCaller {
                quoted,
                skipped,
                expr,
                argument,
            }) => {
                // Scanning `expr` in place bypasses `scan_call()` for
                // `quote(expr)`, so we record the skip for `quote` here.
                if let Ok(head) = quoted.function() {
                    self.record_skipped_scope(&function_head(head), skipped);
                }
                self.scan_evaluated_in_caller(call, &quoted, &expr, argument);
                return (
                    VisitedOperands::default(),
                    consumes_effects(false, &[], transfers_control),
                );
            },
            Some(EvaluatedExpr::Possible { writes, unplaced }) => {
                if unplaced {
                    self.note_unplaced_writes(&writes);
                }
                Some(writes)
            },
            None => None,
        };

        // As for helper formals, only a call or an identifier needs its
        // argument visit to supply the return value. The visit gives the
        // call's result or the identifier's value after earlier argument
        // visits (see `read_actual()`).
        let returned = (return_early && self.collects_returned_values()).then(|| match returned {
            Some(ReturnedOperand::Supplied(value)) => self.read_actual(&value),
            Some(ReturnedOperand::Value(value)) => {
                ActualValue::Read(FlowValue::Static(StaticValue::without_lookups(value)))
            },
            Some(ReturnedOperand::Unknown) | None => ActualValue::Read(FlowValue::unknown()),
        });
        visited.extend(returned.as_ref().and_then(ActualValue::visited));
        visited.extend(
            deferred_source
                .as_ref()
                .map(|deferred| deferred.operand.syntax().text_trimmed_range()),
        );

        // Eager argument bodies must not see the enclosing call's attach,
        // source, or assign effects. For example, `local()` in
        // `assign("local", local({ ... }))` resolves before the new binding.
        let enclosing = self.scan.visit.enclosing_selection;
        let effect_selection = selection.max(enclosing);
        let mut operands =
            self.scan_call_arguments(call, arg_effects, selection, &visited, lookup_sites);

        let source = match (source, deferred_source) {
            (Some(source), _) => Some(source),
            (None, Some(deferred)) => {
                let resolved =
                    self.resolve_deferred_source(deferred, deferred_competitor, &mut operands);
                unknown_write |= resolved.is_none();
                resolved
            },
            (None, None) => None,
        };
        let dynamic_source = selected_source && source.is_none();

        let assigned_name = match assign {
            Some(AssignWrite {
                name,
                binding,
                target,
            }) => {
                self.note_assign_target(name.as_deref(), target);
                // Keep the assignment-site marker even when the call cannot
                // publish a binding. The walk uses it for navigation within
                // the dead code.
                if let Some(binding) = binding {
                    let range = call.syntax().text_trimmed_range();
                    self.record_assignments(
                        range,
                        vec![binding],
                        selection == EffectSelection::Disputed,
                    );
                }
                name
            },
            None => None,
        };

        // An unfixed callee may be rebound on a later iteration, so like a
        // disputed one it leaves the code after the call reachable.
        let transfer = return_early.then_some(match selection {
            EffectSelection::Settled => Transfer::Certain,
            EffectSelection::Unfixed | EffectSelection::Disputed => Transfer::Possible,
        });
        if transfer.is_some() {
            self.records
                .call_records
                .entry(call.syntax().text_trimmed_range())
                .or_default()
                .return_early = transfer;
        }

        // The arguments can end the path after the call was matched as live.
        // Its attach and source don't apply, but its transfer still counts.
        if self.scan.cursor.dead {
            return (operands, consumes_effects(false, &[], transfers_control));
        }

        self.records.has_dynamic_source |= dynamic_source;
        self.records.has_dynamic_attach |= dynamic_attach;
        if dynamic_attach && attach.is_none() {
            self.scan.attached_so_far.invalidate_order();
            // Not attached, but each candidate may supply a later callee:
            // `library(magrittr, character.only = flag)` may make a later
            // `%<>%` rebind its target.
            let call_range = call.syntax().text_trimmed_range();
            for package in attach_candidates {
                let occurrence = self.record_attach(&package, call_range, None);
                self.scan.slotless_candidates.insert(occurrence);
            }
        }

        // Relative to paths reaching this call; structural joins account for
        // skipped arms separately. Selecting a handler (even a qualified one)
        // does not prove that the enclosing actual executed as indexed.
        let attached = attach.is_some();
        if let Some(package) = attach {
            let call_range = call.syntax().text_trimmed_range();
            if !self.resolver.package_exists(&package) {
                self.record_uninstalled_package(package.clone(), call_range);
            }
            let coverage = (!dynamic_attach && effect_selection != EffectSelection::Disputed)
                .then_some(PathCoverage::Full);
            let occurrence = self.record_attach(&package, call_range, coverage);
            let attach = AttachedPackage {
                package: package.into_boxed_str(),
                occurrence,
            };
            self.record_helper_effect(|| HelperEffect::Attach(smallvec![attach.clone()]));
            self.records
                .call_records
                .entry(call_range)
                .or_default()
                .attach = Some((attach, coverage));
        }

        let range = call.syntax().text_trimmed_range();
        // Source imports additionally establish bindings and values. Keep
        // earlier bindings if the callee is uncertain, as it can be in
        // a loop or an unidentified frame. In `delayedAssign("x", source("a.R"))`,
        // even a known `source()` may run later or never, so its imports
        // are only possible writes.
        let coverage = (effect_selection == EffectSelection::Settled &&
            !self.scan.visit.in_delayed_value)
            .then_some(PathCoverage::Full);
        let sourced = source.map(|source| self.scan_sources(source, range, coverage));
        let files = sourced.as_ref().map_or(&[][..], |sourced| &sourced.files);
        let unresolved_source = files.iter().any(|file| file.target.is_none());
        let consumes_effects = consumes_effects(attached, files, transfers_control);
        if !enters {
            self.scan_observed_imports(range, sourced.as_ref(), None);
        }
        if let Some(sourced) = sourced {
            // The walk applies a helper evaluation's effects at the outer
            // call and never sees the evaluation's own call records.
            if self.scan.invocation.is_some() {
                self.record_invocation_source(range, sourced);
            } else {
                let record = self.records.call_records.entry(range).or_default();
                record.destination = Some(sourced.destination);
                record.source = sourced.files;
                record.operation_input = sourced.input;
                record.single_file = sourced.single_file;
            }
        }

        // A failed handler may still have identifiable targets (for example,
        // a literal assign target in an explicit environment, or a name
        // static evaluation found). Treat these as possible writes, without
        // guessing which other names changed.
        if unknown_write {
            // Arguments were already scanned with their evaluation rules.
            // In particular, a write inside base::quote() did not run.
            let mut writes = NameSet::default();
            insert_call_writes(&mut writes, call, &self.resolver);
            if let Some(name) = &assigned_name {
                writes.insert(name);
            }
            self.invalidate_writes(&writes);
        }
        // A file the scan can't resolve may write any name to the global
        // environment, whichever frame it runs in.
        if dynamic_source || unresolved_source {
            self.note_global_write(None);
        }
        if unknown_write || unresolved_source {
            log::trace!(
                "Unresolved effect at {:?}: keeping bindings except for named writes",
                call.syntax().text_trimmed_range()
            );
            self.unknown_write();
        }
        if let Some(writes) = quoted_writes {
            self.invalidate_writes(&writes);
        }
        // The returned state must include writes by the arguments and
        // the call itself.
        if let Some(transfer) = transfer {
            if let Some(value) = returned {
                let value = self.take_actual(value, &mut operands);
                self.include_returned_value(value);
            }
            LoopVisitor::<Scan>::return_early(self, transfer);
        }
        (operands, consumes_effects)
    }
}

/// The calls and identifiers among `call`'s arguments, by their ranges
/// without parentheses, when the selected callee declares a result that
/// folds its arguments. Their visits supply the values the fold reads
/// (see [`ScopeContext::visited_operand()`]).
fn folded_operands(call: &RCall, resolution: &CalleeResolution) -> Vec<TextRange> {
    if !resolution.handler().is_some_and(Declaration::has_value) {
        return Vec::new();
    }
    CallView::from_call(call)
        .expressions()
        .map(strip_parentheses)
        .filter(is_visited_operand)
        .map(|value| value.syntax().text_trimmed_range())
        .collect()
}

/// Backs a [`CallContext`]'s [`ScopeContext`] with live scan state. Resolving
/// a nested callee may mutate the imports cache, so this holds the builder
/// mutably.
///
/// [`CallContext`]: crate::effects::CallContext
pub(in crate::semantic_index::builder) struct ScanBindings<'a, R: ImportsResolver> {
    pub(super) builder: &'a mut SemanticIndexBuilder<R>,
    /// The argument values of the call whose declared result is folded,
    /// if any (see [`ScopeContext::visited_operand()`]).
    pub(super) visited: Option<&'a VisitedOperands>,
}

impl<'a, R: ImportsResolver> ScanBindings<'a, R> {
    pub(in crate::semantic_index::builder) fn new(
        builder: &'a mut SemanticIndexBuilder<R>,
    ) -> Self {
        Self {
            builder,
            visited: None,
        }
    }
}

impl<R: ImportsResolver> ScopeContext for ScanBindings<'_, R> {
    fn is_bound(&self, name: &str, inherits: bool) -> bool {
        if inherits {
            // The scan's `bound_so_far` carries the current scope's bindings plus
            // the inherited eager environment seeded at `begin_scan`, so it's
            // the lexical answer.
            return self.builder.scan.bound_so_far.is_bound(name);
        }
        self.builder.scan_scope_binds(name)
    }

    fn is_global(&self) -> bool {
        self.builder.scan_scope_is_global()
    }

    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        self.builder.resolve_callee(call)
    }

    fn environment(&self, name: &str) -> Option<(SelectedEnv, Cow<'_, Lookups>)> {
        let scan = &self.builder.scan;
        if scan.visit.order != ScanOrder::AtSite || names_unknown_binding(name) {
            return None;
        }
        let (env, lookups) = match scan.bound_so_far.visible_value(name)? {
            Cow::Borrowed(FlowValue::Environment(env, lookups)) => (*env, Cow::Borrowed(lookups)),
            Cow::Owned(FlowValue::Environment(env, lookups)) => (env, Cow::Owned(lookups)),
            Cow::Borrowed(_) | Cow::Owned(_) => return None,
        };
        let selected = match env {
            ScanEnv::Frame(frame) if frame == scan.bound_so_far.current_frame() => {
                SelectedEnv::Caller
            },
            ScanEnv::Global => SelectedEnv::Global,
            ScanEnv::Frame(_) => return None,
        };
        Some((selected, lookups))
    }

    fn may_write(&self, expr: &AnyRExpression, name: &str) -> bool {
        // A sibling such as `source()` can replace the destination before
        // the reader forces it, even if its writes aren't visible here.
        let writes = frame_writes(expr, &self.builder.resolver);
        writes.is_incomplete() || writes.has_named_target(name)
    }

    fn static_value(&self, name: &str) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        let scan = &self.builder.scan;
        scan.bound_so_far.static_value(name, scan.visit.order)
    }

    /// `scan_call()` asks the arguments to visit each call or identifier
    /// that a declared result folds (see `folded_operands()`). An argument
    /// that didn't run at the call has no visit, so the fold is withheld.
    fn visited_operand(
        &self,
        operand: &AnyRExpression,
    ) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        let visited = self.visited?;
        if !is_visited_operand(operand) {
            return None;
        }
        let Some(value) = visited.get(operand.syntax().text_trimmed_range()) else {
            return Some(Err(Cow::Borrowed(Lookups::empty())));
        };
        Some(match value {
            FlowValue::Static(value) => Ok(Cow::Borrowed(value)),
            FlowValue::Other(_, lookups) | FlowValue::Environment(_, lookups) => {
                Err(Cow::Borrowed(lookups))
            },
            FlowValue::Function(_) => Err(Cow::Borrowed(Lookups::empty())),
        })
    }

    #[cfg(feature = "testing")]
    fn record_static_read(&mut self, range: TextRange, value: &Value) {
        self.builder
            .records
            .static_reads
            .push((range, value.clone()));
    }
}

/// What the expression around a call or branch does with its value.
#[derive(Clone, Copy)]
pub(in crate::semantic_index::builder) enum ResultUse<'a> {
    /// Nothing reads the value, as for a statement that isn't last.
    Discarded,
    /// An assignment binds the value to this name.
    Binding(&'a str),
    /// The value is the result of a helper body the scan is evaluating.
    Consumed,
    /// The value is a call's actual that an effect or a helper's formal
    /// reads (see `scan_call_effects()`).
    Operand,
    /// In `print(g())` the scan doesn't need the value of `g()`, but it
    /// still enters the helper for its effects, just as it would apply a
    /// direct `source()` in that argument.
    Argument,
    /// The call itself is the replacement target. In `f(x) <- v`, R calls
    /// `` `f<-`() ``, not `f()`. The scan visits the arguments as ordinary ones,
    /// without the declared effects of `f()` and without planning entry into
    /// it. Counting this as a refusal would make an enclosing helper's result
    /// unknown.
    Replaced,
}

impl ResultUse<'_> {
    pub(super) fn is_used(self) -> bool {
        !matches!(self, Self::Discarded | Self::Argument | Self::Replaced)
    }

    /// Whether `scan_operand()` makes the argument visit live, so that a
    /// helper called in it may be entered although the argument's own
    /// writes are delayed, as in a promise.
    pub(super) fn runs_at_call(self) -> bool {
        matches!(self, Self::Operand | Self::Argument)
    }
}
