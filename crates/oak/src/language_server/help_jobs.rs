//! Schedule owned render jobs on Tokio, without lending the world to a worker.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::FutureExt;
use oak_db::DbInputs;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::HelpJobId;
use oak_help::InstalledPackage;
use oak_ide::environment_library_paths;
use oak_lsp::handlers::ReplyId;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::main_loop::Event;
use oak_lsp::state::WorldState;
use salsa::plumbing::Revision;
use salsa::plumbing::current_revision;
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

const CONCURRENCY: usize = 2;
const MAX_WAITERS: usize = 256;
const MAX_DEMAND: usize = 128;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u8 = 2;
const PREFETCH_INTERVAL: Duration = Duration::from_millis(400);
const PROGRESS_DELAY: Duration = Duration::from_millis(500);
const PROGRESS_CREATE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(super) enum HelpEvent {
    Demand(HelpJob, Option<Box<Waiter>>, Instant),
    Finished(HelpJobId, bool),
    Timeout(ReplyKey),
    Prefetch(oneshot::Sender<()>),
}

#[derive(Debug)]
pub(super) enum Waiter {
    Hover(ReplyId<Option<Hover>>, HoverParams),
    Resolve(ReplyId<CompletionItem>, Box<CompletionItem>, ResolveData),
}

impl Waiter {
    fn key(&self) -> ReplyKey {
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
    _timer: Timer,
}

#[derive(Debug)]
struct Timer(JoinHandle<()>);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// All scheduling decisions are serial, on the LSP main loop.
#[derive(Debug, Default)]
pub(super) struct HelpSchedule {
    demand: VecDeque<(HelpJobId, HelpJob)>,
    prefetch: VecDeque<HelpJob>,
    prefetched_revision: Option<Revision>,
    running: HashSet<HelpJobId>,
    waiting: HashMap<ReplyKey, Waiting>,
    failures: HashMap<HelpJobId, Failure>,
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
        job: HelpJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> Option<Waiter> {
        let id = job.id();
        if workers.cache.get(job.package()).is_some() ||
            !self.can_attempt(&id, true) ||
            (waiter.is_some() &&
                (deadline <= Instant::now() || self.waiting.len() == MAX_WAITERS))
        {
            return waiter;
        }
        if !self.queue_demand(&id, job) {
            return waiter;
        }
        if let Some(waiter) = waiter {
            let key = waiter.key();
            let Some(events) = workers.events.get().cloned() else {
                return Some(waiter);
            };
            let timer = tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                post(&events, HelpEvent::Timeout(key));
            });
            self.waiting.insert(key, Waiting {
                job: id,
                waiter,
                _timer: Timer(timer),
            });
        }
        None
    }

    fn queue_demand(&mut self, id: &HelpJobId, job: HelpJob) -> bool {
        if self.running.contains(id) || self.demand.iter().any(|(queued, _)| queued == id) {
            return true;
        }
        if self.demand.len() == MAX_DEMAND {
            return false;
        }
        self.demand.push_back((id.clone(), job));
        true
    }

    pub(super) fn prefetch(&mut self, world: &mut WorldState) {
        let revision = current_revision(world.db());
        if self.prefetched_revision == Some(revision) {
            return;
        }
        // Arc-free file IDs from the write-side editor registry. In
        // particular, a closed workspace script is not a prefetch source.
        let files = world.db_mut().editor_buffer_files();
        let db = world.db();
        let mut seen = HashSet::new();
        self.prefetch.clear();
        for file in files {
            let env = file.environment(db);
            let Some(paths) = environment_library_paths(db, env) else {
                continue;
            };
            let paths: Vec<_> = paths
                .into_iter()
                .map(|path| path.into_std_path_buf())
                .collect();
            for name in file.attached_packages_anywhere(db) {
                let Some(package) = env.package_by_name(db, name.text(db).as_str()) else {
                    continue;
                };
                let Ok(package) = InstalledPackage::from_package(db, package) else {
                    continue;
                };
                let job = HelpJob::new(package, paths.clone());
                if seen.insert(job.id()) {
                    self.prefetch.push_back(job);
                }
            }
        }
        self.prefetched_revision = Some(revision);
    }

    pub(super) fn start(
        &mut self,
        workers: &HelpWorkers,
        client: &Client,
        world: &WorldState,
        prefetch: bool,
    ) -> Vec<Waiter> {
        let mut ready = Vec::new();
        while let Some((id, job, demand)) = self.next_job(prefetch) {
            if self.running.contains(&id) {
                continue;
            }
            // A different process could have populated this build while it
            // waited. An evicted library must not start another render either.
            let db = world.db();
            let live = db.library_roots().roots(db).iter().any(|root| {
                root.path(db)
                    .as_path()
                    .is_some_and(|path| path.as_std_path() == job.package().library())
            });
            if !live || !self.can_attempt(&id, demand) || workers.cache.get(job.package()).is_some()
            {
                ready.extend(self.take_waiters(&id));
                continue;
            }
            if workers.start(job, client) {
                self.running.insert(id);
            } else {
                ready.extend(self.take_waiters(&id));
            }
        }
        ready
    }

    fn next_job(&mut self, prefetch: bool) -> Option<(HelpJobId, HelpJob, bool)> {
        if self.running.len() >= CONCURRENCY {
            return None;
        }
        if let Some((id, job)) = self.demand.pop_front() {
            return Some((id, job, true));
        }
        if prefetch && let Some(job) = self.prefetch.pop_front() {
            return Some((job.id(), job, false));
        }
        None
    }

    pub(super) fn finish(&mut self, id: &HelpJobId, success: bool) -> Vec<Waiter> {
        if self.running.remove(id) {
            if success {
                self.failures.remove(id);
            } else {
                let attempts = self
                    .failures
                    .get(id)
                    .map_or(1, |failure| failure.attempts + 1);
                self.failures.insert(id.clone(), Failure {
                    attempts,
                    retry_at: Instant::now() + RETRY_DELAY,
                });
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
        self.waiting.remove(&key).map(|waiting| waiting.waiter)
    }

    fn can_attempt(&self, id: &HelpJobId, demand: bool) -> bool {
        self.failures.get(id).is_none_or(|failure| {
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
    events: OnceLock<WeakUnboundedSender<Event<Oak>>>,
    stopping: watch::Sender<()>,
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl HelpWorkers {
    pub(super) fn new(cache: Arc<HelpCache>, r: PathBuf) -> Self {
        Self {
            cache,
            r,
            events: OnceLock::new(),
            stopping: watch::channel(()).0,
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    pub(super) fn connect(&self, events: &UnboundedSender<Event<Oak>>) {
        let events = events.downgrade();
        if self.events.set(events.clone()).is_err() {
            log::warn!("Help workers already connected");
            return;
        }
        let mut stopping = self.stopping.subscribe();
        self.spawn(async move {
            // The shared loop doesn't notify hosts of opens, closes or library
            // resolution. Reconcile at most once per interval, only if the
            // revision changed. The acknowledgement prevents a tick backlog.
            let prefetch = async {
                loop {
                    tokio::time::sleep(PREFETCH_INTERVAL).await;
                    let (ack, done) = oneshot::channel();
                    if !post(&events, HelpEvent::Prefetch(ack)) {
                        break;
                    }
                    if done.await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! { _ = stopping.changed() => {}, _ = prefetch => {} }
        });
    }

    pub(super) async fn shutdown(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.stopping.send_replace(());
        if let Some(mut tasks) = tasks {
            while let Some(result) = tasks.join_next().await {
                if let Err(err) = result {
                    log::error!("Help task failed: {err:?}");
                }
            }
        }
    }

    fn start(&self, job: HelpJob, client: &Client) -> bool {
        let Some(events) = self.events.get().cloned() else {
            return false;
        };
        let cache = Arc::clone(&self.cache);
        let r = self.r.clone();
        let client = client.clone();
        let stopping = self.stopping.subscribe();
        self.spawn(async move {
            let (finished, rendered) = oneshot::channel();
            let name = job.package().name().to_owned();
            let render = async {
                let success = match AssertUnwindSafe(cache.render_async(&r, &job))
                    .catch_unwind()
                    .await
                {
                    Ok(Ok(cached)) => cached,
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
            tokio::join!(render, report_progress(client, &name, rendered, stopping));
        })
    }

    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return false;
        };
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
    mut stopping: watch::Receiver<()>,
) {
    tokio::select! {
        biased;
        _ = &mut rendered => return,
        _ = stopping.changed() => return,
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
    let creation = tokio::time::timeout(PROGRESS_CREATE_TIMEOUT, create).await;
    if matches!(creation, Ok(Err(_))) {
        // Older clients can reject progress requests. Help does not depend on them.
        return;
    }
    if creation.is_ok() {
        client
            .send_notification::<Progress>(ProgressParams {
                token: token.clone(),
                value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(
                    WorkDoneProgressBegin {
                        title: format!("Rendering help for {name}"),
                        cancellable: Some(false),
                        message: None,
                        percentage: None,
                    },
                )),
            })
            .await;
        tokio::select! { _ = rendered => {}, _ = stopping.changed() => {} }
    }
    // Even a late create acknowledgement must not leave a token behind.
    client
        .send_notification::<Progress>(ProgressParams {
            token,
            value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(WorkDoneProgressEnd {
                message: None,
            })),
        })
        .await;
}
