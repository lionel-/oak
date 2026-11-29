use std::cell::RefCell;
use std::path::Path;

use aether_path::FilePath;
use oak_db::OakDatabase;
use serde_json::json;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use tower_lsp_server::ls_types::ClientCapabilities;
use tower_lsp_server::ls_types::DynamicRegistrationClientCapabilities;
use tower_lsp_server::ls_types::InitializeParams;
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::ls_types::WorkspaceClientCapabilities;
use tower_lsp_server::ls_types::WorkspaceFolder;

use super::utils::did_change_configuration;
use super::utils::did_open;
use super::utils::fixed_environments;
use super::utils::initialize;
use super::utils::initialize_with_options;
use super::utils::initialized;
use super::utils::world_with_source_fetching;
use super::utils::TestClient;
use crate::backend::LspMessage;
use crate::backend::LspRequest;
use crate::backend::RequestResponse;
use crate::config::decode_settings;
use crate::config::initialization_options;
use crate::config::LEGACY_R_DIAGNOSTICS_ENABLE_SETTING;
use crate::config::OAK_SECTION;
use crate::config::POSITRON_SETTINGS;
use crate::config::R_DIAGNOSTICS_ENABLED_SETTING;
use crate::config::R_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;

/// The global items of every pull, which the registration also lists.
const GLOBAL_SECTIONS: [&str; 5] = [
    "oak",
    "positron.r.diagnostics.enabled",
    "positron.r.diagnostics.enable",
    "positron.r.symbols.includeAssignmentsInBlocks",
    "positron.r.workspaceSymbols.includeCommentSections",
];

#[test]
fn test_legacy_diagnostics_initialization_option_can_disable_new_default() {
    let options = json!({
        "positron": {
            "r": {
                "diagnostics": {
                    "enabled": true,
                    "enable": false
                }
            }
        }
    });

    assert_eq!(
        initialization_options(&options).diagnostics_enable,
        Some(false)
    );
}

#[tokio::test]
async fn test_legacy_diagnostics_setting_can_disable_new_default() {
    let _aux = init_aux_for_test();
    let session = Session::start(
        &[
            (R_DIAGNOSTICS_ENABLED_SETTING, json!(true)),
            (LEGACY_R_DIAGNOSTICS_ENABLE_SETTING, json!(false)),
        ],
        None,
    )
    .await;

    assert!(!session.state.world().config.diagnostics.enable);
}

#[test]
fn test_initialization_options_wrong_type_loses_only_its_leaf() {
    let options = json!({
        "oak": {
            "diagnostics": { "experimental": { "enabled": "yes" } },
            "sourceFetching": { "enabled": false }
        }
    });

    let settings = initialization_options(&options);
    assert_eq!(settings.diagnostics_experimental, None);
    assert_eq!(settings.source_fetching_enabled, Some(false));
}

#[test]
fn test_initialization_options_null_is_missing() {
    let options = json!({
        "oak": { "sourceFetching": { "enabled": null } },
        "positron": { "r": { "diagnostics": { "enabled": null, "enable": false } } }
    });

    let settings = initialization_options(&options);
    assert_eq!(settings.source_fetching_enabled, None);
    assert_eq!(settings.diagnostics_enable, Some(false));
}

#[test]
fn test_initialization_options_null_oak_keeps_positron_values() {
    let options = json!({
        "oak": null,
        "positron": { "r": { "symbols": { "includeAssignmentsInBlocks": true } } }
    });

    let settings = initialization_options(&options);
    assert_eq!(settings.source_fetching_enabled, None);
    assert_eq!(settings.include_assignments_in_blocks, Some(true));
}

/// The wrong-typed leaf falls back to the `initializationOptions` layer,
/// while its valid sibling still disables fetching.
#[tokio::test]
async fn test_pulled_wrong_type_loses_only_its_leaf() {
    let _aux = init_aux_for_test();
    let oak = json!({
        "diagnostics": { "experimental": { "enabled": "yes" } },
        "sourceFetching": { "enabled": false }
    });
    let options = json!({ "oak": { "diagnostics": { "experimental": { "enabled": true } } } });
    let session = Session::start(&[(OAK_SECTION, oak)], Some(options)).await;

    let config = &session.state.world().config;
    assert!(config.diagnostics.experimental);
    assert!(!config.oak.source_fetching_enabled);
}

/// `null` leaves fall back to the `initializationOptions` layer and to the
/// other diagnostics key.
#[tokio::test]
async fn test_pulled_null_is_missing() {
    let _aux = init_aux_for_test();
    let oak = json!({ "sourceFetching": { "enabled": null } });
    let options = json!({ "oak": { "sourceFetching": { "enabled": false } } });
    let session = Session::start(
        &[
            (OAK_SECTION, oak),
            (R_DIAGNOSTICS_ENABLED_SETTING, Value::Null),
            (LEGACY_R_DIAGNOSTICS_ENABLE_SETTING, json!(false)),
        ],
        Some(options),
    )
    .await;

    let config = &session.state.world().config;
    assert!(!config.oak.source_fetching_enabled);
    assert!(!config.diagnostics.enable);
}

#[tokio::test]
async fn test_pulled_null_oak_keeps_positron_values() {
    let _aux = init_aux_for_test();
    let session = Session::start(
        &[
            (OAK_SECTION, Value::Null),
            (R_DIAGNOSTICS_ENABLED_SETTING, json!(false)),
            (R_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING, json!(true)),
        ],
        None,
    )
    .await;

    let config = &session.state.world().config;
    assert!(config.oak.source_fetching_enabled);
    assert!(!config.diagnostics.enable);
    assert!(config.symbols.include_assignments_in_blocks);
}

/// A response that doesn't answer every item is an error that supplies no
/// values, so the `initializationOptions` layer still applies. The startup
/// pull logs the error, where a pull after `didChangeConfiguration` would fail
/// the event.
#[tokio::test]
async fn test_pull_of_wrong_length_supplies_no_values() {
    let _aux = init_aux_for_test();
    let client = TestClient::new(&[]).await;
    // One item short of the five global items.
    client.set_configuration_result(json!([
        { "sourceFetching": { "enabled": true } },
        false,
        false,
        true
    ]));
    let mut state = new_state(&client);
    let workspace = tempfile::tempdir().unwrap();
    let options = json!({ "oak": { "sourceFetching": { "enabled": false } } });
    let (event, _response_rx) = initialize_with_options(workspace.path(), options);

    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let config = &state.world().config;
    assert!(!config.oak.source_fetching_enabled);
    assert!(config.diagnostics.enable);
    assert!(!config.symbols.include_assignments_in_blocks);
}

/// Each document gets the values answered for its own URI. If the response
/// were split at the wrong place, a document would read another item's value.
#[tokio::test]
async fn test_pull_gives_each_document_its_own_values() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    let first = workspace.path().join("first.R");
    let second = workspace.path().join("second.R");
    let mut session = Session::start(&[], None).await;

    for (path, indent_size, tab_size) in [(&first, 3, 4), (&second, 6, 8)] {
        let uri = Uri::from_file_path(path).unwrap();
        session
            .client
            .set_scoped_setting(&uri, "editor.indentSize", json!(indent_size));
        session
            .client
            .set_scoped_setting(&uri, "editor.tabSize", json!(tab_size));
        session
            .state
            .handle_event_to_quiescence(did_open(path, "1\n"))
            .await;
    }
    session
        .state
        .handle_event_to_quiescence(did_change_configuration())
        .await;

    assert_eq!(open_tab_width(&session.state, &first), 4);
    assert_eq!(open_tab_width(&session.state, &second), 8);
}

/// The global items are the `oak` section and the individual Positron keys,
/// unscoped, so nothing else from the `positron.r` section is requested.
#[tokio::test]
async fn test_pull_requests_oak_section_and_positron_keys() {
    let _aux = init_aux_for_test();
    let session = Session::start(&[], None).await;

    let pulls: Vec<Value> = session
        .client
        .request_params()
        .into_iter()
        .filter(|(method, _)| method == "workspace/configuration")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(pulls.len(), 1);
    let items = pulls[0]["items"].as_array().unwrap();
    let sections: Vec<&str> = items
        .iter()
        .map(|item| item["section"].as_str().unwrap())
        .collect();
    assert_eq!(sections, GLOBAL_SECTIONS);
    assert!(items.iter().all(|item| item["scopeUri"].is_null()));
}

#[tokio::test]
async fn test_one_registration_lists_every_section() {
    let _aux = init_aux_for_test();
    let client = TestClient::new(&[]).await;
    let mut state = new_state(&client);
    let workspace = tempfile::tempdir().unwrap();
    let (event, _response_rx) = initialize_with_dynamic_configuration(workspace.path());

    state.handle_event_to_quiescence(event).await;
    state.handle_event_to_quiescence(initialized()).await;

    let registrations: Vec<Value> = client
        .request_params()
        .into_iter()
        .filter(|(method, _)| method == "client/registerCapability")
        .flat_map(|(_, params)| params["registrations"].as_array().unwrap().clone())
        .filter(|registration| registration["method"] == "workspace/didChangeConfiguration")
        .collect();
    assert_eq!(registrations.len(), 1);

    let mut expected = GLOBAL_SECTIONS.to_vec();
    expected.extend(["editor.insertSpaces", "editor.indentSize", "editor.tabSize"]);
    assert_eq!(
        registrations[0]["registerOptions"]["section"],
        json!(expected)
    );
}

/// A key the decoder reads must be pulled: either under the `oak` section or
/// as one of the individually requested keys. And every individually
/// requested key must be read.
#[test]
fn test_decoder_reads_only_pulled_keys() {
    let read = RefCell::new(Vec::<String>::new());
    decode_settings(|key| {
        read.borrow_mut().push(key.to_string());
        None
    });
    let read = read.into_inner();

    for key in &read {
        assert!(key.starts_with("oak.") || POSITRON_SETTINGS.contains(&key.as_str()));
    }
    for key in POSITRON_SETTINGS {
        assert!(read.iter().any(|read_key| read_key == key));
    }
}

/// A server initialized against a [`TestClient`] answering `settings`, with
/// `options` as `initializationOptions`.
struct Session {
    state: GlobalState<TestHandlers>,
    client: TestClient,
    _workspace: TempDir,
    _response_rx: UnboundedReceiver<RequestResponse<TestHandlers>>,
}

impl Session {
    async fn start(settings: &[(&str, Value)], options: Option<Value>) -> Self {
        let client = TestClient::new(settings).await;
        let mut state = new_state(&client);
        let workspace = tempfile::tempdir().unwrap();
        let (event, response_rx) = match options {
            Some(options) => initialize_with_options(workspace.path(), options),
            None => initialize(workspace.path()),
        };

        state.handle_event_to_quiescence(event).await;
        state.handle_event_to_quiescence(initialized()).await;

        Self {
            state,
            client,
            _workspace: workspace,
            _response_rx: response_rx,
        }
    }
}

fn new_state(client: &TestClient) -> GlobalState<TestHandlers> {
    GlobalState::from_parts(
        TestHandlers,
        client.client(),
        world_with_source_fetching(OakDatabase::new()),
        LspState::new().with_environment_scheduler(fixed_environments(&[])),
    )
}

fn open_tab_width(state: &GlobalState<TestHandlers>, path: &Path) -> usize {
    let file_path = FilePath::from_path_buf(path.to_path_buf()).unwrap();
    let open_file = state.world().open_file(&file_path).unwrap();
    open_file.config().indent.tab_width
}

/// An `initialize` request from a client that answers `workspace/configuration`
/// and accepts dynamic `didChangeConfiguration` registrations.
fn initialize_with_dynamic_configuration(
    path: &Path,
) -> (
    Event<TestHandlers>,
    UnboundedReceiver<RequestResponse<TestHandlers>>,
) {
    let params = InitializeParams {
        capabilities: ClientCapabilities {
            workspace: Some(WorkspaceClientCapabilities {
                configuration: Some(true),
                did_change_configuration: Some(DynamicRegistrationClientCapabilities {
                    dynamic_registration: Some(true),
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        workspace_folders: Some(vec![WorkspaceFolder {
            uri: Uri::from_file_path(path).unwrap(),
            name: String::new(),
        }]),
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let event = Event::Lsp(LspMessage::Request(LspRequest::Initialize(params), tx));
    (event, rx)
}
