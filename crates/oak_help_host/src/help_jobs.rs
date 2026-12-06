//! Schedule owned render jobs on Tokio, without lending the world to a worker.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::path::Path;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aether_path::FilePath;
use aether_r_process::CancelledError;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_db::SourceDb;
use oak_help::HelpAttempt;
use oak_help::HelpCache;
use oak_help::HelpCandidate;
use oak_help::HelpJob;
use oak_help::HelpJobId;
use oak_help::HelpLookup;
use oak_help::HelpTarget;
use oak_help::InstalledPackage;
use oak_ide::environment_library_paths;
use oak_lsp::handlers::ConnectionHandle;
use oak_lsp::handlers::EventContext;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::HostEventSender;
use oak_lsp::handlers::ReplyId;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::state::WorldState;
use stdext::panic::Recovery;
use stdext::panic::catch_unwind;
use stdext::panic::catch_unwind_async;
use stdext::panic::spawn_task;
use stdext::result::ResultExt;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::NumberOrString;
use tower_lsp_server::ls_types::ProgressParams;
use tower_lsp_server::ls_types::ProgressParamsValue;
use tower_lsp_server::ls_types::WorkDoneProgress;
use tower_lsp_server::ls_types::WorkDoneProgressBegin;
use tower_lsp_server::ls_types::WorkDoneProgressCreateParams;
use tower_lsp_server::ls_types::WorkDoneProgressEnd;
use tower_lsp_server::ls_types::notification::Progress;
use tower_lsp_server::ls_types::request::WorkDoneProgressCreate;

use crate::help::ResolveData;
use crate::help::hover_job;

const CONCURRENCY: usize = 2;
const MAX_WAITERS: usize = 256;
const MAX_DEMAND: usize = 128;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u8 = 2;
const PROGRESS_DELAY: Duration = Duration::from_millis(500);
const PROGRESS_CREATE_TIMEOUT: Duration = Duration::from_secs(2);

/// A help event posted to the host's main loop. The host wraps it in its own
/// event type through `From<HelpEvent>` and passes it back to
/// [`crate::HelpHost::event()`] unchanged.
#[derive(Debug)]
pub enum HelpEvent {
    Demand(Box<DemandEvent>),
    Finished(HelpJobId, bool),
    Timeout(ReplyKey),
    AdmitPrefetch,
}

/// A request's render job and optional waiting reply, carried to the main loop
/// for scheduling.
#[derive(Debug)]
pub struct DemandEvent {
    pub(crate) job: QueuedJob,
    pub(crate) waiter: Option<Waiter>,
    pub(crate) deadline: Instant,
    // The host can see posted demands until their events are consumed or dropped.
    pub(crate) _posted: Arc<()>,
}

/// A render job returned by a cache lookup, before it is queued with an R
/// executable.
#[derive(Debug)]
pub(crate) struct RequestedRender {
    job: HelpJob,
    path: FilePath,
    target: HelpTarget,
    alias: String,
}

impl RequestedRender {
    pub(crate) fn new(job: HelpJob, path: FilePath, target: &HelpTarget, alias: &str) -> Self {
        Self {
            job,
            path,
            target: target.clone(),
            alias: alias.to_owned(),
        }
    }

    pub(crate) fn into_job(self) -> HelpJob {
        self.job
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueuedJob {
    job: HelpJob,
    path: FilePath,
    environment: Environment,
    origin: Origin,
    /// The R executable chosen by [`job_r()`] when the job is queued.
    r: PathBuf,
}

/// What a queued job is checked against before it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    /// The lookup a requested job came from, repeated before the job starts.
    Request { target: HelpTarget, alias: String },
    /// The candidate [`HelpCandidate::for_job()`] gave for a prefetch job.
    Prefetch { selected: Option<HelpCandidate> },
}

impl QueuedJob {
    fn requested(requested: RequestedRender, world: &WorldState, host_r: &Path) -> Self {
        let RequestedRender {
            job,
            path,
            target,
            alias,
        } = requested;
        let r = job_r(world.db(), &job, host_r);
        Self {
            job,
            path,
            environment: target.environment(),
            origin: Origin::Request { target, alias },
            r,
        }
    }

    fn prefetch(
        job: HelpJob,
        world: &WorldState,
        path: FilePath,
        environment: Environment,
        host_r: &Path,
    ) -> Self {
        let r = job_r(world.db(), &job, host_r);
        let selected = HelpCandidate::for_job(world.db(), environment, &job);
        Self {
            job,
            path,
            environment,
            origin: Origin::Prefetch { selected },
            r,
        }
    }

    /// A job is current only while its document still uses its environment.
    ///
    /// A requested job must also still be what its lookup returns. The lookup
    /// skips candidates whose snapshotted build or workspace package changed,
    /// and the job includes the environment's library paths. A save processed
    /// since the request gives a workspace topic a new key, and the render of
    /// the old key would serve no request.
    ///
    /// A prefetch job's library paths must still be the environment's, and
    /// its candidate must be unchanged: the same installed build selected for
    /// its name.
    ///
    /// If [`job_r()`] now chooses a different executable, discard the queued
    /// job rather than start it with the old R.
    fn is_current(&self, world: &WorldState, cache: &HelpCache, host_r: &Path) -> bool {
        let db = world.db();
        let in_use = self.environment.is_live(db) &&
            world
                .open_file(&self.path)
                .is_ok_and(|open| open.file().environment(db) == self.environment);
        in_use &&
            self.has_current_r(world, host_r) &&
            match &self.origin {
                Origin::Request { target, alias } => {
                    cache.lookup(db, target, alias).log_err().is_some_and(
                        |lookup| matches!(lookup, HelpLookup::Render(job) if job == self.job),
                    )
                },
                Origin::Prefetch { selected } => {
                    environment_library_paths(db, self.environment).is_some_and(|paths| {
                        paths.iter().map(|path| path.as_std_path()).eq(self
                            .job
                            .library_paths()
                            .iter()
                            .map(PathBuf::as_path))
                    }) && HelpCandidate::for_job(db, self.environment, &self.job) == *selected
                },
            }
    }

    fn has_current_r(&self, world: &WorldState, host_r: &Path) -> bool {
        job_r(world.db(), &self.job, host_r) == self.r
    }

    fn is_current_prefetch(&self, world: &WorldState, cache: &HelpCache, host_r: &Path) -> bool {
        // A render may finish while the refresh for an editor change is deferred.
        self.is_current(world, cache, host_r) &&
            world.open_file(&self.path).is_ok_and(|open| {
                let db = world.db();
                open.file()
                    .attached_packages_anywhere(db)
                    .iter()
                    .any(|name| name.text(db).as_str() == self.job.package_name())
            })
    }
}

/// Installed jobs use their library root's home-environment R build, as source
/// recovery and fact computation do (see [`oak_db::Package::r_build()`]). Match
/// the root by the job's library path. A name lookup in the requesting
/// environment can find a different package, for example when it shadows the
/// defining package of a re-export. Use `host_r` if no live root matches or
/// its home environment has no recorded build.
///
/// Workspace jobs use `host_r`, which [`crate::HelpHost::new()`] sets as the
/// cache's workspace R. [`HelpCache::render_async()`] rejects workspace renders
/// with any other executable.
fn job_r(db: &dyn SourceDb, job: &HelpJob, host_r: &Path) -> PathBuf {
    let build = job.installed().and_then(|installed| {
        let root = db.library_roots().roots(db).iter().copied().find(|root| {
            root.path(db)
                .as_path()
                .is_some_and(|path| path.as_std_path() == installed.library())
        })?;
        root.home_environment(db).build(db).clone()
    });
    match build {
        Some(build) => build.executable().to_path_buf(),
        None => host_r.to_path_buf(),
    }
}

#[derive(Debug)]
pub(crate) enum Waiter {
    Hover(ReplyId<Option<Hover>>, HoverParams),
    Resolve(
        ReplyId<CompletionItem>,
        Box<CompletionItem>,
        Box<ResolveData>,
    ),
}

impl Waiter {
    pub(crate) fn key(&self) -> ReplyKey {
        match self {
            Self::Hover(id, _) => id.key(),
            Self::Resolve(id, _, _) => id.key(),
        }
    }
}

#[derive(Debug)]
struct Waiting {
    job: HelpJobId,
    waiter: Waiter,
    deadline: Instant,
    _timer: Timer,
}

#[derive(Debug)]
struct Timer(JoinHandle<()>);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Demand {
    id: HelpJobId,
    origins: Vec<(QueuedJob, Option<ReplyKey>)>,
}

#[derive(Debug, PartialEq, Eq)]
enum QueuedRender {
    Demand(Demand),
    Prefetch(Box<QueuedJob>),
}

/// All scheduling decisions are serial, on the LSP main loop.
#[derive(Debug, Default)]
pub(crate) struct HelpSchedule {
    demand: VecDeque<Demand>,
    prefetch: VecDeque<QueuedJob>,
    prefetch_admission_pending: bool,
    // Bookkeeping holds attempts rather than jobs, which own workspace file contents.
    running: HashMap<HelpJobId, Running>,
    waiting: HashMap<ReplyKey, Waiting>,
    failures: HashMap<HelpJobId, HashMap<AttemptKey, Failure>>,
}

/// Key failures by attempt and R executable path so one executable's failures
/// do not consume another's retry budget: a home environment that changes
/// builds while its libraries stay the same retries with its new R.
type AttemptKey = (HelpAttempt, PathBuf);

#[derive(Debug)]
struct Running {
    attempt: AttemptKey,
    capped: bool,
}

impl Running {
    fn new(job: &HelpJob, r: &Path) -> Self {
        Self {
            attempt: (job.attempt(), r.to_path_buf()),
            capped: job.installed().is_some(),
        }
    }
}

/// A failed render: no result cached, as after a timeout or cancellation.
///
/// An installed build stops being attempted after `MAX_ATTEMPTS` failures.
/// A workspace topic caches its render failures under its key, so a failure
/// recorded here is transient and only delays the next attempt.
#[derive(Debug)]
struct Failure {
    attempts: u8,
    capped: bool,
    retry_at: Instant,
}

impl HelpSchedule {
    /// Returns a waiter for an immediate fallback if we cannot admit its job.
    ///
    /// The waiter's timeout timer is an ordinary task, aborted when the waiter
    /// is removed, rather than a connection task, so a pending timeout can't
    /// hold the connection's teardown open.
    pub(crate) fn demand<E: From<HelpEvent> + Send + 'static>(
        &mut self,
        renderer: &HelpRenderer,
        events: &HostEventSender<E>,
        job: QueuedJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> Option<Waiter> {
        let id = job.job.id();
        if renderer.cache.is_cached(&job.job) ||
            (!self.can_attempt(&id, &job.job, &job.r, true) &&
                !(waiter.is_some() && self.has_demand(&id))) ||
            (waiter.is_some() &&
                (deadline <= Instant::now() || self.waiting.len() == MAX_WAITERS))
        {
            return waiter;
        }
        if !self.queue_demand(&id, job, waiter.as_ref().map(Waiter::key)) {
            return waiter;
        }
        if let Some(waiter) = waiter {
            let key = waiter.key();
            let events = events.clone();
            // The conversion into the host's event type is host code.
            let timer = spawn_task(
                async move {
                    tokio::time::sleep_until(deadline).await;
                    if let Err(err) = events.send(HelpEvent::Timeout(key).into()) {
                        log::trace!("Can't post a help waiter's timeout: {err:?}");
                    }
                },
                |message| log::error!("Panic in a help waiter's timer: {message}"),
            );
            self.waiting.insert(key, Waiting {
                job: id,
                waiter,
                deadline,
                _timer: Timer(timer),
            });
        }
        None
    }

    fn has_demand(&self, id: &HelpJobId) -> bool {
        self.running.contains_key(id) || self.demand.iter().any(|demand| demand.id == *id)
    }

    fn queue_demand(&mut self, id: &HelpJobId, job: QueuedJob, key: Option<ReplyKey>) -> bool {
        if self.running.contains_key(id) {
            return true;
        }
        if let Some(demand) = self.demand.iter_mut().find(|demand| demand.id == *id) {
            if key.is_some() || !demand.origins.iter().any(|(_, key)| key.is_none()) {
                demand.origins.push((job, key));
            }
            return true;
        }
        if self.demand.len() == MAX_DEMAND {
            return false;
        }
        self.demand.push_back(Demand {
            id: id.clone(),
            origins: vec![(job, key)],
        });
        true
    }

    pub(crate) fn withdraw_cancelled(&mut self, is_waiting: impl Fn(ReplyKey) -> bool) {
        self.waiting.retain(|key, _| is_waiting(*key));
        self.prune_demand();
    }

    fn prune_demand(&mut self) {
        self.demand.retain_mut(|demand| {
            demand
                .origins
                .retain(|(_, key)| key.is_none_or(|key| self.waiting.contains_key(&key)));
            !demand.origins.is_empty()
        });
    }

    pub(crate) fn prefetch(&mut self, renderer: &HelpRenderer, world: &mut WorldState) {
        // Arc-free file IDs from the write-side editor registry. In
        // particular, a closed workspace script is not a prefetch source.
        let files = world.db_mut().editor_buffer_files();
        let db = world.db();
        self.prefetch.clear();
        let mut seen = HashSet::new();
        for file in files {
            let jobs = catch_unwind(Recovery::Always, || {
                let env = file.environment(db);
                let Some(paths) = environment_library_paths(db, env) else {
                    return Vec::new();
                };
                let attached = file.attached_packages_anywhere(db);
                if attached.is_empty() {
                    return Vec::new();
                }
                let paths: Vec<_> = paths
                    .into_iter()
                    .map(|path| path.into_std_path_buf())
                    .collect();
                attached
                    .iter()
                    .filter_map(|name| {
                        let package = env.package_by_name(db, name.text(db).as_str())?;
                        let package = InstalledPackage::from_package(db, package).ok()?;
                        let job = HelpJob::new(package, paths.clone());
                        let path = file.path(db).clone();
                        Some(QueuedJob::prefetch(job, world, path, env, &renderer.r))
                    })
                    .collect::<Vec<_>>()
            });
            match jobs {
                Ok(jobs) => self
                    .prefetch
                    .extend(jobs.into_iter().filter(|job| seen.insert(job.job.id()))),
                Err(err) => {
                    log::warn!("Skipping help prefetch for a file after a failed query: {err}")
                },
            }
        }
    }

    fn defer_prefetch_admission(&mut self, launcher: &Launcher<'_>) {
        if !self.prefetch_admission_pending &&
            self.running.len() < CONCURRENCY &&
            !self.prefetch.is_empty()
        {
            // A demand already in the host queue must get the free slot first.
            self.prefetch_admission_pending = (launcher.admit_prefetch)();
        }
    }

    pub(crate) fn prefetch_admission_received(&mut self) {
        self.prefetch_admission_pending = false;
    }

    /// Start queued jobs in free slots, giving demand priority over prefetch.
    /// Admit prefetch jobs only when `prefetch` is true. If `launcher` refuses
    /// a job, return its waiters without recording the job as running.
    pub(crate) fn start(
        &mut self,
        renderer: &HelpRenderer,
        launcher: &Launcher<'_>,
        world: &WorldState,
        prefetch: bool,
    ) -> Vec<Waiter> {
        let mut ready = Vec::new();
        while let Some(queued) = self.next_job(prefetch) {
            let (id, job, r) = match queued {
                QueuedRender::Demand(demand) => {
                    if demand
                        .origins
                        .first()
                        .is_some_and(|(queued, _)| renderer.cache.is_cached(&queued.job))
                    {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    }
                    let Some((job, r)) =
                        self.live_demand(&demand.id, demand.origins, world, renderer, &mut ready)
                    else {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    };
                    (demand.id, job, r)
                },
                QueuedRender::Prefetch(queued) => {
                    let id = queued.job.id();
                    if self.running.contains_key(&id) ||
                        !self.can_attempt(&id, &queued.job, &queued.r, false) ||
                        !queued.is_current_prefetch(world, &renderer.cache, &renderer.r) ||
                        queued
                            .job
                            .installed()
                            .is_none_or(|package| renderer.cache.is_published(package))
                    {
                        continue;
                    }
                    let QueuedJob { job, r, .. } = *queued;
                    (id, job, r)
                },
            };
            let running = Running::new(&job, &r);
            if (launcher.start)(job, r) {
                self.running.insert(id, running);
            } else {
                ready.extend(self.take_waiters(&id));
            }
        }
        if !prefetch {
            self.defer_prefetch_admission(launcher);
        }
        ready
    }

    fn live_demand(
        &mut self,
        id: &HelpJobId,
        origins: Vec<(QueuedJob, Option<ReplyKey>)>,
        world: &WorldState,
        renderer: &HelpRenderer,
        ready: &mut Vec<Waiter>,
    ) -> Option<(HelpJob, PathBuf)> {
        let cache = &renderer.cache;
        let host_r = renderer.r.as_path();
        let mut candidates = Vec::new();
        for (queued, key) in origins {
            let current = match key {
                Some(key) => self.waiting.get(&key).is_some_and(|waiting| {
                    waiting.deadline > Instant::now() &&
                        match &waiting.waiter {
                            Waiter::Hover(_, params) => {
                                let same_job = hover_job(cache, params, world)
                                    .is_some_and(|job| job == queued.job);
                                same_job && queued.has_current_r(world, host_r)
                            },
                            Waiter::Resolve(_, _, data) => {
                                data.is_current(world) && queued.is_current(world, cache, host_r)
                            },
                        }
                }),
                None => queued.is_current(world, cache, host_r),
            };
            if !current {
                if let Some(key) = key {
                    ready.extend(self.waiting.remove(&key).map(|waiting| waiting.waiter));
                }
            } else if self.can_attempt(id, &queued.job, &queued.r, true) {
                candidates.push((queued.job, queued.r, key));
            }
        }
        // Lookup can read installed files. Check the deadline again after all lookups.
        candidates.into_iter().find_map(|(job, r, key)| {
            key.is_none_or(|key| {
                self.waiting
                    .get(&key)
                    .is_some_and(|waiting| waiting.deadline > Instant::now())
            })
            .then_some((job, r))
        })
    }

    fn next_job(&mut self, prefetch: bool) -> Option<QueuedRender> {
        if self.running.len() >= CONCURRENCY {
            return None;
        }
        if let Some(demand) = self.demand.pop_front() {
            return Some(QueuedRender::Demand(demand));
        }
        if prefetch {
            return self
                .prefetch
                .pop_front()
                .map(|job| QueuedRender::Prefetch(Box::new(job)));
        }
        None
    }

    pub(crate) fn finish(&mut self, id: &HelpJobId, success: bool) -> Vec<Waiter> {
        if let Some(running) = self.running.remove(id) {
            if success {
                self.failures.remove(id);
            } else {
                self.prune_transient_failures();
                let failure = self
                    .failures
                    .entry(id.clone())
                    .or_default()
                    .entry(running.attempt)
                    .or_insert(Failure {
                        attempts: 0,
                        capped: running.capped,
                        retry_at: Instant::now(),
                    });
                failure.attempts = failure.attempts.saturating_add(1);
                failure.retry_at = Instant::now() + RETRY_DELAY;
            }
        }
        self.take_waiters(id)
    }

    /// Forget uncapped failures whose retry delay has passed, since they no
    /// longer delay anything. Keeps workspace failures, whose keys change with
    /// every save, from accumulating.
    fn prune_transient_failures(&mut self) {
        let now = Instant::now();
        self.failures.retain(|_, attempts| {
            attempts.retain(|_, failure| failure.capped || failure.retry_at > now);
            !attempts.is_empty()
        });
    }

    fn take_waiters(&mut self, id: &HelpJobId) -> Vec<Waiter> {
        self.waiting
            .extract_if(|_, waiting| waiting.job == *id)
            .map(|(_, waiting)| waiting.waiter)
            .collect()
    }

    pub(crate) fn remove_waiter(&mut self, key: ReplyKey) -> Option<Waiter> {
        let waiting = self.waiting.remove(&key)?;
        self.prune_demand();
        Some(waiting.waiter)
    }

    fn can_attempt(&self, id: &HelpJobId, job: &HelpJob, r: &Path, demand: bool) -> bool {
        self.failures
            .get(id)
            .and_then(|attempts| attempts.get(&(job.attempt(), r.to_path_buf())))
            .is_none_or(|failure| {
                demand &&
                    (!failure.capped || failure.attempts < MAX_ATTEMPTS) &&
                    Instant::now() >= failure.retry_at
            })
    }
}

/// Renders help in R subprocesses, each render a task of the connection.
#[derive(Debug)]
pub(crate) struct HelpRenderer {
    cache: Arc<HelpCache>,
    /// The host's R, used for workspace jobs and when [`job_r()`] finds no
    /// recorded build for an installed job.
    r: PathBuf,
}

impl HelpRenderer {
    pub(crate) fn new(cache: Arc<HelpCache>, r: PathBuf) -> Self {
        Self { cache, r }
    }

    pub(crate) fn queue(&self, world: &WorldState, requested: RequestedRender) -> QueuedJob {
        QueuedJob::requested(requested, world, &self.r)
    }

    /// Start rendering `job` with `r` as a task of `cx`'s connection. The
    /// render is cancelled when the connection stops, and it posts
    /// [`HelpEvent::Finished`] when done. Returns `false` if the connection
    /// is stopping or `cx` has no connection.
    pub(crate) fn start<H: Handlers>(
        &self,
        job: HelpJob,
        r: PathBuf,
        cx: &EventContext<'_, H>,
    ) -> bool
    where
        H::Event: From<HelpEvent> + 'static,
    {
        let cache = Arc::clone(&self.cache);
        let client = cx.work_done_progress().then(|| cx.client.clone());
        cx.try_spawn(move |connection| async move {
            let ConnectionHandle { events, stopping } = connection;
            let progress_stopping = stopping.clone();
            let (finished, rendered) = oneshot::channel();
            let name = job.package_name().to_owned();
            let render = async {
                let success = match catch_unwind_async(
                    Recovery::Always,
                    cache.render_async_until_cancelled(&r, &job, wait_until_stopping(stopping)),
                )
                .await
                {
                    Ok(Ok(cached)) => cached,
                    Ok(Err(err)) if err.is::<CancelledError>() => false,
                    Ok(Err(err)) => {
                        log::warn!("Can't render help for '{name}': {err:?}");
                        false
                    },
                    Err(_) => {
                        log::error!("Help renderer panicked for '{name}'");
                        false
                    },
                };
                if finished.send(()).is_err() {
                    log::trace!("Help progress observer already stopped for '{name}'");
                }
                if let Err(err) = events.send(HelpEvent::Finished(job.id(), success).into()) {
                    log::trace!("Can't report the help render of '{name}': {err:?}");
                }
            };
            let progress = async {
                if let Some(client) = client &&
                    catch_unwind_async(
                        Recovery::Always,
                        report_progress(client, &name, rendered, progress_stopping),
                    )
                    .await
                    .is_err()
                {
                    log::error!("Help progress observer panicked for '{name}'");
                }
            };
            tokio::join!(render, progress);
        })
    }
}

/// The scheduler's connection operations. `admit_prefetch` posts
/// [`HelpEvent::AdmitPrefetch`] and returns `true` if it was queued. `start`
/// returns `false` when the connection refuses a render, so its waiters can be
/// answered immediately.
pub(crate) struct Launcher<'a> {
    admit_prefetch: &'a dyn Fn() -> bool,
    start: &'a dyn Fn(HelpJob, PathBuf) -> bool,
}

impl<'a> Launcher<'a> {
    pub(crate) fn new(
        admit_prefetch: &'a dyn Fn() -> bool,
        start: &'a dyn Fn(HelpJob, PathBuf) -> bool,
    ) -> Self {
        Self {
            admit_prefetch,
            start,
        }
    }
}

#[cfg(test)]
mod tests;

async fn report_progress(
    client: Client,
    name: &str,
    mut rendered: oneshot::Receiver<()>,
    stopping: watch::Receiver<bool>,
) {
    let mut stopped = pin!(wait_until_stopping(stopping));
    tokio::select! {
        biased;
        _ = &mut rendered => return,
        _ = &mut stopped => return,
        _ = tokio::time::sleep(PROGRESS_DELAY) => {},
    }

    static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
    let token = NumberOrString::String(format!(
        "oak-help-{}",
        NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
    ));
    let create = client.send_request::<WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
        token: token.clone(),
    });
    tokio::select! {
        biased;
        _ = &mut rendered => return,
        _ = &mut stopped => return,
        result = tokio::time::timeout(PROGRESS_CREATE_TIMEOUT, create) => {
            if !matches!(result, Ok(Ok(()))) {
                return;
            }
        },
    }
    client
        .send_notification::<Progress>(ProgressParams {
            token: token.clone(),
            value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: format!("Rendering help for {name}"),
                cancellable: Some(false),
                message: None,
                percentage: None,
            })),
        })
        .await;
    tokio::select! { _ = rendered => {}, _ = &mut stopped => {} }
    client
        .send_notification::<Progress>(ProgressParams {
            token,
            value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(WorkDoneProgressEnd {
                message: None,
            })),
        })
        .await;
}

async fn wait_until_stopping(mut stopping: watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stopping| *stopping).await;
}
