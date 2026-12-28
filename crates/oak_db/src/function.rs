use std::borrow::Cow;
use std::sync::Arc;

use aether_syntax::RFunctionDefinition;
use aether_syntax::RParameter;
use aether_syntax::RSyntaxNode;
use biome_rowan::AstNode;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use oak_core::string::decode_string;
use oak_core::syntax_ext::function_literal;
use oak_semantic::declaration::Declaration;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;
use oak_semantic::signature::map_formals;
use oak_semantic::signature::Formal as SignatureFormal;
use oak_semantic::signature::FormalDefault;
use oak_semantic::signature::Signature;
use oak_semantic::value::Value;

use crate::definition::value_node;
use crate::stub_declarations;
use crate::Db;
use crate::Definition;
use crate::File;
use crate::Scope;

/// The literal that creates a function, whether or not a name binds it.
///
/// An identity is valid for the revision in which it was obtained. For
/// untracked callers, `'db` borrows the database, so an edit requires the
/// borrow to end. For tracked readers, Salsa revalidates the query that
/// supplied the identity before the reader uses it again.
///
/// [`File::function()`] is the only constructor. It checks the scope kind,
/// so if an edit replaces the function with `local()`, revalidation stops
/// supplying this identity. Scope IDs are ordinals: a body edit can preserve
/// the ordinal, but inserting a scope before the literal can give its ordinal
/// to a different literal.
#[salsa::interned(debug)]
pub struct FunctionId<'db> {
    #[returns(copy)]
    scope: FunctionScope<'db>,
}

// Salsa generates a public constructor. Only `File::function()` can build
// its argument because the field is private to this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub struct FunctionScope<'db>(Scope<'db>);

impl File {
    /// The function whose literal opens `scope_id`, if it is a function scope.
    pub fn function<'db>(self, db: &'db dyn Db, scope_id: ScopeId) -> Option<FunctionId<'db>> {
        let scope = self.scope(db, scope_id)?;
        if scope.kind(db) != ScopeKind::Function {
            return None;
        }
        Some(FunctionId::new(db, FunctionScope(scope)))
    }
}

#[salsa::tracked]
impl<'db> Definition<'db> {
    /// The function literal assigned by this definition, not the scope in
    /// which the name is bound. Aliases and calls such as `.Primitive()`
    /// have no literal here.
    ///
    /// Tracked so body and signature edits that preserve the literal's
    /// scope backdate and don't rerun readers of package values.
    #[salsa::tracked(returns(copy))]
    pub fn function(self, db: &'db dyn Db) -> Option<FunctionId<'db>> {
        let file = self.file(db);
        let root = file.parse(db).syntax();
        let literal = function_literal(value_node(self.kind(db), &root)?)?;
        let range = literal.syntax().text_trimmed_range();
        let (scope_id, scope) = file.semantic_index(db).scope_at(range.start());
        // A literal in captured code need not open a scope. Don't mistake
        // an enclosing function for the assigned literal.
        if scope.range() != range {
            return None;
        }
        file.function(db, scope_id)
    }
}

#[salsa::tracked]
impl<'db> FunctionId<'db> {
    pub fn file(self, db: &'db dyn Db) -> File {
        self.scope(db).0.file(db)
    }

    pub fn scope_id(self, db: &'db dyn Db) -> ScopeId {
        self.scope(db).0.scope_id(db)
    }

    pub(crate) fn range(self, db: &'db dyn Db) -> TextRange {
        self.scope(db).0.range(db)
    }

    /// The signature without syntax or offsets. A body edit can rerun this
    /// query without invalidating callers that match arguments.
    #[salsa::tracked(returns(ref))]
    pub fn signature(self, db: &'db dyn Db) -> Signature {
        match self.literal(db) {
            Some(literal) => Signature::from_function(&literal),
            None => Signature::prefix(&[]),
        }
    }

    /// The definition that assigns this literal to a replacement function
    /// name such as `h<-`. An alias or a computed value isn't followed.
    /// A name written with escapes, such as `` `h\x3c-` ``, counts too, and so
    /// does one whose escapes can't be decoded.
    ///
    /// Can read every definition of the file.
    pub fn replacement_binding(self, db: &'db dyn Db) -> Option<Definition<'db>> {
        self.file(db)
            .scopes(db)
            .iter()
            .flat_map(|scope| scope.definitions(db))
            .filter(|definition| may_be_replacement_name(definition.name(db).text(db)))
            .find(|definition| definition.function(db) == Some(self))
    }

    /// Only a top-level literal in a bundled stub can have a declaration.
    /// A source definition with the same name is a different function.
    /// Read the stub directly because the scan filters out declarations
    /// that only state a return type.
    #[salsa::tracked(returns(ref))]
    pub fn declaration(self, db: &'db dyn Db) -> Option<Arc<Declaration>> {
        let file = self.file(db);
        if !db
            .stub_files()
            .files(db)
            .iter()
            .any(|(_, stub)| *stub == file)
        {
            return None;
        }
        stub_declarations(db, file)
            .declaration_for(&self.literal(db)?)
            .map(Arc::clone)
    }

    /// The known prefix of one function's parameters for display. Reads the
    /// literal rather than `signature()`, which keeps default values without
    /// their spelling and backdates when only a spelling changes.
    pub fn formals(self, db: &'db dyn Db) -> Option<Vec<Formal>> {
        let (prefix, _) = self.parameters(db)?;
        Some(prefix.into_iter().map(Parameter::into_display).collect())
    }

    /// Show the first function's spelling if all functions have the same
    /// parameter names in the same order. Defaults must have the same
    /// one-line text or be known constants of the same type and value.
    /// A single function can show a prefix while the user is typing, but
    /// agreement across functions requires complete parameter lists.
    pub fn agreed_formals(db: &'db dyn Db, functions: &[Self]) -> Option<Vec<Formal>> {
        let (first, rest) = functions.split_first()?;
        if rest.is_empty() {
            return first.formals(db);
        }
        let first = first.complete_parameters(db)?;
        for function in rest {
            let other = function.complete_parameters(db)?;
            if first.len() != other.len() {
                return None;
            }
            for (left, right) in first.iter().zip(&other) {
                if !left.agrees_with(right) {
                    return None;
                }
            }
        }
        Some(first.into_iter().map(Parameter::into_display).collect())
    }

    fn complete_parameters(self, db: &'db dyn Db) -> Option<Vec<Parameter>> {
        let (parameters, complete) = self.parameters(db)?;
        complete.then_some(parameters)
    }

    fn parameters(self, db: &'db dyn Db) -> Option<(Vec<Parameter>, bool)> {
        let parameters = self.literal(db)?.parameters().ok()?;
        Some(map_formals(&parameters, Parameter::new))
    }

    fn literal(self, db: &'db dyn Db) -> Option<RFunctionDefinition> {
        let scope = self.scope(db).0;
        let range = scope.range(db);
        let root = scope.file(db).parse(db).syntax();
        if !root.text_range_with_trivia().contains_range(range) {
            return None;
        }
        let token = root.token_at_offset(range.start()).right_biased()?;
        token
            .ancestors()
            .find_map(RFunctionDefinition::cast)
            .filter(|literal| literal.syntax().text_trimmed_range() == range)
    }
}

/// Whether R may read the undecoded `name` as one that ends in `<-`.
fn may_be_replacement_name(name: &str) -> bool {
    if !name.contains('\\') {
        return name.ends_with("<-");
    }
    // Backticks allow the escapes of a string except `\u` and `\U`, which R
    // rejects there. An unescaped `"` in the name makes the decoding fail.
    decode_string(&format!("\"{name}\"")).is_none_or(|decoded| decoded.ends_with("<-"))
}

/// A function parameter for display. The displayed names follow the same
/// prefix as the matcher, even when the parameter list is malformed.
/// For signature agreement use [`FunctionId::agreed_formals()`], since
/// equal literals can have different display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formal {
    /// The parameter name without backticks, `...` for dots.
    pub name: String,
    /// Source text of the default expression on one line, `None` without a
    /// default. Comments are dropped and each run of whitespace or newlines
    /// between tokens becomes one space, so a signature label can show the
    /// default inline, and a `#` comment in a multiline default can't turn
    /// the rest of the label into a comment.
    pub default: Option<String>,
}

impl Formal {
    /// Limit a complete parameter label, including its name and any type
    /// annotation, so long defaults don't overwhelm a hover or signature.
    pub fn truncate_label(label: &str) -> Cow<'_, str> {
        const MAX_CHARS: usize = 200;

        match label.char_indices().nth(MAX_CHARS) {
            None => label.into(),
            Some((index, _)) => format!("{}...", &label[..index]).into(),
        }
    }
}

// Keep a parameter's spelling together with its default as the matcher reads
// it, so `agrees_with()` can compare values while the display keeps the
// spelling.
struct Parameter {
    name: String,
    default: Option<ParameterDefault>,
}

struct ParameterDefault {
    text: String,
    value: Option<Value>,
}

impl Parameter {
    fn new(formal: SignatureFormal, parameter: &RParameter) -> Self {
        let (name, interpretation) = formal.into_parts();
        // While the user is typing `function(x = )`, show `x` without a
        // default even though R would reject the definition.
        let default = parameter
            .default()
            .and_then(|default| default.value().ok())
            .map(|expression| ParameterDefault {
                text: one_line_text(expression.syntax()),
                value: match interpretation {
                    Some(FormalDefault::Value(value)) => Some(value),
                    _ => None,
                },
            });
        Self { name, default }
    }

    fn agrees_with(&self, other: &Self) -> bool {
        if self.name != other.name {
            return false;
        }
        match (&self.default, &other.default) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                left.text == right.text || (left.value.is_some() && left.value == right.value)
            },
            _ => false,
        }
    }

    fn into_display(self) -> Formal {
        Formal {
            name: self.name,
            default: self.default.map(|default| default.text),
        }
    }
}

/// The tokens of `node` separated by one space wherever the source has trivia
/// between them. Trivia holds whitespace, newlines and comments, so this
/// drops comments.
fn one_line_text(node: &RSyntaxNode) -> String {
    let mut text = String::new();
    let mut separated = false;
    for token in node.descendants_tokens(Direction::Next) {
        if !text.is_empty() && (separated || !token.leading_trivia().is_empty()) {
            text.push(' ');
        }
        text.push_str(token.text_trimmed());
        separated = !token.trailing_trivia().is_empty();
    }
    text
}
