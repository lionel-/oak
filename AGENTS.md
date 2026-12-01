# AGENTS.md

This file provides guidance to LLM agents and contributors working in this repository.

## Project Overview

Oak is a standalone language server for R. It uses the same server core and request handlers as the language server inside [Ark](https://github.com/posit-dev/ark), the R kernel, but without an R session.

The `oak` binary serves LSP over stdio (`oak language-server`) and logs to stderr. It runs `oak_lsp` with static completions from `oak_completion`.

## Relationship with Ark

Oak's repository holds the server code shared with Ark: the LSP core (`oak_lsp`), the engines (`oak_ide`, `legacy_ide`), the analysis crates and their support crates. Ark depends on these crates by git revision. Oak depends on nothing in Ark.

- **Placement.** Shared code lives here, and Ark picks up a change by moving its Oak revision. Code that needs the R session stays in Ark.

- **No R.** Oak never depends on a crate that talks to R: `ark`, `harp` or `libr`, directly or through another crate, with any feature.

- **`oak_help` runs R in subprocesses.** It renders help in separate R processes through `aether_r_process`. The "No R" rule forbids embedding R, not running it in a subprocess.

- **No second server core.** `oak language-server` runs the shared core in `oak_lsp` and supplies only host specifics through `oak_lsp::handlers::Handlers`. Request handling and server infrastructure belong in `oak_lsp`.

### Broad `oak_db` accessors

`File::syntax_tree()` exposes the whole parse tree. The `accessor_callers` snapshot in `crates/oak_db/src/tests/tidy.rs` records its non-test callers in every workspace crate. For each new caller, check whether a narrow `oak_db` query answers its question instead. If none does, ask the human before accepting the snapshot. Keep syntax nodes request-local, as the accessor's documentation requires. In `oak_completion`, only recognition may read the tree. Code that builds items reads the `CompletionContext` and the database.

## Salsa queries

Changes to Salsa queries may require cycle handling and an updated `salsa_inventory` snapshot. Follow `doc/salsa.md` when changing a tracked query or code reachable from one.

## Common Development Commands

```sh
cargo build
just test          # cargo nextest run
just test <name>
just clippy
just format        # cargo +nightly fmt --all
just check-crate-graph
```

The nightly toolchain is needed for formatting because `.rustfmt.toml` uses nightly-only options.

### Running Benchmarks

```sh
just bench
```

See the `bench*` recipes in the `justfile` for comparing against baselines and for how fixtures are populated. Populating the fixtures needs the network, and the benchmark needs R on the `PATH` to read the default search path.

### VS Code extension

The VS Code extension in `editors/code/` is a development build for trying Oak, not a published extension. It runs only in trusted workspaces. Set `oak.executablePath` to override the bundled server; development builds without a bundle search `PATH`. The extension is written in TypeScript and bundled with esbuild.

Set `oak.helpRendering.enabled` to `false` to read cached help without new renders. A valid `OAK_HELP_RENDERING_ENABLED` environment value overrides the setting. Installed help is cached on disk and requires a known build, normally identified through R library discovery. Workspace pages are cached in memory and require rendering after a restart.

Run these commands from `editors/code/`.

```sh
npm ci
npm run compile    # type check and bundle
npm run lint       # check with Biome
npm test           # builds `oak`, then runs the tests in a downloaded VS Code
npm run vsix       # build a local development VSIX
npm run vsix:release -- /path/to/native/oak   # bundle the release server
```

### Zed extension

The Zed extension in `editors/zed/` is an unpublished development extension written in Rust using `zed_extension_api`. As a workspace member, it is covered by `cargo build`, Clippy and the crate-graph check. Zed compiles it to WebAssembly for the `wasm32-wasip2` target when installing it, with the toolchain pinned in `rust-toolchain.toml`. That file lists the target, so rustup installs it on first use. To check the WebAssembly build locally:

```sh
cargo build --release --target wasm32-wasip2 --package zed_oak
```

To try Oak in Zed, install `editors/zed/` with "Install Dev Extension" in Zed's extensions view. Install Zed's R extension too, because it defines the `R` language. The Oak extension starts `oak language-server` from the `PATH`. To use another binary, set `lsp.oak.binary` to `{ "path": "<path to oak>", "arguments": ["language-server"] }` in Zed's settings: when a path is configured, Zed bypasses the extension's command, so the arguments are needed.

Server settings go under `lsp.oak.settings` as nested objects, for example `{ "diagnostics": { "enabled": false } }` for `oak.diagnostics.enabled`. The extension returns them nested under `oak`, the section the server requests through `workspace/configuration`.

Set `OAK_HELP_RENDERING_ENABLED=0` through `lsp.oak.binary.env` to disable help renders without disabling cache reads or package discovery.

### Writing Tests

- Each test runs in its own process under `nextest`, so don't worry about cross-test hygiene.

- Prefer `assert_eq!(actual, expected);` and `assert!(condition);` without custom messages.

- Prefer exact assertions over fuzzy ones, especially when ordering and completeness matter.

- Put integration tests under `crates/<crate>/tests/integration/`, with a `main.rs` that declares each test file as a module. Don't add loose `*.rs` files directly under `tests/`: each compiles as its own test binary.

## Coding Style

- Keep `Cargo.toml` dependencies in alphabetical order. Declare all dependencies in the workspace root's `Cargo.toml`, and reference them from crates with `dep.workspace = true`.

- Do not use `bail!`. Use an explicit `return Err(anyhow!(...))`.

- Use fully qualified result types (`anyhow::Result`) instead of importing them.

- Avoid `.unwrap()` and `.expect()`. For truly unrecoverable errors, use an explicit match with a `panic!` branch. For recoverable errors, use `.log_err()` from `stdext::ResultExt` or propagate with `?`.

- For error messages and logging, use inline formatting: `anyhow!("Message: {err}")`. When logging errors, use Debug formatting `{err:?}`.

- Use `log::trace!` instead of `log::debug!`.

- When a `match` is the last expression in a function, omit `return` in its arms.

- Keep the main logic unnested. Prefer `let ... else` to return early or continue a loop.

- Import with `use` rather than qualifying with `::`, at file level or `mod tests` level rather than in functions.

- An extracted function goes below its caller, so a file reads top to bottom like a call stack.

- When two code paths do analogous things, make them structurally parallel.

- Avoid unnecessary `.clone()`. For `Arc`, write `Arc::clone(&x)`.

- Use async closure syntax: `async move || { ... }`.

- Name closure and pattern bindings after what they hold, not by a single letter.

- Keep comments in sync with the code they describe.

## Markdown

Do not hard-wrap Markdown source. Keep each paragraph and list item on one line.

## Docs

`docs/` is a Quarto website. Render it with `quarto render docs` or preview it with `quarto preview docs`; the output in `docs/_site/` and `docs/.quarto/` is ignored.

Several places describe how the extensions find and start `oak`, their settings and their logs: the pages in `docs/`, `editors/code/README.md`, the extension sections of this file, the user-facing strings in `editors/code/package.json`, and the doc comments and error messages in `editors/code/src/` and `editors/zed/src/lib.rs`. When extension behavior or settings change, update every one of them.
