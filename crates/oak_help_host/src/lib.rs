//! Hover, signature help and completion documentation for language server
//! hosts, backed by [`oak_help::HelpCache`]. Missing pages can be rendered in R
//! subprocesses scheduled on the host's main loop.
//!
//! A host owns a [`HelpHost`] and forwards requests and lifecycle callbacks
//! from its [`oak_lsp::handlers::Handlers`] implementation. Its event type must
//! implement `From<HelpEvent>` so help events can be posted to the main loop.
//! The host unwraps those events and passes them to [`HelpHost::event()`].
//!
//! Renders run as connection tasks through
//! [`oak_lsp::handlers::EventContext::try_spawn()`]. When the connection stops,
//! each render cancels its R subprocess. [`oak_lsp::backend::serve()`] awaits
//! the render tasks before returning, so hosts need no separate render
//! teardown. On ordinary cancellation, a render kills and reaps R before its
//! task finishes. If a render unwinds, or killing or reaping R fails, R's
//! cleanup may be handed to a background thread that outlives `serve()`, or
//! skipped with a logged error.

mod help;
mod help_jobs;

pub use help::HelpHost;
pub use help::HostFallback;
pub use help::ResolveFallbackRequest;
pub use help::ResolvePatch;
pub use help_jobs::DemandEvent;
pub use help_jobs::HelpEvent;

#[cfg(test)]
mod tests;
