//! Find packages that can document a name through static resolution, without R.

use biome_rowan::TextRange;
use camino::Utf8PathBuf;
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

use crate::name_resolution::resolve_name;
use crate::name_resolution::NameResolution;

/// What [`documentation_target()`] finds for a name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DocumentationLookup {
    /// The packages that can document the name, or `None` under the
    /// conditions listed on [`documentation_target()`].
    pub target: Option<DocumentationTarget>,
    /// Whether a static binding outside any package may bind the name: a
    /// definition local to a function, including a parameter, or one outside
    /// any package's namespace files, such as in a script or a sourced file.
    /// The value may be one static analysis can't describe, as in
    /// `f <- make_adder(1)`. Always `false` for `pkg::f`. When `true`,
    /// `target` is `None`.
    pub non_package_binding: bool,
    /// The installed packages resolution consulted
    /// ([`Package::is_installed()`]), in lookup order, as in
    /// [`CalleeLookup::packages`](crate::CalleeLookup::packages). Pending
    /// sources can supply definitions and change the target. Hosts need this
    /// list to track incomplete answers even when `target` is `None`.
    pub packages: Vec<Package>,
}

/// Packages to search for a name's documentation, with the environment of
/// the file the name was looked up in, whose library paths render installed
/// help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentationTarget {
    packages: Vec<DocumentingPackage>,
    environment: Environment,
    guessed: bool,
}

impl DocumentationTarget {
    /// The packages to search for the name's help topic, in priority order.
    /// Never empty. When a definition is available, re-exports list its
    /// package first, then the re-exporters back to the written or attached
    /// package. This prefers the function's own page over roxygen's `reexports`
    /// page, which has no usage or arguments. Without definitions, the full
    /// `NAMESPACE` chain is listed in reverse resolution lookup order.
    pub fn packages(&self) -> &[DocumentingPackage] {
        &self.packages
    }

    /// The [`File::environment()`] of the file the name was looked up in.
    pub fn environment(&self) -> Environment {
        self.environment
    }

    /// Whether the target is the `base` fallback for a bare name that nothing
    /// else supplies, taken while `base`'s exports are unknown
    /// ([`Package::exports_known()`]). `base`'s page applies if `base`
    /// documents the name, but the name may be bound by something static
    /// analysis doesn't see, such as a function defined in an R session.
    pub fn is_guess(&self) -> bool {
        self.guessed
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
/// - For `pkg::f` and `pkg:::f`, `pkg` is a candidate whether or not `f` has
///   a definition. When `pkg::f` is a re-export (`pkg`'s `NAMESPACE` exports
///   a name it imports), candidates run from the defining package back to
///   `pkg`, as described by [`DocumentationTarget::packages()`]. Without
///   definitions, they use the reversed `NAMESPACE` re-export chain instead.
///   If `pkg` imports the name without exporting it, or for `pkg:::f`, only
///   `pkg` is a candidate.
/// - A bare name uses the possible suppliers from [`File::suppliers_at()`].
///   A definition in a package's namespace files, including fetched sources
///   and generated stubs, identifies that package. An explicit export can
///   identify a supplier even without a definition. After `library(dplyr)`
///   without dplyr's sources, `filter()` therefore gets dplyr's page rather
///   than the `stats::filter()` definition lookup finds. A re-export lists
///   the supplying package first, then the re-exporters back to the attached
///   or imported package.
/// - Bare names are treated as callees because hover and signature help
///   only look them up in calls and at the names of function definitions.
///   Lazy data is ignored because R's callee lookup skips non-functions.
/// - When no other candidate exists in any context, a consulted `base`
///   without fetched sources is the target. Its other exports remain unknown
///   even when generated primitive stubs are available. Unless a stub
///   defines the name, the target is a guess
///   ([`DocumentationTarget::is_guess()`]).
///
/// The target is `None` when the range doesn't span exactly a name or a
/// namespace access, as with `obj$f` or `-f`, or when the expression names
/// a package the file's environment doesn't know. For a bare name, it is
/// also `None` under any of these conditions.
///
/// - A definition is local to a function, including a parameter. It wins
///   over same-named package functions, and its documentation, if any, isn't
///   in a package.
/// - A definition is outside any package's namespace files, such as in a
///   script.
/// - Possible suppliers disagree across definitions or lookup contexts,
///   including layers visible at only some merged `source()` calls.
///   Choosing one could show the wrong documentation. Two packages
///   re-exporting the same donor count as one supplier.
/// - A possible supplier is unknown. This includes a package with a matching
///   `exportPattern()` but no fetched sources, or an `importFrom()` entry
///   naming a package its importer's environment doesn't know.
/// - Nothing supplies the name, and `base` is either not consulted or
///   already has sources.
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
    DocumentationLookup {
        target: resolved
            .documentation
            .clone()
            .map(|packages| DocumentationTarget {
                guessed: resolved.documentation_guessed,
                ..target(db, file, packages)
            }),
        non_package_binding: resolved.non_package_binding,
        packages: resolved.packages.clone(),
    }
}

/// Find documentation candidates for `package::name` or `package:::name`
/// without requiring the expression in `file`, such as for a completion
/// candidate after `package::`. Uses [`documentation_target()`]'s rules for
/// qualified names. The target takes `file`'s environment.
pub fn namespace_documentation_target(
    db: &dyn Db,
    file: File,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
) -> DocumentationTarget {
    target(db, file, namespace_packages(db, package, name, visibility))
}

/// Find the packages that document a completion candidate visible at a
/// position in `file`, from its entry in [`File::visible_names_at()`].
///
/// The name has a target only when its bindings are exactly one
/// [`VisibleBinding::PackageExport`] and no layer that may bind the name
/// unseen ranks before it ([`VisibleName::export_blocked`]: an
/// `exportPattern()` package without sources, or an `importFrom()` from an
/// unknown package). The target then follows
/// [`documentation_target()`]'s rules for `package::name`, so a re-export
/// lists the defining package first.
///
/// This is stricter than [`documentation_target()`] for a name written in
/// the file. Visible bindings are not flow-sensitive, so the lookup cannot
/// tell which binding masks another at the cursor. It withholds documentation
/// for all definition bindings and for names with multiple package exports.
pub fn visible_name_documentation_target(
    db: &dyn Db,
    file: File,
    name: &VisibleName,
) -> Option<DocumentationTarget> {
    if name.export_blocked {
        return None;
    }
    let [VisibleBinding::PackageExport { package, .. }] = name.bindings.as_slice() else {
        return None;
    };
    Some(namespace_documentation_target(
        db,
        file,
        *package,
        name.name.text(db),
        NamespaceVisibility::Exported,
    ))
}

fn namespace_packages(
    db: &dyn Db,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
) -> Vec<DocumentingPackage> {
    qualified_packages(db, package, name, visibility, || {
        package.resolve(db, Name::new(db, name), visibility)
    })
}

/// For `package::name`, the defining package comes first when `package`
/// re-exports `name`, then the re-export hops back to `package`. Without a
/// re-export, `package` alone. An import without an export isn't reachable
/// through `::`, and `:::` doesn't search imports either, so the import's
/// source doesn't document what the expression names.
///
/// `definitions` supplies the name's definitions through `package`. It runs
/// only for a re-export, so a caller without resolved definitions resolves
/// them only when they can change the answer.
pub(crate) fn qualified_packages<'db>(
    db: &'db dyn Db,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
    definitions: impl FnOnce() -> Vec<Definition<'db>>,
) -> Vec<DocumentingPackage> {
    match reexport_hops(db, package, name, visibility) {
        Some(chain) => reexport_packages(db, chain, &definitions()),
        None => vec![DocumentingPackage::new(db, package)],
    }
}

/// The `importFrom()` chain in resolution lookup order, starting with
/// `package`, or `None` if no other package is reached. `Internal` visibility
/// does not follow imports.
fn reexport_hops(
    db: &dyn Db,
    package: Package,
    name: &str,
    visibility: NamespaceVisibility,
) -> Option<Vec<Package>> {
    let chain = package.reexport_chain(db, name, visibility);
    (chain.len() > 1).then_some(chain)
}

/// Convert a re-export chain from resolution lookup order to help priority
/// order. A package that binds the name itself stops resolution, so discard
/// any hops beyond the package holding a resolved definition before reversing
/// the chain. Without definitions, use the whole `NAMESPACE` chain.
fn reexport_packages(
    db: &dyn Db,
    mut chain: Vec<Package>,
    definitions: &[Definition],
) -> Vec<DocumentingPackage> {
    let defining = definitions
        .iter()
        .find_map(|definition| definition_package(db, *definition));
    if let Some(position) =
        defining.and_then(|defining| chain.iter().position(|package| *package == defining))
    {
        chain.truncate(position + 1);
    }
    reversed_route(db, &chain)
}

/// Convert a supplier route to help priority order, with the supplying
/// package first. [`Package::reexport_chain()`] stops before a package
/// repeats, so no deduplication is needed.
pub(crate) fn reversed_route(db: &dyn Db, route: &[Package]) -> Vec<DocumentingPackage> {
    route
        .iter()
        .rev()
        .map(|package| DocumentingPackage::new(db, *package))
        .collect()
}

/// Package membership alone does not imply namespace membership. For
/// example, `tests/` files point back to their package but cannot supply
/// namespace definitions.
pub(crate) fn definition_package(db: &dyn Db, definition: Definition) -> Option<Package> {
    let file = definition.file(db);
    let package = file.package(db)?;
    package.files(db).contains(&file).then_some(package)
}

fn target(db: &dyn Db, file: File, packages: Vec<DocumentingPackage>) -> DocumentationTarget {
    DocumentationTarget {
        packages,
        environment: file.environment(db),
        guessed: false,
    }
}
