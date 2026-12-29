//! The calls that magrittr makes from the code on the right of `%>%`.
//!
//! Everything here is syntax. It describes what magrittr's operator does, not
//! whether a `%>%` is magrittr's. Look the operator up at
//! [`PipeStage::operator()`] before using a stage.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::call::has_right_edge;
use oak_core::call::head_name;
use oak_core::syntax_ext::is_assignment_target;
use oak_core::syntax_ext::is_dot_symbol;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;

/// The name that a `%>%` looks up.
pub const PIPE: &str = "%>%";

/// The operators that magrittr recognizes by spelling in the left operand of
/// the pipe it runs, without looking them up.
const CHAIN_OPERATORS: &[&str] = &[PIPE, "%<>%", "%T>%", "%$%"];

/// The operator token if `binary` is the last link of an uninterrupted
/// chain of `%>%`. Oak records a function lookup only at that link because
/// magrittr reads the earlier links as code.
///
/// Parentheses and other operators end the chain for this lookup. In
/// `x %>% f() %T>% g()`, Oak records a use of `%>%` even if magrittr's
/// `%T>%` consumes it as code. Conversely, a local `%>%` that evaluates its
/// left operand can cause lookups at links Oak doesn't record.
///
/// A pipe that is the whole assignment target ends the chain without
/// contributing a link. In `x %>% f() %>% g() <- v`, R calls `%>%` for
/// `x %>% f()`, then `%>%<-` for `g()` and again for `f()`.
pub fn looked_up_pipe(binary: &RBinaryExpression) -> Option<RSyntaxToken> {
    if !is_link(binary) || next_link(binary).is_some() {
        return None;
    }
    binary.operator().ok()
}

/// Whether `binary` is a link in a `%>%` chain, even if magrittr reads
/// it as code without looking up the operator.
fn is_link(binary: &RBinaryExpression) -> bool {
    binary.pipe() == Some(Pipe::Magrittr) && !is_assignment_target(binary.syntax())
}

/// The `%>%` whose left operand is `binary`.
fn next_link(binary: &RBinaryExpression) -> Option<RBinaryExpression> {
    let parent = binary.syntax().parent().and_then(RBinaryExpression::cast)?;
    let continues = is_link(&parent) &&
        parent
            .left()
            .is_ok_and(|left| left.syntax() == binary.syntax());
    continues.then_some(parent)
}

/// A call written directly on the right of `%>%`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeStage {
    chain: RBinaryExpression,
    insertion: Insertion,
}

/// Where the `.` that stands for the input goes in the call magrittr makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insertion {
    /// magrittr adds an unnamed `.` before the written arguments: `h(y)`
    /// becomes `h(., y)`.
    PrependDot,
    /// An argument's entire value is `.` or `!!!.`, so magrittr leaves the
    /// arguments as written. A nested dot, as in `h(g(.))`, doesn't count.
    AsWritten,
}

impl PipeStage {
    /// The stage that `call` is, or `None` if any of these holds:
    ///
    /// - The call isn't directly on the right of `%>%`. In `x %>% { h(3) }` and
    ///   `x %>% f(h(3))`, `h()` is an ordinary call.
    /// - The pipe is a whole assignment target. `x %>% h(3) <- v` passes
    ///   `h(3)` to `%>%<-` as written.
    /// - Its head isn't an identifier, a string or a namespace access, as
    ///   in `(f)(3)` and `obj$f(3)`. Oak also excludes a head that names
    ///   `(`, as in `` `(`(f) ``.
    /// - The chain starts with `.`, as in `. %>% h(3)`. This makes a function
    ///   instead of calling `h()`.
    /// - The left operand is missing or incomplete at the pipe, as in
    ///   `x <- %>% h(3)`, or Oak can't follow the chain to its first input.
    /// - The call has no argument list.
    pub fn of_call(call: &RCall) -> Option<Self> {
        if call.pipe() != Some(Pipe::Magrittr) || !has_supported_head(call) {
            return None;
        }
        let link = RBinaryExpression::cast(call.syntax().parent()?).filter(is_link)?;
        let input = link.left().ok()?;
        if !has_right_edge(&input) || is_dot_symbol(&first_input(input)?) {
            return None;
        }

        let written = call.arguments().ok()?.items();
        let has_dot = written
            .iter()
            .flatten()
            .filter_map(|argument| argument.value())
            .any(|value| is_dot_symbol(&value) || is_spliced_dot(&value));
        let insertion = match has_dot {
            true => Insertion::AsWritten,
            false => Insertion::PrependDot,
        };

        let mut chain = link;
        while let Some(next) = next_link(&chain) {
            chain = next;
        }
        Some(Self { chain, insertion })
    }

    /// The operator to look up ([`looked_up_pipe()`]) with its operands. Its
    /// left operand contains the call unless the call is the last stage.
    pub fn operator(&self) -> &RBinaryExpression {
        &self.chain
    }

    pub fn insertion(&self) -> Insertion {
        self.insertion
    }
}

fn has_supported_head(call: &RCall) -> bool {
    let is_name = matches!(
        call.function(),
        Ok(AnyRExpression::RIdentifier(_) |
            AnyRExpression::RNamespaceExpression(_) |
            AnyRExpression::AnyRValue(AnyRValue::RStringValue(_)))
    );
    is_name && head_name(call).as_deref() != Some("(")
}

/// The expression at the start of the chain that ends in `input`. `None` when
/// an operand is missing on the way.
fn first_input(mut input: AnyRExpression) -> Option<AnyRExpression> {
    while let AnyRExpression::RBinaryExpression(binary) = &input {
        let operator = binary.operator().ok()?;
        if !CHAIN_OPERATORS.contains(&operator.text_trimmed()) {
            break;
        }
        input = binary.left().ok()?;
    }
    Some(input)
}

/// magrittr treats `!!!.` like `.` when deciding whether to prepend an
/// argument. This is a syntactic check, independent of whether the callee
/// splices its arguments.
fn is_spliced_dot(expr: &AnyRExpression) -> bool {
    let mut operand = expr.clone();
    for _ in 0..3 {
        let AnyRExpression::RUnaryExpression(unary) = &operand else {
            return false;
        };
        if !unary
            .operator()
            .is_ok_and(|operator| operator.kind() == RSyntaxKind::BANG)
        {
            return false;
        }
        let Ok(argument) = unary.argument() else {
            return false;
        };
        operand = argument;
    }
    is_dot_symbol(&operand)
}
