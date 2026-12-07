//! Connect the shared request handlers to the help cache and renderer.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_completion::CompletionAnswer;
use oak_completion::CompletionData;
use oak_completion::CompletionOptions;
use oak_completion::DocumentationRoute;
use oak_completion::DocumentedItem;
use oak_completion::ItemDocumentation;
use oak_completion::PackageDocumentation;
use oak_completion::ResolveRequest;
use oak_completion::Source;
use oak_completion::find_item;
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
use oak_lsp::help_handlers::FallbackRequest;
use oak_lsp::help_handlers::HoverFallback;
use oak_lsp::help_handlers::HoverReply;
use oak_lsp::help_handlers::HoverRequest;
use oak_lsp::help_handlers::SignatureHelpReply;
use oak_lsp::help_handlers::SignatureHelpRequest;
use oak_lsp::help_handlers::handle_hover;
use oak_lsp::help_handlers::handle_signature_help;
use oak_lsp::state::WorldState;
use oak_lsp::traits::url::UriExt;
use rustc_hash::FxHasher;
use serde::Deserialize;
use serde::Serialize;
use stdext::panic::Recovery;
use stdext::panic::catch_unwind;
use stdext::result::ResultExt;
use tokio::time::Instant;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionList;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;
use tower_lsp_server::ls_types::Uri;

use crate::help_jobs::DemandEvent;
use crate::help_jobs::HelpEvent;
use crate::help_jobs::HelpRenderer;
use crate::help_jobs::HelpSchedule;
use crate::help_jobs::Launcher;
use crate::help_jobs::QueuedJob;
use crate::help_jobs::RequestedRender;
use crate::help_jobs::Waiter;

const WAITER_TIMEOUT: Duration = Duration::from_secs(5);

/// Cached help and render scheduling for one language server host, used on its
/// main loop.
///
/// The host's [`Handlers`] implementation forwards [`Handlers::hover()`],
/// [`Handlers::signature_help()`] and [`Handlers::completion_resolve()`] here,
/// and builds completion lists with [`Self::completion_list()`]. It also
/// forwards [`Handlers::world_changed()`], help events and
/// [`Handlers::pending_reply_cancelled()`].
///
/// Requests use cached pages. When rendering is enabled, a cache miss can
/// queue a render. Hover and completion resolution return [`Answer::Pending`]
/// while waiting for the render, with a timeout. Signature help does not wait.
///
/// A [`HostFallback`] can supply missing formals from an R session. When
/// the callee's owner is [`oak_ide::BindingOwner::Unknown`], it can also supply
/// pages and parameter descriptions. It documents completion items marked
/// [`ItemDocumentation::Unknown`] and resolves the host's own items.
/// [`handle_hover()`] and [`handle_signature_help()`] define when the
/// fallback is consulted and which parts of its answer are used.
///
/// The default has no help cache, renderer or fallback.
#[derive(Debug, Default)]
pub struct HelpHost {
    cache: Option<Arc<HelpCache>>,
    renderer: Option<HelpRenderer>,
    fallback: Fallback,
    schedule: HelpSchedule,
    posted_demand: Arc<()>,
    /// `None` waits [`WAITER_TIMEOUT`].
    waiter_timeout: Option<Duration>,
}

impl HelpHost {
    /// Wait up to `timeout` for a render before answering a hover or
    /// completion resolve without its page, instead of [`WAITER_TIMEOUT`].
    /// For tests whose renders run slower than that under load.
    pub fn with_waiter_timeout(mut self, timeout: Duration) -> Self {
        self.waiter_timeout = Some(timeout);
        self
    }

    fn waiter_deadline(&self) -> Instant {
        Instant::now() + self.waiter_timeout.unwrap_or(WAITER_TIMEOUT)
    }

    /// Use `cache` for help. On a cache miss, an installed page renders with
    /// the R build recorded by its library's home environment (see
    /// [`oak_db::Package::r_build()`]). If that build is unknown, it uses `r`.
    /// Workspace pages always render with `r` (see
    /// [`HelpCache::with_workspace_r()`]).
    ///
    /// Without `r` or a cache, no renders are queued, even if a package has a
    /// recorded R build. Requests use cached pages, static signatures or the
    /// host fallback. The fallback works without a cache, as when the cache
    /// couldn't be opened. Pages in the shared on-disk cache are served as is,
    /// even if another R rendered them. Supply an absolute executable path
    /// because renders run in a different working directory.
    ///
    /// `fallback` answers what static analysis and the cache can't, such as
    /// from an R session. Without it, no fallback work is done.
    pub fn new(
        cache: Option<HelpCache>,
        r: Option<PathBuf>,
        fallback: Option<Box<dyn HostFallback>>,
    ) -> Self {
        let fallback = Fallback(fallback);
        let (cache, r) = match (cache, r) {
            (Some(cache), Some(r)) => (cache, r),
            (cache, None) | (cache @ None, Some(_)) => {
                return Self {
                    cache: cache.map(Arc::new),
                    fallback,
                    ..Self::default()
                };
            },
        };
        let cache = Arc::new(cache.with_workspace_r(r));
        let renderer = HelpRenderer::new(Arc::clone(&cache));
        Self {
            cache: Some(cache),
            renderer: Some(renderer),
            fallback,
            ..Self::default()
        }
    }

    /// Return the cached help page for the symbol at the cursor, or its
    /// static signature or fallback help, as described in [`handle_hover()`].
    /// If rendering is enabled and a miss can be rendered, return
    /// [`Answer::Pending`] without asking the fallback. After the render
    /// finishes or the wait times out, retry the cache and static analysis
    /// before asking the fallback. This lets a session that was busy at
    /// request time answer after the wait.
    pub fn hover<E: From<HelpEvent> + Send>(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, E>,
    ) -> LspResult<Answer<Option<Hover>>> {
        let mut miss = None;
        let deadline = self.waiter_deadline();
        // One decision for both the fallback skip and the queueing: a stop
        // between two reads would skip the fallback without queueing a render,
        // leaving the hover without session help.
        let renders = self.renders(cx);
        let result = hover_reply(
            self.cache.as_deref(),
            params.clone(),
            cx.world,
            &mut miss,
            &self.fallback,
            renders,
        )?;
        let Some(job) = self.queue(miss, renders) else {
            return Ok(Answer::Ready(result));
        };
        let id = cx.pending.next_id();
        let waiter = Waiter::Hover(id, params);
        self.post_demand(cx, job, Some(waiter), deadline)?;
        Ok(Answer::Pending(id))
    }

    /// Return signature help from the shared handler, with parameter
    /// descriptions from the called function's cached help page. Only a
    /// package target ([`oak_ide::DocumentationLookup::package_target()`])
    /// is looked up, not a guessed `base` page. If rendering is enabled and
    /// the lookup returns a render job, queue it for later requests without
    /// waiting.
    ///
    /// The fallback supplies parameters, which the page describes, as
    /// described in [`handle_signature_help()`]. Return `None` outside a
    /// call, or when neither static analysis nor the fallback supplies
    /// parameters.
    pub fn signature_help<E: From<HelpEvent> + Send>(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, E>,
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
            // A guessed `base` page may describe another function, so it
            // can't describe parameters, and isn't worth a render.
            let Some(html) = lookup(
                self.cache.as_deref(),
                cx.world,
                &path,
                request.lookup.package_target(),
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
        let result = handle_signature_help(params, cx.world, documentation, |request| {
            self.fallback.signature_help(request)
        })?;
        if let Some(job) = self.queue(miss, self.renders(cx)) {
            self.post_demand(cx, job, None, Instant::now()).log_err();
        }
        Ok(result)
    }

    /// Build a completion list for the document at `path`. The answer's
    /// retry reasons determine whether the list is incomplete.
    ///
    /// Every item's `data` is replaced, so the client never sees Oak's raw
    /// [`CompletionData`]. [`Self::completion_resolve()`] works from the
    /// `data` alone, so the server keeps no state per list.
    ///
    /// - An Oak item that may have documentation gets the document's URI, the
    ///   request offset with a hash of its line up to the offset, and its
    ///   label and kind. That is an
    ///   [`ItemDocumentation::Documented`] item whose resolve request names
    ///   a help topic (a function's or namespace object's name, the topic
    ///   of a parameter's callee, or a package's `<name>-package` topic) when
    ///   a cache is open, a package item when a host fallback is available, or an
    ///   [`ItemDocumentation::Unknown`] item with a resolve request
    ///   ([`CompletionData::resolve_request()`]) when a host fallback is
    ///   available. Other Oak items get no `data`.
    /// - A host's own item ([`Source::Host`]) gets the payload the host gave
    ///   [`oak_completion::Candidates::push_host()`], if any, wrapped so
    ///   resolve can tell it from Oak's.
    pub fn completion_list<E>(
        &self,
        answer: CompletionAnswer,
        path: &FilePath,
        cx: &RequestContext<'_, E>,
    ) -> CompletionList {
        let offset = answer.offset();
        let (items, retry) = answer.into_parts();
        let document = cx
            .world
            .open_file(path)
            .and_then(|open| {
                let file = open.file();
                let uri = cx.world.wire_uri(file)?;
                let anchor = LineAnchor::new(file.source_text(cx.world.db()), offset);
                Ok(anchor.map(|anchor| (uri, anchor)))
            })
            .log_err()
            .flatten();
        let items = items
            .into_iter()
            .map(|documented| {
                let DocumentedItem {
                    mut item,
                    documentation,
                    source,
                } = documented;
                let data = match source {
                    Source::Host(_) => item.data.take().map(ItemData::Host),
                    _ => document
                        .as_ref()
                        .filter(|_| self.may_resolve(&item, &documentation))
                        .map(|(uri, anchor)| {
                            ItemData::Oak(OakItem {
                                uri: uri.clone(),
                                anchor: anchor.clone(),
                                label: item.label.clone(),
                                kind: item.kind,
                            })
                        }),
                };
                item.data = data.and_then(|data| serde_json::to_value(data).log_err());
                item
            })
            .collect();
        CompletionList {
            is_incomplete: retry.any(),
            items,
        }
    }

    /// Whether resolving the Oak item `item` may add documentation, as
    /// described in [`Self::completion_list()`].
    fn may_resolve(&self, item: &CompletionItem, documentation: &ItemDocumentation) -> bool {
        let Some(request) = resolve_request(item) else {
            return false;
        };
        match documentation {
            ItemDocumentation::Documented(_) => {
                (self.cache.is_some() && package_help_alias(&request).is_some()) ||
                    (falls_back_on_miss(&request) && self.fallback.0.is_some())
            },
            ItemDocumentation::Unknown => self.fallback.0.is_some(),
            ItemDocumentation::Undocumented => false,
        }
    }

    /// Add documentation to an item from [`Self::completion_list()`], using
    /// only its `data`. An item without `data`, or whose `data` that method
    /// didn't write, comes back unchanged.
    ///
    /// A host's own item goes to [`HostFallback::resolve_host()`] with the
    /// host's payload, and the returned [`ResolvePatch`] applies. Without a
    /// fallback, the item comes back unchanged.
    ///
    /// An Oak item is looked up again where it was listed
    /// ([`oak_completion::find_item()`]), so its documentation comes from the
    /// current analysis there, never from the client. It comes back unchanged
    /// if the document is closed, if the text of the item's line up to the
    /// listed offset has changed, or if the item is no longer offered there.
    /// Edits after the offset are allowed because clients filter a complete
    /// list locally as the user types and resolve items from the original
    /// list. Otherwise:
    ///
    /// - For a package-help target, a page or parameter description replaces
    ///   existing documentation, including a definition's "Defined in"
    ///   placeholder. If neither is found, the existing documentation stays,
    ///   except that a package's overview goes to the fallback as below
    ///   ([`falls_back_on_miss()`]).
    ///   A render the page needs is awaited as for hover. When the render
    ///   completes, the item's line must still read the same up to the
    ///   offset and the target must still be current.
    /// - For an item whose documentation is unknown, the fallback's
    ///   [`ResolvePatch`] applies ([`HostFallback::resolve()`]).
    /// - An undocumented item comes back unchanged.
    ///
    /// A fallback returning `None` or an error keeps the item.
    pub fn completion_resolve<E: From<HelpEvent> + Send>(
        &self,
        mut item: CompletionItem,
        cx: &RequestContext<'_, E>,
    ) -> LspResult<Answer<CompletionItem>> {
        let Some(data) = item.data.clone() else {
            return Ok(Answer::Ready(item));
        };
        let data = match serde_json::from_value::<ItemData>(data) {
            Ok(data) => data,
            Err(err) => {
                log::trace!("Not resolving completion `{}`: {err:?}", item.label);
                return Ok(Answer::Ready(item));
            },
        };
        match data {
            ItemData::Host(data) => {
                let patch = self.fallback.resolve_host(data);
                apply_patch(patch, &mut item);
                Ok(Answer::Ready(item))
            },
            ItemData::Oak(oak) => self.resolve_oak(&oak, item, cx),
        }
    }

    fn resolve_oak<E: From<HelpEvent> + Send>(
        &self,
        oak: &OakItem,
        mut item: CompletionItem,
        cx: &RequestContext<'_, E>,
    ) -> LspResult<Answer<CompletionItem>> {
        let Some((path, found)) = oak.find(cx.world) else {
            return Ok(Answer::Ready(item));
        };
        let Some(request) = resolve_request(&found.item) else {
            return Ok(Answer::Ready(item));
        };
        let documentation = match found.documentation {
            ItemDocumentation::Documented(documentation) => documentation,
            ItemDocumentation::Unknown => {
                let patch = self.fallback.resolve(&request);
                apply_patch(patch, &mut item);
                return Ok(Answer::Ready(item));
            },
            ItemDocumentation::Undocumented => return Ok(Answer::Ready(item)),
        };
        let Some(data) =
            self.resolve_data(documentation, request.clone(), path, &oak.anchor, cx.world)
        else {
            self.finish_resolve(ResolveOutcome::Missing, &request, &mut item);
            return Ok(Answer::Ready(item));
        };

        let mut miss = None;
        let deadline = self.waiter_deadline();
        let outcome = self.resolve_reply(&mut item, &data, cx.world, &mut miss);
        let Some(job) = self.queue(miss, self.renders(cx)) else {
            self.finish_resolve(outcome, &request, &mut item);
            return Ok(Answer::Ready(item));
        };
        let id = cx.pending.next_id();
        self.post_demand(
            cx,
            job,
            Some(Waiter::Resolve(id, Box::new(item), Box::new(data))),
            deadline,
        )?;
        Ok(Answer::Pending(id))
    }

    /// The package-help lookup for `request`, if a cache is open, the target
    /// has candidate packages, and the request names a help topic.
    fn resolve_data(
        &self,
        documentation: PackageDocumentation,
        request: ResolveRequest,
        path: FilePath,
        anchor: &LineAnchor,
        world: &WorldState,
    ) -> Option<ResolveData> {
        self.cache.as_ref()?;
        package_help_alias(&request)?;
        let target = documentation.target;
        let help = HelpTarget::snapshot(world.db(), &target);
        if help.candidates().is_empty() {
            return None;
        }
        Some(ResolveData {
            path,
            anchor: anchor.clone(),
            environment: target.environment(),
            help,
            route: documentation.route,
            request,
        })
    }

    /// Queue the lookup's render job. If `renders` is false, let the request
    /// answer immediately rather than wait for shutdown to reject its pending
    /// reply. If the connection refuses the render after demand is posted,
    /// [`HelpSchedule::start()`] returns the waiter for an immediate reply
    /// using cached or fallback help.
    fn queue(&self, miss: Option<RequestedRender>, renders: bool) -> Option<QueuedJob> {
        if !renders || self.renderer.is_none() {
            return None;
        }
        Some(QueuedJob::requested(miss?))
    }

    /// Whether this request may queue a render: rendering is enabled and the
    /// connection isn't stopping.
    fn renders<E>(&self, cx: &RequestContext<'_, E>) -> bool {
        self.renderer.is_some() && !cx.is_stopping()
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

    /// Document `item` from package help, if `data` is still current.
    fn resolve_reply(
        &self,
        item: &mut CompletionItem,
        data: &ResolveData,
        world: &WorldState,
        miss: &mut Option<RequestedRender>,
    ) -> ResolveOutcome {
        if !data.is_current(world) {
            return ResolveOutcome::Stale;
        }
        let Some(doc) = self.package_help(data, world, miss).log_err().flatten() else {
            return ResolveOutcome::Missing;
        };
        item.documentation = Some(Documentation::MarkupContent(doc));
        ResolveOutcome::Documented
    }

    fn package_help(
        &self,
        data: &ResolveData,
        world: &WorldState,
        miss: &mut Option<RequestedRender>,
    ) -> anyhow::Result<Option<MarkupContent>> {
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        let Some(alias) = package_help_alias(&data.request) else {
            return Ok(None);
        };
        let Some(html) = lookup_html(cache, world, &data.path, &data.help, &alias, miss) else {
            return Ok(None);
        };
        let help = RHtmlHelp::from_html(&html);
        match &data.request {
            ResolveRequest::Parameter { name, .. } => help.parameter(name),
            ResolveRequest::Function { .. } |
            ResolveRequest::Topic { .. } |
            ResolveRequest::Package { .. } => Ok(Some(page(&help)?)),
        }
    }

    /// Finish `item` after package help: if the lookup still held and found
    /// nothing, the host fallback documents it when [`falls_back_on_miss()`]
    /// allows it for `request`. A stale lookup leaves the item as it was,
    /// like an item [`oak_completion::find_item()`] no longer finds.
    fn finish_resolve(
        &self,
        outcome: ResolveOutcome,
        request: &ResolveRequest,
        item: &mut CompletionItem,
    ) {
        match outcome {
            ResolveOutcome::Missing if falls_back_on_miss(request) => {
                apply_patch(self.fallback.resolve(request), item);
            },
            ResolveOutcome::Missing | ResolveOutcome::Documented | ResolveOutcome::Stale => {},
        }
    }

    /// Prefetch help for packages attached by open documents after a world
    /// refresh. Call from [`Handlers::world_changed()`].
    pub fn world_changed<H: Handlers>(&mut self, cx: &mut EventContext<'_, H>)
    where
        H::Event: From<HelpEvent> + 'static,
    {
        if self.renderer.is_none() || cx.is_stopping() {
            return;
        }
        self.schedule
            .withdraw_cancelled(|key| cx.pending.is_waiting(key));
        self.schedule.prefetch(cx.world_mut());
        self.admit(cx, Vec::new(), false);
    }

    /// Handle a help event unwrapped from the host's event type by
    /// [`Handlers::event()`]. Renders start here, as tasks of the connection,
    /// never from requests, which only post demand.
    pub fn event<H: Handlers>(&mut self, event: HelpEvent, cx: &mut EventContext<'_, H>)
    where
        H::Event: From<HelpEvent> + 'static,
    {
        let Some(renderer) = &self.renderer else {
            return;
        };
        if cx.is_stopping() {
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
                    self.schedule
                        .demand(renderer, cx.events(), job, waiter, deadline)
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
    ) where
        H::Event: From<HelpEvent> + 'static,
    {
        let Some(renderer) = &self.renderer else {
            return;
        };
        let admit_prefetch = || cx.events().send(HelpEvent::AdmitPrefetch.into()).is_ok();
        let start = |job| renderer.start(job, cx);
        let launcher = Launcher::new(&admit_prefetch, &start);
        ready.extend(
            self.schedule
                .start(renderer, &launcher, cx.world(), prefetch),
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
                    hover_reply(
                        self.cache.as_deref(),
                        params,
                        world,
                        &mut None,
                        &self.fallback,
                        false,
                    )
                }),
                Waiter::Resolve(id, mut item, data) => cx.pending.complete(id, |world| {
                    let outcome = self.resolve_reply(&mut item, &data, world, &mut None);
                    self.finish_resolve(outcome, &data.request, &mut item);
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

/// When `renders` is true, defer fallback lookup for a renderable miss.
/// The caller posts render demand, then retries hover after the render or
/// wait ends.
fn hover_reply(
    cache: Option<&HelpCache>,
    params: HoverParams,
    world: &WorldState,
    miss: &mut Option<RequestedRender>,
    fallback: &Fallback,
    renders: bool,
) -> LspResult<Option<Hover>> {
    let renderable_miss = Cell::new(false);
    let documentation = |request: &HoverRequest| {
        let html = hover_html(cache, world, request, miss);
        renderable_miss.set(miss.is_some());
        let Some(html) = html else {
            return Ok(HoverReply::Decline);
        };
        Ok(HoverReply::Page(page(&RHtmlHelp::from_html(&html))?))
    };
    handle_hover(params, world, documentation, |request| {
        if renders && renderable_miss.get() {
            return Ok(None);
        }
        fallback.hover(request)
    })
}

pub(crate) fn hover_job(
    cache: &HelpCache,
    params: &HoverParams,
    world: &WorldState,
) -> Option<HelpJob> {
    hover_render(cache, params, world).map(RequestedRender::into_job)
}

/// The render a hover at `params` would request now, with the lookup it came
/// from.
pub(crate) fn hover_render(
    cache: &HelpCache,
    params: &HoverParams,
    world: &WorldState,
) -> Option<RequestedRender> {
    catch_unwind(
        Recovery::Always,
        || -> LspResult<Option<RequestedRender>> {
            let mut miss = None;
            let documentation = |request: &HoverRequest| {
                hover_html(Some(cache), world, request, &mut miss);
                Ok(HoverReply::Decline)
            };
            handle_hover(params.clone(), world, documentation, |_| Ok(None))?;
            Ok(miss)
        },
    )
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
        request.lookup.page_target(),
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

/// Answers what static analysis and the help cache can't, from the host's
/// own state such as an R session. A [`HelpHost`] owns it and calls it on the
/// host's main loop, so it needn't be `Sync`.
///
/// Since the methods run on the main loop, waiting in them stalls every
/// request of the connection, including the deferred hovers that complete
/// there. When the session is busy, a method must decline by returning
/// `Ok(None)` rather than wait for it.
pub trait HostFallback: Send {
    /// Answer hover, as [`handle_hover()`]'s `host_fallback`.
    fn hover(&self, request: &FallbackRequest) -> anyhow::Result<Option<HoverFallback>>;

    /// Supply parameters for signature help, as
    /// [`handle_signature_help()`]'s `host_fallback`.
    fn signature_help(
        &self,
        request: &FallbackRequest,
    ) -> anyhow::Result<Option<Vec<DocumentedParameter>>>;

    /// Document an Oak completion item whose documentation static analysis
    /// doesn't know ([`ItemDocumentation::Unknown`]).
    fn resolve(&self, request: &ResolveFallbackRequest) -> anyhow::Result<Option<ResolvePatch>>;

    /// Document one of the host's own completion items, from the payload the
    /// host gave [`oak_completion::Candidates::push_host()`]. The payload
    /// comes back from the client, so the host validates it as its own input.
    fn resolve_host(&self, data: serde_json::Value) -> anyhow::Result<Option<ResolvePatch>>;
}

#[derive(Default)]
struct Fallback(Option<Box<dyn HostFallback>>);

impl Fallback {
    fn hover(&self, request: &FallbackRequest) -> anyhow::Result<Option<HoverFallback>> {
        let Some(fallback) = &self.0 else {
            return Ok(None);
        };
        fallback.hover(request)
    }

    fn signature_help(
        &self,
        request: &FallbackRequest,
    ) -> anyhow::Result<Option<Vec<DocumentedParameter>>> {
        let Some(fallback) = &self.0 else {
            return Ok(None);
        };
        fallback.signature_help(request)
    }

    fn resolve(&self, request: &ResolveFallbackRequest) -> anyhow::Result<Option<ResolvePatch>> {
        let Some(fallback) = &self.0 else {
            return Ok(None);
        };
        fallback.resolve(request)
    }

    fn resolve_host(&self, data: serde_json::Value) -> anyhow::Result<Option<ResolvePatch>> {
        let Some(fallback) = &self.0 else {
            return Ok(None);
        };
        fallback.resolve_host(data)
    }
}

impl Debug for Fallback {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(_) => f.write_str("Fallback(Some(..))"),
            None => f.write_str("Fallback(None)"),
        }
    }
}

/// Input for the host fallback of [`HelpHost::completion_resolve()`], for an
/// Oak item whose documentation static analysis doesn't know
/// ([`ItemDocumentation::Unknown`]), or a package item whose overview package
/// help doesn't have. Built from the item Oak finds again at resolve time.
pub use oak_completion::ResolveRequest as ResolveFallbackRequest;

/// The resolve request of an Oak item, decoded from its raw [`CompletionData`].
fn resolve_request(item: &CompletionItem) -> Option<ResolveRequest> {
    let data: CompletionData = serde_json::from_value(item.data.clone()?).log_err()?;
    data.resolve_request(&item.label)
}

/// The topic to look up in package help for `request`. `None` when package
/// help has no page for it: a parameter of a callee that names no topic, as
/// `obj$f`. A package's overview is its `<name>-package` topic, which
/// `R CMD build` and roxygen's package documentation create.
fn package_help_alias(request: &ResolveRequest) -> Option<Cow<'_, str>> {
    match request {
        ResolveRequest::Function { name } | ResolveRequest::Topic { name } => {
            Some(Cow::Borrowed(name))
        },
        ResolveRequest::Parameter { topic, .. } => Some(Cow::Borrowed(&topic.as_ref()?.name)),
        ResolveRequest::Package { name } => Some(Cow::Owned(format!("{name}-package"))),
    }
}

/// What package help did for a completion item at resolve.
enum ResolveOutcome {
    /// The item now has a page or parameter description.
    Documented,
    /// The lookup still holds, but package help has nothing for it, or not
    /// yet.
    Missing,
    /// The document, environment or route changed since the item was listed
    /// ([`ResolveData::is_current()`]).
    Stale,
}

/// Whether the host fallback documents `request` when package help gives
/// nothing for an item Oak documents. Only a package's overview does: not
/// every package has a `<name>-package` topic, and the session can still find
/// its page, such as one aliased only by the package's name. Other items keep
/// their documentation, since their target rules out other packages' pages.
fn falls_back_on_miss(request: &ResolveRequest) -> bool {
    matches!(request, ResolveRequest::Package { .. })
}

/// What a host fallback adds to a completion item at resolve. It can't touch
/// the item's insertion or ranking fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvePatch {
    /// Replaces the item's documentation. `None` keeps it.
    pub documentation: Option<MarkupContent>,
    /// Replaces the item's detail. `None` keeps it.
    pub detail: Option<String>,
}

impl ResolvePatch {
    /// Replace `item`'s documentation and detail with the patch's, keeping
    /// the fields the patch leaves `None`.
    pub fn apply(self, item: &mut CompletionItem) {
        if let Some(documentation) = self.documentation {
            item.documentation = Some(Documentation::MarkupContent(documentation));
        }
        if let Some(detail) = self.detail {
            item.detail = Some(detail);
        }
    }
}

/// Apply a fallback's answer to `item`, keeping the item on `None` or an
/// error.
fn apply_patch(patch: anyhow::Result<Option<ResolvePatch>>, item: &mut CompletionItem) {
    match patch {
        Ok(Some(patch)) => patch.apply(item),
        Ok(None) => {},
        Err(err) => log::error!("Can't document completion `{}`: {err:?}", item.label),
    }
}

fn page(help: &RHtmlHelp) -> anyhow::Result<MarkupContent> {
    Ok(MarkupContent {
        kind: MarkupKind::Markdown,
        value: help.markdown()?,
    })
}

/// The `data` of the items [`HelpHost::completion_list()`] builds, and the
/// only thing [`HelpHost::completion_resolve()`] reads from an item. Each
/// side's payload is opaque to the other.
#[derive(Debug, Serialize, Deserialize)]
enum ItemData {
    Oak(OakItem),
    /// The host's payload, which Oak never reads.
    Host(serde_json::Value),
}

/// Where Oak offered an item, enough to find it again
/// ([`oak_completion::find_item()`]). It names no documentation target, so a
/// client can only name a position and label in its own document, and gets
/// at most what Oak documents for that label there.
#[derive(Debug, Serialize, Deserialize)]
struct OakItem {
    uri: Uri,
    #[serde(flatten)]
    anchor: LineAnchor,
    label: String,
    /// Tells apart items that share a label, as a function and a variable.
    kind: Option<CompletionItemKind>,
}

impl OakItem {
    /// The item in the current analysis, with its document's path. `None`
    /// if the document is closed, the anchor no longer holds, or the item is
    /// gone.
    fn find(&self, world: &WorldState) -> Option<(FilePath, DocumentedItem)> {
        let path = self.uri.to_document_path().log_err()?;
        let Ok(open) = world.open_file(&path) else {
            log::trace!("Not resolving completion `{}`: document closed", self.label);
            return None;
        };
        let db = world.db();
        let file = open.file();
        let Some(offset) = self.anchor.offset_in(file.source_text(db)) else {
            log::trace!("Not resolving completion `{}`: line changed", self.label);
            return None;
        };
        let options = CompletionOptions {
            position_encoding: world.config().position_encoding,
            fallback_dir: None,
        };
        let found = find_item(db, file, offset, &self.label, self.kind, &options)?;
        Some((path, found))
    }
}

/// An offset in a document, valid while its line reads the same from the
/// line's start up to the offset. Text after the offset may change, so
/// typing at the cursor keeps the anchor. An edit earlier on the line, or a
/// line added or removed above it, moves the offset onto other text and
/// breaks the anchor.
///
/// The line prefix is kept as a hash so the item data stays small on long
/// lines. A collision only lets the item resolve against other text, which
/// at worst gives what Oak documents for the label at that offset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LineAnchor {
    offset: u32,
    /// Hex rather than a number because JavaScript clients round JSON
    /// numbers above 2^53 when they hand `data` back.
    line_prefix: String,
}

impl LineAnchor {
    /// `None` if `offset` is out of bounds or not on a char boundary.
    pub(crate) fn new(text: &str, offset: TextSize) -> Option<Self> {
        let prefix = line_prefix(text, offset)?;
        Some(Self {
            offset: u32::from(offset),
            line_prefix: prefix_hash(prefix),
        })
    }

    /// The anchor's offset in `text`, checked before analysis slices the
    /// text there since it comes from the client.
    fn offset_in(&self, text: &str) -> Option<TextSize> {
        let offset = TextSize::from(self.offset);
        let prefix = line_prefix(text, offset)?;
        (prefix_hash(prefix) == self.line_prefix).then_some(offset)
    }
}

/// The text from the start of `offset`'s line up to `offset`.
fn line_prefix(text: &str, offset: TextSize) -> Option<&str> {
    let before = text.get(..usize::from(offset))?;
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    Some(&before[start..])
}

/// `FxHasher` is deterministic, unlike `std`'s randomly seeded hasher.
fn prefix_hash(prefix: &str) -> String {
    let mut hasher = FxHasher::default();
    hasher.write(prefix.as_bytes());
    format!("{:016x}", hasher.finish())
}

#[derive(Clone, Debug)]
pub(crate) struct ResolveData {
    path: FilePath,
    anchor: LineAnchor,
    environment: Environment,
    help: HelpTarget,
    route: DocumentationRoute,
    request: ResolveRequest,
}

impl ResolveData {
    /// Whether the item's documentation still comes from the snapshotted
    /// candidates: the item's [`LineAnchor`] still holds, and following the
    /// route again in the current document and
    /// environment gives the same candidates with the same builds. The route
    /// decides where each candidate is selected, so a re-export's donor is
    /// checked in the re-exporting package's environment, not the document's.
    /// Otherwise the item keeps its existing documentation, such as a
    /// definition's "Defined in" placeholder, rather than showing a page of a
    /// package that no longer supplies the name, such as a re-export's
    /// previous donor.
    pub(crate) fn is_current(&self, world: &WorldState) -> bool {
        let db = world.db();
        let Ok(open) = world.open_file(&self.path) else {
            return false;
        };
        let file = open.file();
        self.anchor.offset_in(file.source_text(db)).is_some() &&
            self.environment.is_live(db) &&
            file.environment(db) == self.environment &&
            self.route
                .target(db, file)
                .is_some_and(|target| HelpTarget::snapshot(db, &target) == self.help)
    }
}
