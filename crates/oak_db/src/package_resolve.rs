use rustc_hash::FxHashSet;

use crate::recovery::record;
use crate::recovery::Recovery;
use crate::stub_declarations;
use crate::stub_file;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceDb;

/// Which definitions of a package binding to return, including when a
/// re-export leads to another package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageProjection {
    /// All definitions in the package's files, as in [`Package::resolve()`].
    All,
    /// Prefer a shipped declaration, then generated bindings, then sources.
    Analysis,
    /// Source definitions for navigation, never generated or shipped stubs.
    Sources,
}

impl PackageProjection {
    pub(crate) fn declaration<'db>(
        self,
        db: &'db dyn Db,
        package: &str,
        name: Name<'db>,
    ) -> Option<PackageSource<'db>> {
        if self != Self::Analysis {
            return None;
        }
        let file = stub_file(db, package)?;
        stub_declarations(db, file).declaration(name.text(db))?;
        Some(PackageSource::from_definitions(
            file.resolve_export(db, name),
        ))
    }
}

/// The projected values of a package binding. An unknown value can occur
/// alone or alongside definitions, for example when a dataset may mask them.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::SalsaValue)]
pub struct PackageSource<'db> {
    definitions: Vec<Definition<'db>>,
    has_unknown: bool,
}

impl<'db> PackageSource<'db> {
    fn from_definitions(definitions: Vec<Definition<'db>>) -> Self {
        Self {
            has_unknown: definitions.is_empty(),
            definitions,
        }
    }

    pub(crate) fn unknown() -> Self {
        Self::from_definitions(Vec::new())
    }

    pub(crate) fn union(mut self, other: Self) -> Self {
        self.definitions.extend(other.definitions);
        self.has_unknown |= other.has_unknown;
        self
    }

    pub fn definitions(&self) -> &[Definition<'db>] {
        &self.definitions
    }

    /// Whether a value reader must include Unknown alongside any literals.
    pub fn has_unknown(&self) -> bool {
        self.has_unknown
    }

    pub fn into_definitions(self) -> Vec<Definition<'db>> {
        self.definitions
    }
}

/// Whether a lookup can pass this binding, assuming it reaches the layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Binding {
    #[default]
    Unresolved,
    Conditional,
    Definite,
}

/// The namespace's answer, before an attach or import exposes the name.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct Resolution<'db> {
    pub(crate) binding: Binding,
    pub(crate) source: PackageSource<'db>,
    /// A conditional own write competes with an import, possibly at a
    /// later hop. No single package accounts for both alternatives.
    pub(crate) mixed: bool,
}

impl<'db> Resolution<'db> {
    fn definite(source: PackageSource<'db>) -> Self {
        Self {
            binding: Binding::Definite,
            source,
            mixed: false,
        }
    }

    /// A qualified read or named import requires a value even on a miss.
    fn required(self) -> PackageSource<'db> {
        match self.binding {
            Binding::Unresolved => PackageSource::unknown(),
            _ => self.source,
        }
    }

    /// An explicit or listed export can find a value in the exporter's
    /// namespace chain when the own write didn't run.
    fn guaranteed_export(self) -> Self {
        match self.binding {
            Binding::Definite => self,
            _ => Self::definite(self.source.union(PackageSource::unknown())),
        }
    }
}

/// The source of a matching `importFrom()`, even when it is not installed.
pub(crate) enum Donor<'db> {
    Present(Package),
    Missing(&'db str),
}

#[salsa::tracked]
impl<'db> Package {
    /// Resolve `name` against this package's top-level bindings.
    ///
    /// - `Exported` (R's `pkg::name`) gates on [`Package::export_status()`]:
    ///   the package's NAMESPACE `export()` and `exportPattern()` directives,
    ///   or its known export names. An internal binding is invisible even if
    ///   it exists.
    /// - `Internal` (R's `pkg:::name`) returns any top-level binding regardless
    ///   of `NAMESPACE`. R looks up `pkg:::name` in the namespace environment
    ///   without searching its imports, so this lookup does not follow
    ///   `importFrom()`, even for re-exported names.
    ///
    /// Iterates [`Package::files`] and aggregates each file's
    /// [`File::resolve_export`] for `name`.
    ///
    /// Returns a `Vec` because a package's namespace can carry more than one
    /// binding per name. A common pattern is a top-level stub overridden from
    /// an `.onLoad` hook via `<<-`:
    ///
    /// ```r
    /// # R/foo.R
    /// foo <- function() stop("not loaded yet")
    ///
    /// # R/zzz.R
    /// .onLoad <- function(libname, pkgname) {
    ///   foo <<- function() "real implementation"
    /// }
    /// ```
    ///
    /// Both bindings live in the package namespace; both come back as
    /// candidates. Conditional fan-out within a single file (e.g.
    /// `if cond x <- 1 else x <- 2`) surfaces here the same way.
    ///
    /// Returns an empty `Vec` when neither the package nor an eligible
    /// re-export provides a definition. Also returns an empty `Vec` when
    /// `Exported` is requested and [`Package::export_status()`] excludes the name.
    pub fn resolve(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> Vec<Definition<'db>> {
        self.resolve_projected(db, name, visibility, PackageProjection::All)
    }

    /// Apply the visibility and re-export rules of [`Self::resolve()`] to
    /// one projection. A conditional write leaves the next tier or a
    /// permitted re-export reachable. Keep candidates even when
    /// [`Definition::function()`] cannot identify their values.
    /// `Analysis` and `Sources` return each definition once, in lookup order.
    pub fn resolve_projected(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> Vec<Definition<'db>> {
        self.resolve_projected_binding(db, name, visibility, projection)
            .source
            .into_definitions()
    }

    /// Re-exports can revisit the same package and name. The cycle fallback
    /// supplies no candidates, like an import whose donor is unavailable.
    #[salsa::tracked(returns(clone), cycle_result = resolve_cycle_result)]
    pub(crate) fn resolve_projected_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        let mut resolved = self.resolve_namespace_binding(db, name, visibility, projection);
        if projection != PackageProjection::All && resolved.source.definitions.len() > 1 {
            let mut seen = FxHashSet::default();
            resolved
                .source
                .definitions
                .retain(|definition| seen.insert(*definition));
        }
        resolved
    }

    fn resolve_namespace_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        if visibility == NamespaceVisibility::Internal {
            return self.own_binding(db, name, projection);
        }
        let export = self.export_status(db, name.text(db));
        if export == ExportStatus::NotExported {
            return Resolution::default();
        }
        let own = self.own_binding(db, name, projection);
        if own.binding == Binding::Definite {
            return own;
        }
        let import = if export.follows_imports() {
            self.named_import(db, name, projection)
        } else {
            None
        };
        match import {
            Some((_, imported)) if own.binding == Binding::Unresolved => imported,
            Some((_, imported)) => Resolution {
                binding: Binding::Definite,
                source: own.source.union(imported.source),
                mixed: true,
            },
            None if matches!(export, ExportStatus::Explicit | ExportStatus::Listed) => {
                own.guaranteed_export()
            },
            None => own,
        }
    }

    /// All projections test the exporting files before filtering targets.
    /// Analysis reads generated bindings first and can skip the sources
    /// only when the generated tier binds the name on every path.
    fn own_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        if projection != PackageProjection::Analysis {
            return binding_in_files(db, self.files(db), name, projection);
        }
        if let Some(declaration) = projection.declaration(db, self.name(db), name) {
            return Resolution::definite(declaration);
        }
        let generated = binding_in_files(db, self.generated_files(db), name, projection);
        if generated.binding == Binding::Definite {
            return generated;
        }
        let sources = binding_in_files(db, self.source_files(db), name, projection);
        match (generated.binding, sources.binding) {
            (Binding::Unresolved, _) => sources,
            (_, Binding::Unresolved) => generated,
            _ => Resolution {
                source: generated.source.union(sources.source),
                ..sources
            },
        }
    }

    /// R requires the donor to export the name for `importFrom()` to
    /// succeed. For a pattern that requires the write itself. For a
    /// conditional `export()` it requires the directive, not the write.
    pub(crate) fn named_import(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Option<(Donor<'db>, Resolution<'db>)> {
        let donor = self.imported_from(db).get(name.text(db).as_str())?;
        let Some(package) = self.dependency(db, donor) else {
            let source = projection
                .declaration(db, donor, name)
                .unwrap_or_else(PackageSource::unknown);
            return Some((Donor::Missing(donor), Resolution::definite(source)));
        };
        Some((
            Donor::Present(package),
            package.required_export(db, name, projection),
        ))
    }

    /// A successful `pkg::name` or `importFrom(pkg, name)` requires the
    /// export. A pattern alone requires the write. A conditional `export()`
    /// can also find a fallback value in the namespace chain.
    fn required_export(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        let exported = self.exported_binding(db, name, projection);
        match exported.binding {
            Binding::Definite => exported,
            Binding::Unresolved if self.has_conditional_export(db, name) => {
                self.conditional_export(db, name, projection)
            },
            _ => Resolution::definite(exported.required()),
        }
    }

    /// A conditional `export()` can supply a namespace fallback when a
    /// pattern's own write did not run. The directive may also not run,
    /// so the fallback changes the possible values, not the binding.
    pub(crate) fn exported_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        let exported =
            self.resolve_projected_binding(db, name, NamespaceVisibility::Exported, projection);
        if exported.binding == Binding::Conditional && self.has_conditional_export(db, name) {
            return Resolution {
                binding: Binding::Conditional,
                ..exported.guaranteed_export()
            };
        }
        exported
    }

    /// A known export list settles both presence and absence. Depend on the
    /// answer for this name, not on unrelated edits to the donor's namespace.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn has_conditional_export(self, db: &'db dyn SourceDb, name: Name<'db>) -> bool {
        self.export_names(db).is_none() &&
            self.namespace(db)
                .possible_exports
                .contains_str(name.text(db))
    }

    /// Candidates if the conditional directive runs. Only own definitions
    /// are visible through this directive, not the package's imports.
    pub(crate) fn conditional_export(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Resolution<'db> {
        self.resolve_projected_binding(db, name, NamespaceVisibility::Internal, projection)
            .guaranteed_export()
    }
}

impl File {
    /// Resolve a qualified name in this file's environment. Documentation
    /// also needs the named package, which may be absent even on a stub hit.
    pub fn resolve_namespace<'db>(
        self,
        db: &'db dyn Db,
        package: Name<'db>,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> (Option<Package>, PackageSource<'db>) {
        let text = package.text(db).as_str();
        let package = self.package_by_name(db, text);
        let source = match package {
            Some(package) => match visibility {
                NamespaceVisibility::Exported => {
                    package.required_export(db, name, projection).source
                },
                NamespaceVisibility::Internal => package
                    .resolve_projected_binding(db, name, visibility, projection)
                    .required(),
            },
            None => projection
                .declaration(db, text, name)
                .unwrap_or_else(PackageSource::unknown),
        };
        (package, source)
    }
}

/// Check the exporting file, not the target of a `source()` forward. A
/// generated definition can settle the binding even when the projection
/// excludes it as a navigation target.
fn binding_in_files<'db>(
    db: &'db dyn Db,
    files: &[File],
    name: Name<'db>,
    projection: PackageProjection,
) -> Resolution<'db> {
    let mut binding = Binding::Unresolved;
    let mut definitions = Vec::new();
    for &file in files {
        let hits = file.resolve_export(db, name);
        if hits.is_empty() {
            continue;
        }
        if binding != Binding::Definite {
            binding = if file.export_is_bound(db, name) {
                Binding::Definite
            } else {
                Binding::Conditional
            };
        }
        definitions.extend(hits);
    }
    if binding == Binding::Unresolved {
        return Resolution::default();
    }
    if projection == PackageProjection::Sources {
        definitions.retain(|definition| {
            let origin = definition.file(db);
            !origin
                .package(db)
                .is_some_and(|owner| owner.generated_files(db).contains(&origin))
        });
    }
    Resolution {
        binding,
        source: PackageSource::from_definitions(definitions),
        mixed: false,
    }
}

/// Return no candidates when re-export resolution revisits the same query key.
/// This matches a re-export with no known definition or declaration.
fn resolve_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    package: Package,
    name: Name<'db>,
    visibility: NamespaceVisibility,
    projection: PackageProjection,
) -> Resolution<'db> {
    record(
        db,
        Recovery::PackageResolve(package, name, visibility, projection),
    );
    log::warn!(
        "Cyclic NAMESPACE re-export of `{}` detected at `{}`. Resolving to no candidates.",
        name.text(db).as_str(),
        package.name(db),
    );
    Resolution::default()
}

/// How a package's `NAMESPACE` exports a name, from
/// [`Package::export_status()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStatus {
    /// Listed in `export()`. The name may be a re-export that the package
    /// brings in with `importFrom()`.
    Explicit,
    /// In the package's known export names ([`Package::export_names()`])
    /// but not listed in `export()`. The names cover `base` and the matches
    /// of `exportPattern()`, which apply only to the namespace's own
    /// bindings, not to its imports. The package exports the name even when
    /// no definition resolves.
    Listed,
    /// Matched by `exportPattern()` but not listed in `export()`, with export
    /// names unknown. Patterns apply only to the namespace's own bindings,
    /// not to its imports.
    Pattern,
    /// The package has no `NAMESPACE` (`base`) and its export names are
    /// unknown, so every top-level binding is exported.
    Unrestricted,
    NotExported,
}

impl ExportStatus {
    /// Whether `pkg::name` may follow `importFrom()` when the package has
    /// no definition of its own. Pattern matches alone do not allow this.
    pub fn follows_imports(self) -> bool {
        match self {
            ExportStatus::Explicit | ExportStatus::Unrestricted => true,
            ExportStatus::Listed | ExportStatus::Pattern | ExportStatus::NotExported => false,
        }
    }
}

impl Package {
    /// Classify how the package exports `name` using metadata and export
    /// names alone, without fetched sources. [`ExportStatus::Pattern`] is not
    /// proof of a binding. It permits export only if the package defines the
    /// name itself.
    ///
    /// Known export names replace pattern matching and `base`'s unrestricted
    /// exports, even when sources are fetched: they are R's own export list
    /// for the installed build, while sources can define bindings the build
    /// doesn't export or miss bindings created at load time. `export()` is
    /// checked first, so an explicit export keeps following `importFrom()`.
    pub fn export_status(self, db: &dyn SourceDb, name: &str) -> ExportStatus {
        let listed = self.export_names(db).map(|names| {
            names
                .binary_search_by(|listed| listed.as_str().cmp(name))
                .is_ok()
        });
        let listed_status = |listed: bool| match listed {
            true => ExportStatus::Listed,
            false => ExportStatus::NotExported,
        };

        if self.name(db) == "base" {
            return listed.map_or(ExportStatus::Unrestricted, listed_status);
        }
        if self.namespace(db).exports.contains_str(name) {
            return ExportStatus::Explicit;
        }
        if let Some(listed) = listed {
            return listed_status(listed);
        }
        if self.export_patterns(db).is_match(name) {
            return ExportStatus::Pattern;
        }
        ExportStatus::NotExported
    }
}
