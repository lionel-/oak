use std::cell::RefCell;
use std::collections::HashMap;
use std::iter::once;
use std::path::Path;
use std::slice;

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
use crate::config::pulled_settings;
use crate::config::LspSettings;
use crate::config::ALIAS_KEYS;
use crate::config::DIAGNOSTICS_ENABLED_ALIAS;
use crate::config::DIAGNOSTICS_ENABLE_ALIAS;
use crate::config::OAK_SECTION;
use crate::config::OAK_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING;
use crate::config::SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_ALIAS;
use crate::config::WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_ALIAS;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::Event;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;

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
            (DIAGNOSTICS_ENABLED_ALIAS, json!(true)),
            (DIAGNOSTICS_ENABLE_ALIAS, json!(false)),
        ],
        None,
    )
    .await;

    assert!(!session.state.world().config.diagnostics.enable);
}

#[test]
fn test_wrong_type_loses_only_its_leaf() {
    let settings = decode_both(&[
        ("oak.diagnostics.experimental.enabled", json!("yes")),
        ("oak.sourceFetching.enabled", json!(false)),
    ]);
    assert_eq!(settings.diagnostics_experimental, None);
    assert_eq!(settings.source_fetching_enabled, Some(false));
}

/// A `null` diagnostics alias leaves the other alias in control.
#[test]
fn test_null_is_missing() {
    let settings = decode_both(&[
        ("oak.sourceFetching.enabled", Value::Null),
        (DIAGNOSTICS_ENABLED_ALIAS, Value::Null),
        (DIAGNOSTICS_ENABLE_ALIAS, json!(false)),
    ]);
    assert_eq!(settings.source_fetching_enabled, None);
    assert_eq!(settings.diagnostics_enable, Some(false));
}

#[test]
fn test_null_oak_keeps_alias_values() {
    let settings = decode_both(&[
        (OAK_SECTION, Value::Null),
        (SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_ALIAS, json!(true)),
    ]);
    assert_eq!(settings.source_fetching_enabled, None);
    assert_eq!(settings.include_assignments_in_blocks, Some(true));
}

/// Pulled leaves without a boolean fall back to `initializationOptions`, leaf
/// by leaf, and a valid sibling still applies.
#[tokio::test]
async fn test_pulled_leaf_without_boolean_falls_back_to_initialization_options() {
    let _aux = init_aux_for_test();
    let oak = json!({
        "diagnostics": { "experimental": { "enabled": "yes" } },
        "sourceFetching": { "enabled": null },
        "symbols": { "includeAssignmentsInBlocks": true }
    });
    let options = json!({ "oak": {
        "diagnostics": { "experimental": { "enabled": true } },
        "sourceFetching": { "enabled": false }
    }});
    let session = Session::start(&[(OAK_SECTION, oak)], Some(options)).await;

    let config = &session.state.world().config;
    assert!(config.diagnostics.experimental);
    assert!(!config.oak.source_fetching_enabled);
    assert!(config.symbols.include_assignments_in_blocks);
}

/// A wrong-length response supplies no settings, leaving `initializationOptions`
/// in effect. Startup logs the error, while `didChangeConfiguration` propagates it.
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

/// Distinct tab widths detect response offsets that assign one document's
/// values to another.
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

/// The pull must not request unrelated `positron.r` settings, such as
/// `positron.r.kernel.env`.
#[tokio::test]
async fn test_pull_requests_oak_section_and_alias_keys() {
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

/// Both `true` and `false` aliases override a conflicting `oak.*` boolean,
/// whether supplied alone or together.
#[test]
fn test_aliases_beat_their_oak_key() {
    for (oak_key, aliases, field) in renamed_settings() {
        for (oak, alias) in [(true, false), (false, true)] {
            let mut alias_sets: Vec<&[&str]> = vec![aliases];
            alias_sets.extend(aliases.iter().map(slice::from_ref));
            for alias_set in alias_sets {
                let mut settings = vec![(oak_key, json!(oak))];
                settings.extend(alias_set.iter().map(|key| (*key, json!(alias))));
                assert_eq!(field(&decode_both(&settings)), Some(alias));
            }
        }
    }
}

#[test]
fn test_unset_aliases_fall_back_to_their_oak_key() {
    for (oak_key, aliases, field) in renamed_settings() {
        for oak in [true, false] {
            let missing = [(oak_key, json!(oak))];
            let null: Vec<_> = once((oak_key, json!(oak)))
                .chain(aliases.iter().map(|key| (*key, Value::Null)))
                .collect();
            assert_eq!(field(&decode_both(&missing)), Some(oak));
            assert_eq!(field(&decode_both(&null)), Some(oak));
        }
        let all_null: Vec<_> = aliases.iter().map(|key| (*key, Value::Null)).collect();
        assert_eq!(field(&decode_both(&all_null)), None);
    }
}

/// Either diagnostics alias can disable diagnostics. If one alias is missing,
/// the other decides.
#[test]
fn test_diagnostics_aliases_combine_by_and() {
    let cases = [
        (Some(true), Some(true), Some(true)),
        (Some(true), Some(false), Some(false)),
        (Some(false), Some(true), Some(false)),
        (Some(true), None, Some(true)),
        (None, Some(false), Some(false)),
        (None, None, None),
    ];
    for (enabled, enable, expected) in cases {
        let mut settings = vec![];
        settings.extend(enabled.map(|value| (DIAGNOSTICS_ENABLED_ALIAS, json!(value))));
        settings.extend(enable.map(|value| (DIAGNOSTICS_ENABLE_ALIAS, json!(value))));
        assert_eq!(decode_both(&settings).diagnostics_enable, expected);
    }
}

/// A pulled boolean overrides `initializationOptions`. A pulled `null` uses
/// the initialization value.
#[tokio::test]
async fn test_renamed_key_layers_over_initialization_options() {
    let _aux = init_aux_for_test();
    let options = json!({ "oak": { "symbols": { "includeAssignmentsInBlocks": true } } });
    let mut session = Session::start(&[], Some(options)).await;
    assert!(
        session
            .state
            .world()
            .config
            .symbols
            .include_assignments_in_blocks
    );

    for (value, expected) in [(json!(false), false), (Value::Null, true)] {
        session
            .client
            .set_setting(OAK_SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_SETTING, value);
        session
            .state
            .handle_event_to_quiescence(did_change_configuration())
            .await;
        assert_eq!(
            session
                .state
                .world()
                .config
                .symbols
                .include_assignments_in_blocks,
            expected
        );
    }
}

/// Every decoded key must be available from the requested sections, and
/// every requested alias must be decoded.
#[test]
fn test_decoder_reads_only_pulled_keys() {
    let read = RefCell::new(Vec::<String>::new());
    decode_settings(|key| {
        read.borrow_mut().push(key.to_string());
        None
    });
    let read = read.into_inner();

    for key in &read {
        assert!(key.starts_with("oak.") || ALIAS_KEYS.contains(&key.as_str()));
    }
    for key in ALIAS_KEYS {
        assert!(read.iter().any(|read_key| read_key == key));
    }
}

type Field = fn(&LspSettings) -> Option<bool>;

fn renamed_settings() -> [(&'static str, &'static [&'static str], Field); 3] {
    [
        (
            "oak.diagnostics.enabled",
            &[DIAGNOSTICS_ENABLED_ALIAS, DIAGNOSTICS_ENABLE_ALIAS],
            |settings| settings.diagnostics_enable,
        ),
        (
            "oak.symbols.includeAssignmentsInBlocks",
            &[SYMBOLS_INCLUDE_ASSIGNMENTS_IN_BLOCKS_ALIAS],
            |settings| settings.include_assignments_in_blocks,
        ),
        (
            "oak.workspaceSymbols.includeCommentSections",
            &[WORKSPACE_SYMBOLS_INCLUDE_COMMENT_SECTIONS_ALIAS],
            |settings| settings.include_comment_sections,
        ),
    ]
}

/// Decode `settings`, given as dotted keys, both as `initializationOptions`
/// and as the answers to a pull, and check that the two sources agree.
fn decode_both(settings: &[(&str, Value)]) -> LspSettings {
    // Indexing `null` by a string turns it into an object.
    let mut options = Value::Null;
    for (key, value) in settings {
        let mut slot = &mut options;
        for segment in key.split('.') {
            slot = &mut slot[segment];
        }
        *slot = value.clone();
    }

    let mut answers = HashMap::from([(OAK_SECTION, options[OAK_SECTION].clone())]);
    for (key, value) in settings {
        if ALIAS_KEYS.contains(key) {
            answers.insert(*key, value.clone());
        }
    }

    let pulled = pulled_settings(&answers);
    assert_eq!(initialization_options(&options), pulled);
    pulled
}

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
