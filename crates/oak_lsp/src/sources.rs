use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use oak_db::Db;
use oak_db::DbInputs;
use oak_db::FileRevision;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::Priority;
use oak_db::RBuild;
use oak_scan::DbScan;
use oak_source::SourceCache;
use oak_srcref::SrcrefCache;
use salsa::plumbing::Revision;
use stdext::env_flag;
use stdext::is_ci;
use stdext::result::ResultExt;
use tokio::sync::watch;

use crate::analysis::evaluate_fetch_demand;
use crate::analysis::AnalysisPool;
use crate::config::OakConfig;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_ENV_VAR;
use crate::install_cache::install_dir;
use crate::install_cache::InstallCache;
use crate::io_pool::IoPool;
use crate::main_loop::CoreEvent;
use crate::main_loop::CoreSender;
use crate::state::WorldState;

/// Handle source requests to provide R source files for an installed package
///
/// Implemented as a trait so we can have a production level [OakSourceHandler]
/// and a test level `TestSourceHandler`.
pub trait SourceHandler: Send + Sync {
    fn handle(&self, request: &SourceRequest) -> SourceResponse;
}

/// The production [`SourceHandler`]
///
/// Recovers a package's R sources in the following order:
/// - Base packages come from a downloaded base R source archive.
/// - CRAN packages come from:
///   - A local `srcref`, if available
///   - A downloaded CRAN package tarball
///
/// New `srcref` recoveries run the request's R build
/// ([`SourceRequest::build()`]). Without a build, cached sources and archive
/// downloads remain available, but no R process runs.
///
/// Return paths in the package's [`InstallCache`] entry so two installs
/// of the same version can ingest the same sources without sharing paths.
pub(crate) struct OakSourceHandler {
    srcref: SrcrefCache,
    source: SourceCache,
    installs: InstallCache,
}

impl OakSourceHandler {
    /// Build the handler, opening every cache against the shared on disk cache
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            srcref: SrcrefCache::open()?,
            source: SourceCache::open()?,
            installs: InstallCache::open()?,
        })
    }

    /// Build the handler with every cache rooted under `root`, so tests don't touch the
    /// real on disk cache
    #[cfg(test)]
    pub(crate) fn new_in(root: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            srcref: SrcrefCache::open_in(root.join("srcref"))?,
            source: SourceCache::open_in(root.join("source"))?,
            installs: InstallCache::open_in(root.join("install"))?,
        })
    }

    /// Find or populate shared sources before assigning them per-install paths.
    fn shared_sources(&self, request: &SourceRequest) -> SourceResponse {
        let name = request.name();
        let version = request.version();

        // Base packages are served from a downloaded base R source archive, keyed by R
        // version
        if matches!(request.priority(), Some(Priority::Base)) {
            if let Some(root) = self.source.get_r(version) {
                return SourceResponse::cached(r_dir_for_base(&root, name));
            }
            if let Some(root) = self.source.insert_r(version) {
                return SourceResponse::fetched(r_dir_for_base(&root, name));
            }
            return SourceResponse::Failure;
        }

        // Try to "get" from all sources before doing an expensive "insert"
        if let Some(dir) = self.srcref.get(name, version, request.built()) {
            return SourceResponse::cached(dir);
        }
        if let Some(root) = self.source.get_cran(name, version) {
            return SourceResponse::cached(r_dir_for_cran(&root));
        }

        // Prefer `srcref` to CRAN download since it doesn't require internet and would
        // be an exact match to the installed package
        if let Some(build) = request.build() {
            if let Some(dir) = self.srcref.insert(
                build.executable(),
                name,
                version,
                request.built(),
                request.library_path(),
            ) {
                return SourceResponse::fetched(dir);
            }
        }
        if let Some(root) = self.source.insert_cran(name, version) {
            return SourceResponse::fetched(r_dir_for_cran(&root));
        }

        SourceResponse::Failure
    }
}

impl SourceHandler for OakSourceHandler {
    fn handle(&self, request: &SourceRequest) -> SourceResponse {
        let SourceResponse::Success { directory, origin } = self.shared_sources(request) else {
            return SourceResponse::Failure;
        };

        match self.installs.entry(request.install_dir(), &directory) {
            Some(directory) => SourceResponse::Success { directory, origin },
            None => SourceResponse::Failure,
        }
    }
}

/// Whether source fetching is disabled due to to CI env.
pub(crate) fn source_fetching_disabled_by_ci() -> bool {
    is_ci() && !env_flag(OAK_SOURCE_FETCHING_ENABLED_ENV_VAR)
}

/// Find `R/` from a CRAN package tarball
fn r_dir_for_cran(root: &Path) -> PathBuf {
    root.join("R")
}

/// Find `R/` from a base package tree, laid out as `{name}/R`
fn r_dir_for_base(root: &Path, name: &str) -> PathBuf {
    root.join(name).join("R")
}

#[derive(Debug, Clone)]
pub struct SourceRequest {
    name: String,
    version: String,
    built: String,
    priority: Option<Priority>,
    library_path: PathBuf,
    install_dir: PathBuf,
    /// The home build ([`Package::r_build()`]) at dispatch, used for `srcref`
    /// recovery. [`SourceScheduler::finish()`] rejects the result if the home
    /// build changes, even when the sources came from a cache or archive.
    build: Option<RBuild>,
}

#[derive(Debug)]
pub enum SourceResponse {
    Success {
        directory: PathBuf,
        origin: SourceOrigin,
    },
    Failure,

    /// Fetching was turned off while the job waited in the pool's queue, so no
    /// handler ran. Never returned by a [`SourceHandler`].
    Skipped,
}

/// Whether a successful response used cached sources or recovered them.
#[derive(Debug)]
pub enum SourceOrigin {
    /// An existing source-cache entry, with no network request.
    Cached,

    /// Recovered from a local `srcref` or downloaded source archive.
    Fetched,
}

impl SourceResponse {
    pub(crate) fn cached(directory: PathBuf) -> Self {
        Self::Success {
            directory,
            origin: SourceOrigin::Cached,
        }
    }

    pub(crate) fn fetched(directory: PathBuf) -> Self {
        Self::Success {
            directory,
            origin: SourceOrigin::Fetched,
        }
    }
}

#[derive(Debug)]
pub struct SourceCompleted {
    pub(crate) package: Package,

    /// The request's `DESCRIPTION` revision and home build let
    /// [`SourceScheduler::finish()`] reject a completion after a request for
    /// a newer revision or another build is recorded.
    pub(crate) description_revision: FileRevision,
    pub(crate) build: Option<RBuild>,

    pub(crate) response: SourceResponse,
}

/// Schedules source fetches and records their outcomes in the database.
///
/// [`Package::is_pending()`] reads ingested sources through
/// [`Package::sources_revision()`] and failures through
/// [`Package::sources_failed_revision()`]. Fetches in flight stay outside the
/// database except for markers set when fetching is disabled
/// ([`Self::set_fetching_enabled()`]).
pub struct SourceScheduler {
    handler: Option<Arc<dyn SourceHandler>>,

    /// Fetches in flight, each with the `DESCRIPTION` revision and home build
    /// it was queued for. Replacing the entry on a new revision or build
    /// makes [`Self::finish()`] discard the older fetch's completion.
    in_flight: HashMap<Package, (FileRevision, Option<RBuild>)>,

    /// Blocks initial fetches until client configuration is resolved.
    awaiting_config: bool,

    /// Queued jobs read the `oak.sourceFetching.enabled` setting at startup
    /// so they can skip fetching if it is disabled while they wait.
    enabled_tx: watch::Sender<bool>,

    /// Salsa revision of the latest fetch-demand evaluation queued by
    /// [`Self::request_schedule()`] whose [`CoreEvent::FetchDemandReady`] hasn't
    /// been handled.
    awaited_demand: Option<Revision>,
}

impl SourceScheduler {
    pub fn new(handler: Option<Arc<dyn SourceHandler>>) -> Self {
        Self {
            handler,
            in_flight: HashMap::new(),
            awaiting_config: true,
            enabled_tx: watch::Sender::new(OakConfig::default().source_fetching_enabled),
            awaited_demand: None,
        }
    }

    /// Create a scheduler whose startup configuration gate is already open,
    /// for tests that build it before a database exists.
    /// `GlobalState::from_parts()` writes the database inputs through
    /// [`Self::set_fetching_enabled()`].
    #[cfg(any(test, feature = "testing"))]
    pub fn new_with_config_resolved(handler: Option<Arc<dyn SourceHandler>>) -> Self {
        Self {
            awaiting_config: false,
            ..Self::new(handler)
        }
    }

    /// Release the startup gate after attempting to load client configuration,
    /// and apply the resolved `oak.sourceFetching.enabled` setting through
    /// [`Self::set_fetching_enabled()`].
    pub(crate) fn config_arrived(&mut self, db: &mut OakDatabase, fetching_enabled: bool) {
        self.awaiting_config = false;
        self.set_fetching_enabled(db, fetching_enabled);
    }

    /// Publish `oak.sourceFetching.enabled` to queued jobs and update
    /// [`oak_db::PackageJobs::sources_may_be_fetched()`]. Call in the event that
    /// changes the setting, so settlement queries agree with the scheduler at
    /// each event boundary.
    ///
    /// With a handler and unresolved client configuration, the database reports
    /// fetching as possible because the resolved setting can enable it.
    ///
    /// When fetching is disabled, record each fetch in flight as
    /// [`Package::fetch_running_after_disable()`], because it can still deliver
    /// sources. [`Self::finish()`] clears a matching record.
    pub(crate) fn set_fetching_enabled(&mut self, db: &mut OakDatabase, enabled: bool) {
        self.enabled_tx.send_replace(enabled);

        let may_fetch = self.handler.is_some() && (self.awaiting_config || enabled);

        if !may_fetch && db.package_jobs().sources_may_be_fetched(db) {
            for (package, (revision, _build)) in &self.in_flight {
                db.set_package_fetch_running_after_disable(*package, Some(*revision));
            }
        }
        db.set_sources_may_be_fetched(may_fetch);
    }

    /// Whether a handler was built at all. `false` means fetching is off for a
    /// reason that predates any setting, such as running on CI or a missing R.
    pub(crate) fn has_handler(&self) -> bool {
        self.handler.is_some()
    }

    /// Request [`Self::schedule()`] without evaluating fetch demand on the main
    /// loop. Queue [`evaluate_fetch_demand()`] on the analysis pool and record
    /// its revision, so [`Self::handle_demand_ready()`] can tell whether its
    /// [`CoreEvent::FetchDemandReady`] is the latest one and still current. Do
    /// nothing while scheduling would queue nothing.
    pub(crate) fn request_schedule(
        &mut self,
        world: &WorldState,
        pool: &AnalysisPool,
        core_tx: &CoreSender,
    ) {
        if !self.may_schedule() {
            self.awaited_demand = None;
            return;
        }

        let revision = world.revision();
        if self.awaited_demand == Some(revision) {
            return;
        }

        self.awaited_demand = Some(revision);
        evaluate_fetch_demand(world, pool, core_tx);
    }

    /// Handle [`CoreEvent::FetchDemandReady`] for `revision`: [`Self::schedule()`]
    /// if it answers the latest request and `revision` is still the world's
    /// current revision, because then the demand read is a memo hit. An older
    /// event must not clear a newer request. An awaited event that went stale
    /// is dropped: the write that advanced the revision triggers a refresh,
    /// which requests a new evaluation.
    pub(crate) fn handle_demand_ready(
        &mut self,
        revision: Revision,
        world: &WorldState,
        pool: &IoPool,
        core_tx: &CoreSender,
    ) {
        if self.awaited_demand != Some(revision) {
            return;
        }
        self.awaited_demand = None;

        if revision != world.revision() {
            return;
        }
        self.schedule(world.db(), pool, core_tx);
    }

    /// Handle [`CoreEvent::FetchDemandFailed`] for `revision`: stop awaiting it
    /// without scheduling, since scheduling would evaluate the demand inline.
    /// The next request evaluates it again on the pool.
    pub(crate) fn handle_demand_failed(&mut self, revision: Revision) {
        if self.awaited_demand == Some(revision) {
            self.awaited_demand = None;
        }
    }

    /// Whether [`Self::schedule()`] can queue anything: client configuration
    /// was received, fetching is enabled, and a handler exists.
    fn may_schedule(&self) -> bool {
        !self.awaiting_config && *self.enabled_tx.borrow() && self.handler.is_some()
    }

    /// Fetch sources on `pool` for packages in [`oak_db::package_fetch_demand()`]
    /// that lack sources for their current `DESCRIPTION` revision. Skip packages
    /// with a fetch in flight for that revision and their home's current
    /// build, or a recorded failure at that revision, and
    /// packages failing [`Package::can_request_sources()`], which
    /// [`Package::is_pending()`] treats as settled. Send each
    /// [`SourceResponse`] to the main loop as [`CoreEvent::SourceCompleted`].
    /// [`Self::finish()`] settles the request and returns the source directory
    /// for the main loop to ingest.
    ///
    /// Reading demand can parse and index every workspace file when it isn't
    /// memoized, so this runs only from [`Self::handle_demand_ready()`], after
    /// the pool evaluated demand at the current revision. Callers request it
    /// with [`Self::request_schedule()`].
    ///
    /// Scheduling writes no input, so it does not cancel diagnostics
    /// dispatched by `refresh_if_due()`. [`Package::is_pending()`] reports
    /// outstanding source demand without waiting for a fetch to be queued.
    ///
    /// The job owns no db handle. A download can't be interrupted by a Salsa
    /// cancellation, so a handle in `pool`'s queue would hold up the next
    /// main-loop write for the whole fetch.
    fn schedule(&mut self, db: &OakDatabase, pool: &IoPool, core_tx: &CoreSender) {
        // Wait for client configuration so `oak.sourceFetching.enabled = false`
        // may prevent startup fetches.
        if self.awaiting_config {
            return;
        }

        // Check every time so re-enabling source fetching queues packages left
        // unhandled while disabled.
        if !*self.enabled_tx.borrow() {
            return;
        }

        let Some(handler) = &self.handler else {
            return;
        };

        for package in oak_db::package_fetch_demand(db) {
            let package = *package;
            let description_revision = package.description_revision(db);

            if package.sources_revision(db) == Some(description_revision) ||
                package.sources_failed_revision(db) == Some(description_revision) ||
                self.in_flight
                    .get(&package)
                    .is_some_and(|(revision, build)| {
                        *revision == description_revision && build.as_ref() == package.r_build(db)
                    })
            {
                continue;
            }

            if !package.can_request_sources(db) {
                log::trace!(
                    "Not fetching sources for {name}: no source request can be built",
                    name = package.name(db)
                );
                continue;
            }

            let Some(request) = SourceRequest::from_package(db, &package).log_err() else {
                continue;
            };

            let handler = Arc::clone(handler);
            let enabled_rx = self.enabled_tx.subscribe();

            // An older fetch may still be in flight. Replacing its recorded
            // revision and build makes `finish()` discard its completion
            // without cancelling it.
            let build = request.build.clone();
            self.in_flight
                .insert(package, (description_revision, build.clone()));

            let on_abort = CoreEvent::SourceCompleted(SourceCompleted {
                package,
                description_revision,
                build: build.clone(),
                response: SourceResponse::Failure,
            });

            pool.submit_reporting(core_tx, on_abort, move || {
                // Copy the value before fetching so the `borrow()` guard does
                // not span `handle()`.
                let enabled = *enabled_rx.borrow();

                let response = if enabled {
                    handler.handle(&request)
                } else {
                    SourceResponse::Skipped
                };

                CoreEvent::SourceCompleted(SourceCompleted {
                    package,
                    description_revision,
                    build,
                    response,
                })
            });
        }
    }

    /// Settle a completion's request, returning successful sources for
    /// ingestion only if its `description_revision` is still the package's
    /// current revision in `db` and its `build` is still the package's home
    /// build ([`Package::r_build()`]). Ingesting them records that revision as
    /// [`Package::sources_revision()`], which prevents retries at that
    /// revision. A failure records [`Package::sources_failed_revision()`]
    /// and also prevents retries. A fetch job that panics or never runs
    /// completes as [`SourceResponse::Failure`].
    ///
    /// A missing entry or a mismatch with the recorded revision and build
    /// returns `None` without changing scheduler state, so an older completion
    /// cannot settle a newer request. That includes the
    /// [`Package::fetch_running_after_disable()`] marker: a completion for
    /// another build at the same revision leaves it set while the recorded
    /// fetch can still deliver. A matching completion clears the marker,
    /// whether or not its result is used.
    ///
    /// Database state can change before scheduling records a new entry. A
    /// library rescan can apply an upgrade, or resolution can change the home
    /// build, while `refresh_if_due()` defers scheduling for queued events or
    /// fetching is disabled. Check the database too, so such a completion is
    /// dropped and its entry removed. The next scheduling pass can then
    /// request sources for the current revision and build.
    #[must_use]
    pub(crate) fn finish(
        &mut self,
        db: &mut OakDatabase,
        package: Package,
        description_revision: FileRevision,
        build: Option<RBuild>,
        response: SourceResponse,
    ) -> Option<PathBuf> {
        let (recorded_revision, recorded_build) = self.in_flight.get(&package)?;
        if *recorded_revision != description_revision || *recorded_build != build {
            return None;
        }
        self.in_flight.remove(&package);

        if package.fetch_running_after_disable(db) == Some(description_revision) {
            db.set_package_fetch_running_after_disable(package, None);
        }

        if package.description_revision(db) != description_revision ||
            package.r_build(db) != build.as_ref()
        {
            return None;
        }

        match response {
            SourceResponse::Success { directory, .. } => Some(directory),
            SourceResponse::Failure => {
                db.record_package_fetch_failure(package, description_revision);
                None
            },
            // Without an entry or a `sources_revision`, turning fetching back
            // on queues the package again.
            SourceResponse::Skipped => None,
        }
    }

    /// Whether a fetch is in flight. Source requests are tracked outside the
    /// analysis pool counters, so `GlobalState::is_settled()` must check them
    /// separately.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn has_pending(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Whether an [`CoreEvent::FetchDemandReady`] is still to be handled. It can
    /// lead to fetches, so the test pumps check it alongside
    /// [`Self::has_pending()`].
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn awaits_demand(&self) -> bool {
        self.awaited_demand.is_some()
    }
}

impl SourceRequest {
    pub(crate) fn from_package(db: &dyn Db, package: &Package) -> anyhow::Result<Self> {
        let name = package.name(db).clone();

        let Some(version) = package.version(db).to_owned() else {
            return Err(anyhow::anyhow!(
                "Package {name} is missing a version to provide sources for."
            ));
        };

        let Some(built) = package.built(db) else {
            return Err(anyhow::anyhow!(
                "Package {name} is missing a `Built` field to provide sources for."
            ));
        };

        let priority = package.priority(db).clone();

        let Some(library_path) = package.library_path(db) else {
            return Err(anyhow::anyhow!(
                "Package {name} does not have an associated library path."
            ));
        };
        let library_path = library_path.as_std_path().to_path_buf();

        let install_dir = install_dir(db, *package)?;
        let build = package.r_build(db).cloned();

        Ok(Self {
            name,
            version,
            built,
            priority,
            library_path,
            install_dir,
            build,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub(crate) fn built(&self) -> &str {
        &self.built
    }

    pub(crate) fn priority(&self) -> Option<&Priority> {
        self.priority.as_ref()
    }

    pub(crate) fn library_path(&self) -> &Path {
        &self.library_path
    }

    pub(crate) fn install_dir(&self) -> &Path {
        &self.install_dir
    }

    pub fn build(&self) -> Option<&RBuild> {
        self.build.as_ref()
    }
}
