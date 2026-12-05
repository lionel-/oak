//! Hover, signature help and completion documentation for language server
//! hosts, backed by [`oak_help::HelpCache`]. Missing pages can be rendered in R
//! subprocesses scheduled on the host's main loop.
//!
//! A host owns a [`HelpHost`] and forwards requests and lifecycle callbacks
//! from its [`oak_lsp::handlers::Handlers`] implementation. Its event type must
//! implement `From<HelpEvent>` so help events can be posted to the main loop.
//! The host unwraps those events and passes them to [`HelpHost::event()`].
//!
//! Connect the [`HelpWorkers`] returned by [`HelpHost::workers()`] in the
//! `on_start` hook of [`oak_lsp::backend::serve()`]. After `serve()` returns,
//! await [`HelpWorkers::shutdown()`] so render tasks finish before the cache
//! and runtime are dropped.

mod help;
mod help_jobs;

pub use help::HelpHost;
pub use help_jobs::DemandEvent;
pub use help_jobs::HelpEvent;
pub use help_jobs::HelpWorkers;

#[cfg(test)]
mod tests;
