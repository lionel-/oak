use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;

/// An `oak language-server` process driven over its stdio, with LSP's
/// `Content-Length` framing.
struct Server {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<Value>,
    diagnostics: Vec<Value>,
    next_id: i32,
}

impl Server {
    /// `--without-r` keeps Oak from finding R in a standard install location.
    /// The empty `PATH` also keeps the server from depending on any other
    /// executable there.
    fn start_without_r(empty_dir: &Path) -> Self {
        let mut command = oak_command();
        command
            .arg("--without-r")
            .env_remove("R_HOME")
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
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = mpsc::channel();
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
            messages,
            diagnostics: Vec::new(),
            next_id: 0,
        }
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.send(json!({ "jsonrpc":"2.0", "id":self.next_id,"method":method,"params":params }));
        loop {
            let message = self.receive();
            if message.get("method").is_none() && message["id"] == self.next_id {
                assert_eq!(message.get("error"), None);
                return message["result"].clone();
            }
        }
    }

    fn receive(&mut self) -> Value {
        let message = self.messages.recv_timeout(Duration::from_secs(15)).unwrap();
        match message["method"].as_str() {
            Some("client/registerCapability" | "client/unregisterCapability") => {
                self.send(json!({ "jsonrpc":"2.0", "id":message["id"], "result":null }));
            },
            Some("textDocument/publishDiagnostics") => {
                self.diagnostics.push(message["params"].clone())
            },
            _ => {},
        }
        message
    }
}

fn oak_command() -> Command {
    let binary =
        std::env::var_os("OAK_TEST_BINARY").unwrap_or_else(|| env!("CARGO_BIN_EXE_oak").into());
    let mut command = Command::new(binary);
    command.arg("language-server");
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
    let mut server = Server::start_without_r(dir.path());
    let init = server.request(
        "initialize",
        json!({ "processId": null, "capabilities": {} }),
    );
    assert_eq!(
        init["serverInfo"],
        json!({"name":"oak", "version":env!("CARGO_PKG_VERSION")})
    );
    assert_eq!(init["capabilities"]["definitionProvider"], true);
    server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
    let uri = url::Url::from_file_path(dir.path().join("script.R"))
        .unwrap()
        .to_string();
    let doc = json!({"uri":uri});
    server.send(json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{
        "uri":uri,"version":1,"languageId":"r","text":"oak_local <- 1\noak_local\nunknown_name\n\nfold_me <- function(x) {\n  x\n}\n"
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
    assert_eq!(
        server.request("textDocument/hover", position.clone()),
        Value::Null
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
    loop {
        if let Some(diagnostics) = server
            .diagnostics
            .iter()
            .filter(|params| params["uri"] == uri && params["version"] == 2)
            .filter_map(|params| params["diagnostics"].as_array())
            .find(|items| {
                items.iter().any(|item| {
                    item["message"]
                        .as_str()
                        .unwrap()
                        .contains("no R executable was found")
                })
            })
        {
            assert_eq!(diagnostics.len(), 2);
            assert!(
                diagnostics
                    .iter()
                    .any(|item| item["range"]["start"] == json!({"line":1,"character":2}))
            );
            assert!(diagnostics.iter().any(|item| {
                item["message"]
                    .as_str()
                    .unwrap()
                    .ends_with("take effect after you restart the Oak language server.")
            }));
            break;
        }
        server.receive();
    }
    assert_eq!(server.request("shutdown", Value::Null), Value::Null);
    server.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert!(server.child.wait().unwrap().success());
}

/// Real-R stdio tests. Unix-only because the cache is isolated through
/// `XDG_CACHE_HOME`, which `etcetera`'s Windows strategy ignores.
#[cfg(unix)]
mod with_r {
    use std::path::PathBuf;
    use std::time::Instant;

    use tempfile::TempDir;

    use super::*;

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
        loop {
            if session.server.diagnostics.iter().any(|params| {
                params["uri"] == session.uri &&
                    params["version"] == 1 &&
                    params["diagnostics"].as_array().is_some_and(|items| {
                        items.len() == 1 &&
                            items[0]["message"] ==
                                "Package 'oakmissingfixture' is not installed."
                    })
            }) {
                break;
            }
            session.server.receive();
        }
        assert_eq!(
            cached_r_files(session.cache_home.path()),
            Vec::<PathBuf>::new()
        );

        session.shutdown();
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
            // R is required rather than skipped when absent: CI installs it, and
            // a skip would hide a broken path from the client to R.
            let r = which::which("R").unwrap();
            let library = tempfile::tempdir().unwrap();
            install_fixture_package(&r, library.path());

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
            std::fs::write(&script, SCRIPT).unwrap();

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
                    "uri":uri, "version":1, "languageId":"r", "text":SCRIPT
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
