use biome_rowan::TextRange;

use crate::types::AtomicKind;

/// An implicit R conversion recorded alongside the inferred result.
///
/// Events let lints report conversions without repeating inference logic or
/// changing the result type to signal a problem.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Event {
    /// The expression the event is about, such as the coerced argument.
    pub(crate) range: TextRange,
    pub(crate) kind: EventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum EventKind {
    /// `c()` coerces an argument to the result's storage kind. For example,
    /// `TRUE` becomes `"TRUE"` in `c(TRUE, "a")`.
    Coercion { from: AtomicKind, to: AtomicKind },
}
