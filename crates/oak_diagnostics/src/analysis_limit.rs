use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::AnalysisLimitFinding;

use crate::source_cycle;
use crate::Diagnostic;
use crate::DiagnosticKind;

/// Name the workspace because [`crate::check_file()`] also withholds
/// reports in files that have no limit of their own.
const CONSEQUENCE: &str =
    "Rename and diagnostics that depend on this analysis are disabled across the workspace.";

/// A refused call has a range. For a rebuild, point to the file start
/// because the index has no resolved `source()` call to point to.
///
/// Attribute the cycle to Oak, not R. If Oak skips a helper that changes
/// a path, it can follow the old path back to this file.
pub(crate) fn report(finding: &AnalysisLimitFinding) -> Diagnostic {
    match finding {
        AnalysisLimitFinding::Denied { call } => Diagnostic::new(
            DiagnosticKind::AnalysisLimit,
            format!(
                "Oak reached its analysis limit at this call and may have missed definitions. {CONSEQUENCE}"
            ),
            *call,
            Vec::new(),
        ),
        AnalysisLimitFinding::RebuiltWithoutImports { loader } => {
            let loads = loader
                .map(|loader| {
                    let (name, loads) = source_cycle::describe(loader);
                    format!("\n{name} already loads {loads}.")
                })
                .unwrap_or_default();
            Diagnostic::new(
                DiagnosticKind::AnalysisLimit,
                format!(
                    "Oak found a loading cycle and analyzed this file without imports, so it may have missed definitions.{loads}\n{CONSEQUENCE}"
                ),
                TextRange::empty(TextSize::from(0)),
                Vec::new(),
            )
        },
    }
}
