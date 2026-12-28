use std::borrow::Cow;

use rustc_hash::FxHashSet;

use crate::db::root_package_index;
use crate::imports::lazy_data_contains;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::stub_declarations;
use crate::stub_file;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::FunctionId;
use crate::LiveRoot;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceDb;

/// Function literals that can supply this value. A non-literal definition
/// or a supplier without a known value contributes `Unknown` instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::SalsaValue)]
pub struct PackageValue<'db> {
    functions: Vec<FunctionId<'db>>,
    has_unknown: bool,
}

impl<'db> PackageValue<'db> {
    pub(crate) fn unknown() -> Self {
        Self {
            functions: Vec::new(),
            has_unknown: true,
        }
    }

    fn add(&mut self, db: &'db dyn Db, definitions: impl IntoIterator<Item = Definition<'db>>) {
        for definition in definitions {
            match definition.function(db) {
                Some(function) => self.functions.push(function),
                None => self.has_unknown = true,
            }
        }
    }

    fn add_declaration(&mut self, db: &'db dyn Db, file: File, name: Name<'db>) {
        let definitions = file.resolve_export(db, name);
        self.has_unknown |= definitions.is_empty();
        self.add(db, definitions);
    }

    pub fn functions(&self) -> &[FunctionId<'db>] {
        &self.functions
    }

    pub fn has_unknown(&self) -> bool {
        self.has_unknown
    }
}

/// Namespace evidence available before any package file is indexed.
/// A relay may have its own write, even when its donor has a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum DeclaredBinding<'db> {
    /// The package itself has an eligible shipped declaration.
    Shipped,
    /// A list or directive establishes the name, not a declaration.
    Export,
    /// An explicit re-export, with the donor if one declares the name.
    Relay(Option<DeclaredDonor<'db>>),
    /// Metadata does not establish a binding. A pattern alone is not one.
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct DeclaredDonor<'db> {
    pub(crate) package: Name<'db>,
    /// The entry package imports the name from this donor itself.
    pub(crate) direct: bool,
}

/// What establishes a binding, before the walk considers layer certainty
/// and whether the name is used as a value or a callee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Binding {
    /// No binding was established.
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
    /// On a possible attach without a complete export list, an unreadable
    /// or absent `NAMESPACE`, conditional exports or patterns can hide an
    /// export. Recovery can also leave an explicit or listed export unresolved.
    ExportDirectives,
    /// An unread dataset index may supply the name on an attach.
    LazyDataIndex,
}

/// The real writes and selected import edge for one namespace. Only
/// `namespace_decision` recurses, and only on a potential re-export ring.
/// Value, supplier and site lookups follow the edges left after recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
struct Decision<'db> {
    binding: Binding,
    own: Option<Own>,
    rest: Rest<'db>,
}

/// The package files that supply the value in the absence of a declaration.
/// Navigation includes all files for a selected own binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum Own {
    Generated,
    Sources,
    GeneratedAndSources,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum Rest<'db> {
    None,
    Import(Donor<'db>),
    Export,
    NamespaceFallback,
}

/// An alternative with no definition to visit. Incomplete export metadata
/// and unread data are uncertainty, not evidence of another supplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub enum NoSite<'db> {
    /// An export directive or list names a binding with no known write.
    Export(Package),
    /// A named lookup requires a binding the selected package did not resolve.
    Required(Package),
    /// A named package is absent from the lookup environment.
    Missing(Name<'db>),
    /// If the conditional own write did not run, an export can find a
    /// different binding in the namespace chain.
    NamespaceFallback(Package),
    /// A shipped declaration supplies the name in the absence of base.
    MissingBase,
    /// An attached dataset supplies the name instead of a package file.
    LazyData(Package),
}

/// Package-file targets, in file order and including repeated forwards.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::SalsaValue)]
pub struct PackageSites<'db> {
    definitions: Vec<Definition<'db>>,
    without_site: Vec<NoSite<'db>>,
    competing_import: bool,
}

impl<'db> PackageSites<'db> {
    pub fn definitions(&self) -> &[Definition<'db>] {
        &self.definitions
    }

    pub fn without_site(&self) -> &[NoSite<'db>] {
        &self.without_site
    }

    /// Two suppliers can compete even when both have sites.
    pub fn competing_import(&self) -> bool {
        self.competing_import
    }
}

/// The source of a matching `importFrom()`, even when it is not installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum Donor<'db> {
    Present(Package),
    Missing(Name<'db>),
}

/// Which package the walk consulted, including layers with no binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum Origin<'db> {
    Namespace(Package, NamespaceVisibility),
    Missing(Name<'db>),
    MissingBase,
    NotImported,
}

/// The walk reads coverage and the key of the first supplier. A donor
/// switch can change site provenance while the value stays the same.
/// Each reader depends on its own tracked result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub struct PackageResolution<'db> {
    name: Name<'db>,
    pub(crate) origin: Origin<'db>,
    binding: Binding,
    uncertainty: Option<ValueUncertainty>,
}

/// Neither case changes which real sites navigation can offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum ValueUncertainty {
    /// A dataset may mask the export. Include both the value and Unknown.
    PossibleDataset,
    /// An attach replay supplies sites but only Unknown for the value.
    Opaque,
}

impl<'db> PackageResolution<'db> {
    fn new(name: Name<'db>, origin: Origin<'db>, binding: Binding) -> Self {
        Self {
            name,
            origin,
            binding,
            uncertainty: None,
        }
    }

    pub(crate) fn missing_base(db: &'db dyn Db, name: Name<'db>) -> Self {
        let binding = if declaration(db, "base", name).is_some() {
            Binding::Definite
        } else {
            Binding::Unresolved
        };
        Self::new(name, Origin::MissingBase, binding)
    }

    pub(crate) fn binding(self) -> Binding {
        self.binding
    }

    /// The first declaration reached before any own write. A conditional
    /// write leaves no unique supplier unless a declaration covers it too.
    pub fn declared_by(self, db: &'db dyn Db) -> Option<Package> {
        let Origin::Namespace(package, visibility) = self.origin else {
            return None;
        };
        if self.binding != Binding::Definite {
            return None;
        }
        package
            .walk_value(db, self.name, visibility, |_, decision| {
                decision.own.is_none()
            })
            .map(|(supplier, _)| supplier)
    }

    /// A replay can identify a package for sites without trusting its value.
    pub(crate) fn opaque(self) -> Self {
        Self {
            uncertainty: Some(ValueUncertainty::Opaque),
            ..self
        }
    }

    /// The functions that can supply this value, plus any independent unknown.
    pub fn value(self, db: &'db dyn Db) -> PackageValue<'db> {
        if self.uncertainty == Some(ValueUncertainty::Opaque) {
            return PackageValue::unknown();
        }
        match self.binding {
            Binding::Unresolved => return PackageValue::default(),
            Binding::LazyData | Binding::Incomplete(_) => return PackageValue::unknown(),
            _ => {},
        }
        let mut value = match self.origin {
            Origin::Namespace(package, visibility) => {
                package.namespace_value(db, self.name, visibility)
            },
            Origin::Missing(package) => missing_value(db, package.text(db), self.name),
            Origin::MissingBase => missing_value(db, "base", self.name),
            Origin::NotImported => return PackageValue::default(),
        };
        value.has_unknown |= self.uncertainty == Some(ValueUncertainty::PossibleDataset);
        value
    }

    /// The actual sites, including generated files, and alternatives with
    /// no site. A named lookup can require a value even after recovery.
    /// For inference use [`Self::value()`]: a shipped signature can differ
    /// from the one at a navigation site.
    pub fn sites(self, db: &'db dyn Db) -> Cow<'db, PackageSites<'db>> {
        let reason = match (self.binding, self.origin) {
            (Binding::Unresolved, _) | (_, Origin::NotImported) => return Cow::default(),
            (_, Origin::Missing(package)) => NoSite::Missing(package),
            (_, Origin::MissingBase) => NoSite::MissingBase,
            (Binding::LazyData, Origin::Namespace(package, _)) => NoSite::LazyData(package),
            // Unknown export names can hide a conditional directive. Keep
            // its no-site alternative without looking up package files.
            (Binding::Incomplete(Missing::ExportNames), Origin::Namespace(package, _))
                if package.has_conditional_export(db, self.name) =>
            {
                NoSite::Export(package)
            },
            (Binding::Incomplete(_), _) => return Cow::default(),
            (_, Origin::Namespace(package, visibility)) => {
                return Cow::Borrowed(package.namespace_sites(db, self.name, visibility));
            },
        };
        Cow::Owned(PackageSites {
            without_site: vec![reason],
            ..PackageSites::default()
        })
    }
}

fn declaration(db: &dyn SourceDb, package: &str, name: Name) -> Option<File> {
    let file = stub_file(db, package)?;
    stub_declarations(db, file).declaration(name.text(db))?;
    Some(file)
}

#[salsa::tracked]
impl<'db> FunctionId<'db> {
    /// Whether this is the literal of a shipped declaration, which stands for
    /// the functions given by [`Self::real_functions()`] and for any that Oak
    /// can't find.
    pub fn is_shipped(self, db: &'db dyn Db) -> bool {
        stub_package(db, self.file(db)).is_some()
    }

    /// The function literals that packages bind to the name of this shipped
    /// declaration. A call of `withr::defer` has the type of the function
    /// declared for `withr`, but runs the one that `withr` binds, which another
    /// package or a sourced script can define.
    ///
    /// Empty for a function that isn't from a shipped declaration. This is the
    /// union over `::` and `:::` lookups in every workspace and library package
    /// that the declaration is for, since the type doesn't say which of them a
    /// call uses. So a call may not reach every function given here.
    ///
    /// This finds only what [`PackageResolution::sites()`] and
    /// [`Definition::function()`] do, so nothing for `defer <- defer_impl`. It
    /// also leaves out a library package without an `importFrom()` for the name,
    /// because finding its sites would index all its files, such as those of
    /// `base` for `c()`. That misses a workspace function if the library package
    /// binds it with `source()`.
    pub fn real_functions(self, db: &'db dyn Db) -> &'db [FunctionId<'db>] {
        // Checked here so that Salsa doesn't store an answer for each ordinary
        // function.
        match stub_package(db, self.file(db)) {
            Some(_) => self.declared_functions(db),
            None => &[],
        }
    }

    #[salsa::tracked(returns(ref))]
    fn declared_functions(self, db: &'db dyn Db) -> Vec<FunctionId<'db>> {
        let file = self.file(db);
        let mut functions = Vec::new();
        let Some(package) = stub_package(db, file) else {
            return functions;
        };
        let names = file
            .scopes(db)
            .iter()
            .flat_map(|scope| scope.definitions(db))
            .filter(|definition| definition.function(db) == Some(self))
            .map(|definition| *definition.name(db));
        for name in names {
            for root in db.live_roots() {
                let (root, in_workspace) = match *root {
                    LiveRoot::Workspace(root) => (root, true),
                    LiveRoot::Library(root) => (root, false),
                    LiveRoot::Orphan(_) => continue,
                };
                let Some(&package) = root_package_index(db, root).get(package) else {
                    continue;
                };
                if !in_workspace && package.import_source_name(db, name).is_none() {
                    continue;
                }
                // `Internal` finds what `:::` does, `Exported` the re-exports.
                for visibility in [NamespaceVisibility::Internal, NamespaceVisibility::Exported] {
                    let sites = package.namespace_sites(db, name, visibility).definitions();
                    for function in sites.iter().filter_map(|site| site.function(db)) {
                        if !functions.contains(&function) {
                            functions.push(function);
                        }
                    }
                }
            }
        }
        functions
    }
}

/// The package that the stub `file` declares functions for.
fn stub_package(db: &dyn SourceDb, file: File) -> Option<&str> {
    let mut stubs = db.stub_files().files(db).iter();
    stubs
        .find(|(_, stub)| *stub == file)
        .map(|(package, _)| package.as_str())
}

fn missing_value<'db>(db: &'db dyn Db, package: &str, name: Name<'db>) -> PackageValue<'db> {
    let Some(file) = declaration(db, package, name) else {
        return PackageValue::unknown();
    };
    let mut value = PackageValue::default();
    value.add_declaration(db, file, name);
    value
}

#[salsa::tracked]
impl<'db> Package {
    /// Return the package-file sites for `name`, including generated files
    /// and repeated forwards, never shipped declarations. For inference use
    /// [`PackageResolution::value()`] instead.
    ///
    /// - `Exported` does not assume a conditional `export()` ran, unlike
    ///   [`File::resolve_qualified_name()`] for `pkg::name`. If a shipped
    ///   declaration establishes the binding, the lookup returns the real
    ///   own sites even when the directive is conditional.
    /// - `Internal` (R's `pkg:::name`) returns any top-level binding regardless
    ///   of `NAMESPACE`. R looks up `pkg:::name` in the namespace environment
    ///   without searching its imports, so this lookup does not follow
    ///   `importFrom()`, even for re-exported names.
    ///
    /// Collects [`File::resolve_export()`] results in [`Package::files()`]
    /// order for each selected supplier, following eligible re-exports.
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
    /// re-export provides a definition, or the export list excludes the
    /// requested `Exported` name.
    pub fn resolve(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> Vec<Definition<'db>> {
        let resolution = self.namespace_binding(db, name, visibility);
        if resolution.binding == Binding::Conditional(Condition::Export) {
            return Vec::new();
        }
        resolution.sites(db).definitions().to_vec()
    }

    /// R's list settles every name. Otherwise, a complete NAMESPACE rules
    /// out names outside both the unconditional and conditional exports.
    /// A conditional directive alone cannot settle presence or absence.
    /// Keep unrelated directive edits out of the scan and value queries.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn export_in_list(self, db: &'db dyn SourceDb, name: Name<'db>) -> Option<bool> {
        let text = name.text(db);
        if let Some(listed) = self.listed(db, text) {
            return Some(listed);
        }
        // Base has no NAMESPACE. Its empty fallback cannot exclude a name.
        if self.is_base(db) {
            return None;
        }
        let namespace = self.read_namespace(db).as_ref().ok()?.as_ref()?;
        if namespace.exports.contains_str(text) {
            return Some(true);
        }
        if namespace.exports_complete() && !namespace.possible_exports.contains_str(text) {
            return Some(false);
        }
        None
    }

    /// Keep a client's index independent of unrelated changes to export
    /// lists and directives. Only finished lookup can check `own_binding()`
    /// before following each import. Walk the metadata iteratively: the
    /// entry package need not belong to a ring farther down the chain.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn declared_binding(
        self,
        db: &'db dyn SourceDb,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> DeclaredBinding<'db> {
        if self.declaration(db, name, visibility).is_some() {
            return DeclaredBinding::Shipped;
        }
        if visibility == NamespaceVisibility::Internal {
            return DeclaredBinding::Absent;
        }
        let export = self.export_status(db, name.text(db));
        if let Some(source) = self
            .import_source_name(db, name)
            .filter(|_| export.follows_imports())
        {
            let mut seen = FxHashSet::default();
            seen.insert(self);
            let mut donor = self.donor(db, source);
            let mut direct = true;
            let declared_by = loop {
                let package = match donor {
                    Donor::Missing(package) => {
                        break declaration(db, package.text(db), name).map(|_| package)
                    },
                    Donor::Present(package) => package,
                };
                if !seen.insert(package) {
                    break None;
                }
                if package.declaration(db, name, visibility).is_some() {
                    break Some(Name::new(db, package.name(db).as_str()));
                }
                let Some(source) = package.import_source_name(db, name) else {
                    break None;
                };
                if !package.export_status(db, name.text(db)).follows_imports() {
                    break None;
                }
                direct = false;
                donor = package.donor(db, source);
            };
            return DeclaredBinding::Relay(
                declared_by.map(|package| DeclaredDonor { package, direct }),
            );
        }
        match export {
            ExportStatus::Explicit | ExportStatus::Listed => DeclaredBinding::Export,
            ExportStatus::Pattern | ExportStatus::Unrestricted | ExportStatus::NotExported => {
                DeclaredBinding::Absent
            },
        }
    }

    /// The scan and finished lookup use the same test for shipped declarations.
    pub(crate) fn allows_declaration(
        self,
        db: &dyn SourceDb,
        name: Name,
        visibility: NamespaceVisibility,
    ) -> bool {
        visibility == NamespaceVisibility::Internal || self.export_in_list(db, name) != Some(false)
    }

    /// A shipped declaration establishes the binding and its value without
    /// reading any package source files.
    fn declaration(
        self,
        db: &dyn SourceDb,
        name: Name,
        visibility: NamespaceVisibility,
    ) -> Option<File> {
        let file = declaration(db, self.name(db), name)?;
        self.allows_declaration(db, name, visibility)
            .then_some(file)
    }

    fn binding(self, db: &'db dyn Db, name: Name<'db>, visibility: NamespaceVisibility) -> Binding {
        if self.declaration(db, name, visibility).is_some() {
            return Binding::Definite;
        }
        self.namespace_decision(db, name, visibility).binding
    }

    /// The package whose shipped declaration supplies this name, if any.
    pub fn declaring_package(
        self,
        db: &'db dyn Db,
        name: &str,
        visibility: NamespaceVisibility,
    ) -> Option<Package> {
        self.namespace_binding(db, Name::new(db, name), visibility)
            .declared_by(db)
    }

    /// The walked binding excludes the details of how it was established.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn namespace_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> PackageResolution<'db> {
        let binding = match visibility {
            NamespaceVisibility::Internal => self.binding(db, name, visibility),
            NamespaceVisibility::Exported => self.exported_binding(db, name),
        };
        PackageResolution::new(name, Origin::Namespace(self, visibility), binding)
    }

    /// Only bulk imports and attaches need to know about missing names.
    /// A named access already requires the export. An unfetched pattern
    /// can coexist with a conditional directive: keep the directive's
    /// alternative in the decision even when the report needs the gap.
    fn exported_binding(self, db: &'db dyn Db, name: Name<'db>) -> Binding {
        let binding = self.binding(db, name, NamespaceVisibility::Exported);
        if matches!(
            binding,
            Binding::Unresolved | Binding::Conditional(Condition::Export)
        ) && export_evidence(db, self, name)
        {
            return Binding::Incomplete(Missing::ExportNames);
        }
        binding
    }

    /// Decide the real writes and imports for navigation and supplier evidence.
    /// A declaration can settle coverage and value without this decision.
    /// Only a metadata path back to this key requires a recursive read:
    /// a definite own write along that path can still break the ring.
    #[salsa::tracked(returns(copy), cycle_result = resolve_cycle_result)]
    fn namespace_decision(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> Decision<'db> {
        let export = match visibility {
            // `:::` searches own bindings without checking exports or imports.
            NamespaceVisibility::Internal => None,
            NamespaceVisibility::Exported => Some(self.export_status(db, name.text(db))),
        };
        if export == Some(ExportStatus::NotExported) && !self.has_conditional_export(db, name) {
            return Decision::unresolved();
        }
        let mut decision = self.own_binding(db, name);
        let Some(export) = export else {
            return decision;
        };
        if export == ExportStatus::NotExported {
            // A conditional directive admits own definitions, never imports.
            decision.export(Binding::Conditional(Condition::Export));
            return decision;
        }
        if decision.binding == Binding::Definite {
            return decision;
        }
        let donor = if export.follows_imports() {
            self.import_source_name(db, name)
                .map(|source| self.donor(db, source))
        } else {
            None
        };
        if let Some(donor) = donor {
            if self.cyclic_import(db, name, donor) {
                return Decision::unresolved();
            }
            decision.rest = Rest::Import(donor);
            decision.binding = Binding::Definite;
        } else if matches!(export, ExportStatus::Explicit | ExportStatus::Listed) {
            decision.export(Binding::Definite);
        } else if self.has_conditional_export(db, name) {
            let binding = if decision.own.is_some() {
                Binding::Conditional(Condition::Write)
            } else {
                Binding::Conditional(Condition::Export)
            };
            decision.export(binding);
        }
        decision
    }

    /// A named import binds even if its donor has no matching export. Leave
    /// the donor's files unread until a reader needs them. Only an edge
    /// that can return to this key needs recursive cycle recovery.
    fn cyclic_import(self, db: &'db dyn Db, name: Name<'db>, donor: Donor<'db>) -> bool {
        let Donor::Present(donor) = donor else {
            return false;
        };
        let text = name.text(db);
        let mut package = donor;
        let mut checkpoint = donor;
        let mut hops = 0usize;
        while package != self {
            // With no named import, even an export change cannot form a ring.
            let Some(source) = package.import_source_name(db, name) else {
                return false;
            };
            if !package.export_status(db, text).follows_imports() {
                return false;
            }
            let Some(next) = package.dependency(db, source) else {
                return false;
            };
            // A downstream ring need not include us. Brent's cycle check
            // remembers one package at doubling intervals, not a whole route.
            if next == checkpoint {
                return false;
            }
            hops += 1;
            if hops.is_power_of_two() {
                checkpoint = next;
            }
            package = next;
        }
        let decision = donor.namespace_decision(db, name, NamespaceVisibility::Exported);
        decision.binding == Binding::Unresolved
    }

    fn own_binding(self, db: &'db dyn Db, name: Name<'db>) -> Decision<'db> {
        let generated = binding_in_files(db, self.generated_files(db), name);
        let (binding, own) = if generated == Binding::Definite {
            (generated, Some(Own::Generated))
        } else {
            let sources = binding_in_files(db, self.source_files(db), name);
            match (generated, sources) {
                (Binding::Unresolved, Binding::Unresolved) => (Binding::Unresolved, None),
                (Binding::Unresolved, _) => (sources, Some(Own::Sources)),
                (_, Binding::Unresolved) => (generated, Some(Own::Generated)),
                _ => (sources, Some(Own::GeneratedAndSources)),
            }
        };
        Decision {
            binding,
            own,
            rest: Rest::None,
        }
    }

    fn import_source_name(self, db: &'db dyn SourceDb, name: Name<'db>) -> Option<&'db str> {
        self.imported_from(db)
            .get(name.text(db).as_str())
            .map(String::as_str)
    }

    fn donor(self, db: &'db dyn SourceDb, source: &str) -> Donor<'db> {
        match self.dependency(db, source) {
            Some(package) => Donor::Present(package),
            None => Donor::Missing(Name::new(db, source)),
        }
    }

    /// A matching `importFrom()` binds the name even if the donor is
    /// unavailable. An unmatched import contributes nothing.
    pub(crate) fn named_import(self, db: &'db dyn Db, name: Name<'db>) -> PackageResolution<'db> {
        let Some(source) = self.import_source_name(db, name) else {
            return PackageResolution::new(name, Origin::NotImported, Binding::Unresolved);
        };
        let origin = match self.donor(db, source) {
            Donor::Present(package) => Origin::Namespace(package, NamespaceVisibility::Exported),
            Donor::Missing(package) => Origin::Missing(package),
        };
        PackageResolution::new(name, origin, Binding::Definite)
    }

    /// The evidence a possible attach supplies even if its namespace
    /// lookup misses. An explicit export can miss after cycle recovery.
    pub(crate) fn possible_export(self, db: &'db dyn SourceDb, name: Name<'db>) -> bool {
        self.export_in_list(db, name) != Some(false)
    }

    /// For a possible position, a binding of any strength is enough.
    /// If even a miss supplies evidence, the package files cannot change
    /// coverage. Only readers of the actual supplier need them.
    pub(crate) fn possible_attach_evidence(self, db: &'db dyn Db, name: Name<'db>) -> Binding {
        if lazy_data_contains(db, self, name) == Some(true) {
            return Binding::LazyData;
        }
        if self.possible_export(db, name) {
            return Binding::Incomplete(Missing::ExportDirectives);
        }
        self.attached_binding(db, name, true).binding()
    }

    /// Repeated uses share the attach decision, including dataset membership
    /// on both export hits and misses. Namespace imports never read data.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn attached_binding(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        possible_attach: bool,
    ) -> PackageResolution<'db> {
        // attachNamespace() copies datasets over exports. The resulting
        // binding is the same for every use; Coverage decides who skips it.
        let dataset = lazy_data_contains(db, self, name);
        let visibility = NamespaceVisibility::Exported;
        let binding = if dataset == Some(true) {
            Binding::LazyData
        } else {
            match self.exported_binding(db, name) {
                Binding::Unresolved if possible_attach && self.possible_export(db, name) => {
                    Binding::Incomplete(Missing::ExportDirectives)
                },
                Binding::Unresolved if dataset.is_none() => {
                    Binding::Incomplete(Missing::LazyDataIndex)
                },
                binding => binding,
            }
        };
        PackageResolution {
            binding,
            uncertainty: dataset
                .is_none()
                .then_some(ValueUncertainty::PossibleDataset),
            origin: Origin::Namespace(self, visibility),
            name,
        }
    }

    /// A change of donor can backdate here. `Definition::function()` only
    /// reads the defining file's syntax and index, not its inferred types.
    #[salsa::tracked(returns(clone))]
    fn namespace_value(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> PackageValue<'db> {
        let mut value = PackageValue::default();
        let declaration = self.walk_value(db, name, visibility, |package, decision| {
            if let Some(tier) = decision.own {
                if tier != Own::Sources {
                    value.add(db, definitions_in(db, package.generated_files(db), name));
                }
                if tier != Own::Generated {
                    value.add(db, definitions_in(db, package.source_files(db), name));
                }
            }
            value.has_unknown |= decision.binding == Binding::Unresolved;
            match decision.rest {
                Rest::Import(Donor::Missing(donor)) => {
                    let missing = missing_value(db, donor.text(db), name);
                    value.functions.extend(missing.functions);
                    value.has_unknown |= missing.has_unknown;
                },
                Rest::Export | Rest::NamespaceFallback => value.has_unknown = true,
                Rest::Import(Donor::Present(_)) | Rest::None => {},
            }
            true
        });
        if let Some((_, file)) = declaration {
            value.add_declaration(db, file, name);
        }
        if value.functions.len() > 1 {
            let mut seen = FxHashSet::default();
            value.functions.retain(|function| seen.insert(*function));
        }
        value
    }

    /// Visit undeclared packages until the reader stops or a declaration
    /// settles the rest of the value. Check each supplier before advancing
    /// `selected`, which would read that supplier's files.
    fn walk_value(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        mut visit: impl FnMut(Package, Decision<'db>) -> bool,
    ) -> Option<(Package, File)> {
        if let Some(file) = self.declaration(db, name, visibility) {
            return Some((self, file));
        }
        for (package, decision) in self.selected(db, name, visibility) {
            if !visit(package, decision) {
                break;
            }
            if let Rest::Import(Donor::Present(donor)) = decision.rest {
                if let Some(file) = donor.declaration(db, name, visibility) {
                    return Some((donor, file));
                }
            }
        }
        None
    }

    /// Only package writes and imports supply sites.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn namespace_sites(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> PackageSites<'db> {
        let mut sites = PackageSites::default();
        for (package, decision) in self.selected(db, name, visibility) {
            // A named lookup or declaration can require an unresolved key.
            if decision.binding == Binding::Unresolved {
                sites.without_site.push(NoSite::Required(package));
            }
            if decision.own.is_some() {
                sites
                    .definitions
                    .extend(definitions_in(db, package.files(db), name));
                sites.competing_import |= matches!(decision.rest, Rest::Import(_));
            }
            let reason = match decision.rest {
                Rest::Import(Donor::Missing(donor)) => NoSite::Missing(donor),
                Rest::Export => NoSite::Export(package),
                Rest::NamespaceFallback => NoSite::NamespaceFallback(package),
                Rest::Import(Donor::Present(_)) | Rest::None => continue,
            };
            sites.without_site.push(reason);
        }
        sites
    }

    fn selected(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> impl Iterator<Item = (Package, Decision<'db>)> {
        let mut next = Some(self);
        let mut visited = FxHashSet::default();
        std::iter::from_fn(move || {
            let package = next.take()?;
            let decision = package.namespace_decision(db, name, visibility);
            if let Rest::Import(Donor::Present(donor)) = decision.rest {
                // Cycle recovery leaves each ring member without an edge.
                // Bound the walk independently of that recovery rule.
                if !visited.insert(package) {
                    return None;
                }
                next = Some(donor);
            }
            Some((package, decision))
        })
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

impl Decision<'_> {
    fn unresolved() -> Self {
        Self {
            binding: Binding::Unresolved,
            own: None,
            rest: Rest::None,
        }
    }

    /// A directive can export a different value from the namespace chain
    /// when a conditional own write does not run.
    fn export(&mut self, binding: Binding) {
        if self.binding != Binding::Definite {
            self.rest = if self.own.is_some() {
                Rest::NamespaceFallback
            } else {
                Rest::Export
            };
        }
        self.binding = binding;
    }
}

/// Whether unknown export names could hide a binding. Only `SourceDb`
/// queries are needed, so this cannot re-enter lookup.
#[salsa::tracked(returns(copy))]
fn export_evidence<'db>(db: &'db dyn SourceDb, package: Package, name: Name<'db>) -> bool {
    matches!(
        package.export_status(db, name.text(db)),
        ExportStatus::Pattern | ExportStatus::Unrestricted
    ) && !package.exports_known(db)
}

impl File {
    /// Resolve a qualified name in this file's environment. `::` assumes
    /// the export succeeded, while `:::` searches only own bindings.
    /// Documentation also needs the named package, which may be absent
    /// even when the value comes from a shipped declaration.
    pub fn resolve_qualified_name<'db>(
        self,
        db: &'db dyn Db,
        package: Name<'db>,
        name: Name<'db>,
        visibility: NamespaceVisibility,
    ) -> (Option<Package>, PackageResolution<'db>) {
        let found = self.package_by_name(db, package.text(db));
        let origin = found.map_or(Origin::Missing(package), |package| {
            Origin::Namespace(package, visibility)
        });
        (
            found,
            PackageResolution::new(name, origin, Binding::Definite),
        )
    }
}

/// Check the exporting file, not the target of a `source()` forward.
fn binding_in_files<'db>(db: &'db dyn Db, files: &[File], name: Name<'db>) -> Binding {
    let mut binding = Binding::Unresolved;
    for &file in files {
        let export = file.export_binding(db, name);
        if export.bound {
            return Binding::Definite;
        }
        if export.binds {
            binding = Binding::Conditional(Condition::Write);
        }
    }
    binding
}

fn definitions_in<'db>(
    db: &'db dyn Db,
    files: &'db [File],
    name: Name<'db>,
) -> impl Iterator<Item = Definition<'db>> {
    files
        .iter()
        .flat_map(move |file| file.resolve_export(db, name))
}

/// The repeated namespace key has neither a binding nor an edge to follow.
/// A named access can still require an unknown value outside the cycle.
fn resolve_cycle_result<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    package: Package,
    name: Name<'db>,
    visibility: NamespaceVisibility,
) -> Decision<'db> {
    record(db, Recovery::PackageResolve(package, name, visibility));
    log::warn!(
        "Cyclic NAMESPACE re-export of `{}` detected at `{}`. Resolving to no candidates.",
        name.text(db).as_str(),
        package.name(db),
    );
    Decision::unresolved()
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
    /// doesn't export or omit bindings created at load time. An explicit
    /// export can follow `importFrom()` unless the list excludes it.
    pub fn export_status(self, db: &dyn SourceDb, name: &str) -> ExportStatus {
        let listed = self.listed(db, name);
        if listed == Some(false) {
            return ExportStatus::NotExported;
        }
        if self.is_base(db) {
            return if listed.is_some() {
                ExportStatus::Listed
            } else {
                ExportStatus::Unrestricted
            };
        }
        if self.namespace(db).exports.contains_str(name) {
            return ExportStatus::Explicit;
        }
        if listed.is_some() {
            return ExportStatus::Listed;
        }
        if self.export_patterns(db).is_match(name) {
            return ExportStatus::Pattern;
        }
        ExportStatus::NotExported
    }

    fn listed(self, db: &dyn SourceDb, name: &str) -> Option<bool> {
        self.export_names(db).map(|names| {
            names
                .binary_search_by(|listed| listed.as_str().cmp(name))
                .is_ok()
        })
    }
}
