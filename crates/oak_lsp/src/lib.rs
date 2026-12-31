//! The R language server core shared by Ark and Oak.
//!
//! This crate provides the following components.
//!
//! - LSP transport ([`backend`]) and the main loop ([`main_loop`]).
//! - Document, workspace and configuration state ([`state`], [`state_handlers`],
//!   [`config`]).
//! - Background diagnostics scheduling ([`analysis`]).
//! - Workspace and library scan scheduling in the main loop, source fetching
//!   ([`sources`]), package facts from R subprocesses ([`sidecar`]), separate
//!   source and stub paths per installed copy (`install_cache`), and R library
//!   resolution ([`environments`]).
//! - Shared request handlers that do not require an embedded R session
//!   ([`handlers`]).
//! - Hover and signature help with optional host-supplied documentation
//!   ([`help_handlers`]), and help page parsing ([`help`]).
//!
//! A host implements [`handlers::Handlers`] to handle custom requests and
//! events and to override standard requests. A host with an embedded R
//! session can override completion, hover and signature help to consult it.
//!
//! Tree-sitter-based features use `legacy_ide`. Go to definition, find
//! references, rename, quick fixes, hover and signature help use `oak_ide`.
//!
//! The dependency graph must exclude `ark`, `harp` and `libr`, which provide
//! the embedded R session. The `check_crate_graph` test in `oak_tidy` checks
//! this exclusion, including build and dev-dependencies, with all features
//! and for all target platforms. It also rejects `tree-sitter` as a direct
//! dependency of this crate. This constraint does not prohibit separate R
//! processes used for library resolution and package facts. The
//! `check_oak_lsp_legacy_ide_items()` test in `oak_tidy` limits the `legacy_ide`
//! items this crate names to an allowlist of APIs that hide tree-sitter types
//! from callers.
//!
//! The `testing` feature exposes `harness` and the helpers in `tests` to
//! other crates' tests and benchmarks. It also changes the server: `serve()`
//! registers the `ark/testPanic*` custom methods, which panic on request, and
//! `stdext/testing` makes the watchdog abort the process on a stuck main-loop
//! tick. Enable it only through dev-dependencies, so that feature unification
//! never turns it on in a server binary.

pub mod analysis;
pub mod backend;
pub mod capabilities;
pub mod config;
mod connection;
mod content_changes;
pub mod document_symbols;
pub mod environments;
pub mod find_references;
pub mod goto_definition;
pub mod handlers;
#[cfg(any(test, feature = "testing"))]
#[allow(
    clippy::disallowed_methods,
    reason = "The test editor's peer tasks run in tests, which install no aborting panic hook"
)]
pub mod harness;
pub mod help;
pub mod help_handlers;
mod install_cache;
mod io_pool;
pub mod main_loop;
mod markdown;
pub mod open_file;
mod panic;
mod pending;
mod quick_fixes;
pub mod rename;
pub mod sidecar;
pub mod sources;
pub mod state;
pub mod state_handlers;
#[cfg(any(test, feature = "testing"))]
pub mod tests;
pub mod traits;
mod watchdog;
pub mod workspace_symbols;

// The exported macros below expand in the calling crate, which may not depend
// on these crates directly.
#[doc(hidden)]
pub use tower_lsp_server as _tower_lsp_server;
#[doc(hidden)]
pub use tracing as _tracing;

// These send LSP messages in a non-async and non-blocking way.
// The LOG level is not timestamped so we're not using it.
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)+) => ($crate::_log!($crate::_tower_lsp_server::ls_types::MessageType::INFO, $($arg)+))
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)+) => ($crate::_log!($crate::_tower_lsp_server::ls_types::MessageType::WARNING, $($arg)+))
}
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)+) => ($crate::_log!($crate::_tower_lsp_server::ls_types::MessageType::ERROR, $($arg)+))
}
#[doc(hidden)]
#[macro_export]
macro_rules! _log {
    ($lvl:expr, $($arg:tt)+) => ({
        $crate::main_loop::log($lvl, format!($($arg)+));
    });
}

// Gated on `RUST_LOG` because the client channel has no trace level of its own.
#[macro_export]
macro_rules! log_trace {
    ($($arg:tt)+) => ({
        if $crate::trace_enabled!() {
            $crate::_log!($crate::_tower_lsp_server::ls_types::MessageType::INFO, $($arg)+)
        }
    })
}

/// Reports whether a trace event at the invocation site would be recorded, so
/// callers can avoid constructing trace-only payloads when no layer would
/// consume them.
///
/// This must be a macro because `tracing::enabled!()` registers interest in the
/// invoking module. A function would apply module-scoped `RUST_LOG` directives
/// to `oak_lsp` instead of the caller.
#[macro_export]
macro_rules! trace_enabled {
    () => {
        $crate::_tracing::enabled!($crate::_tracing::Level::TRACE)
    };
}
