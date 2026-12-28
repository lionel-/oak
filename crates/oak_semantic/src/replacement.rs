//! Whether R evaluates a call as part of what an assignment modifies.

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::is_pipe_placeholder;
use oak_core::syntax_ext::modified_expression;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;

use crate::builder::call_head;

/// How sure Oak is that an assignment modifies a call `h(x, ...)`. R then
/// calls `h<-` with an implicit `value` argument. In `h(x)[1] <- v`, it calls
/// `h()` too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replacement {
    /// An assignment modifies the call, as in `h(x) <- v` and `names(h(x)) <- v`.
    Certain,
    /// Possibly an ordinary call. In `` `<-`(h(x), v) ``, the operator is called
    /// by name, and `<-` can also be a function that evaluates its arguments.
    ///
    /// R parses `h(x) <- v` as the same call, so such a function would change
    /// its meaning too. We don't account for that.
    Possible,
}

/// How an assignment modifies the result of `call`. `None` for an ordinary
/// call. In `x[h(1)] <- v`, `h(1)` only computes the index, so it is an ordinary
/// call.
///
/// Follow the first operand as R supplies it, which a pipe can write elsewhere.
/// `h(x) |> names() <- v` modifies `h(x)`, and `z |> f(h(x), i = _) <- v` does
/// too. `h(x) |> f(z, i = _) <- v` modifies `z`.
///
/// This recognizes the assignment operators by name, as the scan does. It misses
/// other names for them, such as `` set <- `<-` ``, functions that assign to
/// their argument, and targets that need an unusual replacement function, such
/// as `(<-` for `(h(x)) <- v`.
pub fn replacement(call: &RCall) -> Option<Replacement> {
    let mut target = AnyRExpression::from(call.clone());
    loop {
        // An assignment to `modified` also modifies `target`, its first operand.
        let modified = match enclosing_expression(&target)? {
            AnyRExpression::RBinaryExpression(binary) if binary.is_assignment() => {
                if binary.assignment_target()? != target {
                    return None;
                }
                return Some(Replacement::Certain);
            },
            AnyRExpression::RBinaryExpression(binary) => {
                if binary.pipe()? != Pipe::Native {
                    return None;
                }
                let stage = binary.right().ok()?;
                if stage == target {
                    target = binary.into();
                    continue;
                }
                if let Some(placeholder) = placeholder(&stage) {
                    target = placeholder;
                    continue;
                }
                stage
            },
            outer => {
                let has_other_operand = matches!(&outer, AnyRExpression::RCall(call)
                    if call.pipe() == Some(Pipe::Native) && placeholder(&outer).is_none());
                if has_other_operand || modified_expression(&outer)?? != target {
                    return None;
                }
                outer
            },
        };
        let is_operator = matches!(&modified, AnyRExpression::RCall(call)
            if call_head(call).assignment_operator().is_some());
        if is_operator {
            return Some(Replacement::Possible);
        }
        target = modified;
    }
}

fn enclosing_expression(expr: &AnyRExpression) -> Option<AnyRExpression> {
    expr.syntax()
        .ancestors()
        .skip(1)
        .find_map(AnyRExpression::cast)
}

/// The `_` that stands for the input of a pipe in the expression to its right,
/// as in `f(y, x = _)`, `f(x = _$a)` and `_$a[1]`.
fn placeholder(stage: &AnyRExpression) -> Option<AnyRExpression> {
    let arguments = match stage {
        AnyRExpression::RCall(call) => call.arguments().ok()?.items(),
        _ => return assignment_target_root(stage).filter(is_pipe_placeholder),
    };
    arguments
        .iter()
        .filter_map(|argument| assignment_target_root(&argument.ok()?.value()?))
        .find(is_pipe_placeholder)
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;

    use super::*;

    #[test]
    fn test_replacement() {
        let certain = Some(Replacement::Certain);
        let possible = Some(Replacement::Possible);
        for (code, expected) in [
            ("h(x) <- 1", certain),
            ("1 -> h(x[1], ...)", certain),
            ("h(x)[1] <- 1", certain),
            ("h(x, ...)$a <- 1", certain),
            ("names(h(x)) <- 1", certain),
            ("1 ->> f(g(h(x))$a, 2)[[1]]", certain),
            ("h(...) <- 1", certain),
            ("h(names(`...`)[1])[1] <- 1", certain),
            ("x[h(1)] <- 1", None),
            ("x[h(...)] <- 1", None),
            ("f(x, h(1)) <- 1", None),
            ("f(, h(1)) <- 1", None),
            ("x <- h(1)", None),
            ("h(1) -> x", None),
            ("h(x <- 1)", None),
            ("f(function() h(1)) <- 1", None),
            // An operator that is called by name.
            ("`<-`(h(x), 1)", possible),
            ("`=`(h(x), 1)", possible),
            ("`<<-`(h(x), 1)", possible),
            ("'<-'(h(x), 1)", possible),
            ("(`<-`)(h(x), 1)", possible),
            ("base::`<-`(h(x), 1)", possible),
            ("`<-`(names(h(x))[1], 1)", possible),
            ("`<-`(h(...), 1)", possible),
            ("`<-`(x, h(1))", None),
            ("`<-`(x[h(1)], 1)", None),
            ("`->`(1, h(x))", None),
            ("`[<-`(h(x), 1)", None),
            ("set(h(x), 1)", None),
            // The first operand of a pipe stage.
            ("h(x) |> names() <- 1", certain),
            ("1 -> h(x) |> names()", certain),
            ("h(x) |> _[1] <- 1", certain),
            ("h(x) |> _$a[1] <- 1", certain),
            ("h(x) |> f(y = _, 2) <- 1", certain),
            ("h(x) |> f(y = _$a, 2) <- 1", certain),
            ("h(x) |> f() |> g() <- 1", certain),
            ("f(h(x) |> g()) <- 1", certain),
            ("z |> f(h(x), y = _) <- 1", certain),
            ("x |> h() <- 1", certain),
            ("x |> h() |> names() <- 1", certain),
            ("h(x) |> `<-`(1)", possible),
            ("h(x) |> base::`<-`(1)", possible),
            ("1 |> `<-`(h(x), value = _)", possible),
            ("h(x) |> f(z, y = _) <- 1", None),
            ("h(x) |> f(z, y = _$a) <- 1", None),
            ("z |> f(h(x)) <- 1", None),
            ("z |> `<-`(h(x))", None),
            ("h(x) |> `<-`(z, value = _)", None),
            ("z[h(x) |> f()] <- 1", None),
            ("z <- h(x) |> f()", None),
            ("h(x) |> f()", None),
            ("h(x) %>% names() <- 1", None),
            // Targets that need an unusual replacement function.
            ("(h(x)) <- 1", None),
            ("h(x) + 1 <- 1", None),
        ] {
            let call = parse(code, RParserOptions::default())
                .tree()
                .syntax()
                .descendants()
                .filter_map(RCall::cast)
                .find(|call| call.syntax().text_trimmed().to_string().starts_with("h("))
                .unwrap();
            assert_eq!((code, replacement(&call)), (code, expected));
        }
    }
}
