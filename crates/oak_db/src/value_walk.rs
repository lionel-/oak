//! Name lookup at a use for a reader of values, projected from the
//! [`LookupWalk`].

use crate::lookup_walk::Coverage;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::Segment;
use crate::lookup_walk::Step;
use crate::lookup_walk::StepSource;
use crate::lookup_walk::Visit;
use crate::use_lookup::UseLookup;
#[cfg(feature = "testing")]
use crate::Db;
use crate::File;
use crate::PackageProjection;

/// One step of a use's lookup, as a reader of values sees it.
pub struct ValueStep<'db> {
    pub source: StepSource<'db>,
    /// `None` contributes nothing. `Definite` ends this frame's writes,
    /// even when the value lets a callee skip to the next frame.
    pub coverage: Option<Coverage>,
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

    /// Project the reaching callee members. Return whether any member
    /// is known not to be a function, so the walk visits the next frame.
    fn callee_step(&mut self, step: ValueStep<'db>) -> bool {
        self.step(step);
        false
    }

    /// A path after the lexical scopes begins: the file's own context, with
    /// `sourcing_file` `None`, or the context of a file that sources this
    /// one.
    fn path(&mut self, sourcing_file: Option<File>);

    /// Before the first path, an unidentified lexical environment may bind
    /// the name. Within a path, an unread attach or `Depends` list may do so.
    fn gap(&mut self, segment: Segment);
}

impl<'db> UseLookup<'db> {
    /// Walk this use's lookup for a reader of values.
    pub fn walk_values(self, visit: &mut impl ValueVisit<'db>) {
        LookupWalk::at_use(self).run(&mut ValueProjection(visit));
    }
}

/// Include possible bindings even when they have no definitions.
struct ValueProjection<'a, V>(&'a mut V);

impl<'db, V: ValueVisit<'db>> Visit<'db> for ValueProjection<'_, V> {
    const PROJECTION: PackageProjection = PackageProjection::Analysis;
    const DECLARED_EXPORTS: bool = true;
    const UNPLACED_ATTACHES: bool = true;

    fn step(&mut self, step: Step<'db>) {
        self.0.step(step.into());
    }

    fn callee_step(&mut self, step: Step<'db>) -> bool {
        self.0.callee_step(step.into())
    }

    fn path(&mut self, sourcing_file: Option<File>) {
        self.0.path(sourcing_file);
    }

    fn gap(&mut self, segment: Segment) {
        self.0.gap(segment);
    }

    fn unplaced_attach(&mut self) {
        self.0.gap(Segment::Alternative);
    }
}

impl<'db> From<Step<'db>> for ValueStep<'db> {
    fn from(step: Step<'db>) -> Self {
        #[cfg(feature = "testing")]
        let label = StepLabel::of(&step);
        // Keep the resolution whole until projection. A value reader needs
        // only its source; coverage already accounts for the binding.
        let source = match step.source {
            StepSource::Bindings {
                file,
                scope,
                bindings,
            } => StepSource::Bindings {
                file,
                scope,
                bindings,
            },
            StepSource::EndOfFile(file) => StepSource::EndOfFile(file),
            StepSource::EagerFile(file) => StepSource::EagerFile(file),
            StepSource::SourceCall(view) => StepSource::SourceCall(view),
            StepSource::Package(resolution) => StepSource::Package(resolution.into_source()),
        };
        Self {
            source,
            coverage: step.coverage,
            #[cfg(feature = "testing")]
            label,
        }
    }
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

    use crate::file_resolve::Lookup;
    use crate::file_resolve::SupplierProjection;
    use crate::lookup_walk::Coverage;
    use crate::lookup_walk::LookupWalk;
    use crate::lookup_walk::Segment;
    use crate::lookup_walk::Step;
    use crate::lookup_walk::StepLayer;
    use crate::lookup_walk::Visit;
    use crate::Db;
    use crate::File;
    use crate::ImportLayer;
    use crate::Package;
    use crate::PackageProjection;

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
                LayerKind::BaseStub => String::from("base stub"),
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
        BaseStub,
        File(File),
        Sourcing(File),
        ImportFrom(Package),
        Import(Package),
        Package(Package),
        PossibleAttach(Package),
    }

    impl LayerLabel {
        pub(crate) fn of(layer: &StepLayer) -> Self {
            let (kind, certain) = match layer {
                StepLayer::Import { layer, certain } => {
                    let kind = match layer {
                        ImportLayer::File(file) => LayerKind::File(*file),
                        ImportLayer::SourcingFile(view) => LayerKind::Sourcing(view.file()),
                        ImportLayer::From(package) => LayerKind::ImportFrom(*package),
                        ImportLayer::Import(package) => LayerKind::Import(*package),
                        ImportLayer::Package(package) => LayerKind::Package(*package),
                    };
                    (kind, *certain)
                },
                StepLayer::MissingBase { certain } => (LayerKind::BaseStub, *certain),
                StepLayer::PossibleAttach(package) => (LayerKind::PossibleAttach(*package), false),
            };
            Self { kind, certain }
        }
    }

    impl Segment {
        pub fn gap_label(self) -> &'static str {
            match self {
                Self::Lexical => "environment gap",
                Self::Alternative => "attach gap",
            }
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
    /// `environment gap` or `attach gap`.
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
        let walk = LookupWalk::at_use(lookup);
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

    impl<V> Recording<'_, '_, V> {
        fn record(&mut self, step: &Step) {
            let coverage = match step.coverage {
                None | Some(Coverage::Possible) => "possible",
                Some(Coverage::Definite) => "definite",
            };
            let label = StepLabel::of(step).render(self.db);
            self.labels.push(format!("{label}: {coverage}"));
        }
    }

    impl<'db, V: Visit<'db>> Visit<'db> for Recording<'_, 'db, V> {
        const DECLARED_EXPORTS: bool = V::DECLARED_EXPORTS;
        const PROJECTION: PackageProjection = V::PROJECTION;
        const UNPLACED_ATTACHES: bool = V::UNPLACED_ATTACHES;

        fn step(&mut self, step: Step<'db>) {
            self.record(&step);
            self.inner.step(step);
        }

        fn callee_step(&mut self, step: Step<'db>) -> bool {
            self.record(&step);
            self.inner.callee_step(step)
        }

        fn unplaced_attach(&mut self) {
            self.labels.push(String::from("unplaced attach"));
            self.inner.unplaced_attach();
        }

        fn path(&mut self, sourcing_file: Option<File>) {
            let label = match sourcing_file {
                Some(file) => format!("from {}", file_name(self.db, file)),
                None => String::from("own"),
            };
            self.labels.push(label);
            self.inner.path(sourcing_file);
        }

        fn gap(&mut self, segment: Segment) {
            self.labels.push(String::from(segment.gap_label()));
            self.inner.gap(segment);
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
