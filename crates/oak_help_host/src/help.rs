//! Connect the shared request handlers to the help cache and render workers.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aether_path::FilePath;
use oak_completion::DocumentationRoute;
use oak_completion::DocumentedItem;
use oak_completion::ResolveTarget;
use oak_completion::resolve_target;
use oak_db::Environment;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::HelpLookup;
use oak_help::HelpTarget;
use oak_ide::DocumentationTarget;
use oak_lsp::backend::LspResult;
use oak_lsp::handlers::Answer;
use oak_lsp::handlers::EventContext;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::handlers::RequestContext;
use oak_lsp::help::RHtmlHelp;
use oak_lsp::help_handlers::DocumentedParameter;
use oak_lsp::help_handlers::FallbackScope;
use oak_lsp::help_handlers::HoverFallback;
use oak_lsp::help_handlers::HoverReply;
use oak_lsp::help_handlers::HoverRequest;
use oak_lsp::help_handlers::SignatureHelpReply;
use oak_lsp::help_handlers::SignatureHelpRequest;
use oak_lsp::help_handlers::handle_hover;
use oak_lsp::help_handlers::handle_signature_help;
use oak_lsp::state::WorldState;
use oak_lsp::traits::url::UriExt;
use serde_json::json;
use stdext::panic::Recovery;
use stdext::panic::catch_unwind;
use stdext::result::ResultExt;
use tokio::time::Instant;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;

use crate::help_jobs::DemandEvent;
use crate::help_jobs::HelpEvent;
use crate::help_jobs::HelpSchedule;
use crate::help_jobs::HelpWorkers;
use crate::help_jobs::QueuedJob;
use crate::help_jobs::RequestedRender;
use crate::help_jobs::Waiter;

const WAITER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESOLVE_ITEMS: usize = 8192;

/// Cached help and render scheduling for one language server host, used on its
/// main loop.
///
/// The host's [`Handlers`] implementation forwards [`Handlers::hover()`],
/// [`Handlers::signature_help()`] and [`Handlers::completion_resolve()`] here,
/// and passes completion items through [`Self::completion_item()`]. It also
/// forwards [`Handlers::world_changed()`], help events and
/// [`Handlers::pending_reply_cancelled()`].
///
/// Requests use cached pages. When rendering is enabled, a cache miss can
/// queue a render. Hover and completion resolution return [`Answer::Pending`]
/// while waiting for the render, with a timeout. Signature help does not wait.
///
/// The host can pass a fallback that supplies formals, and for callees
/// without a documentation target also pages and parameter descriptions,
/// such as from an R session. [`handle_hover()`] and
/// [`handle_signature_help()`] decide when it is consulted and which parts of
/// its answer are used.
///
/// The default has no help cache or render workers.
#[derive(Debug, Default)]
pub struct HelpHost {
    cache: Option<Arc<HelpCache>>,
    workers: Option<Arc<HelpWorkers>>,
    schedule: HelpSchedule,
    posted_demand: Arc<()>,
    resolve_items: RefCell<ResolveItems>,
}

impl HelpHost {
    /// Use `cache` for help and `r` to render missing pages, installed and
    /// workspace alike (see [`HelpCache::with_workspace_r()`]). Without `r`,
    /// no renders are queued: requests answer from cached pages and static
    /// signatures.
    ///
    /// `r` decides only which R renders a cache miss. A page already in the
    /// shared on-disk cache, possibly rendered by another process with another
    /// R, is served as is. `r` should be an absolute executable path, because
    /// renders run with another working directory.
    pub fn new(cache: HelpCache, r: Option<PathBuf>) -> Self {
        let Some(r) = r else {
            return Self {
                cache: Some(Arc::new(cache)),
                ..Self::default()
            };
        };
        let cache = Arc::new(cache.with_workspace_r(r.clone()));
        let workers = Arc::new(HelpWorkers::new(Arc::clone(&cache), r));
        Self {
            cache: Some(cache),
            workers: Some(workers),
            ..Self::default()
        }
    }

    /// Return the render workers, if rendering is enabled. Call
    /// [`HelpWorkers::connect()`] in the `on_start` hook of
    /// [`oak_lsp::backend::serve()`], and await [`HelpWorkers::shutdown()`]
    /// after `serve()` returns.
    pub fn workers(&self) -> Option<Arc<HelpWorkers>> {
        self.workers.as_ref().map(Arc::clone)
    }

    /// Return help for the symbol at the cursor: its cached page, or else its
    /// static signature or the fallback's answer. A miss that can be rendered
    /// returns [`Answer::Pending`] and completes when the render finishes or
    /// times out.
    ///
    /// `fallback` answers as described in [`handle_hover()`]. Pass
    /// `|_, _| Ok(None)` for no fallback.
    pub fn hover<E: From<HelpEvent> + Send>(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, E>,
        fallback: impl FnOnce(&HoverRequest, &FallbackScope) -> anyhow::Result<Option<HoverFallback>>,
    ) -> LspResult<Answer<Option<Hover>>> {
        let mut miss = None;
        let mut fallback_answer = None;
        let deadline = Instant::now() + WAITER_TIMEOUT;
        let result = hover_reply(
            self.cache.as_deref(),
            params.clone(),
            cx.world,
            &mut miss,
            |request, scope| {
                let answer = fallback(request, scope);
                if let Ok(Some(reply)) = &answer {
                    fallback_answer = Some(FallbackAnswer {
                        callee: request.callee.clone(),
                        scope: scope.clone(),
                        reply: reply.clone(),
                    });
                }
                answer
            },
        )?;
        let Some(job) = self.queue(miss) else {
            return Ok(Answer::Ready(result));
        };
        let id = cx.pending.next_id();
        let waiter = Waiter::Hover(id, params, fallback_answer);
        self.post_demand(cx, job, Some(waiter), deadline)?;
        Ok(Answer::Pending(id))
    }

    /// Return signature help from the shared handler, with parameter
    /// descriptions from the called function's cached help page. If rendering
    /// is enabled and the lookup returns a render job, queue it for later
    /// requests without waiting.
    ///
    /// `fallback` supplies parameters as described in
    /// [`handle_signature_help()`], and the page's descriptions attach to them
    /// when static analysis can't describe the callee. Pass `|_, _| Ok(None)`
    /// for no fallback. Return `None` outside a call, or when neither static
    /// analysis nor `fallback` supplies parameters.
    pub fn signature_help<E: From<HelpEvent> + Send>(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, E>,
        fallback: impl FnOnce(
            &SignatureHelpRequest,
            &FallbackScope,
        ) -> anyhow::Result<Option<Vec<DocumentedParameter>>>,
    ) -> LspResult<Option<SignatureHelp>> {
        let mut miss = None;
        let path = params
            .text_document_position_params
            .text_document
            .uri
            .to_document_path()?;
        let documentation = |request: &SignatureHelpRequest| {
            let Some(topic) = &request.topic else {
                return Ok(SignatureHelpReply::Decline);
            };
            let Some(html) = lookup(
                self.cache.as_deref(),
                cx.world,
                &path,
                request.lookup.target.as_ref(),
                &topic.name,
                &mut miss,
            ) else {
                return Ok(SignatureHelpReply::Decline);
            };
            let help = RHtmlHelp::from_html(&html);
            Ok(SignatureHelpReply::Describe(
                help.parameter_descriptions().unwrap_or_default(),
            ))
        };
        let result = handle_signature_help(params, cx.world, documentation, fallback)?;
        if let Some(job) = self.queue(miss) {
            self.post_demand(cx, job, None, Instant::now()).log_err();
        }
        Ok(result)
    }

    /// Prepare a completion item from `candidate` for the document at `path`.
    /// Register its documentation target, if available, so
    /// [`Self::completion_resolve()`] can retrieve help later.
    pub fn completion_item<E>(
        &self,
        candidate: DocumentedItem,
        path: &FilePath,
        cx: &RequestContext<'_, E>,
    ) -> CompletionItem {
        let mut item = candidate.item;
        let (Some(_), Some(documentation)) = (&self.cache, candidate.documentation) else {
            return item;
        };
        let target = documentation.target;
        let help = HelpTarget::snapshot(cx.world.db(), &target);
        if help.candidates().is_empty() {
            return item;
        }
        let Some(request) = resolve_target(&item).log_err().flatten() else {
            return item;
        };
        let id = self.resolve_items.borrow_mut().insert(ResolveData {
            path: path.clone(),
            environment: target.environment(),
            help,
            route: documentation.route,
            request,
        });
        // Never deserialize a library path or a Salsa ID supplied by the client.
        item.data = Some(json!({ "oakHelp": id }));
        item
    }

    /// Add help documentation to `item` if [`Self::completion_item()`]
    /// registered its target and that target is still current. Leave existing
    /// documentation unchanged.
    pub fn completion_resolve<E: From<HelpEvent> + Send>(
        &self,
        mut item: CompletionItem,
        cx: &RequestContext<'_, E>,
    ) -> LspResult<Answer<CompletionItem>> {
        let items = self.resolve_items.borrow();
        let Some(data) = items.get(&item) else {
            return Ok(Answer::Ready(item));
        };
        let mut miss = None;
        let deadline = Instant::now() + WAITER_TIMEOUT;
        self.resolve_reply(&mut item, data, cx.world, &mut miss)
            .log_err();
        let Some(job) = self.queue(miss) else {
            return Ok(Answer::Ready(item));
        };
        let id = cx.pending.next_id();
        self.post_demand(
            cx,
            job,
            Some(Waiter::Resolve(id, Box::new(item), data.clone())),
            deadline,
        )?;
        Ok(Answer::Pending(id))
    }

    /// Return the job queued with the workers' R, or `None` when this host
    /// does not render or its workers are unconnected or stopping.
    ///
    /// Workers that were never connected would drop the demand event, leaving a
    /// pending reply that never completes, so the request answers at once from
    /// the cache instead. Stopping workers would not strand a reply, because
    /// `oak_lsp::backend::serve()` rejects pending replies when the session
    /// stops, but the request still answers at once from the cache rather than
    /// wait for that rejection.
    fn queue(&self, miss: Option<RequestedRender>) -> Option<QueuedJob> {
        let workers = self.workers.as_ref()?;
        if workers.is_stopping() {
            return None;
        }
        Some(workers.queue(miss?))
    }

    fn post_demand<E: From<HelpEvent> + Send>(
        &self,
        cx: &RequestContext<'_, E>,
        job: QueuedJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        cx.events
            .send(E::from(HelpEvent::Demand(Box::new(DemandEvent {
                job,
                waiter,
                deadline,
                _posted: Arc::clone(&self.posted_demand),
            }))))
    }

    fn resolve_reply(
        &self,
        item: &mut CompletionItem,
        data: &ResolveData,
        world: &WorldState,
        miss: &mut Option<RequestedRender>,
    ) -> anyhow::Result<()> {
        let Some(cache) = &self.cache else {
            return Ok(());
        };
        if item.documentation.is_some() || !data.is_current(world) {
            return Ok(());
        }
        let alias = match &data.request {
            ResolveTarget::Parameter { function, .. } => function,
            ResolveTarget::Function { name } | ResolveTarget::Topic { name } => name,
        };
        let Some(html) = lookup_html(cache, world, &data.path, &data.help, alias, miss) else {
            return Ok(());
        };
        let help = RHtmlHelp::from_html(&html);
        let doc = match &data.request {
            ResolveTarget::Parameter { name, .. } => help.parameter(name)?,
            ResolveTarget::Function { .. } | ResolveTarget::Topic { .. } => Some(page(&help)?),
        };
        item.documentation = doc.map(Documentation::MarkupContent);
        Ok(())
    }

    /// Prefetch help for packages attached by open documents after a world
    /// refresh. Call from [`Handlers::world_changed()`].
    pub fn world_changed<H: Handlers>(&mut self, cx: &mut EventContext<'_, H>) {
        let Some(workers) = &self.workers else {
            return;
        };
        if workers.is_stopping() {
            return;
        }
        self.schedule
            .withdraw_cancelled(|key| cx.pending.is_waiting(key));
        self.schedule.prefetch(workers, cx.world_mut());
        self.admit(cx, Vec::new(), false);
    }

    /// Handle a help event unwrapped from the host's event type by
    /// [`Handlers::event()`].
    pub fn event<H: Handlers>(&mut self, event: HelpEvent, cx: &mut EventContext<'_, H>) {
        let Some(workers) = &self.workers else {
            return;
        };
        if workers.is_stopping() {
            return;
        }
        self.schedule
            .withdraw_cancelled(|key| cx.pending.is_waiting(key));
        let (ready, prefetch) = match event {
            HelpEvent::Demand(demand) => {
                let DemandEvent {
                    job,
                    waiter,
                    deadline,
                    ..
                } = *demand;
                let ready = if waiter
                    .as_ref()
                    .is_some_and(|waiter| !cx.pending.is_waiting(waiter.key()))
                {
                    None
                } else {
                    self.schedule.demand(workers, job, waiter, deadline)
                };
                (ready.into_iter().collect(), false)
            },
            HelpEvent::Finished(id, success) => (self.schedule.finish(&id, success), false),
            HelpEvent::AdmitPrefetch => {
                self.schedule.prefetch_admission_received();
                // An earlier request can post demand behind this admission event.
                (Vec::new(), Arc::strong_count(&self.posted_demand) == 1)
            },
            HelpEvent::Timeout(key) => (
                self.schedule.remove_waiter(key).into_iter().collect(),
                false,
            ),
        };
        self.admit(cx, ready, prefetch);
    }

    fn admit<H: Handlers>(
        &mut self,
        cx: &mut EventContext<'_, H>,
        mut ready: Vec<Waiter>,
        prefetch: bool,
    ) {
        let Some(workers) = &self.workers else {
            return;
        };
        let client = cx.work_done_progress().then_some(cx.client);
        ready.extend(
            self.schedule
                .start(workers, client, cx.world_mut(), prefetch),
        );
        for waiter in ready {
            match waiter {
                // The host fallback is a non-`'static` `FnOnce` that borrows
                // the host for one request, so it can't be called again here.
                // Its answer from the request stands in for it, and
                // `handle_hover()` applies its rules again, now against the
                // current world: the answer is used only if the render left no
                // page, static analysis still can't describe the callee, and
                // the callee and scope are unchanged.
                Waiter::Hover(id, params, fallback_answer) => cx.pending.complete(id, |world| {
                    let path = params
                        .text_document_position_params
                        .text_document
                        .uri
                        .to_document_path()?;
                    if world.open_file(&path).is_err() {
                        return Ok(None);
                    }
                    hover_reply(
                        self.cache.as_deref(),
                        params,
                        world,
                        &mut None,
                        |request, scope| {
                            Ok(fallback_answer.and_then(|answer| answer.reply_for(request, scope)))
                        },
                    )
                }),
                Waiter::Resolve(id, mut item, data) => cx.pending.complete(id, |world| {
                    self.resolve_reply(&mut item, &data, world, &mut None)
                        .log_err();
                    Ok(*item)
                }),
            }
        }
    }

    /// Stop waiting on renders for `key`. Call from
    /// [`Handlers::pending_reply_cancelled()`].
    pub fn cancel(&mut self, key: ReplyKey) {
        self.schedule.remove_waiter(key);
    }
}

fn hover_reply(
    cache: Option<&HelpCache>,
    params: HoverParams,
    world: &WorldState,
    miss: &mut Option<RequestedRender>,
    fallback: impl FnOnce(&HoverRequest, &FallbackScope) -> anyhow::Result<Option<HoverFallback>>,
) -> LspResult<Option<Hover>> {
    let documentation = |request: &HoverRequest| {
        let Some(html) = hover_html(cache, world, request, miss) else {
            return Ok(HoverReply::Decline);
        };
        Ok(HoverReply::Page(page(&RHtmlHelp::from_html(&html))?))
    };
    handle_hover(params, world, documentation, fallback)
}

pub(crate) fn hover_job(
    cache: &HelpCache,
    params: &HoverParams,
    world: &WorldState,
) -> Option<HelpJob> {
    catch_unwind(Recovery::Always, || -> LspResult<Option<HelpJob>> {
        let mut miss = None;
        let documentation = |request: &HoverRequest| {
            hover_html(Some(cache), world, request, &mut miss);
            Ok(HoverReply::Decline)
        };
        handle_hover(params.clone(), world, documentation, |_, _| Ok(None))?;
        Ok(miss.map(RequestedRender::into_job))
    })
    .ok()?
    .ok()
    .flatten()
}

fn hover_html(
    cache: Option<&HelpCache>,
    world: &WorldState,
    request: &HoverRequest,
    miss: &mut Option<RequestedRender>,
) -> Option<String> {
    lookup(
        cache,
        world,
        request.file.path(world.db()),
        request.lookup.target.as_ref(),
        &request.topic.name,
        miss,
    )
}

fn lookup(
    cache: Option<&HelpCache>,
    world: &WorldState,
    path: &FilePath,
    target: Option<&DocumentationTarget>,
    alias: &str,
    miss: &mut Option<RequestedRender>,
) -> Option<String> {
    lookup_html(
        cache?,
        world,
        path,
        &HelpTarget::snapshot(world.db(), target?),
        alias,
        miss,
    )
}

fn lookup_html(
    cache: &HelpCache,
    world: &WorldState,
    path: &FilePath,
    target: &HelpTarget,
    alias: &str,
    miss: &mut Option<RequestedRender>,
) -> Option<String> {
    match cache.lookup(world.db(), target, alias).log_err()? {
        HelpLookup::Html(html) => Some(html),
        HelpLookup::Render(job) => {
            *miss = Some(RequestedRender::new(job, path.clone(), target, alias));
            None
        },
        // Workspace topics wait for library paths and watcher updates with the
        // static fallback, like installed topics without a cached page.
        HelpLookup::Failed |
        HelpLookup::NotDocumented |
        HelpLookup::NotReady |
        HelpLookup::Unavailable => None,
    }
}

/// The host fallback's hover answer, kept with a hover waiting for a render.
#[derive(Debug)]
pub(crate) struct FallbackAnswer {
    callee: String,
    scope: FallbackScope,
    reply: HoverFallback,
}

impl FallbackAnswer {
    /// The kept reply, if the completed hover asks about the same callee in
    /// the same scope. An edit processed meanwhile can put another name under
    /// the cursor, or give it a target or a static binding.
    fn reply_for(self, request: &HoverRequest, scope: &FallbackScope) -> Option<HoverFallback> {
        (self.callee == request.callee && self.scope == *scope).then_some(self.reply)
    }
}

fn page(help: &RHtmlHelp) -> anyhow::Result<MarkupContent> {
    Ok(MarkupContent {
        kind: MarkupKind::Markdown,
        value: help.markdown()?,
    })
}

/// Resolve data for completion items, keyed by the id in an item's `data`.
///
/// A host may create a [`HelpHost`] per connection, and a client may send an
/// item from an earlier one. Ids come from a process-wide counter, so such an
/// id names no entry here.
#[derive(Debug)]
struct ResolveItems<T = ResolveData> {
    entries: BTreeMap<u64, T>,
}

// Derived `Default` would require `T: Default`, which `ResolveData` lacks.
impl<T> Default for ResolveItems<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}

impl<T> ResolveItems<T> {
    fn insert(&mut self, data: T) -> u64 {
        static NEXT_RESOLVE_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_RESOLVE_ID.fetch_add(1, Ordering::Relaxed);
        // Ids increase, so the first entry is the oldest.
        if self.entries.len() == MAX_RESOLVE_ITEMS {
            self.entries.pop_first();
        }
        self.entries.insert(id, data);
        id
    }

    fn get(&self, item: &CompletionItem) -> Option<&T> {
        let id = item.data.as_ref()?.get("oakHelp")?.as_u64()?;
        self.entries.get(&id)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolveData {
    path: FilePath,
    environment: Environment,
    help: HelpTarget,
    route: DocumentationRoute,
    request: ResolveTarget,
}

impl ResolveData {
    /// Whether the item's documentation still comes from the snapshotted
    /// candidates: following the route again in the current document and
    /// environment gives the same candidates with the same builds. The route
    /// decides where each candidate is selected, so a re-export's donor is
    /// checked in the re-exporting package's environment, not the document's.
    /// Otherwise the item stays undocumented, rather than showing a page of a
    /// package that no longer supplies the name, such as a re-export's
    /// previous donor.
    pub(crate) fn is_current(&self, world: &WorldState) -> bool {
        let db = world.db();
        let Ok(open) = world.open_file(&self.path) else {
            return false;
        };
        let file = open.file();
        self.environment.is_live(db) &&
            file.environment(db) == self.environment &&
            self.route
                .target(db, file)
                .is_some_and(|target| HelpTarget::snapshot(db, &target) == self.help)
    }
}

#[cfg(test)]
mod tests;
