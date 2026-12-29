//! What a declaration does at a call. Each operation of the vocabulary is
//! implemented once here, and reads the arguments its operands name through
//! the call's match to the declaration's signature ([`CallMatch`]). No rule
//! here is keyed by a function's name: `bquote()`, `substitute()`, `c()` and
//! `library()` behave as they do because their declarations use the
//! `Bquote()`, `Substitute()`, `Combine()` and `Attach()` operations.

mod bquote;
mod combine;
mod substitute;

use aether_syntax::AnyRExpression;
use aether_syntax::RBinaryExpression;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use oak_core::call::evaluated_call;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RIdentifierExt;

use crate::builder::call_head;
use crate::builder::CallHead;
use crate::declaration::ArgumentVisit;
use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EnvOperand;
use crate::declaration::Hole;
use crate::declaration::Lookup;
use crate::declaration::Operand;
use crate::declaration::TypeExpr;
use crate::effects::call_match::ArgumentEffect;
use crate::effects::call_match::ArgumentOrder;
use crate::effects::call_match::CallMatch;
use crate::effects::call_match::Placement;
use crate::effects::literal_string;
use crate::effects::operand::CallEnv;
use crate::effects::operand::CallOperands;
use crate::effects::operand::FormalValue;
use crate::effects::operand::SyntaxReader;
use crate::effects::resolve_quoted_symbol_or_string;
use crate::effects::ArgumentDomain;
use crate::effects::AssignBinding;
use crate::effects::AssignTarget;
use crate::effects::AssignWrite;
use crate::effects::AttachTarget;
use crate::effects::CallContext;
use crate::effects::DeclarationTable;
use crate::effects::DeclaredResult;
use crate::effects::DeferredSource;
use crate::effects::Domain;
use crate::effects::EnclosingWrite;
use crate::effects::RangedAstPtr;
use crate::effects::ResolvedArgumentEffect;
use crate::effects::ReturnedOperand;
use crate::effects::SelectedEnv;
use crate::effects::SourceEffect;
use crate::effects::SourcePlan;
use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::resolver::ImportsResolver;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::signature::EnvOperation;
use crate::signature::FormalDefault;
use crate::signature::MatchedArguments;
use crate::value::Value;
use crate::value_eval::literal_value;
use crate::value_eval::within_budget;
use crate::value_eval::ValueBudget;

/// How a call treats one of its arguments, compared between the callee the
/// scan chose and an alternative one. Only visits that follow from the call's
/// syntax have one: `Bquote()` and `Substitute()` read bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArgumentTreatment {
    Quote,
    EvalQ {
        scope: EvalQScope,
        timing: EvalTiming,
    },
}

/// Where a block evaluated in place runs, as one of the scope kinds the index
/// has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvalQScope {
    env: EvalEnv,
    /// Whether Oak identified the environment. When it didn't, the block is
    /// analyzed in a nested scope under the caller's frame, while R may run
    /// it in the caller's frame itself (`evalq(x <- 2, e)` with `e` the
    /// caller's environment, or `evalq(x <- 2, NULL)`, which writes into
    /// `enclos`). The scan then treats the block as evaluated in an
    /// environment the call supplies, so it reads no tracked values and its
    /// writes drop the caller's values of the names they bind.
    identified: bool,
}

impl EvalQScope {
    /// The in-place environment `env` at a call in a global scope or not.
    ///
    /// The index has three places a block can run: the scope containing the
    /// call, a nested scope under it, and, at the top level of a file, the
    /// global environment, which is that scope. Any other environment takes
    /// the nested fallback. `enclos` only says where lookups continue when
    /// `envir` is not an environment; the index's one nested scope kind
    /// already continues in the caller, so `enclos` doesn't change the scope.
    fn new(env: CallEnv) -> Self {
        let (env, identified) = match env {
            CallEnv::Caller => (EvalEnv::Current, true),
            CallEnv::NewUnderCaller => (EvalEnv::Nested, true),
            CallEnv::Global | CallEnv::Unknown => (EvalEnv::Nested, false),
        };
        Self { env, identified }
    }
}

impl Declaration {
    /// Whether a call has an effect the scan applies: an argument visit, an
    /// attach, a source, an assign, a binding operator, an evaluated value
    /// or an early return.
    pub fn has_effects(&self) -> bool {
        self.has_effects_besides_return() || self.has_return_early()
    }

    /// [`Self::has_effects()`] without an early return. An early return
    /// changes nothing where no function or evaluated body encloses the
    /// call, so the scan asks separately whether it applies.
    pub fn has_effects_besides_return(&self) -> bool {
        self.has_argument_effects() ||
            self.has_attach() ||
            self.has_source() ||
            self.has_assign() ||
            self.has_eval()
    }

    /// Whether static evaluation can compute a call's value.
    pub fn has_value(&self) -> bool {
        self.combine().is_some()
    }

    /// Whether the callee evaluates its arguments before it checks them,
    /// as the primitive `c()` that `Combine` describes does: its options are
    /// validated after the elements are evaluated. Closures match their
    /// arguments before forcing any.
    pub fn matches_after_evaluation(&self) -> bool {
        if self.has_value() {
            return true;
        }
        // The zero-argument stubs that return the global environment
        // unconditionally describe one builtin and its alias.
        let Some(Operand::Type(TypeExpr::Environment(Some(operand)))) = self.return_operand()
        else {
            return false;
        };
        self.signature().formals().is_empty() &&
            matches!(
                **operand,
                Operand::Hole(Hole::Environment(EnvOperand::Operation(
                    EnvOperation::GlobalEnv
                )))
            )
    }

    /// Whether to ignore argument tags, as R does for `return(result = x)`.
    /// The primitive has no formals. Its synthetic `value = NULL` names the
    /// operand and gives its default, not a name callers must match.
    ///
    /// Oak uses [`match_arguments_by_position()`](crate::signature::match_arguments_by_position)
    /// when `ReturnEarly()` forces the declaration's only formal and that
    /// formal isn't `...`. Other declarations use closure matching with
    /// [`match_arguments()`](crate::signature::match_arguments).
    pub fn matches_by_position(&self) -> bool {
        let [formal] = self.signature().formals() else {
            return false;
        };
        // With one formal, the forced hole can only name it.
        formal.name() != "..." && matches!(self.return_early(), Some(Operand::Hole(Hole::Force(_))))
    }

    /// Whether the scan selects this declaration as a handler. Tags, lookup
    /// operations and a type alone don't count, even when a lookup supplies
    /// the result. Calls with a
    /// handler skip the ordinary writer check on their arguments.
    pub fn is_semantic(&self) -> bool {
        self.has_effects() ||
            self.has_value() ||
            self.produces_environment() ||
            self.returns_quoted_formal().is_some()
    }

    /// Whether a call may bind names: through a source, an assign or a
    /// binding operator.
    pub fn writes_names(&self) -> bool {
        self.has_source() || self.has_assign()
    }

    /// A re-export or dataset mask can leave the callee uncertain. Without
    /// a selected handler, even `eval()` may run code that binds names.
    pub fn may_write_through_reexport_or_mask(&self) -> bool {
        self.writes_names() || self.has_eval()
    }

    pub fn has_attach(&self) -> bool {
        self.attach_operand().is_some()
    }

    pub fn has_source(&self) -> bool {
        self.source_operands().is_some()
    }

    /// Whether the declaration has an `Assign()` or a `BindingOperator`.
    pub fn has_assign(&self) -> bool {
        self.assign_operands().is_some() || self.binding_operator().is_some()
    }

    /// Whether the call evaluates a value as code, `Eval(.(x))`. Evaluating
    /// the written expression in place is an argument visit, not this.
    pub fn has_eval(&self) -> bool {
        self.indirect_eval().is_some()
    }

    pub fn has_argument_lookups(&self) -> bool {
        self.lookups().next().is_some()
    }

    /// Whether a lookup looks a function up by name (`MatchFun` or
    /// `GetFunction`), so that the index records it at the argument. A
    /// `Get` lookup is only probed by the writer check.
    pub fn publishes_argument_lookups(&self) -> bool {
        self.lookups().any(|(_, lookup)| lookup != Lookup::Get)
    }

    pub fn has_domains(&self) -> bool {
        self.package_domains().next().is_some()
    }

    /// The formal whose syntax the call returns unchanged,
    /// `Returns(.(substitute(expr)))` for `quote()`.
    pub fn returns_quoted_formal(&self) -> Option<&str> {
        match self.return_operand()? {
            Operand::Hole(Hole::Substitute(formal)) => Some(self.formal(*formal).name()),
            _ => None,
        }
    }

    /// Whether the effects place evaluated bodies, source paths or assigned
    /// names through the matched arguments. When R may place the arguments
    /// differently than the matcher does (the input of a `%>%`, a
    /// forwarded `...`), the scan withholds values in every argument and
    /// drops the source and assign effects.
    ///
    /// Only eager bodies run before the call returns, in a frame the scan
    /// tracks. A lazy body (`on.exit()`, `reactive()`) inherits no values
    /// either way, and `Substitute` captures without evaluating.
    pub fn depends_on_placement(&self) -> bool {
        self.has_eval() ||
            self.has_source() ||
            self.assign_operands().is_some() ||
            self.visits().any(|(_, visit)| {
                matches!(
                    visit,
                    ArgumentVisit::InPlace {
                        timing: EvalTiming::Eager,
                        ..
                    } | ArgumentVisit::Bquote { .. }
                )
            })
    }

    /// Whether a formal isn't an ordinary argument: the call captures it,
    /// evaluates it in place, or reads it as `bquote()` or `substitute()`
    /// does. Without one, every argument of a call R accepts is an ordinary
    /// argument, though an `Assign()` value may be evaluated in another
    /// environment, and the arguments of a misplaced call may be too (see
    /// [`CallMatch::argument_effects()`]).
    pub fn has_argument_effects(&self) -> bool {
        self.visits().next().is_some()
    }
}

impl CallMatch<'_> {
    /// What the call does with each argument, in call order, or `None` when
    /// every argument is an ordinary one evaluated in the caller's frame.
    ///
    /// A call R rejects evaluates no argument, so each one is inert. When R
    /// may place the arguments differently than the match does (see
    /// [`CallMatch::is_misplaced()`]), every argument may be evaluated
    /// elsewhere.
    pub fn argument_effects(&self, ctx: &mut CallContext<'_>) -> Option<Vec<ArgumentEffect>> {
        if self.is_rejected() {
            return Some(inert_arguments(self.matched.len()));
        }
        let declaration = self.declaration;
        let misplaced = self.is_misplaced();
        let delayed = self.delayed_value();
        if !declaration.has_argument_effects() && !misplaced && delayed.is_none() {
            return None;
        }
        let operands = self.operands();
        let is_global = ctx.current_scope_is_global();
        // Siblings cannot change a frame fixed by the declaration. A supplied
        // environment can move ahead of captured code only if it crosses no
        // effects. In particular `delayedAssign()` forces `x` before `assign.env`.
        let captured = |name: &str| {
            declaration.visit_of(name).is_some() || delayed.is_some_and(|(value, _)| value == name)
        };
        // A handler follows call order unless an environment read must
        // cross captured code. The same code is exempt from the inertness
        // check because it runs after the environment is read.
        let mut supplied = false;
        let mut saw_code = false;
        let mut reorder = false;
        for argument in self.matched.arguments() {
            let (Some(name), Some(_)) = (argument.formal, argument.value) else {
                continue;
            };
            if declaration.environment_argument(name) {
                supplied = true;
                reorder |= saw_code;
            }
            saw_code |= captured(name);
        }
        let in_order = !misplaced && (!supplied || self.other_arguments_inert(captured, ctx));
        let value_elsewhere = delayed.and_then(|(name, env)| {
            // A literal reads no bindings in `eval.env`.
            if literal_value(self.matched.get(name)?).is_some() {
                return None;
            }
            let env = match in_order {
                true => operands.environment(Some(env), ctx, is_global),
                false => CallEnv::Unknown,
            };
            (env != CallEnv::Caller).then_some((name, env))
        });
        let mut arguments = Vec::with_capacity(self.matched.len());
        for argument in self.matched.arguments() {
            let visit = argument
                .formal
                .and_then(|formal| declaration.visit_of(formal));
            let (effect, mut elsewhere) = match visit {
                Some(visit) => {
                    argument_effect(&operands, visit, argument.value, is_global, in_order, ctx)
                },
                _ => (None, None),
            };
            if let Some((_, env)) =
                value_elsewhere.filter(|(name, _)| argument.formal == Some(*name))
            {
                elsewhere = match elsewhere {
                    Some(other) if other != env => Some(CallEnv::Unknown),
                    _ => Some(env),
                };
            }
            if misplaced {
                elsewhere = Some(CallEnv::Unknown);
            }
            let order = if !reorder || !in_order {
                ArgumentOrder::Written
            } else if argument.formal.is_some_and(captured) {
                ArgumentOrder::AfterEnvironment
            } else if argument
                .formal
                .is_some_and(|name| declaration.environment_argument(name))
            {
                ArgumentOrder::BeforeCode
            } else {
                ArgumentOrder::Written
            };
            arguments.push(ArgumentEffect {
                uncertain: false,
                effect,
                elsewhere: elsewhere.is_some(),
                unplaced: elsewhere == Some(CallEnv::Unknown),
                order,
                delayed_value: delayed.is_some_and(|(value, _)| argument.formal == Some(value)),
                competitor_catches_return: false,
                also_captured: false,
            });
        }
        Some(arguments)
    }

    /// The captured `Assign()` value and its evaluation environment, as in
    /// `delayedAssign()` with `eval.env`.
    fn delayed_value(&self) -> Option<(&str, &Operand)> {
        let assign = self.declaration.assign_operands()?;
        let value_envir = assign.value_envir?;
        let Operand::Hole(Hole::Force(formal) | Hole::Substitute(formal)) = assign.value else {
            return None;
        };
        let value = self.declaration.formal(*formal).name();
        self.matched.supplies(value).then_some((value, value_envir))
    }

    /// How the call treats each argument it supplies, by position, read from
    /// the call's syntax alone. `None` when a visit reads bindings to decide,
    /// or when R may place the arguments differently or rejects the call.
    pub(crate) fn argument_treatment(
        &self,
        is_global: bool,
        declarations: &DeclarationTable,
    ) -> Option<Vec<(usize, ArgumentTreatment)>> {
        if self.placement() != Placement::Certain {
            return None;
        }
        let declaration = self.declaration;
        if !declaration.has_argument_effects() {
            return Some(Vec::new());
        }
        let reads_bindings = declaration.visits().any(|(_, visit)| {
            matches!(
                visit,
                ArgumentVisit::Bquote { .. } | ArgumentVisit::Substitute { .. }
            )
        });
        if reads_bindings {
            return None;
        }
        let operands = self.operands();
        Some(
            self.matched
                .arguments()
                .enumerate()
                .filter_map(|(index, argument)| {
                    argument.value?;
                    let treatment = match declaration.visit_of(argument.formal?)? {
                        ArgumentVisit::Capture => ArgumentTreatment::Quote,
                        ArgumentVisit::InPlace { envir, timing, .. } => {
                            let env = operands.environment(
                                envir,
                                &mut SyntaxReader::Comparison(declarations),
                                is_global,
                            );
                            ArgumentTreatment::EvalQ {
                                scope: EvalQScope::new(env),
                                timing,
                            }
                        },
                        _ => return None,
                    };
                    Some((index, treatment))
                })
                .collect(),
        )
    }

    /// The package `Attach()` attaches, or `None` when the declaration has no
    /// `Attach()`, R rejects the call, or the call names no package
    /// (`library()`). A package Oak can't name is `Dynamic`, as is any
    /// package when R may place the arguments differently: the input of a
    /// `%>%` or a forwarded `...` may supply the package or
    /// `character.only`, and `"grid" %>% library(pkg)` attaches grid.
    ///
    /// When a flag that isn't a known logical chooses between reading the
    /// package quoted or evaluated (`character.only = flag`), both readings
    /// are tried, and the package is known only when they agree:
    /// `library("grid", character.only = flag)` attaches grid either way,
    /// while `library(grid, character.only = flag)` may attach the package
    /// named by the value of `grid`. Then the packages either reading names
    /// are the dynamic attach's candidates.
    pub fn attach(&self, ctx: &mut CallContext<'_>) -> Option<AttachTarget> {
        let package = self.declaration.attach_operand()?;
        match self.placement() {
            Placement::Rejected => return None,
            Placement::Uncertain => {
                return Some(AttachTarget::Dynamic {
                    candidates: Vec::new(),
                });
            },
            Placement::Certain => {},
        }
        match attach_name(&self.operands(), package, ctx) {
            AttachName::Omitted => None,
            AttachName::Static(name) => Some(AttachTarget::Static(name)),
            AttachName::Dynamic { candidates } => {
                if !candidates.is_empty() {
                    log::trace!(
                        "Attach at {:?} unresolved: a flag that selects how the package is read is not a known logical value, and the readings differ",
                        self.call.syntax().text_trimmed_range()
                    );
                }
                Some(AttachTarget::Dynamic { candidates })
            },
        }
    }

    /// The files `Source` runs and the environment it runs them in, or `None`
    /// when the declaration has no `Source`, R rejects the call, or Oak can't
    /// tell either.
    pub fn source(&self, ctx: &mut CallContext<'_>) -> Option<SourceEffect> {
        match self.source_resolution(ctx, false) {
            SourcePlan::Resolved(effect) => Some(effect),
            SourcePlan::Deferred(_) | SourcePlan::Unresolved => None,
        }
    }

    /// Like [`Self::source()`], but if the path is a call that static
    /// evaluation can't fold, let the scan use that call's result. Only
    /// the path is deferred. Read the environment at the call head.
    pub(crate) fn source_deferring_calls(&self, ctx: &mut CallContext<'_>) -> SourcePlan {
        self.source_resolution(ctx, true)
    }

    fn source_resolution(&self, ctx: &mut CallContext<'_>, defer_calls: bool) -> SourcePlan {
        let Some((path, envir, target)) = self.declaration.source_operands() else {
            return SourcePlan::Unresolved;
        };
        let unresolved = |reason: &str| {
            log::trace!(
                "Source call at {:?} unresolved: {reason}",
                self.call.syntax().text_trimmed_range()
            );
            SourcePlan::Unresolved
        };
        match self.placement() {
            Placement::Rejected => {
                return unresolved("arguments do not match the source signature");
            },
            Placement::Uncertain => return unresolved("argument placement is uncertain"),
            Placement::Certain => {},
        }
        let operands = self.operands();

        let Some(path) = operands.select(path, ctx) else {
            return unresolved("a flag that selects the path is not a known logical value");
        };
        let Operand::Hole(Hole::Force(formal)) = path else {
            return unresolved("the path is not a formal's value");
        };
        // If we defer the path, its dependencies come from the argument
        // visit instead of the failed probe.
        let (probed, mut probe) =
            ctx.isolated_evidence(|ctx| match operands.formal_value(*formal) {
                FormalValue::Supplied(value) => Some(ctx.resolve_static_character(value)),
                FormalValue::Default(_) | FormalValue::Missing => None,
            });
        let paths = match operands.formal_value(*formal) {
            FormalValue::Supplied(value) => match probed.flatten() {
                Some(paths) => {
                    ctx.add_evidence(std::mem::take(&mut probe));
                    Ok(paths)
                },
                None => {
                    let operand = strip_parentheses(value.clone());
                    if defer_calls && evaluated_call(&operand).is_some() {
                        Err(operand)
                    } else {
                        ctx.add_evidence(probe);
                        let range = value.syntax().text_trimmed_range();
                        if let AnyRExpression::RIdentifier(ident) = value {
                            log::trace!("Source path at {range:?} unresolved: no static character value for `{}`", ident.name_text());
                        } else {
                            log::trace!("Source path at {range:?} unresolved: expression has no static character value");
                        }
                        return SourcePlan::Unresolved;
                    }
                },
            },
            FormalValue::Default(FormalDefault::Value(value)) => {
                match value.clone().into_character() {
                    Some(paths) => Ok(paths),
                    None => return unresolved("the default path is not a character vector"),
                }
            },
            FormalValue::Default(_) | FormalValue::Missing => {
                return unresolved("no path argument or default path");
            },
        };

        if target == SourceTarget::File && paths.as_ref().is_ok_and(|paths| paths.len() != 1) {
            return unresolved("expected exactly one file path");
        }

        // Only a known path needs a destination. In particular, a frame
        // lookup cannot explain a source whose path was already unknown.
        // A deferred path isn't known yet, so the destination's evidence
        // stays apart from the context's until the path resolves.
        let resolve_env = |ctx: &mut CallContext<'_>| {
            let Some(envir) = operands.select(envir, ctx) else {
                return Err("the environment condition is unknown");
            };
            if self.environment_may_change(envir, ctx) {
                return Err("an argument may change the supplied environment");
            }
            match operands.raw_environment(Some(envir), ctx) {
                CallEnv::Caller => Ok(SelectedEnv::Caller),
                CallEnv::Global => Ok(SelectedEnv::Global),
                CallEnv::NewUnderCaller | CallEnv::Unknown => {
                    Err("explicit environment is not tracked")
                },
            }
        };
        let (env, destination) = if paths.is_err() {
            let (env, destination) = ctx.isolated_evidence(resolve_env);
            (env, Some(destination))
        } else {
            (resolve_env(ctx), None)
        };
        let env = match env {
            Ok(env) => env,
            Err(reason) => {
                // Without a known environment we can't defer the path, so
                // the failed probe is our only record of its dependencies.
                if paths.is_err() {
                    ctx.add_evidence(probe);
                }
                return unresolved(reason);
            },
        };
        match paths {
            Ok(paths) => SourcePlan::Resolved(SourceEffect::new(paths, target, env)),
            Err(operand) => SourcePlan::Deferred(DeferredSource {
                operand,
                target,
                env,
                destination: destination.unwrap_or_default(),
            }),
        }
    }

    /// `None` unless `ReturnEarly()` reads a formal. If the match doesn't
    /// identify which argument supplies it, the return value is unknown.
    pub(crate) fn returned_operand(&self) -> Option<ReturnedOperand> {
        let Some(Operand::Hole(Hole::Force(formal))) = self.declaration.return_early() else {
            return None;
        };
        if self.placement() != Placement::Certain {
            return Some(ReturnedOperand::Unknown);
        }
        Some(match self.operands().formal_value(*formal) {
            FormalValue::Supplied(value) => ReturnedOperand::Supplied(value.clone()),
            FormalValue::Default(FormalDefault::Value(value)) => {
                ReturnedOperand::Value(value.clone())
            },
            FormalValue::Default(_) | FormalValue::Missing => ReturnedOperand::Unknown,
        })
    }

    /// What `Assign` writes, or `None` when the declaration has no `Assign`
    /// or the call is rejected or misplaced. The name and the destination
    /// are kept even when no binding is published.
    ///
    /// A binding needs a static name and a write that starts in the caller's
    /// frame. With an `inherits` that is or may be `TRUE`, R binds the name
    /// in the first environment from the target up that already binds it.
    /// An omitted environment keeps its binding in the caller's frame in the
    /// index, and [`AssignBinding::inherits`] tells the scan that the write
    /// may reach an enclosing frame. An explicit environment gets no binding
    /// in that case, even `environment()`, but its target still says where
    /// the search starts.
    ///
    /// [`AssignTarget::Global`] distinguishes an explicit global environment
    /// from the caller even at file scope, where the binding is published.
    pub fn assign(&self, ctx: &mut CallContext<'_>) -> Option<AssignWrite> {
        let assign = self.declaration.assign_operands()?;
        if self.is_rejected() || self.is_misplaced() {
            return None;
        }
        let operands = self.operands();
        let unresolved = |reason: &str| {
            log::trace!(
                "Assign call at {:?}: no caller binding recorded: {reason}",
                self.call.syntax().text_trimmed_range()
            );
        };
        let name_expr = operands.supplied_expression(assign.name);
        let name = name_expr.and_then(|expr| ctx.resolve_static_string(expr));
        let Some(envir) = operands.select(assign.envir, ctx) else {
            unresolved("the target environment is unknown");
            return Some(AssignWrite {
                name,
                binding: None,
                target: AssignTarget::Unknown,
            });
        };
        let explicit_envir = operands.supplied_expression(envir).is_some();
        let may_inherit = assign
            .inherits
            .is_some_and(|inherits| operands.logical(inherits, ctx) != Some(false));
        let env = operands.raw_environment(Some(envir), ctx);
        let may_change = self.environment_may_change(envir, ctx);
        // An environment another argument may rebind before R reads it is
        // not a known destination, even if it starts out global.
        let target = match env {
            _ if may_change => AssignTarget::Unknown,
            CallEnv::Global => AssignTarget::Global,
            CallEnv::Caller if may_inherit => AssignTarget::Enclosing,
            CallEnv::Caller => AssignTarget::Caller,
            CallEnv::NewUnderCaller | CallEnv::Unknown => AssignTarget::Unknown,
        };

        let in_caller = !may_change && env.at(ctx.current_scope_is_global()) == CallEnv::Caller;
        let binding = match (&name, name_expr) {
            _ if explicit_envir && may_inherit => {
                unresolved("`inherits` may bind the name in an enclosing frame");
                None
            },
            (Some(name), Some(name_expr)) if in_caller => Some(AssignBinding {
                name: name.clone(),
                name_expr: RangedAstPtr::new(name_expr),
                value_expr: operands.supplied_expression(assign.value).map(AstPtr::new),
                target: TargetAccess::Write,
                inherits: may_inherit,
            }),
            (Some(_), _) => {
                unresolved("the target environment is not the calling frame");
                None
            },
            (None, _) => {
                unresolved("the target name is not a static string");
                None
            },
        };
        Some(AssignWrite {
            name,
            binding,
            target,
        })
    }

    /// `assign()` can force its value before its environment. Do not rely
    /// on the entry binding if another argument can overwrite it. Captured
    /// syntax, including the value of `delayedAssign()`, isn't such a write.
    fn environment_may_change(&self, envir: &Operand, ctx: &CallContext<'_>) -> bool {
        let operands = self.operands();
        let Operand::Hole(Hole::Force(formal)) = envir else {
            return false;
        };
        let formal = operands.formal_name(*formal);
        let Some(value) = self.matched.get(formal) else {
            return false;
        };
        let name = match value {
            AnyRExpression::RIdentifier(identifier) => identifier.name_text(),
            _ => match evaluated_call(value).as_ref().map(call_head) {
                Some(CallHead::Bare { name, .. }) => name.to_string(),
                _ => return false,
            },
        };
        let captured = self
            .declaration
            .assign_operands()
            .and_then(|assign| match assign.value {
                Operand::Hole(Hole::Substitute(formal)) => Some(operands.formal_name(*formal)),
                _ => None,
            });
        self.matched.arguments().any(|argument| {
            if argument.formal == Some(formal) ||
                (captured.is_some() && argument.formal == captured)
            {
                return false;
            }
            argument
                .value
                .is_some_and(|other| ctx.may_write(other, &name))
        })
    }

    /// The literal name an `Assign` call binds, without evaluating names in
    /// the caller. `None` means the target is unknown, including when the
    /// call is rejected or misplaced.
    pub fn literal_target(&self) -> Option<String> {
        let assign = self.declaration.assign_operands()?;
        if self.is_rejected() || self.is_misplaced() {
            return None;
        }
        literal_string(self.operands().supplied_expression(assign.name)?)
    }

    /// The name the call may bind in an enclosing frame rather than the
    /// current one, as `assign("p", v, inherits = TRUE)` does when an
    /// enclosing frame binds `p`. Read from the call's syntax alone, without
    /// static evaluation, so it can be asked before any scan. Only an
    /// `Assign` with an `inherits` operand can search enclosing frames; with
    /// one, an explicit target environment other than the caller's frame may
    /// be an enclosing frame too. A bare `environment()` counts as one:
    /// only a qualified producer or the declaration's default can rule out
    /// a write to an enclosing frame before lookup (see [`SyntaxReader`]).
    ///
    /// Anything but an absent or literal `FALSE` `inherits` may search
    /// enclosing frames. The name must be a literal string, decoded, since no
    /// binding is tracked yet to read a value from.
    pub fn enclosing_write(&self, resolver: &dyn ImportsResolver) -> EnclosingWrite {
        let Some(assign) = self.declaration.assign_operands() else {
            return EnclosingWrite::None;
        };
        let Some(inherits) = assign.inherits else {
            return EnclosingWrite::None;
        };
        match self.placement() {
            // R rejects the call before assigning anything.
            Placement::Rejected => return EnclosingWrite::None,
            Placement::Uncertain => return EnclosingWrite::Unknown,
            Placement::Certain => {},
        }
        let operands = self.operands();
        let searches = operands
            .supplied_expression(inherits)
            .is_some_and(|value| !matches!(value, AnyRExpression::RFalseExpression(_)));
        let elsewhere = operands
            .raw_environment(Some(assign.envir), &mut SyntaxReader::Prepass(resolver)) !=
            CallEnv::Caller;
        if !searches && !elsewhere {
            return EnclosingWrite::None;
        }
        match operands
            .supplied_expression(assign.name)
            .and_then(literal_string)
        {
            Some(name) => EnclosingWrite::Name(name),
            None => EnclosingWrite::Unknown,
        }
    }

    /// The expression whose value `Eval(.(x))` evaluates, as the call
    /// supplies it. `None` for a call that is rejected or misplaced.
    pub(crate) fn eval_expr(&self) -> Option<&AnyRExpression> {
        let eval = self.declaration.indirect_eval()?;
        if self.is_rejected() || self.is_misplaced() {
            return None;
        }
        self.matched.get(self.declaration.formal(eval.expr).name())
    }

    /// The environment `Eval(.(x))` evaluates its code in, or `None` for a
    /// call without `Eval`. When another argument may have an effect, the
    /// environment is not identified (see [`Self::other_arguments_inert()`]).
    pub(crate) fn eval_env(&self, ctx: &mut CallContext<'_>) -> Option<CallEnv> {
        let eval = self.declaration.indirect_eval()?;
        let envir = eval.envir;
        if self.is_rejected() || self.is_misplaced() {
            return Some(CallEnv::Unknown);
        }
        let code = self.declaration.formal(eval.expr).name();
        if !self.other_arguments_inert(|name| name == code, ctx) {
            return Some(CallEnv::Unknown);
        }
        let is_global = ctx.current_scope_is_global();
        Some(self.operands().environment(envir, ctx, is_global))
    }

    /// Can the scan read the supplied environment before the captured code?
    /// R can force `envir` and `enclos` first. An effect in another argument
    /// could change the result, as in
    /// `evalq(source(p), environment(), { p <- "b.R"; environment() })`,
    /// where `source()` reads the `p` that `enclos` assigns.
    fn other_arguments_inert(
        &self,
        captured: impl Fn(&str) -> bool,
        ctx: &mut CallContext<'_>,
    ) -> bool {
        self.matched
            .arguments()
            .filter(|argument| !argument.formal.is_some_and(&captured))
            .all(|argument| argument.value.is_none_or(|value| ctx.inert(value)))
    }

    /// The argument a call that `Returns` a formal's syntax returns, as in
    /// `quote(expr = x <- 1)`, when R places it as the match does.
    pub(crate) fn returned_expr(&self) -> Option<&AnyRExpression> {
        let formal = self.declaration.returns_quoted_formal()?;
        if self.placement() != Placement::Certain {
            return None;
        }
        self.matched.get(formal)
    }

    /// The value of a call, for a declaration that `Combine`s: `c()`'s
    /// combination of unnamed logical, integer, double and character
    /// vectors, ignoring `NULL`. Elements are coerced to the highest storage
    /// type among them in that order. No value if double-to-character
    /// conversion is unsupported (see [`Value::coerce_up()`]), or if R may
    /// place the arguments differently than the match, as when a `%>%`
    /// adds an element. The value must fit the folding budget after coercion.
    ///
    /// Named elements are rejected conservatively because [`Value`] cannot
    /// represent a `names` attribute. The `recursive` and `use.names` options
    /// don't change unnamed atomic elements; a supplied one must still be a
    /// single logical, rather than guess R's handling of `NA` or other values.
    pub fn value(&self, ctx: &mut CallContext<'_>) -> Option<Value> {
        let DeclaredResult::Combine(operands) = self.combine_result() else {
            return None;
        };
        let elements = operands.arguments().filter_map(|argument| match argument {
            CombineArgument::Element(value) => Some(ctx.resolve_operand_value(value)),
            CombineArgument::Flag(value)
                if ctx
                    .resolve_operand_value(value)
                    .and_then(|flag| flag.as_scalar_logical())
                    .is_some() =>
            {
                None
            },
            CombineArgument::Flag(_) | CombineArgument::Unsupported => Some(None),
        });
        combine_values(elements)
    }

    /// The result rule of a `Returns(Combine())`: its operands when their
    /// placement is certain, `Withheld` when it is not, and `NoRule` for a
    /// declaration without it. The scan and type inference read the same
    /// operands but get each argument's value from different places.
    pub(super) fn combine_result(&self) -> DeclaredResult<'_> {
        let declaration = self.declaration;
        let Some(combine) = declaration.combine() else {
            return DeclaredResult::NoRule;
        };
        let (dots, options) = (combine.dots, [combine.recursive, combine.use_names]);
        if self.placement() != Placement::Certain {
            return DeclaredResult::Withheld;
        }
        let option_formals = options.map(|option| match option {
            Some(Operand::Hole(Hole::Force(formal))) => Some(declaration.formal(*formal).name()),
            _ => None,
        });

        DeclaredResult::Combine(CombineOperands {
            matched: &self.matched,
            dots,
            option_formals,
        })
    }
}

/// The arguments a `Combine()` reads, matched to this call.
pub struct CombineOperands<'a> {
    matched: &'a MatchedArguments<'a>,
    dots: bool,
    option_formals: [Option<&'a str>; 2],
}

impl CombineOperands<'_> {
    pub fn arguments(&self) -> impl Iterator<Item = CombineArgument<'_>> {
        self.matched.arguments().filter_map(|argument| {
            // An empty argument such as `c("a", )` or `c("a", recursive = )`
            // is an error in R.
            let Some(value) = argument.value else {
                return Some(CombineArgument::Unsupported);
            };
            match argument.formal {
                Some(formal) if self.option_formals.contains(&Some(formal)) => {
                    Some(CombineArgument::Flag(value))
                },
                // `Combine` without `...` combines nothing.
                None if !self.dots => None,
                None if !argument.is_named => Some(CombineArgument::Element(value)),
                _ => Some(CombineArgument::Unsupported),
            }
        })
    }
}

/// How `Combine` uses a supplied argument.
pub enum CombineArgument<'a> {
    Element(&'a AnyRExpression),
    /// A supplied option must be a non-missing logical scalar.
    Flag(&'a AnyRExpression),
    /// An empty argument, a named element or an unrecognized formal.
    Unsupported,
}

/// Fold known elements, stopping at the first unknown or over-budget
/// value. Coercion can increase the size, so check the result as well.
pub fn combine_values(values: impl Iterator<Item = Option<Value>>) -> Option<Value> {
    let mut budget = ValueBudget::default();
    let mut elements = Vec::new();
    for value in values {
        let element = value?;
        if !budget.add(&element) {
            return None;
        }
        elements.push(element);
    }
    combine::concatenate(elements).filter(within_budget)
}

impl Declaration {
    /// The environment is selected before the captured code runs. Only
    /// move inert operands: they introduce neither scopes nor definitions.
    fn environment_argument(&self, name: &str) -> bool {
        let reads = |operand: &Operand| operand.reads_formal(self, name);
        self.visits().any(|(_, visit)| match visit {
            ArgumentVisit::InPlace { envir, enclos, .. } => {
                envir.into_iter().chain(enclos).any(reads)
            },
            ArgumentVisit::Bquote { where_env, .. } => where_env.into_iter().any(reads),
            ArgumentVisit::Substitute { env } => env.into_iter().any(reads),
            ArgumentVisit::Capture => false,
        }) || self.assign_operands().is_some_and(|assign| {
            assign
                .value_envir
                .is_some_and(|eval| reads(eval) || reads(assign.envir))
        })
    }

    /// A read-write operator binds the result of applying its right operand
    /// to the target, as in `x %<>% f()`. Only a plain write binds the
    /// right operand itself.
    pub fn assign_operator(&self, bin: &RBinaryExpression) -> Option<Vec<AssignBinding>> {
        let access = self.binding_operator()?;
        let left = bin.left().ok()?;
        let right = bin.right().ok()?;

        let name = resolve_quoted_symbol_or_string(&left)?;

        Some(vec![AssignBinding {
            name,
            name_expr: RangedAstPtr::new(&left),
            value_expr: (access == TargetAccess::Write).then(|| AstPtr::new(&right)),
            target: access,
            inherits: false,
        }])
    }

    /// The argument domains of the formals tagged `PackageName`. A string
    /// names a package. A bare name does too when the `Attach()` operand
    /// for the formal reads its written expression, as `library()`'s does
    /// unless `character.only` is set. Nothing else enables bare names.
    pub fn package_domains(&self) -> impl Iterator<Item = ArgumentDomain<'_>> {
        self.package_formals().map(|formal| {
            let name = self.formal(formal).name();
            self.attach_operand()
                .and_then(|package| self.package_domain(package))
                .filter(|domain| domain.name == name)
                .unwrap_or(ArgumentDomain {
                    name,
                    domain: Domain::Package { quoted: false },
                    disabled_by: None,
                })
        })
    }

    /// `.(package)` names a package by value, `.(substitute(package))` by a
    /// bare name or a string, and `if (.(flag)) .(package) else
    /// .(substitute(package))` by a bare name unless `flag` is set.
    fn package_domain(&self, package: &Operand) -> Option<ArgumentDomain<'_>> {
        let name = |formal| self.formal(formal).name();
        match package {
            Operand::Hole(Hole::Force(formal)) => Some(ArgumentDomain {
                name: name(*formal),
                domain: Domain::Package { quoted: false },
                disabled_by: None,
            }),
            Operand::Hole(Hole::Substitute(formal)) => Some(ArgumentDomain {
                name: name(*formal),
                domain: Domain::Package { quoted: true },
                disabled_by: None,
            }),
            Operand::If {
                condition: Condition::Force(flag),
                then,
                otherwise: Some(otherwise),
            } => match (then.as_ref(), otherwise.as_ref()) {
                (Operand::Hole(Hole::Force(then)), Operand::Hole(Hole::Substitute(otherwise)))
                    if then == otherwise =>
                {
                    Some(ArgumentDomain {
                        name: name(*then),
                        domain: Domain::Package { quoted: true },
                        disabled_by: Some(name(*flag)),
                    })
                },
                _ => None,
            },
            _ => None,
        }
    }
}

/// The arguments of a call R rejects. R evaluates none of them, so each one
/// stays inert. Treating them as plain arguments instead would scan bindings
/// that never happen, such as the `c <- identity` in
/// `substitute(expr = { c <- identity }, expr = NULL)`, or sources that never
/// run, as in `library(source("a.R"), nonexistent = TRUE)`.
fn inert_arguments(count: usize) -> Vec<ArgumentEffect> {
    let inert = ArgumentEffect {
        uncertain: false,
        effect: Some(ResolvedArgumentEffect::Quote { holes: Vec::new() }),
        elsewhere: false,
        unplaced: false,
        order: ArgumentOrder::Written,
        delayed_value: false,
        competitor_catches_return: false,
        also_captured: false,
    };
    vec![inert; count]
}

/// The effect of one argument whose formal has a `visit`, and the
/// environment R may evaluate the argument in if it isn't the caller's
/// frame: a block evaluated in place in an environment Oak doesn't identify,
/// or the holes of a `Bquote()` capture whose `where` is not the caller's
/// frame. Writes there are unplaced only in a `CallEnv::Unknown`
/// environment (see `ArgumentEffect::unplaced`).
///
/// When `in_order` is false, argument matching or evaluation order leaves
/// the supplied environment unidentified (see `CallMatch::argument_effects()`).
fn argument_effect(
    operands: &CallOperands,
    visit: ArgumentVisit<'_>,
    value: Option<&AnyRExpression>,
    is_global: bool,
    in_order: bool,
    ctx: &mut CallContext<'_>,
) -> (Option<ResolvedArgumentEffect>, Option<CallEnv>) {
    match visit {
        ArgumentVisit::Capture => (
            Some(ResolvedArgumentEffect::Quote { holes: Vec::new() }),
            None,
        ),
        ArgumentVisit::InPlace { envir, timing, .. } => {
            let env = match in_order {
                true => operands.environment(envir, ctx, is_global),
                false => CallEnv::Unknown,
            };
            let scope = EvalQScope::new(env);
            if !scope.identified {
                log::trace!(
                    "Quoted block at {:?} analyzed in a nested scope: its environment is not one the index tracks",
                    value.map(|value| value.syntax().text_trimmed_range())
                );
            }
            let effect = ResolvedArgumentEffect::EvalQ {
                env: scope.env,
                timing,
            };
            (Some(effect), (!scope.identified).then_some(env))
        },
        ArgumentVisit::Bquote { where_env, splice } => {
            // `..()` only splices under `splice = TRUE`. A flag that isn't a
            // static logical may be `TRUE`, so its `..()` holes count as
            // evaluated, and writes inside them as possible writes.
            let splice = match splice {
                None => Some(false),
                Some(splice) => operands.logical(splice, ctx),
            };
            let holes = value
                .map(|expr| bquote::unquote_holes(expr, splice))
                .unwrap_or_default();
            let env = match holes.is_empty() {
                true => None,
                false if !in_order => Some(CallEnv::Unknown),
                false => match operands.environment(where_env, ctx, is_global) {
                    CallEnv::Caller => None,
                    env => Some(env),
                },
            };
            (Some(ResolvedArgumentEffect::Quote { holes }), env)
        },
        ArgumentVisit::Substitute { env } => {
            // Only the caller's frame is one the scan can query. Any other
            // environment names a frame or list it can't see into, so the
            // argument stays a plain quote. Substitution is disabled in the
            // global environment.
            let mut holes = match value {
                Some(expr) if in_order => substitute::substituted_symbols(expr, ctx),
                _ => Vec::new(),
            };
            if !holes.is_empty() && !operands.substitutes_in_caller(env, ctx, is_global) {
                holes.clear();
            }
            (Some(ResolvedArgumentEffect::Quote { holes }), None)
        },
    }
}

/// The package an `Attach` operand names at a call.
#[derive(Debug, PartialEq, Eq)]
enum AttachName {
    /// The call omits the package (`library()`).
    Omitted,
    Static(String),
    /// `candidates` are the packages the readings an unknown flag chooses
    /// between name, when they differ.
    Dynamic {
        candidates: Vec<String>,
    },
}

fn attach_name(
    operands: &CallOperands,
    package: &Operand,
    ctx: &mut CallContext<'_>,
) -> AttachName {
    match package {
        Operand::If {
            condition,
            then,
            otherwise: Some(otherwise),
        } => match operands.condition(*condition, ctx) {
            Some(true) => attach_name(operands, then, ctx),
            Some(false) => attach_name(operands, otherwise, ctx),
            None => {
                let then = attach_name(operands, then, ctx);
                let otherwise = attach_name(operands, otherwise, ctx);
                if then == otherwise {
                    return then;
                }
                let mut candidates = Vec::new();
                for reading in [then, otherwise] {
                    match reading {
                        AttachName::Static(name) => candidates.push(name),
                        AttachName::Dynamic { candidates: more } => candidates.extend(more),
                        AttachName::Omitted => {},
                    }
                }
                AttachName::Dynamic { candidates }
            },
        },
        Operand::Hole(Hole::Force(formal)) => match operands.formal_value(*formal) {
            FormalValue::Supplied(value) => static_attach_name(ctx.resolve_static_string(value)),
            FormalValue::Default(FormalDefault::Value(value)) => {
                static_attach_name(scalar_string(value))
            },
            FormalValue::Default(_) => static_attach_name(None),
            FormalValue::Missing => AttachName::Omitted,
        },
        Operand::Hole(Hole::Substitute(formal)) => match operands.formal_value(*formal) {
            FormalValue::Supplied(value) => {
                static_attach_name(resolve_quoted_symbol_or_string(value))
            },
            FormalValue::Default(_) | FormalValue::Missing => AttachName::Omitted,
        },
        Operand::If {
            otherwise: None, ..
        } |
        Operand::Hole(Hole::Environment(_)) |
        Operand::Type(_) => static_attach_name(None),
    }
}

fn static_attach_name(name: Option<String>) -> AttachName {
    match name {
        Some(name) => AttachName::Static(name),
        None => AttachName::Dynamic {
            candidates: Vec::new(),
        },
    }
}

/// The single string of a character default, such as `"R"`.
fn scalar_string(value: &Value) -> Option<String> {
    let mut elements = value.clone().into_character()?;
    if elements.len() != 1 {
        return None;
    }
    elements.pop()
}
