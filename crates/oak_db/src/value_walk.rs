//! Name lookup at a use for a reader of values, projected from the
//! [`LookupWalk`].

use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;

use crate::imports::attached_package_may_bind;
use crate::lookup_walk::Coverage;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::Step;
use crate::lookup_walk::StopRule;
use crate::lookup_walk::Visit;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::File;
use crate::Name;
use crate::SourceCallView;

/// As of when a step's writes describe the value at the use. The walk
/// assigns it from the step's role on its path, so a reader of values never
/// infers it from a layer's kind, its certainty or a definition's file.
#[derive(Clone)]
pub enum StepView<'db> {
    /// The bindings of `scope` that reach the use, read at the use: a
    /// lexical scope or this file's own top level. A write that resolves to
    /// no definition still binds the name, to an unknown value.
    Bindings {
        scope: ScopeId,
        bindings: &'db Bindings,
    },
    /// `file`'s bindings after its top level has run: a loader sibling, a
    /// file layer of the file's own path, or a file layer of a sourcing path
    /// read by a lazy use.
    EndOfFile(File),
    /// A file layer of a sourcing path read by an eager use. The use runs
    /// while a `source()` call of its file runs, so `file`'s end-of-file
    /// writes can postdate it, as in
    /// `x <- 1L; load <- function() source("defs.R"); load(); x <- "after"`.
    /// They say only that the file may bind the name.
    EagerFile(File),
    /// A sourcing file seen at its `source()` calls.
    SourceCall(SourceCallView),
    /// A package layer. Package values are not modeled.
    Package,
}

/// One step of a use's lookup, as a reader of values sees it.
pub struct ValueStep<'db> {
    pub view: StepView<'db>,
    /// Whether the step may bind the name: some write reaches the use, the
    /// scope binds it on every path, or the package's export metadata or an
    /// unread attach leaves room for a binding. A step that doesn't bind the
    /// name contributes nothing to the value.
    pub binds: bool,
    /// Whether the step binds the name on every path and is certainly in
    /// front of the use, so that the walk visits nothing after it on its
    /// path: the step's coverage, the same for every reader of the walk.
    pub definite: bool,
    #[cfg(feature = "testing")]
    label: StepLabel,
}

impl ValueStep<'_> {
    /// The step as tests name it, rendered on each call ([`StepLabel`]).
    #[cfg(feature = "testing")]
    pub fn label(&self, db: &dyn Db) -> String {
        self.label.render(db)
    }
}

/// What a reader of values projects from a use's lookup, in lookup order. The
/// use's non-file scopes come first, before any path begins. Each path then
/// comes whole after [`ValueVisit::path()`]. See [`LookupWalk`] for the
/// paths it leaves out.
pub trait ValueVisit<'db> {
    fn step(&mut self, step: ValueStep<'db>);

    /// A path after the lexical scopes begins: the file's own context, with
    /// `sourcing_file` `None`, or the context of a file that sources this
    /// one.
    fn path(&mut self, sourcing_file: Option<File>);

    /// The path reached an attach gap: packages that an unread attach or
    /// `Depends` list might have added. A gap is not a step.
    fn gap(&mut self);
}

impl<'db> UseLookup<'db> {
    /// Walk this use's lookup for a reader of values.
    pub fn walk_values(self, visit: &mut impl ValueVisit<'db>) {
        let mut projection = ValueProjection {
            db: self.db(),
            name: self.name(),
            visit,
        };
        LookupWalk::at_use(self, StopRule::Coverage).run(&mut projection);
    }
}

/// The value reader's projection of a [`LookupWalk`]. It reads every package
/// step's export claim, so that a package step that isn't certainly in front
/// of the use, with a pattern, conditional or lazy-data claim, still binds
/// the name possibly.
pub(crate) struct ValueProjection<'a, 'db, V> {
    db: &'db dyn Db,
    name: Name<'db>,
    visit: &'a mut V,
}

impl<'db, V: ValueVisit<'db>> Visit<'db> for ValueProjection<'_, 'db, V> {
    const READ_CLAIMS: bool = true;

    fn step(&mut self, step: Step<'db>) {
        let binds = binds(self.db, self.name, &step);
        #[cfg(feature = "testing")]
        let label = StepLabel::of(&step);
        self.visit.step(ValueStep {
            view: step.view,
            binds,
            definite: step.coverage == Coverage::Definite,
            #[cfg(feature = "testing")]
            label,
        });
    }

    fn path(&mut self, sourcing_file: Option<File>) {
        self.visit.path(sourcing_file);
    }

    fn gap(&mut self) {
        self.visit.gap();
    }
}

/// Whether `step` may bind `name`, for [`ValueStep::binds`]: the walk's
/// [`Step::binds`], or, for a possible attach, the package's export or
/// lazy-data metadata being incomplete, as for
/// [`SupplierReport::uncertain_eager_attach`](crate::SupplierReport).
fn binds(db: &dyn Db, name: Name, step: &Step) -> bool {
    step.binds ||
        step.possible_attach
            .is_some_and(|attached| attached_package_may_bind(db, attached, name.text(db)))
}

#[cfg(feature = "testing")]
pub use testing::walk_labels;
#[cfg(feature = "testing")]
pub(crate) use testing::LayerLabel;
#[cfg(feature = "testing")]
use testing::StepLabel;
#[cfg(feature = "testing")]
pub use testing::WalkReader;

#[cfg(feature = "testing")]
mod testing {
    use oak_semantic::ScopeId;
    use oak_semantic::UseId;

    use crate::file_imports::LookupLayer;
    use crate::file_resolve::Lookup;
    use crate::file_resolve::SupplierProjection;
    use crate::lookup_walk::Coverage;
    use crate::lookup_walk::LookupWalk;
    use crate::lookup_walk::Segment;
    use crate::lookup_walk::Step;
    use crate::lookup_walk::StopRule;
    use crate::lookup_walk::Visit;
    use crate::Db;
    use crate::File;
    use crate::ImportLayer;
    use crate::Package;

    /// How tests name a step, kept as plain identities and rendered only
    /// when a test reads it ([`StepLabel::render()`]).
    #[derive(Clone, Copy)]
    pub(crate) struct StepLabel {
        segment: Segment,
        layer: Option<LayerLabel>,
    }

    impl StepLabel {
        pub(crate) fn of(step: &Step) -> Self {
            Self {
                segment: step.segment,
                layer: step.layer,
            }
        }

        /// The step as `<kind> <file or package>`: `lexical` for a non-file
        /// scope, `top level` for this file's own top level, `file`,
        /// `sourcing`, `importFrom of`, `import`, `package` or `possible
        /// attach` for a layer, with ` (uncertain)` for a layer that might
        /// not be in front of the use. A loader sibling is a `file`.
        pub(crate) fn render(self, db: &dyn Db) -> String {
            let Some(LayerLabel { kind, certain }) = self.layer else {
                return match self.segment {
                    Segment::Lexical => String::from("lexical"),
                    Segment::Alternative => String::from("top level"),
                };
            };
            let label = match kind {
                LayerKind::File(file) => format!("file {}", file_name(db, file)),
                LayerKind::Sourcing(file) => format!("sourcing {}", file_name(db, file)),
                LayerKind::ImportFrom(package) => format!("importFrom of {}", package.name(db)),
                LayerKind::Import(package) => format!("import {}", package.name(db)),
                LayerKind::Package(package) => format!("package {}", package.name(db)),
                LayerKind::PossibleAttach(package) => {
                    return format!("possible attach {}", package.name(db));
                },
            };
            if certain {
                label
            } else {
                format!("{label} (uncertain)")
            }
        }
    }

    /// The layer a step was evaluated from, as [`StepLabel`] names it.
    #[derive(Clone, Copy)]
    pub(crate) struct LayerLabel {
        kind: LayerKind,
        certain: bool,
    }

    #[derive(Clone, Copy)]
    enum LayerKind {
        File(File),
        Sourcing(File),
        ImportFrom(Package),
        Import(Package),
        Package(Package),
        PossibleAttach(Package),
    }

    impl LayerLabel {
        /// `None` for an attach gap, which is not a step.
        pub(crate) fn of(layer: &LookupLayer) -> Option<Self> {
            let (kind, certain) = match layer {
                LookupLayer::Import { layer, certain } => {
                    let kind = match layer {
                        ImportLayer::File(file) => LayerKind::File(*file),
                        ImportLayer::SourcingFile(view) => LayerKind::Sourcing(view.file()),
                        ImportLayer::From(package) => LayerKind::ImportFrom(*package),
                        ImportLayer::Import(package) => LayerKind::Import(*package),
                        ImportLayer::Package(package) => LayerKind::Package(*package),
                    };
                    (kind, *certain)
                },
                LookupLayer::PossibleAttach(package) => {
                    (LayerKind::PossibleAttach(*package), false)
                },
                LookupLayer::UnknownAttaches => return None,
            };
            Some(Self { kind, certain })
        }
    }

    /// A reader of the walk, for [`walk_labels()`].
    #[derive(Debug, Clone, Copy)]
    pub enum WalkReader {
        /// Goto ([`File::resolve_at()`]).
        Goto,
        /// The supplier report ([`File::suppliers_at()`]).
        Report,
    }

    /// The walk as `reader` runs it for the use `use_id` of `scope`: each
    /// path's start as `own` or `from <sourcing file>`, each step as
    /// `<label>: <coverage>` ([`StepLabel::render()`]) and each reached gap as
    /// `attach gap`.
    pub fn walk_labels(
        db: &dyn Db,
        file: File,
        scope: ScopeId,
        use_id: UseId,
        reader: WalkReader,
    ) -> Vec<String> {
        let lookup = file.use_lookup(db, scope, use_id);
        let name = lookup.name();
        let mut labels = Vec::new();
        let walk = LookupWalk::at_use(lookup, StopRule::Coverage);
        match reader {
            WalkReader::Goto => walk.run(&mut Recording {
                db,
                labels: &mut labels,
                inner: Lookup::new(db),
            }),
            WalkReader::Report => walk.run(&mut Recording {
                db,
                labels: &mut labels,
                inner: SupplierProjection::new(db, name),
            }),
        }
        labels
    }

    /// Records what `inner` visits, then forwards it.
    struct Recording<'a, 'db, V> {
        db: &'db dyn Db,
        labels: &'a mut Vec<String>,
        inner: V,
    }

    impl<'db, V: Visit<'db>> Visit<'db> for Recording<'_, 'db, V> {
        const READ_CLAIMS: bool = V::READ_CLAIMS;

        fn step(&mut self, step: Step<'db>) {
            let coverage = match step.coverage {
                Coverage::Possible => "possible",
                Coverage::Definite => "definite",
            };
            let label = StepLabel::of(&step).render(self.db);
            self.labels.push(format!("{label}: {coverage}"));
            self.inner.step(step);
        }

        fn path(&mut self, sourcing_file: Option<File>) {
            let label = match sourcing_file {
                Some(file) => format!("from {}", file_name(self.db, file)),
                None => String::from("own"),
            };
            self.labels.push(label);
            self.inner.path(sourcing_file);
        }

        fn gap(&mut self) {
            self.labels.push(String::from("attach gap"));
            self.inner.gap();
        }
    }

    fn file_name(db: &dyn Db, file: File) -> String {
        let path = file.path(db);
        match path.file_name() {
            Some(name) => name.to_string(),
            None => path.to_string(),
        }
    }
}
