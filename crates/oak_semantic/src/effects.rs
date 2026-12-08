use std::sync::LazyLock;

use aether_syntax::AnyRArgumentName;
use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RArgument;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstPtr;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
// Re-exported so consumers building an `AssignBinding` (custom `AssignHandler`s)
// can name the `name_expr` field's type without depending on oak_core directly.
pub use oak_core::range::RangedAstPtr;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashMap;

use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::EvalEnv;
use crate::semantic_index::EvalTiming;
#[cfg(feature = "testing")]
use crate::value::Value;

/// Per-package tables of the functions that carry effects, static value
/// handlers or argument domains. Private data behind the `lookup()`,
/// `lookup_domains()` and `annotates()` query API below.
mod contrib;
mod domain;

pub use domain::ArgumentDomain;
pub use domain::ArgumentDomains;
pub use domain::Domain;

pub use crate::value_eval::CallContext;
pub use crate::value_eval::CalleeImport;
pub use crate::value_eval::Lookups;
pub use crate::value_eval::StaticValue;
pub use crate::value_eval::ValueHandler;

#[cfg(feature = "testing")]
pub mod fuzz;

/// Registry entries keyed by function name so they can be queried by `lookup()`
/// (package plus function) and `annotates()` (function only) probe on. Entries
/// for a name carried by several packages (e.g. `defer()` in both withr and
/// rlang) are kept in registry order, so `lookup` breaks a tie the same way a
/// scan of `REGISTRY` would.
static INDEX: LazyLock<FxHashMap<&'static str, Vec<(&'static str, &'static FunctionHandlers)>>> =
    LazyLock::new(|| {
        let mut index: FxHashMap<&'static str, Vec<(&'static str, &'static FunctionHandlers)>> =
            FxHashMap::default();
        for package in contrib::REGISTRY {
            for entry in package.functions {
                index
                    .entry(entry.function)
                    .or_default()
                    .push((package.name, &entry.handlers));
            }
        }
        index
    });

/// Effects of a call, resolved against the call site.
#[derive(Debug, Clone, Default)]
pub struct Effects {
    /// Per-argument evaluation effects, resolved against the call and aligned
    /// 1:1 with its arguments. `None` at a slot means a plain (standard-eval)
    /// argument.
    pub arguments: Option<ResolvedArgumentEffects>,
    /// Attach a package
    pub attach: Option<String>,
    /// Source one or more paths into a frame.
    pub source: Option<SourceEffect>,
    /// Bind one or more names in the current scope (`assign("x", value)`). A
    /// vector so a multi-binding callee stays expressible; base `assign` and
    /// `delayedAssign` resolve to one.
    pub assign: Option<Vec<AssignBinding>>,
}

/// A recognized attach can lack a static target. Best-effort lookup keeps
/// its quoted fallback for an unknown `character.only` flag; an absence
/// check cannot rely on that fallback.
pub enum AttachTarget {
    Static(String),
    Dynamic(Option<String>),
}

/// One name an assign call binds, with the syntax handles its consumers need.
/// - The bound name feeds the symbol table.
/// - `name_expr` anchors the goto target and carries a trimmed range that can
///   be matched against a cursor (e.g. for goto/rename).
/// - `value_expr` is what a type checker infers the binding's type from (`None`
///   with no value argument).
/// - `target` tells the walk whether the bound name is also read here.
#[derive(Debug, Clone)]
pub struct AssignBinding {
    pub name: String,
    pub name_expr: RangedAstPtr<AnyRExpression>,
    pub value_expr: Option<AstPtr<AnyRExpression>>,
    pub target: TargetAccess,
}

/// Effect handling, static evaluation and argument domains are independent.
/// For example, `c()` has a value handler but no effects, and
/// `requireNamespace()` has argument domains only.
#[derive(Debug, Clone, Copy)]
pub struct FunctionHandlers {
    /// The sole formal whose syntax is returned unchanged (not merely quoted).
    pub returns_quoted_arg: Option<&'static str>,
    pub effects: EffectsHandlers,
    pub value: Option<&'static dyn ValueHandler>,
    pub domains: Option<&'static ArgumentDomains>,
}

impl FunctionHandlers {
    pub const fn with_effects(effects: EffectsHandlers) -> Self {
        Self {
            returns_quoted_arg: None,
            effects,
            value: None,
            domains: None,
        }
    }

    pub const fn with_value(value: &'static dyn ValueHandler) -> Self {
        Self {
            returns_quoted_arg: None,
            effects: EffectsHandlers::EMPTY,
            value: Some(value),
            domains: None,
        }
    }

    pub const fn with_domains(domains: &'static ArgumentDomains) -> Self {
        Self {
            returns_quoted_arg: None,
            effects: EffectsHandlers::EMPTY,
            value: None,
            domains: Some(domains),
        }
    }

    pub fn has_effects(&self) -> bool {
        !self.effects.is_empty()
    }

    pub fn has_value(&self) -> bool {
        self.value.is_some()
    }

    /// Whether this entry has effects or a static value handler. Argument
    /// domains alone do not participate in semantic analysis.
    pub fn is_semantic(&self) -> bool {
        self.has_effects() || self.has_value()
    }
}

/// The handlers that compute a function's effects.
#[derive(Debug, Clone, Copy)]
pub struct EffectsHandlers {
    pub eval: Option<EvalAnnotation>,
    pub arguments: Option<&'static dyn EffectHandler<Output = ResolvedArgumentEffects>>,
    pub attach: Option<&'static dyn EffectHandler<Output = AttachTarget>>,
    pub source: Option<&'static dyn EffectHandler<Output = SourceEffect>>,
    pub assign: Option<&'static dyn AssignHandler>,
}

impl EffectsHandlers {
    pub const EMPTY: EffectsHandlers = EffectsHandlers {
        eval: None,
        arguments: None,
        attach: None,
        source: None,
        assign: None,
    };

    pub fn is_empty(&self) -> bool {
        self.eval.is_none() &&
            self.arguments.is_none() &&
            self.attach.is_none() &&
            self.source.is_none() &&
            self.assign.is_none()
    }
}

/// The source of a callee resolution, including lookups with no known handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalleeOrigin {
    /// A binding in the file's own scopes, visible at the call site.
    Local,
    /// The name is locally unbound, so the imports resolver decides it: the
    /// file's attaches, what sourcing files bring in, and base. This includes
    /// lookups that found no handler.
    Import,
    /// `pkg::fn` or `pkg:::fn`, which no binding or attach can change.
    Qualified,
    /// Callees such as `f()()` or `x$f()` require runtime evaluation, so
    /// name lookup cannot provide handlers.
    Dynamic,
}

/// Flow uncertainty is retained alongside the handlers so each consumer can
/// report only ambiguity relevant to the handler it uses.
#[derive(Debug, Clone)]
pub struct CalleeResolution {
    pub origin: CalleeOrigin,
    pub handlers: Option<FunctionHandlers>,
    uncertainty: Option<CalleeUncertainty>,
    /// Conditional bindings, unknown writes, file-wide `<<-` targets, a
    /// dropped attach binding the name, or a region where the call can run
    /// more than once or in another environment may make R call a different
    /// function than lookup found. Unlike `uncertainty`, this flag produces
    /// no diagnostic.
    may_be_rebound: bool,
}

/// Keep deferred lookup's historical candidates separate from witnessed
/// suppliers on realizable eager attach paths.
#[derive(Debug, Clone)]
pub(crate) enum CalleeUncertainty {
    /// A binding in an enclosing scope, whose timing relative to this lazy
    /// body is unknown, could shadow the handlers that were found.
    LazyShadow { overwrite_range: TextRange },
    /// Attaches dropped at a branch or loop join could supply missing handlers.
    /// Candidates are in reverse attach order, not a reconstructed runtime
    /// search path. Each consumer reports the first candidate with the handler
    /// it needs, even if a newer candidate binds the name without that handler.
    ConditionalAttach(Vec<DroppedAttach>),
    /// An eager candidate may affect lookup. The vector contains only proven
    /// winners; it is empty when there is a veto but no diagnostic witness.
    EagerAttach(Vec<DroppedAttach>),
}

#[derive(Debug, Clone)]
pub(crate) struct DroppedAttach {
    pub(crate) package: String,
    pub(crate) attach_range: TextRange,
    pub(crate) handlers: Option<FunctionHandlers>,
}

impl CalleeResolution {
    pub(crate) fn new(
        origin: CalleeOrigin,
        handlers: Option<FunctionHandlers>,
        uncertainty: Option<CalleeUncertainty>,
    ) -> Self {
        Self {
            origin,
            handlers,
            uncertainty,
            may_be_rebound: false,
        }
    }

    pub(crate) fn with_may_be_rebound(mut self, may_be_rebound: bool) -> Self {
        self.may_be_rebound = may_be_rebound;
        self
    }

    /// Whether a bare call may reach a different function than lookup found,
    /// with no diagnostic to report. Qualified callees are unaffected.
    pub fn may_be_rebound(&self) -> bool {
        self.may_be_rebound
    }

    /// Whether R may call a function other than the one whose handlers
    /// `uses` accepts: the name may be rebound, or lookup recorded an
    /// ambiguity relevant to those handlers. An uncertain callee gives no
    /// static value, and its argument handlers that suppress or defer
    /// evaluation imply an unknown write. The ambiguity is still reported.
    pub fn is_uncertain(&self, uses: fn(&FunctionHandlers) -> bool) -> bool {
        self.may_be_rebound || self.ambiguity(uses).is_some()
    }

    /// Construct a resolution with no recorded flow uncertainty. This lets
    /// [`ScopeContext`] implementations outside the scan return a resolution
    /// without access to the scanner's uncertainty tracking.
    pub fn settled(origin: CalleeOrigin, handlers: Option<FunctionHandlers>) -> Self {
        Self::new(origin, handlers, None)
    }

    pub(crate) fn eager_alternatives(&self) -> Option<&[DroppedAttach]> {
        match &self.uncertainty {
            Some(CalleeUncertainty::EagerAttach(alternatives)) => Some(alternatives),
            _ => None,
        }
    }

    /// Report only uncertainty involving handlers accepted by `uses`, such as
    /// [`FunctionHandlers::has_value()`]. A value-only handler should not cause
    /// an effect diagnostic, and an effect-only handler should not cause a
    /// static-value diagnostic.
    pub fn ambiguity(&self, uses: fn(&FunctionHandlers) -> bool) -> Option<AmbiguityReason> {
        match self.uncertainty.as_ref()? {
            CalleeUncertainty::LazyShadow { overwrite_range } => self
                .handlers
                .as_ref()
                .is_some_and(uses)
                .then_some(AmbiguityReason::LazyShadow {
                    overwrite_range: *overwrite_range,
                }),
            CalleeUncertainty::EagerAttach(_) if self.handlers.is_some() => None,
            CalleeUncertainty::ConditionalAttach(dropped) |
            CalleeUncertainty::EagerAttach(dropped) => dropped
                .iter()
                .find(|attach| attach.handlers.as_ref().is_some_and(uses))
                .map(|attach| AmbiguityReason::ConditionalAttach {
                    package: attach.package.clone(),
                    attach_range: attach.attach_range,
                }),
        }
    }
}

/// Look up the handlers of a `(package, function)` pair for semantic analysis.
///
/// Entries without effects or a value handler
/// ([`FunctionHandlers::is_semantic()`]) are excluded. Semantic consumers
/// treat a registry hit as evidence that the package binds the function, and
/// argument domains alone say nothing about semantics. Use
/// [`lookup_domains()`] for argument domains.
pub fn lookup(package: &str, function: &str) -> Option<&'static FunctionHandlers> {
    lookup_entry(package, function).filter(|handlers| handlers.is_semantic())
}

/// Look up the argument domains of a `(package, function)` pair, including
/// entries that [`lookup()`] excludes.
pub fn lookup_domains(package: &str, function: &str) -> Option<&'static ArgumentDomains> {
    lookup_entry(package, function)?.domains
}

/// Whether any package declares argument domains for `function`.
pub fn has_domains(function: &str) -> bool {
    INDEX.get(function).is_some_and(|entries| {
        entries
            .iter()
            .any(|(_, handlers)| handlers.domains.is_some())
    })
}

/// The semantic handlers every package registers for `function`, for a
/// consumer that can't tell which package a bare name reaches.
pub(crate) fn lookup_any(function: &str) -> impl Iterator<Item = &'static FunctionHandlers> {
    INDEX
        .get(function)
        .into_iter()
        .flatten()
        .map(|(_, handlers)| *handlers)
        .filter(|handlers| handlers.is_semantic())
}

fn lookup_entry(package: &str, function: &str) -> Option<&'static FunctionHandlers> {
    INDEX
        .get(function)?
        .iter()
        .find(|(entry_package, _)| *entry_package == package)
        .map(|(_, effects)| *effects)
}

/// Whether any package registers effects or a value handler for `name`
/// ([`FunctionHandlers::is_semantic()`]). A `false` result skips package
/// lookup during semantic callee resolution, so domain-only entries do not
/// trigger semantic resolution or inherited-shadow diagnostics.
pub fn annotates(name: &str) -> bool {
    INDEX
        .get(name)
        .is_some_and(|entries| entries.iter().any(|(_, handlers)| handlers.is_semantic()))
}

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
pub fn source_dir_idiom(name: &str) -> Option<&'static FunctionHandlers> {
    static SOURCE_DIR: FunctionHandlers = FunctionHandlers::with_effects(EffectsHandlers {
        source: Some(&SourceAnnotation {
            formals: &["path", "trace"],
            path: "path",
            target: SourceTarget::Dir(DirWalk::Shallow),
            default_path: None,
            env: EnvSelector::Fixed(SelectedEnv::Global),
        }),
        ..EffectsHandlers::EMPTY
    });

    (name == "sourceDir").then_some(&SOURCE_DIR)
}

/// Resolver for an effect of a call.
///
/// The single interface behind every effect kind (NSE, attach, source).
///
/// Handlers are contributed statically for now (a `&'static dyn` in the
/// registry), so the trait is `Sync`, which every registry `static` needs.
pub trait EffectHandler: std::fmt::Debug + Sync {
    type Output;

    /// Resolve this effect for `call`, or `None` when the call isn't in a shape
    /// this handler recognizes.
    ///
    /// `ctx` provides semantic resolution, e.g. resolve an argument to a
    /// statically known string or boolean.
    fn resolve(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<Self::Output>;

    /// The formals used to place evaluated bodies, source paths or assigned
    /// names. Return `None` if the effect does not depend on argument placement.
    ///
    /// The scan matches exact names and written positions. R also matches
    /// partial names and inserts a native pipe's left-hand side as the first
    /// argument. When placement may differ, the builder disables value reads
    /// and writes in arguments and drops source and assign effects. This
    /// prevents a partial name such as `with(d, ex = body)` from making
    /// `body` read the caller's tracked values instead of the data mask.
    fn placement_formals(&self) -> Option<Formals> {
        None
    }

    /// A declaration whose argument treatment is independent of the scan's
    /// bindings. Custom handlers may use values known only on the chosen
    /// path, so their best-effort result is not evidence about another arm.
    fn argument_declaration(&self) -> Option<&ArgumentsAnnotation> {
        None
    }

    /// The ranges of argument values that `call` evaluates in an environment
    /// it supplies rather than the caller's frame, such as `expr` in
    /// `bquote(.(x), where = e)`. Reads inside them can't see tracked values.
    fn supplied_env_arguments(&self, _call: &RCall) -> Vec<TextRange> {
        Vec::new()
    }
}

/// Where an effect is invoked. Most effects are only ever calls but an Assign
/// effect can also be a binding operator (`x %<>% f`). [`AssignHandler`] takes
/// this to disambiguate rather than a bare call.
pub enum EffectSite<'a> {
    Call(&'a RCall),
    Operator(&'a RBinaryExpression),
}

/// Resolver for an assign-like effect.
///
/// Separate from [`EffectHandler`] because an assign has two invocation shapes,
/// a call (`assign("x", v)`) and a binding operator (`x %<>% f`).
///
/// Contributed statically like [`EffectHandler`], so it's `Sync` for the
/// registry `static`s.
pub trait AssignHandler: std::fmt::Debug + Sync {
    fn resolve(&self, site: EffectSite, ctx: &mut CallContext<'_>) -> Option<Vec<AssignBinding>>;

    /// See [`EffectHandler::placement_formals()`]. Applies to call sites only.
    fn placement_formals(&self) -> Option<Formals> {
        None
    }

    /// See [`EffectHandler::supplied_env_arguments()`].
    fn supplied_env_arguments(&self, _call: &RCall) -> Vec<TextRange> {
        Vec::new()
    }

    /// Literal target of a call whose argument placement is known, without
    /// evaluating names in the caller. `None` means the target is unknown.
    fn literal_target(&self, _call: &RCall) -> Option<String> {
        None
    }

    /// The name `call` may bind in an enclosing frame rather than the
    /// current one, as `assign("p", v, inherits = TRUE)` does when an
    /// enclosing frame binds `p`. Read from the call's syntax alone, without
    /// static evaluation, so it can be asked before any scan.
    fn enclosing_write(&self, _call: &RCall) -> EnclosingWrite {
        EnclosingWrite::None
    }
}

/// Whether an assign call may write a binding of an enclosing frame (see
/// [`AssignHandler::enclosing_write()`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnclosingWrite {
    /// The call binds only in the frame it targets.
    None,
    /// The call may bind this name in an enclosing frame.
    Name(String),
    /// The call may bind a name the handler can't identify in an enclosing
    /// frame.
    Unknown,
}

/// Scope state a handler needs that the call syntax alone can't answer, backed
/// by the builder's flow-precise binding tables.
///
/// `substitute` uses this to tell which symbols in its argument name a binding
/// in the current scope (so they resolve here, against substitute's env) from
/// those that stay quoted (so they resolve wherever the result is later
/// evaluated).
pub trait ScopeContext {
    /// Whether `name` is bound in the current scope. With `inherits`, also
    /// counts bindings inherited from enclosing scopes, mirroring R's
    /// `get(..., inherits=)`.
    fn is_bound(&self, name: &str, inherits: bool) -> bool;

    /// Whether the current scope is the global (file) scope. R's `substitute`
    /// substitutes nothing in the global environment, so a handler falls back to
    /// a plain quote there.
    fn is_global(&self) -> bool;

    /// Use live local bindings, then imports, for nested calls, so a local
    /// definition can shadow a registered value handler.
    fn resolve_callee(&mut self, call: &RCall) -> CalleeResolution;

    /// Return `Ok` with `name`'s statically known value, or `Err` with the
    /// evaluation lookups to record when no single value is known. Bindings
    /// that were not evaluated have empty lookups.
    ///
    /// Return `None` if the name is not bound on every path or the current
    /// region forbids reading values.
    fn static_value(&self, name: &str) -> Option<Result<&StaticValue, &Lookups>>;

    /// Records a successful identifier read through [`Self::static_value()`].
    /// The scan records these values so that tests outside it can check that
    /// inferred types contain them. The scan itself checks nothing.
    #[cfg(feature = "testing")]
    fn record_static_read(&mut self, _range: TextRange, _value: &Value) {}
}

/// Whether an assign effect reads its target before writing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TargetAccess {
    /// Writes the target without reading it, as in `x <- value`.
    Write,
    /// Reads the target before rebinding it. `x %<>% f()` expands to
    /// `x <- x %>% f()`, so `x` is a use and a definition.
    ReadWrite,
}

/// Include formals in signature order through every argument the handler reads,
/// including earlier slots so unnamed arguments bind correctly. A `"..."` slot
/// ends positional matching. Remaining unnamed arguments belong to `...`, and
/// later formals match only by exact name, as in R.
pub type Formals = &'static [&'static str];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchKind {
    ExactName,
    Positional,
}

#[derive(Clone, Copy)]
struct FormalMatch {
    index: usize,
    kind: MatchKind,
}

/// A call's arguments indexed by the formals they match.
pub struct BoundArguments {
    formals: Formals,
    /// One entry per call argument, in call order.
    bound: Vec<BoundEntry>,
}

struct BoundEntry {
    matched: Option<FormalMatch>,
    is_named: bool,
    value: Option<AnyRExpression>,
}

/// A matched call argument, including whether it was supplied with a name.
#[derive(Debug, Clone, Copy)]
pub struct BoundArgument<'a> {
    /// The declared formal the argument matched, or `None` for an argument
    /// that belongs to `...` or matched nothing.
    pub formal: Option<&'a str>,
    /// Whether the argument has a name clause (`a = ` in `c(a = 1)`), whatever
    /// the name's spelling (`` `a` ``, `"a"`, `...`, `NULL`). Unlike `formal`,
    /// this distinguishes named from unnamed `...` elements.
    pub is_named: bool,
    /// The argument's value, or `None` for an empty argument (`f(x = )`).
    pub value: Option<&'a AnyRExpression>,
}

impl BoundArguments {
    /// Returns `None` if multiple named arguments match the same declared formal
    /// or the call has no argument list. R rejects duplicate matches.
    pub fn new(call: &RCall, formals: Formals) -> Option<Self> {
        let matched = match_arguments(call, formals)?;
        let items = call.arguments().ok()?.items();
        let bound = matched
            .into_iter()
            .zip(items.iter())
            .map(|(matched, item)| {
                let arg = item.ok();
                BoundEntry {
                    matched,
                    is_named: arg.as_ref().is_some_and(|arg| arg.name_clause().is_some()),
                    value: arg.and_then(|arg| arg.value()),
                }
            })
            .collect();
        Some(Self { formals, bound })
    }

    /// The expression bound to `formal`. Returns `None` when the call uses the
    /// default or the handler did not declare the formal.
    pub fn get(&self, formal: &str) -> Option<&AnyRExpression> {
        self.get_with_kind(formal).map(|(value, _)| value)
    }

    /// The expression and how it matched, if an expression was supplied.
    fn get_with_kind(&self, formal: &str) -> Option<(&AnyRExpression, MatchKind)> {
        let formal_idx = self.formals.iter().position(|name| *name == formal)?;
        let entry = self.bound.iter().find(|entry| {
            entry
                .matched
                .is_some_and(|matched| matched.index == formal_idx)
        })?;
        Some((entry.value.as_ref()?, entry.matched.as_ref()?.kind))
    }

    /// Returns each call argument in call order.
    pub fn arguments(&self) -> impl Iterator<Item = BoundArgument<'_>> + '_ {
        self.bound.iter().map(|entry| BoundArgument {
            formal: entry.matched.map(|matched| self.formals[matched.index]),
            is_named: entry.is_named,
            value: entry.value.as_ref(),
        })
    }

    pub fn len(&self) -> usize {
        self.bound.len()
    }
    pub fn is_empty(&self) -> bool {
        self.bound.is_empty()
    }
}

/// Exact named matches take priority over positional matches. Unnamed arguments
/// fill remaining slots in signature order, stopping at `"..."`.
///
/// Each result entry is a formal match or `None` for an unmatched argument,
/// including arguments belonging to `...`. Unmatched names may repeat.
/// The entire result is `None` if multiple named arguments match the same
/// declared formal or the call has no argument list.
fn match_arguments(call: &RCall, formals: Formals) -> Option<Vec<Option<FormalMatch>>> {
    let items = call.arguments().ok()?.items();

    let arg_count = items.iter().count();
    let mut matched: Vec<Option<FormalMatch>> = vec![None; arg_count];
    let mut consumed = vec![false; formals.len()];

    for (i, item) in items.iter().enumerate() {
        let Ok(arg) = item else { continue };
        let Some(formal_idx) = match_named(&arg, formals) else {
            continue;
        };
        // TODO: Diagnose duplicate formal matches, which R rejects. Handlers
        // have no diagnostic channel, and `Formals` may omit unread formals,
        // so a general lint needs the resolved callee's full signature.
        if consumed[formal_idx] {
            return None;
        }
        consumed[formal_idx] = true;
        matched[i] = Some(FormalMatch {
            index: formal_idx,
            kind: MatchKind::ExactName,
        });
    }

    // Unnamed arguments cannot have a named match, so `matched[i]` needs no check.
    let positional = formals
        .iter()
        .position(|formal| *formal == "...")
        .unwrap_or(formals.len());
    let mut next_slot = 0usize;
    for (i, item) in items.iter().enumerate() {
        let Ok(arg) = item else { continue };
        if arg.name_clause().is_some() {
            continue;
        }
        while next_slot < positional && consumed[next_slot] {
            next_slot += 1;
        }
        let Some(formal_idx) = (next_slot < positional).then_some(next_slot) else {
            continue;
        };
        consumed[formal_idx] = true;
        matched[i] = Some(FormalMatch {
            index: formal_idx,
            kind: MatchKind::Positional,
        });
        next_slot += 1;
    }

    Some(matched)
}

/// Only exact names match. Partial argument matching is not supported.
///
/// TODO: Decide whether to support partial matching or rely on linting it.
fn match_named(arg: &RArgument, formals: Formals) -> Option<usize> {
    let name = argument_name(arg)?;
    formals
        .iter()
        .position(|formal| *formal != "..." && *formal == name.as_str())
}

fn argument_name(arg: &RArgument) -> Option<String> {
    match arg.name_clause()?.name().ok()? {
        AnyRArgumentName::RIdentifier(ident) => Some(ident.name_text()),
        AnyRArgumentName::RStringValue(s) => Some(s.inner_string_text().ok()?.to_string()),
        _ => None,
    }
}

/// Whether some named argument of `call` matches none of `formals` exactly.
/// R may still match it partially (`with(d, ex = body)` supplies `expr`), so
/// the placement [`BoundArguments`] computes is incomplete. A name
/// [`argument_name()`] can't read counts as unmatched.
pub(crate) fn has_inexact_name(call: &RCall, formals: Formals) -> bool {
    let Ok(args) = call.arguments() else {
        return false;
    };
    args.items()
        .iter()
        .flatten()
        .any(|arg| arg.name_clause().is_some() && match_named(&arg, formals).is_none())
}

/// Whether `call` forwards `...`. R places the arguments it holds by names
/// and positions the scan can't see, so the placement [`BoundArguments`]
/// computes is incomplete.
pub(crate) fn forwards_dots(call: &RCall) -> bool {
    let Ok(args) = call.arguments() else {
        return false;
    };
    args.items()
        .iter()
        .flatten()
        .any(|arg| matches!(arg.value(), Some(AnyRExpression::RDots(_))))
}

/// A call's resolved argument effects: for each argument in call order, the
/// effect it resolved to, or `None` for a plain (standard-eval) argument.
pub type ResolvedArgumentEffects = Vec<Option<ResolvedArgumentEffect>>;

/// The resolved, per-call effect of one argument. The builder consumes these.
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
pub enum QuoteHole {
    Eager(AnyRExpression),
    Possible(AnyRExpression),
}

/// Declares how a function evaluates its annotated arguments, and serves as the
/// default [`EffectHandler`] for it by matching the declaration to a call.
#[derive(Debug, Clone, Copy)]
pub struct ArgumentsAnnotation {
    pub formals: Formals,
    pub arguments: &'static [Argument],
}

#[derive(Debug)]
pub struct Argument {
    pub name: &'static str,
    pub effect: ArgumentEffect,
}

/// What static operation an argument's evaluation calls for, mirroring R's
/// evaluation model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentEffect {
    /// Quote the argument, then evaluate it in `env`. `timing` says whether
    /// that happens eagerly at the call site (`evalq()`, `local()`) or later
    /// at an unknown time (`on_load()`, `reactive()`).
    EvalQ { env: EvalEnv, timing: EvalTiming },
    /// Captured unevaluated, so its symbols are not uses and nothing in it runs.
    /// `quote`. A function that unquotes (`bquote()`, whose `.()` holes escape)
    /// can't be expressed statically, and must use a custom handler instead of
    /// this variant.
    Quote,
}

impl ArgumentEffect {
    fn resolve(self) -> ResolvedArgumentEffect {
        match self {
            ArgumentEffect::EvalQ { env, timing } => ResolvedArgumentEffect::EvalQ { env, timing },
            ArgumentEffect::Quote => ResolvedArgumentEffect::Quote { holes: Vec::new() },
        }
    }
}

impl ArgumentsAnnotation {
    pub(crate) fn effect(&self, formal: &str) -> Option<ArgumentEffect> {
        self.arguments
            .iter()
            .find(|argument| argument.name == formal)
            .map(|argument| argument.effect)
    }
}

impl EffectHandler for ArgumentsAnnotation {
    type Output = ResolvedArgumentEffects;

    fn resolve(&self, call: &RCall, _ctx: &mut CallContext<'_>) -> Option<ResolvedArgumentEffects> {
        let Some(bound) = BoundArguments::new(call, self.formals) else {
            return Some(inert_argument_effects(call));
        };
        Some(
            bound
                .arguments()
                .map(|argument| self.effect(argument.formal?).map(ArgumentEffect::resolve))
                .collect(),
        )
    }

    fn argument_declaration(&self) -> Option<&ArgumentsAnnotation> {
        Some(self)
    }

    /// Only eager bodies run before the call returns, in a frame the scan
    /// tracks. A lazy body (`on.exit()`, `reactive()`) inherits no values
    /// either way.
    fn placement_formals(&self) -> Option<Formals> {
        let has_eager_body = self.arguments.iter().any(|argument| {
            matches!(argument.effect, ArgumentEffect::EvalQ {
                timing: EvalTiming::Eager,
                ..
            })
        });
        has_eager_body.then_some(self.formals)
    }
}

/// Effects for a call whose arguments [`BoundArguments::new()`] can't match.
/// R rejects such a call before evaluating any argument, so every argument
/// stays inert. Treating them as plain arguments instead would scan bindings
/// that never happen, such as the `c <- identity` in
/// `substitute(expr = { c <- identity }, expr = NULL)`.
pub(crate) fn inert_argument_effects(call: &RCall) -> ResolvedArgumentEffects {
    let count = match call.arguments() {
        Ok(args) => args.items().iter().count(),
        Err(_) => 0,
    };
    vec![Some(ResolvedArgumentEffect::Quote { holes: Vec::new() }); count]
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

/// The environment selected by a call, relative to its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedEnv {
    /// The calling frame, as for `source(local = TRUE)`.
    Caller,
    /// The global environment, as for `source()` by default. This is the
    /// calling frame only for a call evaluated at the top level of a file.
    Global,
}

/// How an annotation selects the environment in which code runs.
#[derive(Debug, Clone, Copy)]
pub enum EnvSelector {
    Fixed(SelectedEnv),
    If {
        condition: &'static str,
        default: bool,
        then_env: SelectedEnv,
        else_env: SelectedEnv,
    },
    FromArg {
        formal: &'static str,
        default: SelectedEnv,
    },
}

/// Evaluate the value supplied for `expr` in the selected environment.
/// Unlike `EvalQ`, this does not capture the argument's syntax.
#[derive(Debug, Clone, Copy)]
pub struct EvalAnnotation {
    pub formals: Formals,
    pub expr: &'static str,
    pub env: EnvSelector,
}

impl EnvSelector {
    /// A default applies only to an omitted argument, not an unknown value.
    pub(crate) fn resolve(
        self,
        bound: &BoundArguments,
        ctx: &mut CallContext<'_>,
    ) -> Result<SelectedEnv, String> {
        match self {
            Self::Fixed(env) => Ok(env),
            Self::If {
                condition,
                default,
                then_env,
                else_env,
            } => {
                let selected = match bound.get(condition) {
                    None => default,
                    Some(value) => ctx
                        .resolve_static_bool(value)
                        .ok_or_else(|| format!("{condition} is not a known logical value"))?,
                };
                Ok(if selected { then_env } else { else_env })
            },
            Self::FromArg { formal, default } => match bound.get(formal) {
                None => Ok(default),
                Some(_) => Err(format!("explicit environment `{formal}` is not tracked")),
            },
        }
    }
}

/// A path a source call names, and what that path points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePath {
    pub path: String,
    pub target: SourceTarget,
}

/// What a source function's path argument points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Declares how a source function (`source()`) names what it reads, and serves
/// as the default [`EffectHandler`] for it by pulling that path out of a call.
#[derive(Debug, Clone, Copy)]
pub struct SourceAnnotation {
    pub formals: Formals,
    pub path: &'static str,
    /// Whether that argument names a file or a directory.
    pub target: SourceTarget,
    /// Default path if no argument is suppolied (`tar_source()` defaults to
    /// `files = "R"`).
    pub default_path: Option<&'static str>,
    pub env: EnvSelector,
}

impl EffectHandler for SourceAnnotation {
    type Output = SourceEffect;

    fn resolve(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<SourceEffect> {
        let unresolved = |reason: &str| {
            log::trace!(
                "Source call at {:?} unresolved: {reason}",
                call.syntax().text_trimmed_range()
            );
            None
        };
        let Some(bound) = BoundArguments::new(call, self.formals) else {
            return unresolved("arguments do not match the source signature");
        };

        let env = match self.env.resolve(&bound, ctx) {
            Ok(env) => env,
            Err(reason) => return unresolved(&reason),
        };

        let paths = match bound.get(self.path) {
            Some(value) => {
                let Some(paths) = ctx.resolve_static_character(value) else {
                    let range = value.syntax().text_trimmed_range();
                    if let AnyRExpression::RIdentifier(ident) = value {
                        log::trace!("Source path at {range:?} unresolved: no static character value for `{}`", ident.name_text());
                    } else {
                        log::trace!("Source path at {range:?} unresolved: expression has no static character value");
                    }
                    return None;
                };
                paths
            },
            None => match self.default_path {
                Some(path) => vec![path.to_string()],
                None => return unresolved("no path argument or default path"),
            },
        };

        if self.target == SourceTarget::File && paths.len() != 1 {
            return unresolved("expected exactly one file path");
        }

        let paths = paths
            .into_iter()
            .map(|path| SourcePath {
                path,
                target: self.target,
            })
            .collect();
        Some(SourceEffect { paths, env })
    }

    fn placement_formals(&self) -> Option<Formals> {
        Some(self.formals)
    }
}

/// Declares how an assign function (`assign()`, `delayedAssign()`) names the
/// variable it binds, and serves as the default [`EffectHandler`] for it by
/// pulling that name out of a call.
#[derive(Debug, Clone, Copy)]
pub struct AssignAnnotation {
    pub formals: Formals,
    /// Formal holding the bound name.
    pub name: &'static str,
    /// Formal holding the bound value.
    pub value: &'static str,
    /// Formals that select where the binding lands. `delayedAssign()` takes two
    /// environments and only `assign.env` is one of these.
    pub target_env: Formals,
    /// Formals that select where the value is evaluated, `eval.env` for
    /// `delayedAssign()`. When one is supplied, the value can't read tracked
    /// values.
    pub value_env: Formals,
    /// Formal that makes the call bind in the nearest enclosing frame that
    /// already binds the name, `inherits` for `assign()`.
    pub inherits: Option<&'static str>,
}

impl AssignHandler for AssignAnnotation {
    fn resolve(&self, site: EffectSite, ctx: &mut CallContext<'_>) -> Option<Vec<AssignBinding>> {
        let EffectSite::Call(call) = site else {
            return None;
        };
        let bound = BoundArguments::new(call, self.formals)?;

        // An explicit target environment binds outside the current scope, which
        // we don't currently support.
        if self
            .target_env
            .iter()
            .any(|formal| bound.get(formal).is_some())
        {
            return None;
        }

        let name_expr = bound.get(self.name)?;
        let name = ctx.resolve_static_string(name_expr)?;

        Some(vec![AssignBinding {
            name,
            name_expr: RangedAstPtr::new(name_expr),
            value_expr: bound.get(self.value).map(AstPtr::new),
            target: TargetAccess::Write,
        }])
    }

    fn placement_formals(&self) -> Option<Formals> {
        Some(self.formals)
    }

    fn supplied_env_arguments(&self, call: &RCall) -> Vec<TextRange> {
        let Some(bound) = BoundArguments::new(call, self.formals) else {
            return Vec::new();
        };
        if !self
            .value_env
            .iter()
            .any(|formal| bound.get(formal).is_some())
        {
            return Vec::new();
        }
        bound
            .get(self.value)
            .map(|value| value.syntax().text_trimmed_range())
            .into_iter()
            .collect()
    }

    fn literal_target(&self, call: &RCall) -> Option<String> {
        literal_string(BoundArguments::new(call, self.formals)?.get(self.name)?)
    }

    /// Anything but an absent or literal `FALSE` `inherits` may search
    /// enclosing frames. The name must be a literal string, decoded, since
    /// no binding is tracked yet to read a value from.
    fn enclosing_write(&self, call: &RCall) -> EnclosingWrite {
        let Some(inherits) = self.inherits else {
            return EnclosingWrite::None;
        };
        // R rejects the call before assigning anything.
        let Some(bound) = BoundArguments::new(call, self.formals) else {
            return EnclosingWrite::None;
        };
        if has_inexact_name(call, self.formals) || forwards_dots(call) {
            return EnclosingWrite::Unknown;
        }
        let searches = bound
            .get(inherits)
            .is_some_and(|value| !matches!(value, AnyRExpression::RFalseExpression(_)));
        if !searches &&
            !self
                .target_env
                .iter()
                .any(|formal| bound.get(formal).is_some())
        {
            return EnclosingWrite::None;
        }
        match bound.get(self.name).and_then(literal_string) {
            Some(name) => EnclosingWrite::Name(name),
            None => EnclosingWrite::Unknown,
        }
    }
}

/// The decoded value of a string literal.
fn literal_string(value: &AnyRExpression) -> Option<String> {
    let AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) = value else {
        return None;
    };
    decode_string(s.value().ok()?.text_trimmed())
}

/// Handler for a binding operator (`x %<>% f()`, `x %<~% expr`, `x := expr`).
#[derive(Debug, Clone, Copy)]
pub struct BindingOperatorHandler {
    /// Whether the target is also read (compound operators like `%<>%`).
    pub target: TargetAccess,
}

impl AssignHandler for BindingOperatorHandler {
    fn resolve(&self, site: EffectSite, _ctx: &mut CallContext<'_>) -> Option<Vec<AssignBinding>> {
        let EffectSite::Operator(bin) = site else {
            return None;
        };
        let left = bin.left().ok()?;
        let right = bin.right().ok()?;

        let name = resolve_quoted_symbol_or_string(&left)?;

        Some(vec![AssignBinding {
            name,
            name_expr: RangedAstPtr::new(&left),
            value_expr: Some(AstPtr::new(&right)),
            target: self.target,
        }])
    }
}

/// Extract a name without evaluating it or looking up identifier bindings.
pub fn resolve_quoted_symbol_or_string(value: &AnyRExpression) -> Option<String> {
    match value {
        AnyRExpression::RIdentifier(ident) => Some(ident.name_text()),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            Some(s.inner_string_text().ok()?.to_string())
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use aether_parser::parse;
    use aether_parser::RParserOptions;
    use aether_syntax::RCall;
    use biome_rowan::AstNode;

    use super::BoundArguments;
    use super::MatchKind;

    fn call(source: &str) -> RCall {
        let parsed = parse(source, RParserOptions::default());
        assert!(!parsed.has_errors());
        parsed
            .tree()
            .syntax()
            .descendants()
            .find_map(RCall::cast)
            .unwrap()
    }

    #[test]
    fn bound_arguments_preserve_match_kind_and_existing_views() {
        let call = call("f(second = 2, 1, unused = 3, tail = 4, ... = 5)");
        let bound = BoundArguments::new(&call, &["first", "second", "...", "tail"]).unwrap();
        assert_eq!(
            bound.get_with_kind("first").unwrap().1,
            MatchKind::Positional
        );
        assert_eq!(
            bound.get_with_kind("second").unwrap().1,
            MatchKind::ExactName
        );
        assert_eq!(bound.get_with_kind("tail").unwrap().1, MatchKind::ExactName);
        assert!(bound.get("...").is_none());
        assert!(bound.get("missing").is_none());
        assert_eq!(bound.len(), 5);
        assert_eq!(
            bound
                .arguments()
                .map(|argument| argument.formal)
                .collect::<Vec<_>>(),
            vec![Some("second"), Some("first"), None, Some("tail"), None]
        );
    }

    #[test]
    fn bound_arguments_keep_missing_and_duplicate_behavior() {
        let missing = call("f(first = , 2)");
        let bound = BoundArguments::new(&missing, &["first", "second"]).unwrap();
        assert!(bound.get_with_kind("first").is_none());
        assert_eq!(
            bound.get_with_kind("second").unwrap().1,
            MatchKind::Positional
        );
        let duplicate = call("f(first = 1, first = 2)");
        assert!(BoundArguments::new(&duplicate, &["first"]).is_none());
    }
}
