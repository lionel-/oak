use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RStringValue;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use oak_core::string::decode_string;
use oak_core::syntax_ext::RIdentifierExt;

use crate::effects::CallContext;
use crate::effects::CalleeOrigin;
use crate::effects::CalleeResolution;
use crate::effects::FunctionHandlers;
use crate::semantic_index::AmbiguityReason;
use crate::value::Value;

/// Consulted only when an effect argument needs a pure call's static value.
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

impl CallContext<'_> {
    /// Recognize string literals, `TRUE`, `FALSE`, `NULL`, and calls with a
    /// registered value handler. Other expressions are not evaluated or
    /// coerced. A value past the folding budget is unknown.
    pub fn resolve_static_value(&mut self, value: &AnyRExpression) -> Option<Value> {
        let value = match value {
            AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
                Value::Character(vec![string_literal_text(s)?])
            },
            AnyRExpression::RTrueExpression(_) => Value::Logical(vec![true]),
            AnyRExpression::RFalseExpression(_) => Value::Logical(vec![false]),
            AnyRExpression::RNullExpression(_) => Value::Null,
            AnyRExpression::RCall(call) => {
                let resolution = self.scope.resolve_callee(call);
                self.record_callee_import(call, &resolution);
                resolution.handlers?.value?.evaluate(call, self)?
            },
            _ => return None,
        };
        within_budget(&value).then_some(value)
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

    /// Require a logical vector of length one, such as the literals `TRUE`
    /// and `FALSE`.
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
        let call_range = call.syntax().text_trimmed_range();
        if self
            .callee_imports
            .iter()
            .any(|import| import.call_range == call_range)
        {
            return;
        }
        self.callee_imports.push(CalleeImport {
            name: ident.name_text(),
            call_range,
            ambiguity: resolution.ambiguity(FunctionHandlers::has_value),
        });
    }
}

/// Folding budget: a value with more elements than this is unknown.
const MAX_VALUE_ELEMENTS: usize = 1024;

/// Folding budget: a value whose strings add up to more bytes than this is
/// unknown.
const MAX_VALUE_BYTES: usize = 64 * 1024;

/// Whether `value` fits the folding budget. Without a cap, repeated
/// `p <- c(p, p)` would double the value's size at each line. Paths and
/// package names are far below either limit. Value handlers that accumulate
/// elements check this after each one, so what they hold never exceeds the
/// budget by more than one element's value, itself within the budget.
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

/// The string a literal denotes, with escape sequences decoded as R decodes
/// them. `None` when decoding fails, for an escape R rejects (`"\q"`) or a
/// value that isn't valid UTF-8 (`"\xff"`).
fn string_literal_text(literal: &RStringValue) -> Option<String> {
    decode_string(literal.value().ok()?.text_trimmed())
}
