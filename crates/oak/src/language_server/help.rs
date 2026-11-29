//! Connect the shared request handlers to Oak's help cache and render workers.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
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
use oak_lsp::handlers::ReplyKey;
use oak_lsp::handlers::RequestContext;
use oak_lsp::help::RHtmlHelp;
use oak_lsp::help_handlers::HoverReply;
use oak_lsp::help_handlers::HoverRequest;
use oak_lsp::help_handlers::SignatureHelpReply;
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

use super::Oak;
use super::help_jobs::DemandEvent;
use super::help_jobs::HelpEvent;
use super::help_jobs::HelpSchedule;
use super::help_jobs::HelpWorkers;
use super::help_jobs::QueuedJob;
use super::help_jobs::Waiter;

const WAITER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESOLVE_ITEMS: usize = 8192;

#[derive(Debug, Default)]
pub(super) struct HelpHost {
    cache: Option<Arc<HelpCache>>,
    workers: Option<Arc<HelpWorkers>>,
    schedule: HelpSchedule,
    posted_demand: Arc<()>,
    resolve_items: RefCell<ResolveItems>,
}

impl HelpHost {
    pub(super) fn new(cache: HelpCache, r: Option<PathBuf>) -> Self {
        let cache = Arc::new(match &r {
            Some(r) => cache.with_workspace_r(r.clone()),
            None => cache,
        });
        let workers = r.map(|r| Arc::new(HelpWorkers::new(Arc::clone(&cache), r)));
        Self {
            cache: Some(cache),
            workers,
            ..Self::default()
        }
    }

    pub(super) fn workers(&self) -> Option<Arc<HelpWorkers>> {
        self.workers.as_ref().map(Arc::clone)
    }

    pub(super) fn hover(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Answer<Option<Hover>>> {
        let mut miss = None;
        let deadline = Instant::now() + WAITER_TIMEOUT;
        let result = hover_reply(self.cache.as_deref(), params.clone(), cx.world, &mut miss)?;
        let (Some(job), true) = (miss, self.workers.is_some()) else {
            return Ok(Answer::Ready(result));
        };
        let id = cx.pending.next_id();
        self.post_demand(cx, job, Some(Waiter::Hover(id, params)), deadline)?;
        Ok(Answer::Pending(id))
    }

    pub(super) fn signature_help(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Option<SignatureHelp>> {
        let mut miss = None;
        let path = params
            .text_document_position_params
            .text_document
            .uri
            .to_document_path()?;
        let result = handle_signature_help(params, cx.world, |request| {
            let Some(topic) = request.topic else {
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
        })?;
        if let (Some(job), true) = (miss, self.workers.is_some()) {
            self.post_demand(cx, job, None, Instant::now()).log_err();
        }
        Ok(result)
    }

    pub(super) fn completion_item(
        &self,
        candidate: DocumentedItem,
        path: &FilePath,
        cx: &RequestContext<'_, HelpEvent>,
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

    pub(super) fn completion_resolve(
        &self,
        mut item: CompletionItem,
        cx: &RequestContext<'_, HelpEvent>,
    ) -> LspResult<Answer<CompletionItem>> {
        let items = self.resolve_items.borrow();
        let Some(data) = items.get(&item) else {
            return Ok(Answer::Ready(item));
        };
        let mut miss = None;
        let deadline = Instant::now() + WAITER_TIMEOUT;
        self.resolve_reply(&mut item, data, cx.world, &mut miss)
            .log_err();
        let (Some(job), true) = (miss, self.workers.is_some()) else {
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

    fn post_demand(
        &self,
        cx: &RequestContext<'_, HelpEvent>,
        job: QueuedJob,
        waiter: Option<Waiter>,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        cx.events.send(HelpEvent::Demand(Box::new(DemandEvent {
            job,
            waiter,
            deadline,
            _posted: Arc::clone(&self.posted_demand),
        })))
    }

    fn resolve_reply(
        &self,
        item: &mut CompletionItem,
        data: &ResolveData,
        world: &WorldState,
        miss: &mut Option<QueuedJob>,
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

    pub(super) fn world_changed(&mut self, cx: &mut EventContext<'_, Oak>) {
        let Some(workers) = &self.workers else {
            return;
        };
        if workers.is_stopping() {
            return;
        }
        self.schedule
            .withdraw_cancelled(|key| cx.pending.is_waiting(key));
        self.schedule.prefetch(cx.world_mut());
        self.admit(cx, Vec::new(), false);
    }

    pub(super) fn event(&mut self, event: HelpEvent, cx: &mut EventContext<'_, Oak>) {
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

    fn admit(&mut self, cx: &mut EventContext<'_, Oak>, mut ready: Vec<Waiter>, prefetch: bool) {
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
                Waiter::Hover(id, params) => cx.pending.complete(id, |world| {
                    let path = params
                        .text_document_position_params
                        .text_document
                        .uri
                        .to_document_path()?;
                    if world.open_file(&path).is_err() {
                        return Ok(None);
                    }
                    hover_reply(self.cache.as_deref(), params, world, &mut None)
                }),
                Waiter::Resolve(id, mut item, data) => cx.pending.complete(id, |world| {
                    self.resolve_reply(&mut item, &data, world, &mut None)
                        .log_err();
                    Ok(*item)
                }),
            }
        }
    }

    pub(super) fn cancel(&mut self, key: ReplyKey) {
        self.schedule.remove_waiter(key);
    }
}

fn hover_reply(
    cache: Option<&HelpCache>,
    params: HoverParams,
    world: &WorldState,
    miss: &mut Option<QueuedJob>,
) -> LspResult<Option<Hover>> {
    handle_hover(params, world, |request| {
        let Some(html) = hover_html(cache, world, request, miss) else {
            return Ok(HoverReply::Decline);
        };
        Ok(HoverReply::Page(page(&RHtmlHelp::from_html(&html))?))
    })
}

pub(super) fn hover_job(
    cache: &HelpCache,
    params: &HoverParams,
    world: &WorldState,
) -> Option<HelpJob> {
    catch_unwind(Recovery::Always, || -> LspResult<Option<HelpJob>> {
        let mut miss = None;
        handle_hover(params.clone(), world, |request| {
            hover_html(Some(cache), world, request, &mut miss);
            Ok(HoverReply::Decline)
        })?;
        Ok(miss.map(QueuedJob::into_job))
    })
    .ok()?
    .ok()
    .flatten()
}

fn hover_html(
    cache: Option<&HelpCache>,
    world: &WorldState,
    request: HoverRequest,
    miss: &mut Option<QueuedJob>,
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
    miss: &mut Option<QueuedJob>,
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
    miss: &mut Option<QueuedJob>,
) -> Option<String> {
    match cache.lookup(world.db(), target, alias).log_err()? {
        HelpLookup::Html(html) => Some(html),
        HelpLookup::Render(job) => {
            *miss = Some(QueuedJob::requested(job, path.clone(), target, alias));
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

fn page(help: &RHtmlHelp) -> anyhow::Result<MarkupContent> {
    Ok(MarkupContent {
        kind: MarkupKind::Markdown,
        value: help.markdown()?,
    })
}

#[derive(Debug, Default)]
struct ResolveItems {
    next: u64,
    entries: BTreeMap<u64, ResolveData>,
}

impl ResolveItems {
    fn insert(&mut self, data: ResolveData) -> u64 {
        let id = self.next;
        self.next += 1;
        if self.entries.len() == MAX_RESOLVE_ITEMS {
            self.entries.pop_first();
        }
        self.entries.insert(id, data);
        id
    }

    fn get(&self, item: &CompletionItem) -> Option<&ResolveData> {
        self.entries
            .get(&item.data.as_ref()?.get("oakHelp")?.as_u64()?)
    }
}

#[derive(Clone, Debug)]
pub(super) struct ResolveData {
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
    pub(super) fn is_current(&self, world: &WorldState) -> bool {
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
