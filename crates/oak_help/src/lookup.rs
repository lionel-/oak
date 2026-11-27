use std::path::Path;
use std::path::PathBuf;

use oak_db::Db;
use oak_db::Environment;
use oak_ide::DocumentationTarget;
use oak_ide::DocumentingPackage;
use oak_ide::environment_library_paths;

use crate::AliasIndex;
use crate::HelpCache;
use crate::InstalledPackage;
use crate::PackageHelp;
use crate::Topic;
use crate::key;

/// What [`HelpCache::lookup()`] finds for an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpLookup {
    /// The topic's rendered HTML, read from the cache.
    Html(String),

    /// The cached entry has no rendered HTML for the topic. Rendering failed,
    /// or the installed alias index now names a stem absent from the entry.
    /// Rendering the same build returns the existing entry, so lookup keeps
    /// returning `Failed` until the build changes or the entry is evicted.
    Failed,

    /// No candidate still installed as the snapshotted build has the alias in
    /// its index.
    NotDocumented,

    /// The first installed build whose index contains the alias has no cached
    /// entry. Run the job, then call [`HelpCache::lookup()`] again.
    Render(HelpJob),

    /// The first installed build whose index contains the alias has no cached
    /// entry, and the target's environment is unresolved. Retry
    /// [`HelpCache::lookup()`] with the same target once its library paths resolve.
    /// Rendering without dependency paths can cache topic failures for all
    /// environments until the build changes or the entry is evicted.
    NotReady,

    /// A workspace package is the next documentation candidate. Lookup stops
    /// because this cache does not read its `man/*.Rd` files.
    Workspace,
}

/// Documentation candidates with installed build identities captured by
/// [`HelpTarget::snapshot()`].
///
/// A [`DocumentationTarget`] holds live [`oak_db::Package`] handles that read
/// the current `DESCRIPTION`. Snapshotting when a completion item is produced
/// keeps later cache lookups keyed by that build, even after an in-place
/// upgrade. [`HelpCache::lookup()`] skips a candidate whose installed build no
/// longer matches, and [`HelpCache::insert()`] checks the identity before and
/// after rendering.
///
/// The snapshot keeps the originating [`Environment`], not its paths, so
/// [`HelpCache::lookup()`] can use paths resolved after the snapshot was taken.
/// Retrying lookup needs no new name resolution and uses the same build
/// identities even if the environment's paths change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpTarget {
    candidates: Vec<HelpCandidate>,
    environment: Environment,
}

/// A documentation candidate, searched in [`HelpTarget::candidates()`] order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpCandidate {
    /// An installed build, documented by its installed help.
    Installed(InstalledPackage),
    /// A workspace package, documented by its `man/*.Rd` files.
    Workspace,
}

/// A render of one installed package build, with the library paths of the
/// environment that asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpJob {
    package: InstalledPackage,
    library_paths: Vec<PathBuf>,
}

/// The cache-entry key of a [`HelpJob`]. Jobs for the same build share an ID
/// regardless of installation directory or render library paths, so a scheduler
/// can deduplicate them. The key includes the package's name, version and
/// `Built` field, and the render script.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpJobId(String);

impl HelpCache {
    /// Search `target`'s packages for `alias` in priority order, without starting R.
    ///
    /// The first installed build whose alias index contains `alias` wins.
    /// For a re-export, [`DocumentationTarget::packages()`] lists the defining
    /// package first. Its page takes precedence over the re-exporting package's
    /// `reexports` page, which has no usage or arguments. Later candidates are
    /// searched only when an earlier build's index is empty, missing,
    /// unreadable or lacks `alias`, or when its installed `DESCRIPTION` no
    /// longer matches the snapshot's build, so a stale target answers
    /// [`HelpLookup::NotDocumented`] rather than another build's page.
    ///
    /// A workspace candidate stops the search with [`HelpLookup::Workspace`].
    /// This cache cannot check its `man/*.Rd` files, so falling back to an
    /// installed package could skip a page provided by the workspace package.
    ///
    /// Cached topics are served even while `target`'s environment is unresolved.
    /// When a matching alias needs a render, an unresolved environment returns
    /// [`HelpLookup::NotReady`]. Otherwise, the job uses the environment's current
    /// library paths from `db`.
    ///
    /// Reads each visited build's `DESCRIPTION` and `help/AnIndex` on every
    /// call. Returns an error if reading cached HTML fails.
    pub fn lookup(
        &self,
        db: &dyn Db,
        target: &HelpTarget,
        alias: &str,
    ) -> anyhow::Result<HelpLookup> {
        for candidate in &target.candidates {
            let package = match candidate {
                HelpCandidate::Installed(package) => package,
                HelpCandidate::Workspace => return Ok(HelpLookup::Workspace),
            };

            if !matches_build(package, alias) {
                continue;
            }

            let index = match AliasIndex::read(&package.dir()) {
                Ok(index) => index,
                Err(err) => {
                    log::warn!("Skipping help candidate for '{alias}': {err:?}");
                    continue;
                },
            };
            let Some(stem) = index.stem(alias) else {
                continue;
            };
            // An upgrade can replace the index after the first identity
            // check. The new index could name a different cached topic.
            if !matches_build(package, alias) {
                continue;
            }

            let Some(help) = self.read_cached(package)? else {
                let Some(library_paths) = target.library_paths(db) else {
                    return Ok(HelpLookup::NotReady);
                };
                let job = HelpJob::new(package.clone(), library_paths);
                return Ok(HelpLookup::Render(job));
            };

            return cached_topic(&help, package, stem);
        }

        Ok(HelpLookup::NotDocumented)
    }

    /// Run `job` with [`HelpCache::insert()`]. This can wait for R or the
    /// publication lock, so keep it off request-handling threads.
    pub fn render(&self, r: &Path, job: &HelpJob) -> anyhow::Result<Option<PackageHelp<'_>>> {
        self.insert(r, &job.package, &job.library_paths)
    }
}

fn matches_build(package: &InstalledPackage, alias: &str) -> bool {
    match package.installed_mismatch() {
        Ok(None) => true,
        Ok(Some(mismatch)) => {
            log::trace!("Skipping help candidate for '{alias}': {mismatch}");
            false
        },
        Err(err) => {
            log::trace!("Skipping help candidate for '{alias}': {err:?}");
            false
        },
    }
}

/// A complete entry records every stem in the alias index used for rendering.
/// If the index at the installed path later names a missing stem,
/// [`HelpCache::insert()`] still reuses the entry for the snapshotted build.
/// Return [`HelpLookup::Failed`] rather than request a render that cannot
/// recover the topic.
fn cached_topic(
    help: &PackageHelp<'_>,
    package: &InstalledPackage,
    stem: &str,
) -> anyhow::Result<HelpLookup> {
    match help.topic(stem)? {
        Topic::Html(html) => Ok(HelpLookup::Html(html)),
        Topic::Failed => Ok(HelpLookup::Failed),
        Topic::Unknown => {
            log::warn!(
                "Cached help for '{name}' {version} has no topic '{stem}'",
                name = package.name(),
                version = package.version()
            );
            Ok(HelpLookup::Failed)
        },
    }
}

impl HelpTarget {
    /// Capture `target`'s current installed build identities and
    /// environment, preserving candidate order and workspace candidates.
    /// Omit installed packages that [`InstalledPackage::from_package()`] rejects,
    /// such as those without `Built`, because they cannot identify a cache entry.
    pub fn snapshot(db: &dyn Db, target: &DocumentationTarget) -> Self {
        let candidates = target
            .packages()
            .iter()
            .filter_map(|documenting| match *documenting {
                DocumentingPackage::Installed(package) => {
                    match InstalledPackage::from_package(db, package) {
                        Ok(package) => Some(HelpCandidate::Installed(package)),
                        Err(err) => {
                            log::trace!("Can't identify a build for help: {err:?}");
                            None
                        },
                    }
                },
                DocumentingPackage::Workspace(_) => Some(HelpCandidate::Workspace),
            })
            .collect();

        Self {
            candidates,
            environment: target.environment(),
        }
    }

    pub fn environment(&self) -> Environment {
        self.environment
    }

    pub fn candidates(&self) -> &[HelpCandidate] {
        &self.candidates
    }

    /// The captured environment's current library paths from `db`, in
    /// `.libPaths()` order, for rendering. Like
    /// [`DocumentationTarget::library_paths()`], returns `None` while the
    /// environment is unresolved, distinct from a resolved environment with no
    /// library paths.
    pub fn library_paths(&self, db: &dyn Db) -> Option<Vec<PathBuf>> {
        let paths = environment_library_paths(db, self.environment)?;
        Some(
            paths
                .into_iter()
                .map(|path| path.into_std_path_buf())
                .collect(),
        )
    }
}

impl HelpJob {
    /// `library_paths` are the environment's resolved library paths in search
    /// order, as [`HelpCache::insert()`] takes them.
    pub fn new(package: InstalledPackage, library_paths: Vec<PathBuf>) -> Self {
        Self {
            package,
            library_paths,
        }
    }

    pub fn package(&self) -> &InstalledPackage {
        &self.package
    }

    pub fn library_paths(&self) -> &[PathBuf] {
        &self.library_paths
    }

    pub fn id(&self) -> HelpJobId {
        HelpJobId(key(&self.package))
    }
}
