use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value;
use serde_json::json;
use tower_lsp_server::ls_types::Uri;

/// How long a server's help waiter lets hover and completion resolve wait for
/// a render. Its 5 s default is shorter than a real R render takes while
/// nextest runs other R-backed tests, which turns a page into the static
/// fallback. Tests of the timeout itself restore the default.
const WAITER_TIMEOUT_VAR: &str = "OAK_TEST_HELP_WAITER_TIMEOUT_MS";
const TEST_WAITER_TIMEOUT_MS: &str = "60000";

/// Upper bound on a wait that includes R starting or rendering. Only a failing
/// test waits this long.
const R_WAIT: Duration = Duration::from_secs(30);

/// An `oak language-server` process driven over its stdio, with LSP's
/// `Content-Length` framing.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: File,
    messages: mpsc::Receiver<Value>,
    diagnostics: Vec<Value>,
    inbox: Vec<Value>,
    next_id: i32,
    ack_progress: bool,
    /// Like Zed, the client looks up each `workspace/configuration` section
    /// as a literal key in this object and returns `null` if the key is absent.
    configuration: Value,
}

impl Server {
    /// `--without-r` keeps Oak from looking for R at all. `R_HOME` points at
    /// `r_home` so that a server ignoring the flag would find and start the
    /// R there instead of one in a standard install location. The empty
    /// `PATH` also keeps the server from depending on any other executable
    /// there.
    fn start_without_r(empty_dir: &Path, r_home: &Path) -> Self {
        let mut command = oak_command();
        command
            .arg("--without-r")
            .env("R_HOME", r_home)
            .env("PATH", empty_dir)
            .current_dir(empty_dir);
        Self::spawn(command)
    }

    /// Start Oak with `r`, an isolated on-disk cache under `cache_home`, and
    /// source fetching left to the client's `initializationOptions`.
    #[cfg(unix)]
    fn start_with_r(r: &Path, project: &Path, cache_home: &Path) -> Self {
        let mut command = oak_command();
        command
            .arg("--r-executable")
            .arg(r)
            // The cache root comes from `etcetera`'s XDG strategy on macOS and Linux.
            .env("XDG_CACHE_HOME", cache_home)
            // `CI` holds fetching back and `OAK_SOURCE_FETCHING_ENABLED` overrides
            // the client setting. Either would hide what the client asked for.
            .env_remove("CI")
            .env_remove("OAK_SOURCE_FETCHING_ENABLED")
            .current_dir(project);
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> Self {
        // A subprocess can briefly outlive the server during shutdown. Keep
        // its log off nextest's output pipe so it cannot delay EOF for the test.
        let stderr = tempfile::tempfile().unwrap();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr.try_clone().unwrap())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "A test-side reader of the server's output, outside any host's panic hook"
        )]
        thread::spawn(move || {
            while let Some(message) = read_message(&mut stdout) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            stderr,
            messages,
            diagnostics: Vec::new(),
            inbox: Vec::new(),
            next_id: 0,
            ack_progress: true,
            configuration: json!({}),
        }
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        let stdin = self.stdin.as_mut().unwrap();
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        let message = self.response(id, R_WAIT);
        assert_eq!(message.get("error"), None);
        message["result"].clone()
    }

    fn send_request(&mut self, method: &str, params: Value) -> i32 {
        self.next_id += 1;
        self.send(json!({ "jsonrpc":"2.0", "id":self.next_id,"method":method,"params":params }));
        self.next_id
    }

    #[track_caller]
    fn response(&mut self, id: i32, timeout: Duration) -> Value {
        self.wait_message(timeout, |message| {
            message.get("method").is_none() && message["id"] == id
        })
    }

    #[track_caller]
    fn wait_message(&mut self, timeout: Duration, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + timeout;
        if let Some(index) = self.inbox.iter().position(&wanted) {
            return self.inbox.remove(index);
        }
        loop {
            let message = self.receive_with_timeout(
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
            if wanted(&message) {
                return message;
            }
            self.inbox.push(message);
        }
    }

    /// The diagnostics of the first publish for `uri` at `version`.
    #[track_caller]
    fn wait_for_diagnostics(&mut self, uri: &str, version: i32) -> Vec<Value> {
        let published = |params: &Value| params["uri"] == uri && params["version"] == version;
        loop {
            if let Some(params) = self.diagnostics.iter().find(|params| published(params)) {
                return params["diagnostics"].as_array().unwrap().clone();
            }
            self.receive();
        }
    }

    fn receive(&mut self) -> Value {
        self.receive_with_timeout(R_WAIT)
    }

    #[track_caller]
    fn receive_with_timeout(&mut self, timeout: Duration) -> Value {
        match self.try_receive(timeout) {
            Ok(message) => message,
            Err(err) => panic!("Waiting for an LSP message: {err}"),
        }
    }

    fn try_receive(&mut self, timeout: Duration) -> Result<Value, mpsc::RecvTimeoutError> {
        let message = self.messages.recv_timeout(timeout)?;
        match message["method"].as_str() {
            Some("client/registerCapability" | "client/unregisterCapability") => {
                self.send(json!({ "jsonrpc":"2.0", "id":message["id"], "result":null }));
            },
            Some("window/workDoneProgress/create") if self.ack_progress => {
                self.send(json!({ "jsonrpc":"2.0", "id":message["id"], "result":null }));
            },
            Some("workspace/configuration") => {
                let result: Vec<Value> = message["params"]["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| {
                        item["section"]
                            .as_str()
                            .and_then(|section| self.configuration.get(section))
                            .cloned()
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                self.send(json!({ "jsonrpc":"2.0", "id":message["id"], "result":result }));
            },
            Some("textDocument/publishDiagnostics") => {
                self.diagnostics.push(message["params"].clone())
            },
            _ => {},
        }
        Ok(message)
    }
}

fn oak_command() -> Command {
    let binary =
        std::env::var_os("OAK_TEST_BINARY").unwrap_or_else(|| env!("CARGO_BIN_EXE_oak").into());
    let mut command = Command::new(binary);
    command
        .arg("language-server")
        .env(WAITER_TIMEOUT_VAR, TEST_WAITER_TIMEOUT_MS);
    command
}

impl Drop for Server {
    fn drop(&mut self) {
        // `kill()` succeeds on a child that already exited, so an error here
        // means the server may outlive the test.
        if let Err(err) = self.child.kill() {
            eprintln!("Failed to kill the language server: {err}");
        }
        if let Err(err) = self.child.wait() {
            eprintln!("Failed to wait for the language server: {err}");
        }
        let mut log = Vec::new();
        match self
            .stderr
            .rewind()
            .and_then(|()| self.stderr.read_to_end(&mut log))
        {
            Ok(_) if !log.is_empty() => eprint!("{}", String::from_utf8_lossy(&log)),
            Ok(_) => {},
            Err(err) => eprintln!("Failed to read the language server's stderr: {err:?}"),
        }
    }
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    Some(serde_json::from_slice(&body).unwrap())
}

#[test]
fn test_stdio_without_r() {
    let dir = tempfile::tempdir().unwrap();
    let r_home = tempfile::tempdir().unwrap();
    let r_started = r_home.path().join("started");
    write_stub_r(r_home.path(), &r_started);
    let mut server = Server::start_without_r(dir.path(), r_home.path());
    let init = server.request(
        "initialize",
        json!({ "processId": null, "capabilities": {} }),
    );
    assert_eq!(
        init["serverInfo"],
        json!({"name":"oak", "version":env!("CARGO_PKG_VERSION")})
    );
    let capabilities = init["capabilities"].as_object().unwrap();
    assert_eq!(capabilities["definitionProvider"], true);
    assert_eq!(capabilities["workspaceSymbolProvider"], true);
    assert!(!capabilities.contains_key("documentOnTypeFormattingProvider"));
    server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
    let uri = url::Url::from_file_path(dir.path().join("script.R"))
        .unwrap()
        .to_string();
    let doc = json!({"uri":uri});
    server.send(json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{
        "uri":uri,"version":1,"languageId":"r","text":"oak_local <- 1\noak_local\nunknown_name\n\nfold_me <- function(x) {\n  x\n}\nfold_me(1)\n"
    }}}));
    let position = json!({"textDocument":doc, "position":{"line":1,"character":3}});
    let definition = server.request("textDocument/definition", position.clone());
    assert_eq!(definition[0]["targetUri"], uri);
    assert_eq!(
        definition[0]["targetSelectionRange"]["start"],
        json!({"line":0,"character":0})
    );
    let symbols = server.request("textDocument/documentSymbol", json!({"textDocument": doc}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "fold_me")
    );
    let folds = server.request("textDocument/foldingRange", json!({"textDocument": doc}));
    assert!(
        folds
            .as_array()
            .unwrap()
            .iter()
            .any(|range| range["startLine"] == 4)
    );
    let mut references = position.clone();
    references["context"] = json!({"includeDeclaration": false});
    let references = server.request("textDocument/references", references);
    assert_eq!(references.as_array().unwrap().len(), 1);
    assert_eq!(references[0]["uri"], uri);
    let mut rename = position.clone();
    rename["newName"] = json!("renamed");
    let rename = server.request("textDocument/rename", rename);
    let edits = rename["changes"][&uri].as_array().unwrap();
    assert_eq!(edits.len(), 2);
    assert!(edits.iter().all(|edit| edit["newText"] == "renamed"));
    // A user binding has no help, so hover shows its inferred type.
    assert_eq!(
        server.request("textDocument/hover", position.clone()),
        json!({"contents": {"kind": "markdown", "value": "``` r\n1\n```\n"}})
    );
    let call = json!({"textDocument":doc, "position":{"line":7,"character":2}});
    assert_eq!(
        server.request("textDocument/hover", call),
        json!({"contents":{"kind":"markdown","value":"``` r\nfold_me(x)\n```\n"}})
    );
    assert_eq!(
        server.request("textDocument/signatureHelp", position.clone()),
        Value::Null
    );
    let completion = server.request("textDocument/completion", position);
    assert_eq!(completion["isIncomplete"], true);
    assert!(
        completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "oak_local")
    );

    server.send(
        json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{
            "textDocument":{"uri":uri,"version":2},"contentChanges":[{"text":"unknown_name\n1 }\n"}]
        }}),
    );
    let diagnostics = server.wait_for_diagnostics(&uri, 2);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        json!({"line":1,"character":2})
    );

    // Diagnostics are syntax-only while library resolution is pending, so the
    // checks below would pass even if Oak had started R. Wait for resolution
    // to settle: completions are incomplete while it's pending, and a
    // namespace completion for an unknown package has no other reason to be.
    let settle_uri = url::Url::from_file_path(dir.path().join("settle.R"))
        .unwrap()
        .to_string();
    server.send(
        json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{
            "uri":settle_uri,"version":1,"languageId":"r","text":"nopkg::\n"
        }}}),
    );
    let namespace = json!({"textDocument":{"uri":settle_uri}, "position":{"line":0,"character":7}});
    let deadline = Instant::now() + Duration::from_secs(15);
    while server.request("textDocument/completion", namespace.clone())["isIncomplete"] != false {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!r_started.exists());

    // With R disabled, unknown names aren't checked and no diagnostic asks
    // the user to install R.
    server.send(
        json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{
            "textDocument":{"uri":uri,"version":3},"contentChanges":[{"text":"unknown_name\n"}]
        }}),
    );
    assert_eq!(server.wait_for_diagnostics(&uri, 3), Vec::<Value>::new());

    // Single-file buffers are outside workspace roots and must not appear.
    // Poll until the folder scan has added the workspace file to the database.
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("ws.R"),
        "ws_fn <- function() 1\nws_var <- 2\n",
    )
    .unwrap();
    let workspace_uri = url::Url::from_file_path(workspace.path())
        .unwrap()
        .to_string();
    // Use the server's URI format for unopened files. `Url` encodes a Windows
    // drive colon differently.
    let ws_uri = Uri::from_file_path(workspace.path().join("ws.R"))
        .unwrap()
        .to_string();
    server.send(
        json!({"jsonrpc":"2.0", "method":"workspace/didChangeWorkspaceFolders", "params":{
            "event":{"added":[{"uri":workspace_uri, "name":"ws"}], "removed":[]}
        }}),
    );
    let query = json!({"query":""});
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut symbols = server.request("workspace/symbol", query.clone());
    while symbols == json!([]) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
        symbols = server.request("workspace/symbol", query.clone());
    }
    assert_eq!(
        symbols,
        json!([
            {"name":"ws_fn", "kind":12, "location":{"uri":ws_uri, "range":{
                "start":{"line":0,"character":0}, "end":{"line":0,"character":5}
            }}},
            {"name":"ws_var", "kind":13, "location":{"uri":ws_uri, "range":{
                "start":{"line":1,"character":0}, "end":{"line":1,"character":6}
            }}},
        ])
    );
    assert!(!r_started.exists());

    assert_eq!(server.request("shutdown", Value::Null), Value::Null);
    server.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert!(server.child.wait().unwrap().success());
    // Drain what the server sent before exiting, in case a later publish for
    // the clean version brought a diagnostic.
    while server.try_receive(Duration::from_secs(1)).is_ok() {}
    assert!(
        server
            .diagnostics
            .iter()
            .filter(|params| params["uri"] == uri && params["version"] == 3)
            .all(|params| params["diagnostics"] == json!([]))
    );
}

/// A panic in the LSP service makes `oak` exit with the panic status (101)
/// while the client still holds stdin open. The stdin read can't be
/// cancelled, so the runtime must not wait for it on the way out.
#[test]
fn test_stdio_service_panic_exits_with_panic_status() {
    let dir = tempfile::tempdir().unwrap();
    let r_home = tempfile::tempdir().unwrap();
    let mut server = Server::start_without_r(dir.path(), r_home.path());
    server.request(
        "initialize",
        json!({ "processId": null, "capabilities": {} }),
    );
    server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
    server.send(json!({"jsonrpc":"2.0", "method":"ark/testPanicService", "params":null}));
    let report = server.wait_message(Duration::from_secs(15), |message| {
        message["method"] == "window/showMessageRequest"
    });
    server.send(json!({"jsonrpc":"2.0", "id":report["id"], "result":null}));

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(101));
}

/// Write an R executable under `r_home` where discovery through `R_HOME`
/// finds it, which creates `started` when run and prints nothing.
fn write_stub_r(r_home: &Path, started: &Path) {
    let bin = r_home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let r = bin.join("R");
        std::fs::write(&r, format!("#!/bin/sh\n: > '{}'\n", started.display())).unwrap();
        std::fs::set_permissions(&r, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // `r_executable()` accepts `bin/R.bat` on Windows, as rig installs it.
    #[cfg(windows)]
    std::fs::write(
        bin.join("R.bat"),
        format!("@echo off\r\ntype nul > \"{}\"\r\n", started.display()),
    )
    .unwrap();
}

/// Setting `diagnostics.enabled` to `false` in the `oak` response to
/// `workspace/configuration` clears published diagnostics.
#[test]
fn test_stdio_pulled_diagnostics_setting() {
    let dir = tempfile::tempdir().unwrap();
    let r_home = tempfile::tempdir().unwrap();
    let mut server = Server::start_without_r(dir.path(), r_home.path());
    server.request(
        "initialize",
        json!({ "processId": null, "capabilities": {"workspace": {"configuration": true}} }),
    );
    server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
    let pull = |message: &Value| message["method"] == "workspace/configuration";
    server.wait_message(Duration::from_secs(15), pull);

    let uri = url::Url::from_file_path(dir.path().join("script.R"))
        .unwrap()
        .to_string();
    server.send(
        json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{
            "uri":uri,"version":1,"languageId":"r","text":"1 }\n"
        }}}),
    );
    assert_eq!(server.wait_for_diagnostics(&uri, 1).len(), 1);

    // The server sends an empty diagnostic set only to clear published diagnostics.
    // The initial nonempty set lets the test observe that notification.
    // Zed's extension wraps the user's settings
    // `{ "diagnostics": { "enabled": false } }` under `oak`.
    server.configuration = json!({"oak": {"diagnostics": {"enabled": false}}});
    server.send(json!({"jsonrpc":"2.0", "method":"workspace/didChangeConfiguration", "params":{"settings":null}}));
    server.wait_message(Duration::from_secs(15), pull);
    // A refresh can still publish diagnostics before the new setting takes
    // effect. Wait for the empty set that clears them.
    let cleared = server.wait_message(Duration::from_secs(15), |message| {
        message["method"] == "textDocument/publishDiagnostics" &&
            message["params"]["uri"] == uri &&
            message["params"]["diagnostics"] == json!([])
    });
    assert_eq!(cleared["params"]["version"], 1);
}

/// Real-R stdio tests. Unix-only because the cache is isolated through
/// `XDG_CACHE_HOME`, which `etcetera`'s Windows strategy ignores.
#[cfg(unix)]
mod with_r {
    use std::path::PathBuf;
    use std::time::Instant;

    use oak_lsp::tests::utils::DescriptionWriter;
    use tempfile::TempDir;
    use tower_lsp_server::ls_types::CompletionItemKind;

    use super::*;

    mod workspace_help;

    const SCRIPT: &str = "fixpkg::fixture_fun()\nmean(1)\noakmissingfixture::foo\n";

    /// Oak started with a real R resolves the project's library through its
    /// `.Rprofile`, and the client's `oak.sourceFetching.enabled` decides
    /// whether the installed package's sources are recovered.
    ///
    /// The fixture package is installed from a local directory with
    /// `--with-keep.source`, so recovery goes through `srcref` and needs no
    /// network.
    #[test]
    fn test_stdio_with_r_fetching_sources() {
        let mut session = Session::start(true);

        let definition = session.wait_for_settled_definition();
        let target = definition[0]["targetUri"].as_str().unwrap();
        let target = url::Url::parse(target).unwrap().to_file_path().unwrap();
        assert!(target.starts_with(session.cache_home.path()));
        assert_eq!(target.file_name().unwrap(), "fixture.R");

        session.shutdown();
    }

    /// With source fetching off, the package is still discovered and its
    /// exports complete, but no sources reach the cache. The shared scheduler
    /// tests assert zero dispatch directly; an empty cache is what the binary
    /// can show.
    #[test]
    fn test_stdio_with_r_without_source_fetching() {
        let mut session = Session::start(false);

        let definition = session.wait_for_settled_definition();
        assert_eq!(definition, Value::Null);
        // The missing package confirms library diagnostics ran for this document.
        session.wait_for_messages(1, &["Package 'oakmissingfixture' is not installed."]);
        assert_eq!(
            cached_r_files(session.cache_home.path()),
            Vec::<PathBuf>::new()
        );

        session.shutdown();
    }

    #[test]
    fn test_stdio_package_name_completion() {
        let mut session = Session::start(false);
        session.wait_for_settled_definition();
        session.change(2, "requireNamespace(\"fix\")\n");
        let position =
            json!({"textDocument": {"uri": session.uri}, "position": {"line": 0, "character": 21}});
        let completion = session.server.request("textDocument/completion", position);
        let items = completion["items"].as_array().unwrap();
        assert!(items.iter().any(|item| item["label"] == "fixpkg"));
        assert!(
            items
                .iter()
                .all(|item| item["kind"] == json!(CompletionItemKind::MODULE))
        );
        session.shutdown();
    }

    #[test]
    fn test_stdio_incomplete_attach_clears_only_unknown_name() {
        let original = "unknown_name\n1 == NA\n";
        let unknown = "No symbol named 'unknown_name' in scope.";
        let comparison = "Consider using `is.na()` to check `NA` values.";
        let mut session = Session::start_with(false, original, |_, library| {
            // Oak can discover this package, but R can't load it to enumerate
            // the names matched by its export pattern.
            let package = library.join("oakpatternfixture");
            DescriptionWriter::new()
                .package("oakpatternfixture")
                .version("1.0.0")
                .write_installed(&package);
            std::fs::write(package.join("NAMESPACE"), "exportPattern('^x')\n").unwrap();
        });
        session.wait_for_messages(1, &[unknown, comparison]);
        session.change(2, &format!("{original}library(oakpatternfixture)\n"));
        session.wait_for_messages(2, &[comparison]);
        session.change(3, original);
        session.wait_for_messages(3, &[unknown, comparison]);
        session.shutdown();
    }

    #[test]
    fn test_stdio_installed_help_two_builds() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (a, root_a) = help_project(dir.path(), &r, "a", "1.0.0");
        let (b, root_b) = help_project(dir.path(), &r, "b", "2.0.0");
        let mut server = backend.start(true);
        initialize_help(&mut server, &[root_a.clone(), root_b.clone()]);
        open_help(
            &mut server,
            &a,
            "fixpkg::fixture_fun(1)\nbefore <- function() 1\n",
        );
        open_help(&mut server, &b, "fixpkg::fixture_fun(1)\n");
        let item_a = wait_for_help_item(&mut server, &a);
        let item_b = wait_for_help_item(&mut server, &b);

        let a_hover = server.send_request("textDocument/hover", help_position(&a, 10));
        backend.wait_for_start(&mut server, "a");
        let cancelled = server.send_request("textDocument/hover", help_position(&a, 10));
        let resolve = server.send_request("completionItem/resolve", item_a);
        let signature = server.send_request("textDocument/signatureHelp", help_position(&a, 20));
        let sig = server.response(signature, Duration::from_secs(2));
        assert_eq!(
            sig["result"]["signatures"][0]["label"],
            "fixpkg::fixture_fun(x)"
        );
        assert_eq!(
            sig["result"]["signatures"][0]["parameters"][0].get("documentation"),
            None
        );
        server
            .send(json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":{"id":cancelled}}));
        assert_eq!(
            server.response(cancelled, Duration::from_secs(2))["error"]["code"],
            -32800
        );

        let b_hover = server.send_request("textDocument/hover", help_position(&b, 10));
        backend.wait_for_start(&mut server, "b");
        server.send(
            json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{
                "textDocument":{"uri":a,"version":2},
                "contentChanges":[{"text":"fixpkg::fixture_alt(1)\nafter <- function() 1\n"}]
            }}),
        );
        let symbols = server.send_request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":a}}),
        );
        let symbols = server.response(symbols, Duration::from_secs(2));
        assert_eq!(symbols["result"][0]["name"], "after");
        assert!(!server.inbox.iter().any(|message| {
            message.get("method").is_none() &&
                [a_hover, b_hover, resolve]
                    .iter()
                    .any(|id| message["id"] == *id)
        }));

        let token_a = progress_token(&mut server, "begin", None);
        let token_b = progress_token(&mut server, "begin", None);
        assert_ne!(token_a, token_b);
        backend.release("a");
        backend.release("b");
        let deadline = R_WAIT;
        assert_help(
            &server.response(a_hover, deadline)["result"]["contents"],
            "a: fixture_alt",
        );
        assert_help(
            &server.response(b_hover, deadline)["result"]["contents"],
            "b: fixture_fun",
        );
        assert_help(
            &server.response(resolve, deadline)["result"]["documentation"],
            "a: fixture_fun",
        );
        progress_token(&mut server, "end", Some(&token_a));
        progress_token(&mut server, "end", Some(&token_b));
        assert_help(
            &server.request("completionItem/resolve", item_b.clone())["documentation"],
            "b: fixture_fun",
        );
        let warm = server.request("textDocument/signatureHelp", help_position(&b, 20));
        assert_help(
            &warm["signatures"][0]["parameters"][0]["documentation"],
            "Input for b.",
        );
        // The client may resolve an old item before library-watch events catch
        // up with an in-place package replacement.
        let description = dir.path().join("library-b/fixpkg/DESCRIPTION");
        let upgraded = std::fs::read_to_string(&description)
            .unwrap()
            .replace("Version: 2.0.0", "Version: 2.1.0");
        std::fs::write(description, upgraded).unwrap();
        assert_eq!(
            server.request("completionItem/resolve", item_b.clone()),
            item_b
        );
        assert_eq!(backend.starts("a"), 1);
        assert_eq!(backend.starts("b"), 1);
        stop_help(server);

        // Restart with a fresh in-memory scheduler but the same disk cache.
        let mut server = backend.start(false);
        initialize_help(&mut server, &[root_a, root_b]);
        open_help(&mut server, &a, "fixpkg::fixture_fun(1)\n");
        wait_for_help_item(&mut server, &a);
        assert_help(
            &server.request("textDocument/hover", help_position(&a, 10))["contents"],
            "a: fixture_fun",
        );
        stop_help(server);
        assert_eq!(backend.starts("a"), 1);
    }

    #[test]
    fn test_stdio_help_render_failure_ends_progress_and_retries() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (a, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let mut server = backend.start(true);
        initialize_help(&mut server, &[root]);
        open_help(&mut server, &a, "fixpkg::fixture_fun(1)\n");
        let item = wait_for_help_item(&mut server, &a);
        let resolve = server.send_request("completionItem/resolve", item.clone());
        backend.wait_for_start(&mut server, "a");
        let token = progress_token(&mut server, "begin", None);
        std::fs::write(dir.path().join("fail-a"), "").unwrap();
        backend.release("a");
        assert_eq!(server.response(resolve, R_WAIT)["result"], item);
        progress_token(&mut server, "end", Some(&token));
        assert_eq!(backend.starts("a"), 1);

        thread::sleep(Duration::from_millis(1100));
        let hover = server.request("textDocument/hover", help_position(&a, 10));
        assert_eq!(
            hover["contents"]["value"],
            "``` r\nfixpkg::fixture_fun(x)\n```\n"
        );
        assert_eq!(backend.starts("a"), 2);
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_retry_budget_is_per_installation_of_same_build() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (a, root_a) = help_project(dir.path(), &r, "a", "1.0.0");
        let (b, root_b) = help_project(dir.path(), &r, "b", "1.0.0");
        let desc = |label| {
            dir.path()
                .join(format!("library-{label}/fixpkg/DESCRIPTION"))
        };
        std::fs::copy(desc("a"), desc("b")).unwrap();
        std::fs::write(dir.path().join("fail-a"), "").unwrap();
        backend.release("a");

        let mut server = backend.start(true);
        initialize_help_with_progress(&mut server, &[root_a, root_b], false);
        for uri in [&a, &b] {
            open_help(&mut server, uri, "fixpkg::fixture_fun(1)\n");
            wait_for_help_item(&mut server, uri);
        }
        let hover = |server: &mut Server, uri: &str| {
            server.request("textDocument/hover", help_position(uri, 10))
        };
        for attempts in [1, 2, 2] {
            let reply = hover(&mut server, &a);
            assert_eq!(
                reply["contents"]["value"],
                "``` r\nfixpkg::fixture_fun(x)\n```\n"
            );
            assert_eq!(backend.starts("a"), attempts);
            if attempts == 1 {
                thread::sleep(Duration::from_millis(1100));
            }
        }
        let from_b = server.send_request("textDocument/hover", help_position(&b, 10));
        backend.wait_for_start(&mut server, "b");
        let from_a = server.send_request("textDocument/hover", help_position(&a, 10));
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":a}}),
        );
        backend.release("b");
        for request in [from_a, from_b] {
            assert_help(
                &server.response(request, R_WAIT)["result"]["contents"],
                "b: fixture_fun",
            );
        }
        assert_help(&hover(&mut server, &a)["contents"], "b: fixture_fun");
        assert_eq!(backend.starts("a"), 2);
        assert_eq!(backend.starts("b"), 1);
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_prefetch_after_library_resolution_without_help_requests() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (uri, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let project = dir.path().join("project-a");
        let profile = project.join(".Rprofile");
        let libs = std::fs::read_to_string(&profile).unwrap();
        std::fs::write(
            profile,
            format!(
                "writeLines('ready', 'resolving')\n\
                 for (i in seq_len(400L)) {{\n\
                     if (file.exists('resolve')) break\n\
                     Sys.sleep(0.025)\n\
                 }}\n\
                 stopifnot(file.exists('resolve'))\n{libs}"
            ),
        )
        .unwrap();
        let mut server = backend.start(true);
        initialize_help(&mut server, &[root]);
        open_help(&mut server, &uri, "library(fixpkg)\n");

        // The server processes the open while R is still discovering libraries.
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !project.join("resolving").exists() {
            assert!(
                Instant::now() < deadline,
                "Library resolution did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(backend.starts("a"), 0);
        std::fs::write(project.join("resolve"), "").unwrap();

        backend.wait_for_start(&mut server, "a");
        let token = progress_token(&mut server, "begin", None);
        backend.release("a");
        progress_token(&mut server, "end", Some(&token));
        assert_eq!(backend.starts("a"), 1);
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_waiter_timeout_and_gated_shutdown() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (a, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let mut server = backend.start_with_default_waiter();
        initialize_help(&mut server, &[root]);
        open_help(&mut server, &a, "fixpkg::fixture_fun(1)\nlibrary(fixpkg)\n");
        // The attachment starts prefetch without any help request.
        backend.wait_for_start(&mut server, "a");
        wait_for_help_item(&mut server, &a);
        let hover = server.send_request("textDocument/hover", help_position(&a, 10));
        let timed_out = server.response(hover, Duration::from_secs(8));
        assert_eq!(
            timed_out["result"]["contents"]["value"],
            "``` r\nfixpkg::fixture_fun(x)\n```\n"
        );
        assert_eq!(backend.starts("a"), 1);
        let [leader, descendant] = backend.render_pids("a");
        assert!(process_exists(leader));
        assert!(process_exists(descendant));
        assert_eq!(backend.staging_count(), 1);

        let shutdown = server.send_request("shutdown", Value::Null);
        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(
            server.response(shutdown, Duration::from_secs(2))["result"],
            Value::Null
        );
        wait_for_render_cleanup(&backend, [leader, descendant], deadline);
        assert!(server.child.try_wait().unwrap().is_none());
        assert_eq!(backend.starts("a"), 1);
        assert!(!dir.path().join("release-a").exists());
        server.send(json!({"jsonrpc":"2.0", "method":"exit"}));
        wait_for_server_exit(&mut server, Instant::now() + Duration::from_secs(2));
    }

    #[test]
    fn test_stdio_help_eof_cancels_gated_render_with_unanswered_progress_request() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (uri, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let mut server = backend.start(true);
        server.ack_progress = false;
        initialize_help(&mut server, &[root]);
        open_help(&mut server, &uri, "fixpkg::fixture_fun(1)\n");
        wait_for_help_item(&mut server, &uri);
        let hover = server.send_request("textDocument/hover", help_position(&uri, 10));
        backend.wait_for_start(&mut server, "a");
        server.wait_message(Duration::from_secs(2), |message| {
            message["method"] == "window/workDoneProgress/create"
        });
        let pids = backend.render_pids("a");
        let deadline = Instant::now() + Duration::from_secs(2);
        drop(server.stdin.take());
        assert_eq!(
            server.response(hover, Duration::from_secs(2))["error"]["code"],
            -32800
        );
        wait_for_render_cleanup(&backend, pids, deadline);
        wait_for_server_exit(&mut server, deadline);
        assert!(!dir.path().join("release-a").exists());
    }

    #[test]
    fn test_stdio_help_shutdown_during_publication_lock_contention() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (uri, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let start = || {
            let mut server = backend.start(true);
            initialize_help_with_progress(&mut server, std::slice::from_ref(&root), false);
            open_help(&mut server, &uri, "fixpkg::fixture_fun(1)\n");
            wait_for_help_item(&mut server, &uri);
            server
        };
        let mut seed = start();
        backend.release("a");
        assert_help(
            &seed.request("textDocument/hover", help_position(&uri, 10))["contents"],
            "a: fixture_fun",
        );
        let cache_root = dir.path().join("cache/oak/help/v2");
        let entry = std::fs::read_dir(&cache_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.join(".complete").is_file())
            .unwrap();
        let lock = File::options()
            .read(true)
            .write(true)
            .open(entry.join(".lock"))
            .unwrap();
        lock.lock().unwrap();
        std::fs::remove_file(entry.join(".complete")).unwrap();
        std::fs::remove_file(dir.path().join("release-a")).unwrap();
        std::fs::remove_file(dir.path().join("starts-a")).unwrap();

        let mut server = start();
        let hover = server.send_request("textDocument/hover", help_position(&uri, 10));
        backend.wait_for_start(&mut server, "a");
        let [leader, _] = backend.render_pids("a");
        backend.release("a");
        let deadline = Instant::now() + R_WAIT;
        while process_exists(leader) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while let Ok(message) =
            server.try_receive(deadline.saturating_duration_since(Instant::now()))
        {
            assert_ne!(message["id"], hover);
            server.inbox.push(message);
            assert!(Instant::now() < deadline);
        }
        assert_eq!(backend.staging_count(), 1);
        assert!(!entry.join(".complete").exists());

        let deadline = Instant::now() + R_WAIT;
        let shutdown = server.send_request("shutdown", Value::Null);
        assert_eq!(server.response(shutdown, R_WAIT)["result"], Value::Null);
        while backend.staging_count() != 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        server.send(json!({"jsonrpc":"2.0", "method":"exit"}));
        wait_for_server_exit(&mut server, deadline);
        assert!(!entry.join(".complete").exists());
        drop(lock);
        stop_help(seed);
    }

    fn wait_for_server_exit(server: &mut Server, deadline: Instant) {
        while Instant::now() < deadline {
            if let Some(status) = server.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("Language server did not exit");
    }

    fn wait_for_render_cleanup(
        backend: &GatedR,
        [leader, descendant]: [u32; 2],
        deadline: Instant,
    ) {
        while process_exists(leader) || process_exists(descendant) || backend.staging_count() != 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn process_exists(pid: u32) -> bool {
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .unwrap();
        output.status.success() &&
            !String::from_utf8_lossy(&output.stdout)
                .trim_start()
                .starts_with('Z')
    }

    #[test]
    fn test_stdio_help_progress_without_acknowledgement() {
        test_progress(true);
    }

    #[test]
    fn test_stdio_help_progress_without_capability() {
        test_progress(false);
    }

    fn test_progress(capability: bool) {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let (uri, root) = help_project(dir.path(), &r, "a", "1.0.0");
        let mut server = backend.start(true);
        server.ack_progress = false;
        initialize_help_with_progress(&mut server, &[root], capability);
        open_help(&mut server, &uri, "fixpkg::fixture_fun(1)\n");
        wait_for_help_item(&mut server, &uri);
        let hover = server.send_request("textDocument/hover", help_position(&uri, 10));
        backend.wait_for_start(&mut server, "a");
        if capability {
            server.wait_message(Duration::from_secs(2), |message| {
                message["method"] == "window/workDoneProgress/create"
            });
        }
        let deadline = Instant::now() + Duration::from_millis(2700);
        while Instant::now() < deadline {
            if let Ok(message) =
                server.try_receive(deadline.saturating_duration_since(Instant::now()))
            {
                server.inbox.push(message);
            }
        }
        backend.release("a");
        assert_help(
            &server.response(hover, R_WAIT)["result"]["contents"],
            "a: fixture_fun",
        );
        assert!(!server.inbox.iter().any(|message| {
            message["method"] == "$/progress" ||
                (!capability && message["method"] == "window/workDoneProgress/create")
        }));
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_withdraws_cancelled_queued_demand() {
        test_queued_waiter(false);
    }

    #[test]
    fn test_stdio_help_withdraws_expired_queued_demand() {
        test_queued_waiter(true);
    }

    fn test_queued_waiter(expire: bool) {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let [(a, root_a), (b, root_b), (c, root_c), (d, root_d)] = [
            ("a", "1.0.0"),
            ("b", "2.0.0"),
            ("c", "3.0.0"),
            ("d", "4.0.0"),
        ]
        .map(|(label, version)| help_project(dir.path(), &r, label, version));
        let mut server = match expire {
            true => backend.start_with_default_waiter(),
            false => backend.start(true),
        };
        initialize_help_with_progress(&mut server, &[root_a, root_b, root_c, root_d], false);
        for uri in [&a, &b, &c, &d] {
            open_help(&mut server, uri, "fixpkg::fixture_fun(1)\n");
            wait_for_help_item(&mut server, uri);
        }
        for (uri, label) in [(&a, "a"), (&b, "b")] {
            server.send_request("textDocument/hover", help_position(uri, 10));
            backend.wait_for_start(&mut server, label);
        }
        let queued = server.send_request("textDocument/hover", help_position(&c, 10));
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":c}}),
        );
        if expire {
            let fallback = server.response(queued, Duration::from_secs(7));
            assert_eq!(
                fallback["result"]["contents"]["value"],
                "``` r\nfixpkg::fixture_fun(x)\n```\n"
            );
        } else {
            server
                .send(json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":{"id":queued}}));
            assert_eq!(
                server.response(queued, Duration::from_secs(2))["error"]["code"],
                -32800
            );
        }
        server.send_request("textDocument/hover", help_position(&d, 10));
        backend.release("a");
        // The next slot must go to d; c would keep it gated if it got admitted.
        backend.wait_for_start(&mut server, "d");
        assert_eq!(backend.starts("c"), 0);
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_rechecks_queued_hover_package_after_edit() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let [(a, root_a), (b, root_b), (c, root_c)] =
            [("a", "1.0.0"), ("b", "2.0.0"), ("c", "3.0.0")]
                .map(|(label, version)| help_project(dir.path(), &r, label, version));
        install_help_package(&r, &dir.path().join("library-c"), "c", "otherp", "1.0.0");
        let mut server = backend.start(true);
        initialize_help_with_progress(&mut server, &[root_a, root_b, root_c], false);
        for uri in [&a, &b, &c] {
            open_help(&mut server, uri, "fixpkg::fixture_fun(1)\n");
            wait_for_help_item(&mut server, uri);
        }
        // Make the replacement function's formals available before starting
        // the queued hover's deadline. This probe neither attaches the package
        // nor requests help for it.
        let probe = url::Url::from_file_path(dir.path().join("project-c/probe.R"))
            .unwrap()
            .to_string();
        open_help(&mut server, &probe, "otherp::fixture_fun(1)\n");
        let sources_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let definition = server.request("textDocument/definition", help_position(&probe, 10));
            if definition.get(0).is_some() {
                break;
            }
            assert!(
                Instant::now() < sources_deadline,
                "Replacement sources did not arrive"
            );
            thread::sleep(Duration::from_millis(25));
        }
        for (uri, label) in [(&a, "a"), (&b, "b")] {
            server.send_request("textDocument/hover", help_position(uri, 10));
            backend.wait_for_start(&mut server, label);
        }
        // Shorter than the waiter's timeout, so the reply is the recheck's.
        let deadline = Instant::now() + R_WAIT;
        let queued = server.send_request("textDocument/hover", help_position(&c, 10));
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":c}}),
        );
        server.send(
            json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{
                "textDocument":{"uri":c,"version":2},
                "contentChanges":[{"text":"otherp::fixture_fun(1)\n"}]
            }}),
        );
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":c}}),
        );
        assert_eq!(backend.starts("c"), 0);
        assert_eq!(backend.staging_count(), 2);
        backend.release("a");

        let fallback = server.response(queued, deadline.saturating_duration_since(Instant::now()));
        assert!(Instant::now() < deadline);
        assert_eq!(
            fallback["result"]["contents"]["value"],
            "``` r\notherp::fixture_fun(x)\n```\n"
        );
        assert_eq!(backend.starts("c"), 0);
        assert_eq!(backend.staging_count(), 1);
        stop_help(server);
    }

    #[test]
    fn test_stdio_help_rechecks_origin_even_when_another_workspace_retains_build() {
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let backend = GatedR::new(dir.path(), &r);
        let [(a, root_a), (b, root_b), (c, root_c)] =
            [("a", "1.0.0"), ("b", "2.0.0"), ("c", "3.0.0")]
                .map(|(label, version)| help_project(dir.path(), &r, label, version));
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::copy(
            dir.path().join("project-c/.Rprofile"),
            shared.join(".Rprofile"),
        )
        .unwrap();
        let root_shared = url::Url::from_directory_path(&shared).unwrap().to_string();
        let shared_uri = url::Url::from_file_path(shared.join("script.R"))
            .unwrap()
            .to_string();
        let roots = [root_a, root_b, root_c, root_shared];
        let mut server = backend.start(true);
        initialize_help_with_progress(&mut server, &roots, false);
        for uri in [&a, &b, &c, &shared_uri] {
            open_help(&mut server, uri, "fixpkg::fixture_fun(1)\n");
            wait_for_help_item(&mut server, uri);
        }
        for (uri, label) in [(&a, "a"), (&b, "b")] {
            server.send_request("textDocument/hover", help_position(uri, 10));
            backend.wait_for_start(&mut server, label);
        }
        let queued = server.send_request("textDocument/hover", help_position(&c, 10));
        server.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":c}}),
        );
        let profile = dir.path().join("project-c/.Rprofile");
        std::fs::copy(dir.path().join("project-b/.Rprofile"), &profile).unwrap();
        let profile_uri = url::Url::from_file_path(profile).unwrap().to_string();
        server.send(
            json!({"jsonrpc":"2.0", "method":"workspace/didChangeWatchedFiles", "params":{
                "changes":[{"uri":profile_uri,"type":2}]
            }}),
        );
        wait_for_export(&mut server, &c, "only_b");
        wait_for_export(&mut server, &shared_uri, "only_c");

        backend.release("a");
        let fallback = server.response(queued, R_WAIT);
        assert_eq!(
            fallback["result"]["contents"]["value"],
            "``` r\nfixpkg::fixture_fun(x)\n```\n"
        );
        assert_eq!(backend.starts("c"), 0);
        server.send_request("textDocument/hover", help_position(&shared_uri, 10));
        backend.wait_for_start(&mut server, "c");
        stop_help(server);
    }

    fn wait_for_export(server: &mut Server, uri: &str, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let result = server.request("textDocument/completion", help_position(uri, 8));
            if result["isIncomplete"] == false &&
                result["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["label"] == label)
            {
                return;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn assert_help(doc: &Value, text: &str) {
        assert_eq!(doc["kind"], "markdown");
        let value = doc["value"].as_str().unwrap();
        assert!(value.contains(text), "Expected {text:?} in help: {value:?}");
    }

    #[track_caller]
    fn progress_token(server: &mut Server, kind: &str, token: Option<&Value>) -> Value {
        // Ending progress can require a real R render after the gate opens.
        let timeout = if kind == "end" {
            R_WAIT
        } else {
            Duration::from_secs(2)
        };
        server.wait_message(timeout, |message| {
            message["method"] == "$/progress" &&
                message["params"]["value"]["kind"] == kind &&
                token.is_none_or(|token| message["params"]["token"] == *token)
        })["params"]["token"]
            .clone()
    }

    fn help_position(uri: &str, character: u32) -> Value {
        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":character}})
    }

    fn initialize_help(server: &mut Server, roots: &[String]) {
        initialize_help_with_progress(server, roots, true);
    }

    fn initialize_help_with_progress(server: &mut Server, roots: &[String], work_done: bool) {
        let folders: Vec<_> = roots
            .iter()
            .map(|uri| json!({"uri":uri,"name":uri}))
            .collect();
        server.request(
            "initialize",
            json!({"processId":null,
                "capabilities":{"window":{"workDoneProgress":work_done}}, "workspaceFolders":folders
            }),
        );
        server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
    }

    fn open_help(server: &mut Server, uri: &str, text: &str) {
        server.send(
            json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{
                "textDocument":{"uri":uri, "version":1, "languageId":"r", "text":text}
            }}),
        );
    }

    fn stop_help(mut server: Server) {
        assert_eq!(server.request("shutdown", Value::Null), Value::Null);
        server.send(json!({"jsonrpc":"2.0", "method":"exit"}));
        assert!(server.child.wait().unwrap().success());
    }

    fn wait_for_help_item(server: &mut Server, uri: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let result = server.request("textDocument/completion", help_position(uri, 8));
            if result["isIncomplete"] == false &&
                let Some(item) = result["items"].as_array().unwrap().iter().find(|item| {
                    item["label"] == "fixture_fun" &&
                        item["data"]["Oak"].is_object() &&
                        item["kind"] == 3
                })
            {
                return item.clone();
            }
            assert!(
                Instant::now() < deadline,
                "Completion did not settle: {result}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn help_project(dir: &Path, r: &Path, label: &str, version: &str) -> (String, String) {
        let project = dir.join(format!("project-{label}"));
        let library = dir.join(format!("library-{label}"));
        std::fs::create_dir(&library).unwrap();
        std::fs::create_dir(&project).unwrap();
        install_help_package(r, &library, label, "fixpkg", version);
        std::fs::write(
            project.join(".Rprofile"),
            format!(".libPaths(c(\"{}\", .libPaths()))\n", library.display()),
        )
        .unwrap();
        (
            url::Url::from_file_path(project.join("script.R"))
                .unwrap()
                .to_string(),
            url::Url::from_directory_path(project).unwrap().to_string(),
        )
    }

    fn install_help_package(r: &Path, library: &Path, label: &str, name: &str, version: &str) {
        let source = tempfile::tempdir().unwrap();
        let package = source.path().join(name);
        std::fs::create_dir_all(package.join("R")).unwrap();
        std::fs::create_dir_all(package.join("man")).unwrap();
        std::fs::write(package.join("DESCRIPTION"), format!("Package: {name}\nVersion: {version}\nTitle: Fixture\nDescription: Fixture.\nLicense: MIT\nAuthor: Oak\nMaintainer: Oak <oak@example.com>\n")).unwrap();
        std::fs::write(
            package.join("NAMESPACE"),
            format!("export(fixture_fun, fixture_alt, only_{label})\n"),
        )
        .unwrap();
        std::fs::write(
            package.join("R/fixture.R"),
            format!("fixture_fun <- function(x) x\nfixture_alt <- function(x) x\nonly_{label} <- function() NULL\n"),
        )
        .unwrap();
        for name in ["fixture_fun", "fixture_alt"] {
            std::fs::write(
                package.join(format!("man/{name}.Rd")),
                format!(
                    r"\name{{{name}}}
\alias{{{name}}}
\title{{{label}: {name}}}
\description{{Fixture.}}
\usage{{{name}(x)}}
\arguments{{\item{{x}}{{Input for {label}.}}}}
"
                ),
            )
            .unwrap();
        }
        let output = Command::new(r)
            .args(["CMD", "INSTALL", "--with-keep.source", "--no-test-load"])
            .arg(format!("--library={}", library.display()))
            .arg(&package)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    struct GatedR {
        real_r: PathBuf,
        wrapper: PathBuf,
        dir: PathBuf,
    }

    impl GatedR {
        fn new(dir: &Path, r: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let wrapper = dir.join("gated-r");
            std::fs::write(
                &wrapper,
                r#"#!/bin/sh
case "$PWD" in
    */.staging-*)
        for arg; do
            case "$arg" in
                */library-?/fixpkg|*/library-?/otherp)
                    label="${arg%/*}"
                    label="${label##*/library-}"
                    break ;;
            esac
        done
        [ -n "$label" ] || exit 2
        sleep 25 &
        descendant=$!
        printf '%s %s\n' "$$" "$descendant" > "$OAK_TEST_HELP_DIR/pids-$label"
        echo start >> "$OAK_TEST_HELP_DIR/starts-$label"
        elapsed=0
        while [ ! -f "$OAK_TEST_HELP_DIR/release-$label" ]; do
            [ "$elapsed" -lt 800 ] || exit 3
            elapsed=$((elapsed + 1))
            sleep 0.025
        done
        kill "$descendant"
        wait "$descendant" 2>/dev/null
        [ ! -f "$OAK_TEST_HELP_DIR/fail-$label" ] || exit 4
        ;;
esac
exec "$OAK_TEST_REAL_R" "$@"
"#,
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                real_r: r.to_owned(),
                wrapper,
                dir: dir.to_owned(),
            }
        }

        fn start(&self, enabled: bool) -> Server {
            Server::spawn(self.command(enabled))
        }

        /// Start with the server's default help waiter timeout, for tests of
        /// the timeout.
        fn start_with_default_waiter(&self) -> Server {
            let mut command = self.command(true);
            command.env_remove(WAITER_TIMEOUT_VAR);
            Server::spawn(command)
        }

        fn command(&self, enabled: bool) -> Command {
            let mut command = oak_command();
            command
                .arg("--r-executable")
                .arg(&self.wrapper)
                .env("XDG_CACHE_HOME", self.dir.join("cache"))
                .env("OAK_TEST_REAL_R", &self.real_r)
                .env("OAK_TEST_HELP_DIR", &self.dir)
                .env(
                    "OAK_HELP_RENDERING_ENABLED",
                    if enabled { "1" } else { "0" },
                )
                .env("OAK_SOURCE_FETCHING_ENABLED", "1")
                .current_dir(&self.dir);
            command
        }

        fn wait_for_start(&self, server: &mut Server, label: &str) {
            let deadline = Instant::now() + R_WAIT;
            while self.starts(label) == 0 {
                assert!(Instant::now() < deadline, "No help render for {label}");
                match server.try_receive(Duration::from_millis(25)) {
                    Ok(message) => server.inbox.push(message),
                    Err(mpsc::RecvTimeoutError::Timeout) => {},
                    Err(err) => panic!("Language server disconnected: {err}"),
                }
            }
        }

        fn starts(&self, label: &str) -> usize {
            std::fs::read_to_string(self.dir.join(format!("starts-{label}")))
                .map_or(0, |text| text.lines().count())
        }

        fn render_pids(&self, label: &str) -> [u32; 2] {
            std::fs::read_to_string(self.dir.join(format!("pids-{label}")))
                .unwrap()
                .split_whitespace()
                .map(|pid| pid.parse().unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        }

        fn staging_count(&self) -> usize {
            let help = self.dir.join("cache/oak/help/v2");
            std::fs::read_dir(help)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(".staging-"))
                .count()
        }

        fn release(&self, label: &str) {
            std::fs::write(self.dir.join(format!("release-{label}")), "").unwrap();
        }
    }

    impl Drop for GatedR {
        fn drop(&mut self) {
            // Don't strand the wrapper at the gate on an assertion failure.
            self.release("a");
            self.release("b");
            self.release("c");
            self.release("d");
        }
    }

    struct Session {
        server: Server,
        uri: String,
        cache_home: TempDir,
        _library: TempDir,
        _project: TempDir,
    }

    impl Session {
        fn start(source_fetching: bool) -> Self {
            Self::start_with(source_fetching, SCRIPT, install_fixture_package)
        }

        fn start_with(
            source_fetching: bool,
            text: &str,
            install: impl FnOnce(&Path, &Path),
        ) -> Self {
            // R is required rather than skipped when absent: CI installs it, and
            // a skip would hide a broken path from the client to R.
            let r = which::which("R").unwrap();
            let library = tempfile::tempdir().unwrap();
            install(&r, library.path());

            let project = tempfile::tempdir().unwrap();
            std::fs::write(
                project.path().join(".Rprofile"),
                format!(
                    ".libPaths(c(\"{library}\", .libPaths()))\n",
                    library = library.path().display()
                ),
            )
            .unwrap();
            let script = project.path().join("script.R");
            std::fs::write(&script, text).unwrap();

            let cache_home = tempfile::tempdir().unwrap();
            let mut server = Server::start_with_r(&r, project.path(), cache_home.path());

            let root = url::Url::from_directory_path(project.path())
                .unwrap()
                .to_string();
            server.request(
                "initialize",
                json!({
                    "processId": null,
                    "capabilities": {},
                    "workspaceFolders": [{"uri": root, "name": "project"}],
                    "initializationOptions": {"oak": {"sourceFetching": {"enabled": source_fetching}}},
                }),
            );
            server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));

            let uri = url::Url::from_file_path(&script).unwrap().to_string();
            server.send(
                json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{
                    "uri":uri, "version":1, "languageId":"r", "text":text
                }}}),
            );

            Self {
                server,
                uri,
                cache_home,
                _library: library,
                _project: project,
            }
        }

        fn change(&mut self, version: i32, text: &str) {
            self.server.send(json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{
                "textDocument":{"uri":self.uri,"version":version}, "contentChanges":[{"text":text}]
            }}));
        }

        fn wait_for_messages(&mut self, version: i32, expected: &[&str]) {
            loop {
                if self.server.diagnostics.iter().any(|params| {
                    params["uri"] == self.uri &&
                        params["version"] == version &&
                        params["diagnostics"].as_array().is_some_and(|items| {
                            items
                                .iter()
                                .map(|item| item["message"].as_str().unwrap())
                                .eq(expected.iter().copied())
                        })
                }) {
                    return;
                }
                self.server.receive();
            }
        }

        /// Poll `fixpkg::` completion until one reply both lists the fixture
        /// export and is complete, then return go-to-definition on
        /// `fixture_fun`.
        ///
        /// Requiring both in one reply rules out accepting an empty, complete
        /// answer before Oak has discovered the package. A complete answer
        /// means the package is settled: with fetching on, its sources have
        /// arrived or failed; with it off, no fetch is pending.
        fn wait_for_settled_definition(&mut self) -> Value {
            let doc = json!({"uri": self.uri});
            let after_colons =
                json!({"textDocument": doc, "position": {"line": 0, "character": 8}});
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let completion = self
                    .server
                    .request("textDocument/completion", after_colons.clone());
                let has_export = completion["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["label"] == "fixture_fun");
                if has_export && completion["isIncomplete"] == false {
                    break;
                }
                assert!(Instant::now() < deadline, "{completion}");
                thread::sleep(Duration::from_millis(200));
            }
            let on_name = json!({"textDocument": doc, "position": {"line": 0, "character": 10}});
            self.server.request("textDocument/definition", on_name)
        }

        fn shutdown(mut self) {
            assert_eq!(self.server.request("shutdown", Value::Null), Value::Null);
            self.server
                .send(json!({ "jsonrpc": "2.0", "method": "exit" }));
            assert!(self.server.child.wait().unwrap().success());
        }
    }

    /// Install a one-function package into `library` with its source
    /// references kept.
    fn install_fixture_package(r: &Path, library: &Path) {
        let source = tempfile::tempdir().unwrap();
        let package = source.path().join("fixpkg");
        std::fs::create_dir_all(package.join("R")).unwrap();
        std::fs::write(
            package.join("DESCRIPTION"),
            "Package: fixpkg\nVersion: 0.1.0\nTitle: Fixture\nDescription: Fixture.\nLicense: MIT\nAuthor: Oak\nMaintainer: Oak <oak@example.com>\n",
        )
        .unwrap();
        std::fs::write(package.join("NAMESPACE"), "export(fixture_fun)\n").unwrap();
        std::fs::write(
            package.join("R").join("fixture.R"),
            "fixture_fun <- function(x) {\n  x\n}\n",
        )
        .unwrap();

        let output = Command::new(r)
            .args(["CMD", "INSTALL", "--with-keep.source", "--no-test-load"])
            .arg(format!("--library={}", library.display()))
            .arg(&package)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Every `.R` file under `dir`, at any depth.
    fn cached_r_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return files;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(cached_r_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "R") {
                files.push(path);
            }
        }
        files
    }
}
