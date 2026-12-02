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

## Static analysis principles

Oak models R from source without running the program. When a call has two possible meanings, Oak indexes one and records the ambiguity. Don’t treat that choice as proof of what happens at runtime. File paths in this section are relative to `crates/oak_semantic/src/`.

- **Build one index in source order; report competing interpretations as ambiguity lints.** For example, after `if (flag) local <- identity`, a later `local({ ... })` can have two scope shapes depending on which binding `local` resolves to. Build the eager, linear reading and record an ambiguity lint with the call and the conditional binding that could change it. Don't fork the whole index or silently present the choice as certain. Here, "linear" describes the source-order reading, not the number of traversals: the builder first runs a scan pass to resolve effects and gather bindings, then a walk pass to record scopes and uses. See `builder.rs` and `AmbiguityReason` in `semantic_index.rs`.

- **Treat unannotated functions as strict by default.** Analyze ordinary arguments as expressions, and don't assume non-standard evaluation (NSE) or writes to the caller's frame just because the implementation is unknown. Strictness is an analysis default, not a claim about runtime forcing: it doesn't mean R forces every promise immediately or left to right. Calling an unknown function `f(x)` doesn't erase everything known about the frame. Arguments with visible effects still count: `f(p <- v)` contains a visible write to `p`, and `f(source)` passes a function with known write effects whose target Oak can't determine, so account for both. Describe exceptions with handlers for the resolved function, not a spelling check in an IDE consumer. See `effects.rs` and `builder/effects.rs`.

- **Keep possible bindings distinct from exact values.** After `if (flag) p <- "a.R"`, the index can point to that definition without claiming `p` is definitely bound. When control-flow branches rejoin, Oak keeps a known value only if the paths agree. Likewise, an ambiguous call can have a chosen scope shape without supplying a constant value for `source(p)`. Don't use a navigation result as proof of a runtime value. See `use_def_map.rs` and `builder/scan.rs`.

- **Limit uncertainty to what the code can change, in the frame and at the time it can change it.** An unknown return value is not an unknown write. `assign("p", v)` targets a known name (`p`) even if `v` is unknown, whereas `assign(nm, v)` with an unknown `nm` can overwrite any name. A write that might run later can invalidate even a subsequent assignment to its target. A function body can inherit evidence about enclosing names without inheriting their current values, because those names can change before the function is called. See `builder/scan.rs`.

- **Carry the assumptions behind a result to the site that uses it.** In `p <- c("a.R"); source(p)`, the path depends on which `c` the assignment called. Keep that lookup with the value of `p` and record the dependency when `source(p)` uses it. If no effect reads `p`, the assignment alone shouldn't cause an ambiguity lint about an unused path. See `effects/value_eval.rs`.

## Repository Structure

The workspace's crates:

- **oak**: The `oak` binary. Serves `oak_lsp` over stdio with Oak's host specifics: R discovery, static completions from `oak_completion` and help from `oak_help`.
- **oak_lsp**: The R language server core shared by Ark and Oak, including transport, the main loop, state, background jobs and shared request handlers. Hosts implement `Handlers`. The `check_crate_graph` test in `oak_tidy` enforces the "No R" rule, along with the absence of a direct `tree-sitter` dependency and of `testing` features in release builds of the workspace.
- **oak_ide**: IDE features answered from Air's syntax tree and the semantic index: goto-definition, references, rename, signature help and help targets.
- **legacy_ide**: A stopgap until these features are ported to `oak_ide`. Tree-sitter-based IDE features for R, including document and workspace symbols, folding and selection ranges, on-type indentation, code actions and diagnostics. Also provides the workspace symbol index and tree-sitter helpers used by Ark. Does not depend on `oak_lsp`.
- **oak_completion**: Completions: recognizes the context at the cursor and answers with items.
- **oak_help**: Help for installed and workspace packages, rendered from Rd in R subprocesses and cached.
- **oak_semantic**: Per-file semantic index for R (scopes, symbols, definitions, uses).
- **oak_db**: The Salsa database of cross-file queries. Read-only: queries walk the input graph.
- **oak_scan**: The write side of `oak_db`: scans the filesystem and package metadata and updates the Salsa inputs.
- **oak_package_metadata**: Readers for `DESCRIPTION`, `NAMESPACE` and `INDEX`.
- **oak_source**, **oak_srcref**, **oak_sidecar**: Recover package sources (CRAN and base R archives, srcrefs of installed packages) and package facts from R subprocesses.
- **oak_cache**: The on-disk directory cache these crates share.
- **oak_tidy**: Test-support checks: Salsa query inventory and accessor-caller snapshots, and the crate-graph check.
- **aether_lsp_utils**, **aether_path**, **aether_r_process**, **oak_core**, **oak_index_vec**, **stdext**: Support crates for LSP conversions, file identities, R subprocesses and extensions to the standard library.

### External dependencies (R parser)

The analysis crates (`oak_semantic`, `oak_db`, `oak_ide`, `oak_completion` and others) depend on the R parser from [posit-dev/air](https://github.com/posit-dev/air), pinned by git revision in the workspace `Cargo.toml`. The relevant crates are re-exported under `aether_` prefixes:

- **`aether_syntax`** (`air_r_syntax`): Typed CST nodes (`RIdentifier`, `RBinaryExpression`, `RFunctionDefinition`, etc.), `RSyntaxKind`, `RSyntaxNode`, `RSyntaxToken`.
- **`aether_parser`** (`air_r_parser`): `parse()` function that produces an `RRoot` CST.

Source code for these crates lives in `posit-dev/air` under `crates/air_r_syntax/` and `crates/air_r_parser/`. When looking up type definitions, AST node variants, or syntax kinds, consult that repository.

## Salsa queries

Changes to Salsa queries may require cycle handling and an updated `salsa_inventory` snapshot. Follow `doc/salsa.md` when changing a tracked query or code reachable from one.

## Common Development Commands

```sh
cargo build
just test          # cargo nextest run
just test <name>
just clippy
just format        # cargo +nightly fmt --all, then air format .
just check-crate-graph
python3 scripts/check-only-workspace-dependencies.py   # needs Python 3.11+
python3 scripts/check-rust-toolchain-version.py
```

The nightly toolchain is needed for formatting because `.rustfmt.toml` uses nightly-only options. `just format` also formats R files with [Air](https://posit-dev.github.io/air/cli.html), which must be on the `PATH` or bundled with the Air extension for Positron or VS Code.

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

- Add `.context()` to a logged error when it helps, but not to errors that are quite unexpected, such as from `.send()` to a channel.

- For error messages and logging, use inline formatting: `anyhow!("Message: {err}")`. When logging errors, use Debug formatting `{err:?}`.

- Use `log::trace!` instead of `log::debug!`.

- When a `match` is the last expression in a function, omit `return` in its arms.

- Keep the main logic unnested. Prefer `let ... else` to return early or continue a loop.

- Import with `use` rather than qualifying with `::`, at file level or `mod tests` level rather than in functions. Follow a file's existing `::` qualifications when editing it.

- An extracted function goes below its caller, so a file reads top to bottom like a call stack.

- When two code paths do analogous things, make them structurally parallel.

- Avoid unnecessary `.clone()`. Prefer returning `&str` over `String` from accessors so callers only allocate when they need to. Reorder operations to avoid cloning, for example by building a response before consuming its source data. For `Arc`, write `Arc::clone(&x)`.

- Use async closure syntax: `async move || { ... }`.

- Name closure and pattern bindings after what they hold, not by a single letter.

- Keep comments in sync with the code they describe. When you rename a file, update its header comment.

## Markdown

Do not hard-wrap Markdown source. Keep each paragraph and list item on one line.

## Docs

`docs/` is a Quarto website. Render it with `quarto render docs` or preview it with `quarto preview docs`; the output in `docs/_site/` and `docs/.quarto/` is ignored.

Several places describe how the extensions find and start `oak`, their settings and their logs: the pages in `docs/`, `editors/code/README.md`, the extension sections of this file, the user-facing strings in `editors/code/package.json`, and the doc comments and error messages in `editors/code/src/` and `editors/zed/src/lib.rs`. When extension behavior or settings change, update every one of them.
