/// Identifies a diagnostic's kind. Drives its LSP `code`, severity, and
/// experimental status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    AmbiguousCalleeResolution,
    AmbiguousAttachOrder,
    AmbiguousSuperAssignment,
    LockedSuperAssignment,
    UninstalledPackage,
    SourceCycle,
    InheritedShadow,
    AnalysisLimit,
    PartialArgumentMatch,
}

impl DiagnosticKind {
    /// Every kind, in declaration order. Each code has a page in
    /// `docs/diagnostics/`. The catalogue tests in `oak_diagnostics` check the
    /// pages against this list and this list against the enum's declared
    /// variants.
    pub const ALL: [DiagnosticKind; 9] = [
        DiagnosticKind::AmbiguousCalleeResolution,
        DiagnosticKind::AmbiguousAttachOrder,
        DiagnosticKind::AmbiguousSuperAssignment,
        DiagnosticKind::LockedSuperAssignment,
        DiagnosticKind::UninstalledPackage,
        DiagnosticKind::SourceCycle,
        DiagnosticKind::InheritedShadow,
        DiagnosticKind::AnalysisLimit,
        DiagnosticKind::PartialArgumentMatch,
    ];

    /// The stable string an LSP consumer reports as the diagnostic `code`.
    /// Also names the kind's page, `docs/diagnostics/<code>.qmd`.
    pub fn as_str(&self) -> &'static str {
        match self {
            DiagnosticKind::AmbiguousCalleeResolution => "ambiguous-callee-resolution",
            DiagnosticKind::AmbiguousAttachOrder => "ambiguous-attach-order",
            DiagnosticKind::AmbiguousSuperAssignment => "ambiguous-super-assignment",
            DiagnosticKind::LockedSuperAssignment => "locked-super-assignment",
            DiagnosticKind::UninstalledPackage => "uninstalled-package",
            DiagnosticKind::SourceCycle => "source-cycle",
            DiagnosticKind::InheritedShadow => "inherited-shadow",
            DiagnosticKind::AnalysisLimit => "analysis-limit",
            DiagnosticKind::PartialArgumentMatch => "partial-argument-match",
        }
    }

    pub fn severity(&self) -> Severity {
        match self {
            DiagnosticKind::AmbiguousCalleeResolution => Severity::Info,
            DiagnosticKind::AmbiguousAttachOrder => Severity::Info,
            DiagnosticKind::AmbiguousSuperAssignment => Severity::Info,
            DiagnosticKind::LockedSuperAssignment => Severity::Warning,
            DiagnosticKind::UninstalledPackage => Severity::Warning,
            DiagnosticKind::SourceCycle => Severity::Warning,
            DiagnosticKind::InheritedShadow => Severity::Info,
            DiagnosticKind::AnalysisLimit => Severity::Warning,
            DiagnosticKind::PartialArgumentMatch => Severity::Warning,
        }
    }

    pub fn is_experimental(&self) -> bool {
        match self {
            DiagnosticKind::AmbiguousCalleeResolution => true,
            DiagnosticKind::AmbiguousAttachOrder => true,
            DiagnosticKind::AmbiguousSuperAssignment => true,
            DiagnosticKind::LockedSuperAssignment => true,
            DiagnosticKind::UninstalledPackage => true,
            DiagnosticKind::SourceCycle => true,
            DiagnosticKind::InheritedShadow => true,
            DiagnosticKind::AnalysisLimit => false,
            DiagnosticKind::PartialArgumentMatch => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}
