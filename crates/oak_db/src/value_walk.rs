//! Name lookup at a use for a reader of values, projected from the
//! [`LookupWalk`].

use oak_semantic::semantic_index::FrameCoverage;

use crate::file_imports::SourcingPath;
use crate::lookup_walk::Coverage;
use crate::lookup_walk::LookupWalk;
use crate::lookup_walk::Segment;
use crate::lookup_walk::Step;
use crate::lookup_walk::StepPackage;
use crate::lookup_walk::StepSource;
use crate::lookup_walk::Visit;
use crate::package_resolve::PackageResolution;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::File;
use crate::PackageValue;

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
    pub fn walk_values(&self, visit: &mut impl ValueVisit<'db>) {
        LookupWalk::at_use(self).run(&mut ValueProjection(visit));
    }
}

impl<'db> StepPackage<'db> for PackageValue<'db> {
    fn resolved(db: &'db dyn Db, resolution: PackageResolution<'db>) -> Self {
        resolution.value(db)
    }

    fn opaque(_: impl FnOnce() -> PackageResolution<'db>) -> Self {
        PackageValue::unknown()
    }
}

/// Include possible bindings even when they have no definitions.
struct ValueProjection<'a, V>(&'a mut V);

impl<'db, V: ValueVisit<'db>> Visit<'db, PackageValue<'db>> for ValueProjection<'_, V> {
    type State = ();

    fn step(&mut self, step: Step<'db, PackageValue<'db>>) {
        self.0.step(ValueStep::new(step));
    }

    fn callee_step(
        &mut self,
        step: Step<'db, PackageValue<'db>>,
        _state: &mut (),
    ) -> (bool, impl FnOnce(FrameCoverage)) {
        (self.0.callee_step(ValueStep::new(step)), |_| {})
    }

    fn path(&mut self, sourcing: Option<SourcingPath>) {
        self.0.path(sourcing.map(|path| path.file));
    }

    fn gap(&mut self, segment: Segment) {
        self.0.gap(segment);
    }
}

impl<'db> ValueStep<'db> {
    fn new(step: Step<'db, PackageValue<'db>>) -> Self {
        #[cfg(feature = "testing")]
        let label = StepLabel::of(&step);
        Self {
            source: step.source,
            coverage: step.coverage,
            #[cfg(feature = "testing")]
            label,
        }
    }
}

#[cfg(feature = "testing")]
pub(crate) use testing::LayerLabel;
#[cfg(feature = "testing")]
use testing::StepLabel;

#[cfg(feature = "testing")]
mod testing {
    use crate::file_imports::PossibleSupplier;
    use crate::lookup_walk::Segment;
    use crate::lookup_walk::Step;
    use crate::lookup_walk::StepLayer;
    use crate::Db;
    use crate::File;
    use crate::ImportLayer;
    use crate::Package;

    /// How tests name a step, kept as plain identities and rendered only
    /// when a test reads it ([`StepLabel::render()`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct StepLabel {
        segment: Segment,
        layer: Option<LayerLabel>,
    }

    impl StepLabel {
        pub(crate) fn of<P>(step: &Step<'_, P>) -> Self {
            Self {
                segment: step.segment,
                layer: step.layer,
            }
        }

        /// The step as `<kind> <file or package>`: `lexical` for a non-file
        /// scope, `top level` for this file's own top level, `file`,
        /// `sourcing`, `importFrom of`, `import`, `package`, `possible
        /// attach`, `opaque attach` or `opaque import` for a layer. Omitting
        /// the package name keeps value traces independent of the opaque
        /// supplier's identity. Navigation and reports read it for sites.
        /// The suffix ` (uncertain)` marks a layer that might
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
                LayerKind::AfterSource(file) => format!("after source in {}", file_name(db, file)),
                LayerKind::Sourcing(file) => format!("sourcing {}", file_name(db, file)),
                LayerKind::ImportFrom(package) => format!("importFrom of {}", package.name(db)),
                LayerKind::Import(package) => format!("import {}", package.name(db)),
                LayerKind::Package(package) => format!("package {}", package.name(db)),
                LayerKind::OpaqueImport(package) => format!("opaque import {}", package.name(db)),
                LayerKind::Opaque => return String::from("opaque attach"),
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
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct LayerLabel {
        kind: LayerKind,
        certain: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LayerKind {
        BaseStub,
        File(File),
        Sourcing(File),
        AfterSource(File),
        ImportFrom(Package),
        Import(Package),
        Package(Package),
        PossibleAttach(Package),
        OpaqueImport(Package),
        Opaque,
    }

    impl LayerLabel {
        pub(crate) fn after_source(file: File) -> Self {
            Self {
                kind: LayerKind::AfterSource(file),
                certain: true,
            }
        }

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
                StepLayer::OpaqueImport(package) => (LayerKind::OpaqueImport(*package), true),
                StepLayer::PossibleAttach(PossibleSupplier::Known(package)) => {
                    (LayerKind::PossibleAttach(*package), false)
                },
                StepLayer::PossibleAttach(PossibleSupplier::Dropped(_)) => {
                    (LayerKind::Opaque, false)
                },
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

    fn file_name(db: &dyn Db, file: File) -> String {
        let path = file.path(db);
        match path.file_name() {
            Some(name) => name.to_string(),
            None => path.to_string(),
        }
    }
}
