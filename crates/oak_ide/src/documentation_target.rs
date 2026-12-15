//! Find packages that can document a name through static resolution, without R.

use biome_rowan::TextRange;
use camino::Utf8PathBuf;
use oak_db::BindingKind;
use oak_db::Db;
use oak_db::Definition;
use oak_db::Environment;
use oak_db::EnvironmentStatus;
use oak_db::File;
use oak_db::Name;
use oak_db::NamespaceVisibility;
use oak_db::Package;
use oak_db::VisibleBinding;
use oak_db::VisibleName;
use oak_semantic::ScopeId;

use crate::name_resolution::resolve_name;
use crate::name_resolution::NameResolution;

/// The result of [`documentation_target()`] for a name. Name resolution
/// constructs the binding owner and targets together, so they agree.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DocumentationLookup {
    state: LookupState,
    owner: BindingOwner,
    packages: Vec<Package>,
}

/// Keep guessed `base` targets separate from resolved package targets, so
/// only page lookup can use a guess.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum LookupState {
    UserCode,
    Packages(DocumentationTarget),
    /// The fallback to `base` for a bare name with no known supplier while
    /// `base`'s exports are unknown ([`Package::exports_known()`]). The name
    /// may belong to `base` or to a function static analysis cannot see,
    /// such as one defined in an R session.
    GuessedBase(DocumentationTarget),
    #[default]
    Unknown,
}

impl DocumentationLookup {
    /// Who owns the binding the name resolves to.
    pub fn owner(&self) -> &BindingOwner {
        &self.owner
    }

    /// The help-page target for [`BindingOwner::Packages`], or a guessed
    /// `base` target for some [`BindingOwner::Unknown`] lookups.
    /// A guessed page may describe a different function, so it may be shown
    /// as a whole but must not document parameters supplied elsewhere.
    pub fn page_target(&self) -> Option<&DocumentationTarget> {
        match &self.state {
            LookupState::Packages(target) | LookupState::GuessedBase(target) => Some(target),
            LookupState::UserCode | LookupState::Unknown => None,
        }
    }

    /// The target for [`BindingOwner::Packages`], without guessed `base`
    /// targets. Use this for parameter descriptions and completion resolve,
    /// which must document the bound function rather than a guessed one.
    pub fn package_target(&self) -> Option<&DocumentationTarget> {
        match &self.state {
            LookupState::Packages(target) => Some(target),
            LookupState::UserCode | LookupState::GuessedBase(_) | LookupState::Unknown => None,
        }
    }

    /// The installed packages resolution consulted
    /// ([`Package::is_installed()`]), in lookup order, as in
    /// [`CalleeLookup::packages`](crate::CalleeLookup::packages). Pending
    /// sources can supply definitions and change the target. Hosts need this
    /// list to track incomplete answers even without a target.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }
}

/// Who owns the binding a name resolves to, as far as static analysis can
/// tell. This describes the resolved binding as a whole, unlike the
/// per-layer bindings of [`oak_db::VisibleBinding`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum BindingOwner {
    /// A definition local to a function or outside package namespace files
    /// may bind the name. This includes parameters and definitions in
    /// scripts or sourced files, even when static analysis cannot describe
    /// their values, as in `f <- make_adder(1)`. Such a binding has no
    /// package-help target. A function of the same name in an R session may
    /// be unrelated.
    ///
    /// A definition reached through a package's exports belongs to that
    /// package, wherever it is defined. This applies both to `pkg::f` and
    /// to a bare `f` resolved through `library(pkg)`.
    UserCode,
    /// The packages of the documentation target, by namespace name, in help
    /// priority order ([`DocumentationTarget::packages()`]), so the defining
    /// package comes first. Their help documents the binding.
    Packages(Vec<String>),
    /// Static analysis cannot identify an owner because the name is
    /// unresolved, its suppliers are unknown, or it has
    /// only a guessed `base` target ([`DocumentationLookup::page_target()`]).
    /// The function may be defined in an R session, outside static analysis.
    #[default]
    Unknown,
}

/// Packages to search for a name's documentation, with the environment of
/// the file the name was looked up in, whose library paths render installed
/// help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentationTarget {
    packages: Vec<DocumentingPackage>,
    environment: Environment,
}

impl DocumentationTarget {
    /// The packages to search for the name's help topic, in priority order.
    /// Never empty. Each owner in navigation order is followed by its
    /// re-exporters, donor first. Each package appears only once.
    pub fn packages(&self) -> &[DocumentingPackage] {
        &self.packages
    }

    /// The [`File::environment()`] of the file the name was looked up in.
    pub fn environment(&self) -> Environment {
        self.environment
    }

    /// The library paths of [`Self::environment()`], read now, as in
    /// [`environment_library_paths()`]. Hosts must wait for resolved paths
    /// before rendering installed help. A render without dependency paths can
    /// fail and cache that failure across environments.
    /// [`Self::packages()`] identifies which documentation to render.
    pub fn library_paths(&self, db: &dyn Db) -> Option<Vec<Utf8PathBuf>> {
        environment_library_paths(db, self.environment)
    }
}

/// The library roots of `environment` as paths, in `.libPaths()` order.
/// `None` means the environment is unresolved, distinct from a resolved
/// environment with no roots. Roots without a local path are skipped.
pub fn environment_library_paths(
    db: &dyn Db,
    environment: Environment,
) -> Option<Vec<Utf8PathBuf>> {
    match environment.status(db) {
        EnvironmentStatus::Unresolved => None,
        EnvironmentStatus::Resolved(roots) => Some(
            roots
                .iter()
                .filter_map(|root| root.path(db).as_path().map(|path| path.to_path_buf()))
                .collect(),
        ),
    }
}

/// A candidate package and whether to use installed help or workspace Rd files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentingPackage {
    /// An installed package build, documented by its installed help.
    Installed(Package),
    /// A package in the workspace, documented by its `man/*.Rd` files.
    Workspace(Package),
}

impl DocumentingPackage {
    pub fn package(self) -> Package {
        match self {
            DocumentingPackage::Installed(package) | DocumentingPackage::Workspace(package) => {
                package
            },
        }
    }

    pub(crate) fn new(db: &dyn Db, package: Package) -> Self {
        if package.is_installed(db) {
            DocumentingPackage::Installed(package)
        } else {
            DocumentingPackage::Workspace(package)
        }
    }
}

/// Find the packages that document the name expression spanning
/// `expression` in `file`, such as `f` or `pkg::f`, using the supplier evidence
/// signature help also uses ([`callee_description()`]).
///
/// At a use, try the packages owning the navigation targets in lookup
/// order, each followed by any re-exporters. A conditional definition
/// counts even when a later binding ends
/// lookup. A local or script binding makes the owner [`BindingOwner::UserCode`]
/// and rules out package documentation. An alias keeps its own topic.
/// When a package's own definition competes with an import and one
/// declaration covers both, try the declaring package alone.
///
/// Without a real site, an explicit export or a written namespace can
/// still identify a package. For example, before dplyr's sources arrive,
/// `library(dplyr); filter()` stops at its export, not at `stats::filter`.
/// With no such evidence, unindexed base is only a guess, available through
/// [`DocumentationLookup::page_target()`] but not as a binding owner.
///
/// Only exact bare names and namespace accesses are recognized. A bare call
/// skips non-functions. A value read or definition site does not.
///
/// [`callee_description()`]: crate::callee_description()
pub fn documentation_target(db: &dyn Db, file: File, expression: TextRange) -> DocumentationLookup {
    let Some(resolved) = resolve_name(db, file, expression) else {
        return DocumentationLookup::default();
    };
    lookup_resolution(db, file, &resolved)
}

pub(crate) fn lookup_resolution(
    db: &dyn Db,
    file: File,
    resolved: &NameResolution,
) -> DocumentationLookup {
    let target = resolved
        .documentation
        .clone()
        .map(|packages| target(db, file, packages));
    let state = match target {
        _ if resolved.non_package_binding => LookupState::UserCode,
        Some(target) if resolved.documentation_guessed => LookupState::GuessedBase(target),
        Some(target) => LookupState::Packages(target),
        None => LookupState::Unknown,
    };
    let owner = match &state {
        LookupState::UserCode => BindingOwner::UserCode,
        LookupState::Packages(target) => BindingOwner::Packages(
            target
                .packages()
                .iter()
                .map(|package| package.package().name(db).clone())
                .collect(),
        ),
        LookupState::GuessedBase(_) | LookupState::Unknown => BindingOwner::Unknown,
    };
    DocumentationLookup {
        state,
        owner,
        packages: resolved.packages.clone(),
    }
}

/// Find documentation candidates for `package::name` or `package:::name`
/// without requiring the expression in `file`, such as for a completion
/// candidate after `package::`. Without a use, try the supplying route
/// donor first. A mixed re-export uses the real owners or the one package
/// whose declaration covers them. The target takes `file`'s environment.
pub fn namespace_documentation_target(
    db: &dyn Db,
    file: File,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
) -> Option<DocumentationTarget> {
    Some(target(
        db,
        file,
        qualified_packages(db, package, name, visibility)?,
    ))
}

/// The documentation candidates for `package`'s overview page, such as for a
/// package-name candidate in `library()`. Only `package` documents itself.
/// The target takes `file`'s environment.
pub fn package_documentation_target(
    db: &dyn Db,
    file: File,
    package: Package,
) -> DocumentationTarget {
    target(db, file, vec![DocumentingPackage::new(db, package)])
}

/// The documentation of a completion candidate visible at a position, from
/// [`visible_name_documentation()`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleNameDocumentation {
    /// `package` supplies the name, through function definitions in its
    /// namespace files ([`NamespaceVisibility::Internal`], documented like
    /// `package:::name`) or an export ([`NamespaceVisibility::Exported`],
    /// documented like `package::name`). `target` is
    /// [`namespace_documentation_target()`] for these arguments.
    Package {
        package: Package,
        visibility: NamespaceVisibility,
        target: DocumentationTarget,
    },
    /// No package documents the name, and a definition local to a function
    /// or outside package namespace files may bind it, as for
    /// [`BindingOwner::UserCode`].
    UserCode,
}

/// Find the documentation of a completion candidate visible at a position in
/// `file`, from its entry in [`File::visible_names_at()`].
///
/// The name is documented in either of these cases.
///
/// - Its first binding is a function definition, and all its definitions are
///   top-level in one package's namespace files and come before any package
///   export. That package alone is the target, matching
///   [`documentation_target()`] for calls resolved to those definitions. Like
///   hover, only function definitions get pages.
/// - Its bindings are exactly one [`VisibleBinding::PackageExport`] and no
///   higher-priority lookup layer may bind the name unseen
///   ([`VisibleName::export_blocked`]), such as an `exportPattern()` package
///   without sources or an `importFrom()` from an unknown package. The
///   target follows [`documentation_target()`]'s rules for `package::name`,
///   so a re-export lists the defining package first.
///
/// A name with a definition binding outside package namespaces, local to a
/// function or in a script or sourced file, never meets these cases and
/// gives [`VisibleNameDocumentation::UserCode`]. Any other name
/// gives `None`.
///
/// Unlike [`documentation_target()`], this lookup does not use flow-sensitive
/// filtering to determine which binding masks another at the cursor. It
/// withholds documentation when package exports compete, but accepts
/// conditional definitions as described in the first case.
pub fn visible_name_documentation(
    db: &dyn Db,
    file: File,
    name: &VisibleName,
) -> Option<VisibleNameDocumentation> {
    let text = name.name.text(db);
    let non_package_binding = || {
        name.bindings.iter().any(|binding| match binding {
            VisibleBinding::Definition { definition, .. } => {
                namespace_definition_package(db, *definition).is_none()
            },
            VisibleBinding::PackageExport { .. } => false,
        })
    };
    let (package, visibility) = match name.bindings.as_slice() {
        _ if non_package_binding() => return Some(VisibleNameDocumentation::UserCode),
        [VisibleBinding::Definition {
            kind: BindingKind::Function,
            ..
        }, ..] => (
            visible_definition_package(db, name)?,
            NamespaceVisibility::Internal,
        ),
        [VisibleBinding::PackageExport { package, .. }] if !name.export_blocked => {
            (*package, NamespaceVisibility::Exported)
        },
        _ => return None,
    };
    Some(VisibleNameDocumentation::Package {
        package,
        visibility,
        target: namespace_documentation_target(db, file, package, text, visibility)?,
    })
}

/// Identify the package supplying a visible name's definitions. Returns
/// `None` unless all definitions are at the top level of one package's
/// namespace files ([`namespace_definition_package()`]) and precede all
/// package exports in lookup priority order, not source order.
///
/// A conditional definition still counts, even if a lower-priority export
/// can supply the name when the definition does not run. Hover uses
/// flow-sensitive resolution and may withhold the page that completion shows.
fn visible_definition_package<'db>(db: &'db dyn Db, name: &VisibleName<'db>) -> Option<Package> {
    let definition = |binding: &VisibleBinding<'db>| match binding {
        VisibleBinding::Definition { definition, .. } => Some(*definition),
        VisibleBinding::PackageExport { .. } => None,
    };
    let first_export = name
        .bindings
        .iter()
        .position(|binding| definition(binding).is_none())
        .unwrap_or(name.bindings.len());
    let (leading, exports) = name.bindings.split_at(first_export);
    if exports.iter().any(|binding| definition(binding).is_some()) {
        return None;
    }
    let definitions: Vec<Definition> = leading.iter().filter_map(definition).collect();

    let (first, _) = definitions.split_first()?;
    let package = namespace_definition_package(db, *first)?;
    let in_package =
        |definition: &Definition| namespace_definition_package(db, *definition) == Some(package);
    definitions.iter().all(in_package).then_some(package)
}

/// A declaration can identify a page when the real route is ambiguous.
fn qualified_packages(
    db: &dyn Db,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
) -> Option<Vec<DocumentingPackage>> {
    if let Some(route) = package.supplying_route(db, name, visibility) {
        return site_packages(db, &[], Some(&route), None);
    }
    let definitions = package.resolve(db, Name::new(db, name), visibility);
    site_packages(
        db,
        &definitions,
        None,
        package.declaring_package(db, name, visibility),
    )
}

/// The package decision gives a single route (wrapper to donor), no
/// single route for a mixed re-export, or an empty route for file and
/// scope bindings. Search the donor first, then its wrappers. This also
/// handles a known export whose sources haven't arrived.
pub(crate) fn site_packages(
    db: &dyn Db,
    definitions: &[Definition],
    route: Option<&[Package]>,
    declared: Option<Package>,
) -> Option<Vec<DocumentingPackage>> {
    match route {
        Some([]) => {},
        Some(route) => {
            return Some(
                route
                    .iter()
                    .rev()
                    .map(|&package| DocumentingPackage::new(db, package))
                    .collect(),
            )
        },
        None => {
            if let Some(package) = declared {
                return Some(vec![DocumentingPackage::new(db, package)]);
            }
        },
    }
    let mut pages = Vec::new();
    for &definition in definitions {
        let owner = namespace_definition_package(db, definition)?;
        let page = DocumentingPackage::new(db, owner);
        if !pages.contains(&page) {
            pages.push(page);
        }
    }
    (!pages.is_empty()).then_some(pages)
}

/// The package whose namespace `definition` binds in: a top-level definition
/// in one of the package's namespace files. `None` for a definition local to
/// a function, or in a file outside any namespace, such as a script or a
/// file a package file sources from `inst/`. Package membership alone does
/// not imply namespace membership: `tests/` files point back to their
/// package but cannot supply namespace definitions.
///
/// This is the one rule that classifies definitions for documentation
/// targets, [`BindingOwner::UserCode`] and completion candidates.
pub(crate) fn namespace_definition_package(db: &dyn Db, definition: Definition) -> Option<Package> {
    if definition.scope(db) != ScopeId::from(0) {
        return None;
    }
    let file = definition.file(db);
    let package = file.package(db)?;
    package.files(db).contains(&file).then_some(package)
}

fn target(db: &dyn Db, file: File, packages: Vec<DocumentingPackage>) -> DocumentationTarget {
    DocumentationTarget {
        packages,
        environment: file.environment(db),
    }
}
