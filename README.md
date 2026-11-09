# Oak

Oak is a language server for R that runs without an R session. It serves the same language features as the R language server in [Ark](https://github.com/posit-dev/ark), which runs inside the R kernel, for editors other than Positron.

Oak is in early development. The `oak` binary is a stub that answers `initialize` and serves no features yet.

## Building

```sh
cargo build
./target/debug/oak language-server
```

The server reads LSP messages on stdin, writes them on stdout, and logs to stderr. Set `OAK_LOG` to an `env_logger` filter, for example `OAK_LOG=trace`, to change the log level.
