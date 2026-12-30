mod contrib;
mod cycle_results;
mod db;
mod deferred_global_source;
mod environment;
mod environment_packages;
mod file;
mod file_bindings;
mod file_cursor_scope;
mod file_diagnostics;
mod file_exports;
mod file_imports;
mod file_imports_at;
mod file_outline;
mod file_reader;
mod file_resolve;
mod file_resolve_at;
mod file_root;
mod file_sections;
mod file_source_site;
mod file_suppliers_at;
mod file_visible_names;
mod frame_bindings;
mod function;
mod fuzz;
mod helper_invocation;
mod helper_nesting;
mod identifier;
mod identity;
mod inputs;
mod lazy_use;
mod library_readiness;
mod lookup_cost;
mod lookup_inputs;
mod lookup_readers;
mod lookup_scaling;
mod lookup_walk;
mod notebook;
mod package_depends;
mod package_rd;
mod package_resolve;
mod package_roxygen;
mod recovery;
mod resolver;
mod scope;
mod sidecar_fact;
mod source_call_caching;
mod source_call_view;
mod source_firewall;
mod stubs;
pub(crate) use crate::testing as test_db;
mod tidy;
mod value_capture;
mod workspace;

use oak_index::semantic_index::SemanticDiagnostic;

use crate::AnalysisLimitFinding;
use crate::DiagnosticFinding;

/// The variant that names a finding, for tests that assert which findings a
/// file has rather than their facts. A semantic record goes by its own
/// variant. Tests distinguish an index rebuild (`"RebuiltWithoutImports"`)
/// from recovery of the cross-file layers alone (`"SourceCycle"`).
pub(crate) fn finding_kind(finding: &DiagnosticFinding) -> &'static str {
    match finding {
        DiagnosticFinding::Semantic(diagnostic) => match diagnostic {
            SemanticDiagnostic::AmbiguousCalleeResolution { .. } => "AmbiguousCalleeResolution",
            SemanticDiagnostic::AmbiguousAttachOrder { .. } => "AmbiguousAttachOrder",
            SemanticDiagnostic::AmbiguousSuperAssignment { .. } => "AmbiguousSuperAssignment",
            SemanticDiagnostic::LockedSuperAssignment { .. } => "LockedSuperAssignment",
            SemanticDiagnostic::UninstalledPackage { .. } => "UninstalledPackage",
            SemanticDiagnostic::SourceCycle => "SourceCycle",
        },
        DiagnosticFinding::SourceCycle { .. } => "SourceCycle",
        DiagnosticFinding::InheritedShadow(_) => "InheritedShadow",
        DiagnosticFinding::AnalysisLimit(AnalysisLimitFinding::Denied { .. }) => "AnalysisLimit",
        DiagnosticFinding::AnalysisLimit(AnalysisLimitFinding::RebuiltWithoutImports {
            ..
        }) => "RebuiltWithoutImports",
    }
}
