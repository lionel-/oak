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

# Build against the Ark checkout at ARK instead of the pinned revision
patch-ark ARK:
  scripts/patch-ark "{{ARK}}"

# Return to the pinned Ark revision
unpatch-ark:
  rm -f .cargo/config.toml
  cargo update --workspace
