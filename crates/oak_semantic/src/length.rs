use std::fmt;
use std::ops;

/// The length of an atomic vector, as far as it is known.
///
/// The representation is private so callers can combine and compare lengths
/// without depending on the set of representable states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Length(Repr);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Repr {
    Known(usize),
    Any,
}

impl Length {
    pub fn known(len: usize) -> Length {
        Length(Repr::Known(len))
    }

    /// Any length.
    pub fn any() -> Length {
        Length(Repr::Any)
    }

    pub fn is_known(self) -> bool {
        matches!(self.0, Repr::Known(_))
    }

    /// The least representable set of lengths that includes both operands.
    /// Two different known lengths join to [`Length::any()`].
    pub fn join(self, other: Length) -> Length {
        match (self.0, other.0) {
            (Repr::Known(left), Repr::Known(right)) if left == right => self,
            _ => Length::any(),
        }
    }

    /// Compares known lengths. Returns `None` if either length is unknown.
    pub fn equals(self, other: Length) -> Option<bool> {
        match (self.0, other.0) {
            (Repr::Known(left), Repr::Known(right)) => Some(left == right),
            _ => None,
        }
    }

    /// Whether every length `other` allows is one `self` allows.
    pub(crate) fn includes(self, other: Length) -> bool {
        match (self.0, other.0) {
            (Repr::Any, _) => true,
            (Repr::Known(left), Repr::Known(right)) => left == right,
            (Repr::Known(_), Repr::Any) => false,
        }
    }
}

/// Concatenated length. Unknown operands or a sum that overflows `usize`
/// produce an unknown length.
impl ops::Add for Length {
    type Output = Length;

    fn add(self, other: Length) -> Length {
        match (self.0, other.0) {
            (Repr::Known(left), Repr::Known(right)) => match left.checked_add(right) {
                Some(len) => Length::known(len),
                None => Length::any(),
            },
            _ => Length::any(),
        }
    }
}

/// Displays the known length as a number, or `?` if unknown.
impl fmt::Display for Length {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Repr::Known(len) => write!(f, "{len}"),
            Repr::Any => f.write_str("?"),
        }
    }
}
