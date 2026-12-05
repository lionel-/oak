//! Select environments for files and packages, resolve package names,
//! and anchor relative `source()` paths.
//!
//! [`workspace_anchor()`] selects the nearest enclosing environment directory
//! within the file's workspace root, or the root itself. Both
//! [`File::environment()`] and [`File::anchor_dir()`] use this directory. If it has no live environment, environment lookup falls
//! back to the root's environment and then the default, while `source()` paths
//! remain anchored at the selected directory. Notebook cells use their notebook's
//! path for environment lookup, but have no anchor for relative `source()` paths.
//!
//! Library files and installed packages use their library's
//! [`Root::home_environment()`]. A workspace package uses the environment
//! of its `DESCRIPTION` directory ([`Package::environment()`]).

use std::collections::BTreeMap;

use aether_path::FilePath;
use camino::Utf8Path;
use rustc_hash::FxHashMap;

use crate::db::notebook_by_cell;
use crate::db::root_package_index;
use crate::file::root_by_path;
use crate::file_imports::CollationView;
use crate::load_context::load_context;
use crate::Environment;
use crate::File;
use crate::Package;
use crate::RBuild;
use crate::Root;
use crate::RootKind;
use crate::SourceDb;

impl Environment {
    /// Look up the package named `name` as a session in this environment sees
    /// it. Workspace packages come first, in [`crate::WorkspaceRoots`] order,
    /// then the libraries of this environment's last successful resolution, in
    /// `.libPaths()` order. An unresolved environment has no libraries, so only
    /// workspace packages resolve.
    ///
    /// Callers read one name index per root they search. A change in one
    /// library's index does not invalidate lookups that find a match before
    /// reaching that library. Lookup reads [`Environment::status()`], not
    /// the pending flag, so scheduling a resolution does not invalidate it.
    ///
    /// Use this when the environment is already known, for example from a
    /// search-path tail or a source fetch request. Otherwise use
    /// [`File::package_by_name()`] for explicit references,
    /// [`File::loader_package_by_name()`] for loader-supplied packages, or
    /// [`Package::dependency()`] and [`Package::import_source()`] for package
    /// imports and dependencies.
    pub fn package_by_name(self, db: &dyn SourceDb, name: &str) -> Option<Package> {
        self.package_roots(db)
            .find_map(|root| root_package_index(db, root).get(name).copied())
    }

    /// List the packages the index knows for this environment: workspace
    /// packages, then the packages of its resolved libraries. Workspace
    /// packages may not be installed, so a session is not guaranteed to load
    /// every listed package. Sorted by name. Each name occurs once and
    /// identifies the package returned by [`Environment::package_by_name()`].
    ///
    /// Besides workspace scans, the list depends only on this environment's
    /// resolution, read through
    /// [`Environment::status()`], so its own pending flag
    /// ([`Environment::libraries_pending()`]) decides whether the list can
    /// still change. Pending resolutions of other environments cannot.
    pub fn loadable_packages(self, db: &dyn SourceDb) -> Vec<Package> {
        let mut packages: BTreeMap<&str, Package> = BTreeMap::new();
        for root in self.package_roots(db) {
            for (name, package) in root_package_index(db, root) {
                packages.entry(name.as_str()).or_insert(*package);
            }
        }
        packages.into_values().collect()
    }

    /// Package lookup order, with workspace roots taking precedence over
    /// resolved libraries in `.libPaths()` order.
    fn package_roots(self, db: &dyn SourceDb) -> impl Iterator<Item = Root> + '_ {
        let workspace = db.workspace_roots().roots(db).iter();
        let libraries = self.status(db).library_roots().iter();
        workspace.chain(libraries).copied()
    }
}

impl File {
    /// Resolve a package this file names explicitly, for example in
    /// `library()` or `pkg::name`. Lookup uses [`File::environment()`],
    /// which can differ from the owning package's environment if the file
    /// is in a nested environment.
    pub fn package_by_name(self, db: &dyn SourceDb, name: &str) -> Option<Package> {
        self.environment(db).package_by_name(db, name)
    }

    /// Resolve `name` in the same environment used for the loader's implicit
    /// attachments and their source fetches. A loader that evaluates the file
    /// against a package namespace uses that package's environment. The
    /// testthat loader does this even when `tests/` has its own environment.
    /// Other loaders and standalone files use [`File::environment()`].
    ///
    /// This lookup does not check whether the loader actually attaches `name`.
    pub fn loader_package_by_name(self, db: &dyn SourceDb, name: &str) -> Option<Package> {
        load_context(db, self, CollationView::Deferred)
            .kind
            .environment(db, self)
            .package_by_name(db, name)
    }
}

impl Package {
    /// Resolve a package named in `NAMESPACE` or `DESCRIPTION`. Use
    /// this package's [`Package::environment()`], not the environment of
    /// the file or package asking about the dependency.
    pub fn dependency(self, db: &dyn SourceDb, name: &str) -> Option<Package> {
        self.environment(db).package_by_name(db, name)
    }

    /// Resolve the source package of an `importFrom()` binding named `name`.
    /// Return `None` if there is no such binding or if lookup in the importing
    /// package's environment finds no source package. To distinguish those
    /// cases, get the source name from [`Self::imported_from()`] and resolve
    /// it with [`Self::dependency()`].
    pub fn import_source(self, db: &dyn SourceDb, name: &str) -> Option<Package> {
        let source = self.imported_from(db).get(name)?;
        self.dependency(db, source)
    }

    /// The R build recorded by this package's [`Package::environment()`].
    /// For an installed package, this is its library's home environment.
    /// Source recovery and fact computation use this build when they need R.
    /// Returns `None` when [`Environment::build()`] is unknown.
    pub fn r_build(self, db: &dyn SourceDb) -> Option<&RBuild> {
        self.environment(db).build(db).as_ref()
    }
}

#[salsa::tracked]
impl Root {
    /// Choose the default environment if it lists this library root. Otherwise
    /// use the first live environment in [`crate::WorkspaceEnvironments`] order
    /// that lists it. If none does, use the default until the root is evicted.
    ///
    /// R resolves an installed package's imports from the `.libPaths()` of
    /// whichever session loads it, so one copy can resolve differently per
    /// environment. Oak analyzes each copy once, against this environment.
    /// The home moves when the default's resolution first lists a library that
    /// only a workspace environment listed before.
    ///
    /// Use each environment's resolved library list. The merged
    /// [`crate::LibraryRoots`] does not record which environments list the root.
    #[salsa::tracked(returns(copy))]
    pub fn home_environment(self, db: &dyn SourceDb) -> Environment {
        let default = db.default_environment();
        let lists =
            |environment: &Environment| environment.status(db).library_roots().contains(&self);
        if lists(&default) {
            return default;
        }
        db.workspace_environments()
            .environments(db)
            .iter()
            .copied()
            .find(lists)
            .unwrap_or(default)
    }
}

#[salsa::tracked]
impl Package {
    /// The environment for resolving this package's `NAMESPACE` imports,
    /// re-exports and `DESCRIPTION` dependencies.
    ///
    /// An installed package uses its library's [`Root::home_environment()`].
    /// A workspace package selects the environment of its `DESCRIPTION`
    /// directory by the same rules as [`File::environment()`]. A nested
    /// environment can change a file's environment without changing the
    /// package's. If no live root owns the package, use the default.
    #[salsa::tracked(returns(copy))]
    pub fn environment(self, db: &dyn SourceDb) -> Environment {
        let Some(root) = db.root_by_package(self) else {
            return db.default_environment();
        };
        match root.kind(db) {
            RootKind::Library => root.home_environment(db),
            RootKind::Workspace => match self.description_path(db).as_path() {
                Some(path) => anchor_environment(db, &anchor_in_root(db, root, path)),
                None => db.default_environment(),
            },
        }
    }
}

/// A file's workspace root and its nearest enclosing environment directory,
/// if the root's last scan found one.
pub(crate) struct WorkspaceAnchor<'db> {
    pub(crate) root: Root,
    pub(crate) environment_dir: Option<&'db FilePath>,
}

impl<'db> WorkspaceAnchor<'db> {
    /// The nearest enclosing environment directory, else the root.
    pub(crate) fn dir(&self, db: &'db dyn SourceDb) -> &'db FilePath {
        self.environment_dir.unwrap_or_else(|| self.root.path(db))
    }
}

/// Select the workspace directory that anchors a file's relative `source()`
/// paths. Return `None` for virtual documents and files whose [`File::root()`]
/// is absent or is a library root, even if that library is inside a workspace.
///
/// The root is [`File::root()`], so a buffer opened before the first scan
/// still finds its workspace root by path. Its environment directories come
/// from that root's last scan.
pub(crate) fn workspace_anchor(db: &dyn SourceDb, file: File) -> Option<WorkspaceAnchor<'_>> {
    let file_path = file.path(db).as_path()?;
    let root = file
        .root(db)
        .filter(|root| root.kind(db) == RootKind::Workspace)?;
    Some(anchor_in_root(db, root, file_path))
}

/// Select the environment lookup directory from the notebook's path because
/// the cell's virtual URI has no [`workspace_anchor()`].
///
/// [`File::anchor_dir()`] does not use this anchor, so
/// relative `source()` paths in cells have no anchor.
fn notebook_anchor(db: &dyn SourceDb, file: File) -> Option<WorkspaceAnchor<'_>> {
    let notebook = notebook_by_cell(db, file)?;
    let notebook_path = notebook.path(db);
    let root = root_by_path(db, notebook_path)?;
    Some(anchor_in_root(db, root, notebook_path.as_path()?))
}

fn anchor_in_root<'db>(db: &'db dyn SourceDb, root: Root, path: &Utf8Path) -> WorkspaceAnchor<'db> {
    // `environment_dirs` is sorted, so the last enclosing directory is the
    // nearest one.
    let environment_dir = root
        .environment_dirs(db)
        .iter()
        .rfind(|dir| dir.as_path().is_some_and(|dir| path.starts_with(dir)));

    WorkspaceAnchor {
        root,
        environment_dir,
    }
}

/// Library files use their root's home environment. Notebook cells use
/// the notebook's path to select a workspace anchor because their URIs
/// are virtual. Other files use their own workspace anchor. Without an
/// anchor, use the default environment.
pub(crate) fn file_environment(db: &dyn SourceDb, file: File) -> Environment {
    if let Some(root) = file.root(db) {
        if root.kind(db) == RootKind::Library {
            return root.home_environment(db);
        }
    }
    let anchor = workspace_anchor(db, file).or_else(|| notebook_anchor(db, file));
    let Some(anchor) = anchor else {
        return db.default_environment();
    };
    anchor_environment(db, &anchor)
}

/// If the workspace anchor has no live environment, use the root's
/// environment, then the default.
fn anchor_environment(db: &dyn SourceDb, anchor: &WorkspaceAnchor<'_>) -> Environment {
    let environments = environments_by_dir(db);
    environments
        .get(anchor.dir(db))
        .or_else(|| environments.get(anchor.root.path(db)))
        .copied()
        .unwrap_or_else(|| db.default_environment())
}

/// Index live workspace environments by directory. Changes to the environment
/// list or an environment's `dir` invalidate this query. Changes to `status`,
/// `failure` or `pending` do not.
#[salsa::tracked(returns(ref))]
fn environments_by_dir(db: &dyn SourceDb) -> FxHashMap<FilePath, Environment> {
    db.workspace_environments()
        .environments(db)
        .iter()
        .filter_map(|&environment| Some((environment.dir(db).clone()?, environment)))
        .collect()
}
