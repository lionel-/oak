//! Reading a declaration's operands at a call: which argument a hole reads,
//! which branch of an `if` operand applies, and which environment an
//! environment operand names.

use aether_syntax::AnyRExpression;

use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::effects::CallContext;
use crate::signature::EnvOperation;
use crate::signature::FormalDefault;
use crate::signature::MatchedArguments;
use crate::value_eval::literal_value;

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
    /// An environment Oak doesn't identify, such as the value of a variable
    /// or an uninterpreted default.
    Unknown,
}

impl CallEnv {
    /// Read `Global` as the caller's frame for a call at the top level of a
    /// file, where the two are the same environment.
    pub(crate) fn at(self, is_global: bool) -> CallEnv {
        match self {
            CallEnv::Global if is_global => CallEnv::Caller,
            env => env,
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
            Condition::Force(formal) => match self.formal_value(formal) {
                FormalValue::Supplied(value) => reader.logical(value),
                FormalValue::Default(FormalDefault::Value(value)) => value.as_scalar_logical(),
                FormalValue::Default(_) | FormalValue::Missing => None,
            },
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
    /// `if` conditions. `None` when a condition is unknown.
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
                false => otherwise,
            };
        }
        Some(operand)
    }

    /// The environment an environment operand names at the call. An omitted
    /// operand is the caller's frame (see
    /// [`Operand::environment_or_caller()`]).
    ///
    /// A hole's environment operation is written in the declaration and read
    /// in the callee's frame, where `parent.frame()` is the caller. A
    /// supplied argument is read in the caller's frame, where `environment()`
    /// is the caller and `parent.frame()` is the caller's caller, which the
    /// index has no scope for. Only `reader` recognizes a supplied operation,
    /// since its functions may not be base's.
    pub(crate) fn environment(
        &self,
        operand: Option<&Operand>,
        reader: &mut dyn ArgumentReader,
    ) -> CallEnv {
        let Some(operand) = self.select(Operand::environment_or_caller(operand), reader) else {
            return CallEnv::Unknown;
        };
        match operand {
            Operand::Hole(Hole::Environment(operation)) => callee_frame_env(operation),
            Operand::Hole(Hole::Force(formal)) => match self.formal_value(*formal) {
                FormalValue::Supplied(value) => reader
                    .env_operation(value)
                    .map_or(CallEnv::Unknown, |operation| caller_frame_env(&operation)),
                FormalValue::Default(FormalDefault::Environment(operation)) => {
                    callee_frame_env(operation)
                },
                FormalValue::Default(_) | FormalValue::Missing => CallEnv::Unknown,
            },
            Operand::Hole(Hole::Substitute(_)) | Operand::Type(_) | Operand::If { .. } => {
                CallEnv::Unknown
            },
        }
    }
}

/// How the operands read the arguments a call supplies.
pub(crate) trait ArgumentReader {
    /// A supplied argument as a logical scalar.
    fn logical(&mut self, value: &AnyRExpression) -> Option<bool>;

    /// The environment operation a supplied argument performs, when its
    /// functions are base's.
    fn env_operation(&mut self, value: &AnyRExpression) -> Option<EnvOperation>;
}

impl ArgumentReader for CallContext<'_> {
    fn logical(&mut self, value: &AnyRExpression) -> Option<bool> {
        self.resolve_static_bool(value)
    }

    fn env_operation(&mut self, value: &AnyRExpression) -> Option<EnvOperation> {
        self.resolve_env_operation(value)
    }
}

/// Reads supplied arguments from their syntax alone, for questions asked
/// before any binding is tracked. A supplied environment operation is never
/// recognized: whether its functions are base's depends on bindings.
pub(crate) struct SyntaxReader;

impl ArgumentReader for SyntaxReader {
    fn logical(&mut self, value: &AnyRExpression) -> Option<bool> {
        literal_value(value)?.as_scalar_logical()
    }

    fn env_operation(&mut self, _value: &AnyRExpression) -> Option<EnvOperation> {
        None
    }
}

/// An environment operation read in the callee's frame.
fn callee_frame_env(operation: &EnvOperation) -> CallEnv {
    match operation {
        EnvOperation::ParentFrame => CallEnv::Caller,
        EnvOperation::GlobalEnv => CallEnv::Global,
        // The callee's own frame, which no scope of the index stands for.
        EnvOperation::Environment => CallEnv::Unknown,
        EnvOperation::NewEnv { parent } => new_env_under(callee_frame_env(parent)),
    }
}

/// An environment operation written at the call, read in the caller's frame.
fn caller_frame_env(operation: &EnvOperation) -> CallEnv {
    match operation {
        EnvOperation::Environment => CallEnv::Caller,
        EnvOperation::GlobalEnv => CallEnv::Global,
        EnvOperation::ParentFrame => CallEnv::Unknown,
        EnvOperation::NewEnv { parent } => new_env_under(caller_frame_env(parent)),
    }
}

fn new_env_under(parent: CallEnv) -> CallEnv {
    match parent {
        CallEnv::Caller => CallEnv::NewUnderCaller,
        CallEnv::Global | CallEnv::NewUnderCaller | CallEnv::Unknown => CallEnv::Unknown,
    }
}
