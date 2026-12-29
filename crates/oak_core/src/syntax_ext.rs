use aether_syntax::AnyRExpression;
use aether_syntax::AnyRSelector;
use aether_syntax::AnyRStatement;
use aether_syntax::RArgument;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RFunctionDefinition;
use aether_syntax::RIdentifier;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextSize;
use biome_rowan::TokenAtOffset;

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
    /// The value expression of the argument at `position`, counting in call
    /// order. `None` when there's no argument there or it has no value.
    fn argument_value(&self, position: usize) -> Option<AnyRExpression>;

    /// The pipe whose right-hand side is this call, if any.
    fn pipe(&self) -> Option<Pipe>;

    /// Whether this call is directly on the right of `|>` or `%>%`,
    /// regardless of any placeholder arguments.
    fn is_piped(&self) -> bool {
        self.pipe().is_some()
    }

    /// Every `...` whose contents R passes to this call if it calls a closure.
    /// These are the values of the arguments that
    /// [`RArgumentExt::expands_dots()`] recognizes and the input of a native
    /// pipe, as in `... |> f()` and `... |> f(x = _)`.
    fn spliced_dots(&self) -> Vec<AnyRExpression>;
}

impl RCallExt for RCall {
    fn argument_value(&self, position: usize) -> Option<AnyRExpression> {
        self.arguments()
            .ok()?
            .items()
            .iter()
            .nth(position)?
            .ok()?
            .value()
    }

    fn pipe(&self) -> Option<Pipe> {
        let binary = RBinaryExpression::cast(self.syntax().parent()?)?;
        let pipe = binary.pipe()?;
        (binary.right().ok()?.syntax() == self.syntax()).then_some(pipe)
    }

    fn spliced_dots(&self) -> Vec<AnyRExpression> {
        let written = self
            .arguments()
            .ok()
            .into_iter()
            .flat_map(|arguments| arguments.items().iter())
            .filter_map(|argument| argument.ok()?.value());
        // The placeholder `_` isn't a dots symbol itself, so the input counts
        // once.
        native_pipe_input(self)
            .into_iter()
            .chain(written)
            .filter(is_dots_symbol)
            .collect()
    }
}

pub trait RArgumentExt {
    /// Whether R expands this argument into the contents of `...` when
    /// calling a closure. R ignores the name on `...` during argument
    /// matching, so `f(x = ...)` and `f(...)` supply the same arguments.
    /// R parses `... |> f(x = _)` as `f(x = ...)`. In `... |> f()`, the
    /// pipe also forwards `...`, but `f()` has no argument node to check.
    ///
    /// This holds for every spelling that R reads as the symbol, including
    /// `` `...` `` and `` `\x2e..` ``, but not for the string `"..."`.
    fn expands_dots(&self) -> bool;
}

impl RArgumentExt for RArgument {
    fn expands_dots(&self) -> bool {
        let Some(value) = self.value() else {
            return false;
        };
        match &value {
            value if is_pipe_placeholder(value) => {
                // The argument is in a list, which is in the parentheses of the
                // call.
                let call = self.syntax().ancestors().nth(3).and_then(RCall::cast);
                call.and_then(|call| native_pipe_input(&call))
                    .is_some_and(|input| is_dots_symbol(&input))
            },
            _ => is_dots_symbol(&value),
        }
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
    match expr {
        AnyRExpression::RDots(_) => true,
        AnyRExpression::RIdentifier(identifier) => {
            let name = identifier.name_text();
            // Backticks allow the escapes of a string except `\u` and `\U`,
            // which R rejects there. An unescaped `"` makes the decoding fail,
            // but `...` has none.
            name == "..." ||
                name.contains('\\') &&
                    decode_string(&format!("\"{name}\"")).as_deref() == Some("...")
        },
        _ => false,
    }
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

/// The root expression an assignment target modifies, such as `x` in `x$a`,
/// `x@a`, `x[[i]]` or `names(x)[2]`. Plain targets are returned unchanged.
/// R evaluates `names(x) <- v` as `` x <- `names<-`(x, value = v) ``, so a
/// replacement call modifies the root of its first argument. Returns `None`
/// if a required child expression or first argument is missing.
///
/// The root is returned as written. Callers decide whether it names a
/// binding, as an identifier or a string does.
pub fn assignment_target_root(target: &AnyRExpression) -> Option<AnyRExpression> {
    match modified_expression(target) {
        Some(modified) => assignment_target_root(&modified?),
        None => Some(target.clone()),
    }
}

/// The expression that a complex assignment `target` modifies, one step
/// towards the root: `names(x)` for `names(x)[2]`. `None` for a plain target,
/// and `Some(None)` when that expression is missing.
pub fn modified_expression(target: &AnyRExpression) -> Option<Option<AnyRExpression>> {
    match target {
        AnyRExpression::RSubset(subset) => Some(subset.function().ok()),
        AnyRExpression::RSubset2(subset) => Some(subset.function().ok()),
        AnyRExpression::RExtractExpression(extract) => Some(extract.left().ok()),
        AnyRExpression::RCall(call) => Some(call.argument_value(0)),
        _ => None,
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

    /// Only arguments written in `h()` have entries, so `... |> h(w = 2)`
    /// has one entry for `w = 2` and none for the pipe input.
    #[test]
    fn arguments_that_expand_dots() {
        for (code, expected) in [
            ("h(...)", vec![true]),
            ("h(1, junk = ...)", vec![false, true]),
            ("h(`...`)", vec![true]),
            (r"h(junk = `\x2e..`)", vec![true]),
            ("x |> h(...)", vec![true]),
            ("h(..., 1, ...)", vec![true, false, true]),
            ("... |> h(junk = _)", vec![true]),
            ("... |> h(junk = _, 1)", vec![true, false]),
            (r"`\x2e..` |> h(junk = _)", vec![true]),
            ("... |> h(w = 2)", vec![false]),
            ("... |> h(junk = `_`)", vec![false]),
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
            let call = parse_single_expr(code)
                .syntax()
                .descendants()
                .filter_map(RCall::cast)
                .find(|call| call.syntax().text_trimmed().to_string().starts_with("h("))
                .unwrap();
            let found: Vec<bool> = call
                .arguments()
                .unwrap()
                .items()
                .iter()
                .map(|item| item.unwrap().expands_dots())
                .collect();
            assert_eq!((code, found), (code, expected));
        }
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
            ("h((...), '...', g(...), ..1)", vec![]),
        ] {
            let call = parse_single_expr(code)
                .syntax()
                .descendants()
                .filter_map(RCall::cast)
                .find(|call| call.syntax().text_trimmed().to_string().starts_with("h("))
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
