use std::borrow::Cow;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::RIdentifierExt;

use super::first_argument;
use super::scan::is_sole_expr_argument;
use super::scan::ScanBindings;
use super::SemanticIndexBuilder;
use crate::effects;
use crate::effects::AssignBinding;
use crate::effects::AttachTarget;
use crate::effects::CallContext;
use crate::effects::CalleeImport;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::CalleeUncertainty;
use crate::effects::DroppedAttach;
use crate::effects::EffectSite;
use crate::effects::Effects;
use crate::effects::EffectsHandlers;
use crate::effects::Formals;
use crate::effects::FunctionHandlers;
use crate::resolver::ImportsResolver;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::CalleeDependency;
use crate::semantic_index::CalleeUsage;
use crate::semantic_index::ScopeId;
use crate::semantic_index::SemanticDiagnostic;

impl<R: ImportsResolver> SemanticIndexBuilder<R> {
    /// Resolve `call`'s effects, including whether it may write unknown names
    /// or call a function other than the one the handlers describe.
    /// A call without effect handlers has empty effects.
    pub(super) fn resolve_effects(&mut self, call: &RCall) -> CallEffects {
        let resolution = self.resolve_callee(call);
        if let Some(reason) = resolution.ambiguity(FunctionHandlers::has_effects) {
            self.record_call_ambiguity(call, reason);
        }
        let uncertain_callee = resolution.is_uncertain(FunctionHandlers::has_effects);
        let Some(handlers) = resolution.handlers.map(|handlers| handlers.effects) else {
            return CallEffects {
                unknown_write: self.may_write_unknown_names(call, &resolution),
                ..CallEffects::default()
            };
        };

        // When R may place the arguments differently than the scan, a placed
        // source path or assigned name may be the wrong one, so these effects
        // are dropped and the call counts as an unknown write. The argument
        // effects are kept for the walk's scopes, but the scan withholds
        // values in every argument.
        let misplaced = is_misplaced(call, &handlers);

        let mut bindings = ScanBindings { builder: self };
        let mut ctx = CallContext::new(&mut bindings);

        let arguments = handlers
            .arguments
            .and_then(|handler| handler.resolve(call, &mut ctx));
        let attach = handlers
            .attach
            .and_then(|handler| handler.resolve(call, &mut ctx));
        let source = handlers
            .source
            .filter(|_| !misplaced)
            .and_then(|handler| handler.resolve(call, &mut ctx));
        let dynamic_source = handlers.source.is_some() && source.is_none();
        let assign = handlers
            .assign
            .filter(|_| !misplaced)
            .and_then(|handler| handler.resolve(EffectSite::Call(call), &mut ctx));

        let mut supplied_env_arguments = Vec::new();
        if let Some(handler) = handlers.arguments {
            supplied_env_arguments.extend(handler.supplied_env_arguments(call));
        }
        if let Some(handler) = handlers.assign {
            supplied_env_arguments.extend(handler.supplied_env_arguments(call));
        }

        let callee_imports = ctx.into_callee_imports();
        self.record_callee_imports(callee_imports);
        self.scan.has_dynamic_source |= dynamic_source;

        let attach = attach.and_then(|target| match target {
            AttachTarget::Static(name) => Some(name),
            AttachTarget::Dynamic(fallback) => {
                self.scan.has_dynamic_attach = true;
                fallback
            },
        });

        // A `source()` whose path is unknown may bind any name. An unplaced
        // assign effect, such as `assign(..., envir = e)`, may also overwrite
        // any tracked binding. A `source()` with known paths is left to the
        // scan, which knows whether each path resolved (see `scan_call()`).
        let unknown_write =
            misplaced || dynamic_source || (handlers.assign.is_some() && assign.is_none());

        CallEffects {
            effects: Effects {
                arguments,
                attach,
                source,
                assign,
            },
            unknown_write,
            uncertain_callee,
            misplaced,
            supplied_env_arguments,
        }
    }

    /// Whether a call without effect handlers may still reach a function that
    /// binds names the scan can't identify:
    ///
    /// - A dropped attach may supply a function with a source or assign effect.
    /// - A local binding doesn't prove that the annotated function it shadows
    ///   won't run: R skips a non-function binding in call position, and a
    ///   binding made in a call argument may not have happened. So
    ///   `assign <- FALSE; assign("p", v)` may still write `p`.
    /// - `eval()` with any argument besides `expr` may evaluate in an
    ///   environment the scan can't identify, which may be the current frame.
    ///   A bare `eval` counts whichever package supplies it: if another
    ///   package masks base, counting it only loses values.
    ///
    /// Any other call is assumed to write only its own frame, including calls
    /// to functions defined in the file and `eval(expr)`.
    fn may_write_unknown_names(&mut self, call: &RCall, resolution: &CalleeResolution) -> bool {
        if resolution.ambiguity(writes_names).is_some() {
            return true;
        }

        let Ok(func) = call.function() else {
            return false;
        };
        match (&func, resolution.origin) {
            (AnyRExpression::RIdentifier(ident), CalleeOrigin::Local) => {
                let name = ident.name_text();
                effects::annotates(&name) &&
                    self.resolve_attached_effects(&name)
                        .is_some_and(|handlers| writes_names(&handlers))
            },
            (AnyRExpression::RIdentifier(ident), CalleeOrigin::Import) => {
                ident.name_text() == "eval" && !is_sole_expr_argument(call)
            },
            (AnyRExpression::RNamespaceExpression(ns_expr), CalleeOrigin::Qualified) => {
                is_base_qualified(ns_expr, "eval") && !is_sole_expr_argument(call)
            },
            _ => false,
        }
    }

    /// The `quote()` call in `eval(quote(expr))`, when each call has the
    /// sole-`expr` shape and certainly reaches base's function. R then
    /// evaluates `expr` in the current frame, as `evalq(expr)` does.
    pub(super) fn eval_quote_argument(&mut self, call: &RCall) -> Option<RCall> {
        if !is_sole_expr_argument(call) || !self.certainly_calls_base(call, "eval") {
            return None;
        }
        let AnyRExpression::RCall(quoted) = first_argument(call)? else {
            return None;
        };
        if !is_sole_expr_argument(&quoted) || !self.certainly_calls_base(&quoted, "quote") {
            return None;
        }
        Some(quoted)
    }

    /// Whether `call` is `base::name()`, or a bare `name()` that no local
    /// binding, write or lazy shadow may make reach another function. As
    /// for `may_write_unknown_names()`, a bare name counts whichever package
    /// supplies it.
    fn certainly_calls_base(&mut self, call: &RCall, name: &str) -> bool {
        let Ok(func) = call.function() else {
            return false;
        };
        match &func {
            AnyRExpression::RIdentifier(ident) => {
                if ident.name_text() != name {
                    return false;
                }
                // `resolve_symbol()` returns before its rebinding checks for
                // a name no package annotates, such as `eval`, so repeat
                // them here.
                let resolution = self.resolve_symbol(name);
                resolution.origin == CalleeOrigin::Import &&
                    !resolution.is_uncertain(|_| true) &&
                    !self.callee_may_be_rebound(name) &&
                    self.is_lazily_shadowed(name).is_none()
            },
            AnyRExpression::RNamespaceExpression(ns_expr) => is_base_qualified(ns_expr, name),
            _ => false,
        }
    }

    /// Resolve during the scan, not the walk, because bare names depend on
    /// flow-precise bindings and attachments at the call site. Qualified names
    /// bypass those bindings, and the `sourceDir()` idiom overrides the handlers
    /// that name lookup finds.
    ///
    /// Lookup returns uncertainty without emitting diagnostics. Effect handling
    /// and static evaluation each use [`CalleeResolution::ambiguity()`] to
    /// report only uncertainty relevant to the handlers they need.
    pub(super) fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution {
        let Ok(func) = call.function() else {
            return CalleeResolution::settled(CalleeOrigin::Dynamic, None);
        };

        match &func {
            AnyRExpression::RIdentifier(ident) => {
                let name = ident.name_text();
                let resolution = self.resolve_symbol(&name);

                // Local bindings must not disable the `sourceDir()` idiom,
                // which is usually defined in the file itself. Keep the lookup
                // origin, but discard its uncertainty because the idiom's
                // handlers apply regardless of which binding the name resolves to.
                match effects::source_dir_idiom(&name) {
                    Some(handlers) => CalleeResolution::settled(resolution.origin, Some(*handlers)),
                    None => resolution,
                }
            },

            AnyRExpression::RNamespaceExpression(ns_expr) => CalleeResolution::settled(
                CalleeOrigin::Qualified,
                self.resolve_qualified_effects(ns_expr),
            ),

            _ => CalleeResolution::settled(CalleeOrigin::Dynamic, None),
        }
    }

    fn resolve_qualified_effects(
        &mut self,
        ns_expr: &RNamespaceExpression,
    ) -> Option<FunctionHandlers> {
        let pkg = ns_expr.left().ok()?.identifier_text()?;
        let func_name = ns_expr.right().ok()?.identifier_text()?;

        if !effects::annotates(&func_name) {
            return None;
        }

        self.resolver.resolve_qualified_effects(&pkg, &func_name)
    }

    /// Local bindings take precedence over both dropped attaches and lazy
    /// ancestor bindings. Calls and binding operators share this lookup.
    fn resolve_symbol(&mut self, sym: &str) -> CalleeResolution {
        // First check for a local definition (which in the future may
        // carry declared effects that we resolve here).
        if self.scan.bound_so_far.is_bound(sym) {
            return CalleeResolution::settled(CalleeOrigin::Local, self.resolve_local_effects(sym));
        }

        // Bail early if it is known that no package annotates this name
        // with effects. This speeds up the common case of no known annotations.
        if !effects::annotates(sym) {
            return CalleeResolution::settled(CalleeOrigin::Import, None);
        }

        // Now check imports since the symbol is locally unbound
        let handlers = self.resolve_attached_effects(sym);

        let (uncertainty, masked) = match handlers {
            Some(_) => (
                self.is_lazily_shadowed(sym)
                    .map(|overwrite_range| CalleeUncertainty::LazyShadow { overwrite_range }),
                self.dropped_attach_binds(sym),
            ),
            None => (self.conditional_attach_uncertainty(sym), false),
        };

        CalleeResolution::new(CalleeOrigin::Import, handlers, uncertainty)
            .with_may_be_rebound(masked || self.callee_may_be_rebound(sym))
    }

    /// The handlers of the function `sym` reaches on the scan unit's search
    /// path, ignoring local bindings.
    fn resolve_attached_effects(&mut self, sym: &str) -> Option<FunctionHandlers> {
        let attached = attach_search_path(
            &self.scan.attached_inherited,
            self.scan.attached_so_far.packages(),
        );
        self.resolver.resolve_effects(sym, &attached)
    }

    fn record_call_ambiguity(&mut self, call: &RCall, reason: AmbiguityReason) {
        let Ok(AnyRExpression::RIdentifier(ident)) = call.function() else {
            return;
        };
        self.record_ambiguity(
            &ident.name_text(),
            call.syntax().text_trimmed_range(),
            reason,
        );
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
    fn record_callee_imports(&mut self, callee_imports: Vec<CalleeImport>) {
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
        self.diagnostics
            .push(SemanticDiagnostic::AmbiguousCalleeResolution {
                name: name.to_string(),
                call_range,
                reason,
            });
    }

    /// Local resolver for declared effects, mirroring the imports resolver's
    /// `resolve_effects()` method on the cross-file side.
    ///
    /// TODO(nse, annotations): Resolve effects declare()'d on local functions.
    ///
    /// TODO(nse, inference): Infer effects from local function bodies. Calling
    /// `g()` should apply the attach in `g <- function() library(shiny)`. Mutual
    /// recursion needs a fixed point.
    fn resolve_local_effects(&self, _name: &str) -> Option<FunctionHandlers> {
        None
    }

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
            return resolution
                .ambiguity(writes_names)
                .is_some()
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

    /// Detect ambiguities caused by laziness.
    ///
    /// We've recognized an effect for `name` (NSE scope or attach) because it
    /// was locally unbound at the current flow cursor and eager-flow resolution
    /// found an effect. If we're in a lazy context, that decision could be
    /// wrong: an enclosing scope may bind `name` with a timing we can't pin
    /// down, either a later assignment, or one from another deferred body that
    /// could run before or after us. We detect this ambiguity here so it can be
    /// linted.
    ///
    /// Returns the site of the shadowing binding.
    fn is_lazily_shadowed(&self, name: &str) -> Option<TextRange> {
        let mut open_scopes = self.scan.open_scopes.iter().rev();
        match open_scopes.next() {
            // Search the body's ancestors from the inside out for a binding of
            // `name` we can't order against the body (see the doc above). Here
            // the body is the innermost open scope, e.g. a `local()` /
            // `on_load()` body the scan entered before the walk gave it an
            // arena scope. Its ancestors are the frames beneath it, then the
            // arena scopes from `current_scope` out (included). The `None` arm
            // is the mirror case, where `current_scope` is the body itself and
            // the walk starts at its parent.
            Some(body) => {
                let mut crossed_lazy = body.kind.is_lazy();
                for scope in open_scopes {
                    if crossed_lazy {
                        if let Some(range) = scope.bindings.binding_range(name) {
                            return Some(range);
                        }
                    }
                    if scope.kind.is_lazy() {
                        crossed_lazy = true;
                    }
                }

                self.lazy_shadow_in_arena(name, Some(self.current_scope), crossed_lazy)
            },

            // No frames: the body is `current_scope` itself (a function or
            // other lazy context like `reactive()`, scanned at walk time), so
            // its ancestors start at its parent.
            None => self.lazy_shadow_in_arena(
                name,
                self.scopes[self.current_scope].parent,
                self.scopes[self.current_scope].kind.is_lazy(),
            ),
        }
    }

    /// Walk arena scopes outward from `start`, returning the first that binds
    /// `name` after a lazy boundary has been crossed.
    fn lazy_shadow_in_arena(
        &self,
        name: &str,
        start: Option<ScopeId>,
        mut crossed_lazy: bool,
    ) -> Option<TextRange> {
        let mut scope = start;

        while let Some(s) = scope {
            if crossed_lazy {
                if let Some(range) = self.scope_binding_range(s, name) {
                    return Some(range);
                }
            }
            if self.scopes[s].kind.is_lazy() {
                crossed_lazy = true;
            }
            scope = self.scopes[s].parent;
        }

        None
    }

    /// Probe dropped attaches independently, in reverse attach order, so each
    /// consumer can report the most recent candidate with the handler it needs.
    /// This does not reconstruct the runtime search path.
    ///
    /// The probe sees only attaches reachable from the callee's scan. Attaches
    /// in sibling lazy bodies are not in that set, even if those bodies could
    /// run before the callee.
    fn conditional_attach_uncertainty(&mut self, sym: &str) -> Option<CalleeUncertainty> {
        let candidates: Vec<DroppedAttach> = self
            .dropped_attaches()
            .into_iter()
            .rev()
            .filter_map(|(package, attach_range)| {
                let handlers = self
                    .resolver
                    .resolve_effects(sym, std::slice::from_ref(&package))?;
                Some(DroppedAttach {
                    package,
                    attach_range,
                    handlers,
                })
            })
            .collect();

        (!candidates.is_empty()).then_some(CalleeUncertainty::ConditionalAttach(candidates))
    }

    /// Whether a dropped attach may bind `sym` in front of the handlers that
    /// lookup found, as in `if (k) library(pkg); c("a.R")` where `pkg`
    /// exports a `c()` that the registry doesn't annotate. Unlike
    /// `conditional_attach_uncertainty()`, this asks whether the package binds
    /// the name at all, through [`ImportsResolver::binding_package()`]. A
    /// resolver without export data reports no binding, so this check relies
    /// on the resolver knowing package exports.
    fn dropped_attach_binds(&mut self, sym: &str) -> bool {
        self.dropped_attaches().into_iter().any(|(package, _)| {
            let attached = std::slice::from_ref(&package);
            self.resolver.binding_package(sym, attached).as_ref() == Some(&package)
        })
    }

    /// Attaches dropped at a branch or loop join: in `attached_anywhere` but
    /// off the search path. In attach order.
    fn dropped_attaches(&self) -> Vec<(String, TextRange)> {
        let search_path = attach_search_path(
            &self.scan.attached_inherited,
            self.scan.attached_so_far.packages(),
        );
        self.scan
            .attached_anywhere
            .iter()
            .filter(|(package, _)| !search_path.contains(package))
            .cloned()
            .collect()
    }
}

/// Whether `handlers` describe a function that may bind names: through a
/// source effect, or an assign effect.
fn writes_names(handlers: &FunctionHandlers) -> bool {
    handlers.effects.source.is_some() || handlers.effects.assign.is_some()
}

/// Whether `ns_expr` is `base::name`.
fn is_base_qualified(ns_expr: &RNamespaceExpression, name: &str) -> bool {
    let package = ns_expr.left().ok().and_then(|left| left.identifier_text());
    let function = ns_expr
        .right()
        .ok()
        .and_then(|right| right.identifier_text());
    package.as_deref() == Some("base") && function.as_deref() == Some(name)
}

/// Whether R may place `call`'s arguments differently than the scan does, for
/// a handler whose effect depends on placement (see
/// [`EffectHandler::placement_formals()`]). The scan doesn't implement partial
/// matching or pipe splicing, so either one makes the placement uncertain:
/// `with(d, ex = body)` supplies `expr`, and `d |> with(body)` is
/// `with(d, body)`.
///
/// [`EffectHandler::placement_formals()`]: crate::effects::EffectHandler::placement_formals
fn is_misplaced(call: &RCall, handlers: &EffectsHandlers) -> bool {
    let placement_formals: Vec<Formals> = [
        handlers
            .arguments
            .and_then(|handler| handler.placement_formals()),
        handlers
            .source
            .and_then(|handler| handler.placement_formals()),
        handlers
            .assign
            .and_then(|handler| handler.placement_formals()),
    ]
    .into_iter()
    .flatten()
    .collect();

    if placement_formals.is_empty() {
        return false;
    }
    is_native_pipe_rhs(call) ||
        placement_formals
            .iter()
            .any(|formals| effects::has_inexact_name(call, formals))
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

/// What the scan needs from a call's effect handlers.
#[derive(Default)]
pub(super) struct CallEffects {
    pub(super) effects: Effects,
    /// The call may overwrite any tracked binding. See `unknown_write()`.
    pub(super) unknown_write: bool,
    /// R may call another function than the handlers describe (see
    /// [`CalleeResolution::is_uncertain()`]), so it may not apply the
    /// argument effects they declare.
    pub(super) uncertain_callee: bool,
    /// R may place the arguments differently than the scan (see
    /// `is_misplaced()`), so no argument reads or establishes values.
    pub(super) misplaced: bool,
    /// Ranges of argument values evaluated in an environment the call
    /// supplies, which read no values.
    pub(super) supplied_env_arguments: Vec<TextRange>,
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

/// The packages seen in a scan unit: what it inherited at its definition point,
/// then the eager linear set. Used for resolution of effect annotations within
/// that scan unit.
///
/// The two halves only differ for a lazy body defined inside a branch that
/// attached: the join dropped that package from `attached_so_far`, and the
/// inherited half is what keeps it reachable.
pub(super) fn attach_search_path<'a>(
    inherited: &'a [String],
    so_far: &'a [String],
) -> Cow<'a, [String]> {
    if inherited.is_empty() {
        return Cow::Borrowed(so_far);
    }

    let mut path = inherited.to_vec();
    path.extend_from_slice(so_far);
    Cow::Owned(path)
}
