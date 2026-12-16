//! What a function declares about itself: the operators of Oak's closed
//! vocabulary, applied to its formals.
//!
//! A declaration is written as the first statement of a function body:
//!
//! ```r
//! source <- function(file, local = FALSE, echo = verbose, ...) {
//!   declare(oak(Source(.(file), envir = if (.(local)) .(parent.frame()) else .(globalenv()))))
//! }
//! ```
//!
//! Inside `oak()`, a named entry is about a formal (`expr = EvalQ(.(envir))`,
//! `n = Integer`, `expr = Quote + Character`), and an unnamed entry is about
//! the call (`Attach(...)`, `Returns(Never)`). A `.()` hole marks R code that
//! reads the arguments; everything else is vocabulary. A word outside the core
//! vocabulary is written with its package (`rlang::EvalTidy`).
//!
//! [`parse_declaration()`] reads a declaration from a function literal, and
//! [`Declaration`]'s `Display` writes it back as a function literal. The IR
//! holds no syntax and no database ids, so it compares equal across edits that
//! keep the declaration and can be written to a stub and read back.

mod parse;
mod print;
#[cfg(test)]
mod tests;

pub use parse::parse_declaration;
pub use parse::DeclarationDiagnostic;
pub use parse::ParsedDeclaration;

use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;
pub use crate::signature::EnvOperation;
use crate::signature::Formal;
use crate::signature::Signature;

/// A function's declaration: its signature and the entries of its
/// `declare(oak(...))`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Declaration {
    /// The complete signature of the function literal, or a prefix of the
    /// function's formals ([`Self::with_signature_prefix()`]). Its defaults
    /// are read in the callee's frame, so `envir = parent.frame()` is the
    /// call site.
    signature: Signature,
    /// Named entries, one per formal at most, in source order.
    arguments: Vec<ArgumentEntry>,
    /// Unnamed entries in source order.
    effects: Vec<EffectEntry>,
}

/// A formal of the declaration's signature, by position. Only the parser
/// creates one, from a name the signature lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FormalRef(usize);

/// A named entry, `formal = Rule + Type`. At least one of the two
/// parts is present.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArgumentEntry {
    formal: FormalRef,
    rule: Option<ArgumentRule>,
    ty: Option<TypeExpr>,
}

/// A lookup adds uses to an ordinary argument, never to a captured one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ArgumentRule {
    Evaluation(Evaluation),
    Lookup(Lookup),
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

impl Lookup {
    fn from_word(name: &str) -> Option<Self> {
        [Self::Get, Self::GetFunction, Self::MatchFun]
            .into_iter()
            .find(|lookup| lookup.word() == name)
    }

    fn word(self) -> &'static str {
        match self {
            Self::Get => "Get",
            Self::GetFunction => "GetFunction",
            Self::MatchFun => "MatchFun",
        }
    }
}

/// How the callee evaluates an argument.
///
/// An operand the declaration omits is `None` rather than its default, so
/// the printer writes back what the declaration wrote. Each variant's
/// documentation gives the meaning of an omitted operand. An omitted
/// environment operand is read through [`Operand::environment_or_caller()`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Evaluation {
    /// `Quote`: captured unevaluated.
    Quote,
    /// `EvalQ(envir, enclos =, eager = TRUE)`: captured, then evaluated in
    /// `envir`, at the call or, with `eager = FALSE`, at an unknown later
    /// time. `enclos` has the meaning it has in `eval()`: where lookups
    /// continue when `envir` is a list, data frame or pairlist rather than an
    /// environment. An omitted `envir` or `enclos` is the caller's frame, as
    /// in `evalq(expr)`.
    EvalQ {
        envir: Option<Operand>,
        enclos: Option<Operand>,
        timing: EvalTiming,
    },
    /// `Bquote(where =, splice =)`: captured, except for its `.()` holes, as
    /// `bquote()` does. The holes are evaluated in `where`, the caller's frame
    /// when omitted, and `..()` holes splice when `splice` is true, false
    /// when omitted.
    Bquote {
        where_env: Option<Operand>,
        splice: Option<Operand>,
    },
    /// `Substitute(env =)`: captured, with the symbols `env` binds replaced,
    /// as `substitute()` does. An omitted `env` is the caller's frame.
    Substitute { env: Option<Operand> },
    /// A package's word, which Oak stores without interpreting.
    Qualified(QualifiedWord),
}

/// An unnamed entry: what the call does or returns.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EffectEntry {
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
    /// `name` holds to `value` in `envir`. `value_envir` is where the value
    /// is evaluated, when that isn't the caller; `inherits` makes the call
    /// bind in the nearest enclosing frame that binds the name.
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
    /// `Eval(expr, envir =, enclos =)`: evaluates the value of `expr` in
    /// `envir`, with `envir` and `enclos` read as in
    /// [`Evaluation::EvalQ`]. An omitted `envir` or `enclos` is the caller's
    /// frame.
    Eval {
        expr: Operand,
        envir: Option<Operand>,
        enclos: Option<Operand>,
    },
    /// `PackageName(package)`: `package` names a package, for completions.
    PackageName { package: Operand },
    /// `Combine(..., recursive =, use.names =)`: the value is `c()`'s
    /// combination of the elements of the function's `...`, with `c()`'s
    /// options. The dots are written bare, because a hole holds the value of
    /// one formal and the dots are not one value. `dots` is the function's
    /// `...` formal, `None` when the word omits it, which combines no
    /// elements. An omitted `recursive` is false and an omitted `use.names`
    /// is true.
    Combine {
        dots: Option<FormalRef>,
        recursive: Option<Operand>,
        use_names: Option<Operand>,
    },
    /// `Returns(type)`: the type of the value the call returns.
    Returns(Operand),
    /// A package's word, which Oak stores without interpreting.
    Qualified(QualifiedWord),
}

/// An operand of a word: a hole, a choice between operands, or a type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Operand {
    Hole(Hole),
    /// `if (.(condition)) then else otherwise`.
    If {
        condition: Condition,
        then: Box<Operand>,
        /// Only a return can omit `else`, leaving the result undeclared.
        otherwise: Option<Box<Operand>>,
    },
    /// A type word. Only in a type position, such as `Returns()`.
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

/// Only a return type can say which environment the call returns.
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

/// A word written with its package, `pkg::Word(...)`, with its arguments
/// read as operands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QualifiedWord {
    pub package: String,
    pub name: String,
    pub arguments: Vec<WordArgument>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WordArgument {
    pub name: Option<String>,
    pub value: Operand,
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

    pub fn arguments(&self) -> &[ArgumentEntry] {
        &self.arguments
    }

    /// The named entry for `formal`, if any.
    pub fn argument(&self, formal: FormalRef) -> Option<&ArgumentEntry> {
        self.arguments.iter().find(|entry| entry.formal == formal)
    }

    /// How the callee evaluates the formal named `name`, if its entry says.
    pub fn evaluation_of(&self, name: &str) -> Option<&Evaluation> {
        self.arguments
            .iter()
            .find(|entry| self.formal(entry.formal).name() == name)?
            .evaluation()
    }

    pub fn effects(&self) -> &[EffectEntry] {
        &self.effects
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

    /// The operand an environment operand of a core word stands for:
    /// `operand` when the declaration writes one, else `.(parent.frame())`,
    /// the caller's frame. Every environment operand of the core words has
    /// that default: `envir` and `enclos` of `EvalQ` and `Eval`, `where` of
    /// `Bquote` and `env` of `Substitute`.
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

impl ArgumentEntry {
    pub fn formal(&self) -> FormalRef {
        self.formal
    }

    pub fn evaluation(&self) -> Option<&Evaluation> {
        match &self.rule {
            Some(ArgumentRule::Evaluation(evaluation)) => Some(evaluation),
            _ => None,
        }
    }

    pub fn lookup(&self) -> Option<Lookup> {
        match self.rule {
            Some(ArgumentRule::Lookup(lookup)) => Some(lookup),
            _ => None,
        }
    }

    pub fn ty(&self) -> Option<&TypeExpr> {
        self.ty.as_ref()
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

    /// The word for this kind in a declaration.
    pub fn word(self) -> &'static str {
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
