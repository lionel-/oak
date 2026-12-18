use biome_rowan::TextRange;
use oak_semantic::semantic_index::AmbiguityReason;
use oak_semantic::semantic_index::SemanticDiagnostic;

use crate::source_cycle;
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
        // `File::diagnostics()` turns this record into
        // `DiagnosticFinding::SourceCycle`, which names the file's loader.
        // Without that fact, report the cause that holds for every loader.
        SemanticDiagnostic::SourceCycle => source_cycle::report(None),
    }
}

/// The primary range is always the call site. The reason's competing site
/// becomes a single annotation.
fn ambiguous_callee_resolution(
    name: &str,
    call_range: TextRange,
    reason: &AmbiguityReason,
) -> Diagnostic {
    let (message, annotation) = match reason {
        AmbiguityReason::LazyShadow { overwrite_range } => (
            format!(
                "Ambiguous reading of `{name}()`.\nAn assignment to `{name}` in an enclosing \
                 scope could run before this call and change what it does."
            ),
            Annotation {
                range: *overwrite_range,
                message: "could run before the call".to_string(),
            },
        ),
        AmbiguityReason::ConditionalShadow { binding_range } => (
            format!(
                "Ambiguous reading of effectful `{name}()`.\nA conditional assignment could shadow `{name}` \
                 on some paths and change its effect."
            ),
            Annotation {
                range: *binding_range,
                message: format!("conditional assignment to `{name}`"),
            },
        ),
        AmbiguityReason::ConditionalAttach {
            package,
            attach_range,
        } => (
            format!(
                "Ambiguous reading of `{name}()`.\nAttaching `{package}` can change which function `{name}` refers to."
            ),
            Annotation {
                range: *attach_range,
                message: format!("`{package}` attached here"),
            },
        ),
    };

    Diagnostic::new(
        DiagnosticKind::AmbiguousCalleeResolution,
        message,
        call_range,
        vec![annotation],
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
            "Ambiguous target of `{name} <<-`.\nAn assignment to `{name}` in an enclosing scope \
             could be absent when this closure runs, changing what `{name} <<-` updates."
        ),
        range,
        vec![Annotation {
            range: binding_range,
            message: format!("This binding may not exist when `{name} <<-` runs"),
        }],
    )
}

fn locked_super_assignment(name: &str, package: &str, range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticKind::LockedSuperAssignment,
        format!("Cannot change value of locked binding for `{name}` in package `{package}`."),
        range,
        Vec::new(),
    )
}

/// The primary range covers the `if`. Both arms are inside it, so there is no
/// competing site to annotate.
fn ambiguous_attach_order(packages: &[String], range: TextRange) -> Diagnostic {
    let message = format!(
        "Ambiguous attach order.\nThe branches attach {packages} in different orders, so which \
         package masks the other depends on the branch taken.",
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
        format!("Package `{package}` is not installed.\nLanguage analysis will be incomplete."),
        range,
        Vec::new(),
    )
}
