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
use oak_core::call::CallView;
use oak_core::call::PipeInput;
use oak_core::syntax_ext::delimiters_contain;
use oak_core::syntax_ext::is_dots_symbol;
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
    /// The arguments written in the parentheses, in order. An empty argument,
    /// as after the comma in `f(1, )`, has neither name nor value. An argument
    /// missing from a malformed tree is kept as an empty one, so that `active`
    /// still counts the arguments after it. `f()` has none.
    pub arguments: Vec<CallArgument>,
    /// Index of the argument containing the cursor, counted by commas between
    /// the opening parenthesis and the cursor. Equals `arguments.len()` in
    /// `f(|)`, whose argument list is empty.
    pub active: usize,
    /// Which part of the active argument the cursor is in.
    pub position: ArgumentPosition,
    /// How a native pipe supplies its input. `arguments` and `active` count
    /// only written arguments, including one whose value is `_`.
    pub pipe: PipePlacement,
}

/// Where a native pipe supplies its input, without retaining the syntax
/// nodes from [`PipeInput`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipePlacement {
    /// The call isn't on the right of `|>`. It may be on the right of `%>%`.
    None,
    /// The input comes before the written arguments, as in `x |> f(y)`.
    Prepended {
        /// Whether the input is `...`, which R expands into any number of
        /// arguments.
        is_dots: bool,
    },
    /// The input takes the place of `_` in a written argument, as in
    /// `x |> f(y, data = _)`. The supplied arguments have the names and order
    /// of the written ones.
    Substituted,
    /// The call is directly on the right of `|>`, but Oak can't place the
    /// input ([`PipeInput::Unplaced`]).
    Unplaced,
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
    /// The `y` in `x |> f(y)` matches as in `f(x, y)`. If the input is
    /// [`PipePlacement::Unplaced`], only the written arguments take part.
    /// A forwarded `...` counts as one argument, whether written in the call
    /// or supplied by the pipe.
    ///
    /// While the user is typing, the argument may carry a name that R would
    /// reject: one that repeats a supplied formal, that no formal takes, or
    /// that abbreviates several. Such an argument is
    /// [`ActiveFormal::Recovered`]. `None` when the positional arguments use
    /// up the formals, and for an argument an incomplete signature can't
    /// place.
    pub fn active_formal(&self, signature: &Signature) -> Option<ActiveFormal> {
        let written: Vec<SuppliedArgument> = self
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
        let (mut supplied, active) = self.supply(written, SuppliedArgument::Positional);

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
    ///
    /// Returns `None` if the pipe input is [`PipePlacement::Unplaced`] or an
    /// argument is missing from the tree. In either case Oak declines to
    /// infer a formal even for an exact argument name.
    pub(crate) fn formal_in_every_expansion(
        &self,
        signature: &Signature,
        written: &CallArguments,
    ) -> Option<usize> {
        let (supplied, active) = self.supply(written.supplied(), SuppliedArgument::ForwardedDots);
        if self.pipe == PipePlacement::Unplaced || supplied.contains(&SuppliedArgument::Malformed) {
            return None;
        }
        match match_every_expansion(signature, &supplied).arguments()[active] {
            ArgumentMatch::Formal { index, .. } => Some(index),
            _ => None,
        }
    }

    /// The arguments that R supplies, given the `written` ones, and the index
    /// among them of the argument at the cursor. In `f(|)`, the argument list is
    /// empty, so supply a positional argument there.
    ///
    /// `dots` stands for a `...` that the pipe puts before the written
    /// arguments. One that replaces a `_` is already in `written`.
    fn supply<'a>(
        &self,
        mut written: Vec<SuppliedArgument<'a>>,
        dots: SuppliedArgument<'a>,
    ) -> (Vec<SuppliedArgument<'a>>, usize) {
        let active = self.active.min(written.len());
        if active == written.len() {
            written.push(SuppliedArgument::Positional);
        }
        let input = match self.pipe {
            PipePlacement::Prepended { is_dots: true } => dots,
            PipePlacement::Prepended { is_dots: false } => SuppliedArgument::Positional,
            PipePlacement::None | PipePlacement::Substituted | PipePlacement::Unplaced => {
                return (written, active);
            },
        };
        written.insert(0, input);
        (written, active + 1)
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

    let mut start = list.syntax().text_range_with_trivia().start();
    let mut arguments = Vec::new();
    for element in list.elements() {
        arguments.push(match element.node() {
            Ok(argument) => call_argument(argument),
            Err(_) => CallArgument {
                name: None,
                value: None,
                range: TextRange::empty(start),
            },
        });
        if let Ok(Some(comma)) = element.trailing_separator() {
            start = comma.text_trimmed_range().end();
        }
    }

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
        pipe: pipe_placement(&CallView::from_call(call)),
    })
}

fn pipe_placement(view: &CallView) -> PipePlacement {
    match view.input() {
        PipeInput::None => PipePlacement::None,
        PipeInput::Prepended(input) => PipePlacement::Prepended {
            is_dots: is_dots_symbol(input),
        },
        PipeInput::Substituted { .. } => PipePlacement::Substituted,
        PipeInput::Unplaced => PipePlacement::Unplaced,
    }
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

#[cfg(test)]
mod tests {
    use aether_parser::RParserOptions;
    use aether_syntax::RBinaryExpression;

    use super::*;

    /// `code` without its argument at `index`, which leaves an error in the
    /// argument list. The parser itself puts an argument at every position.
    fn call_with_missing_argument(code: &str, index: usize) -> RCall {
        let root = aether_parser::parse(code, RParserOptions::default()).syntax();
        let call = root.descendants().find_map(RCall::cast).unwrap();
        let arguments = call.arguments().unwrap().into_syntax();
        // Commas and arguments alternate.
        let slot = 2 * index;
        let list = arguments.first_child().unwrap();
        let list = list.splice_slots(slot..=slot, [None]);
        let arguments = arguments.splice_slots(1..=1, [Some(list.into())]);
        let pipe = call.syntax().parent().and_then(RBinaryExpression::cast);
        let call = call
            .into_syntax()
            .splice_slots(1..=1, [Some(arguments.into())]);
        let node = match pipe {
            Some(pipe) => pipe.into_syntax().splice_slots(2..=2, [Some(call.into())]),
            None => call,
        };
        node.descendants().find_map(RCall::cast).unwrap()
    }

    /// The cursor stays on its own argument when another one is missing. A
    /// missing argument could take any formal, so no match is certain.
    #[test]
    fn test_missing_argument() {
        let signature = Signature::from_names(["a", "b", "c", "d"]);
        for (code, missing, cursor, value, formal) in [
            ("f(1, 2, 3)", 1, "1", Some("1"), 0),
            ("f(1, 2, 3)", 1, ", 3", None, 1),
            ("f(1, 2, 3)", 1, "3", Some("3"), 2),
            ("f(1, 2, 3)", 0, "3", Some("3"), 2),
            ("f(1, 2, 3)", 2, ")", None, 2),
            ("0 |> f(1, 2, 3)", 1, "1", Some("1"), 1),
            ("0 |> f(1, 2, 3)", 1, ", 3", None, 2),
            ("0 |> f(1, 2, 3)", 1, "3", Some("3"), 3),
            ("0 |> f(1, 2, 3, b = _)", 1, "3", Some("3"), 3),
        ] {
            let call = call_with_missing_argument(code, missing);
            let text = call.syntax().ancestors().last().unwrap().to_string();
            let offset = TextSize::try_from(text.rfind(cursor).unwrap()).unwrap();
            let site = call_site(&call, offset).unwrap();

            let argument = site.active_argument().unwrap();
            assert_eq!((code, argument.value.as_deref()), (code, value));
            assert_eq!(
                (code, site.active_formal(&signature)),
                (code, Some(ActiveFormal::Matched(formal)))
            );
            let written = CallArguments::new(&call).unwrap();
            assert_eq!(site.formal_in_every_expansion(&signature, &written), None);
        }
    }
}
