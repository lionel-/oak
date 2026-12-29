//! The questions readers ask a declaration, answered from its statements.
//! The statements are private to the declaration module: readers see an
//! operation's operands through these views, never the statement that holds
//! them.

use super::Condition;
use super::Declaration;
use super::EnvOperand;
use super::FormalRef;
use super::Hole;
use super::Lookup;
use super::LookupOperation;
use super::Operand;
use super::Operation;
use super::QualifiedArgument;
use super::Statement;
use super::Tag;
use super::TypeExpr;
use super::VisitSource;
use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;

/// How the scan visits a formal that isn't an ordinary argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArgumentVisit<'d> {
    /// Retained unevaluated, as `quote()` does.
    Capture,
    /// Evaluated where it is written, in `envir`, with `timing`. `enclos`
    /// has the meaning it has in `eval()`. An omitted environment is the
    /// caller's frame.
    InPlace {
        envir: Option<&'d Operand>,
        enclos: Option<&'d Operand>,
        timing: EvalTiming,
    },
    /// Retained except for its `.()` holes, as `bquote()` reads it.
    Bquote {
        where_env: Option<&'d Operand>,
        splice: Option<&'d Operand>,
    },
    /// Retained with the symbols `env` binds replaced, as `substitute()`
    /// does.
    Substitute { env: Option<&'d Operand> },
}

/// The operands of an `Assign()` operation.
pub(crate) struct AssignOperands<'d> {
    pub(crate) name: &'d Operand,
    pub(crate) value: &'d Operand,
    pub(crate) envir: &'d Operand,
    pub(crate) value_envir: Option<&'d Operand>,
    pub(crate) inherits: Option<&'d Operand>,
}

/// An `Eval(.(x))`: the value of `x` is code evaluated at the call.
pub(crate) struct IndirectEval<'d> {
    pub(crate) expr: FormalRef,
    pub(crate) envir: Option<&'d Operand>,
}

/// The operands of a `Returns(Combine())`.
pub(crate) struct CombineSpec<'d> {
    /// Whether `Combine()` takes the function's `...`.
    pub(crate) dots: bool,
    pub(crate) recursive: Option<&'d Operand>,
    pub(crate) use_names: Option<&'d Operand>,
}

impl Declaration {
    /// The operations of the block in order, each with whether it supplies
    /// the result.
    fn operations(&self) -> impl Iterator<Item = (&Operation, bool)> {
        self.statements
            .iter()
            .filter_map(|statement| match statement {
                Statement::Operation {
                    operation, returns, ..
                } => Some((operation, *returns)),
                Statement::Returns(_) | Statement::ReturnEarly(_) => None,
            })
    }

    /// How the scan visits the formal named `name`, or `None` for an
    /// ordinary argument.
    pub(crate) fn visit_of(&self, name: &str) -> Option<ArgumentVisit<'_>> {
        self.visits()
            .find(|(formal, _)| self.formal(*formal).name() == name)
            .map(|(_, visit)| visit)
    }

    /// Every formal that isn't an ordinary argument, with its visit.
    pub(crate) fn visits(&self) -> impl Iterator<Item = (FormalRef, ArgumentVisit<'_>)> {
        self.visits
            .iter()
            .map(|(formal, source)| (*formal, self.visit(*source)))
    }

    fn visit(&self, source: VisitSource) -> ArgumentVisit<'_> {
        let VisitSource::Statement(index) = source else {
            return ArgumentVisit::Capture;
        };
        match &self.statements[index] {
            Statement::Operation {
                operation:
                    Operation::Eval {
                        envir,
                        enclos,
                        timing,
                        ..
                    },
                ..
            } => ArgumentVisit::InPlace {
                envir: envir.as_ref(),
                enclos: enclos.as_ref(),
                timing: *timing,
            },
            Statement::Operation {
                operation:
                    Operation::Bquote {
                        where_env, splice, ..
                    },
                ..
            } => ArgumentVisit::Bquote {
                where_env: where_env.as_ref(),
                splice: splice.as_ref(),
            },
            Statement::Operation {
                operation: Operation::Substitute { env, .. },
                ..
            } => ArgumentVisit::Substitute { env: env.as_ref() },
            statement => panic!("A visit refers to {statement:?}, which evaluates no formal"),
        }
    }

    /// The names the callee looks up, by formal, in statement order.
    pub(crate) fn lookups(&self) -> impl Iterator<Item = (FormalRef, Lookup)> + '_ {
        self.lookup_operations()
            .map(|(formal, lookup)| (formal, lookup.kind()))
    }

    /// The lookups with their operands, such as `GetFunction()`'s `envir`.
    pub(crate) fn lookup_operations(
        &self,
    ) -> impl Iterator<Item = (FormalRef, &LookupOperation)> + '_ {
        self.operations()
            .filter_map(|(operation, _)| match operation {
                Operation::Lookup { lookup, formal } => Some((*formal, lookup)),
                _ => None,
            })
    }

    /// Whether the declaration says nothing but which names the callee looks
    /// up, as `lapply()`'s and `get()`'s do. A lookup may supply the result.
    /// A type on a named entry doesn't count, and a tag does.
    pub(crate) fn only_lookups(&self) -> bool {
        self.arguments.iter().all(|entry| entry.tag.is_none()) &&
            !self.statements.is_empty() &&
            self.statements.iter().all(|statement| {
                matches!(statement, Statement::Operation {
                    operation: Operation::Lookup { .. },
                    ..
                })
            })
    }

    /// Whether the declared function may forward its caller's arguments to
    /// another function. For example, `UseMethod()` lets the method match
    /// the argument names written in the call to the generic.
    pub fn forwards_caller_arguments(&self) -> bool {
        self.operations()
            .any(|(operation, _)| matches!(operation, Operation::ForwardCallerArguments))
    }

    /// Whether the declaration's only statement is
    /// `Returns(magrittr::Pipe(.(substitute(lhs)), .(substitute(rhs))))`.
    /// The signature must be complete, with exactly two formals and no `...`.
    /// `lhs` and `rhs` stand for those formals in order, whatever their names.
    ///
    /// The operation has no effect that the scan knows about, so
    /// [`Self::is_semantic()`] doesn't count it.
    pub fn is_magrittr_pipe(&self) -> bool {
        let [Statement::Operation {
            operation: Operation::Qualified(operation),
            returns: true,
        }] = self.statements.as_slice()
        else {
            return false;
        };
        let captures = |argument: &QualifiedArgument, position: usize| {
            argument.name.is_none() &&
                argument.value == Operand::Hole(Hole::Substitute(FormalRef(position)))
        };
        let [lhs, rhs] = operation.arguments.as_slice() else {
            return false;
        };
        operation.package == "magrittr" &&
            operation.name == "Pipe" &&
            captures(lhs, 0) &&
            captures(rhs, 1) &&
            self.signature.is_complete() &&
            self.signature.formals().len() == 2 &&
            self.signature.dots().is_none()
    }

    pub(crate) fn attach_operand(&self) -> Option<&Operand> {
        self.operations()
            .find_map(|(operation, _)| match operation {
                Operation::Attach { package } => Some(package),
                _ => None,
            })
    }

    pub(crate) fn source_operands(&self) -> Option<(&Operand, &Operand, SourceTarget)> {
        self.operations()
            .find_map(|(operation, _)| match operation {
                Operation::Source {
                    path,
                    envir,
                    target,
                } => Some((path, envir, *target)),
                _ => None,
            })
    }

    pub(crate) fn assign_operands(&self) -> Option<AssignOperands<'_>> {
        self.operations()
            .find_map(|(operation, _)| match operation {
                Operation::Assign {
                    name,
                    value,
                    envir,
                    value_envir,
                    inherits,
                } => Some(AssignOperands {
                    name,
                    value,
                    envir,
                    value_envir: value_envir.as_ref(),
                    inherits: inherits.as_ref(),
                }),
                _ => None,
            })
    }

    pub(crate) fn binding_operator(&self) -> Option<TargetAccess> {
        self.operations()
            .find_map(|(operation, _)| match operation {
                Operation::BindingOperator { access } => Some(*access),
                _ => None,
            })
    }

    /// The `Eval()` of a formal's value. An `Eval()` of the written
    /// expression is a visit instead (see [`Self::visit_of()`]).
    pub(crate) fn indirect_eval(&self) -> Option<IndirectEval<'_>> {
        self.operations()
            .find_map(|(operation, _)| match operation {
                Operation::Eval {
                    expr: Hole::Force(expr),
                    envir,
                    ..
                } => Some(IndirectEval {
                    expr: *expr,
                    envir: envir.as_ref(),
                }),
                _ => None,
            })
    }

    /// The `Combine()` that supplies the result.
    pub(crate) fn combine(&self) -> Option<CombineSpec<'_>> {
        self.operations()
            .find_map(|(operation, returns)| match operation {
                Operation::Combine {
                    dots,
                    recursive,
                    use_names,
                } if returns => Some(CombineSpec {
                    dots: dots.is_some(),
                    recursive: recursive.as_ref(),
                    use_names: use_names.as_ref(),
                }),
                _ => None,
            })
    }

    /// The operand of a `Returns()` that holds no operation: a type, a
    /// choice between types, or a hole.
    pub(crate) fn return_operand(&self) -> Option<&Operand> {
        self.statements
            .iter()
            .find_map(|statement| match statement {
                Statement::Returns(operand) => Some(operand),
                Statement::Operation { .. } | Statement::ReturnEarly(_) => None,
            })
    }

    /// The `.(x)` operand of `ReturnEarly()`. The value of formal `x`
    /// becomes the result of the enclosing function or evaluated body.
    pub(crate) fn return_early(&self) -> Option<&Operand> {
        self.statements
            .iter()
            .find_map(|statement| match statement {
                Statement::ReturnEarly(operand) => Some(operand),
                Statement::Operation { .. } | Statement::Returns(_) => None,
            })
    }

    /// Whether the declaration says to leave the enclosing function or
    /// evaluated body early.
    pub fn has_return_early(&self) -> bool {
        self.return_early().is_some()
    }

    /// The formals tagged `PackageName`.
    pub(crate) fn package_formals(&self) -> impl Iterator<Item = FormalRef> + '_ {
        self.arguments
            .iter()
            .filter(|entry| entry.tag == Some(Tag::PackageName))
            .map(|entry| entry.formal)
    }

    /// Whether completing a function for the formal at `index` should insert
    /// its name alone, `mean` rather than `mean()`: `MatchFun()` looks the
    /// name up, or the formal is tagged `BareName`.
    pub fn prefers_bare_name(&self, index: usize) -> bool {
        self.lookups()
            .any(|(formal, lookup)| formal.index() == index && lookup == Lookup::MatchFun) ||
            self.arguments
                .iter()
                .any(|entry| entry.formal.index() == index && entry.tag == Some(Tag::BareName))
    }
}

/// How one statement uses a formal. This one classification drives both the
/// parser's conflict check and the visits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormalUse {
    /// The statement reads the formal's value.
    Value,
    /// The statement's operation evaluates the expression the caller wrote.
    Evaluated(EvaluatedBy),
    /// The statement returns or keeps the written expression without
    /// evaluating it: `.(substitute(x))` as a statement or in a result,
    /// including in the branches of a conditional result.
    Retained,
}

/// The operations that evaluate a formal's written expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EvaluatedBy {
    Eval,
    Bquote,
    Substitute,
    /// An `Assign()` whose value runs in `value_envir` when the binding is
    /// forced, as in `delayedAssign()`. The scan handles it, so it installs
    /// no visit.
    DelayedAssign,
}

impl EvaluatedBy {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Eval => "Eval",
            Self::Bquote => "Bquote",
            Self::Substitute => "Substitute",
            Self::DelayedAssign => "Assign",
        }
    }
}

/// A use of `formal` by the statement at index `statement`.
pub(super) struct StatementUse {
    pub(super) statement: usize,
    pub(super) formal: FormalRef,
    pub(super) usage: FormalUse,
}

/// Every use of a formal, in statement order. An `Attach()` operand that
/// reads the written expression is no use: the scan still visits
/// `library(dplyr)`'s package as an ordinary argument, a known gap.
pub(super) fn formal_uses(statements: &[Statement]) -> Vec<StatementUse> {
    let mut uses = Vec::new();
    for (index, statement) in statements.iter().enumerate() {
        let mut add = |formal: FormalRef, usage: FormalUse| {
            uses.push(StatementUse {
                statement: index,
                formal,
                usage,
            })
        };
        match statement {
            Statement::Returns(operand) => result_uses(operand, &mut add),
            Statement::ReturnEarly(operand) => operand_reads(operand, &mut add),
            Statement::Operation { operation, .. } => operation_uses(operation, &mut add),
        }
    }
    uses
}

fn operation_uses(operation: &Operation, add: &mut impl FnMut(FormalRef, FormalUse)) {
    let operands: Vec<&Operand> = match operation {
        Operation::Attach { package } => vec![package],
        Operation::Source { path, envir, .. } => vec![path, envir],
        Operation::Assign {
            name,
            value,
            envir,
            value_envir,
            inherits,
        } => {
            let mut operands = vec![name, envir];
            match (value, value_envir) {
                (Operand::Hole(Hole::Substitute(formal)), Some(_)) => {
                    add(*formal, FormalUse::Evaluated(EvaluatedBy::DelayedAssign))
                },
                _ => operands.push(value),
            }
            operands.extend(value_envir.iter().chain(inherits));
            operands
        },
        Operation::Eval {
            expr,
            envir,
            enclos,
            ..
        } => {
            match expr {
                Hole::Substitute(formal) => add(*formal, FormalUse::Evaluated(EvaluatedBy::Eval)),
                Hole::Force(formal) => add(*formal, FormalUse::Value),
                Hole::Environment(_) => {},
            }
            envir.iter().chain(enclos).collect()
        },
        Operation::Bquote {
            expr,
            where_env,
            splice,
        } => {
            add(*expr, FormalUse::Evaluated(EvaluatedBy::Bquote));
            where_env.iter().chain(splice).collect()
        },
        Operation::Substitute { expr, env } => {
            add(*expr, FormalUse::Evaluated(EvaluatedBy::Substitute));
            env.iter().collect()
        },
        Operation::Lookup { formal, .. } => {
            add(*formal, FormalUse::Value);
            Vec::new()
        },
        Operation::Combine {
            recursive,
            use_names,
            ..
        } => recursive.iter().chain(use_names).collect(),
        Operation::Hole(Hole::Substitute(formal)) => {
            add(*formal, FormalUse::Retained);
            Vec::new()
        },
        Operation::Hole(Hole::Force(formal)) => {
            add(*formal, FormalUse::Value);
            Vec::new()
        },
        Operation::Hole(Hole::Environment(_)) |
        Operation::BindingOperator { .. } |
        Operation::ForwardCallerArguments => Vec::new(),
        Operation::Qualified(qualified) => qualified
            .arguments
            .iter()
            .map(|argument| &argument.value)
            .collect(),
    };
    for operand in operands {
        operand_reads(operand, add);
    }
}

/// A result retains the written expressions its branches return, and
/// reads the values its conditions and other holes read.
fn result_uses(operand: &Operand, add: &mut impl FnMut(FormalRef, FormalUse)) {
    match operand {
        Operand::Hole(Hole::Substitute(formal)) => add(*formal, FormalUse::Retained),
        Operand::If {
            condition,
            then,
            otherwise,
        } => {
            condition_reads(condition, add);
            result_uses(then, add);
            if let Some(otherwise) = otherwise {
                result_uses(otherwise, add);
            }
        },
        operand => operand_reads(operand, add),
    }
}

fn operand_reads(operand: &Operand, add: &mut impl FnMut(FormalRef, FormalUse)) {
    match operand {
        Operand::Hole(
            Hole::Force(formal) | Hole::Environment(EnvOperand::NewWithParent(formal)),
        ) => add(*formal, FormalUse::Value),
        Operand::Hole(_) => {},
        Operand::If {
            condition,
            then,
            otherwise,
        } => {
            condition_reads(condition, add);
            operand_reads(then, add);
            if let Some(otherwise) = otherwise {
                operand_reads(otherwise, add);
            }
        },
        Operand::Type(TypeExpr::Environment(Some(operand))) => operand_reads(operand, add),
        Operand::Type(_) => {},
    }
}

fn condition_reads(condition: &Condition, add: &mut impl FnMut(FormalRef, FormalUse)) {
    match condition {
        Condition::Force(formal) | Condition::Predicate(_, formal) => {
            add(*formal, FormalUse::Value)
        },
        Condition::Missing(_) => {},
    }
}

/// The visits the uses require. The first operation that evaluates a
/// formal's written expression decides its visit; a delayed `Assign()` value
/// installs none, because the scan handles it. A formal whose written
/// expression is only retained is captured, unless the declaration also
/// reads its value or evaluates the expression: retained syntax never
/// overrides an evaluation.
pub(super) fn derive_visits(statements: &[Statement]) -> Vec<(FormalRef, VisitSource)> {
    let uses = formal_uses(statements);
    let mut visits = Vec::new();
    let mut evaluated = Vec::new();
    for current in &uses {
        let FormalUse::Evaluated(by) = current.usage else {
            continue;
        };
        if evaluated.contains(&current.formal) {
            continue;
        }
        evaluated.push(current.formal);
        if by != EvaluatedBy::DelayedAssign {
            visits.push((current.formal, VisitSource::Statement(current.statement)));
        }
    }
    for current in &uses {
        let captured = current.usage == FormalUse::Retained &&
            !evaluated.contains(&current.formal) &&
            !visits.iter().any(|(visited, _)| *visited == current.formal) &&
            !uses
                .iter()
                .any(|other| other.formal == current.formal && other.usage == FormalUse::Value);
        if captured {
            visits.push((current.formal, VisitSource::Capture));
        }
    }
    visits
}
