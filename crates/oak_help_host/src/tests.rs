//! Tests of `HelpHost` from a host's main loop.

use std::convert::Infallible;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use oak_db::OakDatabase;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_lsp::backend::LspMessage;
use oak_lsp::backend::LspRequest;
use oak_lsp::backend::LspResponse;
use oak_lsp::backend::LspResult;
use oak_lsp::backend::RequestResponse;
use oak_lsp::handlers::Answer;
use oak_lsp::handlers::DiagnosticsHost;
use oak_lsp::handlers::EventContext;
use oak_lsp::handlers::Handlers;
use oak_lsp::handlers::HostProfile;
use oak_lsp::handlers::ReplyKey;
use oak_lsp::handlers::RequestContext;
use oak_lsp::harness::LspHarness;
use oak_lsp::harness::LspSession;
use oak_lsp::help_handlers::DocumentedParameter;
use oak_lsp::help_handlers::FallbackScope;
use oak_lsp::help_handlers::HoverFallback;
use oak_lsp::main_loop::Event;
use oak_lsp::tests::utils::DescriptionWriter;
use oak_lsp::tests::utils::NamespaceWriter;
use oak_scan::DbScan;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::watch;
use tokio::time::timeout;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::Hover;
use tower_lsp_server::ls_types::HoverContents;
use tower_lsp_server::ls_types::HoverParams;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::ServerInfo;
use tower_lsp_server::ls_types::SignatureHelp;
use tower_lsp_server::ls_types::SignatureHelpParams;
use url::Url;

use crate::HelpEvent;
use crate::HelpHost;
use crate::HelpWorkers;

#[tokio::test]
async fn test_hover_without_r_answers_without_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let help = HelpHost::new(open_cache(dir.path()), None);
    assert!(help.workers().is_none());
    let mut session = start_session(dir.path(), help).await;
    let path = dir.path().join("wanted.R");
    let mut reply = send_hover(&mut session, &path, "wanted::topic()\n", 9).await;

    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
}

/// The missing executable makes the render fail. Its completion event goes to
/// the fixture's receiver, so the hover stays pending until the test delivers
/// the event to the host, which completes the reply from the static fallback.
#[tokio::test]
async fn test_hover_waits_for_its_render_and_completes_when_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_rendering(dir.path(), dir.path().join("missing-r"), None).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    let finished = fixture.next_event().await;
    assert!(reply.try_recv().is_err());
    assert!(matches!(
        &finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if *id == wanted_job(dir.path()).id()
    ));

    fixture.session.enqueue(finished);
    fixture.session.settle().await;
    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
    fixture.workers.shutdown().await;
}

/// Workers that were never connected would drop the demand event, so a miss
/// that could be rendered answers at once rather than staying pending.
#[tokio::test]
async fn test_hover_with_unconnected_workers_answers_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let help = HelpHost::new(open_cache(dir.path()), Some(dir.path().join("missing-r")));
    let mut session = start_session(dir.path(), help).await;
    let path = dir.path().join("wanted.R");
    let mut reply = send_hover(&mut session, &path, "wanted::topic()\n", 9).await;

    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
}

/// The R recorded on the job is the one that runs.
#[cfg(unix)]
#[tokio::test]
async fn test_demand_render_runs_the_recorded_r() {
    let dir = tempfile::tempdir().unwrap();
    let (r, ran) = fake_r(dir.path());
    let mut fixture = start_rendering(dir.path(), r, None).await;
    let _reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    let finished = fixture.next_event().await;
    assert!(matches!(
        finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if id == wanted_job(dir.path()).id()
    ));
    assert!(ran.exists());
    fixture.workers.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_prefetch_render_runs_the_recorded_r() {
    let dir = tempfile::tempdir().unwrap();
    let (r, ran) = fake_r(dir.path());
    let mut fixture = start_rendering(dir.path(), r, None).await;
    fixture.open("attach.R", "library(wanted)\n").await;

    let admit = fixture.next_event().await;
    assert!(matches!(
        admit,
        Event::Host(TestEvent::Help(HelpEvent::AdmitPrefetch))
    ));
    fixture.session.enqueue(admit);
    fixture.session.settle().await;
    let finished = fixture.next_event().await;
    assert!(matches!(
        finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if id == wanted_job(dir.path()).id()
    ));
    assert!(ran.exists());
    fixture.workers.shutdown().await;
}

#[tokio::test]
async fn test_hover_fallback_answers_without_target_or_static_formals() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("script.R");
    let hover = hover_result(&mut session, &path, "g(1)\n", 0).await;

    assert_eq!(hover_markup(hover), Some(r_code("g(x = 1)")));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("g"),
        FallbackScope::Untargeted
    )]);
}

#[tokio::test]
async fn test_hover_fallback_page_answers_without_target() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _calls) = start_with_fallback(dir.path(), Fallback::page()).await;
    let path = dir.path().join("script.R");
    let hover = hover_result(&mut session, &path, "g(1)\n", 0).await;

    assert_eq!(hover_markup(hover), Some(session_page()));
}

/// `wanted::topic` has a documentation target but no cached page and no
/// static formals, so the fallback is asked for the package's own function.
#[tokio::test]
async fn test_hover_targeted_fallback_supplies_formals_without_a_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("wanted.R");
    let hover = hover_result(&mut session, &path, "wanted::topic()\n", 9).await;

    assert_eq!(hover_markup(hover), Some(r_code("wanted::topic(x = 1)")));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("wanted::topic"),
        FallbackScope::Targeted {
            packages: vec![String::from("wanted")]
        }
    )]);
}

#[tokio::test]
async fn test_hover_targeted_fallback_page_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::page()).await;
    let path = dir.path().join("wanted.R");
    let hover = hover_result(&mut session, &path, "wanted::topic()\n", 9).await;

    assert_eq!(hover, None);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_signature_help_fallback_answers_without_target_or_static_formals() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("script.R");
    let help = signature_help_result(&mut session, &path, "g()\n", 0, 2)
        .await
        .unwrap();

    assert_eq!(help.signatures[0].label, "g(x = 1)");
    assert_eq!(parameter_documentation(&help), vec![Some(session_page())]);
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("g"),
        FallbackScope::Untargeted
    )]);
}

/// Without a cached page there are no descriptions to attach, and the
/// session's own descriptions never document a targeted callee.
#[tokio::test]
async fn test_signature_help_targeted_fallback_formals_drop_session_documentation() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("wanted.R");
    let help = signature_help_result(&mut session, &path, "wanted::topic()\n", 0, 14)
        .await
        .unwrap();

    assert_eq!(help.signatures[0].label, "wanted::topic(x = 1)");
    assert_eq!(parameter_documentation(&help), vec![None]);
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("wanted::topic"),
        FallbackScope::Targeted {
            packages: vec![String::from("wanted")]
        }
    )]);
}

/// `g` is a parameter of `apply_one()`, so static analysis cannot describe it
/// and it has no documentation target. A session `g`, such as one defined at
/// the console, is unrelated, so the fallback isn't consulted.
#[tokio::test]
async fn test_fallback_is_not_consulted_for_a_name_the_document_binds() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("script.R");
    let contents = "apply_one <- function(g) g(1)\n";
    let hover = hover_result(&mut session, &path, contents, 25).await;
    let help = signature_help_result(&mut session, &path, contents, 0, 27).await;

    assert_eq!(hover, None);
    assert_eq!(help, None);
    assert!(calls.lock().unwrap().is_empty());
}

/// A hover that waits for a render keeps the fallback's answer from the
/// request and uses it when the render leaves no page.
#[tokio::test]
async fn test_hover_completed_after_a_failed_render_uses_the_fallback_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let mut fixture =
        start_rendering(dir.path(), dir.path().join("missing-r"), Some(fallback)).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    let finished = fixture.next_event().await;
    assert!(reply.try_recv().is_err());
    fixture.session.enqueue(finished);
    fixture.session.settle().await;

    let Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) = reply.try_recv() else {
        panic!("Expected a hover reply");
    };
    assert_eq!(hover_markup(hover), Some(r_code("wanted::topic(x = 1)")));
    assert_eq!(calls.lock().unwrap().len(), 1);
    fixture.workers.shutdown().await;
}

/// `base` has no sources or export names, so `myfun` gets `base` as a guessed
/// target. `base`'s help index lists `myfun`, so the hover waits for a render
/// of `base`'s page, but the fallback is asked as for a name without a target
/// and its page answers once the render fails.
#[tokio::test]
async fn test_guessed_base_target_waits_for_the_page_and_takes_the_session_page() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::page();
    write_base_without_sources(dir.path(), "myfun");
    let mut fixture =
        start_rendering(dir.path(), dir.path().join("missing-r"), Some(fallback)).await;
    let mut reply = fixture.hover("console.R", "myfun(1)\n", 0).await;

    let finished = fixture.next_event().await;
    assert!(reply.try_recv().is_err());
    fixture.session.enqueue(finished);
    fixture.session.settle().await;

    let Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) = reply.try_recv() else {
        panic!("Expected a hover reply");
    };
    assert_eq!(hover_markup(hover), Some(session_page()));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("myfun"),
        FallbackScope::Untargeted
    )]);
    fixture.workers.shutdown().await;
}

/// Render completion events go to `receiver` rather than the session, so a
/// reply waiting for a render stays pending until the test delivers them.
struct RenderFixture {
    dir: PathBuf,
    session: LspSession<TestHost>,
    workers: Arc<HelpWorkers>,
    receiver: UnboundedReceiver<Event<TestHost>>,
    _events: UnboundedSender<Event<TestHost>>,
    _stop: watch::Sender<bool>,
}

impl RenderFixture {
    async fn open(&mut self, name: &str, contents: &str) {
        self.session.send_did_open(&self.dir.join(name), contents);
        self.session.settle().await;
    }

    async fn hover(
        &mut self,
        name: &str,
        contents: &str,
        character: u32,
    ) -> UnboundedReceiver<RequestResponse<TestHost>> {
        let path = self.dir.join(name);
        send_hover(&mut self.session, &path, contents, character).await
    }

    async fn next_event(&mut self) -> Event<TestHost> {
        timeout(Duration::from_secs(5), self.receiver.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

async fn start_rendering(dir: &Path, r: PathBuf, fallback: Option<Fallback>) -> RenderFixture {
    let help = HelpHost::new(open_cache(dir), Some(r));
    let workers = help.workers().unwrap();
    let host = TestHost { help, fallback };
    let session = harness(dir).start_with_handlers(host, &[]).await;
    let (events, receiver) = unbounded_channel();
    let (stop, stopping) = watch::channel(false);
    workers.connect(&events, stopping);
    RenderFixture {
        dir: dir.to_owned(),
        session,
        workers,
        receiver,
        _events: events,
        _stop: stop,
    }
}

/// A cache-only host with `fallback`, returning the calls it records.
async fn start_with_fallback(
    dir: &Path,
    (fallback, calls): (Fallback, FallbackCalls),
) -> (LspSession<TestHost>, FallbackCalls) {
    let host = TestHost {
        help: HelpHost::new(open_cache(dir), None),
        fallback: Some(fallback),
    };
    let session = harness(dir).start_with_handlers(host, &[]).await;
    (session, calls)
}

async fn start_session(dir: &Path, help: HelpHost) -> LspSession<TestHost> {
    let host = TestHost {
        help,
        fallback: None,
    };
    harness(dir).start_with_handlers(host, &[]).await
}

/// A harness whose library has the package `wanted`, which exports and
/// documents `topic` but has no sources to describe it statically.
fn harness(dir: &Path) -> LspHarness {
    let library = dir.join("library");
    let package_dir = library.join("wanted");
    DescriptionWriter::new()
        .package("wanted")
        .version("1.0.0")
        .built("R 4.5.0")
        .write_installed(&package_dir);
    NamespaceWriter::new().export("topic").write(&package_dir);
    fs::create_dir_all(package_dir.join("help")).unwrap();
    fs::write(package_dir.join("help/AnIndex"), "topic\ttopic\n").unwrap();
    let mut db = OakDatabase::new();
    db.set_library_paths(from_ref(&library));
    LspHarness::new(db)
}

/// Adds `base` to the harness's library with no `NAMESPACE`, sources or
/// export names, so its exports are unknown, and a help index listing
/// `alias`.
fn write_base_without_sources(dir: &Path, alias: &str) {
    let package_dir = dir.join("library").join("base");
    DescriptionWriter::new()
        .package("base")
        .version("4.5.0")
        .built("R 4.5.0")
        .write_installed(&package_dir);
    fs::create_dir_all(package_dir.join("help")).unwrap();
    fs::write(
        package_dir.join("help/AnIndex"),
        format!("{alias}\t{alias}\n"),
    )
    .unwrap();
}

fn open_cache(dir: &Path) -> HelpCache {
    HelpCache::open_in(dir.join("cache")).unwrap()
}

fn wanted_job(dir: &Path) -> HelpJob {
    let library = dir.join("library");
    HelpJob::new(
        InstalledPackage::new(
            library.clone(),
            String::from("wanted"),
            String::from("1.0.0"),
            String::from("R 4.5.0"),
        )
        .unwrap(),
        vec![library],
    )
}

/// An executable standing in for R that creates the returned marker file when
/// it runs, then fails like a broken render. The script derives the marker from
/// `$0`, the absolute path it is run by, so it embeds no path that would need
/// shell quoting.
#[cfg(unix)]
fn fake_r(dir: &Path) -> (PathBuf, PathBuf) {
    let r = dir.join("chosen-r");
    let ran = dir.join("chosen-r-ran");
    fs::write(&r, "#!/bin/sh\ntouch \"$0-ran\"\nexit 1\n").unwrap();
    fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).unwrap();
    (r, ran)
}

async fn send_hover(
    session: &mut LspSession<TestHost>,
    path: &Path,
    contents: &str,
    character: u32,
) -> UnboundedReceiver<RequestResponse<TestHost>> {
    session.send_did_open(path, contents);
    session.settle().await;
    let params = serde_json::from_value(position(path, 0, character)).unwrap();
    let (send, reply) = unbounded_channel();
    session.enqueue(Event::Lsp(LspMessage::Request(
        LspRequest::Hover(params),
        send,
    )));
    session.settle().await;
    reply
}

async fn hover_result(
    session: &mut LspSession<TestHost>,
    path: &Path,
    contents: &str,
    character: u32,
) -> Option<Hover> {
    let mut reply = send_hover(session, path, contents, character).await;
    match reply.try_recv() {
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) => hover,
        _ => panic!("Expected a hover reply"),
    }
}

async fn signature_help_result(
    session: &mut LspSession<TestHost>,
    path: &Path,
    contents: &str,
    line: u32,
    character: u32,
) -> Option<SignatureHelp> {
    session.send_did_open(path, contents);
    session.settle().await;
    let params = serde_json::from_value(position(path, line, character)).unwrap();
    let (send, mut reply) = unbounded_channel();
    session.enqueue(Event::Lsp(LspMessage::Request(
        LspRequest::SignatureHelp(params),
        send,
    )));
    session.settle().await;
    match reply.try_recv() {
        Ok(RequestResponse::Result(Ok(LspResponse::SignatureHelp(help)))) => help,
        _ => panic!("Expected a signature help reply"),
    }
}

fn position(path: &Path, line: u32, character: u32) -> serde_json::Value {
    json!({
        "textDocument": { "uri": Url::from_file_path(path).unwrap().as_str() },
        "position": { "line": line, "character": character }
    })
}

fn hover_markup(hover: Option<Hover>) -> Option<MarkupContent> {
    match hover?.contents {
        HoverContents::Markup(markup) => Some(markup),
        contents => panic!("Expected markup, got {contents:?}"),
    }
}

fn parameter_documentation(help: &SignatureHelp) -> Vec<Option<MarkupContent>> {
    let parameters = help.signatures[0].parameters.as_ref().unwrap();
    parameters
        .iter()
        .map(|parameter| match &parameter.documentation {
            None => None,
            Some(Documentation::MarkupContent(markup)) => Some(markup.clone()),
            Some(Documentation::String(_)) => panic!("Expected markup documentation"),
        })
        .collect()
}

fn session_page() -> MarkupContent {
    MarkupContent {
        kind: MarkupKind::Markdown,
        value: String::from("session page"),
    }
}

fn r_code(signature: &str) -> MarkupContent {
    MarkupContent {
        kind: MarkupKind::Markdown,
        value: format!("``` r\n{signature}\n```\n"),
    }
}

/// Use a distinct host event type to exercise the `From<HelpEvent>` conversion.
#[derive(Debug, Default)]
pub(crate) struct TestHost {
    help: HelpHost,
    fallback: Option<Fallback>,
}

/// The callees and scopes a [`Fallback`] was asked about.
type FallbackCalls = Arc<Mutex<Vec<(String, FallbackScope)>>>;

/// Stands in for an R session. Signature help always gets formals `x = 1`,
/// documented with the session page's text.
#[derive(Debug)]
struct Fallback {
    hover: HoverFallback,
    calls: FallbackCalls,
}

impl Fallback {
    /// Hover gets the formals `x = 1`.
    fn parameters() -> (Self, FallbackCalls) {
        Self::new(HoverFallback::Parameters(session_parameters()))
    }

    /// Hover gets the session page.
    fn page() -> (Self, FallbackCalls) {
        Self::new(HoverFallback::Page(session_page()))
    }

    fn new(hover: HoverFallback) -> (Self, FallbackCalls) {
        let calls = FallbackCalls::default();
        let fallback = Self {
            hover,
            calls: Arc::clone(&calls),
        };
        (fallback, calls)
    }

    fn record(&self, callee: &str, scope: &FallbackScope) {
        self.calls
            .lock()
            .unwrap()
            .push((callee.to_owned(), scope.clone()));
    }
}

fn session_parameters() -> Vec<DocumentedParameter> {
    vec![DocumentedParameter {
        name: String::from("x"),
        label: String::from("x = 1"),
        documentation: Some(session_page()),
    }]
}

impl TestHost {
    fn hover_fallback(
        &self,
        callee: &str,
        scope: &FallbackScope,
    ) -> anyhow::Result<Option<HoverFallback>> {
        let Some(fallback) = &self.fallback else {
            return Ok(None);
        };
        fallback.record(callee, scope);
        Ok(Some(fallback.hover.clone()))
    }

    fn signature_help_fallback(
        &self,
        callee: &str,
        scope: &FallbackScope,
    ) -> anyhow::Result<Option<Vec<DocumentedParameter>>> {
        let Some(fallback) = &self.fallback else {
            return Ok(None);
        };
        fallback.record(callee, scope);
        Ok(Some(session_parameters()))
    }
}

#[derive(Debug)]
pub(crate) enum TestEvent {
    Help(HelpEvent),
}

impl From<HelpEvent> for TestEvent {
    fn from(event: HelpEvent) -> Self {
        Self::Help(event)
    }
}

impl Handlers for TestHost {
    type Request = Infallible;
    type Response = Infallible;
    type Event = TestEvent;

    const HOST_PROFILE: HostProfile = HostProfile {
        fatal: "The help test server crashed.",
        request: "See the test output.",
        request_log: "See the test output.",
        background: "See the test output.",
        diagnostics: DiagnosticsHost {
            restart: "restart the test server",
            source: "test",
        },
        index_workspace_rd: true,
    };

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: String::from("help test host"),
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

    fn hover(
        &self,
        params: HoverParams,
        cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Answer<Option<Hover>>> {
        self.help.hover(params, cx, |request, scope| {
            self.hover_fallback(&request.callee, scope)
        })
    }

    fn signature_help(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Option<SignatureHelp>> {
        self.help.signature_help(params, cx, |request, scope| {
            self.signature_help_fallback(&request.callee, scope)
        })
    }

    fn world_changed(&mut self, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        self.help.world_changed(cx);
        Ok(())
    }

    fn pending_reply_cancelled(&mut self, reply: ReplyKey) {
        self.help.cancel(reply);
    }

    fn event(&mut self, event: TestEvent, cx: &mut EventContext<'_, Self>) -> anyhow::Result<()> {
        match event {
            TestEvent::Help(event) => self.help.event(event, cx),
        }
        Ok(())
    }
}
