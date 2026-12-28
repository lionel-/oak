//! What Oak knows about a function's formals, and R's matching of a call's
//! arguments to them.

use std::borrow::Cow;

use aether_syntax::AnyRArgumentName;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRParameterName;
use aether_syntax::RArgument;
use aether_syntax::RCall;
use aether_syntax::RCallArguments;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RParameter;
use aether_syntax::RParameters;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::identifier::is_valid_symbol;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RArgumentExt;
use oak_core::syntax_ext::RIdentifierExt;

use crate::value::Value;
use crate::value_eval::literal_value;
use crate::value_eval::within_budget;

/// A function's formals in signature order, `...` included.
///
/// A complete signature lists every formal. An incomplete one lists a prefix:
/// either the formals a consumer reads or those known before a syntax error
/// in a function literal. An unplaced argument may match an unlisted formal,
/// so [`match_arguments()`] decides partial names, unused arguments and
/// missing formals only for complete signatures.
///
/// Holds no syntax: a signature compares equal across edits that keep the
/// formals, and defaults are formatted from the function literal by whoever
/// displays them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Signature {
    formals: Cow<'static, [Formal]>,
    complete: bool,
}

/// One formal of a [`Signature`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Formal {
    /// Without backticks. `...` for dots.
    name: Cow<'static, str>,
    /// `None` when the formal has no default, so a call that omits it leaves
    /// it missing. A name-only prefix records no defaults.
    default: Option<FormalDefault>,
}

/// A formal name as written in a header. Oak retains escapes when it
/// strips backticks, so quoting the name must not escape them again.
pub fn formal_symbol(name: &str) -> String {
    if is_valid_symbol(name) {
        name.to_string()
    } else {
        format!("`{name}`")
    }
}

/// A formal's default, when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FormalDefault {
    /// A default whose value Oak doesn't interpret, such as
    /// `getOption("verbose")`.
    Uninterpreted,
    /// A literal default, such as the `FALSE` of `local = FALSE`.
    Value(Value),
    /// An environment operation, such as the `parent.frame()` of
    /// `envir = parent.frame()`. Read in the callee's frame.
    Environment(EnvOperation),
}

/// An environment operation as written, before the frame it is read in
/// gives it a meaning: `parent.frame()` in a formal's default is the call
/// site, while written at the call it is the caller's caller.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EnvOperation {
    /// `parent.frame()`, or `parent.frame(1)`.
    ParentFrame,
    /// `globalenv()`.
    GlobalEnv,
    /// `environment()`: the frame the operation is read in.
    Environment,
    /// `new.env(parent = parent)`. `new.env()` has the parent
    /// `environment()`.
    NewEnv { parent: Box<EnvOperation> },
}

impl Signature {
    /// A signature listing every formal of the function.
    pub fn complete(formals: Vec<Formal>) -> Self {
        Self {
            formals: Cow::Owned(formals),
            complete: true,
        }
    }

    /// A complete signature from formal names alone, for a callee known only
    /// by its displayed parameters. No formal records a default, so
    /// [`MatchedArguments::missing()`] reports every formal without an
    /// argument.
    pub fn from_names(names: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        Self::complete(
            names
                .into_iter()
                .map(|name| Formal::new(name.as_ref().to_string(), None))
                .collect(),
        )
    }

    /// A signature listing a prefix of the function's formals, by name.
    pub const fn prefix(formals: &'static [Formal]) -> Self {
        Self {
            formals: Cow::Borrowed(formals),
            complete: false,
        }
    }

    /// These formals as a prefix of the function's.
    pub(crate) fn into_prefix(self) -> Self {
        Self {
            complete: false,
            ..self
        }
    }

    /// The signature of a function literal. Stop at a malformed parameter:
    /// skipping it would shift every later positional match. Keep the name
    /// of `function(x = )`, but don't claim to know the complete list.
    pub fn from_function(function: &RFunctionDefinition) -> Self {
        let Ok(parameters) = function.parameters() else {
            return Self::prefix(&[]);
        };
        let (formals, complete) = map_formals(&parameters, |formal, _| formal);
        Self {
            formals: Cow::Owned(formals),
            complete,
        }
    }

    pub fn formals(&self) -> &[Formal] {
        &self.formals
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// The position of `...`, if listed.
    pub fn dots(&self) -> Option<usize> {
        self.formals.iter().position(Formal::is_dots)
    }

    /// The position of the formal named `name`.
    pub fn position(&self, name: &str) -> Option<usize> {
        self.formals.iter().position(|formal| formal.name() == name)
    }

    /// This signature with the formal at `index` called `name`. `None` when
    /// there is no such formal.
    pub fn with_formal_name(&self, index: usize, name: &str) -> Option<Self> {
        let mut renamed = self.clone();
        renamed.formals.to_mut().get_mut(index)?.name = Cow::Owned(name.to_string());
        Some(renamed)
    }

    fn names(&self) -> Vec<&str> {
        self.formals.iter().map(Formal::name).collect()
    }
}

/// Map the known prefix of a parameter list for matching or display. The
/// second result says whether the list is complete. A missing default or
/// separator ends the prefix after the last readable name.
pub fn map_formals<T>(
    parameters: &RParameters,
    mut map: impl FnMut(Formal, &RParameter) -> T,
) -> (Vec<T>, bool) {
    let mut formals = Vec::new();
    for element in parameters.items().elements() {
        let Ok(parameter) = element.node() else {
            return (formals, false);
        };
        let Some(formal) = Formal::from_parameter(parameter) else {
            return (formals, false);
        };
        let missing_default = parameter.default().is_some() && formal.default().is_none();
        formals.push(map(formal, parameter));
        if missing_default || element.trailing_separator().is_err() {
            return (formals, false);
        }
    }
    let complete = parameters.l_paren_token().is_ok() && parameters.r_paren_token().is_ok();
    (formals, complete)
}

impl Formal {
    pub fn new(name: String, default: Option<FormalDefault>) -> Self {
        Self {
            name: Cow::Owned(name),
            default,
        }
    }

    /// A formal listed by name alone, without a recorded default.
    pub const fn name_only(name: &'static str) -> Self {
        Self {
            name: Cow::Borrowed(name),
            default: None,
        }
    }

    /// The formal a function literal's parameter declares, or `None` when
    /// its name doesn't parse.
    pub fn from_parameter(parameter: &RParameter) -> Option<Self> {
        let name = match parameter.name().ok()? {
            AnyRParameterName::RIdentifier(identifier) => identifier.name_text(),
            AnyRParameterName::RDots(dots) => dots.syntax().text_trimmed().to_string(),
            AnyRParameterName::RDotDotI(dot_dot_i) => dot_dot_i.syntax().text_trimmed().to_string(),
            AnyRParameterName::RBogusParameterName(_) => return None,
        };
        let default = parameter
            .default()
            .and_then(|default| default.value().ok())
            .map(|value| {
                if let Some(literal) = literal_value(&value).filter(within_budget) {
                    return FormalDefault::Value(literal);
                }
                match env_operation(&value) {
                    Some(operation) => FormalDefault::Environment(operation),
                    None => FormalDefault::Uninterpreted,
                }
            });
        Some(Self::new(name, default))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn default(&self) -> Option<&FormalDefault> {
        self.default.as_ref()
    }

    pub fn into_parts(self) -> (String, Option<FormalDefault>) {
        (self.name.into_owned(), self.default)
    }

    pub fn is_dots(&self) -> bool {
        self.name == "..."
    }
}

/// Recognize an environment operation written in a declaration or a
/// function's defaults, where each function is base's by spelling:
/// `parent.frame()` (or `parent.frame(1)`), `globalenv()`, `environment()`,
/// and `new.env()` with an optional `parent` that is itself an environment
/// operation. Any other argument means a frame Oak doesn't interpret.
pub(crate) fn env_operation(expr: &AnyRExpression) -> Option<EnvOperation> {
    let AnyRExpression::RCall(call) = expr else {
        return None;
    };
    let AnyRExpression::RIdentifier(function) = call.function().ok()? else {
        return None;
    };
    let function = function.name_text();
    let arguments = call
        .arguments()
        .ok()?
        .items()
        .iter()
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    match (function.as_str(), arguments.as_slice()) {
        ("parent.frame", []) => Some(EnvOperation::ParentFrame),
        ("parent.frame", [generation]) if is_generation(generation, 1) => {
            Some(EnvOperation::ParentFrame)
        },
        ("globalenv", []) => Some(EnvOperation::GlobalEnv),
        ("environment", []) => Some(EnvOperation::Environment),
        ("new.env", []) => Some(EnvOperation::NewEnv {
            parent: Box::new(EnvOperation::Environment),
        }),
        ("new.env", [parent]) if argument_name(parent).as_deref() == Some("parent") => {
            let parent = env_operation(&parent.value()?)?;
            Some(EnvOperation::NewEnv {
                parent: Box::new(parent),
            })
        },
        _ => None,
    }
}

/// The literal `n` of `parent.frame(n)`, named or positional.
pub(crate) fn is_generation(argument: &RArgument, depth: i32) -> bool {
    if argument.name_clause().is_some() && argument_name(argument).as_deref() != Some("n") {
        return false;
    }
    match argument.value().and_then(|value| literal_value(&value)) {
        Some(Value::Integer(elements)) => elements.as_slice() == [Some(depth)],
        Some(Value::Double(elements)) => {
            matches!(elements.as_slice(), [Some(element)] if element.get() == f64::from(depth))
        },
        _ => false,
    }
}

/// How a call supplies one argument, as [`match_supplied()`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuppliedArgument<'a> {
    /// `f(value)`, or an empty argument as in `f(1, )`.
    Positional,
    /// `f(name = value)`, or `f(name = )` when `empty`. The name is read by
    /// [`supplied_name()`] for a complete signature.
    Named { name: &'a str, empty: bool },
    /// A name clause whose name didn't parse. It matches no formal.
    UnreadableName,
    /// An argument the parser couldn't read. It matches nothing and is
    /// never reported as unused.
    Malformed,
    /// A forwarded `...`, which expands to arguments the matcher can't see,
    /// possibly none. The other arguments are matched as with its empty
    /// expansion: it takes no formal by name or position. It goes to the
    /// signature's `...` if there is one, and is never reported as unused.
    ForwardedDots,
}

/// How a call argument matched a [`Signature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentMatch {
    /// The formal at `index`.
    ///
    /// In a complete signature, an empty named argument (`x = ` in
    /// `f(x = , 1)`) keeps this match even when a positional argument then
    /// fills the formal, as R lets it. The formal's argument
    /// ([`ArgumentMap::formal_argument()`]) is then the positional one.
    /// The empty argument still takes the formal from partial matching and
    /// makes a second name for it a [`ArgumentMatch::Duplicate`].
    Formal { index: usize, kind: MatchKind },
    /// The argument goes to `...`.
    Dots,
    /// The formal at `index` already has an argument. R rejects the call,
    /// unless a forwarded `...` settles the match (see
    /// [`ArgumentMap::is_rejected()`]).
    Duplicate { index: usize },
    /// The name partially matches several formals. R rejects the call, unless
    /// a forwarded `...` settles the match. `candidates` counts the formals
    /// the name abbreviates, excluding those after `...` and those already
    /// matched by an exact name.
    AmbiguousPartial { candidates: usize },
    /// No formal takes the argument and the signature has no `...`. R
    /// rejects the call.
    Unused,
    /// The argument may match a formal an incomplete signature doesn't list,
    /// by name, partial name or position. Also a malformed argument.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Exact,
    Partial,
    Positional,
}

/// The result of [`match_supplied()`]: for each argument, how it matched, and
/// for each formal, the argument it receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentMap {
    arguments: Vec<ArgumentMatch>,
    formals: Vec<Option<usize>>,
    forwards_dots: bool,
    /// Two arguments name one formal exactly.
    duplicates_exact_name: bool,
}

impl ArgumentMap {
    /// One entry per supplied argument, in call order.
    pub fn arguments(&self) -> &[ArgumentMatch] {
        &self.arguments
    }

    /// The argument the formal at `index` receives. `None` for `...` and for
    /// a formal no argument matched.
    pub fn formal_argument(&self, index: usize) -> Option<usize> {
        self.formals.get(index).copied().flatten()
    }

    /// Returns a copy of the map with the argument at `index` marked as an
    /// exact match if it was a partial match. All other matches stay the same.
    ///
    /// The map records matches, not syntax. To check whether spelling out the
    /// name changes any other match, compare this map with the result of
    /// [`match_supplied()`] on the edited arguments.
    pub fn with_exact_match(&self, index: usize) -> Self {
        let mut map = self.clone();
        if let Some(ArgumentMatch::Formal { kind, .. }) = map.arguments.get_mut(index) {
            if *kind == MatchKind::Partial {
                *kind = MatchKind::Exact;
            }
        }
        map
    }

    /// Whether the match shows that R rejects the call before evaluating any
    /// argument, for every expansion of a forwarded `...`. This can be false
    /// for a call that R always rejects, such as `f(a = 1, ab = 2, ...)` when
    /// `abc` is the only formal of `f`.
    ///
    /// The match is computed for the empty expansion. An unused argument
    /// stays unused whatever the dots add: they supply no formal, and the
    /// formals they take by name only leave fewer for positions. Two exact
    /// names for one formal are rejected whatever the dots add, too. Partial
    /// names that are ambiguous or compete for one formal may not be: a name
    /// in the dots that exactly matches one of the formals they abbreviate
    /// removes that formal from partial matching, so `f(a = 1, ab = 2, ...)`
    /// is accepted when the dots hold `abc = 3` and `f` has formals `abc` and
    /// `...`.
    pub fn is_rejected(&self) -> bool {
        self.duplicates_exact_name ||
            self.arguments.iter().any(|matched| match matched {
                ArgumentMatch::Unused => true,
                ArgumentMatch::Duplicate { .. } | ArgumentMatch::AmbiguousPartial { .. } => {
                    !self.forwards_dots
                },
                _ => false,
            })
    }
}

/// Match supplied arguments to `signature`'s formals in R's order:
///
/// 1. Exact names, against every formal except `...`.
/// 2. Partial names, against the formals before `...` that no exact name
///    took. Complete signatures only: an incomplete signature may omit a
///    formal that the name abbreviates too.
/// 3. Positions, filling the remaining formals before `...` in order. In a
///    complete signature, a formal that only an empty named argument took
///    (`f(x = , 1)`) is filled too, as R does.
/// 4. The rest go to `...`. Without `...`, they are unused in a complete
///    signature, and unknown in an incomplete one, except that a positional
///    argument after a listed `...` goes to it either way.
pub fn match_supplied(signature: &Signature, supplied: &[SuppliedArgument<'_>]) -> ArgumentMap {
    let formals = signature.names();
    let complete = signature.is_complete();
    let dots = signature.dots();
    let before_dots = dots.unwrap_or(formals.len());

    let mut arguments = vec![ArgumentMatch::Unknown; supplied.len()];
    let mut by_formal: Vec<Option<usize>> = vec![None; formals.len()];
    // Formals whose only argument so far is an empty named one, which the
    // positional pass may still fill.
    let mut refillable = vec![false; formals.len()];
    let mut duplicates_exact_name = false;

    for (argument, supplied) in supplied.iter().enumerate() {
        let SuppliedArgument::Named { name, empty } = supplied else {
            continue;
        };
        let Some(index) = formals
            .iter()
            .position(|formal| *formal != "..." && formal == name)
        else {
            continue;
        };
        arguments[argument] = match by_formal[index] {
            Some(_) => {
                duplicates_exact_name = true;
                ArgumentMatch::Duplicate { index }
            },
            None => {
                by_formal[index] = Some(argument);
                refillable[index] = complete && *empty;
                ArgumentMatch::Formal {
                    index,
                    kind: MatchKind::Exact,
                }
            },
        };
    }

    if complete {
        let exact = by_formal.clone();
        for (argument, supplied) in supplied.iter().enumerate() {
            let SuppliedArgument::Named { name, empty } = supplied else {
                continue;
            };
            if name.is_empty() || arguments[argument] != ArgumentMatch::Unknown {
                continue;
            }
            let mut candidates = (0..before_dots)
                .filter(|index| exact[*index].is_none() && formals[*index].starts_with(*name));
            let Some(index) = candidates.next() else {
                continue;
            };
            let others = candidates.count();
            arguments[argument] = if others > 0 {
                ArgumentMatch::AmbiguousPartial {
                    candidates: others + 1,
                }
            } else if by_formal[index].is_some() {
                ArgumentMatch::Duplicate { index }
            } else {
                by_formal[index] = Some(argument);
                refillable[index] = *empty;
                ArgumentMatch::Formal {
                    index,
                    kind: MatchKind::Partial,
                }
            };
        }
    }

    let mut next = 0;
    for (argument, supplied) in supplied.iter().enumerate() {
        if *supplied != SuppliedArgument::Positional {
            continue;
        }
        while next < before_dots && by_formal[next].is_some() && !refillable[next] {
            next += 1;
        }
        if next == before_dots {
            break;
        }
        by_formal[next] = Some(argument);
        refillable[next] = false;
        arguments[argument] = ArgumentMatch::Formal {
            index: next,
            kind: MatchKind::Positional,
        };
        next += 1;
    }

    for (argument, supplied) in supplied.iter().enumerate() {
        if arguments[argument] != ArgumentMatch::Unknown || *supplied == SuppliedArgument::Malformed
        {
            continue;
        }
        arguments[argument] = match (dots, complete, supplied) {
            (Some(_), true, _) |
            (Some(_), false, SuppliedArgument::Positional | SuppliedArgument::ForwardedDots) => {
                ArgumentMatch::Dots
            },
            (None, _, SuppliedArgument::ForwardedDots) => ArgumentMatch::Unknown,
            (None, true, _) => ArgumentMatch::Unused,
            (_, false, _) => ArgumentMatch::Unknown,
        };
    }

    ArgumentMap {
        arguments,
        formals: by_formal,
        forwards_dots: supplied.contains(&SuppliedArgument::ForwardedDots),
        duplicates_exact_name,
    }
}

/// A call's arguments matched to a signature by [`match_arguments()`].
#[derive(Debug, Clone)]
pub struct MatchedArguments<'s> {
    signature: &'s Signature,
    matches: ArgumentMap,
    /// One entry per call argument, in call order.
    values: Vec<SuppliedValue>,
    /// The call has no argument list, which only a malformed tree lacks.
    malformed: bool,
    /// A call matched by position writes `...` or an empty argument in a
    /// slot (see [`match_arguments_by_position()`]). Evaluating either fails.
    evaluation_fails: bool,
}

#[derive(Debug, Clone)]
struct SuppliedValue {
    is_named: bool,
    value: Option<AnyRExpression>,
}

/// A matched call argument, including whether it was supplied with a name.
#[derive(Debug, Clone, Copy)]
pub struct MatchedArgument<'a> {
    /// The formal the argument matched, or `None` for an argument that goes
    /// to `...` or matched nothing.
    pub formal: Option<&'a str>,
    /// Whether the argument has a name clause (`a = ` in `c(a = 1)`), whatever
    /// the name's spelling (`` `a` ``, `"a"`, `...`, `NULL`). Unlike `formal`,
    /// this distinguishes named from unnamed `...` elements.
    pub is_named: bool,
    /// The argument's value, or `None` for an empty argument (`f(x = )`).
    pub value: Option<&'a AnyRExpression>,
}

/// Match `call`'s arguments to `signature` (see [`match_supplied()`]). Types
/// play no part.
pub fn match_arguments<'s>(signature: &'s Signature, call: &RCall) -> MatchedArguments<'s> {
    match_call(signature, call, Slots::Closure)
}

/// Match by position, ignoring argument tags as R does for `return(result = x)`.
/// Even an empty tagged argument takes a slot. In `return(value = , x)`,
/// `x` is an extra argument rather than a value for the empty slot, so the
/// match rejects the call. Alone, the empty argument in `return(value = )`
/// is not an omitted operand: R evaluates the missing argument, which is
/// an error, so the match rejects that call too. Only `return()` supplies
/// no argument.
///
/// [`MatchedArgument::is_named`] still reports whether a tag was written.
/// Malformed argument items are handled as in [`match_arguments()`].
///
/// The primitive `return()` counts `...` as one argument without expanding
/// it. R rejects `return(..., x)` and `return(x, ...)` before evaluating
/// `x`, even when the dots are empty. In `return(...)`, R tries to evaluate
/// the symbol `...` itself, which fails even if the dots hold one value.
/// Oak rejects both forms so neither supplies a return value or an exit.
pub fn match_arguments_by_position<'s>(
    signature: &'s Signature,
    call: &RCall,
) -> MatchedArguments<'s> {
    match_call(signature, call, Slots::Written)
}

/// How the written arguments of a call become slots to match.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slots {
    /// R uses tags for name matching and expands `...` in closure calls.
    Closure,
    /// Match by position, ignoring tags. Each written argument takes one
    /// slot, including `...`.
    Written,
}

fn match_call<'s>(signature: &'s Signature, call: &RCall, slots: Slots) -> MatchedArguments<'s> {
    // An incomplete signature compares a string name by its text between the
    // quotes, escapes undecoded, so `source("\x66ile" = p)` doesn't supply
    // `file` there.
    let read_name = match signature.is_complete() {
        true => supplied_name,
        false => written_name,
    };
    let Some(CallArguments { items, names, .. }) = CallArguments::with_names(call, read_name)
    else {
        return MatchedArguments {
            signature,
            matches: ArgumentMap {
                arguments: Vec::new(),
                formals: vec![None; signature.formals().len()],
                forwards_dots: false,
                duplicates_exact_name: false,
            },
            values: Vec::new(),
            malformed: true,
            evaluation_fails: false,
        };
    };
    let supplied = match slots {
        Slots::Closure => supplied_arguments(&items, &names, is_dots),
        Slots::Written => items
            .iter()
            .map(|item| match item {
                Some(_) => SuppliedArgument::Positional,
                None => SuppliedArgument::Malformed,
            })
            .collect(),
    };

    let evaluation_fails = slots == Slots::Written &&
        items
            .iter()
            .flatten()
            .any(|item| is_dots(item) || item.value().is_none());
    let matches = match_supplied(signature, &supplied);
    let values = items
        .into_iter()
        .map(|item| SuppliedValue {
            is_named: item
                .as_ref()
                .is_some_and(|item| item.name_clause().is_some()),
            value: item.and_then(|item| item.value()),
        })
        .collect();

    MatchedArguments {
        signature,
        matches,
        values,
        malformed: false,
        evaluation_fails,
    }
}

/// The arguments written in a call, with the names that
/// [`SuppliedArgument::Named`] borrows. Use it to match one call to several
/// signatures.
pub struct CallArguments {
    list: RCallArguments,
    items: Vec<Option<RArgument>>,
    names: Vec<Option<Option<String>>>,
}

impl CallArguments {
    /// The arguments of `call` with names as a complete signature compares
    /// them ([`supplied_name()`]). `None` when the call has no argument list,
    /// which only a malformed tree lacks.
    pub fn new(call: &RCall) -> Option<Self> {
        Self::with_names(call, supplied_name)
    }

    fn with_names(call: &RCall, read_name: fn(&AnyRArgumentName) -> String) -> Option<Self> {
        let list = call.arguments().ok()?;
        let items: Vec<Option<RArgument>> = list.items().iter().map(|item| item.ok()).collect();
        let names = items
            .iter()
            .map(|item| {
                let clause = item.as_ref()?.name_clause()?;
                Some(clause.name().ok().map(|name| read_name(&name)))
            })
            .collect();
        Some(Self { list, items, names })
    }

    /// The arguments as a closure call supplies them, in call order.
    ///
    /// [`match_arguments()`] recognizes only a bare `...` as the argument
    /// value. This method also reports [`SuppliedArgument::ForwardedDots`]
    /// for backticked `...` and for `_` in `... |> f(x = _)` (see
    /// [`RArgumentExt::expands_dots()`]).
    pub fn supplied(&self) -> Vec<SuppliedArgument<'_>> {
        supplied_arguments(&self.items, &self.names, RArgumentExt::expands_dots)
    }

    /// The syntax of the argument at `index`, `None` when it didn't parse.
    pub fn syntax(&self, index: usize) -> Option<&RArgument> {
        self.items.get(index)?.as_ref()
    }

    /// Whether a delimiter is missing or a whole argument didn't parse, so
    /// the list may differ from the one the user means to write. An error
    /// inside a value, such as the missing operand in `f(a = 1 + )`, doesn't
    /// count.
    pub fn has_syntax_error(&self) -> bool {
        self.list.l_paren_token().is_err() ||
            self.list.r_paren_token().is_err() ||
            self.list.items().separators().any(|token| token.is_err()) ||
            self.items.iter().any(|item| match item {
                // The parser recovers from `f(2 = 1)` with a bogus value, which
                // can hold what was meant as a name.
                Some(item) => matches!(item.value(), Some(AnyRExpression::RBogusExpression(_))),
                None => true,
            })
    }
}

fn supplied_arguments<'a>(
    items: &[Option<RArgument>],
    names: &'a [Option<Option<String>>],
    is_forwarded_dots: fn(&RArgument) -> bool,
) -> Vec<SuppliedArgument<'a>> {
    items
        .iter()
        .zip(names)
        .map(|(item, name)| match (item, name) {
            (None, _) => SuppliedArgument::Malformed,
            // R expands `...` whatever name it is given, so `junk = ...` may
            // supply nothing.
            (Some(item), _) if is_forwarded_dots(item) => SuppliedArgument::ForwardedDots,
            (Some(_), None) => SuppliedArgument::Positional,
            (Some(item), Some(Some(name))) => SuppliedArgument::Named {
                name,
                empty: item.value().is_none(),
            },
            (Some(_), Some(None)) => SuppliedArgument::UnreadableName,
        })
        .collect()
}

/// Whether the value is a bare `...`. Use [`RArgumentExt::expands_dots()`]
/// to recognize backticked and piped `...` too.
fn is_dots(item: &RArgument) -> bool {
    matches!(item.value(), Some(AnyRExpression::RDots(_)))
}

impl<'s> MatchedArguments<'s> {
    pub fn signature(&self) -> &'s Signature {
        self.signature
    }

    /// Whether R rejects the call before evaluating any argument: two
    /// arguments match one formal, a partial name is ambiguous, or an
    /// argument is unused. Oak also rejects calls without an argument list.
    /// For [`match_arguments_by_position()`], a bare `...` or an empty
    /// argument in any slot counts as a rejection even when the error
    /// occurs during evaluation.
    pub fn is_rejected(&self) -> bool {
        self.malformed || self.evaluation_fails || self.matches.is_rejected()
    }

    /// Whether the call forwards `...`, whose arguments R places by names
    /// and positions the match doesn't see. The match is that of its empty
    /// expansion.
    pub fn forwards_dots(&self) -> bool {
        self.matches.forwards_dots
    }

    /// The expression bound to `formal`. `None` when the call omits it,
    /// supplies it empty, or the signature doesn't list it.
    pub fn get(&self, formal: &str) -> Option<&AnyRExpression> {
        self.get_with_kind(formal).map(|(value, _)| value)
    }

    /// The expression bound to `formal` and how it matched.
    pub(crate) fn get_with_kind(&self, formal: &str) -> Option<(&AnyRExpression, MatchKind)> {
        let index = self.signature.position(formal)?;
        self.get_at_with_kind(index)
    }

    /// The expression bound to the formal at `index` in the signature. A
    /// caller walking the formals in order uses it instead of `get()`, which
    /// searches the signature for each name.
    pub(crate) fn get_at(&self, index: usize) -> Option<&AnyRExpression> {
        self.get_at_with_kind(index).map(|(value, _)| value)
    }

    fn get_at_with_kind(&self, index: usize) -> Option<(&AnyRExpression, MatchKind)> {
        let argument = self.matches.formal_argument(index)?;
        let ArgumentMatch::Formal { kind, .. } = self.matches.arguments[argument] else {
            return None;
        };
        Some((self.values[argument].value.as_ref()?, kind))
    }

    /// Each call argument in call order.
    pub fn arguments(&self) -> impl Iterator<Item = MatchedArgument<'_>> + '_ {
        self.matches
            .arguments
            .iter()
            .zip(&self.values)
            .map(|(matched, value)| MatchedArgument {
                formal: match matched {
                    ArgumentMatch::Formal { index, .. } => {
                        Some(self.signature.formals[*index].name())
                    },
                    _ => None,
                },
                is_named: value.is_named,
                value: value.value.as_ref(),
            })
    }

    /// How each call argument matched, in call order.
    pub fn matches(&self) -> &[ArgumentMatch] {
        self.matches.arguments()
    }

    /// Whether a named argument may match a formal other than the one this
    /// match found: with an incomplete signature, a name that matches no
    /// listed formal exactly may abbreviate one (`with(d, ex = body)`
    /// supplies `expr`), or name an unlisted one, as `NULL = ` may. Always
    /// `false` for a complete signature, which
    /// places every name or rejects the call.
    pub fn has_unplaced_name(&self) -> bool {
        self.matches
            .arguments
            .iter()
            .zip(&self.values)
            .any(|(matched, value)| value.is_named && *matched == ArgumentMatch::Unknown)
    }

    /// The formals of a complete signature that receive no argument, or an
    /// empty one (`f(x = )`), and have no default. Empty for an incomplete
    /// signature.
    pub fn missing(&self) -> impl Iterator<Item = &Formal> + '_ {
        self.signature
            .formals
            .iter()
            .enumerate()
            .filter(move |(index, formal)| {
                let has_value = self
                    .matches
                    .formal_argument(*index)
                    .is_some_and(|argument| self.values[argument].value.is_some());
                self.signature.complete &&
                    !formal.is_dots() &&
                    formal.default.is_none() &&
                    !has_value
            })
            .map(|(_, formal)| formal)
    }

    /// Whether the call supplies `formal`, read from its syntax as R's
    /// `missing()` reads it: an empty argument (`f(x = )`) supplies nothing,
    /// and `...` is supplied when some argument goes to it. Unlike
    /// [`Self::missing()`], this answers for every formal, whether or not it
    /// has a default.
    ///
    /// A wrapper that passes along its own missing argument (`g <- function(e)
    /// f(e)` called as `g()`) supplies the formal here, though R reads it as
    /// missing.
    pub fn supplies(&self, formal: &str) -> bool {
        let Some(index) = self.signature.position(formal) else {
            return false;
        };
        if self.signature.formals[index].is_dots() {
            return self.matches.arguments.contains(&ArgumentMatch::Dots);
        }
        self.get(formal).is_some()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// The name R gives the argument in `name = value`, which it matches against
/// formals: an identifier without backticks, a string's decoded value
/// (`"\x61" = 1` names `a`), and `NULL`, `...` or `..1` as written.
///
/// A string whose escapes don't decode, which R's parser rejects, gives its
/// text between the quotes.
pub fn supplied_name(name: &AnyRArgumentName) -> String {
    let AnyRArgumentName::RStringValue(string) = name else {
        return written_name(name);
    };
    let decoded = string
        .value()
        .ok()
        .and_then(|token| decode_string(token.text_trimmed()));
    decoded.unwrap_or_else(|| written_name(name))
}

/// Like [`supplied_name()`], but a string gives its text between the quotes,
/// escapes undecoded.
fn written_name(name: &AnyRArgumentName) -> String {
    let unquoted = match name {
        AnyRArgumentName::RIdentifier(identifier) => Some(identifier.name_text()),
        AnyRArgumentName::RStringValue(string) => {
            string.inner_string_text().ok().map(|text| text.to_string())
        },
        AnyRArgumentName::RDotDotI(_) |
        AnyRArgumentName::RDots(_) |
        AnyRArgumentName::RNullExpression(_) => None,
    };
    unquoted.unwrap_or_else(|| name.syntax().text_trimmed().to_string())
}

/// The name of a named argument, without backticks or quotes. `None` for a
/// name that is neither an identifier nor a string, such as `NULL` or `...`.
pub(crate) fn argument_name(arg: &RArgument) -> Option<String> {
    match arg.name_clause()?.name().ok()? {
        AnyRArgumentName::RIdentifier(ident) => Some(ident.name_text()),
        AnyRArgumentName::RStringValue(s) => Some(s.inner_string_text().ok()?.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use aether_syntax::RFunctionDefinition;
    use biome_rowan::AstNode;

    use super::match_arguments;
    use super::ArgumentMatch;
    use super::ArgumentMatch::AmbiguousPartial;
    use super::ArgumentMatch::Dots;
    use super::ArgumentMatch::Duplicate;
    use super::ArgumentMatch::Unknown;
    use super::ArgumentMatch::Unused;
    use super::CallArguments;
    use super::EnvOperation;
    use super::Formal;
    use super::FormalDefault;
    use super::MatchKind;
    use super::Signature;
    use super::SuppliedArgument;
    use crate::value::Value;

    /// An incomplete [`Signature`] in a `'static`, from formal names. Each formal
    /// is listed by name only ([`Formal::name_only()`]).
    ///
    /// The formals go in a `static` of their own because a `const` expression
    /// can't borrow a temporary whose type has a destructor, as `Formal` does.
    macro_rules! prefix_signature {
        ($($formal:literal),* $(,)?) => {{
            static FORMALS: [$crate::signature::Formal; <[&str]>::len(&[$($formal),*])] =
                [$($crate::signature::Formal::name_only($formal)),*];
            static SIGNATURE: $crate::signature::Signature =
                $crate::signature::Signature::prefix(&FORMALS);
            &SIGNATURE
        }};
    }

    fn call(source: &str) -> RCall {
        let parsed = parse(source, RParserOptions::default());
        assert!(!parsed.has_errors());
        let Some(call) = parsed.tree().syntax().descendants().find_map(RCall::cast) else {
            panic!("no call in `{source}`");
        };
        call
    }

    fn function(source: &str) -> RFunctionDefinition {
        let parsed = parse(source, RParserOptions::default());
        let Some(function) = parsed
            .tree()
            .syntax()
            .descendants()
            .find_map(RFunctionDefinition::cast)
        else {
            panic!("no function in `{source}`");
        };
        function
    }

    fn exact(index: usize) -> ArgumentMatch {
        ArgumentMatch::Formal {
            index,
            kind: MatchKind::Exact,
        }
    }

    fn partial(index: usize) -> ArgumentMatch {
        ArgumentMatch::Formal {
            index,
            kind: MatchKind::Partial,
        }
    }

    fn position(index: usize) -> ArgumentMatch {
        ArgumentMatch::Formal {
            index,
            kind: MatchKind::Positional,
        }
    }

    /// Each case is a function literal, giving the complete signature, a
    /// call, how each argument matches, whether R rejects the call, and the
    /// names of the missing formals. The expected results follow R's
    /// `matchArgs()`: exact names, then partial names against the unmatched
    /// formals before `...`, then positions, with the rest going to `...`.
    #[test]
    fn test_match_complete_signature() {
        type Case<'a> = (&'a str, &'a str, &'a [ArgumentMatch], bool, &'a [&'a str]);
        let cases: &[Case] = &[
            // Exact names, in any order.
            (
                "function(a, b) NULL",
                "f(b = 1, a = 2)",
                &[exact(1), exact(0)],
                false,
                &[],
            ),
            // Positions fill the formals in order.
            (
                "function(a, b) NULL",
                "f(1, 2)",
                &[position(0), position(1)],
                false,
                &[],
            ),
            // Positional after named: the positional argument skips `a`.
            (
                "function(a, b) NULL",
                "f(a = 1, 2)",
                &[exact(0), position(1)],
                false,
                &[],
            ),
            (
                "function(a, b, c) NULL",
                "f(1, b = 2, 3)",
                &[position(0), exact(1), position(2)],
                false,
                &[],
            ),
            // Partial names.
            (
                "function(value, x) NULL",
                "f(val = 1, 2)",
                &[partial(0), position(1)],
                false,
                &[],
            ),
            // An exact name wins over a partial one, which then matches the
            // remaining formal.
            (
                "function(ab, abc) NULL",
                "f(ab = 1, a = 2)",
                &[exact(0), partial(1)],
                false,
                &[],
            ),
            // Partial names are matched before positions, wherever they are
            // in the call.
            (
                "function(x, verbose) NULL",
                "f(1, verb = TRUE)",
                &[position(0), partial(1)],
                false,
                &[],
            ),
            // An exact match takes its formal out of partial matching, so
            // `na` is not ambiguous here.
            (
                "function(na.rm, n) NULL",
                "f(n = 1, na = 2)",
                &[exact(1), partial(0)],
                false,
                &[],
            ),
            // Ambiguous partial name.
            (
                "function(abc, abd) NULL",
                "f(ab = 1)",
                &[AmbiguousPartial { candidates: 2 }],
                true,
                &["abc", "abd"],
            ),
            // Two arguments for one formal, by exact or partial name.
            (
                "function(a, b) NULL",
                "f(a = 1, a = 2)",
                &[exact(0), Duplicate { index: 0 }],
                true,
                &["b"],
            ),
            (
                "function(abc) NULL",
                "f(ab = 1, a = 2)",
                &[partial(0), Duplicate { index: 0 }],
                true,
                &[],
            ),
            // Dots after the matched formals take the rest, named or not.
            (
                "function(x, ...) NULL",
                "f(1, 2, y = 3)",
                &[position(0), Dots, Dots],
                false,
                &[],
            ),
            // A name that abbreviates no formal goes to `...`.
            ("function(x, ...) NULL", "f(xx = 1)", &[Dots], false, &["x"]),
            // Dots before: positions stop at `...`, and formals after it match
            // only by exact name.
            (
                "function(..., na.rm = FALSE) NULL",
                "f(1, 2)",
                &[Dots, Dots],
                false,
                &[],
            ),
            (
                "function(..., na.rm = FALSE) NULL",
                "f(1, na.rm = TRUE)",
                &[Dots, exact(1)],
                false,
                &[],
            ),
            (
                "function(..., na.rm = FALSE) NULL",
                "f(1, na = TRUE)",
                &[Dots, Dots],
                false,
                &[],
            ),
            (
                "function(..., value) NULL",
                "f(val = 1)",
                &[Dots],
                false,
                &["value"],
            ),
            (
                "function(x, ..., y) NULL",
                "f(1, 2, 3)",
                &[position(0), Dots, Dots],
                false,
                &["y"],
            ),
            // Missing formals: formals without default and without argument.
            (
                "function(x, y, z = 1) NULL",
                "f(1)",
                &[position(0)],
                false,
                &["y"],
            ),
            ("function(x, y = NULL) NULL", "f()", &[], false, &["x"]),
            // An empty named argument matches its formal, but a positional
            // argument can still fill it.
            (
                "function(x, y) NULL",
                "f(x = , 2)",
                &[exact(0), position(0)],
                false,
                &["y"],
            ),
            (
                "function(x) NULL",
                "f(x = , 1)",
                &[exact(0), position(0)],
                false,
                &[],
            ),
            (
                "function(value, y) NULL",
                "f(val = , 1, 2)",
                &[partial(0), position(0), position(1)],
                false,
                &[],
            ),
            // Unfilled, it leaves the formal missing.
            (
                "function(x, y) NULL",
                "f(x = , y = 1)",
                &[exact(0), exact(1)],
                false,
                &["x"],
            ),
            ("function(x = 1) NULL", "f(x = )", &[exact(0)], false, &[]),
            // It still takes the formal from partial matching, and makes a
            // second name for it a duplicate.
            (
                "function(ab, abc) NULL",
                "f(ab = , a = 1)",
                &[exact(0), partial(1)],
                false,
                &["ab"],
            ),
            (
                "function(x) NULL",
                "f(x = , x = 1)",
                &[exact(0), Duplicate { index: 0 }],
                true,
                &["x"],
            ),
            // An empty positional argument takes its formal for good, leaving
            // it missing.
            (
                "function(x, y) NULL",
                "f(, 1)",
                &[position(0), position(1)],
                false,
                &["x"],
            ),
            // Extra arguments, by position or by name, without dots.
            (
                "function(x) NULL",
                "f(1, 2)",
                &[position(0), Unused],
                true,
                &[],
            ),
            (
                "function(x) NULL",
                "f(1, y = 2)",
                &[position(0), Unused],
                true,
                &[],
            ),
            // Names in every form R allows: backticks and quotes are removed,
            // string escapes decoded, and `NULL`, `...` and `..1` kept as
            // written.
            (
                "function(`NULL`) NULL",
                "f(NULL = 1)",
                &[exact(0)],
                false,
                &[],
            ),
            ("function(x) NULL", "f(NULL = 1)", &[Unused], true, &["x"]),
            ("function(x, ...) NULL", "f(NULL = 1)", &[Dots], false, &[
                "x",
            ]),
            (
                "function(alpha) NULL",
                r#"f("\x61lpha" = 1)"#,
                &[exact(0)],
                false,
                &[],
            ),
            (
                "function(alpha) NULL",
                r#"f('al' = 1)"#,
                &[partial(0)],
                false,
                &[],
            ),
            (
                "function(`my arg`) NULL",
                "f(`my arg` = 1)",
                &[exact(0)],
                false,
                &[],
            ),
            ("function(x, ...) NULL", "f(... = 1)", &[Dots], false, &[
                "x",
            ]),
            ("function(x, ...) NULL", "f(..1 = 1)", &[Dots], false, &[
                "x",
            ]),
            // `abf` follows `...`, so it never counts. The exact match for
            // `abd` in the second call rules it out too.
            (
                "function(abc, abd, abe, ..., abf) NULL",
                "f(ab = 1)",
                &[AmbiguousPartial { candidates: 3 }],
                true,
                &["abc", "abd", "abe", "abf"],
            ),
            (
                "function(abc, abd, abe, ..., abf) NULL",
                "f(ab = 1, abd = 2)",
                &[AmbiguousPartial { candidates: 2 }, exact(1)],
                true,
                &["abc", "abe", "abf"],
            ),
            // Forwarded dots, named or not, may hold an exact name that takes
            // a formal from partial matching, but can't undo a duplicate
            // exact name.
            (
                "function(abc, ...) NULL",
                "f(a = 1, ab = 2, ...)",
                &[partial(0), Duplicate { index: 0 }, Dots],
                false,
                &[],
            ),
            (
                "function(abc, ...) NULL",
                "f(a = 1, ab = 2, junk = ...)",
                &[partial(0), Duplicate { index: 0 }, Dots],
                false,
                &[],
            ),
            (
                "function(abc, ...) NULL",
                "f(abc = 1, abc = 2, ...)",
                &[exact(0), Duplicate { index: 0 }, Dots],
                true,
                &[],
            ),
        ];

        for (function_source, call_source, expected, rejected, missing) in cases {
            let signature = Signature::from_function(&function(function_source));
            let call = call(call_source);
            let matched = match_arguments(&signature, &call);
            let missing_names: Vec<&str> = matched.missing().map(Formal::name).collect();
            assert_eq!(
                (
                    *call_source,
                    matched.matches(),
                    matched.is_rejected(),
                    missing_names
                ),
                (*call_source, *expected, *rejected, missing.to_vec()),
                "{function_source}"
            );
        }
    }

    /// R expands `...` in every call here, as `CallArguments::supplied()`
    /// reports. `match_arguments()` has a known gap. It should return `Dots`
    /// for each one, but treats backticked and piped `...` as ordinary values.
    #[test]
    fn test_spellings_of_forwarded_dots() {
        let signature = Signature::from_function(&function("function(a, ...) NULL"));
        for (source, expected) in [
            ("f(...)", Dots),
            ("f(a = ...)", Dots),
            ("f(`...`)", position(0)),
            ("f(a = `...`)", exact(0)),
            ("... |> f(a = _)", exact(0)),
        ] {
            let call = call(source);
            let matched = match_arguments(&signature, &call);
            assert_eq!((source, matched.matches()), (source, [expected].as_slice()));

            let arguments = CallArguments::new(&call).unwrap();
            assert_eq!(
                (source, arguments.supplied()),
                (source, vec![SuppliedArgument::ForwardedDots])
            );
        }
    }

    /// An incomplete signature matches exact names and positions only, and
    /// leaves what it can't place unknown.
    #[test]
    fn test_match_incomplete_signature() {
        static FORMALS: [Formal; 3] = [
            Formal::name_only("first"),
            Formal::name_only("second"),
            Formal::name_only("..."),
        ];
        static SIGNATURE: Signature = Signature::prefix(&FORMALS);
        static NO_DOTS: &Signature = prefix_signature!("expr");

        let cases: &[(&Signature, &str, &[ArgumentMatch], bool)] = &[
            (
                &SIGNATURE,
                "f(second = 2, 1, 3)",
                &[exact(1), position(0), Dots],
                false,
            ),
            // A partial name may abbreviate an unlisted formal.
            (&SIGNATURE, "f(fir = 1)", &[Unknown], false),
            (&SIGNATURE, "f(other = 1)", &[Unknown], false),
            (
                &SIGNATURE,
                "f(first = 1, first = 2)",
                &[exact(0), Duplicate { index: 0 }],
                true,
            ),
            // Without a listed `...`, an extra positional argument may match
            // an unlisted formal.
            (NO_DOTS, "f(1, 2)", &[position(0), Unknown], false),
            // An empty named argument keeps its formal from positions.
            (
                &SIGNATURE,
                "f(first = , 1)",
                &[exact(0), position(1)],
                false,
            ),
            // String names are compared undecoded.
            (&SIGNATURE, r#"f("first" = 1)"#, &[exact(0)], false),
            (&SIGNATURE, r#"f("\x66irst" = 1)"#, &[Unknown], false),
            (&SIGNATURE, "f(NULL = 1)", &[Unknown], false),
        ];

        for (signature, source, expected, rejected) in cases {
            let call = call(source);
            let matched = match_arguments(signature, &call);
            assert_eq!(
                (*source, matched.matches(), matched.is_rejected()),
                (*source, *expected, *rejected)
            );
            assert_eq!(matched.missing().count(), 0);
        }
    }

    #[test]
    fn test_has_unplaced_name() {
        static SIGNATURE: &Signature = prefix_signature!("data", "expr");
        let unplaced = |source: &str| match_arguments(SIGNATURE, &call(source)).has_unplaced_name();
        assert!(!unplaced("with(d, expr = x)"));
        assert!(unplaced("with(d, ex = x)"));
        assert!(unplaced("with(d, `NULL` = x, NULL = y)"));
        // A duplicate is rejected rather than unplaced.
        assert!(!unplaced("with(expr = x, expr = y)"));

        let complete = Signature::from_function(&function("function(data, expr) NULL"));
        assert!(!match_arguments(&complete, &call("with(d, ex = x)")).has_unplaced_name());
    }

    #[test]
    fn test_matched_argument_views() {
        static SIGNATURE: &Signature = prefix_signature!("first", "second", "...", "tail");
        let call = call("f(second = 2, 1, unused = 3, tail = 4, ... = 5)");
        let matched = match_arguments(SIGNATURE, &call);
        assert_eq!(
            matched.get_with_kind("first").map(|(_, kind)| kind),
            Some(MatchKind::Positional)
        );
        assert_eq!(
            matched.get_with_kind("second").map(|(_, kind)| kind),
            Some(MatchKind::Exact)
        );
        assert_eq!(
            matched.get_with_kind("tail").map(|(_, kind)| kind),
            Some(MatchKind::Exact)
        );
        assert!(matched.get("...").is_none());
        assert!(matched.get("missing").is_none());
        assert_eq!(matched.len(), 5);
        assert_eq!(
            matched
                .arguments()
                .map(|argument| argument.formal)
                .collect::<Vec<_>>(),
            vec![Some("second"), Some("first"), None, Some("tail"), None]
        );

        let empty = self::call("f(first = , 2)");
        let matched = match_arguments(SIGNATURE, &empty);
        assert!(matched.get("first").is_none());
        assert_eq!(
            matched.get_with_kind("second").map(|(_, kind)| kind),
            Some(MatchKind::Positional)
        );
    }

    #[test]
    fn test_signature_from_function() {
        let signature = Signature::from_function(&function(
            "function(x, `my arg` = 1L, ..., local = FALSE, env = parent.frame(), s = \"a\", n = -1) NULL",
        ));
        assert!(signature.is_complete());
        assert_eq!(signature.dots(), Some(2));
        assert_eq!(signature.formals(), &[
            Formal::new(String::from("x"), None),
            Formal::new(
                String::from("my arg"),
                Some(FormalDefault::Value(Value::Integer(vec![Some(1)])))
            ),
            Formal::new(String::from("..."), None),
            Formal::new(
                String::from("local"),
                Some(FormalDefault::Value(Value::Logical(vec![Some(false)])))
            ),
            Formal::new(
                String::from("env"),
                Some(FormalDefault::Environment(EnvOperation::ParentFrame))
            ),
            Formal::new(
                String::from("s"),
                Some(FormalDefault::Value(Value::Character(vec![Some(
                    String::from("a")
                )])))
            ),
            Formal::new(
                String::from("n"),
                Some(FormalDefault::Value(Value::Double(vec![Some(
                    crate::value::Double::new(-1.0)
                )])))
            ),
        ]);
    }

    #[test]
    fn malformed_parameters_give_only_a_known_prefix() {
        let signatures = [
            ("function", vec![]),
            ("function(first", vec!["first"]),
            ("function(first, 1, later) NULL", vec!["first"]),
            ("function(first = ) NULL", vec!["first"]),
            ("function(first second) NULL", vec!["first"]),
        ];
        for (source, names) in signatures {
            let signature = Signature::from_function(&function(source));
            assert_eq!(signature, Signature::from_names(names).into_prefix());
        }
    }

    #[test]
    fn missing_parameter_does_not_make_later_arguments_unused() {
        let signature = Signature::from_function(&function("function(first, 1) NULL"));
        let matched = match_arguments(&signature, &call("f(fi = 1, extra = 2)"));
        assert_eq!(matched.matches(), &[
            ArgumentMatch::Unknown,
            ArgumentMatch::Unknown
        ]);
        assert!(!matched.is_rejected());
        assert_eq!(matched.missing().count(), 0);
        assert!(match_arguments(&signature, &call("f(first = 1, first = 2)")).is_rejected());
    }

    #[test]
    fn test_signature_compares_equal_across_moves() {
        let before = Signature::from_function(&function("function(x = 1) x"));
        let after = Signature::from_function(&function("\n\n  function(x =  1 # one\n) { x }"));
        assert_eq!(before, after);
    }
}
