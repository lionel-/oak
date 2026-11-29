use std::convert::Infallible;

use serde_json::json;
use serde_json::Value;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::Uri;

use crate::backend::LspResult;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::RequestContext;
use crate::harness::editor::client::TestClient;
use crate::harness::editor::notifications::initialize;
use crate::harness::editor::notifications::initialized;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;

/// A host that indexes workspace Rd files, as standalone Oak does.
#[derive(Debug)]
struct RdHost;

impl Handlers for RdHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = Infallible;

    const HOST_PROFILE: HostProfile = HostProfile {
        index_workspace_rd: true,
        ..TestHandlers::HOST_PROFILE
    };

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

    fn event(&mut self, event: Infallible, _cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {}
    }
}

#[tokio::test]
async fn test_rd_watchers_follow_host_profile() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let uri = Uri::from_file_path(workspace.path()).unwrap();

    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        RdHost,
        client.client(),
        WorldState::default(),
        LspState::new(),
    );
    let (init, _reply) = initialize(vec![uri.clone()]);
    state.handle_event_once(init).await;
    state.handle_event_once(initialized()).await;
    assert_eq!(rd_watchers(&client), vec![
        json!({"globPattern": "**/man/*.[Rr][Dd]"}),
        json!({"globPattern": "**/{man,help}/macros/*.[Rr][Dd]"}),
        json!({"globPattern": "**/man"}),
        json!({"globPattern": "**/help"}),
        json!({"globPattern": "**/{man,help}/macros"}),
    ]);

    let client = TestClient::new(&[]).await;
    let mut state = GlobalState::from_parts(
        TestHandlers,
        client.client(),
        WorldState::default(),
        LspState::new(),
    );
    let (init, _reply) = initialize(vec![uri]);
    state.handle_event_once(init).await;
    state.handle_event_once(initialized()).await;
    assert_eq!(rd_watchers(&client), Vec::<Value>::new());
}

/// Watchers of the first registration whose glob mentions `man` or `help`.
fn rd_watchers(client: &TestClient) -> Vec<Value> {
    let requests = client.request_params();
    assert_eq!(requests[0].0, "client/registerCapability");
    requests[0].1["registrations"][0]["registerOptions"]["watchers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|watcher| {
            let glob = watcher["globPattern"].as_str().unwrap_or_default();
            glob.contains("man") || glob.contains("help")
        })
        .cloned()
        .collect()
}
