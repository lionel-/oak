//! Each bundled stub against the table entry for the same function.

use std::collections::BTreeSet;

use aether_parser::parse;
use aether_parser::RParserOptions;

use crate::declaration::Declaration;
use crate::declaration::EffectEntry;
use crate::declaration::EnvOperation;
use crate::declaration::Evaluation;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::declaration::TypeExpr;
use crate::effects::contrib::REGISTRY;
use crate::effects::ArgumentDomain;
use crate::effects::ArgumentEffect;
use crate::effects::Domain;
use crate::effects::EnvSelector;
use crate::effects::FunctionHandlers;
use crate::effects::SelectedEnv;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalEnv;
use crate::signature::FormalDefault;
use crate::stubs;
use crate::stubs::ParsedStub;
use crate::value::Value;

/// Stub functions with no entry in the table.
const STUB_ONLY: &[(&str, &str)] = &[
    // `oak_types` knows that `stop()` never returns through `KnownFunction`,
    // outside the table.
    ("base", "stop"),
];

/// Entries whose handler reads an omitted environment formal in a way no
/// hole can state. Their stubs hold the closest declaration the grammar
/// allows. `test_omitted_environment_gaps()` checks that each listed stub
/// still has the gap and that no other stub has one.
const OMITTED_ENVIRONMENT_GAPS: &[(&str, &str)] = &[
    // `envir` defaults to `as.environment(pos)`, which no hole reads. The
    // handler drops the binding when `pos` or `envir` is supplied and binds
    // in the caller otherwise.
    ("base", "assign"),
    // `envir` defaults to `targets::tar_option_get("envir")`, which no hole
    // reads. The handler takes an omitted `envir` as the global environment.
    ("targets", "tar_source"),
    // `env` has no default, and R reads a missing `env` as the current frame.
    // `Substitute` takes no operand that could say so. The handler reads
    // `env` by name.
    ("base", "substitute"),
];

/// The vocabulary words a table entry or a declaration applies, with the
/// formals and modes the table records for each. Environments are compared
/// by `test_stub_environments_match_the_table()`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Word {
    Quote(String),
    EvalQ(String),
    Bquote(String),
    Substitute(String),
    ReturnsQuotedArgument(String),
    ReturnsNever,
    /// The package argument, in the form [`package_shape()`] writes it.
    Attach(String),
    PackageName(String),
    Source {
        path: String,
        target: String,
        default_path: Option<String>,
    },
    Assign {
        name: String,
        value: String,
        inherits: Option<String>,
    },
    BindingOperator {
        read: bool,
    },
    Eval,
    Combine,
}

#[test]
fn test_every_table_entry_has_a_stub_and_back() {
    let table: BTreeSet<(&str, &str)> = table_entries()
        .map(|(package, function, _)| (package, function))
        .collect();
    let mut stubbed = BTreeSet::new();
    for (package, stub) in parsed_stubs() {
        for (function, _) in stub.declarations() {
            stubbed.insert((package, function.to_string()));
        }
    }
    let stubbed: BTreeSet<(&str, &str)> = stubbed
        .iter()
        .map(|(package, function)| (*package, function.as_str()))
        .collect();

    assert_eq!(
        table.difference(&stubbed).collect::<Vec<_>>(),
        Vec::<&(&str, &str)>::new()
    );
    assert_eq!(
        stubbed.difference(&table).copied().collect::<Vec<_>>(),
        STUB_ONLY.to_vec()
    );
}

#[test]
fn test_stub_words_match_the_table() {
    for (package, function, handlers) in table_entries() {
        let stub = parsed_stub(package);
        let Some(declaration) = stub.declaration(function) else {
            panic!("no stub for `{package}::{function}`");
        };
        assert_eq!(
            (package, function, declared_words(declaration)),
            (package, function, table_words(handlers))
        );
    }
}

/// The table's formal lists are prefixes of the real signatures, so each must
/// list the stub's first formals in the same order.
#[test]
fn test_table_formals_are_a_prefix_of_the_stub_signature() {
    for (package, function, handlers) in table_entries() {
        let stub = parsed_stub(package);
        let Some(declaration) = stub.declaration(function) else {
            panic!("no stub for `{package}::{function}`");
        };
        assert!(declaration.signature().is_complete());
        let table: Vec<&str> = handlers
            .signature
            .formals()
            .iter()
            .map(|formal| formal.name())
            .collect();
        let stub_formals: Vec<&str> = declaration
            .signature()
            .formals()
            .iter()
            .take(table.len())
            .map(|formal| formal.name())
            .collect();
        assert_eq!(
            (package, function, stub_formals),
            (package, function, table)
        );
    }
}

/// Where the table states an environment as data, the stub's operand gives
/// the same one when the call omits the environment formal.
#[test]
fn test_stub_environments_match_the_table() {
    for (package, function, handlers) in table_entries() {
        let stub = parsed_stub(package);
        let Some(declaration) = stub.declaration(function) else {
            panic!("no stub for `{package}::{function}`");
        };

        if let Some(annotation) = handlers
            .effects
            .arguments
            .and_then(|handler| handler.argument_declaration())
        {
            for argument in annotation.arguments {
                let ArgumentEffect::EvalQ { env, timing } = argument.effect else {
                    continue;
                };
                let declared = declaration.arguments().iter().find_map(|entry| {
                    if declaration.formal(entry.formal()).name() != argument.name {
                        return None;
                    }
                    match entry.evaluation() {
                        Some(Evaluation::EvalQ { envir, timing }) => {
                            Some((eval_env(declaration, envir), *timing))
                        },
                        _ => None,
                    }
                });
                assert_eq!(
                    (package, function, declared),
                    (package, function, Some((Some(env), timing)))
                );
            }
        }

        if let Some(eval) = handlers.effects.eval {
            let declared = declaration
                .effects()
                .iter()
                .find_map(|effect| match effect {
                    EffectEntry::Eval { expr, envir } => {
                        Some((forced_formal(declaration, expr), envir))
                    },
                    _ => None,
                });
            let Some((expr, envir)) = declared else {
                panic!("no `Eval()` in the stub of `{package}::{function}`");
            };
            assert_eq!(expr, Some(eval.expr));
            assert!(matches_selector(declaration, envir, eval.env, false));
        }

        let gap = OMITTED_ENVIRONMENT_GAPS.contains(&(package, function));

        if let Some(annotation) = handlers
            .effects
            .source
            .and_then(|handler| handler.source_annotation())
        {
            let declared = declaration
                .effects()
                .iter()
                .find_map(|effect| match effect {
                    EffectEntry::Source { envir, .. } => Some(envir),
                    _ => None,
                });
            let Some(envir) = declared else {
                panic!("no `Source()` in the stub of `{package}::{function}`");
            };
            assert_eq!(
                (
                    package,
                    function,
                    matches_selector(declaration, envir, annotation.env, gap)
                ),
                (package, function, true)
            );
        }

        if let Some(annotation) = handlers
            .effects
            .assign
            .and_then(|handler| handler.assign_annotation())
        {
            let declared = declaration
                .effects()
                .iter()
                .find_map(|effect| match effect {
                    EffectEntry::Assign {
                        envir, value_envir, ..
                    } => Some((envir, value_envir)),
                    _ => None,
                });
            let Some((envir, value_envir)) = declared else {
                panic!("no `Assign()` in the stub of `{package}::{function}`");
            };
            let envir = formal_name(declaration, envir);
            let value_envir: Vec<String> = value_envir
                .iter()
                .map(|value_envir| formal_name(declaration, value_envir))
                .collect();
            // With a gap, the table reads more environment formals than the
            // stub can name (`assign()`'s `pos`).
            if gap {
                assert!(annotation.target_env.contains(&envir.as_str()));
            } else {
                assert_eq!(
                    (package, function, vec![envir.as_str()]),
                    (package, function, annotation.target_env.to_vec())
                );
            }
            assert_eq!(
                (package, function, value_envir),
                (
                    package,
                    function,
                    annotation
                        .value_env
                        .iter()
                        .map(|formal| formal.to_string())
                        .collect::<Vec<_>>()
                )
            );
        }

        if let Some(quoted) = handlers.returns_quoted_arg {
            assert!(declaration.effects().iter().any(|effect| matches!(
                effect,
                EffectEntry::Returns(Operand::Hole(Hole::Substitute(formal)))
                    if declaration.formal(*formal).name() == quoted
            )));
        }
    }
}

#[test]
fn test_omitted_environment_gaps() {
    let mut gaps = Vec::new();
    for (package, stub) in parsed_stubs() {
        for (function, declaration) in stub.declarations() {
            if has_omitted_environment_gap(declaration) {
                gaps.push((package, function.to_string()));
            }
        }
    }
    gaps.sort();

    let mut expected: Vec<(&str, String)> = OMITTED_ENVIRONMENT_GAPS
        .iter()
        .map(|(package, function)| (*package, function.to_string()))
        .collect();
    expected.sort();
    assert_eq!(gaps, expected);
}

fn table_entries() -> impl Iterator<Item = (&'static str, &'static str, &'static FunctionHandlers)>
{
    REGISTRY.iter().flat_map(|package| {
        package
            .functions
            .iter()
            .map(move |entry| (package.name, entry.function, &entry.handlers))
    })
}

fn parsed_stubs() -> Vec<(&'static str, ParsedStub)> {
    stubs::packages()
        .map(|package| (package, parsed_stub(package)))
        .collect()
}

fn parsed_stub(package: &str) -> ParsedStub {
    let Some(text) = stubs::text(package) else {
        panic!("no stub for `{package}`");
    };
    let parsed = parse(text, RParserOptions::default());
    assert!(!parsed.has_errors());
    let stub = stubs::parse_stub(&parsed.tree());
    assert_eq!(stub.diagnostics(), &[]);
    stub
}

fn table_words(handlers: &FunctionHandlers) -> BTreeSet<Word> {
    let mut words = BTreeSet::new();
    if let Some(formal) = handlers.returns_quoted_arg {
        words.insert(Word::ReturnsQuotedArgument(formal.to_string()));
    }
    if handlers.effects.eval.is_some() {
        words.insert(Word::Eval);
    }
    if let Some(handler) = handlers.effects.arguments {
        match handler.argument_declaration() {
            Some(annotation) => {
                for argument in annotation.arguments {
                    let name = argument.name.to_string();
                    words.insert(match argument.effect {
                        ArgumentEffect::Quote => Word::Quote(name),
                        ArgumentEffect::EvalQ { .. } => Word::EvalQ(name),
                    });
                }
            },
            // The custom argument handlers read `expr`.
            None => {
                words.insert(match handler_type(&format!("{handler:?}")) {
                    "BquoteHandler" => Word::Bquote(String::from("expr")),
                    "SubstituteHandler" => Word::Substitute(String::from("expr")),
                    other => panic!("unexpected argument handler `{other}`"),
                });
            },
        }
    }
    if handlers.effects.attach.is_some() {
        // `LibraryHandler` reads `package` and `character.only` by name, the
        // formals of the entry's package domain.
        let Some(domain) = handlers
            .domains
            .and_then(|domains| domains.arguments.first())
        else {
            panic!("attach entry without a package domain");
        };
        words.insert(Word::Attach(domain_shape(domain)));
    }
    if let Some(handler) = handlers.effects.source {
        let Some(annotation) = handler.source_annotation() else {
            panic!("unexpected source handler `{handler:?}`");
        };
        words.insert(Word::Source {
            path: annotation.path.to_string(),
            target: format!("{:?}", annotation.target),
            default_path: annotation.default_path.map(String::from),
        });
    }
    if let Some(handler) = handlers.effects.assign {
        let word = if let Some(annotation) = handler.assign_annotation() {
            Word::Assign {
                name: annotation.name.to_string(),
                value: annotation.value.to_string(),
                inherits: annotation.inherits.map(String::from),
            }
        } else if let Some(operator) = handler.binding_operator() {
            Word::BindingOperator {
                read: operator.target == TargetAccess::ReadWrite,
            }
        } else {
            panic!("unexpected assign handler `{handler:?}`");
        };
        words.insert(word);
    }
    if let Some(handler) = handlers.value {
        match handler_type(&format!("{handler:?}")) {
            "CHandler" => words.insert(Word::Combine),
            other => panic!("unexpected value handler `{other}`"),
        };
    }
    if let Some(domains) = handlers.domains {
        for argument in domains.arguments {
            words.insert(Word::PackageName(domain_shape(argument)));
        }
    }
    words
}

/// A package domain in the form [`package_shape()`] writes a declared
/// package operand.
fn domain_shape(argument: &ArgumentDomain) -> String {
    let Domain::Package { quoted } = argument.domain;
    let package = argument.name;
    match (quoted, argument.disabled_by) {
        (true, Some(flag)) => format!("if {flag}: {package} else quoted {package}"),
        (true, None) => format!("quoted {package}"),
        (false, _) => package.to_string(),
    }
}

fn declared_words(declaration: &Declaration) -> BTreeSet<Word> {
    let mut words = BTreeSet::new();
    for entry in declaration.arguments() {
        let name = declaration.formal(entry.formal()).name().to_string();
        match entry.evaluation() {
            Some(Evaluation::Quote) => words.insert(Word::Quote(name)),
            Some(Evaluation::EvalQ { .. }) => words.insert(Word::EvalQ(name)),
            Some(Evaluation::Bquote) => words.insert(Word::Bquote(name)),
            Some(Evaluation::Substitute) => words.insert(Word::Substitute(name)),
            Some(Evaluation::Qualified(word)) => panic!("unexpected word `{word:?}`"),
            None => false,
        };
    }
    for effect in declaration.effects() {
        let word = match effect {
            EffectEntry::Attach { package } => Word::Attach(package_shape(declaration, package)),
            EffectEntry::Source { path, target, .. } => {
                let path = operand_formal(declaration, path);
                let default_path = match declaration.formal(path).default() {
                    Some(FormalDefault::Value(Value::Character(elements))) => {
                        match elements.as_slice() {
                            [Some(text)] => Some(text.clone()),
                            _ => None,
                        }
                    },
                    _ => None,
                };
                Word::Source {
                    path: declaration.formal(path).name().to_string(),
                    target: format!("{target:?}"),
                    default_path,
                }
            },
            EffectEntry::Assign {
                name,
                value,
                inherits,
                ..
            } => Word::Assign {
                name: formal_name(declaration, name),
                value: formal_name(declaration, value),
                inherits: inherits
                    .as_ref()
                    .map(|inherits| formal_name(declaration, inherits)),
            },
            EffectEntry::BindingOperator { access } => Word::BindingOperator {
                read: *access == TargetAccess::ReadWrite,
            },
            EffectEntry::Eval { .. } => Word::Eval,
            EffectEntry::Combine => Word::Combine,
            EffectEntry::PackageName { package } => {
                Word::PackageName(package_shape(declaration, package))
            },
            EffectEntry::Returns(Operand::Hole(Hole::Substitute(formal))) => {
                Word::ReturnsQuotedArgument(declaration.formal(*formal).name().to_string())
            },
            EffectEntry::Returns(Operand::Type(TypeExpr::Never)) => Word::ReturnsNever,
            other => panic!("unexpected entry `{other:?}`"),
        };
        words.insert(word);
    }
    words
}

/// The formal a `.(x)` or `.(substitute(x))` operand reads.
fn operand_formal(declaration: &Declaration, operand: &Operand) -> FormalRef {
    match operand {
        Operand::Hole(Hole::Force(formal) | Hole::Substitute(formal)) => *formal,
        _ => panic!("expected a hole reading a formal, got `{operand:?}` in `{declaration}`"),
    }
}

fn formal_name(declaration: &Declaration, operand: &Operand) -> String {
    declaration
        .formal(operand_formal(declaration, operand))
        .name()
        .to_string()
}

/// The table's description of a package argument, in the form
/// [`domain_shape()`] writes it.
fn package_shape(declaration: &Declaration, operand: &Operand) -> String {
    let name = |formal| declaration.formal(formal).name().to_string();
    match operand {
        Operand::Hole(Hole::Force(formal)) => name(*formal),
        Operand::Hole(Hole::Substitute(formal)) => format!("quoted {}", name(*formal)),
        Operand::If {
            condition,
            then,
            otherwise,
        } => match (then.as_ref(), otherwise.as_ref()) {
            (Operand::Hole(Hole::Force(then)), Operand::Hole(Hole::Substitute(otherwise)))
                if then == otherwise =>
            {
                format!(
                    "if {}: {} else quoted {}",
                    name(*condition),
                    name(*then),
                    name(*then)
                )
            },
            _ => panic!("unexpected package operand `{operand:?}`"),
        },
        _ => panic!("unexpected package operand `{operand:?}`"),
    }
}

/// The name of a handler's type, from its `Debug` output.
fn handler_type(debug: &str) -> &str {
    debug
        .split(|character: char| !character.is_alphanumeric())
        .next()
        .unwrap_or(debug)
}

/// The scope an `EvalQ()` environment gives the scan when the call omits the
/// environment formal: the caller's frame, or a new frame whose parent is the
/// caller. A data argument without a default (`with(data, expr)`) is a mask
/// over the caller, so a new frame.
fn eval_env(declaration: &Declaration, envir: &Operand) -> Option<EvalEnv> {
    match envir {
        Operand::Hole(Hole::Environment(operation)) => operation_env(operation),
        Operand::Hole(Hole::Force(formal)) => match declaration.formal(*formal).default() {
            Some(FormalDefault::Environment(operation)) => operation_env(operation),
            None => Some(EvalEnv::Nested),
            Some(_) => None,
        },
        _ => None,
    }
}

fn operation_env(operation: &EnvOperation) -> Option<EvalEnv> {
    match operation {
        EnvOperation::ParentFrame => Some(EvalEnv::Current),
        EnvOperation::NewEnv { .. } => Some(EvalEnv::Nested),
        EnvOperation::GlobalEnv | EnvOperation::Environment => None,
    }
}

fn forced_formal<'d>(declaration: &'d Declaration, operand: &Operand) -> Option<&'d str> {
    match operand {
        Operand::Hole(Hole::Force(formal)) => Some(declaration.formal(*formal).name()),
        _ => None,
    }
}

/// Whether `envir` reads the formals `selector` reads and selects what it
/// does when the call omits them. With `gap`, the stub can't state the
/// environment of an omitted `FromArg` formal, so only the formal is
/// compared.
fn matches_selector(
    declaration: &Declaration,
    envir: &Operand,
    selector: EnvSelector,
    gap: bool,
) -> bool {
    match selector {
        EnvSelector::Fixed(env) => selected_env(declaration, envir) == Some(env),
        EnvSelector::FromArg { formal, default } => {
            forced_formal(declaration, envir) == Some(formal) &&
                (gap || selected_env(declaration, envir) == Some(default))
        },
        EnvSelector::If {
            condition,
            default,
            then_env,
            else_env,
        } => match envir {
            Operand::If {
                condition: declared,
                then,
                otherwise,
            } => {
                let declared_default = match declaration.formal(*declared).default() {
                    Some(FormalDefault::Value(value)) => value.as_scalar_logical(),
                    _ => None,
                };
                declaration.formal(*declared).name() == condition &&
                    declared_default == Some(default) &&
                    selected_env(declaration, then) == Some(then_env) &&
                    selected_env(declaration, otherwise) == Some(else_env)
            },
            _ => false,
        },
    }
}

fn selected_env(declaration: &Declaration, envir: &Operand) -> Option<SelectedEnv> {
    let operation = match envir {
        Operand::Hole(Hole::Environment(operation)) => operation,
        Operand::Hole(Hole::Force(formal)) => match declaration.formal(*formal).default() {
            Some(FormalDefault::Environment(operation)) => operation,
            _ => return None,
        },
        _ => return None,
    };
    match operation {
        EnvOperation::ParentFrame => Some(SelectedEnv::Caller),
        EnvOperation::GlobalEnv => Some(SelectedEnv::Global),
        EnvOperation::Environment | EnvOperation::NewEnv { .. } => None,
    }
}

/// Whether the declaration reads an environment the hole set can't state
/// when the call omits it: an environment operand that forces a formal whose
/// default no hole interprets, or a `Substitute` entry, whose environment
/// formal has no operand.
fn has_omitted_environment_gap(declaration: &Declaration) -> bool {
    let uninterpreted = |operand: &Operand| match operand {
        Operand::Hole(Hole::Force(formal)) => matches!(
            declaration.formal(*formal).default(),
            Some(FormalDefault::Uninterpreted)
        ),
        _ => false,
    };

    let in_arguments = declaration
        .arguments()
        .iter()
        .any(|entry| match entry.evaluation() {
            Some(Evaluation::EvalQ { envir, .. }) => uninterpreted(envir),
            Some(Evaluation::Substitute) => true,
            _ => false,
        });
    let in_effects = declaration.effects().iter().any(|effect| match effect {
        EffectEntry::Source { envir, .. } | EffectEntry::Eval { envir, .. } => uninterpreted(envir),
        EffectEntry::Assign {
            envir, value_envir, ..
        } => uninterpreted(envir) || value_envir.as_ref().is_some_and(uninterpreted),
        _ => false,
    });
    in_arguments || in_effects
}
