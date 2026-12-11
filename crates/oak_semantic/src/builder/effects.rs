use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RCallExt;

use super::call_head;
use super::function_head;
use super::is_string_literal;
use super::scan::is_sole_argument;
use super::scan::ScanBindings;
use super::CallHead;
use super::SemanticIndexBuilder;
use crate::effects;
use crate::effects::ArgumentEffect;
use crate::effects::AssignBinding;
use crate::effects::AttachTarget;
use crate::effects::CallContext;
use crate::effects::CalleeImport;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::EffectSite;
use crate::effects::Effects;
use crate::effects::EffectsHandlers;
use crate::effects::EvalAnnotation;
use crate::effects::FunctionHandlers;
use crate::effects::SelectedEnv;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::CalleeUsage;
use crate::semantic_index::SemanticDiagnostic;
use crate::signature::match_arguments;
use crate::signature::MatchedArguments;

/// What the scan needs from a call's effect handlers.
#[derive(Default)]
pub(super) struct CallEffects {
    pub(super) effects: Effects,
    pub(super) dynamic_source: bool,
    pub(super) dynamic_attach: bool,
    pub(super) evaluated_expr: Option<EvaluatedExpr>,
    /// Some write targets could not be named. See `unknown_write()`.
    pub(super) unknown_write: bool,
    pub(super) selection: EffectSelection,
    /// R may place the arguments differently than the scan (see
    /// `is_misplaced()`), so no argument reads or establishes values.
    pub(super) misplaced: bool,
    /// The source paths or assigned names were computed through import
    /// lookups, as in `assign(c("p"), v)`. They hold under this file's
    /// imports, but a sourcing file may resolve those callees differently.
    pub(super) target_lookups: bool,
    /// Ranges of argument values evaluated in an environment the call
    /// supplies, which read no values.
    pub(super) supplied_env_arguments: Vec<TextRange>,
}

/// How far to trust the selected handler. The strongest restriction from
/// an enclosing eager actual also applies to the calls indexed inside it.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
// Ordered from least to most restrictive for nesting (`max`).
pub(super) enum EffectSelection {
    #[default]
    Settled,
    /// Value lookup cannot fix the callee (e.g. on a later loop iteration).
    /// This alone does not change ordinary attach indexing.
    Unfixed,
    /// A reaching attach or a possible local binding disputes eager lookup.
    /// Do not publish even a direct attach as certain.
    Disputed,
}

/// How the scan should treat the syntax returned by a directly nested call.
pub(super) enum EvaluatedExpr {
    InCaller(RCall), // scan the quoted argument in place, including its scope for the walk
    Possible(AnyRExpression), // invalidate just the names the expression could write
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve `call`'s effects, including whether it may write unknown names
    /// or call a function other than the one the handlers describe.
    /// A call without effect handlers has empty effects.
    pub(super) fn resolve_effects(&mut self, call: &RCall) -> CallEffects {
        let head = call_head(call);
        let resolution = self.resolve_head(&head);
        if let Some(reason) = call_effect_ambiguity(call, &resolution) {
            self.record_call_ambiguity(call, reason);
        }
        let uncertain_callee = resolution.is_uncertain(FunctionHandlers::has_effects);
        let selection = if !uncertain_callee {
            EffectSelection::Settled
        } else if self.in_eager_attach_flow() &&
            (resolution.eager_alternatives().is_some() ||
                matches!(&head, CallHead::Bare(name) if self.has_possible_local_binding(name)))
        {
            EffectSelection::Disputed
        } else {
            EffectSelection::Unfixed
        };
        let Some(function) = resolution.handlers else {
            return CallEffects {
                unknown_write: self.may_write_unknown_names(call, &resolution),
                selection,
                ..CallEffects::default()
            };
        };
        let handlers = function.effects;
        let matched = match_arguments(function.signature, call);

        // When R may place the arguments differently than the scan, a placed
        // source path or assigned name may be the wrong one, so these effects
        // are dropped and the call counts as an unknown write. The argument
        // effects are kept for the walk's scopes, but the scan withholds
        // values in every argument.
        let misplaced = is_misplaced(call, &handlers, &matched);

        let mut bindings = ScanBindings { builder: self };
        let mut ctx = CallContext::new(&mut bindings);

        let arguments = handlers
            .arguments
            .and_then(|handler| handler.resolve(call, &matched, &mut ctx));
        let attach = handlers.attach.and_then(|handler| {
            if is_attach_misplaced(call) {
                Some(AttachTarget::Dynamic(None))
            } else {
                handler.resolve(call, &matched, &mut ctx)
            }
        });
        let mut callee_imports = ctx.into_callee_imports();

        // Resolve the write targets in their own context to tell whether
        // they depend on import lookups.
        let mut ctx = CallContext::new(&mut bindings);
        let source = handlers
            .source
            .filter(|_| !misplaced)
            .and_then(|handler| handler.resolve(call, &matched, &mut ctx));
        let dynamic_source = handlers.source.is_some() && source.is_none();
        if misplaced && handlers.source.is_some() {
            log::trace!(
                "Source call at {:?} unresolved: argument placement is uncertain",
                call.syntax().text_trimmed_range()
            );
        }
        let assign = handlers
            .assign
            .filter(|_| !misplaced)
            .and_then(|handler| handler.resolve(EffectSite::Call(call, &matched), &mut ctx));
        let target_imports = ctx.into_callee_imports();
        let target_lookups = !target_imports.is_empty();
        callee_imports.extend(target_imports);

        let mut supplied_env_arguments = Vec::new();
        if let Some(handler) = handlers.arguments {
            supplied_env_arguments.extend(handler.supplied_env_arguments(&matched));
        }
        if let Some(handler) = handlers.assign {
            supplied_env_arguments.extend(handler.supplied_env_arguments(&matched));
        }

        self.record_callee_imports(callee_imports);

        let dynamic_attach = matches!(attach, Some(AttachTarget::Dynamic(_)));
        let attach = attach.and_then(|target| match target {
            AttachTarget::Static(name) => Some(name),
            AttachTarget::Dynamic(fallback) => {
                log::trace!("Dynamic package attach at {:?}: package name not statically determined (fallback: {:?})", call.syntax().text_trimmed_range(), fallback);
                fallback
            },
        });

        // A `source()` whose path is unknown may bind any name. An unplaced
        // assign effect, such as `assign(..., envir = e)`, may also overwrite
        // any tracked binding. A `source()` with known paths is left to the
        // scan, which knows whether each path resolved (see `scan_call()`).
        let unknown_write = misplaced ||
            handlers
                .eval
                .is_some_and(|eval| !is_sole_argument(call, eval.expr)) ||
            dynamic_source ||
            (handlers.assign.is_some() && assign.is_none());

        let evaluated_expr = if misplaced {
            None
        } else {
            handlers.eval.and_then(|eval| {
                self.resolve_evaluated_expr(call, eval, &matched, uncertain_callee)
            })
        };
        CallEffects {
            dynamic_source,
            dynamic_attach,
            evaluated_expr,
            effects: Effects {
                arguments,
                attach,
                source,
                assign,
            },
            unknown_write,
            selection,
            misplaced,
            target_lookups,
            supplied_env_arguments,
        }
    }

    fn resolve_evaluated_expr(
        &mut self,
        call: &RCall,
        eval: EvalAnnotation,
        bound: &MatchedArguments,
        uncertain_callee: bool,
    ) -> Option<EvaluatedExpr> {
        if bound.is_rejected() {
            return None;
        }
        let (quoted, expr) = self.directly_returned_expr(bound.get(eval.expr)?.clone())?;
        let mut bindings = ScanBindings { builder: self };
        let mut ctx = CallContext::new(&mut bindings);
        let env = eval.env.resolve(bound, &mut ctx).ok();
        let imports = ctx.into_callee_imports();
        self.record_callee_imports(imports);
        // Only the single-argument form can replace ordinary argument scanning:
        // other arguments may themselves read or write bindings.
        Some(
            if !uncertain_callee &&
                env == Some(SelectedEnv::Caller) &&
                is_sole_argument(call, eval.expr)
            {
                EvaluatedExpr::InCaller(quoted)
            } else {
                EvaluatedExpr::Possible(expr)
            },
        )
    }

    /// Follow a direct call that returns its sole argument as unevaluated syntax.
    /// We do not yet track expression values through variable bindings.
    fn directly_returned_expr(&mut self, value: AnyRExpression) -> Option<(RCall, AnyRExpression)> {
        let AnyRExpression::RCall(call) = strip_parentheses(value) else {
            return None;
        };
        let resolution = self.resolve_callee(&call);
        let formal = resolution.handlers?.returns_quoted_arg?;
        if resolution.is_uncertain(|h| h.returns_quoted_arg.is_some()) ||
            is_native_pipe_rhs(&call) ||
            !is_sole_argument(&call, formal)
        {
            return None;
        }
        let expr = call.argument_value(0)?;
        Some((call, expr))
    }

    /// Whether a call without effect handlers may still reach a function that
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
    fn may_write_unknown_names(&mut self, call: &RCall, resolution: &CalleeResolution) -> bool {
        let head = call_head(call);
        if self.may_reach_writer(&head, resolution) {
            return true;
        }

        self.passes_writer(call)
    }

    /// Whether a function named `head`, whose `resolution` found no handlers
    /// that write names, may still be one that does: through a dropped
    /// attach, a local binding that shadows an annotated writer, or a
    /// spelling the scan can't decode (see `may_write_unknown_names()`).
    fn may_reach_writer(&mut self, head: &CallHead, resolution: &CalleeResolution) -> bool {
        if resolution.ambiguity(writes_names).is_some() {
            return true;
        }
        match (head, resolution.origin) {
            (CallHead::Bare(name), CalleeOrigin::Import) => {
                eager_attach_may_write(name, resolution)
            },
            (CallHead::Bare(name), CalleeOrigin::Local) => {
                effects::annotates(name) &&
                    self.resolve_attached_effects(name)
                        .is_some_and(|handlers| writes_names(&handlers))
            },
            (CallHead::Undecodable, _) => true,
            _ => false,
        }
    }

    /// Whether an argument of `call` names a function whose handlers write
    /// names, as `source` does in `lapply(files, source)` and `"assign"`
    /// in `do.call("assign", args)`. The argument is a name, possibly
    /// qualified or parenthesized, and resolves as a callee at this point
    /// would. The scan doesn't know whether or how `call` calls it, so the
    /// call may write any name.
    ///
    /// A string names a function only for `do.call()` and `match.fun()`,
    /// which look it up. Elsewhere a string is data, as in
    /// `message("source")`.
    ///
    /// Only asked for a call without handlers: a call whose handlers model
    /// its arguments, such as `assign("source", f)`, doesn't call them.
    fn passes_writer(&mut self, call: &RCall) -> bool {
        writer_argument(call, |head| {
            let resolution = self.resolve_head(&head);
            resolution.handlers.as_ref().is_some_and(writes_names) ||
                self.may_reach_writer(&head, &resolution)
        })
    }

    fn record_call_ambiguity(&mut self, call: &RCall, reason: AmbiguityReason) {
        let CallHead::Bare(name) = call_head(call) else {
            return;
        };
        self.record_scope_ambiguity(&name, call.syntax().text_trimmed_range(), reason);
    }

    /// A conditional attach and a conditional local binding can both
    /// challenge the same scope. Report that indexing choice only once.
    pub(super) fn record_scope_ambiguity(
        &mut self,
        name: &str,
        call_range: TextRange,
        reason: AmbiguityReason,
    ) {
        if !self.scan.cursor.dead && self.scan.ambiguous_calls.insert(call_range) {
            self.record_ambiguity(name, call_range, reason);
        }
    }

    /// Report the immediate ambiguity of the callees a handler's static
    /// evaluation consulted, and record them as `Value` dependencies for the
    /// post-index inherited-shadow check.
    ///
    /// A record is complete once collected, so it goes straight into the
    /// index rather than through `CallResolution` to the walk. That keeps
    /// records whose call the walk never visits after the scan, and records
    /// of effects that produced nothing: `source(c(path))` consults `c()`
    /// despite its unknown path.
    ///
    /// Several effects can read one binding's lookups. Deduplicate them by
    /// call site so each produces only one dependency and ambiguity report.
    pub(super) fn record_callee_imports(&mut self, callee_imports: Vec<CalleeImport>) {
        if self.scan.cursor.dead {
            return;
        }
        for import in callee_imports {
            if !self.value_lookup_ranges.insert(import.call_range) {
                continue;
            }
            if let Some(reason) = import.ambiguity {
                self.record_ambiguity(&import.name, import.call_range, reason);
            }
            self.callee_dependencies.push(CalleeDependency {
                name: import.name,
                range: import.call_range,
                usage: CalleeUsage::Value,
            });
        }
    }

    fn record_ambiguity(&mut self, name: &str, call_range: TextRange, reason: AmbiguityReason) {
        if self.scan.cursor.dead {
            return;
        }
        self.diagnostics
            .push(SemanticDiagnostic::AmbiguousCalleeResolution {
                name: name.to_string(),
                call_range,
                reason,
            });
    }
}

/// A concrete winning supplier can challenge the scope we indexed, but
/// only when it treats an argument actually present in this call differently.
/// Missing non-argument effects retain their existing ambiguity policy.
fn call_effect_ambiguity(call: &RCall, resolution: &CalleeResolution) -> Option<AmbiguityReason> {
    let Some(alternatives) = resolution.eager_alternatives() else {
        return resolution.ambiguity(FunctionHandlers::has_effects);
    };
    let chosen = argument_treatment(call, resolution.handlers);
    for alternative in alternatives {
        let changes_arguments = chosen
            .as_ref()
            .zip(argument_treatment(call, alternative.handlers).as_ref())
            .is_some_and(|(chosen, alternative)| chosen != alternative);
        let missing_effect = resolution.handlers.is_none() &&
            alternative.handlers.is_some_and(|handlers| {
                let effects = handlers.effects;
                effects.attach.is_some() ||
                    effects.source.is_some() ||
                    effects.assign.is_some() ||
                    effects.eval.is_some()
            });
        if changes_arguments || missing_effect {
            return Some(AmbiguityReason::ConditionalAttach {
                package: alternative.package.clone(),
                attach_range: alternative.attach_range,
            });
        }
    }
    None
}

/// Compare declarations after matching the actual arguments. Ignore omitted
/// arguments and do not replay a dynamic handler against bindings from the
/// chosen arm: the other arm need not have supplied the same environment.
fn argument_treatment(
    call: &RCall,
    handlers: Option<FunctionHandlers>,
) -> Option<Vec<(usize, ArgumentEffect)>> {
    let Some(handlers) = handlers else {
        return Some(Vec::new());
    };
    let Some(handler) = handlers.effects.arguments else {
        return Some(Vec::new());
    };
    let declaration = handler.argument_declaration()?;
    let bound = match_arguments(handlers.signature, call);
    if is_native_pipe_rhs(call) || effects::forwards_dots(call) || bound.has_unplaced_name() {
        return None;
    }
    if bound.is_rejected() {
        return None;
    }
    Some(
        bound
            .arguments()
            .enumerate()
            .filter_map(|(index, argument)| {
                argument.value?;
                Some((index, declaration.effect(argument.formal?)?))
            })
            .collect(),
    )
}

/// Without a complete witness, a possible writer still invalidates values.
fn eager_attach_may_write(name: &str, resolution: &CalleeResolution) -> bool {
    resolution.eager_alternatives().is_some() && effects::lookup_any(name).any(writes_names)
}

/// Whether an assign handler could identify a binding operator's writes.
pub(super) enum AssignOutcome {
    /// The bindings the operator creates in the current scope.
    Placed(Vec<AssignBinding>),
    /// The handler could not place the write, so any tracked value may be
    /// overwritten, as with `x$y %<>% f()`.
    Unplaced,
    /// The operator may or may not bind its left operand, because a
    /// function it may reach does and the one lookup found doesn't.
    MaybeTarget,
}

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve a binding operator's definitions. `None` when the operator
    /// has no assign handler and no function it may reach has one.
    pub(super) fn resolve_operator_assign(
        &mut self,
        bin: &RBinaryExpression,
    ) -> Option<AssignOutcome> {
        let op = bin.operator().ok()?;

        // A binding operator is either a `%...%` (`SPECIAL`, e.g. `%<>%`, where
        // the operator text distinguishes it from `%>%`) or the walrus `:=`
        // (`WALRUS`). Gate on the token kind before consulting the registry so we
        // skip the resolver for ordinary operators like `+`.
        if !matches!(op.kind(), RSyntaxKind::SPECIAL | RSyntaxKind::WALRUS) {
            return None;
        }
        let op_text = op.text_trimmed();

        // Bail early if this operator is not known to have effects annotations
        if !effects::annotates(op_text) {
            return None;
        }

        let resolution = self.resolve_symbol(op_text);
        if let Some(reason) = resolution.ambiguity(FunctionHandlers::has_effects) {
            self.record_ambiguity(op_text, bin.syntax().text_trimmed_range(), reason);
        }
        // A dropped attach may supply a binding operator, as with
        // `if (k) library(magrittr)` before `p %<>% f()`.
        let Some(handlers) = resolution.handlers.map(|handlers| handlers.effects) else {
            return (resolution.ambiguity(writes_names).is_some() ||
                eager_attach_may_write(op_text, &resolution))
            .then_some(AssignOutcome::MaybeTarget);
        };

        let assign = handlers.assign?;

        let mut bindings = ScanBindings { builder: self };
        let mut ctx = CallContext::new(&mut bindings);
        let assigned = assign.resolve(EffectSite::Operator(bin), &mut ctx);

        let callee_imports = ctx.into_callee_imports();
        self.record_callee_imports(callee_imports);

        Some(match assigned {
            Some(bindings) => AssignOutcome::Placed(bindings),
            None => AssignOutcome::Unplaced,
        })
    }
}

/// Test function-valued arguments using the caller's name resolution rule.
pub(super) fn writer_argument(call: &RCall, mut is_writer: impl FnMut(CallHead) -> bool) -> bool {
    let Ok(args) = call.arguments() else {
        return false;
    };
    let looks_up_strings = match call_head(call) {
        CallHead::Bare(name) => matches!(&*name, "do.call" | "match.fun"),
        head @ CallHead::Qualified { .. } => {
            head.is_base_qualified("do.call") || head.is_base_qualified("match.fun")
        },
        CallHead::Undecodable | CallHead::Dynamic => false,
    };
    args.items()
        .iter()
        .flatten()
        .filter_map(|arg| arg.value())
        .filter(|value| looks_up_strings || !is_string_literal(value))
        .any(|value| {
            let head = function_head(value);
            if matches!(head, CallHead::Dynamic) {
                return false;
            }
            is_writer(head)
        })
}

/// Whether `handlers` describe a function that may bind names: through a
/// source effect, or an assign effect.
pub(super) fn writes_names(handlers: &FunctionHandlers) -> bool {
    handlers.effects.source.is_some() || handlers.effects.assign.is_some()
}

/// Whether R may place `call`'s arguments differently than `matched` does,
/// for a handler whose effect depends on placement (see
/// [`EffectHandler::depends_on_placement()`]). Unplaced names, pipe splicing
/// and the arguments a forwarded `...` holds each make the placement
/// uncertain: `with(d, ex = body)` supplies `expr`, `d |> with(body)` is
/// `with(d, body)`, and `assign("b.R", ...)` writes `p` when `...` holds
/// `x = "p"`.
///
/// [`EffectHandler::depends_on_placement()`]: crate::effects::EffectHandler::depends_on_placement
pub(super) fn is_misplaced(
    call: &RCall,
    handlers: &EffectsHandlers,
    matched: &MatchedArguments,
) -> bool {
    let depends_on_placement = handlers.eval.is_some() ||
        handlers
            .arguments
            .is_some_and(|handler| handler.depends_on_placement()) ||
        handlers
            .source
            .is_some_and(|handler| handler.depends_on_placement()) ||
        handlers
            .assign
            .is_some_and(|handler| handler.depends_on_placement());

    if !depends_on_placement {
        return false;
    }
    is_native_pipe_rhs(call) || effects::forwards_dots(call) || matched.has_unplaced_name()
}

/// Whether R may place an attach call's arguments differently than its
/// handler does. Unlike `is_misplaced()`, partial names don't count, since
/// the handler reads them itself, as in `library(pkg, character = TRUE)`.
/// A pipe's left-hand side or a forwarded `...` may still supply the
/// package or `character.only`: `"grid" |> library(pkg)` attaches grid.
fn is_attach_misplaced(call: &RCall) -> bool {
    is_native_pipe_rhs(call) || effects::forwards_dots(call)
}

/// Whether `call` is the right-hand side of a native pipe, `lhs |> call`,
/// which R evaluates with `lhs` spliced in as the first argument.
fn is_native_pipe_rhs(call: &RCall) -> bool {
    let Some(parent) = call.syntax().parent().and_then(RBinaryExpression::cast) else {
        return false;
    };
    let Ok(operator) = parent.operator() else {
        return false;
    };
    operator.kind() == RSyntaxKind::PIPE &&
        parent
            .right()
            .is_ok_and(|right| right.syntax() == call.syntax())
}
