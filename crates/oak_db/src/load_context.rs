//! Determines a file's loader and the layers that loader makes visible.
//!

//! Does not read the file's semantic index, so [`File::cross_file_layers()`]
//! can call it while building that index.

pub(crate) mod contrib;

use camino::Utf8Path;

use crate::db::notebook_by_cell;
use crate::directory::collation_basename_key;
use crate::file_imports::CollationView;
use crate::lookup_counts::count_work;
use crate::search::DEFAULT_SEARCH_PATH_PACKAGES;
use crate::Environment;
use crate::File;
use crate::Package;
use crate::SourceDb;

/// Files, namespace imports, and packages supplied by a file's loader.
///
/// Source inheritance is lowered separately because it can add an
/// offset-narrowed [`ImportLayer::SourcingFile`].
pub(crate) struct LoadContext {
    pub kind: LoadKind,

    pub environments: EnvironmentChain,

    /// Names of packages the loader attaches. Lowering omits names not found
    /// in the loader's [`LoadKind::environment()`].
    pub implicit_attaches: Vec<&'static str>,

    /// Which packages to search after the loader's attachments.
    pub search_path: SearchPathKind,

    /// Which loader produced this context. Resolution ignores it; diagnostics
    /// use it to name what already loads the file.
    pub loader: Option<Loader>,
}

/// Environments in child-to-parent lookup order.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct EnvironmentChain(pub Vec<LoadEnvironment>);

/// Files writing into one environment, in forward execution order.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) struct LoadEnvironment {
    pub files: Vec<File>,
}

impl EnvironmentChain {
    pub(crate) fn own(file: File) -> Self {
        Self(vec![LoadEnvironment { files: vec![file] }])
    }

    pub(crate) fn lookup_frames(
        &self,
    ) -> impl Iterator<Item = impl Iterator<Item = File> + '_> + '_ {
        self.0
            .iter()
            .map(|environment| environment.files.iter().rev().copied())
    }

    pub(crate) fn lookup_files(&self) -> impl Iterator<Item = File> + '_ {
        self.lookup_frames().flatten()
    }
}

/// What runs a file as part of a larger load, along with its siblings. A
/// `source()` call into a file that the same loader also runs forms a cycle,
/// and `oak_diagnostics` names the loader when it reports one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loader {
    /// A package loads its `R/` files in collation order.
    Package,
    /// A notebook runs its cells in document order.
    Notebook,
    /// A Shiny app loads its `global.R` and `R/` files through
    /// `shiny::loadSupport()`.
    ShinyApp,
    /// testthat sources `helper*.R` and `setup*.R` before the tests.
    Testthat,
}

/// The search path `file`'s loader ends with. Reads only paths and source
/// text, so it is safe to call while a semantic index is being built.
pub(crate) fn search_path_kind(db: &dyn SourceDb, file: File) -> SearchPathKind {
    load_context(db, file, CollationView::Deferred).search_path
}

/// The loader that owns `file`, if one does. Reads only paths and source text,
/// so it is safe to call while a semantic index is being built.
pub(crate) fn loader(db: &dyn SourceDb, file: File) -> Option<Loader> {
    load_context(db, file, CollationView::Deferred).loader
}

/// The kind of `file`'s loader, which doesn't depend on the collation view.
/// Reads only paths and source text, so it is safe to call while a semantic
/// index is being built.
///
/// Tracked because name lookup reads it on warm queries through
/// `File::can_be_sourced()`, and an untracked read would
/// rebuild every loader environment, copying the package collation and
/// sorting testthat support files, to learn the kind.
#[salsa::tracked(returns(copy))]
pub(crate) fn load_kind(db: &dyn SourceDb, file: File) -> LoadKind {
    load_context(db, file, CollationView::Deferred).kind
}

/// The scan treats the file frame as global only for standalone scripts.
/// [`loader()`] doesn't read the semantic index, so the scan can ask this
/// question while building that index.
///
/// This query invalidates the index only when the boolean changes.
/// Reordering a package's files can rerun the query without changing
/// whether the package loads `file`.
#[salsa::tracked(returns(copy))]
pub(crate) fn file_frame_is_global(db: &dyn SourceDb, file: File) -> bool {
    loader(db, file).is_none()
}

/// Resolver context selected by the loader.
///
/// Separate from [`SearchPathKind`] because testthat uses the package
/// namespace with the default session search path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub(crate) enum LoadKind {
    /// Use the package's `NAMESPACE` imports and add its `Depends` to the
    /// search path.
    Namespace(Package),

    /// Allow source-site inheritance.
    Session,
}

impl LoadKind {
    /// Whether source-site inheritance is excluded because the loader fixes
    /// runtime evaluation order.
    pub fn fixes_load_order(self) -> bool {
        matches!(self, LoadKind::Namespace(_))
    }

    /// Resolve loader-supplied packages in the package's environment for a
    /// namespace context, or the file's environment for a session context.
    /// A `testthat` file in a nested environment still sees the same `NAMESPACE`
    /// imports as the package's `R/` files. Use
    /// [`File::loader_package_by_name()`] to look up a package for this context
    /// from a file alone.
    pub fn environment(self, db: &dyn SourceDb, file: File) -> Environment {
        match self {
            LoadKind::Namespace(package) => package.environment(db),
            LoadKind::Session => file.environment(db),
        }
    }
}

/// Selects the [`SearchPathTail`] independently of namespace lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchPathKind {
    /// Only `base`. Package code cannot rely on the other packages that R
    /// attaches at session startup.
    Base,

    /// A session's default search path.
    Default,
}

impl SearchPathKind {
    /// The packages this search path attaches before any code runs.
    pub fn attached_names(self) -> &'static [&'static str] {
        match self {
            SearchPathKind::Base => &["base"],
            SearchPathKind::Default => &DEFAULT_SEARCH_PATH_PACKAGES,
        }
    }

    pub fn tail(self, environment: Environment) -> SearchPathTail {
        match self {
            SearchPathKind::Base => SearchPathTail::Base(environment),
            SearchPathKind::Default => SearchPathTail::Default(environment),
        }
    }
}

/// The last part of R's search path and the environment used to resolve
/// its packages. When two files source the same helper, each context
/// keeps its sourcing file's tail and resolves it in that environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchPathTail {
    /// Only `base`. The loader supplies `NAMESPACE` imports and `Depends`
    /// in separate layers.
    Base(Environment),

    Default(Environment),
}

impl SearchPathTail {
    pub(crate) fn kind(self) -> SearchPathKind {
        match self {
            SearchPathTail::Base(_) => SearchPathKind::Base,
            SearchPathTail::Default(_) => SearchPathKind::Default,
        }
    }

    /// See [`SearchPathKind::attached_names()`].
    pub(crate) fn attached_names(self) -> &'static [&'static str] {
        self.kind().attached_names()
    }

    /// The names from [`SearchPathTail::attached_names()`] in lookup order,
    /// paired with their packages. Keep names missing from the environment's
    /// index so callers can distinguish an unindexed package from one that
    /// isn't on the search path.
    pub(crate) fn packages(
        self,
        db: &dyn SourceDb,
    ) -> impl Iterator<Item = (&'static str, Option<Package>)> + '_ {
        let environment = self.environment();
        self.attached_names()
            .iter()
            .map(move |&name| (name, environment.package_by_name(db, name)))
    }

    pub(crate) fn environment(self) -> Environment {
        match self {
            SearchPathTail::Base(environment) | SearchPathTail::Default(environment) => environment,
        }
    }
}

/// Selects the first matching loader. Classifications overlap, so notebook
/// cells come first (a cell is never a package or app file), `testthat`
/// precedes package loading, and package ownership precedes directory
/// conventions.
pub(crate) fn load_context(db: &dyn SourceDb, file: File, view: CollationView) -> LoadContext {
    count_work!(LoadContext);
    if let Some(context) = notebook_load_context(db, file, view) {
        return context;
    }
    if let Some(context) = contrib::testthat::load_context(db, file, view) {
        return context;
    }
    if let Some(context) = package_load_context(db, file, view) {
        return context;
    }

    // Shiny follows directory layout, so package ownership does not exclude an
    // app under `inst/app/`.
    if let Some(context) = contrib::shiny::load_context(db, file, view) {
        return context;
    }

    standalone_load_context(file)
}

/// Uses document order to approximate notebook execution order because users
/// can run cells in any order, which is not known statically. Top-level code
/// sees the sequence through its own cell, while deferred code (function bodies)
/// sees the completed sequence. Lookup runs in reverse document order so later
/// bindings shadow earlier ones.
///
/// Applies to open Jupyter notebooks and Quarto / R Markdown documents, which
/// the editor presents as notebooks.
fn notebook_load_context(
    db: &dyn SourceDb,
    file: File,
    view: CollationView,
) -> Option<LoadContext> {
    let notebook = notebook_by_cell(db, file)?;
    let cells = notebook.cells(db);
    let prefix_len = cells.iter().position(|cell| *cell == file)?;

    let environment = load_environment(file, cells, view, prefix_len);

    Some(LoadContext {
        kind: LoadKind::Session,
        environments: EnvironmentChain(vec![environment]),
        implicit_attaches: Vec::new(),
        search_path: SearchPathKind::Default,
        loader: Some(Loader::Notebook),
    })
}

/// A loadable `R/` file of a package, one of the files in `package.files()`.
///
/// Package membership alone does not make a file loadable. `data-raw/`, `inst/`,
/// and `R/` files omitted from `Collate:` are `package.scripts()` and remain
/// standalone.
fn package_load_context(db: &dyn SourceDb, file: File, view: CollationView) -> Option<LoadContext> {
    let package = file.package(db)?;
    let files = package.files(db);

    let prefix_len = files.iter().position(|sibling| *sibling == file)?;

    let environment = load_environment(file, files, view, prefix_len);

    Some(LoadContext {
        kind: LoadKind::Namespace(package),
        environments: EnvironmentChain(vec![environment]),
        implicit_attaches: Vec::new(),
        search_path: SearchPathKind::Base,
        loader: Some(Loader::Package),
    })
}

/// A file nothing else loads. Its environment contains only its own bindings.
fn standalone_load_context(file: File) -> LoadContext {
    LoadContext {
        kind: LoadKind::Session,
        environments: EnvironmentChain::own(file),
        implicit_attaches: Vec::new(),
        search_path: SearchPathKind::Default,
        loader: None,
    }
}

/// The `R/`-directory environment sequence visible to `file`.
pub(crate) fn collation_environment(
    db: &dyn SourceDb,
    file: File,
    view: CollationView,
) -> LoadEnvironment {
    let files = file.collation_siblings(db);

    // Locate present files by identity because `A.R` and `a.R` share a sort
    // key but occupy distinct load positions. The key estimates the position
    // only for an orphan file the scanner has not placed yet.
    let prefix_len = match files.iter().position(|sibling| *sibling == file) {
        Some(position) => position,
        None => {
            let own_key = collation_basename_key(file, db);
            files.partition_point(|sibling| collation_basename_key(*sibling, db) < own_key)
        },
    };

    load_environment(file, files, view, prefix_len)
}

/// `prefix_len` is the file's position in runtime load order, or its insertion
/// position if the scanner has not placed it in `collation` yet. Including the
/// file itself preserves its contribution's position in tracked equality.
pub(crate) fn load_environment(
    file: File,
    collation: &[File],
    view: CollationView,
    prefix_len: usize,
) -> LoadEnvironment {
    let mut files = collation[..prefix_len].to_vec();
    files.push(file);
    if view == CollationView::Deferred {
        let present = collation.get(prefix_len) == Some(&file);
        files.extend_from_slice(&collation[prefix_len + usize::from(present)..]);
    }
    LoadEnvironment { files }
}

/// Whether `file` sits directly in an `R/` directory, which Shiny autoloads
/// alongside its app. The directory name is case-sensitive to match
/// [`load_context()`] and the package scanner.
pub(crate) fn in_r_directory(file: File, db: &dyn SourceDb) -> bool {
    let Some(path) = file.path(db).as_path() else {
        return false;
    };
    path.parent().and_then(Utf8Path::file_name) == Some("R")
}
