use std::sync::Arc;
use std::sync::Mutex;

/// Records the Salsa queries executed on the threads it is the default
/// subscriber of. Salsa logs each execution as an `INFO` event whose message
/// names the query and its key, e.g. `Package::names_(Id(c00))`.
#[derive(Clone, Default)]
pub(crate) struct QueryExecutions {
    executed: Arc<Mutex<Vec<String>>>,
}

impl QueryExecutions {
    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.executed.lock().unwrap())
    }

    /// Records queries on the current thread until the returned guard drops.
    /// This also covers queries across `await` points when the task stays on
    /// this thread.
    ///
    /// With only one dispatcher, `tracing` caches callsite interest from the
    /// thread that first uses the callsite. If that is an analysis pool thread
    /// without a subscriber, query events are disabled on this thread too.
    /// A second, inert dispatcher makes the cache consult all dispatchers,
    /// so each event can be checked against its thread's subscriber.
    pub(crate) fn set_default(&self) -> QueryExecutionsGuard {
        let inert = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let default = tracing::subscriber::set_default(self.clone());
        QueryExecutionsGuard {
            _default: default,
            _inert: inert,
        }
    }
}

pub(crate) struct QueryExecutionsGuard {
    _default: tracing::subscriber::DefaultGuard,
    _inert: tracing::Dispatch,
}

impl tracing::Subscriber for QueryExecutions {
    /// Salsa checks `tracing::enabled!()` before logging, which asks about a
    /// callsite of kind hint rather than event, so the filter can't require
    /// `Metadata::is_event()`.
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("salsa::")
    }

    fn new_span(&self, _attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageField(None);
        event.record(&mut message);
        let Some(message) = message.0 else {
            return;
        };
        if let Some(query) = message.strip_suffix(": executing query") {
            self.executed.lock().unwrap().push(query.to_string());
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct MessageField(Option<String>);

impl tracing::field::Visit for MessageField {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}
