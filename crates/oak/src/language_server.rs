use std::convert::Infallible;
use std::path::PathBuf;

use aether_lsp_utils::proto::from_proto;
use oak_completion::CompletionOptions;
use oak_completion::completions;
use oak_help::HelpCache;
use oak_help_host::HelpEvent;
use oak_help_host::HelpHost;
use oak_lsp::backend::LspResult;
use oak_lsp::backend::serve;
use oak_lsp::environments::RExecutable;
use oak_lsp::handlers::Answer;
use oak_lsp::handlers::DiagnosticsHost;
use oak_lsp::handlers::EventContext;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::HostProfile;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::handlers::RequestContext;
use oak_lsp::traits::url::UriExt;
use stdext::env_flag_opt;
use stdext::panic::PanicPayload;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionList;
use tower_lsp_server::ls_types::CompletionParams;
use tower_lsp_server::ls_types::CompletionResponse;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;

use crate::find_r::find_r;

pub(crate) fn run(configured_r: Option<PathBuf>, without_r: bool) -> anyhow::Result<()> {
    let r = match without_r {
        true => {
            log::info!("Serving without R (--without-r)");
            RExecutable::Disabled
        },
        false => chosen_r(configured_r)?,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let render_help = env_flag_opt("OAK_HELP_RENDERING_ENABLED").unwrap_or(true);
    let help = match r.path() {
        // Without R no environment resolves its libraries, so no installed
        // package can be identified, and workspace pages need an R to render
        // them. Opening the cache can clean entries and wait on its lock, which
        // would only delay the `initialize` reply.
        None => HelpHost::default(),
        Some(path) => match HelpCache::open() {
            Ok(cache) => HelpHost::new(cache, render_help.then(|| path.to_path_buf())),
            Err(err) => {
                log::warn!("Package help disabled because its cache could not be opened: {err:?}");
                HelpHost::default()
            },
        },
    };
    let served = runtime.block_on(serve_oak(
        tokio::io::stdin(),
        tokio::io::stdout(),
        Oak { help },
        r,
    ));
    // `serve()` has logged the panic. Resuming it exits with the panic status
    // (101) instead of reporting a clean exit to the editor. Dropping the
    // runtime during the unwind would wait for its blocking threads, among
    // them the stdin read, which can't be cancelled and lasts until the
    // editor closes stdin.
    if let Err(payload) = served {
        runtime.shutdown_background();
        std::panic::resume_unwind(payload);
    }
    Ok(())
}

async fn serve_oak(
    read: impl AsyncRead + Unpin,
    write: impl AsyncWrite,
    host: Oak,
    r: RExecutable,
) -> Result<(), PanicPayload> {
    let workers = host.help.workers();
    let served = serve(
        read,
        write,
        host,
        r,
        |events, stopping| {
            if let Some(workers) = &workers {
                workers.connect(events, stopping);
            }
        },
        |builder| builder,
    )
    .await;
    if let Some(workers) = workers {
        workers.shutdown().await;
    }
    served
}

fn chosen_r(configured_r: Option<PathBuf>) -> anyhow::Result<RExecutable> {
    let Some(found) = find_r(configured_r) else {
        log::info!("No R executable found; serving without installed libraries");
        return Ok(RExecutable::NotFound);
    };
    let path = std::path::absolute(found.path)?;
    log::info!(
        "Using R executable {path} (found through {source})",
        path = path.display(),
        source = found.source
    );
    Ok(RExecutable::Found(path))
}

#[derive(Debug, Default)]
struct Oak {
    help: HelpHost,
}

impl Handlers for Oak {
    type Request = Infallible;
    type Response = Infallible;
    type Event = HelpEvent;

    const HOST_PROFILE: HostProfile = HostProfile {
        fatal: "The Oak language server crashed. If your editor doesn't restart it, \
                restart it from the editor (for example with `Oak: Restart Server` in VS Code). \
                The server log has the details.",
        request: "See Oak's stderr log for details.",
        request_log: "The backtrace is in Oak's stderr log.",
        background: "See Oak's stderr log for details.",
        diagnostics: DiagnosticsHost {
            // Oak resolves the default environment once at startup.
            restart: "restart the Oak language server",
            source: "oak",
        },
        // Oak serves workspace help from saved Rd files, without loading the package.
        index_workspace_rd: true,
    };

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "oak".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }
    }

    fn completion(
        &self,
        params: CompletionParams,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Option<CompletionResponse>> {
        let position = params.text_document_position;
        let path = position.text_document.uri.to_document_path()?;
        let file = cx.world.open_file(&path)?.file();
        let db = cx.world.db();
        let encoding = cx.world.config().position_encoding;
        let Ok(offset) = from_proto::offset_from_position(
            position.position,
            file.source_text(db),
            file.line_index(db),
            encoding,
        ) else {
            return Ok(None);
        };
        let trigger = params
            .context
            .and_then(|context| context.trigger_character)
            .and_then(|s| s.chars().next());
        let options = CompletionOptions {
            position_encoding: encoding,
            fallback_dir: cx
                .world
                .workspace()
                .folders
                .first()
                .map(|root| root.as_path().as_std_path()),
        };
        let (items, retry) = completions(db, file, offset, trigger, &options).into_parts();
        Ok(Some(CompletionResponse::List(CompletionList {
            is_incomplete: retry.any(),
            items: items
                .into_iter()
                .map(|item| self.help.completion_item(item, &path, cx))
                .collect(),
        })))
    }

    fn hover(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Answer<Option<Hover>>> {
        self.help.hover(params, cx, |_, _| Ok(None))
    }

    fn signature_help(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Option<SignatureHelp>> {
        self.help.signature_help(params, cx, |_, _| Ok(None))
    }

    fn completion_resolve(
        &self,
        item: CompletionItem,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Answer<CompletionItem>> {
        self.help.completion_resolve(item, cx)
    }

    fn request(
        &self,
        request: Infallible,
        _: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Infallible> {
        match request {}
    }

    fn world_changed(&mut self, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        self.help.world_changed(cx);
        Ok(())
    }

    fn event(&mut self, event: HelpEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        self.help.event(event, cx);
        Ok(())
    }

    fn pending_reply_cancelled(&mut self, reply: ReplyKey) {
        self.help.cancel(reply);
    }
}

#[cfg(test)]
mod tests;
