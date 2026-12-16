use aether_syntax::AnyRExpression;
use aether_syntax::AnyRSelector;
use aether_syntax::RArgument;
use aether_syntax::RArgumentNameClause;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIfStatement;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::AstNodeList;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use oak_core::declaration::as_declare_args;
use oak_core::identifier::sym_quote_invalid;
use oak_core::string::decode_string;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::AnyRStatementExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::declaration::ArgumentEntry;
use crate::declaration::ArgumentRule;
use crate::declaration::AtomicKind;
use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EffectEntry;
use crate::declaration::EnvOperand;
use crate::declaration::Evaluation;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Lookup;
use crate::declaration::Operand;
use crate::declaration::QualifiedWord;
use crate::declaration::TypeExpr;
use crate::declaration::TypePredicate;
use crate::declaration::WordArgument;
use crate::effects::DirWalk;
use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;
use crate::signature::env_operation;
use crate::signature::is_generation;
use crate::signature::match_arguments;
use crate::signature::supplied_name;
use crate::signature::ArgumentMatch;
use crate::signature::Formal;
use crate::signature::Signature;
use crate::value::Value;
use crate::value_eval::literal_value;

/// A [`Declaration`] and the problems found while reading it. An entry with
/// a problem is left out of the declaration, so the declaration holds what
/// was read without guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDeclaration {
    pub declaration: Declaration,
    pub diagnostics: Vec<DeclarationDiagnostic>,
}

/// A problem in a declaration, at a range of the file that holds the
/// function literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationDiagnostic {
    pub range: TextRange,
    pub message: String,
}

const EVALUATION_WORDS: &[&str] = &["Quote", "EvalQ", "Bquote", "Substitute"];
const COMBINE_PARAMETERS: &[&str] = &["...", "recursive", "use.names"];
const EFFECT_WORDS: &[&str] = &[
    "Attach",
    "Source",
    "Assign",
    "BindingOperator",
    "Eval",
    "PackageName",
    "Combine",
    "Returns",
];

const EXPECTED_EVALUATION: &str =
    "A named entry takes `Quote`, `EvalQ()`, `Bquote`, `Substitute`, `Get`, `GetFunction`, `MatchFun`, a type word, or one of these words followed by `+` and a type word.";
const EXPECTED_TYPE: &str =
    "A type is `Never`, `Environment` or an atomic type name such as `Character`.";
const EXPECTED_EFFECT: &str = "An unnamed entry takes `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `PackageName()`, `Combine` or `Returns()`.";
const EXPECTED_HOLE_CONTENT: &str = "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`.";
const EXPECTED_CONDITION: &str = "An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`.";
const EXPECTED_MISSING: &str = "`missing()` in a hole takes one formal, as in `.(missing(envir))`.";
const MISSING_OUTSIDE_CONDITION: &str =
    "`.(missing())` is only an `if` condition, as in `if (.(missing(envir))) .(parent.frame()) else .(envir)`.";
const DOTS_IN_HOLE: &str = "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where a word takes the dots, as in `Combine(...)`.";
const DOTS_AS_OPERAND: &str =
    "The dots are not one value. Only a word that takes the dots, such as `Combine(...)`, accepts a bare `...`.";

/// Read the declaration of `function`: the `oak()` entry of a `declare()`
/// call (or `~declare()`) that is the first statement of its body. `None`
/// when the body doesn't start with one.
///
/// Other entries of `declare()` belong to other tools and are ignored.
pub fn parse_declaration(function: &RFunctionDefinition) -> Option<ParsedDeclaration> {
    let mut diagnostics = Vec::new();
    let oak = oak_call(function, &mut diagnostics)?;
    let signature = Signature::from_function(function);

    let mut parser = Parser {
        signature,
        diagnostics,
        arguments: Vec::new(),
        effects: Vec::new(),
        lookup_ranges: Vec::new(),
        held: Vec::new(),
        forced: Vec::new(),
        entry_forced: Vec::new(),
    };
    if let Ok(arguments) = oak.arguments() {
        for argument in arguments.items().iter().flatten() {
            parser.entry(&argument);
        }
    }
    parser.check_forced_captures();

    let mut declaration = Declaration {
        signature: parser.signature,
        arguments: parser.arguments,
        effects: parser.effects,
    };
    // Calls with handlers skip the writer check, so a lookup on any
    // parameter would be ignored. The handler may follow the lookup.
    if !parser.lookup_ranges.is_empty() && declaration.is_semantic() {
        declaration
            .arguments
            .retain(|entry| entry.lookup().is_none());
        for range in parser.lookup_ranges {
            parser.diagnostics.push(DeclarationDiagnostic {
                range,
                message: String::from(
                    "A lookup word can't be used in a declaration with handlers.",
                ),
            });
        }
    }
    Some(ParsedDeclaration {
        declaration,
        diagnostics: parser.diagnostics,
    })
}

/// The `oak(...)` call inside the `declare()` that starts `function`'s body.
fn oak_call(
    function: &RFunctionDefinition,
    diagnostics: &mut Vec<DeclarationDiagnostic>,
) -> Option<RCall> {
    let first = match function.body().ok()? {
        AnyRExpression::RBracedStatements(braced) => {
            braced.statements().iter().next()?.expression()?
        },
        body => body,
    };
    let declare_arguments = as_declare_args(&first)?;

    let mut oak = None;
    for argument in declare_arguments.items().iter().flatten() {
        let Some(AnyRExpression::RCall(call)) = argument.value() else {
            continue;
        };
        if !is_call_to(&call, "oak") {
            continue;
        }
        if oak.is_some() {
            diagnostics.push(DeclarationDiagnostic {
                range: call.syntax().text_trimmed_range(),
                message: String::from("A `declare()` call holds at most one `oak()` entry."),
            });
            continue;
        }
        oak = Some(call);
    }
    oak
}

struct Parser {
    signature: Signature,
    diagnostics: Vec<DeclarationDiagnostic>,
    arguments: Vec<ArgumentEntry>,
    effects: Vec<EffectEntry>,
    /// Accepted lookup entries, for the check against handlers.
    lookup_ranges: Vec<TextRange>,
    /// The kinds held once that an accepted entry already has.
    held: Vec<HeldOnce>,
    /// The formals that accepted entries force, with where and how.
    forced: Vec<(FormalRef, TextRange, Forcing)>,
    /// The formals the entry being read forces, kept only if it is accepted.
    entry_forced: Vec<(FormalRef, TextRange, Forcing)>,
}

/// How an entry forces a formal, for the contradiction diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forcing {
    /// A `.(x)` hole.
    Hole,
    /// `Combine(...)`, which forces the dots.
    CombinedDots,
}

/// An entry kind that the effect backend holds once per function, so a
/// second entry would have to replace the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldOnce {
    Attach,
    Source,
    Eval,
    Assignment,
    Result,
    ArgumentHandler,
}

/// What an expression is, as a word.
enum Head {
    /// A core word, bare (`Quote`) or called (`EvalQ(...)`).
    Core { name: String, call: Option<RCall> },
    /// A package's word, bare (`pkg::Word`) or called (`pkg::Word(...)`).
    Qualified {
        package: String,
        name: String,
        call: Option<RCall>,
    },
    /// A malformed package word, already reported.
    Invalid,
    /// Not a word.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A hole or an `if` between holes.
    Value,
    /// A value slot that also takes type words.
    Type,
    /// A type slot that also takes an environment operand and optional `else`.
    Return,
    /// A frame inside `Returns(Environment(...))`, which can name the
    /// caller's caller with `.(parent.frame(2))`.
    ReturnedEnvironment,
}

impl Parser {
    fn entry(&mut self, argument: &RArgument) {
        let range = argument.syntax().text_trimmed_range();
        let Some(value) = argument.value() else {
            self.error(range, "An entry needs a value.");
            return;
        };
        self.entry_forced.clear();
        match argument.name_clause() {
            Some(clause) => self.argument_entry(&clause, &value, range),
            None => self.effect_entry(&value, range),
        }
    }

    /// `formal = Rule`, `formal = Type` or `formal = Rule + Type`.
    fn argument_entry(
        &mut self,
        clause: &RArgumentNameClause,
        value: &AnyRExpression,
        range: TextRange,
    ) {
        let Ok(name) = clause.name() else {
            return;
        };
        let name = supplied_name(&name);
        let Some(formal) = self.formal_ref(&name) else {
            self.error(range, format!("`{name}` is not a formal of this function."));
            return;
        };
        if self.arguments.iter().any(|entry| entry.formal == formal) {
            self.error(range, format!("`{name}` has more than one entry."));
            return;
        }

        let parts = match value {
            AnyRExpression::RBinaryExpression(binary) if is_plus(binary) => {
                self.rule_and_type(binary)
            },
            _ if core_name(value).is_some_and(|name| is_type_word(&name)) => {
                self.type_word(value, Slot::Type).map(|ty| (None, Some(ty)))
            },
            _ => self.argument_rule(value).map(|rule| (Some(rule), None)),
        };
        let Some((rule, ty)) = parts else {
            return;
        };
        let entry = ArgumentEntry { formal, rule, ty };
        if entry.lookup().is_some() {
            if self.signature.dots() == Some(formal.index()) {
                self.error(range, "A lookup word needs a single formal, not `...`.");
                return;
            }
            self.lookup_ranges.push(range);
        }
        if matches!(
            entry.evaluation(),
            Some(Evaluation::Bquote { .. } | Evaluation::Substitute { .. })
        ) && !self.hold(HeldOnce::ArgumentHandler, range)
        {
            return;
        }
        self.arguments.push(entry);
        self.accept_forced();
    }

    fn rule_and_type(
        &mut self,
        binary: &RBinaryExpression,
    ) -> Option<(Option<ArgumentRule>, Option<TypeExpr>)> {
        let left = binary.left().ok()?;
        let right = binary.right().ok()?;
        let rule = self.argument_rule(&left)?;
        let ty = self.type_word(&right, Slot::Type)?;
        Some((Some(rule), Some(ty)))
    }

    fn argument_rule(&mut self, expr: &AnyRExpression) -> Option<ArgumentRule> {
        let range = expr.syntax().text_trimmed_range();
        let head = self.head(expr);
        let lookup = match &head {
            Head::Core { name, .. } => Lookup::from_word(name),
            _ => None,
        };
        let Some(lookup) = lookup else {
            return self.evaluation(head, range).map(ArgumentRule::Evaluation);
        };
        if matches!(expr, AnyRExpression::RCall(_)) {
            let name = lookup.word();
            self.error(range, format!("Write `{name}` without parentheses."));
            return None;
        }
        Some(ArgumentRule::Lookup(lookup))
    }

    fn evaluation(&mut self, head: Head, range: TextRange) -> Option<Evaluation> {
        match head {
            Head::Core { name, call } => match name.as_str() {
                "Quote" => {
                    self.word_arguments(&name, range, call.as_ref(), &[], &[])?;
                    Some(Evaluation::Quote)
                },
                "Bquote" => {
                    let arguments =
                        self.word_arguments(&name, range, call.as_ref(), &["where", "splice"], &[
                        ])?;
                    let where_env = self.optional_operand(arguments[0].as_ref())?;
                    let splice = self.optional_operand(arguments[1].as_ref())?;
                    Some(Evaluation::Bquote { where_env, splice })
                },
                "Substitute" => {
                    let arguments =
                        self.word_arguments(&name, range, call.as_ref(), &["env"], &[])?;
                    let env = self.optional_operand(arguments[0].as_ref())?;
                    Some(Evaluation::Substitute { env })
                },
                "EvalQ" => {
                    let arguments = self.word_arguments(
                        &name,
                        range,
                        call.as_ref(),
                        &["envir", "enclos", "eager"],
                        &[],
                    )?;
                    let envir = self.optional_operand(arguments[0].as_ref())?;
                    let enclos = self.optional_operand(arguments[1].as_ref())?;
                    let timing = match &arguments[2] {
                        None => EvalTiming::Eager,
                        Some(eager) => match self.logical(eager, "eager")? {
                            true => EvalTiming::Eager,
                            false => EvalTiming::Lazy,
                        },
                    };
                    Some(Evaluation::EvalQ {
                        envir,
                        enclos,
                        timing,
                    })
                },
                _ => {
                    self.word_error(&name, range, EXPECTED_EVALUATION);
                    None
                },
            },
            Head::Qualified {
                package,
                name,
                call,
            } => self
                .qualified(package, name, call.as_ref())
                .map(Evaluation::Qualified),
            Head::Invalid => None,
            Head::Other => {
                self.error(range, EXPECTED_EVALUATION);
                None
            },
        }
    }

    fn type_word(&mut self, expr: &AnyRExpression, slot: Slot) -> Option<TypeExpr> {
        let range = expr.syntax().text_trimmed_range();
        match self.head(expr) {
            Head::Core { name, call } => {
                let ty = if name == "Never" {
                    TypeExpr::Never
                } else if name == "Environment" {
                    if let Some(call) = &call {
                        if slot == Slot::Return {
                            let arguments =
                                self.word_arguments(&name, range, Some(call), &["envir"], &[
                                    "envir",
                                ])?;
                            let operand =
                                self.operand(arguments[0].as_ref()?, Slot::ReturnedEnvironment)?;
                            return Some(TypeExpr::Environment(Some(Box::new(operand))));
                        }
                        if !call.arguments().ok()?.items().is_empty() {
                            self.error(range, "An environment operand is only allowed in `Returns(Environment(...))`.");
                            return None;
                        }
                    }
                    TypeExpr::Environment(None)
                } else if let Some(kind) = AtomicKind::ALL.iter().find(|kind| kind.word() == name) {
                    TypeExpr::Atomic(*kind)
                } else {
                    self.word_error(&name, range, EXPECTED_TYPE);
                    return None;
                };
                self.word_arguments(&name, range, call.as_ref(), &[], &[])?;
                Some(ty)
            },
            Head::Invalid => None,
            Head::Qualified { .. } | Head::Other => {
                self.error(range, EXPECTED_TYPE);
                None
            },
        }
    }

    fn effect_entry(&mut self, value: &AnyRExpression, range: TextRange) {
        let Some(effect) = self.effect(value) else {
            return;
        };
        if let Some(kind) = held_once(&effect) {
            if !self.hold(kind, range) {
                return;
            }
        }
        self.effects.push(effect);
        self.accept_forced();
    }

    fn effect(&mut self, value: &AnyRExpression) -> Option<EffectEntry> {
        let range = value.syntax().text_trimmed_range();
        let (name, call) = match self.head(value) {
            Head::Core { name, call } => (name, call),
            Head::Qualified {
                package,
                name,
                call,
            } => {
                return self
                    .qualified(package, name, call.as_ref())
                    .map(EffectEntry::Qualified)
            },
            Head::Invalid => return None,
            Head::Other => {
                self.error(range, EXPECTED_EFFECT);
                return None;
            },
        };
        let call = call.as_ref();

        match name.as_str() {
            "Attach" => {
                let arguments =
                    self.word_arguments(&name, range, call, &["package"], &["package"])?;
                let package = self.operand(arguments[0].as_ref()?, Slot::Value)?;
                Some(EffectEntry::Attach { package })
            },
            "Source" => self.source(range, call),
            "Assign" => {
                let arguments = self.word_arguments(
                    &name,
                    range,
                    call,
                    &["name", "value", "envir", "value_envir", "inherits"],
                    &["name", "value", "envir"],
                )?;
                let bound_name = self.operand(arguments[0].as_ref()?, Slot::Value)?;
                let value = self.operand(arguments[1].as_ref()?, Slot::Value)?;
                let envir = self.operand(arguments[2].as_ref()?, Slot::Value)?;
                let value_envir = self.optional_operand(arguments[3].as_ref())?;
                let inherits = self.optional_operand(arguments[4].as_ref())?;
                Some(EffectEntry::Assign {
                    name: bound_name,
                    value,
                    envir,
                    value_envir,
                    inherits,
                })
            },
            "BindingOperator" => {
                let arguments = self.word_arguments(&name, range, call, &["read"], &[])?;
                let read = match &arguments[0] {
                    None => false,
                    Some(read) => self.logical(read, "read")?,
                };
                let access = match read {
                    true => TargetAccess::ReadWrite,
                    false => TargetAccess::Write,
                };
                Some(EffectEntry::BindingOperator { access })
            },
            "Eval" => {
                let arguments =
                    self.word_arguments(&name, range, call, &["expr", "envir", "enclos"], &[
                        "expr",
                    ])?;
                let expr = self.operand(arguments[0].as_ref()?, Slot::Value)?;
                let envir = self.optional_operand(arguments[1].as_ref())?;
                let enclos = self.optional_operand(arguments[2].as_ref())?;
                Some(EffectEntry::Eval {
                    expr,
                    envir,
                    enclos,
                })
            },
            "PackageName" => {
                let arguments =
                    self.word_arguments(&name, range, call, &["package"], &["package"])?;
                let package = self.operand(arguments[0].as_ref()?, Slot::Value)?;
                Some(EffectEntry::PackageName { package })
            },
            "Combine" => self.combine(range, call),
            "Returns" => {
                let arguments = self.word_arguments(&name, range, call, &["type"], &["type"])?;
                let ty = self.operand(arguments[0].as_ref()?, Slot::Return)?;
                Some(EffectEntry::Returns(ty))
            },
            _ => {
                self.word_error(&name, range, EXPECTED_EFFECT);
                None
            },
        }
    }

    /// `Source(path, envir, target = "file", recursive = FALSE)`.
    fn source(&mut self, range: TextRange, call: Option<&RCall>) -> Option<EffectEntry> {
        let arguments = self.word_arguments(
            "Source",
            range,
            call,
            &["path", "envir", "target", "recursive"],
            &["path", "envir"],
        )?;
        let path = self.operand(arguments[0].as_ref()?, Slot::Value)?;
        let envir = self.operand(arguments[1].as_ref()?, Slot::Value)?;

        let target = match &arguments[2] {
            None => "file",
            Some(target) => {
                let text = literal_value(target).and_then(|value| match value {
                    Value::Character(elements) => match elements.as_slice() {
                        [Some(text)] => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                });
                match text.as_deref() {
                    Some("file") => "file",
                    Some("dir") => "dir",
                    Some("file_or_dir") => "file_or_dir",
                    _ => {
                        self.error(
                            target.syntax().text_trimmed_range(),
                            "`target` must be \"file\", \"dir\" or \"file_or_dir\".",
                        );
                        return None;
                    },
                }
            },
        };
        let walk = match &arguments[3] {
            None => DirWalk::Shallow,
            Some(recursive) => match self.logical(recursive, "recursive")? {
                true if target == "file" => {
                    self.error(
                        recursive.syntax().text_trimmed_range(),
                        "`recursive` applies only to a `target` of \"dir\" or \"file_or_dir\".",
                    );
                    return None;
                },
                true => DirWalk::Recursive,
                false => DirWalk::Shallow,
            },
        };
        let target = match target {
            "dir" => SourceTarget::Dir(walk),
            "file_or_dir" => SourceTarget::FileOrDir(walk),
            _ => SourceTarget::File,
        };
        Some(EffectEntry::Source {
            path,
            envir,
            target,
        })
    }

    /// `Combine(..., recursive =, use.names =)`.
    fn combine(&mut self, range: TextRange, call: Option<&RCall>) -> Option<EffectEntry> {
        let arguments = self.word_arguments("Combine", range, call, COMBINE_PARAMETERS, &[])?;
        let recursive = self.optional_operand(arguments[1].as_ref())?;
        let use_names = self.optional_operand(arguments[2].as_ref())?;
        let dots = match call {
            None => None,
            Some(call) => self.combined_dots(call)?,
        };
        Some(EffectEntry::Combine {
            dots,
            recursive,
            use_names,
        })
    }

    /// The function's `...` formal, when the arguments `call` passes to
    /// `Combine()`'s own `...` are one bare `...`. `Some(None)` when it
    /// passes none.
    fn combined_dots(&mut self, call: &RCall) -> Option<Option<FormalRef>> {
        let signature = Signature::from_names(COMBINE_PARAMETERS.iter().copied());
        let matched = match_arguments(&signature, call);
        let mut dots = None;
        for (argument, kind) in matched.arguments().zip(matched.matches()) {
            if *kind != ArgumentMatch::Dots {
                continue;
            }
            let Some(value) = argument.value else {
                self.error(
                    call.syntax().text_trimmed_range(),
                    "An argument of a word needs a value.",
                );
                return None;
            };
            let value_range = value.syntax().text_trimmed_range();
            if argument.is_named || !matches!(value, AnyRExpression::RDots(_)) {
                let message = match is_dots_hole(value) {
                    true => DOTS_IN_HOLE,
                    false => {
                        "`Combine` takes the function's dots as a bare `...`, as in `Combine(...)`."
                    },
                };
                self.error(value_range, message);
                return None;
            }
            if dots.is_some() {
                self.error(value_range, "`Combine` takes `...` once.");
                return None;
            }
            let Some(formal) = self.formal_ref("...") else {
                self.error(value_range, "`...` is not a formal of this function.");
                return None;
            };
            dots = Some(formal);
        }
        // `c(...)` evaluates every element of the dots.
        if let Some(formal) = dots {
            let range = call.syntax().text_trimmed_range();
            self.entry_forced
                .push((formal, range, Forcing::CombinedDots));
        }
        Some(dots)
    }

    /// A package's word, with its arguments read as operands. Oak doesn't
    /// know the word's parameters, so any names and positions are kept.
    fn qualified(
        &mut self,
        package: String,
        name: String,
        call: Option<&RCall>,
    ) -> Option<QualifiedWord> {
        let mut arguments = Vec::new();
        if let Some(call) = call {
            let items = call.arguments().ok()?;
            for argument in items.items().iter().flatten() {
                let Some(value) = argument.value() else {
                    self.error(
                        argument.syntax().text_trimmed_range(),
                        "An argument of a word needs a value.",
                    );
                    return None;
                };
                let name = match argument.name_clause() {
                    Some(clause) => Some(supplied_name(&clause.name().ok()?)),
                    None => None,
                };
                let value = self.operand(&value, Slot::Type)?;
                arguments.push(WordArgument { name, value });
            }
        }
        Some(QualifiedWord {
            package,
            name,
            arguments,
        })
    }

    /// Match the arguments of a core word written at `range` to its
    /// parameters. One entry per parameter, `None` when the call doesn't
    /// supply it. A bare word supplies none.
    fn word_arguments(
        &mut self,
        word: &str,
        range: TextRange,
        call: Option<&RCall>,
        parameters: &[&str],
        required: &[&str],
    ) -> Option<Vec<Option<AnyRExpression>>> {
        let signature = Signature::from_names(parameters.iter().copied());
        let values: Vec<Option<AnyRExpression>> = match call {
            None => vec![None; parameters.len()],
            Some(call) => {
                let matched = match_arguments(&signature, call);
                if matched.is_rejected() {
                    let usage = format!("{word}({})", parameters.join(", "));
                    self.error(range, format!("The arguments don't match `{usage}`."));
                    return None;
                }
                // The matcher reads a bare `...` as forwarded dots, which
                // take no parameter. In a word that has no `...` of its own,
                // it is an operand that the dots can't be.
                let stray_dots =
                    matched
                        .arguments()
                        .zip(matched.matches())
                        .find_map(|(argument, kind)| match (argument.value, kind) {
                            (Some(AnyRExpression::RDots(dots)), ArgumentMatch::Unknown) => {
                                Some(dots.syntax().text_trimmed_range())
                            },
                            _ => None,
                        });
                if let Some(dots) = stray_dots {
                    self.error(dots, DOTS_AS_OPERAND);
                    return None;
                }
                parameters
                    .iter()
                    .map(|parameter| matched.get(parameter).cloned())
                    .collect()
            },
        };

        let missing = parameters
            .iter()
            .zip(&values)
            .find(|(parameter, value)| value.is_none() && required.contains(parameter));
        if let Some((parameter, _)) = missing {
            self.error(
                range,
                format!("`{word}` needs an argument for `{parameter}`."),
            );
            return None;
        }
        Some(values)
    }

    fn optional_operand(&mut self, expr: Option<&AnyRExpression>) -> Option<Option<Operand>> {
        match expr {
            None => Some(None),
            Some(expr) => self.operand(expr, Slot::Value).map(Some),
        }
    }

    fn operand(&mut self, expr: &AnyRExpression, slot: Slot) -> Option<Operand> {
        let expr = self.unwrap_operand(expr)?;
        if let AnyRExpression::RIfStatement(statement) = &expr {
            return self.if_operand(statement, slot);
        }
        if let Some(call) = hole_call(&expr) {
            return self.hole(&call, slot).map(Operand::Hole);
        }
        if let AnyRExpression::RDots(dots) = &expr {
            self.error(dots.syntax().text_trimmed_range(), DOTS_AS_OPERAND);
            return None;
        }
        match slot {
            Slot::Type | Slot::Return => self.type_word(&expr, slot).map(Operand::Type),
            Slot::Value | Slot::ReturnedEnvironment => {
                self.error(
                    expr.syntax().text_trimmed_range(),
                    "Expected a `.()` hole, or an `if` whose condition is a hole.",
                );
                None
            },
        }
    }

    /// `expr` without the parentheses and braces around it. Air formats a
    /// multi-line `if` operand with braced branches, so a brace holding one
    /// expression reads as that expression, as R evaluates it.
    fn unwrap_operand(&mut self, expr: &AnyRExpression) -> Option<AnyRExpression> {
        let mut expr = strip_parentheses(expr.clone());
        while let AnyRExpression::RBracedStatements(braced) = &expr {
            let mut statements = braced
                .statements()
                .iter()
                .filter_map(|statement| statement.expression());
            let (Some(only), None) = (statements.next(), statements.next()) else {
                self.error(
                    braced.syntax().text_trimmed_range(),
                    "A braced operand holds exactly one expression.",
                );
                return None;
            };
            expr = strip_parentheses(only);
        }
        Some(expr)
    }

    /// A condition tests a formal directly, with `missing()` or with a type
    /// predicate such as `is.environment()`. Only a return type may omit
    /// `else`, leaving the result unknown when the condition is false.
    fn if_operand(&mut self, statement: &RIfStatement, slot: Slot) -> Option<Operand> {
        let condition = self.condition(&strip_parentheses(statement.condition().ok()?))?;

        let then = self.operand(&statement.consequence().ok()?, slot)?;
        let otherwise = match statement.else_clause() {
            Some(clause) => Some(Box::new(self.operand(&clause.alternative().ok()?, slot)?)),
            None if slot == Slot::Return => None,
            None => {
                self.error(
                    statement.syntax().text_trimmed_range(),
                    "An `if` operand needs an `else` branch.",
                );
                return None;
            },
        };
        Some(Operand::If {
            condition,
            then: Box::new(then),
            otherwise,
        })
    }

    /// A logical formal, a missingness check or a type test.
    fn condition(&mut self, condition: &AnyRExpression) -> Option<Condition> {
        let range = condition.syntax().text_trimmed_range();
        let Some(call) = hole_call(condition) else {
            self.error(range, EXPECTED_CONDITION);
            return None;
        };
        if let Some(missing) = missing_call(&call) {
            return self.missing(&missing, range).map(Condition::Missing);
        }
        if let Some((predicate, test)) = predicate_call(&call) {
            let Some(AnyRExpression::RIdentifier(identifier)) = only_unnamed_argument(&test) else {
                self.error(range, EXPECTED_CONDITION);
                return None;
            };
            let formal = self.forced_formal(&identifier.name_text(), range)?;
            return Some(Condition::Predicate(predicate, formal));
        }
        let Hole::Force(formal) = self.hole(&call, Slot::Value)? else {
            self.error(range, EXPECTED_CONDITION);
            return None;
        };
        Some(Condition::Force(formal))
    }

    /// The formal of `missing(formal)`, written in the hole at `range`. It
    /// doesn't force the formal, so it isn't recorded as a forcing hole.
    /// `missing(...)` is accepted, as R accepts it. A parenthesized argument
    /// is not, as R rejects `missing((x))`.
    fn missing(&mut self, call: &RCall, range: TextRange) -> Option<FormalRef> {
        let name = match only_unnamed_argument(call) {
            Some(AnyRExpression::RIdentifier(identifier)) => identifier.name_text(),
            Some(AnyRExpression::RDots(_)) => String::from("..."),
            _ => {
                self.error(range, EXPECTED_MISSING);
                return None;
            },
        };
        self.formal_in_hole(&name, range)
    }

    /// The content of a `.()` hole call.
    fn hole(&mut self, call: &RCall, slot: Slot) -> Option<Hole> {
        let range = call.syntax().text_trimmed_range();
        let Some(content) = only_unnamed_argument(call) else {
            self.error(range, "A `.()` hole takes exactly one unnamed argument.");
            return None;
        };
        let content = strip_parentheses(content);
        match &content {
            AnyRExpression::RDots(_) => {
                self.error(range, DOTS_IN_HOLE);
                None
            },
            AnyRExpression::RCall(inner) if is_call_to(inner, "missing") => {
                self.error(range, MISSING_OUTSIDE_CONDITION);
                None
            },
            AnyRExpression::RIdentifier(identifier) => self
                .forced_formal(&identifier.name_text(), range)
                .map(Hole::Force),
            AnyRExpression::RCall(inner) if is_call_to(inner, "substitute") => {
                let Some(AnyRExpression::RIdentifier(identifier)) = only_unnamed_argument(inner)
                else {
                    self.error(
                        range,
                        "`substitute()` in a hole takes a formal, as in `.(substitute(x))`.",
                    );
                    return None;
                };
                let formal = self.value_formal_in_hole(&identifier.name_text(), range)?;
                Some(Hole::Substitute(formal))
            },
            AnyRExpression::RCall(inner)
                if is_call_to(inner, "parent.frame") &&
                    only_argument(inner).is_some_and(|arg| is_generation(&arg, 2)) =>
            {
                if slot != Slot::ReturnedEnvironment {
                    self.error(
                        range,
                        "`.(parent.frame(2))` is only allowed inside `Returns(Environment(...))`.",
                    );
                    return None;
                }
                Some(Hole::Environment(EnvOperand::CallerOf))
            },
            _ => {
                if let Some(operation) = env_operation(&content) {
                    return Some(Hole::Environment(EnvOperand::Operation(operation)));
                }
                if let Some(parent) = parent_formal(&content) {
                    let formal = self.forced_formal(&parent, range)?;
                    return Some(Hole::Environment(EnvOperand::NewWithParent(formal)));
                }
                self.error(range, EXPECTED_HOLE_CONTENT);
                None
            },
        }
    }

    fn forced_formal(&mut self, name: &str, range: TextRange) -> Option<FormalRef> {
        let formal = self.value_formal_in_hole(name, range)?;
        self.entry_forced.push((formal, range, Forcing::Hole));
        Some(formal)
    }

    fn formal_in_hole(&mut self, name: &str, range: TextRange) -> Option<FormalRef> {
        let formal = self.formal_ref(name);
        if formal.is_none() {
            self.error(range, format!("`{name}` is not a formal of this function."));
        }
        formal
    }

    /// A formal whose value a hole reads. The dots are rejected by the
    /// formal they resolve to, so a backticked `` `...` `` is rejected too.
    fn value_formal_in_hole(&mut self, name: &str, range: TextRange) -> Option<FormalRef> {
        let formal = self.formal_in_hole(name, range)?;
        if self.signature.dots() == Some(formal.0) {
            self.error(range, DOTS_IN_HOLE);
            return None;
        }
        Some(formal)
    }

    fn head(&mut self, expr: &AnyRExpression) -> Head {
        match expr {
            AnyRExpression::RIdentifier(identifier) => Head::Core {
                name: identifier.name_text(),
                call: None,
            },
            AnyRExpression::RNamespaceExpression(namespace) => self.qualified_head(namespace, None),
            AnyRExpression::RCall(call) => match call.function() {
                Ok(AnyRExpression::RIdentifier(identifier)) => {
                    let name = identifier.name_text();
                    if name == "." {
                        return Head::Other;
                    }
                    Head::Core {
                        name,
                        call: Some(call.clone()),
                    }
                },
                Ok(AnyRExpression::RNamespaceExpression(namespace)) => {
                    self.qualified_head(&namespace, Some(call.clone()))
                },
                _ => Head::Other,
            },
            _ => Head::Other,
        }
    }

    fn qualified_head(&mut self, namespace: &RNamespaceExpression, call: Option<RCall>) -> Head {
        let Ok(operator) = namespace.operator() else {
            return Head::Other;
        };
        if operator.kind() == RSyntaxKind::COLON3 {
            self.error(
                namespace.syntax().text_trimmed_range(),
                "A package's word is written with `::`, not `:::`.",
            );
            return Head::Invalid;
        }
        let package = namespace.left().ok().and_then(|left| selector_name(&left));
        let name = namespace
            .right()
            .ok()
            .and_then(|right| selector_name(&right));
        let (Some(package), Some(name)) = (package, name) else {
            self.error(
                namespace.syntax().text_trimmed_range(),
                "A package's word is written `pkg::Word`, each name an identifier or a string that decodes.",
            );
            return Head::Invalid;
        };
        Head::Qualified {
            package,
            name,
            call,
        }
    }

    fn logical(&mut self, expr: &AnyRExpression, parameter: &str) -> Option<bool> {
        let value = literal_value(expr).and_then(|value| value.as_scalar_logical());
        if value.is_none() {
            self.error(
                expr.syntax().text_trimmed_range(),
                format!("`{parameter}` must be `TRUE` or `FALSE`."),
            );
        }
        value
    }

    fn formal_ref(&self, name: &str) -> Option<FormalRef> {
        self.signature.position(name).map(FormalRef)
    }

    /// Record an entry of a kind held once. `false`, with a diagnostic, when
    /// an earlier entry already holds it.
    fn hold(&mut self, kind: HeldOnce, range: TextRange) -> bool {
        if self.held.contains(&kind) {
            self.error(range, kind.message());
            return false;
        }
        self.held.push(kind);
        true
    }

    fn accept_forced(&mut self) {
        self.forced.append(&mut self.entry_forced);
    }

    /// A `.(x)` hole forces `x`, and `Combine(...)` forces the dots, which
    /// contradicts an entry that captures them. The two can be written in
    /// either order.
    fn check_forced_captures(&mut self) {
        let mut diagnostics = Vec::new();
        for (formal, range, forcing) in &self.forced {
            let Some(entry) = self.arguments.iter().find(|entry| entry.formal == *formal) else {
                continue;
            };
            let captures = matches!(
                entry.evaluation(),
                Some(
                    Evaluation::Quote |
                        Evaluation::EvalQ { .. } |
                        Evaluation::Bquote { .. } |
                        Evaluation::Substitute { .. }
                )
            );
            if !captures {
                continue;
            }
            let Some(name) = self.signature.formals().get(formal.0).map(Formal::name) else {
                continue;
            };
            let written = match forcing {
                Forcing::Hole => format!(".({})", sym_quote_invalid(name)),
                Forcing::CombinedDots => String::from("Combine(...)"),
            };
            diagnostics.push(DeclarationDiagnostic {
                range: *range,
                message: format!("`{written}` forces `{name}`, which its entry captures."),
            });
        }
        self.diagnostics.append(&mut diagnostics);
    }

    fn word_error(&mut self, name: &str, range: TextRange, expected: &str) {
        let known = EVALUATION_WORDS.contains(&name) ||
            Lookup::from_word(name).is_some() ||
            EFFECT_WORDS.contains(&name) ||
            is_type_word(name);
        let message = match known {
            true => format!("`{name}` can't be used here. {expected}"),
            false => format!(
                "Unknown word `{name}`. A word outside Oak's core vocabulary is written with its package, as in `pkg::{name}`."
            ),
        };
        self.error(range, message);
    }

    fn error(&mut self, range: TextRange, message: impl Into<String>) {
        self.diagnostics.push(DeclarationDiagnostic {
            range,
            message: message.into(),
        });
    }
}

impl HeldOnce {
    fn message(self) -> &'static str {
        match self {
            HeldOnce::Attach => "A declaration holds at most one `Attach()` entry.",
            HeldOnce::Source => "A declaration holds at most one `Source()` entry.",
            HeldOnce::Eval => "A declaration holds at most one `Eval()` entry.",
            HeldOnce::Assignment => {
                "A declaration holds at most one `Assign()` or `BindingOperator` entry."
            },
            HeldOnce::Result => "A declaration holds at most one `Combine` or `Returns()` entry.",
            HeldOnce::ArgumentHandler => {
                "A declaration holds at most one `Bquote` or `Substitute` entry."
            },
        }
    }
}

fn held_once(effect: &EffectEntry) -> Option<HeldOnce> {
    match effect {
        EffectEntry::Attach { .. } => Some(HeldOnce::Attach),
        EffectEntry::Source { .. } => Some(HeldOnce::Source),
        EffectEntry::Eval { .. } => Some(HeldOnce::Eval),
        EffectEntry::Assign { .. } | EffectEntry::BindingOperator { .. } => {
            Some(HeldOnce::Assignment)
        },
        EffectEntry::Combine { .. } | EffectEntry::Returns(_) => Some(HeldOnce::Result),
        EffectEntry::PackageName { .. } | EffectEntry::Qualified(_) => None,
    }
}

/// The call when `expr` is a `.()` hole.
fn hole_call(expr: &AnyRExpression) -> Option<RCall> {
    let AnyRExpression::RCall(call) = expr else {
        return None;
    };
    is_call_to(call, ".").then(|| call.clone())
}

/// The `missing()` call when a hole holds one.
fn missing_call(hole: &RCall) -> Option<RCall> {
    match strip_parentheses(only_unnamed_argument(hole)?) {
        AnyRExpression::RCall(inner) if is_call_to(&inner, "missing") => Some(inner),
        _ => None,
    }
}

/// Whether `expr` is `.(...)`.
fn is_dots_hole(expr: &AnyRExpression) -> bool {
    hole_call(expr)
        .and_then(|call| only_unnamed_argument(&call))
        .is_some_and(|content| matches!(strip_parentheses(content), AnyRExpression::RDots(_)))
}

fn is_call_to(call: &RCall, name: &str) -> bool {
    matches!(call.function(), Ok(AnyRExpression::RIdentifier(identifier)) if identifier.name_text() == name)
}

fn is_plus(binary: &RBinaryExpression) -> bool {
    binary
        .operator()
        .is_ok_and(|operator| operator.kind() == RSyntaxKind::PLUS)
}

/// A side of `pkg::Word`, as R reads it: an identifier without backticks, or
/// a string's decoded value (`"\x57ord"` is `Word`). `None` for `...`, `..1`
/// and a string whose escapes don't decode.
fn selector_name(selector: &AnyRSelector) -> Option<String> {
    match selector {
        AnyRSelector::RIdentifier(identifier) => Some(identifier.name_text()),
        AnyRSelector::RStringValue(string) => decode_string(string.value().ok()?.text_trimmed()),
        AnyRSelector::RDots(_) | AnyRSelector::RDotDotI(_) | AnyRSelector::RBogusSelector(_) => {
            None
        },
    }
}

/// The name of a bare or called core word, without reporting anything.
fn core_name(expr: &AnyRExpression) -> Option<String> {
    match expr {
        AnyRExpression::RIdentifier(identifier) => Some(identifier.name_text()),
        AnyRExpression::RCall(call) => match call.function() {
            Ok(AnyRExpression::RIdentifier(identifier)) => Some(identifier.name_text()),
            _ => None,
        },
        _ => None,
    }
}

fn is_type_word(name: &str) -> bool {
    matches!(name, "Never" | "Environment") ||
        AtomicKind::ALL.iter().any(|kind| kind.word() == name)
}

fn predicate_call(hole: &RCall) -> Option<(TypePredicate, RCall)> {
    let AnyRExpression::RCall(test) = strip_parentheses(only_unnamed_argument(hole)?) else {
        return None;
    };
    let predicate = TypePredicate::ALL
        .iter()
        .find(|predicate| is_call_to(&test, predicate.name()))?;
    Some((*predicate, test))
}

fn parent_formal(expr: &AnyRExpression) -> Option<String> {
    let AnyRExpression::RCall(call) = expr else {
        return None;
    };
    if !is_call_to(call, "new.env") {
        return None;
    }
    let arguments = call.arguments().ok()?;
    let mut items = arguments.items().iter();
    let parent = items.next()?.ok()?;
    if items.next().is_some() || supplied_name(&parent.name_clause()?.name().ok()?) != "parent" {
        return None;
    }
    let AnyRExpression::RIdentifier(identifier) = parent.value()? else {
        return None;
    };
    Some(identifier.name_text())
}

/// The value of a call's only argument, when it has one and it is unnamed.
fn only_unnamed_argument(call: &RCall) -> Option<AnyRExpression> {
    only_argument(call)
        .filter(|arg| arg.name_clause().is_none())?
        .value()
}

fn only_argument(call: &RCall) -> Option<RArgument> {
    let arguments = call.arguments().ok()?;
    let mut items = arguments.items().iter();
    let only = items.next()?.ok()?;
    items.next().is_none().then_some(only)
}
