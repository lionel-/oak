use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RNaExpression;
use aether_syntax::RStringValue;
use aether_syntax::RSyntaxKind;
use aether_syntax::RUnaryExpression;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::call::evaluated_call;
use oak_core::string::decode_string;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashSet;
use stdext::ensure_stack;

use crate::builder::call_head;
use crate::builder::CallHead;
use crate::declaration::Declaration;
use crate::effects::CallEnv;
use crate::effects::CallMatch;
use crate::effects::CalleeCandidate;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::EffectSite;
use crate::effects::EvaluatedLookup;
use crate::effects::ScopeContext;
use crate::resolver::ExportFact;
use crate::semantic_index::AmbiguityReason;
use crate::semantic_index::CalleeContinuation;
use crate::semantic_index::UseKind;
use crate::value::Double;
use crate::value::Value;

/// The result of a call to a declared environment producer.
#[derive(Clone, Copy)]
pub(crate) enum Produced {
    /// The callee is uncertain, the match failed, or the selected branch
    /// doesn't promise an environment.
    Unsettled,
    /// The result is an environment. Callee lookup skips a binding that
    /// holds it even when the scan can't identify its frame.
    Environment(CallEnv),
}

impl Produced {
    fn frame(self) -> CallEnv {
        match self {
            Self::Unsettled => CallEnv::Unknown,
            Self::Environment(env) => env,
        }
    }
}

/// A callee that static evaluation resolved through the imports resolver
/// after the local search left a path open. The resolver's
/// answer depends on the imports the file sees, which differ between sourcing
/// contexts, so the evaluated value holds only under the imports used here. A
/// failed lookup counts too: in another context the name could resolve to a
/// declaration with a value.
///
/// Local callees are decided by the file itself and qualified callees name
/// their package, so neither depends on imports. Dynamic callees are never
/// looked up.
#[derive(Debug, Clone)]
pub struct CalleeImport {
    pub name: String,
    pub call_range: TextRange,
    pub(crate) head: TextRange,
    pub(crate) kind: UseKind,
    pub(crate) continuation: CalleeContinuation,
    /// An attach or lazy binding that can change the callee's value.
    pub ambiguity: Option<AmbiguityReason>,
    /// A local binding that may replace a callee with a value rule. The scan
    /// reports it when `ambiguity` is `None`. An `EffectSite::Unconfirmed`
    /// site needs a witness from a loop's back edge.
    pub(crate) local_competitor: Option<EffectSite>,
    /// See [`CalleeResolution::evaluation`].
    pub(crate) evaluation: Option<EvaluatedLookup>,
}

impl CalleeImport {
    /// At one written call, distinguish outer call sites and whether the
    /// lookup can be compared at that site. A single evaluation can see
    /// both cases if an attach intervenes.
    fn key(&self) -> LookupKey {
        (self.call_range, self.continuation, self.evaluation)
    }
}

type LookupKey = (TextRange, CalleeContinuation, Option<EvaluatedLookup>);

/// An exactly evaluated value paired with the import lookups that produced it.
///
/// The scan must preserve those lookups through evaluation and joins. Sourced
/// constants have none ([`StaticValue::sourced()`]). Contexts outside the scan
/// that do not track import lookups use [`StaticValue::without_lookups()`].
///
/// Cloning shares the value and lookups, so the scan can snapshot its flow
/// state at every branch, loop and region in time proportional to the
/// number of names rather than the size of their values.
#[derive(Debug, Clone)]
pub struct StaticValue {
    value: Arc<Value>,
    lookups: Lookups,
}

/// Import lookups from an evaluation, keyed by call and continuation.
/// Effects that read a binding record its lookups as dependencies. If no
/// effect or skip reads the binding, its lookups create no dependencies.
///
/// Shared on clone like [`StaticValue`]. An empty set allocates nothing,
/// since most bindings carry no lookups.
#[derive(Debug, Clone, Default)]
pub struct Lookups(Option<Arc<LookupSet>>);

/// Import lookups in the order they were first consulted, keyed by call site
/// so a union costs one hash lookup per record. Repeated `p <- c(p)` makes
/// each binding carry every earlier call site, so a linear membership scan
/// would make each assignment quadratic in the number of earlier ones.
///
/// The key also holds the evaluation that made the lookup (see
/// [`CalleeImport::key()`]). In `a <- path(); library(other); b <- path()`
/// inside a helper, the two lookups in `path()`'s body share a call site,
/// but only the first can be compared at the outer call. A join of `a` and
/// `b` must keep both, in either order, so the comparable one survives.
#[derive(Debug, Clone, Default)]
struct LookupSet {
    /// A sourcing file may shadow the frame producer. This affects exported
    /// constants, but no diagnostic needs the producer's name or call site.
    imported_frame: bool,
    /// A global write must reach the file's own frame for this value or
    /// callee kind to hold (see [`ExportFact::requires_global_frame`]).
    /// This is a condition on the destination, not an import lookup, so
    /// [`Lookups::is_empty()`] ignores it.
    global_frame: bool,
    imports: Vec<CalleeImport>,
    calls: FxHashSet<LookupKey>,
}

impl StaticValue {
    /// Keep a failed evaluation's lookups for later reads to record.
    pub(crate) fn from_evaluation(
        value: Option<Value>,
        lookups: Lookups,
    ) -> Result<StaticValue, Lookups> {
        match value {
            Some(value) => Ok(StaticValue {
                value: Arc::new(value),
                lookups,
            }),
            None => Err(lookups),
        }
    }

    /// Wrap a constant reported by a sourced file. Exported constants have
    /// no import lookups (see [`Self::into_export_fact()`]), but the
    /// constant or the call importing it may require a global frame.
    pub(crate) fn sourced(value: Value, requires_global_frame: bool) -> StaticValue {
        StaticValue {
            value: Arc::new(value),
            lookups: Lookups::requiring_global_frame(requires_global_frame),
        }
    }

    /// Wrap a value obtained outside the scan, such as an inferred literal,
    /// without import lookups. This lets other [`ScopeContext`]
    /// implementations reuse the evaluator. Do not use it to discard lookup
    /// dependencies that the scan needs to report ambiguities.
    pub fn without_lookups(value: Value) -> StaticValue {
        StaticValue {
            value: Arc::new(value),
            lookups: Lookups::default(),
        }
    }

    /// Return the value only if it has no import lookups. A sourcing file
    /// may resolve a callee such as `c()` differently. It also cannot record
    /// these lookups as its own dependencies, since their call ranges belong
    /// to this file. The value keeps its requirement on the file's frame.
    pub(crate) fn into_export_fact(self) -> Option<ExportFact<Value>> {
        if !self.lookups.is_empty() {
            return None;
        }
        let requires_global_frame = self.lookups.requires_global_frame();
        Some(ExportFact::new(
            Arc::unwrap_or_clone(self.value),
            requires_global_frame,
        ))
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub(crate) fn lookups(&self) -> &Lookups {
        &self.lookups
    }

    /// Keep a value only if both paths agree. Preserve both paths' lookups
    /// even when their values differ, since either evaluation may affect an
    /// effect reading the binding.
    pub(crate) fn join(self, other: StaticValue) -> Result<StaticValue, Lookups> {
        let lookups = self.lookups.join(other.lookups);
        if self.value == other.value {
            Ok(StaticValue {
                value: self.value,
                lookups,
            })
        } else {
            Err(lookups)
        }
    }

    pub(crate) fn into_lookups(self) -> Lookups {
        self.lookups
    }

    /// The same value, also depending on `lookups`.
    pub(crate) fn join_lookups(self, lookups: Lookups) -> StaticValue {
        StaticValue {
            value: self.value,
            lookups: self.lookups.join(lookups),
        }
    }
}

impl Lookups {
    pub(crate) fn imports(&self) -> impl Iterator<Item = &CalleeImport> {
        self.0.iter().flat_map(|set| &set.imports)
    }

    /// A shared empty set, for readers that must hand out a reference to the
    /// lookups of a binding that records none.
    pub(crate) fn empty() -> &'static Lookups {
        static EMPTY: Lookups = Lookups(None);
        &EMPTY
    }

    /// Whether the set records no import lookup and no read of an imported
    /// frame, so the result doesn't depend on what a sourcing file supplies.
    /// It ignores the global frame requirement: a set that only requires the
    /// file to run globally counts as empty (see
    /// [`Self::requires_global_frame()`]).
    pub(crate) fn is_empty(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|set| !set.imported_frame && set.imports.is_empty())
    }

    /// Start with no import lookups but preserve any global frame requirement.
    pub(crate) fn requiring_global_frame(requires_global_frame: bool) -> Lookups {
        Lookups::from_set(LookupSet {
            global_frame: requires_global_frame,
            ..LookupSet::default()
        })
    }

    /// See [`ExportFact::requires_global_frame`].
    pub(crate) fn requires_global_frame(&self) -> bool {
        self.0.as_ref().is_some_and(|set| set.global_frame)
    }

    fn from_set(set: LookupSet) -> Lookups {
        if !set.imported_frame && !set.global_frame && set.imports.is_empty() {
            Lookups(None)
        } else {
            Lookups(Some(Arc::new(set)))
        }
    }

    /// Keep the first lookup for each [`CalleeImport::key()`] when joining
    /// paths. Copy the records of `self` only if shared.
    pub(crate) fn join(self, other: Lookups) -> Lookups {
        let (mut set, other) = match (self.0, other.0) {
            (Some(set), Some(other)) => (set, other),
            (None, set) | (set, None) => return Lookups(set),
        };
        Arc::make_mut(&mut set).extend(&other);
        Lookups(Some(set))
    }
}

impl LookupSet {
    pub(crate) fn push(&mut self, import: CalleeImport) {
        if self.calls.insert(import.key()) {
            self.imports.push(import);
        }
    }

    /// Add the records of `other` whose keys are not recorded yet, cloning
    /// only those.
    fn extend(&mut self, other: &LookupSet) {
        self.imported_frame |= other.imported_frame;
        self.global_frame |= other.global_frame;
        for import in &other.imports {
            if self.calls.insert(import.key()) {
                self.imports.push(import.clone());
            }
        }
    }

    pub(crate) fn into_imports(self) -> Vec<CalleeImport> {
        self.imports
    }
}

/// Import lookups from reading operands and whether they supplied a
/// destination frame. A [`CallContext`] can set this evidence aside until
/// the scan knows whether a deferred source has a target.
#[derive(Default)]
pub(crate) struct CallEvidence {
    imports: LookupSet,
    imported_frame: bool,
}

impl CallEvidence {
    pub(crate) fn into_parts(self) -> (Vec<CalleeImport>, bool) {
        (self.imports.into_imports(), self.imported_frame)
    }
}

/// Gives declarations access to scope bindings and static argument values.
pub struct CallContext<'a> {
    scope: &'a mut dyn ScopeContext,
    /// Collected by static evaluation and left to the consumer to report, so
    /// requesting a value has no diagnostic side effect.
    callee_imports: LookupSet,
    /// A frame used as a destination, not just read as data. For example,
    /// `bquote(x, splice = e)` can read `e` without placing code in it.
    used_imported_frame: bool,
}

impl<'a> CallContext<'a> {
    pub fn new(scope: &'a mut dyn ScopeContext) -> Self {
        Self {
            scope,
            callee_imports: LookupSet::default(),
            used_imported_frame: false,
        }
    }

    /// The imported callees static evaluation consulted, one per call site, in
    /// the order they were first consulted.
    pub fn into_callee_imports(self) -> Vec<CalleeImport> {
        self.callee_imports.into_imports()
    }

    pub(crate) fn uses_imported_frame(&self) -> bool {
        self.used_imported_frame
    }

    pub(crate) fn into_lookups(self) -> Lookups {
        Lookups::from_set(self.callee_imports)
    }

    /// Run `run` apart from the evidence collected so far, and return its
    /// result with the evidence it collected. The context keeps only its
    /// earlier evidence, so the caller decides whether to add the returned
    /// evidence (see [`Self::add_evidence()`]).
    pub(crate) fn isolated_evidence<T>(
        &mut self,
        run: impl FnOnce(&mut Self) -> T,
    ) -> (T, CallEvidence) {
        let before = self.take_evidence();
        let result = run(self);
        let evidence = self.take_evidence();
        self.restore_evidence(before);
        (result, evidence)
    }

    /// Move out the evidence collected so far, leaving none. Restoring it
    /// later with [`Self::restore_evidence()`] discards what was collected
    /// in between.
    fn take_evidence(&mut self) -> CallEvidence {
        CallEvidence {
            imports: std::mem::take(&mut self.callee_imports),
            imported_frame: std::mem::take(&mut self.used_imported_frame),
        }
    }

    fn restore_evidence(&mut self, evidence: CallEvidence) {
        self.callee_imports = evidence.imports;
        self.used_imported_frame = evidence.imported_frame;
    }

    /// Append new lookups in encounter order, keeping the first record
    /// for each key and any use of an imported frame.
    pub(crate) fn add_evidence(&mut self, evidence: CallEvidence) {
        self.callee_imports.extend(&evidence.imports);
        self.used_imported_frame |= evidence.imported_frame;
    }

    /// Whether `name` is bound in the current scope (see
    /// [`ScopeContext::is_bound`]).
    pub fn is_bound(&self, name: &str, inherits: bool) -> bool {
        self.scope.is_bound(name, inherits)
    }

    /// Whether the current scope is the global (file) scope (see
    /// [`ScopeContext::is_global`]).
    pub fn current_scope_is_global(&self) -> bool {
        self.scope.is_global()
    }
}

impl CallContext<'_> {
    /// Evaluate supported literals, identifiers and calls whose declaration
    /// has a value (see [`Declaration::has_value()`]). Literals include strings, logicals, `NULL`, non-complex
    /// `NA` constants and decimal numbers within [`parse_decimal()`]'s limits.
    /// Also accept `Inf`, `NaN` and unary `-` directly on a supported number.
    /// Return `None` for unsupported expressions or values outside the folding
    /// budget (see [`within_budget()`]).
    ///
    /// A declared value may coerce arguments, as in `c(1L, "a")`, but the result
    /// is not coerced to the type a consumer requires.
    ///
    /// Identifier reads use [`ScopeContext::static_value()`] and record the
    /// binding's lookups even when no value is known. Calls return no value
    /// if the callee is uncertain ([`CalleeResolution::is_uncertain()`]), so
    /// neither an effect argument nor a binding carries one possible result
    /// as its exact value.
    pub fn resolve_static_value(&mut self, value: &AnyRExpression) -> Option<Value> {
        let value = match value {
            AnyRExpression::RIdentifier(ident) => {
                let value = self.read_binding(&ident.name_text())?;
                #[cfg(feature = "testing")]
                self.scope
                    .record_static_read(ident.syntax().text_trimmed_range(), &value);
                value
            },
            _ => {
                return match with_evaluated_call(value, |call| {
                    let resolution = self.scope.resolve_callee(call);
                    self.static_call_value(call, &resolution)
                }) {
                    Some(value) => value,
                    None => literal_constant(value),
                };
            },
        };
        within_budget(&value).then_some(value)
    }

    pub(crate) fn static_call_value(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
    ) -> Option<Value> {
        if !resolution.candidates().any(|candidate| match candidate {
            CalleeCandidate::Named(Some(declaration)) => declaration.has_value(),
            CalleeCandidate::Named(None) | CalleeCandidate::Rebinding => false,
        }) {
            return None;
        }
        self.record_callee_import(call, resolution);
        if resolution.is_uncertain(Declaration::has_value) {
            return None;
        }
        let declaration = resolution.handler()?;
        CallMatch::new(declaration, call).value(self)
    }

    /// The value of `value`, an argument of a call whose declared result
    /// is folded, where the argument ran (see
    /// [`ScopeContext::visited_operand()`]). Record its lookups even when
    /// it has no value, and an identifier's read when it has one.
    pub(crate) fn resolve_operand_value(&mut self, value: &AnyRExpression) -> Option<Value> {
        let operand = strip_parentheses(value.clone());
        let Some(read) = self.scope.visited_operand(&operand) else {
            return self.resolve_static_value(value);
        };
        let (value, lookups) = match &read {
            Ok(value) => (Some(value.value()), value.lookups()),
            Err(lookups) => (None, &**lookups),
        };
        if let Some(set) = &lookups.0 {
            self.callee_imports.extend(set);
        }
        let value = value.filter(|value| within_budget(value)).cloned();
        #[cfg(feature = "testing")]
        if let (AnyRExpression::RIdentifier(ident), Some(value)) = (&operand, &value) {
            self.scope
                .record_static_read(ident.syntax().text_trimmed_range(), value);
        }
        value
    }

    fn read_binding(&mut self, name: &str) -> Option<Value> {
        let read = self.scope.static_value(name)?;
        let (value, lookups) = match &read {
            Ok(value) => (Some(value.value()), value.lookups()),
            Err(lookups) => (None, &**lookups),
        };
        if let Some(set) = &lookups.0 {
            self.callee_imports.extend(set);
        }
        value.cloned()
    }

    /// Require a character vector rather than treating `NULL` as an empty one.
    pub fn resolve_static_character(&mut self, value: &AnyRExpression) -> Option<Vec<String>> {
        self.resolve_static_value(value)?.into_character()
    }

    /// Require exactly one character element for a scalar argument.
    pub fn resolve_static_string(&mut self, value: &AnyRExpression) -> Option<String> {
        let mut elements = self.resolve_static_character(value)?;
        if elements.len() != 1 {
            return None;
        }
        elements.pop()
    }

    /// Evaluate a logical vector of length one and return its element.
    pub fn resolve_static_bool(&mut self, value: &AnyRExpression) -> Option<bool> {
        self.resolve_static_value(value)?.as_scalar_logical()
    }

    pub(crate) fn environment_binding(&mut self, name: &str) -> CallEnv {
        let Some((env, lookups)) = self.scope.environment(name) else {
            return CallEnv::Unknown;
        };
        if let Some(set) = &lookups.0 {
            self.used_imported_frame |= set.imported_frame;
            self.callee_imports.extend(set);
        }
        CallEnv::from(env)
    }

    /// An inert producer need not return an identifiable frame. In particular,
    /// `parent.frame()` in `enclos` doesn't prevent placing an `evalq` block.
    pub(crate) fn inert(&mut self, value: &AnyRExpression) -> bool {
        if matches!(value, AnyRExpression::RIdentifier(_)) {
            return true;
        }
        with_evaluated_call(value, |call| self.inert_call(call))
            .unwrap_or_else(|| literal_value(value).is_some())
    }

    fn inert_call(&mut self, call: &RCall) -> bool {
        let resolution = self.scope.resolve_callee(call);
        let Some(declaration) = resolution
            .handler()
            .filter(|decl| decl.produces_environment())
        else {
            return false;
        };
        self.consume_skip(&resolution);
        !resolution.is_uncertain(Declaration::produces_environment) &&
            self.inert_arguments(&CallMatch::new(declaration, call))
    }

    fn inert_arguments(&mut self, call: &CallMatch<'_>) -> bool {
        call.matched()
            .arguments()
            .all(|arg| arg.value.is_none_or(|value| self.inert(value)))
    }

    pub(crate) fn may_write(&self, value: &AnyRExpression, name: &str) -> bool {
        self.scope.may_write(value, name)
    }

    pub(crate) fn resolve_producer(&mut self, call: &RCall) -> CallEnv {
        let resolution = self.scope.resolve_callee(call);
        self.produced_environment(call, &resolution)
            .map_or(CallEnv::Unknown, Produced::frame)
    }

    /// `None` if the callee has no declaration that produces an environment.
    pub(crate) fn produced_environment(
        &mut self,
        call: &RCall,
        resolution: &CalleeResolution,
    ) -> Option<Produced> {
        let declaration = resolution.handler()?;
        if !declaration.produces_environment() {
            return None;
        }
        self.consume_skip(resolution);
        let imported = resolution.origin == CalleeOrigin::Import;
        self.callee_imports.imported_frame |= imported;
        if resolution.is_uncertain(Declaration::produces_environment) {
            return Some(Produced::Unsettled);
        }
        let previous = self.used_imported_frame;
        let matched = CallMatch::new(declaration, call);
        let produced = match matched.returned_environment(self) {
            None => Produced::Unsettled,
            // The only `Returns` condition in the bundled producers is
            // `missing()`, which reads the match, not argument values. An
            // argument can still change the frame another argument names.
            Some(_) if !self.inert_arguments(&matched) => Produced::Environment(CallEnv::Unknown),
            Some(operand) => Produced::Environment(matched.environment_frame(operand, self)),
        };
        // A fresh frame doesn't write through its parent, even when the
        // parent was imported, as in `new.env(parent = environment())`.
        match produced.frame() {
            CallEnv::Caller | CallEnv::Global => self.used_imported_frame |= imported,
            CallEnv::NewUnderCaller | CallEnv::Unknown => self.used_imported_frame = previous,
        }
        Some(produced)
    }

    fn consume_skip(&mut self, resolution: &CalleeResolution) {
        if let Some(set) = &resolution.skip_producers.0 {
            self.callee_imports.extend(set);
        }
    }

    /// Record `call` if its callee was resolved through imports.
    ///
    /// Keep only the first ambiguity record per call site. Several operations of
    /// a declaration can evaluate the same argument, repeating nested-call
    /// lookups and otherwise causing duplicate diagnostics. Repeated lookups
    /// return the same resolution because bindings and attaches do not change
    /// while the operations of one call are applied.
    fn record_callee_import(&mut self, call: &RCall, resolution: &CalleeResolution) {
        if resolution.origin != CalleeOrigin::Import {
            return;
        }
        let CallHead::Bare { name, range, kind } = call_head(call) else {
            return;
        };
        self.consume_skip(resolution);
        self.callee_imports.push(CalleeImport {
            name: name.to_string(),
            head: range,
            kind,
            continuation: resolution.continuation,
            call_range: call.syntax().text_trimmed_range(),
            ambiguity: resolution.ambiguity(Declaration::has_value),
            local_competitor: resolution
                .local_competitor
                .filter(|_| resolution.handler().is_some_and(Declaration::has_value)),
            evaluation: resolution.evaluation,
        });
    }
}

/// Run `read` on the call that `expr` stands for ([`evaluated_call()`]), or
/// return `None` if it isn't one.
///
/// Check the stack at each pipe stage. Even a chain with no nested
/// parentheses adds one nested call to `read` per stage. Pipes inside
/// arguments add to the same recursion.
pub(crate) fn with_evaluated_call<T>(
    expr: &AnyRExpression,
    read: impl FnOnce(&RCall) -> T,
) -> Option<T> {
    let call = evaluated_call(expr)?;
    Some(match expr {
        AnyRExpression::RCall(_) => read(&call),
        _ => ensure_stack(|| read(&call)),
    })
}

const MAX_VALUE_ELEMENTS: usize = 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;

/// Limit folding so repeated `p <- c(p, p)` cannot double memory use at
/// every line.
pub(crate) fn within_budget(value: &Value) -> bool {
    ValueBudget::default().add(value)
}

/// Running totals of [`within_budget()`] over several values. `Combine`
/// adds each argument as it collects them, so the arguments it holds exceed
/// the budget by at most one already-budgeted argument.
#[derive(Debug, Default)]
pub(crate) struct ValueBudget {
    elements: usize,
    bytes: usize,
}

impl ValueBudget {
    /// Adds `value` to the totals and returns whether they stay within the
    /// budget.
    pub(crate) fn add(&mut self, value: &Value) -> bool {
        self.elements += value.len();
        if let Value::Character(elements) = value {
            self.bytes += elements.iter().flatten().map(String::len).sum::<usize>();
        }
        self.elements <= MAX_VALUE_ELEMENTS && self.bytes <= MAX_VALUE_BYTES
    }
}

/// A literal as static evaluation reads it, including the folding budget.
pub fn literal_constant(value: &AnyRExpression) -> Option<Value> {
    literal_value(value).filter(within_budget)
}

/// The value of a literal: a string, `TRUE`, `FALSE`, `NULL`, a typed `NA`,
/// or a decimal number, possibly negated. Reads no binding, so `-1` assumes
/// base R's `-`.
pub(crate) fn literal_value(value: &AnyRExpression) -> Option<Value> {
    let value = match value {
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            Value::Character(vec![Some(string_literal_text(s)?)])
        },
        AnyRExpression::RTrueExpression(_) => Value::Logical(vec![Some(true)]),
        AnyRExpression::RFalseExpression(_) => Value::Logical(vec![Some(false)]),
        AnyRExpression::RNullExpression(_) => Value::Null,
        AnyRExpression::RNaExpression(na) => na_literal(na)?,
        AnyRExpression::RUnaryExpression(unary) => negated_number_literal(unary)?,
        AnyRExpression::AnyRValue(AnyRValue::RIntegerValue(_) | AnyRValue::RDoubleValue(_)) |
        AnyRExpression::RInfExpression(_) |
        AnyRExpression::RNanExpression(_) => number_literal(value)?,
        _ => return None,
    };
    Some(value)
}

/// Decode R string escapes. Return `None` for rejected escapes (`"\q"`)
/// or values that are not valid UTF-8 (`"\xff"`).
fn string_literal_text(literal: &RStringValue) -> Option<String> {
    decode_string(literal.value().ok()?.text_trimmed())
}

/// Preserve the missing value's storage type. Complex values are not represented.
fn na_literal(na: &RNaExpression) -> Option<Value> {
    let value = match na.value().ok()?.kind() {
        RSyntaxKind::NA_LOGICAL_KW => Value::Logical(vec![None]),
        RSyntaxKind::NA_INTEGER_KW => Value::Integer(vec![None]),
        RSyntaxKind::NA_DOUBLE_KW => Value::Double(vec![None]),
        RSyntaxKind::NA_CHARACTER_KW => Value::Character(vec![None]),
        _ => return None,
    };
    Some(value)
}

/// Fold unary `-` directly on a supported number, including `Inf` and `NaN`.
/// This assumes base R's negation without checking whether `-` is rebound.
fn negated_number_literal(unary: &RUnaryExpression) -> Option<Value> {
    if unary.operator().ok()?.kind() != RSyntaxKind::MINUS {
        return None;
    }
    let value = match number_literal(&unary.argument().ok()?)? {
        Value::Integer(elements) => Value::Integer(
            elements
                .into_iter()
                .map(|element| element.map(|number| -number))
                .collect(),
        ),
        Value::Double(elements) => Value::Double(
            elements
                .into_iter()
                .map(|element| element.map(|number| Double::new(-number.get())))
                .collect(),
        ),
        Value::Null | Value::Logical(_) | Value::Character(_) => return None,
    };
    Some(value)
}

/// Evaluate a decimal number literal, `Inf` or `NaN`. Hexadecimal and complex
/// literals are not evaluated.
fn number_literal(value: &AnyRExpression) -> Option<Value> {
    let value = match value {
        AnyRExpression::AnyRValue(AnyRValue::RDoubleValue(literal)) => {
            let number = parse_decimal(literal.value_token().ok()?.text_trimmed())?;
            Value::Double(vec![Some(Double::new(number))])
        },
        AnyRExpression::AnyRValue(AnyRValue::RIntegerValue(literal)) => {
            let token = literal.value_token().ok()?;
            let number = parse_decimal(token.text_trimmed().strip_suffix('L')?)?;
            // R reads `1.5L` and `3e9L` as doubles, with a warning. Literals
            // have no sign, so `number` is non-negative.
            if number.fract() == 0.0 && number <= f64::from(i32::MAX) {
                Value::Integer(vec![Some(number as i32)])
            } else {
                Value::Double(vec![Some(Double::new(number))])
            }
        },
        AnyRExpression::RInfExpression(_) => Value::Double(vec![Some(Double::new(f64::INFINITY))]),
        AnyRExpression::RNanExpression(_) => Value::Double(vec![Some(Double::new(f64::NAN))]),
        _ => return None,
    };
    Some(value)
}

/// Parse decimal literals only where Rust's parser agrees with R's rounding.
///
/// R's conversion of long or extreme decimal literals can differ from the
/// nearest double, as with `0.1234567890123456789`, `1e-300` and
/// `1.7976931348623157e308` (which can become `Inf`).
///
/// Accept at most 15 mantissa digits after leading zeros, with a scale
/// (decimal exponent minus fractional digit count) between -22 and 22.
/// Within these limits, the combined digits and `10` raised to the scale's
/// absolute value are exactly representable as doubles. Multiplication for
/// non-negative scales, or division for negative scales, gives one correctly
/// rounded result that Rust's parser also produces.
pub(crate) fn parse_decimal(text: &str) -> Option<f64> {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));

    let digits = whole.chars().chain(fraction.chars());
    if !digits.clone().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let significant_digits = digits.skip_while(|digit| *digit == '0').count();
    let power_of_ten = i64::from(exponent) - i64::try_from(fraction.len()).ok()?;
    if significant_digits > 15 || power_of_ten.abs() > 22 {
        return None;
    }

    text.parse().ok()
}
