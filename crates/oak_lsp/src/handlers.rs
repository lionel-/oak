//
// handlers.rs
//
// Copyright (C) 2024-2026 Posit Software, PBC. All rights reserved.
//
//

//! Host request and event handling through [`Handlers`], with shared handlers
//! for requests that do not require an R session.

use std::fmt::Debug;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use aether_path::FilePath;
use biome_text_size::TextRange;
use legacy_ide::code_action::code_actions;
use legacy_ide::folding_range::folding_range;
use legacy_ide::selection_range::selection_ranges;
use serde_json::Value;
use stdext::result::ResultExt;
use tower_lsp_server::ls_types::CodeActionParams;
use tower_lsp_server::ls_types::CodeActionResponse;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionParams;
use tower_lsp_server::ls_types::CompletionResponse;
use tower_lsp_server::ls_types::DidChangeWatchedFilesParams;
use tower_lsp_server::ls_types::DocumentOnTypeFormattingParams;
use tower_lsp_server::ls_types::DocumentSymbolParams;
use tower_lsp_server::ls_types::DocumentSymbolResponse;
use tower_lsp_server::ls_types::FoldingRange;
use tower_lsp_server::ls_types::FoldingRangeParams;
use tower_lsp_server::ls_types::GotoDefinitionParams;
use tower_lsp_server::ls_types::GotoDefinitionResponse;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::MessageType;
use tower_lsp_server::ls_types::PrepareRenameResponse;
use tower_lsp_server::ls_types::ReferenceParams;
use tower_lsp_server::ls_types::RenameParams;
use tower_lsp_server::ls_types::SelectionRange;
use tower_lsp_server::ls_types::SelectionRangeParams;
use tower_lsp_server::ls_types::ServerCapabilities;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;
use tower_lsp_server::ls_types::SymbolInformation;
use tower_lsp_server::ls_types::TextDocumentPositionParams;
use tower_lsp_server::ls_types::TextEdit;
use tower_lsp_server::ls_types::WorkspaceEdit;
use tower_lsp_server::ls_types::WorkspaceSymbolParams;
use tower_lsp_server::Client;

use crate::analysis::AnalysisPool;
use crate::analysis::WorldStateSnapshot;
use crate::backend::LspResult;
use crate::capabilities::Capabilities;
pub use crate::connection::ConnectionHandle;
use crate::connection::ConnectionTasks;
use crate::document_symbols::document_symbols;
use crate::find_references::find_references;
use crate::goto_definition::goto_definition;
use crate::help_handlers;
use crate::help_handlers::HoverReply;
use crate::help_handlers::SignatureHelpReply;
use crate::main_loop::CoreSender;
use crate::main_loop::Event;
use crate::main_loop::LspState;
use crate::main_loop::TokioUnboundedSender;
pub use crate::pending::Answer;
pub use crate::pending::PendingIds;
pub use crate::pending::PendingReplies;
pub use crate::pending::ReplyId;
pub use crate::pending::ReplyKey;
use crate::quick_fixes::accepts_quick_fixes;
use crate::quick_fixes::quick_fixes;
use crate::rename;
use crate::state::WorldState;
use crate::traits::url::UriExt;
use crate::workspace_symbols::workspace_symbols;

/// Facts about the host that the shared core needs before the host's state
/// exists or after it has unwound, such as the wording of user-facing messages
/// that depend on how the host runs the server. [`Self::request`],
/// [`Self::request_log`] and [`Self::background`] are complete sentences
/// appended to shared panic messages, telling the reader where to find logs or
/// report a crash.
///
/// Facts the core can observe at runtime, such as session state a host pushes,
/// don't belong here.
#[derive(Debug)]
pub struct HostProfile {
    /// The whole message shown before a fatal crash shuts the server down.
    /// Whether the server comes back depends on the host: Ark's server stays
    /// down for the rest of the R session, while an editor can restart a
    /// standalone server.
    pub fatal: &'static str,
    /// Shown when a request fails but the server keeps running.
    pub request: &'static str,
    /// Written to the LSP log with the request panic message.
    pub request_log: &'static str,
    /// Shown when a background task panics.
    pub background: &'static str,
    pub diagnostics: DiagnosticsHost,
    /// Whether workspace scans and watcher updates index the saved Rd topics
    /// and local macro files of workspace packages, for a host that serves
    /// their help without loading the package in an R session. The core
    /// registers watchers for these files only when this is set.
    pub index_workspace_rd: bool,
}

/// Diagnostic wording that depends on the host running the language server.
/// Kept apart from the user's diagnostics settings, so settings updates never
/// touch it.
#[derive(Clone, Copy, Debug)]
pub struct DiagnosticsHost {
    /// Completes "take effect after you ..." in the environment failure
    /// diagnostic. It names the action that reruns R startup for the default
    /// environment, such as "restart R". For a host that supplies the
    /// default's paths, that is its own session's startup.
    pub restart: &'static str,

    /// The `source` label editors show next to the environment and `oak_db`
    /// diagnostics.
    pub source: &'static str,
}

/// Host hooks for requests, events, initialization and diagnostics.
/// Request handlers run inside `respond()`'s panic and cancellation recovery.
/// A host can override individual handlers while keeping the shared defaults.
///
/// By default, [`Self::completion()`] and [`Self::on_type_formatting()`]
/// return no result, and [`Self::completion_resolve()`] returns the item
/// unchanged. The core doesn't advertise on-type formatting, so a host that
/// overrides that handler also advertises it in [`Self::capabilities()`]. The
/// other request methods with defaults call shared handlers.
///
/// [`Self::hover()`] and [`Self::signature_help()`] use [`help_handlers`] with
/// a documentation source that always declines. When static analysis can
/// describe the callee, hover and signature help return its signature without
/// parameter documentation. A host with an R session can override these
/// defaults to supply help pages, parameter documentation and session formals.
/// Hover and completion resolve may also return [`Answer::Pending`], so the
/// main loop can handle other events until the host completes the reply.
pub trait Handlers: Debug + Send + 'static {
    /// Requests only this host serves, sent by the custom methods it registers
    /// on the service builder.
    type Request: Debug + Send;
    type Response: Debug + Send;

    /// Events the host posts into the main loop, handled by [`Self::event()`].
    type Event: Debug + Send;

    /// Available to recovery code even after the host's state has unwound.
    const HOST_PROFILE: HostProfile;

    fn server_info(&self) -> ServerInfo;

    /// Adjust the capabilities advertised in the `initialize` response.
    fn capabilities(&self, base: ServerCapabilities) -> ServerCapabilities {
        base
    }

    fn workspace_symbol(
        &self,
        params: WorkspaceSymbolParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<Vec<SymbolInformation>>> {
        handle_workspace_symbol(params, cx.world)
    }

    fn document_symbol(
        &self,
        params: DocumentSymbolParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<DocumentSymbolResponse>> {
        handle_document_symbol(
            params,
            cx.world,
            cx.capabilities.hierarchical_document_symbol_support(),
        )
    }

    fn folding_range(
        &self,
        params: FoldingRangeParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<Vec<FoldingRange>>> {
        handle_folding_range(params, cx.world)
    }

    fn completion(
        &self,
        _params: CompletionParams,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<CompletionResponse>> {
        Ok(None)
    }

    fn completion_resolve(
        &self,
        item: CompletionItem,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Answer<CompletionItem>> {
        Ok(Answer::Ready(item))
    }

    fn hover(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Answer<Option<Hover>>> {
        help_handlers::handle_hover(params, cx.world, |_| Ok(HoverReply::Decline), |_| Ok(None))
            .map(Answer::Ready)
    }

    fn signature_help(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<SignatureHelp>> {
        help_handlers::handle_signature_help(
            params,
            cx.world,
            |_| Ok(SignatureHelpReply::Decline),
            |_| Ok(None),
        )
    }

    fn goto_definition(
        &self,
        params: GotoDefinitionParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<GotoDefinitionResponse>> {
        handle_goto_definition(params, cx.world)
    }

    fn selection_range(
        &self,
        params: SelectionRangeParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<Vec<SelectionRange>>> {
        handle_selection_range(params, cx.world)
    }

    fn references(
        &self,
        params: ReferenceParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<Vec<Location>>> {
        handle_references(params, cx.world)
    }

    fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<PrepareRenameResponse>> {
        handle_prepare_rename(params, cx.world)
    }

    fn rename(
        &self,
        params: RenameParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<WorkspaceEdit>> {
        handle_rename(params, cx.world)
    }

    /// The main loop applies the request's indentation options before calling
    /// this method, unless the document's indent size and tab width differ.
    /// [`OpenFile::config()`](crate::open_file::OpenFile::config) exposes the
    /// resulting document configuration.
    fn on_type_formatting(
        &self,
        _params: DocumentOnTypeFormattingParams,
        _cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<Vec<TextEdit>>> {
        Ok(None)
    }

    fn code_action(
        &self,
        params: CodeActionParams,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Option<CodeActionResponse>> {
        handle_code_action(params, cx.capabilities, cx.world, |path| {
            self.should_diagnose(path)
        })
    }

    fn request(
        &self,
        request: Self::Request,
        cx: &RequestContext<'_, Self::Event>,
    ) -> LspResult<Self::Response>;

    /// Handle a host event inside the main loop's event boundary.
    fn event(&mut self, event: Self::Event, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()>
    where
        Self: Sized;

    /// Called once per coalesced world refresh, inside the main loop's event
    /// boundary. Schedule work here without waiting for it to finish.
    fn world_changed(&mut self, _cx: &mut EventContext<'_, Self>) -> anyhow::Result<()>
    where
        Self: Sized,
    {
        Ok(())
    }

    /// Called each time workspace scans settle with none pending, for a host
    /// that precomputes workspace-wide data off the main loop through
    /// [`SettledContext::spawn_analysis()`].
    fn workspace_settled(&self, _cx: &SettledContext<'_>) {}

    /// Extra LSP watcher globs registered at initialization. The editor
    /// interprets the patterns; the server does not match them again.
    fn watcher_globs(&self) -> Vec<String> {
        Vec::new()
    }

    /// If [`Self::watcher_globs()`] is nonempty, receive every watched-files
    /// notification as delivered by the editor, after the core handles it.
    /// Notifications do not identify which watcher fired. They can mix host,
    /// core and library changes or include URIs outside the workspace. The
    /// host decides which changes matter to it.
    fn watched_files_changed(
        &mut self,
        _params: DidChangeWatchedFilesParams,
        _cx: &mut EventContext<'_, Self>,
    ) -> anyhow::Result<()>
    where
        Self: Sized,
    {
        Ok(())
    }

    /// Cancellation or server shutdown removed a pending reply. The core has
    /// discarded its response sender; the host can discard its waiter too.
    fn pending_reply_cancelled(&mut self, _reply: ReplyKey) {}

    /// Called after the main loop applies an editor change to the document at
    /// `path`.
    fn did_change_document(&mut self, _path: &FilePath) {}

    /// Whether the host allows diagnostics and their quick fixes for the
    /// open document at `path`.
    fn should_diagnose(&self, _path: &FilePath) -> bool {
        true
    }
}

/// Read-only state for answering a request.
pub struct RequestContext<'a, E> {
    pub world: &'a WorldState,
    pub client: &'a Client,
    pub events: &'a HostEventSender<E>,
    pub pending: PendingIds,
    pub(crate) capabilities: &'a Capabilities,
    /// `None` when the main loop is driven without a connection, as in tests
    /// that build a `GlobalState` directly.
    pub(crate) connection: Option<&'a ConnectionTasks>,
}

impl<E> RequestContext<'_, E> {
    /// Whether the client sent `shutdown`, input reached EOF, or the
    /// transport ended. Returns `false` without a connection.
    pub fn is_stopping(&self) -> bool {
        self.connection.is_some_and(ConnectionTasks::is_stopping)
    }
}

/// A typed sender to the same queue as editor messages. It can be cloned for
/// use by a host-owned job without keeping a world snapshot alive.
pub struct HostEventSender<E>(Arc<dyn Fn(E) -> anyhow::Result<()> + Send + Sync>);

impl<E> Clone for HostEventSender<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<E: Send> HostEventSender<E> {
    pub(crate) fn new<H: Handlers<Event = E>>(tx: TokioUnboundedSender<Event<H>>) -> Self {
        Self(Arc::new(move |event| {
            tx.send(Event::Host(event))
                .map_err(|_| anyhow::anyhow!("The LSP main loop has stopped"))
        }))
    }

    pub fn send(&self, event: E) -> anyhow::Result<()> {
        (self.0)(event)
    }
}

/// Access to background analysis for [`Handlers::workspace_settled()`].
pub struct SettledContext<'a> {
    world: &'a WorldState,
    analysis_pool: &'a AnalysisPool,
}

impl<'a> SettledContext<'a> {
    pub(crate) fn new(world: &'a WorldState, analysis_pool: &'a AnalysisPool) -> Self {
        Self {
            world,
            analysis_pool,
        }
    }

    /// Run `task` on the analysis pool against a snapshot of the current world,
    /// behind the tasks already queued.
    ///
    /// A later write to the world cancels the task: Salsa unwinds its next
    /// query and the pool swallows the cancellation unwind without restarting
    /// the task. Tasks must tolerate stopping partway.
    ///
    /// `task` only borrows the snapshot so the pool can drop it when `task`
    /// returns. A snapshot moved elsewhere would keep blocking main-loop writes
    /// after the pool reports the task complete, because a Salsa write waits
    /// for every outstanding database handle to drop.
    pub fn spawn_analysis(&self, task: impl FnOnce(&WorldStateSnapshot) + Send + 'static) {
        self.analysis_pool
            .spawn(self.world.snapshot(), move |snapshot| task(&snapshot))
    }
}

/// State that a host event may write.
pub struct EventContext<'a, H: Handlers> {
    pub(crate) lsp_state: &'a mut LspState,
    pub(crate) core_tx: &'a CoreSender,
    pub(crate) events: &'a HostEventSender<H::Event>,
    /// `None` when the main loop is driven without a connection, as in tests
    /// that build a `GlobalState` directly. Such a context admits no tasks.
    pub(crate) connection: Option<&'a ConnectionTasks>,
    pub client: &'a Client,
    pub pending: PendingReplies<'a, H>,
}

impl<H: Handlers> EventContext<'_, H> {
    pub fn work_done_progress(&self) -> bool {
        self.lsp_state.capabilities.work_done_progress()
    }

    /// The sender to the main loop's queue, for posting host events.
    pub fn events(&self) -> &HostEventSender<H::Event> {
        self.events
    }

    /// Whether the client sent `shutdown`, input reached EOF, or the
    /// transport ended. Once stopping, [`Self::try_spawn()`] refuses new
    /// tasks. Returns `false` without a connection.
    pub fn is_stopping(&self) -> bool {
        self.connection.is_some_and(ConnectionTasks::is_stopping)
    }

    /// Spawn the future returned by `task` as a connection task. If the
    /// connection is stopping or absent, return `false` without calling
    /// `task`.
    ///
    /// The connection's owner awaits every admitted task before the
    /// connection ends, after setting the stop signal, so a task must finish
    /// promptly once [`ConnectionHandle::stopping`] becomes true. A task that
    /// ignores it holds the connection's teardown open.
    ///
    /// `task` is called on the runtime, at the start of the admitted task,
    /// never on the calling thread or under the admission lock. A refused
    /// spawn runs none of its code, so `task` may register work before
    /// returning its future.
    pub fn try_spawn<F>(
        &self,
        task: impl FnOnce(ConnectionHandle<H::Event>) -> F + Send + 'static,
    ) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
        H::Event: 'static,
    {
        let Some(connection) = self.connection else {
            return false;
        };
        let handle = ConnectionHandle {
            events: self.events.clone(),
            stopping: connection.stopping(),
        };
        connection.try_spawn(async move { task(handle).await })
    }

    pub fn world(&self) -> &WorldState {
        self.pending.world
    }

    pub fn world_mut(&mut self) -> &mut WorldState {
        self.pending.world
    }

    /// Resolve the default environment, used by files outside every workspace
    /// root and by virtual documents such as console input, to the host's
    /// library paths in `.libPaths()` order. From the first call on, the
    /// default no longer starts an R subprocess, and a subprocess result
    /// still in flight is dropped. Repeating the last paths does nothing, so
    /// a host can call this after every evaluation.
    pub fn set_default_library_paths(&mut self, paths: Vec<PathBuf>) {
        let lsp_state = &mut *self.lsp_state;
        lsp_state.environment_scheduler.set_host_default_paths(
            self.pending.world.db_mut(),
            paths,
            &lsp_state.environment_pool,
            self.core_tx,
        );
    }
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_workspace_symbol(
    params: WorkspaceSymbolParams,
    state: &WorldState,
) -> LspResult<Option<Vec<SymbolInformation>>> {
    Ok(Some(workspace_symbols(params, state)))
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_document_symbol(
    params: DocumentSymbolParams,
    state: &WorldState,
    hierarchical: bool,
) -> LspResult<Option<DocumentSymbolResponse>> {
    document_symbols(&params, state, hierarchical)
        .map(Some)
        .or_else(|err| {
            // Missing doc: Why are we not propagating errors to the frontend?
            crate::log_error!("{err:?}");
            Ok(None)
        })
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_folding_range(
    params: FoldingRangeParams,
    state: &WorldState,
) -> LspResult<Option<Vec<FoldingRange>>> {
    let path = params.text_document.uri.to_document_path()?;
    let file = state.open_file(&path)?.file();
    let db = state.db();
    match folding_range(db, file) {
        Ok(foldings) => Ok(Some(foldings)),
        Err(err) => {
            crate::log_error!("{err:?}");
            Ok(None)
        },
    }
}

pub(crate) async fn handle_execute_command(client: &Client) -> LspResult<Option<Value>> {
    match client.apply_edit(WorkspaceEdit::default()).await {
        Ok(res) if res.applied => client.log_message(MessageType::INFO, "applied").await,
        Ok(_) => client.log_message(MessageType::INFO, "rejected").await,
        Err(err) => client.log_message(MessageType::ERROR, err).await,
    }
    Ok(None)
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_goto_definition(
    params: GotoDefinitionParams,
    state: &WorldState,
) -> LspResult<Option<GotoDefinitionResponse>> {
    Ok(goto_definition(params, state).log_err().flatten())
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_selection_range(
    params: SelectionRangeParams,
    state: &WorldState,
) -> LspResult<Option<Vec<SelectionRange>>> {
    let path = params.text_document.uri.to_document_path()?;
    let file = state.open_file(&path)?.file();

    // `selection_ranges()` answers one range per position or none at all, so a
    // single stale position answers no result for the whole request.
    for position in &params.positions {
        if state.request_offset(file, *position).is_none() {
            return Ok(None);
        }
    }

    Ok(selection_ranges(
        state.db(),
        file,
        params.positions,
        state.config.position_encoding,
    )?)
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_references(
    params: ReferenceParams,
    state: &WorldState,
) -> LspResult<Option<Vec<Location>>> {
    let locations = match find_references(params, state) {
        Ok(locations) => locations,
        Err(_error) => {
            return Ok(None);
        },
    };

    if locations.is_empty() {
        Ok(None)
    } else {
        Ok(Some(locations))
    }
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_prepare_rename(
    params: TextDocumentPositionParams,
    state: &WorldState,
) -> LspResult<Option<PrepareRenameResponse>> {
    Ok(rename::prepare_rename(params, state)?)
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_rename(
    params: RenameParams,
    state: &WorldState,
) -> LspResult<Option<WorkspaceEdit>> {
    // Propagate error to the frontend to give actionable feedback to the user.
    // All errors thrown by `rename()` must be informative for users.
    Ok(rename::rename(params, state)?)
}

#[tracing::instrument(level = "info", skip_all)]
pub(crate) fn handle_code_action(
    params: CodeActionParams,
    capabilities: &Capabilities,
    state: &WorldState,
    should_diagnose: impl Fn(&FilePath) -> bool,
) -> LspResult<Option<CodeActionResponse>> {
    let path = params.text_document.uri.to_document_path()?;
    let file = state.open_file(&path)?;
    let db = state.db();
    let encoding = state.config.position_encoding;

    let range = params.range;
    let (Some(start), Some(end)) = (
        state.request_offset(file.file(), range.start),
        state.request_offset(file.file(), range.end),
    ) else {
        return Ok(None);
    };

    let actions = code_actions(
        db,
        file.file(),
        range,
        encoding,
        capabilities.code_action_literal_support(),
    )?;
    let mut response = actions.into_response(
        db,
        file.file(),
        file.wire_uri(),
        file.version(),
        encoding,
        capabilities.workspace_edit_document_changes(),
    );

    if accepts_quick_fixes(&params.context, capabilities) && should_diagnose(&path) {
        // `TextRange::new()` panics if the client sends the end before the start.
        let range = TextRange::new(start.min(end), start.max(end));
        response.extend(quick_fixes(state, &path, file, range, capabilities)?);
    }

    if response.is_empty() {
        Ok(None)
    } else {
        Ok(Some(response))
    }
}
