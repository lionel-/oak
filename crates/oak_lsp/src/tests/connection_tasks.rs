//! Test connection-task admission through `EventContext::try_spawn()` and
//! waiting for tasks in `serve()` and `LspSession::shutdown()`.

use std::convert::Infallible;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Barrier;
use std::time::Duration;

use oak_db::OakDatabase;
use serde_json::json;
use tokio::io::duplex;
use tokio::io::split;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::timeout;
use tower_lsp_server::ls_types::ServerInfo;

use crate::backend::serve;
use crate::backend::LspResult;
use crate::connection::ConnectionTasks;
use crate::environments::RExecutable;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::RequestContext;
use crate::harness::LspHarness;
use crate::harness::TestHandlers;
use crate::main_loop::Event;
use crate::panic;
use crate::panic::PanicPayload;
use crate::tests::utils::WireClient;

/// Bounds asynchronous waits and channel receives so a lost wakeup fails
/// rather than hangs.
const TIMEOUT: Duration = Duration::from_secs(5);

/// How long a future must stay pending to count as waiting on a gated task.
const STILL_PENDING: Duration = Duration::from_millis(100);

#[tokio::test]
async fn test_tasks_refuse_admission_after_stop() {
    let (stop, stopping) = watch::channel(false);
    let tasks = ConnectionTasks::new(stopping);
    let (first, first_ran) = flagged_task();
    assert!(tasks.try_spawn(first));

    stop.send_replace(true);
    let (second, second_ran) = flagged_task();
    assert!(!tasks.try_spawn(second));

    tasks.close_and_drain().await;
    assert!(first_ran.load(Ordering::SeqCst));
    assert!(!second_ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_tasks_refuse_admission_after_close() {
    let (_stop, stopping) = watch::channel(false);
    let tasks = ConnectionTasks::new(stopping);
    tasks.close_and_drain().await;

    let (task, ran) = flagged_task();
    assert!(!tasks.try_spawn(task));
    tokio::task::yield_now().await;
    assert!(!ran.load(Ordering::SeqCst));
}

/// A spawn racing stop and close is either awaited by the drain or refused
/// and never polled. It never runs untracked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_spawn_racing_close_is_drained_or_refused() {
    for _ in 0..200 {
        let (stop, stopping) = watch::channel(false);
        let tasks = Arc::new(ConnectionTasks::new(stopping));
        let barrier = Arc::new(Barrier::new(2));
        let (task, ran) = flagged_task();

        #[expect(
            clippy::disallowed_methods,
            reason = "The test joins the thread for its result and runs without a panic hook"
        )]
        let spawner = std::thread::spawn({
            let tasks = Arc::clone(&tasks);
            let barrier = Arc::clone(&barrier);
            move || {
                barrier.wait();
                tasks.try_spawn(task)
            }
        });
        barrier.wait();
        stop.send_replace(true);
        tasks.close_and_drain().await;

        // Read the flag before learning the outcome, so a task admitted after
        // the drain had nothing to await would show up as not having run.
        let ran_by_drain = ran.load(Ordering::SeqCst);
        let admitted = spawner.join().unwrap();
        assert_eq!(ran_by_drain, admitted);
        tokio::task::yield_now().await;
        assert_eq!(ran.load(Ordering::SeqCst), admitted);
    }
}

/// After `shutdown` and before `exit`, the transport is still open but the
/// connection is stopping, so admission is refused without running the
/// host's task factory.
#[tokio::test(flavor = "multi_thread")]
async fn test_serve_refuses_tasks_after_shutdown_before_exit() {
    let (mut server, mut client, events) = start_server().await;
    let wire = async {
        client
            .send(json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}))
            .await;
        let response = client.response().await;
        assert_eq!(response, json!({"jsonrpc": "2.0", "id": 2, "result": null}));

        let (gated, _release) = GatedTask::new();
        let built = Arc::clone(&gated.built);
        assert!(!gated.spawn(&events));
        assert!(!built.load(Ordering::SeqCst));

        let (stopping_tx, stopping_rx) = mpsc::channel();
        events
            .send(Event::Host(TaskEvent::IsStopping(stopping_tx)))
            .unwrap();
        assert!(stopping_rx.recv_timeout(TIMEOUT).unwrap());

        client
            .send(json!({"jsonrpc": "2.0", "method": "exit"}))
            .await;
    };
    let (served, ()) = timeout(TIMEOUT, async { tokio::join!(&mut server, wire) })
        .await
        .unwrap();
    assert!(served.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_serve_awaits_running_task_across_eof() {
    let (server, mut client, events) = start_server().await;
    let (gated, release) = GatedTask::new();
    let finished = Arc::clone(&gated.finished);
    assert!(gated.spawn(&events));

    client.write.shutdown().await.unwrap();
    assert!(assert_waits_for_task(server, release, &finished)
        .await
        .is_ok());
}

/// The main loop panics outside its per-event boundary, which unwinds the
/// handlers. The task set lives in `serve()`'s frame and is still drained.
#[cfg(feature = "testing")]
#[tokio::test(flavor = "multi_thread")]
async fn test_serve_awaits_running_task_across_main_loop_panic() {
    use crate::backend::ARK_TEST_PANIC_MAIN_LOOP;

    let (mut server, mut client, events) = start_server().await;
    let (gated, release) = GatedTask::new();
    let finished = Arc::clone(&gated.finished);
    assert!(gated.spawn(&events));

    client
        .send(json!({"jsonrpc": "2.0", "method": ARK_TEST_PANIC_MAIN_LOOP, "params": {}}))
        .await;

    // The main-loop thread waits for this acknowledgement before requesting
    // shutdown. Poll the server so it can write the crash report.
    let report = tokio::select! {
        _ = &mut server => panic!("Server stopped before reporting the crash"),
        report = timeout(TIMEOUT, client.response()) => report.unwrap(),
    };
    assert_eq!(report["method"], "window/showMessageRequest");
    client
        .send(json!({"jsonrpc": "2.0", "id": report["id"], "result": null}))
        .await;

    // The main loop reports its own crash, so `serve()` returns no panic.
    assert!(assert_waits_for_task(server, release, &finished)
        .await
        .is_ok());
}

/// If `on_start()` panics after task admission, `serve()` must still stop
/// and await the task, then return the panic.
#[tokio::test(flavor = "multi_thread")]
async fn test_serve_drains_task_admitted_before_setup_panic() {
    let (_client, server) = duplex(64 * 1024);
    let (read, write) = split(server);
    let (gated, release) = GatedTask::new();
    let finished = Arc::clone(&gated.finished);
    let server = serve(
        read,
        write,
        TaskHost,
        RExecutable::NotFound,
        move |events| {
            assert!(gated.spawn(events));
            panic!("Test panic in `on_start()`");
        },
        |builder| builder,
    );
    let Err(payload) = assert_waits_for_task(server, release, &finished).await else {
        panic!("Expected `serve()` to return the setup panic");
    };
    assert_eq!(panic::message(&payload), "Test panic in `on_start()`");
}

#[tokio::test]
async fn test_session_shutdown_drains_tasks() {
    let mut session = LspHarness::new(OakDatabase::new())
        .start_with_handlers(TaskHost, &[])
        .await;

    let (gated, release) = GatedTask::new();
    let finished = Arc::clone(&gated.finished);
    let (admitted_tx, admitted_rx) = mpsc::channel();
    session.enqueue(gated.event(admitted_tx));
    session.settle().await;
    assert!(admitted_rx.try_recv().unwrap());

    assert!(session.is_settled());

    assert_waits_for_task(session.shutdown(), release, &finished).await;

    let (gated, _release) = GatedTask::new();
    let (admitted_tx, admitted_rx) = mpsc::channel();
    session.enqueue(gated.event(admitted_tx));
    session.settle().await;
    assert!(!admitted_rx.try_recv().unwrap());
}

async fn assert_waits_for_task<T>(
    future: impl Future<Output = T>,
    release: oneshot::Sender<()>,
    finished: &AtomicBool,
) -> T {
    let mut future = pin!(future);
    if timeout(STILL_PENDING, &mut future).await.is_ok() {
        panic!("Returned before the connection task finished");
    }
    assert!(!finished.load(Ordering::SeqCst));
    release.send(()).unwrap();
    let output = timeout(TIMEOUT, future).await.unwrap();
    assert!(finished.load(Ordering::SeqCst));
    output
}

async fn start_server() -> (
    impl Future<Output = Result<(), PanicPayload>> + Unpin,
    WireClient,
    UnboundedSender<Event<TaskHost>>,
) {
    let (client, server) = duplex(64 * 1024);
    let mut client = WireClient::new(client);
    let (read, write) = split(server);
    let (started_tx, started_rx) = oneshot::channel();
    let server = serve(
        read,
        write,
        TaskHost,
        RExecutable::NotFound,
        |events| {
            started_tx.send(events.clone()).unwrap();
        },
        |builder| builder,
    );

    // Poll `serve()` concurrently with `initialize`, or the client cannot
    // receive its reply.
    let mut server = Box::pin(server);
    let initialize = async {
        client
            .send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}}))
            .await;
        let response = client.response().await;
        assert_eq!(response["id"], 1);
    };
    tokio::select! {
        _ = &mut server => panic!("Server stopped during `initialize`"),
        result = timeout(TIMEOUT, initialize) => result.unwrap(),
    }
    let events = started_rx.await.unwrap();
    (server, client, events)
}

fn flagged_task() -> (impl Future<Output = ()> + Send + 'static, Arc<AtomicBool>) {
    let ran = Arc::new(AtomicBool::new(false));
    let task = {
        let ran = Arc::clone(&ran);
        async move { ran.store(true, Ordering::SeqCst) }
    };
    (task, ran)
}

/// A connection task that waits for the stop signal and then for its gate,
/// so a test controls when it finishes after the connection stops.
struct GatedTask {
    gate: oneshot::Receiver<()>,
    /// Set when `try_spawn()` calls the factory that builds the task.
    built: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl GatedTask {
    fn new() -> (Self, oneshot::Sender<()>) {
        let (release, gate) = oneshot::channel();
        let task = Self {
            gate,
            built: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
        };
        (task, release)
    }

    /// Post the task to the main loop and wait for its admission decision.
    /// Blocks the calling thread. The main loop handles admission on its
    /// own thread.
    fn spawn(self, events: &UnboundedSender<Event<TaskHost>>) -> bool {
        let (admitted_tx, admitted_rx) = mpsc::channel();
        events.send(self.event(admitted_tx)).unwrap();
        admitted_rx.recv_timeout(TIMEOUT).unwrap()
    }

    fn event(self, admitted: mpsc::Sender<bool>) -> Event<TaskHost> {
        Event::Host(TaskEvent::Spawn {
            task: self,
            admitted,
        })
    }
}

#[derive(Debug)]
enum TaskEvent {
    Spawn {
        task: GatedTask,
        admitted: mpsc::Sender<bool>,
    },
    IsStopping(mpsc::Sender<bool>),
}

impl std::fmt::Debug for GatedTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GatedTask")
    }
}

#[derive(Debug)]
struct TaskHost;

impl Handlers for TaskHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = TaskEvent;

    const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

    fn server_info(&self) -> ServerInfo {
        TestHandlers.server_info()
    }

    fn request(
        &self,
        request: Infallible,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: TaskEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {
            TaskEvent::Spawn { task, admitted } => {
                let GatedTask {
                    gate,
                    built,
                    finished,
                } = task;
                let spawned = cx.try_spawn(move |connection| {
                    built.store(true, Ordering::SeqCst);
                    async move {
                        let mut stopping = connection.stopping;
                        stopping.wait_for(|stopping| *stopping).await.unwrap();
                        gate.await.unwrap();
                        finished.store(true, Ordering::SeqCst);
                    }
                });
                admitted.send(spawned)?;
            },
            TaskEvent::IsStopping(reply) => reply.send(cx.is_stopping())?,
        }
        Ok(())
    }
}
