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

use aether_path::AbsPathBuf;
use biome_rowan::TextSize;
use oak_completion::CalleeTopic;
use oak_completion::CompletionAnswer;
use oak_completion::CompletionOptions;
use oak_completion::Exactness;
use oak_completion::Fit;
use oak_completion::ItemBuilder;
use oak_completion::NameShape;
use oak_completion::Origin;
use oak_completion::Reach;
use oak_completion::Relevance;
use oak_completion::candidates;
use oak_completion::recognize;
use oak_db::OakDatabase;
use oak_help::HelpCache;
use oak_help::HelpJob;
use oak_help::InstalledPackage;
use oak_ide::BindingOwner;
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
use oak_lsp::help_handlers::FallbackRequest;
use oak_lsp::help_handlers::HoverFallback;
use oak_lsp::main_loop::Event;
use oak_lsp::tests::utils::DescriptionWriter;
#[cfg(unix)]
use oak_lsp::tests::utils::GatedR;
use oak_lsp::tests::utils::NamespaceWriter;
use oak_lsp::tests::utils::find_r;
use oak_lsp::tests::utils::write_sources;
use oak_lsp::traits::url::UriExt;
use oak_scan::DbScan;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionParams;
use tower_lsp_server::ls_types::CompletionResponse;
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
use crate::HostFallback;
use crate::ResolveFallbackRequest;
use crate::ResolvePatch;
use crate::help::LineAnchor;

#[cfg(unix)]
mod transport;

#[tokio::test]
async fn test_hover_without_r_answers_without_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let help = HelpHost::new(Some(open_cache(dir.path())), None, None);
    let mut session = start_session(dir.path(), help).await;
    let path = dir.path().join("wanted.R");
    let mut reply = send_hover(&mut session, &path, "wanted::topic()\n", 9).await;

    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
}

/// R can't render the fake `wanted` package, so the render fails. Its
/// completion event waits for the test to deliver it, so the hover stays
/// pending until then and completes from the static fallback. Unlike the
/// gated variant below, this runs on every platform. Under load, the hover's
/// wait can time out before R finishes, and the timeout event completes the
/// hover the same way.
#[tokio::test]
async fn test_hover_waits_for_its_real_r_render_and_completes_when_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_rendering(dir.path(), find_r(), None).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    let completing = fixture.next_posted_event().await;
    assert!(reply.try_recv().is_err());
    assert!(
        matches!(
            &completing,
            Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if *id == wanted_job(dir.path()).id()
        ) || matches!(
            &completing,
            Event::Host(TestEvent::Help(HelpEvent::Timeout(_)))
        )
    );

    fixture.session.enqueue(completing);
    fixture.session.settle().await;
    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
    fixture.session.shutdown().await;
}

/// While the test holds the R subprocess, hover stays pending. Releasing it
/// fails the render, and the completion event answers with the static signature.
#[cfg(unix)]
#[tokio::test]
async fn test_hover_waits_for_its_render_and_completes_when_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), None).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    r.wait_for_start().await;
    assert!(reply.try_recv().is_err());
    r.release();
    let finished = fixture.next_posted_event().await;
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
    fixture.session.shutdown().await;
}

/// Once the connection is stopping, a miss that could be rendered answers at
/// once rather than staying pending, and no render starts.
#[cfg(unix)]
#[tokio::test]
async fn test_hover_after_stop_answers_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), None).await;
    fixture.session.shutdown().await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    assert!(matches!(
        reply.try_recv(),
        Ok(RequestResponse::Result(Ok(LspResponse::Hover(None))))
    ));
    assert_eq!(r.starts(), "");
}

#[cfg(unix)]
#[tokio::test]
async fn test_prefetch_render_runs_the_hosts_r() {
    let dir = tempfile::tempdir().unwrap();
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), None).await;
    let path = dir.path().join("attach.R");
    fixture.session.send_did_open(&path, "library(wanted)\n");

    let held = fixture.session.settle_holding(is_admission).await;
    let [admit] = <[_; 1]>::try_from(held).unwrap();
    assert!(r.starts().is_empty());
    fixture.session.enqueue(admit);
    fixture.session.settle().await;
    r.wait_for_start().await;
    r.release();
    let finished = fixture.next_posted_event().await;
    assert!(matches!(
        finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if id == wanted_job(dir.path()).id()
    ));
    fixture.session.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_demand_render_runs_the_home_environments_r() {
    let dir = tempfile::tempdir().unwrap();
    let (r, ran) = fake_r(dir.path(), "host-r");
    let (pinned, pinned_ran) = fake_r(dir.path(), "pinned-r");
    let harness = harness_with_build(dir.path(), &pinned);
    let help = HelpHost::new(Some(open_cache(dir.path())), Some(r), None);
    let mut fixture = start_rendering_with(harness, dir.path(), help).await;
    let _reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    let finished = fixture.next_posted_event().await;
    assert!(matches!(
        finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if id == wanted_job(dir.path()).id()
    ));
    assert!(pinned_ran.exists());
    assert!(!ran.exists());
    fixture.session.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_prefetch_render_runs_the_home_environments_r() {
    let dir = tempfile::tempdir().unwrap();
    let (r, ran) = fake_r(dir.path(), "host-r");
    let (pinned, pinned_ran) = fake_r(dir.path(), "pinned-r");
    let harness = harness_with_build(dir.path(), &pinned);
    let help = HelpHost::new(Some(open_cache(dir.path())), Some(r), None);
    let mut fixture = start_rendering_with(harness, dir.path(), help).await;
    let path = dir.path().join("attach.R");
    fixture.session.send_did_open(&path, "library(wanted)\n");

    let held = fixture.session.settle_holding(is_admission).await;
    let [admit] = <[_; 1]>::try_from(held).unwrap();
    fixture.session.enqueue(admit);
    fixture.session.settle().await;
    let finished = fixture.next_posted_event().await;
    assert!(matches!(
        finished,
        Event::Host(TestEvent::Help(HelpEvent::Finished(id, false))) if id == wanted_job(dir.path()).id()
    ));
    assert!(pinned_ran.exists());
    assert!(!ran.exists());
    fixture.session.shutdown().await;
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
        BindingOwner::Unknown
    )]);
}

/// A host whose cache couldn't be opened still gets its fallback's help.
#[tokio::test]
async fn test_fallback_answers_without_a_cache() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let help = HelpHost::new(None, None, boxed(Some(fallback)));
    let mut session = start_session(dir.path(), help).await;
    let path = dir.path().join("script.R");
    let hover = hover_result(&mut session, &path, "g(1)\n", 0).await;

    assert_eq!(hover_markup(hover), Some(r_code("g(x = 1)")));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_hover_fallback_page_answers_without_target() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _calls) = start_with_fallback(dir.path(), Fallback::page()).await;
    let path = dir.path().join("script.R");
    let hover = hover_result(&mut session, &path, "g(1)\n", 0).await;

    assert_eq!(hover_markup(hover), Some(session_page()));
}

/// Without a cached page or static formals for `wanted::topic()`, the
/// fallback may supply formals, but only for the package's function.
#[tokio::test]
async fn test_hover_targeted_fallback_supplies_formals_without_a_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("wanted.R");
    let hover = hover_result(&mut session, &path, "wanted::topic()\n", 9).await;

    assert_eq!(hover_markup(hover), Some(r_code("wanted::topic(x = 1)")));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("wanted::topic"),
        wanted_scope()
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
        BindingOwner::Unknown
    )]);
}

/// A targeted callee cannot use the session's parameter descriptions, even
/// when its own page is unavailable.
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
        wanted_scope()
    )]);
}

/// `g` is a parameter of `apply_one()`, so static analysis cannot describe it
/// and it has no documentation target. A function named `g()` in the session
/// is unrelated to that parameter, so the fallback isn't consulted.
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

/// Hover waits for a renderable page before asking the fallback. If rendering
/// fails, the fallback is called for the first time after the wait, so a
/// session that was busy when the request arrived can answer then.
#[cfg(unix)]
#[tokio::test]
async fn test_hover_asks_the_fallback_only_after_a_failed_render() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), Some(fallback)).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    r.wait_for_start().await;
    assert!(reply.try_recv().is_err());
    assert!(calls.lock().unwrap().is_empty());
    r.release();
    let finished = fixture.next_posted_event().await;
    fixture.session.enqueue(finished);
    fixture.session.settle().await;

    let Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) = reply.try_recv() else {
        panic!("Expected a hover reply");
    };
    assert_eq!(hover_markup(hover), Some(r_code("wanted::topic(x = 1)")));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("wanted::topic"),
        wanted_scope()
    )]);
    fixture.session.shutdown().await;
}

/// If an edit changes the callee while rendering is pending, the fallback
/// receives the current callee, `wanted::other`, when rendering completes.
#[cfg(unix)]
#[tokio::test]
async fn test_hover_completed_after_an_edit_asks_about_the_current_callee() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), Some(fallback)).await;
    let mut reply = fixture.hover("wanted.R", "wanted::topic()\n", 9).await;

    r.wait_for_start().await;
    assert!(reply.try_recv().is_err());
    let path = fixture.dir.join("wanted.R");
    fixture
        .session
        .send_did_change(&path, "wanted::other()\n", 1);
    fixture.session.settle().await;
    r.release();
    let finished = fixture.next_posted_event().await;
    fixture.session.enqueue(finished);
    fixture.session.settle().await;

    let Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) = reply.try_recv() else {
        panic!("Expected a hover reply");
    };
    assert_eq!(hover_markup(hover), Some(r_code("wanted::other(x = 1)")));
    let callees: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|(callee, _)| callee.clone())
        .collect();
    assert_eq!(callees, ["wanted::other"]);
    fixture.session.shutdown().await;
}

/// `base` has no sources or export names, so `myfun()` gets a guessed
/// `base` target. Its help index lists `myfun`, so hover waits for a render.
/// The guessed target does not restrict the fallback to `base` functions,
/// and the session's page is used if rendering fails.
#[cfg(unix)]
#[tokio::test]
async fn test_guessed_base_target_waits_for_the_page_and_takes_the_session_page() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::page();
    write_base_without_sources(dir.path(), "myfun");
    let r = GatedR::new(dir.path());
    let mut fixture = start_rendering(dir.path(), r.path(), Some(fallback)).await;
    let mut reply = fixture.hover("console.R", "myfun(1)\n", 0).await;

    r.wait_for_start().await;
    assert!(reply.try_recv().is_err());
    r.release();
    let finished = fixture.next_posted_event().await;
    fixture.session.enqueue(finished);
    fixture.session.settle().await;

    let Ok(RequestResponse::Result(Ok(LspResponse::Hover(hover)))) = reply.try_recv() else {
        panic!("Expected a hover reply");
    };
    assert_eq!(hover_markup(hover), Some(session_page()));
    assert_eq!(*calls.lock().unwrap(), [(
        String::from("myfun"),
        BindingOwner::Unknown
    )]);
    fixture.session.shutdown().await;
}

/// For a workspace namespace function, resolving completion documentation
/// replaces the "Defined in" placeholder with the package's rendered page.
#[tokio::test]
async fn test_workspace_definition_resolves_to_its_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("project").join("R").join("use.R");

    let item = fixture
        .completion_item(&path, "defined_\n", 0, 8, "defined_fn")
        .await;
    assert_eq!(
        item.documentation,
        Some(markdown("Defined in `R/code.R` on line 1."))
    );

    let resolved = fixture.resolve(item).await;
    let Some(Documentation::MarkupContent(page)) = resolved.documentation else {
        panic!("Expected the page as markup");
    };
    assert!(page.value.contains("Defined page"), "{}", page.value);
    fixture.session.shutdown().await;
}

/// The page needs a render, which posts its events only when the test
/// delivers them. Meanwhile a line inserted above the item moves its offset
/// onto other text. The route and environment are unchanged, but the item
/// comes back with its placeholder rather than the rendered page.
#[tokio::test]
async fn test_completion_resolve_after_a_render_checks_the_line_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("project").join("R").join("use.R");

    let item = fixture
        .completion_item(&path, "defined_\n", 0, 8, "defined_fn")
        .await;
    let placeholder = item.documentation.clone();
    let mut reply = fixture.send_resolve(item).await;
    assert!(reply.try_recv().is_err());
    fixture
        .session
        .send_did_change(&path, "# comment\ndefined_\n", 1);
    fixture.session.settle().await;

    assert_eq!(fixture.resolved(reply).await.documentation, placeholder);
    fixture.session.shutdown().await;
}

/// A package name at `library(|)` resolves to the package's
/// `<name>-package` page without a host fallback.
#[tokio::test]
async fn test_package_name_resolves_to_its_overview_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("script.R");

    let item = fixture
        .completion_item(&path, "library(wsp)\n", 0, 11, "wspkg")
        .await;
    let resolved = fixture.resolve(item).await;
    let Some(Documentation::MarkupContent(page)) = resolved.documentation else {
        panic!("Expected the page as markup");
    };
    assert!(page.value.contains("Overview of wspkg"), "{}", page.value);
    fixture.session.shutdown().await;
}

/// A package resolve waits on the overview's render while a line inserted
/// above moves the item's offset. The stale lookup leaves the item as it was
/// and never reaches the fallback, which only fills a missing page.
#[tokio::test]
async fn test_stale_package_resolve_skips_the_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, _calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let mut fixture = start_workspace_rendering_with(dir.path(), Some(fallback)).await;
    let path = dir.path().join("script.R");

    let item = fixture
        .completion_item(&path, "library(wsp)\n", 0, 11, "wspkg")
        .await;
    let mut reply = fixture.send_resolve(item.clone()).await;
    assert!(reply.try_recv().is_err());
    fixture
        .session
        .send_did_change(&path, "# comment\nlibrary(wsp)\n", 1);
    fixture.session.settle().await;

    assert_eq!(fixture.resolved(reply).await, item);
    assert!(resolves.lock().unwrap().is_empty());
    fixture.session.shutdown().await;
}

/// A script definition has no package-help target, so resolving completion
/// documentation preserves its "Defined in" placeholder.
#[tokio::test]
async fn test_script_definition_keeps_its_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("script.R");

    let item = fixture
        .completion_item(
            &path,
            "script_fn <- function(a) a\nscript_\n",
            1,
            7,
            "script_fn",
        )
        .await;
    let placeholder = Some(markdown("Defined in this document on line 1."));
    assert_eq!(item.documentation, placeholder);
    assert_eq!(fixture.resolve(item).await.documentation, placeholder);
    fixture.session.shutdown().await;
}

/// Static analysis identifies the package defining `made_fn()` but cannot
/// describe its formals. [`oak_completion::Candidates::supply_formals()`]
/// gives session-supplied parameter items the package-help target, so resolve
/// uses the package's page rather than session help. Lookup uses the parsed
/// alias, so a backquoted callee resolves too.
#[tokio::test]
async fn test_session_formal_of_targeted_callee_resolves_to_page_description() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("project").join("R").join("use.R");

    for (contents, character) in [("made_fn()\n", 8), ("`made_fn`()\n", 10)] {
        let item = fixture
            .completion_item(&path, contents, 0, character, "x = ")
            .await;
        let resolved = fixture.resolve(item).await;
        assert_eq!(
            resolved.documentation,
            Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: String::from("\n\nArg x of the made page.\n\n"),
            }))
        );
    }
    fixture.session.shutdown().await;
}

/// A static formal of a package function resolves to the parameter's
/// description on the package's page, found again at resolve time.
#[tokio::test]
async fn test_static_formal_of_targeted_callee_resolves_to_page_description() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = start_workspace_rendering(dir.path()).await;
    let path = dir.path().join("project").join("R").join("use.R");

    let item = fixture
        .completion_item(&path, "defined_fn()\n", 0, 11, "a = ")
        .await;
    let resolved = fixture.resolve(item).await;
    assert_eq!(resolved.documentation, Some(markdown("\n\nArg a.\n\n")));
    fixture.session.shutdown().await;
}

/// Items whose documentation is unknown resolve through the host fallback,
/// with the request built from the item found again at resolve time.
/// Undocumented items, here the formal of a script function, carry no
/// resolve data and reach neither the fallback nor the host.
#[tokio::test]
async fn test_completion_resolve_asks_the_fallback_for_unknown_items_only() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let host_resolves = fallback.host_resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "console_fn()\n", 0, 11, "x = ").await;
    let resolved = resolve(&mut session, item).await;
    assert_eq!(
        resolved.documentation,
        Some(Documentation::MarkupContent(session_page()))
    );
    assert_eq!(*resolves.lock().unwrap(), [
        ResolveFallbackRequest::Parameter {
            name: String::from("x"),
            callee: String::from("console_fn"),
            topic: Some(CalleeTopic {
                name: String::from("console_fn"),
                written_package: None,
            }),
        }
    ]);

    let contents = "script_fn <- function(a) a\nscript_fn()\n";
    let item = completion_item(&mut session, &path, contents, 1, 10, "a = ").await;
    assert_eq!(item.data, None);
    assert_eq!(resolve(&mut session, item.clone()).await, item);
    assert_eq!(resolves.lock().unwrap().len(), 1);
    assert!(host_resolves.lock().unwrap().is_empty());
}

/// An installed package at `library(|)` has a package-help target, but
/// `wanted`'s help index has no `wanted-package` topic, so the item reaches
/// the fallback with its request.
#[tokio::test]
async fn test_completion_resolve_falls_back_for_a_package_without_an_overview_topic() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "library(wan)\n", 0, 11, "wanted").await;
    let resolved = resolve(&mut session, item).await;
    assert_eq!(
        resolved.documentation,
        Some(Documentation::MarkupContent(session_page()))
    );
    assert_eq!(*resolves.lock().unwrap(), [
        ResolveFallbackRequest::Package {
            name: String::from("wanted"),
        }
    ]);
}

/// The fallback request preserves a qualified callee's written package
/// separately from the topic name. This lets the host avoid using another
/// package's `f` when the written package is unavailable.
#[tokio::test]
async fn test_completion_resolve_request_keeps_the_written_package() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "missingpkg::f()\n", 0, 14, "x = ").await;
    resolve(&mut session, item).await;
    assert_eq!(*resolves.lock().unwrap(), [
        ResolveFallbackRequest::Parameter {
            name: String::from("x"),
            callee: String::from("missingpkg::f"),
            topic: Some(CalleeTopic {
                name: String::from("f"),
                written_package: Some(String::from("missingpkg")),
            }),
        }
    ]);
}

/// A host's own item carries the host's payload, which comes back to
/// `resolve_host()` unchanged, and the host's patch applies.
#[tokio::test]
async fn test_completion_resolve_hands_host_payload_back_to_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let host_resolves = fallback.host_resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "console_fn()\n", 0, 11, "session_fn").await;
    assert_eq!(item.data, Some(json!({ "Host": host_payload() })));
    let resolved = resolve(&mut session, item.clone()).await;
    assert_eq!(resolved, CompletionItem {
        detail: Some(String::from("resolved by the host")),
        ..item
    });
    assert_eq!(*host_resolves.lock().unwrap(), [host_payload()]);
    assert!(resolves.lock().unwrap().is_empty());
}

/// Without a fallback, nothing resolves a host's item.
#[tokio::test]
async fn test_completion_resolve_leaves_host_items_without_a_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let help = HelpHost::new(Some(open_cache(dir.path())), None, None);
    let mut session = start_session(dir.path(), help).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "console_fn()\n", 0, 11, "session_fn").await;
    assert_eq!(item.data, Some(json!({ "Host": host_payload() })));
    assert_eq!(resolve(&mut session, item.clone()).await, item);
}

/// The fallback's patch changes the documentation and detail only.
#[tokio::test]
async fn test_completion_resolve_patch_leaves_insertion_and_ranking_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _calls) = start_with_fallback(dir.path(), Fallback::parameters()).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "console_fn()\n", 0, 11, "x = ").await;
    let resolved = resolve(&mut session, item.clone()).await;
    assert_eq!(resolved, CompletionItem {
        documentation: Some(Documentation::MarkupContent(session_page())),
        detail: Some(String::from("session detail")),
        ..item
    });
}

/// Clients filter a complete list locally as the user types, and resolve
/// the focused item from the original list. Text typed after the listed
/// offset leaves the item resolvable. An edit earlier on the item's line, or
/// a line inserted above it, moves the offset onto other text, and the item
/// comes back unchanged.
#[tokio::test]
async fn test_completion_resolve_leaves_items_of_an_edited_document() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let item = completion_item(&mut session, &path, "console_fn()\n", 0, 11, "x = ").await;
    let mut version = 1;
    let mut resolve_after_edit = async |contents: &str| {
        session.send_did_change(&path, contents, version);
        version += 1;
        session.settle().await;
        resolve(&mut session, item.clone()).await.documentation
    };

    assert_eq!(
        resolve_after_edit("console_fn(x)\n").await,
        Some(Documentation::MarkupContent(session_page()))
    );
    assert_eq!(resolve_after_edit("consolx_fn(x)\n").await, None);
    assert_eq!(resolve_after_edit("\nconsole_fn(x)\n").await, None);
    assert_eq!(resolves.lock().unwrap().len(), 1);
}

/// The client can name only a position and label. A label that isn't
/// offered at the position, and a supplied formal at a call whose static
/// formals are known, come back unchanged without reaching the fallback.
/// Oak can't tell which formals the host supplied, so any parameter label
/// counts as offered where the call accepts supplied formals.
#[tokio::test]
async fn test_completion_resolve_leaves_items_not_offered_at_their_position() {
    let dir = tempfile::tempdir().unwrap();
    let (fallback, calls) = Fallback::parameters();
    let resolves = fallback.resolves();
    let (mut session, _calls) = start_with_fallback(dir.path(), (fallback, calls)).await;
    let path = dir.path().join("script.R");

    let script = "script_fn <- function(a) a\n";
    let contents = format!("console_fn()\n{script}script_fn()\n");
    let item = completion_item(&mut session, &path, &contents, 0, 11, "x = ").await;

    let unknown_label = forged(&item, |oak| oak["label"] = json!("w"));
    assert_eq!(
        resolve(&mut session, unknown_label).await.documentation,
        None
    );
    let static_call = "console_fn()\n".len() + script.len() + "script_fn(".len();
    let anchor = LineAnchor::new(&contents, TextSize::from(static_call as u32)).unwrap();
    let static_call = forged(&item, |oak| {
        for (key, value) in serde_json::to_value(anchor).unwrap().as_object().unwrap() {
            oak[key] = value.clone();
        }
    });
    assert_eq!(resolve(&mut session, static_call).await.documentation, None);
    assert!(resolves.lock().unwrap().is_empty());

    resolve(&mut session, item).await;
    assert_eq!(resolves.lock().unwrap().len(), 1);
}

/// `item` with its Oak resolve data changed by `forge`.
fn forged(item: &CompletionItem, forge: impl FnOnce(&mut serde_json::Value)) -> CompletionItem {
    let mut data = item.data.clone().unwrap();
    forge(&mut data["Oak"]);
    CompletionItem {
        data: Some(data),
        ..item.clone()
    }
}

async fn completion_item(
    session: &mut LspSession<TestHost>,
    path: &Path,
    contents: &str,
    line: u32,
    character: u32,
    label: &str,
) -> CompletionItem {
    session.send_did_open(path, contents);
    session.settle().await;
    let params = serde_json::from_value(position(path, line, character)).unwrap();
    let (send, mut reply) = unbounded_channel();
    session.enqueue(Event::Lsp(LspMessage::Request(
        LspRequest::Completion(params),
        send,
    )));
    session.settle().await;
    let Ok(RequestResponse::Result(Ok(LspResponse::Completion(Some(CompletionResponse::List(
        list,
    )))))) = reply.try_recv()
    else {
        panic!("Expected a completion list");
    };
    match list.items.into_iter().find(|item| item.label == label) {
        Some(item) => item,
        None => panic!("No completion item {label:?}"),
    }
}

/// Resolve `item` in a session whose replies don't wait for renders.
async fn resolve(session: &mut LspSession<TestHost>, item: CompletionItem) -> CompletionItem {
    let (send, mut reply) = unbounded_channel();
    session.enqueue(Event::Lsp(LspMessage::Request(
        LspRequest::CompletionResolve(item),
        send,
    )));
    session.settle().await;
    let Ok(RequestResponse::Result(Ok(LspResponse::CompletionResolve(item)))) = reply.try_recv()
    else {
        panic!("Expected a resolved completion item");
    };
    item
}

/// A session with renders running as connection tasks. Tests must shut down
/// the session before removing the temporary directory, so R has exited.
struct RenderFixture {
    dir: PathBuf,
    session: LspSession<TestHost>,
}

impl RenderFixture {
    async fn hover(
        &mut self,
        name: &str,
        contents: &str,
        character: u32,
    ) -> UnboundedReceiver<RequestResponse<TestHost>> {
        let path = self.dir.join(name);
        send_hover(&mut self.session, &path, contents, character).await
    }

    async fn completion_item(
        &mut self,
        path: &Path,
        contents: &str,
        line: u32,
        character: u32,
        label: &str,
    ) -> CompletionItem {
        completion_item(&mut self.session, path, contents, line, character, label).await
    }

    /// Resolve `item`, handling the events renders post until the reply
    /// arrives.
    async fn resolve(&mut self, item: CompletionItem) -> CompletionItem {
        let reply = self.send_resolve(item).await;
        self.resolved(reply).await
    }

    async fn send_resolve(
        &mut self,
        item: CompletionItem,
    ) -> UnboundedReceiver<RequestResponse<TestHost>> {
        let (send, reply) = unbounded_channel();
        self.session.enqueue(Event::Lsp(LspMessage::Request(
            LspRequest::CompletionResolve(item),
            send,
        )));
        self.session.settle().await;
        reply
    }

    /// Handle the events renders post until `reply` arrives.
    async fn resolved(
        &mut self,
        mut reply: UnboundedReceiver<RequestResponse<TestHost>>,
    ) -> CompletionItem {
        loop {
            if let Ok(response) = reply.try_recv() {
                let RequestResponse::Result(Ok(LspResponse::CompletionResolve(item))) = response
                else {
                    panic!("Expected a resolved completion item");
                };
                return item;
            }
            let event = self.next_posted_event().await;
            self.session.enqueue(event);
            self.session.settle().await;
        }
    }

    /// The next event posted to the settled session, typically by a render
    /// finishing.
    async fn next_posted_event(&mut self) -> Event<TestHost> {
        timeout(Duration::from_secs(30), self.session.next_posted_event())
            .await
            .unwrap()
    }
}

async fn start_rendering(dir: &Path, r: PathBuf, fallback: Option<Fallback>) -> RenderFixture {
    let help = HelpHost::new(Some(open_cache(dir)), Some(r), boxed(fallback));
    start_rendering_with(harness(dir), dir, help).await
}

async fn start_workspace_rendering(dir: &Path) -> RenderFixture {
    start_workspace_rendering_with(dir, None).await
}

/// Use R from `PATH` to render workspace help for `wspkg` in `project/`.
/// `defined_fn()` has static formals, while `made_fn()` needs session
/// formals. Both have Rd pages, as does the package's overview
/// (`wspkg-package`), and `R/use.R` is an empty request file.
///
/// The tests expect rendered pages, so requests wait for renders longer
/// than the default, which a real R can exceed while other tests run.
async fn start_workspace_rendering_with(dir: &Path, fallback: Option<Fallback>) -> RenderFixture {
    let project = dir.join("project");
    DescriptionWriter::new()
        .package("wspkg")
        .version("1.0.0")
        .write(&project);
    fs::write(
        project.join("NAMESPACE"),
        "export(defined_fn)\nexport(made_fn)\n",
    )
    .unwrap();
    // `use.R` must be on disk for the scanner to include it in the package
    // namespace, where it can see `code.R`'s definitions.
    write_sources(&project.join("R"), &[
        (
            "code.R",
            "defined_fn <- function(a) a\nmade_fn <- make_fn()\n",
        ),
        ("use.R", ""),
    ]);
    write_sources(&project.join("man"), &[
        (
            "defined_fn.Rd",
            &rd("defined_fn", "Defined page", "a", "Arg a."),
        ),
        (
            "made_fn.Rd",
            &rd("made_fn", "Made page", "x", "Arg x of the made page."),
        ),
        (
            "wspkg-package.Rd",
            "\\name{wspkg-package}\n\\alias{wspkg-package}\n\\title{The wspkg package}\n\
             \\description{\nOverview of wspkg.\n}\n",
        ),
    ]);

    let mut harness = harness(dir);
    harness.set_workspace_folders(vec![AbsPathBuf::from_path_buf(project).unwrap()]);
    let help = HelpHost::new(Some(open_cache(dir)), Some(find_r()), boxed(fallback))
        .with_waiter_timeout(Duration::from_secs(60));
    start_rendering_with(harness, dir, help).await
}

fn rd(name: &str, title: &str, parameter: &str, description: &str) -> String {
    format!(
        "\\name{{{name}}}\n\\alias{{{name}}}\n\\title{{{title}}}\n\
         \\usage{{\n{name}({parameter})\n}}\n\
         \\arguments{{\n\\item{{{parameter}}}{{{description}}}\n}}\n\
         \\description{{\nDescribed.\n}}\n"
    )
}

async fn start_rendering_with(harness: LspHarness, dir: &Path, help: HelpHost) -> RenderFixture {
    let host = TestHost { help };
    let session = harness.start_with_handlers(host, &[]).await;
    RenderFixture {
        dir: dir.to_owned(),
        session,
    }
}

async fn start_with_fallback(
    dir: &Path,
    (fallback, calls): (Fallback, FallbackCalls),
) -> (LspSession<TestHost>, FallbackCalls) {
    let host = TestHost {
        help: HelpHost::new(Some(open_cache(dir)), None, boxed(Some(fallback))),
    };
    let session = harness(dir).start_with_handlers(host, &[]).await;
    (session, calls)
}

async fn start_session(dir: &Path, help: HelpHost) -> LspSession<TestHost> {
    let host = TestHost { help };
    harness(dir).start_with_handlers(host, &[]).await
}

/// A harness whose library has the package `wanted`, which exports and
/// documents `topic` but has no sources to describe it statically.
fn harness(dir: &Path) -> LspHarness {
    let library = write_wanted_library(dir);
    let mut db = OakDatabase::new();
    db.set_library_paths(from_ref(&library));
    LspHarness::new(db)
}

/// Record `r` as the build for `wanted`'s home environment when the session
/// resolves its libraries.
fn harness_with_build(dir: &Path, r: &Path) -> LspHarness {
    let mut harness = harness(dir);
    harness.set_server_r(r.to_owned());
    harness
}

/// Write the library of [`harness()`] under `dir` and return its path.
pub(crate) fn write_wanted_library(dir: &Path) -> PathBuf {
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
    library
}

/// Leave `base`'s exports unknown but list `alias` in its help index, so
/// the guessed target can request a render.
#[cfg(unix)]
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

/// The scope of a callee targeting the installed package `wanted`.
fn wanted_scope() -> BindingOwner {
    BindingOwner::Packages(vec![String::from("wanted")])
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
        None,
    )
}

#[cfg(unix)]
fn is_admission(event: &Event<TestHost>) -> bool {
    matches!(
        event,
        Event::Host(TestEvent::Help(HelpEvent::AdmitPrefetch))
    )
}

/// Create an executable named `name` that writes the returned marker file,
/// then exits with failure to simulate a failed render. Deriving the marker
/// path from `$0` avoids embedding a path that needs shell quoting.
#[cfg(unix)]
fn fake_r(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let r = dir.join(name);
    let ran = dir.join(format!("{name}-ran"));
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

pub(crate) fn position(path: &Path, line: u32, character: u32) -> serde_json::Value {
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

fn markdown(value: &str) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value: String::from(value),
    })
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
}

type FallbackCalls = Arc<Mutex<Vec<(String, BindingOwner)>>>;

type ResolveCalls = Arc<Mutex<Vec<ResolveFallbackRequest>>>;

type HostResolveCalls = Arc<Mutex<Vec<serde_json::Value>>>;

/// Stands in for an R session. Signature help always gets formals `x = 1`,
/// documented with the session page's text, and resolve gets the session
/// page with the detail `session detail`. The host's own items resolve with
/// the detail `resolved by the host`.
#[derive(Debug)]
struct Fallback {
    hover: HoverFallback,
    calls: FallbackCalls,
    resolves: ResolveCalls,
    host_resolves: HostResolveCalls,
}

impl Fallback {
    fn parameters() -> (Self, FallbackCalls) {
        Self::new(HoverFallback::Parameters(session_parameters()))
    }

    fn page() -> (Self, FallbackCalls) {
        Self::new(HoverFallback::Page(session_page()))
    }

    fn new(hover: HoverFallback) -> (Self, FallbackCalls) {
        let calls = FallbackCalls::default();
        let fallback = Self {
            hover,
            calls: Arc::clone(&calls),
            resolves: ResolveCalls::default(),
            host_resolves: HostResolveCalls::default(),
        };
        (fallback, calls)
    }

    fn resolves(&self) -> ResolveCalls {
        Arc::clone(&self.resolves)
    }

    fn host_resolves(&self) -> HostResolveCalls {
        Arc::clone(&self.host_resolves)
    }

    fn record(&self, callee: &str, owner: &BindingOwner) {
        self.calls
            .lock()
            .unwrap()
            .push((callee.to_owned(), owner.clone()));
    }
}

impl HostFallback for Fallback {
    fn hover(&self, request: &FallbackRequest) -> anyhow::Result<Option<HoverFallback>> {
        self.record(request.callee, request.owner);
        Ok(Some(self.hover.clone()))
    }

    fn signature_help(
        &self,
        request: &FallbackRequest,
    ) -> anyhow::Result<Option<Vec<DocumentedParameter>>> {
        self.record(request.callee, request.owner);
        Ok(Some(session_parameters()))
    }

    fn resolve(&self, request: &ResolveFallbackRequest) -> anyhow::Result<Option<ResolvePatch>> {
        self.resolves.lock().unwrap().push(request.clone());
        Ok(Some(ResolvePatch {
            documentation: Some(session_page()),
            detail: Some(String::from("session detail")),
        }))
    }

    fn resolve_host(&self, data: serde_json::Value) -> anyhow::Result<Option<ResolvePatch>> {
        self.host_resolves.lock().unwrap().push(data);
        Ok(Some(ResolvePatch {
            documentation: None,
            detail: Some(String::from("resolved by the host")),
        }))
    }
}

fn host_item() -> CompletionItem {
    CompletionItem {
        label: String::from("session_fn"),
        ..Default::default()
    }
}

fn host_payload() -> serde_json::Value {
    json!({ "host": "session_fn" })
}

fn host_relevance() -> Relevance {
    Relevance {
        fit: Fit::General,
        exact: Exactness::Partial,
        reach: Reach::Visible,
        shape: NameShape::Word,
        origin: Origin::Package,
    }
}

fn boxed(fallback: Option<Fallback>) -> Option<Box<dyn HostFallback>> {
    fallback.map(|fallback| Box::new(fallback) as Box<dyn HostFallback>)
}

fn session_parameters() -> Vec<DocumentedParameter> {
    vec![DocumentedParameter {
        name: String::from("x"),
        label: String::from("x = 1"),
        documentation: Some(session_page()),
    }]
}

#[derive(Debug)]
pub(crate) enum TestEvent {
    Help(HelpEvent),
    /// Library paths for the default environment, as a host with an R
    /// session reports them.
    #[cfg(unix)]
    LibraryPaths(Vec<PathBuf>),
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
        self.help.hover(params, cx)
    }

    fn signature_help(
        &self,
        params: SignatureHelpParams,
        cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Option<SignatureHelp>> {
        self.help.signature_help(params, cx)
    }

    /// Stand in for a session supplying the parameters `x`, `y` and `z`
    /// ([`oak_completion::Candidates::supply_formals()`]).
    fn completion(
        &self,
        params: CompletionParams,
        cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Option<CompletionResponse>> {
        let position = params.text_document_position;
        let path = position.text_document.uri.to_document_path()?;
        let file = cx.world.open_file(&path)?.file();
        let db = cx.world.db();
        let Some(offset) = cx.world.request_offset(file, position.position) else {
            return Ok(None);
        };
        let Some(context) = recognize(db, file, offset, None) else {
            return Ok(None);
        };
        let encoding = cx.world.config().position_encoding;
        let options = CompletionOptions {
            position_encoding: encoding,
            fallback_dir: None,
        };
        let mut candidates = candidates(db, file, &context, &options);

        let items = ItemBuilder::new(&context.cursor, file.line_index(db), encoding);
        let formals = ["x", "y", "z"].map(String::from);
        candidates.supply_formals(&items, &formals);
        candidates.push_host(
            "session",
            host_relevance(),
            host_item(),
            Some(host_payload()),
        );

        let answer = CompletionAnswer::new(candidates);
        Ok(Some(CompletionResponse::List(
            self.help.completion_list(answer, &path, cx),
        )))
    }

    fn completion_resolve(
        &self,
        item: CompletionItem,
        cx: &RequestContext<'_, TestEvent>,
    ) -> LspResult<Answer<CompletionItem>> {
        self.help.completion_resolve(item, cx)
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
            #[cfg(unix)]
            TestEvent::LibraryPaths(paths) => cx.set_default_library_paths(paths),
        }
        Ok(())
    }
}
