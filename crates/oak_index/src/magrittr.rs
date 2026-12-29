//! The calls that magrittr makes from the code on the right of `%>%`.
//!
//! Everything here is syntax. It describes what magrittr's operator does, not
//! whether a `%>%` is magrittr's. Look the operator up at
//! [`PipeStage::operator()`] before using a stage.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgumentList;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextSize;
use oak_core::call::has_right_edge;
use oak_core::call::head_name;
use oak_core::syntax_ext::is_assignment_target;
use oak_core::syntax_ext::is_dot_symbol;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;

/// The name that a `%>%` looks up.
const PIPE: &str = "%>%";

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
    written: RArgumentList,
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
    ///   instead of calling `h()`. Oak follows only infix pipes to the start,
    ///   so it treats `h(3)` in `` `%>%`(., f()) %>% h(3) `` as a stage
    ///   even though that chain also makes a function.
    /// - A left operand is missing or incomplete at its right edge, as in
    ///   `x <- %>% h(3)` and `x <- %>% f() %>% h(3)`.
    /// - The call has no argument list.
    pub fn of_call(call: &RCall) -> Option<Self> {
        if call.pipe() != Some(Pipe::Magrittr) || !has_supported_head(call) {
            return None;
        }
        let link = RBinaryExpression::cast(call.syntax().parent()?).filter(is_link)?;
        if is_dot_symbol(&first_input(link.left().ok()?)?) {
            return None;
        }

        let written = call.arguments().ok()?.items();
        let mut chain = link;
        while let Some(next) = next_link(&chain) {
            chain = next;
        }
        Some(Self { chain, written })
    }

    /// The operator to look up ([`looked_up_pipe()`]) with its operands. Its
    /// left operand contains the call unless the call is the last stage.
    pub fn operator(&self) -> &RBinaryExpression {
        &self.chain
    }

    /// Where magrittr puts the input. With `edited_at`, assume the edit
    /// replaces any `.` or `!!!.` argument value touching that offset with
    /// a non-placeholder. For example, completing `.` to `.foo` in `f(.)`
    /// makes magrittr call `f(., .foo)`.
    pub fn insertion(&self, edited_at: Option<TextSize>) -> Insertion {
        let is_edited = |value: &AnyRExpression| {
            let range = value.syntax().text_trimmed_range();
            edited_at.is_some_and(|offset| range.contains_inclusive(offset))
        };
        let has_dot = self
            .written
            .iter()
            .filter_map(|argument| argument.ok()?.value())
            .any(|value| (is_dot_symbol(&value) || is_spliced_dot(&value)) && !is_edited(&value));
        match has_dot {
            true => Insertion::AsWritten,
            false => Insertion::PrependDot,
        }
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

/// The expression at the start of the chain that ends in `input`. Returns
/// `None` if a left operand is missing or incomplete at its right edge, or
/// a binary expression lacks its operator.
fn first_input(mut input: AnyRExpression) -> Option<AnyRExpression> {
    while has_right_edge(&input) {
        let AnyRExpression::RBinaryExpression(binary) = &input else {
            return Some(input);
        };
        let operator = binary.operator().ok()?;
        if !CHAIN_OPERATORS.contains(&operator.text_trimmed()) {
            return Some(input);
        }
        input = binary.left().ok()?;
    }
    None
}

/// magrittr treats `!!!.` like `.` when deciding whether to prepend an
/// argument. This is a syntactic check, independent of whether the callee
/// splices its arguments. Oak recognizes only the operator `!`, not a call by
/// name such as ``!!`!`(.)``, which R parses the same way.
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
