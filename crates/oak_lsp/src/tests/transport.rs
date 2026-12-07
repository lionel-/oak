//! Wire-level tests for the transport and the pending reply lifecycle.

use std::convert::Infallible;
use std::time::Duration;

use serde_json::json;
use tokio::io::duplex;
use tokio::io::split;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tower_lsp_server::jsonrpc::ErrorCode;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::ServerInfo;

use crate::backend::serve;
use crate::backend::LspResult;
use crate::environments::RExecutable;
use crate::handlers::Answer;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::ReplyId;
use crate::handlers::ReplyKey;
use crate::handlers::RequestContext;
use crate::harness::TestHandlers;
use crate::main_loop::Event;
use crate::tests::utils::WireClient;

#[tokio::test]
async fn transport_eof_does_not_wait_for_pending_reply() {
    with_server(async |mut client, mut observed, _events, stopped| {
        send_resolve(&mut client, 2, "never resumed").await;
        let job = waiting(&mut observed).await;
        assert_eq!(job.item.label, "never resumed");

        // Signal real input EOF without `shutdown` or `exit` on the wire.
        // Keep reading so a broken stdout cannot cause an early return.
        client.write.shutdown().await.unwrap();
        stopped.await.unwrap();
        let response = client.response().await;
        assert_eq!(response["id"], 2);
        assert_eq!(
            response["error"]["code"],
            ErrorCode::RequestCancelled.code()
        );
        let Some(Observation::Cancelled(key)) = observed.recv().await else {
            panic!("Expected host cancellation at EOF");
        };
        assert_eq!(key, job.id.key());
        assert!(observed.recv().await.is_none());
    })
    .await;
}

#[tokio::test]
async fn transport_eof_unblocks_outbound_registration() {
    with_server(async |mut client, mut observed, _events, stopped| {
        send_resolve(&mut client, 2, "never resumed").await;
        let job = waiting(&mut observed).await;
        client
            .send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}))
            .await;
        assert_eq!(
            client.response().await["method"],
            "client/registerCapability"
        );

        send_resolve(&mut client, 3, "immediate").await;
        client.write.shutdown().await.unwrap();
        stopped.await.unwrap();
        let mut replies = [client.response().await, client.response().await];
        replies.sort_by_key(|reply| reply["id"].as_u64());
        assert_eq!(replies[0]["id"], 2);
        assert_eq!(
            replies[0]["error"]["code"],
            ErrorCode::RequestCancelled.code()
        );
        assert_eq!(replies[1]["id"], 3);
        assert_eq!(replies[1]["result"], json!({"label":"immediate"}));
        let Some(Observation::Cancelled(key)) = observed.recv().await else {
            panic!("Expected host cancellation at EOF");
        };
        assert_eq!(key, job.id.key());
    })
    .await;
}

#[tokio::test]
async fn transport_shutdown_signals_host_while_registration_is_unanswered() {
    with_server(async |mut client, mut observed, _events, stopped| {
        send_resolve(&mut client, 2, "never resumed").await;
        let job = waiting(&mut observed).await;
        client
            .send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}))
            .await;
        assert_eq!(
            client.response().await["method"],
            "client/registerCapability"
        );
        client
            .send(json!({"jsonrpc":"2.0", "id":3, "method":"shutdown"}))
            .await;
        stopped.await.unwrap();
        let mut replies = [client.response().await, client.response().await];
        replies.sort_by_key(|reply| reply["id"].as_u64());
        assert_eq!(replies[0]["id"], 2);
        assert_eq!(
            replies[0]["error"]["code"],
            ErrorCode::RequestCancelled.code()
        );
        assert_eq!(replies[1], json!({"jsonrpc":"2.0", "id":3, "result":null}));
        let Some(Observation::Cancelled(key)) = observed.recv().await else {
            panic!("Expected host cancellation at shutdown");
        };
        assert_eq!(key, job.id.key());
        client.send(json!({"jsonrpc":"2.0", "method":"exit"})).await;
    })
    .await;
}

#[tokio::test]
async fn transport_eof_flushes_a_pipelined_immediate_reply() {
    with_server(async |mut client, _observed, _events, _stopped| {
        send_resolve(&mut client, 2, "immediate").await;
        client.write.shutdown().await.unwrap();

        let response = client.response().await;
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"], json!({"label": "immediate"}));
    })
    .await;
}

#[tokio::test]
async fn transport_cancel_request_only_cancels_one_pending_resolve() {
    with_server(async |mut client, mut observed, events, _stopped| {
        send_resolve(&mut client, 2, "cancelled").await;
        let cancelled = waiting(&mut observed).await;
        send_resolve(&mut client, 3, "kept").await;
        let kept = waiting(&mut observed).await;
        assert_eq!(cancelled.item.label, "cancelled");
        assert_eq!(kept.item.label, "kept");

        client
            .send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 2}}))
            .await;
        let response = client.response().await;
        assert_eq!(response["id"], 2);
        assert_eq!(
            response["error"]["code"],
            ErrorCode::RequestCancelled.code()
        );
        let Some(Observation::Cancelled(key)) = observed.recv().await else {
            panic!("Expected host cancellation");
        };
        assert_eq!(key, cancelled.id.key());

        events
            .send(Event::Host(HostEvent::TryCancelled(cancelled.id)))
            .unwrap();
        events.send(Event::Host(HostEvent::Finish(kept))).unwrap();
        let response = client.response().await;
        assert_eq!(response["id"], 3);
        assert_eq!(
            response["result"],
            json!({"label": "kept", "detail": "resolved by host"})
        );
    })
    .await;
}

async fn with_server(
    run: impl AsyncFnOnce(
        WireClient,
        UnboundedReceiver<Observation>,
        UnboundedSender<Event<ResolveHost>>,
        oneshot::Receiver<()>,
    ),
) {
    let (client, server) = duplex(64 * 1024);
    let mut client = WireClient::new(client);
    let (read, write) = split(server);
    let (observations, observed) = unbounded_channel();
    let (started_tx, started_rx) = oneshot::channel();
    let server = serve(
        read,
        write,
        ResolveHost { observations },
        RExecutable::NotFound,
        |events| {
            started_tx.send(events.clone()).unwrap();
        },
        |builder| builder,
    );
    let client = async move {
        let events = started_rx.await.unwrap();
        client.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})).await;
        let response = client.response().await;
        assert_eq!(response["id"], 1);
        assert!(response["result"]["capabilities"].is_object());

        // A connection task observes the stop signal independently of the
        // main loop, which may be blocked on an outbound request.
        let (admitted_tx, admitted_rx) = oneshot::channel();
        let (stopped_tx, stopped_rx) = oneshot::channel();
        events
            .send(Event::Host(HostEvent::ObserveStop {
                admitted: admitted_tx,
                stopped: stopped_tx,
            }))
            .unwrap();
        assert!(admitted_rx.await.unwrap());
        run(client, observed, events, stopped_rx).await;
    };
    let (served, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
    assert!(served.is_ok());
}

async fn send_resolve(client: &mut WireClient, id: u32, label: &str) {
    client
        .send(json!({"jsonrpc": "2.0", "id": id, "method": "completionItem/resolve", "params": {"label": label}}))
        .await;
}

#[derive(Debug)]
struct ResolveJob {
    id: ReplyId<CompletionItem>,
    item: Box<CompletionItem>,
}

#[derive(Debug)]
enum HostEvent {
    Wait(ResolveJob),
    Finish(ResolveJob),
    TryCancelled(ReplyId<CompletionItem>),
    ObserveStop {
        admitted: oneshot::Sender<bool>,
        stopped: oneshot::Sender<()>,
    },
}

#[derive(Debug)]
enum Observation {
    Waiting(ResolveJob),
    Cancelled(ReplyKey),
}

async fn waiting(observed: &mut UnboundedReceiver<Observation>) -> ResolveJob {
    let Some(Observation::Waiting(job)) = observed.recv().await else {
        panic!("Expected a pending resolve job");
    };
    job
}

#[derive(Debug)]
struct ResolveHost {
    observations: UnboundedSender<Observation>,
}

impl Handlers for ResolveHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = HostEvent;

    const HOST_PROFILE: HostProfile = TestHandlers::HOST_PROFILE;

    fn server_info(&self) -> ServerInfo {
        TestHandlers.server_info()
    }

    fn completion_resolve(
        &self,
        item: CompletionItem,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Answer<CompletionItem>> {
        if item.label == "immediate" {
            return Ok(Answer::Ready(item));
        }
        let id = cx.pending.next_id();
        let job = ResolveJob {
            id,
            item: Box::new(item),
        };
        cx.events.send(HostEvent::Wait(job))?;
        Ok(Answer::Pending(id))
    }

    fn request(
        &self,
        request: Infallible,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: HostEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {
            HostEvent::Wait(job) => self.observations.send(Observation::Waiting(job))?,
            HostEvent::Finish(ResolveJob { id, mut item }) => cx.pending.complete(id, |_| {
                item.detail = Some(String::from("resolved by host"));
                Ok(*item)
            }),
            HostEvent::TryCancelled(id) => {
                let mut ran = false;
                cx.pending.complete(id, |_| {
                    ran = true;
                    Ok(CompletionItem::default())
                });
                assert!(!ran);
            },
            HostEvent::ObserveStop { admitted, stopped } => {
                let spawned = cx.try_spawn(|connection| async move {
                    let mut stopping = connection.stopping;
                    if stopping.wait_for(|stopping| *stopping).await.is_ok() {
                        // A test that doesn't observe stop has dropped the receiver.
                        stopped.send(()).ok();
                    }
                });
                admitted.send(spawned).unwrap();
            },
        }
        Ok(())
    }

    fn pending_reply_cancelled(&mut self, key: ReplyKey) {
        self.observations.send(Observation::Cancelled(key)).unwrap();
    }
}
