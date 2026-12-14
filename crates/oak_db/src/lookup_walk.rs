//! Name lookup for one name, walked in one place.
//!
//! [`LookupWalk`] owns the lookup order, which paths are walked, each step's
//! coverage and where each path stops. Readers project what they need from
//! what it visits ([`Visit`]) and never decide to stop.

use std::cell::OnceCell;
use std::rc::Rc;

use biome_rowan::TextSize;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;

use crate::file_imports::LookupLayer;
use crate::imports::attached_export_may_bind;
use crate::imports::lazy_data_contains;
use crate::lookup_counts::count_work;
use crate::package_resolve::Binding;
use crate::package_resolve::Donor;
use crate::package_resolve::Resolution;
use crate::stub_declaration_table;
use crate::use_lookup::EnvironmentSource;
use crate::use_lookup::UseLookup;
#[cfg(feature = "testing")]
use crate::value_walk::LayerLabel;
use crate::Db;
use crate::Definition;
use crate::ExportStatus;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::Package;
use crate::PackageProjection;
use crate::PackageSource;
use crate::SourceCallView;
use crate::SourceDb;

/// How a [`Step`] covers the name at the use, with the step's certainty of
/// being in front of the use already applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    /// The step may bind the name, or may not be in front of the use. Later
    /// steps on the path stay reachable.
    Possible,
    /// The step binds the name on every path and is certainly in front of the
    /// use. Nothing later on the path is queried.
    Definite,
}

impl Coverage {
    /// A definite binding stops the walk only when the layer is certainly
    /// in front of the use.
    fn of(certain: bool, binding: Binding) -> Self {
        if certain && binding == Binding::Definite {
            Coverage::Definite
        } else {
            Coverage::Possible
        }
    }
}

/// Where a lookup step or gap sits in the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// A non-file scope around the use, shared by every path.
    Lexical,
    /// A step of one path, after `Visit::path()` begins it: the file's own
    /// context, which walks the loader environment and then its fallback
    /// chain, or one sourcing context. A sourcing context walks this file's
    /// own top level and then its chain. When that top level binds the name
    /// on every path, a lazy read walks, for a file that sources this one at
    /// its top level, that file's end-of-file binding and then this file's
    /// own top level. A step that more than one path walks, such as this
    /// file's own top level, is visited once on each.
    Alternative,
}

/// One scope or layer that contributes to the name on a path.
#[derive(Clone)]
pub(crate) struct Step<'db> {
    pub(crate) segment: Segment,
    /// The walk's name, which [`Self::into_candidates()`] resolves.
    name: Name<'db>,
    pub(crate) coverage: Coverage,
    /// Whether the evidence requested by this reader gives a possible or
    /// definite binding for this kind of use.
    pub(crate) binds: bool,
    /// Whether the step is certainly in front of the use. [`Self::coverage`]
    /// already applies it. The supplier report also reads it for evidence
    /// that doesn't cover the name.
    pub(crate) certain: bool,
    /// An eager attach that may not have run. The report records its
    /// uncertainty separately from other layers that may not be in front.
    pub(crate) possible_attach: bool,
    /// `None` for scopes and file layers.
    pub(crate) package: Option<PackageEvidence<'db>>,
    /// Where the step's writes come from and as of when they describe the
    /// value at the use. A reader of values matches on it, and
    /// [`Self::into_candidates()`] projects it to definitions.
    pub(crate) source: StepSource<'db>,
    /// Candidates that the clones of one step resolve at most once between
    /// them ([`Self::shared()`]). Request-local: the walk's steps never
    /// outlive the walk.
    shared: Option<Rc<OnceCell<Vec<Definition<'db>>>>>,
    /// The layer the step was evaluated from, `None` for a scope or this
    /// file's own top level, so tests can name the step.
    #[cfg(feature = "testing")]
    pub(crate) layer: Option<LayerLabel>,
}

impl<'db> Step<'db> {
    /// The definitions that can reach the use from this step, in order. A
    /// `source()` import is replaced by the definitions it forwards to.
    /// Replacement writes are kept as they are.
    ///
    /// Only this method reads the definitions of scopes, file layers and
    /// `source()` calls. The walk takes coverage from [`File::export_binding()`]
    /// and [`File::source_call_binds()`], so the value reader does not depend
    /// on those definition identities. Package steps already hold their
    /// definitions.
    pub(crate) fn into_candidates(self, db: &'db dyn Db) -> Vec<Definition<'db>> {
        let (source, name) = (self.source, self.name);
        match self.shared {
            Some(shared) => shared.get_or_init(|| source.candidates(db, name)).clone(),
            None => source.candidates(db, name),
        }
    }

    /// This step with candidates that its clones resolve at most once
    /// between them, for the own top level step the walk hands to every
    /// path that holds it.
    fn shared(mut self) -> Self {
        self.shared.get_or_insert_with(Rc::default);
        self
    }
}

/// Where a step's writes come from, and as of when they describe the value
/// at the use. The walk assigns it from the step's role on its path, so a
/// reader of values never infers it from a layer's kind, its certainty or a
/// definition's file.
#[derive(Clone)]
pub enum StepSource<'db> {
    /// The bindings of `scope` of `file` that reach the use, read at the use:
    /// a lexical scope or this file's own top level. A write that resolves to
    /// no definition still binds the name, to an unknown value.
    Bindings {
        file: File,
        scope: ScopeId,
        bindings: &'db Bindings,
    },
    /// `file`'s bindings after its top level has run: a loader sibling, a
    /// file layer of the file's own path, a file layer of a sourcing path
    /// read by a lazy use, or a top-level caller's end-of-file binding.
    EndOfFile(File),
    /// A file layer of a sourcing path read by an eager use. The use runs
    /// while a `source()` call of its file runs, so `file`'s end-of-file
    /// writes can postdate it, as in
    /// `x <- 1L; load <- function() source("defs.R"); load(); x <- "after"`.
    /// They say only that the file may bind the name.
    EagerFile(File),
    /// A sourcing file seen at its `source()` calls.
    SourceCall(SourceCallView),
    /// A package layer, with the definitions for this reader.
    Package(PackageSource<'db>),
}

impl<'db> StepSource<'db> {
    /// The definitions of `name` that the step gives, for
    /// [`Step::into_candidates()`].
    fn candidates(self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
        match self {
            StepSource::Bindings {
                file,
                scope,
                bindings,
            } => resolve_bindings(db, file, scope, bindings),
            StepSource::EndOfFile(file) | StepSource::EagerFile(file) => {
                file.resolve_export(db, name)
            },
            StepSource::SourceCall(view) => view.definitions(db, name),
            StepSource::Package(package) => package.into_definitions(),
        }
    }
}

/// A package step keeps the evidence for stopping separate from the
/// projected values. Even a miss names the package the report consulted.
struct PackageStep<'db> {
    evidence: PackageEvidence<'db>,
    source: PackageSource<'db>,
}

#[derive(Clone, Copy)]
pub(crate) enum PackageEvidence<'db> {
    NotImported,
    /// The stub does not declare this name. The report cannot rule out
    /// base, but there is no binding to contribute to the value.
    UnindexedBase,
    NamedOnly(&'db str),
    Present(Package, Finding),
}

#[derive(Clone, Copy)]
pub(crate) enum Finding {
    Binding { binding: Binding, mixed: bool },
    ConditionalDirective,
    Pattern,
    Unindexed,
    Dataset,
}

impl PackageEvidence<'_> {
    fn binding(self, value_position: bool) -> Binding {
        match self {
            Self::NotImported | Self::UnindexedBase => Binding::Unresolved,
            Self::NamedOnly(_) => Binding::Definite,
            Self::Present(_, finding) => match finding {
                Finding::Binding { binding, .. } => binding,
                Finding::Dataset if value_position => Binding::Definite,
                Finding::Dataset => Binding::Unresolved,
                Finding::ConditionalDirective | Finding::Pattern | Finding::Unindexed => {
                    Binding::Conditional
                },
            },
        }
    }
}

/// What a reader projects from a [`LookupWalk`], in lookup order. Readers
/// request definitions and optional evidence, never a stopping policy.
pub(crate) trait Visit<'db> {
    /// Which definitions to return from a package and its re-export chain.
    const PROJECTION: PackageProjection = PackageProjection::All;

    /// Include non-stopping evidence on export misses: patterns, unindexed
    /// base, possible attaches with incomplete metadata and dataset names.
    /// Goto only needs conditional directives that can supply definitions.
    /// Explicit and listed exports are checked for every reader.
    const DECLARED_EXPORTS: bool = false;

    fn step(&mut self, step: Step<'db>);

    /// A path after the lexical scopes begins: the file's own context, with
    /// `sourcing_file` `None`, or the context of a file that sources this
    /// one. A walk that ends in the lexical scopes begins no path.
    fn path(&mut self, _sourcing_file: Option<File>) {}

    /// A possible binding without a known supplier: an unidentified
    /// lexical environment or an attach gap ([`LookupLayer::UnknownAttaches`]).
    /// A definite binding stops lookup before any gap behind it.
    fn gap(&mut self, _segment: Segment) {}
}

/// The layer chains of the paths after the loader environment, from
/// [`LookupWalk::chains()`].
#[derive(Default)]
struct Chains {
    /// The file's own fallback context.
    own: Option<Vec<LookupLayer>>,
    /// One chain per sourcing context, with the sourcing file that gives it.
    sourcing: Vec<(File, Vec<LookupLayer>)>,
}

/// Lookup of one name, as a sequence of [`Step`]s per path. On each path,
/// every candidate of each reached step is visited, and nothing after the
/// first step that covers the name definitely is queried.
///
/// The use's non-file scopes come first, innermost first, shared by every
/// path. Then the paths fork, and each is visited whole after
/// [`Visit::path()`]. The file's own path walks the loader environment, with
/// this file's own top level at its load position, then its fallback chain.
/// When this file's own top level may leave the name unbound, each sourcing
/// path walks that top level, then its sourcing context's chain. The
/// lexical scopes and this file's own top level are evaluated once; each
/// path that reaches the own top level visits a copy of its step. Layers of
/// the chains are evaluated on each chain that reaches them.
///
/// When this file's own top level binds the name on every path, a lazy read
/// in a file that can be sourced
/// ([`File::can_be_sourced()`]: a loader that fixes the load order gives no
/// sourcing context) gives one path per file that sources this one at its
/// top level ([`File::sourced_by_at_top_level()`]): that file's
/// end-of-file binding of the name, then this file's own top level, each
/// with its own coverage and ended by the ordinary stop. The caller comes
/// first because the two top levels are one environment: the caller's
/// end-of-file binding is the later state of that environment, and it
/// already includes this file's writes through the import the `source()`
/// call injects. When that binding doesn't bind the name, as under
/// `source()` cycle recovery, the path holds the own top level alone. Such a
/// path builds no chain, `source()` call view or search-path tail. An eager
/// read runs while the `source()` call runs, before the caller's later
/// writes, and reads no top-level callers.
///
/// The other sourcing paths are not visited when this file's own top level
/// binds the name on every path and the own path reaches it, first in the
/// loader environment or after loader siblings. In a file that can be
/// sourced, these are every sourcing path of an eager read, and the path of
/// any file whose `source()` calls of this file are all outside its top
/// level (in a function body, a `local()` block, ...). After the lexical
/// scopes, each would hold only that top level, which is the step that ends
/// the own path, and the steps in front of it there are loader siblings. So
/// every path left out is a suffix of the own path, past the lexical scopes,
/// with the same last step. A reader may rely on this only when a suffix contributes
/// nothing the full path doesn't already contribute: a union of candidates
/// across paths, a verdict taken from each path's last definite binding, or
/// a join of path values where a path's value contains its suffix's. Leaving
/// the paths out avoids reading [`File::sourced_by()`]. A reader that needs
/// the set of sourcing files, an answer per sourcing file, or a count over
/// paths, must not take it from the walk's paths.
pub(crate) struct LookupWalk<'db> {
    db: &'db dyn Db,
    /// The use, whose lexical scopes, environment and alternatives the walk
    /// visits.
    lookup: UseLookup<'db>,
    value_position: bool,
}

/// What a step is evaluated from.
enum Position<'db> {
    /// Bindings of `scope` that reach the use: a non-file scope or this file's
    /// own top level.
    Bindings {
        scope: ScopeId,
        bindings: &'db Bindings,
    },
    /// A layer, with how a file layer's writes describe the value.
    Layer { layer: StepLayer, read: FileRead },
}

/// A lookup layer that can give a step. An attach gap goes straight to
/// the visitor and never becomes a position.
pub(crate) enum StepLayer {
    Import { layer: ImportLayer, certain: bool },
    PossibleAttach(Package),
    MissingBase { certain: bool },
}

/// How the writes of a file layer describe the value at the use, which
/// decides its [`StepSource`].
#[derive(Clone, Copy)]
enum FileRead {
    /// The file's top level has run when the use runs: a loader sibling, a
    /// layer of the file's own path, or a layer of a sourcing path read
    /// lazily.
    EndOfFile,
    /// The use runs while a `source()` call of its file runs, on a sourcing
    /// path of an eager use.
    Eager,
}

impl Position<'_> {
    /// Whether an environment position is this file's own top level, the
    /// only environment position read from bindings.
    fn is_own_top_level(&self) -> bool {
        matches!(self, Position::Bindings { .. })
    }
}

impl<'db> LookupWalk<'db> {
    pub(crate) fn at_use(lookup: UseLookup<'db>) -> Self {
        Self {
            db: lookup.db(),
            lookup,
            value_position: false,
        }
    }

    /// Datasets mask exports at value uses. Goto and supplier reporting
    /// approximate every use as a callee for datasets (see [`UseLookup`]).
    pub(crate) fn in_value_position(mut self) -> Self {
        self.value_position = true;
        self
    }

    /// Visit every step of every path the walk keeps, in lookup order (see
    /// [`LookupWalk`] for the sourcing paths it leaves out).
    pub(crate) fn run(&self, visit: &mut impl Visit<'db>) {
        if self.lexical(visit) {
            return;
        }
        self.fork(visit);
    }

    /// Visit the use's non-file scopes, innermost first, and return whether
    /// one covers the name definitely.
    fn lexical(&self, visit: &mut impl Visit<'db>) -> bool {
        for environment in self.lookup.lexical() {
            if let Some(bindings) = environment.bindings {
                let position = Position::Bindings {
                    scope: environment.scope,
                    bindings,
                };
                if self.visit_step(Segment::Lexical, position, visit) {
                    return true;
                }
            }
            if environment.unidentified {
                visit.gap(Segment::Lexical);
            }
        }
        false
    }

    /// Walk the paths after the lexical scopes, each up to its first step
    /// that covers the name definitely.
    ///
    /// The sourcing chains are built after the own path's environment, whose
    /// own top level tells whether they are walked. When it binds the name on
    /// every path, no chain is built: a lazy read gives each top-level caller a path that starts with the caller's
    /// end-of-file binding ([`Self::caller_first_path()`]). When the own path
    /// ended at a loader sibling before reaching that top level, the sourcing
    /// files are read from [`File::sourced_by()`] first, and the top level is
    /// evaluated only if a file sources this one. If it binds the name on
    /// every path, each sourcing file that isn't a top-level caller of a
    /// lazy read gives one path holding it.
    fn fork<V: Visit<'db>>(&self, visit: &mut V) {
        visit.path(None);
        let mut environment_bound = false;
        // This file's own top level, which the walk hands to the sourcing
        // paths.
        let mut own_top_level = None;
        for position in self.environment_positions() {
            let own = position.is_own_top_level();
            let mut step = self.evaluate::<V>(Segment::Alternative, position);
            if own {
                step = step.map(Step::shared);
                own_top_level = step.clone();
            }
            if emit_covers(step, Segment::Alternative, visit) {
                environment_bound = true;
                break;
            }
        }

        let own_bound = self.own_bound();
        let mut ended: &[File] = &[];
        let own_skipped = environment_bound && own_top_level.is_none();
        if own_skipped {
            if let Some((step, files)) = self.skipped_own_top_level::<V>() {
                if covers(&step) {
                    ended = files;
                }
                own_top_level = step;
            }
        }
        let callers = match covers(&own_top_level) {
            true => self.top_level_callers(),
            false => &[],
        };

        let own_fallback = !environment_bound;
        let sourcing = !own_bound;
        let chains = match own_fallback || sourcing {
            true => self.chains(own_fallback, sourcing),
            false => Chains::default(),
        };

        if let Some(layers) = chains.own {
            self.path(layers.into_iter(), FileRead::EndOfFile, visit);
        }
        let sourcing_read = self.sourcing_read();
        for (sourcing_file, layers) in chains.sourcing {
            visit.path(Some(sourcing_file));
            emit(own_top_level.clone(), Segment::Alternative, visit);
            self.path(layers.into_iter(), sourcing_read, visit);
        }
        for &sourcing_file in ended {
            if callers.contains(&sourcing_file) {
                continue;
            }
            visit.path(Some(sourcing_file));
            emit(own_top_level.clone(), Segment::Alternative, visit);
        }
        for &caller in callers {
            self.caller_first_path(caller, &own_top_level, visit);
        }
    }

    /// The path from `caller`, a file that sources this one at its top level,
    /// when this file's own top level binds the name on every path: the
    /// caller's state of the shared top-level environment at the read
    /// ([`Self::caller_state()`]), then `own_top_level`. Each step has its own
    /// coverage and the ordinary stop ends the path, so a caller step that
    /// binds the name on every path ends it. A caller step that doesn't bind
    /// the name, as under `source()` cycle recovery, is left out.
    fn caller_first_path<V: Visit<'db>>(
        &self,
        caller: File,
        own_top_level: &Option<Step<'db>>,
        visit: &mut V,
    ) {
        visit.path(Some(caller));
        let step = self.evaluate::<V>(Segment::Alternative, self.caller_state(caller));
        let step = step.filter(|step| step.binds);
        if emit_covers(step, Segment::Alternative, visit) {
            return;
        }
        emit(own_top_level.clone(), Segment::Alternative, visit);
    }

    /// Where a lazy read reads `caller`'s state of the top-level environment
    /// it shares with this file: `caller`'s end of file, an export read through [`File::export_binding()`], never a
    /// lookup in `caller`'s context. The binding there already includes this
    /// file's writes, through the import the `source()` call injects. This
    /// is the one place that picks the point at which that state is read.
    fn caller_state(&self, caller: File) -> Position<'db> {
        Position::Layer {
            layer: StepLayer::Import {
                layer: ImportLayer::File(caller),
                certain: true,
            },
            read: FileRead::EndOfFile,
        }
    }

    /// The files that source this one at their top level, whose end-of-file
    /// state a lazy read sees. Empty for an eager use, which runs while the
    /// `source()` call runs and so before the caller's later writes, without
    /// reading a reverse map.
    fn top_level_callers(&self) -> &'db [File] {
        if self.lookup.is_eager() {
            return &[];
        }
        self.lookup.file().top_level_sourcing_context_files(self.db)
    }

    /// The loader environment's positions in lookup order, with this file's
    /// own top level at its load position. Lazy, so that a step that covers
    /// the name definitely early in a long collation stops the iteration.
    fn environment_positions(&self) -> impl Iterator<Item = Position<'db>> + '_ {
        self.lookup.environment().map(|source| match source {
            EnvironmentSource::OwnTopLevel(bindings) => Position::Bindings {
                scope: ScopeId::from(0),
                bindings,
            },
            EnvironmentSource::Sibling(member) => sibling(member),
        })
    }

    /// This file's own top level, for the sourcing paths, after the own path
    /// ended at a loader sibling before reaching it, with the files that
    /// source this one. `None` when no file does, or when there is no own top
    /// level to visit.
    fn skipped_own_top_level<V: Visit<'db>>(&self) -> Option<(Option<Step<'db>>, &'db [File])> {
        let position = self.own_position()?;
        let files = self.lookup.sourcing_context_files();
        if files.is_empty() {
            return None;
        }
        let step = self.evaluate::<V>(Segment::Alternative, position);
        Some((step.map(Step::shared), files))
    }

    /// The fallback chain of the file's own context when `own_fallback`, and
    /// the chain of each sourcing context when `sourcing`, built together.
    fn chains(&self, own_fallback: bool, sourcing: bool) -> Chains {
        let mut chains = Chains::default();
        for (sourcing_file, layers) in self.lookup.alternatives(own_fallback, sourcing) {
            match sourcing_file {
                None => chains.own = Some(layers),
                Some(sourcing_file) => chains.sourcing.push((sourcing_file, layers)),
            }
        }
        chains
    }

    fn path(
        &self,
        layers: impl Iterator<Item = LookupLayer>,
        read: FileRead,
        visit: &mut impl Visit<'db>,
    ) {
        for layer in layers {
            let layer = match layer {
                LookupLayer::Import { layer, certain } => StepLayer::Import { layer, certain },
                LookupLayer::PossibleAttach(package) => StepLayer::PossibleAttach(package),
                LookupLayer::MissingBase { certain } => StepLayer::MissingBase { certain },
                LookupLayer::UnknownAttaches => {
                    count_work!(StepEvaluation);
                    visit.gap(Segment::Alternative);
                    continue;
                },
            };
            if self.visit_step(Segment::Alternative, Position::Layer { layer, read }, visit) {
                break;
            }
        }
    }

    /// How the file layers of a sourcing path describe the value. An eager
    /// use runs while the `source()` call runs, so a sourcing file's
    /// end-of-file writes can postdate it.
    fn sourcing_read(&self) -> FileRead {
        match self.lookup.is_eager() {
            true => FileRead::Eager,
            false => FileRead::EndOfFile,
        }
    }

    /// Visit the position's step, if any. Returns whether it covers the name.
    fn visit_step<V: Visit<'db>>(
        &self,
        segment: Segment,
        position: Position<'db>,
        visit: &mut V,
    ) -> bool {
        let step = self.evaluate::<V>(segment, position);
        emit_covers(step, segment, visit)
    }

    /// A position's step. `path()` handles attach gaps directly.
    fn evaluate<V: Visit<'db>>(
        &self,
        segment: Segment,
        position: Position<'db>,
    ) -> Option<Step<'db>> {
        let (scope, bindings) = match position {
            Position::Bindings { scope, bindings } => (scope, bindings),
            Position::Layer { layer, read } => {
                return self.evaluate_layer::<V>(segment, layer, read);
            },
        };
        let bound = !bindings.may_be_unbound();
        let binds = bound || !bindings.definitions().is_empty();
        let source = StepSource::Bindings {
            file: self.lookup.file(),
            scope,
            bindings,
        };
        Some(self.new_step(segment, source, true, writes(binds, bound)))
    }

    /// Apply layer certainty once, after classifying the binding.
    fn new_step(
        &self,
        segment: Segment,
        source: StepSource<'db>,
        certain: bool,
        binding: Binding,
    ) -> Step<'db> {
        count_work!(StepEvaluation);
        Step {
            segment,
            name: self.lookup.name(),
            coverage: Coverage::of(certain, binding),
            binds: binding != Binding::Unresolved,
            certain,
            possible_attach: false,
            package: None,
            source,
            shared: None,
            #[cfg(feature = "testing")]
            layer: None,
        }
    }

    fn evaluate_layer<V: Visit<'db>>(
        &self,
        segment: Segment,
        lookup_layer: StepLayer,
        read: FileRead,
    ) -> Option<Step<'db>> {
        #[cfg(feature = "testing")]
        let layer_label = LayerLabel::of(&lookup_layer);
        let db = self.db;
        let name = self.lookup.name();
        let (layer, certain, possible_attach) = match lookup_layer {
            StepLayer::Import { layer, certain } => (layer, certain, false),
            StepLayer::PossibleAttach(package) => (ImportLayer::Package(package), false, true),
            StepLayer::MissingBase { certain } => {
                let declared = stub_declaration_table(db).lookup_declaration("base", name.text(db));
                let (evidence, source) = match declared {
                    Some(_) => (
                        PackageEvidence::NamedOnly("base"),
                        V::PROJECTION
                            .declaration(db, "base", name)
                            .unwrap_or_default(),
                    ),
                    None => (PackageEvidence::UnindexedBase, PackageSource::default()),
                };
                return Some(Step {
                    package: Some(evidence),
                    #[cfg(feature = "testing")]
                    layer: Some(layer_label),
                    ..self.new_step(
                        segment,
                        StepSource::Package(source),
                        certain,
                        evidence.binding(self.value_position),
                    )
                });
            },
        };
        let step = |source, binding, package| {
            Some(Step {
                possible_attach,
                package,
                #[cfg(feature = "testing")]
                layer: Some(layer_label),
                ..self.new_step(segment, source, certain, binding)
            })
        };
        let access = match layer {
            ImportLayer::File(file) => {
                count_work!(FileLayerBinding);
                let binding = file.export_binding(db, name);
                let source = match read {
                    FileRead::EndOfFile => StepSource::EndOfFile(file),
                    FileRead::Eager => StepSource::EagerFile(file),
                };
                return step(source, writes(binding.binds, binding.bound), None);
            },
            ImportLayer::SourcingFile(view) => {
                count_work!(FileLayerBinding);
                let binding = view.binds(db, name);
                return step(
                    StepSource::SourceCall(view),
                    writes(binding.binds, binding.bound),
                    None,
                );
            },
            ImportLayer::Import(package) => Access::Import(package),
            ImportLayer::Package(package) => Access::Attach {
                package,
                possible_attach,
            },
            ImportLayer::From(importer) => Access::From(importer),
        };
        let PackageStep { evidence, source } = package_step(
            db,
            name,
            access,
            V::PROJECTION,
            self.value_position,
            V::DECLARED_EXPORTS,
        );
        step(
            StepSource::Package(source),
            evidence.binding(self.value_position),
            Some(evidence),
        )
    }

    fn own_position(&self) -> Option<Position<'db>> {
        self.lookup.top_level().map(|bindings| Position::Bindings {
            scope: ScopeId::from(0),
            bindings,
        })
    }

    fn own_bound(&self) -> bool {
        self.lookup
            .top_level()
            .is_some_and(|bindings| !bindings.may_be_unbound())
    }
}

/// Whether an evaluated position is a step that covers the name definitely.
/// A gap never does.
fn covers(step: &Option<Step>) -> bool {
    step.as_ref()
        .is_some_and(|step| step.coverage == Coverage::Definite)
}

/// Visit the step if present. Definite coverage ends the path.
fn emit_covers<'db>(
    step: Option<Step<'db>>,
    segment: Segment,
    visit: &mut impl Visit<'db>,
) -> bool {
    let definite = covers(&step);
    emit(step, segment, visit);
    definite
}

fn emit<'db>(step: Option<Step<'db>>, segment: Segment, visit: &mut impl Visit<'db>) {
    if let Some(mut step) = step {
        step.segment = segment;
        visit.step(step);
    }
}

fn sibling<'db>(member: File) -> Position<'db> {
    Position::Layer {
        layer: StepLayer::Import {
            layer: ImportLayer::File(member),
            certain: true,
        },
        read: FileRead::EndOfFile,
    }
}

/// The definitions of `bindings` in `scope`, with `source()` imports
/// forwarded to the sourced file's definitions.
fn resolve_bindings<'db>(
    db: &'db dyn Db,
    file: File,
    scope: ScopeId,
    bindings: &Bindings,
) -> Vec<Definition<'db>> {
    bindings
        .definitions()
        .iter()
        .flat_map(|&def_id| file.resolve_definition(db, scope, def_id))
        .collect()
}

/// A scope counts unresolved writes. A file layer counts a write only if
/// it resolves, as reported by `export_binding()` or `SourceCallView::binds()`.
fn writes(binds: bool, bound: bool) -> Binding {
    match (binds, bound) {
        (false, _) => Binding::Unresolved,
        (true, false) => Binding::Conditional,
        (true, true) => Binding::Definite,
    }
}

enum Access {
    Import(Package),
    Attach {
        package: Package,
        possible_attach: bool,
    },
    From(Package),
}

fn package_step<'db>(
    db: &'db dyn Db,
    name: Name<'db>,
    access: Access,
    projection: PackageProjection,
    value_position: bool,
    miss_evidence: bool,
) -> PackageStep<'db> {
    let lookup = |package, demand| {
        PackageStep::from_exports(
            db,
            package,
            name,
            projection,
            miss_evidence.then_some(demand),
        )
    };
    match access {
        Access::From(importer) => match importer.named_import(db, name, projection) {
            None => PackageStep {
                evidence: PackageEvidence::NotImported,
                source: PackageSource::default(),
            },
            Some((Donor::Missing(donor), resolved)) => PackageStep {
                evidence: PackageEvidence::NamedOnly(donor),
                source: resolved.source,
            },
            Some((Donor::Present(package), resolved)) => PackageStep::resolved(package, resolved),
        },
        Access::Import(package) => lookup(package, MissEvidence {
            possible_attach: false,
            check_data: false,
        }),
        Access::Attach {
            package,
            possible_attach,
        } => {
            if !value_position {
                return lookup(package, MissEvidence {
                    possible_attach,
                    check_data: true,
                });
            }
            let demand = MissEvidence {
                possible_attach,
                check_data: false,
            };
            // attachNamespace() copies datasets over exports. Read the
            // index first so a known dataset needs no export lookup.
            match lazy_data_contains(db, package, name) {
                Some(true) => PackageStep::unknown(package, Finding::Dataset),
                Some(false) => lookup(package, demand),
                None => lookup(package, demand).with_possible_dataset(),
            }
        },
    }
}

impl<'db> PackageStep<'db> {
    fn from_exports(
        db: &'db dyn Db,
        package: Package,
        name: Name<'db>,
        projection: PackageProjection,
        demand: Option<MissEvidence>,
    ) -> Self {
        let resolved = package.exported_binding(db, name, projection);
        if resolved.binding != Binding::Unresolved {
            return Self::resolved(package, resolved);
        }
        let miss = match demand {
            Some(demand) => export_miss(db, package, name, demand),
            None => package
                .has_conditional_export(db, name)
                .then_some(ExportMiss::ConditionalDirective),
        };
        match miss {
            None => Self::resolved(package, resolved),
            Some(ExportMiss::ConditionalDirective) => Self {
                evidence: PackageEvidence::Present(package, Finding::ConditionalDirective),
                source: package.conditional_export(db, name, projection).source,
            },
            Some(ExportMiss::Pattern) => Self::unknown(package, Finding::Pattern),
            Some(ExportMiss::Unindexed) => Self::unknown(package, Finding::Unindexed),
            Some(ExportMiss::Dataset) => Self::unknown(package, Finding::Dataset),
            Some(ExportMiss::Possible) => Self::conditional(package),
        }
    }

    /// An unread index adds a possible value without weakening a definite
    /// export. Even a miss can still be a dataset.
    fn with_possible_dataset(self) -> Self {
        if let PackageEvidence::Present(
            package,
            Finding::Binding {
                binding: Binding::Unresolved,
                ..
            },
        ) = self.evidence
        {
            return Self::conditional(package);
        }
        Self {
            source: self.source.union(PackageSource::unknown()),
            ..self
        }
    }

    fn conditional(package: Package) -> Self {
        Self::unknown(package, Finding::Binding {
            binding: Binding::Conditional,
            mixed: false,
        })
    }

    fn resolved(package: Package, resolved: Resolution<'db>) -> Self {
        let finding = Finding::Binding {
            binding: resolved.binding,
            mixed: resolved.mixed,
        };
        Self {
            evidence: PackageEvidence::Present(package, finding),
            source: resolved.source,
        }
    }

    fn unknown(package: Package, finding: Finding) -> Self {
        Self {
            evidence: PackageEvidence::Present(package, finding),
            source: PackageSource::unknown(),
        }
    }
}

/// What can still matter after an export miss. Only a possible eager
/// attach needs the conservative check for incomplete export metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MissEvidence {
    possible_attach: bool,
    /// Only a report on an attach needs positive dataset evidence here.
    /// A bulk import excludes data and a value attach checked it first.
    check_data: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
enum ExportMiss {
    ConditionalDirective,
    Pattern,
    Unindexed,
    Dataset,
    /// Incomplete metadata leaves a possible binding without a target.
    Possible,
}

/// Cache the per-name fallback so warm supplier lookups don't repeat the
/// metadata and lazy-data queries on every miss. Reads only `SourceDb`
/// inputs and queries over them, so it cannot re-enter lookup.
#[salsa::tracked(returns(copy))]
fn export_miss<'db>(
    db: &'db dyn SourceDb,
    package: Package,
    name: Name<'db>,
    demand: MissEvidence,
) -> Option<ExportMiss> {
    match package.export_status(db, name.text(db)) {
        ExportStatus::Pattern if !package.exports_known(db) => return Some(ExportMiss::Pattern),
        ExportStatus::Unrestricted if !package.exports_known(db) => {
            return Some(ExportMiss::Unindexed)
        },
        _ => {},
    }
    if package.has_conditional_export(db, name) {
        return Some(ExportMiss::ConditionalDirective);
    }
    // Fetched sources don't tell us whether every export pattern was
    // parsed, so a possible attach keeps the conservative pattern check.
    if demand.possible_attach && attached_export_may_bind(db, package, name) {
        return Some(ExportMiss::Possible);
    }
    if demand.check_data && lazy_data_contains(db, package, name) == Some(true) {
        return Some(ExportMiss::Dataset);
    }
    None
}

/// What a cursor at an offset looks up, from [`File::cursor_lookup()`].
pub(crate) enum CursorLookup<'db> {
    /// The cursor is on a use.
    Use(UseLookup<'db>),
    /// The cursor is on a binding's own name, a definition site rather than a
    /// use. It resolves to that binding without lookup, like rust-analyzer
    /// and ty.
    DefinitionSite(Option<Definition<'db>>),
}

impl File {
    /// What a cursor at `offset` looks up. `None` when `offset` is not on a
    /// name.
    pub(crate) fn cursor_lookup<'db>(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<CursorLookup<'db>> {
        let index = self.semantic_index(db);
        let Some((scope, use_id, _)) = index.use_at(offset) else {
            let (scope, def_id, _) = index.definition_at(offset)?;
            return Some(CursorLookup::DefinitionSite(
                self.definition(db, scope, def_id),
            ));
        };
        Some(CursorLookup::Use(self.use_lookup(db, scope, use_id)))
    }
}

#[cfg(test)]
mod tests {
    use super::Binding;
    use super::Coverage;

    /// Writes that bind the name on every path cover it whether or not any
    /// resolves to a definition, once the step is certainly in front of the
    /// use.
    #[test]
    fn test_bound_writes_without_candidates_cover_the_name_when_certain() {
        assert_eq!(Coverage::of(true, Binding::Definite), Coverage::Definite);
        assert_eq!(Coverage::of(false, Binding::Definite), Coverage::Possible);
    }
}
