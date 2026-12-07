//! Help for packages in the workspace, rendered from their saved Rd files.
//!
//! Lookup selects a topic through `oak_db`'s indexed Rd files, reads the bytes
//! R would stage for it (the selected topic, the package's `DESCRIPTION` and
//! its local macro files), and derives a [`WorkspaceKey`] from digests of those
//! bytes, their package-relative paths, the installed `RdMacros` dependencies
//! and the document's library paths. A cache miss returns a [`WorkspaceJob`]
//! that owns the same bytes. Rendering stages exactly those bytes, so a save
//! during the render can't put newer bytes under an older key, and rewriting a
//! file with identical bytes keeps its key.
//!
//! Rendered pages live in a bounded, process-local cache, bound to the R
//! executable given to [`HelpCache::with_workspace_r()`]. Render failures are
//! cached under their key. Timeouts and cancellations are not.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::hash::Hash;
use std::hash::Hasher;
use std::ops::ControlFlow;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use aether_r_process::RunOptions;
use anyhow::anyhow;
use oak_cache::digest;
use oak_db::Db;
use oak_db::Environment;
use oak_db::Package;
use oak_db::RdTopicLookup;
use oak_db::RootKind;
use oak_db::SourceDb;
use oak_package_metadata::description::Description;
use stdext::panic::spawn_blocking;
use tempfile::TempDir;

use crate::HelpCache;
use crate::HelpJob;
use crate::HelpLookup;
use crate::lookup::library_paths;
use crate::package::is_valid_name;
use crate::render::R_ENV;
use crate::render::STATUS_UNAVAILABLE;
use crate::render::path_str;
use crate::render::run_in_staging;

pub(crate) const SCRIPT: &str = include_str!("../scripts/render_topic.R");

/// Bounds of the process-local page cache. A single page larger than the byte
/// limit is still kept, alone.
const MAX_PAGES: usize = 256;
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// Staging keeps the package and R's result in separate directories, so no
/// package name can collide with a result file.
const INPUT_DIR: &str = "input";
const OUTPUT_DIR: &str = "output";
const HTML_FILENAME: &str = "topic.html";
const FAILURE_FILENAME: &str = "failure.txt";

/// A workspace package that documentation resolution selected, identified by
/// its `oak_db` package, directory and name.
///
/// Lookup checks that this package is still in a live workspace root with
/// this name at this directory before reading its Rd files. It doesn't look
/// the name up again: two workspace checkouts of one package can both be
/// live, and resolution may have selected either.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspacePackage {
    package: Package,
    root: PathBuf,
    name: String,
}

impl WorkspacePackage {
    /// `None` for a package whose `DESCRIPTION` has no local path.
    pub(crate) fn from_package(db: &dyn SourceDb, package: Package) -> Option<Self> {
        let root = package.description_path(db).as_path()?.parent()?;
        Some(Self {
            package,
            root: root.as_std_path().to_path_buf(),
            name: package.name(db).clone(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Snapshot the files R reads to render the topic at `topic` with `bytes`:
    /// `package`'s `DESCRIPTION` and local macros, with the metadata parsed
    /// from that same `DESCRIPTION`. `None` when a file can't be read or lies
    /// outside the package directory.
    fn inputs(
        &self,
        db: &dyn SourceDb,
        package: Package,
        topic: &Path,
        bytes: Arc<[u8]>,
    ) -> Option<WorkspaceInputs> {
        let Some(snapshot) = package.description_snapshot(db).as_ref() else {
            log::trace!(
                "Can't read the `DESCRIPTION` of workspace package '{name}'",
                name = self.name
            );
            return None;
        };
        let topic = self.staged(topic, bytes)?;
        let macros = package
            .rd_macros(db)
            .iter()
            .map(|file| self.staged(file.path().as_path()?.as_std_path(), file.bytes(db)?))
            .collect::<Option<Vec<_>>>()?;
        let description = &snapshot.description;
        Some(WorkspaceInputs {
            version: description.version.clone(),
            encoding: description.fields.get("Encoding").map(str::to_string),
            rd_macros: description.rd_macros().unwrap_or_default(),
            description: Arc::clone(&snapshot.text),
            topic,
            macros,
        })
    }

    fn staged(&self, path: &Path, bytes: Arc<[u8]>) -> Option<StagedFile> {
        let relative = path.strip_prefix(&self.root).ok()?;
        Some(StagedFile {
            relative: relative.to_path_buf(),
            bytes,
        })
    }

    /// The package, if a live workspace root still holds it and it still has
    /// this name at this directory.
    pub(crate) fn live(&self, db: &dyn SourceDb) -> Option<Package> {
        let in_workspace = db
            .root_by_package(self.package)
            .is_some_and(|root| root.kind(db) == RootKind::Workspace);
        if !in_workspace || Self::from_package(db, self.package).as_ref() != Some(self) {
            return None;
        }
        Some(self.package)
    }
}

/// Everything that determines a rendered workspace page, without the bytes.
///
/// The staged files enter by SHA-256 digests of the bytes the job stages,
/// with their package-relative paths, in staging order. A file rewritten with
/// identical bytes keeps its key, and different bytes get a different key
/// even when `oak_db` can't tell the reads apart by revision.
///
/// The render script and the render stage are compiled in, and the R
/// executable is fixed for the cache's lifetime (see
/// [`HelpCache::with_workspace_r()`]), so they aren't part of the key.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct WorkspaceKey {
    package: WorkspacePackage,
    description: String,
    topic: FileKey,
    macros: Vec<FileKey>,
    dependencies: Vec<MacroDependency>,
    library_paths: Vec<PathBuf>,
}

/// A staged file's package-relative path and the digest of its bytes.
#[derive(Debug, PartialEq, Eq, Hash)]
struct FileKey {
    relative: PathBuf,
    digest: String,
}

/// An `RdMacros` package as R would resolve it from the library paths.
#[derive(Debug, PartialEq, Eq, Hash)]
enum MacroDependency {
    /// Unlike [`crate::InstalledPackage`], `Built` is optional.
    Installed {
        dir: PathBuf,
        name: String,
        version: String,
        built: Option<String>,
        rd_macros: Vec<String>,
    },
    /// Recorded so that installing the package changes the key.
    Missing(String),
}

/// A render of one workspace topic, owning the bytes its key was derived from.
///
/// Equality and hashing use the key only, which determines the bytes through
/// their digests.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceJob {
    key: Arc<WorkspaceKey>,
    inputs: Arc<WorkspaceInputs>,
}

#[derive(Debug)]
struct WorkspaceInputs {
    version: String,
    encoding: Option<String>,
    /// The `RdMacros` packages named by `description`.
    rd_macros: Vec<String>,
    description: Arc<str>,
    topic: StagedFile,
    macros: Vec<StagedFile>,
}

/// A file to stage at `relative`, its path relative to the package root.
#[derive(Debug)]
struct StagedFile {
    relative: PathBuf,
    bytes: Arc<[u8]>,
}

impl StagedFile {
    fn key(&self) -> FileKey {
        FileKey {
            relative: self.relative.clone(),
            digest: digest(&self.bytes),
        }
    }
}

impl PartialEq for WorkspaceJob {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for WorkspaceJob {}

impl Hash for WorkspaceJob {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
    }
}

impl WorkspaceJob {
    pub(crate) fn key(&self) -> &Arc<WorkspaceKey> {
        &self.key
    }

    pub(crate) fn package(&self) -> &WorkspacePackage {
        &self.key.package
    }

    pub(crate) fn library_paths(&self) -> &[PathBuf] {
        &self.key.library_paths
    }
}

/// Rendered workspace pages, bounded in count and size and evicted least
/// recently used first. Every page comes from the cache's workspace R.
#[derive(Debug)]
pub(crate) struct WorkspacePages(Mutex<Pages<WorkspaceKey>>);

impl Default for WorkspacePages {
    fn default() -> Self {
        Self(Mutex::new(Pages::new(MAX_PAGES, MAX_BYTES)))
    }
}

impl WorkspacePages {
    fn get(&self, key: &WorkspaceKey) -> Option<Page> {
        self.lock().get(key)
    }

    pub(crate) fn contains(&self, key: &WorkspaceKey) -> bool {
        self.lock().entries.contains_key(key)
    }

    fn insert(&self, key: Arc<WorkspaceKey>, page: Page) {
        self.lock().insert(key, page);
    }

    fn lock(&self) -> MutexGuard<'_, Pages<WorkspaceKey>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct Pages<K> {
    entries: HashMap<Arc<K>, CachedPage>,
    bytes: usize,
    clock: u64,
    max_pages: usize,
    max_bytes: usize,
}

#[derive(Debug)]
struct CachedPage {
    page: Page,
    used: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    Html(String),
    Failed,
}

impl Page {
    fn size(&self) -> usize {
        match self {
            Page::Html(html) => html.len(),
            Page::Failed => 0,
        }
    }
}

impl<K: Hash + Eq> Pages<K> {
    fn new(max_pages: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            clock: 0,
            max_pages,
            max_bytes,
        }
    }

    fn get(&mut self, key: &K) -> Option<Page> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        entry.used = self.clock;
        Some(entry.page.clone())
    }

    fn insert(&mut self, key: Arc<K>, page: Page) {
        self.clock += 1;
        self.bytes += page.size();
        let entry = CachedPage {
            page,
            used: self.clock,
        };
        if let Some(previous) = self.entries.insert(Arc::clone(&key), entry) {
            self.bytes -= previous.page.size();
        }
        while self.entries.len() > self.max_pages ||
            (self.bytes > self.max_bytes && self.entries.len() > 1)
        {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(cached, _)| **cached != key)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(cached, _)| Arc::clone(cached))
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.bytes -= evicted.page.size();
            }
        }
    }
}

impl HelpCache {
    /// Look up `alias` in a workspace candidate. Continues when the candidate
    /// is stale or has no topic for `alias`. Otherwise this candidate answers.
    pub(crate) fn lookup_workspace(
        &self,
        db: &dyn Db,
        environment: Environment,
        candidate: &WorkspacePackage,
        alias: &str,
    ) -> ControlFlow<HelpLookup> {
        let Some(package) = candidate.live(db) else {
            log::trace!(
                "Skipping help candidate for '{alias}': workspace package '{name}' is no longer in the workspace",
                name = candidate.name
            );
            return ControlFlow::Continue(());
        };
        // Staging uses the name as a directory.
        if !is_valid_name(&candidate.name) {
            log::trace!(
                "Skipping help candidate for '{alias}': invalid package name {name:?}",
                name = candidate.name
            );
            return ControlFlow::Continue(());
        }
        let topic = match package.rd_topic(db, alias) {
            RdTopicLookup::Found(topic) => topic,
            RdTopicLookup::NotFound => return ControlFlow::Continue(()),
            RdTopicLookup::Unavailable => return ControlFlow::Break(HelpLookup::Unavailable),
        };
        let Some(library_paths) = library_paths(db, environment) else {
            return ControlFlow::Break(HelpLookup::NotReady);
        };
        let Some(inputs) = topic
            .path
            .as_path()
            .and_then(|path| candidate.inputs(db, package, path.as_std_path(), topic.bytes))
        else {
            return ControlFlow::Break(HelpLookup::Unavailable);
        };
        ControlFlow::Break(self.workspace_topic(db, environment, candidate, inputs, library_paths))
    }

    /// Key `inputs` and serve their cached page, or a job that stages them.
    fn workspace_topic(
        &self,
        db: &dyn Db,
        environment: Environment,
        candidate: &WorkspacePackage,
        inputs: WorkspaceInputs,
        library_paths: Vec<PathBuf>,
    ) -> HelpLookup {
        let Some(dependencies) = macro_dependencies(db, environment, &inputs.rd_macros) else {
            return HelpLookup::Unavailable;
        };
        let key = Arc::new(WorkspaceKey {
            package: candidate.clone(),
            description: digest(inputs.description.as_bytes()),
            topic: inputs.topic.key(),
            macros: inputs.macros.iter().map(StagedFile::key).collect(),
            dependencies,
            library_paths,
        });
        match self.workspace.get(&key) {
            Some(Page::Html(html)) => HelpLookup::Html(html),
            Some(Page::Failed) => HelpLookup::Failed,
            None => HelpLookup::Render(HelpJob::workspace(WorkspaceJob {
                key,
                inputs: Arc::new(inputs),
            })),
        }
    }

    /// Render a workspace job into the page cache. `Ok(true)` once a page or a
    /// render failure is cached under the job's key. `Ok(false)` when R can't
    /// use the job's library paths or an installed macro dependency no longer
    /// matches the key at publication. Timeouts, cancellations and errors that
    /// prevent R from reporting a result are returned as errors and cache
    /// nothing, as is a render with another R than the cache's workspace R.
    pub(crate) async fn render_workspace(
        self: &Arc<Self>,
        r: &Path,
        job: &WorkspaceJob,
        cancelled: impl Future<Output = ()>,
    ) -> anyhow::Result<bool> {
        let Some(workspace_r) = self.workspace_r.as_deref() else {
            return Err(anyhow!(
                "Can't render workspace help: the help cache has no workspace R"
            ));
        };
        if workspace_r != r {
            return Err(anyhow!(
                "Can't render workspace help with '{r}': the help cache renders it with '{workspace_r}'",
                r = r.display(),
                workspace_r = workspace_r.display()
            ));
        }
        if self.workspace.contains(&job.key) {
            return Ok(true);
        }

        let root = self.root.clone();
        let staged_job = job.clone();
        let mut staging = spawn_blocking(move || stage(&root, &staged_job)).await??;

        let args = render_args(job, staging.path())?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let options = RunOptions {
            working_dir: Some(&job.key.package.root),
            timeout: Some(self.timeout),
            args: &args,
            env: R_ENV,
            ..Default::default()
        };
        let output = run_in_staging(&mut staging, r, SCRIPT, &options, cancelled).await?;

        let name = job.key.package.name.clone();
        let key = Arc::clone(&job.key);
        let page = spawn_blocking(move || {
            let page = read_result(&staging, output, &name)?;
            if page.is_some() &&
                !key.dependencies
                    .iter()
                    .all(|dep| dep.matches_disk(&key.library_paths))
            {
                log::trace!(
                    "Discarding workspace help for '{name}': installed macro inputs changed"
                );
                return Ok::<_, anyhow::Error>(None);
            }
            Ok(page)
        })
        .await??;
        let Some(page) = page else {
            return Ok(false);
        };
        self.workspace.insert(Arc::clone(&job.key), page);
        Ok(true)
    }
}

impl MacroDependency {
    /// R reads installed macros from live libraries, so a package installed
    /// ahead of the keyed directory can also change what the render used.
    fn matches_disk(&self, libraries: &[PathBuf]) -> bool {
        let name = match self {
            Self::Installed { name, .. } | Self::Missing(name) => name,
        };
        if !is_valid_name(name) {
            return matches!(self, Self::Missing(_));
        }
        for library in libraries {
            let dir = library.join(name);
            let bytes = match std::fs::read(dir.join("DESCRIPTION")) {
                Ok(bytes) => bytes,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                },
                Err(_) => return false,
            };
            let Ok(fields) = Description::parse(&String::from_utf8_lossy(&bytes)) else {
                return false;
            };
            // A case-insensitive filesystem can open a different package here.
            if fields.name != *name {
                continue;
            }
            let Self::Installed {
                dir: expected,
                version,
                built,
                rd_macros,
                ..
            } = self
            else {
                return false;
            };
            return dir == *expected &&
                fields.version == *version &&
                fields.built == *built &&
                fields.rd_macros().unwrap_or_default() == *rd_macros;
        }
        matches!(self, Self::Missing(_))
    }
}

/// Walk the `RdMacros` dependencies named by the workspace `DESCRIPTION`
/// snapshot, `names`, as `tools::loadPkgRdMacros()` does: depth first in
/// listed order, resolving each name through `environment`'s library roots
/// only. R finds `RdMacros` packages with `system.file()`, which searches the
/// library paths, so a same-name workspace package doesn't count. Each name is
/// visited once, which also stops cycles.
///
/// `None` when an installed dependency's metadata is unavailable, because
/// the key can't then follow a reinstall of that dependency.
fn macro_dependencies(
    db: &dyn SourceDb,
    environment: Environment,
    names: &[String],
) -> Option<Vec<MacroDependency>> {
    let mut dependencies = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<String> = names.iter().rev().cloned().collect();

    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(installed) = installed_package(db, environment, &name) else {
            dependencies.push(MacroDependency::Missing(name));
            continue;
        };
        let Some(fields) = installed.macro_dependency_metadata(db).as_ref() else {
            log::trace!("Can't read the metadata of `RdMacros` package '{name}'");
            return None;
        };
        stack.extend(fields.rd_macros.iter().rev().cloned());
        let dir = installed
            .description_path(db)
            .as_path()
            .and_then(|path| path.parent())
            .map(|dir| dir.as_std_path().to_path_buf())
            .unwrap_or_default();
        dependencies.push(MacroDependency::Installed {
            dir,
            name,
            version: fields.version.clone(),
            built: fields.built.clone(),
            rd_macros: fields.rd_macros.clone(),
        });
    }

    Some(dependencies)
}

/// The first package named `name` in `environment`'s library roots.
fn installed_package(db: &dyn SourceDb, environment: Environment, name: &str) -> Option<Package> {
    // Environment lookup searches workspace roots first. When it returns a
    // library package, no workspace package shadows the name and the package
    // is the first in library order.
    match environment.package_by_name(db, name) {
        None => return None,
        Some(package) if package.is_installed(db) => return Some(package),
        Some(_) => {},
    }
    environment
        .status(db)
        .library_roots()
        .iter()
        .filter(|root| root.kind(db) == RootKind::Library)
        .find_map(|root| {
            root.packages(db)
                .iter()
                .copied()
                .find(|package| package.name(db) == name)
        })
}

/// Write the job's files into private staging under `root`, with the package
/// at `<staging>/input/<name>` in its package-relative layout, and create the
/// empty `<staging>/output` for R's result.
///
/// Staging lives beside installed-package entries, so the cache cleaner
/// reclaims it after a crash like any partial entry.
fn stage(root: &Path, job: &WorkspaceJob) -> anyhow::Result<TempDir> {
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(root)
        .map_err(|err| anyhow!("Can't create staging directory: {err}"))?;
    let package = staging.path().join(INPUT_DIR).join(&job.key.package.name);
    let output = staging.path().join(OUTPUT_DIR);
    std::fs::create_dir(&output)
        .map_err(|err| anyhow!("Can't create '{output}': {err}", output = output.display()))?;

    let description = StagedFile {
        relative: PathBuf::from("DESCRIPTION"),
        bytes: Arc::from(job.inputs.description.as_bytes()),
    };
    let files = std::iter::once(&description)
        .chain(std::iter::once(&job.inputs.topic))
        .chain(&job.inputs.macros);
    for file in files {
        if !file
            .relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(anyhow!(
                "Can't stage '{path}' outside the package",
                path = file.relative.display()
            ));
        }
        let path = package.join(&file.relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                anyhow!("Can't create '{parent}': {err}", parent = parent.display())
            })?;
        }
        std::fs::write(&path, &file.bytes)
            .map_err(|err| anyhow!("Can't stage '{path}': {err}", path = path.display()))?;
    }

    Ok(staging)
}

fn render_args(job: &WorkspaceJob, staging: &Path) -> anyhow::Result<Vec<String>> {
    let package = staging.join(INPUT_DIR).join(&job.key.package.name);
    let topic = package.join(&job.inputs.topic.relative);
    let mut args = vec![
        job.key.package.name.clone(),
        job.inputs.version.clone(),
        job.inputs
            .encoding
            .clone()
            .unwrap_or_else(|| String::from("unknown")),
        path_str(&package)?.to_string(),
        path_str(&topic)?.to_string(),
        path_str(&staging.join(OUTPUT_DIR))?.to_string(),
    ];
    for path in &job.key.library_paths {
        args.push(path_str(path)?.to_string());
    }
    Ok(args)
}

fn read_result(staging: &TempDir, output: Output, name: &str) -> anyhow::Result<Option<Page>> {
    if output.status.code() == Some(STATUS_UNAVAILABLE) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!("Can't render help for workspace package '{name}': {stderr}");
        return Ok(None);
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "Help render failed with {status} for workspace package '{name}': {stderr}",
            status = output.status
        ));
    }

    let output = staging.path().join(OUTPUT_DIR);
    let failure = output.join(FAILURE_FILENAME);
    if let Ok(message) = std::fs::read(&failure) {
        let message = String::from_utf8_lossy(&message);
        log::warn!("Can't render a help topic of workspace package '{name}': {message}");
        return Ok(Some(Page::Failed));
    }
    let path = output.join(HTML_FILENAME);
    let html = std::fs::read(&path).map_err(|err| {
        anyhow!("Help render for workspace package '{name}' wrote no page: {err}")
    })?;
    Ok(Some(Page::Html(
        String::from_utf8_lossy(&html).into_owned(),
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::workspace::Page;
    use crate::workspace::Pages;

    fn html(size: usize) -> Page {
        Page::Html("x".repeat(size))
    }

    #[test]
    fn test_pages_evict_least_recently_used_beyond_count() {
        let mut pages = Pages::new(2, 100);
        pages.insert(Arc::new(1), html(1));
        pages.insert(Arc::new(2), html(1));
        assert_eq!(pages.get(&1), Some(html(1)));
        pages.insert(Arc::new(3), Page::Failed);

        assert_eq!(pages.get(&1), Some(html(1)));
        assert_eq!(pages.get(&2), None);
        assert_eq!(pages.get(&3), Some(Page::Failed));
    }

    #[test]
    fn test_pages_evict_beyond_bytes_but_keep_new_page() {
        let mut pages = Pages::new(10, 10);
        pages.insert(Arc::new(1), html(4));
        pages.insert(Arc::new(2), html(4));
        pages.insert(Arc::new(3), html(4));
        assert_eq!(pages.get(&1), None);
        assert_eq!(pages.bytes, 8);

        pages.insert(Arc::new(4), html(20));
        assert_eq!(pages.entries.len(), 1);
        assert_eq!(pages.get(&4), Some(html(20)));
        assert_eq!(pages.bytes, 20);

        pages.insert(Arc::new(4), html(2));
        assert_eq!(pages.bytes, 2);
    }
}
