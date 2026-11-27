use std::cell::Cell;
use std::cell::RefCell;
use std::convert::Infallible;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower_lsp_server::jsonrpc::ErrorCode;
use tower_lsp_server::ls_types::DidChangeWatchedFilesParams;
use tower_lsp_server::ls_types::FileChangeType;
use tower_lsp_server::ls_types::FileEvent;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverContents;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkedString;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::Uri;

use crate::backend::LspError;
use crate::backend::LspMessage;
use crate::backend::LspNotification;
use crate::backend::LspRequest;
use crate::backend::LspResponse;
use crate::backend::LspResult;
use crate::backend::RequestResponse;
use crate::handlers::Answer;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::ReplyId;
use crate::handlers::ReplyKey;
use crate::handlers::RequestContext;
use crate::harness::editor::client::test_client;
use crate::harness::editor::client::TestClient;
use crate::harness::editor::notifications::did_change;
use crate::harness::editor::notifications::did_open;
use crate::harness::editor::notifications::initialize;
use crate::harness::editor::notifications::initialized;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;
use crate::traits::url::UriExt;

#[tokio::test]
async fn pending_hover_resumes_after_edit_and_only_once() {
    let _aux = init_aux_for_test();
    let mut state = test_state();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script.R");
    state.handle_event_once(did_open(&path, "old <- 1\n")).await;
    let (request, mut reply) = hover_request(&path, 1);
    state.handle_event_once(request).await;
    let (id, params) = take_hover(&mut state).await;
    assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));

    state
        .handle_event_once(did_change(&path, "new <- 2\n", 1))
        .await;
    let (request, mut immediate) = hover_request(&path, 0);
    state.handle_event_once(request).await;
    assert_eq!(hover_text(immediate.try_recv().unwrap()), "immediate");
    assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));

    state
        .handle_event_once(Event::Host(TestEvent::Resume(id, params)))
        .await;
    assert_eq!(hover_text(reply.try_recv().unwrap()), "new <- 2\n");
    state
        .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
        .await;
}

#[tokio::test]
async fn pending_hover_cancelled_before_dispatch_does_not_start() {
    let _aux = init_aux_for_test();
    let mut state = test_state();
    let dir = tempfile::tempdir().unwrap();
    let (request, reply) = hover_request(&dir.path().join("unused.R"), 9);
    drop(reply);
    state.handle_event_once(request).await;
    state
        .handle_event_once(Event::Host(TestEvent::CheckNotStarted))
        .await;
}

#[tokio::test]
async fn pending_hover_cancelled_before_registration() {
    let _aux = init_aux_for_test();
    let dir = tempfile::tempdir().unwrap();
    let (request, reply) = hover_request(&dir.path().join("unused.R"), 1);
    let mut state = GlobalState::from_parts(
        PendingHost {
            cancel_in_handler: RefCell::new(Some(reply)),
            ..Default::default()
        },
        test_client(),
        WorldState::default(),
        LspState::new(),
    );
    state.handle_event_once(request).await;
    let (id, _params) = take_hover(&mut state).await;
    state
        .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
        .await;
    assert_cancel_event(&mut state, id).await;
    state
        .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
        .await;
}

#[tokio::test]
async fn pending_hover_cancelled_after_registration() {
    let _aux = init_aux_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state();
    let (request, reply) = hover_request(&dir.path().join("unused.R"), 1);
    state.handle_event_once(request).await;
    let (id, _params) = take_hover(&mut state).await;
    drop(reply);
    assert_cancel_event(&mut state, id).await;
    state
        .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
        .await;
}

#[tokio::test]
async fn pending_hover_panic_and_salsa_cancellation_use_request_recovery() {
    let _aux = init_aux_for_test();
    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        PendingHost::default(),
        client.client(),
        WorldState::default(),
        LspState::new(),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unused.R");
    for _ in 0..2 {
        let (request, mut reply) = hover_request(&path, 1);
        state.handle_event_once(request).await;
        let (id, _params) = take_hover(&mut state).await;
        state
            .handle_event_once(Event::Host(TestEvent::Panic(id)))
            .await;
        let RequestResponse::Result(Err(LspError::Anyhow(error))) = reply.try_recv().unwrap()
        else {
            panic!("Expected a recovered request panic");
        };
        assert_eq!(
            error.to_string(),
            "Panic while handling request: panic during resumption"
        );
        state
            .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
            .await;
    }

    let (request, mut reply) = hover_request(&path, 1);
    state.handle_event_once(request).await;
    let (id, _params) = take_hover(&mut state).await;
    state
        .handle_event_once(Event::Host(TestEvent::SalsaCancel(id)))
        .await;
    assert_eq!(
        error_code(reply.try_recv().unwrap()),
        ErrorCode::ContentModified
    );
    client.flush().await;
    let notifications = client.notifications();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].0, "window/showMessage");
}

#[tokio::test]
async fn shutdown_releases_pending_replies_but_allows_immediate_replies() {
    let _aux = init_aux_for_test();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unused.R");
    let mut state = test_state();
    let (request, mut reply) = hover_request(&path, 1);
    // Model EOF arriving during the request handler, before it queues a waiter.
    state.queue_event(Event::ShutdownPendingReplies);
    state.handle_event_once(request).await;
    let shutdown = state.next_event().await;
    assert!(matches!(shutdown, Event::ShutdownPendingReplies));
    state.handle_event_once(shutdown).await;
    let first = assert_rejected_reply(&mut state, &mut reply).await;

    let (request, mut reply) = hover_request(&path, 0);
    state.handle_event_once(request).await;
    assert_eq!(hover_text(reply.try_recv().unwrap()), "immediate");

    let (request, mut reply) = hover_request(&path, 1);
    state.handle_event_once(request).await;
    let second = assert_rejected_reply(&mut state, &mut reply).await;
    let cancelled = vec![first.key(), second.key()];
    state
        .handle_event_once(Event::Host(TestEvent::CheckCancelled(cancelled)))
        .await;
}

async fn assert_rejected_reply(
    state: &mut GlobalState<PendingHost>,
    reply: &mut UnboundedReceiver<RequestResponse<PendingHost>>,
) -> ReplyId<Option<Hover>> {
    let (id, _params) = take_hover(state).await;
    assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));
    // No response was registered (or it was removed at shutdown).
    state
        .handle_event_once(Event::Host(TestEvent::Unexpected(id)))
        .await;
    let rejection = state
        .take_event(|event| matches!(event, Event::RejectPendingReply(..)))
        .await;
    assert!(matches!(rejection, Event::RejectPendingReply(key, _) if key == id.key()));
    state.handle_event_once(rejection).await;
    assert_eq!(
        error_code(reply.try_recv().unwrap()),
        ErrorCode::RequestCancelled
    );
    id
}

#[tokio::test]
async fn host_watcher_registration_opts_into_raw_editor_batches() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let library = tempfile::tempdir().unwrap();
    let changes = vec![
        FileEvent {
            uri: Uri::from_file_path(workspace.path().join("pkg/R/script.R")).unwrap(),
            typ: FileChangeType::CREATED,
        },
        // The client's provider may match this case variant.
        FileEvent {
            uri: Uri::from_file_path(workspace.path().join("pkg/MAN/topic name.RD")).unwrap(),
            typ: FileChangeType::DELETED,
        },
        FileEvent {
            uri: Uri::from_file_path(library.path().join("pkg/DESCRIPTION")).unwrap(),
            typ: FileChangeType::CHANGED,
        },
    ];

    for watch in [true, false] {
        let client = TestClient::new(&[]).await;
        let mut state = GlobalState::from_parts(
            PendingHost {
                watch,
                ..Default::default()
            },
            client.client(),
            WorldState::default(),
            LspState::new(),
        );
        let (init, _reply) = initialize(vec![Uri::from_file_path(workspace.path()).unwrap()]);
        state.handle_event_once(init).await;
        state.handle_event_once(initialized()).await;
        let requests = client.request_params();
        assert_eq!(requests[0].0, "client/registerCapability");
        let watchers = requests[0].1["registrations"][0]["registerOptions"]["watchers"]
            .as_array()
            .unwrap();
        let host_watcher = json!({"globPattern": "**/man/*.Rd"});
        assert_eq!(
            watchers
                .iter()
                .filter(|watcher| **watcher == host_watcher)
                .count(),
            usize::from(watch)
        );

        state
            .handle_event_once(Event::Lsp(LspMessage::Notification(
                LspNotification::DidChangeWatchedFiles(DidChangeWatchedFilesParams {
                    changes: changes.clone(),
                }),
            )))
            .await;
        let expected = if watch { changes.clone() } else { Vec::new() };
        state
            .handle_event_once(Event::Host(TestEvent::CheckWatched(expected)))
            .await;
    }
}

fn hover_request(
    path: &Path,
    mode: u32,
) -> (
    Event<PendingHost>,
    UnboundedReceiver<RequestResponse<PendingHost>>,
) {
    let params: HoverParams = serde_json::from_value(json!({
        "textDocument": {"uri": Uri::from_file_path(path).unwrap()},
        "position": {"line": 0, "character": mode},
    }))
    .unwrap();
    let (tx, rx) = unbounded_channel();
    (
        Event::Lsp(LspMessage::Request(LspRequest::Hover(params), tx)),
        rx,
    )
}

async fn take_hover(state: &mut GlobalState<PendingHost>) -> (ReplyId<Option<Hover>>, HoverParams) {
    let event = state
        .take_event(|event| matches!(event, Event::Host(TestEvent::Resume(..))))
        .await;
    let Event::Host(TestEvent::Resume(id, params)) = event else {
        panic!("Expected a host hover event");
    };
    (id, params)
}

async fn assert_cancel_event(state: &mut GlobalState<PendingHost>, id: ReplyId<Option<Hover>>) {
    let cancelled = timeout(
        Duration::from_secs(5),
        state.take_event(|event| matches!(event, Event::CancelPendingReply(_))),
    )
    .await
    .unwrap();
    assert!(matches!(cancelled, Event::CancelPendingReply(key) if key == id.key()));
    state.handle_event_once(cancelled).await;
    state
        .handle_event_once(Event::Host(TestEvent::CheckCancelled(vec![id.key()])))
        .await;
}

fn hover_text(reply: RequestResponse<PendingHost>) -> String {
    let RequestResponse::Result(Ok(LspResponse::Hover(Some(Hover {
        contents: HoverContents::Scalar(MarkedString::String(text)),
        ..
    })))) = reply
    else {
        panic!("Expected hover text");
    };
    text
}

fn error_code(reply: RequestResponse<PendingHost>) -> ErrorCode {
    let RequestResponse::Result(Err(LspError::JsonRpc(error))) = reply else {
        panic!("Expected a JSON-RPC error");
    };
    error.code
}

fn text_hover(text: String) -> Hover {
    Hover {
        contents: HoverContents::Scalar(MarkedString::String(text)),
        range: None,
    }
}

fn test_state() -> GlobalState<PendingHost> {
    GlobalState::from_parts(
        PendingHost::default(),
        test_client(),
        WorldState::default(),
        LspState::new(),
    )
}

#[derive(Debug, Default)]
struct PendingHost {
    cancel_in_handler: RefCell<Option<UnboundedReceiver<RequestResponse<Self>>>>,
    started: Cell<bool>,
    cancelled: Vec<ReplyKey>,
    watch: bool,
    watched: Vec<FileEvent>,
}

#[derive(Debug)]
enum TestEvent {
    Resume(ReplyId<Option<Hover>>, HoverParams),
    Unexpected(ReplyId<Option<Hover>>),
    Panic(ReplyId<Option<Hover>>),
    SalsaCancel(ReplyId<Option<Hover>>),
    CheckCancelled(Vec<ReplyKey>),
    CheckNotStarted,
    CheckWatched(Vec<FileEvent>),
}

impl Handlers for PendingHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = TestEvent;

    const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

    fn server_info(&self) -> ServerInfo {
        TestHandlers.server_info()
    }

    fn hover(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Answer<Option<Hover>>> {
        self.started.set(true);
        if params.text_document_position_params.position.character == 0 {
            return Ok(Answer::Ready(Some(text_hover(String::from("immediate")))));
        }
        let id = cx.pending.next_id();
        cx.events.send(TestEvent::Resume(id, params))?;
        // In this test, tower-lsp stops waiting before the handler returns.
        drop(self.cancel_in_handler.take());
        Ok(Answer::Pending(id))
    }

    fn request(
        &self,
        request: Infallible,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: TestEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {
            TestEvent::Resume(id, params) => cx.pending.complete(id, |world| {
                let path = params
                    .text_document_position_params
                    .text_document
                    .uri
                    .to_document_path()?;
                let file = world.open_file(&path)?.file();
                Ok(Some(text_hover(file.source_text(world.db()).to_owned())))
            }),
            TestEvent::Unexpected(id) => {
                let mut ran = false;
                cx.pending.complete(id, |_| {
                    ran = true;
                    Ok(None)
                });
                assert!(!ran);
            },
            TestEvent::Panic(id) => cx
                .pending
                .complete(id, |_| panic!("panic during resumption")),
            TestEvent::SalsaCancel(id) => cx.pending.complete(id, |_| {
                std::panic::resume_unwind(Box::new(salsa::Cancelled::PendingWrite))
            }),
            TestEvent::CheckCancelled(keys) => assert_eq!(self.cancelled, keys),
            TestEvent::CheckNotStarted => assert!(!self.started.get()),
            TestEvent::CheckWatched(changes) => assert_eq!(self.watched, changes),
        }
        Ok(())
    }

    fn pending_reply_cancelled(&mut self, key: ReplyKey) {
        self.cancelled.push(key);
    }

    fn watcher_globs(&self) -> Vec<String> {
        if self.watch {
            vec![String::from("**/man/*.Rd")]
        } else {
            Vec::new()
        }
    }

    fn watched_files_changed(
        &mut self,
        params: DidChangeWatchedFilesParams,
        _cx: &mut EventContext<'_, Self>,
    ) -> anyhow::Result<()> {
        self.watched.extend(params.changes);
        Ok(())
    }
}
