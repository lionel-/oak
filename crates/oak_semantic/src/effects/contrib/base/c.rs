use aether_syntax::RCall;

use crate::effects::value_eval::within_budget;
use crate::effects::BoundArguments;
use crate::effects::CallContext;
use crate::effects::Formals;
use crate::effects::ValueHandler;
use crate::value::Value;

/// Evaluate `c()` for unnamed character or logical vectors, with `NULL`
/// elements ignored. All non-`NULL` elements must have the same kind because
/// static evaluation does not model R's coercions.
///
/// Reject named elements conservatively because [`Value`] cannot represent
/// a `names` attribute.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CHandler;

impl ValueHandler for CHandler {
    fn evaluate(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<Value> {
        let formals: Formals = &["...", "recursive", "use.names"];
        let bound = BoundArguments::new(call, formals)?;

        let mut out = Value::Null;

        for argument in bound.arguments() {
            // An empty argument such as `c("a", )` or `c("a", recursive = )`
            // is an error in R.
            let value = argument.value?;

            match argument.formal {
                // Neither option changes unnamed atomic elements. Require a
                // single logical value rather than guess R's handling of `NA`
                // or other unsupported option values.
                Some("recursive" | "use.names") => {
                    ctx.resolve_static_bool(value)?;
                },
                _ => {
                    if argument.name.is_some() {
                        return None;
                    }
                    let element = ctx.resolve_static_value(value)?;
                    out = concatenate(out, element)?;
                    if !within_budget(&out) {
                        return None;
                    }
                },
            }
        }

        Some(out)
    }
}

fn concatenate(out: Value, element: Value) -> Option<Value> {
    match (out, element) {
        (out, Value::Null) => Some(out),
        (Value::Null, element) => Some(element),
        (Value::Character(mut out), Value::Character(element)) => {
            out.extend(element);
            Some(Value::Character(out))
        },
        (Value::Logical(mut out), Value::Logical(element)) => {
            out.extend(element);
            Some(Value::Logical(out))
        },
        (Value::Character(_), Value::Logical(_)) | (Value::Logical(_), Value::Character(_)) => None,
    }
}
