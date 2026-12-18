use oak_semantic::semantic_index::SemanticDiagnostic;

use crate::file_diagnostics::InheritedShadow;
use crate::load_context::Loader;

/// A problem found in a file's analysis, with the facts that explain it but no
/// wording. `oak_diagnostics` decides how to report each one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticFinding {
    /// A record from the file's scan, after
    /// [`File::diagnostics()`](crate::File::diagnostics) drops the ones that
    /// packages attached before the file make moot. Never
    /// [`SemanticDiagnostic::SourceCycle`], which becomes
    /// [`DiagnosticFinding::SourceCycle`].
    Semantic(SemanticDiagnostic),

    /// The file is part of a cycle in how files load each other, so it was
    /// analysed without what other files supply. Whether the scan or
    /// cross-file layer recovery detected the cycle, it is reported once.
    SourceCycle {
        /// The loader that already runs this file, if any.
        loader: Option<Loader>,
    },

    /// A call that a sourcing file can make reach a different function.
    InheritedShadow(InheritedShadow),
}
