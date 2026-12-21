//! Name lookup for one name, walked in one place.
//!
//! [`LookupWalk`] owns the lookup order, which paths are walked, each step's
//! coverage and where each path stops. Readers project what they need from
//! what it visits ([`Visit`]) and never decide to stop.

use std::cell::OnceCell;
use std::iter;
use std::rc::Rc;

use biome_rowan::TextSize;
use oak_semantic::semantic_index::FrameCoverage;
use oak_semantic::semantic_index::Occurrence;
use oak_semantic::semantic_index::SourceRank;
use oak_semantic::semantic_index::UseId;
use oak_semantic::semantic_index::UseKind;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::file_imports::LookupFrame;
use crate::file_imports::LookupLayer;
use crate::file_imports::PossibleSupplier;
use crate::file_imports::SourcingPath;
use crate::lookup_counts::count_work;
use crate::package_resolve::Binding;
use crate::package_resolve::Condition;
use crate::package_resolve::Missing;
use crate::package_resolve::PackageResolution;
use crate::use_lookup::EnvironmentSource;
use crate::use_lookup::UseLookup;
#[cfg(feature = "testing")]
use crate::value_walk::LayerLabel;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
use crate::PackageValue;
use crate::SourceCallView;

/// How a [`Step`] covers the name at the use, with the step's certainty of
/// being in front of the use already applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// The step may bind the name, or may not be in front of the use. Later
    /// steps on the path stay reachable.
    Possible,
    /// The step binds the name on every path and is certainly in front of the
    /// use. Nothing earlier in the same frame can reach the use.
    Definite,
}

impl Coverage {
    /// `None` means the step does not bind this use. A dataset can appear
    /// in a callee's supplier report without hiding a later function.
    pub(crate) fn of(certain: bool, binding: Binding, kind: UseKind) -> Option<Self> {
        match binding {
            Binding::Unresolved => None,
            Binding::LazyData | Binding::Incomplete(Missing::LazyDataIndex)
                if kind == UseKind::Function =>
            {
                None
            },
            Binding::Conditional(_) | Binding::Incomplete(_) => Some(Self::Possible),
            Binding::Definite | Binding::LazyData if certain => Some(Self::Definite),
            Binding::Definite | Binding::LazyData => Some(Self::Possible),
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
    /// own top level and then its chain. A lazy read also visits possible
    /// overwrites by the direct caller before this file's own top level.
    /// A step that more than one path walks, such as this
    /// file's own top level, is visited once on each.
    Alternative,
}

/// One scope or layer that contributes to the name on a path.
#[derive(Clone)]
pub(crate) struct Step<'db, P = PackageResolution<'db>> {
    pub(crate) segment: Segment,
    /// The walk's name, which [`Self::candidates()`] resolves.
    pub(crate) name: Name<'db>,
    /// `None` when the step doesn't bind this use.
    pub(crate) coverage: Option<Coverage>,
    /// Whether the step is certainly in front of the use. [`Self::coverage`]
    /// already applies it. The supplier report also reads it for evidence
    /// that doesn't cover the name.
    pub(crate) certain: bool,
    /// A package whose position is possible. The report records its
    /// uncertainty separately from other layers that may not be in front.
    pub(crate) possible_attach: bool,
    /// The scan looked past this scope at this call head. The walk keeps
    /// the next frame reachable without discarding candidates from
    /// [`Visit::callee_step()`]. Another execution may bind a function here.
    pub(crate) observed_skip: bool,
    /// Where the step's writes come from and as of when they describe the
    /// value at the use. A reader of values matches on it, and
    /// [`Self::candidates()`] projects it to definitions.
    pub(crate) source: StepSource<'db, P>,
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
    /// on those definition identities. Package steps read sites separately
    /// from the value.
    pub(crate) fn candidates(&self, db: &'db dyn Db) -> Vec<Definition<'db>> {
        // `coverage` is `None` only when the step resolves no definition.
        // Scope and file steps check the same definitions that
        // `StepSource::candidates()` reads. Package bindings with sites
        // always have coverage. A dataset skipped by a callee lookup has
        // no sites. Returning here avoids reading the definitions again.
        if self.coverage.is_none() {
            return Vec::new();
        }
        let (source, name) = (&self.source, self.name);
        match &self.shared {
            Some(shared) => shared.get_or_init(|| source.candidates(db, name)).clone(),
            None => source.candidates(db, name),
        }
    }
}

impl<'db, P> Step<'db, P> {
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
/// definition's file. The package payload is the resolution for navigation
/// and reports, and only the function identities and unknown flag for values.
#[derive(Clone)]
pub enum StepSource<'db, P = PackageValue<'db>> {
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
    /// Writes the caller publishes after its direct call. They can replace
    /// the sourced file's bindings, but need not have run yet.
    AfterSource(File, SourceRank),
    /// A package layer, with the result for this reader.
    Package(P),
}

/// The package payload, independent of the binding that determines coverage.
/// Navigation and reports carry the resolution directly. Only opaque steps
/// need a closure, so ordinary steps never store or dispatch on a lazy key.
pub(crate) trait StepPackage<'db>: Clone {
    fn resolved(db: &'db dyn Db, resolution: PackageResolution<'db>) -> Self;

    /// Only a reader of sites needs to identify an opaque supplier.
    fn opaque(resolve: impl FnOnce() -> PackageResolution<'db>) -> Self;
}

impl<'db> StepPackage<'db> for PackageResolution<'db> {
    fn resolved(_: &'db dyn Db, resolution: Self) -> Self {
        resolution
    }

    fn opaque(resolve: impl FnOnce() -> Self) -> Self {
        resolve().opaque()
    }
}

impl<'db> StepSource<'db, PackageResolution<'db>> {
    /// The definitions of `name` that the step gives, for
    /// [`Step::candidates()`].
    fn candidates(&self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
        match self {
            StepSource::Bindings {
                file,
                scope,
                bindings,
            } => resolve_bindings(db, *file, *scope, bindings),
            StepSource::EndOfFile(file) | StepSource::EagerFile(file) => {
                file.resolve_export(db, name)
            },
            StepSource::SourceCall(view) => view.definitions(db, name),
            StepSource::AfterSource(file, rank) => {
                file.writes_after_source_call(db, *rank, name).clone()
            },
            StepSource::Package(package) => match package.binding() {
                Binding::Definite | Binding::Conditional(_) => {
                    package.sites(db).definitions().to_vec()
                },
                Binding::Incomplete(_) | Binding::LazyData | Binding::Unresolved => Vec::new(),
            },
        }
    }
}

/// What a reader projects from a [`LookupWalk`], in lookup order. Readers
/// request definitions and optional evidence, never a stopping policy.
pub(crate) trait Visit<'db, P = PackageResolution<'db>> {
    /// Per-path state for one frame. Value and untyped readers need none.
    type State: Copy + Default;

    fn step(&mut self, step: Step<'db, P>);

    /// Project a callee binding and report whether it has a non-function
    /// member. Readers without type evidence treat every binding as a
    /// candidate and skip none. The walk returns the completed coverage to
    /// the reader after advancing the frame.
    fn callee_step(
        &mut self,
        step: Step<'db, P>,
        _state: &mut Self::State,
    ) -> (bool, impl FnOnce(FrameCoverage)) {
        self.step(step);
        (false, |_| {})
    }

    /// The caller-first paths may have reached this binding through a
    /// caller's export, without visiting the binding itself.
    fn after_callers(&mut self, _own: &Step<'db, P>) {}

    /// Start a path after the lexical scopes and initialize its shared
    /// frame. `None` denotes the file's own context.
    fn path(&mut self, sourcing: Option<SourcingPath>) -> Self::State;

    /// A replay ruled out a visible package. It contributes no step, but
    /// a report still tracks the installed packages that were consulted.
    fn consulted(&mut self, _package: impl FnOnce() -> Package) {}

    /// A possible binding without a known supplier: an unidentified
    /// lexical environment or an attach gap ([`LookupLayer::UnknownAttaches`]).
    /// A definite binding stops lookup before any gap behind it.
    fn gap(&mut self, _segment: Segment) {}
}

/// The layer chains of the paths after the loader environment, from
/// [`LookupWalk::chains()`].
#[derive(Default)]
struct Chains<'db> {
    /// The file's own fallback context.
    own: Option<Vec<LookupLayer<'db>>>,
    /// One chain per sourcing call and search-path tail.
    sourcing: Vec<(SourcingPath, Vec<LookupLayer<'db>>)>,
}

/// Lookup of one name, in frames. A definite write hides all earlier
/// writes in its frame. For a callee, even a conditional write of a
/// non-function keeps the next frame reachable.
///
/// Lexical scopes are shared by all paths. The own path visits this file
/// at its load position. Sourcing paths share this file's top-level step
/// but have their own callers and search paths. When that step ends lookup
/// on the own path, a sourcing path with the same last step adds nothing
/// to a union of candidates or a verdict based on the final supplier. Such
/// paths are omitted. Lazy reads also see a top-level caller's later writes,
/// so their caller-first paths cannot be omitted. A reader that needs the
/// set of sourcing files, an answer per sourcing file, or a count over
/// paths must not take it from the walk's paths.
pub(crate) struct LookupWalk<'a, 'db> {
    db: &'db dyn Db,
    /// The use, whose lexical scopes, environment and alternatives the walk
    /// visits. A lookup can be walked more than once.
    lookup: &'a UseLookup<'db>,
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
    Layer {
        layer: StepLayer<'db>,
        read: FileRead,
    },
}

/// A lookup layer that can give a step. An attach gap goes straight to
/// the visitor and never becomes a position.
pub(crate) enum StepLayer<'db> {
    Import { layer: ImportLayer, certain: bool },
    OpaqueImport(Package),
    PossibleAttach(PossibleSupplier<'db>),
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

/// Accumulate the reaching writes of one frame. A covered frame can
/// still be skipped, but never consults another write in that frame.
#[derive(Clone, Copy, Default)]
struct Frame<S> {
    coverage: FrameCoverage,
    state: S,
}

impl<'a, 'db> LookupWalk<'a, 'db> {
    pub(crate) fn at_use(lookup: &'a UseLookup<'db>) -> Self {
        Self {
            db: lookup.db(),
            lookup,
        }
    }

    /// Visit the shared lexical prefix, then each reachable path in full.
    pub(crate) fn run<P: StepPackage<'db>>(&self, visit: &mut impl Visit<'db, P>) {
        if !self.lexical(visit) {
            self.fork(visit);
        }
    }

    /// Stop before building loader or sourcing contexts if a lexical
    /// frame settles the lookup. A skipped frame still has an enclosure.
    fn lexical<P: StepPackage<'db>>(&self, visit: &mut impl Visit<'db, P>) -> bool {
        for environment in self.lookup.lexical() {
            let mut frame = Frame::default();
            let steps = environment.bindings.into_iter().map(|bindings| {
                self.evaluate(Segment::Lexical, Position::Bindings {
                    scope: environment.scope,
                    bindings,
                })
            });
            self.walk_frame(&mut frame, steps, visit);
            if frame.coverage.ends_path() {
                return true;
            }
            if environment.unidentified {
                #[cfg(feature = "testing")]
                self.lookup.trace.gap(Segment::Lexical);
                visit.gap(Segment::Lexical);
            }
        }
        false
    }

    /// The own path reads the top level at its load position. A sourcing
    /// path shares that step, not the surrounding loader siblings. Build
    /// only the tails that the two kinds of path can reach.
    fn fork<P: StepPackage<'db>>(&self, visit: &mut impl Visit<'db, P>) {
        #[cfg(feature = "testing")]
        self.lookup.trace.path(None);
        visit.path(None);
        let mut own_top_level = None;
        let mut own_falls_through = false;
        let mut ended = false;
        for environment in self.lookup.environments() {
            let mut frame = Frame::default();
            let steps = environment.map(|source| match source {
                EnvironmentSource::OwnTopLevel(bindings) => {
                    let position = Position::Bindings {
                        scope: ScopeId::from(0),
                        bindings,
                    };
                    let step = self.evaluate(Segment::Alternative, position).shared();
                    own_top_level = Some(step.clone());
                    step
                },
                EnvironmentSource::Sibling(member) => {
                    self.evaluate(Segment::Alternative, sibling(member))
                },
            });
            if let Some(skipped) = self.walk_frame(&mut frame, steps, visit) {
                own_falls_through = skipped;
            }
            if frame.coverage.ends_path() {
                ended = true;
                break;
            }
        }

        let own_bound = self.own_bound();
        let skipped = own_top_level.is_none() && self.lookup.top_level().is_some();
        if skipped && !self.lookup.sourcing_context_files().is_empty() {
            own_top_level = self
                .own_position()
                .map(|position| self.evaluate(Segment::Alternative, position).shared());
        }
        let chains = if !ended || !own_bound {
            self.chains(!ended, !own_bound)
        } else {
            Chains::default()
        };
        if let Some(layers) = chains.own {
            self.path(layers, FileRead::EndOfFile, Frame::default(), visit);
        }
        for (path, layers) in chains.sourcing {
            self.inherited_path(path, layers, own_top_level.as_ref(), visit);
        }
        if own_bound {
            if let Some(step) = own_top_level {
                self.bound_sourcing_paths(step, skipped || own_falls_through, visit);
            }
        }
    }

    /// On a deferred path, only the direct caller's shared layer changes.
    /// Loader parents and lifted grandparents keep their own views.
    fn inherited_path<P: StepPackage<'db>, V: Visit<'db, P>>(
        &self,
        path: SourcingPath,
        layers: Vec<LookupLayer<'db>>,
        own: Option<&Step<'db, P>>,
        visit: &mut V,
    ) {
        let mut frame = self.sourcing_frame(path, visit);
        let later = path
            .after_rank()
            .and_then(|rank| self.later_writes(path.file, rank));
        self.walk_frame(&mut frame, later.into_iter().chain(own.cloned()), visit);
        self.path(layers, self.sourcing_read(), frame, visit);
    }

    fn sourcing_frame<P: StepPackage<'db>, V: Visit<'db, P>>(
        &self,
        path: SourcingPath,
        visit: &mut V,
    ) -> Frame<V::State> {
        #[cfg(feature = "testing")]
        self.lookup.trace.path(Some(path));
        Frame {
            state: visit.path(Some(path)),
            ..Frame::default()
        }
    }

    /// The child's snapshot covers the shared frame. Only later writes
    /// can precede it, and only a non-function needs the search-path tail.
    fn bound_sourcing_paths<P: StepPackage<'db>, V: Visit<'db, P>>(
        &self,
        own: Step<'db, P>,
        include_others: bool,
        visit: &mut V,
    ) {
        let callers = self.top_level_callers();
        let others = if include_others {
            self.lookup.sourcing_context_files()
        } else {
            &[]
        };
        let caller_set: FxHashSet<_> = if others.is_empty() {
            FxHashSet::default()
        } else {
            callers.iter().copied().collect()
        };
        let paths = others
            .iter()
            .filter(|file| !caller_set.contains(*file))
            .map(|&file| (SourcingPath::deferred(file, None), None))
            .chain(callers.iter().flat_map(|&file| {
                file.lazy_source_calls(self.db, self.lookup.file())
                    .views()
                    .map(move |direct| {
                        let path = SourcingPath::deferred(file, direct);
                        let caller = match path.after_rank() {
                            Some(rank) => self.later_writes(file, rank),
                            None => {
                                let step = self.evaluate(Segment::Alternative, sibling(file));
                                step.coverage.is_some().then_some(step)
                            },
                        };
                        (path, caller)
                    })
            }));
        let mut tails = None;
        for (path, caller) in paths {
            let prefix = |visit: &mut V| {
                // This prefix covers the shared frame before any pinned
                // layer. Only the search-path tails can vary by call.
                let mut frame = self.sourcing_frame(path, visit);
                let steps = caller.iter().chain(iter::once(&own)).cloned();
                self.walk_frame(&mut frame, steps, visit);
                frame
            };
            let mut frame = prefix(visit);
            if frame.coverage.ends_path() {
                continue;
            }
            let tails = tails.get_or_insert_with(|| {
                let mut tails = FxHashMap::<_, Vec<_>>::default();
                for (path, layers) in self.chains(false, true).sourcing {
                    tails
                        .entry((path.file, path.after_rank()))
                        .or_default()
                        .push(layers);
                }
                tails
            });
            if let Some(chains) = tails.get(&(path.file, path.after_rank())) {
                for (index, layers) in chains.iter().enumerate() {
                    if index != 0 {
                        frame = prefix(visit);
                    }
                    self.path(layers.iter().cloned(), self.sourcing_read(), frame, visit);
                }
            }
        }
        visit.after_callers(&own);
    }

    fn later_writes<P>(&self, file: File, rank: SourceRank) -> Option<Step<'db, P>> {
        count_work!(FileLayerBinding);
        if !file.has_writes_after_source(self.db, rank, self.lookup.name()) {
            return None;
        }
        Some(Step {
            #[cfg(feature = "testing")]
            layer: Some(LayerLabel::after_source(file)),
            ..self.new_step(
                Segment::Alternative,
                StepSource::AfterSource(file, rank),
                true,
                writes(true, false),
            )
        })
    }

    /// The files that source this one at their top level, whose later
    /// writes a lazy read sees. Empty for an eager use, which runs while the
    /// `source()` call runs and so before the caller's later writes, without
    /// reading a reverse map.
    fn top_level_callers(&self) -> &'db [File] {
        if self.lookup.is_eager() {
            return &[];
        }
        self.lookup.file().top_level_sourcing_context_files(self.db)
    }

    /// The fallback chain of the file's own context when `own_fallback`, and
    /// the chain of each sourcing context when `sourcing`, built together.
    fn chains(&self, own_fallback: bool, sourcing: bool) -> Chains<'db> {
        let mut chains = Chains::default();
        for (sourcing, layers) in self.lookup.alternatives(own_fallback, sourcing) {
            match sourcing {
                None => chains.own = Some(layers),
                Some(path) => chains.sourcing.push((path, layers)),
            }
        }
        chains
    }

    /// Sourced files share the caller's frame. On a covered path skip the
    /// remaining file writes, not the caller's imports and attaches.
    fn path<P: StepPackage<'db>, V: Visit<'db, P>>(
        &self,
        layers: impl IntoIterator<Item = LookupLayer<'db>>,
        read: FileRead,
        mut shared: Frame<V::State>,
        visit: &mut V,
    ) -> bool {
        let mut parents = FxHashMap::default();
        for layer in layers {
            let (key, layer) = match layer {
                LookupLayer::Import {
                    layer,
                    certain,
                    frame,
                } => (frame, StepLayer::Import { layer, certain }),
                LookupLayer::OpaqueImport(package) => {
                    (LookupFrame::Independent, StepLayer::OpaqueImport(package))
                },
                LookupLayer::Replay(context) => {
                    count_work!(AttachReplay);
                    let layers = self.lookup.attach_layers(context);
                    if self.path(layers.iter().cloned(), read, Frame::default(), visit) {
                        return true;
                    }
                    continue;
                },
                LookupLayer::PossibleAttach(position) => (
                    LookupFrame::Independent,
                    StepLayer::PossibleAttach(position),
                ),
                LookupLayer::MissingBase { certain } => {
                    (LookupFrame::Independent, StepLayer::MissingBase { certain })
                },
                LookupLayer::Consulted(slot) => {
                    visit.consulted(|| slot.package(self.db));
                    continue;
                },
                LookupLayer::UnknownAttaches => {
                    count_work!(StepEvaluation);
                    #[cfg(feature = "testing")]
                    self.lookup.trace.gap(Segment::Alternative);
                    visit.gap(Segment::Alternative);
                    continue;
                },
            };
            let frame = match key {
                LookupFrame::Shared => &mut shared,
                LookupFrame::Parent(owner) => parents.entry(owner).or_default(),
                LookupFrame::Independent => &mut Frame::default(),
            };
            let step = iter::once_with(|| {
                self.evaluate(Segment::Alternative, Position::Layer { layer, read })
            });
            self.walk_frame(frame, step, visit);
            if frame.coverage.ends_path() {
                return true;
            }
        }
        false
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

    /// Read reaching writes in this frame, newest first. A chain can
    /// return to the same frame, so check coverage before pulling even
    /// the first step. Only a non-function keeps the next frame reachable
    /// past a definite write. Return that answer for the own top level
    /// separately: sourcing paths do not share its loader siblings.
    ///
    /// An observed skip keeps the next frame reachable, but a definite
    /// write still hides earlier writes in the same frame.
    fn walk_frame<P: StepPackage<'db>, V: Visit<'db, P>>(
        &self,
        frame: &mut Frame<V::State>,
        mut steps: impl Iterator<Item = Step<'db, P>>,
        visit: &mut V,
    ) -> Option<bool> {
        let mut own = None;
        while !frame.coverage.covered() {
            let Some(step) = steps.next() else { break };
            let top_level = matches!(step.source, StepSource::Bindings { scope, .. } if scope == ScopeId::from(0));
            #[cfg(feature = "testing")]
            self.lookup.trace.step(&step);
            let definite = step.coverage == Some(Coverage::Definite);
            let skipped = match self.lookup.kind() {
                UseKind::Value => {
                    visit.step(step);
                    frame.coverage = frame.coverage.advance(definite, false);
                    false
                },
                UseKind::Function => {
                    let observed = step.observed_skip;
                    let (classified, finish) = visit.callee_step(step, &mut frame.state);
                    let skipped = classified || observed;
                    frame.coverage = frame.coverage.advance(definite, skipped);
                    finish(frame.coverage);
                    skipped
                },
            };
            #[cfg(feature = "testing")]
            self.lookup.trace.exit(skipped, frame);
            if top_level {
                own = Some(skipped);
            }
        }
        own
    }

    /// Only function lookups record a skip. The scan records the outermost
    /// scope it skipped, so lookup must also pass every intervening scope.
    ///
    /// Scope IDs are comparable here because both scopes lie on the call
    /// head's lexical chain in the same file. Parents get smaller IDs than
    /// their children, so `scope >= skipped` includes the recorded scope
    /// and all intervening scopes.
    fn is_observed_skip(&self, scope: ScopeId) -> bool {
        self.lookup
            .observed_skip()
            .is_some_and(|skipped| scope >= skipped)
    }

    /// A position's step. `path()` handles attach gaps directly.
    fn evaluate<P: StepPackage<'db>>(
        &self,
        segment: Segment,
        position: Position<'db>,
    ) -> Step<'db, P> {
        let (scope, bindings) = match position {
            Position::Bindings { scope, bindings } => (scope, bindings),
            Position::Layer { layer, read } => {
                return self.evaluate_layer(segment, layer, read);
            },
        };
        let bound = !bindings.may_be_unbound();
        let binds = bound || !bindings.definitions().is_empty();
        let source = StepSource::Bindings {
            file: self.lookup.file(),
            scope,
            bindings,
        };
        Step {
            observed_skip: self.is_observed_skip(scope),
            ..self.new_step(segment, source, true, writes(binds, bound))
        }
    }

    /// Apply layer certainty once, after classifying the binding.
    fn new_step<P>(
        &self,
        segment: Segment,
        source: StepSource<'db, P>,
        certain: bool,
        binding: Binding,
    ) -> Step<'db, P> {
        count_work!(StepEvaluation);
        let coverage = Coverage::of(certain, binding, self.lookup.kind());
        Step {
            segment,
            name: self.lookup.name(),
            coverage,
            certain,
            possible_attach: false,
            observed_skip: false,
            source,
            shared: None,
            #[cfg(feature = "testing")]
            layer: None,
        }
    }

    fn evaluate_layer<P: StepPackage<'db>>(
        &self,
        segment: Segment,
        lookup_layer: StepLayer<'db>,
        read: FileRead,
    ) -> Step<'db, P> {
        #[cfg(feature = "testing")]
        let layer_label = LayerLabel::of(&lookup_layer);
        let db = self.db;
        let name = self.lookup.name();
        let (layer, certain, possible_attach) = match lookup_layer {
            StepLayer::Import { layer, certain } => (layer, certain, false),
            StepLayer::PossibleAttach(PossibleSupplier::Known(package)) => {
                (ImportLayer::Package(package), false, true)
            },
            StepLayer::PossibleAttach(PossibleSupplier::Dropped(supplier)) => {
                // Values need not read the individual package identities.
                count_work!(StepEvaluation);
                return Step {
                    segment,
                    name,
                    coverage: supplier.binds(db).then_some(Coverage::Possible),
                    certain: false,
                    possible_attach: true,
                    observed_skip: false,
                    source: StepSource::Package(P::opaque(|| {
                        supplier.package(db).attached_binding(db, name, true)
                    })),
                    shared: None,
                    #[cfg(feature = "testing")]
                    layer: Some(layer_label),
                };
            },
            StepLayer::OpaqueImport(package) => {
                let resolution = package.attached_binding(db, name, false);
                return Step {
                    #[cfg(feature = "testing")]
                    layer: Some(layer_label),
                    ..self.new_step(
                        segment,
                        StepSource::Package(P::opaque(|| resolution)),
                        true,
                        resolution.binding(),
                    )
                };
            },
            StepLayer::MissingBase { certain } => {
                let resolution = PackageResolution::missing_base(db, name);
                let binding = resolution.binding();
                return Step {
                    #[cfg(feature = "testing")]
                    layer: Some(layer_label),
                    ..self.new_step(
                        segment,
                        StepSource::Package(P::resolved(db, resolution)),
                        certain,
                        binding,
                    )
                };
            },
        };
        let step = |source, binding| Step {
            possible_attach,
            #[cfg(feature = "testing")]
            layer: Some(layer_label),
            ..self.new_step(segment, source, certain, binding)
        };
        let resolution = match layer {
            ImportLayer::File(file) => {
                count_work!(FileLayerBinding);
                let binding = file.export_binding(db, name);
                let source = match read {
                    FileRead::EndOfFile => StepSource::EndOfFile(file),
                    FileRead::Eager => StepSource::EagerFile(file),
                };
                return step(source, writes(binding.binds, binding.bound));
            },
            ImportLayer::SourcingFile(view) => {
                count_work!(FileLayerBinding);
                let binding = view.binds(db, name);
                return step(
                    StepSource::SourceCall(view),
                    writes(binding.binds, binding.bound),
                );
            },
            ImportLayer::Import(package) => {
                package.namespace_binding(db, name, NamespaceVisibility::Exported)
            },
            ImportLayer::Package(package) => package.attached_binding(db, name, possible_attach),
            ImportLayer::From(importer) => importer.named_import(db, name),
        };
        step(
            StepSource::Package(P::resolved(db, resolution)),
            resolution.binding(),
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
        (true, false) => Binding::Conditional(Condition::Write),
        (true, true) => Binding::Definite,
    }
}

/// What a cursor at an offset looks up, from [`File::cursor_lookup()`].
pub enum CursorLookup<'db> {
    /// The cursor is on a written name, with a walk for each lookup there.
    Occurrence(OccurrenceLookups<'db>),
    /// The cursor is on a binding's own name, a definition site rather than a
    /// use. It resolves to that binding without lookup, like rust-analyzer
    /// and ty.
    DefinitionSite(Option<Definition<'db>>),
}

/// The lookups at one written name, each with its own walk. `oak_db`
/// supplies the paths. `oak_types::Resolver` decides which apply, as in
/// `t <- 5; lapply(xs, t)`, where the argument reads `t` and `lapply()`
/// also looks a function `t` up because the value is not one.
pub struct OccurrenceLookups<'db> {
    /// The written name and the uses recorded at it.
    pub occurrence: Occurrence,
    /// One walk per use, in the order of [`Occurrence::use_ids()`].
    pub lookups: Vec<UseLookup<'db>>,
}

impl<'db> OccurrenceLookups<'db> {
    /// The walk of the use `id`, one of [`Occurrence::use_ids()`].
    pub fn lookup(&self, id: UseId) -> Option<&UseLookup<'db>> {
        self.lookups.iter().find(|lookup| lookup.id().use_id == id)
    }

    /// The lookup for untyped readers, such as name existence and fetch
    /// hints, which don't decide whether a fallback applies: the
    /// expression's, else the argument's.
    pub fn ordinary(self) -> UseLookup<'db> {
        match self.lookups.into_iter().next() {
            Some(lookup) => lookup,
            None => panic!("An occurrence without uses"),
        }
    }
}

impl File {
    /// What a cursor at `offset` looks up. `None` when `offset` is not on a
    /// name.
    pub fn cursor_lookup<'db>(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<CursorLookup<'db>> {
        let index = self.semantic_index(db);
        let Some(occurrence) = index.occurrence_at(offset) else {
            let (scope, def_id, _) = index.definition_at(offset)?;
            return Some(CursorLookup::DefinitionSite(
                self.definition(db, scope, def_id),
            ));
        };
        let lookups = occurrence
            .use_ids()
            .map(|id| self.use_lookup(db, occurrence.scope(), id))
            .collect();
        Some(CursorLookup::Occurrence(OccurrenceLookups {
            occurrence,
            lookups,
        }))
    }
}

#[cfg(feature = "testing")]
pub use tracing::WalkTrace;

#[cfg(feature = "testing")]
mod tracing {
    use std::cell::RefCell;
    use std::rc::Rc;

    use oak_semantic::semantic_index::SourceRank;
    use oak_semantic::use_def_map::Bindings;
    use oak_semantic::ScopeId;

    use super::Coverage;
    use super::Frame;
    use super::LayerLabel;
    use super::Segment;
    use super::SourcingPath;
    use super::Step;
    use super::StepSource;
    use super::UseLookup;
    use crate::File;
    use crate::SourceCallView;

    /// Records one walk, never the nested walks that load a binding.
    #[derive(Debug, Default, PartialEq, Eq, Clone)]
    pub struct WalkTrace(Option<Rc<RefCell<Vec<Event>>>>);

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Path(Option<SourcingPath>),
        Gap(Segment),
        Step(Segment, Source, Option<Coverage>),
        Exit {
            skipped: bool,
            covered: bool,
            ends_path: bool,
        },
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Source {
        Bindings(File, ScopeId, Bindings),
        EndOfFile(File),
        EagerFile(File),
        AtCall(SourceCallView),
        AfterCall(File, SourceRank),
        Package(Option<LayerLabel>),
    }

    impl UseLookup<'_> {
        pub fn trace(&mut self) -> WalkTrace {
            self.trace = WalkTrace(Some(Rc::default()));
            self.trace.clone()
        }
    }

    impl WalkTrace {
        pub(super) fn path(&self, sourcing: Option<SourcingPath>) {
            self.push(|| Event::Path(sourcing));
        }
        pub(super) fn gap(&self, segment: Segment) {
            self.push(|| Event::Gap(segment));
        }
        pub(super) fn step<P>(&self, step: &Step<P>) {
            self.push(|| {
                let source = match &step.source {
                    StepSource::Bindings {
                        file,
                        scope,
                        bindings,
                    } => Source::Bindings(*file, *scope, (*bindings).clone()),
                    StepSource::EndOfFile(file) => Source::EndOfFile(*file),
                    StepSource::EagerFile(file) => Source::EagerFile(*file),
                    StepSource::SourceCall(view) => Source::AtCall(view.clone()),
                    StepSource::AfterSource(file, rank) => Source::AfterCall(*file, *rank),
                    StepSource::Package(_) => Source::Package(step.layer),
                };
                Event::Step(step.segment, source, step.coverage)
            });
        }
        pub(super) fn exit<S>(&self, skipped: bool, frame: &Frame<S>) {
            self.push(|| Event::Exit {
                skipped,
                covered: frame.coverage.covered(),
                ends_path: frame.coverage.ends_path(),
            });
        }
        fn push(&self, event: impl FnOnce() -> Event) {
            if let Some(events) = &self.0 {
                events.borrow_mut().push(event());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use oak_semantic::semantic_index::UseKind;

    use super::Binding;
    use super::Condition;
    use super::Coverage;
    use crate::package_resolve::Missing;

    #[test]
    fn coverage_by_binding_and_use_position() {
        let possible = Some(Coverage::Possible);
        let definite = Some(Coverage::Definite);
        for kind in [UseKind::Function, UseKind::Value] {
            let coverage =
                |binding| [false, true].map(|certain| Coverage::of(certain, binding, kind));
            assert_eq!(coverage(Binding::Unresolved), [None, None]);
            for binding in [
                Binding::Conditional(Condition::Write),
                Binding::Conditional(Condition::Export),
                Binding::Incomplete(Missing::ExportNames),
                Binding::Incomplete(Missing::ExportDirectives),
            ] {
                assert_eq!(coverage(binding), [possible, possible]);
            }
            assert_eq!(coverage(Binding::Definite), [possible, definite]);
            let data = if kind == UseKind::Value {
                [possible, definite]
            } else {
                [None, None]
            };
            assert_eq!(coverage(Binding::LazyData), data);
            assert_eq!(
                coverage(Binding::Incomplete(Missing::LazyDataIndex)),
                [data[0]; 2]
            );
        }
    }
}
