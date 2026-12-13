use std::collections::BTreeSet;

use aether_parser::parse;
use aether_parser::RParserOptions;

use super::*;
use crate::declaration::Condition;
use crate::declaration::EffectEntry;
use crate::declaration::EnvOperand;
use crate::declaration::Evaluation;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::signature::EnvOperation;
use crate::signature::FormalDefault;

fn parse_text(text: &str) -> ParsedStub {
    let parsed = parse(text, RParserOptions::default());
    assert!(!parsed.has_errors());
    parse_stub(&parsed.tree())
}

fn messages(text: &str) -> Vec<String> {
    parse_text(text)
        .diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

fn names(stub: &ParsedStub) -> Vec<&str> {
    stub.declarations().map(|(name, _)| name).collect()
}

#[test]
fn test_every_bundled_stub_parses_without_diagnostics() {
    for package in packages() {
        let Some(text) = text(package) else {
            panic!("no text for `{package}`");
        };
        let stub = parse_text(text);
        assert_eq!(stub.diagnostics(), &[]);
        assert!(stub.declarations().next().is_some());
    }
}

#[test]
fn test_text_by_package_name() {
    assert!(text("base").is_some());
    assert!(text("S7").is_some());
    assert_eq!(text("s7"), None);
    assert_eq!(text("dplyr"), None);
}

#[test]
fn test_declarations_by_function_name() {
    let stub = parse_text(
        "# header\n\nquote <- function(expr) {\n  declare(oak(expr = Quote))\n}\n\n`%<>%` <- function(lhs, rhs) declare(oak(BindingOperator(read = TRUE)))\n",
    );
    assert_eq!(stub.diagnostics(), &[]);
    assert_eq!(names(&stub), vec!["%<>%", "quote"]);
    let Some(quote) = stub.declaration("quote") else {
        panic!("no declaration for `quote`");
    };
    assert_eq!(quote.signature().formals()[0].name(), "expr");
    assert_eq!(stub.declaration("bquote"), None);
}

#[test]
fn test_statement_that_binds_no_function_is_a_diagnostic() {
    assert_eq!(messages("x <- 1\nf = function(x) declare(oak(x = Quote))\nlibrary(rlang)"), vec![
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
        String::from(
            "A stub statement binds a name to a function literal, as in `f <- function(x) { declare(oak(...)) }`."
        ),
    ]);
}

#[test]
fn test_second_binding_is_a_diagnostic_and_the_first_is_kept() {
    let stub = parse_text(
        "f <- function(x) declare(oak(x = Quote))\nf <- function(y) declare(oak(y = Quote))",
    );
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec!["`f` is bound more than once."]
    );
    let Some(f) = stub.declaration("f") else {
        panic!("no declaration for `f`");
    };
    assert_eq!(f.signature().formals()[0].name(), "x");
}

#[test]
fn test_function_without_declaration_is_a_diagnostic() {
    let stub = parse_text("f <- function(x) x");
    assert_eq!(names(&stub), Vec::<&str>::new());
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec!["`f` has no `declare(oak(...))` as the first statement of its body."]
    );
}

/// R before 4.4 has no `declare()`, so a stub may write its declarations as
/// `~declare(oak(...))`, braced or not and after other `declare()` entries.
#[test]
fn test_tilde_declarations_read_as_declare() {
    let plain = parse_text(
        "f <- function(x) declare(oak(x = Quote))\ng <- function(x) {\n  declare(other(x), oak(x = Quote))\n  x\n}\n",
    );
    let tilde = parse_text(
        "f <- function(x) ~declare(oak(x = Quote))\ng <- function(x) {\n  ~declare(other(x), oak(x = Quote))\n  x\n}\n",
    );
    assert_eq!(tilde.diagnostics(), &[]);
    assert_eq!(names(&tilde), vec!["f", "g"]);
    assert_eq!(tilde, plain);
}

/// Every bundled stub declares the same functions when written with
/// `~declare()`.
#[test]
fn test_bundled_stubs_read_the_same_with_tilde_declare() {
    for package in packages() {
        let stub = bundled_stub(package);
        let tilde = parse_text(&tilde_text(package));
        assert_eq!(tilde.diagnostics(), &[]);
        assert_eq!(tilde.declarations, stub.declarations);
    }
}

/// `package`'s stub text with each `declare(oak(...))` written as
/// `~declare(oak(...))`.
fn tilde_text(package: &str) -> String {
    let Some(text) = text(package) else {
        panic!("no text for `{package}`");
    };
    let tilde = text.replace("declare(oak(", "~declare(oak(");
    assert_ne!(tilde, text);
    tilde
}

#[test]
fn test_declaration_diagnostics_name_their_function() {
    let stub = parse_text("f <- function(x) declare(oak(x = Quote, Mutate(.(x))))");
    assert_eq!(names(&stub), vec!["f"]);
    assert_eq!(
        stub.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>(),
        vec![
            "In `f`: Unknown word `Mutate`. A word outside Oak's core vocabulary is written with its package, as in `pkg::Mutate`."
        ]
    );
}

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
            let evaluation_enclos = declaration
                .arguments()
                .iter()
                .filter_map(|entry| match entry.evaluation() {
                    Some(Evaluation::EvalQ { enclos, .. }) => Some(enclos),
                    _ => None,
                });
            let effect_enclos = declaration
                .effects()
                .iter()
                .filter_map(|effect| match effect {
                    EffectEntry::Eval { enclos, .. } => Some(enclos),
                    _ => None,
                });
            for enclos in evaluation_enclos.chain(effect_enclos) {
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
    let stub = parse_text(text);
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

/// What an environment operand of a core word gives, omitted or not.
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
