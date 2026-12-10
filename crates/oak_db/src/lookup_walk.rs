//! Name lookup for one name, walked in one place.
//!
//! [`LookupWalk`] owns the lookup order, which paths are walked, each step's
//! coverage and where each path stops. Readers project what they need from
//! what it visits ([`Visit`]) and never decide to stop.

use biome_rowan::TextSize;
use oak_semantic::use_def_map::Bindings;
use oak_semantic::ScopeId;

use crate::file_imports::CollationView;
use crate::file_imports::LookupLayer;
use crate::lookup_counts::count_work;
use crate::use_lookup::EnvironmentSource;
use crate::use_lookup::UseLookup;
use crate::Db;
use crate::Definition;
use crate::ExportStatus;
use crate::File;
use crate::ImportLayer;
use crate::Name;
use crate::NamespaceVisibility;
use crate::Package;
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
    /// definitions are bound, except for a conditional export, whose
    /// package's own definitions bind the name only when the directive's
    /// condition holds.
    ///
    /// The resolver can't produce a definite scope with no resolved write:
    /// writes other than imports always resolve, and `source()` imports come
    /// from the target's `exports()`, which [`File::resolve_export()`] also
    /// reads. The rule still counts such writes because an unresolved write
    /// binds the name in R, and the value reader treats it as an unknown
    /// value.
    Writes { bound: bool },
    /// A layer where no definition resolves, with what its package says, if
    /// it binds the name to one.
    NoCandidates(Option<&'a PackageStep<'a>>),
}

impl Coverage {
    /// The coverage rule: one place for every step and reader.
    ///
    /// Writes cover the name when they bind it on every path; a conditional
    /// export's definitions don't. A layer
    /// without definitions covers it only under [`StopRule::Coverage`], from
    /// its package: an explicit or listed export, an `importFrom()` of a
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
            Known::NoCandidates(None) => false,
            Known::NoCandidates(Some(_)) if rule == StopRule::Definitions => false,
            Known::NoCandidates(Some(package)) => match (&package.supplier, package.claim) {
                (PackageSupplier::Missing(_), _) => true,
                (PackageSupplier::Package(_), None) => false,
                (PackageSupplier::Package(_), Some(claim)) => match claim {
                    ExportClaim::Explicit | ExportClaim::Listed | ExportClaim::Imported => true,
                    ExportClaim::Pattern |
                    ExportClaim::Unindexed |
                    ExportClaim::Conditional |
                    ExportClaim::LazyData => false,
                },
            },
        };
        if certain && covers {
            Coverage::Definite
        } else {
            Coverage::Possible
        }
    }
}

/// Where a [`Step`] sits in the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Segment {
    /// A non-file scope around the use, shared by every path.
    Lexical,
    /// A step of the loader environment shared by every path: this file's
    /// own top level when it comes first in the environment, and the rest of
    /// the environment when no sourcing path is walked.
    ///
    /// The rest is also labelled shared when this file's own top level,
    /// reached after a loader sibling, binds the name on every path, though a
    /// file sources this one: the sourcing files aren't read then, so the
    /// siblings in front of the top level stay shared and no sourcing path
    /// appears.
    Environment,
    /// A step of one path, after [`Visit::path()`] begins it: the file's own
    /// context, whose loader environment steps come first when a file
    /// sources this one, or one sourcing context, which starts at this
    /// file's own top level unless that step is shared.
    Alternative,
}

/// One scope or layer that contributes to the name on a path.
#[derive(Clone)]
pub(crate) struct Step<'db> {
    pub(crate) segment: Segment,
    /// The definitions that can reach the use from this step, in order. A
    /// `source()` import is replaced by the definitions it forwards to.
    /// Replacement writes are kept as they are.
    pub(crate) candidates: Vec<Definition<'db>>,
    pub(crate) coverage: Coverage,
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
}

/// The package facts of a [`Step`]: the supplier the layer binds the name
/// to and what the supplier's export metadata says.
#[derive(Clone)]
pub(crate) struct PackageStep<'db> {
    pub(crate) supplier: PackageSupplier<'db>,
    /// The supplier's export metadata for the name, read when no definition
    /// resolves and either the step can end its path or the reader asks for
    /// every claim ([`Visit::READ_CLAIMS`]). Always
    /// [`ExportClaim::Conditional`] for a conditional export whose package's
    /// own definitions are the step's candidates. `None` otherwise, for a
    /// missing supplier, and when the metadata says nothing about the name.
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
    /// supplier report reports such evidence; goto doesn't pay for it.
    const READ_CLAIMS: bool = false;

    fn step(&mut self, step: Step<'db>);

    /// A path after the steps shared by every path begins: the file's own
    /// fallback context, with `sourcing_file` `None`, or the context of a
    /// file that sources this one. The end-of-file walk doesn't identify the
    /// sourcing file and gives `None` for every path.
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
/// path. Then the paths fork. The file's own path walks the loader
/// environment, with this file's own top level at its load position, then
/// its fallback chain. Each sourcing path walks this file's own top level,
/// then its sourcing context's chain. The own top level is shared when it
/// comes first in the environment, and the whole environment is shared when
/// no sourcing path is walked. That includes a known gap in the layout:
/// when this file's own top level binds the name on every path after a
/// loader sibling, the sourcing files aren't read, so the siblings in front
/// of it stay shared and no sourcing path appears, though a file may source
/// this one. Goto's candidates are the same either way.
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
    /// ([`File::loader_fallback()`]) and the sourcing contexts come from
    /// [`File::imports_by_sourcing_file()`], every layer certainly in front.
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
    Layer(LookupLayer),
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

    /// Visit every step of every path, in lookup order.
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
        let lookup = *lookup;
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
    /// The own path's environment steps are evaluated before any is visited,
    /// because whether they are shared depends on whether a sourcing path
    /// exists, which the chains tell. A sourcing path that ends at this
    /// file's own top level builds no chain: its sourcing files come from
    /// [`File::sourced_by()`], read only when the own path ended at a loader
    /// sibling before this file's own top level.
    fn fork<V: Visit<'db>>(&self, visit: &mut V) {
        let mut positions = self.environment_positions().peekable();
        let own_first = positions
            .peek()
            .is_some_and(|position| position.is_own_top_level());
        if own_first {
            if let Some(position) = positions.next() {
                if self.visit_step(Segment::Environment, position, visit) {
                    return;
                }
            }
        }

        let mut environment = Vec::new();
        let mut environment_bound = false;
        // This file's own top level as each sourcing path starts with it,
        // when it isn't shared.
        let mut own_top_level = None;
        for position in positions {
            let own = position.is_own_top_level();
            let step = self.evaluate_counted(Segment::Environment, position, V::READ_CLAIMS);
            if own {
                own_top_level = step.clone();
            }
            let definite = covers(&step);
            environment.push(step);
            if definite {
                environment_bound = true;
                break;
            }
        }

        let own_bound = self.own_bound();
        let mut ended = Vec::new();
        let own_skipped = environment_bound && !own_first && own_top_level.is_none();
        if own_skipped {
            if let Some((step, files)) = self.skipped_own_top_level::<V>() {
                if covers(&step) {
                    ended = files;
                }
                own_top_level = step;
            }
        }

        let own_fallback = !environment_bound;
        let sourcing = !own_bound;
        let chains = match own_fallback || sourcing {
            true => self.chains(own_fallback, sourcing),
            false => Chains::default(),
        };
        let forked = !chains.sourcing.is_empty() || !ended.is_empty();

        let environment_segment = match forked {
            true => {
                visit.path(None);
                Segment::Alternative
            },
            false => Segment::Environment,
        };
        for step in environment {
            emit(step, environment_segment, visit);
        }
        if let Some(layers) = chains.own {
            if !forked {
                visit.path(None);
            }
            self.path(layers.into_iter(), visit);
        }
        for (sourcing_file, layers) in chains.sourcing {
            visit.path(sourcing_file);
            if let Some(step) = &own_top_level {
                emit(Some(step.clone()), Segment::Alternative, visit);
            }
            self.path(layers.into_iter(), visit);
        }
        for sourcing_file in ended {
            visit.path(sourcing_file);
            emit(own_top_level.clone(), Segment::Alternative, visit);
        }
    }

    /// The loader environment's positions in lookup order, with this file's
    /// own top level at its load position. Lazy, so that a step that covers
    /// the name definitely early in a long collation stops the iteration.
    fn environment_positions(&self) -> Box<dyn Iterator<Item = Position<'db>> + 'db> {
        match &self.entry {
            Entry::Use(lookup) => {
                let lookup = *lookup;
                Box::new(lookup.environment().map(|source| match source {
                    EnvironmentSource::OwnTopLevel(bindings) => Position::Bindings {
                        scope: ScopeId::from(0),
                        bindings,
                    },
                    EnvironmentSource::Sibling(member) => sibling(member),
                }))
            },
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

    /// This file's own top level as the sourcing paths start with it after
    /// the own path ended at a loader sibling before reaching it, with the
    /// files that source this one. `None` when no file does, or when there
    /// is no own top level to visit.
    fn skipped_own_top_level<V: Visit<'db>>(
        &self,
    ) -> Option<(Option<Step<'db>>, Vec<Option<File>>)> {
        let position = self.own_position()?;
        let files = self.sourcing_files();
        if files.is_empty() {
            return None;
        }
        let step = self.evaluate_counted(Segment::Alternative, position, V::READ_CLAIMS);
        Some((step, files))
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

    fn path(&self, layers: impl Iterator<Item = LookupLayer>, visit: &mut impl Visit<'db>) {
        for layer in layers {
            if self.visit_step(Segment::Alternative, Position::Layer(layer), visit) {
                break;
            }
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
        let definite = covers(&step);
        emit(step, segment, visit);
        definite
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
        let (candidates, bound) = match position {
            Position::Bindings { scope, bindings } => (
                resolve_bindings(self.db, self.file(), scope, bindings),
                !bindings.may_be_unbound(),
            ),
            Position::OwnExports => {
                let file = self.file();
                let name = self.name();
                (
                    file.resolve_export(self.db, name),
                    file.export_is_bound(self.db, name),
                )
            },
            Position::Layer(LookupLayer::Import { layer, certain }) => {
                return Some(self.evaluate_layer(segment, layer, certain, None, read_claims));
            },
            Position::Layer(LookupLayer::PossibleAttach(package)) => {
                let layer = ImportLayer::Package(package);
                return Some(self.evaluate_layer(
                    segment,
                    layer,
                    false,
                    Some(package),
                    read_claims,
                ));
            },
            Position::Layer(LookupLayer::UnknownAttaches) => return None,
        };
        Some(Step {
            segment,
            candidates,
            coverage: Coverage::of(self.rule, true, Known::Writes { bound }),
            certain: true,
            possible_attach: None,
            package: None,
        })
    }

    /// A layer's step under [`Self::rule`]. Exported package definitions bind
    /// the name on every path; a conditional export's own definitions may
    /// not. A file layer's definitions bind it when the file binds the name
    /// on every path, or at every call of a
    /// [`SourceCallView`](crate::SourceCallView).
    ///
    /// A package layer queries the one name through [`Package::resolve()`]
    /// and its export metadata. Enumerating [`Package::names()`] instead
    /// would parse every file in each package walked, even for a lookup miss.
    fn evaluate_layer(
        &self,
        segment: Segment,
        layer: ImportLayer,
        certain: bool,
        possible_attach: Option<Package>,
        read_claims: bool,
    ) -> Step<'db> {
        let db = self.db;
        let name = self.name();
        let step = |candidates: Vec<Definition<'db>>, coverage, package| Step {
            segment,
            candidates,
            coverage,
            certain,
            possible_attach,
            package,
        };

        if let Some(binding) = file_layer_binding(db, &layer, name) {
            let known = if binding.definitions.is_empty() {
                Known::NoCandidates(None)
            } else {
                Known::Writes {
                    bound: binding.definite,
                }
            };
            let coverage = Coverage::of(self.rule, certain, known);
            return step(binding.definitions, coverage, None);
        }

        let Some((supplier, access)) = package_supplier(db, &layer, name) else {
            let coverage = Coverage::of(self.rule, certain, Known::NoCandidates(None));
            return step(Vec::new(), coverage, None);
        };
        let (candidates, claim, bound) = match supplier {
            PackageSupplier::Package(package) => {
                let candidates = package.resolve(db, name, NamespaceVisibility::Exported);
                let conditional =
                    match candidates.is_empty() && is_possible_export(db, package, name) {
                        true => package.resolve(db, name, NamespaceVisibility::Internal),
                        false => Vec::new(),
                    };
                if !conditional.is_empty() {
                    // A conditional export whose package defines the name is
                    // a possible binding with known definitions, as a
                    // conditional write in a file layer is. Own definitions
                    // with no exported ones mean `export_status()` is
                    // `NotExported`, so no other claim applies.
                    (conditional, Some(ExportClaim::Conditional), false)
                } else {
                    // Export metadata is read only for a layer that can end
                    // the path, or for a reader that asks for every claim.
                    let reads_claim = self.rule == StopRule::Coverage && (certain || read_claims);
                    let claim = (candidates.is_empty() && reads_claim)
                        .then(|| export_claim(db, package, name, access))
                        .flatten();
                    (candidates, claim, true)
                }
            },
            PackageSupplier::Missing(_) => (Vec::new(), None, true),
        };
        let package = PackageStep { supplier, claim };
        let known = if candidates.is_empty() {
            Known::NoCandidates(Some(&package))
        } else {
            Known::Writes { bound }
        };
        let coverage = Coverage::of(self.rule, certain, known);
        step(candidates, coverage, Some(package))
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
    /// level, read without building their chains. The end-of-file walk
    /// doesn't identify the sourcing file and gives one `None` for all.
    fn sourcing_files(&self) -> Vec<Option<File>> {
        match &self.entry {
            Entry::Use(lookup) => lookup
                .sourcing_context_files()
                .iter()
                .copied()
                .map(Some)
                .collect(),
            Entry::EndOfFile { file, .. } => {
                let files = file.sourcing_context_files(self.db);
                match files.is_empty() {
                    true => Vec::new(),
                    false => vec![None],
                }
            },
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
    Position::Layer(LookupLayer::Import {
        layer: ImportLayer::File(member),
        certain: true,
    })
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

/// What a file layer binds a name to, from [`file_layer_binding()`].
struct FileLayerBinding<'db> {
    definitions: Vec<Definition<'db>>,
    /// The name is bound on every path through the file, or to every call of
    /// a [`SourceCallView`](crate::SourceCallView). The layer's certainty is
    /// separate.
    definite: bool,
}

/// `name`'s definitions and boundness in a file layer: a sibling's
/// end-of-file exports, or a sourcing file's bindings at its calls. `None` for
/// package layers.
///
/// Callers skip a layer whose definitions are empty, even when the name is
/// bound there to an import that resolves to nothing. Effect resolution counts
/// such a name as bound.
fn file_layer_binding<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name<'db>,
) -> Option<FileLayerBinding<'db>> {
    match layer {
        ImportLayer::File(file) => {
            count_work!(FileLayerBinding);
            let definitions = file.resolve_export(db, name);
            // `export_is_bound()` is memoized per name, so it is read only for
            // a layer callers don't skip.
            let definite = !definitions.is_empty() && file.export_is_bound(db, name);
            Some(FileLayerBinding {
                definitions,
                definite,
            })
        },
        ImportLayer::SourcingFile(view) => {
            count_work!(FileLayerBinding);
            let binding = view.binding(db, name);
            let definite = binding.is_definite();
            Some(FileLayerBinding {
                definitions: binding.definitions,
                definite,
            })
        },
        ImportLayer::Import(_) | ImportLayer::Package(_) | ImportLayer::From(_) => None,
    }
}

/// The supplier a package layer binds `name` to, with how the layer reaches
/// the supplier's exports. `None` for file layers, and for an `importFrom()`
/// layer that doesn't import `name`.
fn package_supplier<'db>(
    db: &'db dyn Db,
    layer: &ImportLayer,
    name: Name,
) -> Option<(PackageSupplier<'db>, ExportAccess)> {
    match layer {
        ImportLayer::File(_) | ImportLayer::SourcingFile(_) => None,
        ImportLayer::Import(package) => {
            Some((PackageSupplier::Package(*package), ExportAccess::Import))
        },
        ImportLayer::Package(package) => {
            Some((PackageSupplier::Package(*package), ExportAccess::Attach))
        },
        ImportLayer::From(importer) => {
            let source = importer.imported_from(db).get(name.text(db).as_str())?;
            let supplier = match importer.dependency(db, source) {
                Some(package) => PackageSupplier::Package(package),
                None => PackageSupplier::Missing(source.as_str()),
            };
            Some((supplier, ExportAccess::ImportFrom))
        },
    }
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
    let exports_known = package.exports_known(db);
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
        ExportStatus::Pattern if !exports_known => ExportClaim::Pattern,
        ExportStatus::Unrestricted if !exports_known => ExportClaim::Unindexed,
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
