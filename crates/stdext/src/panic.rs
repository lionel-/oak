//
// panic.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! Thread-local panic recovery boundaries for process-wide panic hooks.
//!
//! Hooks use `recovers_panic()` to decide whether to allow unwinding instead of
//! aborting. Boundary assertions use `in_catch_boundary()` to check whether a
//! boundary is declared, even when its recovery policy disallows unwinding.
//! Both read the same thread-local state so hooks and assertions agree about
//! which boundary is active.

use std::any::Any;
use std::cell::Cell;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::task::Poll;

#[cfg(feature = "tokio")]
use anyhow::anyhow;

pub type PanicPayload = Box<dyn Any + Send + 'static>;

/// The message out of a panic payload, for logging. Takes `&dyn Any` so it
/// serves both a `catch_unwind()` payload and `PanicHookInfo::payload()`.
///
/// `panic!()` boxes its message as `&str` when it has no arguments to format
/// and as `String` when it does, so both need handling. Anything else comes
/// from `panic_any()`.
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        msg.to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        String::from("(unknown panic payload)")
    }
}

/// Which builds a boundary recovers panics in.
#[derive(Clone, Copy)]
pub enum Recovery {
    /// Recover in every build.
    Always,
    /// Recover in release builds only, so a bug surfaces as an abort during
    /// development instead of being converted into an ordinary error. For
    /// example, Ark uses it for panics in R callbacks, which would otherwise
    /// surface as R errors.
    ReleaseOnly,
}

thread_local! {
    static BOUNDARY: Cell<Option<Recovery>> = const { Cell::new(None) };
}

/// Whether a `catch_unwind()` boundary is waiting to recover this panic.
pub fn recovers_panic() -> bool {
    match BOUNDARY.get() {
        None => false,
        Some(Recovery::Always) => true,
        Some(Recovery::ReleaseOnly) => !cfg!(debug_assertions),
    }
}

/// Whether a `catch_unwind()` boundary is declared on this thread. Unlike
/// [`recovers_panic()`], this includes `ReleaseOnly` boundaries in debug builds,
/// which abort rather than recover.
pub fn in_catch_boundary() -> bool {
    BOUNDARY.get().is_some()
}

/// Assert that code which can panic by design runs inside a declared `catch_unwind()`
/// boundary, so its panics are recovered rather than aborting the process. For
/// example, Ark asserts this in Salsa database access, which panics on query
/// cycles, and in `try_r_task()`, which re-raises panics from its closure on the
/// caller's thread.
///
/// Unit tests can invoke handlers without their normal boundaries. This macro
/// evaluates `cfg!(test)` in the calling crate to exempt those tests.
/// The `testing` feature gives no exemption, since a crate's dev-dependency on
/// itself can enable it for integration tests and benchmarks too. Those callers
/// must enter a boundary, for example with `test_boundary()`.
#[macro_export]
macro_rules! assert_in_catch_boundary {
    () => {
        if !(cfg!(test) || $crate::panic::in_catch_boundary()) {
            $crate::debug_panic!("assertion failed: cfg!(test) || in_catch_boundary()");
        }
    };
}

/// Allow synchronous harness code to unwind to the test or benchmark runner
/// instead of aborting in a hook that checks [`recovers_panic()`]. This guard
/// does not catch panics. Dropping it restores the previous boundary state.
///
/// Tests also enter it to satisfy [`assert_in_catch_boundary!()`] in code that
/// production reaches only through a recovery boundary. Enter it in the function
/// that reaches the asserting code: a test helper guards its own access, and a
/// test body guards itself only where it reaches that code directly. Guards nest,
/// so calling a guarded helper under a body guard is fine. Unit tests of the crate
/// that calls the assertion are exempt, but can still enter it so they keep
/// passing if the asserting code moves to another crate.
///
/// Keep the guard in a local variable. Each guard restores the state from when
/// it was created, so guards must drop in reverse order of creation, which a
/// guard stored in a fixture can't ensure.
///
/// Never hold this guard across `.await`: its state is thread-local, so unrelated
/// tasks could inherit it and the guard could be dropped on a different thread.
/// Async tests enter a separate guard for each synchronous section.
#[cfg(any(test, feature = "testing"))]
#[must_use]
pub fn test_boundary() -> CatchBoundary {
    catch_boundary(Recovery::Always)
}

/// Install a panic hook that aborts on unrecovered panics.
///
/// When [`recovers_panic()`] is false, call the previous hook and abort the
/// process. This makes a panic that escapes a worker's recovery boundary fail
/// the test process instead of only ending the worker thread.
#[cfg(any(test, feature = "testing"))]
pub fn install_abort_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        if recovers_panic() {
            return;
        }
        default_hook(panic_info);
        std::process::abort();
    }));
}

/// Restore this thread's boundary state when the returned guard drops, without
/// entering a boundary.
///
/// A foreign unwind or `longjmp` skips the destructors of the Rust frames it
/// crosses. If it skips a [`CatchBoundary`] guard, the thread stays marked as
/// recovering panics, so a later panic on it would unwind instead of aborting.
/// Hold this guard in a frame outside the jump's landing point so it drops
/// normally afterwards. For example, Ark holds it in the caller of `r_sandbox()`,
/// where R errors longjump to.
#[must_use]
pub fn preserve_boundary() -> CatchBoundary {
    CatchBoundary {
        previous: BOUNDARY.get(),
        _not_send: PhantomData,
    }
}

/// Runs `f` inside a `catch_unwind()` boundary. `Err` carries the panic message, and
/// unwind safety is asserted on the caller's behalf.
pub fn catch_unwind<T>(recovery: Recovery, f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind_payload(recovery, f).map_err(|payload| panic_message(payload.as_ref()))
}

/// [`catch_unwind()`] for a caller that hands the panic on to `resume_unwind()`
/// elsewhere, or that must classify the payload, and so needs the payload rather
/// than a message. For example, a typed payload such as `salsa::Cancelled` signals
/// cancellation rather than a bug.
#[expect(
    clippy::disallowed_methods,
    reason = "Declares the boundary around the catch"
)]
pub fn catch_unwind_payload<T>(
    recovery: Recovery,
    f: impl FnOnce() -> T,
) -> std::thread::Result<T> {
    let _boundary = catch_boundary(recovery);
    std::panic::catch_unwind(AssertUnwindSafe(f))
}

/// Recover panics while polling a future. Enter the recovery boundary for each poll so
/// unrelated work on the polling thread cannot inherit it.
pub async fn catch_unwind_async<T>(
    recovery: Recovery,
    future: impl Future<Output = T>,
) -> Result<T, String> {
    catch_unwind_async_payload(recovery, future)
        .await
        .map_err(|payload| panic_message(payload.as_ref()))
}

/// [`catch_unwind_async()`] for a caller that must classify the payload, for
/// example to tell a typed payload such as `salsa::Cancelled` from a genuine panic.
#[expect(
    clippy::disallowed_methods,
    reason = "Declares the boundary around each poll's catch"
)]
pub async fn catch_unwind_async_payload<T>(
    recovery: Recovery,
    future: impl Future<Output = T>,
) -> Result<T, PanicPayload> {
    let mut future = Box::pin(future);

    std::future::poll_fn(move |cx| {
        let _boundary = catch_boundary(recovery);

        match std::panic::catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await
}

/// Start a thread whose `body` runs inside a recovery boundary, and pass the
/// message of a panic in `body` to `on_panic`.
///
/// A boundary is thread-local, so the starting thread's boundary doesn't cover
/// the new thread, and a host whose panic hook aborts outside boundaries, as
/// Ark's does, would abort the process on a panic in `body`. Every thread and
/// task Oak starts goes through this function, [`spawn_blocking()`] or
/// [`spawn_task()`], which `clippy.toml` enforces by disallowing the bare spawn
/// functions.
///
/// `on_panic` runs inside its own boundary, and a panic there is logged.
///
/// A boundary covers the whole thread, not only `body` and `on_panic`:
/// `catch_unwind()` drops the panic payload after its own boundary closes, and
/// an unused `on_panic` drops when `body` returns. A panic in either drop, such
/// as a payload whose destructor panics, unwinds out of the thread and ends it
/// instead of aborting.
#[expect(
    clippy::disallowed_methods,
    reason = "The one place that starts threads"
)]
pub fn spawn_thread(
    builder: std::thread::Builder,
    body: impl FnOnce() + Send + 'static,
    on_panic: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    builder.spawn(move || {
        let _boundary = catch_boundary(Recovery::Always);
        // Rebound after the boundary so it drops before the boundary closes.
        let on_panic = on_panic;

        let Err(message) = catch_unwind(Recovery::Always, body) else {
            return;
        };
        if let Err(message) = catch_unwind(Recovery::Always, || on_panic(message)) {
            log::error!("Panic in a thread's panic handler: {message}");
        }
    })
}

/// Run `f` on Tokio's blocking pool inside a recovery boundary. A panic in `f`
/// is logged and becomes an error.
///
/// The awaiting task's boundary doesn't cover the blocking thread, see
/// [`spawn_thread()`], which also explains why the boundary covers the whole
/// task. A panic while dropping the payload becomes Tokio's `JoinError`. The
/// task starts when this function is called, so dropping the returned future
/// detaches the task without cancelling it.
///
/// The panic is logged here as well as returned, because a detached task's
/// error reaches no caller.
#[cfg(feature = "tokio")]
#[expect(
    clippy::disallowed_methods,
    reason = "The one place that starts blocking tasks"
)]
pub fn spawn_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> {
    let unrun = UnrunBoundary(Some(f));
    let task = tokio::task::spawn_blocking(move || {
        let _boundary = catch_boundary(Recovery::Always);
        let mut unrun = unrun;
        let Some(f) = unrun.0.take() else {
            return Err(anyhow!("Blocking task started twice"));
        };
        catch_unwind(Recovery::Always, f).map_err(|message| {
            log::error!("Blocking task panicked: {message}");
            anyhow!("Blocking task panicked: {message}")
        })
    });
    async move { task.await? }
}

/// Holds a blocking task's closure. If Tokio discards the task before it
/// runs, as it does with a task spawned once the runtime is shutting down,
/// the closure and its captures drop inside a recovery boundary.
#[cfg(feature = "tokio")]
struct UnrunBoundary<F>(Option<F>);

#[cfg(feature = "tokio")]
impl<F> Drop for UnrunBoundary<F> {
    fn drop(&mut self) {
        let _boundary = catch_boundary(Recovery::Always);
        self.0 = None;
    }
}

/// Start `task` on the current Tokio runtime inside a recovery boundary, and
/// pass the message of a panic in `task` to `on_panic`.
///
/// The spawning task's boundary doesn't cover the Tokio worker that polls
/// `task`, see [`spawn_thread()`]. The boundary is entered for each poll, so
/// unrelated tasks on the worker can't inherit it, and also while the task is
/// dropped, which an abort or runtime shutdown can do on any thread.
/// `on_panic` runs inside its own boundary, and a panic there is logged. A
/// panic while dropping the payload ends the task with Tokio's `JoinError`.
#[cfg(feature = "tokio")]
#[expect(
    clippy::disallowed_methods,
    reason = "The one place that starts async tasks on the current runtime"
)]
pub fn spawn_task(
    task: impl Future<Output = ()> + Send + 'static,
    on_panic: impl FnOnce(String) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(recovered_task(task, on_panic))
}

/// [`spawn_task()`] into `set`, on the runtime behind `runtime`.
#[cfg(feature = "tokio")]
#[expect(
    clippy::disallowed_methods,
    reason = "The one place that starts async tasks in a `JoinSet`"
)]
pub fn spawn_task_on(
    set: &mut tokio::task::JoinSet<()>,
    runtime: &tokio::runtime::Handle,
    task: impl Future<Output = ()> + Send + 'static,
    on_panic: impl FnOnce(String) + Send + 'static,
) -> tokio::task::AbortHandle {
    set.spawn_on(recovered_task(task, on_panic), runtime)
}

#[cfg(feature = "tokio")]
fn recovered_task(
    task: impl Future<Output = ()> + Send + 'static,
    on_panic: impl FnOnce(String) + Send + 'static,
) -> impl Future<Output = ()> + Send + 'static {
    TaskBoundary(Some(Box::pin(async move {
        let Err(message) = catch_unwind_async(Recovery::Always, task).await else {
            return;
        };
        if let Err(message) = catch_unwind(Recovery::Always, || on_panic(message)) {
            log::error!("Panic in a task's panic handler: {message}");
        }
    })))
}

/// Enters a recovery boundary for each poll of the wrapped future and while
/// dropping it. `Option` lets `Drop::drop()` take the future and drop it
/// before the boundary closes.
#[cfg(feature = "tokio")]
struct TaskBoundary<F>(Option<std::pin::Pin<Box<F>>>);

#[cfg(feature = "tokio")]
impl<F: Future<Output = ()>> Future for TaskBoundary<F> {
    type Output = ();

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<()> {
        let _boundary = catch_boundary(Recovery::Always);
        let Some(future) = self.0.as_mut() else {
            return Poll::Ready(());
        };
        let poll = future.as_mut().poll(cx);
        if poll.is_ready() {
            self.0 = None;
        }
        poll
    }
}

#[cfg(feature = "tokio")]
impl<F> Drop for TaskBoundary<F> {
    fn drop(&mut self) {
        let _boundary = catch_boundary(Recovery::Always);
        self.0 = None;
    }
}

pub fn message(payload: &PanicPayload) -> String {
    panic_message(payload.as_ref())
}

/// Guard that preserves a `catch_unwind()` recovery boundary for the panic hook.
///
/// Restores the preceding flag in `Drop::drop()` so a nested boundary cannot disable an
/// outer boundary.
///
/// The guard is neither `Send` nor `Sync`. Its `Drop::drop()` restores the state
/// of whichever thread drops it, so a guard dropped on another thread would leave
/// its own thread's boundary in place:
///
/// ```compile_fail,E0277
/// fn assert_send<T: Send>() {}
/// assert_send::<stdext::panic::CatchBoundary>();
/// ```
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<stdext::panic::CatchBoundary>();
/// ```
pub struct CatchBoundary {
    previous: Option<Recovery>,
    // The raw pointer opts out of `Send` and `Sync`, see above.
    _not_send: PhantomData<*const ()>,
}

impl Drop for CatchBoundary {
    fn drop(&mut self) {
        BOUNDARY.set(self.previous);
    }
}

/// Prevent the hook from aborting a panic handled by `catch_unwind()`.
fn catch_boundary(recovery: Recovery) -> CatchBoundary {
    let previous = BOUNDARY.get();
    BOUNDARY.set(Some(recovery));
    CatchBoundary {
        previous,
        _not_send: PhantomData,
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "Tests of the boundary itself catch panics without declaring one"
)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn test_panic_message_handles_both_payload_types() {
        let unformatted = std::panic::catch_unwind(|| panic!("plain")).unwrap_err();
        assert_eq!(panic_message(unformatted.as_ref()), "plain");

        let formatted = std::panic::catch_unwind(|| panic!("formatted {}", 1)).unwrap_err();
        assert_eq!(panic_message(formatted.as_ref()), "formatted 1");

        let other = std::panic::catch_unwind(|| std::panic::panic_any(42u8)).unwrap_err();
        assert_eq!(panic_message(other.as_ref()), "(unknown panic payload)");
    }

    #[test]
    fn test_recovers_panic_false_without_boundary() {
        assert!(!recovers_panic());
    }

    #[test]
    fn test_recovers_panic_true_inside_always_boundary() {
        let _boundary = catch_boundary(Recovery::Always);
        assert!(recovers_panic());
    }

    #[test]
    fn test_nested_always_boundary_recovers_inside_release_only() {
        let _outer = catch_boundary(Recovery::ReleaseOnly);
        {
            let _inner = catch_boundary(Recovery::Always);
            assert!(recovers_panic());
        }
        assert_eq!(recovers_panic(), !cfg!(debug_assertions));
    }

    #[test]
    fn test_dropping_boundary_leaves_none() {
        {
            let _boundary = catch_boundary(Recovery::Always);
            assert!(recovers_panic());
        }
        assert!(!recovers_panic());
    }

    #[test]
    fn test_in_catch_boundary_ignores_recovery_kind() {
        assert!(!in_catch_boundary());

        let _boundary = catch_boundary(Recovery::ReleaseOnly);
        assert!(in_catch_boundary());
    }

    #[test]
    fn test_test_boundary_restores_scope() {
        assert!(!in_catch_boundary());
        {
            let _boundary = test_boundary();
            assert!(recovers_panic());
        }
        assert!(!in_catch_boundary());
    }

    #[test]
    fn test_test_boundary_restores_outer_boundary() {
        let _outer = catch_boundary(Recovery::ReleaseOnly);
        {
            let _boundary = test_boundary();
            assert!(recovers_panic());
        }
        assert!(matches!(BOUNDARY.get(), Some(Recovery::ReleaseOnly)));
    }

    #[test]
    fn test_test_boundary_propagates_panic_and_restores_outer_boundary() {
        let _outer = catch_boundary(Recovery::ReleaseOnly);
        let result = std::panic::catch_unwind(|| {
            let _boundary = test_boundary();
            assert!(recovers_panic());
            panic!("harness panic");
        });
        let Err(payload) = result else {
            panic!("Expected a panic payload");
        };
        assert_eq!(message(&payload), "harness panic");
        assert!(matches!(BOUNDARY.get(), Some(Recovery::ReleaseOnly)));
    }

    #[test]
    fn test_preserve_boundary_restores_state_after_skipped_guard() {
        let _outer = catch_boundary(Recovery::ReleaseOnly);
        {
            let _preserved = preserve_boundary();

            // Stands in for an R longjump skipping the guard's destructor
            std::mem::forget(catch_boundary(Recovery::Always));
            assert!(recovers_panic());
        }
        assert!(matches!(BOUNDARY.get(), Some(Recovery::ReleaseOnly)));
    }

    #[test]
    fn test_catch_unwind_passes_through_ok() {
        let result = catch_unwind(Recovery::Always, || 1 + 1);
        assert_eq!(result, Ok(2));
    }

    #[test]
    fn test_catch_unwind_converts_panic_to_message() {
        let result = catch_unwind(Recovery::Always, || panic!("oh no"));
        assert_eq!(result, Err(String::from("oh no")));
    }

    #[test]
    fn test_catch_unwind_payload_preserves_panic_payload() {
        let result = catch_unwind_payload(Recovery::Always, || panic!("oh no"));
        let Err(payload) = result else {
            panic!("Expected a panic payload");
        };
        assert_eq!(message(&payload), "oh no");
    }

    #[tokio::test]
    async fn test_catch_unwind_async_passes_through_ok() {
        let result = catch_unwind_async(Recovery::Always, async { 1 + 1 }).await;
        assert_eq!(result, Ok(2));
    }

    #[tokio::test]
    async fn test_catch_unwind_async_converts_panic_to_message() {
        let result = catch_unwind_async(Recovery::Always, async { panic!("oh no") }).await;
        assert_eq!(result, Err(String::from("oh no")));
    }

    #[tokio::test]
    async fn test_catch_unwind_async_payload_preserves_panic_payload() {
        let result = catch_unwind_async_payload(Recovery::Always, async { panic!("oh no") }).await;
        let Err(payload) = result else {
            panic!("Expected a panic payload");
        };
        assert_eq!(message(&payload), "oh no");
    }

    /// Selects the scenario `test_abort_hook_child()` runs when this test binary
    /// is re-run as a child process. Unset in a normal test run.
    const ABORT_CHILD_ENV: &str = "STDEXT_TEST_ABORT_HOOK_CHILD";
    const ABORT_CHILD_RECOVERED: &str = "abort hook child recovered";

    #[test]
    fn test_abort_hook_child() {
        let Ok(mode) = std::env::var(ABORT_CHILD_ENV) else {
            return;
        };
        install_abort_hook();

        match mode.as_str() {
            "unrecovered" => panic!("unrecovered panic"),
            "recovered" => {
                let result = catch_unwind(Recovery::Always, || panic!("recovered panic"));
                assert_eq!(result, Err(String::from("recovered panic")));
                println!("{ABORT_CHILD_RECOVERED}");
            },
            "thread" => {
                let (message_tx, message_rx) = std::sync::mpsc::channel();
                let thread = spawn_thread(
                    std::thread::Builder::new(),
                    || panic!("thread panic"),
                    move |message| message_tx.send(message).unwrap(),
                )
                .unwrap();
                thread.join().unwrap();
                assert_eq!(message_rx.recv().unwrap(), "thread panic");
                println!("{ABORT_CHILD_RECOVERED}");
            },
            "panic handler" => {
                let thread = spawn_thread(
                    std::thread::Builder::new(),
                    || panic!("thread panic"),
                    |_message| panic!("handler panic"),
                )
                .unwrap();
                thread.join().unwrap();
                println!("{ABORT_CHILD_RECOVERED}");
            },
            "thread payload" => {
                let thread = spawn_thread(
                    std::thread::Builder::new(),
                    || std::panic::panic_any(PanicOnDrop),
                    |_message| {},
                )
                .unwrap();
                // The payload's destructor panics after `body`'s boundary
                // closes, which ends the thread under the thread's boundary.
                assert!(thread.join().is_err());
                println!("{ABORT_CHILD_RECOVERED}");
            },
            "unused handler" => {
                let guard = PanicOnDrop;
                let thread = spawn_thread(
                    std::thread::Builder::new(),
                    || {},
                    move |_message| {
                        let _guard = &guard;
                    },
                )
                .unwrap();
                assert!(thread.join().is_err());
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "blocking payload" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let result = runtime.block_on(async {
                    spawn_blocking(|| -> u8 { std::panic::panic_any(PanicOnDrop) }).await
                });
                assert!(result.is_err());
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "blocking" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                // `spawn_blocking()` starts the task when called, so it must
                // be called inside the runtime.
                let result = runtime.block_on(async {
                    spawn_blocking(|| -> u8 { panic!("blocking panic") }).await
                });
                let Err(err) = result else {
                    panic!("Expected an error");
                };
                assert_eq!(err.to_string(), "Blocking task panicked: blocking panic");
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "discarded blocking" => {
                // A runtime that has shut down discards a new blocking task
                // without running it, dropping the closure on this thread.
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let handle = runtime.handle().clone();
                runtime.shutdown_background();
                let _runtime = handle.enter();
                let guard = PanicOnDrop;
                drop(spawn_blocking(move || {
                    let _guard = &guard;
                }));
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "task" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let (message_tx, message_rx) = std::sync::mpsc::channel();
                let joined = runtime.block_on(async {
                    spawn_task(async { panic!("task panic") }, move |message| {
                        message_tx.send(message).unwrap()
                    })
                    .await
                });
                assert!(joined.is_ok());
                assert_eq!(message_rx.recv().unwrap(), "task panic");
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "task in set" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let (message_tx, message_rx) = std::sync::mpsc::channel();
                let mut set = tokio::task::JoinSet::new();
                spawn_task_on(
                    &mut set,
                    runtime.handle(),
                    async { panic!("task panic") },
                    move |message| message_tx.send(message).unwrap(),
                );
                let joined = runtime.block_on(set.join_next()).unwrap();
                assert!(joined.is_ok());
                assert_eq!(message_rx.recv().unwrap(), "task panic");
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "task payload" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let joined = runtime.block_on(async {
                    spawn_task(async { std::panic::panic_any(PanicOnDrop) }, |_message| {}).await
                });
                assert!(joined.is_err());
                println!("{ABORT_CHILD_RECOVERED}");
            },
            #[cfg(feature = "tokio")]
            "aborted task" => {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let joined = runtime.block_on(async {
                    let guard = PanicOnDrop;
                    let task = spawn_task(
                        async move {
                            let _guard = guard;
                            std::future::pending::<()>().await
                        },
                        |_message| {},
                    );
                    task.abort();
                    task.await
                });
                // The guard's destructor panics while the aborted task drops.
                assert!(joined.is_err());
                println!("{ABORT_CHILD_RECOVERED}");
            },
            _ => panic!("Unknown mode: {mode}"),
        }
    }

    #[test]
    fn test_install_abort_hook_aborts_unrecovered_panic() {
        let output = run_abort_hook_child("unrecovered");

        // `SIGABRT`, without depending on `libc` for one constant
        #[cfg(unix)]
        assert_eq!(output.status.signal(), Some(6));
        #[cfg(not(unix))]
        assert!(!output.status.success());
    }

    #[test]
    fn test_install_abort_hook_lets_boundary_recover() {
        let output = run_abort_hook_child("recovered");
        assert!(output.status.success());

        // Rules out a child that ran no test because the filter matched nothing
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(ABORT_CHILD_RECOVERED));
    }

    #[test]
    fn test_spawn_thread_recovers_body_panic() {
        assert_child_recovered("thread");
    }

    #[test]
    fn test_spawn_thread_recovers_panic_handler_panic() {
        assert_child_recovered("panic handler");
    }

    #[test]
    fn test_spawn_thread_recovers_panicking_payload_drop() {
        assert_child_recovered("thread payload");
    }

    #[test]
    fn test_spawn_thread_recovers_panicking_unused_handler_drop() {
        assert_child_recovered("unused handler");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_blocking_turns_panic_into_error() {
        assert_child_recovered("blocking");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_blocking_recovers_panicking_payload_drop() {
        assert_child_recovered("blocking payload");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_blocking_recovers_panicking_drop_of_discarded_task() {
        assert_child_recovered("discarded blocking");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_task_recovers_panic() {
        assert_child_recovered("task");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_task_on_recovers_panic() {
        assert_child_recovered("task in set");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_task_recovers_panicking_payload_drop() {
        assert_child_recovered("task payload");
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn test_spawn_task_recovers_panicking_drop_after_abort() {
        assert_child_recovered("aborted task");
    }

    /// Panics when dropped, so a panic with it as payload panics again when
    /// `catch_unwind()` drops the payload.
    struct PanicOnDrop;

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("Test panic while dropping");
        }
    }

    /// Run `mode` under the aborting hook, so a panic that escapes the spawned
    /// thread's boundary aborts the child instead of only ending that thread.
    fn assert_child_recovered(mode: &str) {
        let output = run_abort_hook_child(mode);
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(ABORT_CHILD_RECOVERED));
    }

    /// Re-run this test binary with only `test_abort_hook_child()`, so its panic
    /// hook and any abort stay in the child process.
    fn run_abort_hook_child(mode: &str) -> std::process::Output {
        let exe = std::env::current_exe().unwrap();
        std::process::Command::new(exe)
            .args([
                "panic::tests::test_abort_hook_child",
                "--exact",
                "--nocapture",
            ])
            .env(ABORT_CHILD_ENV, mode)
            .output()
            .unwrap()
    }

    /// Stands in for a typed unwind payload such as `salsa::Cancelled`.
    struct Cancelled;

    #[tokio::test]
    async fn test_catch_unwind_async_payload_preserves_typed_payload() {
        let result = catch_unwind_async_payload(Recovery::Always, async {
            std::panic::resume_unwind(Box::new(Cancelled))
        })
        .await;

        let Err(payload) = result else {
            panic!("Expected a cancellation payload");
        };
        assert!(payload.is::<Cancelled>());
    }
}
