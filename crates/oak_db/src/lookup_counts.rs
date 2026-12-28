//! Counts of the untracked work that name lookup at a use does, so tests can
//! pin how much of it a query performs.
//!
//! Counting exists only with the `testing` feature or in this crate's tests.
//! Call sites use [`count_work!`], which expands to nothing otherwise, so the
//! counters are compiled out of other builds rather than inlined away.
//!
//! Counts are per thread, and Salsa runs queries on the calling thread, so a
//! test reads the work of its own queries. Tracked queries that a warm
//! database answers from memo do not run their bodies again, so counted work
//! inside them only appears cold.
//!
//! Another crate counts its own work in the same record through
//! `oak_db::count_lookup_work()`, which `oak_db` exports only with its
//! `testing` feature. That crate forwards a `testing` feature of its own to
//! `oak_db/testing` and puts each call under `#[cfg(feature = "testing")]`.

/// Record one unit of `Work::$work`, or `$amount` units, when counting is
/// compiled in. Otherwise expands to nothing, and `$amount` is not evaluated.
#[cfg(any(test, feature = "testing"))]
macro_rules! count_work {
    ($work:ident) => {
        $crate::lookup_counts::count_many($crate::lookup_counts::Work::$work, 1)
    };
    ($work:ident, $amount:expr) => {
        $crate::lookup_counts::count_many($crate::lookup_counts::Work::$work, $amount)
    };
}

#[cfg(not(any(test, feature = "testing")))]
macro_rules! count_work {
    ($work:ident) => {};
    ($work:ident, $amount:expr) => {};
}

pub(crate) use count_work;
#[cfg(feature = "testing")]
pub use counting::count_lookup_work;
#[cfg(any(test, feature = "testing"))]
pub(crate) use counting::count_many;
#[cfg(any(test, feature = "testing"))]
pub use counting::lookup_counts;
#[cfg(any(test, feature = "testing"))]
pub use counting::reset_lookup_counts;
#[cfg(any(test, feature = "testing"))]
pub use counting::LookupCounts;
#[cfg(any(test, feature = "testing"))]
pub use counting::Work;

#[cfg(any(test, feature = "testing"))]
mod counting {
    use std::cell::Cell;

    /// A kind of counted work, one per field of [`LookupCounts`].
    #[derive(Debug, Clone, Copy)]
    pub enum Work {
        SnapshotComparison,
        StepEvaluation,
        AttachReplay,
        AlternativeBuild,
        AlternativeChain,
        TailExpansion,
        SourceCallView,
        SourceCallBinding,
        SourceCallCandidates,
        FileLayerBinding,
        ReexportChain,
        ReexportHop,
        DefiningRoute,
        LoadContext,
        /// Counted only from `oak_semantic`, through [`count_lookup_work()`].
        #[cfg(feature = "testing")]
        EndOfFileRead,
    }

    /// Work counted on this thread since the last [`reset_lookup_counts()`].
    ///
    /// Each field counts one kind of work on its own terms. Several nest: a
    /// step evaluation can call helpers counted here, and a helper can call
    /// another. Nested counts are not independent units of work, so don't sum
    /// fields. The nesting:
    ///
    /// - A step of the lookup walk for a loader sibling or an alternative's
    ///   file layer reads one `file_layer_bindings`.
    /// - The report consults one `reexport_chains` for each step of its walk
    ///   on a layer bound to an installed or workspace package, and its route
    ///   for a step with definitions makes one `defining_routes`.
    /// - The value reader of `oak_semantic` makes one `end_of_file_reads` for
    ///   each step it reads at the end of a file: a loader sibling, or a file
    ///   layer read lazily or on the file's own path.
    /// - Each `reexport_chains` adds its `reexport_hops`.
    /// - Each `alternative_builds` adds its `alternative_chains` and the
    ///   `tail_expansions` those chains need. Tracked queries it reads, such
    ///   as `File::inherited_layers()`, add `tail_expansions` and
    ///   `source_call_views` only when they execute.
    /// - Each check of the bindings at a sourcing call adds its
    ///   `source_call_bindings`, and each read of its candidates its
    ///   `source_call_candidates`.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct LookupCounts {
        /// Pairs compared by `Scope::same_lookup()`.
        pub snapshot_comparisons: usize,
        /// Scopes and layers evaluated for a name: one per lexical scope, one
        /// for the file's own top level and one per loader sibling of the
        /// environment walk, and one per position of each alternative's layer
        /// chain the walk reaches, including attach gaps
        /// (`LookupLayer::UnknownAttaches`) and possible attaches. The lookup
        /// walk counts them for navigation, the supplier report and the
        /// value reader
        /// ([`UseLookup::walk_values()`](crate::UseLookup::walk_values)).
        pub step_evaluations: usize,
        /// Attach bands reached through replay, including memo hits.
        pub attach_replays: usize,
        /// Calls to `File::lookup_alternatives_in()`, which builds the layer
        /// chains behind `UseLookup::alternatives()`.
        pub alternative_builds: usize,
        /// Layer chains those calls returned: the file's own fallback chain and
        /// one per sourcing call and search-path tail.
        pub alternative_chains: usize,
        /// Calls to `SearchPathTail::layers()`, which expands a search-path
        /// tail into its package layers, wherever a chain is assembled.
        pub tail_expansions: usize,
        /// `SourceCallView`s built for the `source()` calls of a sourcing
        /// file by `File::inherited_layers()` or `File::lazy_source_calls()`.
        pub source_call_views: usize,
        /// Reads of a `SourceCallView`'s bindings at each of its calls, one
        /// per call of the view, counted whether or not Salsa answers from
        /// memo: the tracked `File::source_call_binds()` that the walk reads
        /// for a sourcing-call step's coverage
        /// (`SourceCallView::binds()`), or `File::binding_at_source_call()`
        /// for effect resolution (`SourceCallView::binding()`).
        pub source_call_bindings: usize,
        /// Reads of `File::binding_at_source_call()` for a sourcing-call
        /// step's candidates (`SourceCallView::definitions()`), one per call
        /// of the view, by a reader that asks for candidates: goto and the
        /// report.
        pub source_call_candidates: usize,
        /// File layer checks: end-of-file exports, bindings at a sourcing
        /// call, or the presence of later writes. An empty suffix costs a
        /// check but no step. Package layers are not counted.
        pub file_layer_bindings: usize,
        /// Calls to `Package::reexport_chain()`, from any caller.
        pub reexport_chains: usize,
        /// `importFrom()` hops those calls followed: the packages each chain
        /// holds after its first.
        pub reexport_hops: usize,
        /// Calls to `defining_route()`, which trims a re-export chain to the
        /// package holding a resolved definition.
        pub defining_routes: usize,
        /// Calls to `load_context()`, which rebuilds a file's loader
        /// environments, from any caller. Tracked queries that call it, such
        /// as `File::cross_file_layers()`, add to it only when they execute.
        pub load_contexts: usize,
        /// Reads of the tracked `end_of_file_place()` in `oak_semantic`, the
        /// value of a file's binding after its top level has run, counted
        /// whether or not Salsa answers from memo.
        pub end_of_file_reads: usize,
    }

    thread_local! {
        static COUNTS: Cell<LookupCounts> = Cell::new(LookupCounts::default());
    }

    /// Record `amount` units of `work`.
    pub(crate) fn count_many(work: Work, amount: usize) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            let field = match work {
                Work::SnapshotComparison => &mut current.snapshot_comparisons,
                Work::StepEvaluation => &mut current.step_evaluations,
                Work::AttachReplay => &mut current.attach_replays,
                Work::AlternativeBuild => &mut current.alternative_builds,
                Work::AlternativeChain => &mut current.alternative_chains,
                Work::TailExpansion => &mut current.tail_expansions,
                Work::SourceCallView => &mut current.source_call_views,
                Work::SourceCallBinding => &mut current.source_call_bindings,
                Work::SourceCallCandidates => &mut current.source_call_candidates,
                Work::FileLayerBinding => &mut current.file_layer_bindings,
                Work::ReexportChain => &mut current.reexport_chains,
                Work::ReexportHop => &mut current.reexport_hops,
                Work::DefiningRoute => &mut current.defining_routes,
                Work::LoadContext => &mut current.load_contexts,
                #[cfg(feature = "testing")]
                Work::EndOfFileRead => &mut current.end_of_file_reads,
            };
            *field += amount;
            counts.set(current);
        });
    }

    /// Record one unit of `work` from another crate.
    #[cfg(feature = "testing")]
    pub fn count_lookup_work(work: Work) {
        count_many(work, 1);
    }

    /// The work counted on this thread since the last reset.
    pub fn lookup_counts() -> LookupCounts {
        COUNTS.with(Cell::get)
    }

    /// Start counting from zero on this thread.
    pub fn reset_lookup_counts() {
        COUNTS.with(|counts| counts.set(LookupCounts::default()));
    }
}
