//! Resolves the effects of calls and binding operators for the scan. The walk
//! applies the recorded effects to the index, in `walk/arguments.rs` for
//! arguments and in `walk/effects_apply.rs` for the rest.

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::call::evaluated_call;
use oak_core::call::CallView;
use oak_core::syntax_ext::strip_parentheses;

use super::control::LoopVisitor;
use super::control::Scan;
use super::head::named_head;
use super::invocation::evaluated_dependency;
use super::invocation::CallObservations;
use super::scan::evaluated_block_arguments;
use super::scan::BackEdge;
use super::scan::FlowState;
use super::scan::ScanBindings;
use super::scan::WrittenScope;
use super::written_names::frame_writes;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::declaration::Declaration;
use crate::effects::ArgumentEffect;
use crate::effects::ArgumentTreatment;
use crate::effects::ArgumentUse;
use crate::effects::AssignBinding;
use crate::effects::AssignWrite;
use crate::effects::AttachTarget;
use crate::effects::CallContext;
use crate::effects::CallEnv;
use crate::effects::CallMatch;
use crate::effects::CalleeCandidate;
use crate::effects::CalleeImport;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::DeclarationTable;
use crate::effects::DeferredSource;
use crate::effects::EffectSite;
use crate::effects::Effects;
use crate::effects::FrameReads;
use crate::effects::JoinedUses;
use crate::effects::LookupFrames;
use crate::effects::ObservedCallee;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::ReturnedOperand;
use crate::effects::SourcePlan;
use crate::name_set::NameSet;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::UseKind;

/// What the scan needs from a call's declaration.
#[derive(Default)]
pub(super) struct CallEffects {
    pub(super) effects: Effects,
    pub(super) continuation: CalleeContinuation,
    /// An unresolved path counts as a dynamic source only if the selected
    /// handler accepts the call and declares `Source`. A possible writer
    /// alone doesn't count.
    pub(super) selected_source: bool,
    pub(super) dynamic_attach: bool,
    /// Packages a dynamic attach may attach (see [`AttachTarget::Dynamic`]).
    pub(super) attach_candidates: Vec<String>,
    pub(super) evaluated_expr: Option<EvaluatedExpr>,
    /// Some write targets could not be named. See `unknown_write()`.
    pub(super) unknown_write: bool,
    pub(super) selection: EffectSelection,
    /// A source path, assigned name or evaluation frame depends on imports,
    /// as in `assign(c("p"), v)` or `evalq(p <- v, environment())`. A
    /// sourcing file may resolve those callees differently.
    pub(super) target_lookups: bool,
    /// The selected handler accepts the call and declares `ReturnEarly()`.
    /// `selection` determines whether the transfer is certain or possible.
    /// The walk replays this match even in dead code or without a target.
    pub(super) return_early: bool,
    /// Only a live call with a return target can make control flow depend
    /// on the selected handler's `ReturnEarly()` (see [`transfers_at()`]).
    pub(super) transfers_control: bool,
    /// When the path is a call, reuse its result from the argument scan
    /// so resolving the path doesn't repeat the call's effects.
    pub(super) deferred_source: Option<DeferredSource>,
    /// What the selected handler's `ReturnEarly()` returns at this call.
    pub(super) returned: Option<ReturnedOperand>,
    /// A competing local binding that warrants a warning only if
    /// `deferred_source` resolves to a path. No other effect of the call
    /// justifies reporting it (see `resolve_deferred_source()`).
    pub(super) deferred_competitor: Option<LocalCompetitor>,
}

/// A local binding that may supply a bare call's callee in place of the
/// one its lookup chose (see `CalleeResolution::local_competitor`).
pub(super) struct LocalCompetitor {
    pub(super) name: String,
    pub(super) kind: UseKind,
    pub(super) call_range: TextRange,
    pub(super) site: EffectSite,
}

impl CallEffects {
    /// A disputed attach, source or write warns only for an identified
    /// target: a static package or an attach candidate, a recorded source
    /// path, or a name written by a placed or possible assignment or by a
    /// recovered expression. Dynamic flags and an incomplete write summary
    /// alone do not count. `resolve_operator_assign()` applies the same rule
    /// to a binding operator's left operand.
    fn has_identified_target(&self) -> bool {
        let source = self
            .effects
            .source
            .as_ref()
            .is_some_and(|source| !source.paths.is_empty());
        let evaluated_write = matches!(
            &self.evaluated_expr,
            Some(EvaluatedExpr::Possible { writes, .. }) if writes.names().next().is_some()
        );
        self.effects.attach.is_some() ||
            !self.attach_candidates.is_empty() ||
            source ||
            self.effects
                .assign
                .as_ref()
                .is_some_and(|write| write.name.is_some()) ||
            evaluated_write
    }
}

/// How far to trust the selected declaration. The strongest restriction from
/// an enclosing eager actual also applies to the calls indexed inside it.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
// Ordered from least to most restrictive for nesting (`max`).
pub(super) enum EffectSelection {
    #[default]
    Settled,
    /// Value lookup cannot fix the callee (e.g. on a later loop iteration).
    /// This alone does not change ordinary attach indexing.
    Unfixed,
    /// A competing package or local binding can change this call.
    /// Do not publish even a direct attach as certain.
    Disputed,
}

/// How the scan should treat the syntax returned by a directly nested call.
pub(super) enum EvaluatedExpr {
    /// Scan `expr` at `argument` and have the walk index it in the caller's
    /// scope. In `eval(quote(x))`, `quoted` is `quote(x)` and `expr` is `x`.
    /// `skipped` is the outermost scope, if any, where lookup of `quote()`
    /// skipped a non-function.
    InCaller {
        quoted: RCall,
        skipped: Option<WrittenScope>,
        expr: AnyRExpression,
        argument: TextRange,
    },
    /// Invalidate just the names the expression could write. With
    /// `unplaced`, the expression may run in an environment the scan can't
    /// name, so these writes are unplaced (see `WriteKinds::UNPLACED`).
    Possible { writes: NameSet, unplaced: bool },
}

pub(super) struct DeferredCall {
    name: String,
    kind: UseKind,
    range: TextRange,
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Join the uses the candidates for the callee add at `call`'s
    /// arguments. Where a candidate looks a name up is read like the
    /// environments of other operations, at the call. Also return the
    /// environment arguments read, for the inherited-shadow check.
    ///
    /// Include observed callees as additional candidates, but read their
    /// environment arguments at the written call. A lookup supplied only by
    /// an observed callee is possible, not definite. Repeating an existing
    /// candidate doesn't change its lookup.
    pub(super) fn join_argument_uses(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
        observed: Option<&CallObservations>,
    ) -> (JoinedUses, FrameReads) {
        let is_global = self.scan_scope_is_global();
        let mut bindings = ScanBindings::new(self);
        let mut ctx = CallContext::new(&mut bindings);
        let mut frames = LookupFrames::scan(&mut ctx, is_global);
        let callees = observed
            .into_iter()
            .flat_map(|observed| &observed.callees)
            .flat_map(ObservedCallee::declarations);
        let uses = JoinedUses::new(
            call,
            resolution
                .candidates()
                .map(|candidate| candidate.declaration())
                .chain(callees),
            &mut frames,
        );
        let reads = frames.into_reads();
        let imports = ctx.into_callee_imports();
        self.record_callee_imports(imports);
        (uses, reads)
    }

    /// Resolve `call`'s effects, including whether it may write unknown names
    /// or call a function other than the one the declaration describes.
    /// A possible writer can invalidate a value but cannot establish a binding.
    pub(super) fn resolve_effects(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
        uses: &JoinedUses,
        observed: Option<&CallObservations>,
    ) -> CallEffects {
        let is_global = self.scan_scope_is_global();
        let transfer_site = self.is_transfer_site();
        let selected = resolution
            .handler()
            .map(|declaration| CallMatch::new(declaration, call));
        let transfers = transfer_site && selected.as_ref().is_some_and(CallMatch::returns_early);
        if let Some(reason) = call_effect_ambiguity(
            call,
            resolution,
            is_global,
            self.resolver.declarations(),
            transfer_site,
            transfers,
        ) {
            if let CallHead::Bare { name, .. } = head {
                self.record_ambiguity(name, call.syntax().text_trimmed_range(), reason);
            }
        }
        let (mut effects, changes_arguments) =
            self.match_call_effects(call, head, resolution, uses, selected, transfers, observed);
        if let (CallHead::Bare { name, kind, .. }, Some(competitor)) =
            (head, resolution.local_competitor)
        {
            let call_range = call.syntax().text_trimmed_range();
            if changes_arguments || effects.has_identified_target() || effects.transfers_control {
                self.report_local_competitor(name, *kind, call_range, competitor);
            } else if effects.deferred_source.is_some() {
                effects.deferred_competitor = Some(LocalCompetitor {
                    name: name.to_string(),
                    kind: *kind,
                    call_range,
                    site: competitor,
                });
            }
        }
        effects
    }

    /// The effects resolved for this call and whether the handler changes
    /// argument placement compared with ordinary evaluation. `transfers`
    /// must describe the same match as `selected` at this call site.
    fn match_call_effects(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
        uses: &JoinedUses,
        selected: Option<CallMatch>,
        transfers: bool,
        observed: Option<&CallObservations>,
    ) -> (CallEffects, bool) {
        let mut selection = if resolution.disputed() || resolution.has_possible_attach() {
            EffectSelection::Disputed
        } else if resolution.call_is_disputed() {
            EffectSelection::Unfixed
        } else {
            EffectSelection::Settled
        };
        // Skipping a non-function to reach `return()` matters only if
        // the call can transfer control. A rejected call can't do so.
        let uses_skip = !resolution.skip_producers.is_empty() &&
            (transfers ||
                selected.as_ref().is_some_and(|matched| {
                    matched.declaration().has_effects_besides_return()
                }));
        let mut arguments = None;
        let mut argument_lookups = false;
        if let Some(matched) = &selected {
            let mut bindings = ScanBindings::new(self);
            let mut ctx = CallContext::new(&mut bindings);
            arguments = matched.argument_effects(&mut ctx);
            argument_lookups = ctx.uses_imported_frame();
            let imports = ctx.into_callee_imports();
            self.record_callee_imports(imports);
            if uses_skip && matched.is_rejected() {
                // A skip that selected this handler suppressed its arguments
                // even if another candidate would evaluate them.
                let captures_write = arguments
                    .as_deref()
                    .is_some_and(|args| self.changes_argument_index(call, args));
                self.consume_effect_skip(resolution, captures_write);
            }
        }
        // An undeclared call with no competing callee must not pay for
        // a join, including the context for the competitors' lookups.
        if selection != EffectSelection::Settled {
            let mut bindings = ScanBindings::new(self);
            let mut ctx = CallContext::new(&mut bindings);
            arguments = joined_arguments(
                call,
                resolution.candidates().skip(1),
                arguments,
                selected.as_ref().is_some_and(CallMatch::is_rejected),
                &mut ctx,
            );
            argument_lookups |= ctx.uses_imported_frame();
            let imports = ctx.into_callee_imports();
            argument_lookups |= !imports.is_empty();
            self.record_callee_imports(imports);
        }
        // Observations can change how arguments are treated and make the
        // call disputed, but they don't select a different effect handler.
        if let Some(observed) = observed.filter(|observed| !observed.callees.is_empty()) {
            let mut bindings = ScanBindings::new(self);
            let mut ctx = CallContext::new(&mut bindings);
            let matched = join_observed_treatments(call, arguments, &observed.callees, &mut ctx);
            argument_lookups |= ctx.uses_imported_frame();
            let imports = ctx.into_callee_imports();
            argument_lookups |= !imports.is_empty();
            self.record_callee_imports(imports);
            arguments = matched.arguments;
            if matched.disputed {
                selection = selection.max(EffectSelection::Disputed);
            }
            if let (CallHead::Bare { name, .. }, true) = (head, matched.conflicting) {
                self.record_ambiguity(
                    name,
                    call.syntax().text_trimmed_range(),
                    AmbiguityReason::ConflictingArgumentTreatment,
                );
            }
        }
        let Some(call_match) = selected else {
            let mut effects = CallEffects {
                continuation: resolution.continuation,
                unknown_write: self.may_write_unknown_names(call, head, resolution, uses),
                selection,
                target_lookups: argument_lookups,
                effects: Effects {
                    arguments,
                    ..Effects::default()
                },
                ..CallEffects::default()
            };
            if let Some(writer) = resolution.possible_writer() {
                let call_match = CallMatch::new(writer, call);
                let mut bindings = ScanBindings::new(self);
                let mut ctx = CallContext::new(&mut bindings);
                // The writer isn't selected, so it publishes no binding.
                effects.effects.assign = call_match.assign(&mut ctx).map(|write| AssignWrite {
                    binding: None,
                    ..write
                });
                // Disputed coverage lets the scan invalidate the sourced
                // file's writes without making its exports definite.
                match call_match.source_deferring_calls(&mut ctx) {
                    SourcePlan::Resolved(source) => effects.effects.source = Some(source),
                    SourcePlan::Deferred(deferred) => {
                        effects.deferred_source = Some(deferred);
                    },
                    SourcePlan::Unresolved => {},
                }
                let has_source =
                    effects.effects.source.is_some() || effects.deferred_source.is_some();
                effects.target_lookups |= has_source && ctx.uses_imported_frame();
                let imports = ctx.into_callee_imports();
                effects.target_lookups |= !imports.is_empty();
                self.record_callee_imports(imports);
                if has_source {
                    // Even if the path resolves, another candidate may call
                    // a writer passed as an argument and write other names.
                    effects.unknown_write =
                        writer.has_assign() || writer.has_eval() || self.passes_writer(call, uses);
                }
                // The scan doesn't read the writer's environment argument,
                // so the expression may run anywhere.
                effects.evaluated_expr = call_match
                    .eval_expr()
                    .cloned()
                    .and_then(|expr| self.resolve_evaluated_expr(expr, false, true));
            }
            return (effects, false);
        };
        let declaration = call_match.declaration();
        if call_match.is_rejected() {
            // The selected handler has no effect. Another candidate may
            // still accept the call and force its arguments.
            log::trace!(
                "Selected handler at {:?} rejects the arguments",
                call.syntax().text_trimmed_range()
            );
            let effects = CallEffects {
                effects: Effects {
                    arguments,
                    ..Effects::default()
                },
                selection,
                target_lookups: argument_lookups,
                ..CallEffects::default()
            };
            return (effects, false);
        }

        // When R may place the arguments differently than the match, a placed
        // source path or assigned name may be the wrong one, so these effects
        // are dropped and the call counts as an unknown write. The argument
        // effects are kept for the walk's scopes, but every argument counts
        // as evaluated elsewhere, so none reads or establishes values.
        let mut bindings = ScanBindings::new(self);
        let mut ctx = CallContext::new(&mut bindings);
        let misplaced = call_match.is_misplaced();
        let eval_env = call_match.eval_env(&mut ctx);
        let in_caller = eval_env == Some(CallEnv::Caller);
        let eval_lookups = in_caller && ctx.uses_imported_frame();
        let attach = call_match.attach(&mut ctx);
        let mut callee_imports = ctx.into_callee_imports();

        // Resolve the write targets in their own context to tell whether
        // they depend on import lookups.
        let mut ctx = CallContext::new(&mut bindings);
        let (source, deferred_source) = match call_match.source_deferring_calls(&mut ctx) {
            SourcePlan::Resolved(source) => (Some(source), None),
            SourcePlan::Deferred(deferred) => (None, Some(deferred)),
            SourcePlan::Unresolved => (None, None),
        };
        let selected_source = declaration.has_source();
        let unresolved_source = selected_source && source.is_none() && deferred_source.is_none();
        let assign = call_match.assign(&mut ctx);
        // A named write is reported to sourcing files even without a binding,
        // for example as a `<<-` target.
        let named_write = assign.as_ref().is_some_and(|write| write.name.is_some());
        let imported_frame = (source.is_some() || named_write) && ctx.uses_imported_frame();
        let target_imports = ctx.into_callee_imports();
        let target_lookups = imported_frame || !target_imports.is_empty();
        callee_imports.extend(target_imports);
        self.record_callee_imports(callee_imports);
        let changes_arguments = (resolution.local_competitor.is_some() || uses_skip) &&
            arguments
                .as_deref()
                .is_some_and(|args| self.changes_argument_index(call, args));
        let writer = declaration.writes_names() || declaration.has_eval();
        if uses_skip {
            // In `return <- c(1); return(NULL)`, lookup skips the local
            // binding only if `c(1)` is known not to be a function. That
            // can decide whether the enclosing function returns here.
            self.consume_effect_skip(resolution, writer || changes_arguments || transfers);
        }
        let (attach, dynamic_attach, attach_candidates) = match attach {
            None => (None, false, Vec::new()),
            Some(AttachTarget::Static(name)) => (Some(name), false, Vec::new()),
            Some(AttachTarget::Dynamic { candidates }) => {
                log::trace!(
                    "Dynamic package attach at {:?}: package name not statically determined (candidates: {candidates:?})",
                    call.syntax().text_trimmed_range()
                );
                (None, true, candidates)
            },
        };

        // A `source()` whose path is unknown may bind any name. An unplaced
        // assign effect, such as `assign(..., envir = e)`, may also overwrite
        // any tracked binding, and so may an expression evaluated in an
        // environment other than the caller's frame. A `source()` with known
        // paths is left to the scan, which knows whether each path resolved
        // (see `scan_call_effects()`).
        let unknown_write = misplaced ||
            (declaration.has_eval() && !in_caller) ||
            unresolved_source ||
            (declaration.has_assign() &&
                assign.as_ref().is_none_or(|write| write.binding.is_none()));

        let evaluated_expr = call_match.eval_expr().cloned().and_then(|expr| {
            self.resolve_evaluated_expr(
                expr,
                in_caller && selection == EffectSelection::Settled,
                eval_env == Some(CallEnv::Unknown),
            )
        });
        // `eval(expr, e)` only places code when it recovers the expression
        // to scan, as in `eval(quote(x <- 1), e)`.
        let eval_placement =
            eval_lookups && matches!(evaluated_expr, Some(EvaluatedExpr::InCaller { .. }));
        let effects = CallEffects {
            continuation: resolution.continuation,
            selected_source,
            dynamic_attach,
            attach_candidates,
            evaluated_expr,
            effects: Effects {
                arguments,
                attach,
                source,
                assign,
            },
            unknown_write,
            selection,
            target_lookups: target_lookups || argument_lookups || eval_placement,
            return_early: declaration.has_return_early(),
            transfers_control: transfers,
            deferred_source,
            returned: call_match.returned_operand(),
            deferred_competitor: None,
        };
        (effects, changes_arguments)
    }

    /// An early return can change control flow only at a reachable call
    /// inside a function or evaluated body. A script has no return target.
    fn is_transfer_site(&mut self) -> bool {
        !self.scan.cursor.dead && LoopVisitor::<Scan>::has_return_target(self)
    }

    pub(super) fn report_local_competitor(
        &mut self,
        name: &str,
        kind: UseKind,
        range: TextRange,
        competitor: EffectSite,
    ) {
        if let Some(binding_range) = competitor.witness() {
            self.record_conditional_shadow(name, range, binding_range);
            return;
        }
        if self.scan.cursor.dead {
            return;
        }
        for edge in &mut self.scan.back_edges {
            if edge.contains(range) && edge.reaches(name, &self.scan.bound_so_far) {
                edge.calls.push(DeferredCall {
                    name: name.to_string(),
                    kind,
                    range,
                });
            }
        }
    }

    pub(super) fn flush_loop_disputes(&mut self, edge: BackEdge, header: &FlowState) {
        for call in edge.calls {
            if let Some(binding_range) = header
                .lookup(&call.name, call.kind)
                .competitor
                .and_then(EffectSite::witness)
            {
                self.record_conditional_shadow(&call.name, call.range, binding_range);
            }
        }
    }

    fn record_conditional_shadow(
        &mut self,
        name: &str,
        range: TextRange,
        binding_range: TextRange,
    ) {
        self.record_ambiguity(name, range, AmbiguityReason::ConditionalShadow {
            binding_range,
        });
    }

    /// Compared with ordinary evaluation, does the handler introduce a
    /// scope or suppress a write in a supplied argument?
    fn changes_argument_index(&self, call: &RCall, arguments: &[ArgumentEffect]) -> bool {
        arguments
            .iter()
            .zip(CallView::from_call(call).arguments())
            .any(|(argument, supplied)| match &argument.effect {
                Some(ResolvedArgumentEffect::EvalQ { env, timing }) => {
                    (*env, *timing) != (EvalEnv::Current, EvalTiming::Eager)
                },
                Some(ResolvedArgumentEffect::Quote { .. }) => {
                    let Some(value) = supplied.expression() else {
                        return false;
                    };
                    let writes = frame_writes(&value, &self.resolver);
                    writes.names().next().is_some() || writes.is_incomplete()
                },
                None => false,
            })
    }

    /// The lint needs every consumed proof. Only a skip that controls writes
    /// prevents a sourcing file from reusing otherwise independent constants.
    fn consume_effect_skip(&mut self, resolution: &CalleeResolution, controls_writes: bool) {
        if !self.scan.cursor.dead && !resolution.skip_producers.is_empty() {
            self.scan.import_dependent_write |= controls_writes;
            self.record_callee_imports(resolution.skip_producers.imports().cloned());
        }
    }

    /// The expression an `Eval` call evaluates, when `argument`, the call's
    /// argument for it, is a directly nested call that returns it as syntax
    /// (`eval(quote(x <- 1))`). `unplaced` applies to an expression not
    /// placed `in_caller` (see [`EvaluatedExpr::Possible`]).
    fn resolve_evaluated_expr(
        &mut self,
        argument: AnyRExpression,
        in_caller: bool,
        unplaced: bool,
    ) -> Option<EvaluatedExpr> {
        let range = argument.syntax().text_trimmed_range();
        let Some((quoted, skipped, expr)) = self.directly_returned_expr(argument) else {
            log::trace!("Eval argument at {range:?}: no directly returned expression to scan");
            return None;
        };
        Some(if in_caller {
            EvaluatedExpr::InCaller {
                quoted,
                skipped,
                expr,
                argument: range,
            }
        } else {
            EvaluatedExpr::Possible {
                writes: frame_writes(&expr, &self.resolver),
                unplaced,
            }
        })
    }

    /// Follow a direct call that returns an argument as unevaluated syntax,
    /// as `quote(expr = x <- 1)` does. We do not yet track expression values
    /// through variable bindings.
    fn directly_returned_expr(
        &mut self,
        value: AnyRExpression,
    ) -> Option<(RCall, Option<WrittenScope>, AnyRExpression)> {
        let call = evaluated_call(&strip_parentheses(value))?;
        let resolution = self.resolve_callee(&call);
        let declaration = resolution.handler()?;
        if resolution.is_uncertain(|declaration| declaration.returns_quoted_formal().is_some()) {
            return None;
        }
        let expr = CallMatch::new(declaration, &call).returned_expr()?.clone();
        self.consume_effect_skip(&resolution, true);
        Some((call, resolution.skipped_scope, expr))
    }

    /// Whether a call without a handler may still reach a function that
    /// binds names the scan can't identify:
    ///
    /// - A dropped attach may supply a function with a source or assign effect.
    /// - A local binding doesn't prove that the annotated function it shadows
    ///   won't run: R skips a non-function binding in call position, and a
    ///   binding made in a call argument may not have happened. So
    ///   `assign <- FALSE; assign("p", v)` may still write `p`.
    /// - A callee whose spelling the scan can't decode, such as
    ///   `` `\x61ssign`("p", v) ``, may be any writer.
    /// - An argument may pass a writer as a function value, which the callee
    ///   may call, as in `lapply(files, source)` (see `passes_writer()`).
    ///
    /// Any other call is assumed to write only its own frame, including calls
    /// to functions defined in the file.
    pub(super) fn may_write_unknown_names(
        &mut self,
        call: &RCall,
        head: &CallHead,
        resolution: &CalleeResolution,
        uses: &JoinedUses,
    ) -> bool {
        self.may_reach_writer(head, resolution) || self.passes_writer(call, uses)
    }

    /// A relay or unread data index can expose a writer without selecting
    /// it as the handler. A dropped attach, a local binding that R might
    /// skip or an undecodable head can also leave a writer reachable.
    fn may_reach_writer(&mut self, head: &CallHead, resolution: &CalleeResolution) -> bool {
        if resolution.possible_writer().is_some() || resolution.ambiguity(writes_names).is_some() {
            return true;
        }
        match (head, resolution.origin) {
            (CallHead::Bare { name, .. }, CalleeOrigin::Import) => {
                attach_may_write(name, resolution, self.resolver.declarations())
            },
            (CallHead::Bare { name, kind, .. }, CalleeOrigin::Local) => self
                .resolve_attached_effects(name, *kind)
                .candidate()
                .is_some_and(|declaration| declaration.writes_names()),
            (CallHead::Undecodable, _) => true,
            _ => false,
        }
    }

    /// Whether an argument of `call` names a function whose declaration writes
    /// names, as `source` does in `lapply(files, source)` and `"assign"`
    /// in `do.call("assign", args)`. A function argument is normally a value.
    /// A string is data unless a lookup operation makes it a name.
    ///
    /// Only asked for calls without handlers. A handler describes all the
    /// effects of its call, including what happens to its arguments.
    ///
    /// `uses` joins the lookups of the callee's candidates. Probe even
    /// lookups the index doesn't record, including those of a getter
    /// skipped by a replacement assignment.
    fn passes_writer(&mut self, call: &RCall, uses: &JoinedUses) -> bool {
        writer_argument(call, uses.probed(), |head| {
            let resolution = self.resolve_head(&head, None);
            resolution
                .handler()
                .is_some_and(|declaration| declaration.writes_names()) ||
                self.may_reach_writer(&head, &resolution)
        })
    }

    /// Report each call range once. The first reason recorded wins: within
    /// one call, attach and lazy reasons are recorded before local ones, and
    /// a witness from a loop's back edge comes last.
    fn record_ambiguity(&mut self, name: &str, call_range: TextRange, reason: AmbiguityReason) {
        if self.scan.cursor.dead {
            return;
        }
        self.records.add_first_ambiguity(name, call_range, reason);
    }

    /// Report the immediate ambiguity of the callees a declaration's static
    /// evaluation consulted, and record them as `Value` dependencies for the
    /// post-index inherited-shadow check.
    ///
    /// Record even failed evaluations such as `source(c(path))` and calls
    /// the walk never visits. The walk links the heads it does visit.
    /// Several effects can consume one lookup. Keep one dependency per call
    /// range and continuation, but report ambiguity only once per call.
    ///
    /// A helper evaluation writes to scratch records, so it keeps the
    /// lookups for the file's records instead (see
    /// `consume_in_evaluation()`). If a result carries a lookup out of the
    /// evaluation, record it at the outer call where the lookup ran, not
    /// where the result was used. Skip lookups whose attach context can't
    /// be compared at that call.
    pub(super) fn record_callee_imports(
        &mut self,
        callee_imports: impl IntoIterator<Item = CalleeImport>,
    ) {
        if self.scan.cursor.dead {
            return;
        }
        for import in callee_imports {
            if self.scan.invocation.is_some() {
                self.consume_in_evaluation(import);
                continue;
            }
            if let Some(evaluation) = import.evaluation {
                if evaluation.sees_entry_attaches {
                    self.records
                        .record_evaluated_dependencies([evaluated_dependency(
                            import,
                            evaluation.call,
                        )]);
                }
                continue;
            }
            if !self.records.record_value_lookup(&import) {
                continue;
            }
            if let Some(reason) = import.ambiguity {
                self.record_ambiguity(&import.name, import.call_range, reason);
            } else if let Some(competitor) = import.local_competitor {
                self.report_local_competitor(
                    &import.name,
                    import.kind,
                    import.call_range,
                    competitor,
                );
            }
        }
    }
}

/// Compare candidates by argument position in the call, not by formal name.
/// `arguments` supplies the initial scopes (`None` for ordinary arguments).
/// If `rejected` is true, use the scopes of the first candidate that accepts
/// the call instead.
///
/// If all candidates reject the call, no argument runs. If only some reject
/// it, every argument is uncertain, even one the others all quote.
fn joined_arguments<'a>(
    call: &RCall,
    competitors: impl Iterator<Item = CalleeCandidate<'a>>,
    mut arguments: Option<Vec<ArgumentEffect>>,
    mut rejected: bool,
    ctx: &mut CallContext<'_>,
) -> Option<Vec<ArgumentEffect>> {
    for candidate in competitors {
        let matched = candidate
            .declaration()
            .filter(|declaration| declaration.is_semantic())
            .map(|declaration| CallMatch::new(declaration, call));
        let rejects = matched.as_ref().is_some_and(CallMatch::is_rejected);
        if rejected && rejects {
            continue;
        }
        let alternative = matched
            .as_ref()
            .and_then(|matched| matched.argument_effects(ctx));
        if arguments.is_none() && alternative.is_none() {
            continue;
        }
        let actuals = arguments.get_or_insert_with(|| {
            vec![ArgumentEffect::default(); alternative.as_ref().map_or(0, Vec::len)]
        });
        let ordinary = ArgumentEffect::default();
        for (index, actual) in actuals.iter_mut().enumerate() {
            let other = alternative.as_ref().map_or(&ordinary, |args| &args[index]);
            if rejected {
                *actual = other.clone();
            }
            if rejected || rejects {
                actual.uncertain = true;
            } else {
                actual.join_treatment(other);
            }
        }
        rejected = false;
    }
    arguments
}

/// The written call's argument treatment after joining the treatments of
/// the callees that helper evaluations selected at the call.
struct ObservedMatch {
    arguments: Option<Vec<ArgumentEffect>>,
    /// The callees changed the treatment of some actual, so the call's
    /// arguments are disputed.
    disputed: bool,
    /// One accepted callee captures an actual, whole or with holes, and
    /// another evaluates it.
    conflicting: bool,
}

/// The accepted treatments of one actual, folded in the order the callees
/// were first selected.
#[derive(Default)]
struct ObservedActual {
    /// The first accepted treatment, joined with the written one and then
    /// with each later accepted treatment.
    joined: Option<ArgumentEffect>,
    /// The first treatment that evaluates the actual, joined with each
    /// later one that doesn't capture it whole.
    live: Option<ArgumentEffect>,
    captured_whole: bool,
    captured_with_holes: bool,
    /// A rejection or disagreement among an unconfirmed callee's candidates
    /// makes this argument uncertain without proving capture or evaluation.
    unknown: bool,
    /// A callee at this call evaluates the actual. The `eval(quote(y))`
    /// shortcut doesn't count: what decides there is the callee of the
    /// enclosing `eval()`, whose own written lookup reports any ordinary
    /// ambiguity at that call.
    evaluated_by_callee: bool,
}

impl ObservedActual {
    fn add(&mut self, treatment: &ArgumentEffect, written: &ArgumentEffect, shortcut: bool) {
        match &mut self.joined {
            Some(joined) => joined.join_treatment(treatment),
            None => {
                let mut joined = treatment.clone();
                joined.join_treatment(written);
                joined.uncertain |= written.uncertain;
                self.joined = Some(joined);
            },
        }
        if treatment.captures_whole() {
            self.captured_whole = true;
            return;
        }
        if treatment.is_evaluated() {
            self.evaluated_by_callee |= !shortcut;
        } else {
            self.captured_with_holes = true;
        }
        match &mut self.live {
            Some(live) => {
                live.join_treatment(treatment);
                live.uncertain |= treatment.uncertain;
            },
            None if treatment.is_evaluated() => self.live = Some(treatment.clone()),
            None => {},
        }
    }

    /// If one callee captures the actual whole and another evaluates it,
    /// keep the first evaluation's frame and timing and mark the actual as
    /// also captured instead of joining the capture into it. A capture
    /// with holes uses the ordinary join.
    fn finish(self, written: &ArgumentEffect) -> ArgumentEffect {
        if self.captured_whole && !self.captured_with_holes {
            if let Some(mut live) = self.live {
                live.also_captured = true;
                if !written.captures_whole() {
                    live.join_treatment(written);
                    live.uncertain |= written.uncertain;
                }
                return live;
            }
        }
        // With no accepted callee, keep the written scopes. A rejection
        // alone doesn't establish evaluation.
        self.joined.unwrap_or_else(|| ArgumentEffect {
            uncertain: true,
            ..written.clone()
        })
    }

    fn is_conflicting(&self) -> bool {
        self.evaluated_by_callee && (self.captured_whole || self.captured_with_holes)
    }
}

/// Match observed callees in the context of the written call. For each
/// argument, start with the first observation that establishes a treatment.
/// Join it with the body's own match and later observations, keeping any
/// uncertainty in the body's match.
///
/// A rejection makes every argument uncertain. An unconfirmed callee adds
/// uncertainty only where its candidates disagree.
///
/// Neither the body's own match nor a rejection establishes a conflict
/// between capture and evaluation (see [`ObservedActual::finish()`]).
fn join_observed_treatments(
    call: &RCall,
    written: Option<Vec<ArgumentEffect>>,
    callees: &[ObservedCallee],
    ctx: &mut CallContext<'_>,
) -> ObservedMatch {
    let all_ordinary = callees
        .iter()
        .all(|callee| matches!(callee, ObservedCallee::Named(_)) && callee.handler().is_none());
    if written.is_none() && all_ordinary {
        return ObservedMatch {
            arguments: None,
            disputed: false,
            conflicting: false,
        };
    }
    let count = CallView::from_call(call).arguments().count();
    let written = written.unwrap_or_else(|| vec![ArgumentEffect::default(); count]);
    let mut actuals: Vec<ObservedActual> =
        written.iter().map(|_| ObservedActual::default()).collect();
    for callee in callees {
        let Some(arguments) = observed_treatment(call, callee, count, ctx) else {
            for actual in &mut actuals {
                actual.unknown = true;
            }
            continue;
        };
        let unconfirmed = matches!(callee, ObservedCallee::Unconfirmed(_));
        let shortcut = matches!(callee, ObservedCallee::EvaluatedBlock { .. });
        for ((actual, written), treatment) in actuals.iter_mut().zip(&written).zip(&arguments) {
            if unconfirmed && treatment.uncertain {
                actual.unknown = true;
            } else {
                actual.add(treatment, written, shortcut);
            }
        }
    }
    let conflicting = actuals.iter().any(ObservedActual::is_conflicting);
    let mut disputed = false;
    let arguments = actuals
        .into_iter()
        .zip(&written)
        .map(|(actual, written)| {
            let unknown = actual.unknown;
            let mut actual = actual.finish(written);
            actual.uncertain |= unknown;
            disputed |= actual.also_captured ||
                actual.uncertain != written.uncertain ||
                actual.effect != written.effect;
            actual
        })
        .collect();
    ObservedMatch {
        arguments: Some(arguments),
        disputed,
        conflicting,
    }
}

/// Match `callee` against the written call, reading any environment
/// argument in the written context rather than the evaluation's. `None`
/// means the treatment is unknown.
fn observed_treatment(
    call: &RCall,
    callee: &ObservedCallee,
    count: usize,
    ctx: &mut CallContext<'_>,
) -> Option<Vec<ArgumentEffect>> {
    match callee {
        ObservedCallee::Unconfirmed(functions) => {
            // We can start with ordinary arguments because the candidates
            // always include a function without a declaration.
            let functions = functions
                .iter()
                .map(|function| CalleeCandidate::Named(function.as_deref()));
            return Some(
                joined_arguments(call, functions, None, false, ctx)
                    .unwrap_or_else(|| vec![ArgumentEffect::default(); count]),
            );
        },
        ObservedCallee::EvaluatedBlock { block } => {
            return Some(evaluated_block_arguments(call, *block));
        },
        ObservedCallee::Named(_) => {},
    }
    let Some(declaration) = callee.handler() else {
        return Some(vec![ArgumentEffect::default(); count]);
    };
    let call_match = CallMatch::new(declaration, call);
    if call_match.is_rejected() {
        return None;
    }
    Some(
        call_match
            .argument_effects(ctx)
            .unwrap_or_else(|| vec![ArgumentEffect::default(); count]),
    )
}

/// A concrete winning supplier can challenge the scope we indexed, but
/// only if it treats a supplied argument differently or changes whether
/// the call can leave the enclosing function or evaluated body.
/// Missing non-argument effects retain their existing ambiguity policy.
///
/// Compare each candidate with `chosen_transfers` for the selected handler.
/// For example, replacing `base::return(1, 2)` with an ordinary function
/// can't remove an early exit because the primitive rejects the call.
fn call_effect_ambiguity(
    call: &RCall,
    resolution: &CalleeResolution,
    is_global: bool,
    declarations: &DeclarationTable,
    transfer_site: bool,
    chosen_transfers: bool,
) -> Option<AmbiguityReason> {
    let transfers =
        |declaration: Option<&Declaration>| transfers_at(declaration, call, transfer_site);
    let has_effects = |declaration: &Declaration| {
        declaration.has_effects_besides_return() || transfers(Some(declaration))
    };
    resolution.ambiguity_with(has_effects, |alternatives| {
        if alternatives.is_empty() {
            return None;
        }
        let chosen = argument_treatment(call, resolution.handler(), is_global, declarations);
        alternatives.iter().find(|alternative| {
            let changes_transfer =
                transfers(alternative.declaration.as_deref()) != chosen_transfers;
            let changes_arguments = chosen
                .as_ref()
                .zip(
                    argument_treatment(
                        call,
                        alternative.declaration.as_deref(),
                        is_global,
                        declarations,
                    )
                    .as_ref(),
                )
                .is_some_and(|(chosen, alternative)| chosen != alternative);
            let missing_effect = resolution.handler().is_none() &&
                alternative.declaration.as_ref().is_some_and(|declaration| {
                    declaration.has_attach() ||
                        declaration.has_source() ||
                        declaration.has_assign() ||
                        declaration.has_eval()
                });
            changes_arguments || missing_effect || changes_transfer
        })
    })
}

/// Apply the same rule to competing callees that `resolve_effects()` uses
/// for the selected handler. An early return affects indexing only if
/// [`CallMatch::returns_early()`] holds and `is_transfer_site()` found a
/// live call with a return target. Otherwise the scan can record the match
/// for the walk without depending on the callee for control flow.
fn transfers_at(declaration: Option<&Declaration>, call: &RCall, transfer_site: bool) -> bool {
    transfer_site &&
        declaration.is_some_and(|declaration| {
            declaration.has_return_early() && CallMatch::new(declaration, call).returns_early()
        })
}

/// Compare declarations after matching the actual arguments. Ignore omitted
/// arguments and do not replay a visit that reads bindings against bindings
/// from the chosen arm: the other arm need not have supplied the same
/// environment.
fn argument_treatment(
    call: &RCall,
    declaration: Option<&Declaration>,
    is_global: bool,
    declarations: &DeclarationTable,
) -> Option<Vec<(usize, ArgumentTreatment)>> {
    let Some(declaration) = declaration.filter(|declaration| declaration.is_semantic()) else {
        return Some(Vec::new());
    };
    CallMatch::new(declaration, call).argument_treatment(is_global, declarations)
}

/// Without a complete witness, a possible writer still invalidates values.
fn attach_may_write(
    name: &str,
    resolution: &CalleeResolution,
    declarations: &DeclarationTable,
) -> bool {
    resolution.has_possible_attach() && declarations.lookup_any(name).any(Declaration::writes_names)
}

/// Whether a `BindingOperator` declaration identifies a binding operator's
/// writes.
pub(super) enum AssignOutcome {
    /// The bindings the operator creates in the current scope.
    Placed(Vec<AssignBinding>, bool),
    /// The left operand is not a symbol or string, so any tracked value may be
    /// overwritten, as with `x$y %<>% f()`.
    Unplaced,
    /// The operator may or may not bind its left operand, because a
    /// function it may reach does and the one lookup found doesn't.
    MaybeTarget,
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve a binding operator's definitions. `None` when the operator's
    /// declaration doesn't assign and no function it may reach does.
    pub(super) fn resolve_operator_assign(
        &mut self,
        bin: &RBinaryExpression,
    ) -> Option<AssignOutcome> {
        let op = bin.operator().ok()?;

        // A binding operator is either a `%...%` (`SPECIAL`, e.g. `%<>%`, where
        // the operator text distinguishes it from `%>%`) or the walrus `:=`
        // (`WALRUS`). Gate on the token kind before consulting the stubs so we
        // skip the resolver for ordinary operators like `+`.
        if !matches!(op.kind(), RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS) {
            return None;
        }
        let op_text = op.text_trimmed();

        // Both a write and an ambiguity require a declared effect. Local
        // bindings supply none. If no package declares an effect for `%>%`,
        // the scan skips the package search at every link in the chain.
        if !self.resolver.declarations().needs_operator_lookup(op_text) {
            return None;
        }

        let resolution = self.resolve_symbol(op_text, UseKind::Function, None);
        if let Some(reason) = resolution.ambiguity(Declaration::has_effects) {
            self.record_ambiguity(op_text, bin.syntax().text_trimmed_range(), reason);
        }
        let selected = resolution.handler();
        let Some(writer) = selected.or_else(|| resolution.possible_writer()) else {
            // A dropped attach may supply a binding operator, as with
            // `if (k) library(magrittr)` before `p %<>% f()`.
            return (resolution.ambiguity(writes_names).is_some() ||
                attach_may_write(op_text, &resolution, self.resolver.declarations()))
            .then_some(AssignOutcome::MaybeTarget);
        };
        if let Some(declaration) = selected {
            if !declaration.has_assign() {
                return None;
            }
            self.consume_effect_skip(&resolution, true);
        }

        let bindings = writer.assign_operator(bin);
        if let (Some(_), Some(competitor)) = (&bindings, resolution.local_competitor) {
            self.report_local_competitor(
                op_text,
                UseKind::Function,
                bin.syntax().text_trimmed_range(),
                competitor,
            );
        }
        Some(match (selected, bindings) {
            (None, _) => AssignOutcome::MaybeTarget,
            (Some(_), None) => AssignOutcome::Unplaced,
            (Some(_), Some(bindings)) => AssignOutcome::Placed(bindings, resolution.disputed()),
        })
    }
}

/// Test function-valued arguments using the caller's name resolution rule.
pub(super) fn writer_argument<'a>(
    call: &RCall,
    added: impl IntoIterator<Item = &'a ArgumentUse>,
    mut is_writer: impl FnMut(CallHead) -> bool,
) -> bool {
    // Even a rejected match leaves the ordinary probe in place. A local
    // function of the same name may accept the call.
    CallView::from_call(call).expressions().any(|value| {
        let head = named_head(strip_parentheses(value), UseKind::Value);
        !matches!(head, CallHead::Dynamic) && is_writer(head)
    }) || added
        .into_iter()
        .cloned()
        .map(CallHead::from)
        .any(is_writer)
}

/// Whether `declaration` describes a function that may bind names.
pub(super) fn writes_names(declaration: &Declaration) -> bool {
    declaration.writes_names()
}
