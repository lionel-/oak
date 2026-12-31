use oak_semantic::PartialArgumentMatch;

use crate::Diagnostic;
use crate::DiagnosticKind;

/// Name the function that has the parameter when we know its name.
/// In `relay(w = 1)`, the parameter may belong to `h()`, not `relay()`.
pub(crate) fn report(matched: &PartialArgumentMatch) -> Diagnostic {
    let PartialArgumentMatch {
        range,
        argument,
        parameter,
        function_name,
        ..
    } = matched;
    let place = function_name.map_or(String::new(), |name| format!(" in `{name}()`"));
    Diagnostic::new(
        DiagnosticKind::PartialArgumentMatch,
        format!(
            "Argument `{argument}` partially matches `{parameter}`{place}. A new parameter could make this ambiguous."
        ),
        *range,
        Vec::new(),
    )
}
