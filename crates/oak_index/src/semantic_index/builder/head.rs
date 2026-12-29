//! How calls and assignments name what they call or write, read from syntax
//! alone.

use std::ops::Deref;

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRForVariable;
use aether_syntax::AnyRSelector;
use aether_syntax::AnyRValue;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RIdentifier;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RStringValue;
use aether_syntax::RSyntaxKind;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenText;
use oak_core::string::decode_string;
use oak_core::syntax_ext::assignment_target_root;
use oak_core::syntax_ext::is_pipe_placeholder;
use oak_core::syntax_ext::strip_parentheses;
use oak_core::syntax_ext::RIdentifierExt;
use smallvec::SmallVec;

use crate::declaration::Declaration;
use crate::effects::ArgumentUse;
use crate::effects::DeclarationTable;
use crate::semantic_index::NamespaceAccessKind;
use crate::semantic_index::UseKind;

/// Extract the binding name and range from an assignment target expression.
/// Returns `None` for complex targets (`x$foo`, `x[1]`, etc.) that don't
/// represent simple name bindings.
pub(super) fn assignment_name(target: &AnyRExpression) -> Option<(String, TextRange)> {
    match target {
        AnyRExpression::RIdentifier(ident) => {
            let name = ident.name_text();
            let range = ident.syntax().text_trimmed_range();
            Some((name, range))
        },
        // `"x" <- 1` is equivalent to `x <- 1` in R
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            let name = s.inner_string_text().ok()?.to_string();
            let range = s.syntax().text_trimmed_range();
            Some((name, range))
        },
        _ => None,
    }
}

/// The variable that `expr` reads if it is an identifier. A bare `_` never reads
/// the variable named `_`, whether Oak can place the input of its pipe or not.
pub(crate) fn variable_name(expr: &AnyRExpression) -> Option<String> {
    let AnyRExpression::RIdentifier(identifier) = expr else {
        return None;
    };
    let name = identifier.name_text();
    // Compare the name first, because `is_pipe_placeholder()` reads the tree.
    (name != "_" || !is_pipe_placeholder(expr)).then_some(name)
}

/// Decode the binding name from [`assignment_target_root()`], including
/// string targets. Returns `None` if the root is missing, is not a name, or
/// cannot be decoded. Backtick names with escapes are undecodable here
/// because `name_text()` strips their delimiters but does not decode escapes.
pub(super) fn assignment_root(target: &AnyRExpression) -> Option<String> {
    match assignment_target_root(target)? {
        AnyRExpression::RIdentifier(ident) => {
            let name = ident.name_text();
            (!name.contains('\\')).then_some(name)
        },
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(s)) => {
            decode_string(s.value().ok()?.text_trimmed())
        },
        _ => None,
    }
}

/// An assignment operator called directly as a function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignmentOperator {
    /// `<-` or `=`.
    Local,
    /// `<<-`.
    Super,
}

impl AssignmentOperator {
    fn from_name(name: &str) -> Option<AssignmentOperator> {
        match name {
            "<-" | "=" => Some(AssignmentOperator::Local),
            "<<-" => Some(AssignmentOperator::Super),
            _ => None,
        }
    }
}

/// How a call or function-valued argument names a function.
pub(crate) enum CallHead {
    /// `f()` and `"f"()` look for a function. `(f)()` reads the value of
    /// `f` at the inner identifier.
    Bare {
        name: HeadName,
        range: TextRange,
        kind: UseKind,
    },
    /// `pkg::name` or `pkg:::name`, possibly in parentheses.
    Qualified {
        package: HeadName,
        function: HeadName,
        access: NamespaceAccessKind,
    },
    /// A name whose spelling the scan can't decode, such as the escaped
    /// backtick name `` `\x61ssign` ``. It may name any function.
    Undecodable,
    /// Any other callee expression, such as `f()()` or `x$f`.
    Dynamic,
}

impl CallHead {
    /// The syntax-only writer check has no search path, so it considers all
    /// packages for a bare name. For a qualified name it checks only the
    /// named package's declarations, without following re-exports.
    pub(super) fn argument_declarations<'a>(
        &self,
        table: &'a DeclarationTable,
    ) -> SmallVec<[&'a Declaration; 1]> {
        let (function, package) = match self {
            Self::Bare { name, .. } => (name, None),
            Self::Qualified {
                package, function, ..
            } => (function, Some(&**package)),
            Self::Undecodable | Self::Dynamic => return SmallVec::new(),
        };
        table
            .lookup_argument_uses(function)
            .filter(|(owner, _)| package.is_none_or(|package| package == *owner))
            .map(|(_, declaration)| declaration.as_ref())
            .collect()
    }

    /// R evaluates `` `<<-`(x, v) `` as `x <<- v`.
    pub(crate) fn assignment_operator(&self) -> Option<AssignmentOperator> {
        match self {
            CallHead::Bare { name: function, .. } | CallHead::Qualified { function, .. } => {
                AssignmentOperator::from_name(function)
            },
            CallHead::Undecodable | CallHead::Dynamic => None,
        }
    }
}

/// A decoded callee name. It borrows the token's text when the spelling
/// needs no decoding, so recognizing a call's head doesn't allocate.
pub(crate) enum HeadName {
    Token(TokenText),
    Decoded(String),
}

impl Deref for HeadName {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            HeadName::Token(text) => text,
            HeadName::Decoded(name) => name,
        }
    }
}

/// What a name's spelling decodes to.
enum Spelling {
    Name(HeadName),
    Undecodable,
}

pub(crate) fn call_head(call: &RCall) -> CallHead {
    match call.function() {
        Ok(func) => function_head(func),
        Err(_) => CallHead::Dynamic,
    }
}

/// Only a direct identifier or string names a callee. Parentheses turn
/// an identifier into a value read and a string into data.
pub(super) fn function_head(expr: AnyRExpression) -> CallHead {
    if matches!(expr, AnyRExpression::RParenthesizedExpression(_)) {
        return named_head(strip_parentheses(expr), UseKind::Value);
    }
    named_head(expr, UseKind::Function)
}

pub(super) fn named_head(expr: AnyRExpression, kind: UseKind) -> CallHead {
    match &expr {
        AnyRExpression::RNamespaceExpression(namespace) => qualified_head(namespace),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(_)) if kind == UseKind::Value => {
            CallHead::Dynamic
        },
        _ => bare_head(&expr, kind),
    }
}

impl From<ArgumentUse> for CallHead {
    fn from(usage: ArgumentUse) -> Self {
        // Unlike an ordinary value read, `Get` reads the name in a string.
        bare_head(&usage.site, usage.kind)
    }
}

pub(super) fn bare_head(expr: &AnyRExpression, kind: UseKind) -> CallHead {
    let spelling = match expr {
        AnyRExpression::RIdentifier(ident) => identifier_spelling(ident),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => string_spelling(string),
        _ => None,
    };
    match spelling {
        // The `_` of a pipe isn't a name.
        Some(Spelling::Name(name)) if &*name == "_" && is_pipe_placeholder(expr) => {
            CallHead::Dynamic
        },
        Some(Spelling::Name(name)) => CallHead::Bare {
            name,
            range: expr.syntax().text_trimmed_range(),
            kind,
        },
        Some(Spelling::Undecodable) => CallHead::Undecodable,
        None => CallHead::Dynamic,
    }
}

fn qualified_head(ns_expr: &RNamespaceExpression) -> CallHead {
    let package = ns_expr
        .left()
        .ok()
        .and_then(|left| selector_spelling(&left));
    let function = ns_expr
        .right()
        .ok()
        .and_then(|right| selector_spelling(&right));
    match (package, function) {
        (Some(Spelling::Name(package)), Some(Spelling::Name(function))) => {
            let Some(access) = namespace_access_kind(ns_expr) else {
                return CallHead::Dynamic;
            };
            CallHead::Qualified {
                package,
                function,
                access,
            }
        },
        (Some(Spelling::Undecodable), _) | (_, Some(Spelling::Undecodable)) => {
            CallHead::Undecodable
        },
        _ => CallHead::Dynamic,
    }
}

pub(super) fn namespace_access_kind(expr: &RNamespaceExpression) -> Option<NamespaceAccessKind> {
    match expr.operator().ok()?.kind() {
        RSyntaxKind::COLON2 => Some(NamespaceAccessKind::Export),
        RSyntaxKind::COLON3 => Some(NamespaceAccessKind::Internal),
        _ => None,
    }
}

fn selector_spelling(selector: &AnyRSelector) -> Option<Spelling> {
    match selector {
        AnyRSelector::RIdentifier(ident) => identifier_spelling(ident),
        AnyRSelector::RStringValue(s) => string_spelling(s),
        AnyRSelector::RDots(_) | AnyRSelector::RDotDotI(_) | AnyRSelector::RBogusSelector(_) => {
            None
        },
    }
}

/// The identifier's text without the backticks that quote it. A name with
/// an escape is undecodable, as in [`assignment_root()`].
fn identifier_spelling(ident: &RIdentifier) -> Option<Spelling> {
    let text = ident.name_token().ok()?.token_text_trimmed();
    let quoted = text.len() >= TextSize::from(2) && text.starts_with('`') && text.ends_with('`');
    let text = if quoted {
        let inner = TextRange::new(TextSize::from(1), text.len() - TextSize::from(1));
        text.slice(inner)
    } else {
        text
    };
    if text.contains('\\') {
        return Some(Spelling::Undecodable);
    }
    Some(Spelling::Name(HeadName::Token(text)))
}

fn string_spelling(s: &RStringValue) -> Option<Spelling> {
    let token = s.value().ok()?;
    Some(match decode_string(token.text_trimmed()) {
        Some(name) => Spelling::Name(HeadName::Decoded(name)),
        None => Spelling::Undecodable,
    })
}

pub(super) fn for_variable_name(variable: &AnyRForVariable) -> Option<String> {
    match variable {
        AnyRForVariable::RIdentifier(ident) => Some(ident.name_text()),
        AnyRForVariable::RDots(_) => Some(String::from("...")),
        AnyRForVariable::RDotDotI(ddi) => Some(ddi.syntax().text_trimmed().to_string()),
        AnyRForVariable::RBogusForVariable(_) => None,
    }
}

pub(super) fn is_super_assignment(bin: &RBinaryExpression) -> bool {
    let Ok(op) = bin.operator() else {
        return false;
    };
    matches!(
        op.kind(),
        RSyntaxKind::SUPER_ASSIGN | RSyntaxKind::SUPER_ASSIGN_RIGHT
    )
}
