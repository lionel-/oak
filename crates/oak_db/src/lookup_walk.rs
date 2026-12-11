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

use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::lookup_counts::count_work;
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
use crate::NamespaceVisibility;
use crate::Package;
use crate::SourceCallView;
use crate::SourceDb;

/// Which layers definitely cover the name, so that their path ends there.
/// Scopes, and this file's own top level, cover the name definitely when
/// they bind it on every path, under either rule. [`Coverage::of()`] states
/// the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopRule {
    /// A layer covers the name definitely when its definitions bind the name
    /// on every path through it, or, when it has no definition, when its
    /// package says it binds the name: an explicit or listed export, or an
    /// `importFrom()` of a package that isn't installed. Pattern and
    /// conditional exports, an unindexed `base` and lazy data are possible
    /// bindings.
    Coverage,
    /// A layer covers the name definitely only when it has definitions that
    /// bind the name on every path through it. A layer without definitions
    /// never ends lookup. Export metadata is read only through
    /// [`Package::resolve()`] and the tracked conditional export check
    /// [`is_possible_export()`], so a tracked caller depends on answers about
    /// the one name, not on the export claims of packages it walks past.
    Definitions,
}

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

/// What a step knows about the name, as [`Coverage::of()`] reads it.
enum Known<'a> {
    /// Writes of a scope or layer, `bound` when they bind the name on every
    /// path through it. A scope's writes count whether or not each resolves
    /// to a definition; a layer's count only when one does. A package layer's
    /// exported definitions are bound. A conditional export's own
    /// definitions are not writes of the layer: they bind the name only when
    /// the directive's condition holds, which its claim already says.
    ///
    /// At a use, the resolver can't produce a definite scope with no resolved
    /// write: writes other than imports always resolve, and `source()`
    /// imports come from the target's `exports()`, which
    /// [`File::resolve_export()`] also reads. At the end of a file in a
    /// `source()` cycle it can: `exports()` falls back to empty while
    /// [`File::export_is_bound()`] still reads the bindings from the semantic
    /// index, so the own exports step covers the name with no candidates
    /// (`test_cycle_participant_loses_end_of_file_resolution_through_exports`).
    /// The rule counts such writes because an unresolved write binds the name
    /// in R, and the value reader treats it as an unknown value. A file layer
    /// reads the same file through [`File::export_binding()`], which counts
    /// no write there.
    Writes { bound: bool },
    /// A layer with no write that can cover the name: a file layer where no
    /// definition resolves, or a package layer without exported definitions,
    /// with its package facts if it binds the name to a package. The
    /// package's metadata alone decides coverage, independently of the
    /// candidates a navigation reader asks for: a conditional export's own
    /// definitions are such candidates, and its claim says it binds the name
    /// possibly.
    NoWrites(Option<&'a PackageStep<'a>>),
}

impl Coverage {
    /// The coverage rule: one place for every step and reader.
    ///
    /// Writes cover the name when they bind it on every path. A layer
    /// without writes covers it only under [`StopRule::Coverage`], from its
    /// package's metadata, whatever navigation candidates the step gives: an
    /// explicit or listed export, an `importFrom()` of a
    /// pattern export or of an unindexed `base` (R refuses to install the
    /// importer unless the source exports the name), or an `importFrom()` of
    /// a package absent from the importer's environment. A pattern or
    /// conditional export, an unindexed `base` and lazy data are possible
    /// bindings, and so is a package whose metadata the walk didn't read. A
    /// step that isn't certainly in front of the use never covers the name
    /// definitely.
    fn of(rule: StopRule, certain: bool, known: Known) -> Self {
        let covers = match known {
            Known::Writes { bound } => bound,
            Known::NoWrites(None) => false,
            Known::NoWrites(Some(_)) if rule == StopRule::Definitions => false,
            Known::NoWrites(Some(package)) => match (&package.supplier, package.claim) {
                (PackageSupplier::Missing(_), _) => true,
                (PackageSupplier::Package(_), None) => false,
                (PackageSupplier::Package(_), Some(claim)) => claim_covers(claim),
            },
        };
        if certain && covers {
            Coverage::Definite
        } else {
            Coverage::Possible
        }
    }
}

/// Whether a package's export claim binds the name on every path.
fn claim_covers(claim: ExportClaim) -> bool {
    match claim {
        ExportClaim::Explicit | ExportClaim::Listed | ExportClaim::Imported => true,
        ExportClaim::Pattern |
        ExportClaim::Unindexed |
        ExportClaim::Conditional |
        ExportClaim::LazyData => false,
    }
}

/// Where a [`Step`] sits in the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Segment {
    /// A non-file scope around the use, shared by every path.
    Lexical,
    /// A step of one path, after [`Visit::path()`] begins it: the file's own
    /// context, which walks the loader environment and then its fallback
    /// chain, or one sourcing context. A sourcing context walks this file's
    /// own top level and then its chain. When that top level binds the name
    /// on every path, a lazy read or the end-of-file entry walks, for a file
    /// that sources this one at its top level, that file's end-of-file
    /// binding and then this file's own top level ([`LookupWalk`]). A step
    /// that more than one path walks, such as this file's own top level, is
    /// visited once on each.
    Alternative,
}

/// One scope or layer that contributes to the name on a path.
#[derive(Clone)]
pub(crate) struct Step<'db> {
    pub(crate) segment: Segment,
    /// The walk's name, which [`Self::into_candidates()`] resolves.
    name: Name<'db>,
    pub(crate) coverage: Coverage,
    /// Whether the step may bind the name, established with its coverage:
    /// some write of a scope reaches the use or the scope binds the name on
    /// every path, some definition of a file layer resolves, or a package
    /// layer has exported definitions, an export claim or a supplier absent
    /// from the importer's environment. A possible attach's incomplete
    /// metadata is not counted ([`Self::possible_attach`]).
    pub(crate) binds: bool,
    /// Whether the step is certainly in front of the use. [`Self::coverage`]
    /// already applies it. The supplier report also reads it for evidence
    /// that doesn't cover the name.
    pub(crate) certain: bool,
    /// The package of a possible attach ([`LookupLayer::PossibleAttach`]),
    /// which R may or may not have attached in front of the use. The step
    /// carries the package's candidates and evidence like any other.
    pub(crate) possible_attach: Option<Package>,
    /// What a package layer binds the name to. `None` for scopes, file
    /// layers and an `importFrom()` layer that doesn't import the name.
    pub(crate) package: Option<PackageStep<'db>>,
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
    /// A scope's, a file's, a sourcing file's at its calls and a conditional
    /// export's definitions are read only here. The walk takes those steps'
    /// coverage from facts that backdate across edits that only change
    /// definition identities ([`File::export_binding()`],
    /// [`File::source_call_binds()`], [`is_possible_export()`]), so a reader
    /// that never calls this, such as the value reader, doesn't depend on
    /// those identities. A package's exported definitions are still read
    /// while the walk evaluates the step, and this hands them over.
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
    /// read by a lazy use, or this file's own end-of-file exports.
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
            StepSource::Package(package) => package.candidates(db, name),
        }
    }
}

/// Where a package step's candidates come from.
#[derive(Clone)]
pub struct PackageSource<'db>(PackageCandidates<'db>);

#[derive(Clone)]
enum PackageCandidates<'db> {
    /// The package's exported definitions, which the walk reads to evaluate
    /// the step. Empty when the step has no candidates.
    Exported(Vec<Definition<'db>>),
    /// The package of a conditional export, whose own definitions, read on
    /// demand, bind the name only when the directive's condition holds.
    Conditional(Package),
}

impl<'db> PackageSource<'db> {
    fn candidates(self, db: &'db dyn Db, name: Name<'db>) -> Vec<Definition<'db>> {
        match self.0 {
            PackageCandidates::Exported(definitions) => definitions,
            PackageCandidates::Conditional(package) => {
                package.resolve(db, name, NamespaceVisibility::Internal)
            },
        }
    }
}

/// The package facts of a [`Step`]: the supplier the layer binds the name
/// to and what the supplier's export metadata says.
#[derive(Clone)]
pub(crate) struct PackageStep<'db> {
    pub(crate) supplier: PackageSupplier<'db>,
    /// The supplier's export metadata for the name, read when no exported
    /// definition resolves and either the step can end its path or the
    /// reader asks for every claim ([`Visit::READ_CLAIMS`]). Otherwise only
    /// a conditional export is read, as [`ExportClaim::Conditional`]. A
    /// conditional export's candidates are the package's own definitions.
    /// `None` otherwise, for a missing supplier, and when the metadata says
    /// nothing about the name.
    pub(crate) claim: Option<ExportClaim>,
}

/// The package a package layer binds the name to.
#[derive(Clone)]
pub(crate) enum PackageSupplier<'db> {
    Package(Package),
    /// An `importFrom()` source absent from the importer's environment,
    /// known by name only. The name is borrowed from the importer's
    /// [`Package::imported_from()`].
    Missing(&'db str),
}

/// What a reader projects from a [`LookupWalk`], in lookup order.
pub(crate) trait Visit<'db> {
    /// Whether package steps read their supplier's export metadata when no
    /// definition resolves, even when the step can't end its path. The
    /// supplier report reports such evidence, and the value reader turns it
    /// into a possible unknown value; goto doesn't pay for it.
    const READ_CLAIMS: bool = false;

    fn step(&mut self, step: Step<'db>);

    /// A path after the lexical scopes begins: the file's own context, with
    /// `sourcing_file` `None`, or the context of a file that sources this
    /// one. The end-of-file walk gives `None` for a sourcing path that goes
    /// on into a chain of [`File::imports_by_sourcing_file()`], which doesn't
    /// identify the sourcing file. A walk that ends in the lexical scopes
    /// begins no path.
    fn path(&mut self, _sourcing_file: Option<File>) {}

    /// The path reached an attach gap ([`LookupLayer::UnknownAttaches`]):
    /// packages that an unread attach or `Depends` list might have added. A
    /// gap is not a step. A gap behind a step that covers the name
    /// definitely isn't reached.
    fn gap(&mut self) {}
}

/// The layer chains of the paths after the loader environment, from
/// [`LookupWalk::chains()`].
#[derive(Default)]
struct Chains {
    /// The file's own fallback context.
    own: Option<Vec<LookupLayer>>,
    /// One chain per sourcing context, with the sourcing file that gives it.
    sourcing: Vec<(Option<File>, Vec<LookupLayer>)>,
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
/// or the end-of-file entry in a file that can be sourced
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
    entry: Entry<'db>,
    rule: StopRule,
}

enum Entry<'db> {
    /// A use, whose lexical scopes, environment and alternatives come from
    /// [`UseLookup`].
    Use(UseLookup<'db>),
    /// A read that sees the end-of-file state of `file`, with no lexical
    /// scopes. The file contributes its end-of-file exports to the loader
    /// environment. The file's own context is its loader fallback
    /// ([`File::loader_fallback()`]). When the file's own top level may leave
    /// the name unbound, the sourcing contexts come from
    /// [`File::imports_by_sourcing_file()`], every layer certainly in front;
    /// when it binds the name on every path, each top-level caller's context
    /// is that caller's end-of-file binding, then this file's own exports
    /// ([`LookupWalk`]).
    EndOfFile { file: File, name: Name<'db> },
}

/// What a step is evaluated from.
enum Position<'db> {
    /// Bindings of `scope` that reach the use: a non-file scope or this file's
    /// own top level.
    Bindings {
        scope: ScopeId,
        bindings: &'db Bindings,
    },
    /// This file's end-of-file exports.
    OwnExports,
    /// A layer, with how a file layer's writes describe the value.
    Layer { layer: LookupLayer, read: FileRead },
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
    /// only environment position read from bindings or own exports.
    fn is_own_top_level(&self) -> bool {
        matches!(self, Position::Bindings { .. } | Position::OwnExports)
    }
}

impl<'db> LookupWalk<'db> {
    pub(crate) fn at_use(lookup: UseLookup<'db>, rule: StopRule) -> Self {
        Self {
            db: lookup.db(),
            entry: Entry::Use(lookup),
            rule,
        }
    }

    pub(crate) fn at_end_of_file(
        db: &'db dyn Db,
        file: File,
        name: Name<'db>,
        rule: StopRule,
    ) -> Self {
        Self {
            db,
            entry: Entry::EndOfFile { file, name },
            rule,
        }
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
        let Entry::Use(lookup) = &self.entry else {
            return false;
        };
        for (scope, bindings) in lookup.lexical() {
            let position = Position::Bindings { scope, bindings };
            if self.visit_step(Segment::Lexical, position, visit) {
                return true;
            }
        }
        false
    }

    /// Walk the paths after the lexical scopes, each up to its first step
    /// that covers the name definitely.
    ///
    /// The sourcing chains are built after the own path's environment, whose
    /// own top level tells whether they are walked. When it binds the name on
    /// every path, no chain is built: a lazy read or the end-of-file entry
    /// gives each top-level caller a path that starts with the caller's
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
            let mut step = self.evaluate_counted(Segment::Alternative, position, V::READ_CLAIMS);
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
            visit.path(sourcing_file);
            if let Some(step) = &own_top_level {
                emit(Some(step.clone()), Segment::Alternative, visit);
            }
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
        let step = self.evaluate_counted(
            Segment::Alternative,
            self.caller_state(caller),
            V::READ_CLAIMS,
        );
        let step = step.filter(|step| step.binds);
        if step.is_some() && emit_covers(step, Segment::Alternative, visit) {
            return;
        }
        emit(own_top_level.clone(), Segment::Alternative, visit);
    }

    /// Where a lazy read or the end-of-file entry reads `caller`'s state of
    /// the top-level environment it shares with this file: `caller`'s end of
    /// file, an export read through [`File::export_binding()`], never a
    /// lookup in `caller`'s context. The binding there already includes this
    /// file's writes, through the import the `source()` call injects. This
    /// is the one place that picks the point at which that state is read.
    fn caller_state(&self, caller: File) -> Position<'db> {
        Position::Layer {
            layer: LookupLayer::Import {
                layer: ImportLayer::File(caller),
                certain: true,
            },
            read: FileRead::EndOfFile,
        }
    }

    /// The files that source this one at their top level, whose end-of-file
    /// state a lazy read or the end-of-file entry sees. Empty for an eager
    /// use, which runs while the `source()` call runs and so before the
    /// caller's later writes, without reading a reverse map.
    fn top_level_callers(&self) -> &'db [File] {
        match &self.entry {
            Entry::Use(lookup) if lookup.is_eager() => &[],
            Entry::Use(lookup) => lookup.file().top_level_sourcing_context_files(self.db),
            Entry::EndOfFile { file, .. } => file.top_level_sourcing_context_files(self.db),
        }
    }

    /// The loader environment's positions in lookup order, with this file's
    /// own top level at its load position. Lazy, so that a step that covers
    /// the name definitely early in a long collation stops the iteration.
    fn environment_positions(&self) -> Box<dyn Iterator<Item = Position<'db>> + 'db> {
        match &self.entry {
            Entry::Use(lookup) => Box::new(lookup.environment().map(|source| match source {
                EnvironmentSource::OwnTopLevel(bindings) => Position::Bindings {
                    scope: ScopeId::from(0),
                    bindings,
                },
                EnvironmentSource::Sibling(member) => sibling(member),
            })),
            Entry::EndOfFile { file, .. } => {
                let file = *file;
                let layers = file.cross_file_layers(self.db, CollationView::Deferred);
                Box::new(layers.environments.lookup_files().map(move |member| {
                    if member == file {
                        Position::OwnExports
                    } else {
                        sibling(member)
                    }
                }))
            },
        }
    }

    /// This file's own top level, for the sourcing paths, after the own path
    /// ended at a loader sibling before reaching it, with the files that
    /// source this one. `None` when no file does, or when there is no own top
    /// level to visit.
    fn skipped_own_top_level<V: Visit<'db>>(&self) -> Option<(Option<Step<'db>>, &'db [File])> {
        let position = self.own_position()?;
        let files = self.sourcing_files();
        if files.is_empty() {
            return None;
        }
        let step = self.evaluate_counted(Segment::Alternative, position, V::READ_CLAIMS);
        Some((step.map(Step::shared), files))
    }

    /// The fallback chain of the file's own context when `own_fallback`, and
    /// the chain of each sourcing context when `sourcing`, built together.
    fn chains(&self, own_fallback: bool, sourcing: bool) -> Chains {
        match &self.entry {
            Entry::Use(lookup) => {
                let mut chains = Chains::default();
                for (sourcing_file, layers) in lookup.alternatives(own_fallback, sourcing) {
                    match sourcing_file {
                        None => chains.own = Some(layers),
                        Some(_) => chains.sourcing.push((sourcing_file, layers)),
                    }
                }
                chains
            },
            Entry::EndOfFile { file, .. } => {
                let file = *file;
                let certain = |layers: &[ImportLayer]| -> Vec<LookupLayer> {
                    layers.iter().map(LookupLayer::certain).collect()
                };
                let own = own_fallback.then(|| certain(file.loader_fallback(self.db)));
                let sourcing = match sourcing {
                    true => file
                        .imports_by_sourcing_file(self.db)
                        .iter()
                        .map(|layers| (None, certain(layers)))
                        .collect(),
                    false => Vec::new(),
                };
                Chains { own, sourcing }
            },
        }
    }

    fn path(
        &self,
        layers: impl Iterator<Item = LookupLayer>,
        read: FileRead,
        visit: &mut impl Visit<'db>,
    ) {
        for layer in layers {
            if self.visit_step(Segment::Alternative, Position::Layer { layer, read }, visit) {
                break;
            }
        }
    }

    /// How the file layers of a sourcing path describe the value. An eager
    /// use runs while the `source()` call runs, so a sourcing file's
    /// end-of-file writes can postdate it. The end-of-file walk reads every
    /// file at its end.
    fn sourcing_read(&self) -> FileRead {
        match &self.entry {
            Entry::Use(lookup) if lookup.is_eager() => FileRead::Eager,
            Entry::Use(_) | Entry::EndOfFile { .. } => FileRead::EndOfFile,
        }
    }

    /// Evaluate `position` and visit its step, or its gap. Returns whether
    /// the step covers the name definitely.
    fn visit_step<V: Visit<'db>>(
        &self,
        segment: Segment,
        position: Position<'db>,
        visit: &mut V,
    ) -> bool {
        let step = self.evaluate_counted(segment, position, V::READ_CLAIMS);
        emit_covers(step, segment, visit)
    }

    fn evaluate_counted(
        &self,
        segment: Segment,
        position: Position<'db>,
        read_claims: bool,
    ) -> Option<Step<'db>> {
        count_work!(StepEvaluation);
        self.evaluate(segment, position, read_claims)
    }

    /// A position's step. `None` for an attach gap
    /// ([`LookupLayer::UnknownAttaches`]), which is not a step.
    fn evaluate(
        &self,
        segment: Segment,
        position: Position<'db>,
        read_claims: bool,
    ) -> Option<Step<'db>> {
        let file = self.file();
        let (source, bound, binds) = match position {
            Position::Bindings { scope, bindings } => {
                let bound = !bindings.may_be_unbound();
                (
                    StepSource::Bindings {
                        file,
                        scope,
                        bindings,
                    },
                    bound,
                    bound || !bindings.definitions().is_empty(),
                )
            },
            // Bound from the semantic index whether or not a definition
            // resolves, unlike a file layer (see `Known::Writes`).
            Position::OwnExports => {
                let name = self.name();
                let bound = file.export_is_bound(self.db, name);
                (
                    StepSource::EndOfFile(file),
                    bound,
                    bound || file.export_binding(self.db, name).binds,
                )
            },
            Position::Layer { layer, read } => {
                return self.evaluate_layer(segment, layer, read, read_claims);
            },
        };
        let coverage = Coverage::of(self.rule, true, Known::Writes { bound });
        Some(self.new_step(segment, source, coverage, binds))
    }

    /// A step of the walk's name that is certainly in front of the use and
    /// has no package facts or layer, as a scope or this file's own top
    /// level gives.
    fn new_step(
        &self,
        segment: Segment,
        source: StepSource<'db>,
        coverage: Coverage,
        binds: bool,
    ) -> Step<'db> {
        Step {
            segment,
            name: self.name(),
            coverage,
            binds,
            certain: true,
            possible_attach: None,
            package: None,
            source,
            shared: None,
            #[cfg(feature = "testing")]
            layer: None,
        }
    }

    /// A layer's step under [`Self::rule`], or `None` for an attach gap
    /// ([`LookupLayer::UnknownAttaches`]). Exported package definitions bind
    /// the name on every path; a conditional export's own definitions may
    /// not. A file layer's definitions bind it when the file binds the name
    /// on every path, or at every call of a
    /// [`SourceCallView`].
    ///
    /// A package layer queries the one name through [`Package::resolve()`]
    /// and its export metadata. Enumerating [`Package::names()`] instead
    /// would parse every file in each package walked, even for a lookup miss.
    fn evaluate_layer(
        &self,
        segment: Segment,
        lookup_layer: LookupLayer,
        read: FileRead,
        read_claims: bool,
    ) -> Option<Step<'db>> {
        #[cfg(feature = "testing")]
        let layer_label = LayerLabel::of(&lookup_layer);
        let (layer, certain, possible_attach) = match lookup_layer {
            LookupLayer::Import { layer, certain } => (layer, certain, None),
            LookupLayer::PossibleAttach(package) => {
                (ImportLayer::Package(package), false, Some(package))
            },
            LookupLayer::UnknownAttaches => return None,
        };
        let db = self.db;
        let name = self.name();
        let step = |source, coverage, binds, package| {
            Some(Step {
                certain,
                possible_attach,
                package,
                #[cfg(feature = "testing")]
                layer: layer_label,
                ..self.new_step(segment, source, coverage, binds)
            })
        };

        let no_package_candidates =
            || StepSource::Package(PackageSource(PackageCandidates::Exported(Vec::new())));
        let (supplier, access) = match layer {
            ImportLayer::File(file) => {
                count_work!(FileLayerBinding);
                let binding = file.export_binding(db, name);
                let coverage = self.file_layer_coverage(certain, binding.binds, binding.bound);
                let source = match read {
                    FileRead::EndOfFile => StepSource::EndOfFile(file),
                    FileRead::Eager => StepSource::EagerFile(file),
                };
                return step(source, coverage, binding.binds, None);
            },
            ImportLayer::SourcingFile(view) => {
                count_work!(FileLayerBinding);
                let binding = view.binds(db, name);
                let coverage = self.file_layer_coverage(certain, binding.binds, binding.bound);
                return step(StepSource::SourceCall(view), coverage, binding.binds, None);
            },
            ImportLayer::Import(package) => {
                (PackageSupplier::Package(package), ExportAccess::Import)
            },
            ImportLayer::Package(package) => {
                (PackageSupplier::Package(package), ExportAccess::Attach)
            },
            ImportLayer::From(importer) => {
                let Some(source) = importer.imported_from(db).get(name.text(db).as_str()) else {
                    // The layer doesn't import the name.
                    let coverage = Coverage::of(self.rule, certain, Known::NoWrites(None));
                    return step(no_package_candidates(), coverage, false, None);
                };
                let supplier = match importer.dependency(db, source) {
                    Some(package) => PackageSupplier::Package(package),
                    None => PackageSupplier::Missing(source.as_str()),
                };
                (supplier, ExportAccess::ImportFrom)
            },
        };
        let (exported, source, claim) = match supplier {
            PackageSupplier::Package(package) => {
                let exported = package.resolve(db, name, NamespaceVisibility::Exported);
                if !exported.is_empty() {
                    let source =
                        StepSource::Package(PackageSource(PackageCandidates::Exported(exported)));
                    (true, source, None)
                } else {
                    // Export metadata is read only for a layer that can end
                    // the path, or for a reader that asks for every claim.
                    // Any other step reads only whether the export is
                    // conditional, which tells whether the package's own
                    // definitions are candidates.
                    let reads_claim = self.rule == StopRule::Coverage && (certain || read_claims);
                    let claim = match reads_claim {
                        true => export_claim(db, package, name, access),
                        false => is_possible_export(db, package, name)
                            .then_some(ExportClaim::Conditional),
                    };
                    // A conditional export's own definitions bind the name
                    // only when the directive's condition holds, so the step
                    // covers it possibly whatever they are, and they are read
                    // only for a reader that asks for candidates. Own
                    // definitions with no exported ones mean
                    // `export_status()` is `NotExported`, so `export_claim()`
                    // gives `Conditional` whenever they exist.
                    let source = match claim {
                        Some(ExportClaim::Conditional) => StepSource::Package(PackageSource(
                            PackageCandidates::Conditional(package),
                        )),
                        _ => no_package_candidates(),
                    };
                    (false, source, claim)
                }
            },
            PackageSupplier::Missing(_) => (false, no_package_candidates(), None),
        };
        let binds = exported || claim.is_some() || matches!(supplier, PackageSupplier::Missing(_));
        let package = PackageStep { supplier, claim };
        let known = if exported {
            Known::Writes { bound: true }
        } else {
            Known::NoWrites(Some(&package))
        };
        let coverage = Coverage::of(self.rule, certain, known);
        step(source, coverage, binds, Some(package))
    }

    /// A file layer's coverage: its writes when some definition of the name
    /// resolves, bound when the file binds the name on every path, or at
    /// every call of a [`SourceCallView`]. A file layer is read through
    /// [`File::export_binding()`] and a sourcing file at its calls through
    /// [`SourceCallView::binds()`], with the definitions left to
    /// [`Step::into_candidates()`].
    ///
    /// A layer whose definitions are empty doesn't bind the name, even when
    /// the name is bound there to an import that resolves to nothing. Effect
    /// resolution counts such a name as bound.
    fn file_layer_coverage(&self, certain: bool, binds: bool, bound: bool) -> Coverage {
        let known = match binds {
            true => Known::Writes { bound },
            false => Known::NoWrites(None),
        };
        Coverage::of(self.rule, certain, known)
    }

    fn own_position(&self) -> Option<Position<'db>> {
        match &self.entry {
            Entry::Use(lookup) => lookup.top_level().map(|bindings| Position::Bindings {
                scope: ScopeId::from(0),
                bindings,
            }),
            Entry::EndOfFile { .. } => Some(Position::OwnExports),
        }
    }

    /// The sourcing files of the paths that end at this file's own top
    /// level, read without building their chains.
    fn sourcing_files(&self) -> &'db [File] {
        match &self.entry {
            Entry::Use(lookup) => lookup.sourcing_context_files(),
            Entry::EndOfFile { file, .. } => file.sourcing_context_files(self.db),
        }
    }

    fn own_bound(&self) -> bool {
        match &self.entry {
            Entry::Use(lookup) => lookup
                .top_level()
                .is_some_and(|bindings| !bindings.may_be_unbound()),
            Entry::EndOfFile { file, name } => file.export_is_bound(self.db, *name),
        }
    }

    fn file(&self) -> File {
        match &self.entry {
            Entry::Use(lookup) => lookup.file(),
            Entry::EndOfFile { file, .. } => *file,
        }
    }

    fn name(&self) -> Name<'db> {
        match &self.entry {
            Entry::Use(lookup) => lookup.name(),
            Entry::EndOfFile { name, .. } => *name,
        }
    }
}

/// Whether an evaluated position is a step that covers the name definitely.
/// A gap never does.
fn covers(step: &Option<Step>) -> bool {
    step.as_ref()
        .is_some_and(|step| step.coverage == Coverage::Definite)
}

/// Visit `step` in `segment`, or a gap for `None`, and return whether it
/// covers the name definitely, which ends its path.
fn emit_covers<'db>(
    step: Option<Step<'db>>,
    segment: Segment,
    visit: &mut impl Visit<'db>,
) -> bool {
    let definite = covers(&step);
    emit(step, segment, visit);
    definite
}

/// Visit `step` in `segment`, or a gap for `None`.
fn emit<'db>(step: Option<Step<'db>>, segment: Segment, visit: &mut impl Visit<'db>) {
    let Some(mut step) = step else {
        visit.gap();
        return;
    };
    step.segment = segment;
    visit.step(step);
}

fn sibling<'db>(member: File) -> Position<'db> {
    Position::Layer {
        layer: LookupLayer::Import {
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

/// How a package layer reaches the package whose exports it searches.
#[derive(Clone, Copy)]
enum ExportAccess {
    /// A bulk `import()`, which doesn't bring in lazy data.
    Import,
    /// An attach, which also finds lazy datasets.
    Attach,
    /// An `importFrom()` of the name. R refuses to install the importer
    /// unless the package exports the name, so the import binds it even when
    /// the package's metadata alone can't confirm the export.
    ImportFrom,
}

/// What a package's export metadata says about a name: from
/// [`export_claim()`] when no definition resolves, or
/// [`ExportClaim::Conditional`] for a conditional export's own definitions.
#[derive(Clone, Copy)]
pub(crate) enum ExportClaim {
    /// [`ExportStatus::Explicit`], which can re-export an import.
    Explicit,
    /// [`ExportStatus::Listed`].
    Listed,
    /// An `importFrom()` of a pattern export or of unindexed `base`.
    Imported,
    Pattern,
    Unindexed,
    Conditional,
    LazyData,
}

/// Classify `package`'s export metadata for `name`, read through `access`.
/// `None` when the metadata gives no evidence about `name`.
fn export_claim<'db>(
    db: &'db dyn Db,
    package: Package,
    name: Name<'db>,
    access: ExportAccess,
) -> Option<ExportClaim> {
    let text = name.text(db).as_str();
    // Read only for a pattern or unindexed status, so a claim of any other
    // kind doesn't depend on whether the package's sources have arrived.
    let exports_known = || package.exports_known(db);
    let is_lazy_data = || {
        matches!(access, ExportAccess::Attach) &&
            package
                .lazy_data(db)
                .binary_search_by(|lazy| lazy.as_str().cmp(text))
                .is_ok()
    };
    let claim = match package.export_status(db, text) {
        ExportStatus::Explicit => ExportClaim::Explicit,
        ExportStatus::Listed => ExportClaim::Listed,
        ExportStatus::Pattern if !exports_known() => ExportClaim::Pattern,
        ExportStatus::Unrestricted if !exports_known() => ExportClaim::Unindexed,
        _ if is_possible_export(db, package, name) => ExportClaim::Conditional,
        _ if is_lazy_data() => ExportClaim::LazyData,
        _ => return None,
    };
    match (access, claim) {
        (ExportAccess::ImportFrom, ExportClaim::Pattern | ExportClaim::Unindexed) => {
            Some(ExportClaim::Imported)
        },
        _ => Some(claim),
    }
}

/// Whether a conditional `NAMESPACE` directive lists `name` while
/// `package`'s export list is unknown. A known export list settles both
/// presence and absence.
///
/// Tracked so [`File::resolve()`] depends on this answer rather than on
/// [`Package::export_names()`] and [`Package::namespace()`] as a whole. Every
/// package step that misses the name asks this, so a direct read would
/// re-execute the resolution after any edit to the package's exports, even
/// one that leaves `name` unexported. The `bool` compares equal across such
/// edits, so Salsa backdates it. Reads only package inputs and `SourceDb`
/// queries over them, so it cannot take part in a cycle.
#[salsa::tracked(returns(copy))]
fn is_possible_export<'db>(db: &'db dyn SourceDb, package: Package, name: Name<'db>) -> bool {
    package.export_names(db).is_none() &&
        package
            .namespace(db)
            .possible_exports
            .contains_str(name.text(db))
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
    use super::Coverage;
    use super::Known;
    use super::StopRule;

    /// Writes that bind the name on every path cover it under both rules,
    /// whether or not any resolves to a definition, once the step is
    /// certainly in front of the use.
    #[test]
    fn test_bound_writes_without_candidates_cover_the_name_when_certain() {
        for rule in [StopRule::Coverage, StopRule::Definitions] {
            assert_eq!(
                Coverage::of(rule, true, Known::Writes { bound: true }),
                Coverage::Definite
            );
            assert_eq!(
                Coverage::of(rule, false, Known::Writes { bound: true }),
                Coverage::Possible
            );
        }
    }
}
