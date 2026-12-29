//! The call that R builds when it parses a native pipe.
//!
//! R parses `x |> f(y)` as `f(x, y)`. The syntax tree keeps the pipe as
//! written, so the [`RCall`] in it holds only `y`. [`CallView`] gives the
//! arguments that R supplies, each with the syntax it was written with. It
//! knows nothing about what the function is, which parameters it has, or
//! whether an argument is evaluated.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgument;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::SyntaxKind;
use biome_rowan::SyntaxSlot;
use biome_rowan::WalkEvent;

use crate::string::decode_string;
use crate::syntax_ext::is_dots_symbol;
use crate::syntax_ext::is_pipe_placeholder;
use crate::syntax_ext::native_pipe_input;
use crate::syntax_ext::Pipe;
use crate::syntax_ext::RBinaryExpressionExt;
use crate::syntax_ext::RCallExt;
use crate::syntax_ext::RIdentifierExt;

/// A call with the arguments that R supplies to it.
///
/// Only the call directly on the right of `|>` receives the input. In
/// `x |> f() |> h(3)`, `h()` receives `x |> f()`. In `x |> f(h(3))`, `h()`
/// receives nothing from the pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallView {
    call: RCall,
    input: PipeInput,
}

/// What a native pipe does to the arguments of the call on its right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeInput {
    /// The call isn't on the right of `|>`. This includes a call on the right
    /// of `%>%`, which is an ordinary operator.
    None,
    /// The input comes before the written arguments, as in `x |> f(y)`.
    Prepended(AnyRExpression),
    /// The input takes the place of the `_` in the written argument at
    /// `index`, as in `x |> f(y, data = _)`.
    Substituted { index: usize, input: AnyRExpression },
    /// The call is directly on the right of `|>`, but Oak can't place the
    /// input. See [`CallView::from_call()`].
    Unplaced,
}

/// One argument that R supplies to a call. An empty argument, as in `f(1, )`,
/// is [`ArgumentView::Written`] without an expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentView {
    Written(RArgument),
    /// The input of a native pipe, before the written arguments.
    Prepended(AnyRExpression),
    /// In `x |> f(data = _)`, `written` is `data = _` and `input` is `x`.
    Substituted {
        written: RArgument,
        input: AnyRExpression,
    },
    /// The tree has no readable argument at this position.
    Malformed,
}

/// The call that Oak analyzes for `expr`: `expr` itself, or the right side of a
/// native pipe if Oak places its input ([`piped_call()`]). `None` for any other
/// expression, including `x |> f(y)[1]`, which R rejects, and a call in
/// parentheses.
///
/// Visit its head and [`CallView::arguments()`], not the operands of the pipe:
/// the input is one of the arguments. The input can be outside the range of the
/// call and before its head, so use the range of `expr` for the whole expression.
pub fn evaluated_call(expr: &AnyRExpression) -> Option<RCall> {
    match expr {
        AnyRExpression::RCall(call) => Some(call.clone()),
        AnyRExpression::RBinaryExpression(binary) => piped_call(binary),
        _ => None,
    }
}

/// The call on the right of a native pipe if Oak can place its input.
/// Otherwise the scan and walk visit the two operands separately.
pub fn piped_call(pipe: &RBinaryExpression) -> Option<RCall> {
    if pipe.pipe() != Some(Pipe::Native) {
        return None;
    }
    let AnyRExpression::RCall(call) = pipe.right().ok()? else {
        return None;
    };
    (pipe_input(&call) != PipeInput::Unplaced).then_some(call)
}

impl CallView {
    /// The arguments of `call`, accounting for a native pipe directly to its
    /// left.
    ///
    /// The input is [`PipeInput::Unplaced`] if any of these conditions holds:
    ///
    /// - The left operand is missing or incomplete at the pipe, as in
    ///   `x <- |> f()`.
    /// - There is more than one `_`, or the only `_` isn't the whole value
    ///   of a named argument of `call`, as in `x |> f(_)`, `x |> f(a = g(_))`
    ///   and `x |> f(a = _)()`. Placeholders on the right of a nested native
    ///   pipe belong to that pipe. R also accepts an unnamed `_` as the
    ///   object of an extraction call, as in ``x |> `[`(_, 1)``, but Oak
    ///   doesn't place it.
    /// - There is no `_` and the call head names a special symbol, as in
    ///   `x |> return()`.
    /// - The call head is `=>`, even with a `_`. R doesn't build a call to a
    ///   function of that name.
    /// - The call has no argument list, which only a malformed tree lacks.
    pub fn from_call(call: &RCall) -> Self {
        Self {
            call: call.clone(),
            input: pipe_input(call),
        }
    }

    /// The call as written, without the pipe.
    pub fn call(&self) -> &RCall {
        &self.call
    }

    pub fn input(&self) -> &PipeInput {
        &self.input
    }

    /// The arguments in the order R supplies them. Without a placed input,
    /// these are the written arguments, where a `_` is
    /// [`ArgumentView::Written`].
    pub fn arguments(&self) -> impl Iterator<Item = ArgumentView> + '_ {
        let prepended = match &self.input {
            PipeInput::Prepended(input) => Some(ArgumentView::Prepended(input.clone())),
            _ => None,
        };
        let written = self
            .call
            .arguments()
            .into_iter()
            .flat_map(|arguments| arguments.items().iter())
            .enumerate()
            .map(|(position, argument)| match (argument, &self.input) {
                (Err(_), _) => ArgumentView::Malformed,
                (Ok(written), PipeInput::Substituted { index, input }) if *index == position => {
                    ArgumentView::Substituted {
                        written,
                        input: input.clone(),
                    }
                },
                (Ok(written), _) => ArgumentView::Written(written),
            });
        prepended.into_iter().chain(written)
    }

    /// The expressions of [`Self::arguments()`], without the empty and malformed
    /// arguments.
    pub fn expressions(&self) -> impl Iterator<Item = AnyRExpression> + '_ {
        self.arguments()
            .filter_map(|argument| argument.expression())
    }
}

impl ArgumentView {
    /// The argument in the parentheses of the call, with its name.
    pub fn written(&self) -> Option<&RArgument> {
        match self {
            ArgumentView::Written(written) | ArgumentView::Substituted { written, .. } => {
                Some(written)
            },
            ArgumentView::Prepended(_) | ArgumentView::Malformed => None,
        }
    }

    /// The expression that R supplies, which the function can evaluate or
    /// capture.
    pub fn expression(&self) -> Option<AnyRExpression> {
        match self {
            ArgumentView::Written(written) => written.value(),
            ArgumentView::Prepended(input) | ArgumentView::Substituted { input, .. } => {
                Some(input.clone())
            },
            ArgumentView::Malformed => None,
        }
    }

    /// Whether R expands this argument into the contents of `...` when calling
    /// a closure. R ignores the name on `...` during argument matching, so
    /// `f(x = ...)` and `f(...)` supply the same arguments. In `... |> f()` and
    /// `... |> f(x = _)`, the input is the `...`.
    ///
    /// This holds for every spelling that R reads as the symbol, including
    /// `` `...` `` and `` `\x2e..` ``, but not for the string `"..."`.
    pub fn expands_dots(&self) -> bool {
        self.expression().as_ref().is_some_and(is_dots_symbol)
    }
}

fn pipe_input(call: &RCall) -> PipeInput {
    if call.pipe() != Some(Pipe::Native) {
        return PipeInput::None;
    }
    let Some(input) = native_pipe_input(call).filter(has_right_edge) else {
        return PipeInput::Unplaced;
    };
    let head = head_name(call);
    if head.as_deref() == Some(PIPE_BIND) || call.arguments().is_err() {
        return PipeInput::Unplaced;
    }
    // When there's no `_` token, a scan of borrowed tokens saves the
    // allocation of a cursor for each node visited by `placeholders()`.
    let placeholders = if has_placeholder_token(call) {
        placeholders(call)
    } else {
        Vec::new()
    };
    match placeholders.as_slice() {
        [] if head.is_some_and(|head| REJECTED_HEADS.contains(&head.as_str())) => {
            PipeInput::Unplaced
        },
        [] => PipeInput::Prepended(input),
        [placeholder] => match named_argument(call, placeholder) {
            Some(index) => PipeInput::Substituted { index, input },
            None => PipeInput::Unplaced,
        },
        _ => PipeInput::Unplaced,
    }
}

/// Whether the expression before `|>` is complete up to the operator. When the
/// operand there is missing, as in `x <- |> f()` and `(|> f())`, the parser
/// takes the incomplete `x <-` or `(` as the left side of the pipe.
fn has_right_edge(input: &AnyRExpression) -> bool {
    let mut node = input.syntax().clone();
    while !node.kind().is_bogus() {
        match node.slots().next_back() {
            Some(SyntaxSlot::Node(child)) => node = child,
            Some(SyntaxSlot::Token(_)) => return true,
            Some(SyntaxSlot::Empty { .. }) | None => return false,
        }
    }
    false
}

/// Whether some token of `call` is a bare `_`. It may belong to a nested native
/// pipe.
fn has_placeholder_token(call: &RCall) -> bool {
    call.syntax().borrowed_tokens().any(|token| {
        let trimmed = token.text_trimmed_range() - token.text_range().start();
        &token.text()[trimmed] == "_"
    })
}

/// Every `_` in `call`, except in the right side of a nested native pipe.
fn placeholders(call: &RCall) -> Vec<AnyRExpression> {
    let mut found = Vec::new();
    let mut events = call.syntax().preorder();
    while let Some(event) = events.next() {
        let WalkEvent::Enter(node) = event else {
            continue;
        };
        let is_nested_stage = &node != call.syntax() &&
            node.parent()
                .and_then(RBinaryExpression::cast)
                .is_some_and(|binary| {
                    binary.pipe() == Some(Pipe::Native) &&
                        binary.right().is_ok_and(|right| *right.syntax() == node)
                });
        if is_nested_stage {
            events.skip_subtree();
            continue;
        }
        found.extend(AnyRExpression::cast(node).filter(is_pipe_placeholder));
    }
    found
}

/// The index of the argument `name = value` of `call`.
fn named_argument(call: &RCall, value: &AnyRExpression) -> Option<usize> {
    call.arguments().ok()?.items().iter().position(|argument| {
        argument.is_ok_and(|argument| {
            argument.value().as_ref() == Some(value) &&
                argument
                    .name_clause()
                    .is_some_and(|clause| clause.name().is_ok())
        })
    })
}

/// The name of the call head if it is an identifier or string that Oak can
/// decode, otherwise `None`. R's parser turns a string into a symbol, so
/// `"f"()` and `` `\x66`() `` both have the symbol `f` as their head.
/// The heads of `pkg::f()` and `(f)()` are expressions, not symbols.
///
/// Use this to compare a head as R does when it reads unevaluated code. Which
/// function the call finds is a separate question.
pub fn head_name(call: &RCall) -> Option<String> {
    match call.function().ok()? {
        AnyRExpression::RIdentifier(identifier) => {
            let name = identifier.name_text();
            if name.contains('\\') {
                decode_string(&format!("\"{name}\""))
            } else {
                Some(name)
            }
        },
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => {
            decode_string(string.value().ok()?.text_trimmed())
        },
        _ => None,
    }
}

/// The pipe-bind operator, which doesn't call a function of that name. R parses
/// ``x |> `=>`(z, z + 1)`` as `(function(z) z + 1)(x)`, and ignores a third
/// argument such as `a = _`. Oak doesn't model that call.
const PIPE_BIND: &str = "=>";

/// The names that R 4.5.2 rejects when there is no `_`, as in `x |> return()`.
/// With one, as in ``x |> `+`(1, e1 = _)``, it doesn't check the name. They are
/// the special symbols in `Spec_name` in R's `names.c`, without [`PIPE_BIND`].
const REJECTED_HEADS: &[&str] = &[
    "!", "!=", "$", "$<-", "%%", "%*%", "%/%", "&", "&&", "(", "*", "+", "-", "/", ":", "::",
    ":::", "<", "<-", "<<-", "<=", "=", "==", ">", ">=", "?", "@", "[", "[<-", "[[", "[[<-", "^",
    "break", "for", "function", "if", "next", "repeat", "return", "while", "{", "|", "|>", "||",
    "~",
];

#[cfg(test)]
mod tests {
    use aether_parser::RParserOptions;
    use aether_syntax::RSyntaxKind;

    use super::*;

    fn parse(code: &str) -> AnyRExpression {
        let parsed = aether_parser::parse(code, RParserOptions::default());
        let statement = parsed.tree().statements().into_iter().next().unwrap();
        let expression = statement.as_r_expression_statement().unwrap();
        expression.expression().unwrap()
    }

    /// The first call in `expr` whose text starts with `h(`.
    fn call_of_h(expr: &AnyRExpression) -> RCall {
        expr.syntax()
            .descendants()
            .filter_map(RCall::cast)
            .find(|call| call.syntax().text_trimmed().to_string().starts_with("h("))
            .unwrap()
    }

    /// The view of the call that `expr` is or pipes into, as written.
    ///
    /// `evaluated_call()` and `piped_call()` must give that call, or refuse it if
    /// the view can't place the input.
    fn view_of(expr: &AnyRExpression) -> Option<CallView> {
        let pipe = match expr {
            AnyRExpression::RBinaryExpression(binary) => Some(binary),
            _ => None,
        };
        let written = match pipe {
            Some(pipe) if pipe.pipe() == Some(Pipe::Native) => pipe.right().ok(),
            Some(_) => None,
            None => Some(expr.clone()),
        };
        let view = match written {
            Some(AnyRExpression::RCall(call)) => Some(CallView::from_call(&call)),
            _ => None,
        };
        let evaluated = view
            .as_ref()
            .filter(|view| view.input() != &PipeInput::Unplaced)
            .map(|view| view.call().clone());
        assert_eq!(evaluated_call(expr), evaluated);
        if let Some(pipe) = pipe {
            assert_eq!(piped_call(pipe), evaluated);
        }
        view
    }

    /// The source text of `node` at its range in `code`.
    fn text<'a>(code: &'a str, node: &AnyRExpression) -> &'a str {
        let range = node.syntax().text_trimmed_range();
        &code[usize::from(range.start())..usize::from(range.end())]
    }

    /// Each supplied argument as `expression`, `name=expression` or
    /// `<malformed>`. The input of a pipe has a `^` before it.
    fn describe(code: &str, view: &CallView) -> Vec<String> {
        view.arguments()
            .map(|argument| {
                let name = argument
                    .written()
                    .and_then(|written| written.name_clause()?.name().ok())
                    .map(|name| format!("{}=", name.syntax().text_trimmed()));
                let name = name.unwrap_or_default();
                let expression = argument.expression();
                let expression = expression.as_ref().map_or("", |expr| text(code, expr));
                match argument {
                    ArgumentView::Written(_) => format!("{name}{expression}"),
                    ArgumentView::Prepended(_) | ArgumentView::Substituted { .. } => {
                        format!("{name}^{expression}")
                    },
                    ArgumentView::Malformed => String::from("<malformed>"),
                }
            })
            .collect()
    }

    fn placement(view: &CallView) -> &'static str {
        match view.input() {
            PipeInput::None => "none",
            PipeInput::Prepended(_) => "prepended",
            PipeInput::Substituted { .. } => "substituted",
            PipeInput::Unplaced => "unplaced",
        }
    }

    #[test]
    fn test_supplied_arguments() {
        for (code, expected, arguments) in [
            // Ordinary calls
            ("h()", "none", vec![]),
            ("h(1, a = 2, )", "none", vec!["1", "a=2", ""]),
            ("h(a = _)", "none", vec!["a=_"]),
            ("x %>% h(1)", "none", vec!["1"]),
            ("x %>% h(a = _)", "none", vec!["a=_"]),
            ("x + h(1)", "none", vec!["1"]),
            ("h(1) |> f()", "none", vec!["1"]),
            ("x |> f(h(1))", "none", vec!["1"]),
            ("x |> h(1)[1]", "none", vec!["1"]),
            ("x |> (h(1))", "none", vec!["1"]),
            // Prepended
            ("x |> h()", "prepended", vec!["^x"]),
            ("x |> h(1, a = 2)", "prepended", vec!["^x", "1", "a=2"]),
            ("x |> h(, 2)", "prepended", vec!["^x", "", "2"]),
            ("x |> h(1, )", "prepended", vec!["^x", "1", ""]),
            ("-x |> h()", "prepended", vec!["^-x"]),
            ("... |> h(..., 1)", "prepended", vec!["^...", "...", "1"]),
            ("x |> h(a = `_`)", "prepended", vec!["^x", "a=`_`"]),
            ("x |> h(a = '_', _b)", "prepended", vec![
                "^x", "a='_'", "_b",
            ]),
            ("x |> f() |> h(3)", "prepended", vec!["^x |> f()", "3"]),
            ("y <- x |> h(1)", "prepended", vec!["^x", "1"]),
            ("x$a |> h(1)", "prepended", vec!["^x$a", "1"]),
            ("{ x } |> h(1)", "prepended", vec!["^{ x }", "1"]),
            ("x[] |> h(1)", "prepended", vec!["^x[]", "1"]),
            ("NULL |> h(1)", "prepended", vec!["^NULL", "1"]),
            ("'x' |> h(1)", "prepended", vec!["^'x'", "1"]),
            ("p::x |> h(1)", "prepended", vec!["^p::x", "1"]),
            ("x |> h(1", "prepended", vec!["^x", "1"]),
            // Substituted
            ("x |> h(a = _)", "substituted", vec!["a=^x"]),
            ("x |> h(1, a = _)", "substituted", vec!["1", "a=^x"]),
            ("x |> h(a = _, 1)", "substituted", vec!["a=^x", "1"]),
            ("x |> h(, a = _)", "substituted", vec!["", "a=^x"]),
            ("x |> h('a' = _)", "substituted", vec!["'a'=^x"]),
            ("x |> h(... = _)", "substituted", vec!["...=^x"]),
            ("... |> h(a = _, ...)", "substituted", vec!["a=^...", "..."]),
            ("x |> f() |> h(a = _)", "substituted", vec!["a=^x |> f()"]),
            ("x |> h(a = _", "substituted", vec!["a=^x"]),
            // A nested pipe has its own `_`
            ("x |> h(a = _, b = z |> g(c = _))", "substituted", vec![
                "a=^x",
                "b=z |> g(c = _)",
            ]),
            ("x |> h(z |> g(c = _))", "prepended", vec![
                "^x",
                "z |> g(c = _)",
            ]),
            ("x |> h(\\(z) z |> g(c = _))", "prepended", vec![
                "^x",
                "\\(z) z |> g(c = _)",
            ]),
            ("x |> h(z |> _$c)", "prepended", vec!["^x", "z |> _$c"]),
            // Only a bare `_` counts, not one in a name or comment.
            ("x |> h(a_b, _ # _\n)", "unplaced", vec!["a_b", "_"]),
            ("x |> h(a_b # _\n)", "prepended", vec!["^x", "a_b"]),
            // Rejected
            ("x |> h(_)", "unplaced", vec!["_"]),
            ("x |> h(_ = 1)", "unplaced", vec!["_=1"]),
            ("x |> h(a = _, b = _)", "unplaced", vec!["a=_", "b=_"]),
            ("x |> h(a = _, _)", "unplaced", vec!["a=_", "_"]),
            ("x |> h(a = _, g(_))", "unplaced", vec!["a=_", "g(_)"]),
            ("x |> h(g(y = _))", "unplaced", vec!["g(y = _)"]),
            ("x |> h(a = (_))", "unplaced", vec!["a=(_)"]),
            ("x |> h(a = _$b)", "unplaced", vec!["a=_$b"]),
            ("x |> h(a = _ |> g())", "unplaced", vec!["a=_ |> g()"]),
            ("x |> h(a = \\(z) _)", "unplaced", vec!["a=\\(z) _"]),
            ("(|> h(1))", "unplaced", vec!["1"]),
            ("(|> h(a = _))", "unplaced", vec!["a=_"]),
            ("x <- |> h(1)", "unplaced", vec!["1"]),
            ("x |> |> h(1)", "unplaced", vec!["1"]),
            ("x <- ! |> h(1)", "unplaced", vec!["1"]),
            ("x$ |> h(1)", "unplaced", vec!["1"]),
            ("if (x) |> h(1)", "unplaced", vec!["1"]),
        ] {
            let view = CallView::from_call(&call_of_h(&parse(code)));
            let arguments: Vec<String> = arguments.into_iter().map(String::from).collect();
            assert_eq!(
                (code, placement(&view), describe(code, &view)),
                (code, expected, arguments)
            );
        }
    }

    /// The view of a pipe is the view of the call on its right.
    #[test]
    fn test_view_of_the_evaluated_call() {
        for (code, expected) in [
            ("h(1)", Some(("none", vec!["1"]))),
            ("x |> h(1)", Some(("prepended", vec!["^x", "1"]))),
            (
                "x |> f(2) |> h(a = _)",
                Some(("substituted", vec!["a=^x |> f(2)"])),
            ),
            ("x |> h(_)", Some(("unplaced", vec!["_"]))),
            // Only the outer call is on the right of the pipe
            ("x |> h()()", Some(("prepended", vec!["^x"]))),
            ("x |> h(y = _)()", Some(("unplaced", vec![]))),
            ("x |> h(z |> g(y = _))()", Some(("prepended", vec!["^x"]))),
            ("x %>% h(1)", None),
            ("x + h(1)", None),
            ("x |> h", None),
            ("x |> h(1)[1]", None),
            ("x |> (h(1))", None),
            ("(x |> h(1))", None),
            ("_$h", None),
        ] {
            let view = view_of(&parse(code));
            let found = view.map(|view| (placement(&view), describe(code, &view)));
            let expected = expected.map(|(placement, arguments)| {
                let arguments: Vec<String> = arguments.into_iter().map(String::from).collect();
                (placement, arguments)
            });
            assert_eq!((code, found), (code, expected));
        }
    }

    /// The call that Oak analyzes for an expression, and its first argument.
    #[test]
    fn test_evaluated_call() {
        for (code, expected) in [
            ("h(1)", Some(("h(1)", "1"))),
            ("x |> h(1)", Some(("h(1)", "x"))),
            ("x |> h(1, a = _)", Some(("h(1, a = _)", "1"))),
            ("x |> f() |> h()", Some(("h()", "x |> f()"))),
            ("x |> h(y |> g())", Some(("h(y |> g())", "x"))),
            // Oak can't place the input.
            ("x |> h(_)", None),
            ("x |> `[`(_, 1)", None),
            ("x |> return()", None),
            ("x |> _$h", None),
            ("x %>% h(1)", None),
            ("x + h(1)", None),
            ("(x |> h(1))", None),
        ] {
            let found = evaluated_call(&parse(code)).map(|call| {
                let first = call.argument_value(0).unwrap();
                let call = AnyRExpression::from(call);
                (text(code, &call), text(code, &first))
            });
            assert_eq!((code, found), (code, expected));
        }
    }

    #[test]
    fn test_arguments_that_expand_dots() {
        for (code, expected) in [
            ("h(...)", vec![true]),
            ("h(1, junk = ...)", vec![false, true]),
            ("h(`...`)", vec![true]),
            (r"h(junk = `\x2e..`)", vec![true]),
            ("x |> h(...)", vec![false, true]),
            ("h(..., 1, ...)", vec![true, false, true]),
            ("... |> h(w = 2)", vec![true, false]),
            ("... |> h(junk = _)", vec![true]),
            ("... |> h(junk = _, 1)", vec![true, false]),
            (r"`\x2e..` |> h(junk = _)", vec![true]),
            // Oak can't place the input.
            ("... |> h(_)", vec![false]),
            ("... |> h(junk = `_`)", vec![true, false]),
            ("x |> h(junk = _)", vec![false]),
            ("'...' |> h(junk = _)", vec![false]),
            ("(...) |> h(junk = _)", vec![false]),
            ("... |> g() |> h(junk = _)", vec![false]),
            ("... %>% h(junk = _)", vec![false]),
            ("h(junk = _)", vec![false]),
            ("h('...', junk = '...')", vec![false, false]),
            ("h(`....`, ..1, g(...))", vec![false, false, false]),
            ("h(junk = )", vec![false]),
        ] {
            let view = CallView::from_call(&call_of_h(&parse(code)));
            let found: Vec<bool> = view
                .arguments()
                .map(|argument| argument.expands_dots())
                .collect();
            assert_eq!((code, found), (code, expected));
        }
    }

    #[test]
    fn test_placeholder_in_the_head() {
        for (code, expected) in [
            ("x |> f()()", "prepended"),
            ("x |> f(y = _)()", "unplaced"),
            ("x |> f(y = _)(z = _)", "unplaced"),
            ("x |> f(z |> g(y = _))()", "prepended"),
            ("x |> (y |> g(a = _))(b = _)", "substituted"),
            ("x |> _$f()", "unplaced"),
            ("x |> _()", "unplaced"),
        ] {
            let view = view_of(&parse(code)).unwrap();
            assert_eq!((code, placement(&view)), (code, expected));
        }
    }

    #[test]
    fn test_heads_that_r_rejects() {
        for name in REJECTED_HEADS {
            for head in [format!("`{name}`"), format!("'{name}'")] {
                for (arguments, expected) in [("(1)", "unplaced"), ("(a = _)", "substituted")] {
                    let code = format!("x |> {head}{arguments}");
                    let view = view_of(&parse(&code)).unwrap();
                    assert_eq!((&code, placement(&view)), (&code, expected));
                }
            }
        }
        for (code, expected) in [
            // R parses these as `(function(z) z + 1)(x)`
            ("x |> `=>`(z, z + 1, a = _)", "unplaced"),
            ("x |> '=>'(z, z + 1, a = _)", "unplaced"),
            (r"x |> `\x3d>`(z, z + 1, a = _)", "unplaced"),
            ("x |> `=>`(z, z + 1)", "unplaced"),
            // Parentheses make it an ordinary call
            ("x |> (`=>`)(z, z + 1, a = _)", "substituted"),
            // R accepts this one, as `x[1]`
            ("x |> `[`(_, 1)", "unplaced"),
            ("x |> return()", "unplaced"),
            ("x |> return(value = _)", "substituted"),
            ("x |> base::return()", "prepended"),
            ("x |> (return)()", "prepended"),
            ("x |> obj$return()", "prepended"),
            (r"x |> `\x2b`(1)", "unplaced"),
            (r"x |> '\x2b'(1)", "unplaced"),
            ("x |> r'(+)'(1)", "unplaced"),
            ("x |> `%any%`(1)", "prepended"),
            ("x |> `@<-`(1)", "prepended"),
            ("x |> 'f'(1)", "prepended"),
        ] {
            let view = view_of(&parse(code)).unwrap();
            assert_eq!((code, placement(&view)), (code, expected));
        }
    }

    /// The parser puts an argument at every position, so remove one.
    #[test]
    fn test_malformed_argument() {
        for (code, expected) in [
            ("h(1, 2, 3)", vec!["1", "<malformed>", "3"]),
            ("x |> h(1, 2, 3)", vec!["^x", "1", "<malformed>", "3"]),
            ("x |> h(1, 2, a = _)", vec!["1", "<malformed>", "a=^x"]),
        ] {
            let expr = parse(code);
            let call = call_of_h(&expr);
            let arguments = call.arguments().unwrap().into_syntax();
            // The second argument follows the first and its comma.
            let mut node = arguments.first_child().unwrap().splice_slots(2..=2, [None]);
            for parent in [arguments, call.into_syntax(), expr.into_syntax()] {
                let slot = match parent.kind() {
                    RSyntaxKind::R_BINARY_EXPRESSION => 2,
                    RSyntaxKind::R_CALL | RSyntaxKind::R_CALL_ARGUMENTS => 1,
                    kind => panic!("Unexpected {kind:?}"),
                };
                if node.kind() != parent.kind() {
                    node = parent.splice_slots(slot..=slot, [Some(node.into())]);
                }
            }
            let expr = AnyRExpression::unwrap_cast(node);
            let code = expr.syntax().to_string();
            let view = view_of(&expr).unwrap();
            assert_eq!(describe(&code, &view), expected);
        }
    }
}
