//! Tasks scoped to one connection, owned by whoever owns the connection's
//! lifecycle: `serve()` for a real transport, `LspSession` for the harness.

use std::future::Future;
use std::sync::Mutex;
use std::sync::PoisonError;

use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::handlers::HostEventSender;
use crate::panic;
use crate::panic::Recovery;

/// What a connection task receives: the main loop's event sender, and the
/// connection's stop signal, which becomes true at the LSP `shutdown`
/// request, input EOF, or the end of the transport.
pub struct ConnectionHandle<E> {
    pub events: HostEventSender<E>,
    pub stopping: watch::Receiver<bool>,
}

/// The set of tasks admitted on a connection.
///
/// Admission has two closing transitions. Stop (`stopping` becomes true)
/// refuses new tasks while the set is still open, which can happen well
/// before the transport ends, for example between `shutdown` and `exit`.
/// [`Self::close_and_drain()`] then takes the set and awaits every admitted
/// task.
///
/// The set lives in the frame of the connection's owner rather than in the
/// handlers or the main loop, because the main loop runs on an OS thread that
/// is signalled but not joined, and a main-loop panic outside the per-event
/// boundary unwinds the handlers.
#[derive(Debug)]
pub(crate) struct ConnectionTasks {
    tasks: Mutex<Option<JoinSet<()>>>,
    stopping: watch::Receiver<bool>,
    runtime: Handle,
}

impl ConnectionTasks {
    /// Must be called within a Tokio runtime, which runs the admitted tasks.
    pub(crate) fn new(stopping: watch::Receiver<bool>) -> Self {
        Self {
            tasks: Mutex::new(Some(JoinSet::new())),
            stopping,
            runtime: Handle::current(),
        }
    }

    pub(crate) fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    pub(crate) fn stopping(&self) -> watch::Receiver<bool> {
        self.stopping.clone()
    }

    /// Spawn `task` unless the connection is stopping or the set is closed.
    /// Returns whether `task` was admitted. A refused `task` is dropped
    /// without being polled.
    ///
    /// The stop check and the insertion happen under the set's lock and the
    /// `watch` read guard, so a concurrent stop is ordered either after the
    /// insertion, and [`Self::close_and_drain()`] awaits the task, or before
    /// the check, and the task is refused. No caller code runs under either
    /// lock: `task` is already built and spawning doesn't poll it.
    pub(crate) fn try_spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return false;
        };
        let stopping = self.stopping.borrow();
        if *stopping {
            return false;
        }
        while let Some(result) = tasks.try_join_next() {
            log_join_error(result);
        }

        // A panic in a task would otherwise reach the host's panic hook, which
        // aborts the process outside a recovery boundary.
        tasks.spawn_on(
            async move {
                if let Err(message) = panic::catch_unwind_async(Recovery::Always, task).await {
                    log::error!("Connection task panicked: {message}");
                }
            },
            &self.runtime,
        );
        true
    }

    /// Close admission and await every admitted task. Call once the stop
    /// signal is set, since tasks are expected to finish promptly after it.
    ///
    /// Only the first call waits: it takes the set, so a later call, or one
    /// racing it, returns immediately.
    pub(crate) async fn close_and_drain(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut tasks) = tasks else {
            return;
        };
        while let Some(result) = tasks.join_next().await {
            log_join_error(result);
        }
    }
}

fn log_join_error(result: Result<(), tokio::task::JoinError>) {
    if let Err(err) = result {
        log::error!("Connection task failed: {err:?}");
    }
}
