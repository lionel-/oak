//
// fetch_demand.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use oak_db::package_fetch_demand;
use salsa::plumbing::Revision;

use super::pool::AnalysisPool;
use crate::main_loop::CoreEvent;
use crate::main_loop::CoreSender;
use crate::state::WorldState;

/// Evaluate [`package_fetch_demand()`] on the analysis pool, then send
/// [`CoreEvent::FetchDemandReady`] with the revision it was evaluated at.
///
/// Demand depends on the semantic index of every workspace file. When those
/// are cold, as after a workspace scan lands, evaluating it parses and indexes
/// each file, which must not block the main loop. Once this task has run, the
/// main loop's own read of demand at the same revision is a memo hit.
///
/// A task that ends any other way sends [`CoreEvent::FetchDemandFailed`]: dropped
/// unrun or unwound by a cancellation, or panicking. A cancellation comes from
/// a write, whose refresh requests a new evaluation, but a panic doesn't
/// advance the revision, so without the event the scheduler would wait for it
/// until the next write.
pub(crate) fn evaluate_fetch_demand(state: &WorldState, pool: &AnalysisPool, core_tx: &CoreSender) {
    let report = DemandReport::new(core_tx.clone(), state.revision());

    pool.spawn(state.snapshot(), move |snapshot| {
        package_fetch_demand(snapshot.db());

        // Drop before reporting, so the main loop handling the event never
        // waits on this handle to write.
        drop(snapshot);
        report.evaluated();
    });
}

/// Sends the outcome of one demand evaluation when dropped. Moved into the
/// task's closure, so it also reports a closure the pool drops without running.
struct DemandReport {
    core_tx: CoreSender,
    revision: Revision,
    evaluated: bool,
}

impl DemandReport {
    fn new(core_tx: CoreSender, revision: Revision) -> Self {
        Self {
            core_tx,
            revision,
            evaluated: false,
        }
    }

    fn evaluated(mut self) {
        self.evaluated = true;
    }
}

impl Drop for DemandReport {
    fn drop(&mut self) {
        let event = if self.evaluated {
            CoreEvent::FetchDemandReady(self.revision)
        } else {
            CoreEvent::FetchDemandFailed(self.revision)
        };
        self.core_tx.send(event);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel as tokio_unbounded_channel;

    use super::DemandReport;
    use crate::harness::TestHandlers;
    use crate::main_loop::CoreEvent;
    use crate::main_loop::CoreSender;
    use crate::main_loop::Event;
    use crate::state::WorldState;

    #[test]
    fn test_report_sends_ready_once_evaluated() {
        let state = WorldState::default();
        let revision = state.revision();
        let (events_tx, mut events_rx) = tokio_unbounded_channel::<Event<TestHandlers>>();

        DemandReport::new(CoreSender::new(events_tx), revision).evaluated();

        let event = events_rx.try_recv().unwrap();
        assert!(matches!(
            event,
            Event::Core(CoreEvent::FetchDemandReady(sent)) if sent == revision
        ));
        assert!(events_rx.try_recv().is_err());
    }

    /// A report dropped without `evaluated()`, as when its closure is dropped
    /// unrun or unwinds, sends a failure.
    #[test]
    fn test_report_sends_failure_when_dropped_unevaluated() {
        let state = WorldState::default();
        let revision = state.revision();
        let (events_tx, mut events_rx) = tokio_unbounded_channel::<Event<TestHandlers>>();

        let task = {
            let report = DemandReport::new(CoreSender::new(events_tx), revision);
            move || report.evaluated()
        };
        drop(task);

        let event = events_rx.try_recv().unwrap();
        assert!(matches!(
            event,
            Event::Core(CoreEvent::FetchDemandFailed(sent)) if sent == revision
        ));
        assert!(events_rx.try_recv().is_err());
    }
}
