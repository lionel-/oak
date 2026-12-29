use aether_syntax::AnyRSelector;
use aether_syntax::RCall;
use aether_syntax::RExtractExpression;
use aether_syntax::RIdentifier;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RParenthesizedExpression;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::SyntaxResult;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_core::syntax_ext::RIdentifierExt;

use crate::syntax::selector_name;

/// How the name at the cursor is used, which decides whether a function item
/// inserts `foo($0)` and triggers parameter hints, inserts plain `foo`, or
/// replaces a name already in the document.
#[derive(Clone, Debug, PartialEq)]
pub struct NameUsage {
    /// The name already in the document, which may continue past the cursor,
    /// as `mean` in `mea|n`. Empty where no name is written yet, as in
    /// `pkg::|`. Without backquotes, as `%op%` in ``pkg::|`%op%` ``, so that
    /// it compares equal to the name of a completion item.
    pub text: String,
    /// The replacement range, including an existing name's backquotes, or
    /// empty when no name exists.
    pub range: TextRange,
    pub reference: Reference,
    pub arguments: ArgumentsStatus,
    /// Whether the cursor is at the end of the name, or of `pkg::name` for a
    /// namespaced name. False in `pkg::|fcn()`, where `pkg::` is being added
    /// in front of an existing call.
    pub cursor_at_end: bool,
}

impl NameUsage {
    /// Whether completing `name` should consume the name already in the
    /// document rather than insert a second copy, as in `dplyr::|across`.
    pub fn completes_existing_name(&self, name: &str) -> bool {
        name == self.text && !self.cursor_at_end
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reference {
    /// Called as `foo(`, or treated as a call when completing a bare `foo`.
    Call,
    /// Named rather than called: the operand of `?`, or an argument whose
    /// formal prefers a bare name, as `FUN` does in `lapply(xs, foo)`
    /// ([`oak_ide::ResolvedCall::active_argument_prefers_bare_name()`]).
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArgumentsStatus {
    /// No argument list, or one without its closing parenthesis. Always the
    /// case for [Reference::Value].
    Absent,
    /// `foo()`
    Empty,
    /// `foo(x)`, or anything between the parentheses, even whitespace.
    Nonempty,
}

/// Whether the matched formal prefers a bare name. Resolving the callee
/// takes a lookup, so ask only where the completed expression would supply
/// an argument directly, possibly through parentheses.
pub(crate) type PrefersBareName<'a> = &'a dyn Fn(&RCall) -> bool;

/// A name qualified by the expression around it, `pkg::name` or `foo$name`.
/// The usage is the whole expression's, since the name alone is neither
/// called nor passed: the callee of `foo$bar()` is `foo$bar`, and the
/// argument of `debug(pkg::f)` is `pkg::f`.
pub(crate) struct Qualified<'a> {
    pub(crate) expression: &'a RSyntaxNode,
    /// The name written after the operator, as `bar` in `foo$|bar()`, which
    /// is the existing name when the cursor touches no name token.
    pub(crate) right: Option<AnyRSelector>,
}

impl<'a> Qualified<'a> {
    pub(crate) fn namespace(namespace: &'a RNamespaceExpression) -> Qualified<'a> {
        Qualified {
            expression: namespace.syntax(),
            right: namespace.right().ok(),
        }
    }

    pub(crate) fn extract(extract: &'a RExtractExpression) -> Qualified<'a> {
        Qualified {
            expression: extract.syntax(),
            right: extract.right().ok(),
        }
    }
}

/// The usage of `name`, a name token touching the cursor, or of the
/// qualified expression in `qualified`, which takes precedence because the
/// expression is what is called or passed. With neither, the usage of the
/// empty position between `last` and `next`, the tokens around the cursor.
pub(crate) fn name_usage(
    name: Option<&RSyntaxToken>,
    qualified: Option<&Qualified>,
    last: Option<&RSyntaxToken>,
    next: Option<&RSyntaxToken>,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> NameUsage {
    if let Some(qualified) = qualified {
        // `name` is the expression's right side, or an unclosed backquoted
        // name after the operator, which Air leaves outside the expression.
        // Without `name`, the cursor is before the right side, if any.
        let name = match name {
            Some(name) => Some(written_name(name, offset)),
            None => qualified
                .right
                .as_ref()
                .map(|right| (selector_name(right), right.syntax().text_trimmed_range())),
        };
        return expression_usage(qualified.expression, name, offset, prefers_bare_name);
    }

    let Some(name) = name else {
        let reference = position_reference(last, prefers_bare_name);
        let arguments = match reference {
            Reference::Call => position_arguments_status(next, offset),
            Reference::Value => ArgumentsStatus::Absent,
        };
        return NameUsage {
            reference,
            arguments,
            ..no_name(offset)
        };
    };

    let text = written_name(name, offset);

    match name.parent() {
        Some(expression) if is_name_expression(&expression) => {
            expression_usage(&expression, Some(text), offset, prefers_bare_name)
        },
        // Keywords are part of a larger construct, as `for` is of
        // `R_FOR_STATEMENT`, and an unclosed backquoted name sits in a bogus
        // expression. Use the preceding position to classify a replacement name.
        _ => NameUsage {
            reference: position_reference(name.prev_token().as_ref(), prefers_bare_name),
            arguments: ArgumentsStatus::Absent,
            cursor_at_end: offset == text.1.end(),
            text: text.0,
            range: text.1,
        },
    }
}

/// Default usage where the cursor touches no name. At an empty expression
/// position, the surrounding syntax determines the reference and arguments.
pub(crate) fn no_name(offset: TextSize) -> NameUsage {
    NameUsage {
        text: String::new(),
        range: TextRange::empty(offset),
        reference: Reference::Call,
        arguments: ArgumentsStatus::Absent,
        cursor_at_end: true,
    }
}

/// The name the name token `token` spells, without the backquotes of a
/// backquoted identifier, and the range it is written over.
///
/// An unclosed backquoted name is an `ERROR_TOKEN` running to the end of the
/// file, including the `)` in ``f(`ba|)``. Limit the name to the cursor so
/// replacing it does not delete the rest of the file.
fn written_name(token: &RSyntaxToken, offset: TextSize) -> (String, TextRange) {
    let range = token.text_trimmed_range();

    if let Some(identifier) = token.parent().and_then(RIdentifier::cast) {
        return (identifier.name_text(), range);
    }

    if token.kind() == RSyntaxKind::ERROR_TOKEN {
        let range = TextRange::new(range.start(), offset);
        let text = token
            .text_trimmed()
            .get(..usize::from(range.len()))
            .unwrap_or_default();
        let name = text.strip_prefix('`').unwrap_or(text);
        return (name.to_string(), range);
    }

    (token.text_trimmed().to_string(), range)
}

fn is_name_expression(node: &RSyntaxNode) -> bool {
    matches!(
        node.kind(),
        RSyntaxKind::R_IDENTIFIER | RSyntaxKind::R_DOTS | RSyntaxKind::R_DOT_DOT_I
    )
}

/// The usage of `expression`, a name, `pkg::name` or `foo$name`, whose name
/// part is `name` (missing in `pkg::` or `foo$` alone).
fn expression_usage(
    expression: &RSyntaxNode,
    name: Option<(String, TextRange)>,
    offset: TextSize,
    prefers_bare_name: PrefersBareName,
) -> NameUsage {
    let range = expression.text_trimmed_range();

    let is_value = is_help_operand(expression) ||
        call_supplied_by(expression).is_some_and(|call| prefers_bare_name(&call));
    let reference = if is_value {
        Reference::Value
    } else {
        Reference::Call
    };

    let arguments = match reference {
        Reference::Call => arguments_status(expression),
        Reference::Value => ArgumentsStatus::Absent,
    };

    let (text, name_range) = name.unwrap_or_else(|| (String::new(), TextRange::empty(range.end())));

    // An unclosed backquoted name after `pkg::` or `foo$` ends past the
    // expression, which Air ends at the operator.
    let end = range.end().max(name_range.end());

    NameUsage {
        text,
        range: name_range,
        reference,
        arguments,
        cursor_at_end: offset == end,
    }
}

/// The reference a name would make at the empty position after `last`.
fn position_reference(
    last: Option<&RSyntaxToken>,
    prefers_bare_name: PrefersBareName,
) -> Reference {
    let Some(last) = last else {
        return Reference::Call;
    };

    if last.kind() == RSyntaxKind::WAT {
        return Reference::Value;
    }

    let call = match last.kind() {
        RSyntaxKind::L_PAREN | RSyntaxKind::COMMA => {
            last.parent().and_then(|parent| match parent.kind() {
                // Parentheses pass their value through, as in `debug((|))`.
                RSyntaxKind::R_PARENTHESIZED_EXPRESSION => call_supplied_by(&parent),
                _ => call_of_arguments(&parent),
            })
        },
        RSyntaxKind::EQUAL => last
            .parent()
            .filter(|clause| clause.kind() == RSyntaxKind::R_ARGUMENT_NAME_CLAUSE)
            .and_then(|clause| clause.parent())
            .and_then(|argument| call_of_argument(&argument)),
        _ => None,
    };

    match call {
        Some(call) if prefers_bare_name(&call) => Reference::Value,
        _ => Reference::Call,
    }
}

/// Whether `expression` is the operand of `?`, as in `?foo` or `method?foo`.
fn is_help_operand(expression: &RSyntaxNode) -> bool {
    let Some(parent) = expression.parent() else {
        return false;
    };
    if !matches!(
        parent.kind(),
        RSyntaxKind::R_UNARY_EXPRESSION | RSyntaxKind::R_BINARY_EXPRESSION
    ) {
        return false;
    }
    parent
        .children_with_tokens()
        .filter_map(|child| child.into_token())
        .any(|token| token.kind() == RSyntaxKind::WAT)
}

/// The call that `expression` itself supplies an argument of, as `foo` does in
/// `debug(foo)`, `debug(fun = foo)` or `debug((foo))`. Parentheses pass their
/// value through, but a call does not. In `debug(g(foo))`, `foo` is an
/// argument of `g`.
fn call_supplied_by(expression: &RSyntaxNode) -> Option<RCall> {
    let mut value = expression.clone();
    while let Some(parent) = value.parent() &&
        parent.kind() == RSyntaxKind::R_PARENTHESIZED_EXPRESSION
    {
        value = parent;
    }

    let argument = value.parent()?;
    if argument.kind() != RSyntaxKind::R_ARGUMENT {
        return None;
    }
    call_of_argument(&argument)
}

/// The call of an `R_ARGUMENT` node.
fn call_of_argument(argument: &RSyntaxNode) -> Option<RCall> {
    call_of_arguments(&argument.parent()?)
}

/// The call of `R_CALL_ARGUMENTS` or of its `R_ARGUMENT_LIST`.
fn call_of_arguments(node: &RSyntaxNode) -> Option<RCall> {
    let arguments = match node.kind() {
        RSyntaxKind::R_ARGUMENT_LIST => node.parent()?,
        _ => node.clone(),
    };
    if arguments.kind() != RSyntaxKind::R_CALL_ARGUMENTS {
        return None;
    }
    RCall::cast(arguments.parent()?)
}

/// - `foo()`: [ArgumentsStatus::Empty]
/// - `foo( )` or `foo(x)`: [ArgumentsStatus::Nonempty]
/// - `foo` or `foo(`: [ArgumentsStatus::Absent]
fn arguments_status(expression: &RSyntaxNode) -> ArgumentsStatus {
    let Some(call) = expression.parent().and_then(RCall::cast) else {
        return ArgumentsStatus::Absent;
    };
    let is_callee = call
        .function()
        .is_ok_and(|function| function.syntax() == expression);
    if !is_callee {
        return ArgumentsStatus::Absent;
    }

    let Ok(arguments) = call.arguments() else {
        return ArgumentsStatus::Absent;
    };
    delimited_status(arguments.l_paren_token(), arguments.r_paren_token())
}

/// The arguments the empty name at `offset` would take from a parenthesized
/// expression right after it. Air parses `()` alone, as in `|()`, as a
/// parenthesized expression with a missing body, not as arguments. Typing a
/// function name there makes it the name's argument list, as at `a|()`, so a
/// function item consumes its `(` rather than inserting `abbreviate($0)` in
/// front of it.
fn position_arguments_status(next: Option<&RSyntaxToken>, offset: TextSize) -> ArgumentsStatus {
    let Some(parenthesized) = next
        .filter(|next| next.kind() == RSyntaxKind::L_PAREN)
        .filter(|next| next.text_trimmed_range().start() == offset)
        .and_then(|next| next.parent())
        .and_then(RParenthesizedExpression::cast)
    else {
        return ArgumentsStatus::Absent;
    };
    delimited_status(parenthesized.l_paren_token(), parenthesized.r_paren_token())
}

/// - `()`: [ArgumentsStatus::Empty]
/// - `( )` or `(x)`: [ArgumentsStatus::Nonempty]
/// - `(`: [ArgumentsStatus::Absent]
fn delimited_status(
    open: SyntaxResult<RSyntaxToken>,
    close: SyntaxResult<RSyntaxToken>,
) -> ArgumentsStatus {
    let (Ok(open), Ok(close)) = (open, close) else {
        return ArgumentsStatus::Absent;
    };

    if open.text_trimmed_range().end() == close.text_trimmed_range().start() {
        ArgumentsStatus::Empty
    } else {
        ArgumentsStatus::Nonempty
    }
}
