//! Concrete `Db` and fixture builders for query-level tests, in `oak_db` and in
//! crates that read its queries, such as `oak_diagnostics`.
//!
//! Supplies singleton inputs, immutable in-memory file contents, and a Salsa
//! event recorder for query execution counts. Missing fixture files never fall
//! through to the host filesystem.

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use aether_path::FilePath;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_package_metadata::namespace::Namespace;
use rustc_hash::FxHashMap;
use salsa::plumbing::AsId;
use salsa::Database;
use salsa::Setter;
use stdext::SortedVec;

pub use crate::test_path::file_path;
use crate::Db;
use crate::DbInputs;
use crate::EditorBuffers;
use crate::Environment;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::IdentityMap;
use crate::ImportLayer;
use crate::LibraryRoots;
use crate::OpenNotebooks;
use crate::OrphanRoot;
use crate::Package;
use crate::PackageFiles;
use crate::PackageJobs;
use crate::Root;
use crate::RootKind;
use crate::SourceDb;
use crate::StubFiles;
use crate::WorkspaceEnvironments;
use crate::WorkspaceRoots;

pub mod value_capture;

type Events = Arc<Mutex<Vec<salsa::Event>>>;

#[salsa::db]
#[derive(Clone)]
pub struct TestDb {
    storage: salsa::Storage<Self>,
    events: Events,
    #[cfg(test)]
    full_package_lookup: bool,
    files: FxHashMap<Utf8PathBuf, String>,
    workspace_roots: Arc<OnceLock<WorkspaceRoots>>,
    library_roots: Arc<OnceLock<LibraryRoots>>,
    orphan_root: Arc<OnceLock<OrphanRoot>>,
    workspace_environments: Arc<OnceLock<WorkspaceEnvironments>>,
    default_environment: Arc<OnceLock<Environment>>,
    package_jobs: Arc<OnceLock<PackageJobs>>,
    identity_map: Arc<IdentityMap>,
    open_notebooks: Arc<OnceLock<OpenNotebooks>>,
    stub_files: Arc<OnceLock<StubFiles>>,
    editor_buffers: EditorBuffers,
}

impl TestDb {
    pub fn new() -> Self {
        let events = Events::default();
        let storage = salsa::Storage::new(Some(Box::new({
            let events = events.clone();
            move |event| {
                events.lock().unwrap().push(event);
            }
        })));
        Self {
            storage,
            events,
            #[cfg(test)]
            full_package_lookup: false,
            files: FxHashMap::default(),
            workspace_roots: Arc::new(OnceLock::new()),
            library_roots: Arc::new(OnceLock::new()),
            orphan_root: Arc::new(OnceLock::new()),
            workspace_environments: Arc::new(OnceLock::new()),
            default_environment: Arc::new(OnceLock::new()),
            package_jobs: Arc::new(OnceLock::new()),
            identity_map: Arc::default(),
            open_notebooks: Arc::new(OnceLock::new()),
            stub_files: Arc::new(OnceLock::new()),
            editor_buffers: EditorBuffers::default(),
        }
    }

    /// Salsa does not track the lookup mode. A fresh database keeps the scan
    /// from reusing a declaration table built with the shortcuts enabled.
    /// Only `oak_db`'s own tests can turn the shortcuts off, through
    /// `DbInputs::full_package_lookup()`.
    #[cfg(test)]
    pub fn with_full_package_lookup() -> Self {
        Self {
            full_package_lookup: true,
            ..Self::new()
        }
    }

    /// Supply immutable file contents before any queries run.
    pub fn with_files(files: impl IntoIterator<Item = (Utf8PathBuf, String)>) -> Self {
        Self {
            files: files.into_iter().collect(),
            ..Self::new()
        }
    }

    /// Supply immutable contents for `path`. File reads are untracked, so call
    /// this before any query reads `path`.
    pub fn insert_file(&mut self, path: Utf8PathBuf, contents: String) {
        self.files.insert(path, contents);
    }

    /// Matches query names by substring in the key's `Debug` representation.
    pub fn executions(&self, name: &str) -> usize {
        self.count_executions(|key| format!("{key:?}").contains(name))
    }

    /// Executions of the query named exactly `name`, such as
    /// `sourcing_files_by_target` or `File::semantic_index`. A key's `Debug`
    /// representation is the query's name, with a trailing `_` for a tracked
    /// method, then its arguments in parentheses.
    pub fn executions_of(&self, name: &str) -> usize {
        self.count_executions(|key| {
            let key = format!("{key:?}");
            let Some((query, _)) = key.split_once('(') else {
                return false;
            };
            query.strip_suffix('_').unwrap_or(query) == name
        })
    }

    /// The names of every query that executed, as [`TestDb::executions_of()`]
    /// spells them.
    pub fn executed_queries(&self) -> BTreeSet<String> {
        salsa::attach(self, || {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter_map(|event| match &event.kind {
                    salsa::EventKind::WillExecute { database_key } => {
                        let key = format!("{database_key:?}");
                        let query = key.split_once('(').map_or(key.as_str(), |(query, _)| query);
                        Some(query.strip_suffix('_').unwrap_or(query).to_string())
                    },
                    _ => None,
                })
                .collect()
        })
    }

    /// Like [`TestDb::executions()`], restricted to `file`.
    ///
    /// Only valid when [`File`] is the query's sole key, so Salsa uses its ID
    /// directly. Queries such as [`File::cross_file_layers()`] intern a tuple
    /// of arguments instead, so comparing their key index to a file ID cannot
    /// identify that file's executions.
    pub fn executions_for(&self, name: &str, file: File) -> usize {
        let id = file.as_id();
        self.count_executions(|key| key.key_index() == id && format!("{key:?}").contains(name))
    }

    pub fn reused_slot(&self, ingredient: &str) -> bool {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|event| match event.kind {
                salsa::EventKind::DidReuseInternedValue { key, .. } => {
                    self.ingredient_debug_name(key.ingredient_index()) == ingredient
                },
                _ => false,
            })
    }

    /// [`salsa::attach()`] lets the key's `Debug` formatter resolve query names
    /// using this database.
    fn count_executions(&self, matches: impl Fn(salsa::DatabaseKeyIndex) -> bool) -> usize {
        salsa::attach(self, || {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| match &event.kind {
                    salsa::EventKind::WillExecute { database_key } => matches(*database_key),
                    _ => false,
                })
                .count()
        })
    }
}

impl Default for TestDb {
    fn default() -> Self {
        Self::new()
    }
}

#[salsa::db]
impl salsa::Database for TestDb {}

#[salsa::db]
impl DbInputs for TestDb {
    fn read_to_string(&self, path: &Utf8Path) -> io::Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn read(&self, path: &Utf8Path) -> io::Result<Vec<u8>> {
        self.read_to_string(path).map(String::into_bytes)
    }

    fn workspace_roots(&self) -> WorkspaceRoots {
        *self
            .workspace_roots
            .get_or_init(|| WorkspaceRoots::empty(self))
    }

    fn library_roots(&self) -> LibraryRoots {
        *self.library_roots.get_or_init(|| LibraryRoots::empty(self))
    }

    fn orphan_root(&self) -> OrphanRoot {
        *self.orphan_root.get_or_init(|| OrphanRoot::empty(self))
    }

    fn workspace_environments(&self) -> WorkspaceEnvironments {
        *self
            .workspace_environments
            .get_or_init(|| WorkspaceEnvironments::empty(self))
    }

    fn default_environment(&self) -> Environment {
        *self
            .default_environment
            .get_or_init(|| Environment::new_default(self))
    }

    fn package_jobs(&self) -> PackageJobs {
        *self.package_jobs.get_or_init(|| PackageJobs::idle(self))
    }

    fn identity_map(&self) -> &IdentityMap {
        &self.identity_map
    }

    fn open_notebooks(&self) -> OpenNotebooks {
        *self
            .open_notebooks
            .get_or_init(|| OpenNotebooks::empty(self))
    }

    #[cfg(test)]
    fn full_package_lookup(&self) -> bool {
        self.full_package_lookup
    }

    fn stub_files(&self) -> StubFiles {
        *self.stub_files.get_or_init(|| StubFiles::bundled(self))
    }

    fn editor_buffers_mut(&mut self) -> &mut EditorBuffers {
        &mut self.editor_buffers
    }
}

#[salsa::db]
impl SourceDb for TestDb {
    fn file_by_path(&self, path: &FilePath) -> Option<crate::File> {
        crate::db::file_by_path_query(self, path)
    }

    fn root_by_package(&self, pkg: crate::Package) -> Option<crate::Root> {
        crate::db::root_by_package_query(self, pkg)
    }

    fn live_roots(&self) -> &[crate::LiveRoot] {
        crate::db::live_roots_query(self)
    }
}

/// Build a fresh empty `RootKind::Workspace` `Root` at `path`. Each
/// call allocates a new salsa entity; tests that need to assert on
/// root identity should retain the returned value.
pub fn workspace_root(db: &impl Db, path: &str) -> Root {
    Root::new(
        db,
        file_path(path),
        RootKind::Workspace,
        vec![],
        vec![],
        vec![],
    )
}

/// Replace the merged library roots and list them all in the default
/// environment, keeping `LibraryRoots` the union of the live environments'
/// libraries as `oak_scan`'s environment writers would.
pub fn set_library_roots(db: &mut dyn Db, roots: Vec<Root>) {
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(db).to(roots);
}

/// Build a fresh empty `RootKind::Library` `Root` at `path`.
pub fn library_root(db: &impl Db, path: &str) -> Root {
    Root::new(
        db,
        file_path(path),
        RootKind::Library,
        vec![],
        vec![],
        vec![],
    )
}

/// Build a package `pkg_name` with the given namespace and `R/` files (each
/// back-pointing to it), rooted under `ws/{pkg_name}`. Not registered on any
/// root, so callers can assemble several packages into one workspace. Returns
/// the package and its files in the given order.
pub fn make_package(
    db: &mut TestDb,
    pkg_name: &str,
    namespace: Namespace,
    files: &[(&str, &str)],
) -> (Package, Vec<File>) {
    let pkg = Package::new(
        db,
        file_path(&format!("ws/{pkg_name}/DESCRIPTION")),
        pkg_name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    let entities: Vec<File> = files
        .iter()
        .map(|(path, contents)| {
            File::new(
                db,
                file_path(path),
                FileRevision::zero(),
                Some(contents.to_string()),
                Some(pkg),
            )
        })
        .collect();
    pkg.set_source_files(db, entities.clone());
    (pkg, entities)
}

/// The package named `name` as the default environment sees it, for tests
/// whose libraries come from `set_library_paths()` or that only use
/// workspace packages.
pub fn default_package(db: &dyn SourceDb, name: &str) -> Option<Package> {
    db.default_environment().package_by_name(db, name)
}

/// Register bare installed packages (empty namespace) on `LibraryRoots`, one
/// root each, so `package_by_name` finds them. Their NSE effects come from the
/// stub declarations keyed on the name, so no namespace is needed here.
pub fn install_packages(db: &mut TestDb, names: &[&str]) {
    let roots: Vec<Root> = names
        .iter()
        .map(|&name| {
            let root = library_root(db, &format!("libs/{name}"));
            let pkg = Package::new(
                db,
                file_path(&format!("libs/{name}/DESCRIPTION")),
                name.to_string(),
                FileRevision::zero(),
                FileRevision::zero(),
                None,
                None,
                PackageFiles::default(),
                Vec::new(),
            );
            root.set_packages(db).to(vec![pkg]);
            root
        })
        .collect();
    set_library_roots(db, roots);
}

/// A library package: name, `NAMESPACE` text, source of its single `R/` file
/// (`None` for a package without fetched sources) and `Depends` field.
pub type Library<'a> = (&'a str, &'a str, Option<&'a str>, &'a str);

/// Replace the library roots with one root per package, each with a minimal
/// `DESCRIPTION`.
pub fn install_library(db: &mut TestDb, libraries: &[Library]) -> Vec<Package> {
    let mut roots = Vec::new();
    let mut packages = Vec::new();
    for &(name, namespace, source, depends) in libraries {
        let description_path = file_path(&format!("libs/{name}/DESCRIPTION"));
        db.insert_file(
            description_path.as_path().unwrap().to_path_buf(),
            format!("Package: {name}\nVersion: 1.0.0\nDepends: {depends}\n"),
        );
        let package = Package::new(
            &*db,
            description_path,
            name.to_string(),
            FileRevision::zero(),
            FileRevision::zero(),
            None,
            Some(Namespace::parse(namespace).unwrap()),
            PackageFiles::default(),
            Vec::new(),
        );
        let files: Vec<File> = source
            .map(|text| {
                File::new(
                    &*db,
                    file_path(&format!("libs/{name}/R/{name}.R")),
                    FileRevision::zero(),
                    Some(text.to_string()),
                    Some(package),
                )
            })
            .into_iter()
            .collect();
        package.set_source_files(db, files);
        let root = library_root(&*db, &format!("libs/{name}"));
        root.set_packages(db).to(vec![package]);
        roots.push(root);
        packages.push(package);
    }
    set_library_roots(db, roots);
    packages
}

/// Register an installed package that really binds and exports `symbols`, so
/// `Package::resolve` finds them. `install_packages` registers packages with no
/// files, which makes every `Package` layer inert. Additive across calls, so
/// several fixtures can coexist.
pub fn install_package_binding(db: &mut TestDb, name: &str, symbols: &[&str]) {
    let pkg = install_package_exports(db, name, symbols);
    let contents: String = symbols
        .iter()
        .map(|symbol| format!("{symbol} <- function(...) NULL\n"))
        .collect();
    let file = File::new(
        db,
        file_path(&format!("libs/{name}/R/exports.R")),
        FileRevision::zero(),
        Some(contents),
        Some(pkg),
    );
    pkg.set_source_files(db, vec![file]);
}

/// Register an installed package whose NAMESPACE exports `symbols` but which
/// has no source files, so it binds the names without definitions.
pub fn install_package_exports(db: &mut TestDb, name: &str, symbols: &[&str]) -> Package {
    let root = library_root(db, &format!("libs/{name}"));
    let namespace = Namespace {
        exports: SortedVec::from_vec(symbols.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    let pkg = Package::new(
        db,
        file_path(&format!("libs/{name}/DESCRIPTION")),
        name.to_string(),
        FileRevision::zero(),
        FileRevision::zero(),
        None,
        Some(namespace),
        PackageFiles::default(),
        Vec::new(),
    );
    root.set_packages(db).to(vec![pkg]);

    let mut roots = db.library_roots().roots(db).clone();
    roots.push(root);
    set_library_roots(db, roots);
    pkg
}

/// Render `ImportLayer`s to a stable, assertable shape. `File` layers
/// collapse to their basename.
pub fn shape(db: &TestDb, layers: &[ImportLayer]) -> Vec<String> {
    layers
        .iter()
        .map(|layer| match layer {
            ImportLayer::From(package) => {
                let mut entries: Vec<(String, String)> = package
                    .imported_from(db)
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                entries.sort();
                format!("From({entries:?})")
            },
            ImportLayer::Import(p) => format!("Import({})", p.name(db)),
            ImportLayer::Package(p) => format!("Package({})", p.name(db)),
            ImportLayer::File(file) => {
                let url = file.path(db).to_url();
                format!("File({})", url.path().rsplit('/').next().unwrap_or("?"))
            },
            ImportLayer::SourcingFile(view) => {
                let url = view.file().path(db).to_url();
                format!("File({})", url.path().rsplit('/').next().unwrap_or("?"))
            },
        })
        .collect()
}

/// Register these scripts under the workspace root `w`, replacing the
/// workspace roots.
pub fn workspace_scripts(db: &mut TestDb, scripts: &[(&str, &str)]) -> Vec<File> {
    let root = workspace_root(db, "w");
    let files: Vec<File> = scripts
        .iter()
        .map(|(path, contents)| {
            File::new(
                &*db,
                file_path(&format!("w/{path}")),
                FileRevision::zero(),
                Some(contents.to_string()),
                None,
            )
        })
        .collect();
    root.set_scripts(db).to(files.clone());
    db.workspace_roots().set_roots(db).to(vec![root]);
    files
}

#[salsa::db]
impl Db for TestDb {}
