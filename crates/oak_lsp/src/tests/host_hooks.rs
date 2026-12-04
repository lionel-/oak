//! Tests for the capabilities a default host advertises and for its
//! `Handlers::workspace_settled()`.

use std::fs;

use tower_lsp_server::ls_types::OneOf;

use super::utils::initialize;
use super::utils::test_client;
use crate::backend::LspResponse;
use crate::backend::RequestResponse;
use crate::harness::TestHandlers;
use crate::main_loop::init_aux_for_test;
use crate::main_loop::GlobalState;
use crate::main_loop::LspState;
use crate::state::WorldState;

/// The default `workspace_settled()` queues no analysis after initialization.
#[tokio::test]
async fn test_default_host_advertises_workspace_symbols_but_no_on_type_formatting() {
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
    assert_eq!(
        result.capabilities.workspace_symbol_provider,
        Some(OneOf::Left(true))
    );
    assert_eq!(
        result.capabilities.document_on_type_formatting_provider,
        None
    );

    state.pump_to_quiescence().await;
    assert_eq!(state.lsp_state().analysis_metrics().queued, 0);
}
