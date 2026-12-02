use std::sync::Arc;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RStringValue;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;
use rustc_hash::FxHashSet;

use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::FunctionHandlers;
use crate::effects::ScopeContext;
use crate::semantic_index::AmbiguityReason;
use crate::value::Value;

/// Consulted when static evaluation needs a pure call's value, for an effect
/// argument or for the right-hand side of an assignment.
/// Implementations must be `Sync` because the registry shares them through
/// statics.
pub trait ValueHandler: std::fmt::Debug + Sync {
    /// Evaluate `call`, or `None` when its value is not statically known.
    fn evaluate(&self, call: &RCall, ctx: &mut CallContext<'_>) -> Option<Value>;
}

/// A callee that static evaluation resolved through the imports resolver
/// because no local binding was visible at the call site. The resolver's
/// answer depends on the imports the file sees, which differ between sourcing
/// contexts, so the evaluated value holds only under the imports used here. A
/// failed lookup counts too: in another context the name could resolve to a
/// value handler.
///
/// Local callees are decided by the file itself and qualified callees name
/// their package, so neither depends on imports. Dynamic callees are never
/// looked up.
#[derive(Debug, Clone)]
pub struct CalleeImport {
    pub name: String,
    pub call_range: TextRange,
    /// Flow uncertainty relevant to the callee's value handler, for the
    /// consumer to report.
    pub ambiguity: Option<AmbiguityReason>,
}

/// An exactly evaluated value paired with its import lookups. Construction
/// is restricted to evaluation, joins and sourced constants
/// ([`StaticValue::sourced()`]) so a binding cannot lose the lookups that
/// produced its value.
///
/// Cloning shares the value and lookups, so the scan can snapshot its flow
/// state at every branch, loop and region in time proportional to the
/// number of names rather than the size of their values.
#[derive(Debug, Clone)]
pub struct StaticValue {
    value: Arc<Value>,
    lookups: Lookups,
}

/// Import lookups from an evaluation, with at most one record per call site.
/// Effects that read a binding record its lookups as dependencies. If no
/// effect reads the binding, its lookups create no dependencies.
///
/// Shared on clone like [`StaticValue`]. An empty set allocates nothing,
/// since most bindings carry no lookups.
#[derive(Debug, Clone, Default)]
pub struct Lookups(Option<Arc<LookupSet>>);

/// Import lookups in the order they were first consulted, keyed by call site
/// so a union costs one hash lookup per record. Repeated `p <- c(p)` makes
/// each binding carry every earlier call site, so a linear membership scan
/// would make each assignment quadratic in the number of earlier ones.
#[derive(Debug, Clone, Default)]
struct LookupSet {
    imports: Vec<CalleeImport>,
    call_ranges: FxHashSet<TextRange>,
}

impl StaticValue {
    /// Evaluate at the assignment so callees resolve against bindings live
    /// there, not at a later read. Return failed evaluations' lookups in
    /// `Err` for later reads to record.
    pub(crate) fn evaluate(
        scope: &mut dyn ScopeContext,
        value: &AnyRExpression,
    ) -> Result<StaticValue, Lookups> {
        if !matches!(
            value,
            AnyRExpression::AnyRValue(AnyRValue::RStringValue(_)) |
                AnyRExpression::RTrueExpression(_) |
                AnyRExpression::RFalseExpression(_) |
                AnyRExpression::RNullExpression(_) |
                AnyRExpression::RIdentifier(_) |
                AnyRExpression::RCall(_)
        ) {
            return Err(Lookups::default());
        }

        let mut ctx = CallContext::new(scope);
        let value = ctx.resolve_static_value(value);
        let lookups = Lookups::from_set(ctx.into_lookup_set());

        match value {
            Some(value) => Ok(StaticValue {
                value: Arc::new(value),
                lookups,
            }),
            None => Err(lookups),
        }
    }

    /// Wrap a constant reported by a sourced file. Exported constants have
    /// no import lookups (see `into_lookup_free_value()`), so this adds none.
    pub(crate) fn sourced(value: Value) -> StaticValue {
        StaticValue {
            value: Arc::new(value),
            lookups: Lookups::default(),
        }
    }

    /// Return the value only if it has no import lookups. A sourcing file
    /// may resolve a callee such as `c()` differently. It also cannot record
    /// these lookups as its own dependencies, since their call ranges belong
    /// to this file.
    pub(crate) fn into_lookup_free_value(self) -> Option<Value> {
        self.lookups
            .is_empty()
            .then(|| Arc::unwrap_or_clone(self.value))
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    fn lookups(&self) -> &Lookups {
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
}

impl Lookups {
    /// A shared empty set, for readers that must hand out a reference to the
    /// lookups of a binding that records none.
    pub(crate) fn empty() -> &'static Lookups {
        static EMPTY: Lookups = Lookups(None);
        &EMPTY
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn from_set(set: LookupSet) -> Lookups {
        if set.imports.is_empty() {
            Lookups(None)
        } else {
            Lookups(Some(Arc::new(set)))
        }
    }

    /// Keep the first lookup for each call site when combining paths. The
    /// records of `self` are copied only if shared.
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
        if self.call_ranges.insert(import.call_range) {
            self.imports.push(import);
        }
    }

    /// Add the records of `other` whose call sites are not recorded yet,
    /// cloning only those.
    fn extend(&mut self, other: &LookupSet) {
        for import in &other.imports {
            if self.call_ranges.insert(import.call_range) {
                self.imports.push(import.clone());
            }
        }
    }

    pub(crate) fn into_imports(self) -> Vec<CalleeImport> {
        self.imports
    }
}

/// Gives effect handlers access to scope bindings and static argument values.
pub struct CallContext<'a> {
    scope: &'a mut dyn ScopeContext,
    /// Collected by static evaluation and left to the consumer to report, so
    /// requesting a value has no diagnostic side effect.
    callee_imports: LookupSet,
}

impl<'a> CallContext<'a> {
    pub fn new(scope: &'a mut dyn ScopeContext) -> Self {
        Self {
            scope,
            callee_imports: LookupSet::default(),
        }
    }

    /// The imported callees static evaluation consulted, one per call site, in
    /// the order they were first consulted.
    pub fn into_callee_imports(self) -> Vec<CalleeImport> {
        self.callee_imports.into_imports()
    }

    fn into_lookup_set(self) -> LookupSet {
        self.callee_imports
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
    /// Evaluate strings, `TRUE`, `FALSE`, `NULL`, identifiers and calls with
    /// registered value handlers. Return `None` for other expressions or
    /// values outside the folding budget (see [`within_budget()`]). No
    /// coercion is performed.
    ///
    /// Identifier reads use [`ScopeContext::static_value()`] and record the
    /// binding's lookups even when no value is known. Calls return no value
    /// if the callee is uncertain ([`CalleeResolution::is_uncertain()`]), so
    /// neither an effect argument nor a binding carries one possible result
    /// as its exact value.
    pub fn resolve_static_value(&mut self, value: &AnyRExpression) -> Option<Value> {
        let value = match value {
            AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
                Value::Character(vec![string_literal_text(s)?])
            },
            AnyRExpression::RTrueExpression(_) => Value::Logical(vec![true]),
            AnyRExpression::RFalseExpression(_) => Value::Logical(vec![false]),
            AnyRExpression::RNullExpression(_) => Value::Null,
            AnyRExpression::RIdentifier(ident) => self.read_binding(&ident.name_text())?,
            AnyRExpression::RCall(call) => {
                let resolution = self.scope.resolve_callee(call);
                self.record_callee_import(call, &resolution);
                if resolution.is_uncertain(FunctionHandlers::has_value) {
                    return None;
                }
                resolution.handlers?.value?.evaluate(call, self)?
            },
            _ => return None,
        };
        within_budget(&value).then_some(value)
    }

    fn read_binding(&mut self, name: &str) -> Option<Value> {
        let (value, lookups) = match self.scope.static_value(name)? {
            Ok(value) => (Some(value.value()), value.lookups()),
            Err(lookups) => (None, lookups),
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

    /// Record `call` if its callee was resolved through imports.
    ///
    /// Keep only the first ambiguity record per call site. Multiple handlers
    /// can evaluate the same argument, repeating nested-call lookups and
    /// otherwise causing duplicate diagnostics. Repeated lookups return the
    /// same resolution because bindings and attaches do not change while
    /// handlers for one call run.
    fn record_callee_import(&mut self, call: &RCall, resolution: &CalleeResolution) {
        if resolution.origin != CalleeOrigin::Import {
            return;
        }
        let Ok(AnyRExpression::RIdentifier(ident)) = call.function() else {
            return;
        };
        self.callee_imports.push(CalleeImport {
            name: ident.name_text(),
            call_range: call.syntax().text_trimmed_range(),
            ambiguity: resolution.ambiguity(FunctionHandlers::has_value),
        });
    }
}

const MAX_VALUE_ELEMENTS: usize = 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;

/// Limit folding so repeated `p <- c(p, p)` cannot double memory use at
/// every line. `CHandler` checks after each concatenation, so its temporary
/// result exceeds the budget by at most one already-budgeted argument.
pub(crate) fn within_budget(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Logical(elements) => elements.len() <= MAX_VALUE_ELEMENTS,
        Value::Character(elements) => {
            elements.len() <= MAX_VALUE_ELEMENTS &&
                elements.iter().map(String::len).sum::<usize>() <= MAX_VALUE_BYTES
        },
    }
}

/// Decode R string escapes. Return `None` for rejected escapes (`"\q"`)
/// or values that are not valid UTF-8 (`"\xff"`).
fn string_literal_text(literal: &RStringValue) -> Option<String> {
    decode_string(literal.value().ok()?.text_trimmed())
}
