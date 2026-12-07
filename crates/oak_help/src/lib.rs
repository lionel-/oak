//! Help for installed R packages and workspace packages.
//!
//! [`AliasIndex`] maps help aliases to Rd topics without starting R.
//! [`HelpCache::lookup()`] searches a [`HelpTarget`] for an alias. The target
//! snapshots the installed build identities and workspace packages in an
//! [`oak_ide::DocumentationTarget`]. It returns cached HTML, a [`HelpJob`] when
//! rendering is needed, or [`HelpLookup::NotReady`] if rendering must wait for
//! the environment's library paths.
//! [`HelpCache`] renders topics to HTML in separate R processes. Installed
//! topics are stored in an [`oak_cache::Cache`] under `help/v2/` in the shared
//! cache directory and can be read without R. An installed render uses the R
//! build its [`HelpJob`] carries, the build of the package's library home
//! environment, or the workspace R below when that build is unknown. Workspace
//! topics are rendered one topic per render from their
//! saved Rd files by the R executable given to
//! [`HelpCache::with_workspace_r()`], and kept in a bounded, process-local
//! cache keyed by the saved inputs (see [`WorkspacePackage`]).
//!
//! One installed entry holds every topic of one package build, keyed by the build alone.
//! A render-stage `\Sexpr` runs R code during rendering and can load the
//! package's namespace, so each render uses the requesting environment's
//! library paths. Every environment reuses the first published entry.
//! Render-stage code can read the library paths directly, but in the installed
//! packages measured, its output in a fresh R process depends on them only
//! through whether the package's imports load and which versions load. If they
//! don't load in the render that publishes the entry, the topics that need them
//! stay [`Topic::Failed`] until the build changes or the entry is evicted.

mod alias_index;
mod entry;
mod lookup;
mod package;
mod render;
mod workspace;

use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use aether_r_process::CancelledError;
use anyhow::anyhow;
use oak_cache::Cache;
use oak_cache::cache_dir;
use oak_cache::short_hash;
use oak_db::RBuild;
use stdext::panic::spawn_blocking;
use tokio::time::sleep;

pub use crate::alias_index::AliasIndex;
use crate::entry::Entry;
pub use crate::entry::PackageHelp;
pub use crate::entry::Topic;
pub use crate::lookup::HelpAttempt;
pub use crate::lookup::HelpCandidate;
pub use crate::lookup::HelpJob;
pub use crate::lookup::HelpJobId;
pub use crate::lookup::HelpLookup;
pub use crate::lookup::HelpTarget;
use crate::lookup::Job;
pub use crate::package::InstalledPackage;
pub use crate::workspace::WorkspacePackage;
use crate::workspace::WorkspacePages;

/// Bump when the manifest format, the key format or the entry layout changes.
/// Changes to the render script's output need no bump: [`key()`] hashes the
/// script.
const CACHE_VERSION: &str = "v2";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const PUBLICATION_RETRY: Duration = Duration::from_millis(50);

/// Renders and caches help for installed and workspace packages.
///
/// Reading needs no R. [`HelpCache::insert()`] takes the R executable that
/// renders. [`HelpCache::render_async()`] renders an installed job with the R
/// build the job carries, or else with the cache's
/// [`HelpCache::with_workspace_r()`] executable. Workspace pages depend on the
/// R that renders them, so a cache renders and serves them only for its
/// workspace R.
#[derive(Debug)]
pub struct HelpCache {
    timeout: Duration,
    cache: Cache,
    root: PathBuf,
    workspace_r: Option<PathBuf>,
    workspace: WorkspacePages,
}

impl HelpCache {
    pub fn open() -> anyhow::Result<Self> {
        Self::open_in(cache_dir()?.join("help").join(CACHE_VERSION))
    }

    /// Open a [`HelpCache`] at an explicit directory instead of the shared cache.
    pub fn open_in(root: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            timeout: DEFAULT_TIMEOUT,
            cache: Cache::open_in(root.clone())?,
            root,
            workspace_r: None,
            workspace: WorkspacePages::default(),
        })
    }

    /// Render workspace topics with `r`, the only R executable this cache
    /// renders and serves workspace pages for. Installed jobs without an R
    /// build also render with `r`. Jobs given to [`Self::render_async()`]
    /// that need this R before it is set fail and cache nothing. Use another
    /// cache for another R. Clears any workspace pages already cached.
    pub fn with_workspace_r(mut self, r: PathBuf) -> Self {
        self.workspace_r = Some(r);
        self.workspace = WorkspacePages::default();
        self
    }

    /// Limit each render's R process to `timeout` instead of 60 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Read cached help for a package build, if its entry is complete.
    ///
    /// Never starts R or waits on a lock. Every environment reuses the entry,
    /// regardless of the library paths used to render it.
    pub fn get(&self, package: &InstalledPackage) -> Option<PackageHelp<'_>> {
        match self.read_cached(package) {
            Ok(help) => help,
            Err(err) => {
                log::error!("Can't read cached help: {err:?}");
                None
            },
        }
    }

    /// Check the cache's publication marker without reading the manifest.
    /// Use this only to skip speculative renders; demand must still validate
    /// the entry through [`Self::get()`].
    pub fn is_published(&self, package: &InstalledPackage) -> bool {
        self.cache.is_complete(&key(package))
    }

    fn read_cached(&self, package: &InstalledPackage) -> anyhow::Result<Option<PackageHelp<'_>>> {
        self.cache
            .get(&key(package))
            .map(|dir| Ok(PackageHelp::new(self, Entry::read(dir)?)))
            .transpose()
    }

    /// Render and cache a package build, unless its entry already exists.
    ///
    /// This blocks while one R process runs, limited by the timeout, and may
    /// wait for the entry lock at publication. Keep this work off
    /// request-handling threads. Concurrent callers can render the same build;
    /// each uses private staging and reuses the first entry published.
    ///
    /// `r` is the R executable used for rendering. `library_paths` are the
    /// environment's resolved library paths in search order, such as its
    /// `.libPaths()`. The process runs with `--vanilla` and searches the
    /// package's own library first, then `library_paths`, then the `.Library`
    /// of `r`. R appends `.Library` even when the paths end with a replacement,
    /// such as a sandbox created by renv. Returns `Ok(None)` when the script
    /// can't set R's library paths to this order.
    ///
    /// An existing entry is returned whatever `library_paths` it was rendered
    /// with, without reading the alias index, without starting R and without
    /// the identity and location checks below.
    ///
    /// Returns `Ok(None)` without starting R when the alias index is empty or
    /// missing. Before and after the R process, checks the installed name,
    /// version and `Built` against `package`, returning `Ok(None)` on a mismatch.
    ///
    /// Also returns `Ok(None)` when R would read the package from another
    /// directory than [`InstalledPackage::dir()`], as for a base package of
    /// another R installation, whose topics this R can't render.
    ///
    /// Individual topic failures are logged and cached as [`Topic::Failed`]
    /// without preventing other topics from being cached. An R run that doesn't
    /// account for every topic is an error and commits nothing.
    pub fn insert(
        &self,
        r: &Path,
        package: &InstalledPackage,
        library_paths: &[PathBuf],
    ) -> anyhow::Result<Option<PackageHelp<'_>>> {
        if let Some(help) = self.read_cached(package)? {
            return Ok(Some(help));
        }

        let Some(index) = read_index(package)? else {
            return Ok(None);
        };
        let Some(staging) = render::Staging::new(&self.root, package)? else {
            return Ok(None);
        };
        let output = staging.run(r, self.timeout, package, library_paths)?;
        let Some(staged) = staging.validate(output, package, &index)? else {
            return Ok(None);
        };

        Ok(self
            .publish(package, staged)?
            .map(|entry| PackageHelp::new(self, entry)))
    }

    /// Render a job and report whether the cache has a result for it. Call
    /// [`HelpCache::lookup()`] to read it.
    ///
    /// Requires a Tokio runtime with time enabled and, on Unix, I/O enabled.
    /// R runs in private staging without the entry lock.
    ///
    /// An installed job reports whether its build has an entry, as
    /// [`HelpCache::get()`] reads it. An existing entry returns `Ok(true)`
    /// without starting R. Otherwise the job renders with its
    /// [`HelpJob::r()`] build, or with the cache's [`Self::with_workspace_r()`]
    /// executable when it has none, and fails when neither exists. If another writer publishes first,
    /// this job keeps that entry and discards its own staging.
    ///
    /// A workspace job stages the job's own topic, `DESCRIPTION` and local
    /// macro bytes in their package-relative layout and renders the topic with
    /// the workspace package's directory as R's working directory. A render
    /// failure reported by R, such as an Rd error, is cached under the job's
    /// key and reported as `Ok(true)`. Timeouts, cancellations and R failures
    /// that leave no result are errors and cache nothing, so a later attempt
    /// can retry. It renders with the cache's [`Self::with_workspace_r()`]
    /// executable and fails when the cache has none.
    ///
    /// This can wait indefinitely for the entry lock. Use
    /// [`Self::render_async_until_cancelled()`] for jobs that must stop on shutdown.
    pub async fn render_async(self: &Arc<Self>, job: &HelpJob) -> anyhow::Result<bool> {
        self.render_async_until_cancelled(job, std::future::pending())
            .await
    }

    /// Like [`Self::render_async()`], but cancellation stops R or abandons a
    /// contested publication lock. Keep awaiting after cancellation so R is
    /// reaped before staging is removed. Publication already under the lock
    /// finishes normally.
    pub async fn render_async_until_cancelled(
        self: &Arc<Self>,
        job: &HelpJob,
        cancelled: impl Future<Output = ()>,
    ) -> anyhow::Result<bool> {
        let (package, library_paths, r) = match job.job() {
            Job::Installed {
                package,
                library_paths,
                r,
            } => (package.clone(), library_paths.clone(), r),
            Job::Workspace(job) => return self.render_workspace(job, cancelled).await,
        };
        let cache = Arc::clone(self);
        let prepared = spawn_blocking(move || {
            if cache.read_cached(&package)?.is_some() {
                return Ok(ControlFlow::Break(true));
            }
            let Some(index) = read_index(&package)? else {
                return Ok(ControlFlow::Break(false));
            };
            let Some(staging) = render::Staging::new(&cache.root, &package)? else {
                return Ok(ControlFlow::Break(false));
            };
            Ok::<_, anyhow::Error>(ControlFlow::Continue((cache, package, index, staging)))
        })
        .await??;
        let (cache, package, index, mut staging) = match prepared {
            ControlFlow::Continue(prepared) => prepared,
            ControlFlow::Break(available) => return Ok(available),
        };
        let Some(r) = r
            .as_ref()
            .map(RBuild::executable)
            .or(cache.workspace_r.as_deref())
        else {
            return Err(anyhow!(
                "Can't render help for '{name}': the job has no R build and the help cache has no workspace R",
                name = package.name()
            ));
        };

        let mut cancelled = pin!(cancelled);
        let output = staging
            .run_async(
                r,
                cache.timeout,
                &package,
                &library_paths,
                cancelled.as_mut(),
            )
            .await?;
        let validated = {
            let package = package.clone();
            spawn_blocking(move || staging.validate(output, &package, &index)).await??
        };
        let Some(staged) = validated else {
            return Ok(cache.read_cached(&package)?.is_some());
        };
        cache.publish_async(&package, staged, cancelled).await
    }

    async fn publish_async(
        self: &Arc<Self>,
        package: &InstalledPackage,
        mut staged: render::StagedHelp,
        cancelled: impl Future<Output = ()>,
    ) -> anyhow::Result<bool> {
        let mut cancelled = pin!(cancelled);
        let key = Arc::new(key(package));
        let mut retry = false;
        loop {
            tokio::select! {
                biased;
                _ = &mut cancelled => return Err(CancelledError.into()),
                _ = async { if retry { sleep(PUBLICATION_RETRY).await } } => {},
            }
            let cache = Arc::clone(self);
            let key = Arc::clone(&key);
            let attempt = spawn_blocking(move || {
                match cache.cache.try_insert(&key, |dir| staged.install(dir))? {
                    ControlFlow::Continue(dir) => {
                        let entry = dir.map(Entry::read).transpose()?;
                        Ok::<_, anyhow::Error>(ControlFlow::Continue(entry.is_some()))
                    },
                    ControlFlow::Break(()) => Ok(ControlFlow::Break(staged)),
                }
            })
            .await??;
            match attempt {
                ControlFlow::Continue(available) => return Ok(available),
                ControlFlow::Break(busy) => staged = busy,
            }
            retry = true;
        }
    }

    /// Install validated output or read the winner. The render and validation
    /// are already done, so the holder of the entry lock can finish without
    /// waiting for R or another blocking task.
    fn publish(
        &self,
        package: &InstalledPackage,
        staged: render::StagedHelp,
    ) -> anyhow::Result<Option<Entry>> {
        self.cache
            .insert(&key(package), |dir| staged.install(dir))?
            .map(Entry::read)
            .transpose()
    }
}

fn read_index(package: &InstalledPackage) -> anyhow::Result<Option<AliasIndex>> {
    let dir = package.dir();
    let index = AliasIndex::read(&dir)?;
    if index.is_empty() {
        log::trace!("No help topics in '{dir}'", dir = dir.display());
        return Ok(None);
    }
    Ok(Some(index))
}

/// `{name}_{version}_{hash}`, with a hash of the render script, the exact name
/// and `Built`.
///
/// `Built` gives a rebuild with a different build timestamp a new key even when
/// the name and version are unchanged. The name is hashed too because on a
/// case-insensitive file system `oakfixture` and `Oakfixture` would otherwise
/// share an entry directory, and a cache hit skips the identity check. The
/// script's hash gives every build a new entry when the script changes, so
/// entries rendered by an older script are never read and age out through
/// [`Cache`]'s eviction in the same root. [`InstalledPackage`] validates the name
/// and version, so the key is a single path component. Neither the script hash
/// nor a valid name contains a newline, so joining with one keeps different
/// triples apart.
fn key(package: &InstalledPackage) -> String {
    let hash = short_hash(&format!(
        "{script}\n{name}\n{built}",
        script = short_hash(render::SCRIPT),
        name = package.name(),
        built = package.built()
    ));
    format!(
        "{name}_{version}_{hash}",
        name = package.name(),
        version = package.version()
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tempfile::TempDir;

    use crate::HelpCache;
    use crate::HelpJob;
    use crate::InstalledPackage;
    use crate::entry::MANIFEST_FILENAME;
    use crate::key;

    fn package(built: &str) -> InstalledPackage {
        named("generics", built)
    }

    /// An absolute path on every platform, unlike `/lib` on Windows
    fn lib() -> PathBuf {
        std::env::temp_dir().join("lib")
    }

    fn named(name: &str, built: &str) -> InstalledPackage {
        InstalledPackage::new(
            lib(),
            String::from(name),
            String::from("0.1.4"),
            String::from(built),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_render_reports_malformed_cached_manifest_before_starting_r() {
        let root = TempDir::new().unwrap();
        let package = InstalledPackage::new(
            root.path().join("library"),
            String::from("fixture"),
            String::from("1.0.0"),
            String::from("dummy"),
        )
        .unwrap();
        let help = package.dir().join("help");
        std::fs::create_dir_all(&help).unwrap();
        std::fs::write(help.join("AnIndex"), "plain\tplain\n").unwrap();
        let cache = Arc::new(HelpCache::open_in(root.path().join("cache")).unwrap());
        cache
            .cache
            .insert(&key(&package), |dir| {
                std::fs::write(dir.join(MANIFEST_FILENAME), "malformed")?;
                Ok(true)
            })
            .unwrap();

        let r = root.path().join("no-r");
        let err = cache.insert(&r, &package, &[]).unwrap_err();
        assert!(cache.is_published(&package));
        assert!(cache.get(&package).is_none());
        assert_eq!(
            err.to_string(),
            "Malformed help manifest line: \"malformed\""
        );
        let job = HelpJob::new(package, Vec::new(), None);
        let err = cache.render_async(&job).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Malformed help manifest line: \"malformed\""
        );
    }

    #[test]
    fn test_key_differs_for_names_differing_only_by_case() {
        let lower = key(&named("oakfixture", "dummy"));
        let upper = key(&named("Oakfixture", "dummy"));
        assert_ne!(lower.to_lowercase(), upper.to_lowercase());
    }

    #[test]
    fn test_key_changes_with_built() {
        assert_eq!(key(&package("dummy")), key(&package("dummy")));
        assert_ne!(key(&package("dummy")), key(&package("dummy2")));
    }
}
