use crate::value::Value;

/// Coerce each element straight to the highest storage type, as R does.
/// Coercing step by step would differ: in `c(1, 100000L, "a")`, R converts
/// `100000L` to `"100000"`, while passing through the double `1e5` first
/// gives no value (see [`Value::coerce_up()`]).
pub(crate) fn concatenate(elements: Vec<Value>) -> Option<Value> {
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
