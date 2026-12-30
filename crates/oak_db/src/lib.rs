mod analysis_limit;
mod db;
mod definition;
mod diagnostic;
mod directory;
mod environment;
mod file;
mod file_argument_domains;
mod file_bindings;
mod file_calls;
mod file_cursor_scope;
mod file_diagnostics;
mod file_exports;
mod file_imports;
mod file_outline;
mod file_reader;
mod file_resolve;
mod file_revision;
mod file_sections;
mod file_source_site;
mod file_visible_names;
mod function;
// Non-test fuzz builds use only `Runner::open()`, `execute_json()`,
// `mutate_json()` and the `probe` facade, while unit tests exercise the rest of
// the model. Test builds omit this allowance, so they still report items unused
// by either path.
#[cfg(feature = "fuzz")]
#[cfg_attr(not(test), allow(dead_code))]
#[allow(
    clippy::disallowed_methods,
    reason = "The fuzz harness records panics as failures and installs its own panic hook"
)]
pub mod fuzz;
mod identifier;
mod imports;
mod inputs;
mod library_readiness;
mod load_context;
mod lookup_counts;
mod lookup_walk;
mod name;
mod package;
mod package_layout;
mod package_names;
mod package_rd;
mod package_resolve;
mod package_roxygen;
mod parse;
mod recovery;
mod resolver_db;
mod scope;
mod scope_queries;
mod search;
mod storage;
mod stubs;
#[cfg(any(test, feature = "fuzz", feature = "testing"))]
mod test_path;
mod use_lookup;
mod value_capture;
mod value_walk;
mod workspace;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

pub use analysis_limit::connected_deferred_reload;
pub use analysis_limit::workspace_analysis_limit;
pub use analysis_limit::AnalysisLimit;
pub use analysis_limit::AnalysisLimitReason;
pub use analysis_limit::DeferredReload;
pub use db::all_known_files;
pub use db::all_used_files;
pub use db::workspace_files;
pub use db::workspace_root_files;
pub use db::Db;
pub use db::DbInputs;
pub use db::EditorBuffers;
pub use db::IdentityMap;
pub use db::SourceDb;
pub use definition::navigation_targets;
pub use definition::Definition;
pub use definition::ReplacementTrace;
pub use diagnostic::AnalysisLimitFinding;
pub use diagnostic::DiagnosticFinding;
pub use file::File;
pub use file_bindings::BindingKind;
pub use file_bindings::Bindings;
pub use file_calls::DotsSite;
pub use file_diagnostics::InheritedShadow;
pub use file_diagnostics::ShadowConflict;
pub use file_diagnostics::ShadowOrigin;
pub use file_exports::ExportEntry;
pub use file_exports::ExportedSymbol;
pub use file_exports::ExportedSymbolKind;
pub use file_exports::FileExports;
pub use file_imports::BindingAtSourceCall;
pub use file_imports::ImportLayer;
pub use file_imports::LayerPackage;
pub use file_imports::SourceCallView;
pub use file_outline::OutlineSymbol;
pub use file_outline::OutlineSymbolKind;
pub use file_resolve::CalleeStep;
pub use file_resolve::CalleeWrites;
pub use file_resolve::Resolution;
pub use file_resolve::Supplier;
pub use file_resolve::SupplierEvidence;
pub use file_resolve::SupplierOutcome;
pub use file_resolve::SupplierPath;
pub use file_resolve::SupplierPaths;
pub use file_resolve::SupplierReport;
pub use file_resolve::SupplierSource;
pub use file_resolve::TypedSupplier;
pub use file_resolve::TypedSupplierPath;
pub use file_resolve::TypedSupplierReport;
pub use file_revision::FileRevision;
pub use file_sections::CommentSection;
pub use file_source_site::SourceSite;
pub use file_visible_names::VisibleBinding;
pub use file_visible_names::VisibleName;
pub use file_visible_names::VisibleNames;
pub use function::Formal;
pub use function::FunctionId;
pub use identifier::namespace_selectors;
pub use identifier::Identifier;
pub use identifier::MemberKind;
pub use identifier::NameSpelling;
pub use identifier::NamespaceVisibility;
#[cfg(any(test, feature = "fuzz"))]
pub(crate) use identifier::ResolvedUse;
pub use inputs::Environment;
pub use inputs::EnvironmentFailure;
pub use inputs::EnvironmentFailureKind;
pub use inputs::EnvironmentStatus;
pub use inputs::LibraryRoots;
pub use inputs::LiveRoot;
pub use inputs::Notebook;
pub use inputs::OpenNotebooks;
pub use inputs::OrphanRoot;
pub use inputs::PackageJobs;
pub use inputs::RBuild;
pub use inputs::Root;
pub use inputs::RootKind;
pub use inputs::WorkspaceEnvironments;
pub use inputs::WorkspaceRoots;
pub use library_readiness::libraries_pending;
pub use library_readiness::LibraryReadiness;
pub use load_context::Loader;
#[cfg(feature = "testing")]
pub use lookup_counts::count_lookup_work;
#[cfg(any(test, feature = "testing"))]
pub use lookup_counts::lookup_counts;
#[cfg(any(test, feature = "testing"))]
pub use lookup_counts::reset_lookup_counts;
#[cfg(any(test, feature = "testing"))]
pub use lookup_counts::LookupCounts;
#[cfg(feature = "testing")]
pub use lookup_counts::Work as LookupWork;
pub use lookup_walk::Coverage;
pub use lookup_walk::CursorLookup;
pub use lookup_walk::OccurrenceLookups;
pub use lookup_walk::Segment;
pub use lookup_walk::StepSource;
#[cfg(feature = "testing")]
pub use lookup_walk::WalkTrace;
pub use name::Name;
pub use oak_package_metadata::description::MacroDependencyFields;
pub use oak_package_metadata::description::Priority;
pub use package::DescriptionSnapshot;
pub use package::ExportPatterns;
pub use package::FactChange;
pub use package::Package;
pub use package::PackageFiles;
pub use package::SidecarFact;
pub use package_layout::classify_in_package;
pub use package_layout::PackagePlacement;
pub use package_names::PackageNames;
pub use package_rd::IndexedRdFile;
pub use package_rd::RdFile;
pub use package_rd::RdTopic;
pub use package_rd::RdTopicLookup;
pub use package_resolve::ExportStatus;
pub use package_resolve::NoSite;
pub use package_resolve::PackageResolution;
pub use package_resolve::PackageSites;
pub use package_resolve::PackageValue;
pub use package_roxygen::RoxygenTag;
pub use scope::Scope;
pub use search::implied_attach_names;
pub use storage::OakDatabase;
pub use stubs::stub_declaration_table;
pub use stubs::stub_declarations;
pub use stubs::stub_declared_names;
pub use stubs::stub_file;
pub use stubs::StubFiles;
pub use use_lookup::UseLookup;
pub use value_capture::CaptureCheckError;
pub use value_capture::ProposedEdit;
pub use value_capture::ValueCapture;
pub use value_walk::ValueStep;
pub use value_walk::ValueVisit;
pub use workspace::all_package_dependencies;
pub use workspace::package_fetch_demand;
