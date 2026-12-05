# Oak

Oak shares [Ark](https://github.com/posit-dev/ark)'s R language server core. It runs in editors other than Positron without embedding R.

Oak provides navigation, static completions, diagnostics and help for installed packages. It renders help in separate R processes and caches it on disk. Without an R executable, navigation, completions and other features that read your project's files still work. Installed packages and help aren't available, and diagnostics check only syntax. Oak also adds a notice that R wasn't found. `--without-r` serves the same way without that notice.

## Building

```sh
cargo build
./target/debug/oak language-server
```

The server reads LSP messages on stdin, writes them on stdout, and logs to stderr. Set `OAK_LOG` to an `env_logger` filter, for example `OAK_LOG=trace`, to change the log level.

Pass `--r-executable PATH` to choose the R executable, or `--without-r` to serve without starting R. A project that pins an R version with rig, rv or renv uses a matching installed R instead, see [`docs/index.qmd`](docs/index.qmd). `oak language-server --help` lists the options.

## Documentation

The documentation site in `docs/` explains how to try Oak in VS Code and Zed. Read [`docs/editor-vscode.qmd`](docs/editor-vscode.qmd) or [`docs/editor-zed.qmd`](docs/editor-zed.qmd), or preview the site with `quarto preview docs`.

## Local release builds

With `dist` 0.34.0 and the sibling Ark checkout, run `dist plan` to list the archives for macOS, Windows and Linux (arm64 and x86-64). Build on the target platform. For example, on an Apple Silicon Mac:

```sh
dist build --target aarch64-apple-darwin --artifacts=local
(cd target/distrib && shasum -a 256 -c oak-aarch64-apple-darwin.tar.gz.sha256)
smoke=$(mktemp -d)
tar -xzf target/distrib/oak-aarch64-apple-darwin.tar.gz -C "$smoke"
export OAK_TEST_BINARY="$smoke/oak-aarch64-apple-darwin/oak"
cargo nextest run --locked -p oak -E 'test(test_stdio_without_r)'
(cd editors/code && npm ci && npm run vsix:release -- "$OAK_TEST_BINARY")
```

The smoke test starts the extracted binary with no R on `PATH`. The packaging command writes a platform-specific VSIX under `editors/code/`, labelled with the target of the archive the binary came from. These commands neither tag nor publish anything.
