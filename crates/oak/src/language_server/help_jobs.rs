//! Schedule owned render jobs on Tokio, without lending the world to a worker.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::HelpJobId;
use oak_help::InstalledPackage;
use oak_ide::environment_library_paths;
use oak_lsp::handlers::ReplyId;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::main_loop::Event;
use oak_lsp::state::WorldState;
use stdext::panic::Recovery;
use stdext::panic::catch_unwind;
use stdext::panic::catch_unwind_async;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::WeakUnboundedSender;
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

use super::Oak;
use super::help::ResolveData;
use super::help::hover_job;

const CONCURRENCY: usize = 2;
const MAX_WAITERS: usize = 256;
const MAX_DEMAND: usize = 128;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u8 = 2;
const PROGRESS_DELAY: Duration = Duration::from_millis(500);
const PROGRESS_CREATE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(super) enum HelpEvent {
    Demand(Box<DemandEvent>),
    Finished(HelpJobId, bool),
    Timeout(ReplyKey),
    AdmitPrefetch,
}

#[derive(Debug)]
pub(super) struct DemandEvent {
    pub(super) job: QueuedJob,
    pub(super) waiter: Option<Waiter>,
    pub(super) deadline: Instant,
    // The host can see posted demands until their events are consumed or dropped.
    pub(super) _posted: Arc<()>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QueuedJob {
    job: HelpJob,
    path: FilePath,
    environment: Environment,
    selected: Option<InstalledPackage>,
}

impl QueuedJob {
    pub(super) fn new(
        job: HelpJob,
        world: &WorldState,
        path: FilePath,
        environment: Environment,
    ) -> Self {
        let selected = selected_package(world, environment, job.package().name());
        Self {
            job,
            path,
            environment,
            selected,
        }
    }

    pub(super) fn into_job(self) -> HelpJob {
        self.job
    }

    fn is_current(&self, world: &WorldState) -> bool {
        let db = world.db();
        self.environment.is_live(db) &&
            world
                .open_file(&self.path)
                .is_ok_and(|open| open.file().environment(db) == self.environment) &&
            environment_library_paths(db, self.environment).is_some_and(|paths| {
                paths.iter().map(|path| path.as_std_path()).eq(self
                    .job
                    .library_paths()
                    .iter()
                    .map(PathBuf::as_path))
            }) &&
            selected_package(world, self.environment, self.job.package().name()) == self.selected
    }

    fn is_current_prefetch(&self, world: &WorldState) -> bool {
        // A render may finish while the refresh for an editor change is deferred.
        self.is_current(world) &&
            world.open_file(&self.path).is_ok_and(|open| {
                let db = world.db();
                open.file()
                    .attached_packages_anywhere(db)
                    .iter()
                    .any(|name| name.text(db).as_str() == self.job.package().name())
            })
    }
}

fn selected_package(
    world: &WorldState,
    environment: Environment,
    name: &str,
) -> Option<InstalledPackage> {
    let db = world.db();
    environment
        .package_by_name(db, name)
        .and_then(|package| InstalledPackage::from_package(db, package).ok())
}

#[derive(Debug)]
pub(super) enum Waiter {
    Hover(ReplyId<Option<Hover>>, HoverParams),
    Resolve(ReplyId<CompletionItem>, Box<CompletionItem>, ResolveData),
}

impl Waiter {
    pub(super) fn key(&self) -> ReplyKey {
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
pub(super) struct HelpSchedule {
    demand: VecDeque<Demand>,
    prefetch: VecDeque<QueuedJob>,
    prefetch_admission_pending: bool,
    running: HashMap<HelpJobId, HelpJob>,
    waiting: HashMap<ReplyKey, Waiting>,
    failures: HashMap<HelpJobId, HashMap<HelpJob, Failure>>,
}

#[derive(Debug)]
struct Failure {
    attempts: u8,
    retry_at: Instant,
}

impl HelpSchedule {
    /// Returns a waiter for an immediate fallback if we cannot admit its job.
    pub(super) fn demand(
        &mut self,
        workers: &HelpWorkers,
        job: QueuedJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> Option<Waiter> {
        let id = job.job.id();
        if workers.cache.get(job.job.package()).is_some() ||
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

    pub(super) fn withdraw_cancelled(&mut self, is_waiting: impl Fn(ReplyKey) -> bool) {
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

    pub(super) fn prefetch(&mut self, world: &mut WorldState) {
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
                let paths: Vec<_> = paths
                    .into_iter()
                    .map(|path| path.into_std_path_buf())
                    .collect();
                file.attached_packages_anywhere(db)
                    .iter()
                    .filter_map(|name| {
                        let package = env.package_by_name(db, name.text(db).as_str())?;
                        let package = InstalledPackage::from_package(db, package).ok()?;
                        let job = HelpJob::new(package, paths.clone());
                        Some(QueuedJob::new(job, world, file.path(db).clone(), env))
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

    pub(super) fn prefetch_admission_received(&mut self) {
        self.prefetch_admission_pending = false;
    }

    pub(super) fn start(
        &mut self,
        workers: &HelpWorkers,
        client: Option<&Client>,
        world: &WorldState,
        prefetch: bool,
    ) -> Vec<Waiter> {
        let mut ready = Vec::new();
        while let Some(queued) = self.next_job(prefetch) {
            let (id, job) = match queued {
                QueuedRender::Demand(demand) => {
                    if demand.origins.first().is_some_and(|(queued, _)| {
                        workers.cache.get(queued.job.package()).is_some()
                    }) {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    }
                    let Some(job) = self.live_demand(
                        &demand.id,
                        demand.origins,
                        world,
                        &workers.cache,
                        &mut ready,
                    ) else {
                        ready.extend(self.take_waiters(&demand.id));
                        continue;
                    };
                    (demand.id, job)
                },
                QueuedRender::Prefetch(queued) => {
                    let id = queued.job.id();
                    if self.running.contains_key(&id) ||
                        !self.can_attempt(&id, &queued.job, false) ||
                        !queued.is_current_prefetch(world) ||
                        workers.cache.is_published(queued.job.package())
                    {
                        continue;
                    }
                    (id, queued.job)
                },
            };
            if workers.start(job.clone(), client) {
                self.running.insert(id, job);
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
    ) -> Option<HelpJob> {
        let mut candidates = Vec::new();
        for (queued, key) in origins {
            let current = match key {
                Some(key) => self.waiting.get(&key).is_some_and(|waiting| {
                    waiting.deadline > Instant::now() &&
                        match &waiting.waiter {
                            Waiter::Hover(_, params) => {
                                hover_job(cache, params, world).is_some_and(|job| job == queued.job)
                            },
                            Waiter::Resolve(..) => queued.is_current(world),
                        }
                }),
                None => queued.is_current(world),
            };
            if !current {
                if let Some(key) = key {
                    ready.extend(self.waiting.remove(&key).map(|waiting| waiting.waiter));
                }
            } else if self.can_attempt(id, &queued.job, true) {
                candidates.push((queued.job, key));
            }
        }
        // Lookup can read installed files. Check the deadline again after all lookups.
        candidates.into_iter().find_map(|(job, key)| {
            key.is_none_or(|key| {
                self.waiting
                    .get(&key)
                    .is_some_and(|waiting| waiting.deadline > Instant::now())
            })
            .then_some(job)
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

    pub(super) fn finish(&mut self, id: &HelpJobId, success: bool) -> Vec<Waiter> {
        if let Some(origin) = self.running.remove(id) {
            if success {
                self.failures.remove(id);
            } else {
                let failure = self
                    .failures
                    .entry(id.clone())
                    .or_default()
                    .entry(origin)
                    .or_insert(Failure {
                        attempts: 0,
                        retry_at: Instant::now(),
                    });
                failure.attempts += 1;
                failure.retry_at = Instant::now() + RETRY_DELAY;
            }
        }
        self.take_waiters(id)
    }

    fn take_waiters(&mut self, id: &HelpJobId) -> Vec<Waiter> {
        self.waiting
            .extract_if(|_, waiting| waiting.job == *id)
            .map(|(_, waiting)| waiting.waiter)
            .collect()
    }

    pub(super) fn remove_waiter(&mut self, key: ReplyKey) -> Option<Waiter> {
        let waiting = self.waiting.remove(&key)?;
        self.prune_demand();
        Some(waiting.waiter)
    }

    fn can_attempt(&self, id: &HelpJobId, job: &HelpJob, demand: bool) -> bool {
        self.failures
            .get(id)
            .and_then(|origins| origins.get(job))
            .is_none_or(|failure| {
                demand && failure.attempts < MAX_ATTEMPTS && Instant::now() >= failure.retry_at
            })
    }
}

/// Keeps admitted render tasks alive after the transport closes so R exits
/// before the cache removes its staging directory or the runtime shuts down.
#[derive(Debug)]
pub(super) struct HelpWorkers {
    cache: Arc<HelpCache>,
    r: PathBuf,
    connection: OnceLock<Connection>,
    tasks: Mutex<Option<JoinSet<()>>>,
}

#[derive(Debug)]
struct Connection {
    events: WeakUnboundedSender<Event<Oak>>,
    stopping: watch::Receiver<bool>,
}

impl HelpWorkers {
    pub(super) fn new(cache: Arc<HelpCache>, r: PathBuf) -> Self {
        Self {
            cache,
            r,
            connection: OnceLock::new(),
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    pub(super) fn connect(
        &self,
        events: &UnboundedSender<Event<Oak>>,
        stopping: watch::Receiver<bool>,
    ) {
        if self
            .connection
            .set(Connection {
                events: events.downgrade(),
                stopping,
            })
            .is_err()
        {
            log::warn!("Help workers already connected");
        }
    }

    pub(super) async fn shutdown(&self) {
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

    fn start(&self, job: HelpJob, client: Option<&Client>) -> bool {
        let Some(connection) = self.connection.get() else {
            return false;
        };
        let events = connection.events.clone();
        let cache = Arc::clone(&self.cache);
        let r = self.r.clone();
        let client = client.cloned();
        let stopping = connection.stopping.clone();
        let progress_stopping = stopping.clone();
        self.spawn(async move {
            let (finished, rendered) = oneshot::channel();
            let name = job.package().name().to_owned();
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

    pub(super) fn is_stopping(&self) -> bool {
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

fn post(events: &WeakUnboundedSender<Event<Oak>>, event: HelpEvent) -> bool {
    events
        .upgrade()
        .is_some_and(|events| events.send(Event::Host(event)).is_ok())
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
