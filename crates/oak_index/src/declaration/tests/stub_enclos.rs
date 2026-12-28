//! Facts about the bundled stubs that only their statements show.

use std::collections::BTreeSet;

use aether_parser::parse;
use aether_parser::RParserOptions;

use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EnvOperand;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::declaration::Operation;
use crate::declaration::Statement;
use crate::signature::EnvOperation;
use crate::signature::FormalDefault;
use crate::stubs::packages;
use crate::stubs::parse_stub;
use crate::stubs::text;
use crate::stubs::ParsedStub;

/// The scan doesn't read `enclos`. In every stub, `enclos` is the caller's
/// frame when the call omits the function's own `enclos`, as R's default is
/// for a list `envir`, and the supplied value otherwise, whether or not the
/// call supplies `envir` (`evalq(x, list(), e)`).
#[test]
fn test_stub_enclos_is_the_caller_unless_supplied() {
    let mut checked = Vec::new();
    for package in packages() {
        let stub = bundled_stub(package);
        for (function, declaration) in stub.declarations() {
            let minimal = shortest_call(package, function, declaration);
            let eval_enclos =
                declaration
                    .statements
                    .iter()
                    .filter_map(|statement| match statement {
                        Statement::Operation {
                            operation: Operation::Eval { enclos, .. },
                            ..
                        } => Some(enclos),
                        _ => None,
                    });
            for enclos in eval_enclos {
                assert_eq!(
                    (
                        package,
                        function,
                        operand_env(declaration, enclos.as_ref(), &minimal)
                    ),
                    (package, function, StubEnv::Caller)
                );
                if declaration.signature().position("enclos").is_none() {
                    continue;
                }
                for formals in combinations(&["envir", "enclos"]) {
                    let supplied = with_supplied(&minimal, &formals);
                    let expected = match formals.contains(&"enclos") {
                        true => StubEnv::Supplied(String::from("enclos")),
                        false => StubEnv::Caller,
                    };
                    assert_eq!(
                        (
                            package,
                            function,
                            formals.clone(),
                            operand_env(declaration, enclos.as_ref(), &supplied)
                        ),
                        (package, function, formals, expected)
                    );
                }
                checked.push(function.to_string());
            }
        }
    }
    assert_eq!(checked, vec![String::from("eval"), String::from("evalq")]);
}

/// Formals without a default that a call may omit, which the shortest call
/// of [`shortest_call()`] leaves out.
const OMITTABLE_WITHOUT_DEFAULT: &[(&str, &str, &str)] = &[
    // R reads a missing `env` as the caller's frame.
    ("base", "substitute", "env"),
];

/// What an environment operand gives at a call that supplies a given set of
/// formals, each with a value Oak doesn't identify.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StubEnv {
    Caller,
    Global,
    /// A new frame whose parent is the caller's frame.
    NewUnderCaller,
    /// The value supplied for the formal.
    Supplied(String),
    /// An environment the comparison doesn't model, such as an
    /// uninterpreted default.
    Unknown,
}

fn bundled_stub(package: &str) -> ParsedStub {
    let Some(text) = text(package) else {
        panic!("no stub for `{package}`");
    };
    let parsed = parse(text, RParserOptions::default());
    assert!(!parsed.has_errors());
    let stub = parse_stub(&parsed.tree());
    assert_eq!(stub.diagnostics(), &[]);
    stub
}

/// The formals the shortest call to the function supplies: those without a
/// default, except the ones [`OMITTABLE_WITHOUT_DEFAULT`] lists. Read from
/// the signature alone, so the `missing()` conditions under test don't
/// choose their own inputs.
fn shortest_call(package: &str, function: &str, declaration: &Declaration) -> BTreeSet<String> {
    declaration
        .signature()
        .formals()
        .iter()
        .filter(|formal| {
            formal.default().is_none() &&
                !formal.is_dots() &&
                !OMITTABLE_WITHOUT_DEFAULT.contains(&(package, function, formal.name()))
        })
        .map(|formal| formal.name().to_string())
        .collect()
}

/// Every subset of `formals`, the empty one first.
fn combinations<'f>(formals: &[&'f str]) -> Vec<Vec<&'f str>> {
    let mut subsets = vec![Vec::new()];
    for formal in formals {
        let with_formal: Vec<Vec<&str>> = subsets
            .iter()
            .map(|subset| {
                let mut subset = subset.clone();
                subset.push(*formal);
                subset
            })
            .collect();
        subsets.extend(with_formal);
    }
    subsets
}

fn with_supplied(supplied: &BTreeSet<String>, formals: &[&str]) -> BTreeSet<String> {
    let mut supplied = supplied.clone();
    supplied.extend(formals.iter().map(|formal| formal.to_string()));
    supplied
}

/// What `operand` gives at a call that supplies the formals in `supplied`.
/// A condition on an omitted formal's value reads its default.
fn call_env(declaration: &Declaration, operand: &Operand, supplied: &BTreeSet<String>) -> StubEnv {
    let name = |formal: FormalRef| declaration.formal(formal).name();
    match operand {
        Operand::If {
            condition,
            then,
            otherwise,
        } => {
            let holds = match condition {
                Condition::Predicate(..) => None,
                Condition::Missing(formal) => Some(!supplied.contains(name(*formal))),
                Condition::Force(formal) if supplied.contains(name(*formal)) => None,
                Condition::Force(formal) => match declaration.formal(*formal).default() {
                    Some(FormalDefault::Value(value)) => value.as_scalar_logical(),
                    _ => None,
                },
            };
            match holds {
                Some(true) => call_env(declaration, then, supplied),
                Some(false) => otherwise.as_deref().map_or(StubEnv::Unknown, |operand| {
                    call_env(declaration, operand, supplied)
                }),
                None => StubEnv::Unknown,
            }
        },
        Operand::Hole(Hole::Environment(EnvOperand::Operation(operation))) => {
            operation_env(operation)
        },
        Operand::Hole(Hole::Environment(_)) => StubEnv::Unknown,
        Operand::Hole(Hole::Force(formal)) if supplied.contains(name(*formal)) => {
            StubEnv::Supplied(name(*formal).to_string())
        },
        Operand::Hole(Hole::Force(formal)) => match declaration.formal(*formal).default() {
            Some(FormalDefault::Environment(operation)) => operation_env(operation),
            _ => StubEnv::Unknown,
        },
        Operand::Hole(Hole::Substitute(_)) | Operand::Type(_) => StubEnv::Unknown,
    }
}

/// An environment operation read in the callee's frame.
fn operation_env(operation: &EnvOperation) -> StubEnv {
    match operation {
        EnvOperation::ParentFrame => StubEnv::Caller,
        EnvOperation::GlobalEnv => StubEnv::Global,
        EnvOperation::NewEnv { parent } if **parent == EnvOperation::ParentFrame => {
            StubEnv::NewUnderCaller
        },
        EnvOperation::Environment | EnvOperation::NewEnv { .. } => StubEnv::Unknown,
    }
}

/// What an environment operand of a core operation gives, omitted or not.
fn operand_env(
    declaration: &Declaration,
    operand: Option<&Operand>,
    supplied: &BTreeSet<String>,
) -> StubEnv {
    call_env(
        declaration,
        Operand::environment_or_caller(operand),
        supplied,
    )
}
