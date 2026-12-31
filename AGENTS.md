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

## Analysis principles

Use these rules to design and test Oak's static analysis: what `oak_index` records, what `oak_semantic` infers from those records, and how IDE features use both to answer questions. They describe the intended behavior of the analyzer, not guarantees about what R does at runtime.

These principles are still open to revision. If a rule is vague or only lists cases, propose a clearer principle to the maintainer rather than working around it. If two rules describe the same decision made in two places, propose one rule for both.

### What Oak assumes about a program

- **Recognized control-flow constructs have standard R semantics.** Oak does not track rebinding to reinterpret them. For example, when evaluated, `break` exits the active loop and `next` starts its next iteration.

- **Put knowledge of individual functions in declarations. Put reusable semantic operations in the analyzer.** For example, the declaration for `base::lapply()` says that `FUN` uses `MatchFun`. The analyzer shares one implementation of `MatchFun` across all such declarations. Apply the declaration of the resolved function rather than checking the spelling `lapply` in the scan or an IDE feature.

- **Unannotated functions are strict.** When Oak has no annotation for `f()`, it treats the arguments to `f(x)` as ordinary expressions. This default tells Oak what effects to consider, not when R forces an argument. Oak doesn't assume that `f()` uses non-standard evaluation (NSE) or writes to the caller's frame. So the call alone doesn't invalidate known values there or change types. Oak still accounts for possible effects in the arguments: `f(p <- v)` contains a possible write to `p`, while `f(source)` passes a known writer that `f()` could call. Oak can't tell which names that writer would change.

- **Arguments are evaluated in the order written.** Oak takes the arguments of a call left to right, then the call's own effects. R forces an argument only when the callee first uses it, so this is an approximation: in `source(p, local = { p <- "b.R"; TRUE })`, R reads `local` first and sources `b.R`, while Oak reads `p` first. Oak also reads a value that a call needs from one of its arguments (a path, a flag, an environment) before the writes of that call's other arguments. Both limits are meant to be lifted when Oak models when a callee forces its arguments. Until then, a program that depends on either is a known limit to pin with a test, not a bug.

- **A write changes only the names Oak can identify.** `assign("p", f(x))` makes `p` dynamic. If `nm` is unknown, Oak preserves existing bindings because it assumes `assign(nm, f(x))` doesn't affect them. An unresolved `source(path)` likewise leaves existing bindings alone. Writes to identifiable names in the arguments still count: `assign(nm, p <- "b.R")` may write `p`, so the earlier value of `p` is no longer exact. Oak does not search the environment added by `attach()`. It does model package attaches through `library()` and `require()`.

- **Oak models the effects it can discover.** When evaluation reaches a limit, keep the effects already established, with the certainty their control flow gives them. Account for possible writes to identifiable names using the evidence already available. Do not infer an exact result from an interrupted computation, assume it has no effects, or treat later code as unreachable.

### What the index records and how lookup uses it

- **Build one index per file in source order. Look up each use across the contexts Oak models.** The scan decides which scopes, sourced files and package attaches to record. It can use package metadata, visible attaches, earlier files in load order and exports from files it sources. It doesn't inherit bindings from calls that source this file. After indexing, typed lookup asks what can reach a use in the file's own context or in a sourcing context. The type joins the alternatives. Suppose `helpers.R` contains `p <- c("a.R"); source(p)` and `main.R` contains `c <- function(...) "b.R"; source("helpers.R")`. The scan of `helpers.R` uses `base::c()` and follows `a.R`. Typed lookup also finds the function in `main.R`. Oak has no result rule for that function, so the type of `p` includes both `"a.R"` and `Unknown`. Keep track of the callee lookups the scan relied on. Here the inherited-shadow lint flags `c()` because its lookup affected `source(p)`. If no indexing decision depends on that lookup, there is no ambiguity to report.

- **Oak should get the same answers for a self-contained file whether or not another file sources it.** (A file is self-contained if none of its lookups reaches a binding or package attach supplied by a file that sources it.) Suppose `helpers.R` contains `p <- c("a.R")` and `main.R` contains `x <- 1; source("helpers.R")`. The call still finds `base::c()`, so `p` still has type `"a.R"`. Only lookups that reach an inherited binding or package attach may lose precision through sourcing. For those lookups, Oak may join a type or value with the alternative from the sourcing file or widen a literal to its vector type. Prefer the exact answer when it's cheap enough to compute.

- **A bare call looks for a function.** For `c(2)`, the lookup skips a binding known not to be a function and continues in the next frame. A binding known to be a function masks the outer ones, even if Oak cannot infer its result. A value read skips nothing: after `c <- 1`, both `c` and the `c` in `(c)(2)` read `1`. The scan and the typed lookup both follow this rule.

- **For the same lookup, all readers must agree on what the package binds.** For installed and workspace packages alike, a shipped declaration establishes a namespace binding and gives its type. Export lookup ignores the declaration if the package's export list rules out the name. Internal lookup (`:::`) ignores the export list. Navigation, references and rename use real definition sites, never the declaration itself. On attach, a known dataset masks the package's export of the same name, as in R. Oak treats the dataset as a non-function, so a bare call skips it and looks farther along the search path. For a value read, the dataset contributes `Unknown`. It ends that lookup path only if the attach is certain.

- **Report a choice between interpretations when it changes an analysis decision. An unknown answer alone is normal and warrants no lint.** After `if (flag) local <- identity`, Oak indexes a later `local({ ... })` as a call to base `local()`. It doesn't build a second index for the other possibility. At the call, an ambiguity lint explains the consequence: the block may run in the caller's scope. The lint points to the binding or package attach that could change the call's meaning. Here it points to the conditional assignment. If an effect needs a value that Oak cannot determine, trace the failed lookup at the effect site, not every branch join that loses a value. For `source(p)`, distinguish "no static character value for `p`" from "the path is known but no indexed file matched." Give the source location and the known reason; don't guess which earlier write caused the failure. Use `log::trace!`, not `log::info!`, so routine reindexing stays quiet. To inspect these decisions, run Oak with `OAK_LOG=oak_index=trace`.

- **A possible definition is enough for navigation, but not for an exact value.** In `p <- f(x)`, Oak knows that `p` is bound even if it can't compute what `f(x)` returns. In that case, go-to-definition works and other variables keep their values, but Oak can't use `p` as a known file path. Now consider `if (flag) p <- "a.R"; source(p)`. Go-to-definition can show the assignment because it answers "Where could `p` have been defined?" Resolving the source path asks a different question: "Which file does this call source?" If `flag` is false, the assignment never runs, so `p` could hold an earlier value or be unbound. Oak therefore leaves the path unknown. A binding is an exact input to an effect only when every path reaching the effect binds the name to the same known value. If both branches assign `"a.R"` to `p`, Oak can resolve the path even though there are two possible definitions.

### What a type contains

- **The index says what happens; the type layer says what it means.** The index records writes, effects and control flow. `oak_db` uses those facts to walk the lookup paths, and `oak_semantic` classifies the values it finds. The type layer does not walk syntax to rediscover writes, match functions by the spelling of their names, or reorder writes to approximate R's execution order. If inference needs a fact the index doesn't record, add it to the index or to an effect handler. An expression after an exit still has a type for hover. Use the index to determine reachability, never a type.

- **The type of a read joins what the lookup supplies.** Each definition that reaches the read contributes its type. A shipped declaration can supply a package binding's type even when navigation points to a different source definition or has no site at all. For a deferred read, such as one in a function body, include the writes that may still supply the binding when the read runs. For example, a function defined in a sourced file sees a later assignment in a file that sources it. A recorded write with uncertain timing, such as a closure's `<<-`, is a possible write for later reads, not a definite overwrite. The type at a read includes any value the scan established there. A literal type alone does not make the value an exact input to an effect.

- **Boundness is not a type.** On paths where the current scope doesn't bind the name, lookup continues in the next scope. Join the type from that lookup with the types from paths that bind the name in the current scope. A path that ends unbound adds nothing, not even `Unknown`. A binding whose value Oak cannot type adds `Unknown`. If no path supplies a value, the read also has type `Unknown`. So `Unknown` in a type says nothing about whether the name is bound. Oak records "possibly undefined" separately in `Place` for a lint to report.

- **A call's type covers every candidate callee.** Join the results of every member of the call head's type. Don't look up the callee again or take candidates from the scan's decision for effects and lints. If Oak cannot infer a candidate's result, that candidate contributes `Unknown`. In `if (flag) c <- rev; p <- c("a.R")`, `base::c()` contributes `"a.R"`. Oak has no result rule for `rev()`, so `p` has type `Unknown | "a.R"`. Since the call might not be to `base::c()`, the scan cannot rely on its result. That uncertainty alone is not a write to any variable. A candidate that never returns contributes no value. A call has type `Never` only if every candidate has result type `Never`.

- **Under Oak's assumptions, a type check may miss an error, but a false positive is a bug.** The goal is for each expression's type to include every value the expression could produce under those assumptions. If a value is missing, fix the rule that lost it in indexing, lookup or inference. A type check reads only the type, never how Oak obtained it. Report a type diagnostic only if the type admits at least one value and every value it admits fails the check. For example, if the check requires length one, `character[?]` might pass. `Never` supplies no value to check. `Unknown` admits every value, so it rules out a diagnostic even in a union, without removing any known members. Widening a type that admits at least one value may silence a diagnostic but must never create one.

- **Lose only what is in doubt.** Keep distinct known alternatives when possible: `"a" | "b"` stays as it is. When widening a vector literal, keep its storage, length and `NA` facts: `"a"` becomes `character[1]`. If lengths disagree, keep the storage with an unknown length. Use `Unknown` for an alternative only when Oak cannot establish its storage. The same goal applies to effects. After `names(x) <- v`, Oak should lose the exact value of `x` but keep its storage and length. Today, a replacement write makes `x` `Unknown`.

### What IDE features answer

- **One resolution rule per occurrence and kind of use.** For the same occurrence of a name and the same kind of use (bare call or value read), every feature follows the same typed lookup: the same order, the same reaching bindings, and the same stopping point on each path. No feature uses a rule of its own to choose a different binding. A visible-name completion is not a use yet: its documentation comes from the bindings visible at the cursor and can differ from hover after insertion.

- **Each feature takes the part of the resolution that its question needs.** Navigation, references and rename start from the binding sites. Type hover shows the whole inferred type unless it is only `Unknown`. Signatures come from the function members of the type. For example, in `f <- function(x) x; g <- f; g(2)`, go-to-definition jumps to `g <-`, while signature help gives `g(x)`. Argument-value suggestions need exactly one function, and it must have a declared domain for that argument. For help, follow the suppliers in lookup order and try the packages that own or export the binding. Even without a definition site, a known export or an explicit namespace can identify a package to try. If a local or script binding could supply the name directly, offer no package page. The counts of binding sites, function members and documentation candidates can differ.

- **A signature must fit every known callee.** Supply a signature only if the call head's type contains at least one function and every function in it supplies the same parameter names in the same order, with defaults that agree. Two defaults agree when their source text is the same once comments are dropped and each run of whitespace is read as one space, or when Oak reads both as constants of the same type and value, so `1e3` agrees with `1000` but `1L` does not agree with `1`. When the type contains more than one function, a parameter list that Oak cannot read to its end agrees with nothing. The signature shows the first function's spelling. `Unknown` supplies no competing signature, so `Unknown | function(x)` gives `(x)`. For the same call, static hover and signature help agree on both parameters and documentation candidates.

- **Hover, go-to-definition, and find-references use where lookup ends. Rename also considers bindings that lookup skips.** Hover and go-to-definition answer "what is this?" from the binding or bindings where lookup ends. Find-references starts from those bindings and reports uses whose lookup can end at them. Rename starts from the same bindings and uses, then follows the bindings those uses may read and considers every binding that lookup examines, because changing one can change where lookup ends. For a value read, the bindings that lookup examines are the bindings where it ends. For a bare call, they can differ: in `c <- 1; c(2)`, lookup skips `c <- 1` because it is not a function and reaches `base::c()`. Hover on the `c` of `c(2)` shows `base::c()`, but rename must also consider `c <- 1`. That is why the rule on rename refuses an edit that would leave that write behind and change which function the call selects. In `t <- 5; lapply(xs, t)`, `lapply()` looks `t` up as a function because its value is neither a function nor a character scalar: hover and go-to-definition on the argument show base `t()`, while the argument's type is still `5`. References from either binding include the argument once.

- **A possible reference is enough for Find References.** An argument name refers to every parameter it can select under Oak's analysis. Report the written name once per search, even if several calls receive it. In `f <- if (flag) a else b; f(w = 10)`, if `w` matches `width` in `a()` and `weight` in `b()`, a search from either parameter should find `w`. The same rule applies when `...` changes the match. Given `h <- function(width, weight, ...) c(width, weight)` and `pick <- function(...) h(w = 10, ...)`, `pick(width = 5)` leaves `w` for `weight` and `pick(weight = 5)` leaves it for `width`. A shared spelling alone is not a reference: lookup and argument matching must connect the call to the parameter.

- **Finding a reference does not justify a warning or an edit.** Warn about an abbreviation only when Oak can establish the partial match. A quick fix must also preserve argument matching after the edit. Rename must account for every possible reference and refuse if no consistent edit preserves the bindings and argument matches. R programs can inspect their own calls, so changing a name that the program observes as text is not by itself a reason to refuse Rename.

- **Never rename a use separately from a binding it may read.** From the cursor, follow each binding to its workspace uses and each use to all its possible bindings. If any of them lacks a site Oak can rewrite, refuse the whole edit. Even if all sites are editable, refuse when the rename would change which function a call selects. This happens when a call skips a non-function write to the name, and the rename would leave that write behind. One written name can carry two uses, as the argument `t` above does. Rename treats them as one site: it links every binding either use may read, and refuses if any of them can't be edited.

## Contract tests

Some analysis rules are pinned by a table-driven test. When a review or a bug report shows a program that breaks such a rule, add the program as a row first, then fix the code until the table passes. Don't patch the place the program goes through without adding the row. A deliberate exception is a row tagged with the rule that allows it; a difference that no stated rule allows is a bug or a decision for the human, not a new tag. A known bug that is pinned until it is fixed is marked as a known gap, with the right answer stated.

- A lazy body gets what top level gets for the same code: `test_conditional_attach_parity` in `crates/oak_db/src/tests/resolver/attach_parity.rs` runs each row at file scope, in a function and in a nested function.

- Sourcing a self-contained file gives the same answers: `test_conditional_attach_parity` in `crates/oak_db/src/tests/resolver/attach_parity.rs` runs each row at file scope on its own and when sourced by a file that binds only unrelated names.

## Repository Structure

The workspace's crates:

- **oak**: The `oak` binary. Serves `oak_lsp` over stdio with Oak's host specifics: R discovery, static completions from `oak_completion` and help from `oak_help_host`.
- **oak_lsp**: The R language server core shared by Ark and Oak, including transport, the main loop, state, background jobs and shared request handlers. Hosts implement `Handlers`. The `check_crate_graph` test in `oak_tidy` enforces the "No R" rule, along with the absence of a direct `tree-sitter` dependency and of `testing` features in release builds of the workspace.
- **oak_ide**: IDE features answered from Air's syntax tree and the semantic index: goto-definition, references, rename, the quick fix for abbreviated argument names, document and workspace symbols, signature help and help targets.
- **legacy_ide**: A stopgap until these features are ported to `oak_ide`. Tree-sitter-based IDE features for R, including folding and selection ranges, on-type indentation, code actions and diagnostics. Also provides the workspace symbol index and tree-sitter helpers used by Ark, and the document outline used as a reference in `oak_lsp`'s comparison tests. Does not depend on `oak_lsp`.
- **oak_completion**: Completions: recognizes the context at the cursor and answers with items.
- **oak_help**: Help for installed and workspace packages, rendered from Rd in R subprocesses and cached.
- **oak_help_host**: Hover, signature help and completion documentation from `oak_help`'s cache. Hosts forward requests and lifecycle callbacks from `Handlers` to `HelpHost`. Renders run in R subprocesses scheduled on the host's main loop. Each installed job carries the R build recorded by its package's library home environment, read when the job is built from a lookup or prefetch, or renders with the host's R if that build is unknown. A queued job whose home build has changed since is discarded before it starts. Workspace jobs use the host's R.
- **oak_index**: Builds the per-file semantic index for R: scopes, symbols, definitions, uses, control flow and effects.
- **oak_semantic**: Answers typed questions about a file through `SemanticModel`: lazy type inference and typed name lookup over `oak_db`.
- **oak_db**: The Salsa database of cross-file queries. Read-only: queries walk the input graph.
- **oak_diagnostics**: Builds diagnostic reports from the findings of `File::diagnostics()` and `SemanticModel::partial_argument_matches()`. Gives each report its code, message and locations. `check_file()` selects the reports a host publishes. `oak_db`, `oak_index` and `oak_semantic` must not depend on this crate, even for tests, so tests of rendered reports live here and build databases with `oak_db`'s `testing` fixtures.
- **oak_scan**: The write side of `oak_db`: scans the filesystem and package metadata and updates the Salsa inputs.
- **oak_package_metadata**: Readers for `DESCRIPTION`, `NAMESPACE` and `INDEX`.
- **oak_source**, **oak_srcref**, **oak_sidecar**: Recover package sources (CRAN and base R archives, srcrefs of installed packages) and package facts from R subprocesses.
- **oak_cache**: The on-disk directory cache these crates share.
- **oak_corpus**: Development binary for running Oak diagnostics on prepared R projects and comparing result files. Nothing depends on it.
- **oak_tidy**: Test-support checks: Salsa query inventory and accessor-caller snapshots, and the crate-graph check.
- **aether_lsp_utils**, **aether_path**, **aether_r_process**, **oak_core**, **oak_index_vec**, **stdext**: Support crates for LSP conversions, file identities, R subprocesses and extensions to the standard library.

### External dependencies (R parser)

The analysis crates (`oak_index`, `oak_db`, `oak_ide`, `oak_completion` and others) depend on the R parser from [posit-dev/air](https://github.com/posit-dev/air), pinned by git revision in the workspace `Cargo.toml`. The relevant crates are re-exported under `aether_` prefixes:

- **`aether_syntax`** (`air_r_syntax`): Typed CST nodes (`RIdentifier`, `RBinaryExpression`, `RFunctionDefinition`, etc.), `RSyntaxKind`, `RSyntaxNode`, `RSyntaxToken`.
- **`aether_parser`** (`air_r_parser`): `parse()` function that produces an `RRoot` CST.

Source code for these crates lives in `posit-dev/air` under `crates/air_r_syntax/` and `crates/air_r_parser/`. When looking up type definitions, AST node variants, or syntax kinds, consult that repository.

## Salsa queries

Changes to Salsa queries may require cycle handling and an updated `salsa_inventory` snapshot. Follow `doc/salsa.md` when changing a tracked query or code reachable from one.

## Common Development Commands

```sh
cargo build
just test          # cargo nextest run, then just render-docs
just test <name>   # Rust tests only
just render-docs   # render docs/ with Quarto, failing on warnings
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

`docs/` is a Quarto website. Render it with `quarto render docs` or preview it with `quarto preview docs`; the output in `docs/_site/` and `docs/.quarto/` is ignored. A full `just test` also renders it, through `just render-docs`, so it needs [Quarto](https://quarto.org/docs/get-started/) on the `PATH`. Quarto renders nothing, without an error, when the path to `docs/` contains a hidden directory, so `just render-docs` renders a temporary copy.

Each `DiagnosticKind` code has a page in `docs/diagnostics/`, named after the code. The catalogue tests in `crates/oak_diagnostics/tests/integration/catalogue.rs` fail when a page is missing or extra, or when a marked example on a page no longer produces the report it shows. When you add a kind, add it to `DiagnosticKind::ALL` and write its page.

Several places describe how the extensions find and start `oak`, their settings and their logs: the pages in `docs/`, `editors/code/README.md`, the extension sections of this file, the user-facing strings in `editors/code/package.json`, and the doc comments and error messages in `editors/code/src/` and `editors/zed/src/lib.rs`. When extension behavior or settings change, update every one of them.
