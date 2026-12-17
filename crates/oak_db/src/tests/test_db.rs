//! Concrete `Db` for query-level unit tests.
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

use crate::test_path::file_path;
use crate::Db;
use crate::DbInputs;
use crate::EditorBuffers;
use crate::Environment;
use crate::EnvironmentStatus;
use crate::File;
use crate::FileRevision;
use crate::IdentityMap;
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

type Events = Arc<Mutex<Vec<salsa::Event>>>;

#[salsa::db]
#[derive(Clone)]
pub(super) struct TestDb {
    storage: salsa::Storage<Self>,
    events: Events,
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
    pub(super) fn new() -> Self {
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
    pub(super) fn with_full_package_lookup() -> Self {
        Self {
            full_package_lookup: true,
            ..Self::new()
        }
    }

    /// Supply immutable file contents before any queries run.
    pub(super) fn with_files(files: impl IntoIterator<Item = (Utf8PathBuf, String)>) -> Self {
        Self {
            files: files.into_iter().collect(),
            ..Self::new()
        }
    }

    /// Supply immutable contents for `path`. File reads are untracked, so call
    /// this before any query reads `path`.
    pub(super) fn insert_file(&mut self, path: Utf8PathBuf, contents: String) {
        self.files.insert(path, contents);
    }

    /// Matches query names by substring in the key's `Debug` representation.
    pub(super) fn executions(&self, name: &str) -> usize {
        self.count_executions(|key| format!("{key:?}").contains(name))
    }

    /// Executions of the query named exactly `name`, such as
    /// `sourcing_files_by_target` or `File::semantic_index`. A key's `Debug`
    /// representation is the query's name, with a trailing `_` for a tracked
    /// method, then its arguments in parentheses.
    pub(super) fn executions_of(&self, name: &str) -> usize {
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
    pub(super) fn executed_queries(&self) -> BTreeSet<String> {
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
    pub(super) fn executions_for(&self, name: &str, file: File) -> usize {
        let id = file.as_id();
        self.count_executions(|key| key.key_index() == id && format!("{key:?}").contains(name))
    }

    pub(super) fn reused_slot(&self, ingredient: &str) -> bool {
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
pub(super) fn workspace_root(db: &impl Db, path: &str) -> Root {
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
pub(super) fn set_library_roots(db: &mut dyn Db, roots: Vec<Root>) {
    db.default_environment()
        .set_status(db)
        .to(EnvironmentStatus::Resolved(roots.clone()));
    db.library_roots().set_roots(db).to(roots);
}

/// Build a fresh empty `RootKind::Library` `Root` at `path`.
pub(super) fn library_root(db: &impl Db, path: &str) -> Root {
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
pub(super) fn make_package(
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
pub(crate) fn default_package(db: &dyn SourceDb, name: &str) -> Option<Package> {
    db.default_environment().package_by_name(db, name)
}

#[salsa::db]
impl Db for TestDb {}
