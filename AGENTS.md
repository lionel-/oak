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

`File::syntax_tree()` exposes the whole parse tree. The `accessor_callers` snapshot in `crates/oak_db/src/tests/tidy.rs` records its non-test callers in every workspace crate. For each new caller, check whether a narrow `oak_db` query answers its question instead. If none does, ask the human before accepting the snapshot. For example, a caller that needs only another file’s exported names should depend on those names, not its syntax tree. An edit that leaves the names unchanged shouldn’t make the caller redo that work. Keep syntax nodes request-local, as the accessor's documentation requires. In `oak_completion`, only recognition may read the tree. Code that builds items reads the `CompletionContext` and the database.

The `exports_callers` snapshot records non-test callers of `exports()` across the workspace. For each new caller, check whether its question is about the end of the file or about a point in it; a point needs the bindings at that point.

## Static analysis principles

These rules describe what `oak_semantic` records and what consumers may infer from it; they are not guarantees about what R does at runtime.

- **Build one index in source order; report competing interpretations as ambiguity lints.** After `if (flag) local <- identity`, Oak indexes a later `local({ ... })` as a call to base `local()`. At the call, explain the consequence: the block may run in the caller's scope. Point to the conditional assignment as the reason. For other ambiguity lints, likewise point to the binding or package attach that could change the call’s meaning. Oak doesn't build a second index for that possibility.

- **Use standard R semantics for recognized control-flow constructs.** Oak does not track rebinding to reinterpret them. For example, when evaluated, `break` exits the active loop and `next` starts its next iteration.

- **Treat unannotated functions as strict by default.** When Oak has no annotation for `f`, it treats the arguments to `f(x)` as ordinary expressions. It doesn't assume that `f` uses non-standard evaluation (NSE) or writes to the caller's frame, so the call alone doesn't invalidate known values there. What matters is what the arguments show: `f(p <- v)` contains a possible write to `p`, while `f(source)` passes a known writer that `f` could call. Oak can't tell which names that writer would change. This default tells Oak what effects to consider, not when R forces an argument. If a function needs different treatment, describe it in a handler for the resolved function rather than checking its spelling in an IDE consumer.

- **A possible definition is enough for navigation, but not for an exact value.** Consider `if (flag) p <- "a.R"; source(p)`. Go-to-definition can show the assignment because it answers “Where could `p` have been defined?” Resolving the source path asks a different question: “Which file does this call source?” If `flag` is false, the assignment never runs, so `p` could hold an earlier value or be unbound. Oak therefore leaves the path unknown. If both branches assign `"a.R"` to `p`, they agree on the value, and Oak can resolve the path even though there are two possible definitions.

- **Say what is dynamic: the value, the callee, or the target of a write.** In `p <- f(x)`, Oak knows that `p` is bound. If it can't compute what `f(x)` returns, the *value* of `p` is dynamic: go-to-definition still works, but Oak can't use `p` as a known file path. Other variables keep their values. If the *callee* is uncertain (for example, `c` might not be base `c`), Oak can't use base `c` to predict the result. That uncertainty alone doesn't make the call a write to every variable.

  **Only change bindings for names Oak can identify.** `assign("p", f(x))` makes `p` dynamic. If `nm` is unknown, `assign(nm, f(x))` preserves existing bindings and assumes they are not affected by the assignment. The same applies to an unresolved `source(path)`.

- **Only report an ambiguous lookup when it affects an analysis decision.** In `p <- c("a.R"); source(p)`, Oak can infer the path `"a.R"` if the assignment calls `base::c`. Another `c` could return a different path. Keep track of which `c` the assignment used: that lookup matters when Oak decides which file `source(p)` reads. If nothing uses `p` to make such a decision, there is no ambiguity to report.

When Oak chooses between competing interpretations, report the ambiguity as a lint. When it cannot choose, an unknown answer is normal. If an effect needs a value that Oak cannot determine, trace the failed lookup at the effect site, not every branch join that loses a value. For `source(p)`, distinguish “no static character value for `p`” from “the path is known but no indexed file matched.” Give the source location and the known reason; don't guess which earlier write caused the failure. Use `log::trace!`, not `log::info!`, so routine reindexing stays quiet. To inspect these decisions, run Oak with `OAK_LOG=oak_semantic=trace`.

## Type inference principles

These rules describe what `oak_types` infers from the semantic index. They are not guarantees about what R does at runtime.

- **Uncertainty lives in the type.** `Unknown` never produces a diagnostic, alone or as a union member. A check reads the type and nothing else. It never asks how the type was obtained.

- **Trust the bindings recorded in the index.** The type at a use comes from the definitions that reach it. Assume no funny business: a write that the index doesn't attribute to a name doesn't change types. Examples are an `assign()` with an unknown name and `attach()`. A write whose name is known but whose time is not, such as a closure's `<<-`, is a different case: once the index records it, it is one more possible definition for reads that run later.

- **Widen before giving up.** When the kind of a value is trusted but the exact value is not, widen the literal to its `Atomic` type: `"a"` becomes `character[1]`. A read across a `source()` boundary whose timing is unknown is the main case. Use `Unknown` only when the kind is not trusted either.

- **An effect loses only what it can change.** A call to an unannotated function doesn't change types. `names(x) <- v` loses the exact value of `x` but keeps its storage and length.

- **The index says what happens; the type layer says what it means.** Bindings, writes, effects, the callee of a call and reachability come from the index and the scan. The type layer does not walk syntax to rediscover them, and does not match function spellings. If inference needs a fact the index doesn't record, add it to the index or to an effect handler.

- **A call's type covers every candidate callee.** In `p <- c("a.R")`, the type of `p` is `"a.R"` only if every function the call may run gives `"a.R"`. After `if (flag) c <- toupper`, the call may run either function, so its type is the join of both results. A candidate Oak can't type contributes `Unknown`. Likewise a call is `Never` only if every candidate is. The candidates are the members of the type of the call's head, which the callee lookup builds. Don't choose one with a separate lookup, and don't take them from the scan's callee resolution, which serves effects and lints.

- **Boundness is not a type.** A name that is unbound on some paths has the type of the paths that bind it, joined with the type the next scope in the lookup chain gives. When no further scope binds the name, nothing is added: the type is not joined with `Unknown`. `Place` carries "possibly undefined" separately, for a lint to report.

## Repository Structure

The workspace's crates:

- **oak**: The `oak` binary. Serves `oak_lsp` over stdio with Oak's host specifics: R discovery, static completions from `oak_completion` and help from `oak_help_host`.
- **oak_lsp**: The R language server core shared by Ark and Oak, including transport, the main loop, state, background jobs and shared request handlers. Hosts implement `Handlers`. The `check_crate_graph` test in `oak_tidy` enforces the "No R" rule, along with the absence of a direct `tree-sitter` dependency and of `testing` features in release builds of the workspace.
- **oak_ide**: IDE features answered from Air's syntax tree and the semantic index: goto-definition, references, rename, document and workspace symbols, signature help and help targets.
- **legacy_ide**: A stopgap until these features are ported to `oak_ide`. Tree-sitter-based IDE features for R, including folding and selection ranges, on-type indentation, code actions and diagnostics. Also provides the workspace symbol index and tree-sitter helpers used by Ark, and the document outline used as a reference in `oak_lsp`'s comparison tests. Does not depend on `oak_lsp`.
- **oak_completion**: Completions: recognizes the context at the cursor and answers with items.
- **oak_help**: Help for installed and workspace packages, rendered from Rd in R subprocesses and cached.
- **oak_help_host**: Hover, signature help and completion documentation from `oak_help`'s cache. Hosts forward requests and lifecycle callbacks from `Handlers` to `HelpHost`. Renders run in R subprocesses scheduled on the host's main loop. Each installed job carries the R build recorded by its package's library home environment, read when the job is built from a lookup or prefetch, or renders with the host's R if that build is unknown. A queued job whose home build has changed since is discarded before it starts. Workspace jobs use the host's R.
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

`just bench` runs `diagnostics`, `navigation`, `type_hover` and `workspace_symbols`. See the `bench*` recipes in the `justfile` for baseline comparisons and fixture setup. The diagnostics and workspace symbol benchmarks download missing fixtures, and `diagnostics` needs R on the `PATH` to read the default search path.

`type_hover` generates its own packages and scripts. To run it without R or the network, use `cargo bench --offline -p oak_lsp --features testing --bench type_hover`.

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
