use tower_lsp_server::LanguageServer;
use tower_lsp_server::LspService;
use tower_lsp_server::Server;
use tower_lsp_server::jsonrpc;
use tower_lsp_server::ls_types::InitializeParams;
use tower_lsp_server::ls_types::InitializeResult;
use tower_lsp_server::ls_types::ServerCapabilities;
use tower_lsp_server::ls_types::ServerInfo;

/// Serves a stub language server over stdio until the client sends `exit`.
///
/// The stub advertises no capabilities. Request handling belongs to the shared
/// server core in Ark's `oak_lsp` crate, which replaces this service rather than
/// growing a second core here.
pub(crate) fn run() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (service, socket) = LspService::new(|_client| Stub);
        Server::new(tokio::io::stdin(), tokio::io::stdout(), socket)
            .serve(service)
            .await;
    });

    log::info!("Language server exited");
    Ok(())
}

struct Stub;

impl LanguageServer for Stub {
    async fn initialize(&self, _params: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        log::info!("Initializing");
        Ok(InitializeResult {
            capabilities: ServerCapabilities::default(),
            server_info: Some(ServerInfo {
                name: String::from("oak"),
                version: Some(String::from(env!("CARGO_PKG_VERSION"))),
            }),
            offset_encoding: None,
        })
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        log::info!("Shutting down");
        Ok(())
    }
}
