//! Reading a declaration's operands at a call: which argument a hole reads,
//! which branch of an `if` operand applies, and which environment an
//! environment operand names.

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;

use crate::builder::call_head;
use crate::builder::resolve_qualified_effects;
use crate::builder::variable_name;
use crate::builder::CallHead;
use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EnvOperand;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::declaration::TypeExpr;
use crate::declaration::TypePredicate;
use crate::effects::CallContext;
use crate::effects::CallMatch;
use crate::effects::CombineOperands;
use crate::effects::DeclarationTable;
use crate::effects::Placement;
use crate::effects::SelectedEnv;
use crate::resolver::ImportedEffects;
use crate::resolver::ImportsResolver;
use crate::signature::EnvOperation;
use crate::signature::FormalDefault;
use crate::signature::MatchedArguments;
use crate::value::Value;
use crate::value_eval::literal_value;
use crate::value_eval::with_evaluated_call;

/// A declaration with a call's arguments matched to its signature.
pub(crate) struct CallOperands<'a> {
    pub(crate) declaration: &'a Declaration,
    pub(crate) matched: &'a MatchedArguments<'a>,
}

/// What a formal holds at a call.
pub(crate) enum FormalValue<'a> {
    /// The expression the call supplies, read in the caller's frame.
    Supplied(&'a AnyRExpression),
    /// The formal's default, read in the callee's frame, when the call
    /// omits it.
    Default(&'a FormalDefault),
    /// The call omits a formal that has no default.
    Missing,
}

/// The environment an environment operand names at a call, relative to the
/// scope containing the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallEnv {
    /// The scope containing the call.
    Caller,
    /// The global environment. It is the scope containing the call only when
    /// the call is at the top level of a file.
    Global,
    /// A new environment whose parent is the scope containing the call.
    NewUnderCaller,
    /// An environment Oak doesn't identify, such as an uninterpreted default.
    /// From [`ArgumentReader::environment()`] it also covers a value that
    /// may not be an environment.
    Unknown,
}

impl CallEnv {
    /// A file has one index, independent of how it is sourced. Assume its
    /// top level is global here, not when storing or joining identities.
    pub(crate) fn at(self, file_frame: bool) -> Self {
        match self {
            Self::Global if file_frame => Self::Caller,
            env => env,
        }
    }

    fn new_under(self) -> Self {
        match self {
            Self::Caller => Self::NewUnderCaller,
            _ => Self::Unknown,
        }
    }
}

impl From<SelectedEnv> for CallEnv {
    fn from(env: SelectedEnv) -> Self {
        match env {
            SelectedEnv::Caller => Self::Caller,
            SelectedEnv::Global => Self::Global,
        }
    }
}

impl SelectedEnv {
    pub(crate) fn is_caller(self, is_global: bool) -> bool {
        CallEnv::from(self).at(is_global) == CallEnv::Caller
    }
}

impl Declaration {
    /// The scan resolves a producer only if at least one branch can name
    /// a frame. Other branches may still guarantee an environment.
    pub fn produces_environment(&self) -> bool {
        self.return_operand().is_some_and(environment_result)
    }
}

fn environment_result(operand: &Operand) -> bool {
    match operand {
        Operand::If {
            then, otherwise, ..
        } => environment_result(then) || otherwise.as_deref().is_some_and(environment_result),
        Operand::Type(TypeExpr::Environment(Some(_))) => true,
        _ => false,
    }
}

/// The result type for a call accepted by a `ReturnEarly()` declaration.
static NEVER: TypeExpr = TypeExpr::Never;

/// What the declaration says about this call's result. `Combine` supplies
/// its operands in call order, without evaluating them.
pub enum DeclaredResult<'a> {
    Type(&'a TypeExpr),
    Combine(CombineOperands<'a>),
    /// The match failed, placement or a condition is uncertain, or the
    /// selected operand isn't a type.
    Withheld,
    /// The declaration's result is neither a type nor a `Combine()`.
    NoRule,
}

impl CallMatch<'_> {
    /// A direct type such as `Never` needs no argument placement. A
    /// conditional return and `Combine` do. A mismatch rules out even a
    /// primitive's declared result, though the scan visits its arguments.
    pub fn declared_result(
        &self,
        constant: impl Fn(&AnyRExpression) -> Option<Value>,
    ) -> DeclaredResult<'_> {
        self.selected_result(&mut InferredValues(constant))
    }

    /// Select the result as `declared_result()` does and return the frame
    /// operand if the selected type is an environment.
    ///
    /// `None` means the result isn't known to be an environment. `Some(None)`
    /// means it is one, but the declaration gives no frame operand.
    pub(crate) fn returned_environment(
        &self,
        reader: &mut dyn ArgumentReader,
    ) -> Option<Option<&Operand>> {
        match self.selected_result(reader) {
            DeclaredResult::Type(TypeExpr::Environment(operand)) => Some(operand.as_deref()),
            _ => None,
        }
    }

    /// The frame `operand` names at this call. Only a certain placement
    /// says which argument the operand's formal reads.
    pub(crate) fn environment_frame(
        &self,
        operand: Option<&Operand>,
        reader: &mut dyn ArgumentReader,
    ) -> CallEnv {
        match operand {
            Some(operand) if self.placement() == Placement::Certain => {
                self.operands().raw_environment(Some(operand), reader)
            },
            _ => CallEnv::Unknown,
        }
    }

    fn selected_result(&self, reader: &mut dyn ArgumentReader) -> DeclaredResult<'_> {
        // The operand supplies the enclosing body's result. The call
        // itself contributes no value to the expression that contains it.
        if self.declaration.has_return_early() {
            if self.matched.is_rejected() {
                return DeclaredResult::Withheld;
            }
            return DeclaredResult::Type(&NEVER);
        }
        let Some(operand) = self.declaration.return_operand() else {
            return self.combine_result();
        };
        if self.matched.is_rejected() {
            return DeclaredResult::Withheld;
        }
        if matches!(operand, Operand::If { .. }) && self.placement() != Placement::Certain {
            return DeclaredResult::Withheld;
        }
        match self.operands().select(operand, reader) {
            Some(Operand::Type(ty)) => DeclaredResult::Type(ty),
            _ => DeclaredResult::Withheld,
        }
    }

    fn produced_environment(&self, reader: &mut dyn ArgumentReader) -> CallEnv {
        match self.returned_environment(reader) {
            Some(operand) => self.environment_frame(operand, reader),
            None => CallEnv::Unknown,
        }
    }
}

impl<'a> CallOperands<'a> {
    pub(crate) fn new(declaration: &'a Declaration, matched: &'a MatchedArguments<'a>) -> Self {
        Self {
            declaration,
            matched,
        }
    }

    pub(crate) fn formal_name(&self, formal: FormalRef) -> &'a str {
        self.declaration.formal(formal).name()
    }

    pub(crate) fn formal_value(&self, formal: FormalRef) -> FormalValue<'a> {
        let declared = self.declaration.formal(formal);
        if let Some(value) = self.matched.get(declared.name()) {
            return FormalValue::Supplied(value);
        }
        match declared.default() {
            Some(default) => FormalValue::Default(default),
            None => FormalValue::Missing,
        }
    }

    /// The expression supplied for the formal a `.(x)` or `.(substitute(x))`
    /// operand reads, if the call supplies it.
    pub(crate) fn supplied_expression(&self, operand: &Operand) -> Option<&'a AnyRExpression> {
        let Operand::Hole(Hole::Force(formal) | Hole::Substitute(formal)) = operand else {
            return None;
        };
        self.matched.get(self.formal_name(*formal))
    }

    /// Whether `condition` holds at the call, or `None` when Oak can't tell.
    pub(crate) fn condition(
        &self,
        condition: Condition,
        reader: &mut dyn ArgumentReader,
    ) -> Option<bool> {
        match condition {
            Condition::Missing(formal) => Some(!self.matched.supplies(self.formal_name(formal))),
            Condition::Force(formal) => self.constant(formal, reader)?.as_scalar_logical(),
            Condition::Predicate(TypePredicate::IsEnvironment, formal) => {
                if self.formal_environment(formal, reader) != CallEnv::Unknown {
                    return Some(true);
                }
                // A constant of R data rules out an environment. A failed
                // lookup doesn't: the formal could still hold either kind.
                self.constant(formal, reader).map(|_| false)
            },
        }
    }

    fn constant(&self, formal: FormalRef, reader: &mut dyn ArgumentReader) -> Option<Value> {
        match self.formal_value(formal) {
            FormalValue::Supplied(value) => reader.constant(value),
            FormalValue::Default(FormalDefault::Value(value)) => Some(value.clone()),
            _ => None,
        }
    }

    /// The logical scalar a `.(x)` operand reads at the call, or `None` when
    /// it is unknown.
    pub(crate) fn logical(
        &self,
        operand: &Operand,
        reader: &mut dyn ArgumentReader,
    ) -> Option<bool> {
        let Operand::Hole(Hole::Force(formal)) = self.select(operand, reader)? else {
            return None;
        };
        self.condition(Condition::Force(*formal), reader)
    }

    /// The branch of `operand` that applies at the call, after following its
    /// `if` conditions. An unknown condition or an absent `else` gives `None`.
    pub(crate) fn select<'o>(
        &self,
        operand: &'o Operand,
        reader: &mut dyn ArgumentReader,
    ) -> Option<&'o Operand> {
        let mut operand = operand;
        while let Operand::If {
            condition,
            then,
            otherwise,
        } = operand
        {
            operand = match self.condition(*condition, reader)? {
                true => then,
                false => otherwise.as_deref()?,
            };
        }
        Some(operand)
    }

    /// The environment an environment operand names at the call. An omitted
    /// operand is the caller's frame (see `Operand::environment_or_caller()`).
    pub(crate) fn environment(
        &self,
        operand: Option<&Operand>,
        reader: &mut dyn ArgumentReader,
        is_global: bool,
    ) -> CallEnv {
        self.raw_environment(operand, reader).at(is_global)
    }

    /// R substitutes bindings of the caller except in the global environment.
    pub(crate) fn substitutes_in_caller(
        &self,
        operand: Option<&Operand>,
        reader: &mut dyn ArgumentReader,
        is_global: bool,
    ) -> bool {
        !SelectedEnv::Global.is_caller(is_global) &&
            self.environment(operand, reader, is_global) == CallEnv::Caller
    }

    /// Producers and `Source` distinguish the global environment from the
    /// file's frame. Defaults and holes run in the callee's frame, where
    /// `parent.frame()` is the caller. A supplied argument runs in the
    /// caller's frame, where `environment()` is the caller and `parent.frame()`
    /// is the caller's caller, which the index has no scope for. Only the
    /// reader knows whether those functions are base's.
    pub(crate) fn raw_environment(
        &self,
        operand: Option<&Operand>,
        reader: &mut dyn ArgumentReader,
    ) -> CallEnv {
        match self.select(Operand::environment_or_caller(operand), reader) {
            Some(Operand::Hole(Hole::Environment(EnvOperand::Operation(operation)))) => {
                callee_frame_env(operation)
            },
            Some(Operand::Hole(Hole::Environment(EnvOperand::NewWithParent(formal)))) => {
                self.formal_environment(*formal, reader).new_under()
            },
            Some(Operand::Hole(Hole::Force(formal))) => self.formal_environment(*formal, reader),
            _ => CallEnv::Unknown,
        }
    }

    fn formal_environment(&self, formal: FormalRef, reader: &mut dyn ArgumentReader) -> CallEnv {
        match self.formal_value(formal) {
            FormalValue::Supplied(value) => reader.environment(value),
            FormalValue::Default(FormalDefault::Environment(operation)) => {
                callee_frame_env(operation)
            },
            _ => CallEnv::Unknown,
        }
    }
}

/// How the operands read the arguments a call supplies.
pub(crate) trait ArgumentReader {
    /// A supplied argument as a constant of R data.
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value>;
    /// The environment a supplied argument names in the caller's frame.
    fn environment(&mut self, value: &AnyRExpression) -> CallEnv;
}

impl ArgumentReader for CallContext<'_> {
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value> {
        self.resolve_static_value(value)
    }

    fn environment(&mut self, value: &AnyRExpression) -> CallEnv {
        match value {
            AnyRExpression::RIdentifier(_) => match variable_name(value) {
                Some(name) => self.environment_binding(&name),
                None => CallEnv::Unknown,
            },
            _ => with_evaluated_call(value, |call| self.resolve_producer(call))
                .unwrap_or(CallEnv::Unknown),
        }
    }
}

/// Type inference already has each supplied argument's value when it is a
/// constant. It doesn't track frame identities.
struct InferredValues<F>(F);

impl<F: Fn(&AnyRExpression) -> Option<Value>> ArgumentReader for InferredValues<F> {
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value> {
        (self.0)(value)
    }

    fn environment(&mut self, _value: &AnyRExpression) -> CallEnv {
        CallEnv::Unknown
    }
}

/// Before the scan, a bare producer can be rebound. Only a qualified
/// producer can rule out a write to an enclosing frame. For comparing two
/// declarations, read a bare call by spelling as well.
pub(crate) enum SyntaxReader<'a> {
    Prepass(&'a dyn ImportsResolver),
    Comparison(&'a DeclarationTable),
}

impl ArgumentReader for SyntaxReader<'_> {
    fn constant(&mut self, value: &AnyRExpression) -> Option<Value> {
        literal_value(value)
    }

    fn environment(&mut self, value: &AnyRExpression) -> CallEnv {
        with_evaluated_call(value, |call| self.produced_environment(call))
            .unwrap_or(CallEnv::Unknown)
    }
}

impl SyntaxReader<'_> {
    fn produced_environment(&mut self, call: &RCall) -> CallEnv {
        let qualified;
        let declaration = match (&*self, call_head(call)) {
            (
                Self::Prepass(resolver),
                CallHead::Qualified {
                    package,
                    function,
                    access,
                },
            ) => {
                qualified = resolve_qualified_effects(
                    *resolver,
                    &package,
                    &function,
                    access,
                    Declaration::produces_environment,
                );
                let ImportedEffects::Settled(declaration) = &qualified else {
                    return CallEnv::Unknown;
                };
                declaration.as_deref()
            },
            (
                Self::Comparison(declarations),
                CallHead::Qualified {
                    package, function, ..
                },
            ) => declarations.lookup_declaration(&package, &function),
            (Self::Comparison(declarations), CallHead::Bare { name, .. }) => declarations
                .lookup_any(&name)
                .find(|declaration| declaration.produces_environment()),
            _ => None,
        };
        let Some(declaration) = declaration else {
            return CallEnv::Unknown;
        };
        CallMatch::new(declaration, call).produced_environment(self)
    }
}

/// An environment operation read in the callee's frame.
fn callee_frame_env(operation: &EnvOperation) -> CallEnv {
    match operation {
        EnvOperation::ParentFrame => CallEnv::Caller,
        EnvOperation::GlobalEnv => CallEnv::Global,
        // The callee's own frame, which no scope of the index stands for.
        EnvOperation::Environment => CallEnv::Unknown,
        EnvOperation::NewEnv { parent } => callee_frame_env(parent).new_under(),
    }
}
