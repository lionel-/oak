use rustc_hash::FxHashSet;

use crate::imports::attached_export_may_bind;
use crate::imports::lazy_data_contains;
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

    fn unknown() -> Self {
        Self::from_definitions(Vec::new())
    }

    fn union(mut self, other: Self) -> Self {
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

/// What establishes a binding, before the walk considers layer certainty
/// and whether the name is used as a value or a callee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Binding {
    /// The requested evidence established no binding.
    Unresolved,
    /// A write or export directive may not run.
    Conditional(Condition),
    /// Oak lacks evidence to settle whether the name is bound.
    Incomplete(Missing),
    /// The name is bound even if its value is unknown.
    Definite,
    /// An attached dataset supplies the name. It binds only a value use
    /// (see [`Coverage::of()`](crate::lookup_walk::Coverage::of)).
    LazyData,
}

/// R decides at runtime whether this operation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Condition {
    Write,
    Export,
}

/// A fact Oak lacks that could establish a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Missing {
    /// The export directives are known, but not the names they select: an
    /// `exportPattern()` matches, or the package is `base`, which exports
    /// every binding it defines. Oak has neither the sources nor
    /// [`Package::export_names()`] to check for this name.
    ExportNames,
    /// On a possible attach, [`attached_export_may_bind()`] cannot rule
    /// out an export even without a matching pattern. `NAMESPACE` may be
    /// absent or unreadable, or Oak may not have parsed every pattern.
    /// Even with all directives parsed, a stub declaration can name the
    /// binding, as can an explicit or listed export after cycle recovery.
    ExportDirectives,
    /// An unread dataset index may supply the name on an attach.
    LazyDataIndex,
}

/// A package's answer for one name and projection. A definite binding
/// need not have a definition in that projection.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct PackageResolution<'db> {
    binding: Binding,
    source: PackageSource<'db>,
    /// Here or at a later re-export hop, a package's own conditional
    /// definition competes with a name it imports, so no single package
    /// supplies the name.
    competing_import: bool,
}

impl<'db> PackageResolution<'db> {
    pub(crate) fn new(binding: Binding, source: PackageSource<'db>) -> Self {
        Self {
            binding,
            source,
            competing_import: false,
        }
    }

    pub(crate) fn unresolved() -> Self {
        Self::new(Binding::Unresolved, PackageSource::default())
    }

    /// A successful `::` or `importFrom()` establishes the export, not a
    /// new value. Only a name with no evidence needs an unknown value.
    fn assume_exported(self) -> Self {
        match self.binding {
            Binding::Unresolved => Self::new(Binding::Definite, PackageSource::unknown()),
            Binding::Conditional(_) | Binding::Incomplete(_) => Self {
                binding: Binding::Definite,
                ..self
            },
            Binding::Definite => self,
            Binding::LazyData => unreachable!("Named exports do not include attached data"),
        }
    }

    /// An explicit or listed export can find a value in the namespace
    /// chain if the own write didn't run. A conditional directive can do
    /// the same without making the export definite.
    fn with_namespace_fallback(mut self) -> Self {
        if self.binding != Binding::Definite {
            self.source.has_unknown = true;
        }
        self
    }

    /// A dataset may mask an export but cannot weaken its binding or
    /// change which package supplies the export.
    fn with_possible_dataset(mut self) -> Self {
        if self.binding == Binding::Unresolved {
            return Self::new(
                Binding::Incomplete(Missing::LazyDataIndex),
                PackageSource::unknown(),
            );
        }
        self.source.has_unknown = true;
        self
    }

    pub(crate) fn binding(&self) -> Binding {
        self.binding
    }

    pub(crate) fn competing_import(&self) -> bool {
        self.competing_import
    }

    pub(crate) fn source(&self) -> &PackageSource<'db> {
        &self.source
    }

    pub(crate) fn into_source(self) -> PackageSource<'db> {
        self.source
    }
}

/// The source of a matching `importFrom()`, even when it is not installed.
pub(crate) enum Donor<'db> {
    Present(Package),
    Missing(&'db str),
}

/// The name and reader demand for bulk imports and attaches.
pub(crate) struct PackageLookup<'db> {
    db: &'db dyn Db,
    name: Name<'db>,
    projection: PackageProjection,
    declared_exports: bool,
}

impl<'db> PackageLookup<'db> {
    pub(crate) fn new(
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
        declared_exports: bool,
    ) -> Self {
        Self {
            db,
            name,
            projection,
            declared_exports,
        }
    }

    pub(crate) fn import(&self, package: Package) -> PackageResolution<'db> {
        package.exported_binding(
            self.db,
            self.name,
            self.projection,
            self.declared_exports.then_some(DeclaredExports {
                possible_attach: false,
            }),
        )
    }

    pub(crate) fn attach(&self, package: Package, possible_attach: bool) -> PackageResolution<'db> {
        package.attached_binding(
            self.db,
            self.name,
            self.projection,
            self.declared_exports
                .then_some(DeclaredExports { possible_attach }),
        )
    }
}

#[salsa::tracked]
impl<'db> Package {
    /// Resolve `name` against this package's top-level bindings.
    ///
    /// - `Exported` gates on [`Package::export_status()`]. Unlike
    ///   [`File::resolve_qualified_name()`] for `pkg::name`, it does not
    ///   assume a conditional `export()` ran in this package.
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
    /// is unresolved so it supplies neither definitions nor a binding.
    #[salsa::tracked(returns(clone), cycle_result = resolve_cycle_result)]
    pub(crate) fn resolve_projected_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> PackageResolution<'db> {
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
    ) -> PackageResolution<'db> {
        if visibility == NamespaceVisibility::Internal {
            return self.own_binding(db, name, projection);
        }
        let export = self.export_status(db, name.text(db));
        if export == ExportStatus::NotExported {
            return PackageResolution::unresolved();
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
            Some((_, imported)) => PackageResolution {
                binding: Binding::Definite,
                source: own.source.union(imported.source),
                competing_import: true,
            },
            None if matches!(export, ExportStatus::Explicit | ExportStatus::Listed) => {
                PackageResolution {
                    binding: Binding::Definite,
                    ..own.with_namespace_fallback()
                }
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
    ) -> PackageResolution<'db> {
        if projection != PackageProjection::Analysis {
            return binding_in_files(db, self.files(db), name, projection);
        }
        if let Some(declaration) = projection.declaration(db, self.name(db), name) {
            return PackageResolution::new(Binding::Definite, declaration);
        }
        let generated = binding_in_files(db, self.generated_files(db), name, projection);
        if generated.binding == Binding::Definite {
            return generated;
        }
        let sources = binding_in_files(db, self.source_files(db), name, projection);
        match (generated.binding, sources.binding) {
            (Binding::Unresolved, _) => sources,
            (_, Binding::Unresolved) => generated,
            _ => PackageResolution {
                source: generated.source.union(sources.source),
                ..sources
            },
        }
    }

    /// A matching `importFrom()` binds the name even if the donor is
    /// unavailable. Only an unmatched import returns `None`.
    pub(crate) fn named_import(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> Option<(Donor<'db>, PackageResolution<'db>)> {
        let donor = self.imported_from(db).get(name.text(db).as_str())?;
        let Some(package) = self.dependency(db, donor) else {
            let source = projection
                .declaration(db, donor, name)
                .unwrap_or_else(PackageSource::unknown);
            return Some((
                Donor::Missing(donor),
                PackageResolution::new(Binding::Definite, source),
            ));
        };
        Some((
            Donor::Present(package),
            package.resolve_named_export(db, name, projection),
        ))
    }

    fn resolve_named_export(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
    ) -> PackageResolution<'db> {
        self.exported_binding(db, name, projection, None)
            .assume_exported()
    }

    /// Repeated uses of the same name share the whole attach decision,
    /// including dataset membership on both export hits and misses. Only
    /// the finished lookup reads attaches here. Re-exports go through
    /// `resolve_named_export()`, never back through the search path.
    #[salsa::tracked(returns(clone))]
    fn attached_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
        checks: Option<DeclaredExports>,
    ) -> PackageResolution<'db> {
        // attachNamespace() copies datasets over exports. The resulting
        // binding is the same for every use; Coverage decides who skips it.
        match lazy_data_contains(db, self, name) {
            Some(true) => PackageResolution::new(Binding::LazyData, PackageSource::unknown()),
            Some(false) => self.exported_binding(db, name, projection, checks),
            None => self
                .exported_binding(db, name, projection, checks)
                .with_possible_dataset(),
        }
    }

    /// Attaches, imports and `::` share this single export decision. If
    /// namespace lookup establishes no binding, `checks: None` asks only
    /// about a conditional `export()` that could supply definitions.
    fn exported_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        projection: PackageProjection,
        checks: Option<DeclaredExports>,
    ) -> PackageResolution<'db> {
        let exported =
            self.resolve_projected_binding(db, name, NamespaceVisibility::Exported, projection);
        match exported.binding {
            Binding::Unresolved => {},
            // A pattern requires the write itself unless a conditional
            // directive can also export the name from the namespace chain.
            Binding::Conditional(Condition::Write) if self.has_conditional_export(db, name) => {
                return exported.with_namespace_fallback();
            },
            _ => return exported,
        }
        let evidence = match checks {
            Some(checks) => export_evidence(db, self, name, checks),
            None if self.has_conditional_export(db, name) => ExportEvidence::Conditional,
            None => ExportEvidence::Absent,
        };
        match evidence {
            ExportEvidence::Absent => exported,
            // A conditional directive admits own definitions, not imports.
            ExportEvidence::Conditional => {
                let own = self.resolve_projected_binding(
                    db,
                    name,
                    NamespaceVisibility::Internal,
                    projection,
                );
                PackageResolution {
                    binding: Binding::Conditional(Condition::Export),
                    ..own.with_namespace_fallback()
                }
            },
            ExportEvidence::Incomplete(missing) => {
                PackageResolution::new(Binding::Incomplete(missing), PackageSource::unknown())
            },
        }
    }

    /// A known export list settles both presence and absence. Depend on the
    /// answer for this name, not on unrelated edits to the donor's namespace.
    #[salsa::tracked(returns(copy))]
    fn has_conditional_export(self, db: &'db dyn SourceDb, name: Name<'db>) -> bool {
        self.export_names(db).is_none() &&
            self.namespace(db)
                .possible_exports
                .contains_str(name.text(db))
    }
}

/// A possible attach also checks whether missing metadata could hide an
/// export. Other attaches and bulk imports share one key per name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DeclaredExports {
    possible_attach: bool,
}

/// What metadata can add after namespace lookup found no binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum ExportEvidence {
    Absent,
    Conditional,
    Incomplete(Missing),
}

/// Cache the evidence per name, independently of projection and file text.
/// Only `SourceDb` queries are needed, so this cannot re-enter lookup.
#[salsa::tracked(returns(copy))]
fn export_evidence<'db>(
    db: &'db dyn SourceDb,
    package: Package,
    name: Name<'db>,
    checks: DeclaredExports,
) -> ExportEvidence {
    if matches!(
        package.export_status(db, name.text(db)),
        ExportStatus::Pattern | ExportStatus::Unrestricted
    ) && !package.exports_known(db)
    {
        return ExportEvidence::Incomplete(Missing::ExportNames);
    }
    if package.has_conditional_export(db, name) {
        return ExportEvidence::Conditional;
    }
    if checks.possible_attach && attached_export_may_bind(db, package, name) {
        return ExportEvidence::Incomplete(Missing::ExportDirectives);
    }
    ExportEvidence::Absent
}

impl File {
    /// Resolve a qualified name in this file's environment. `::` assumes
    /// the export succeeded, while `:::` searches only own bindings.
    /// Documentation also needs the named package, which may be absent
    /// even when analysis finds a shipped declaration.
    pub fn resolve_qualified_name<'db>(
        self,
        db: &'db dyn Db,
        package: Name<'db>,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        projection: PackageProjection,
    ) -> (Option<Package>, PackageSource<'db>) {
        let text = package.text(db).as_str();
        let package = self.package_by_name(db, text);
        let source = match (package, visibility) {
            (Some(package), NamespaceVisibility::Exported) => {
                package.resolve_named_export(db, name, projection).source
            },
            (Some(package), NamespaceVisibility::Internal) => {
                let own = package.resolve_projected_binding(db, name, visibility, projection);
                match own.binding {
                    Binding::Unresolved => PackageSource::unknown(),
                    _ => own.source,
                }
            },
            (None, _) => projection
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
) -> PackageResolution<'db> {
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
                Binding::Conditional(Condition::Write)
            };
        }
        definitions.extend(hits);
    }
    if binding == Binding::Unresolved {
        return PackageResolution::unresolved();
    }
    if projection == PackageProjection::Sources {
        definitions.retain(|definition| {
            let origin = definition.file(db);
            !origin
                .package(db)
                .is_some_and(|owner| owner.generated_files(db).contains(&origin))
        });
    }
    PackageResolution::new(binding, PackageSource::from_definitions(definitions))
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
) -> PackageResolution<'db> {
    record(
        db,
        Recovery::PackageResolve(package, name, visibility, projection),
    );
    log::warn!(
        "Cyclic NAMESPACE re-export of `{}` detected at `{}`. Resolving to no candidates.",
        name.text(db).as_str(),
        package.name(db),
    );
    PackageResolution::unresolved()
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
    pub(crate) fn is_base(self, db: &dyn SourceDb) -> bool {
        self.name(db) == "base"
    }

    /// Classify how the package exports `name` using metadata and export
    /// names alone, without fetched sources. [`ExportStatus::Pattern`] is not
    /// proof of a binding. It permits export only if the package defines the
    /// name itself.
    ///
    /// Known export names replace pattern matching and `base`'s unrestricted
    /// exports, even when sources are fetched: they are R's own export list
    /// for the installed build, while sources can define bindings the build
    /// doesn't export or omit bindings created at load time. `export()` is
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

        if self.is_base(db) {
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
