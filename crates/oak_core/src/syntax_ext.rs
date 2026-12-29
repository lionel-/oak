use aether_syntax::AnyRExpression;
use aether_syntax::AnyRSelector;
use aether_syntax::AnyRStatement;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIdentifier;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::TextSize;
use biome_rowan::TokenAtOffset;

use crate::call::evaluated_call;
use crate::call::CallView;
use crate::call::PipeInput;
use crate::string::decode_string;

// Candidates for upstreaming into `aether_syntax`.

pub trait RIdentifierExt {
    /// Return the symbol name, stripping backtick quoting if present.
    ///
    /// Backtick-quoted identifiers like `` `my var` `` are parsed as
    /// `RIdentifier` nodes whose `text_trimmed()` includes the backticks.
    /// The backticks are a quoting mechanism, not part of the symbol name.
    fn name_text(&self) -> String;
}

impl RIdentifierExt for RIdentifier {
    fn name_text(&self) -> String {
        let text = self.syntax().text_trimmed().to_string();
        match text.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
            Some(inner) => inner.to_string(),
            None => text,
        }
    }
}

pub trait AnyRSelectorExt {
    /// Uses [RIdentifierExt::name_text()] and
    /// [aether_syntax::RStringValue::inner_string_text()] to report the name
    /// without backticks or quotes
    ///
    /// Returns [None] for [aether_syntax::AnyRSelector::RDotDotI] and
    /// [aether_syntax::AnyRSelector::RDots], which we don't consider standard
    /// identifiers, and for [aether_syntax::AnyRSelector::RBogusSelector].
    fn identifier_text(&self) -> Option<String>;
}

impl AnyRSelectorExt for AnyRSelector {
    fn identifier_text(&self) -> Option<String> {
        match self {
            AnyRSelector::RIdentifier(node) => Some(node.name_text()),
            AnyRSelector::RStringValue(node) => Some(node.inner_string_text().ok()?.to_string()),
            AnyRSelector::RDots(_) | AnyRSelector::RDotDotI(_) => None,
            AnyRSelector::RBogusSelector(_) => None,
        }
    }
}

pub trait AnyRStatementExt {
    /// The expression of an [aether_syntax::RExpressionStatement].
    ///
    /// Returns [None] for an [aether_syntax::REmptyStatement] (a lone `;`)
    /// and for an expression statement whose expression is missing.
    fn expression(&self) -> Option<AnyRExpression>;
}

impl AnyRStatementExt for AnyRStatement {
    fn expression(&self) -> Option<AnyRExpression> {
        match self {
            AnyRStatement::RExpressionStatement(statement) => statement.expression().ok(),
            AnyRStatement::REmptyStatement(_) => None,
        }
    }
}

/// A pipe operator, by syntax alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    Native,
    Magrittr,
}

pub trait RCallExt {
    /// The value expression of the argument at `position`, counting in the
    /// order R supplies them ([`CallView::arguments()`]), so the input of
    /// `x |> f(y)` is at position 0. `None` when there's no argument there or
    /// it has no value.
    fn argument_value(&self, position: usize) -> Option<AnyRExpression>;

    /// The pipe whose right-hand side is this call, if any.
    fn pipe(&self) -> Option<Pipe>;

    /// Whether this call is directly on the right of `|>` or `%>%`,
    /// regardless of any placeholder arguments.
    fn is_piped(&self) -> bool {
        self.pipe().is_some()
    }

    /// Every `...` whose contents R passes to this call if it calls a closure.
    /// These are the expressions of the arguments that
    /// [`ArgumentView::expands_dots()`] recognizes. They also include an input
    /// that Oak can't place, as in ``... |> `[`(_, 1)``.
    ///
    /// [`ArgumentView::expands_dots()`]: crate::call::ArgumentView::expands_dots
    fn spliced_dots(&self) -> Vec<AnyRExpression>;
}

impl RCallExt for RCall {
    fn argument_value(&self, position: usize) -> Option<AnyRExpression> {
        CallView::from_call(self)
            .arguments()
            .nth(position)?
            .expression()
    }

    fn pipe(&self) -> Option<Pipe> {
        let binary = RBinaryExpression::cast(self.syntax().parent()?)?;
        let pipe = binary.pipe()?;
        (binary.right().ok()?.syntax() == self.syntax()).then_some(pipe)
    }

    fn spliced_dots(&self) -> Vec<AnyRExpression> {
        let view = CallView::from_call(self);
        let unplaced = match view.input() {
            PipeInput::Unplaced => native_pipe_input(self),
            _ => None,
        };
        unplaced
            .into_iter()
            .chain(view.expressions())
            .filter(is_dots_symbol)
            .collect()
    }
}

/// `x` in `x |> f()`.
pub(crate) fn native_pipe_input(call: &RCall) -> Option<AnyRExpression> {
    match call.pipe()? {
        Pipe::Native => RBinaryExpression::cast(call.syntax().parent()?)?
            .left()
            .ok(),
        Pipe::Magrittr => None,
    }
}

/// Whether `expr` is the `_` that stands for the input of a native pipe.
pub fn is_pipe_placeholder(expr: &AnyRExpression) -> bool {
    // Compare the source text, because `_` in backticks is an ordinary name.
    matches!(expr, AnyRExpression::RIdentifier(identifier)
        if identifier.syntax().text_trimmed() == "_")
}

/// Whether R reads `expr` as the symbol `...`, in any spelling.
pub fn is_dots_symbol(expr: &AnyRExpression) -> bool {
    matches!(expr, AnyRExpression::RDots(_)) || is_symbol(expr, "...")
}

/// Whether R reads `expr` as the symbol `.`, in any spelling.
pub fn is_dot_symbol(expr: &AnyRExpression) -> bool {
    is_symbol(expr, ".")
}

/// Whether `expr` is an identifier that R reads as `symbol`, which has no `"`.
fn is_symbol(expr: &AnyRExpression, symbol: &str) -> bool {
    let AnyRExpression::RIdentifier(identifier) = expr else {
        return false;
    };
    let name = identifier.name_text();
    // Backticks allow the escapes of a string except `\u` and `\U`.
    // The string decoder accepts those too, even though R rejects them
    // in backticks. An unescaped `"` makes decoding fail, but `symbol`
    // has none.
    name == symbol ||
        name.contains('\\') && decode_string(&format!("\"{name}\"")).as_deref() == Some(symbol)
}

pub trait RBinaryExpressionExt {
    /// Whether the operator is one of `<-`, `=`, `->`, `<<-` or `->>`, the
    /// operators the semantic index treats as assignments.
    fn is_assignment(&self) -> bool;

    /// Whether the operator is `->` or `->>`, which bind the right operand
    /// to the value on the left.
    fn is_right_assignment(&self) -> bool;

    /// The operand that an assignment writes to.
    fn assignment_target(&self) -> Option<AnyRExpression>;

    fn pipe(&self) -> Option<Pipe>;
}

impl RBinaryExpressionExt for RBinaryExpression {
    fn is_assignment(&self) -> bool {
        self.operator().is_ok_and(|operator| {
            matches!(
                operator.kind(),
                RSyntaxKind::ASSIGN |
                    RSyntaxKind::EQUAL |
                    RSyntaxKind::ASSIGN_RIGHT |
                    RSyntaxKind::SUPER_ASSIGN |
                    RSyntaxKind::SUPER_ASSIGN_RIGHT
            )
        })
    }

    fn is_right_assignment(&self) -> bool {
        self.operator().is_ok_and(|operator| {
            matches!(
                operator.kind(),
                RSyntaxKind::ASSIGN_RIGHT | RSyntaxKind::SUPER_ASSIGN_RIGHT
            )
        })
    }

    fn assignment_target(&self) -> Option<AnyRExpression> {
        if self.is_right_assignment() {
            self.right().ok()
        } else {
            self.left().ok()
        }
    }

    fn pipe(&self) -> Option<Pipe> {
        match self.operator().ok()?.text_trimmed() {
            "|>" => Some(Pipe::Native),
            "%>%" => Some(Pipe::Magrittr),
            _ => None,
        }
    }
}

/// Whether `node` is the whole target of an assignment. R evaluates
/// `f(x) <- v` by calling `` `f<-`() ``, not `f()`, but `names(f(x)) <- v`
/// also calls `f()`.
pub fn is_assignment_target(node: &RSyntaxNode) -> bool {
    node.parent()
        .and_then(RBinaryExpression::cast)
        .filter(|binary| binary.is_assignment())
        .and_then(|assignment| assignment.assignment_target())
        .is_some_and(|target| target.syntax() == node)
}

/// The root expression an assignment target modifies, such as `x` in `x$a`,
/// `x@a`, `x[[i]]` or `names(x)[2]`. Plain targets are returned unchanged.
/// R evaluates `names(x) <- v` as `` x <- `names<-`(x, value = v) ``, so a
/// replacement call modifies the root of its first argument. In
/// `x |> names() <- v`, that argument is `x`. Returns `None` if a required
/// child expression or first argument is missing.
///
/// The root is returned as written. Callers decide whether it names a
/// binding, as an identifier or a string does.
pub fn assignment_target_root(target: &AnyRExpression) -> Option<AnyRExpression> {
    let mut root = target.clone();
    while let Some(modified) = modified_expression(&root) {
        root = modified?;
    }
    Some(root)
}

/// The expression that a complex assignment `target` modifies, one step
/// towards the root: `names(x)` for `names(x)[2]`, and `x` for
/// `x |> names()`. `None` for a plain target, and `Some(None)` when that
/// expression is missing.
pub fn modified_expression(target: &AnyRExpression) -> Option<Option<AnyRExpression>> {
    match target {
        AnyRExpression::RSubset(subset) => Some(subset.function().ok()),
        AnyRExpression::RSubset2(subset) => Some(subset.function().ok()),
        AnyRExpression::RExtractExpression(extract) => Some(extract.left().ok()),
        _ => evaluated_call(target).map(|call| call.argument_value(0)),
    }
}

/// The expression inside any number of parentheses, which R evaluates as the
/// expression itself, so `((x))` gives `x`. A parenthesized expression without
/// a body, as in malformed code, is returned as is.
pub fn strip_parentheses(mut expr: AnyRExpression) -> AnyRExpression {
    while let AnyRExpression::RParenthesizedExpression(paren) = &expr {
        let Ok(body) = paren.body() else {
            break;
        };
        expr = body;
    }
    expr
}

/// Right assignment requires parentheses around the literal: `(function(x) x) -> f`.
pub fn function_literal(expr: AnyRExpression) -> Option<RFunctionDefinition> {
    match strip_parentheses(expr) {
        AnyRExpression::RFunctionDefinition(literal) => Some(literal),
        _ => None,
    }
}

/// The last token that starts before `offset`, ignoring trivia.
///
/// Recognition starts here rather than at the token covering the cursor.
/// Air attaches whitespace, newlines and comments to tokens as trivia, so in
/// `f(1, ` followed by a newline at EOF, the cursor token has only the root
/// as an ancestor. The preceding `,` belongs to the unclosed call and keeps
/// its enclosing syntax available for recognition.
pub fn last_token_before(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    // The right token of a pair starts at `offset`, so it can't qualify, and
    // later tokens start after it. `None` happens for an empty file.
    let mut token = match root.token_at_offset(offset) {
        TokenAtOffset::None => root.last_token()?,
        TokenAtOffset::Single(token) => token,
        TokenAtOffset::Between(left, _) => left,
    };

    loop {
        let range = token.text_trimmed_range();
        if !range.is_empty() && range.start() < offset {
            return Some(token);
        }
        token = token.prev_token()?;
    }
}

/// Includes identifiers, `...`, `..1`, keywords that can prefix longer names
/// (`for` in `format`), and unclosed backquoted names lexed as `ERROR_TOKEN`.
pub fn is_name_token(token: &RSyntaxToken) -> bool {
    use RSyntaxKind::*;

    match token.kind() {
        IDENT | DOTS | DOTDOTI => true,
        FUNCTION_KW | FOR_KW | IN_KW | WHILE_KW | REPEAT_KW | IF_KW | ELSE_KW | NEXT_KW |
        BREAK_KW | TRUE_KW | FALSE_KW | NULL_KW | INF_KW | NAN_KW | NA_LOGICAL_KW |
        NA_INTEGER_KW | NA_DOUBLE_KW | NA_COMPLEX_KW | NA_CHARACTER_KW => true,
        ERROR_TOKEN => token.text_trimmed().starts_with('`'),
        _ => false,
    }
}

/// Whether `offset` is inside or at the end of `token`, the condition for a
/// name token to supply typed text.
pub fn touches(token: &RSyntaxToken, offset: TextSize) -> bool {
    let range = token.text_trimmed_range();
    range.start() < offset && offset <= range.end()
}

/// Whether `offset` lies between the opening and closing delimiters among
/// `node`'s own tokens, as in `R_CALL_ARGUMENTS`, `R_BRACED_STATEMENTS` or
/// the condition of `R_IF_STATEMENT`. A missing closing delimiter, as in
/// `f(x` at the end of a file, leaves the construct open to the end.
///
/// In `f()|` the last token's ancestors include the call, but the cursor is
/// after its closing delimiter and therefore outside the call.
pub fn delimiters_contain(node: &RSyntaxNode, offset: TextSize) -> bool {
    use RSyntaxKind::*;

    let mut tokens = node
        .children_with_tokens()
        .filter_map(|child| child.into_token());

    let Some(open) =
        tokens.find(|token| matches!(token.kind(), L_PAREN | L_BRACK | L_BRACK2 | L_CURLY))
    else {
        return false;
    };
    let close_kind = match open.kind() {
        L_PAREN => R_PAREN,
        L_BRACK => R_BRACK,
        L_BRACK2 => R_BRACK2,
        _ => R_CURLY,
    };

    if offset < open.text_trimmed_range().end() {
        return false;
    }

    match tokens.find(|token| token.kind() == close_kind) {
        Some(close) => offset <= close.text_trimmed_range().start(),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::RParserOptions;
    use aether_syntax::AnyRExpression;
    use aether_syntax::AnyRValue;
    use assert_matches::assert_matches;
    use biome_rowan::AstNodeList;

    use super::*;

    fn parse_single_expr(code: &str) -> AnyRExpression {
        let parsed = aether_parser::parse(code, RParserOptions::default());
        let statement = parsed.tree().statements().iter().next().unwrap();
        statement.expression().unwrap()
    }

    #[test]
    fn identifier_plain() {
        assert_matches!(parse_single_expr("foo"), AnyRExpression::RIdentifier(ident) => {
            assert_eq!(ident.name_text(), "foo");
        });
    }

    #[test]
    fn identifier_backtick_quoted() {
        assert_matches!(parse_single_expr("`my var`"), AnyRExpression::RIdentifier(ident) => {
            assert_eq!(ident.name_text(), "my var");
        });
    }

    #[test]
    fn string_double_quoted() {
        assert_matches!(parse_single_expr("\"hello\""), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "hello");
        });
    }

    #[test]
    fn string_single_quoted() {
        assert_matches!(parse_single_expr("'world'"), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "world");
        });
    }

    #[test]
    fn string_raw() {
        assert_matches!(parse_single_expr("r\"(hello)\""), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "hello");
        });
    }

    #[test]
    fn string_raw_with_dashes_and_brackets() {
        assert_matches!(parse_single_expr("R'--[a)-\"b]--'"), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "a)-\"b");
        });
    }

    #[test]
    fn string_raw_braces() {
        assert_matches!(parse_single_expr("r\"{x}\""), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "x");
        });
    }

    #[test]
    fn string_raw_pipes() {
        assert_matches!(parse_single_expr("r\"-|a|-\""), AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            assert_eq!(s.inner_string_text().unwrap().text(), "a");
        });
    }

    #[test]
    fn dots_spliced_into_a_call() {
        for (code, expected) in [
            ("h(...)", vec!["..."]),
            ("h(..., 1, junk = `...`)", vec!["...", "`...`"]),
            ("... |> h()", vec!["..."]),
            ("... |> h(3, junk = _)", vec!["..."]),
            ("`...` |> h(...)", vec!["`...`", "..."]),
            ("x |> h(...)", vec!["..."]),
            ("... %>% h()", vec![]),
            ("(...) |> h()", vec![]),
            // `spliced_dots()` includes the input even though
            // `CallView::arguments()` doesn't.
            ("... |> `[`(_, 1)", vec!["..."]),
            ("h((...), '...', g(...), ..1)", vec![]),
        ] {
            let call = parse_single_expr(code)
                .syntax()
                .descendants()
                .filter_map(RCall::cast)
                .find(|call| {
                    let text = call.syntax().text_trimmed().to_string();
                    text.starts_with("h(") || text.starts_with("`[`(")
                })
                .unwrap();
            let found: Vec<String> = call
                .spliced_dots()
                .iter()
                .map(|dots| dots.syntax().text_trimmed().to_string())
                .collect();
            let expected: Vec<String> = expected.into_iter().map(String::from).collect();
            assert_eq!((code, found), (code, expected));
        }
    }
}
