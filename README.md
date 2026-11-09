# Oak

Oak is a language server for R that runs without an R session. It is intended to share the server core of the R language server in [Ark](https://github.com/posit-dev/ark), the R kernel, and to provide the language features that don't need the user's R session. It is for editors other than Positron.

Oak is in early development. The `oak` binary is a stub that answers `initialize` and serves no features yet.

## Building

```sh
cargo build
./target/debug/oak language-server
```

The server reads LSP messages on stdin, writes them on stdout, and logs to stderr. Set `OAK_LOG` to an `env_logger` filter, for example `OAK_LOG=trace`, to change the log level.

## Documentation

The documentation site in `docs/` explains how to try Oak in VS Code and Zed. Read [`docs/editor-vscode.qmd`](docs/editor-vscode.qmd) or [`docs/editor-zed.qmd`](docs/editor-zed.qmd), or preview the site with `quarto preview docs`.
