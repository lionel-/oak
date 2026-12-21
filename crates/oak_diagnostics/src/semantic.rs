use biome_rowan::TextRange;
use oak_db::AnalysisLimitFinding;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::SemanticDiagnostic;

use crate::analysis_limit;
use crate::Annotation;
use crate::Diagnostic;
use crate::DiagnosticKind;

/// Report one of `oak_semantic`'s raw diagnostic records.
pub(crate) fn report(diagnostic: &SemanticDiagnostic) -> Diagnostic {
    match diagnostic {
        SemanticDiagnostic::AmbiguousCalleeResolution {
            name,
            call_range,
            reason,
        } => ambiguous_callee_resolution(name, *call_range, reason),
        SemanticDiagnostic::AmbiguousAttachOrder {
            packages, range, ..
        } => ambiguous_attach_order(packages, *range),
        SemanticDiagnostic::AmbiguousSuperAssignment {
            name,
            range,
            binding_range,
        } => ambiguous_super_assignment(name, *range, *binding_range),
        SemanticDiagnostic::LockedSuperAssignment {
            name,
            package,
            range,
        } => locked_super_assignment(name, package, *range),
        SemanticDiagnostic::UninstalledPackage { package, range } => {
            uninstalled_package(package, *range)
        },
        // The marker of a rebuilt index, which `File::diagnostics()` reports
        // as an analysis limit with its loader. A raw record has none.
        SemanticDiagnostic::SourceCycle => {
            analysis_limit::report(&AnalysisLimitFinding::RebuiltWithoutImports { loader: None })
        },
    }
}

/// The primary range is always the call site. The reason's competing site,
/// if it has one, becomes a single annotation.
fn ambiguous_callee_resolution(
    name: &str,
    call_range: TextRange,
    reason: &AmbiguityReason,
) -> Diagnostic {
    let (message, annotation) = match reason {
        AmbiguityReason::LazyShadow { overwrite_range } => (
            format!("R may call a different function if the assignment to `{name}` runs first."),
            Some(Annotation {
                range: *overwrite_range,
                message: "This assignment may run before the call.".to_string(),
            }),
        ),
        AmbiguityReason::ConditionalShadow { binding_range } => (
            format!("A conditional assignment to `{name}` may change which function R calls here."),
            Some(Annotation {
                range: *binding_range,
                message: format!("`{name}` is assigned on this path."),
            }),
        ),
        AmbiguityReason::ConditionalAttach {
            package,
            attach_range,
        } => (
            format!("Attaching `{package}` may change which function R calls for `{name}()`."),
            Some(Annotation {
                range: *attach_range,
                message: format!("This call can attach `{package}`."),
            }),
        ),
        AmbiguityReason::ConflictingArgumentTreatment => (
            format!(
                "Depending on the call to the enclosing function, an argument of `{name}()` is evaluated or captured as code.\nOak cannot tell which parts of the argument always run."
            ),
            None,
        ),
    };

    Diagnostic::new(
        DiagnosticKind::AmbiguousCalleeResolution,
        message,
        call_range,
        annotation.into_iter().collect(),
    )
}

/// Annotate the selected target binding because it may not exist when the
/// assignment runs. The primary range points at the assigned name.
fn ambiguous_super_assignment(
    name: &str,
    range: TextRange,
    binding_range: TextRange,
) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::AmbiguousSuperAssignment,
        format!(
            "If `{name}` is not yet defined in the enclosing scope, `{name} <<-` will look farther out."
        ),
        range,
        vec![Annotation {
            range: binding_range,
            message: format!("This assignment may run after `{name} <<-`."),
        }],
    )
}

fn locked_super_assignment(name: &str, package: &str, range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::LockedSuperAssignment,
        format!("`{name} <<-` would change a locked binding in package `{package}`."),
        range,
        Vec::new(),
    )
}

/// The primary range covers the `if`. Both arms are inside it, so there is no
/// competing site to annotate.
fn ambiguous_attach_order(packages: &[String], range: TextRange) -> Diagnostic {
    let message = format!(
        "These branches attach {packages} in different orders.\nFor names they share, R searches the most recently attached package first.",
        packages = packages
            .iter()
            .map(|package| format!("`{package}`"))
            .collect::<Vec<_>>()
            .join(", ")
    );

    Diagnostic::new(
        DiagnosticKind::AmbiguousAttachOrder,
        message,
        range,
        Vec::new(),
    )
}

fn uninstalled_package(package: &str, range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::UninstalledPackage,
        format!("Oak couldn't find `{package}` in the R libraries for this project."),
        range,
        Vec::new(),
    )
}
