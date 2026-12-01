# Run the tests
test *ARGS:
  cargo nextest run --no-fail-fast {{ARGS}}

clippy:
  cargo clippy --workspace --all-targets --all-features -- -D warnings

# Reformat source files. `.rustfmt.toml` uses nightly-only options.
format:
  cargo +nightly fmt --all

# Reject direct or transitive dependencies on `ark`, `harp` or `libr`.
check-crate-graph:
  scripts/check-crate-graph
