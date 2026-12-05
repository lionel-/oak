//! Help topics for hover, signature help and host help commands.

use aether_syntax::AnyRExpression;
use aether_syntax::AnyRValue;
use aether_syntax::RCall;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSyntaxElement;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::Direction;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenAtOffset;
use oak_core::syntax_ext::is_name_token;
use oak_core::syntax_ext::last_token_before;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_core::syntax_ext::RIdentifierExt;
use oak_db::Db;
use oak_db::File;

use crate::callee_help;
use crate::signature_help::static_parameters;
use crate::CalleeHelp;
use crate::DocumentationLookup;
use crate::SignatureParameter;

/// A function name and package candidates for finding its help page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpTopic {
    /// The function name without backquotes or quotes, `f` in `f(x)` or
    /// `pkg::f`.
    pub name: String,
    /// The package written in `pkg::f`. `None` for a bare name.
    pub written_package: Option<String>,
    /// The packages [`documentation_target()`] finds, in help priority order.
    /// If `wrapper` re-exports `f` from `relay`, which re-exports it from
    /// `donor`, the order is `donor`, `relay`, `wrapper`. Empty when the lookup
    /// finds no target, such as for a function defined in a script or local
    /// to a function. [`Self::packages()`] puts the written package first
    /// instead.
    ///
    /// [`documentation_target()`]: crate::documentation_target()
    pub resolved_packages: Vec<String>,
}

impl HelpTopic {
    /// Packages to search for the topic's help page, with the written
    /// package first, followed by resolved packages other than the written
    /// package, in their existing order.
    ///
    /// The written package comes first because it is what the code names.
    /// If it documents a re-export on a page that isn't the function's own,
    /// packages further along the re-export chain provide fallbacks.
    pub fn packages(&self) -> impl Iterator<Item = &str> {
        let written = self.written_package.as_deref();
        let resolved = self
            .resolved_packages
            .iter()
            .map(String::as_str)
            .filter(move |resolved| Some(*resolved) != written);
        written.into_iter().chain(resolved)
    }
}

/// A help topic recognized under the cursor by [`static_hover()`], with any
/// statically resolved parameters and documentation candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticHover {
    /// The recognized name and package candidates for its help page.
    pub topic: HelpTopic,
    /// The name's byte range, such as `f` in `pkg::f`. This can differ from
    /// the cursor's location, as in `f  (x)` with the cursor before `(`.
    pub range: TextRange,
    /// Source text of the hovered expression, `f` or `pkg::f`, as a
    /// signature label's callee.
    pub callee: String,
    /// The function's formals from
    /// [`callee_description()`](crate::callee_description()), in order.
    /// `None` when static analysis can't describe the function.
    pub parameters: Option<Vec<SignatureParameter>>,
    /// Documentation candidates and consulted installed packages. See
    /// [`documentation_target()`](crate::documentation_target()) for lookup rules.
    pub documentation: DocumentationLookup,
}

/// Recognizes a namespace-qualified name, a call's callee, or the name bound
/// by a function definition, at or beside `offset`. A definition's name, `f`
/// in `f <- function(x) x`, resolves to that definition, so a package
/// function gets its package's help and a script or function-local one gets
/// its signature.
///
/// Returns `None` for other bare identifiers outside calls, incomplete names
/// such as `utils::`, and offsets past the end of the file.
pub fn static_hover(db: &dyn Db, file: File, offset: TextSize) -> Option<StaticHover> {
    let root = syntax_tree_containing(db, file, offset)?;
    let token = hovered_token(&root, offset)?;

    // Use the whole namespace expression so hovering either `pkg` or `f`
    // in `pkg::f` identifies the same topic.
    let mut node = token.parent()?;
    if let Some(parent) = node.parent() {
        if parent.kind() == RSyntaxKind::R_NAMESPACE_EXPRESSION {
            node = parent;
        }
    }
    let expression = AnyRExpression::cast(node)?;

    if !is_call_function(&expression) &&
        !matches!(expression, AnyRExpression::RNamespaceExpression(_)) &&
        !is_function_definition_name(db, file, &expression)
    {
        return None;
    }

    let StaticCallee {
        topic,
        parameters,
        documentation,
    } = static_callee(db, file, &expression);
    let (topic, range) = topic?;

    Some(StaticHover {
        topic,
        range,
        callee: expression.syntax().text_trimmed().to_string(),
        parameters,
        documentation,
    })
}

/// What static analysis finds for a callee expression, shared by hover and
/// signature help.
pub(crate) struct StaticCallee {
    /// The help topic named by the expression, with the packages
    /// [`documentation_target()`](crate::documentation_target()) finds, and
    /// the name's range. `None` when the expression names no topic, such as
    /// `obj$f` or an incomplete `utils::`.
    pub(crate) topic: Option<(HelpTopic, TextRange)>,
    /// The callee's formals, `None` when static analysis can't describe it.
    pub(crate) parameters: Option<Vec<SignatureParameter>>,
    pub(crate) documentation: DocumentationLookup,
}

/// Resolves `callee`, a call's function expression or a namespace
/// expression, once for both its description and its documentation
/// candidates.
pub(crate) fn static_callee(db: &dyn Db, file: File, callee: &AnyRExpression) -> StaticCallee {
    let CalleeHelp {
        callee: lookup,
        documentation,
    } = callee_help(db, file, callee.syntax().text_trimmed_range());

    let topic = expression_topic(callee).map(|(topic, range)| {
        let topic = HelpTopic {
            resolved_packages: resolved_packages(db, &documentation),
            ..topic
        };
        (topic, range)
    });

    StaticCallee {
        topic,
        parameters: static_parameters(&lookup),
        documentation,
    }
}

/// Returns the byte range a host's help command uses at `offset`.
///
/// Selects an identifier or its immediate namespace or extraction expression,
/// such as `pkg::f`, `pkg:::f`, `obj$m` or `obj@m`. Hosts pass the range's
/// source text to R's help lookup.
///
/// Unlike [`static_hover()`], accepts any bare identifier outside calls. Away
/// from an identifier, searches preceding siblings and ancestors without
/// descending into sibling subtrees. Thus, after `1` or `)` in `f(x, 1)`, it
/// selects `f`, not `x`, and in `pkg::f(1)` it selects `pkg::f`. See
/// [`search_start()`] for where the search starts and
/// [`walk_back_to_name()`] for where it stops.
///
/// Returns `None` if the search finds no name or `offset` is past the end of
/// the file.
pub fn help_topic_range(db: &dyn Db, file: File, offset: TextSize) -> Option<TextRange> {
    let root = syntax_tree_containing(db, file, offset)?;

    let name = hovered_token(&root, offset)
        .and_then(|token| token.parent())
        .filter(|node| node.kind() == RSyntaxKind::R_IDENTIFIER)
        .or_else(|| preceding_name(&root, offset))?;

    // With the cursor on `pkg` in `pkg::f`, prefer help for `f()` over
    // package help. `preceding_name()` can return a whole namespace or
    // extraction expression, which is lifted no further: in `x$y$`, the
    // topic is `x$y`, not the incomplete `x$y$`.
    let node = match name.parent() {
        Some(parent)
            if name.kind() == RSyntaxKind::R_IDENTIFIER &&
                matches!(
                    parent.kind(),
                    RSyntaxKind::R_NAMESPACE_EXPRESSION | RSyntaxKind::R_EXTRACT_EXPRESSION
                ) =>
        {
            parent
        },
        _ => name,
    };

    Some(node.text_trimmed_range())
}

fn syntax_tree_containing(db: &dyn Db, file: File, offset: TextSize) -> Option<RSyntaxNode> {
    let root = file.syntax_tree(db);
    (offset <= root.text_range_with_trivia().end()).then_some(root)
}

/// The name [`help_topic_range()`] selects when `offset` is away from an
/// identifier.
fn preceding_name(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxNode> {
    let start = search_start(root, offset)?;
    walk_back_to_name(start)
}

/// Returns the starting token for [`walk_back_to_name()`] at `offset`, or
/// `None` if no search should run.
///
/// The search starts on the token beginning at `offset` when trivia
/// separates `offset` from the previous token or the two tokens belong to
/// different statements, and on the previous token otherwise. Thus,
/// `f(1)\n<|>42` and `f;<|>42` start on `42` and yield no topic, while
/// `g(f(1)<|>)` starts on the inner `)` and selects `f`. The statement check
/// matters without trivia because Air attaches `;` to the statement it ends.
/// With no token at `offset`, as on a blank line, the search starts in the
/// previous statement, so `f(x)\n<|>` selects `f`.
///
/// A search that would start on `;` starts on the token before it instead.
/// `;` is the last child of its statement, after the expression it
/// terminates, so a walk starting on `;` would skip that whole expression,
/// finding nothing in `f(x);<|>` and `outer` in `outer({ inner(1);<|> })`.
/// Thus, `f(x);<|>` and `f(x);\n<|>` select `f` like `f(x)<|>` does. An
/// empty statement has no expression before its `;`, so in `{ x; ;<|> }` the
/// token before it is in the previous statement and the search selects `x`.
///
/// Comments follow the same rules as blank space when they trail code on
/// their line, so `f(x) # com<|>ment` selects `f`, as does
/// `f(x, # com<|>ment\n y)`. A comment alone on its line yields no search,
/// because it is not about the code before it: `f(x)\n# com<|>ment` gives
/// nothing.
fn search_start(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    if in_standalone_comment(root, offset) {
        return None;
    }

    let previous = last_token_before(root, offset)?;
    let start = match token_starting_at(root, offset) {
        Some(at_offset)
            if previous.text_trimmed_range().end() < offset ||
                enclosing_statement(&at_offset) != enclosing_statement(&previous) =>
        {
            at_offset
        },
        _ => previous,
    };

    if start.kind() == RSyntaxKind::SEMICOLON {
        start.prev_token()
    } else {
        Some(start)
    }
}

/// Finds an identifier by walking backward through siblings and up through
/// ancestors, without descending into sibling subtrees. Namespace and
/// extraction siblings are returned whole, so `pkg::f(1)` and `obj$m(1)`
/// select `pkg::f` and `obj$m`.
///
/// The search skips named argument labels and parameter names and never
/// crosses to a previous statement. With the cursor after `1`, `x\n(1)`
/// yields no topic, `f(x = 1)` selects `f` rather than the label `x`, and
/// `function(x = 1) x` yields no topic. The same applies to an empty value in
/// `f(x = )`.
fn walk_back_to_name(start: RSyntaxToken) -> Option<RSyntaxNode> {
    let mut element = RSyntaxElement::from(start);

    loop {
        if let Some(node) = element.as_node() {
            if node.kind() == RSyntaxKind::R_IDENTIFIER {
                return Some(node.clone());
            }
        }

        let parent = element.parent()?;
        let previous = match parent.kind() {
            RSyntaxKind::R_STATEMENT_LIST |
            RSyntaxKind::R_ARGUMENT_NAME_CLAUSE |
            RSyntaxKind::R_PARAMETER => None,
            _ => element.prev_sibling_or_token(),
        };

        if let Some(node) = previous.as_ref().and_then(|previous| previous.as_node()) {
            if matches!(
                node.kind(),
                RSyntaxKind::R_NAMESPACE_EXPRESSION | RSyntaxKind::R_EXTRACT_EXPRESSION
            ) {
                return Some(node.clone());
            }
        }

        element = previous.unwrap_or_else(|| parent.into());
    }
}

/// Whether `offset` lies inside a comment, or at its end, with only
/// whitespace before the comment on its line.
///
/// Relies on Air's trivia split: a token's trailing trivia runs up to the
/// next newline, so a comment in leading trivia is never preceded by code on
/// its line.
fn in_standalone_comment(root: &RSyntaxNode, offset: TextSize) -> bool {
    let tokens: Vec<RSyntaxToken> = match root.token_at_offset(offset) {
        TokenAtOffset::None => return false,
        TokenAtOffset::Single(token) => vec![token],
        TokenAtOffset::Between(left, right) => vec![left, right],
    };

    tokens.iter().any(|token| {
        token.leading_trivia().pieces().any(|piece| {
            let range = piece.text_range();
            piece.is_comments() && range.start() < offset && offset <= range.end()
        })
    })
}

/// The innermost statement containing `token`, in a file's or a braced
/// expression's statement list. `None` for tokens outside any statement, such
/// as the end-of-file token.
fn enclosing_statement(token: &RSyntaxToken) -> Option<RSyntaxNode> {
    token.ancestors().find(|node| {
        node.parent()
            .is_some_and(|parent| parent.kind() == RSyntaxKind::R_STATEMENT_LIST)
    })
}

/// The help topic named by a call's function expression, without its
/// resolved package, and the range of the name. `None` for expressions that
/// name no topic, such as `obj$f` or an incomplete `utils::`.
fn expression_topic(expression: &AnyRExpression) -> Option<(HelpTopic, TextRange)> {
    let (name, written_package, range) = match expression {
        AnyRExpression::RNamespaceExpression(namespace) => {
            let package = namespace.left().ok()?.identifier_text()?;
            let selector = namespace.right().ok()?;
            let name = selector.identifier_text()?;
            (name, Some(package), selector.syntax().text_trimmed_range())
        },
        AnyRExpression::RIdentifier(identifier) => (
            identifier.name_text(),
            None,
            identifier.syntax().text_trimmed_range(),
        ),
        AnyRExpression::AnyRValue(AnyRValue::RStringValue(string)) => (
            string.inner_string_text().ok()?.to_string(),
            None,
            string.syntax().text_trimmed_range(),
        ),
        // Keywords can also be callees, as in `next()`.
        _ => {
            let token = single_token(expression.syntax())?;
            if !is_name_token(&token) {
                return None;
            }
            (
                token.text_trimmed().to_string(),
                None,
                token.text_trimmed_range(),
            )
        },
    };

    let topic = HelpTopic {
        name,
        written_package,
        resolved_packages: Vec::new(),
    };
    Some((topic, range))
}

fn resolved_packages(db: &dyn Db, lookup: &DocumentationLookup) -> Vec<String> {
    let Some(target) = &lookup.target else {
        return Vec::new();
    };
    target
        .packages()
        .iter()
        .map(|package| package.package().name(db).clone())
        .collect()
}

/// At token boundaries, prefers the name on the left, then a name starting at
/// the cursor. Otherwise, namespace operators select the name on their right
/// in the same namespace expression, matching
/// [`oak_db::Identifier::classify()`].
///
/// After a name, allows only spaces and tabs up to the cursor. The gap in
/// `f  (x)` still identifies `f` without carrying hover across a newline.
fn hovered_token(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    let left = last_token_before(root, offset);

    if let Some(left) = &left {
        if is_topic_token(left) && left.text_trimmed_range().end() >= offset {
            return Some(left.clone());
        }
    }

    // Check the name at the cursor before snapping from a namespace operator,
    // which can end another expression: in an incomplete `utils::` followed
    // by a newline, `head()` on the next line is a separate statement.
    if let Some(right) = token_starting_at(root, offset).filter(is_topic_token) {
        return Some(right);
    }

    if let Some(left) = &left {
        if matches!(left.kind(), RSyntaxKind::COLON2 | RSyntaxKind::COLON3) {
            let namespace = left.parent().and_then(RNamespaceExpression::cast)?;
            let selector = namespace.right().ok()?;
            return single_token(selector.syntax()).filter(is_topic_token);
        }
    }

    let left = left.filter(is_topic_token)?;
    only_spaces_until(&left, offset).then_some(left)
}

/// The non-empty token whose trimmed text begins at `offset`, if any.
fn token_starting_at(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    let token = match root.token_at_offset(offset) {
        TokenAtOffset::None => return None,
        TokenAtOffset::Single(token) => token,
        TokenAtOffset::Between(_, right) => right,
    };
    let range = token.text_trimmed_range();
    (!range.is_empty() && range.start() == offset).then_some(token)
}

/// Whether only spaces and tabs separate `token`'s trimmed end from `offset`.
/// `false` when `offset` falls inside a character, so callers can pass any
/// offset without slicing at a non-boundary.
fn only_spaces_until(token: &RSyntaxToken, offset: TextSize) -> bool {
    // `token` is the last token starting before `offset`, so the gap lies in
    // its trailing trivia and the next token's leading trivia.
    let mut text = token.text().to_string();
    if let Some(next) = token.next_token() {
        text.push_str(next.text());
    }

    let base = token.text_range().start();
    let start = usize::from(token.text_trimmed_range().end() - base);
    let Some(end) = offset.checked_sub(base).map(usize::from) else {
        return false;
    };

    text.get(start..end)
        .is_some_and(|gap| gap.chars().all(|char| char == ' ' || char == '\t'))
}

// String literals can also be callees, as in `"f"(x)`.
fn is_topic_token(token: &RSyntaxToken) -> bool {
    is_name_token(token) ||
        matches!(
            token.kind(),
            RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL |
                RSyntaxKind::R_RAW_STRING_LITERAL
        )
}

fn is_call_function(expression: &AnyRExpression) -> bool {
    let Some(call) = expression.syntax().parent().and_then(RCall::cast) else {
        return false;
    };
    call.function()
        .is_ok_and(|function| function.syntax() == expression.syntax())
}

/// Whether `expression` is the name a function definition binds, as `f` in
/// `f <- function(x) x` or `"f" = \(x) x`.
///
/// Asks the semantic index rather than matching assignment syntax, so the
/// rules for what binds a name stay in one place. [`File::resolve_at()`] on a
/// binding's own name returns that binding, whose name range then equals the
/// expression's. Parameters and non-function values have no formals.
fn is_function_definition_name(db: &dyn Db, file: File, expression: &AnyRExpression) -> bool {
    let range = expression.syntax().text_trimmed_range();
    file.resolve_at(db, range.start()).iter().any(|definition| {
        definition.name_range(db) == Some(range) && definition.formals(db).is_some()
    })
}

fn single_token(node: &RSyntaxNode) -> Option<RSyntaxToken> {
    let mut tokens = node.descendants_tokens(Direction::Next);
    let token = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    Some(token)
}
