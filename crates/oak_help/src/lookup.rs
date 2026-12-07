use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use oak_db::Db;
use oak_db::Environment;
use oak_db::Package;
use oak_db::RBuild;
use oak_db::RootKind;
use oak_ide::DocumentationTarget;
use oak_ide::DocumentingPackage;
use oak_ide::environment_library_paths;

use crate::AliasIndex;
use crate::HelpCache;
use crate::InstalledPackage;
use crate::PackageHelp;
use crate::Topic;
use crate::key;
use crate::workspace::WorkspaceJob;
use crate::workspace::WorkspaceKey;
use crate::workspace::WorkspacePackage;

/// What [`HelpCache::lookup()`] finds for an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpLookup {
    /// The topic's rendered HTML, read from the cache.
    Html(String),

    /// The cache has a render failure for the topic.
    ///
    /// For an installed build, rendering failed or the installed alias index
    /// now names a stem absent from the entry. Rendering the same build
    /// returns the existing entry, so lookup keeps returning `Failed` until the
    /// build changes or the entry is evicted.
    ///
    /// For a workspace topic, rendering these inputs failed. A change to any
    /// input gives a new key and a new render.
    Failed,

    /// No candidate has a topic for the alias: no installed build still
    /// installed as the snapshotted build has it in its index, and no
    /// workspace package still in the workspace has it in its saved Rd files.
    NotDocumented,

    /// The first candidate with a topic for the alias has no cached result.
    /// Run the job, then call [`HelpCache::lookup()`] again.
    Render(HelpJob),

    /// The first candidate with a topic for the alias has no cached result,
    /// and the target's environment is unresolved. Retry
    /// [`HelpCache::lookup()`] with the same target once its library paths
    /// resolve.
    ///
    /// For an installed build, rendering without dependency paths can cache
    /// topic failures for all environments until the build changes or the
    /// entry is evicted. A workspace topic's key includes the library paths,
    /// so even its cached pages wait for resolution.
    NotReady,

    /// A workspace topic matches, but an input to its render is unavailable.
    /// Stop the candidate search so the host can return static help until the
    /// indexed inputs are usable.
    ///
    /// The selected Rd file is checked first, even while the environment is
    /// unresolved: it is unavailable when it can't be read or no longer has
    /// its indexed bytes, as after a save or deletion without a processed
    /// watcher update. The other inputs are checked only once the library
    /// paths resolve, so [`HelpLookup::NotReady`] comes first for them. They
    /// are unavailable when the package's `DESCRIPTION` can't be read, a
    /// local macro file is unavailable like the Rd file, the topic or a macro
    /// file lies outside the package directory, or an installed `RdMacros`
    /// dependency's metadata can't be read.
    Unavailable,
}

/// Documentation candidates with identities captured by
/// [`HelpTarget::snapshot()`].
///
/// A [`DocumentationTarget`] holds live [`oak_db::Package`] handles that read
/// the current `DESCRIPTION`. Snapshotting when a completion item is produced
/// keeps later cache lookups keyed by that build, even after an in-place
/// upgrade. [`HelpCache::lookup()`] skips a candidate whose installed build no
/// longer matches, and [`HelpCache::insert()`] checks the identity before and
/// after rendering. A workspace candidate is skipped when its package is no
/// longer in a live workspace root with the same name and directory.
///
/// The snapshot keeps the originating [`Environment`], not its paths, and each
/// installed package's handle, not its R build, so [`HelpCache::lookup()`] can
/// use paths and builds resolved after the snapshot was taken.
/// Retrying lookup needs no new name resolution and uses the same build
/// identities even if the environment's paths change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpTarget {
    candidates: Vec<HelpCandidate>,
    environment: Environment,
}

/// A documentation candidate, searched in [`HelpTarget::candidates()`] order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HelpCandidate {
    /// An installed build, documented by its installed help. `handle` is the
    /// live package the build was captured from. Renders read its
    /// [`Package::r_build()`] when they are requested, so a change of the
    /// library home environment's build reaches the job without a new
    /// snapshot.
    Installed {
        package: InstalledPackage,
        handle: Package,
    },
    /// A workspace package, documented by its saved `man/*.Rd` files.
    Workspace(WorkspacePackage),
}

/// A render of one installed package build or one workspace topic.
///
/// Workspace jobs own the bytes R renders. Use [`Self::id()`] or
/// [`Self::attempt()`] for bookkeeping that outlives the job, so those bytes
/// aren't retained.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpJob(Job);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Job {
    /// Renders every topic of the build, with the library paths of the
    /// environment that asked for it, by `r` or else the cache's workspace R.
    Installed {
        package: InstalledPackage,
        library_paths: Vec<PathBuf>,
        r: Option<RBuild>,
    },
    Workspace(WorkspaceJob),
}

/// The cache key of a [`HelpJob`], so a scheduler can deduplicate jobs.
///
/// Installed jobs for the same build share an ID regardless of installation
/// directory, render library paths or R build. The key includes the package's
/// name, version and `Built` field, and the render script. A workspace job's ID
/// covers all its inputs, including the library paths, but holds no file
/// contents.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpJobId(JobId);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum JobId {
    Installed(String),
    Workspace(Arc<WorkspaceKey>),
}

/// What distinguishes attempts at a [`HelpJob`] for retry bookkeeping: the
/// installed build with its location, render library paths and R build, or a
/// workspace job's ID. Holds no file contents. Including the R build means
/// one R's failures don't consume another's retry budget, as when a library's
/// home environment changes builds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpAttempt(Attempt);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Attempt {
    Installed(InstalledPackage, Vec<PathBuf>, Option<RBuild>),
    Workspace(Arc<WorkspaceKey>),
}

impl HelpCache {
    /// Search `target`'s packages for `alias` in priority order, without starting R.
    ///
    /// The first candidate with a topic for `alias` answers. For a re-export,
    /// [`DocumentationTarget::packages()`] lists the defining package first.
    /// Its page takes precedence over the re-exporting package's `reexports`
    /// page, which has no usage or arguments.
    ///
    /// An installed build is skipped when its index is empty, missing,
    /// unreadable or lacks `alias`, or when its installed `DESCRIPTION` no
    /// longer matches the snapshot's build, so a stale target answers
    /// [`HelpLookup::NotDocumented`] rather than another build's page.
    ///
    /// A workspace package is skipped when it's no longer in a live workspace
    /// root or none of its saved topics has `alias`, either as a literal alias
    /// or as the file name `<alias>.Rd`. It never falls back to a same-name
    /// installed copy that the target doesn't list. A matching topic answers
    /// [`HelpLookup::Unavailable`] under the conditions listed there.
    ///
    /// Cached installed topics are served even while `target`'s environment is
    /// unresolved. Workspace topics and renders wait for resolution with
    /// [`HelpLookup::NotReady`], except that an unavailable workspace Rd file
    /// answers [`HelpLookup::Unavailable`] first. Render jobs use the
    /// environment's current library paths from `db`, and an installed job
    /// uses its package's current [`Package::r_build()`]. An installed
    /// candidate whose library left the live roots is skipped instead of
    /// rendered, though its cached topics are still served.
    ///
    /// Reads each visited installed build's `DESCRIPTION` and `help/AnIndex`
    /// on every call. Workspace topics are read through `db`, which reads
    /// saved files from disk the first time and after a watcher update.
    /// Returns an error if reading cached installed HTML fails.
    pub fn lookup(
        &self,
        db: &dyn Db,
        target: &HelpTarget,
        alias: &str,
    ) -> anyhow::Result<HelpLookup> {
        for candidate in &target.candidates {
            let (package, handle) = match candidate {
                HelpCandidate::Installed { package, handle } => (package, *handle),
                HelpCandidate::Workspace(package) => {
                    match self.lookup_workspace(db, target.environment, package, alias) {
                        ControlFlow::Continue(()) => continue,
                        ControlFlow::Break(lookup) => return Ok(lookup),
                    }
                },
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
                // Checked after resolution: an unresolved environment's
                // libraries leave the roots until it resolves again, and the
                // handle returns with them.
                if !in_live_library(db, handle) {
                    log::trace!("Skipping help candidate for '{alias}': its library is gone");
                    continue;
                }
                let r = handle.r_build(db).cloned();
                let job = HelpJob::new(package.clone(), library_paths, r);
                return Ok(HelpLookup::Render(job));
            };

            return cached_topic(&help, package, stem);
        }

        Ok(HelpLookup::NotDocumented)
    }

    /// Whether the cache has a result for `job`: a complete installed entry
    /// for its build, or a page or render failure for its workspace key.
    /// Never starts R or waits on a lock held during rendering.
    pub fn is_cached(&self, job: &HelpJob) -> bool {
        match &job.0 {
            Job::Installed { package, .. } => self.get(package).is_some(),
            Job::Workspace(job) => self.workspace.contains(job.key()),
        }
    }
}

/// Whether a live library root still holds `handle`. A handle whose library
/// left the roots falls back to the default environment in
/// [`Package::environment()`], so its [`Package::r_build()`] would name an
/// unrelated R.
fn in_live_library(db: &dyn Db, handle: Package) -> bool {
    db.root_by_package(handle)
        .is_some_and(|root| root.kind(db) == RootKind::Library)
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
    /// Capture `target`'s current installed build identities, workspace
    /// package directories and environment, preserving candidate order.
    /// Omit installed packages that [`InstalledPackage::from_package()`] rejects,
    /// such as those without `Built`, because they cannot identify a cache
    /// entry, and workspace packages without a local `DESCRIPTION` path.
    pub fn snapshot(db: &dyn Db, target: &DocumentationTarget) -> Self {
        let candidates = target
            .packages()
            .iter()
            .filter_map(|documenting| match *documenting {
                DocumentingPackage::Installed(package) => {
                    match HelpCandidate::installed(db, package) {
                        Ok(candidate) => Some(candidate),
                        Err(err) => {
                            log::trace!("Can't identify a build for help: {err:?}");
                            None
                        },
                    }
                },
                DocumentingPackage::Workspace(package) => {
                    WorkspacePackage::from_package(db, package).map(HelpCandidate::Workspace)
                },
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
        library_paths(db, self.environment)
    }
}

pub(crate) fn library_paths(db: &dyn Db, environment: Environment) -> Option<Vec<PathBuf>> {
    let paths = environment_library_paths(db, environment)?;
    Some(
        paths
            .into_iter()
            .map(|path| path.into_std_path_buf())
            .collect(),
    )
}

impl HelpCandidate {
    /// The candidate `environment` currently selects for the package `name`:
    /// a workspace package, or an installed build that
    /// [`InstalledPackage::from_package()`] accepts. Holds no file contents,
    /// so hosts can keep it to check later that a selection is unchanged.
    pub fn selected(db: &dyn Db, environment: Environment, name: &str) -> Option<Self> {
        let package = environment.package_by_name(db, name)?;
        if package.is_installed(db) {
            Self::installed(db, package).ok()
        } else {
            WorkspacePackage::from_package(db, package).map(Self::Workspace)
        }
    }

    /// The candidate a render of `job` serves: the workspace package it
    /// renders while that package is live, or the installed build
    /// [`Self::selected()`] gives for its package name. Holds no file
    /// contents, so hosts can keep it to check later that a queued job's
    /// selection is unchanged.
    pub fn for_job(db: &dyn Db, environment: Environment, job: &HelpJob) -> Option<Self> {
        match &job.0 {
            Job::Installed { package, .. } => Self::selected(db, environment, package.name()),
            Job::Workspace(job) => {
                let package = job.package();
                package.live(db)?;
                Some(Self::Workspace(package.clone()))
            },
        }
    }

    /// An installed candidate for `package`. Fails when
    /// [`InstalledPackage::from_package()`] rejects the package.
    fn installed(db: &dyn Db, package: Package) -> anyhow::Result<Self> {
        Ok(Self::Installed {
            package: InstalledPackage::from_package(db, package)?,
            handle: package,
        })
    }

    /// The R build that renders this candidate now: the live
    /// [`Package::r_build()`] of an installed candidate's package. `None` for
    /// a workspace candidate, which renders with the cache's workspace R, and
    /// for an installed package whose build is unknown or whose library left
    /// the live roots.
    pub fn r_build(&self, db: &dyn Db) -> Option<RBuild> {
        match self {
            Self::Installed { handle, .. } if in_live_library(db, *handle) => {
                handle.r_build(db).cloned()
            },
            Self::Installed { .. } | Self::Workspace(_) => None,
        }
    }

    /// Whether `environment` can still use this candidate: it still selects
    /// this installed build for the name, or
    /// this workspace package is still live with the same name and directory. A workspace candidate is never
    /// looked up by name again, because documentation resolution can select
    /// a workspace package that another live checkout shadows by name.
    pub fn is_current(&self, db: &dyn Db, environment: Environment) -> bool {
        match self {
            Self::Installed { .. } => {
                Self::selected(db, environment, self.name()).as_ref() == Some(self)
            },
            Self::Workspace(package) => package.live(db).is_some(),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Installed { package, .. } => package.name(),
            Self::Workspace(package) => package.name(),
        }
    }
}

impl HelpJob {
    /// A render of an installed build. `library_paths` are the environment's
    /// resolved library paths in search order, as [`HelpCache::insert()`]
    /// takes them. `r` is the R build that renders it, normally
    /// [`oak_db::Package::r_build()`]. With `None`, the cache's
    /// [`HelpCache::with_workspace_r()`] executable renders it.
    pub fn new(package: InstalledPackage, library_paths: Vec<PathBuf>, r: Option<RBuild>) -> Self {
        Self(Job::Installed {
            package,
            library_paths,
            r,
        })
    }

    pub(crate) fn workspace(job: WorkspaceJob) -> Self {
        Self(Job::Workspace(job))
    }

    pub(crate) fn job(&self) -> &Job {
        &self.0
    }

    /// The installed build this job renders, or `None` for a workspace topic.
    pub fn installed(&self) -> Option<&InstalledPackage> {
        match &self.0 {
            Job::Installed { package, .. } => Some(package),
            Job::Workspace(_) => None,
        }
    }

    /// The name of the package whose help this job renders.
    pub fn package_name(&self) -> &str {
        match &self.0 {
            Job::Installed { package, .. } => package.name(),
            Job::Workspace(job) => job.package().name(),
        }
    }

    /// The R build this job carries: an installed job's build, if known.
    /// Workspace jobs return `None` and render with the cache's workspace R.
    pub fn r(&self) -> Option<&RBuild> {
        match &self.0 {
            Job::Installed { r, .. } => r.as_ref(),
            Job::Workspace(_) => None,
        }
    }

    /// The environment's library paths the render uses, in search order.
    pub fn library_paths(&self) -> &[PathBuf] {
        match &self.0 {
            Job::Installed { library_paths, .. } => library_paths,
            Job::Workspace(job) => job.library_paths(),
        }
    }

    pub fn id(&self) -> HelpJobId {
        match &self.0 {
            Job::Installed { package, .. } => HelpJobId(JobId::Installed(key(package))),
            Job::Workspace(job) => HelpJobId(JobId::Workspace(Arc::clone(job.key()))),
        }
    }

    pub fn attempt(&self) -> HelpAttempt {
        match &self.0 {
            Job::Installed {
                package,
                library_paths,
                r,
            } => HelpAttempt(Attempt::Installed(
                package.clone(),
                library_paths.clone(),
                r.clone(),
            )),
            Job::Workspace(job) => HelpAttempt(Attempt::Workspace(Arc::clone(job.key()))),
        }
    }
}
