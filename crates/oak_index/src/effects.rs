use std::borrow::Cow;
use std::sync::Arc;
use std::sync::LazyLock;

use aether_parser::parse;
use aether_parser::RParserOptions;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use biome_rowan::AstPtr;
use biome_rowan::TextRange;
// Re-exported so consumers reading an `AssignBinding` can name the
// `name_expr` field's type without depending on oak_core directly.
pub use oak_core::range::RangedAstPtr;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashMap;

use crate::builder::KnownFunction;
use crate::builder::WrittenScope;
use crate::declaration::Declaration;
use crate::resolver::ImportedEffects;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
use crate::semantic_index::PathCoverage;
use crate::stubs;
use crate::stubs::ParsedStub;
use crate::value::Value;

mod call_match;
mod domain;
mod operand;
mod operations;

pub use call_match::ArgumentEffect;
pub(crate) use call_match::ArgumentOrder;
pub use call_match::ArgumentUse;
pub use call_match::ArgumentUses;
pub use call_match::CallMatch;
pub use call_match::FrameReads;
pub use call_match::JoinedUses;
pub use call_match::LookupFrames;
pub use call_match::Placement;
pub use domain::ArgumentDomain;
pub use domain::CalleeDomains;
pub use domain::Domain;
pub(crate) use operand::CallEnv;
pub use operand::DeclaredResult;
pub use operations::combine_values;
pub(crate) use operations::ArgumentTreatment;
pub use operations::CombineArgument;
pub use operations::CombineOperands;

pub use crate::value_eval::CallContext;
pub(crate) use crate::value_eval::CallEvidence;
pub use crate::value_eval::CalleeImport;
pub use crate::value_eval::Lookups;
pub use crate::value_eval::StaticValue;

#[cfg(feature = "testing")]
pub mod fuzz;

/// Stub declarations grouped by function name. Each entry identifies its
/// package, and entries for the same name follow the input order of the stubs.
///
/// The builder reaches a table through [`ImportsResolver::declarations()`],
/// and the scan asks it at every call, so lookups are a hash probe and hand
/// out shared [`Arc`] handles of the stubs' own declarations.
///
/// [`ImportsResolver::declarations()`]: crate::ImportsResolver::declarations
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeclarationTable {
    by_name: FxHashMap<String, Vec<PackageDeclaration>>,
    #[cfg(feature = "testing")]
    pub(crate) full_package_lookup: bool,
}

/// A declaration with the package whose stub declares it.
#[derive(Debug, PartialEq, Eq)]
struct PackageDeclaration {
    package: String,
    declaration: Arc<Declaration>,
}

impl DeclarationTable {
    /// Index the declarations of `stubs`, given as `(package, stub)` pairs.
    /// A stub's diagnostics are logged as errors: the stubs Oak reads are
    /// expected to parse cleanly.
    pub fn new<'a>(stubs: impl IntoIterator<Item = (&'a str, &'a ParsedStub)>) -> Self {
        let mut by_name: FxHashMap<String, Vec<PackageDeclaration>> = FxHashMap::default();
        for (package, stub) in stubs {
            for diagnostic in stub.diagnostics() {
                log::error!(
                    "Stub of `{package}` at {:?}: {}",
                    diagnostic.range,
                    diagnostic.message
                );
            }
            for (function, declaration) in stub.declarations() {
                by_name
                    .entry(function.to_string())
                    .or_default()
                    .push(PackageDeclaration {
                        package: package.to_string(),
                        declaration: Arc::clone(declaration),
                    });
            }
        }
        Self {
            by_name,
            #[cfg(feature = "testing")]
            full_package_lookup: false,
        }
    }

    /// Disable the scan's package search shortcuts for undeclared names,
    /// names with only argument lookups and operators without a declared
    /// effect.
    #[cfg(feature = "testing")]
    pub fn with_full_package_lookup(mut self) -> Self {
        self.full_package_lookup = true;
        self
    }

    /// Return the package's declaration for `function` if it supplies a
    /// handler or an argument lookup. With a lookup alone, the scan checks
    /// for writers but still evaluates arguments as ordinary expressions.
    pub fn lookup(&self, package: &str, function: &str) -> Option<Arc<Declaration>> {
        self.lookup_entry(package, function)
            .filter(|declaration| shapes_lookup(declaration))
            .cloned()
    }

    /// Look up the argument domains of a `(package, function)` pair,
    /// including declarations that [`Self::lookup()`] excludes.
    pub fn lookup_domains(&self, package: &str, function: &str) -> Option<CalleeDomains> {
        CalleeDomains::new(Arc::clone(self.lookup_entry(package, function)?))
    }

    /// Whether any package declares argument domains for `function`.
    pub fn has_domains(&self, function: &str) -> bool {
        self.named(function)
            .iter()
            .any(|entry| entry.declaration.has_domains())
    }

    /// Return handlers for `function` across all packages. Unlike
    /// [`Self::lookup()`], this excludes argument lookups.
    pub(crate) fn lookup_any(&self, function: &str) -> impl Iterator<Item = &Declaration> {
        self.named(function)
            .iter()
            .map(|entry| &*entry.declaration)
            .filter(|declaration| declaration.is_semantic())
    }

    /// Return every declaration [`Self::lookup()`] can return for
    /// `function`, across all packages.
    pub(crate) fn lookup_all(&self, function: &str) -> impl Iterator<Item = &Arc<Declaration>> {
        self.named(function)
            .iter()
            .map(|entry| &entry.declaration)
            .filter(|declaration| shapes_lookup(declaration))
    }

    /// When lookup can't identify the callee, consider every declaration
    /// [`Self::lookup_all()`] finds for the name and one ordinary function
    /// (`None`).
    pub(crate) fn unidentified_suppliers(&self, function: &str) -> Vec<Option<Arc<Declaration>>> {
        self.lookup_all(function)
            .map(|declaration| Some(Arc::clone(declaration)))
            .chain([None])
            .collect()
    }

    /// Return declarations that add argument lookups, such as
    /// `MatchFun(.(FUN))` for `lapply()`, paired with the package that declares them.
    pub(crate) fn lookup_argument_uses(
        &self,
        function: &str,
    ) -> impl Iterator<Item = (&str, &Arc<Declaration>)> {
        self.named(function)
            .iter()
            .filter(|entry| entry.declaration.has_argument_lookups())
            .map(|entry| (entry.package.as_str(), &entry.declaration))
    }

    /// Unlike [`Self::lookup_any()`], this includes declarations without
    /// a handler, such as an argument domain alone.
    pub(crate) fn declares(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// Whether looking up the operator `name` can change what the scan does.
    /// That takes a declaration with an effect ([`Declaration::has_effects()`]).
    pub(crate) fn needs_operator_lookup(&self, name: &str) -> bool {
        #[cfg(feature = "testing")]
        if self.full_package_lookup {
            return true;
        }
        self.named(name)
            .iter()
            .any(|entry| entry.declaration.has_effects())
    }

    pub(crate) fn only_argument_lookups(&self, name: &str) -> bool {
        self.named(name)
            .iter()
            .all(|entry| entry.declaration.only_lookups())
    }

    /// Whether a declaration for `name` adds a lookup the index records at
    /// an argument (see [`Declaration::publishes_argument_lookups()`]).
    pub(crate) fn publishes_argument_lookups(&self, name: &str) -> bool {
        self.named(name)
            .iter()
            .any(|entry| entry.declaration.publishes_argument_lookups())
    }

    /// Include type-only returns, which the scan's `lookup()` skips.
    pub fn lookup_declaration(&self, package: &str, function: &str) -> Option<&Declaration> {
        self.lookup_entry(package, function).map(AsRef::as_ref)
    }

    fn lookup_entry(&self, package: &str, function: &str) -> Option<&Arc<Declaration>> {
        self.named(function)
            .iter()
            .find(|entry| entry.package == package)
            .map(|entry| &entry.declaration)
    }

    fn named(&self, function: &str) -> &[PackageDeclaration] {
        self.by_name.get(function).map_or(&[], Vec::as_slice)
    }
}

/// Whether the scan reads a declaration when it looks up a callee: it
/// supplies a handler or an argument lookup.
fn shapes_lookup(declaration: &Declaration) -> bool {
    declaration.is_semantic() || declaration.has_argument_lookups()
}

/// Effects of a call, resolved against the call site.
#[derive(Debug, Clone, Default)]
pub struct Effects {
    /// Per-argument effects, resolved against the call and aligned 1:1 with
    /// its arguments (see [`CallMatch::argument_effects()`]). `None` when
    /// every argument is a plain one evaluated in the caller's frame.
    pub arguments: Option<Vec<ArgumentEffect>>,
    /// Attach a package
    pub attach: Option<String>,
    /// Source one or more paths into a frame.
    pub source: Option<SourceEffect>,
    /// Write a name, as `assign("x", value)` does, in the current scope or
    /// elsewhere.
    pub assign: Option<AssignWrite>,
}

/// What an `Assign` call writes, resolved once (see `CallMatch::assign()`).
/// The name, the binding the index may publish and the destination are
/// separate facts: `assign(nm, v, envir = environment(), inherits = TRUE)`
/// has a known name and a known starting frame, yet publishes no binding.
#[derive(Debug, Clone)]
pub struct AssignWrite {
    /// The name by static evaluation, whatever frame receives it.
    pub name: Option<String>,
    /// The binding the index records in the caller's frame, if the
    /// destination justifies one.
    pub binding: Option<AssignBinding>,
    pub target: AssignTarget,
}

/// Where an `Assign` call may bind its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignTarget {
    /// The caller's frame.
    Caller,
    /// The global environment, selected by the call. At file scope this is
    /// also the caller's frame.
    Global,
    /// The first frame from the caller outward that binds the name, or the
    /// global environment, as with `inherits = TRUE`.
    Enclosing,
    /// An environment the scan can't identify, including one another
    /// argument may rebind before R reads it, or a search with `inherits`
    /// from such an environment.
    Unknown,
}

/// A recognized attach can lack a static target, which blocks absence checks.
pub enum AttachTarget {
    Static(String),
    /// The package is not known. `candidates` are the packages a reading of
    /// the call names when a flag Oak can't read chooses the reading, as in
    /// `library(magrittr, character.only = flag)`. None is attached, but each
    /// may supply a later callee.
    Dynamic {
        candidates: Vec<String>,
    },
}

/// One name an assign call binds, with the syntax handles its consumers need.
/// - The bound name feeds the symbol table.
/// - `name_expr` anchors the goto target and carries a trimmed range that can
///   be matched against a cursor (e.g. for goto/rename).
/// - `value_expr` is the expression whose value is bound, if written. A
///   read-write operator such as `%<>%` computes the value implicitly.
/// - `target` tells the walk whether the bound name is also read here.
/// - `inherits` means R may write outside the caller's frame
///   ([`AssignTarget::Enclosing`]). For example, `assign(nm, v, inherits =
///   TRUE)` searches from the caller outward for the first frame that binds
///   the name and falls back to the global environment. The index still
///   records the binding at the call.
#[derive(Debug, Clone)]
pub struct AssignBinding {
    pub name: String,
    pub name_expr: RangedAstPtr<AnyRExpression>,
    pub value_expr: Option<AstPtr<AnyRExpression>>,
    pub target: TargetAccess,
    pub inherits: bool,
}

/// The source of a callee resolution, including lookups with no known
/// declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalleeOrigin {
    /// A binding in the file's own scopes, visible at the call site.
    Local,
    /// The name is locally unbound, so the imports resolver decides it: the
    /// file's attaches, what sourcing files bring in, and base. This includes
    /// lookups that found no declaration.
    Import,
    /// `pkg::fn` or `pkg:::fn`, which no binding or attach can change.
    Qualified,
    /// Callees such as `f()()` or `x$f()` require runtime evaluation, so
    /// name lookup cannot provide a declaration.
    Dynamic,
}

/// Flow uncertainty is retained alongside the declaration so each consumer
/// can report only ambiguity relevant to the part of the declaration it uses.
#[derive(Debug, Clone)]
pub struct CalleeResolution {
    pub origin: CalleeOrigin,
    effects: ImportedEffects,
    /// All candidates for an inconclusive package lookup, including the
    /// one in `effects`. None has a site to cite in a diagnostic. A `None`
    /// entry represents a function with no handler or argument lookups.
    alternatives: Vec<Option<Arc<Declaration>>>,
    pub(crate) local_competitor: Option<EffectSite>,
    pub(crate) continuation: CalleeContinuation,
    pub(crate) skip_producers: Lookups,
    uncertainty: Option<AttachUncertainty>,
    // An enclosing binding takes priority in diagnostics, but does not
    // cancel an attach dispute about this call's effects.
    pub(crate) lazy_shadow: Option<TextRange>,
    /// Rebinding risks independent of the recorded competitors: an
    /// unconfirmed lazy shadow, unordered evaluation or hooks, a write
    /// that vetoes this name, or a file-wide `<<-` target. Each adds an
    /// ordinary candidate without a diagnostic site.
    ordinary_rebinding: bool,
    /// The function literal a local lookup selects, when the lookup
    /// establishes that one literal (see `LocalLookup::function`), whether
    /// or not its defining frame is still reachable.
    pub(crate) local_function: Option<KnownFunction>,
    /// The outermost scope where local lookup skipped a non-function,
    /// even when the callee comes from imports.
    pub(crate) skipped_scope: Option<WrittenScope>,
    /// The helper evaluation this import lookup ran in, if any. `None`
    /// outside an evaluation or when lookup doesn't reach imports.
    pub(crate) evaluation: Option<EvaluatedLookup>,
}

/// The evaluation point of an import lookup stays with the value it
/// produced, even if the helper passes, returns or stores that value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct EvaluatedLookup {
    /// The outer call that started this evaluation, at any nesting depth
    /// (see [`CalleeDependency::evaluated_at()`]).
    ///
    /// [`CalleeDependency::evaluated_at()`]: crate::semantic_index::CalleeDependency::evaluated_at
    pub(crate) call: TextRange,
    /// Whether the attaches at `call` can stand in for those at the lookup,
    /// so the inherited-shadow check can compare the lookup at `call`.
    pub(crate) sees_entry_attaches: bool,
}

/// A possible binding or attach can affect lookup even when it cannot supply
/// a source location as evidence for a diagnostic.
#[derive(Debug, Clone, Copy)]
pub(crate) enum EffectSite {
    Unconfirmed,
    Witness(TextRange),
}

impl EffectSite {
    pub(crate) fn prefer_witness(first: Option<Self>, second: Option<Self>) -> Option<Self> {
        match first {
            Some(Self::Witness(_)) => first,
            _ => second.or(first),
        }
    }

    pub(crate) fn from_coverage(coverage: Option<PathCoverage>, range: TextRange) -> Self {
        match coverage {
            Some(PathCoverage::Full | PathCoverage::Partial) => Self::Witness(range),
            None => Self::Unconfirmed,
        }
    }

    pub(crate) fn witness(self) -> Option<TextRange> {
        match self {
            Self::Unconfirmed => None,
            Self::Witness(range) => Some(range),
        }
    }
}

/// A possible attach disputes the call even when neither list has a
/// witness. Try winners from this unit's branches before file-wide witnesses.
#[derive(Debug, Clone)]
pub(crate) struct AttachUncertainty {
    pub(crate) witnesses: AttachWitnesses,
    /// Every function a possible attach may supply instead of the indexed
    /// one, including attaches outside this scan unit, whether or not a
    /// witness explains it. Never empty. A `None` entry is a function with
    /// neither a handler nor argument lookups.
    pub(crate) suppliers: Vec<Option<Arc<Declaration>>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AttachWitnesses {
    pub(crate) flow: Vec<DroppedAttach>,
    pub(crate) file: Vec<DroppedAttach>,
}

#[derive(Debug, Clone)]
pub(crate) struct DroppedAttach {
    pub(crate) package: String,
    pub(crate) attach_range: TextRange,
    pub(crate) declaration: Option<Arc<Declaration>>,
}

/// A named binding can lack a declaration. An unnamed competitor has no
/// site or declaration to consult, even if the selected binding has both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CalleeCandidate<'a> {
    Named(Option<&'a Declaration>),
    /// No handler applies to this candidate. The scan treats its arguments
    /// as ordinary expressions in the caller's frame.
    Rebinding,
}

impl<'a> CalleeCandidate<'a> {
    pub(crate) fn declaration(self) -> Option<&'a Declaration> {
        match self {
            Self::Named(declaration) => declaration,
            Self::Rebinding => None,
        }
    }
}

/// A callee selected while evaluating a helper. The body's own scan uses
/// it for argument matching and argument lookups without replacing the
/// written lookup's origin, uncertainty or dependencies.
#[derive(Debug, Clone)]
pub(crate) enum ObservedCallee {
    /// As in [`CalleeCandidate::Named`], retain a declaration only if it
    /// supplies a handler or adds argument lookups. With `None` or a
    /// lookup-only declaration, arguments are ordinary expressions, even
    /// if the lookup-only declaration rejects the call.
    Named(Option<Arc<Declaration>>),
    /// All candidates for an inconclusive package lookup, including the
    /// selected function, if any. This observation establishes how to treat
    /// an argument only if all candidates agree on that argument.
    Unconfirmed(Vec<Option<Arc<Declaration>>>),
    /// A call such as `quote(y)` in `eval(quote(y))`, whose argument
    /// `block` the enclosing `eval()` ran in the caller's frame instead of
    /// receiving it as syntax. The evaluation resolved the call's head only
    /// to find the returned argument, and the choice adds no further head
    /// or argument lookups.
    EvaluatedBlock { block: TextRange },
}

impl ObservedCallee {
    pub(crate) fn is_same_choice(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unconfirmed(left), Self::Unconfirmed(right)) => left == right,
            (Self::Named(None), Self::Named(None)) => true,
            (Self::Named(Some(left)), Self::Named(Some(right))) => {
                Arc::ptr_eq(left, right) || left == right
            },
            (Self::EvaluatedBlock { block: left }, Self::EvaluatedBlock { block: right }) => {
                left == right
            },
            _ => false,
        }
    }

    /// Include every candidate when joining argument lookups. A `None`
    /// entry counts as a candidate that adds no lookups.
    pub(crate) fn declarations(&self) -> impl Iterator<Item = Option<&Declaration>> {
        let functions = match self {
            Self::Named(declaration) => std::slice::from_ref(declaration),
            Self::Unconfirmed(functions) => functions,
            Self::EvaluatedBlock { .. } => &[None],
        };
        functions.iter().map(Option::as_deref)
    }

    /// The handler that decides how this choice treats the arguments.
    pub(crate) fn handler(&self) -> Option<&Declaration> {
        let Self::Named(declaration) = self else {
            return None;
        };
        declaration
            .as_deref()
            .filter(|declaration| declaration.is_semantic())
    }
}

impl CalleeResolution {
    /// The declaration in `effects` may not be the only candidate. For
    /// example, if Oak hasn't read a package's dataset names, a dataset may
    /// mask the package's function. A bare call would then skip the dataset
    /// and look farther down the search path.
    pub(crate) fn imported(
        origin: CalleeOrigin,
        name: &str,
        effects: ImportedEffects,
        declarations: &DeclarationTable,
        uncertainty: Option<AttachUncertainty>,
    ) -> Self {
        let alternatives = match &effects {
            ImportedEffects::Settled(_) => Vec::new(),
            ImportedEffects::Disputed(_) | ImportedEffects::PossibleWriter(_) => {
                declarations.unidentified_suppliers(name)
            },
        };
        Self {
            effects,
            alternatives,
            uncertainty,
            ..Self::settled(origin, None)
        }
    }

    /// Return the selected handler, if any. Argument lookups belong to the
    /// candidates, not the handler. They add to the ordinary check for
    /// writers passed as values rather than replacing it.
    pub fn handler(&self) -> Option<&Declaration> {
        self.effects.handler()
    }

    /// The selected candidate's declaration, which can supply a handler or
    /// argument lookups. A possible writer isn't selected, so this returns
    /// `None` even though the writer has a declaration.
    pub(crate) fn selected_declaration(&self) -> Option<&Declaration> {
        self.selected().declaration()
    }

    /// The indexed reading comes first. A possible writer competes with
    /// the indexed reading but is not itself the selected handler.
    pub(crate) fn candidates(&self) -> impl Iterator<Item = CalleeCandidate<'_>> {
        let selected = self.selected();
        let imported = self
            .alternatives
            .iter()
            .map(|declaration| CalleeCandidate::Named(declaration.as_deref()))
            .filter(move |candidate| *candidate != selected);
        let local = self.local_competitor.map(|site| match site {
            EffectSite::Witness(_) => CalleeCandidate::Named(None),
            EffectSite::Unconfirmed => CalleeCandidate::Rebinding,
        });
        let lazy = self.lazy_shadow.map(|_| CalleeCandidate::Named(None));
        let attaches = self
            .uncertainty
            .iter()
            .flat_map(|attach| &attach.suppliers)
            .map(|declaration| CalleeCandidate::Named(declaration.as_deref()));
        std::iter::once(selected)
            .chain(imported)
            .chain(local)
            .chain(lazy)
            .chain(attaches)
            .chain(
                self.ordinary_rebinding
                    .then_some(CalleeCandidate::Rebinding),
            )
    }

    /// A helper evaluation keeps the selected function for the body's own
    /// scan. If package lookup is inconclusive, it also keeps the full list
    /// of candidates. A possible writer isn't selected, so only the list
    /// is recorded in that case.
    ///
    /// The list tells the scan which arguments the candidates disagree on.
    /// The separate selection lets Oak refuse a rename when the selected
    /// function captures an argument that another evaluation reads.
    pub(crate) fn observed_callees(&self) -> impl Iterator<Item = ObservedCallee> {
        let selected = match self.selected() {
            _ if self.possible_writer().is_some() => None,
            CalleeCandidate::Rebinding => Some(ObservedCallee::Named(None)),
            CalleeCandidate::Named(_) => Some(ObservedCallee::Named(
                self.effects
                    .candidate_arc()
                    .filter(|declaration| shapes_lookup(declaration))
                    .map(Arc::clone),
            )),
        };
        let unconfirmed = (!self.alternatives.is_empty())
            .then(|| ObservedCallee::Unconfirmed(self.alternatives.clone()));
        selected.into_iter().chain(unconfirmed)
    }

    /// The dropped attaches that explain this lookup's dispute and were
    /// written within `range`.
    pub(crate) fn attach_witnesses_within(
        &self,
        range: TextRange,
    ) -> impl Iterator<Item = &DroppedAttach> {
        self.uncertainty
            .iter()
            .flat_map(|uncertainty| {
                uncertainty
                    .witnesses
                    .flow
                    .iter()
                    .chain(&uncertainty.witnesses.file)
            })
            .filter(move |attach| range.contains_range(attach.attach_range))
    }

    /// Let `attach` explain this lookup's attach dispute when the attach
    /// supplies one of the alternatives the dispute keeps. An explanation
    /// neither creates a dispute nor settles one.
    pub(crate) fn explain_attach_dispute(&mut self, attach: &DroppedAttach) {
        let Some(uncertainty) = &mut self.uncertainty else {
            return;
        };
        let Some(supplied) = &attach.declaration else {
            return;
        };
        let keeps_supplier = uncertainty.suppliers.iter().any(|supplier| {
            supplier
                .as_ref()
                .is_some_and(|supplier| Arc::ptr_eq(supplier, supplied) || supplier == supplied)
        });
        let witnesses = &uncertainty.witnesses;
        let known =
            witnesses.flow.iter().chain(&witnesses.file).any(|seen| {
                seen.attach_range == attach.attach_range && seen.package == attach.package
            });
        if keeps_supplier && !known {
            uncertainty.witnesses.flow.push(attach.clone());
        }
    }

    fn selected(&self) -> CalleeCandidate<'_> {
        if self.possible_writer().is_some() {
            CalleeCandidate::Named(None)
        } else if self.origin == CalleeOrigin::Dynamic {
            CalleeCandidate::Rebinding
        } else {
            CalleeCandidate::Named(self.effects.candidate())
        }
    }

    pub(crate) fn possible_writer(&self) -> Option<&Declaration> {
        match &self.effects {
            ImportedEffects::PossibleWriter(writer) => Some(writer),
            ImportedEffects::Settled(_) | ImportedEffects::Disputed(_) => None,
        }
    }

    /// A competing treatment is possible on this execution, not just on
    /// a later loop iteration.
    pub(crate) fn disputed(&self) -> bool {
        self.local_competitor.is_some() || !matches!(self.effects, ImportedEffects::Settled(_))
    }

    pub(crate) fn has_possible_attach(&self) -> bool {
        self.uncertainty.is_some()
    }

    pub(crate) fn with_ordinary_rebinding(mut self, ordinary_rebinding: bool) -> Self {
        self.ordinary_rebinding = ordinary_rebinding;
        self
    }

    /// Whether local flow or a possible attach can change lookup.
    pub fn lookup_may_change(&self) -> bool {
        self.ordinary_rebinding || self.local_competitor.is_some() || self.has_possible_attach()
    }

    /// Whether R may call a function other than the one whose declaration
    /// `uses` accepts: lookup may change, or lookup recorded an
    /// ambiguity relevant to that declaration. An uncertain callee gives no
    /// static value. Argument treatment is joined separately.
    pub fn is_uncertain(&self, uses: fn(&Declaration) -> bool) -> bool {
        self.disputed() ||
            self.lookup_may_change() ||
            (self.lazy_shadow.is_some() && self.handler().is_some_and(uses))
    }

    /// Construct a resolution with no recorded flow uncertainty. This lets
    /// [`ScopeContext`] implementations outside the scan return a resolution
    /// without access to the scanner's uncertainty tracking.
    pub fn settled(origin: CalleeOrigin, declaration: Option<Arc<Declaration>>) -> Self {
        Self {
            origin,
            effects: ImportedEffects::Settled(declaration),
            alternatives: Vec::new(),
            local_competitor: None,
            continuation: CalleeContinuation::default(),
            skip_producers: Lookups::default(),
            uncertainty: None,
            lazy_shadow: None,
            ordinary_rebinding: false,
            local_function: None,
            skipped_scope: None,
            evaluation: None,
        }
    }

    /// Only a single named candidate settles the call head. Which facts
    /// differ between candidates is a separate question.
    pub(crate) fn call_is_disputed(&self) -> bool {
        self.origin == CalleeOrigin::Dynamic ||
            self.disputed() ||
            self.lookup_may_change() ||
            self.lazy_shadow.is_some()
    }

    /// Report only uncertainty involving declarations accepted by `uses`,
    /// such as [`Declaration::has_value()`]. A value-only declaration should
    /// not cause an effect diagnostic, and an effect-only declaration should
    /// not cause a static-value diagnostic.
    pub fn ambiguity(&self, uses: fn(&Declaration) -> bool) -> Option<AmbiguityReason> {
        self.ambiguity_with(uses, |alternatives| {
            if self.handler().is_some() {
                return None;
            }
            alternatives
                .iter()
                .find(|attach| attach.declaration.as_deref().is_some_and(uses))
        })
    }

    /// A call can compare argument treatments on this unit's paths. Across
    /// a lazy boundary only the file candidate's declaration is available.
    pub(crate) fn ambiguity_with(
        &self,
        uses: impl Fn(&Declaration) -> bool,
        flow_witness: impl FnOnce(&[DroppedAttach]) -> Option<&DroppedAttach>,
    ) -> Option<AmbiguityReason> {
        if let Some(overwrite_range) = self.lazy_shadow {
            return self
                .handler()
                .is_some_and(&uses)
                .then_some(AmbiguityReason::LazyShadow { overwrite_range });
        }
        let attaches = &self.uncertainty.as_ref()?.witnesses;
        let witness = flow_witness(&attaches.flow).or_else(|| {
            attaches
                .file
                .iter()
                .find(|attach| attach.declaration.as_deref().is_some_and(&uses))
        })?;
        Some(AmbiguityReason::ConditionalAttach {
            package: witness.package.clone(),
            attach_range: witness.attach_range,
        })
    }
}

/// The declaration of the `sourceDir()` idiom (see [`source_dir_idiom()`]),
/// written as a stub.
pub(crate) const SOURCE_DIR_STUB: &str = r#"
sourceDir <- function(path, trace = TRUE) {
    declare(oak({ Source(.(path), envir = .(globalenv()), target = "dir") }))
}
"#;

/// HACK: This matches a `sourceDir()` call syntactically. See `?source` for the
/// definition of `sourceDir()` that people copy around:
/// https://github.com/search?q=sourceDir+language%3AR&type=code
/// This is a stopgap workaround until we can infer source effects around a
/// `list.files()` loop.
///
/// The copied `sourceDir()` idiom leaves `list.files()` at its
/// `recursive = FALSE` default, so nested scripts are excluded. It also
/// leaves `source()`'s `local` at its default, so the scripts run in the
/// global environment.
///
/// The copy forwards `...` to `source()`, where `local = TRUE` would run the
/// scripts in its own frame. The declaration lists `path` and `trace` as a
/// prefix of the formals, so an argument they don't take is unplaced and
/// leaves the source unresolved, rather than resolved into the global
/// environment. A complete signature without the dots would instead make
/// it a call R rejects, with no source at all.
pub fn source_dir_idiom(name: &str) -> Option<Arc<Declaration>> {
    static DECLARATION: LazyLock<Option<Arc<Declaration>>> = LazyLock::new(|| {
        let parsed = parse(SOURCE_DIR_STUB, RParserOptions::default());
        let stub = stubs::parse_stub(&parsed.tree());
        let declaration = Declaration::clone(stub.declaration("sourceDir")?);
        Some(Arc::new(declaration.with_signature_prefix()))
    });

    if name != "sourceDir" {
        return None;
    }
    DECLARATION.clone()
}

/// Whether an assign call may write a binding of an enclosing frame (see
/// [`Declaration::enclosing_write()`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnclosingWrite {
    /// The call binds only in the frame it targets.
    None,
    /// The call may bind this name in an enclosing frame.
    Name(String),
    /// The call may bind a name the declaration can't identify in an
    /// enclosing frame.
    Unknown,
}

/// Scope state a declaration needs that the call syntax alone can't answer,
/// backed by the builder's flow-precise binding tables.
///
/// `Substitute` uses this to tell which symbols in its argument name a
/// binding in the current scope (so they resolve here, against substitute's
/// env) from those that stay quoted (so they resolve wherever the result is
/// later evaluated).
pub trait ScopeContext {
    /// Whether `name` is bound in the current scope. With `inherits`, also
    /// counts bindings inherited from enclosing scopes, mirroring R's
    /// `get(..., inherits=)`.
    fn is_bound(&self, name: &str, inherits: bool) -> bool;

    /// Whether the current scope is the global (file) scope. R's `substitute`
    /// substitutes nothing in the global environment, so a declaration falls
    /// back to a plain quote there.
    fn is_global(&self) -> bool;

    /// Use live local bindings, then imports, for nested calls, so a local
    /// definition can shadow a declared value.
    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution;

    /// Only the scan holds frame identities. Readers see a destination and
    /// the lookups that selected it.
    ///
    /// The scan borrows the lookups from a single binding or returns an
    /// owned set when the read joins bindings from several frames.
    fn environment(&self, _name: &str) -> Option<(SelectedEnv, Cow<'_, Lookups>)> {
        None
    }

    /// Whether evaluating an argument can change a name read by another.
    fn may_write(&self, _expr: &AnyRExpression, _name: &str) -> bool {
        true
    }

    /// Return `Ok` with `name`'s statically known value, or `Err` with the
    /// evaluation lookups to record when no single value is known. Bindings
    /// that were not evaluated have empty lookups.
    ///
    /// Return `None` if the name is not bound on every path or the current
    /// region forbids reading values.
    fn static_value(&self, name: &str) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>>;

    /// What the visit of `operand` computed, for a call whose declared
    /// result is folded. `operand` is an argument of that call without
    /// its parentheses. The scan visits each call or identifier argument
    /// once, in call order, so the fold reads what it computed where it
    /// ran. Looking it up again after the call's later arguments, or after
    /// the effects of a helper entered in it, could find another binding.
    ///
    /// `Err` carries the visit's lookups when it computed no single value,
    /// and no lookups when the scan didn't visit the argument as an operand.
    /// `None` lets the fold evaluate the operand in place, as for a literal
    /// or a reader that doesn't visit arguments.
    fn visited_operand(
        &self,
        _operand: &AnyRExpression,
    ) -> Option<Result<Cow<'_, StaticValue>, Cow<'_, Lookups>>> {
        None
    }

    /// Records a successful identifier read through [`Self::static_value()`].
    /// The scan records these values so that tests outside it can check that
    /// inferred types contain them. The scan itself checks nothing.
    #[cfg(feature = "testing")]
    fn record_static_read(&mut self, _range: TextRange, _value: &Value) {}
}

/// Whether an assign effect reads its target before writing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TargetAccess {
    /// Writes the target without reading it, as in `x <- value`.
    Write,
    /// Reads the target before rebinding it. `x %<>% f()` expands to
    /// `x <- x %>% f()`, so `x` is a use and a definition.
    ReadWrite,
}

/// A call's resolved argument effects: for each argument in call order, the
/// effect it resolved to, or `None` for a plain (standard-eval) argument.
pub type ResolvedArgumentEffects = Vec<Option<ResolvedArgumentEffect>>;

/// The resolved, per-call effect of one argument. The builder consumes these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedArgumentEffect {
    /// Quote the argument, then evaluate it in `env`. `timing` says whether
    /// that happens eagerly at the call site (`evalq()`, `local()`) or later
    /// at an unknown time (`on_load()`, `reactive()`).
    EvalQ { env: EvalEnv, timing: EvalTiming },
    /// Captured unevaluated. `holes` are the sub-expressions that escape back to
    /// evaluation (e.g. bquote's `.()` contents), walked normally; everything
    /// else in the argument is inert. Empty for a plain `quote()`.
    Quote { holes: Vec<QuoteHole> },
}

/// A live expression inside otherwise captured syntax. A dynamic splice flag
/// can skip a hole; it does not turn the hole into an outstanding promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuoteHole {
    Eager(AnyRExpression),
    Possible(AnyRExpression),
}

/// What a source call runs: the paths it names, and the frame the sourced
/// code runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEffect {
    /// A vector so a collation-style callee can name several. Base `source()`
    /// resolves to one.
    pub paths: Vec<SourcePath>,
    pub env: SelectedEnv,
}

impl SourceEffect {
    pub(crate) fn new(paths: Vec<String>, target: SourceTarget, env: SelectedEnv) -> Self {
        let paths = paths
            .into_iter()
            .map(|path| SourcePath { path, target })
            .collect();
        Self { paths, env }
    }
}

/// What the scan knows about a `Source` operation at the call head.
pub(crate) enum SourcePlan {
    Resolved(SourceEffect),
    /// The path is a call that static evaluation can't fold.
    Deferred(DeferredSource),
    Unresolved,
}

/// A `Source` operation that uses the result of the path argument's
/// call rather than evaluating it twice. A file target still requires
/// exactly one path.
pub(crate) struct DeferredSource {
    /// The path argument without its parentheses.
    pub(crate) operand: AnyRExpression,
    pub(crate) target: SourceTarget,
    pub(crate) env: SelectedEnv,
    /// Evidence from reading the destination at the start of the call.
    /// Commit it only if at least one path resolves. The visit to
    /// `operand` supplies the path's own evidence.
    pub(crate) destination: CallEvidence,
}

impl DeferredSource {
    /// The operation's effect for the value the operand's visit produced.
    pub(crate) fn resolve(
        target: SourceTarget,
        env: SelectedEnv,
        value: Value,
    ) -> Option<SourceEffect> {
        let paths = value.into_character()?;
        if target == SourceTarget::File && paths.len() != 1 {
            return None;
        }
        Some(SourceEffect::new(paths, target, env))
    }
}

/// The source of the enclosing body's return value at a `ReturnEarly()`
/// call.
pub(crate) enum ReturnedOperand {
    /// The supplied argument, to read in the caller.
    Supplied(AnyRExpression),
    /// The formal's default.
    Value(Value),
    Unknown,
}

/// The environment selected by a call, relative to its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedEnv {
    /// The calling frame, as for `source(local = TRUE)`.
    Caller,
    /// The global environment, as for `source()` by default. This is the
    /// calling frame only for a call evaluated at the top level of a file.
    Global,
}

/// A path a source call names, and what that path points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePath {
    pub path: String,
    pub target: SourceTarget,
}

/// What a source function's path argument points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceTarget {
    /// A single file, as base `source()` takes.
    File,
    /// R files in a directory. [`DirWalk`] determines whether descendants count.
    Dir(DirWalk),
    /// A file or directory. `source()` takes only files, while
    /// `targets::tar_source()` takes both.
    FileOrDir(DirWalk),
}

/// Controls whether directory source targets include descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirWalk {
    /// Direct children only, matching `list.files()` without `recursive = TRUE`.
    Shallow,
    /// Every R file below the directory, matching `list.files(recursive = TRUE)`.
    Recursive,
}

/// The decoded value of a string literal.
pub(crate) fn literal_string(value: &AnyRExpression) -> Option<String> {
    let AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) = value else {
        return None;
    };
    decode_string(s.value().ok()?.text_trimmed())
}

/// Extract a name without evaluating it or looking up identifier bindings.
/// A string gives its decoded value, as evaluating it would, so
/// `library("gr\x69d")` names grid whether the package is read quoted or
/// evaluated.
pub fn resolve_quoted_symbol_or_string(value: &AnyRExpression) -> Option<String> {
    match value {
        AnyRExpression::RIdentifier(ident) => Some(ident.name_text()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(_)) => literal_string(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use biome_rowan::TextRange;

    use super::AttachUncertainty;
    use super::AttachWitnesses;
    use super::CalleeCandidate;
    use super::CalleeOrigin;
    use super::CalleeResolution;
    use super::DroppedAttach;
    use super::EffectSite;
    use super::ObservedCallee;
    use crate::resolver::ImportedEffects;
    use crate::stubs::bundled_declarations;

    #[test]
    fn candidate_disputes() {
        // A disputed declaration comes first, but a possible writer comes
        // after the ordinary function. Both contribute to the argument join.
        let check = |resolution: CalleeResolution, expected: &[CalleeCandidate<'_>]| {
            let candidates: Vec<_> = resolution.candidates().collect();
            assert_eq!(candidates, expected);
            assert_eq!(
                resolution.call_is_disputed(),
                !matches!(candidates.as_slice(), [CalleeCandidate::Named(_)])
            );
        };
        let ordinary = CalleeResolution::settled(CalleeOrigin::Import, None);
        let named = CalleeCandidate::Named(None);
        let rebinding = CalleeCandidate::Rebinding;
        check(ordinary.clone(), &[named]);
        check(CalleeResolution::settled(CalleeOrigin::Dynamic, None), &[
            rebinding,
        ]);
        let Some(writer) = bundled_declarations().lookup("base", "source") else {
            panic!("Missing source")
        };
        let declared = CalleeCandidate::Named(Some(&writer));
        check(
            CalleeResolution::settled(CalleeOrigin::Import, Some(Arc::clone(&writer))),
            &[declared],
        );
        check(
            CalleeResolution::imported(
                CalleeOrigin::Import,
                "source",
                ImportedEffects::Disputed(Arc::clone(&writer)),
                bundled_declarations(),
                None,
            ),
            &[declared, named],
        );
        check(
            CalleeResolution::imported(
                CalleeOrigin::Import,
                "source",
                ImportedEffects::PossibleWriter(Arc::clone(&writer)),
                bundled_declarations(),
                None,
            ),
            &[named, declared],
        );
        let site = TextRange::default();
        check(
            CalleeResolution {
                lazy_shadow: Some(site),
                ..ordinary.clone()
            },
            &[named, named],
        );
        check(
            CalleeResolution {
                local_competitor: Some(EffectSite::Witness(site)),
                ..ordinary.clone()
            },
            &[named, named],
        );
        check(ordinary.clone().with_ordinary_rebinding(true), &[
            named, rebinding,
        ]);
        check(
            CalleeResolution {
                local_competitor: Some(EffectSite::Unconfirmed),
                ..ordinary.clone()
            },
            &[named, rebinding],
        );
        // Candidates do not depend on witnesses: a known supplier need not
        // have a site suitable for a diagnostic, and a witness adds none.
        let witness = DroppedAttach {
            package: "mask".to_string(),
            attach_range: site,
            declaration: Some(Arc::clone(&writer)),
        };
        for (flow, file, suppliers, candidate) in [
            (vec![], vec![], vec![None], named),
            (vec![witness.clone()], vec![], vec![None], named),
            (vec![], vec![witness], vec![None], named),
            (vec![], vec![], vec![Some(Arc::clone(&writer))], declared),
        ] {
            check(
                CalleeResolution {
                    uncertainty: Some(AttachUncertainty {
                        witnesses: AttachWitnesses { flow, file },
                        suppliers,
                    }),
                    ..ordinary.clone()
                },
                &[named, candidate],
            );
        }
    }

    #[test]
    fn a_dispute_keeps_the_selected_choice_and_adds_the_alternatives() {
        // `add_callee()` must count the same selection only once, even if
        // one evaluation disputes it and another doesn't.
        for (package, name) in [("base", "source"), ("base", "lapply")] {
            let Some(declaration) = bundled_declarations().lookup(package, name) else {
                panic!("Missing {name}")
            };
            let observe = |effects: ImportedEffects| -> Vec<_> {
                CalleeResolution::imported(
                    CalleeOrigin::Import,
                    name,
                    effects,
                    bundled_declarations(),
                    None,
                )
                .observed_callees()
                .collect()
            };
            let settled = observe(ImportedEffects::Settled(Some(Arc::clone(&declaration))));
            let disputed = observe(ImportedEffects::Disputed(Arc::clone(&declaration)));
            let possible = observe(ImportedEffects::PossibleWriter(Arc::clone(&declaration)));
            let [selected] = &settled[..] else {
                panic!("Expected one choice")
            };
            let [first, alternatives] = &disputed[..] else {
                panic!("Expected two choices")
            };
            assert!(first.is_same_choice(selected));
            assert!(matches!(alternatives, ObservedCallee::Unconfirmed(_)));
            assert!(matches!(&possible[..], [only] if only.is_same_choice(alternatives)));
        }
    }
}
