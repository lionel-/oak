# Arguments select Rust tests and skip the docs render.
# Run the tests, then render the docs site
test *ARGS:
  #!/usr/bin/env bash
  set -u
  status=0
  cargo nextest run --no-fail-fast {{ARGS}} || status=$?
  if {{ if ARGS == "" { "true" } else { "false" } }}; then
    {{quote(just_executable())}} render-docs || status=$?
  fi
  exit "$status"

# Quarto renders nothing, and still succeeds, for a project whose path contains
# a hidden directory, such as a worktree under `.delta/`. So this renders a copy
# in a temporary directory. It fails if Quarto fails or warns, for example about
# a link it can't resolve, or if the site is missing.
# Render the docs site to check it, without keeping the output
render-docs:
  #!/usr/bin/env bash
  set -euo pipefail
  if ! command -v quarto > /dev/null; then
    echo "Rendering the docs needs Quarto on the PATH: https://quarto.org/docs/get-started/" >&2
    exit 1
  fi
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  cp -R docs "$tmp/docs"
  rm -rf "$tmp/docs/_site" "$tmp/docs/.quarto"
  if ! quarto render "$tmp/docs" > "$tmp/render.log" 2>&1; then
    cat "$tmp/render.log" >&2
    exit 1
  fi
  if grep "WARN" "$tmp/render.log" >&2; then
    exit 1
  fi
  if [ ! -f "$tmp/docs/_site/diagnostics/index.html" ]; then
    echo "Quarto rendered no site from docs/" >&2
    exit 1
  fi

# Rewrite the diagnostic snapshots in place
test-insta-diagnostics:
  INSTA_UPDATE=always cargo nextest run -p oak_diagnostics test_diagnostic_

# See `crates/oak_db/fuzz/README.md` for testing responsibilities and workflows.
# Fuzz Salsa cycle handling across workspaces, entry queries, and edit histories
fuzz:
  cargo nextest run --no-fail-fast -p oak_db --run-ignored only -E 'test(/^tests::fuzz::test_block_/)'

# `SEED` accepts any decimal `u64`; `0` through `5` are the standard suite blocks.
# Replay one deterministic fuzz block with operation tracing
fuzz-replay-seed SEED:
  OAK_FUZZ_SEED={{SEED}} OAK_FUZZ_TRACE=1 cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_replay_block)'

# `PATH` is relative to the repository root, while the test runs in `crates/oak_db`.
# Replay one saved scenario with operation tracing
fuzz-replay-scenario PATH:
  OAK_FUZZ_SCENARIO={{quote(absolute_path(PATH))}} OAK_FUZZ_TRACE=1 cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_replay_scenario)'

# `PATH` is relative to the repository root, while the test runs in `crates/oak_db`.
fuzz-replay-semantic PATH:
  OAK_FUZZ_SCENARIO={{quote(absolute_path(PATH))}} OAK_FUZZ_TRACE=1 cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_replay_semantic_scenario)'

# `PATH` is relative to the repository root, while the test runs in
# `crates/oak_db`. Tracing is off because shrinking can compare hundreds of
# candidates. The final reduced scenario is reported.
# Reduce a saved semantic mismatch
fuzz-reduce-semantic PATH:
  OAK_FUZZ_SCENARIO={{quote(absolute_path(PATH))}} cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_reduce_semantic_scenario)'

# `DIR` is relative to the repository root, while the test runs in `crates/oak_db`.
# Compare each JSON scenario in a corpus against a fresh database
fuzz-sweep-semantic DIR:
  OAK_FUZZ_CORPUS={{quote(absolute_path(DIR))}} cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_sweep_semantic_corpus)'

# Write the deterministic seed corpus to disk for the cargo-fuzz driver
fuzz-corpus:
  OAK_FUZZ_CORPUS=fuzz/corpus/scenario cargo nextest run --no-capture -p oak_db --run-ignored only -E 'test(=tests::fuzz::test_write_seed_corpus)'

# ASan completes fewer than 50 runs in five minutes here, versus about 500 per
# second without it, likely because `stacker::maybe_grow()` switches stacks.
# `-s none` disables ASan but retains coverage instrumentation.
# `-timeout` overrides libFuzzer's 1200s default.
# Run coverage-guided fuzzing without AddressSanitizer
fuzz-explore: fuzz-corpus
  cd crates/oak_db/fuzz && cargo +nightly fuzz run -s none scenario corpus/scenario -- -runs=100000 -max_len=32768 -timeout=20

# Analyze prepared projects with the current Oak build.
[no-cd]
[positional-arguments]
corpus-run *ARGS:
  @cd {{quote(justfile_directory())}} && cargo build --quiet --release -p oak_corpus
  @{{quote(justfile_directory() / "target/release/oak_corpus")}} run "$@"

# Compare two completed corpus runs.
[no-cd]
corpus-compare BEFORE AFTER:
  @cd {{quote(justfile_directory())}} && cargo build --quiet --release -p oak_corpus
  @{{quote(justfile_directory() / "target/release/oak_corpus")}} compare {{quote(BEFORE)}} {{quote(AFTER)}}

# The benchmarks drive `oak_lsp::harness`, which requires the `testing` feature.
# Run diagnostics, navigation, type_hover and workspace_symbols without retaining a
# Criterion baseline.
bench *ARGS: bench-fixtures
  @cargo bench --quiet -p oak_lsp --features testing --bench diagnostics --bench navigation --bench type_hover --bench workspace_symbols -- --quiet --discard-baseline --warm-up-time 1 --measurement-time 3 {{ARGS}}

# Run with explicit Criterion comparison arguments, for example:
# `just bench-compare -- --save-baseline main` or
# `just bench-compare -- --baseline main`.
bench-compare *ARGS: bench-fixtures
  @cargo bench --quiet -p oak_lsp --features testing --bench diagnostics --bench navigation --bench type_hover --bench workspace_symbols {{ARGS}}

# Download the pinned dplyr corpus and its CRAN imports to the shared fixtures
# directory (see `crates/oak_lsp/src/tests/fixtures.rs`). `bench` and
# `bench-compare` run this first, as a separate process, so measured runs
# never use the network. Fixtures that are already present are not
# downloaded again.
bench-fixtures:
  @cargo bench --quiet -p oak_lsp --features testing --bench diagnostics -- --populate

clippy:
  cargo clippy --workspace --all-targets --all-features -- -D warnings
  # `testing` can hide problems in the plain build.
  cargo clippy --workspace --all-targets -- -D warnings

# Reformat source files. `.rustfmt.toml` uses nightly-only options.
format:
  #!/usr/bin/env bash
  set -euo pipefail
  cargo +nightly fmt --all
  # Fall back to the Air binary bundled with the Positron or VS Code extension
  air=$(command -v air || ls -t ~/.positron/extensions/posit.air-vscode-*/bundled/bin/air ~/.vscode/extensions/posit.air-vscode-*/bundled/bin/air 2>/dev/null | head -1 || true)
  if [ -z "$air" ]; then
    echo "Air not found. Install it from https://posit-dev.github.io/air/cli.html" >&2
    exit 1
  fi
  "$air" format .

# Reject direct or transitive dependencies on `ark`, `harp` or `libr`.
check-crate-graph:
  scripts/check-crate-graph
