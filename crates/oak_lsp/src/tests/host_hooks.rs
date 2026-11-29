//! Tests for the capabilities a default host advertises and for its
//! `Handlers::workspace_settled()`.

use std::fs;

use super::utils::initialize;
use super::utils::test_client;
use crate::backend::LspResponse;
use crate::backend::RequestResponse;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;

/// Workspace symbols and on-type formatting come from hosts that override
/// their handlers, and the default `workspace_settled()` queues no analysis.
#[tokio::test]
async fn test_default_host_advertises_no_workspace_symbols_or_on_type_formatting() {
    let _aux = init_aux_for_test();
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("a.R"), "f <- function() 1\n").unwrap();
    let mut state = GlobalState::from_parts(
        TestHandlers,
        test_client(),
        WorldState::default(),
        LspState::new(),
    );

    let (event, mut response_rx) = initialize(workspace.path());
    state.handle_event_once(event).await;
    let Ok(RequestResponse::Result(Ok(LspResponse::Initialize(result)))) = response_rx.try_recv()
    else {
        panic!("Expected an initialize result");
    };
    assert_eq!(result.capabilities.workspace_symbol_provider, None);
    assert_eq!(
        result.capabilities.document_on_type_formatting_provider,
        None
    );

    state.pump_to_quiescence().await;
    assert_eq!(state.lsp_state().analysis_metrics().queued, 0);
}
