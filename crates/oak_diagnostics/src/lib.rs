//! Oak's diagnostic reports.
//!
//! `oak_db` finds what a file's analysis has to report, as
//! [`File::diagnostics()`] findings that carry facts but no wording.
//! [`SemanticModel::partial_argument_matches()`] supplies matches that
//! require the inferred type of the call head.
//!
//! This crate gives each finding or match its code, message and locations,
//! and selects the reports a host publishes. Each report's page is
//! `docs/diagnostics/<code>.qmd`.

mod analysis_limit;
mod inherited_shadow;
mod kind;
mod partial_argument_match;
mod semantic;
mod source_cycle;

use biome_rowan::TextRange;
pub use kind::DiagnosticKind;
pub use kind::Severity;
use oak_db::workspace_analysis_limit;
use oak_db::Db;
use oak_db::DiagnosticFinding;
use oak_db::File;
use oak_semantic::SemanticModel;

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
    /// Whether the file contains console input. Oak skips the check for
    /// abbreviated argument names because they're convenient at the prompt.
    pub console_input: bool,
}

/// The reports to publish for `file`, first in the order of
/// [`File::diagnostics()`], then partial argument matches in source order.
///
/// If any workspace file has an analysis limit, return only this file's
/// [`DiagnosticKind::AnalysisLimit`] reports, even with experimental reports
/// enabled. A missed import can cause a false warning in another file. For
/// example, missing a change to a path can make `source()` follow the old
/// path back to the caller and create a cycle that R never encounters.
///
/// Only query [`workspace_analysis_limit()`] if the settings leave a report
/// we might withhold. The query can require indexing the whole workspace.
///
/// Untracked: the findings are memoized by `File::diagnostics()`, which is not
/// keyed on settings, so its memo is shared by every settings combination.
/// Wording a finding reads at most file and package names. Partial argument
/// matches aren't memoized. Except for console input, each check resolves
/// the analyzed calls that have named arguments.
pub fn check_file(db: &dyn Db, file: File, settings: &CheckSettings) -> Vec<Diagnostic> {
    let mut diagnostics: Vec<Diagnostic> = file
        .diagnostics(db)
        .iter()
        .map(|finding| report(db, finding))
        .filter(|diagnostic| settings.experimental || !diagnostic.kind().is_experimental())
        .collect();
    if !settings.console_input {
        let matches = SemanticModel::new(db, file).partial_argument_matches();
        diagnostics.extend(matches.iter().map(partial_argument_match::report));
    }

    let withholdable = |diagnostic: &Diagnostic| diagnostic.kind() != DiagnosticKind::AnalysisLimit;
    if diagnostics.iter().any(withholdable) && workspace_analysis_limit(db).is_some() {
        diagnostics.retain(|diagnostic| !withholdable(diagnostic));
    }
    diagnostics
}

fn report(db: &dyn Db, finding: &DiagnosticFinding) -> Diagnostic {
    match finding {
        DiagnosticFinding::Semantic(diagnostic) => semantic::report(diagnostic),
        DiagnosticFinding::SourceCycle { loader } => source_cycle::report(*loader),
        DiagnosticFinding::InheritedShadow(shadow) => inherited_shadow::report(db, shadow),
        DiagnosticFinding::AnalysisLimit(finding) => analysis_limit::report(finding),
    }
}
