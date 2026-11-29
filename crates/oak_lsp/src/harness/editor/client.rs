//! The simulated client's receiving end: records the server's notifications
//! and answers its requests. What it sends lives in `notifications`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use futures::SinkExt;
use futures::StreamExt;
use serde_json::json;
use serde_json::Value;
use tokio::task::JoinSet;
use tower::Service;
use tower_lsp_server::jsonrpc;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::Client;
use tower_lsp_server::ClientSocket;
use tower_lsp_server::LanguageServer;
use tower_lsp_server::LspService;

/// Get a real `Client` without a live connection. `LspService::new` hands a
/// `Client` to its init closure; we capture it and drop the service. The
/// client's sends go nowhere, which is fine since the event paths under test
/// never use it. Use [`TestClient`] when a handler needs an answer.
#[cfg(any(test, feature = "testing"))]
pub fn test_client() -> Client {
    let (_service, _socket, client) = service();
    client
}

/// A live [`Client`] paired with a simulated editor that drains every outbound
/// message. It records notifications and answers requests so server handlers
/// waiting on the client can finish.
///
/// The peer returns configured values for `workspace/configuration` and
/// acknowledges `client/registerCapability` and `client/unregisterCapability`
/// with an empty result. It rejects and records any other request so the
/// harness can fail on the caller's thread. Panicking in the peer would only
/// kill its task, surfacing indirectly as a missing response.
///
/// Tests can update a value with [`Self::set_setting()`] before driving a
/// `didChangeConfiguration` notification.
pub struct TestClient {
    client: Client,
    #[cfg(test)]
    settings: Arc<Mutex<Settings>>,
    requests: Arc<Mutex<Vec<AnsweredRequest>>>,
    #[cfg(test)]
    notifications: Arc<Mutex<Vec<(String, Value)>>>,

    /// Aborts the peer on drop.
    _peer: JoinSet<()>,
}

/// A request the peer answered. `outcome` holds the method, `Ok` when
/// supported and `Err` when rejected.
struct AnsweredRequest {
    #[cfg_attr(not(test), allow(dead_code))]
    params: Value,
    outcome: Result<String, String>,
}

impl TestClient {
    /// Build a client that answers `workspace/configuration` from `settings`.
    /// Each pair supplies a section value, such as an `oak` object, or a dotted
    /// setting, such as `oak.sourceFetching.enabled`. Exact section entries take
    /// precedence over objects assembled from dotted settings.
    pub async fn new(settings: &[(&str, Value)]) -> Self {
        let (mut service, socket, client) = service();

        // `Client` suppresses outbound requests until the service has answered
        // an `initialize` request, so run one through it first. This is the
        // service's own state machine, unrelated to the `initialize` event the
        // tests send to the main loop.
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": { "capabilities": {} },
        });
        service
            .call(serde_json::from_value(initialize).unwrap())
            .await
            .unwrap();

        let settings = Arc::new(Mutex::new(Settings {
            global: settings
                .iter()
                .map(|(section, value)| ((*section).to_string(), value.clone()))
                .collect(),
            ..Default::default()
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let notifications = Arc::new(Mutex::new(Vec::new()));

        let mut peer = JoinSet::new();
        peer.spawn(answer_requests(
            socket,
            Arc::clone(&settings),
            Arc::clone(&requests),
            Arc::clone(&notifications),
        ));

        Self {
            client,
            #[cfg(test)]
            settings,
            requests,
            #[cfg(test)]
            notifications,
            _peer: peer,
        }
    }

    /// The client to hand to `GlobalState`. Every clone talks to the same peer.
    pub fn client(&self) -> Client {
        self.client.clone()
    }

    /// Change what the peer answers for `section`, as a user changing a setting
    /// does. Takes effect on the next `workspace/configuration` request.
    #[cfg(test)]
    pub(crate) fn set_setting(&self, section: &str, value: Value) {
        self.settings
            .lock()
            .unwrap()
            .global
            .insert(section.to_string(), value);
    }

    /// Override the response for an exact `(scope, section)` pair. Requests
    /// without a matching scoped entry fall back to the global settings.
    #[cfg(test)]
    pub(crate) fn set_scoped_setting(&self, scope: &lsp_types::Uri, section: &str, value: Value) {
        self.settings
            .lock()
            .unwrap()
            .scoped
            .insert((scope.as_str().to_string(), section.to_string()), value);
    }

    /// Return `result` unchanged for all `workspace/configuration` requests,
    /// ignoring the requested items, to simulate malformed responses.
    #[cfg(test)]
    pub(crate) fn set_configuration_result(&self, result: Value) {
        self.settings.lock().unwrap().result = Some(result);
    }

    /// Request methods in arrival order. Supported methods are `Ok`, and
    /// unsupported methods are `Err`.
    pub(crate) fn answered_requests(&self) -> Vec<Result<String, String>> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.outcome.clone())
            .collect()
    }

    /// Request methods and parameters in arrival order.
    #[cfg(test)]
    pub(crate) fn request_params(&self) -> Vec<(String, Value)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let (Ok(method) | Err(method)) = &request.outcome;
                (method.clone(), request.params.clone())
            })
            .collect()
    }

    /// Methods and params of the notifications the server has sent, in order.
    #[cfg(test)]
    pub(crate) fn notifications(&self) -> Vec<(String, Value)> {
        self.notifications.lock().unwrap().clone()
    }

    /// Wait until the peer has read every message sent so far. The socket is
    /// FIFO, so the answer to a round-trip request arrives only after the
    /// earlier notifications have been recorded.
    ///
    /// A failed round-trip means the peer is gone and [`Self::notifications()`]
    /// may be incomplete, so this panics rather than letting a caller assert
    /// on partial state.
    #[cfg(test)]
    pub(crate) async fn flush(&self) {
        if let Err(err) = self.client.configuration(vec![]).await {
            panic!("The simulated editor did not answer a flush request: {err:?}");
        }
    }
}

/// Answer every request the server sends until it drops its [`Client`].
async fn answer_requests(
    socket: ClientSocket,
    settings: Arc<Mutex<Settings>>,
    requests: Arc<Mutex<Vec<AnsweredRequest>>>,
    notifications: Arc<Mutex<Vec<(String, Value)>>>,
) {
    let (mut incoming, mut outgoing) = socket.split();

    while let Some(request) = incoming.next().await {
        let (method, id, params) = request.into_parts();

        // A notification, such as `textDocument/publishDiagnostics`, carries no
        // id and gets no reply.
        let Some(id) = id else {
            notifications
                .lock()
                .unwrap()
                .push((method.to_string(), params.unwrap_or(Value::Null)));
            continue;
        };

        let (response, outcome) = match method.as_ref() {
            "workspace/configuration" => (
                jsonrpc::Response::from_ok(
                    id,
                    configuration_result(params.as_ref(), &settings.lock().unwrap()),
                ),
                Ok(method.to_string()),
            ),
            "client/registerCapability" | "client/unregisterCapability" => (
                jsonrpc::Response::from_ok(id, Value::Null),
                Ok(method.to_string()),
            ),
            method => (
                jsonrpc::Response::from_error(id, jsonrpc::Error::method_not_found()),
                Err(method.to_string()),
            ),
        };
        requests.lock().unwrap().push(AnsweredRequest {
            params: params.unwrap_or(Value::Null),
            outcome,
        });

        if outgoing.send(response).await.is_err() {
            break;
        }
    }
}

#[derive(Default)]
struct Settings {
    global: HashMap<String, Value>,
    /// Exact `(scope URI, section)` overrides take precedence over `global`.
    scoped: HashMap<(String, String), Value>,
    /// Bypasses both global and scoped lookup to simulate malformed responses.
    result: Option<Value>,
}

/// One value per requested item, in the order asked, since `update_config()`
/// zips the response against the items it sent.
fn configuration_result(params: Option<&Value>, settings: &Settings) -> Value {
    if let Some(result) = &settings.result {
        return result.clone();
    }

    let Some(items) = params
        .and_then(|params| params.get("items"))
        .and_then(Value::as_array)
    else {
        return Value::Array(vec![]);
    };

    items
        .iter()
        .map(|item| {
            let Some(section) = item.get("section").and_then(Value::as_str) else {
                return Value::Null;
            };
            let scoped = item
                .get("scopeUri")
                .and_then(Value::as_str)
                .and_then(|scope| {
                    settings
                        .scoped
                        .get(&(scope.to_string(), section.to_string()))
                });
            match scoped {
                Some(value) => value.clone(),
                None => section_value(&settings.global, section),
            }
        })
        .collect()
}

/// Match VS Code's nested section responses for dotted settings. An exact
/// `section` entry takes precedence, including `null`. Otherwise, nest the
/// entries beneath `section`, or return `null` if none match.
fn section_value(settings: &HashMap<String, Value>, section: &str) -> Value {
    if let Some(value) = settings.get(section) {
        return value.clone();
    }

    let prefix = format!("{section}.");
    let mut object = Value::Null;
    for (key, value) in settings {
        let Some(path) = key.strip_prefix(&prefix) else {
            continue;
        };
        // Indexing `null` by a string turns it into an object.
        let mut slot = &mut object;
        for segment in path.split('.') {
            slot = &mut slot[segment];
        }
        *slot = value.clone();
    }
    object
}

/// A service, its loopback socket, and the server's `Client` handle from its
/// init closure. What the server sends through that handle arrives on the
/// socket, where the simulated editor reads it.
fn service() -> (LspService<Dummy>, ClientSocket, Client) {
    let captured = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&captured);
    let (service, socket) = LspService::new(move |client| {
        *sink.lock().unwrap() = Some(client);
        Dummy
    });

    // Bind first so the `MutexGuard` temporary drops at the `;`, not at the
    // end of the block.
    let client = captured.lock().unwrap().take();
    (service, socket, client.unwrap())
}

/// The `LanguageServer` the service dispatches to. Only `initialize` is ever
/// called, to open the service's outbound gate. Requests from the tests go
/// straight to `GlobalState::handle_event()` instead.
struct Dummy;

impl LanguageServer for Dummy {
    async fn initialize(
        &self,
        _: lsp_types::InitializeParams,
    ) -> jsonrpc::Result<lsp_types::InitializeResult> {
        Ok(lsp_types::InitializeResult::default())
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        Ok(())
    }
}
