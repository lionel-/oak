//! A trace of the steps [`place_load()`] reads for one use, so tests can pin
//! how far the value path walks even where every step's value is `Unknown`.
//! Exists only with the `testing` feature.

use std::cell::Cell;
use std::cell::RefCell;

use oak_db::Db;
use oak_db::File;
use oak_db::Scope;
use oak_semantic::semantic_index::UseId;

use crate::place::Definedness;
use crate::place::Place;
use crate::place_load::place_load;

thread_local! {
    /// `None` outside [`value_steps()`], so other reads record nothing.
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
    /// The number of `place_load()` calls running on this thread.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct Trace {
    steps: Vec<String>,
    /// [`DEPTH`] when the trace started. Only the steps of the `place_load()`
    /// call one level below are recorded.
    depth: usize,
}

/// The steps `place_load()` folds into the type of the use `use_id` of
/// `scope`, in the order the walk delivers them. Each step is described as
/// `<label>: <definedness>`, with the label from
/// [`oak_db::ValueStep::label()`] and the definedness of what that step
/// contributes (`undefined`, `possible` or `definite`). The start of each
/// path is recorded as `own chain` or `chain from <sourcing file>`, and a
/// reached attach gap as `attach gap: possible`. A step the walk hands to
/// several paths, such as this file's own top level, is listed on each path
/// that reaches it, wherever on the path it comes.
/// Steps the fold doesn't read, behind a step whose contribution is
/// definite, are not listed.
///
/// Inferring the definitions that reach a step can call `place_load()` for
/// other uses, unless Salsa answers from memo. Those nested calls are not
/// recorded, so the trace doesn't depend on what is memoized.
pub fn value_steps<'db>(db: &'db dyn Db, scope: Scope<'db>, use_id: UseId) -> Vec<String> {
    let recording = Recording::start();
    place_load(db, scope, use_id);
    recording.finish()
}

/// Installs a trace and restores the previous one when dropped, including
/// when `place_load()` unwinds, as on Salsa cancellation.
struct Recording {
    previous: Option<Trace>,
}

impl Recording {
    fn start() -> Self {
        let trace = Trace {
            steps: Vec::new(),
            depth: DEPTH.with(Cell::get),
        };
        let previous = TRACE.with(|current| current.replace(Some(trace)));
        Self { previous }
    }

    fn finish(self) -> Vec<String> {
        let trace = TRACE.with(|current| current.take());
        trace.map(|trace| trace.steps).unwrap_or_default()
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TRACE.with(|current| current.replace(previous));
    }
}

/// Marks a running `place_load()` call until dropped, so the trace can tell
/// the requested lookup from nested ones.
pub(crate) struct Lookup(());

impl Lookup {
    pub(crate) fn enter() -> Self {
        DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self(())
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

/// Add a step and what it contributes. `label` is rendered only when a trace
/// records the step.
pub(crate) fn record_step(label: impl FnOnce() -> String, place: &Place<'_>) {
    let definedness = match place {
        Place::Undefined => "undefined",
        Place::Defined {
            definedness: Definedness::AlwaysDefined,
            ..
        } => "definite",
        Place::Defined {
            definedness: Definedness::PossiblyUndefined,
            ..
        } => "possible",
    };
    with_trace(|trace| trace.steps.push(format!("{}: {definedness}", label())));
}

/// Add the start of the path from `sourcing_file`.
pub(crate) fn record_path(db: &dyn Db, sourcing_file: Option<File>) {
    with_trace(|trace| {
        let path = match sourcing_file {
            Some(file) => format!("chain from {}", file_name(db, file)),
            None => String::from("own chain"),
        };
        trace.steps.push(path);
    });
}

/// Run `record` on the trace when [`value_steps()`] is running and the
/// current `place_load()` call is the lookup it requested.
fn with_trace(record: impl FnOnce(&mut Trace)) {
    let depth = DEPTH.with(Cell::get);
    TRACE.with(|current| {
        let mut current = current.borrow_mut();
        let Some(trace) = current.as_mut() else {
            return;
        };
        if depth == trace.depth + 1 {
            record(trace);
        }
    });
}

fn file_name(db: &dyn Db, file: File) -> String {
    let path = file.path(db);
    match path.file_name() {
        Some(name) => name.to_string(),
        None => path.to_string(),
    }
}
