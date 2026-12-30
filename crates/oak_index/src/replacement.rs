//! Which expressions an assignment modifies and which getters and setters
//! it calls.

use aether_syntax::AnyRExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use oak_core::call::piped_call;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::is_dots_symbol;
use oak_core::syntax_ext::is_pipe_placeholder;
use oak_core::syntax_ext::modified_expression;
use oak_core::syntax_ext::Pipe;
use oak_core::syntax_ext::RBinaryExpressionExt;
use oak_core::syntax_ext::RCallExt;

use crate::builder::call_head;

/// Whether an assignment that modifies `h(x, ...)` calls the getter `h()`, the
/// setter `h<-`, both or neither.
///
/// R replaces the first operand with the value being modified and drops its
/// name, so `h(width = x)[1] <- v` calls the getter with a positional argument.
/// The setter also gets `value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replacement {
    /// Only `h<-`, as in `h(x) <- v`.
    Setter,
    /// `h()` and then `h<-`, as in `h(x)[1] <- v` and `names(h(x)) <- v`. R
    /// needs the result of `h()` to modify a part of it.
    GetterAndSetter,
    /// Neither, as in `h(...)[1] <- v`. The interpreter fails on the `...` before
    /// it calls `h()`, because an assignment can't modify `...`.
    ///
    /// Compiled code can run both. In `h(..., width = 9)[1] <- v`, `h()` then gets
    /// `width`, which we miss.
    Fails,
    /// Any of the above, or an ordinary call of `h()`. In `` `<-`(h(x), v) ``,
    /// the operator is called by name, and `<-` can also be a function that
    /// evaluates its arguments.
    ///
    /// R parses `h(x) <- v` as the same call, so such a function would change
    /// its meaning too. We don't account for that.
    Possible,
}

/// How an assignment modifies the result of `call`. `None` for an ordinary
/// call. In `x[h(1)] <- v`, `h(1)` only computes the index, so it is an ordinary
/// call. See [`is_modified()`] for the assignment forms this recognizes.
pub fn replacement(call: &RCall) -> Option<Replacement> {
    let call = AnyRExpression::from(call.clone());
    let modification = modification(&call, Reach::AnyPart)?;
    if modification.is_operator_called_by_name {
        return Some(Replacement::Possible);
    }
    Some(match assignment_target_root(&call) {
        Some(root) if is_dots_symbol(&root) => Replacement::Fails,
        _ if modification.is_whole_target => Replacement::Setter,
        _ => Replacement::GetterAndSetter,
    })
}

/// Whether `expr` is the assignment target or an expression the target
/// modifies. In `x[i] <- v`, this is true for `x[i]` and `x`, but false for
/// `i`. The same holds for `` `<-`(x[i], v) ``.
///
/// Follow the first operand as R supplies it, which a pipe can write elsewhere.
/// `h(x) |> names() <- v` modifies `h(x)`, and `z |> f(h(x), i = _) <- v` does
/// too. `h(x) |> f(z, i = _) <- v` modifies `z`.
///
/// This recognizes the assignment operators by name, as the scan does. It misses
/// other names for them, such as `` set <- `<-` ``, functions that assign to
/// their argument, and targets that need an unusual replacement function, such
/// as `(<-` for `(h(x)) <- v`.
pub fn is_modified(expr: &AnyRExpression) -> bool {
    modification(expr, Reach::AnyPart).is_some()
}

/// Whether an assignment can skip the getter or drop the name of the
/// argument at `index`. Count arguments in call order, including any pipe
/// input Oak can place, before expanding `...`.
///
/// In `h(x, FUN = f) <- v`, R calls only the setter. In
/// `h(FUN = f, x)[1] <- v`, R calls `h()` without the name `FUN`.
///
/// Only the first argument can lose its name. For later arguments, checking
/// whether the call is the whole target avoids walking up the chain for
/// each `FUN` in `h(h(x, FUN = f), FUN = f) <- v`.
pub(crate) fn may_lose_argument(call: &RCall, index: usize) -> bool {
    let reach = match index {
        0 => Reach::AnyPart,
        _ => Reach::WholeTarget,
    };
    modification(&AnyRExpression::from(call.clone()), reach).is_some()
}

/// How far to follow the first operand through an assignment target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// `h(x) <- v` and `h(x)[1] <- v`.
    AnyPart,
    /// Only `h(x) <- v`.
    WholeTarget,
}

struct Modification {
    /// For `h(x)`, true in `h(x) <- v` and false in `h(x)[1] <- v`.
    is_whole_target: bool,
    /// Whether the assignment is a call such as `` `<-`(x, v) ``.
    is_operator_called_by_name: bool,
}

fn modification(expr: &AnyRExpression, reach: Reach) -> Option<Modification> {
    let mut target = expr.clone();
    let mut is_whole_target = true;
    loop {
        // An assignment to `modified` also modifies `target`, its first operand.
        let modified = match enclosing_expression(&target)? {
            AnyRExpression::RBinaryExpression(binary) if binary.is_assignment() => {
                return (binary.assignment_target()? == target).then_some(Modification {
                    is_whole_target,
                    is_operator_called_by_name: false,
                });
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
                if piped_call(&binary).is_some() {
                    if reach == Reach::WholeTarget && !is_operator_call(&stage) {
                        return None;
                    }
                    if modified_expression(&binary.into())?? != target {
                        return None;
                    }
                } else if let Some(placeholder) = placeholder(&stage) {
                    target = placeholder;
                    continue;
                }
                stage
            },
            outer => {
                // For `WholeTarget`, only an assignment operator qualifies
                // here. Searching for `_` first can scan the same subtree
                // at each level of nested pipes and take quadratic time.
                if reach == Reach::WholeTarget && !is_operator_call(&outer) {
                    return None;
                }
                // Skip later arguments before searching a pipe stage for `_`.
                // Repeating that search for every argument would take
                // quadratic time.
                if let AnyRExpression::RCall(call) = &outer {
                    let first = call.arguments().ok()?.items().iter().next()?.ok()?;
                    if first.value()? != target {
                        return None;
                    }
                }
                let has_other_operand = matches!(&outer, AnyRExpression::RCall(call)
                    if call.pipe() == Some(Pipe::Native) && placeholder(&outer).is_none());
                if has_other_operand || modified_expression(&outer)?? != target {
                    return None;
                }
                outer
            },
        };
        if is_operator_call(&modified) {
            return Some(Modification {
                is_whole_target,
                is_operator_called_by_name: true,
            });
        }
        if reach == Reach::WholeTarget {
            return None;
        }
        target = modified;
        is_whole_target = false;
    }
}

/// Check the operator's name, not its binding. A user-defined `` `<-`() ``
/// counts too.
fn is_operator_call(expr: &AnyRExpression) -> bool {
    matches!(expr, AnyRExpression::RCall(call)
        if call_head(call).assignment_operator().is_some())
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
        let both = Some(Replacement::GetterAndSetter);
        let possible = Some(Replacement::Possible);
        for (code, expected) in [
            ("h(x) <- 1", Some(Replacement::Setter)),
            ("1 -> h(x[1], ...)", Some(Replacement::Setter)),
            ("h(x)[1] <- 1", both),
            ("h(x, ...)$a <- 1", both),
            ("names(h(x)) <- 1", both),
            ("1 ->> f(g(h(x))$a, 2)[[1]]", both),
            ("h(...) <- 1", Some(Replacement::Fails)),
            ("h(names(`...`)[1])[1] <- 1", Some(Replacement::Fails)),
            ("... |> h() |> names() <- 1", Some(Replacement::Fails)),
            ("x |> h(...) |> names() <- 1", both),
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
            ("h(x) |> names() <- 1", both),
            ("1 -> h(x) |> names()", both),
            ("h(x) |> _[1] <- 1", both),
            ("h(x) |> _$a[1] <- 1", both),
            ("h(x) |> f(y = _, 2) <- 1", both),
            ("h(x) |> f(y = _$a, 2) <- 1", both),
            ("h(x) |> f() |> g() <- 1", both),
            ("f(h(x) |> g()) <- 1", both),
            ("z |> f(h(x), y = _) <- 1", both),
            ("x |> h() <- 1", Some(Replacement::Setter)),
            ("x |> h() |> names() <- 1", both),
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

    /// Each row gives the expected result for the first argument of `h()`
    /// and for every later argument, even if the call omits them.
    #[test]
    fn test_may_lose_argument() {
        for (code, first, later) in [
            ("h(x)", false, false),
            ("h(x) <- 1", true, true),
            ("h(x)[1] <- 1", true, false),
            ("f(h(x)) <- 1", true, false),
            ("x[h(1)] <- 1", false, false),
            ("`<-`(h(x), 1)", true, true),
            ("base::`<-`(h(x), 1)", true, true),
            ("'<-'(h(x)[1], 1)", true, false),
            ("`<-`(x, h(1))", false, false),
            ("`<-`(`<-`(h(x), 1), 2)", true, true),
            // The input can supply the assignment target, part of the
            // target or the value being assigned.
            ("x |> h() <- 1", true, true),
            ("h(x) |> f() <- 1", true, false),
            ("h(x) |> f(y, a = _) <- 1", false, false),
            ("h(x) |> f(a = _, y) <- 1", true, false),
            ("h(x) |> _[1] <- 1", true, false),
            ("h(x) |> _$a", false, false),
            ("x |> f(h(x), a = _) <- 1", true, false),
            ("h(x) |> base::`<-`(1)", true, true),
            ("h(x) |> base::`<-`(x = _, 1)", true, true),
            ("h(x) |> base::`<-`(y, value = _)", false, false),
            ("h(x) |> _[1] |> base::`<-`(1)", true, false),
            ("x |> base::`<-`(h(x), value = _)", true, true),
            // Even when R rejects a native pipe, `modification()` can
            // follow `_` or treat the input as the first operand.
            // It stops at `%>%`.
            ("h(x) |> `<-`(1)", true, true),
            ("h(x) |> `<-`(_, 1)", true, true),
            ("h(x) |> f(_) <- 1", true, false),
            ("h(x) |> f(`<-`(_, 1))", true, true),
            ("h(x) |> f(y, `<-`(_, 1))", true, true),
            ("h(x) |> f(`<-`(_[1], 1))", true, false),
            ("h(x) |> f(`<-`(y, _))", false, false),
            ("h(x) |> (f)", false, false),
            ("h(x) |> function(y) y", false, false),
            ("h(x) %>% base::`<-`(1)", false, false),
        ] {
            let call = parse(code, RParserOptions::default())
                .tree()
                .syntax()
                .descendants()
                .filter_map(RCall::cast)
                .find(|call| call.syntax().text_trimmed().to_string().starts_with("h("))
                .unwrap();
            let answers = [0, 1, 2].map(|index| may_lose_argument(&call, index));
            assert_eq!((code, answers), (code, [first, later, later]));
        }
    }

    #[test]
    fn test_is_modified() {
        for (code, expected) in [
            ("size <- 1", true),
            ("size[1] <- 1", true),
            ("1 ->> names(size)$a", true),
            ("size |> names() <- 1", true),
            ("size |> _[1] <<- 1", true),
            ("size |> f(x, y = _) <- 1", false),
            ("x |> f(size, y = _) <- 1", true),
            ("`<-`(size, 1)", true),
            ("`<<-`(size[1], 1)", true),
            ("'<-'(names(size), 1)", true),
            ("base::`<-`(size[1], 1)", true),
            ("size |> `<-`(1)", true),
            ("x[size] <- 1", false),
            ("x |> _[size] <- 1", false),
            ("x |> f(size) <- 1", false),
            ("x |> f(1, size, y = _) <- 1", false),
            ("x |> names(size) |> f(1, y = _) <- 1", false),
            ("x |> f(names(size), y = _) <- 1", true),
            ("x |> f(1, _[size]) <- 1", false),
            ("x <- size", false),
            ("x <- size[1]", false),
            ("`<-`(x[size], 1)", false),
            ("`<-`(x, size)", false),
            ("`names<-`(size, 1)", false),
            ("assign(size, 1)", false),
            ("size %<>% f()", false),
            ("size + 1", false),
            ("size", false),
        ] {
            let expr = parse(code, RParserOptions::default())
                .tree()
                .syntax()
                .descendants()
                .filter_map(AnyRExpression::cast)
                .find(|expr| expr.syntax().text_trimmed() == "size")
                .unwrap();
            assert_eq!((code, is_modified(&expr)), (code, expected));
        }
    }
}
