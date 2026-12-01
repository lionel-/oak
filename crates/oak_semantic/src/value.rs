/// Exact R values representable by static evaluation. Supports `NULL` and
/// character and logical vectors without missing values or attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Character(Vec<String>),
    Logical(Vec<bool>),
}

impl Value {
    /// Extract a character vector. Return `None` for other kinds, including
    /// `NULL`, which `source()` and `assign()` reject as an argument.
    pub fn into_character(self) -> Option<Vec<String>> {
        match self {
            Value::Character(elements) => Some(elements),
            Value::Null | Value::Logical(_) => None,
        }
    }

    /// Return the element of a length-one logical vector, or `None` for any
    /// other value.
    pub fn as_scalar_logical(&self) -> Option<bool> {
        match self {
            Value::Logical(elements) => match elements.as_slice() {
                [element] => Some(*element),
                _ => None,
            },
            Value::Null | Value::Character(_) => None,
        }
    }
}
