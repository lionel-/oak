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

use crate::declaration::facts::derive_visits;
use crate::declaration::facts::formal_uses;
use crate::declaration::facts::FormalUse;
use crate::declaration::ArgumentEntry;
use crate::declaration::AtomicKind;
use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EnvOperand;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Lookup;
use crate::declaration::LookupEnvir;
use crate::declaration::LookupOperation;
use crate::declaration::Operand;
use crate::declaration::Operation;
use crate::declaration::QualifiedArgument;
use crate::declaration::QualifiedOperation;
use crate::declaration::Statement;
use crate::declaration::Tag;
use crate::declaration::TypeExpr;
use crate::declaration::TypePredicate;
use crate::effects::literal_string;
use crate::effects::DirWalk;
use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;
use crate::signature::argument_name;
use crate::signature::env_operation;
use crate::signature::is_generation;
use crate::signature::match_arguments;
use crate::signature::supplied_name;
use crate::signature::ArgumentMatch;
use crate::signature::Signature;
use crate::value::Value;
use crate::value_eval::literal_value;

/// A [`Declaration`] and the problems found while reading it. An entry or
/// statement with a problem is left out of the declaration, so the
/// declaration holds what was read without guessing.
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

/// The operations of the core vocabulary.
const OPERATIONS: &[&str] = &[
    "Attach",
    "Source",
    "Assign",
    "BindingOperator",
    "Eval",
    "Bquote",
    "Substitute",
    "Get",
    "GetFunction",
    "MatchFun",
    "Combine",
    "ForwardCallerArguments",
    "Returns",
    "ReturnEarly",
];
const TAGS: &[&str] = &["PackageName"];
const COMBINE_PARAMETERS: &[&str] = &["...", "recursive", "use.names"];

const EXPECTED_ENTRY: &str =
    "A named entry takes the tag `PackageName`, a type such as `Character`, or the tag followed by `+` and a type.";
const OPERATION_IN_ENTRY: &str =
    "Operations go in the final block, as in `oak({ MatchFun(.(FUN)) })`, not in a named entry.";
const EXPECTED_TYPE: &str =
    "A type is `Never`, `Environment` or an atomic type name such as `Character`.";
const NAMESPACE_LITERAL: &str =
    "`asNamespace()` in a hole takes a string literal, as in `.(asNamespace(\"base\"))`.";
const EXPECTED_OPERATION: &str = "A statement is an operation such as `Attach()`, `Source()`, `Assign()`, `BindingOperator`, `Eval()`, `Bquote()`, `Substitute()`, `Get()`, `GetFunction()` or `MatchFun()`, a `.()` hole, `Returns()` or `ReturnEarly()`.";
const RETURNS_WITH_RETURN_EARLY: &str = "`Returns()` and `ReturnEarly()` can't be combined: a call that returns early supplies no value to its caller.";
const EXPECTED_BLOCK: &str =
    "Operations go in one final block, as in `oak({ Attach(.(package)) })`, even for one operation.";
const EXPECTED_HOLE_CONTENT: &str = "A `.()` hole holds a formal, `substitute()` of a formal, or one of `parent.frame()`, `globalenv()`, `environment()` and `new.env()`.";
const EXPECTED_CONDITION: &str = "An `if` condition takes a formal in a hole, as in `.(x)`, `.(missing(x))` or `.(is.environment(x))`.";
const EXPECTED_GUARD: &str = "A statement's `if` tests `.(is.character(x))` for the formal `x` that `GetFunction()` looks up, as in `if (.(is.character(what))) GetFunction(.(what))`.";
const EXPECTED_MISSING: &str = "`missing()` in a hole takes one formal, as in `.(missing(envir))`.";
const MISSING_OUTSIDE_CONDITION: &str =
    "`.(missing())` is only an `if` condition, as in `if (.(missing(envir))) .(parent.frame()) else .(envir)`.";
const DOTS_IN_HOLE: &str = "A `.()` hole holds the value of one formal, and the dots are not one value. Write a bare `...` where an operation takes the dots, as in `Combine(...)`.";
const DOTS_AS_OPERAND: &str =
    "The dots are not one value. Only an operation that takes the dots, such as `Combine(...)`, accepts a bare `...`.";
const ORDER: &str = "Oak applies a call's evaluations of written arguments first, then `Assign()` or `BindingOperator`, then `Attach()`, then `Source()`.";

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
        statements: Vec::new(),
        ranges: Vec::new(),
        held: Vec::new(),
    };
    if let Ok(arguments) = oak.arguments() {
        let mut block = false;
        for argument in arguments.items().iter().flatten() {
            parser.entry(&argument, &mut block);
        }
    }
    parser.check_visits();
    Some(parser.finish())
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
    statements: Vec<Statement>,
    /// The range of each accepted statement, for the diagnostics that
    /// compare statements.
    ranges: Vec<TextRange>,
    /// The kinds held once that an accepted statement already has.
    held: Vec<HeldOnce>,
}

/// A kind of operation that a declaration holds at most once, so a second
/// one would have to replace the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldOnce {
    Attach,
    Source,
    IndirectEval,
    Assignment,
    ArgumentHandler,
    ReturnEarly,
}

/// What an expression is, as a name of the vocabulary.
enum Head {
    /// A core name, bare (`BindingOperator`) or called (`Eval(...)`).
    Core { name: String, call: Option<RCall> },
    /// A package's operation, bare (`pkg::Op`) or called (`pkg::Op(...)`).
    Qualified {
        package: String,
        name: String,
        call: Option<RCall>,
    },
    /// A malformed package operation, already reported.
    Invalid,
    /// Not a name of the vocabulary.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A hole or an `if` between holes.
    Value,
    /// A value slot that also takes types.
    Type,
    /// A type slot that also takes an environment operand and optional `else`.
    Return,
    /// A frame inside `Returns(Environment(...))`, which can name the
    /// caller's caller with `.(parent.frame(2))`.
    ReturnedEnvironment,
}

impl Parser {
    fn finish(mut self) -> ParsedDeclaration {
        let mut declaration = Declaration {
            visits: derive_visits(&self.statements),
            signature: self.signature,
            arguments: self.arguments,
            statements: self.statements,
        };
        // Calls with handlers skip the writer check, so a lookup would be
        // ignored. The handler may come before or after the lookup.
        if declaration.lookups().next().is_some() && declaration.is_semantic() {
            let mut kept = Vec::new();
            for (statement, range) in declaration.statements.into_iter().zip(self.ranges) {
                if matches!(statement, Statement::Operation {
                    operation: Operation::Lookup { .. },
                    ..
                }) {
                    self.diagnostics.push(DeclarationDiagnostic {
                        range,
                        message: String::from(
                            "A lookup operation can't be used in a declaration with handlers.",
                        ),
                    });
                    continue;
                }
                kept.push(statement);
            }
            declaration.visits = derive_visits(&kept);
            declaration.statements = kept;
        }
        ParsedDeclaration {
            declaration,
            diagnostics: self.diagnostics,
        }
    }

    fn entry(&mut self, argument: &RArgument, block: &mut bool) {
        let range = argument.syntax().text_trimmed_range();
        let Some(value) = argument.value() else {
            self.error(range, "An entry needs a value.");
            return;
        };
        match argument.name_clause() {
            Some(clause) => {
                if *block {
                    self.error(range, "The block comes last, after the named entries.");
                    return;
                }
                self.argument_entry(&clause, &value, range);
            },
            None => {
                let AnyRExpression::RBracedStatements(braced) = &value else {
                    self.error(range, EXPECTED_BLOCK);
                    return;
                };
                if *block {
                    self.error(range, "A declaration has one block.");
                    return;
                }
                *block = true;
                for statement in braced.statements().iter() {
                    if let Some(expr) = statement.expression() {
                        self.statement(&expr);
                    }
                }
            },
        }
    }

    /// `formal = Tag`, `formal = Type` or `formal = Tag + Type`.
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
                self.tag_and_type(binary)
            },
            _ if core_name(value).is_some_and(|name| is_type_name(&name)) => {
                self.type_expr(value, Slot::Type).map(|ty| (None, Some(ty)))
            },
            _ => self.tag(value).map(|tag| (Some(tag), None)),
        };
        let Some((tag, ty)) = parts else {
            return;
        };
        if tag.is_some() && self.signature.dots() == Some(formal.index()) {
            self.error(range, "A tag needs a single formal, not `...`.");
            return;
        }
        self.arguments.push(ArgumentEntry { formal, tag, ty });
    }

    fn tag_and_type(
        &mut self,
        binary: &RBinaryExpression,
    ) -> Option<(Option<Tag>, Option<TypeExpr>)> {
        let left = binary.left().ok()?;
        let right = binary.right().ok()?;
        let tag = self.tag(&left)?;
        let ty = self.type_expr(&right, Slot::Type)?;
        Some((Some(tag), Some(ty)))
    }

    fn tag(&mut self, expr: &AnyRExpression) -> Option<Tag> {
        let range = expr.syntax().text_trimmed_range();
        let Some(name) = core_name(expr).filter(|name| name != ".") else {
            self.error(range, EXPECTED_ENTRY);
            return None;
        };
        if name == "PackageName" {
            if matches!(expr, AnyRExpression::RCall(_)) {
                self.error(range, "Write `PackageName` without parentheses.");
                return None;
            }
            return Some(Tag::PackageName);
        }
        if OPERATIONS.contains(&name.as_str()) {
            self.error(range, OPERATION_IN_ENTRY);
            return None;
        }
        self.name_error(&name, range, EXPECTED_ENTRY);
        None
    }

    /// Read one statement of the block and accept it unless it conflicts
    /// with the statements before it.
    fn statement(&mut self, expr: &AnyRExpression) {
        let range = expr.syntax().text_trimmed_range();
        let guarded = matches!(expr, AnyRExpression::RIfStatement(_));
        let statement = match expr {
            AnyRExpression::RIfStatement(guarded) => self.guarded(guarded, range),
            AnyRExpression::RCall(call) if is_call_to(call, "Returns") => self.returns(call, range),
            AnyRExpression::RCall(call) if is_call_to(call, "ReturnEarly") => {
                self.return_early(call, range)
            },
            _ => match hole_call(expr) {
                Some(hole) => self.hole_statement(&hole),
                None => self
                    .operation(expr, false)
                    .map(|operation| Statement::Operation {
                        operation,
                        returns: false,
                    }),
            },
        };
        let Some(statement) = statement else {
            return;
        };
        if let (
            false,
            Statement::Operation {
                operation:
                    Operation::Lookup {
                        lookup: LookupOperation::GetFunction { .. },
                        formal,
                    },
                ..
            },
        ) = (guarded, &statement)
        {
            let name = sym_quote_invalid(self.signature.formals()[formal.index()].name());
            self.error(
                range,
                format!(
                    "`GetFunction(.({name}))` is written under `if (.(is.character({name})))`: R looks up a string as a function and uses a function as it is."
                ),
            );
            return;
        }
        if let Some(kind) = held_once(&statement) {
            if !self.hold(kind, range) {
                return;
            }
        }
        let returns_early = matches!(statement, Statement::ReturnEarly(_));
        if self
            .statements
            .iter()
            .any(|earlier| matches!(earlier, Statement::ReturnEarly(_)))
        {
            let message = match is_result(&statement) {
                true => RETURNS_WITH_RETURN_EARLY,
                false => "`ReturnEarly()` comes last in the block.",
            };
            self.error(range, message);
            return;
        }
        if self.statements.iter().any(is_result) {
            let message = match returns_early {
                true => RETURNS_WITH_RETURN_EARLY,
                false => "`Returns()` comes last in the block.",
            };
            self.error(range, message);
            return;
        }
        if !self.check_order(&statement, range) {
            return;
        }
        self.statements.push(statement);
        self.ranges.push(range);
    }

    /// `if (.(is.character(x))) GetFunction(.(x))`.
    fn guarded(&mut self, guarded: &RIfStatement, range: TextRange) -> Option<Statement> {
        let condition = strip_parentheses(guarded.condition().ok()?);
        let tested = hole_call(&condition)
            .and_then(|hole| only_unnamed_argument(&hole))
            .and_then(|content| match strip_parentheses(content) {
                AnyRExpression::RCall(test) if is_call_to(&test, "is.character") => {
                    match only_unnamed_argument(&test) {
                        Some(AnyRExpression::RIdentifier(identifier)) => {
                            Some(identifier.name_text())
                        },
                        _ => None,
                    }
                },
                _ => None,
            });
        let Some(tested) = tested else {
            self.error(range, EXPECTED_GUARD);
            return None;
        };
        if guarded.else_clause().is_some() {
            self.error(range, "A guarded statement has no `else`.");
            return None;
        }
        let tested = self.forced_formal(&tested, condition.syntax().text_trimmed_range())?;
        let body = self.unwrap_operand(&guarded.consequence().ok()?)?;
        let operation = self.operation(&body, false)?;
        let Operation::Lookup {
            lookup: LookupOperation::GetFunction { .. },
            formal,
        } = &operation
        else {
            self.error(
                range,
                "Only `GetFunction()` takes an `is.character()` guard.",
            );
            return None;
        };
        if *formal != tested {
            let tested = sym_quote_invalid(self.signature.formals()[tested.index()].name());
            let looked_up = sym_quote_invalid(self.signature.formals()[formal.index()].name());
            self.error(
                range,
                format!("The guard tests `{tested}`, but `GetFunction()` looks up `{looked_up}`."),
            );
            return None;
        }
        Some(Statement::Operation {
            operation,
            returns: false,
        })
    }

    /// `Returns(operation)` or `Returns(operand)`.
    fn returns(&mut self, call: &RCall, range: TextRange) -> Option<Statement> {
        let arguments =
            self.operation_arguments("Returns", range, Some(call), &["value"], &["value"])?;
        let value = arguments[0].as_ref()?;
        let is_operation = match strip_parentheses(value.clone()) {
            AnyRExpression::RCall(inner) if is_call_to(&inner, ".") => false,
            AnyRExpression::RNamespaceExpression(_) => true,
            expr => {
                core_name(&expr).is_some_and(|name| OPERATIONS.contains(&name.as_str())) ||
                    matches!(&expr, AnyRExpression::RCall(inner) if matches!(inner.function(), Ok(AnyRExpression::RNamespaceExpression(_))))
            },
        };
        if is_operation {
            let operation = self.operation(&strip_parentheses(value.clone()), true)?;
            return Some(Statement::Operation {
                operation,
                returns: true,
            });
        }
        self.operand(value, Slot::Return).map(Statement::Returns)
    }

    /// `ReturnEarly()` requires a formal's value, as in `ReturnEarly(.(x))`.
    /// A type, an environment hole or an unevaluated expression won't do.
    fn return_early(&mut self, call: &RCall, range: TextRange) -> Option<Statement> {
        let arguments =
            self.operation_arguments("ReturnEarly", range, Some(call), &["value"], &["value"])?;
        match self.operand(arguments[0].as_ref()?, Slot::Value)? {
            operand @ Operand::Hole(Hole::Force(_)) => Some(Statement::ReturnEarly(operand)),
            _ => {
                self.error(
                    range,
                    "`ReturnEarly()` takes a formal's value, as in `ReturnEarly(.(value))`.",
                );
                None
            },
        }
    }

    /// `.(x)` consumes a value, `.(substitute(x))` retains an expression.
    fn hole_statement(&mut self, call: &RCall) -> Option<Statement> {
        let hole = self.hole(call, Slot::Value)?;
        if matches!(hole, Hole::Environment(_)) {
            self.error(
                call.syntax().text_trimmed_range(),
                "A hole written as a statement holds a formal or `substitute()` of one.",
            );
            return None;
        }
        Some(Statement::Operation {
            operation: Operation::Hole(hole),
            returns: false,
        })
    }

    fn operation(&mut self, value: &AnyRExpression, returns: bool) -> Option<Operation> {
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
                    .map(Operation::Qualified)
            },
            Head::Invalid => return None,
            Head::Other => {
                self.error(range, EXPECTED_OPERATION);
                return None;
            },
        };
        let call = call.as_ref();

        if let Some(lookup) = Lookup::from_name(&name) {
            return self.lookup(lookup, range, call);
        }
        match name.as_str() {
            "Attach" => {
                let arguments =
                    self.operation_arguments(&name, range, call, &["package"], &["package"])?;
                let package = self.operand(arguments[0].as_ref()?, Slot::Value)?;
                Some(Operation::Attach { package })
            },
            "Source" => self.source(range, call),
            "Assign" => {
                let arguments = self.operation_arguments(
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
                Some(Operation::Assign {
                    name: bound_name,
                    value,
                    envir,
                    value_envir,
                    inherits,
                })
            },
            "BindingOperator" => {
                let arguments = self.operation_arguments(&name, range, call, &["read"], &[])?;
                let read = match &arguments[0] {
                    None => false,
                    Some(read) => self.logical(read, "read")?,
                };
                let access = match read {
                    true => TargetAccess::ReadWrite,
                    false => TargetAccess::Write,
                };
                Some(Operation::BindingOperator { access })
            },
            "ForwardCallerArguments" => {
                self.operation_arguments(&name, range, call, &[], &[])?;
                Some(Operation::ForwardCallerArguments)
            },
            "Eval" => self.eval(range, call),
            "Bquote" => {
                let arguments =
                    self.operation_arguments(&name, range, call, &["expr", "where", "splice"], &[
                        "expr",
                    ])?;
                let expr = self.written_expression("Bquote", arguments[0].as_ref()?, range)?;
                let where_env = self.optional_operand(arguments[1].as_ref())?;
                let splice = self.optional_operand(arguments[2].as_ref())?;
                Some(Operation::Bquote {
                    expr,
                    where_env,
                    splice,
                })
            },
            "Substitute" => {
                let arguments =
                    self.operation_arguments(&name, range, call, &["expr", "env"], &["expr"])?;
                let expr = self.written_expression("Substitute", arguments[0].as_ref()?, range)?;
                let env = self.optional_operand(arguments[1].as_ref())?;
                Some(Operation::Substitute { expr, env })
            },
            "Combine" => {
                if !returns {
                    self.error(
                        range,
                        "`Combine()` only describes a result: write `Returns(Combine(...))`.",
                    );
                    return None;
                }
                self.combine(range, call)
            },
            _ => {
                self.name_error(&name, range, EXPECTED_OPERATION);
                None
            },
        }
    }

    /// `Get(.(x))`, `GetFunction(.(x), envir =)` or `MatchFun(.(x))`.
    fn lookup(
        &mut self,
        lookup: Lookup,
        range: TextRange,
        call: Option<&RCall>,
    ) -> Option<Operation> {
        let name = lookup.name();
        let Some(call) = call else {
            self.error(
                range,
                format!("Write the formal `{name}()` looks up, as in `{name}(.(FUN))`."),
            );
            return None;
        };
        let parameters: &[&str] = match lookup {
            Lookup::GetFunction => &["x", "envir"],
            Lookup::Get | Lookup::MatchFun => {
                if call
                    .arguments()
                    .ok()?
                    .items()
                    .iter()
                    .flatten()
                    .any(|argument| argument_name(&argument).as_deref() == Some("envir"))
                {
                    self.error(range, "Only `GetFunction()` takes an `envir`.");
                    return None;
                }
                &["x"]
            },
        };
        let arguments = self.operation_arguments(name, range, Some(call), parameters, &["x"])?;
        let Operand::Hole(Hole::Force(formal)) =
            self.operand(arguments[0].as_ref()?, Slot::Value)?
        else {
            self.error(
                range,
                format!("`{name}()` takes a formal's value, as in `{name}(.(FUN))`."),
            );
            return None;
        };
        let lookup = match lookup {
            Lookup::Get => LookupOperation::Get,
            Lookup::GetFunction => LookupOperation::GetFunction {
                envir: match arguments.get(1).cloned().flatten() {
                    Some(envir) => Some(self.lookup_envir(&envir)?),
                    None => None,
                },
            },
            Lookup::MatchFun => LookupOperation::MatchFun,
        };
        Some(Operation::Lookup { lookup, formal })
    }

    /// `GetFunction()`'s `envir`: a formal, an environment operation, or
    /// `.(asNamespace("pkg"))`, which no other operand can name.
    fn lookup_envir(&mut self, expr: &AnyRExpression) -> Option<LookupEnvir> {
        let expr = self.unwrap_operand(expr)?;
        let range = expr.syntax().text_trimmed_range();
        let namespace = hole_call(&expr)
            .and_then(|hole| only_unnamed_argument(&hole))
            .and_then(|content| match strip_parentheses(content) {
                AnyRExpression::RCall(call) if is_call_to(&call, "asNamespace") => Some(call),
                _ => None,
            });
        if let Some(call) = namespace {
            let name = only_unnamed_argument(&call)
                .and_then(|argument| literal_string(&strip_parentheses(argument)));
            let Some(name) = name else {
                self.error(range, NAMESPACE_LITERAL);
                return None;
            };
            return Some(LookupEnvir::Namespace(name));
        }
        match self.operand(&expr, Slot::Value)? {
            operand @ Operand::Hole(
                Hole::Force(_) | Hole::Environment(EnvOperand::Operation(_)),
            ) => Some(LookupEnvir::Operand(operand)),
            _ => {
                self.error(
                    range,
                    "`GetFunction()`'s `envir` takes a formal, an environment operation such as `.(globalenv())`, or `.(asNamespace(\"pkg\"))`.",
                );
                None
            },
        }
    }

    /// `Eval(expr, envir =, enclos =, eager = TRUE)`.
    fn eval(&mut self, range: TextRange, call: Option<&RCall>) -> Option<Operation> {
        let arguments = self.operation_arguments(
            "Eval",
            range,
            call,
            &["expr", "envir", "enclos", "eager"],
            &["expr"],
        )?;
        let expr = match self.operand(arguments[0].as_ref()?, Slot::Value)? {
            Operand::Hole(hole @ (Hole::Force(_) | Hole::Substitute(_))) => hole,
            _ => {
                self.error(
                    range,
                    "`Eval()` takes `.(x)`, a value that is code, or `.(substitute(x))`, the expression the caller wrote.",
                );
                return None;
            },
        };
        let envir = self.optional_operand(arguments[1].as_ref())?;
        let enclos = self.optional_operand(arguments[2].as_ref())?;
        let timing = match &arguments[3] {
            None => EvalTiming::Eager,
            Some(eager) => match self.logical(eager, "eager")? {
                true => EvalTiming::Eager,
                false => EvalTiming::Lazy,
            },
        };
        match &expr {
            Hole::Force(_) if timing == EvalTiming::Lazy => {
                self.error(
                    range,
                    "`eager = FALSE` takes the expression the caller wrote, `.(substitute(x))`: Oak can't delay evaluating a value.",
                );
                return None;
            },
            _ => {},
        }
        Some(Operation::Eval {
            expr,
            envir,
            enclos,
            timing,
        })
    }

    /// The formal of `.(substitute(x))`, the written expression `operation`
    /// reads.
    fn written_expression(
        &mut self,
        operation: &'static str,
        expr: &AnyRExpression,
        range: TextRange,
    ) -> Option<FormalRef> {
        let Operand::Hole(Hole::Substitute(formal)) = self.operand(expr, Slot::Value)? else {
            self.error(
                range,
                format!(
                    "`{operation}()` takes the expression the caller wrote, as in `{operation}(.(substitute(expr)))`."
                ),
            );
            return None;
        };
        Some(formal)
    }

    /// Statements apply in the order the scan applies a call's operations.
    /// An `Eval()` of a value takes over the scan of the call, so it can't
    /// share a block with operations that change the caller, argument
    /// evaluation or control flow, in either order.
    fn check_order(&mut self, statement: &Statement, range: TextRange) -> bool {
        let indirect = |statement: &Statement| {
            matches!(statement, Statement::Operation {
                operation: Operation::Eval {
                    expr: Hole::Force(_),
                    ..
                },
                ..
            })
        };
        let interacts = |statement: &Statement| {
            rank(statement).is_some() ||
                matches!(
                    statement,
                    Statement::Returns(Operand::Hole(Hole::Substitute(_))) |
                        Statement::ReturnEarly(_) |
                        Statement::Operation {
                            operation: Operation::Hole(Hole::Substitute(_)),
                            ..
                        }
                )
        };
        let conflict = self.statements.iter().find(|earlier| {
            (indirect(statement) && interacts(earlier)) ||
                (interacts(statement) && indirect(earlier))
        });
        if let Some(earlier) = conflict {
            let other = match indirect(statement) {
                true => earlier,
                false => statement,
            };
            self.error(
                range,
                format!(
                    "An `Eval()` of a value can't be combined with `{}`: when Oak follows the evaluated code, it applies none of the call's other operations.",
                    statement_name(other)
                ),
            );
            return false;
        }
        let Some(own) = rank(statement) else {
            return true;
        };
        let later = self
            .statements
            .iter()
            .find(|earlier| rank(earlier).is_some_and(|earlier| earlier > own));
        if let Some(earlier) = later {
            self.error(
                range,
                format!(
                    "`{}` can't come after `{}`. {ORDER}",
                    statement_name(statement),
                    statement_name(earlier)
                ),
            );
            return false;
        }
        true
    }

    /// A formal's written expression is evaluated by one operation at most,
    /// and not when the declaration also reads its value: the scan visits
    /// each argument once. Retaining the expression alongside either is
    /// coherent, as `function(x) { force(x); substitute(x) }` is. Each
    /// diagnostic gives the position of the other statement, so that two
    /// identical statements can be told apart.
    fn check_visits(&mut self) {
        let uses = formal_uses(&self.statements);
        let evaluation = |formal: FormalRef, before: usize| {
            uses[..before].iter().find_map(|other| match other.usage {
                FormalUse::Evaluated(by) if other.formal == formal => Some((by, other.statement)),
                _ => None,
            })
        };
        let mut diagnostics = Vec::new();
        for (index, current) in uses.iter().enumerate() {
            let name = sym_quote_invalid(self.signature.formals()[current.formal.index()].name());
            let range = self.ranges[current.statement];
            let message = match current.usage {
                FormalUse::Evaluated(by) => {
                    let Some((first, other)) = evaluation(current.formal, index) else {
                        continue;
                    };
                    format!(
                        "`{name}` is evaluated as written here by `{}()` and at {:?} by `{}()`.",
                        by.name(),
                        self.ranges[other],
                        first.name()
                    )
                },
                FormalUse::Value => {
                    let Some((by, other)) = evaluation(current.formal, uses.len()) else {
                        continue;
                    };
                    let reported = uses[..index].iter().any(|earlier| {
                        earlier.usage == FormalUse::Value &&
                            earlier.formal == current.formal &&
                            earlier.statement == current.statement
                    });
                    if reported {
                        continue;
                    }
                    format!(
                        "`{name}` is read as a value here, but `{}()` at {:?} evaluates its written expression.",
                        by.name(),
                        self.ranges[other]
                    )
                },
                FormalUse::Retained => continue,
            };
            diagnostics.push(DeclarationDiagnostic { range, message });
        }
        diagnostics.sort_by_key(|diagnostic| diagnostic.range.start());
        self.diagnostics.append(&mut diagnostics);
    }

    fn type_expr(&mut self, expr: &AnyRExpression, slot: Slot) -> Option<TypeExpr> {
        let range = expr.syntax().text_trimmed_range();
        match self.head(expr) {
            Head::Core { name, call } => {
                let ty = if name == "Never" {
                    TypeExpr::Never
                } else if name == "Environment" {
                    if let Some(call) = &call {
                        if slot == Slot::Return {
                            let arguments =
                                self.operation_arguments(&name, range, Some(call), &["envir"], &[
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
                } else if let Some(kind) =
                    AtomicKind::ALL.iter().find(|kind| kind.type_name() == name)
                {
                    TypeExpr::Atomic(*kind)
                } else {
                    self.name_error(&name, range, EXPECTED_TYPE);
                    return None;
                };
                self.operation_arguments(&name, range, call.as_ref(), &[], &[])?;
                Some(ty)
            },
            Head::Invalid => None,
            Head::Qualified { .. } | Head::Other => {
                self.error(range, EXPECTED_TYPE);
                None
            },
        }
    }

    fn source(&mut self, range: TextRange, call: Option<&RCall>) -> Option<Operation> {
        let arguments = self.operation_arguments(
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
        Some(Operation::Source {
            path,
            envir,
            target,
        })
    }

    /// `Combine(..., recursive =, use.names =)`.
    fn combine(&mut self, range: TextRange, call: Option<&RCall>) -> Option<Operation> {
        let arguments =
            self.operation_arguments("Combine", range, call, COMBINE_PARAMETERS, &[])?;
        let recursive = self.optional_operand(arguments[1].as_ref())?;
        let use_names = self.optional_operand(arguments[2].as_ref())?;
        let dots = match call {
            None => None,
            Some(call) => self.combined_dots(call)?,
        };
        Some(Operation::Combine {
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
                    "An argument of an operation needs a value.",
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
        Some(dots)
    }

    /// A package's operation, with its arguments read as operands. Oak
    /// doesn't know the operation's parameters, so any names and positions are kept.
    fn qualified(
        &mut self,
        package: String,
        name: String,
        call: Option<&RCall>,
    ) -> Option<QualifiedOperation> {
        let mut arguments = Vec::new();
        if let Some(call) = call {
            let items = call.arguments().ok()?;
            for argument in items.items().iter().flatten() {
                let Some(value) = argument.value() else {
                    self.error(
                        argument.syntax().text_trimmed_range(),
                        "An argument of an operation needs a value.",
                    );
                    return None;
                };
                let name = match argument.name_clause() {
                    Some(clause) => Some(supplied_name(&clause.name().ok()?)),
                    None => None,
                };
                let value = self.operand(&value, Slot::Type)?;
                arguments.push(QualifiedArgument { name, value });
            }
        }
        Some(QualifiedOperation {
            package,
            name,
            arguments,
        })
    }

    /// Match the arguments of a core operation written at `range` to its
    /// parameters. One entry per parameter, `None` when the call doesn't
    /// supply it. A bare name supplies none.
    fn operation_arguments(
        &mut self,
        operation: &str,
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
                    let usage = format!("{operation}({})", parameters.join(", "));
                    self.error(range, format!("The arguments don't match `{usage}`."));
                    return None;
                }
                // The matcher reads a bare `...` as forwarded dots, which
                // take no parameter. In an operation that has no `...` of its own,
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
                format!("`{operation}` needs an argument for `{parameter}`."),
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
            Slot::Type | Slot::Return => self.type_expr(&expr, slot).map(Operand::Type),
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
            AnyRExpression::RCall(inner) if is_call_to(inner, "asNamespace") => {
                self.error(
                    range,
                    "`.(asNamespace(\"pkg\"))` is only allowed as the `envir` of `GetFunction()`.",
                );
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
        self.value_formal_in_hole(name, range)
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
                "A package's operation is written with `::`, not `:::`.",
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
                "A package's operation is written `pkg::Operation`, each name an identifier or a string that decodes.",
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

    /// Record a statement of a kind held once. `false`, with a diagnostic,
    /// when an earlier statement already holds it.
    fn hold(&mut self, kind: HeldOnce, range: TextRange) -> bool {
        if self.held.contains(&kind) {
            self.error(range, kind.message());
            return false;
        }
        self.held.push(kind);
        true
    }

    fn name_error(&mut self, name: &str, range: TextRange, expected: &str) {
        let known = OPERATIONS.contains(&name) || TAGS.contains(&name) || is_type_name(name);
        let message = match known {
            true => format!("`{name}` can't be used here. {expected}"),
            false => format!(
                "Unknown name `{name}`. A name outside Oak's core vocabulary is written with its package, as in `pkg::{name}`."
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
            HeldOnce::Attach => "A declaration holds at most one `Attach()`.",
            HeldOnce::Source => "A declaration holds at most one `Source()`.",
            HeldOnce::IndirectEval => "A declaration holds at most one `Eval()` of a value.",
            HeldOnce::Assignment => {
                "A declaration holds at most one `Assign()` or `BindingOperator`."
            },
            HeldOnce::ArgumentHandler => {
                "A declaration holds at most one `Bquote()` or `Substitute()`."
            },
            HeldOnce::ReturnEarly => "A declaration holds at most one `ReturnEarly()`.",
        }
    }
}

/// The kind an operation is held once as, whether it is a statement or a
/// result. A second result is already rejected: `Returns()` comes last.
fn held_once(statement: &Statement) -> Option<HeldOnce> {
    let operation = match statement {
        Statement::Operation { operation, .. } => operation,
        Statement::ReturnEarly(_) => return Some(HeldOnce::ReturnEarly),
        Statement::Returns(_) => return None,
    };
    match operation {
        Operation::Attach { .. } => Some(HeldOnce::Attach),
        Operation::Source { .. } => Some(HeldOnce::Source),
        Operation::Eval {
            expr: Hole::Force(_),
            ..
        } => Some(HeldOnce::IndirectEval),
        Operation::Assign { .. } | Operation::BindingOperator { .. } => Some(HeldOnce::Assignment),
        Operation::Bquote { .. } | Operation::Substitute { .. } => Some(HeldOnce::ArgumentHandler),
        _ => None,
    }
}

/// Whether a statement supplies the result. Only one does, the last.
fn is_result(statement: &Statement) -> bool {
    match statement {
        Statement::Returns(_) => true,
        Statement::Operation { returns, .. } => *returns,
        Statement::ReturnEarly(_) => false,
    }
}

/// When the scan applies a statement's operation, for those whose order
/// matters: evaluations of written arguments, then the binding, then the
/// attach, then the source.
fn rank(statement: &Statement) -> Option<u8> {
    let Statement::Operation { operation, .. } = statement else {
        return None;
    };
    match operation {
        Operation::Eval {
            expr: Hole::Substitute(_),
            ..
        } |
        Operation::Bquote { .. } |
        Operation::Substitute { .. } => Some(0),
        Operation::Assign { .. } | Operation::BindingOperator { .. } => Some(1),
        Operation::Attach { .. } => Some(2),
        Operation::Source { .. } => Some(3),
        _ => None,
    }
}

/// How a diagnostic names a statement.
fn statement_name(statement: &Statement) -> String {
    let operation = match statement {
        Statement::Operation { operation, .. } => operation,
        Statement::Returns(_) => return String::from("Returns()"),
        Statement::ReturnEarly(_) => return String::from("ReturnEarly()"),
    };
    match operation {
        Operation::Attach { .. } => String::from("Attach()"),
        Operation::Source { .. } => String::from("Source()"),
        Operation::Assign { .. } => String::from("Assign()"),
        Operation::BindingOperator { .. } => String::from("BindingOperator"),
        Operation::Eval {
            expr: Hole::Substitute(_),
            ..
        } => String::from("Eval(.(substitute()))"),
        Operation::Eval { .. } => String::from("Eval()"),
        Operation::Bquote { .. } => String::from("Bquote()"),
        Operation::Substitute { .. } => String::from("Substitute()"),
        Operation::Lookup { lookup, .. } => format!("{}()", lookup.kind().name()),
        Operation::Combine { .. } => String::from("Combine()"),
        Operation::ForwardCallerArguments => String::from("ForwardCallerArguments"),
        Operation::Hole(_) => String::from(".(substitute())"),
        Operation::Qualified(qualified) => format!("{}::{}()", qualified.package, qualified.name),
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

/// A side of `pkg::Operation`, as R reads it: an identifier without backticks, or
/// a string's decoded value (`"\x45val"` is `Eval`). `None` for `...`, `..1`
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

/// The name of a bare or called core name, without reporting anything.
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

fn is_type_name(name: &str) -> bool {
    matches!(name, "Never" | "Environment") ||
        AtomicKind::ALL.iter().any(|kind| kind.type_name() == name)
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
