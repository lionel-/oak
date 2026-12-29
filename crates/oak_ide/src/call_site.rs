//! The call whose parentheses contain the cursor, as written in the document.
//!
//! Call extraction is independent of completion rules. Signature help can
//! use the same [CallSite] and match its active argument to a callee's
//! formals with [CallSite::active_formal()].

use aether_syntax::AnyRExpression;
use aether_syntax::RArgument;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::delimiters_contain;
use oak_core::syntax_ext::is_name_token;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::touches;
use oak_index::signature::match_every_expansion;
use oak_index::signature::match_supplied;
use oak_index::signature::supplied_name;
use oak_index::signature::ArgumentMatch;
use oak_index::signature::CallArguments;
use oak_index::signature::Signature;
use oak_index::signature::SuppliedArgument;

use crate::help_topic::expression_topic;
use crate::CalleeTopic;

/// A call around the cursor, with owned text and ranges.
///
/// R calls mix named and unnamed arguments, as in `foo(a = 1, b, c = 2, d)`,
/// so the active argument's index alone doesn't identify the active formal.
/// `arguments` keeps every argument's name so that the caller can skip the
/// formals supplied by name, before and after the cursor.
#[derive(Clone, Debug, PartialEq)]
pub struct CallSite {
    /// Source text of the callee, `f` in `f(x)` or `pkg::f` in `pkg::f(x)`,
    /// which a session evaluates.
    pub callee: String,
    /// Range of the callee, which identifies it for
    /// `oak_ide::callee_description()`.
    pub callee_range: TextRange,
    /// The help topic the callee names, parsed as hover parses it: `f` for
    /// `f`, `` `f` `` or `"f"`, with written package `pkg` for `pkg::f`.
    /// `None` for expressions that name no topic, such as `obj$f`.
    pub topic: Option<CalleeTopic>,
    /// The arguments in the tree, in order. An empty argument, as after the
    /// comma in `f(1, )`, has neither name nor value. `f()` has none.
    pub arguments: Vec<CallArgument>,
    /// Index of the argument containing the cursor, counted by commas between
    /// the opening parenthesis and the cursor. Equals `arguments.len()` in
    /// `f(|)`, whose argument list is empty.
    pub active: usize,
    /// Which part of the active argument the cursor is in.
    pub position: ArgumentPosition,
}

impl CallSite {
    pub fn active_argument(&self) -> Option<&CallArgument> {
        self.arguments.get(self.active)
    }

    /// Source text of the first argument when it is supplied without a name,
    /// the object a session evaluates for S3 dispatch.
    pub fn dispatch_argument(&self) -> Option<&str> {
        let first = self.arguments.first()?;
        if first.name.is_some() {
            return None;
        }
        first.value.as_deref()
    }

    /// The formal of the argument at the cursor, with R's argument matching
    /// ([`match_supplied()`]) against the callee's `signature`. Arguments
    /// after the cursor take part too: a name supplied there reserves its
    /// formal. An argument that goes to `...` matches the `...` formal.
    ///
    /// While the user is typing, the argument may carry a name that R would
    /// reject: one that repeats a supplied formal, that no formal takes, or
    /// that abbreviates several. Such an argument is
    /// [`ActiveFormal::Recovered`]. `None` when the positional arguments use
    /// up the formals, and for an argument an incomplete signature can't
    /// place.
    pub fn active_formal(&self, signature: &Signature) -> Option<ActiveFormal> {
        let mut supplied: Vec<SuppliedArgument> = self
            .arguments
            .iter()
            .map(|argument| match &argument.name {
                Some(name) => SuppliedArgument::Named {
                    name,
                    empty: argument.value.is_none(),
                },
                None => SuppliedArgument::Positional,
            })
            .collect();
        let active = self.supply_active(&mut supplied);

        match match_supplied(signature, &supplied).arguments()[active] {
            ArgumentMatch::Formal { index, .. } => Some(ActiveFormal::Matched(index)),
            ArgumentMatch::Dots => signature.dots().map(ActiveFormal::Matched),
            ArgumentMatch::Duplicate { index } => Some(ActiveFormal::Recovered(index)),
            ArgumentMatch::AmbiguousPartial { .. } | ArgumentMatch::Unused
                if supplied[active] != SuppliedArgument::Positional =>
            {
                supplied[active] = SuppliedArgument::Positional;
                match match_supplied(signature, &supplied).arguments()[active] {
                    ArgumentMatch::Formal { index, .. } => Some(ActiveFormal::Recovered(index)),
                    ArgumentMatch::Dots => signature.dots().map(ActiveFormal::Recovered),
                    ArgumentMatch::Duplicate { .. } |
                    ArgumentMatch::AmbiguousPartial { .. } |
                    ArgumentMatch::Unused |
                    ArgumentMatch::Unknown => None,
                }
            },
            ArgumentMatch::AmbiguousPartial { .. } |
            ArgumentMatch::Unused |
            ArgumentMatch::Unknown => None,
        }
    }

    /// The formal that [`match_every_expansion()`] establishes for the
    /// argument at the cursor, for every expansion R accepts.
    ///
    /// `written` identifies arguments that expand. [`Self::active_formal()`]
    /// treats `...` as one argument and uses its written name, if any,
    /// even though R ignores the name in `x = ...`. So in
    /// `f(x = ..., x = 1)`, it takes the last argument for a repeated name.
    pub(crate) fn formal_in_every_expansion(
        &self,
        signature: &Signature,
        written: &CallArguments,
    ) -> Option<usize> {
        let mut supplied = written.supplied();
        let active = self.supply_active(&mut supplied);
        match match_every_expansion(signature, &supplied).arguments()[active] {
            ArgumentMatch::Formal { index, .. } => Some(index),
            _ => None,
        }
    }

    /// The index of the argument at the cursor in `supplied`. In `f(|)`,
    /// the argument list is empty, so match a positional argument there.
    fn supply_active(&self, supplied: &mut Vec<SuppliedArgument>) -> usize {
        let active = self.active.min(supplied.len());
        if active == supplied.len() {
            supplied.push(SuppliedArgument::Positional);
        }
        active
    }
}

/// The formal of the argument at the cursor
/// ([`CallSite::active_formal()`]), as an index into the signature's
/// formals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveFormal {
    /// R matches the argument to the formal at this index.
    Matched(usize),
    /// R would reject the argument as written. This is the formal it most
    /// plausibly means: the one a repeated name repeats, or the one the
    /// argument takes by position once its name is ignored.
    Recovered(usize),
}

impl ActiveFormal {
    /// The formal's index, whether R matches the argument or not.
    pub fn index(self) -> usize {
        match self {
            ActiveFormal::Matched(index) | ActiveFormal::Recovered(index) => index,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallArgument {
    /// The name in `name = value` as R matches it against formals
    /// ([`supplied_name()`]): `a` in ``f(`a` = 1)``, `f("a" = 1)` or
    /// `f("\x61" = 1)`.
    pub name: Option<String>,
    /// Source text of the value.
    pub value: Option<String>,
    pub range: TextRange,
}

/// Where the cursor is in `f(name = value)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArgumentPosition {
    /// Before an argument's value, as in `f(|)` or `f(x, |)`, or within a
    /// lone name, as in `f(ab|)`, which could become a name or a value.
    Name,
    /// After the `=` of `name = value`, or after the start of a value that
    /// isn't a lone name, as in `f(x + |)`.
    Value,
}

/// The call whose parentheses contain `offset`, within the innermost braces
/// that contain it.
pub fn call_site_at(root: &RSyntaxNode, offset: TextSize) -> Option<CallSite> {
    let last = last_token_before(root, offset)?;
    let call = enclosing_call(&last, offset)?;
    call_site(&call, offset)
}

/// Like [call_site_at()], from the last token before the cursor.
///
/// Delimiters, not the covering node, determine the enclosing call. In
/// `g(f()|)` the last token is `f`'s `)`, but the enclosing call is `g`.
/// Braces end the search, so in `f({ x; | })` the cursor is in a statement,
/// not in an argument of `f`.
pub fn enclosing_call(last: &RSyntaxToken, offset: TextSize) -> Option<RCall> {
    for node in last.parent()?.ancestors() {
        match node.kind() {
            RSyntaxKind::R_BRACED_STATEMENTS if delimiters_contain(&node, offset) => return None,
            RSyntaxKind::R_CALL_ARGUMENTS if delimiters_contain(&node, offset) => {
                return node.parent().and_then(RCall::cast);
            },
            _ => {},
        }
    }
    None
}

pub fn call_site(call: &RCall, offset: TextSize) -> Option<CallSite> {
    let callee = call.function().ok()?;
    let list = call.arguments().ok()?.items();

    let arguments = list
        .iter()
        .filter_map(|argument| argument.ok())
        .map(|argument| call_argument(&argument))
        .collect();

    let active = list
        .separators()
        .filter_map(|separator| separator.ok())
        .filter(|comma| comma.text_trimmed_range().end() <= offset)
        .count();

    let position = match list.iter().nth(active).and_then(|argument| argument.ok()) {
        Some(argument) => argument_position(&argument, offset),
        None => ArgumentPosition::Name,
    };

    Some(CallSite {
        callee: callee.syntax().text_trimmed().to_string(),
        callee_range: callee.syntax().text_trimmed_range(),
        topic: expression_topic(&callee).map(|(topic, _)| topic),
        arguments,
        active,
        position,
    })
}

fn call_argument(argument: &RArgument) -> CallArgument {
    let name = argument
        .name_clause()
        .and_then(|clause| clause.name().ok())
        .map(|name| supplied_name(&name));
    let value = argument.value().map(|value| expression_text(&value));

    CallArgument {
        name,
        value,
        range: argument.syntax().text_trimmed_range(),
    }
}

fn argument_position(argument: &RArgument, offset: TextSize) -> ArgumentPosition {
    let after_equal = argument
        .name_clause()
        .and_then(|clause| clause.eq_token().ok())
        .is_some_and(|equal| equal.text_trimmed_range().end() <= offset);
    if after_equal {
        return ArgumentPosition::Value;
    }

    let mut before_cursor = argument
        .syntax()
        .descendants_tokens(Direction::Next)
        .filter(|token| token.text_trimmed_range().start() < offset);

    match (before_cursor.next(), before_cursor.next()) {
        (None, _) => ArgumentPosition::Name,
        (Some(only), None) if is_name_token(&only) && touches(&only, offset) => {
            ArgumentPosition::Name
        },
        _ => ArgumentPosition::Value,
    }
}

fn expression_text(expression: &AnyRExpression) -> String {
    expression.syntax().text_trimmed().to_string()
}
