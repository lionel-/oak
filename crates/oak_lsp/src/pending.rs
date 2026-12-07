//! Pending LSP replies contain only a response sender and its response type.
//! The host owns the work and any parameters it needs to resume the request.

use std::any::Any;
use std::cell::Cell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use stdext::panic::spawn_task;
use tokio::task::JoinHandle;

use crate::backend::LspResponse;
use crate::backend::LspResult;
use crate::backend::RequestResponse;
use crate::handlers::Handlers;
use crate::main_loop::respond;
use crate::main_loop::Event;
use crate::main_loop::RequestKind;
use crate::main_loop::RequestOutcome;
use crate::main_loop::TokioUnboundedSender;
use crate::state::WorldState;

/// A response now, or a promise to complete it from a host event later.
pub enum Answer<T> {
    Ready(T),
    Pending(ReplyId<T>),
}

/// Identifies a pending request and carries its response type. It does not
/// hold a response channel or a world snapshot.
pub struct ReplyId<T> {
    key: ReplyKey,
    response: PhantomData<fn(T) -> T>,
}

impl<T> Copy for ReplyId<T> {}
impl<T> Clone for ReplyId<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> fmt::Debug for ReplyId<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ReplyId").field(&self.key.0).finish()
    }
}

/// A request's authority to issue one pending reply ID.
pub struct PendingIds(Cell<Option<ReplyKey>>);

impl PendingIds {
    pub(crate) fn new() -> Self {
        Self(Cell::new(None))
    }

    /// Authority outside a request, so a host's unit tests can build the
    /// waiters it keeps for pending replies. The core never registers IDs it
    /// issues, so they can't complete a reply.
    #[cfg(any(test, feature = "testing"))]
    pub fn for_testing() -> Self {
        Self::new()
    }

    /// Issue an ID for this request. Prepare the owned parameters and job data,
    /// then synchronously queue a host event with that data and the ID. Make
    /// the send the last fallible action and immediately return
    /// [`Answer::Pending`] on success. The core registers the reply before
    /// processing the event; if the handler fails instead, there is no reply
    /// to register and no cancellation callback for the queued waiter.
    ///
    /// Never retain a world snapshot while waiting. Do the lookup again inside
    /// [`PendingReplies::complete()`], which supplies the current world.
    ///
    /// Panics if called more than once for the same request.
    pub fn next_id<T>(&self) -> ReplyId<T> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        assert!(
            self.0.get().is_none(),
            "A request can issue only one reply ID"
        );
        let key = ReplyKey(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        self.0.set(Some(key));
        ReplyId {
            key,
            response: PhantomData,
        }
    }

    pub(crate) fn issued<T>(&self, id: ReplyId<T>) -> bool {
        self.0.get() == Some(id.key)
    }
}

/// Identifies a request whose client stopped waiting. A host can use it to
/// remove that waiter without cancelling work shared by other requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReplyKey(u64);

impl<T> ReplyId<T> {
    /// The untyped key for correlating cancellation with a host waiter.
    pub fn key(self) -> ReplyKey {
        self.key
    }
}

/// Access to pending replies while handling an event on the main loop.
pub struct PendingReplies<'a, H: Handlers> {
    pub(crate) world: &'a mut WorldState,
    pub(crate) responses: &'a mut PendingResponses<H>,
    pub(crate) reported_panics: &'a mut HashSet<RequestKind<H>>,
    pub(crate) report_panic: bool,
}

impl<H: Handlers> PendingReplies<'_, H> {
    pub fn is_waiting(&self, key: ReplyKey) -> bool {
        !self.responses.shut_down &&
            self.responses
                .entries
                .get(&key)
                .is_some_and(|entry| !entry.tx.is_closed())
    }

    /// Answer from the current world, under ordinary request recovery. If the
    /// client has stopped waiting or the reply is already complete, skip
    /// `resume`. Cancellation does not interrupt a running closure.
    pub fn complete<T: 'static>(
        &mut self,
        id: ReplyId<T>,
        resume: impl FnOnce(&WorldState) -> LspResult<T>,
    ) {
        let Some(entry) = self.responses.take_open(id.key) else {
            return;
        };
        // Registration checks that the ID was issued by this request; the
        // invariant T in ReplyId<T> then pairs it with this constructor.
        let Ok(convert) = entry.convert.downcast::<fn(T) -> LspResponse<H>>() else {
            panic!("Pending reply type does not match its ID");
        };
        let outcome = respond(entry.tx, || resume(self.world), *convert);
        if outcome == RequestOutcome::Panicked && self.reported_panics.insert(entry.kind) {
            self.report_panic = true;
        }
    }
}

pub(crate) struct PendingResponses<H: Handlers> {
    entries: HashMap<ReplyKey, PendingResponse<H>>,
    shut_down: bool,
}

impl<H: Handlers> Default for PendingResponses<H> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            shut_down: false,
        }
    }
}

impl<H: Handlers> PendingResponses<H> {
    pub(crate) fn is_shut_down(&self) -> bool {
        self.shut_down
    }

    pub(crate) fn register<T: 'static>(
        &mut self,
        id: ReplyId<T>,
        tx: TokioUnboundedSender<RequestResponse<H>>,
        kind: RequestKind<H>,
        convert: fn(T) -> LspResponse<H>,
        events: &TokioUnboundedSender<Event<H>>,
    ) {
        // A handler can enqueue its host event before returning Pending. The
        // loop processes it only after registration. If the receiver closed
        // before registration, `closed()` is already ready. Even if a host
        // completion gets processed first, `take_open` skips its closure.
        let watched_tx = tx.clone();
        let events = events.downgrade();
        let key = id.key;
        let watcher = spawn_task(
            async move {
                watched_tx.closed().await;
                let Some(events) = events.upgrade() else {
                    return;
                };
                if events.send(Event::CancelPendingReply(key)).is_err() {
                    log::trace!("LSP: Main loop stopped before pending reply cancellation");
                }
            },
            |message| log::error!("Panic in a pending reply's cancellation watcher: {message}"),
        );
        self.entries.insert(key, PendingResponse {
            tx,
            kind,
            convert: Box::new(convert),
            _watcher: AbortOnDrop(watcher),
        });
    }

    fn take_open(&mut self, key: ReplyKey) -> Option<PendingResponse<H>> {
        // Leave a closed entry for the cancellation event, which also tells
        // the host to remove its waiter.
        if self.entries.get(&key)?.tx.is_closed() {
            return None;
        }
        self.entries.remove(&key)
    }

    pub(crate) fn cancel(&mut self, key: ReplyKey) -> bool {
        self.entries.remove(&key).is_some()
    }

    pub(crate) fn shutdown(
        &mut self,
    ) -> impl Iterator<Item = (ReplyKey, TokioUnboundedSender<RequestResponse<H>>)> + '_ {
        self.shut_down = true;
        self.entries.drain().map(|(key, entry)| (key, entry.tx))
    }
}

struct PendingResponse<H: Handlers> {
    tx: TokioUnboundedSender<RequestResponse<H>>,
    kind: RequestKind<H>,
    convert: Box<dyn Any + Send>,
    _watcher: AbortOnDrop,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
