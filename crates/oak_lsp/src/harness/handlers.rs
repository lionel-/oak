//! A host for sessions and tests that need no host-specific behavior.

use std::convert::Infallible;
use std::path::PathBuf;

use tower_lsp_server::ls_types::ServerInfo;

use crate::backend::LspResult;
use crate::handlers::DiagnosticsHost;
use crate::handlers::EventContext;
use crate::handlers::Handlers;
use crate::handlers::HostProfile;
use crate::handlers::RequestContext;

/// A test host using the default request handlers. It accepts session scope
/// updates without requiring an R session and defines no custom requests.
#[derive(Debug, Default)]
pub struct TestHandlers;

#[derive(Debug)]
pub enum TestEvent {
    /// Supply names visible in the session without evaluating a command in R.
    SessionScopes(Vec<Vec<String>>),
    /// Supply the default environment's library paths as a host session would.
    DefaultLibraryPaths(Vec<PathBuf>),
}

impl Handlers for TestHandlers {
    type Request = Infallible;
    type Response = Infallible;
    type Event = TestEvent;

    const HOST_PROFILE: HostProfile = HostProfile {
        fatal: "The test language server crashed. Report the crash with the test output.",
        request: "See the test output for the request panic.",
        request_log: "See the test output for the backtrace.",
        background: "See the test output for the background panic.",
        diagnostics: DiagnosticsHost {
            restart: "restart the test server",
            source: "ark",
        },
        index_workspace_rd: false,
    };

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: String::from("LSP test harness"),
            version: None,
        }
    }

    fn request(
        &self,
        request: Infallible,
        _cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: TestEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {
            TestEvent::SessionScopes(scopes) => cx.world_mut().set_session_scopes(scopes),
            TestEvent::DefaultLibraryPaths(paths) => cx.set_default_library_paths(paths),
        }
        Ok(())
    }
}
