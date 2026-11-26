use std::convert::Infallible;
use std::path::PathBuf;

use aether_lsp_utils::proto::from_proto;
use oak_completion::CompletionOptions;
use oak_completion::completions;
use oak_lsp::backend::LspResult;
use oak_lsp::backend::serve;
use oak_lsp::environments::RExecutable;
use oak_lsp::handlers::DiagnosticsHost;
use oak_lsp::handlers::EventContext;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::HostProfile;
use oak_lsp::handlers::RequestContext;
use oak_lsp::traits::url::UriExt;
use tower_lsp_server::ls_types::CompletionList;
use tower_lsp_server::ls_types::CompletionParams;
use tower_lsp_server::ls_types::CompletionResponse;
use tower_lsp_server::ls_types::ServerInfo;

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
    runtime.block_on(async {
        serve(
            tokio::io::stdin(),
            tokio::io::stdout(),
            Oak,
            r,
            |_, _| {},
            |builder| builder,
        )
        .await;
    });
    Ok(())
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

#[derive(Debug)]
struct Oak;

impl Handlers for Oak {
    type Request = Infallible;
    type Response = Infallible;
    type Event = Infallible;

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
        index_workspace_rd: false,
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
        cx: &RequestContext<'_, Infallible>,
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
            items: items.into_iter().map(|item| item.item).collect(),
        })))
    }

    fn request(&self, request: Infallible, _: &RequestContext<'_, Infallible>) -> LspResult<Infallible> {
        match request {}
    }

    fn event(&mut self, event: Infallible, _: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {}
    }
}

#[cfg(test)]
mod tests;
