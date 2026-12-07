//! Tasks owned by [`serve()`](crate::backend::serve()) for a real transport
//! or by `LspSession` for a test connection.

use std::future::Future;
use std::sync::Mutex;
use std::sync::PoisonError;

use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::handlers::HostEventSender;
use crate::panic;
use crate::panic::Recovery;

/// A connection task's event sender and stop signal. The signal becomes true
/// at the LSP `shutdown` request, input EOF, or the end of the transport.
pub struct ConnectionHandle<E> {
    pub events: HostEventSender<E>,
    pub stopping: watch::Receiver<bool>,
}

/// The set of tasks admitted on a connection.
///
/// Setting `stopping` refuses new tasks before the transport ends, for
/// example between `shutdown` and `exit`. Once serving ends,
/// [`Self::close_and_drain()`] closes the set and awaits its tasks.
///
/// The connection's owner holds the set because the main-loop OS thread is
/// signalled but not joined. A panic outside its per-event recovery boundary
/// unwinds the handlers, but must not prevent the owner from awaiting tasks.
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
    /// The set's lock and the `watch` read guard order admission against
    /// stopping. If insertion wins, [`Self::close_and_drain()`] awaits the
    /// task. If stopping wins, admission is refused. The future is already
    /// built and spawning does not poll it on the calling thread.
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
    /// Only the first call waits. It takes the set, so later or concurrent
    /// calls return immediately.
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
