//! Schedule owned render jobs on Tokio, without lending the world to a worker.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aether_path::FilePath;
use aether_r_process::CancelledError;
use oak_db::DbInputs;
use oak_db::Environment;
use oak_help::HelpAttempt;
use oak_help::HelpCache;
use oak_help::HelpCandidate;
use oak_help::HelpJob;
use oak_help::HelpJobId;
use oak_help::HelpLookup;
use oak_help::HelpTarget;
use oak_help::InstalledPackage;
use oak_ide::environment_library_paths;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::ReplyId;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::main_loop::Event;
use oak_lsp::state::WorldState;
use stdext::panic::Recovery;
use stdext::panic::catch_unwind;
use stdext::panic::catch_unwind_async;
use stdext::result::ResultExt;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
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

use crate::help::FallbackAnswer;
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
    /// The R executable fixed when the job is queued.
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
    fn requested(requested: RequestedRender, r: PathBuf) -> Self {
        let RequestedRender {
            job,
            path,
            target,
            alias,
        } = requested;
        Self {
            job,
            path,
            environment: target.environment(),
            origin: Origin::Request { target, alias },
            r,
        }
    }

    /// A prefetch of `job` for the document at `path` in `environment`,
    /// rendered by `r`.
    fn prefetch(
        job: HelpJob,
        world: &WorldState,
        path: FilePath,
        environment: Environment,
        r: PathBuf,
    ) -> Self {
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
    fn is_current(&self, world: &WorldState, cache: &HelpCache) -> bool {
        let db = world.db();
        let in_use = self.environment.is_live(db) &&
            world
                .open_file(&self.path)
                .is_ok_and(|open| open.file().environment(db) == self.environment);
        in_use &&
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

    fn is_current_prefetch(&self, world: &WorldState, cache: &HelpCache) -> bool {
        // A render may finish while the refresh for an editor change is deferred.
        self.is_current(world, cache) &&
            world.open_file(&self.path).is_ok_and(|open| {
                let db = world.db();
                open.file()
                    .attached_packages_anywhere(db)
                    .iter()
                    .any(|name| name.text(db).as_str() == self.job.package_name())
            })
    }
}

#[derive(Debug)]
pub(crate) enum Waiter {
    Hover(ReplyId<Option<Hover>>, HoverParams, Option<FallbackAnswer>),
    Resolve(ReplyId<CompletionItem>, Box<CompletionItem>, ResolveData),
}

impl Waiter {
    pub(crate) fn key(&self) -> ReplyKey {
        match self {
            Self::Hover(id, _, _) => id.key(),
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
    failures: HashMap<HelpJobId, HashMap<HelpAttempt, Failure>>,
}

#[derive(Debug)]
struct Running {
    attempt: HelpAttempt,
    capped: bool,
}

impl Running {
    fn new(job: &HelpJob) -> Self {
        Self {
            attempt: job.attempt(),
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
    pub(crate) fn demand(
        &mut self,
        workers: &HelpWorkers,
        job: QueuedJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> Option<Waiter> {
        let id = job.job.id();
        if workers.cache.is_cached(&job.job) ||
            (!self.can_attempt(&id, &job.job, true) &&
                !(waiter.is_some() && self.has_demand(&id))) ||
            (waiter.is_some() &&
                (deadline <= Instant::now() || self.waiting.len() == MAX_WAITERS))
        {
            return waiter;
        }
        let Some(events) = workers
            .connection
            .get()
            .map(|connection| connection.events.clone())
        else {
            return waiter;
        };
        if !self.queue_demand(&id, job, waiter.as_ref().map(Waiter::key)) {
            return waiter;
        }
        if let Some(waiter) = waiter {
            let key = waiter.key();
            let timer = tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                post(&events, HelpEvent::Timeout(key));
            });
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

    pub(crate) fn prefetch(&mut self, workers: &HelpWorkers, world: &mut WorldState) {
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
                        Some(QueuedJob::prefetch(
                            job,
                            world,
                            path,
                            env,
                            workers.r.clone(),
                        ))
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

    fn defer_prefetch_admission(&mut self, workers: &HelpWorkers) {
        if !self.prefetch_admission_pending &&
            self.running.len() < CONCURRENCY &&
            !self.prefetch.is_empty()
        {
            // A demand already in the host queue must get the free slot first.
            self.prefetch_admission_pending = workers.post_prefetch_admission();
        }
    }

    pub(crate) fn prefetch_admission_received(&mut self) {
        self.prefetch_admission_pending = false;
    }

    pub(crate) fn start(
        &mut self,
        workers: &HelpWorkers,
        client: Option<&Client>,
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
                        .is_some_and(|(queued, _)| workers.cache.is_cached(&queued.job))
                    {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    }
                    let Some((job, r)) = self.live_demand(
                        &demand.id,
                        demand.origins,
                        world,
                        &workers.cache,
                        &mut ready,
                    ) else {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    };
                    (demand.id, job, r)
                },
                QueuedRender::Prefetch(queued) => {
                    let id = queued.job.id();
                    if self.running.contains_key(&id) ||
                        !self.can_attempt(&id, &queued.job, false) ||
                        !queued.is_current_prefetch(world, &workers.cache) ||
                        queued
                            .job
                            .installed()
                            .is_none_or(|package| workers.cache.is_published(package))
                    {
                        continue;
                    }
                    let QueuedJob { job, r, .. } = *queued;
                    (id, job, r)
                },
            };
            let running = Running::new(&job);
            if workers.start(job, r, client) {
                self.running.insert(id, running);
            } else {
                ready.extend(self.take_waiters(&id));
            }
        }
        if !prefetch {
            self.defer_prefetch_admission(workers);
        }
        ready
    }

    fn live_demand(
        &mut self,
        id: &HelpJobId,
        origins: Vec<(QueuedJob, Option<ReplyKey>)>,
        world: &WorldState,
        cache: &HelpCache,
        ready: &mut Vec<Waiter>,
    ) -> Option<(HelpJob, PathBuf)> {
        let mut candidates = Vec::new();
        for (queued, key) in origins {
            let current = match key {
                Some(key) => self.waiting.get(&key).is_some_and(|waiting| {
                    waiting.deadline > Instant::now() &&
                        match &waiting.waiter {
                            Waiter::Hover(_, params, _) => {
                                hover_job(cache, params, world).is_some_and(|job| job == queued.job)
                            },
                            Waiter::Resolve(_, _, data) => {
                                data.is_current(world) && queued.is_current(world, cache)
                            },
                        }
                }),
                None => queued.is_current(world, cache),
            };
            if !current {
                if let Some(key) = key {
                    ready.extend(self.waiting.remove(&key).map(|waiting| waiting.waiter));
                }
            } else if self.can_attempt(id, &queued.job, true) {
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

    fn can_attempt(&self, id: &HelpJobId, job: &HelpJob, demand: bool) -> bool {
        self.failures
            .get(id)
            .and_then(|attempts| attempts.get(&job.attempt()))
            .is_none_or(|failure| {
                demand &&
                    (!failure.capped || failure.attempts < MAX_ATTEMPTS) &&
                    Instant::now() >= failure.retry_at
            })
    }
}

/// Renders help in R subprocesses and posts completion events to the host's
/// main loop.
///
/// Keeps admitted render tasks alive after the transport closes so R exits
/// before the cache removes its staging directory or the runtime shuts down.
#[derive(Debug)]
pub struct HelpWorkers {
    cache: Arc<HelpCache>,
    r: PathBuf,
    connection: OnceLock<Connection>,
    tasks: Mutex<Option<JoinSet<()>>>,
}

#[derive(Debug)]
struct Connection {
    events: PostEvent,
    stopping: watch::Receiver<bool>,
}

/// Posts a help event wrapped in the host's event type, returning `true` if it
/// was queued. Holds the main loop's sender weakly so render tasks do not keep
/// the queue open.
#[derive(Clone)]
struct PostEvent(Arc<dyn Fn(HelpEvent) -> bool + Send + Sync>);

impl Debug for PostEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("PostEvent")
    }
}

impl HelpWorkers {
    pub(crate) fn new(cache: Arc<HelpCache>, r: PathBuf) -> Self {
        Self {
            cache,
            r,
            connection: OnceLock::new(),
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    /// Connect to the main loop through `events`. Once `stopping` is true,
    /// reject new renders and cancel running renders. Call once, from the
    /// `on_start` hook of [`oak_lsp::backend::serve()`].
    pub fn connect<H: Handlers>(
        &self,
        events: &UnboundedSender<Event<H>>,
        stopping: watch::Receiver<bool>,
    ) where
        H::Event: From<HelpEvent>,
    {
        let events = events.downgrade();
        let events = PostEvent(Arc::new(move |event: HelpEvent| {
            events
                .upgrade()
                .is_some_and(|events| events.send(Event::Host(event.into())).is_ok())
        }));
        if self
            .connection
            .set(Connection { events, stopping })
            .is_err()
        {
            log::warn!("Help workers already connected");
        }
    }

    /// Wait for admitted render tasks to finish. Call after
    /// [`oak_lsp::backend::serve()`] returns. The `stopping` signal passed to
    /// [`Self::connect()`] cancels their R processes.
    ///
    /// Call it once, from the owner of the connection's lifecycle, and await it
    /// to completion. The first call takes the task set, so a second call, or
    /// one that is cancelled, does not wait for the renders.
    pub async fn shutdown(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut tasks) = tasks {
            while let Some(result) = tasks.join_next().await {
                if let Err(err) = result {
                    log::error!("Help task failed: {err:?}");
                }
            }
        }
    }

    fn post_prefetch_admission(&self) -> bool {
        self.connection
            .get()
            .is_some_and(|connection| post(&connection.events, HelpEvent::AdmitPrefetch))
    }

    pub(crate) fn queue(&self, requested: RequestedRender) -> QueuedJob {
        QueuedJob::requested(requested, self.r.clone())
    }

    fn start(&self, job: HelpJob, r: PathBuf, client: Option<&Client>) -> bool {
        let Some(connection) = self.connection.get() else {
            return false;
        };
        let events = connection.events.clone();
        let cache = Arc::clone(&self.cache);
        let client = client.cloned();
        let stopping = connection.stopping.clone();
        let progress_stopping = stopping.clone();
        self.spawn(async move {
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
                post(&events, HelpEvent::Finished(job.id(), success));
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

    pub(crate) fn is_stopping(&self) -> bool {
        self.connection
            .get()
            .is_none_or(|connection| *connection.stopping.borrow())
    }

    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return false;
        };
        let Some(connection) = self.connection.get() else {
            return false;
        };
        let stopping = connection.stopping.borrow();
        if *stopping {
            return false;
        }
        while let Some(result) = tasks.try_join_next() {
            if let Err(err) = result {
                log::error!("Help task failed: {err:?}");
            }
        }
        tasks.spawn(work);
        true
    }
}

fn post(events: &PostEvent, event: HelpEvent) -> bool {
    (events.0)(event)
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
