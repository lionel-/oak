# AGENTS.md

This file provides guidance to LLM agents and contributors working in this repository.

## Project Overview

Oak is a standalone language server for R. It is intended to use the same server core and request handlers as the language server inside [Ark](https://github.com/posit-dev/ark), the R kernel, but without an R session.

The `oak` binary serves LSP over stdio (`oak language-server`) and logs to stderr. It is currently a stub that answers `initialize` with no capabilities.

## Relationship with Ark

Most of Oak's server code is intended to live in Ark's repository. Oak depends on Ark crates by pinned git revision.

- **Placement.** A crate Ark depends on lives in Ark's repository. A new crate that only Oak uses lives here. When Oak needs something from shared code, the change goes into Ark and Oak picks it up by bumping the pinned revision.

- **No R.** Oak never depends on a crate that talks to R: `ark`, `harp` or `libr`, directly or through another crate, with any feature.

- **No second server core.** The stub's service is to be replaced by the shared core from Ark's `oak_lsp` crate. Don't add request handling or server infrastructure to it.

### Building against a local Ark checkout

To build against Ark changes that aren't pushed yet:

```sh
just patch-ark ../ark      # writes an untracked `.cargo/config.toml`
just unpatch-ark           # removes it and restores the pinned sources
```

The patch lists every Ark crate Oak uses, directly or through another crate. Patched Ark crates depend on other Ark crates by path. If one of those dependencies is missing from the patch, Cargo also fetches it from git, creating a second copy whose types don't match the local copy. Rerun `just patch-ark` after adding an Ark dependency.

While the patch is in place, `Cargo.lock` records the patched crates as local path dependencies. Don't commit `Cargo.lock` while the patch is in place. CI builds with `--locked` and fails on such a lockfile.

### Broad `oak_db` accessors

`File::syntax_tree()` exposes the whole parse tree. The `accessor_callers` snapshot in `crates/oak/tests/integration/tidy.rs` records its non-test callers in Oak's crates. For each new caller, check whether a narrow `oak_db` query answers its question instead. If none does, ask the human before accepting the snapshot. Keep syntax nodes request-local, as the accessor's documentation requires. In `oak_completion`, only recognition may read the tree. Code that builds items reads the `CompletionContext` and the database.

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

### VS Code extension

The VS Code extension in `editors/code/` is a development build for trying Oak, not a published extension. It is written in TypeScript and bundled with esbuild.

Run these commands from `editors/code/`.

```sh
npm ci
npm run compile    # type check and bundle
npm run lint       # check with Biome
npm test           # builds `oak`, then runs the tests in a downloaded VS Code
npm run vsix       # build a local `.vsix` package
```

### Zed extension

The Zed extension in `editors/zed/` is an unpublished development extension written in Rust using `zed_extension_api`. As a workspace member, it is covered by `cargo build`, Clippy and the crate-graph check. Zed compiles it to WebAssembly for the `wasm32-wasip2` target when installing it, with the toolchain pinned in `rust-toolchain.toml`. That file lists the target, so rustup installs it on first use. To check the WebAssembly build locally:

```sh
cargo build --release --target wasm32-wasip2 --package zed_oak
```

To try Oak in Zed, install `editors/zed/` with "Install Dev Extension" in Zed's extensions view. Install Zed's R extension too, because it defines the `R` language. The Oak extension starts `oak language-server` from the `PATH`. To use another binary, set `lsp.oak.binary` to `{ "path": "<path to oak>", "arguments": ["language-server"] }` in Zed's settings: when a path is configured, Zed bypasses the extension's command, so the arguments are needed.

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
