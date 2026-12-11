//! Keeps failure reports independent of Salsa identities.

use std::collections::BTreeMap;
use std::fmt::Write;

use oak_semantic::fuzz::Program;

use crate::classify_in_package;
use crate::PackagePlacement;

pub(super) const SCRIPT_ROOT: &str = "w";

pub(super) const LIBRARY_ROOT: &str = "libs";

/// Parent of every workspace package's own root.
pub(super) const PACKAGE_ROOT: &str = "p";

/// Index into [`WorkspaceSpec::files`]. Stable across edits so operations keep
/// naming the same file.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileId(pub(crate) usize);

/// Index into [`WorkspaceSpec::packages`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PackageId(pub(crate) usize);

/// Determines the root against which relative `source()` paths resolve.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Owner {
    /// A loose script under the scripts workspace root.
    Script,
    /// An `R/` file of a workspace package, under that package's own root.
    Package(PackageId),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSpec {
    pub(crate) owner: Owner,
    /// Relative to the owning root because `source()` resolves from `anchor_dir()`.
    pub(crate) path: String,
    pub(crate) program: Program,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum PackageKind {
    /// Has its own root at `p/{name}` and can own files.
    Workspace,
    /// Sits in the library root with metadata but no files.
    Library,
}

/// One `importFrom(from, name)` directive.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Reexport {
    pub(crate) name: String,
    /// Keeps the import dangling when its source package is removed.
    pub(crate) from: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PackageSpec {
    pub(crate) name: String,
    pub(crate) kind: PackageKind,
    /// Rendered as `export()` directives.
    pub(crate) exports: Vec<String>,
    /// Rendered as `importFrom()` directives.
    pub(crate) reexports: Vec<Reexport>,
    /// The workspace `DESCRIPTION` `Collate:` order. `None` collates every
    /// direct `R/` child; omitted entries become standalone scripts.
    #[serde(default)]
    pub(crate) collate: Option<Vec<String>>,
    /// Rendered as `exportPattern()` directives, after `export()`.
    #[serde(default)]
    pub(crate) export_patterns: Vec<String>,
}

impl PackageSpec {
    /// Directory holding the package's `DESCRIPTION` and `NAMESPACE`. A
    /// `Workspace` package's directory is also its root. A `Library`
    /// package's sits inside the shared library root.
    pub(super) fn directory(&self) -> String {
        match self.kind {
            PackageKind::Workspace => format!("{PACKAGE_ROOT}/{}", self.name),
            PackageKind::Library => format!("{LIBRARY_ROOT}/{}", self.name),
        }
    }

    /// Shared by reporting and materialization so both use the same directives.
    pub(super) fn namespace_text(&self) -> String {
        let mut out = String::new();
        for export in &self.exports {
            let _ = writeln!(out, "export({export})");
        }
        for pattern in &self.export_patterns {
            let escaped = pattern.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(out, "exportPattern(\"{escaped}\")");
        }
        for reexport in &self.reexports {
            let _ = writeln!(out, "importFrom({}, {})", reexport.from, reexport.name);
        }
        out
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct WorkspaceSpec {
    /// Includes `base` when `source()` or `library()` needs it to resolve.
    pub(crate) installed: Vec<String>,
    pub(crate) packages: Vec<PackageSpec>,
    /// Indexed by [`FileId`]. Order is script order or package collation order.
    pub(crate) files: Vec<FileSpec>,
    #[serde(default)]
    pub(crate) facts: FactsSpec,
    /// Dependency lists keyed by installed or modeled package name.
    ///
    /// For installed and [`PackageKind::Library`] packages, a missing entry
    /// means no `DESCRIPTION` and unknown [`crate::Package::depends()`]. An
    /// empty list means a `DESCRIPTION` with no `Depends:` field.
    /// [`PackageKind::Workspace`] packages always have a `DESCRIPTION`, so a
    /// missing entry also means an omitted `Depends:` field.
    #[serde(default)]
    pub(crate) depends: BTreeMap<String, Vec<String>>,
}

/// An edit to one package's dependency list. Depending on the package kind,
/// it can also create or remove its `DESCRIPTION` (see [`WorkspaceSpec::depends`]).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DependsEdit {
    pub(crate) package: String,
    /// The replacement [`WorkspaceSpec::depends`] entry. `None` removes it.
    pub(crate) depends: Option<Vec<String>>,
}

impl DependsEdit {
    pub(super) fn apply(&self, depends: &mut BTreeMap<String, Vec<String>>) {
        match &self.depends {
            Some(names) => {
                depends.insert(self.package.clone(), names.clone());
            },
            None => {
                depends.remove(&self.package);
            },
        }
    }

    pub(super) fn render(&self) -> String {
        match &self.depends {
            Some(depends) => format!("depends {} {depends:?}", self.package),
            None => format!("depends {} removed", self.package),
        }
    }
}

/// Removes one package's re-export of a name, its `importFrom(from, name)`
/// directive. Validation allows a package one re-export per name, so the
/// package and the name identify the edge. A package without that re-export
/// is left unchanged, so mutations of the initial edges never invalidate a
/// history that removes one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReexportRemoval {
    pub(crate) package: PackageId,
    pub(crate) name: String,
}

impl ReexportRemoval {
    pub(super) fn apply(&self, packages: &mut [PackageSpec]) {
        if let Some(package) = packages.get_mut(self.package.0) {
            package
                .reexports
                .retain(|reexport| reexport.name != self.name);
        }
    }

    pub(super) fn render(&self) -> String {
        format!("remove reexport [p{}] {}", self.package.0, self.name)
    }
}

/// Packages eligible for a [`WorkspaceSpec::depends`] entry. Excludes `base`,
/// whose `DESCRIPTION` has no `Depends:` field.
pub(super) fn depends_owners<'a>(
    installed: &'a [String],
    packages: &'a [PackageSpec],
) -> impl Iterator<Item = &'a str> {
    installed
        .iter()
        .map(String::as_str)
        .chain(packages.iter().map(|package| package.name.as_str()))
        .filter(|name| *name != "base")
}

/// Models the inputs written by `oak_scan`'s `merge_package_facts()`,
/// `record_package_facts_failure()` and `set_facts_may_be_computed()`.
///
/// Facts are always recorded at the package's current
/// `Package::description_revision()`, including after a `Depends` edit moves
/// it, so a revision field either matches the current revision or is unset. That
/// leaves an installed package pending while `may_be_computed` is true and
/// neither ingestion nor failure has been recorded.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FactsSpec {
    /// `PackageJobs::facts_may_be_computed()`.
    #[serde(default)]
    pub(crate) may_be_computed: bool,
    /// Keyed by the name of an installed package or a [`PackageKind::Library`]
    /// package, the packages a host computes facts for. A package without an
    /// entry has [`PackageFacts::default()`].
    #[serde(default)]
    pub(crate) packages: BTreeMap<String, PackageFacts>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PackageFacts {
    /// `Package::export_names()`: `None` unknown, `Some` the complete list.
    #[serde(default)]
    pub(crate) export_names: Option<Vec<String>>,
    /// Whether `Package::facts_revision()` is the current revision.
    #[serde(default)]
    pub(crate) ingested: bool,
    /// Whether `Package::facts_failed_revision()` is the current revision.
    #[serde(default)]
    pub(crate) failed: bool,
}

/// One host write to [`FactsSpec`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum FactsEdit {
    /// Replaces export names and records ingestion at the current revision,
    /// as `oak_scan`'s `merge_package_facts()` does.
    Ingest {
        package: String,
        export_names: Option<Vec<String>>,
    },
    /// `record_package_facts_failure()` at the current revision. Earlier names
    /// and ingestion stay recorded, as in `oak_scan`.
    Fail { package: String },
    /// `set_facts_may_be_computed()`.
    Jobs(bool),
}

impl FactsSpec {
    pub(super) fn apply(&mut self, edit: &FactsEdit) {
        match edit {
            FactsEdit::Ingest {
                package,
                export_names,
            } => {
                let facts = self.packages.entry(package.clone()).or_default();
                facts.export_names = export_names.clone();
                facts.ingested = true;
            },
            FactsEdit::Fail { package } => {
                self.packages.entry(package.clone()).or_default().failed = true;
            },
            FactsEdit::Jobs(value) => self.may_be_computed = *value,
        }
    }

    fn render(&self, out: &mut String) {
        if self.may_be_computed {
            let _ = writeln!(out, "  facts may be computed");
        }
        for (name, facts) in &self.packages {
            let _ = writeln!(out, "  facts {name}: {}", facts.render());
        }
    }
}

impl PackageFacts {
    fn render(&self) -> String {
        let names = match &self.export_names {
            Some(names) => format!("exports {names:?}"),
            None => "exports unknown".to_string(),
        };
        format!(
            "{names}, ingested {}, failed {}",
            self.ingested, self.failed
        )
    }
}

impl FactsEdit {
    /// The package written, `None` for the job capability.
    pub(super) fn package(&self) -> Option<&str> {
        match self {
            FactsEdit::Ingest { package, .. } | FactsEdit::Fail { package } => Some(package),
            FactsEdit::Jobs(_) => None,
        }
    }

    pub(super) fn render(&self) -> String {
        match self {
            FactsEdit::Ingest {
                package,
                export_names: Some(names),
            } => format!("facts ingest {package} {names:?}"),
            FactsEdit::Ingest {
                package,
                export_names: None,
            } => format!("facts ingest {package} unknown"),
            FactsEdit::Fail { package } => format!("facts fail {package}"),
            FactsEdit::Jobs(value) => format!("facts jobs {value}"),
        }
    }
}

/// Uses `classify_in_package()` so the fuzz model assigns package files to the
/// same collation as the scanner.
pub(super) fn is_collation_member(relative: &str) -> bool {
    let root = std::path::Path::new(PACKAGE_ROOT);
    classify_in_package(root, &root.join(relative)) == PackagePlacement::File
}

/// Restricts the name's spelling, but does not exclude R keywords or literals.
/// Scenario validation also checks that the NAMESPACE parser retains each name.
pub(super) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

impl WorkspaceSpec {
    pub(super) fn file(&self, id: FileId) -> &FileSpec {
        &self.files[id.0]
    }

    pub(super) fn file_mut(&mut self, id: FileId) -> &mut FileSpec {
        &mut self.files[id.0]
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = FileId> {
        (0..self.files.len()).map(FileId)
    }

    /// Whether a host computes facts for the package named `name`: an
    /// installed package or a [`PackageKind::Library`] package.
    pub(super) fn is_facts_target(&self, name: &str) -> bool {
        self.facts_targets().any(|target| target == name)
    }

    /// Names of [`Self::is_facts_target()`] packages, installed ones first.
    pub(super) fn facts_targets(&self) -> impl Iterator<Item = &str> {
        let library = self
            .packages
            .iter()
            .filter(|package| package.kind == PackageKind::Library)
            .map(|package| package.name.as_str());
        self.installed.iter().map(String::as_str).chain(library)
    }

    pub(super) fn description_path(&self, name: &str) -> String {
        match self.packages.iter().find(|package| package.name == name) {
            Some(package) => format!("{}/DESCRIPTION", package.directory()),
            None => format!("{LIBRARY_ROOT}/{name}/DESCRIPTION"),
        }
    }

    /// `None` when the package has no `DESCRIPTION` (see [`Self::depends`]).
    pub(super) fn description_text(&self, name: &str) -> Option<String> {
        self.render_description(name, self.depends.get(name).map(Vec::as_slice))
    }

    /// Renders `name`'s `DESCRIPTION` as if `depends` were its
    /// [`Self::depends`] entry. `Version:` is required for
    /// `Description::parse()`, even without `Collate:`.
    pub(super) fn render_description(
        &self,
        name: &str,
        depends: Option<&[String]>,
    ) -> Option<String> {
        let package = self.packages.iter().find(|package| package.name == name);
        let is_workspace = package.is_some_and(|package| package.kind == PackageKind::Workspace);
        if !is_workspace && depends.is_none() {
            return None;
        }

        let mut out = String::new();
        let _ = writeln!(out, "Package: {name}");
        let _ = writeln!(out, "Version: 1.0.0");
        if let Some(depends) = depends.filter(|depends| !depends.is_empty()) {
            let _ = writeln!(out, "Depends: {}", depends.join(", "));
        }
        if let Some(collate) = package.and_then(|package| package.collate.as_ref()) {
            let quoted: Vec<String> = collate.iter().map(|name| format!("'{name}'")).collect();
            let _ = writeln!(out, "Collate: {}", quoted.join(" "));
        }
        Some(out)
    }

    pub(super) fn root_path(&self, owner: Owner) -> String {
        match owner {
            Owner::Script => SCRIPT_ROOT.to_string(),
            Owner::Package(id) => self.packages[id.0].directory(),
        }
    }

    pub(super) fn absolute_path(&self, id: FileId) -> String {
        let file = self.file(id);
        format!("{}/{}", self.root_path(file.owner), file.path)
    }

    /// Indents file bodies to distinguish R code from report metadata.
    pub(super) fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "  installed: {}", self.installed.join(", "));
        for (index, package) in self.packages.iter().enumerate() {
            let _ = writeln!(out, "  [p{index}] {} ({:?})", package.name, package.kind);
            for line in package.namespace_text().lines() {
                let _ = writeln!(out, "      | {line}");
            }
        }
        self.facts.render(&mut out);
        for (name, depends) in &self.depends {
            let _ = writeln!(out, "  depends {name}: {}", depends.join(", "));
        }
        for id in self.ids() {
            let _ = writeln!(out, "  [{}] {}", id.0, self.absolute_path(id));
            for line in self.file(id).program.render().text.lines() {
                let _ = writeln!(out, "      | {line}");
            }
        }
        out
    }
}
