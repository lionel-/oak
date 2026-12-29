//! What a function declares about itself: tags and types for its arguments,
//! and the operations of Oak's closed vocabulary it performs, in order.
//!
//! A declaration is written as the first statement of a function body:
//!
//! ```r
//! with <- function(data, expr, ...) {
//!   declare(oak({
//!     Returns(Eval(.(substitute(expr)), envir = .(data), enclos = .(parent.frame())))
//!   }))
//! }
//! ```
//!
//! Inside `oak()`, a named entry describes what a formal accepts: a tag
//! (`package = PackageName`), a type (`n = Integer`) or both
//! (`package = PackageName + Character`). `PackageName` identifies a package
//! argument. `BareName` tells completion to insert a function's name without
//! calling it.
//!
//! An optional final block lists the operations in the order the function
//! performs them. Even one statement needs braces. Only `Returns()` specifies
//! the call's result. `ReturnEarly()` instead gives the result of the
//! enclosing function or evaluated body and ends it immediately.
//!
//! A `.()` hole supplies an R operand. `.(x)` is the value of the formal
//! `x` and `.(substitute(x))` the expression the caller wrote for it. An
//! operation outside the core vocabulary is written with its package
//! (`rlang::EvalTidy()`).
//!
//! [`parse_declaration()`] reads a declaration from a function literal, and
//! [`Declaration`]'s `Display` writes it back as a function literal. The
//! syntax is private to this module. Readers ask the declaration questions
//! answered from facts derived once by the parser (see `facts.rs`). The
//! declaration holds no syntax tree and no database ids, so it compares equal
//! across edits that keep it and can be written to a stub and read back.

mod facts;
mod parse;
mod print;
#[cfg(test)]
mod tests;

pub(crate) use facts::ArgumentVisit;
pub use parse::parse_declaration;
pub use parse::DeclarationDiagnostic;
pub use parse::ParsedDeclaration;

use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;
pub use crate::signature::EnvOperation;
use crate::signature::Formal;
use crate::signature::Signature;

/// A function's declaration: its signature, its named entries and the
/// statements of its block.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Declaration {
    /// The complete signature of the function literal, or a prefix of the
    /// function's formals ([`Self::with_signature_prefix()`]). Its defaults
    /// are read in the callee's frame, so `envir = parent.frame()` is the
    /// call site.
    signature: Signature,
    /// Named entries, one per formal at most, in source order.
    arguments: Vec<ArgumentEntry>,
    /// The statements of the block, in source order.
    statements: Vec<Statement>,
    /// How the scan visits each formal that isn't an ordinary argument,
    /// derived from the statements once, when the declaration is read.
    visits: Vec<(FormalRef, VisitSource)>,
}

/// A formal of the declaration's signature, by position. Only the parser
/// creates one, from a name the signature lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FormalRef(usize);

/// A named entry, `formal = Tag + Type`. At least one of the two parts is
/// present.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ArgumentEntry {
    formal: FormalRef,
    tag: Option<Tag>,
    ty: Option<TypeExpr>,
}

/// What a formal accepts, for completions. A tag never installs a handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tag {
    /// The formal names a package. A string does, and a bare name does when
    /// the `Attach()` operand for this formal reads its written expression.
    PackageName,
    /// Complete a function as a name rather than a call, as in `debug(mean)`
    /// or `help(mean)`. Unlike `MatchFun()`, this tag adds no function
    /// lookup for a bare symbol.
    BareName,
}

impl Tag {
    const ALL: [Self; 2] = [Self::PackageName, Self::BareName];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tag| tag.name() == name)
    }

    /// The tag's name in a declaration.
    fn name(self) -> &'static str {
        match self {
            Self::PackageName => "PackageName",
            Self::BareName => "BareName",
        }
    }
}

/// A statement of the block.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Statement {
    /// An operation. `returns` when it is written inside `Returns()`, so it
    /// supplies the call's value as well as doing what it does. A
    /// `GetFunction()` is always written under `if (.(is.character(x)))` for
    /// its own formal `x`.
    Operation { operation: Operation, returns: bool },
    /// `Returns(operand)`: a type, a hole or a choice between them.
    Returns(Operand),
    /// `ReturnEarly(.(x))` makes the enclosing function or evaluated body
    /// return the value of `x`. The call itself produces no value, so this
    /// statement must come last and the block can't contain `Returns()`.
    /// If `ReturnEarly()` forces the declaration's only formal and that
    /// formal isn't `...`, Oak matches by position and ignores argument
    /// tags (see [`Declaration::matches_by_position()`]).
    ReturnEarly(Operand),
}

/// One operation of the vocabulary with its operands. Each operation has
/// this one representation whether it is a statement or a result.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Operation {
    /// `Attach(package)`: attaches the package `package` names.
    Attach { package: Operand },
    /// `Source(path, envir, target = "file", recursive = FALSE)`: runs the
    /// files `path` names in `envir`. `target` is `"file"`, `"dir"` or
    /// `"file_or_dir"`; `recursive` applies to directories. A default path is
    /// the default of the formal `path` reads.
    Source {
        path: Operand,
        envir: Operand,
        target: SourceTarget,
    },
    /// `Assign(name, value, envir, value_envir, inherits)`: binds the name
    /// `name` holds to `value` in `envir`. `value_envir` is where a captured
    /// value is evaluated when the binding is forced, as in
    /// `delayedAssign()`; `inherits` makes the call bind in the nearest
    /// enclosing frame that binds the name.
    Assign {
        name: Operand,
        value: Operand,
        envir: Operand,
        value_envir: Option<Operand>,
        inherits: Option<Operand>,
    },
    /// `BindingOperator(read = FALSE)` binds the name on the left to the
    /// value on the right. With `read = TRUE`, the operator reads the name
    /// and binds the computed result, as in `x %<>% f()`.
    BindingOperator { access: TargetAccess },
    /// `Eval(expr, envir =, enclos =, eager = TRUE)`. With
    /// `.(substitute(x))`, the expression the caller wrote for `x` runs in
    /// place, in `envir`, at the call or, with `eager = FALSE`, at an unknown
    /// later time. With `.(x)`, the value of `x` is code evaluated at the
    /// call. `enclos` has the meaning it has in `eval()`: where lookups
    /// continue when `envir` is a list, data frame or pairlist rather than an
    /// environment. An omitted `envir` or `enclos` is the caller's frame.
    ///
    /// As in `eval()`, `return()` ends the evaluation rather than the
    /// calling function. A `break` can still reach a loop around the call.
    /// Don't use `Eval()` for a function that only forces a promise. A
    /// `return()` in an ordinary argument targets the function or evaluated
    /// body that supplied it.
    Eval {
        expr: Hole,
        envir: Option<Operand>,
        enclos: Option<Operand>,
        timing: EvalTiming,
    },
    /// `Bquote(.(substitute(expr)), where =, splice =)`: the written
    /// expression, except for its `.()` holes, as `bquote()` reads it. The
    /// holes are evaluated in `where`, the caller's frame when omitted, and
    /// `..()` holes splice when `splice` is true, false when omitted.
    Bquote {
        expr: FormalRef,
        where_env: Option<Operand>,
        splice: Option<Operand>,
    },
    /// `Substitute(.(substitute(expr)), env =)`: the written expression with
    /// the symbols `env` binds replaced, as `substitute()` does. An omitted
    /// `env` is the caller's frame.
    Substitute {
        expr: FormalRef,
        env: Option<Operand>,
    },
    /// `Get(.(x))`, `GetFunction(.(x), envir =)` or `MatchFun(.(x))`: the
    /// callee looks up the name `x` holds.
    Lookup {
        lookup: LookupOperation,
        formal: FormalRef,
    },
    /// `Combine(..., recursive =, use.names =)`: `c()`'s combination of the
    /// elements of the function's `...`, with `c()`'s options. Only a result.
    /// The dots are written bare, because a hole holds the value of one
    /// formal and the dots are not one value. `dots` is the function's `...`
    /// formal, `None` when the operation omits it, which combines no
    /// elements. An omitted `recursive` is false and an omitted `use.names`
    /// is true.
    Combine {
        dots: Option<FormalRef>,
        recursive: Option<Operand>,
        use_names: Option<Operand>,
    },
    /// The declared function may forward its caller's arguments to another
    /// function, which matches them again. For example, if `h()` calls
    /// `UseMethod("h")`, the method receives `width = 10` from `h(width = 10)`,
    /// whatever `h()` calls its own parameter.
    ///
    /// The declared function's own arguments are separate. For example,
    /// arguments in `NextMethod()`'s `...` can override forwarded arguments.
    /// The scan ignores this operation.
    ForwardCallerArguments,
    /// A hole written as a statement: `.(x)` consumes the value of `x`, and
    /// `.(substitute(x))` retains the written expression.
    Hole(Hole),
    /// A package's operation, which Oak stores without interpreting.
    Qualified(QualifiedOperation),
}

/// Where a formal's visit comes from: the statement whose operation
/// evaluates the written expression, or a retained expression that nothing
/// evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum VisitSource {
    Capture,
    Statement(usize),
}

/// How the callee uses a name written in an argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lookup {
    /// A string names a value.
    Get,
    /// A string names a function.
    GetFunction,
    /// A string or a bare symbol names a function.
    MatchFun,
}

/// A lookup operation with its operands. Only `GetFunction()` takes the
/// environment it looks up from, so no other lookup can hold one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum LookupOperation {
    Get,
    /// An omitted `envir` is the caller's frame.
    GetFunction {
        envir: Option<LookupEnvir>,
    },
    MatchFun,
}

/// The environment `GetFunction()` looks up from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum LookupEnvir {
    /// A formal's value or an environment operation, read as other
    /// operations read their environments.
    Operand(Operand),
    /// `.(asNamespace("pkg"))`: the namespace of the package `pkg`. No other
    /// operand names a namespace.
    Namespace(String),
}

impl LookupOperation {
    pub(crate) fn kind(&self) -> Lookup {
        match self {
            Self::Get => Lookup::Get,
            Self::GetFunction { .. } => Lookup::GetFunction,
            Self::MatchFun => Lookup::MatchFun,
        }
    }
}

impl Lookup {
    const ALL: [Self; 3] = [Self::Get, Self::GetFunction, Self::MatchFun];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|lookup| lookup.name() == name)
    }

    /// The operation's name in a declaration.
    pub fn name(self) -> &'static str {
        match self {
            Self::Get => "Get",
            Self::GetFunction => "GetFunction",
            Self::MatchFun => "MatchFun",
        }
    }
}

/// An operand of an operation: a hole, a choice between operands, or a type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Operand {
    Hole(Hole),
    /// `if (.(condition)) then else otherwise`.
    If {
        condition: Condition,
        then: Box<Operand>,
        /// Only a result can omit `else`, leaving it undeclared.
        otherwise: Option<Box<Operand>>,
    },
    /// A type. Only in a type position, such as `Returns()`.
    Type(TypeExpr),
}

/// The hole in the condition of an `if` operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Condition {
    /// `.(x)`: the value of the formal `x`.
    Force(FormalRef),
    /// `.(missing(x))`: whether the call omits `x`. Unlike `.(x)`, it reads
    /// no default, so it states what an omitted formal means when its
    /// default is uninterpretable, absent, or evaluated in another frame
    /// than the callee's.
    Missing(FormalRef),
    Predicate(TypePredicate, FormalRef),
}

/// Type tests understood inside a declaration's condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypePredicate {
    IsEnvironment,
}

impl TypePredicate {
    const ALL: &[Self] = &[Self::IsEnvironment];

    fn name(self) -> &'static str {
        match self {
            Self::IsEnvironment => "is.environment",
        }
    }
}

/// The R code inside `.()`, from the bounded set Oak interprets. Read in the
/// callee's frame.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Hole {
    /// `.(x)`: the value of the formal `x`.
    Force(FormalRef),
    /// `.(substitute(x))`: the expression supplied for `x`, unevaluated.
    Substitute(FormalRef),
    /// `.(parent.frame())` and the other environment operations.
    Environment(EnvOperand),
}

/// Unlike formal defaults, declarations can refer to a matched formal or
/// to the frame that called the function containing the call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EnvOperand {
    Operation(EnvOperation),
    CallerOf,
    NewWithParent(FormalRef),
}

/// Only a result type can say which environment the call returns.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeExpr {
    Never,
    Environment(Option<Box<Operand>>),
    Atomic(AtomicKind),
}

/// The storage kind of an atomic vector, R's `typeof()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicKind {
    Raw,
    Logical,
    Integer,
    Double,
    Complex,
    Character,
}

/// An operation written with its package, `pkg::Operation(...)`, with its
/// arguments read as operands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct QualifiedOperation {
    package: String,
    name: String,
    arguments: Vec<QualifiedArgument>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct QualifiedArgument {
    name: Option<String>,
    value: Operand,
}

impl Declaration {
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// This declaration for a function whose formals begin with the
    /// declared ones. An argument the declared formals can't place may then
    /// match one the declaration doesn't know, so the call is uncertain
    /// rather than one R rejects.
    pub(crate) fn with_signature_prefix(mut self) -> Self {
        self.signature = self.signature.into_prefix();
        self
    }

    pub fn formal(&self, formal: FormalRef) -> &Formal {
        match self.signature.formals().get(formal.0) {
            Some(found) => found,
            None => panic!("`FormalRef` {} out of range for its declaration", formal.0),
        }
    }

    /// The type a named entry declares for the formal at `index`.
    pub fn formal_type(&self, index: usize) -> Option<&TypeExpr> {
        self.arguments
            .iter()
            .find(|entry| entry.formal.0 == index)?
            .ty
            .as_ref()
    }
}

/// `.(parent.frame())`, read in the callee's frame: the caller's frame.
static CALLER_FRAME: Operand = Operand::Hole(Hole::Environment(EnvOperand::Operation(
    EnvOperation::ParentFrame,
)));

impl Operand {
    pub(crate) fn reads_formal(&self, declaration: &Declaration, name: &str) -> bool {
        match self {
            Self::Hole(Hole::Force(formal)) => declaration.formal(*formal).name() == name,
            Self::If {
                then, otherwise, ..
            } => {
                then.reads_formal(declaration, name) ||
                    otherwise
                        .as_deref()
                        .is_some_and(|operand| operand.reads_formal(declaration, name))
            },
            _ => false,
        }
    }

    /// The operand an environment operand of a core operation stands for:
    /// `operand` when the declaration writes one, else `.(parent.frame())`,
    /// the caller's frame. Every environment operand of the core operations
    /// has that default: `envir` and `enclos` of `Eval`, `where` of `Bquote`
    /// and `env` of `Substitute`.
    pub fn environment_or_caller(operand: Option<&Operand>) -> &Operand {
        operand.unwrap_or(&CALLER_FRAME)
    }
}

impl FormalRef {
    /// The formal's position in the declaration's signature.
    pub fn index(self) -> usize {
        self.0
    }
}

impl AtomicKind {
    pub const ALL: [AtomicKind; 6] = [
        AtomicKind::Raw,
        AtomicKind::Logical,
        AtomicKind::Integer,
        AtomicKind::Double,
        AtomicKind::Complex,
        AtomicKind::Character,
    ];

    /// The name of this kind's type in a declaration.
    pub fn type_name(self) -> &'static str {
        match self {
            AtomicKind::Raw => "Raw",
            AtomicKind::Logical => "Logical",
            AtomicKind::Integer => "Integer",
            AtomicKind::Double => "Double",
            AtomicKind::Complex => "Complex",
            AtomicKind::Character => "Character",
        }
    }
}
