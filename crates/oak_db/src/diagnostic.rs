use biome_rowan::TextRange;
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
    /// [`SemanticDiagnostic::SourceCycle`], which marks a rebuilt index and
    /// is reported as an [`AnalysisLimitFinding`].
    Semantic(SemanticDiagnostic),

    /// Cross-file layer recovery broke a cycle in how files load each other,
    /// so the file was analysed without what one of them supplies. A file
    /// whose index was rebuilt reports an [`AnalysisLimitFinding`] instead.
    SourceCycle {
        /// The loader that already runs this file, if any.
        loader: Option<Loader>,
    },

    /// A call that a sourcing file can make reach a different function.
    InheritedShadow(InheritedShadow),

    /// This file may be missing imports, so Oak blocks rename and withholds
    /// dependent diagnostics across the workspace. See
    /// [`AnalysisLimitReason`](crate::AnalysisLimitReason).
    AnalysisLimit(AnalysisLimitFinding),
}

/// The facts needed to locate and explain this file's `analysis-limit` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisLimitFinding {
    /// A work limit prevented Oak from evaluating a helper call. Files that
    /// read this file's exports may also miss definitions the helper imports.
    Denied {
        /// The first call a work limit stopped, in scan order (see
        /// [`SemanticIndex::resource_denial()`]).
        ///
        /// [`SemanticIndex::resource_denial()`]: oak_semantic::semantic_index::SemanticIndex::resource_denial
        call: TextRange,
    },

    /// Cycle recovery rebuilt the file's index without imports.
    RebuiltWithoutImports {
        /// The loader that already runs this file, if any.
        loader: Option<Loader>,
    },
}
