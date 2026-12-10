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
        StepEvaluation,
        AlternativeBuild,
        AlternativeChain,
        TailExpansion,
        SourceCallView,
        SourceCallBinding,
        VisibleLayerResolution,
        FileLayerBinding,
        LayerSupplier,
        PackageConsultation,
        ReexportChain,
        ReexportHop,
        DefiningRoute,
    }

    /// Work counted on this thread since the last [`reset_lookup_counts()`].
    ///
    /// Each field counts one kind of work on its own terms. Several nest: a
    /// step evaluation can call helpers counted here, and a helper can call
    /// another. Nested counts are not independent units of work, so don't sum
    /// fields. The nesting:
    ///
    /// - A goto step for a loader sibling or an alternative's layer makes one
    ///   `visible_layer_resolutions`, which reads one `file_layer_bindings`
    ///   for a file layer.
    /// - A report step for an alternative's layer makes one
    ///   `package_consultations` and one `layer_suppliers`. A layer supplier
    ///   reads one `file_layer_bindings` for a file layer, and makes one
    ///   `reexport_chains` plus at most one `defining_routes` for a package
    ///   layer. A consultation makes one `reexport_chains` for a layer bound
    ///   to a package.
    /// - Each `reexport_chains` adds its `reexport_hops`.
    /// - Each `alternative_builds` adds its `alternative_chains` and the
    ///   `tail_expansions` those chains need. Tracked queries it reads, such
    ///   as `File::inherited_layers()`, add `tail_expansions` and
    ///   `source_call_views` only when they execute.
    /// - Each file layer binding of a sourcing file adds its
    ///   `source_call_bindings`.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct LookupCounts {
        /// Scopes and layers a reader evaluates for the name at a use, the same
        /// way in goto ([`File::resolve_at()`](crate::File::resolve_at)) and
        /// the report ([`File::suppliers_at()`](crate::File::suppliers_at)):
        /// one per lexical scope, one for the file's own top level and one
        /// per loader sibling of the environment walk, and one per position of
        /// each alternative's layer chain the walk reaches, including attach
        /// gaps (`LookupLayer::UnknownAttaches`) and possible attaches.
        pub step_evaluations: usize,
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
        /// file, by the tracked `File::inherited_layers()`.
        pub source_call_views: usize,
        /// Calls from `SourceCallView::binding()` to the tracked
        /// `File::binding_at_source_call()`, one per call of the view,
        /// counted whether or not Salsa answers from memo.
        pub source_call_bindings: usize,
        /// Calls to `resolve_visible_layer()`, goto's evaluation of one layer,
        /// and to `resolve_lazy_layer()`, the tracked `File::resolve()`'s.
        pub visible_layer_resolutions: usize,
        /// File layers read by `file_layer_binding()`: a sibling's end-of-file
        /// exports or a sourcing file's bindings at its calls. Package layers,
        /// which it answers with `None`, are not counted.
        pub file_layer_bindings: usize,
        /// Calls to `layer_supplier()`, the report's evidence for one layer.
        pub layer_suppliers: usize,
        /// Calls to `consult_packages()`, which records the installed packages
        /// on a layer's re-export chain for the report.
        pub package_consultations: usize,
        /// Calls to `Package::reexport_chain()`, from any caller.
        pub reexport_chains: usize,
        /// `importFrom()` hops those calls followed: the packages each chain
        /// holds after its first.
        pub reexport_hops: usize,
        /// Calls to `defining_route()`, which trims a re-export chain to the
        /// package holding a resolved definition.
        pub defining_routes: usize,
    }

    thread_local! {
        static COUNTS: Cell<LookupCounts> = Cell::new(LookupCounts::default());
    }

    /// Record `amount` units of `work`.
    pub(crate) fn count_many(work: Work, amount: usize) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            let field = match work {
                Work::StepEvaluation => &mut current.step_evaluations,
                Work::AlternativeBuild => &mut current.alternative_builds,
                Work::AlternativeChain => &mut current.alternative_chains,
                Work::TailExpansion => &mut current.tail_expansions,
                Work::SourceCallView => &mut current.source_call_views,
                Work::SourceCallBinding => &mut current.source_call_bindings,
                Work::VisibleLayerResolution => &mut current.visible_layer_resolutions,
                Work::FileLayerBinding => &mut current.file_layer_bindings,
                Work::LayerSupplier => &mut current.layer_suppliers,
                Work::PackageConsultation => &mut current.package_consultations,
                Work::ReexportChain => &mut current.reexport_chains,
                Work::ReexportHop => &mut current.reexport_hops,
                Work::DefiningRoute => &mut current.defining_routes,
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
