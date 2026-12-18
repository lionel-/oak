//! Oak's diagnostic reports.
//!
//! `oak_db` finds what a file's analysis has to report, as
//! [`File::diagnostics()`] findings that carry facts but no wording. This crate
//! gives each finding its code, message and locations, and selects the
//! reports a host publishes. Each report's page is
//! `docs/diagnostics/<code>.qmd`.

mod inherited_shadow;
mod kind;
mod semantic;
mod source_cycle;

use biome_rowan::TextRange;
pub use kind::DiagnosticKind;
pub use kind::Severity;
use oak_db::Db;
use oak_db::DiagnosticFinding;
use oak_db::File;

/// A report about a file, ready for a host to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    kind: DiagnosticKind,
    message: String,
    range: TextRange,
    annotations: Vec<Annotation>,
}

impl Diagnostic {
    pub(crate) fn new(
        kind: DiagnosticKind,
        message: String,
        range: TextRange,
        annotations: Vec<Annotation>,
    ) -> Self {
        Self {
            kind,
            message,
            range,
            annotations,
        }
    }

    pub fn kind(&self) -> DiagnosticKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }
}

/// A secondary site that gives context for a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub range: TextRange,
    pub message: String,
}

/// Which reports a host publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckSettings {
    /// Whether to publish reports whose [`DiagnosticKind::is_experimental()`]
    /// is `true`.
    pub experimental: bool,
}

/// The reports to publish for `file`, in the order of its findings.
///
/// Untracked: the findings are memoized by `File::diagnostics()`, which is not
/// keyed on settings, so its memo is shared by every settings combination.
/// Wording a finding reads at most file and package names.
pub fn check_file(db: &dyn Db, file: File, settings: &CheckSettings) -> Vec<Diagnostic> {
    file.diagnostics(db)
        .iter()
        .map(|finding| report(db, finding))
        .filter(|diagnostic| settings.experimental || !diagnostic.kind().is_experimental())
        .collect()
}

fn report(db: &dyn Db, finding: &DiagnosticFinding) -> Diagnostic {
    match finding {
        DiagnosticFinding::Semantic(diagnostic) => semantic::report(diagnostic),
        DiagnosticFinding::SourceCycle { loader } => source_cycle::report(*loader),
        DiagnosticFinding::InheritedShadow(shadow) => inherited_shadow::report(db, shadow),
    }
}
