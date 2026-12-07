//! Verify that `serve()` stops and awaits running renders, including R's
//! exit, over a real transport.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use oak_lsp::backend::serve;
use oak_lsp::environments::RExecutable;
use oak_lsp::main_loop::Event;
use oak_lsp::tests::utils::GatedR;
use oak_lsp::tests::utils::WireClient;
use serde_json::json;
use stdext::panic::PanicPayload;
use tokio::io::AsyncWriteExt;
use tokio::io::duplex;
use tokio::io::split;
use tokio::time::timeout;
use url::Url;

use super::TestEvent;
use super::TestHost;
use super::open_cache;
use super::write_wanted_library;
use crate::HelpHost;

/// Bounds waits on the server so a lost wakeup fails rather than hangs.
const TIMEOUT: Duration = Duration::from_secs(30);

// On a current-thread runtime, a leaked render task cannot run between
// `serve()` returning and the check that R has exited.
//
// EOF sets the stop signal before serving ends, so the render can kill and
// reap R while the transport is still draining. That test alone cannot prove
// that `serve()` awaits renders. The main-loop panic test covers that case.

#[tokio::test]
async fn test_serve_awaits_running_render_across_eof() {
    let dir = tempfile::tempdir().unwrap();
    let r = GatedR::new(dir.path());
    let (server, mut client) = start_prefetching(dir.path(), &r).await;
    assert!(r.is_running());

    client.write.shutdown().await.unwrap();
    assert!(timeout(TIMEOUT, server).await.unwrap().is_ok());
    assert!(!r.is_running());
}

/// The main loop panics outside its per-event boundary, which unwinds the
/// help host. The render is a task of the connection, so `serve()` still
/// stops and awaits it.
#[tokio::test]
async fn test_serve_awaits_running_render_across_main_loop_panic() {
    use oak_lsp::backend::ARK_TEST_PANIC_MAIN_LOOP;

    let dir = tempfile::tempdir().unwrap();
    let r = GatedR::new(dir.path());
    let (mut server, mut client) = start_prefetching(dir.path(), &r).await;
    assert!(r.is_running());

    client
        .send(json!({"jsonrpc": "2.0", "method": ARK_TEST_PANIC_MAIN_LOOP, "params": {}}))
        .await;

    // The main-loop thread waits for this acknowledgement before requesting
    // shutdown. Poll the server so it can write the crash report.
    let acknowledge = async {
        loop {
            let message = client.response().await;
            let report = message["method"] == "window/showMessageRequest";
            client
                .send(json!({"jsonrpc": "2.0", "id": message["id"], "result": null}))
                .await;
            if report {
                break;
            }
        }
    };
    tokio::select! {
        _ = &mut server => panic!("Server stopped before reporting the crash"),
        acknowledged = timeout(TIMEOUT, acknowledge) => acknowledged.unwrap(),
    }

    assert!(timeout(TIMEOUT, server).await.unwrap().is_ok());
    assert!(!r.is_running());
}

/// Serve a help host that renders with `r` over an in-memory transport, open
/// a document attaching the package `wanted`, and return once its prefetch
/// render has started and is held by `r`'s gate.
async fn start_prefetching(
    dir: &Path,
    r: &GatedR,
) -> (
    impl Future<Output = Result<(), PanicPayload>> + Unpin,
    WireClient,
) {
    let library = write_wanted_library(dir);
    let help = HelpHost::new(Some(open_cache(dir)), Some(r.path()), None);
    let (client, server) = duplex(1 << 20);
    let mut client = WireClient::new(client);
    let (read, write) = split(server);

    // Supply library paths through the host so discovery does not need R.
    let server = serve(
        read,
        write,
        TestHost { help },
        RExecutable::NotFound,
        move |events| {
            events
                .send(Event::Host(TestEvent::LibraryPaths(vec![library])))
                .unwrap();
        },
        |builder| builder,
    );

    // Poll `serve()` concurrently with the client handshake and render wait,
    // or neither can make progress.
    let mut server = Box::pin(server);
    let uri = Url::from_file_path(dir.join("attach.R")).unwrap();
    let open = async {
        client
            .send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}}))
            .await;
        let response = client.response().await;
        assert_eq!(response["id"], 1);
        client
            .send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
                "uri": uri.as_str(), "languageId": "r", "version": 1, "text": "library(wanted)\n"
            }}}))
            .await;
        r.wait_for_start().await;
    };
    tokio::select! {
        _ = &mut server => panic!("Server stopped before the render started"),
        opened = timeout(TIMEOUT, open) => opened.unwrap(),
    }
    (server, client)
}
