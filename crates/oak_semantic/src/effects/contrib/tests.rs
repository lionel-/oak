//! Each bundled stub against the table entry for the same function.

use std::collections::BTreeSet;

use aether_parser::parse;
use aether_parser::RParserOptions;

use crate::declaration::Condition;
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

/// The vocabulary words a table entry or a declaration applies, with the
/// formals and modes the table records for each. Environments are compared
/// by `test_stub_environments_match_the_table()`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Word {
    Quote(String),
    EvalQ(String),
    /// The captured formal, and the `where` and `splice` operands in the
    /// form [`option_shape()`] writes them.
    Bquote {
        expr: String,
        where_env: Option<String>,
        splice: Option<String>,
    },
    /// The captured formal and the formals the `env` operand reads.
    Substitute {
        expr: String,
        env: Vec<String>,
    },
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
    /// Whether the word combines the function's `...`, and the `recursive`
    /// and `use.names` operands in the form [`option_shape()`] writes them.
    Combine {
        dots: bool,
        recursive: Option<String>,
        use_names: Option<String>,
    },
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
enum CallEnv {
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
/// the same one at the calls the table models: the shortest call, and, where
/// the table reads environment formals, calls that supply each combination
/// of them.
#[test]
fn test_stub_environments_match_the_table() {
    for (package, function, handlers) in table_entries() {
        let stub = parsed_stub(package);
        let Some(declaration) = stub.declaration(function) else {
            panic!("no stub for `{package}::{function}`");
        };
        let minimal = shortest_call(package, function, declaration);

        if let Some(handler) = handlers.effects.arguments {
            match handler.argument_declaration() {
                Some(annotation) => {
                    for argument in annotation.arguments {
                        let ArgumentEffect::EvalQ { env, timing } = argument.effect else {
                            continue;
                        };
                        let declared = declaration.arguments().iter().find_map(|entry| {
                            if declaration.formal(entry.formal()).name() != argument.name {
                                return None;
                            }
                            match entry.evaluation() {
                                Some(Evaluation::EvalQ {
                                    envir,
                                    enclos,
                                    timing,
                                }) => Some((
                                    eval_scope(
                                        declaration,
                                        envir.as_ref(),
                                        enclos.as_ref(),
                                        &minimal,
                                    ),
                                    *timing,
                                )),
                                _ => None,
                            }
                        });
                        assert_eq!(
                            (package, function, declared),
                            (package, function, Some((Some(env), timing)))
                        );
                    }
                },
                // `bquote()` and `substitute()` read their environment
                // formal by name: the caller's frame when the call omits it,
                // and the supplied value otherwise.
                None => {
                    let declared =
                        declaration
                            .arguments()
                            .iter()
                            .find_map(|entry| match entry.evaluation() {
                                Some(Evaluation::Bquote { where_env, .. }) => {
                                    Some(("where", where_env.as_ref()))
                                },
                                Some(Evaluation::Substitute { env }) => Some(("env", env.as_ref())),
                                _ => None,
                            });
                    let Some((formal, operand)) = declared else {
                        panic!("no `Bquote` or `Substitute` in `{package}::{function}`");
                    };
                    let selector = EnvSelector::FromArg {
                        formal,
                        default: SelectedEnv::Caller,
                    };
                    assert_eq!(
                        (
                            package,
                            function,
                            matches_selector(declaration, operand, selector, &minimal)
                        ),
                        (package, function, true)
                    );
                },
            }
        }

        if let Some(eval) = handlers.effects.eval {
            let declared = declaration
                .effects()
                .iter()
                .find_map(|effect| match effect {
                    EffectEntry::Eval { expr, envir, .. } => {
                        Some((forced_formal(declaration, expr), envir))
                    },
                    _ => None,
                });
            let Some((expr, envir)) = declared else {
                panic!("no `Eval()` in the stub of `{package}::{function}`");
            };
            assert_eq!(expr, Some(eval.expr));
            assert!(matches_selector(
                declaration,
                envir.as_ref(),
                eval.env,
                &minimal
            ));
        }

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
                    matches_selector(declaration, Some(envir), annotation.env, &minimal)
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

            // The handler binds in the caller when the call omits every
            // target formal, and drops the binding when it supplies any.
            let mut target_env: Vec<String> = annotation
                .target_env
                .iter()
                .map(|formal| formal.to_string())
                .collect();
            target_env.sort();
            assert_eq!(
                (package, function, operand_formals(declaration, envir)),
                (package, function, target_env)
            );
            for targets in combinations(annotation.target_env) {
                let supplied = with_supplied(&minimal, &targets);
                let env = call_env(declaration, envir, &supplied);
                let binds_in_caller = env == CallEnv::Caller;
                let expected = targets.is_empty();
                assert_eq!(
                    (package, function, targets.clone(), binds_in_caller),
                    (package, function, targets, expected)
                );
                assert!(matches!(
                    env,
                    CallEnv::Caller | CallEnv::Supplied(_) | CallEnv::Unknown
                ));
            }

            let value_envir: Vec<String> = value_envir
                .iter()
                .map(|value_envir| formal_name(declaration, value_envir))
                .collect();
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

/// The table doesn't model `enclos`. In every stub, `enclos` is the caller's
/// frame when the call omits the function's own `enclos`, as R's default is
/// for a list `envir`, and the supplied value otherwise, whether or not the
/// call supplies `envir` (`evalq(x, list(), e)`).
#[test]
fn test_stub_enclos_is_the_caller_unless_supplied() {
    let mut checked = Vec::new();
    for (package, stub) in parsed_stubs() {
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
                    (package, function, CallEnv::Caller)
                );
                if declaration.signature().position("enclos").is_none() {
                    continue;
                }
                for formals in combinations(&["envir", "enclos"]) {
                    let supplied = with_supplied(&minimal, &formals);
                    let expected = match formals.contains(&"enclos") {
                        true => CallEnv::Supplied(String::from("enclos")),
                        false => CallEnv::Caller,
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
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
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
            // The custom argument handlers read these formals by name.
            // `BquoteHandler` takes an omitted `splice` as `FALSE` and an
            // omitted `where` as the caller's frame.
            None => {
                words.insert(match handler_type(&format!("{handler:?}")) {
                    "BquoteHandler" => Word::Bquote {
                        expr: String::from("expr"),
                        where_env: Some(String::from("where = parent.frame()")),
                        splice: Some(String::from("splice = FALSE")),
                    },
                    "SubstituteHandler" => Word::Substitute {
                        expr: String::from("expr"),
                        env: names(&["env"]),
                    },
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
            // `CHandler` combines the arguments that go to `...` and reads
            // the options by name, at `c()`'s defaults when omitted.
            "CHandler" => words.insert(Word::Combine {
                dots: true,
                recursive: Some(String::from("recursive = FALSE")),
                use_names: Some(String::from("use.names = TRUE")),
            }),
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
    let formals = |operand: &Option<Operand>| match operand {
        Some(operand) => operand_formals(declaration, operand),
        None => Vec::new(),
    };
    let mut words = BTreeSet::new();
    for entry in declaration.arguments() {
        let name = declaration.formal(entry.formal()).name().to_string();
        match entry.evaluation() {
            Some(Evaluation::Quote) => words.insert(Word::Quote(name)),
            Some(Evaluation::EvalQ { .. }) => words.insert(Word::EvalQ(name)),
            Some(Evaluation::Bquote { where_env, splice }) => words.insert(Word::Bquote {
                expr: name,
                where_env: option_shape(declaration, where_env.as_ref()),
                splice: option_shape(declaration, splice.as_ref()),
            }),
            Some(Evaluation::Substitute { env }) => words.insert(Word::Substitute {
                expr: name,
                env: formals(env),
            }),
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
            EffectEntry::Combine {
                dots,
                recursive,
                use_names,
            } => Word::Combine {
                dots: dots.is_some(),
                recursive: option_shape(declaration, recursive.as_ref()),
                use_names: option_shape(declaration, use_names.as_ref()),
            },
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

/// The names of the formals an operand reads, in its holes and in its
/// conditions, sorted and without repeats.
fn operand_formals(declaration: &Declaration, operand: &Operand) -> Vec<String> {
    let mut formals = BTreeSet::new();
    collect_operand_formals(declaration, operand, &mut formals);
    formals.into_iter().collect()
}

fn collect_operand_formals(
    declaration: &Declaration,
    operand: &Operand,
    formals: &mut BTreeSet<String>,
) {
    let mut insert = |formal: FormalRef| {
        formals.insert(declaration.formal(formal).name().to_string());
    };
    match operand {
        Operand::Hole(Hole::Force(formal) | Hole::Substitute(formal)) => insert(*formal),
        Operand::Hole(Hole::Environment(_)) | Operand::Type(_) => {},
        Operand::If {
            condition,
            then,
            otherwise,
        } => {
            let (Condition::Force(formal) | Condition::Missing(formal)) = condition;
            insert(*formal);
            collect_operand_formals(declaration, then, formals);
            collect_operand_formals(declaration, otherwise, formals);
        },
    }
}

/// The table's description of a package argument, in the form
/// [`domain_shape()`] writes it.
fn package_shape(declaration: &Declaration, operand: &Operand) -> String {
    let name = |formal| declaration.formal(formal).name().to_string();
    match operand {
        Operand::Hole(Hole::Force(formal)) => name(*formal),
        Operand::Hole(Hole::Substitute(formal)) => format!("quoted {}", name(*formal)),
        Operand::If {
            condition: Condition::Force(condition),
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

/// An option operand as `formal = default`, when it forces a formal whose
/// default is a logical scalar or `parent.frame()`. Any other operand, such
/// as `.(substitute(splice))`, is written as its IR, which matches no table
/// word.
fn option_shape(declaration: &Declaration, operand: Option<&Operand>) -> Option<String> {
    let operand = operand?;
    let Operand::Hole(Hole::Force(formal)) = operand else {
        return Some(format!("{operand:?}"));
    };
    let formal = declaration.formal(*formal);
    let default = match formal.default() {
        Some(FormalDefault::Value(value)) => match value.as_scalar_logical() {
            Some(true) => String::from("TRUE"),
            Some(false) => String::from("FALSE"),
            None => format!("{value:?}"),
        },
        Some(FormalDefault::Environment(EnvOperation::ParentFrame)) => {
            String::from("parent.frame()")
        },
        other => format!("{other:?}"),
    };
    Some(format!("{} = {default}", formal.name()))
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
fn call_env(declaration: &Declaration, operand: &Operand, supplied: &BTreeSet<String>) -> CallEnv {
    let name = |formal: FormalRef| declaration.formal(formal).name();
    match operand {
        Operand::If {
            condition,
            then,
            otherwise,
        } => {
            let holds = match condition {
                Condition::Missing(formal) => Some(!supplied.contains(name(*formal))),
                Condition::Force(formal) if supplied.contains(name(*formal)) => None,
                Condition::Force(formal) => match declaration.formal(*formal).default() {
                    Some(FormalDefault::Value(value)) => value.as_scalar_logical(),
                    _ => None,
                },
            };
            match holds {
                Some(true) => call_env(declaration, then, supplied),
                Some(false) => call_env(declaration, otherwise, supplied),
                None => CallEnv::Unknown,
            }
        },
        Operand::Hole(Hole::Environment(operation)) => operation_env(operation),
        Operand::Hole(Hole::Force(formal)) if supplied.contains(name(*formal)) => {
            CallEnv::Supplied(name(*formal).to_string())
        },
        Operand::Hole(Hole::Force(formal)) => match declaration.formal(*formal).default() {
            Some(FormalDefault::Environment(operation)) => operation_env(operation),
            _ => CallEnv::Unknown,
        },
        Operand::Hole(Hole::Substitute(_)) | Operand::Type(_) => CallEnv::Unknown,
    }
}

/// An environment operation read in the callee's frame.
fn operation_env(operation: &EnvOperation) -> CallEnv {
    match operation {
        EnvOperation::ParentFrame => CallEnv::Caller,
        EnvOperation::GlobalEnv => CallEnv::Global,
        EnvOperation::NewEnv { parent } if **parent == EnvOperation::ParentFrame => {
            CallEnv::NewUnderCaller
        },
        EnvOperation::Environment | EnvOperation::NewEnv { .. } => CallEnv::Unknown,
    }
}

/// What an environment operand of a core word gives, omitted or not.
fn operand_env(
    declaration: &Declaration,
    operand: Option<&Operand>,
    supplied: &BTreeSet<String>,
) -> CallEnv {
    call_env(
        declaration,
        Operand::environment_or_caller(operand),
        supplied,
    )
}

/// The table's scope that an `EvalQ()` corresponds to at a call that
/// supplies the formals in `supplied`. The table models `with(data, expr)`
/// as a nested scope under the caller, so a supplied `envir` corresponds to
/// that scope when `enclos` is the caller.
fn eval_scope(
    declaration: &Declaration,
    envir: Option<&Operand>,
    enclos: Option<&Operand>,
    supplied: &BTreeSet<String>,
) -> Option<EvalEnv> {
    match operand_env(declaration, envir, supplied) {
        CallEnv::Caller => Some(EvalEnv::Current),
        CallEnv::NewUnderCaller => Some(EvalEnv::Nested),
        CallEnv::Supplied(_) => match operand_env(declaration, enclos, supplied) {
            CallEnv::Caller => Some(EvalEnv::Nested),
            _ => None,
        },
        CallEnv::Global | CallEnv::Unknown => None,
    }
}

fn forced_formal<'d>(declaration: &'d Declaration, operand: &Operand) -> Option<&'d str> {
    match operand {
        Operand::Hole(Hole::Force(formal)) => Some(declaration.formal(*formal).name()),
        _ => None,
    }
}

/// Whether `envir` selects what `selector` does: at the minimal call, and,
/// for a `FromArg` selector, at a call that supplies its formal.
fn matches_selector(
    declaration: &Declaration,
    envir: Option<&Operand>,
    selector: EnvSelector,
    minimal: &BTreeSet<String>,
) -> bool {
    match selector {
        EnvSelector::Fixed(env) => operand_env(declaration, envir, minimal) == selected_env(env),
        EnvSelector::FromArg { formal, default } => {
            operand_env(declaration, envir, minimal) == selected_env(default) &&
                operand_env(declaration, envir, &with_supplied(minimal, &[formal])) ==
                    CallEnv::Supplied(formal.to_string())
        },
        EnvSelector::If {
            condition,
            default,
            then_env,
            else_env,
        } => match envir {
            Some(Operand::If {
                condition: Condition::Force(declared),
                then,
                otherwise,
            }) => {
                let declared_default = match declaration.formal(*declared).default() {
                    Some(FormalDefault::Value(value)) => value.as_scalar_logical(),
                    _ => None,
                };
                declaration.formal(*declared).name() == condition &&
                    declared_default == Some(default) &&
                    call_env(declaration, then, minimal) == selected_env(then_env) &&
                    call_env(declaration, otherwise, minimal) == selected_env(else_env)
            },
            _ => false,
        },
    }
}

fn selected_env(env: SelectedEnv) -> CallEnv {
    match env {
        SelectedEnv::Caller => CallEnv::Caller,
        SelectedEnv::Global => CallEnv::Global,
    }
}
