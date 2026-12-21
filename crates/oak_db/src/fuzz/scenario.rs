//! Stores concrete scenarios without Salsa identities or deferred randomness.
//!
//! Reference and namespace checks live in `validate`; serialization and
//! compatibility regression tests live in `tests`.

mod validate;

#[cfg(test)]
mod tests;

use std::fmt::Write;
use std::iter::once;

use anyhow::Context;
use oak_semantic::fuzz::Program;

use crate::file_imports::CollationView;
use crate::fuzz::budgets::MAX_STATEMENTS;
use crate::fuzz::budgets::MAX_TEXT;
use crate::fuzz::build::reader;
use crate::fuzz::spec::DependsEdit;
use crate::fuzz::spec::FactsEdit;
use crate::fuzz::spec::FileId;
use crate::fuzz::spec::PackageId;
use crate::fuzz::spec::ReexportRemoval;
use crate::fuzz::spec::WorkspaceSpec;
use crate::fuzz::traversal::count_statements;
use crate::NamespaceVisibility;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Scenario {
    /// Identifies the originating corpus, not the mutated scenario.
    pub(crate) seed: u64,
    /// Position in the seed corpus.
    pub(crate) variant: usize,
    pub(crate) initial: WorkspaceSpec,
    /// Run first on a fresh database because Salsa's repeated key depends on
    /// entry order.
    pub(crate) cold_entry: Query,
    pub(crate) ops: Vec<Op>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Op {
    Query(Query),
    Edit(Edit),
    /// Applied to the spec too, so a fresh database materializes the facts
    /// the incremental one received.
    Facts(FactsEdit),
    /// Applied to [`WorkspaceSpec::depends`] too, so fresh and incremental
    /// databases use the same dependency lists.
    Depends(DependsEdit),
    /// Applied to [`WorkspaceSpec::packages`] too, so a fresh database
    /// materializes the `NAMESPACE` the incremental one received.
    RemoveReexport(ReexportRemoval),
}

/// Use the same source override as `upsert_editor()` so edits do not bump the
/// file revision.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Edit {
    pub(crate) file: FileId,
    pub(crate) program: Program,
}

/// Production roots and direct entries to cycle-sensitive queries.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Query {
    Diagnostics(FileId),
    Imports(FileId),
    ImportsAt(FileId, Site),
    ResolveAt(FileId, Site),
    /// `File::resolve_at()` at the file's first [`LazyUse`] of the name, which
    /// sees the file's end-of-file bindings. The use must already be in the
    /// file's text: without one, the query runs nothing and answers nothing.
    ///
    /// [`LazyUse`]: oak_semantic::fuzz::LazyUse
    LazyLookup(FileId, String),
    /// The untyped supplier report for the unknown-name diagnostic.
    SuppliersAt(FileId, Site),
    /// `File::suppliers_at()` at the use [`Query::LazyLookup`] runs at, with
    /// the same requirement that the use already be in the file's text.
    LazySuppliers(FileId, String),
    /// Untyped lookup after snapping to the variable at the cursor.
    VariableAt(FileId, Site),
    /// Untyped use lookup with replacement links.
    ResolvedUsesOf(FileId, String),
    UsedPackages(FileId),
    SourcedBy(FileId),
    VisibleNamesAt(FileId, Site),
    PackageNames(PackageId, NamespaceVisibility),
    AllPackageDependencies,
    PackageFetchDemand,
    AllWorkspaceFileDependencies,
    AllWorkspaceLoaderDependencies,
    AllWorkspacePackageDependencies,
    DefaultSearchPathPackages,
    WorkspaceAnalysisLimit,
    DeferredReloadGroups,
    PrivateCallersByTarget,
    SemanticIndex(FileId),
    Exports(FileId),
    #[serde(alias = "SourcedWrites")]
    ExportWrites(FileId),
    ExportValues(FileId),
    AttachedPackages(FileId),
    AttachedPackagesAnywhere(FileId),
    InheritedLayers(FileId, CollationView),
    SourcingEdges(FileId),
    CrossFileLayers(FileId, CollationView),
    PackageResolve(PackageId, String, NamespaceVisibility),
}

/// A semantic location for an offset-keyed query, resolved after each edit.
/// Stored byte offsets could point into unrelated replacement text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Site {
    /// Start of the first `source()` or `library()` callee, including nested calls.
    FirstCall,
    /// Start of the last identifier, which can be in deferred collation.
    LastIdentifier,
    /// One past the last byte, where the whole collation has loaded.
    Eof,
}

impl Scenario {
    /// Builds a named corpus case. `seed` and `variant` only identify the
    /// scenarios `seed_corpus()` generates, so a fixed case leaves them at 0.
    pub(super) fn cold(initial: WorkspaceSpec, cold_entry: Query, ops: Vec<Op>) -> Scenario {
        Scenario {
            seed: 0,
            variant: 0,
            initial,
            cold_entry,
            ops,
        }
    }

    pub(super) fn header(&self) -> String {
        format!("seed {} variant {}", self.seed, self.variant)
    }

    pub(super) fn render(&self) -> String {
        let mut out = String::new();
        let _ = write!(out, "{}", self.initial.render());
        let _ = writeln!(out, "  cold entry: {}", self.cold_entry.render());
        for (index, op) in self.ops.iter().enumerate() {
            let _ = writeln!(out, "  op {index}: {}", op.render());
        }
        out
    }

    /// Keep corpus entries and saved failures searchable as text.
    pub(crate) fn to_json(&self) -> anyhow::Result<String> {
        serde_json::to_string(self).context("failed to serialize scenario to JSON")
    }

    pub(crate) fn from_json(bytes: &[u8]) -> anyhow::Result<Scenario> {
        let scenario: Scenario =
            serde_json::from_slice(bytes).context("failed to parse scenario JSON")?;
        scenario.validate()?;
        Ok(scenario)
    }

    /// Gives each file a lazy use of every name a [`Query::LazyLookup`] or
    /// [`Query::LazySuppliers`] asks it for, in its initial program and in each of its replacements, so the
    /// lookups find a use whenever they run. Queries never write to the world,
    /// so the use must be in the text before the scenario starts. Seed
    /// generation and non-shrinking mutation call this before a scenario runs.
    ///
    /// A program that lacks some of its names gets one reader of the missing
    /// names, inserted first. The reader holds no call, so the file's
    /// [`Site`]s keep pointing at the program's own statements, except
    /// [`Site::LastIdentifier`] in a program without identifiers of its own.
    /// This draws nothing random, and a scenario that already has every use
    /// is left unchanged.
    ///
    /// A program the reader would take past [`MAX_STATEMENTS`] or
    /// [`MAX_TEXT`] keeps its text, and its lookups run nothing.
    pub(super) fn supply_lazy_uses(&mut self) {
        let mut lookups: Vec<(FileId, String)> = Vec::new();
        let queries = once(&self.cold_entry).chain(self.ops.iter().filter_map(|op| match op {
            Op::Query(query) => Some(query),
            _ => None,
        }));
        for query in queries {
            let (Query::LazyLookup(file, name) | Query::LazySuppliers(file, name)) = query else {
                continue;
            };
            let lookup = (*file, name.clone());
            if !lookups.contains(&lookup) {
                lookups.push(lookup);
            }
        }

        let ids: Vec<FileId> = self.initial.ids().collect();
        for file in ids {
            let names: Vec<&str> = lookups
                .iter()
                .filter(|(lookup_file, _)| *lookup_file == file)
                .map(|(_, name)| name.as_str())
                .collect();
            if names.is_empty() {
                continue;
            }
            supply_program(&mut self.initial.file_mut(file).program, &names);
            for op in &mut self.ops {
                let Op::Edit(edit) = op else {
                    continue;
                };
                if edit.file == file {
                    supply_program(&mut edit.program, &names);
                }
            }
        }
    }
}

fn supply_program(program: &mut Program, names: &[&str]) {
    let rendered = program.render();
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| rendered.lazy_use(name).is_none())
        .collect();
    if missing.is_empty() {
        return;
    }
    let mut supplied = program.clone();
    supplied.statements.insert(0, reader(&missing));
    if count_statements(&supplied.statements) > MAX_STATEMENTS ||
        supplied.render().text.len() > MAX_TEXT
    {
        return;
    }
    *program = supplied;
}

impl Op {
    /// Expose an operation's file so removal mutations can retarget it.
    pub(super) fn file_mut(&mut self) -> Option<&mut FileId> {
        match self {
            Op::Query(query) => query.file_mut(),
            Op::Edit(edit) => Some(&mut edit.file),
            Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => None,
        }
    }

    pub(super) fn file(&self) -> Option<FileId> {
        match self {
            Op::Query(query) => query.file(),
            Op::Edit(edit) => Some(edit.file),
            Op::Facts(_) | Op::Depends(_) | Op::RemoveReexport(_) => None,
        }
    }

    /// The package an operation names by [`PackageId`], so package removal
    /// can renumber it and validation can check it.
    pub(super) fn package(&self) -> Option<PackageId> {
        match self {
            Op::Query(query) => query.package(),
            Op::RemoveReexport(removal) => Some(removal.package),
            Op::Edit(_) | Op::Facts(_) | Op::Depends(_) => None,
        }
    }

    pub(super) fn package_mut(&mut self) -> Option<&mut PackageId> {
        match self {
            Op::Query(query) => query.package_mut(),
            Op::RemoveReexport(removal) => Some(&mut removal.package),
            Op::Edit(_) | Op::Facts(_) | Op::Depends(_) => None,
        }
    }

    pub(super) fn render(&self) -> String {
        match self {
            Op::Query(query) => query.render(),
            Op::Edit(edit) => format!("edit [{}] -> {:?}", edit.file.0, edit.program.render().text),
            Op::Facts(edit) => edit.render(),
            Op::Depends(edit) => edit.render(),
            Op::RemoveReexport(removal) => removal.render(),
        }
    }
}

impl Query {
    pub(super) fn file_mut(&mut self) -> Option<&mut FileId> {
        match self {
            Query::Diagnostics(file) |
            Query::Imports(file) |
            Query::ImportsAt(file, _) |
            Query::ResolveAt(file, _) |
            Query::LazyLookup(file, _) |
            Query::SuppliersAt(file, _) |
            Query::LazySuppliers(file, _) |
            Query::VariableAt(file, _) |
            Query::ResolvedUsesOf(file, _) |
            Query::UsedPackages(file) |
            Query::SourcedBy(file) |
            Query::VisibleNamesAt(file, _) |
            Query::SemanticIndex(file) |
            Query::Exports(file) |
            Query::ExportWrites(file) |
            Query::ExportValues(file) |
            Query::AttachedPackages(file) |
            Query::AttachedPackagesAnywhere(file) |
            Query::InheritedLayers(file, _) |
            Query::SourcingEdges(file) |
            Query::CrossFileLayers(file, _) => Some(file),
            Query::AllPackageDependencies |
            Query::PackageFetchDemand |
            Query::AllWorkspaceFileDependencies |
            Query::AllWorkspaceLoaderDependencies |
            Query::AllWorkspacePackageDependencies |
            Query::DefaultSearchPathPackages |
            Query::WorkspaceAnalysisLimit |
            Query::DeferredReloadGroups |
            Query::PrivateCallersByTarget |
            Query::PackageNames(..) |
            Query::PackageResolve(..) => None,
        }
    }

    pub(super) fn file(&self) -> Option<FileId> {
        match self {
            Query::Diagnostics(file) |
            Query::Imports(file) |
            Query::ImportsAt(file, _) |
            Query::ResolveAt(file, _) |
            Query::LazyLookup(file, _) |
            Query::SuppliersAt(file, _) |
            Query::LazySuppliers(file, _) |
            Query::VariableAt(file, _) |
            Query::ResolvedUsesOf(file, _) |
            Query::UsedPackages(file) |
            Query::SourcedBy(file) |
            Query::VisibleNamesAt(file, _) |
            Query::SemanticIndex(file) |
            Query::Exports(file) |
            Query::ExportWrites(file) |
            Query::ExportValues(file) |
            Query::AttachedPackages(file) |
            Query::AttachedPackagesAnywhere(file) |
            Query::InheritedLayers(file, _) |
            Query::SourcingEdges(file) |
            Query::CrossFileLayers(file, _) => Some(*file),
            Query::AllPackageDependencies |
            Query::PackageFetchDemand |
            Query::AllWorkspaceFileDependencies |
            Query::AllWorkspaceLoaderDependencies |
            Query::AllWorkspacePackageDependencies |
            Query::DefaultSearchPathPackages |
            Query::WorkspaceAnalysisLimit |
            Query::DeferredReloadGroups |
            Query::PrivateCallersByTarget |
            Query::PackageNames(..) |
            Query::PackageResolve(..) => None,
        }
    }

    pub(super) fn package(&self) -> Option<PackageId> {
        match self {
            Query::PackageNames(package, _) | Query::PackageResolve(package, _, _) => {
                Some(*package)
            },
            _ => None,
        }
    }

    pub(super) fn package_mut(&mut self) -> Option<&mut PackageId> {
        match self {
            Query::PackageNames(package, _) | Query::PackageResolve(package, _, _) => Some(package),
            _ => None,
        }
    }

    pub(super) fn render(&self) -> String {
        match self {
            Query::Diagnostics(file) => format!("diagnostics[{}]", file.0),
            Query::Imports(file) => format!("imports[{}]", file.0),
            Query::ImportsAt(file, site) => format!("imports_at[{}] {site:?}", file.0),
            Query::ResolveAt(file, site) => format!("resolve_at[{}] {site:?}", file.0),
            Query::LazyLookup(file, name) => format!("lazy_lookup[{}] {name}", file.0),
            Query::SuppliersAt(file, site) => format!("suppliers_at[{}] {site:?}", file.0),
            Query::LazySuppliers(file, name) => format!("lazy_suppliers[{}] {name}", file.0),
            Query::VariableAt(file, site) => format!("variable_at[{}] {site:?}", file.0),
            Query::ResolvedUsesOf(file, name) => format!("resolve_uses_of[{}] {name}", file.0),
            Query::UsedPackages(file) => format!("used_packages[{}]", file.0),
            Query::SourcedBy(file) => format!("sourced_by[{}]", file.0),
            Query::VisibleNamesAt(file, site) => format!("visible_names_at[{}] {site:?}", file.0),
            Query::PackageNames(package, visibility) => {
                format!("package_names[p{}] {visibility:?}", package.0)
            },
            Query::AllPackageDependencies => "all_package_dependencies".to_string(),
            Query::PackageFetchDemand => "package_fetch_demand".to_string(),
            Query::AllWorkspaceFileDependencies => "all_workspace_file_dependencies".to_string(),
            Query::AllWorkspaceLoaderDependencies => {
                "all_workspace_loader_dependencies".to_string()
            },
            Query::AllWorkspacePackageDependencies => {
                "all_workspace_package_dependencies".to_string()
            },
            Query::DefaultSearchPathPackages => "default_search_path_packages".to_string(),
            Query::WorkspaceAnalysisLimit => "workspace_analysis_limit".to_string(),
            Query::DeferredReloadGroups => "deferred_reload_groups".to_string(),
            Query::PrivateCallersByTarget => "private_callers_by_target".to_string(),
            Query::SemanticIndex(file) => format!("semantic_index[{}]", file.0),
            Query::Exports(file) => format!("exports[{}]", file.0),
            Query::ExportWrites(file) => format!("export_writes[{}]", file.0),
            Query::ExportValues(file) => format!("export_values[{}]", file.0),
            Query::AttachedPackages(file) => format!("attached_packages[{}]", file.0),
            Query::AttachedPackagesAnywhere(file) => {
                format!("attached_packages_anywhere[{}]", file.0)
            },
            Query::InheritedLayers(file, view) => {
                format!("inherited_layers[{}] {view:?}", file.0)
            },
            Query::SourcingEdges(file) => format!("sourcing_edges[{}]", file.0),
            Query::CrossFileLayers(file, view) => {
                format!("cross_file_layers[{}] {view:?}", file.0)
            },
            Query::PackageResolve(package, name, visibility) => {
                format!("package_resolve[p{}] {name} {visibility:?}", package.0)
            },
        }
    }
}
