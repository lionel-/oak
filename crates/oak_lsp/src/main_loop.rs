//
// main_loop.rs
//
// Copyright (C) 2024 Posit Software, PBC. All rights reserved.
//
//

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::future::Future;
use std::mem::discriminant;
use std::mem::Discriminant;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::RwLock;
use std::thread::Builder as ThreadBuilder;
use std::time::Duration;

use aether_path::FilePath;
use anyhow::anyhow;
use oak_cache::cache_dir;
use oak_db::OakDatabase;
use oak_db::Package;
use oak_db::Root;
use oak_db::SourceDb;
use oak_scan::CacheExclusion;
use oak_scan::DbScan;
use oak_scan::ScanCompleted;
use oak_scan::ScanRequest;
use oak_scan::ScanScheduler;
use oak_scan::SuppliedFacts;
use stdext::panic::spawn_task_on;
use stdext::panic::spawn_thread;
use stdext::result::ResultExt;
use tokio::runtime::Handle;
use tokio::sync::mpsc::unbounded_channel as tokio_unbounded_channel;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tower_lsp_server::jsonrpc;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::request;
use tower_lsp_server::ls_types::Diagnostic;
use tower_lsp_server::ls_types::MessageType;
use tower_lsp_server::ls_types::ShowMessageRequestParams;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::Client;

use super::backend::RequestResponse;
use crate::analysis::catch_cancellation;
use crate::analysis::warm_package_names;
use crate::analysis::AnalysisPool;
use crate::analysis::DiagnosticsMetrics;
use crate::analysis::DiagnosticsReady;
use crate::analysis::DiagnosticsState;
#[cfg(any(test, feature = "testing"))]
use crate::analysis::PoolMetrics;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::backend::LspRequest;
use crate::backend::LspResponse;
use crate::backend::LspResult;
use crate::capabilities::Capabilities;
use crate::config::OAK_SOURCE_FETCHING_ENABLED_ENV_VAR;
use crate::connection::ConnectionTasks;
use crate::environments::unresolved_database;
use crate::environments::EnvironmentCompleted;
use crate::environments::EnvironmentScheduler;
use crate::environments::RExecutable;
use crate::handlers;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostEventSender;
use crate::handlers::RequestContext;
use crate::handlers::SettledContext;
use crate::io_pool::EventSender;
use crate::io_pool::IoPool;
use crate::panic;
use crate::panic::Recovery;
use crate::pending::Answer;
use crate::pending::PendingIds;
use crate::pending::PendingReplies;
use crate::pending::PendingResponses;
use crate::pending::ReplyKey;
use crate::sidecar::OakSidecarHandler;
use crate::sidecar::SidecarCompleted;
use crate::sidecar::SidecarHandler;
use crate::sidecar::SidecarScheduler;
use crate::sources::source_fetching_disabled_by_ci;
use crate::sources::OakSourceHandler;
use crate::sources::SourceCompleted;
use crate::sources::SourceHandler;
use crate::sources::SourceOrigin;
use crate::sources::SourceResponse;
use crate::sources::SourceScheduler;
use crate::state::WorldState;
use crate::state_handlers;
use crate::state_handlers::LibraryWatcherRegistration;
use crate::traits::url::UriExt;
use crate::watchdog::Watchdog;

pub type TokioUnboundedSender<T> = tokio::sync::mpsc::UnboundedSender<T>;
pub(crate) type TokioUnboundedReceiver<T> = tokio::sync::mpsc::UnboundedReceiver<T>;

/// The global instance of the auxiliary event channel, used for sending log messages or
/// spawning threads from free functions. Since this is an unbounded channel, sending a
/// log message is not async nor blocking. Tokio senders are Send and Sync so this global
/// variable can be safely shared across threads.
///
/// LSP sessions can be restarted or reconnected at any time, which is why this is an
/// `RwLock`, but we expect that to be very rare. Read locking is not expected to be
/// contentious.
///
/// Note that in case of duplicate LSP sessions (see
/// https://github.com/posit-dev/ark/issues/622 and
/// https://github.com/posit-dev/positron/issues/5321), it's possible for older
/// LSPs to send log messages and tasks to the newer LSPs. Diagnostics belong to
/// one session, so they go through that session's [`DiagnosticsPublisher`]
/// instead.
static AUXILIARY_EVENT_TX: RwLock<Option<TokioUnboundedSender<AuxiliaryEvent>>> = RwLock::new(None);

/// State shared across one LSP service.
#[derive(Debug)]
pub(crate) struct LspServiceContext {
    crashed: AtomicBool,
    background_panic_reported: AtomicBool,
}

impl LspServiceContext {
    pub(crate) fn new() -> Self {
        Self {
            crashed: AtomicBool::new(false),
            background_panic_reported: AtomicBool::new(false),
        }
    }

    pub(crate) fn has_crashed(&self) -> bool {
        self.crashed.load(Ordering::Acquire)
    }

    pub(crate) fn set_crashed(&self) {
        self.crashed.store(true, Ordering::Release);
    }

    pub(crate) fn report_background_panic(&self) {
        if self.background_panic_reported.swap(true, Ordering::AcqRel) {
            return;
        }

        report_background_panic();
    }
}

#[derive(Debug)]
#[expect(clippy::large_enum_variant)]
pub enum Event<H: Handlers> {
    Lsp(LspMessage<H>),
    /// An event the host posts, handled by [`Handlers::event()`].
    Host(H::Event),
    CancelPendingReply(ReplyKey),
    /// Reject a reply after its host has received the waiter event.
    RejectPendingReply(ReplyKey, TokioUnboundedSender<RequestResponse<H>>),
    ShutdownPendingReplies,
    /// A result of the core's background work, sent through [`CoreSender`].
    Core(CoreEvent),
    #[cfg(feature = "testing")]
    TestPanicMainLoop,
}

impl<H: Handlers> Event<H> {
    /// Label for the `handle_event` tracing span. Coarse on purpose: LSP
    /// handlers are instrumented and name themselves as child spans, and the
    /// variants' payloads can carry document contents.
    fn kind(&self) -> &'static str {
        match self {
            Event::Lsp(_) => "lsp",
            Event::Host(_) => "host",
            Event::CancelPendingReply(_) => "cancel_pending_reply",
            Event::RejectPendingReply(..) => "reject_pending_reply",
            Event::ShutdownPendingReplies => "shutdown_pending_replies",
            Event::Core(event) => event.kind(),
            #[cfg(feature = "testing")]
            Event::TestPanicMainLoop => "test_panic_main_loop",
        }
    }
}

/// Results that scans, source fetches, sidecar batches, environment
/// resolutions and diagnostics tasks send back to the main loop.
#[derive(Debug)]
pub enum CoreEvent {
    OakScanCompleted(ScanCompleted),
    OakScanFailed(Root),
    SourceCompleted(SourceCompleted),
    SidecarCompleted(SidecarCompleted),
    EnvironmentResolved(EnvironmentCompleted),
    DiagnosticsReady(DiagnosticsReady),
    /// [`oak_db::package_fetch_demand()`] was evaluated on the analysis pool at
    /// this Salsa revision.
    FetchDemandReady(salsa::plumbing::Revision),
    /// The evaluation requested at this Salsa revision ended without a result:
    /// cancelled or panicked.
    FetchDemandFailed(salsa::plumbing::Revision),
}

impl CoreEvent {
    fn kind(&self) -> &'static str {
        match self {
            CoreEvent::OakScanCompleted(_) => "oak_scan_completed",
            CoreEvent::OakScanFailed(_) => "oak_scan_failed",
            CoreEvent::SourceCompleted(_) => "source_completed",
            CoreEvent::SidecarCompleted(_) => "sidecar_completed",
            CoreEvent::EnvironmentResolved(_) => "environment_resolved",
            CoreEvent::DiagnosticsReady(_) => "diagnostics_ready",
            CoreEvent::FetchDemandReady(_) => "fetch_demand_ready",
            CoreEvent::FetchDemandFailed(_) => "fetch_demand_failed",
        }
    }
}

/// Sends [`CoreEvent`]s into the main loop's `Event<H>` channel without naming
/// `H`, so the schedulers and state handlers that only report core results
/// don't carry a `Handlers` bound.
///
/// Wraps the existing channel rather than opening a second one for core
/// events. With two channels the main loop would have to choose which to read
/// first, and core results would no longer arrive in send order relative to
/// LSP messages and host events.
#[derive(Clone)]
pub(crate) struct CoreSender {
    send: Arc<dyn Fn(CoreEvent) + Send + Sync>,
}

impl CoreSender {
    pub(crate) fn new<H: Handlers>(events_tx: TokioUnboundedSender<Event<H>>) -> Self {
        Self {
            send: Arc::new(move |event| {
                events_tx.send(Event::Core(event)).log_err();
            }),
        }
    }

    /// Send `event` to the main loop. A send fails only once the main loop has
    /// shut down, when no scheduler remains to act on the event, so the
    /// failure is only logged.
    pub(crate) fn send(&self, event: CoreEvent) {
        (self.send)(event);
    }
}

impl EventSender<CoreEvent> for CoreSender {
    fn send_event(&self, event: CoreEvent) {
        self.send(event);
    }
}

#[derive(Debug)]
pub enum AuxiliaryEvent {
    Log(lsp_types::MessageType, String),
    ShowMessage(lsp_types::MessageType, String),
    PublishDiagnostics(DiagnosticsPublication),
    ReportBackgroundPanic,
    Shutdown,
    #[cfg(feature = "testing")]
    TestPanic,
}

/// Global state for the main loop
///
/// This is a singleton that fully owns the source of truth for `WorldState`
/// which contains the inputs of all LSP methods. The `main_loop()` method is
/// the heart of the LSP. The tower-lsp backend and the host communicate with
/// the main loop through the `Event` channel that is passed on construction.
/// The host answers requests and handles its own events through `H`.
pub struct GlobalState<H: Handlers> {
    /// The connection's tasks and stop signal. When tests drive the loop
    /// without a connection, this is `None`, context methods report no stop
    /// signal, and `EventContext::try_spawn()` refuses tasks.
    pub(crate) connection: Option<Arc<ConnectionTasks>>,
    /// The global world state containing all inputs for LSP analysis lives
    /// here. The dispatcher provides refs, exclusive refs, or snapshots to
    /// handlers.
    world: WorldState,

    /// The non-cloneable, per-session LSP state. Only used in exclusive ref
    /// handlers.
    lsp_state: LspState,

    /// The host's request and event handlers.
    handlers: H,

    /// LSP client shared with tower-lsp and the log loop
    client: Client,

    /// Request handlers whose panic has already been reported to the user.
    reported_request_panics: HashSet<RequestKind<H>>,
    pending_responses: PendingResponses<H>,
    host_watcher_globs: Vec<String>,
    host_events: HostEventSender<H::Event>,

    /// Event channels for the main loop. The tower-lsp methods forward
    /// notifications and requests here via `Event::Lsp`. The host posts its
    /// events via `Event::Host`, and background jobs send their results back
    /// via `Event::Core` through `core_tx`, which wraps `events_tx`.
    events_tx: TokioUnboundedSender<Event<H>>,
    events_rx: TokioUnboundedReceiver<Event<H>>,
    core_tx: CoreSender,

    /// Sends this session's diagnostics, and the messages it shows, to its
    /// own auxiliary loop, and so to its own client. A session still tearing down after a reconnect keeps
    /// publishing here rather than through the process-global sender, which
    /// by then belongs to the next session.
    diagnostics_publisher: DiagnosticsPublisher,

    /// The receiving end of `diagnostics_publisher`'s channel, taken by
    /// [`Self::install_auxiliary()`].
    auxiliary_rx: Option<TokioUnboundedReceiver<AuxiliaryEvent>>,

    /// Diagnostics need a refresh whenever the current oak revision differs.
    last_refreshed_revision: salsa::plumbing::Revision,

    /// Preserved across intervening writes so a steady backlog cannot reset
    /// the refresh deadline.
    refresh_deferred_since: Option<std::time::Instant>,
}

/// Refresh diagnostics after this delay even if more events are queued.
/// The check runs between event handlers, so a long-running handler can delay
/// the refresh further. This does not bound diagnostics completion time.
const MAX_REFRESH_DELAY: Duration = Duration::from_millis(50);

/// Owns the running LSP loops. Dropping it shuts them down.
///
/// - The auxiliary loop is a runtime task, aborted when `_aux_loop` drops.
/// - The main loop runs on its own thread. Dropping `_main_shutdown_tx` closes
///   the channel the loop selects on, so it breaks, drops the owned
///   `GlobalState`, and the thread exits. We hold the thread's handle but don't
///   join it on drop (it winds down on its own), so dropping never blocks the
///   caller.
#[derive(Debug)]
pub(crate) struct LoopHandles {
    _main_loop: std::thread::JoinHandle<()>,
    _main_shutdown_tx: oneshot::Sender<()>,
    _aux_loop: tokio::task::JoinSet<()>,
}

/// Workers on [`LspState::source_pool`]. We never have more than this many
/// package downloads in flight.
pub(crate) const SOURCE_POOL_THREADS: usize = 2;

/// Non-cloneable, per-session state mutated only by exclusive handlers.
/// Sits alongside [`WorldState`], which the main loop owns. State that can't
/// travel with a snapshot lives here instead.
pub struct LspState {
    /// Capabilities negotiated with the client
    pub(crate) capabilities: Capabilities,

    /// Coordinator for asynchronous workspace scans. Mutated only from
    /// main-loop handlers. Must be out of [`WorldState`] because the scheduler
    /// is not clonable.
    pub(crate) oak_scheduler: ScanScheduler,

    /// Scheduler of [crate::sources::SourceRequest]s. Scheduling and source
    /// consumption all happen from the main loop.
    pub(crate) source_scheduler: SourceScheduler,

    /// Sidecar scheduling and response handling stay on the main loop.
    pub sidecar_scheduler: SidecarScheduler,

    /// Keeps resolution policy and result application on the main loop. The
    /// background jobs hold no database handle.
    pub(crate) environment_scheduler: EnvironmentScheduler,

    /// The client's registration of the library watchers, replaced when the
    /// merged library list changes.
    pub(crate) library_watchers: LibraryWatcherRegistration,

    /// Threads running diagnostics and index warmup. The only executor a db
    /// snapshot is allowed on, see [`crate::analysis`].
    pub(crate) analysis_pool: AnalysisPool,

    /// Per-file generation bookkeeping the main loop uses to drop a
    /// diagnostics result superseded by a newer refresh. See
    /// [`crate::analysis::DiagnosticsState`].
    pub(crate) diagnostics: DiagnosticsState,

    /// Session counters for diagnostics scheduling, separate so observability
    /// cannot affect the main loop's idle check.
    pub(crate) diagnostics_metrics: DiagnosticsMetrics,

    /// Threads running workspace scans.
    pub(crate) scan_pool: IoPool,

    /// Threads running package source fetches. Separate from [`Self::scan_pool`]
    /// so a startup scan never queues behind a download.
    pub(crate) source_pool: IoPool,

    /// Thread running the sidecar job. Separate from [`Self::source_pool`] so
    /// the job never queues behind a download.
    pub(crate) sidecar_pool: IoPool,

    /// Runs R startups with [`crate::environments::RESOLUTION_TIMEOUT`],
    /// then lists their libraries. Separate from [`Self::scan_pool`] so scans
    /// do not queue behind R startup, and from [`Self::source_pool`] so
    /// resolution does not queue behind downloads that depend on its results.
    pub(crate) environment_pool: IoPool,

    /// Detects a tick that arms and never disarms, usually a write parked
    /// behind a background task that can't drop its db snapshot. See
    /// [`crate::watchdog`].
    pub(crate) watchdog: Watchdog,

    /// State shared with the backend, main loop, and background pools.
    service_context: Arc<LspServiceContext>,
}

impl LspState {
    /// No scheduler has a handler or resolver, so no source fetch or sidecar
    /// job runs and no R subprocess starts until
    /// [`Self::with_source_scheduler()`], [`Self::with_sidecar_scheduler()`]
    /// or [`Self::with_environment_scheduler()`] installs one. The default
    /// environment scheduler still accepts jobs: it marks environments pending
    /// and records [`NoRExecutable`](oak_db::EnvironmentFailureKind::NoRExecutable)
    /// failures, or lists host-supplied default paths.
    #[expect(
        clippy::new_without_default,
        reason = "`new()` spawns the analysis and I/O pool threads"
    )]
    pub fn new() -> Self {
        let service_context = Arc::new(LspServiceContext::new());

        Self {
            capabilities: Capabilities::default(),
            oak_scheduler: scan_scheduler(),
            source_scheduler: SourceScheduler::new(None),
            sidecar_scheduler: SidecarScheduler::new(None),
            environment_scheduler: EnvironmentScheduler::new(RExecutable::NotFound),
            library_watchers: LibraryWatcherRegistration::default(),
            analysis_pool: AnalysisPool::new(Arc::clone(&service_context)),
            diagnostics: DiagnosticsState::default(),
            diagnostics_metrics: DiagnosticsMetrics::default(),
            // Stack size: `ScanRequest::run()` walks the filesystem with
            // `ignore::Walk` and `WalkDir`, both iterative, and parses
            // DESCRIPTION line by line.
            scan_pool: IoPool::new(
                "oak-scan",
                1,
                stdext::SMALL_STACK_SIZE,
                Arc::clone(&service_context),
            ),
            // Full stack because a fetch runs a rustls handshake, zstd and tar
            // decoding, and an R subprocess.
            source_pool: IoPool::new(
                "oak-source",
                SOURCE_POOL_THREADS,
                stdext::DEFAULT_STACK_SIZE,
                Arc::clone(&service_context),
            ),
            sidecar_pool: IoPool::new(
                "oak-sidecar",
                1,
                stdext::DEFAULT_STACK_SIZE,
                Arc::clone(&service_context),
            ),
            // A small stack suffices for waiting on R and listing direct library
            // entries with the iterative `WalkDir` walker.
            environment_pool: IoPool::new(
                "oak-env",
                1,
                stdext::SMALL_STACK_SIZE,
                Arc::clone(&service_context),
            ),
            watchdog: Watchdog::new(),
            service_context,
        }
    }

    pub fn with_source_scheduler(mut self, source_scheduler: SourceScheduler) -> Self {
        self.source_scheduler = source_scheduler;
        self
    }

    pub fn with_sidecar_scheduler(mut self, sidecar_scheduler: SidecarScheduler) -> Self {
        self.sidecar_scheduler = sidecar_scheduler;
        self
    }

    pub fn with_environment_scheduler(
        mut self,
        environment_scheduler: EnvironmentScheduler,
    ) -> Self {
        self.environment_scheduler = environment_scheduler;
        self
    }

    /// Task counts of the analysis pool, for tests that check which background
    /// work a host or the core queued.
    #[cfg(any(test, feature = "testing"))]
    pub fn analysis_metrics(&self) -> PoolMetrics {
        self.analysis_pool.metrics()
    }
}

/// State for the auxiliary loop
///
/// The auxiliary loop handles latency-sensitive events such as log messages. A
/// main loop tick might takes many milliseconds and might have a lot of events
/// in queue, so it's not appropriate for events that need immediate handling.
///
/// The auxiliary loop currently handles:
/// - Log messages.
/// - Diagnostics publication.
/// - Background task panic reports.
/// - Messages shown to the user, such as R version pin warnings.
struct AuxiliaryState {
    client: Client,
    background_guidance: &'static str,
    /// Last non-empty diagnostics published per file. A refresh re-runs every
    /// open file, but most runs produce the same result, so we skip the publish
    /// when it matches what the client already has.
    published_diagnostics: HashMap<FilePath, Vec<Diagnostic>>,
}

impl<H: Handlers> GlobalState<H> {
    /// Create a new global state
    ///
    /// # Arguments
    ///
    /// * `handlers` supplies the host's request and event handlers.
    /// * `client`: The tower-lsp client shared with the tower-lsp backend
    ///   and auxiliary loop.
    /// * `r_executable` is the server's R, as described in [`RExecutable`].
    ///   Without it, source fetching and sidecar jobs are disabled. With it,
    ///   each environment resolves its libraries with the server's R or, when
    ///   its project pins an R version, a matching installation (see
    ///   [`EnvironmentScheduler`]). Source and sidecar jobs for a package run
    ///   the build its home environment resolved with.
    pub(crate) fn new(handlers: H, client: Client, r_executable: RExecutable) -> Self {
        let has_r = r_executable.path().is_some();
        let source_handler = has_r.then(source_handler).flatten();
        let sidecar_handler = has_r.then(sidecar_handler).flatten();

        Self::from_parts(
            handlers,
            client,
            WorldState::new(unresolved_database()),
            LspState::new()
                .with_source_scheduler(SourceScheduler::new(source_handler))
                .with_sidecar_scheduler(SidecarScheduler::new(sidecar_handler))
                .with_environment_scheduler(EnvironmentScheduler::new(r_executable)),
        )
    }

    /// Assemble preconfigured [`WorldState`] and [`LspState`] values so tests
    /// can supply their own database, source handler, and environment resolver.
    ///
    /// Initializes [`oak_db::PackageJobs`] from the schedulers so
    /// [`Package::is_pending()`] can report outstanding work before any
    /// jobs are queued.
    pub fn from_parts(
        handlers: H,
        client: Client,
        mut world: WorldState,
        mut lsp_state: LspState,
    ) -> Self {
        let fetching_enabled = world.config.oak.source_fetching_enabled;
        let db = world.inputs_mut();
        lsp_state
            .source_scheduler
            .set_fetching_enabled(db, fetching_enabled);
        db.set_facts_may_be_computed(lsp_state.sidecar_scheduler.has_handler());
        lsp_state
            .oak_scheduler
            .set_index_workspace_rd(H::HOST_PROFILE.index_workspace_rd);

        // Transmission channel for the main loop events. Shared with the
        // tower-lsp backend and the host.
        let (events_tx, events_rx) = tokio_unbounded_channel::<Event<H>>();
        let core_tx = CoreSender::new(events_tx.clone());
        let host_events = HostEventSender::new(events_tx.clone());
        let host_watcher_globs = handlers.watcher_globs();
        let last_refreshed_revision = world.revision();
        let (auxiliary_tx, auxiliary_rx) = tokio_unbounded_channel::<AuxiliaryEvent>();

        Self {
            connection: None,
            world,
            lsp_state,
            handlers,
            client,
            reported_request_panics: HashSet::new(),
            pending_responses: PendingResponses::default(),
            host_watcher_globs,
            host_events,
            events_tx,
            events_rx,
            core_tx,
            diagnostics_publisher: DiagnosticsPublisher::new(auxiliary_tx),
            auxiliary_rx: Some(auxiliary_rx),
            last_refreshed_revision,
            refresh_deferred_since: None,
        }
    }

    /// Make this session's auxiliary channel the process-global one, so logs
    /// and panic reports from free functions reach this session's client, and
    /// return its receiver. Returns `None` if the receiver was already taken.
    ///
    /// Diagnostics don't depend on the global: they go through
    /// `diagnostics_publisher`, which keeps this session's channel even after
    /// a later session replaces the global.
    pub(crate) fn install_auxiliary(&mut self) -> Option<TokioUnboundedReceiver<AuxiliaryEvent>> {
        let auxiliary_rx = self.auxiliary_rx.take()?;
        register_auxiliary_tx(self.diagnostics_publisher.tx.clone());
        Some(auxiliary_rx)
    }

    /// Show `message` through this session's auxiliary loop, so the main loop
    /// doesn't wait on the client. Warns and drops the message if that loop
    /// has stopped.
    fn show_message(&self, typ: MessageType, message: String) {
        let event = AuxiliaryEvent::ShowMessage(typ, message);
        if let Err(err) = self.diagnostics_publisher.tx.send(event) {
            log::warn!("LSP is shut down, can't show a message:\n{err:?}");
        }
    }

    /// Get `Event` transmission channel
    pub(crate) fn events_tx(&self) -> TokioUnboundedSender<Event<H>> {
        self.events_tx.clone()
    }

    pub(crate) fn service_context(&self) -> &Arc<LspServiceContext> {
        &self.lsp_state.service_context
    }

    /// Start the main and auxiliary loops.
    ///
    /// The returned [`LoopHandles`] owns everything the loops need. Drop it to
    /// shut the loops down and release the owned state.
    pub(crate) fn start(mut self, server_shutdown_tx: Sender<()>) -> LoopHandles {
        let mut aux = tokio::task::JoinSet::<()>::new();

        // The main loop can log on its first tick, so install the auxiliary
        // channel before starting it.
        match self.install_auxiliary() {
            Some(auxiliary_event_rx) => {
                let aux_state =
                    AuxiliaryState::new(self.client.clone(), H::HOST_PROFILE.background);
                // `AuxiliaryState::start()` recovers each event's panic and keeps
                // looping, so this handler sees only a panic outside an event.
                // `log::error!()` because `crate::log_error!()` queues an event
                // on the loop that just ended.
                spawn_task_on(
                    &mut aux,
                    &Handle::current(),
                    aux_state.start(auxiliary_event_rx),
                    |message| log::error!("Panic in the auxiliary loop: {message}"),
                );
            },
            None => log::error!("The auxiliary receiver was taken before `start()`"),
        }

        // Since the main loop owns the Salsa DB and writes to it, we run on its
        // own thread instead of a Tokio worker. Salsa writes are potentially
        // blocking until the writer gains exclusive access. If background tasks
        // holding clones of the DB are stuck on the same thread as the main
        // loop, the LSP deadlocks. This can be avoided by wrapping writes in
        // `block_in_place()` but the safer structure is to have it run on an OS
        // thread that we're in control of.
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let handle = Handle::current();
        let client = self.client.clone();
        let service_context = Arc::clone(&self.lsp_state.service_context);

        let body = {
            let server_shutdown_tx = server_shutdown_tx.clone();
            let handle = handle.clone();
            let service_context = Arc::clone(&service_context);
            move || {
                handle.block_on(self.main_loop(shutdown_rx, server_shutdown_tx, service_context))
            }
        };

        // Handle panics that bypass `handle_event()`'s recovery boundary.
        let on_panic = move |message| {
            service_context.set_crashed();

            // Logging and the crash report go through the client, which can
            // panic. Caught here rather than by `spawn_thread()` so the
            // shutdown signal below is still sent.
            let report = panic::catch_unwind(Recovery::Always, || {
                crate::log_error!("Panic in the main loop: {message}");
                handle.block_on(report_crash(&client, H::HOST_PROFILE.fatal))
            });
            if let Err(message) = report {
                log::error!("Panic while reporting an LSP crash: {message}");
            }

            // The runtime may be shutting down, so don't wait for channel capacity.
            server_shutdown_tx.try_send(()).log_err();
        };

        // Without the main loop the server can't answer any request.
        let builder = ThreadBuilder::new().name(String::from("oak-main-loop"));
        let main_loop = match spawn_thread(builder, body, on_panic) {
            Ok(main_loop) => main_loop,
            Err(err) => panic!("Can't start the main loop: {err:?}"),
        };

        LoopHandles {
            _main_shutdown_tx: shutdown_tx,
            _aux_loop: aux,
            _main_loop: main_loop,
        }
    }

    /// Run main loop
    ///
    /// This takes ownership of all global state and handles one by one LSP
    /// requests, notifications, and other internal events.
    async fn main_loop(
        mut self,
        mut shutdown_rx: oneshot::Receiver<()>,
        server_shutdown_tx: Sender<()>,
        service_context: Arc<LspServiceContext>,
    ) {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    crate::log_info!("Main loop stopping: handle dropped");
                    break;
                },
                event = self.events_rx.recv() => {
                    let Some(event) = event else {
                        crate::log_info!("Main loop stopping: event channel closed");
                        break;
                    };

                    #[cfg(feature = "testing")]
                    if matches!(event, Event::TestPanicMainLoop) {
                        panic!("Test panic outside the event recovery boundary");
                    }

                    match self.handle_event_in_boundary(event).await {
                        Ok((Ok(()), _span)) => {},
                        Ok((Err(err), _span)) => crate::log_error!("Failure while handling event:\n{err:?}"),
                        Err(payload) => match classify_event_unwind(payload) {
                            // `handle_event()` absorbs cancellation from handlers.
                            EventUnwind::Cancelled => {},
                            EventUnwind::Panicked(payload) => {
                                // Report through the client without consulting the host or world
                                // state. The handler may have left either partially updated.
                                let message = panic::message(&payload);
                                crate::log_error!("Panic while handling event: {message}");
                                service_context.set_crashed();
                                for (_, tx) in self.pending_responses.shutdown() {
                                    send_response(tx, Err(jsonrpc::Error::request_cancelled().into()));
                                }
                                report_crash(&self.client, H::HOST_PROFILE.fatal).await;
                                let _ = server_shutdown_tx.send(()).await;
                                break;
                            },
                        },
                    }
                }
            }
        }
    }

    /// Pull the next event off the channel. Only the harness session and test
    /// pumps use this; the running loop selects on the channel directly so it
    /// can also watch for shutdown.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn next_event(&mut self) -> Event<H> {
        self.events_rx.recv().await.unwrap()
    }

    /// Keep event handling and its deferred refresh inside the same recovery
    /// boundary in production and the harness. Callers decide whether a panic
    /// shuts down the LSP or fails a test.
    async fn handle_event_in_boundary(
        &mut self,
        event: Event<H>,
    ) -> Result<(anyhow::Result<()>, DispatchTiming), panic::PanicPayload> {
        panic::catch_unwind_async_payload(Recovery::Always, self.handle_event(event)).await
    }

    /// The `handle_event` span groups one main-loop tick for profiling, labelled
    /// with [`Event::kind()`]. Its children are the instrumented handler and,
    /// when a refresh fires, `refresh_if_due`. The span minus that refresh is
    /// the tick time outside the refresh: dispatch plus the watchdog, boundary,
    /// and refresh-eligibility checks. `DispatchTiming` is measured separately
    /// so harness timings don't depend on which tracing layers are installed.
    #[tracing::instrument(level = "info", skip_all, fields(kind = event.kind()))]
    async fn handle_event(&mut self, event: Event<H>) -> (anyhow::Result<()>, DispatchTiming) {
        let _tick = self
            .lsp_state
            .watchdog
            .tick(self.world.db().outstanding_holds());

        // Recover handler cancellation here so `refresh_if_due()` still runs
        // inside the caller's panic boundary, as Salsa access requires. Recovering
        // in `main_loop()` would put the refresh outside its per-event boundary.
        // Other panics skip the refresh because the handler may have partially
        // written its state.
        let start = std::time::Instant::now();
        let result =
            match panic::catch_unwind_async_payload(Recovery::Always, self.dispatch_event(event))
                .await
            {
                Ok(result) => result,
                Err(payload) => match classify_event_unwind(payload) {
                    EventUnwind::Cancelled => Ok(()),
                    EventUnwind::Panicked(payload) => std::panic::resume_unwind(payload),
                },
            };
        let timing = DispatchTiming {
            start,
            end: std::time::Instant::now(),
        };

        // An event that empties the queue must trigger any deferred refresh,
        // even if its handler returns an error or is cancelled. Otherwise,
        // diagnostics could wait indefinitely for another event.
        if self.refresh_if_due() {
            report_request_panic(&self.client, H::HOST_PROFILE.request).await;
        }

        (result, timing)
    }

    #[rustfmt::skip]
    /// Events use _exclusive_, _sharing_, or _concurrent_ handlers.
    ///
    /// - Exclusive handlers are passed an `&mut` to the world state so they can
    ///   update it.
    /// - Sharing handlers are passed a simple reference. In principle we could
    ///   run these concurrently but we run these one handler at a time for simplicity.
    /// - When concurrent handlers are needed for performance reason (one tick
    ///   of the main loop should be as fast as possible to increase throughput)
    ///   they run on the [`crate::analysis`] pool over a snapshot of the
    ///   state.
    async fn dispatch_event(&mut self, event: Event<H>) -> anyhow::Result<()> {
        let loop_tick = std::time::Instant::now();

        match event {
            Event::Lsp(msg) => match msg {
                LspMessage::Notification(notif) => {
                    crate::log_info!("{notif:#?}");
                    crate::log_info!(
                        "Entering notification handler with {n} outstanding Salsa db holds",
                        n = self.world.db().outstanding_holds()
                    );

                    match notif {
                        LspNotification::Initialized(_params) => {
                            while_session_active(self.connection.as_deref(), state_handlers::handle_initialized(&self.client, &mut self.lsp_state, &mut self.world, &self.core_tx, &self.host_watcher_globs)).await;
                        },
                        LspNotification::DidChangeWorkspaceFolders(params) => {
                            state_handlers::did_change_workspace_folders(params, &mut self.world, &mut self.lsp_state, &self.core_tx)?;
                        },
                        LspNotification::DidChangeConfiguration(params) => {
                            let result = while_session_active(self.connection.as_deref(), state_handlers::did_change_configuration(params, &self.client, &self.lsp_state.capabilities, &mut self.world)).await;
                            // Configuration can change before the handler returns an error.
                            let fetching_enabled = self.world.config.oak.source_fetching_enabled;
                            self.lsp_state.source_scheduler.set_fetching_enabled(self.world.db_mut(), fetching_enabled);
                            result.transpose()?;
                        },
                        LspNotification::DidChangeWatchedFiles(params) => {
                            state_handlers::did_change_watched_files(&params, &mut self.world, &mut self.lsp_state, &self.core_tx)?;
                            if !self.host_watcher_globs.is_empty() {
                                self.handle_host_event(|host, cx| host.watched_files_changed(params, cx)).await?;
                            }
                        },
                        LspNotification::DidOpenTextDocument(params) => {
                            state_handlers::did_open(params, &mut self.world)?;
                        },
                        LspNotification::DidChangeTextDocument(params) => {
                            state_handlers::did_change(params, &mut self.handlers, &mut self.world)?;
                        },
                        LspNotification::DidSaveTextDocument(_params) => {
                            // Currently ignored
                        },
                        LspNotification::DidCloseTextDocument(params) => {
                            state_handlers::did_close(params, &mut self.world, &self.diagnostics_publisher)?;
                        },
                        LspNotification::DidOpenNotebookDocument(params) => {
                            state_handlers::did_open_notebook(params, &mut self.world)?;
                        },
                        LspNotification::DidChangeNotebookDocument(params) => {
                            state_handlers::did_change_notebook(params, &mut self.handlers, &mut self.world, &self.diagnostics_publisher)?;
                        },
                        LspNotification::DidCloseNotebookDocument(params) => {
                            state_handlers::did_close_notebook(params, &mut self.world, &self.diagnostics_publisher)?;
                        },

                        #[cfg(feature = "testing")]
                        LspNotification::TestPanic => {
                            panic!("Test panic in a notification handler");
                        },
                    }
                },

                LspMessage::Request(request, tx) => {
                    crate::log_info!("{request:#?}");

                    let request_kind = request_kind(&request);

                    let host = &self.handlers;
                    let outcome = match request {
                        LspRequest::Initialize(params) => {
                            respond_exclusive(tx, || state_handlers::initialize(params, host, &mut self.lsp_state, &mut self.world, &self.core_tx), LspResponse::Initialize)
                        },
                        LspRequest::WorkspaceSymbol(params) => {
                            respond(tx, || host.workspace_symbol(params, &self.request_context()), LspResponse::WorkspaceSymbol)
                        },
                        LspRequest::DocumentSymbol(params) => {
                            respond(tx, || host.document_symbol(params, &self.request_context()), LspResponse::DocumentSymbol)
                        },
                        LspRequest::FoldingRange(params) => {
                            respond(tx, || host.folding_range(params, &self.request_context()), LspResponse::FoldingRange)
                        },
                        LspRequest::ExecuteCommand(_params) => {
                            let response = while_session_active(self.connection.as_deref(), handlers::handle_execute_command(&self.client)).await
                                .unwrap_or_else(|| Err(jsonrpc::Error::request_cancelled().into()));
                            respond(tx, || response, LspResponse::ExecuteCommand)
                        },
                        LspRequest::Completion(params) => {
                            respond(tx, || host.completion(params, &self.request_context()), LspResponse::Completion)
                        },
                        LspRequest::CompletionResolve(params) => {
                            self.respond_pending(tx, request_kind, |host, cx| host.completion_resolve(params, cx), LspResponse::CompletionResolve)
                        },
                        LspRequest::Hover(params) => {
                            self.respond_pending(tx, request_kind, |host, cx| host.hover(params, cx), LspResponse::Hover)
                        },
                        LspRequest::SignatureHelp(params) => {
                            respond(tx, || host.signature_help(params, &self.request_context()), LspResponse::SignatureHelp)
                        },
                        LspRequest::GotoDefinition(params) => {
                            respond(tx, || host.goto_definition(params, &self.request_context()), LspResponse::GotoDefinition)
                        },
                        LspRequest::GotoImplementation(_params) => {
                            // TODO
                            respond(tx, || Ok(None), LspResponse::GotoImplementation)
                        },
                        LspRequest::SelectionRange(params) => {
                            respond(tx, || host.selection_range(params, &self.request_context()), LspResponse::SelectionRange)
                        },
                        LspRequest::References(params) => {
                            respond(tx, || host.references(params, &self.request_context()), LspResponse::References)
                        },
                        LspRequest::PrepareRename(params) => {
                            respond(tx, || host.prepare_rename(params, &self.request_context()), LspResponse::PrepareRename)
                        },
                        LspRequest::Rename(params) => {
                            respond(tx, || host.rename(params, &self.request_context()), LspResponse::Rename)
                        },
                        LspRequest::OnTypeFormatting(params) => {
                            if let Some(path) = params.text_document_position.text_document.uri.to_document_path().log_err() {
                                state_handlers::did_change_formatting_options(&path, &params.options, &mut self.world);
                            }
                            respond(tx, || host.on_type_formatting(params, &self.request_context()), LspResponse::OnTypeFormatting)
                        },
                        LspRequest::CodeAction(params) => {
                            respond(tx, || host.code_action(params, &self.request_context()), LspResponse::CodeAction)
                        },
                        LspRequest::Host(request) => {
                            respond(tx, || host.request(request, &self.request_context()), LspResponse::Host)
                        },

                        #[cfg(feature = "testing")]
                        LspRequest::TestPanic => {
                            respond(tx, || -> LspResult<()> { panic!("Test panic in a request handler") }, LspResponse::TestPanic)
                        },
                    };

                    if outcome == RequestOutcome::Panicked &&
                        self.reported_request_panics.insert(request_kind)
                    {
                        report_request_panic(&self.client, H::HOST_PROFILE.request).await;
                    }
                },
            },

            Event::Host(event) => {
                self.handle_host_event(|host, cx| host.event(event, cx)).await?;
            },
            Event::CancelPendingReply(key) => {
                if self.pending_responses.cancel(key) {
                    self.handlers.pending_reply_cancelled(key);
                }
            },
            Event::RejectPendingReply(key, tx) => {
                self.handlers.pending_reply_cancelled(key);
                send_response(tx, Err(jsonrpc::Error::request_cancelled().into()));
            },
            Event::ShutdownPendingReplies => {
                // EOF may have raced a request handler and reached the queue
                // before that handler's waiter event. Cancel behind the waiter.
                for (key, tx) in self.pending_responses.shutdown() {
                    queue_rejected_reply(&self.events_tx, key, tx);
                }
            },

            Event::Core(event) => self.dispatch_core_event(event),

            #[cfg(feature = "testing")]
            Event::TestPanicMainLoop => unreachable!(),
        }

        // Several handlers can change `LibraryRoots`. Checking here keeps the
        // watcher registration current without each writer reporting changes.
        while_session_active(
            self.connection.as_deref(),
            state_handlers::update_library_watchers(&self.client, &mut self.lsp_state, &self.world),
        ).await;

        crate::log_info!("Finished handling event in {}ms", loop_tick.elapsed().as_millis());

        // TODO: Make this threshold configurable by the client
        if loop_tick.elapsed() > std::time::Duration::from_millis(50) {
            crate::log_info!("Handler took more than 50ms");
        }

        Ok(())
    }

    fn dispatch_core_event(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::OakScanCompleted(scan) => {
                crate::log_info!("Received `OakScanCompleted`");

                // This scan ran on a background task, but it sends its result
                // back here so the write happens on the main loop. Keep it that
                // way: Only the main loop should write to the oak DB (not
                // enforced by types unfortunately). Consequences of infringement:
                //
                // - It would deadlock on writes. Salsa makes a writer block
                //   until every other snapshot handle has dropped (`clones ==
                //   1`), and the main loop holds a handle that never drops. So a
                //   background writer would wait forever.
                //
                // - It would panic on reads. A salsa write cancels every
                //   in-flight read. The main loop is the sole writer and runs
                //   serially, so it never wraps its own reads in
                //   `catch_cancellation()`. A background write would cancel those
                //   reads out from under it, causing a cancellation panic.
                self.apply_scan_outcome(|scheduler, db| scheduler.apply_scan_completed(db, scan));
            },

            CoreEvent::OakScanFailed(root) => {
                crate::log_warn!(
                    "Received `OakScanFailed` for {path}",
                    path = root.path(self.world.db())
                );
                self.apply_scan_outcome(|scheduler, db| scheduler.apply_scan_failed(db, root));
            },

            CoreEvent::SourceCompleted(SourceCompleted {
                package,
                description_revision,
                build,
                response,
            }) => {
                self.log_source_completed(package, &response);

                let skipped = matches!(response, SourceResponse::Skipped);

                if let Some(directory) = self.lsp_state.source_scheduler.finish(
                    self.world.db_mut(),
                    package,
                    description_revision,
                    build,
                    response,
                ) {
                    // Ignore sources for a `package` no live root holds. A library
                    // rescan may have dropped it during the fetch. Ingesting a
                    // late result would list files under a package analysis
                    // cannot see.
                    if self.world.db().root_by_package(package).is_some() {
                        self.world.db_mut().set_package_sources(package, &directory);
                    }
                }

                // Retry a skipped package now in case fetching was re-enabled
                // while its job waited. `finish()` clears its
                // `Package::fetch_running_after_disable()` marker, so
                // `refresh_if_due()` would also request scheduling, but that
                // refresh is deferred while events are queued.
                if skipped {
                    self.request_source_schedule();
                }
            },

            CoreEvent::SidecarCompleted(completed) => {
                let packages = self
                    .lsp_state
                    .sidecar_scheduler
                    .finish(self.world.db_mut(), completed);

                let mut lazy_data_packages = 0;
                let mut export_names_packages = 0;

                for facts in packages {
                    if facts.primitive_stubs.is_some() {
                        let name = facts.package.name(self.world.db());
                        crate::log_info!("Ingesting primitive stubs for package {name}");
                    }
                    if facts.lazy_data.is_some() {
                        lazy_data_packages += 1;
                    }
                    if facts.export_names.is_some() {
                        export_names_packages += 1;
                    }

                    self.world
                        .db_mut()
                        .merge_package_facts(facts.package, SuppliedFacts {
                            generated: facts.primitive_stubs.as_deref(),
                            lazy_data: facts.lazy_data,
                            export_names: facts.export_names,
                        });
                }

                crate::log_info!("Ingested lazy data names for {lazy_data_packages} packages");
                crate::log_info!("Ingested export names for {export_names_packages} packages");

                // If the revision was already refreshed, a completion with no
                // facts does not trigger `refresh_if_due()`. Packages that
                // changed during the batch still need another request.
                self.schedule_sidecar();
            },

            CoreEvent::EnvironmentResolved(completed) => {
                crate::log_info!("Received `EnvironmentResolved`");
                let warnings = self.lsp_state.environment_scheduler.finish(
                    self.world.db_mut(),
                    completed,
                    &self.lsp_state.environment_pool,
                    &self.core_tx,
                );
                for warning in warnings {
                    self.show_message(MessageType::WARNING, warning);
                }
            },

            CoreEvent::DiagnosticsReady(DiagnosticsReady {
                generation,
                publication,
            }) => {
                crate::log_info!(
                    "Received `DiagnosticsReady` for {}",
                    publication.uri.as_str()
                );

                if self
                    .lsp_state
                    .diagnostics
                    .accept(&publication.path, generation)
                {
                    self.lsp_state.diagnostics_metrics.record_accepted();
                    self.diagnostics_publisher.publish(publication);
                } else {
                    self.lsp_state.diagnostics_metrics.record_stale();
                    let path = &publication.path;
                    let published = self.lsp_state.diagnostics.published_generation(path);
                    tracing::trace!(
                        "Dropping stale diagnostics for {path}: generation {generation} is older than published generation {published:?}"
                    );
                }

                self.lsp_state
                    .diagnostics_metrics
                    .log_snapshot(&self.lsp_state.analysis_pool);
            },

            CoreEvent::FetchDemandReady(revision) => {
                self.lsp_state.source_scheduler.handle_demand_ready(
                    revision,
                    &self.world,
                    &self.lsp_state.source_pool,
                    &self.core_tx,
                );
            },

            CoreEvent::FetchDemandFailed(revision) => {
                // Usually a cancellation by a write. The pool logs panics.
                crate::log_trace!("Fetch demand evaluation ended without a result");
                self.lsp_state
                    .source_scheduler
                    .handle_demand_failed(revision);
            },
        }
    }

    /// Coalesce refreshes while events are queued to avoid starting diagnostics
    /// that subsequent writes would cancel. This is not debouncing. A revision
    /// change refreshes immediately if the queue is empty, and
    /// [`MAX_REFRESH_DELAY`] limits deferral while a backlog remains.
    ///
    /// Revision tracking covers writes to diagnostics dependencies, including
    /// workspace symbols, imports, and resolved definitions, without requiring
    /// each writer to request a refresh. Config and session scopes live outside
    /// oak, so `update_config()` and [`WorldState::set_session_scopes()`] call
    /// [`WorldState::bump_revision()`] to invalidate
    /// diagnostics through the same mechanism.
    ///
    /// Tracking the last refreshed revision keeps deferred work pending across
    /// failed or interrupted events and prevents duplicate refreshes when the
    /// revision is unchanged.
    fn refresh_if_due(&mut self) -> bool {
        let revision = self.world.revision();
        if revision == self.last_refreshed_revision {
            return false;
        }

        let deferred_since = *self
            .refresh_deferred_since
            .get_or_insert_with(std::time::Instant::now);
        if !self.events_rx.is_empty() && deferred_since.elapsed() < MAX_REFRESH_DELAY {
            return false;
        }

        // Entered only once a refresh fires. Most events return early above,
        // and a span per skipped check would bury the real refreshes in
        // profiles.
        let _span = tracing::info_span!("refresh_if_due").entered();

        // `schedule_sidecar()` records `Package::facts_revision()` for packages
        // with no facts to compute. Do this before recording the refreshed
        // revision and dispatching diagnostics, so these writes neither trigger
        // another refresh nor cancel its diagnostics.
        self.schedule_sidecar();

        crate::log_info!("World state revision advanced");
        self.last_refreshed_revision = self.world.revision();
        self.refresh_deferred_since = None;

        let tasks = self.lsp_state.diagnostics.refresh_all(
            &self.world,
            &self.handlers,
            &self.lsp_state.analysis_pool,
            &self.core_tx,
        );
        self.lsp_state.diagnostics_metrics.record_batch(tasks);

        // Empty batches emit no `DiagnosticsReady`, so log their initial
        // snapshot here.
        self.lsp_state
            .diagnostics_metrics
            .log_snapshot(&self.lsp_state.analysis_pool);

        self.request_source_schedule();

        // Queued behind the diagnostics tasks, so a busy pool starts it only
        // once a worker frees up.
        warm_package_names(&self.world, &self.lsp_state.analysis_pool);

        // A cancelled host query must not cancel the refresh that dispatched it.
        let Some((result, report_panic)) =
            catch_cancellation(|| self.call_host(|host, cx| host.world_changed(cx)))
        else {
            return false;
        };
        if let Err(err) = result {
            crate::log_error!("Host world refresh failed: {err:?}");
        }
        report_panic
    }

    /// Apply a finished or failed scan through `apply`, then dispatch the
    /// follow-up scans it requests and resolve the environments it discovers.
    fn apply_scan_outcome(
        &mut self,
        apply: impl FnOnce(&mut ScanScheduler, &mut OakDatabase) -> Vec<ScanRequest>,
    ) {
        let followups = apply(&mut self.lsp_state.oak_scheduler, self.world.db_mut());

        // An applied workspace scan can add or remove environment directories.
        // Reconciling after library scans and failed scans writes nothing.
        self.lsp_state.environment_scheduler.reconcile(
            self.world.db_mut(),
            &self.lsp_state.environment_pool,
            &self.core_tx,
        );

        crate::log_info!(
            "Dispatching {n} followup scan requests with {n_holds} outstanding Salsa db holds",
            n = followups.len(),
            n_holds = self.world.db().outstanding_holds(),
        );

        dispatch_scan_requests(&self.lsp_state.scan_pool, &self.core_tx, followups);

        // Let the host precompute workspace-wide data once scans settle. The
        // oak semantic index is warmed separately, as a side effect of the
        // diagnostics refresh in `refresh_if_due()`, of the fetch-demand
        // evaluation it requests and of its package-names warming.
        if !self.lsp_state.oak_scheduler.has_pending_scans() {
            let cx = SettledContext::new(&self.world, &self.lsp_state.analysis_pool);
            self.handlers.workspace_settled(&cx);
        }
    }

    fn request_source_schedule(&mut self) {
        self.lsp_state.source_scheduler.request_schedule(
            &self.world,
            &self.lsp_state.analysis_pool,
            &self.core_tx,
        );
    }

    /// Submit a sidecar batch unless one is in flight, and record coverage for
    /// packages with no facts to compute, even while a batch is in flight.
    fn schedule_sidecar(&mut self) {
        let covered = self.lsp_state.sidecar_scheduler.schedule(
            self.world.db(),
            &self.lsp_state.sidecar_pool,
            &self.core_tx,
        );

        for package in covered {
            self.world
                .db_mut()
                .merge_package_facts(package, SuppliedFacts::default());
        }
    }

    fn respond_pending<T: 'static>(
        &mut self,
        tx: TokioUnboundedSender<RequestResponse<H>>,
        kind: RequestKind<H>,
        handler: impl FnOnce(&H, &RequestContext<'_, H::Event>) -> LspResult<Answer<T>>,
        convert: fn(T) -> LspResponse<H>,
    ) -> RequestOutcome {
        if tx.is_closed() {
            return RequestOutcome::Handled;
        }
        // A request decoded before EOF can reach the loop after it has
        // stopped accepting pending replies. It may still answer immediately.
        let (answer, outcome) = recover_request::<H, _>(|| {
            let cx = self.request_context();
            let answer = handler(&self.handlers, &cx)?;
            if let Answer::Pending(id) = &answer {
                assert!(
                    cx.pending.issued(*id),
                    "Pending reply ID was not issued by this request"
                );
            }
            Ok(answer)
        });
        match answer {
            Ok(Answer::Pending(id)) if self.pending_responses.is_shut_down() => {
                // The handler already queued its waiter. Reject the reply
                // after that event so the host can remove the waiter.
                queue_rejected_reply(&self.events_tx, id.key(), tx);
            },
            Ok(Answer::Pending(id)) => {
                self.pending_responses
                    .register(id, tx, kind, convert, &self.events_tx);
            },
            Ok(Answer::Ready(value)) => send_response(tx, Ok(convert(value))),
            Err(error) => send_response(tx, Err(error)),
        }
        outcome
    }

    fn request_context(&self) -> RequestContext<'_, H::Event> {
        RequestContext {
            world: &self.world,
            client: &self.client,
            events: &self.host_events,
            pending: PendingIds::new(),
            capabilities: &self.lsp_state.capabilities,
            connection: self.connection.as_deref(),
        }
    }

    async fn handle_host_event(
        &mut self,
        handler: impl FnOnce(&mut H, &mut EventContext<'_, H>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let (result, report_panic) = self.call_host(handler);
        if report_panic {
            report_request_panic(&self.client, H::HOST_PROFILE.request).await;
        }
        result
    }

    fn call_host(
        &mut self,
        handler: impl FnOnce(&mut H, &mut EventContext<'_, H>) -> anyhow::Result<()>,
    ) -> (anyhow::Result<()>, bool) {
        let mut cx = EventContext {
            lsp_state: &mut self.lsp_state,
            core_tx: &self.core_tx,
            events: &self.host_events,
            connection: self.connection.as_deref(),
            client: &self.client,
            pending: PendingReplies {
                world: &mut self.world,
                responses: &mut self.pending_responses,
                reported_panics: &mut self.reported_request_panics,
                report_panic: false,
            },
        };
        let result = handler(&mut self.handlers, &mut cx);
        (result, cx.pending.report_panic)
    }

    fn log_source_completed(&self, package: Package, response: &SourceResponse) {
        let name = package.name(self.world.db());

        match response {
            SourceResponse::Success {
                origin: SourceOrigin::Cached,
                ..
            } => {
                crate::log_info!("Sources for package {name} came from the cache")
            },
            SourceResponse::Success {
                origin: SourceOrigin::Fetched,
                ..
            } => {
                crate::log_info!("Fetched sources for package {name}")
            },
            SourceResponse::Failure => {
                crate::log_info!("Found no sources for package {name}")
            },
            SourceResponse::Skipped => {
                crate::log_info!(
                    "Skipped sources for package {name}, source fetching was turned off"
                )
            },
        }
    }
}

/// Send via `request::ShowMessageRequest` not `notification::ShowMessage` so
/// that we can ensure that the message has been received on the frontend side.
/// We are about to shut the LSP down, and sending out a fire-and-forget
/// notification often won't get sent out before shutdown occurs. The request
/// returns control to us when the user acknowledges the message. It doesn't
/// matter if that takes awhile because we shut down right after, and we've
/// already marked the service as crashed in its [`LspServiceContext`]. We do
/// bound it with a 5 second timeout just in case the user ignores the message
/// entirely, so we can still shutdown.
pub(crate) async fn report_crash(client: &Client, message: &str) {
    let request = client.send_request::<request::ShowMessageRequest>(ShowMessageRequestParams {
        typ: MessageType::ERROR,
        message: message.to_string(),
        actions: None,
    });
    match tokio::time::timeout(Duration::from_secs(5), request).await {
        Ok(result) => {
            result.log_err();
        },
        Err(_) => {
            log::warn!("Timed out waiting for frontend to acknowledge LSP crash notification");
        },
    }
}

// Stop waiting on outbound requests at shutdown or input EOF, so the main
// loop can still drain inbound replies over the write half.
async fn while_session_active<T>(
    connection: Option<&ConnectionTasks>,
    work: impl Future<Output = T>,
) -> Option<T> {
    let Some(connection) = connection else {
        return Some(work.await);
    };
    let mut stopping = connection.stopping();
    tokio::select! {
        biased;
        _ = stopping.wait_for(|stopping| *stopping) => None,
        result = work => Some(result),
    }
}

async fn report_request_panic(client: &Client, guidance: &str) {
    client
        .show_message(
            MessageType::ERROR,
            format!(
                "An R language server feature encountered an internal error. \
                 The request failed, but the language server is still running. {guidance}"
            ),
        )
        .await;
}

/// Exclude Oak's cache from workspace scans so opening a workspace there
/// does not reassign fetched sources from library packages to the workspace.
fn scan_scheduler() -> ScanScheduler {
    match cache_exclusion() {
        Ok(cache) => ScanScheduler::new().with_cache_exclusion(cache),
        Err(err) => {
            log::warn!("Can't exclude Oak's cache directory from workspace scans: {err:?}");
            ScanScheduler::new()
        },
    }
}

/// [`CacheExclusion`] needs an existing directory to resolve its canonical
/// path. Create it even if no source or sidecar handler has opened a cache.
fn cache_exclusion() -> anyhow::Result<CacheExclusion> {
    let dir = cache_dir()?;
    fs::create_dir_all(&dir)?;
    CacheExclusion::new(&dir)
}

/// Build the LSP's [`SourceHandler`], or return `None` to disable fetching.
/// The CI opt-out applies only to source fetching, not to environment
/// resolution.
fn source_handler() -> Option<Arc<dyn SourceHandler>> {
    // Also reported to the LSP output channel from `handle_initialized()`.
    if source_fetching_disabled_by_ci() {
        log::info!(
            "Source fetching is disabled on CI. Set {OAK_SOURCE_FETCHING_ENABLED_ENV_VAR}=1 to enable it."
        );
        return None;
    }

    match OakSourceHandler::new() {
        Ok(handler) => Some(Arc::new(handler)),
        Err(err) => {
            log::error!(
                "Can't create package source handler, source fetching is disabled: {err:?}"
            );
            None
        },
    }
}

/// Unlike [`source_handler()`], this also enables the sidecar job in CI,
/// because generating primitive stubs and reading lazy data names need no network.
fn sidecar_handler() -> Option<Arc<dyn SidecarHandler>> {
    match OakSidecarHandler::new() {
        Ok(handler) => Some(Arc::new(handler)),
        Err(err) => {
            log::error!("Can't create the sidecar handler, the sidecar job is disabled: {err:?}");
            None
        },
    }
}

/// Harness access to the main loop without R or a live LSP connection.
///
/// These methods require private channels and dispatch through the real
/// `handle_event()`. [`crate::harness::LspSession`] builds on them, so
/// benchmarks built with the `testing` feature need them too.
#[cfg(any(test, feature = "testing"))]
impl<H: Handlers> GlobalState<H> {
    /// Run one `event` through `handle_event()` without pumping follow-up work.
    /// This allows callers to inspect or gate a subsystem before it settles.
    /// Panics unwind to the test runner rather than shutting down the LSP.
    ///
    /// `handle_event()` absorbs handler cancellation. Any other unwind fails the
    /// test, including a cancellation that `main_loop()` would ignore.
    pub async fn handle_event_once(&mut self, event: Event<H>) -> DispatchTiming {
        match self.handle_event_in_boundary(event).await {
            Ok((Ok(()), timing)) => timing,
            Ok((Err(err), _timing)) => panic!("Failure while handling event: {err:?}"),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Queue `event` as if a client or job had sent it. While it is queued,
    /// `refresh_if_due()` defers, so a test can handle a request after an edit
    /// but before the refresh that schedules work for that edit.
    pub fn queue_event(&self, event: Event<H>) {
        self.events_tx.send(event).unwrap();
    }

    pub fn lsp_state(&self) -> &LspState {
        &self.lsp_state
    }

    pub fn world(&self) -> &WorldState {
        &self.world
    }

    /// Whether a source fetch is queued or running. Unlike the source handler's
    /// call log, this is set as soon as a fetch is scheduled, before a worker
    /// picks it up.
    pub fn has_pending_source_fetches(&self) -> bool {
        self.lsp_state.source_scheduler.has_pending()
    }

    /// Report whether no scheduler, analysis, or main-loop work is pending.
    /// This is only a predicate, so callers must still check background failures
    /// and re-check it while waiting, since the pool can go idle without
    /// sending an event.
    pub(crate) fn is_settled(&self) -> bool {
        if self.lsp_state.oak_scheduler.has_pending_scans() ||
            self.lsp_state.source_scheduler.has_pending() ||
            self.lsp_state.sidecar_scheduler.has_pending() ||
            self.lsp_state.environment_scheduler.has_pending()
        {
            return false;
        }

        // A refresh deferred by `refresh_if_due()` is pending work even though
        // nothing has been queued for it yet.
        let revision = self.world.revision();
        if revision != self.last_refreshed_revision {
            return false;
        }

        self.lsp_state.analysis_pool.is_idle() && self.events_rx.is_empty()
    }
}

/// Test-only pumps for driving the main loop to a chosen point.
#[cfg(any(test, feature = "testing"))]
impl<H: Handlers> GlobalState<H> {
    /// Run `event` through the real `handle_event`, then pump any pending
    /// events until we reach quiescence. This includes:
    /// - Pending oak scans
    /// - Pending source requests
    /// - The running sidecar job
    /// - Pending environment resolutions
    pub async fn handle_event_to_quiescence(&mut self, event: Event<H>) {
        self.handle_event_once(event).await;
        self.pump_to_quiescence().await;
    }

    /// Pump events until no scan, source request, sidecar job or environment
    /// resolution is pending.
    pub async fn pump_to_quiescence(&mut self) {
        while self.lsp_state.oak_scheduler.has_pending_scans() ||
            self.lsp_state.source_scheduler.has_pending() ||
            self.lsp_state.source_scheduler.awaits_demand() ||
            self.lsp_state.sidecar_scheduler.has_pending() ||
            self.lsp_state.environment_scheduler.has_pending() ||
            self.refresh_owed()
        {
            let event = self.next_event_or_panic("quiescence").await;
            self.handle_event_once(event).await;
        }
    }

    /// Pump events until no oak scan is pending, ignoring pending source
    /// requests. Still pump through a pending fetch-demand evaluation, so the
    /// fetches the scans made due are queued on return.
    pub async fn pump_scans_to_quiescence(&mut self) {
        while self.lsp_state.oak_scheduler.has_pending_scans() ||
            self.refresh_owed() ||
            self.lsp_state.source_scheduler.awaits_demand()
        {
            let event = self.next_event_or_panic("pending scans").await;
            self.handle_event_once(event).await;
        }
    }

    /// Whether `refresh_if_due()` deferred a refresh because events were
    /// queued. Source and sidecar requests are scheduled from the refresh, so
    /// a pump that stops here would miss work the scan made due. Pumping
    /// can't stall: a deferral implies a queued event.
    pub(crate) fn refresh_owed(&self) -> bool {
        self.world.revision() != self.last_refreshed_revision
    }

    /// Pump events until no source request or fetch-demand evaluation is
    /// pending, ignoring pending scans.
    pub async fn pump_sources_to_quiescence(&mut self) {
        while self.lsp_state.source_scheduler.has_pending() ||
            self.lsp_state.source_scheduler.awaits_demand()
        {
            let event = self.next_event_or_panic("pending source requests").await;
            self.handle_event_once(event).await;
        }
    }

    /// If the sidecar job is running, handle events until its response arrives.
    /// Do not wait for pending scans or source requests to finish.
    pub async fn pump_sidecar_to_quiescence(&mut self) {
        while self.lsp_state.sidecar_scheduler.has_pending() {
            let event = self.next_event().await;
            self.handle_event_once(event).await;
        }
    }

    #[cfg(test)]
    /// Pump events until one satisfies `wanted`, handling the others, and hand
    /// that one back unhandled. Lets a test slip its own events in front of a
    /// response that is already in flight.
    pub(crate) async fn take_event(&mut self, wanted: impl Fn(&Event<H>) -> bool) -> Event<H> {
        loop {
            let event = self.next_event_or_panic("a wanted event").await;
            if wanted(&event) {
                return event;
            }
            self.handle_event_once(event).await;
        }
    }

    /// [`Self::next_event()`] with a deadline. The test pumps wait for events
    /// that work in flight will send, so work that was never dispatched (a
    /// fixture package the scanner didn't list, a lost wakeup) would otherwise
    /// block the test forever: the local nextest profile reports slow tests
    /// but never kills them.
    async fn next_event_or_panic(&mut self, waiting_for: &str) -> Event<H> {
        const TIMEOUT: Duration = Duration::from_secs(30);
        match tokio::time::timeout(TIMEOUT, self.next_event()).await {
            Ok(event) => event,
            Err(_) => panic!("No event within {TIMEOUT:?} while waiting for {waiting_for}"),
        }
    }
}

/// When `dispatch_event()` started and returned for one event. Captured in
/// `handle_event()` so the `refresh_if_due()` that follows dispatch is
/// excluded from handler timings.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(dead_code, reason = "only the harness reads the timing")
)]
pub struct DispatchTiming {
    pub(crate) start: std::time::Instant,
    pub(crate) end: std::time::Instant,
}

enum EventUnwind {
    Cancelled,
    Panicked(panic::PanicPayload),
}

fn classify_event_unwind(payload: panic::PanicPayload) -> EventUnwind {
    if payload.is::<salsa::Cancelled>() {
        EventUnwind::Cancelled
    } else {
        EventUnwind::Panicked(payload)
    }
}

/// Run each [`ScanRequest`] on `pool`. Each job runs the pure-I/O
/// [`ScanRequest::run`] and ships the [`ScanCompleted`] back to the main loop as
/// [`CoreEvent::OakScanCompleted`], where the scheduler then applies it.
///
/// A scan that panics or never runs reports [`CoreEvent::OakScanFailed`]. Without
/// that notification, the root would remain `Scanning`, preventing buffered
/// watcher events under it from applying.
pub(super) fn dispatch_scan_requests(
    pool: &IoPool,
    core_tx: &CoreSender,
    requests: Vec<ScanRequest>,
) {
    for req in requests {
        let on_abort = CoreEvent::OakScanFailed(req.root);
        pool.submit_reporting(core_tx, on_abort, move || {
            CoreEvent::OakScanCompleted(req.run())
        });
    }
}

/// Deduplication key for request panic reports. For [`LspRequest::Host`],
/// include the host request's discriminant to distinguish its enum variants.
pub(crate) type RequestKind<H> = (
    Discriminant<LspRequest<H>>,
    Option<Discriminant<<H as Handlers>::Request>>,
);

fn request_kind<H: Handlers>(request: &LspRequest<H>) -> RequestKind<H> {
    let host_kind = match request {
        LspRequest::Host(request) => Some(discriminant(request)),
        _ => None,
    };
    (discriminant(request), host_kind)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequestOutcome {
    Handled,
    Panicked,
}

/// Respond through tower-lsp. Used by immediate handlers and resumed replies.
pub(crate) fn respond<H: Handlers, T>(
    response_tx: TokioUnboundedSender<RequestResponse<H>>,
    response: impl FnOnce() -> LspResult<T>,
    into_lsp_response: impl FnOnce(T) -> LspResponse<H>,
) -> RequestOutcome {
    let (response, outcome) = recover_request::<H, _>(response);
    send_response(response_tx, response.map(into_lsp_response));
    outcome
}

fn recover_request<H: Handlers, T>(
    response: impl FnOnce() -> LspResult<T>,
) -> (LspResult<T>, RequestOutcome) {
    match panic::catch_unwind(Recovery::Always, || catch_cancellation(response)) {
        Ok(Some(result)) => (result, RequestOutcome::Handled),
        // A Salsa write cancelled a query while the handler ran. Ask the
        // client to re-request against the new content.
        Ok(None) => (
            Err(jsonrpc::Error::content_modified().into()),
            RequestOutcome::Handled,
        ),
        Err(message) => {
            // The host's panic hook emits the backtrace to the host's log.
            // Mention the panic in the LSP log too for cross-reference.
            let guidance = H::HOST_PROFILE.request_log;
            crate::log_error!("Panic while handling request: {message}. {guidance}");
            (
                Err(anyhow!("Panic while handling request: {message}").into()),
                RequestOutcome::Panicked,
            )
        },
    }
}

/// Run a handler that holds an exclusive world-state borrow.
///
/// We don't recover from panics in these handlers because they could leave
/// leave the world state half-built. Let them reach `main_loop()`'s recovery
/// boundary, which terminates the session.
fn respond_exclusive<H: Handlers, T>(
    response_tx: TokioUnboundedSender<RequestResponse<H>>,
    response: impl FnOnce() -> LspResult<T>,
    into_lsp_response: impl FnOnce(T) -> LspResponse<H>,
) -> RequestOutcome {
    let response = match catch_cancellation(response) {
        Some(result) => result.map(into_lsp_response),
        None => Err(jsonrpc::Error::content_modified().into()),
    };

    send_response(response_tx, response);
    RequestOutcome::Handled
}

fn queue_rejected_reply<H: Handlers>(
    events_tx: &TokioUnboundedSender<Event<H>>,
    key: ReplyKey,
    tx: TokioUnboundedSender<RequestResponse<H>>,
) {
    if events_tx.send(Event::RejectPendingReply(key, tx)).is_err() {
        log::trace!("LSP: Main loop stopped before pending reply rejection");
    }
}

fn send_response<H: Handlers>(
    response_tx: TokioUnboundedSender<RequestResponse<H>>,
    response: LspResult<LspResponse<H>>,
) {
    // The client gets the JSON-RPC error. Keep the full diagnostic context
    // (including any backtrace) in the log.
    if let Err(error) = &response {
        crate::log_info!("Error while handling request:\n{error:?}");
    }
    if response_tx.send(RequestResponse::Result(response)).is_err() {
        log::trace!("LSP: Client stopped waiting before the response was sent");
    }
}

impl AuxiliaryState {
    /// Create the event handler without binding it to a receiver. Tests can
    /// then drive production publication and deduplication one event at a time.
    fn new(client: Client, background_guidance: &'static str) -> Self {
        Self {
            client,
            background_guidance,
            published_diagnostics: HashMap::new(),
        }
    }

    async fn start(mut self, mut auxiliary_event_rx: TokioUnboundedReceiver<AuxiliaryEvent>) {
        loop {
            match panic::catch_unwind_async(
                Recovery::Always,
                self.handle_next_event(&mut auxiliary_event_rx),
            )
            .await
            {
                Ok(ControlFlow::Continue(())) => {},
                Ok(ControlFlow::Break(())) => break,
                // Use `log::error!()` instead of `crate::log_error!()`, which queues another event
                // on this loop. A panic in `log()` would otherwise recurse indefinitely.
                Err(msg) => log::error!("Panic in the auxiliary loop: {msg}"),
            }
        }
    }

    async fn handle_next_event(
        &mut self,
        auxiliary_event_rx: &mut TokioUnboundedReceiver<AuxiliaryEvent>,
    ) -> ControlFlow<()> {
        match next_auxiliary_event(auxiliary_event_rx).await {
            AuxiliaryEvent::Log(level, message) => self.log(level, message).await,
            AuxiliaryEvent::ShowMessage(typ, message) => {
                self.client.show_message(typ, message).await
            },
            AuxiliaryEvent::PublishDiagnostics(publication) => {
                self.publish_diagnostics(publication).await
            },
            AuxiliaryEvent::ReportBackgroundPanic => self.report_background_panic().await,
            AuxiliaryEvent::Shutdown => return ControlFlow::Break(()),
            #[cfg(feature = "testing")]
            AuxiliaryEvent::TestPanic => panic!("Test panic in the auxiliary loop"),
        }

        ControlFlow::Continue(())
    }

    async fn report_background_panic(&self) {
        let guidance = self.background_guidance;
        self.client
            .show_message(
                MessageType::ERROR,
                format!(
                    "An R language server background task encountered an internal error. \
                     Some smart features may be temporarily unavailable. {guidance}",
                ),
            )
            .await;
    }

    /// Publish diagnostics, skipping the client round-trip when the set is
    /// identical to what we last sent for that file. Only non-empty sets are
    /// remembered, and an absent entry counts as empty. So an empty result is
    /// published only when it clears diagnostics the client is currently
    /// showing, and the map stays bounded by the files on screen with
    /// diagnostics.
    async fn publish_diagnostics(&mut self, publication: DiagnosticsPublication) {
        let DiagnosticsPublication {
            path,
            uri,
            diagnostics,
            version,
        } = publication;

        let unchanged = match self.published_diagnostics.get(&path) {
            Some(old) => diagnostics == *old,
            None => diagnostics.is_empty(),
        };
        if unchanged {
            return;
        }

        self.client
            .publish_diagnostics(uri, diagnostics.clone(), version)
            .await;

        if diagnostics.is_empty() {
            self.published_diagnostics.remove(&path);
        } else {
            self.published_diagnostics.insert(path, diagnostics);
        }
    }

    async fn log(&self, level: MessageType, message: String) {
        self.client.log_message(level, message).await
    }
}

/// Treat a closed receiver as shutdown. A session's receiver closes once its
/// [`GlobalState`], which holds the [`DiagnosticsPublisher`], is dropped and a
/// later session has replaced the process-global sender.
async fn next_auxiliary_event(rx: &mut TokioUnboundedReceiver<AuxiliaryEvent>) -> AuxiliaryEvent {
    match rx.recv().await {
        Some(event) => event,
        None => AuxiliaryEvent::Shutdown,
    }
}

/// Install the process-global sender used for logs and panic reports.
pub(crate) fn register_auxiliary_tx(tx: TokioUnboundedSender<AuxiliaryEvent>) {
    let mut global = AUXILIARY_EVENT_TX.write().unwrap();
    *global = Some(tx);
}

/// Run `f` on the registered sender, or return `None` if no LSP has registered
/// one in this process, as in unit tests that call LSP code directly. A
/// registered sender's channel is closed once its LSP shuts down.
fn with_auxiliary_tx<F, T>(f: F) -> Option<T>
where
    F: FnOnce(&TokioUnboundedSender<AuxiliaryEvent>) -> T,
{
    let auxiliary_event_tx = AUXILIARY_EVENT_TX
        .read()
        .expect("Can lock auxiliary event sender.");

    auxiliary_event_tx.as_ref().map(f)
}

/// Warn and drop `event` if no sender is registered or its receiver is closed.
/// Only test events go through here: logs and panic reports have their own
/// senders, and diagnostics go through a session's [`DiagnosticsPublisher`].
#[cfg(any(test, feature = "testing"))]
fn send_auxiliary(event: AuxiliaryEvent) {
    let sent = with_auxiliary_tx(|auxiliary_event_tx| auxiliary_event_tx.send(event));

    match sent {
        Some(Ok(())) => {},
        // The error includes the event
        Some(Err(err)) => log::warn!("LSP is shut down, can't send event:\n{err:?}"),
        None => log::warn!("LSP is not initialized, can't send event"),
    }
}

fn report_background_panic() {
    let Ok(auxiliary_event_tx) = AUXILIARY_EVENT_TX.read() else {
        log::warn!("Can't lock auxiliary event sender to report a background panic");
        return;
    };
    let Some(auxiliary_event_tx) = auxiliary_event_tx.as_ref() else {
        log::warn!("Can't report a background panic before the LSP is initialized");
        return;
    };

    if let Err(err) = auxiliary_event_tx.send(AuxiliaryEvent::ReportBackgroundPanic) {
        log::warn!("LSP is shut down, can't report a background panic:\n{err:?}");
    }
}

/// Initialise the auxiliary channel for unit tests that exercise LSP
/// handlers calling `publish_diagnostics` / `log` / similar.
///
/// Production wires the sender during `AuxiliaryState::start`. Tests that call
/// handlers directly don't run that path, so `send_auxiliary()` would drop
/// their events. This sets a sender into the static and returns the receiver
/// so tests can assert on events.
#[cfg(any(test, feature = "testing"))]
pub fn init_aux_for_test() -> TokioUnboundedReceiver<AuxiliaryEvent> {
    let (tx, rx) = tokio_unbounded_channel::<AuxiliaryEvent>();
    register_auxiliary_tx(tx);
    rx
}

/// Send a message to the LSP client. This is non-blocking and treated on a
/// latency-sensitive task.
pub fn log(level: lsp_types::MessageType, message: String) {
    // Fall through if no LSP has registered a channel in this process, as in
    // unit tests, or if the LSP was closed.
    if let Some(Ok(())) = with_auxiliary_tx(|auxiliary_event_tx| {
        auxiliary_event_tx.send(AuxiliaryEvent::Log(level, message.clone()))
    }) {
        return;
    }

    // Fall back to the `log` crate, which the host routes to its own log
    log::warn!("LSP channel is closed or not initialized, redirecting messages to the host log");

    match level {
        MessageType::ERROR => log::error!("{message}"),
        MessageType::WARNING => log::warn!("{message}"),
        _ => log::info!("{message}"),
    };
}

#[cfg(feature = "testing")]
pub(crate) fn panic_auxiliary_loop() {
    send_auxiliary(AuxiliaryEvent::TestPanic);
}

/// A session's handle on its own auxiliary channel, for publishing
/// diagnostics. Each [`GlobalState`] creates one, and the handlers that
/// publish receive it as an argument, so they can only reach their own
/// session's client.
#[derive(Debug, Clone)]
pub(crate) struct DiagnosticsPublisher {
    tx: TokioUnboundedSender<AuxiliaryEvent>,
}

impl DiagnosticsPublisher {
    pub(crate) fn new(tx: TokioUnboundedSender<AuxiliaryEvent>) -> Self {
        Self { tx }
    }

    /// A publisher whose receiver the caller reads, for tests that call
    /// publishing handlers directly.
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, TokioUnboundedReceiver<AuxiliaryEvent>) {
        let (tx, rx) = tokio_unbounded_channel::<AuxiliaryEvent>();
        (Self::new(tx), rx)
    }

    /// Warns and drops the publication if this session's auxiliary loop has
    /// stopped.
    pub(crate) fn publish(&self, publication: DiagnosticsPublication) {
        if let Err(err) = self
            .tx
            .send(AuxiliaryEvent::PublishDiagnostics(publication))
        {
            log::warn!("LSP is shut down, can't publish diagnostics:\n{err:?}");
        }
    }
}

#[derive(Debug)]
pub struct DiagnosticsPublication {
    /// Identity for the dedup cache. Two spellings of the same document
    /// have the same identity.
    pub(crate) path: FilePath,
    /// Wire information.
    pub(crate) uri: Uri,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) version: Option<i32>,
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Instant;

    use aether_path::FilePath;
    use oak_scan::DbScan;
    use serde_json::Value;
    use tower_lsp_server::jsonrpc;
    use tower_lsp_server::ls_types::ServerInfo;
    use url::Url;

    use super::classify_event_unwind;
    use super::init_aux_for_test;
    use super::register_auxiliary_tx;
    use super::request_kind;
    use super::respond;
    use super::send_auxiliary;
    use super::tokio_unbounded_channel;
    use super::AuxiliaryEvent;
    use super::AuxiliaryState;
    use super::CoreEvent;
    use super::Diagnostic;
    use super::DiagnosticsPublication;
    use super::Event;
    use super::EventUnwind;
    use super::GlobalState;
    use super::LspServiceContext;
    use super::LspState;
    use super::MessageType;
    use super::MAX_REFRESH_DELAY;
    use crate::backend::LspError;
    use crate::backend::LspRequest;
    use crate::backend::LspResponse;
    use crate::backend::LspResult;
    use crate::backend::RequestResponse;
    use crate::handlers::EventContext;
    use crate::handlers::Handlers;
    use crate::handlers::HostProfile;
    use crate::handlers::RequestContext;
    use crate::harness::editor::client::test_client;
    use crate::harness::editor::client::TestClient;
    use crate::harness::editor::notifications::did_change;
    use crate::harness::editor::notifications::did_open;
    use crate::harness::TestHandlers;
    use crate::state::WorldState;
    use crate::tests::utils::DescriptionWriter;
    use crate::traits::url::UrlExt;

    #[tokio::test]
    async fn test_background_panic_is_reported_once_per_session() {
        let client = TestClient::new(&[]).await;
        let (auxiliary_event_tx, auxiliary_event_rx) = tokio_unbounded_channel::<AuxiliaryEvent>();
        register_auxiliary_tx(auxiliary_event_tx);
        let auxiliary = AuxiliaryState::new(client.client(), TestHandlers::HOST_PROFILE.background);
        // Keep an unexpected loop panic visible through `auxiliary_loop.await`.
        // `spawn_task()` would log it and return a successful `JoinHandle`.
        #[expect(
            clippy::disallowed_methods,
            reason = "The test must see a panic through the `JoinHandle`"
        )]
        let auxiliary_loop = tokio::spawn(auxiliary.start(auxiliary_event_rx));
        let first_session = LspServiceContext::new();
        let second_session = LspServiceContext::new();

        first_session.report_background_panic();
        first_session.report_background_panic();
        second_session.report_background_panic();
        send_auxiliary(AuxiliaryEvent::Shutdown);
        auxiliary_loop.await.unwrap();
        client.flush().await;

        let notifications = client.notifications();
        assert_eq!(notifications.len(), 2);
        assert_eq!(notifications[0].0, "window/showMessage");
        assert_eq!(notifications[1].0, "window/showMessage");
        let message = notifications[0].1["message"].as_str().unwrap();
        assert_eq!(
            message,
            "An R language server background task encountered an internal error. \
             Some smart features may be temporarily unavailable. \
             See the test output for the background panic."
        );
    }

    #[tokio::test]
    async fn test_registering_a_sender_retires_the_previous_receiver() {
        let (first_tx, mut first_rx) = tokio_unbounded_channel::<AuxiliaryEvent>();
        register_auxiliary_tx(first_tx);

        let (second_tx, mut second_rx) = tokio_unbounded_channel::<AuxiliaryEvent>();
        register_auxiliary_tx(second_tx);

        assert!(first_rx.recv().await.is_none());

        send_auxiliary(AuxiliaryEvent::Shutdown);
        assert!(matches!(
            second_rx.recv().await,
            Some(AuxiliaryEvent::Shutdown)
        ));
    }

    /// Unchanged diagnostics are suppressed, so notification counts cannot
    /// signal that refresh work completed. Empty results publish only to clear
    /// diagnostics the client is showing.
    #[tokio::test]
    async fn test_only_changed_diagnostics_reach_the_client() {
        let client = TestClient::new(&[]).await;
        let mut auxiliary =
            AuxiliaryState::new(client.client(), TestHandlers::HOST_PROFILE.background);

        for diagnostics in [
            vec![diagnostic("first")],
            vec![diagnostic("first")],
            vec![diagnostic("second")],
            vec![],
            vec![],
        ] {
            auxiliary
                .publish_diagnostics(publication(diagnostics))
                .await;
        }
        client.flush().await;

        let notifications = client.notifications();
        let methods: Vec<&str> = notifications
            .iter()
            .map(|(method, _params)| method.as_str())
            .collect();
        assert_eq!(methods, vec![
            "textDocument/publishDiagnostics",
            "textDocument/publishDiagnostics",
            "textDocument/publishDiagnostics",
        ]);

        let published: Vec<Vec<&str>> = notifications
            .iter()
            .map(|(_method, params)| messages(params))
            .collect();
        assert_eq!(published, vec![vec!["first"], vec!["second"], vec![]]);
    }

    /// A default package's `NAMESPACE` has no attach site in the user's code.
    /// Its read failure shows at the top of each open document, not on the
    /// installed file, and clears with the document's next refresh.
    #[tokio::test]
    async fn test_siteless_namespace_failure_shows_atop_each_document() {
        let client = TestClient::new(&[]).await;
        let mut auxiliary =
            AuxiliaryState::new(client.client(), TestHandlers::HOST_PROFILE.background);
        let mut state = global_state();
        let mut rx = state.install_auxiliary().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let package = library.join("utils");
        DescriptionWriter::new()
            .package("utils")
            .version("1.0")
            .write_installed(&package);
        let namespace = package.join("NAMESPACE");
        state
            .world
            .db_mut()
            .set_library_paths(std::slice::from_ref(&library));
        for script in ["a.R", "b.R"] {
            let url = Url::from_file_path(dir.path().join(script)).unwrap();
            let path = FilePath::from_url(&url);
            let file = state
                .world
                .db_mut()
                .upsert_editor(path.clone(), "x <- 1".to_owned());
            state
                .world
                .insert_open_file(url.to_uri().unwrap(), path, file, None);
        }

        let ready = |event: &Event<CancellingHandlers>| {
            matches!(event, Event::Core(CoreEvent::DiagnosticsReady(_)))
        };
        state.refresh_if_due();
        for _ in 0..2 {
            let event = state.take_event(ready).await;
            state.handle_event_once(event).await;
        }

        std::fs::write(&namespace, "export(ok)\n").unwrap();
        state.world.db_mut().set_library_paths(&[library]);
        state.refresh_if_due();
        for _ in 0..2 {
            let event = state.take_event(ready).await;
            state.handle_event_once(event).await;
        }

        while !rx.is_empty() {
            let _ = auxiliary.handle_next_event(&mut rx).await;
        }
        client.flush().await;
        let published: Vec<_> = client
            .notifications()
            .into_iter()
            .filter_map(|(method, params)| {
                (method == "textDocument/publishDiagnostics").then_some(params)
            })
            .collect();
        assert_eq!(published.len(), 4);

        // The pool answers each batch's documents in either order.
        let uris = |batch: &[Value]| {
            let mut uris: Vec<String> = batch
                .iter()
                .map(|params| params["uri"].as_str().unwrap().to_owned())
                .collect();
            uris.sort();
            uris
        };
        let scripts: Vec<String> = ["a.R", "b.R"]
            .iter()
            .map(|script| {
                Url::from_file_path(dir.path().join(script))
                    .unwrap()
                    .to_string()
            })
            .collect();
        let (failing, recovered) = published.split_at(2);
        assert_eq!(uris(failing), scripts);
        assert_eq!(uris(recovered), scripts);

        for params in failing {
            assert_eq!(messages(params).len(), 1);
            assert!(messages(params)[0].starts_with("Failed to read"));
            let diagnostic = &params["diagnostics"][0];
            assert_eq!(diagnostic["severity"], 1);
            assert_eq!(diagnostic["range"]["start"]["line"], 0);
            assert_eq!(diagnostic["range"]["start"]["character"], 0);
        }
        for params in recovered {
            assert!(messages(params).is_empty());
        }
    }

    fn messages(params: &Value) -> Vec<&str> {
        params["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|diagnostic| diagnostic["message"].as_str().unwrap())
            .collect()
    }

    fn diagnostic(message: &str) -> Diagnostic {
        Diagnostic {
            message: String::from(message),
            ..Default::default()
        }
    }

    fn publication(diagnostics: Vec<Diagnostic>) -> DiagnosticsPublication {
        let url = Url::parse("file:///test.R").unwrap();
        DiagnosticsPublication {
            path: FilePath::from_url(&url),
            uri: url.to_uri().unwrap(),
            diagnostics,
            version: None,
        }
    }

    #[tokio::test]
    async fn test_failing_event_still_runs_a_deferred_refresh() {
        let _aux = init_aux_for_test();
        let mut state = global_state();
        let dir = tempfile::tempdir().unwrap();
        let unopened = dir.path().join("unopened.R");

        state
            .events_tx
            .send(did_change(&unopened, "y <- 2\n", 1))
            .unwrap();
        state
            .handle_event(did_open(&dir.path().join("script.R"), "x <- 1\n"))
            .await
            .0
            .unwrap();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 0);
        assert_eq!(state.handlers.refreshes, 0);

        let failing = state.next_event().await;
        assert!(state.handle_event(failing).await.0.is_err());
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 1);
        assert_eq!(state.handlers.refreshes, 1);
    }

    #[tokio::test]
    async fn test_owed_refresh_runs_after_the_delay_despite_queued_events() {
        let _aux = init_aux_for_test();
        let mut state = global_state();
        let dir = tempfile::tempdir().unwrap();

        state
            .events_tx
            .send(did_change(&dir.path().join("queued.R"), "y <- 2\n", 1))
            .unwrap();
        state
            .handle_event(did_open(&dir.path().join("script.R"), "x <- 1\n"))
            .await
            .0
            .unwrap();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 0);
        assert_eq!(state.handlers.refreshes, 0);

        state.refresh_deferred_since = Some(Instant::now() - MAX_REFRESH_DELAY);
        state.refresh_if_due();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 1);
        assert_eq!(state.handlers.refreshes, 1);
        assert!(!state.events_rx.is_empty());

        state.refresh_if_due();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 1);
        assert_eq!(state.handlers.refreshes, 1);
    }

    /// Cancellation of the last queued event must still trigger the refresh
    /// deferred while that event was queued. No further event may arrive to
    /// trigger it.
    #[tokio::test]
    async fn test_cancelled_event_still_runs_a_deferred_refresh() {
        let _aux = init_aux_for_test();
        let mut state = global_state();
        let dir = tempfile::tempdir().unwrap();

        state.events_tx.send(Event::Host(Cancel)).unwrap();
        state
            .handle_event(did_open(&dir.path().join("script.R"), "x <- 1\n"))
            .await
            .0
            .unwrap();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 0);
        assert_eq!(state.handlers.refreshes, 0);

        let cancelled = state.next_event().await;
        state.handle_event(cancelled).await.0.unwrap();
        assert_eq!(state.lsp_state.diagnostics_metrics.batches, 1);
        assert_eq!(state.handlers.refreshes, 1);
    }

    /// After a reconnect, the older session can still publish while it tears
    /// down. Its diagnostics must stay on its own channel, even though the
    /// newer session now owns the process-global sender.
    #[tokio::test]
    async fn test_older_session_publishes_diagnostics_to_its_own_channel() {
        let mut older = global_state();
        let mut older_rx = older.install_auxiliary().unwrap();
        let mut newer = global_state();
        let mut newer_rx = newer.install_auxiliary().unwrap();

        older.diagnostics_publisher.publish(publication(Vec::new()));
        send_auxiliary(AuxiliaryEvent::Log(MessageType::INFO, "log".to_string()));

        let Ok(AuxiliaryEvent::PublishDiagnostics(_)) = older_rx.try_recv() else {
            panic!("expected the older session's diagnostics on its own channel");
        };
        assert!(older_rx.try_recv().is_err());

        let Ok(AuxiliaryEvent::Log(..)) = newer_rx.try_recv() else {
            panic!("expected logs on the newer session's channel");
        };
        assert!(newer_rx.try_recv().is_err());
    }

    fn global_state() -> GlobalState<CancellingHandlers> {
        GlobalState::from_parts(
            CancellingHandlers::default(),
            test_client(),
            WorldState::default(),
            LspState::new(),
        )
    }

    /// A host whose only event unwinds with a Salsa cancellation, as a handler
    /// does when a database write cancels its query.
    #[derive(Debug, Default)]
    struct CancellingHandlers {
        refreshes: usize,
    }

    #[derive(Debug)]
    struct Cancel;

    impl Handlers for CancellingHandlers {
        type Request = Infallible;
        type Response = Infallible;
        type Event = Cancel;

        const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

        fn server_info(&self) -> ServerInfo {
            ServerInfo {
                name: String::from("Cancelling test host"),
                version: None,
            }
        }

        fn request(
            &self,
            request: Infallible,
            _cx: &RequestContext<'_, Cancel>,
        ) -> LspResult<Infallible> {
            match request {}
        }

        fn world_changed(&mut self, _cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
            self.refreshes += 1;
            Ok(())
        }

        fn event(
            &mut self,
            _event: Cancel,
            _cx: &mut EventContext<'_, Self>,
        ) -> anyhow::Result<()> {
            std::panic::resume_unwind(Box::new(salsa::Cancelled::PendingWrite))
        }
    }

    /// A host with two request kinds, which panic reports must tell apart.
    #[derive(Debug)]
    struct TwoRequestHandlers;

    #[derive(Debug)]
    enum TwoRequests {
        First,
        Second,
    }

    impl Handlers for TwoRequestHandlers {
        type Request = TwoRequests;
        type Response = ();
        type Event = Infallible;

        const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

        fn server_info(&self) -> ServerInfo {
            ServerInfo {
                name: String::from("Two-request test host"),
                version: None,
            }
        }

        fn request(
            &self,
            _request: TwoRequests,
            _cx: &RequestContext<'_, Infallible>,
        ) -> LspResult<()> {
            Ok(())
        }

        fn event(
            &mut self,
            event: Infallible,
            _cx: &mut EventContext<'_, Self>,
        ) -> anyhow::Result<()> {
            match event {}
        }
    }

    #[test]
    fn test_request_kind_tells_host_requests_apart() {
        let first = request_kind::<TwoRequestHandlers>(&LspRequest::Host(TwoRequests::First));
        let second = request_kind::<TwoRequestHandlers>(&LspRequest::Host(TwoRequests::Second));

        assert_eq!(
            first,
            request_kind::<TwoRequestHandlers>(&LspRequest::Host(TwoRequests::First))
        );
        assert_ne!(first, second);
    }

    #[test]
    fn test_salsa_cancellation_is_not_classified_as_event_panic() {
        let payload = Box::new(salsa::Cancelled::PendingWrite);
        let outcome = classify_event_unwind(payload);

        assert!(matches!(outcome, EventUnwind::Cancelled));
    }

    #[test]
    fn test_genuine_panic_is_classified_as_event_panic() {
        let payload = Box::new(String::from("oh no"));
        let outcome = classify_event_unwind(payload);

        let EventUnwind::Panicked(payload) = outcome else {
            panic!("Expected a panic");
        };
        assert_eq!(crate::panic::message(&payload), "oh no");
    }

    /// A `salsa::Cancelled` re-raised out of a request handler (by `r_task`,
    /// after catching it on the R thread) must not crash the LSP. `respond`
    /// recognises the payload and answers `ContentModified` so the client
    /// re-requests, rather than taking the panic-is-a-crash path.
    #[test]
    fn test_cancelled_request_reports_content_modified() {
        let mut state = WorldState::default();
        let uri = Url::parse("file:///test.R").unwrap();
        let file = state
            .db_mut()
            .upsert_editor(FilePath::from_url(&uri), "foo".to_string());
        state.insert_open_file(uri.to_uri().unwrap(), FilePath::from_url(&uri), file, None);

        let snapshot = state.snapshot();
        snapshot.cancellation_token().cancel();

        let (response_tx, mut response_rx) =
            tokio_unbounded_channel::<RequestResponse<TestHandlers>>();
        respond(
            response_tx,
            || {
                let _ = file.line_index(snapshot.db());
                Ok(LspResponse::Hover(None))
            },
            |response| response,
        );

        let response = response_rx.try_recv().unwrap();
        let RequestResponse::Result(Err(LspError::JsonRpc(error))) = response else {
            panic!("Expected a jsonrpc error response");
        };
        assert_eq!(error.code, jsonrpc::ErrorCode::ContentModified);
    }

    /// The central diagnostics refresh keys off the oak revision advancing
    /// across a loop tick, so an oak write must bump the revision. This pins
    /// that assumption: if a salsa upgrade changed it, the refresh would
    /// silently stop firing.
    #[test]
    fn test_oak_write_advances_revision() {
        let mut state = WorldState::default();
        let before = state.revision();
        state.db_mut().upsert_editor(
            FilePath::from_url(&Url::parse("file:///a.R").unwrap()),
            "x <- 1".to_string(),
        );
        let after = state.revision();
        assert_ne!(before, after);
    }

    /// Session scopes and config are not oak inputs. Their changes rely on
    /// `bump_revision()` advancing the revision to trigger the central
    /// diagnostics refresh.
    #[test]
    fn test_bump_revision_advances_revision() {
        let mut state = WorldState::default();
        let before = state.revision();
        state.bump_revision();
        let after = state.revision();
        assert_ne!(before, after);
    }
}
