//
// analysis.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! Background analysis, the only place a salsa db handle lives off the main
//! loop.
//!
//! Two things maintain that invariant: [`WorldStateSnapshot`] is built only in
//! this module, and `OakDatabase` isn't `Clone`.

use std::panic::AssertUnwindSafe;

mod fetch_demand;
mod metrics;
mod package_names;
mod pool;
mod refresh;
mod snapshot;

pub(crate) use fetch_demand::evaluate_fetch_demand;
pub use metrics::DiagnosticsMetrics;
pub(crate) use package_names::warm_package_names;
pub(crate) use pool::AnalysisPool;
#[cfg(any(test, feature = "testing"))]
pub use pool::PoolMetrics;
#[cfg(any(test, feature = "testing"))]
pub use pool::MAX_ANALYSIS_THREADS_ENV_VAR;
#[cfg(any(test, feature = "testing"))]
pub(crate) use refresh::is_console_input;
#[cfg(any(test, feature = "testing"))]
pub(crate) use refresh::is_testthat_path;
pub use refresh::DiagnosticsReady;
pub(crate) use refresh::DiagnosticsState;
pub use snapshot::WorldStateSnapshot;

/// Run `f`, swallowing a salsa cancellation as `None`. Any other panic propagates.
pub(crate) fn catch_cancellation<T>(f: impl FnOnce() -> T) -> Option<T> {
    salsa::Cancelled::catch(AssertUnwindSafe(f)).ok()
}
