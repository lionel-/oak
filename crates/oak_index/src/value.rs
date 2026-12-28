/// Exact R values representable by static evaluation, without attributes.
/// A `None` element represents `NA` of the vector's storage type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    Null,
    Logical(Vec<Option<bool>>),
    Integer(Vec<Option<i32>>),
    Double(Vec<Option<Double>>),
    Character(Vec<Option<String>>),
}

/// A double other than `NA_real_`, which is a `None` element, with bitwise
/// equality and hashing for [`Value`]. It can be `NaN`, for which R's
/// `is.na()` is also `TRUE`. All `NaN` payloads are canonicalized and
/// compare equal. Positive and negative zero remain distinct because
/// division by them gives infinities with different signs in R.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Double(u64);

impl Double {
    pub fn new(value: f64) -> Double {
        if value.is_nan() {
            Double(f64::NAN.to_bits())
        } else {
            Double(value.to_bits())
        }
    }

    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

/// Vector storage types ordered so that `max()` selects the result type
/// for `c()` coercion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum VectorType {
    Logical,
    Integer,
    Double,
    Character,
}

impl Value {
    /// Return a character vector only if all its elements are non-missing.
    /// Return `None` for other storage types, including `NULL`, without coercion.
    pub fn into_character(self) -> Option<Vec<String>> {
        match self {
            Value::Character(elements) => elements.into_iter().collect(),
            Value::Null | Value::Logical(_) | Value::Integer(_) | Value::Double(_) => None,
        }
    }

    /// Return the element of a length-one logical vector, or `None` for `NA`
    /// or any other value.
    pub fn as_scalar_logical(&self) -> Option<bool> {
        match self {
            Value::Logical(elements) => match elements.as_slice() {
                [element] => *element,
                _ => None,
            },
            Value::Null | Value::Integer(_) | Value::Double(_) | Value::Character(_) => None,
        }
    }

    pub(crate) fn vector_type(&self) -> Option<VectorType> {
        match self {
            Value::Null => None,
            Value::Logical(_) => Some(VectorType::Logical),
            Value::Integer(_) => Some(VectorType::Integer),
            Value::Double(_) => Some(VectorType::Double),
            Value::Character(_) => Some(VectorType::Character),
        }
    }

    /// Coerce a vector to `target`, preserving missing elements as `NA` of
    /// the target type. Return `None` for `NULL`, downward coercions or an
    /// unsupported double-to-character conversion (see [`double_to_character()`]).
    pub(crate) fn coerce_up(self, target: VectorType) -> Option<Value> {
        let value = match (self, target) {
            (value @ Value::Logical(_), VectorType::Logical) |
            (value @ Value::Integer(_), VectorType::Integer) |
            (value @ Value::Double(_), VectorType::Double) |
            (value @ Value::Character(_), VectorType::Character) => value,

            (Value::Logical(elements), VectorType::Integer) => {
                Value::Integer(map_elements(elements, |element| Some(i32::from(element)))?)
            },
            (Value::Logical(elements), VectorType::Double) => {
                Value::Double(map_elements(elements, |element| {
                    Some(Double::new(f64::from(u8::from(element))))
                })?)
            },
            (Value::Logical(elements), VectorType::Character) => {
                Value::Character(map_elements(elements, |element| {
                    Some(if element { "TRUE" } else { "FALSE" }.to_string())
                })?)
            },
            (Value::Integer(elements), VectorType::Double) => {
                Value::Double(map_elements(elements, |element| {
                    Some(Double::new(f64::from(element)))
                })?)
            },
            (Value::Integer(elements), VectorType::Character) => {
                Value::Character(map_elements(elements, |element| Some(element.to_string()))?)
            },
            (Value::Double(elements), VectorType::Character) => {
                Value::Character(map_elements(elements, double_to_character)?)
            },

            (Value::Null, _) |
            (Value::Integer(_), VectorType::Logical) |
            (Value::Double(_), VectorType::Logical | VectorType::Integer) |
            (Value::Character(_), _) => return None,
        };
        Some(value)
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Value::Null => 0,
            Value::Logical(elements) => elements.len(),
            Value::Integer(elements) => elements.len(),
            Value::Double(elements) => elements.len(),
            Value::Character(elements) => elements.len(),
        }
    }
}

/// Preserve missing elements. If `convert()` rejects a non-missing element,
/// reject the whole vector.
fn map_elements<T, U>(
    elements: Vec<Option<T>>,
    convert: impl Fn(T) -> Option<U>,
) -> Option<Vec<Option<U>>> {
    elements
        .into_iter()
        .map(|element| match element {
            Some(element) => convert(element).map(Some),
            None => Some(None),
        })
        .collect()
}

/// Use fixed notation for whole numbers with magnitude below `1e5`, and
/// R's spellings for `Inf`, `-Inf` and `NaN`.
///
/// Fixed notation matches R's `as.character()` for non-negative `scipen`.
/// Negative `scipen` is not modeled and can change even these results.
/// Reject other finite doubles rather than reproduce R's 15-significant-digit
/// rounding and choice of notation. For example, `1e5` becomes `"1e+05"`
/// by default but `"100000"` with positive `scipen`.
fn double_to_character(element: Double) -> Option<String> {
    let value = element.get();
    if value.is_nan() {
        return Some("NaN".to_string());
    }
    if value.is_infinite() {
        return Some(if value > 0.0 { "Inf" } else { "-Inf" }.to_string());
    }
    if value.fract() != 0.0 || value.abs() >= 1e5 {
        return None;
    }
    // The cast is exact in this range and maps `-0` to `0`, which R also
    // prints as `"0"`.
    Some((value as i64).to_string())
}
