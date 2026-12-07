use aether_syntax::RCall;

use crate::effects::BoundArguments;
use crate::effects::CallContext;
use crate::effects::Formals;
use crate::effects::ValueHandler;
use crate::value::Value;
use crate::value_eval::ValueBudget;

/// Evaluate `c()` for unnamed logical, integer, double and character
/// vectors, ignoring `NULL`. Coerce elements to the highest storage type
/// among them in that order. Return no value if double-to-character
/// conversion is unsupported (see [`Value::coerce_up()`]).
///
/// Reject named elements conservatively because [`Value`] cannot represent
/// a `names` attribute.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CHandler;

impl ValueHandler for CHandler {
    fn evaluate(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<Value> {
        let formals: Formals = &["...", "recursive", "use.names"];
        let bound = BoundArguments::new(call, formals)?;

        let mut elements = Vec::new();
        let mut budget = ValueBudget::default();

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
                    if argument.is_named {
                        return None;
                    }
                    let element = ctx.resolve_static_value(value)?;
                    if !budget.add(&element) {
                        return None;
                    }
                    elements.push(element);
                },
            }
        }

        concatenate(elements)
    }
}

/// Coerce each element straight to the highest storage type, as R does.
/// Coercing step by step would differ: in `c(1, 100000L, "a")`, R converts
/// `100000L` to `"100000"`, while passing through the double `1e5` first
/// gives no value (see [`Value::coerce_up()`]).
fn concatenate(elements: Vec<Value>) -> Option<Value> {
    let Some(target) = elements.iter().filter_map(Value::vector_type).max() else {
        return Some(Value::Null);
    };

    let mut out = Value::Null;
    for element in elements {
        if element.vector_type().is_none() {
            continue;
        }
        out = match (out, element.coerce_up(target)?) {
            (Value::Null, element) => element,
            (Value::Logical(mut out), Value::Logical(element)) => {
                out.extend(element);
                Value::Logical(out)
            },
            (Value::Integer(mut out), Value::Integer(element)) => {
                out.extend(element);
                Value::Integer(out)
            },
            (Value::Double(mut out), Value::Double(element)) => {
                out.extend(element);
                Value::Double(out)
            },
            (Value::Character(mut out), Value::Character(element)) => {
                out.extend(element);
                Value::Character(out)
            },
            // Every successful coercion has storage type `target`.
            _ => return None,
        };
    }
    Some(out)
}
