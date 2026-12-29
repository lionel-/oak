use std::collections::HashMap;

use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RExtractExpression;
use aether_syntax::RNamespaceExpression;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RSyntaxToken;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use biome_rowan::TokenAtOffset;
use oak_core::call::piped_call;
use oak_core::syntax_ext::is_assignment_target;
use oak_core::syntax_ext::AnyRSelectorExt;
use oak_index::semantic_index::DefinitionKind;
use oak_index::semantic_index::Occurrence;
use oak_index::semantic_index::ScopedUseId;

use crate::Db;
use crate::Definition;
use crate::File;
use crate::Name;

/// The semantic identity of the identifier the cursor is on, after snapping
/// to the nearest name-token boundary.
#[derive(Debug, Clone)]
pub enum Identifier<'db> {
    /// Cursor on a binding use or definition site tracked by the semantic
    /// index. The range is the use or def site's text range.
    Variable { name: Name<'db>, range: TextRange },
    /// Cursor on the RHS name of a `$` or `@` extract expression. Member
    /// names are not tracked by the semantic index.
    Member {
        name: Name<'db>,
        kind: MemberKind,
        operator_range: TextRange,
        name_range: TextRange,
    },
    /// Cursor anywhere on a `pkg::sym` or `pkg:::sym` namespace access. The
    /// whole qualified name is treated as one symbol, so the classification is
    /// the same wherever the cursor sits.
    NamespaceAccess {
        package: Name<'db>,
        name: Name<'db>,
        visibility: NamespaceVisibility,
        /// The range of the whole `pkg::sym` or `pkg:::sym` expression.
        range: TextRange,
    },
}

/// The kind of `$` or `@` member-access operator.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MemberKind {
    Dollar,
    At,
}

/// R's `::` vs `:::` distinction
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
#[cfg_attr(feature = "fuzz", derive(serde::Serialize, serde::Deserialize))]
pub enum NamespaceVisibility {
    Exported,
    Internal,
}

impl<'db> Identifier<'db> {
    /// Classify the identifier at `offset` in `file`, snapping to the
    /// nearest name-token boundary first.
    ///
    /// Returns `None` when the cursor isn't on a variable binding/use, a
    /// member name, or a namespace access (e.g. cursor is on an operator or
    /// a keyword).
    pub fn classify(db: &'db dyn Db, file: File, offset: TextSize) -> Option<Identifier<'db>> {
        let parse = file.parse(db);
        let root = parse.syntax();
        let index = file.semantic_index(db);

        let token = snap_to_name_token(&root, offset)?;
        let offset = token.text_trimmed_range().start();

        if let Some(occurrence) = index.occurrence_at(offset) {
            let scope = occurrence.scope();
            let Some(first) = occurrence.use_ids().next() else {
                panic!("An occurrence without uses")
            };
            let symbol = index.uses(scope)[first].symbol();
            let name = index.symbols(scope).symbol(symbol).name();
            return Some(Identifier::Variable {
                name: Name::new(db, name),
                range: occurrence.range(),
            });
        }

        if let Some((scope_id, _def_id, def)) = index.definition_at(offset) {
            let name = index.symbols(scope_id).symbol(def.symbol()).name();
            return Some(Identifier::Variable {
                name: Name::new(db, name),
                range: def.range(),
            });
        }

        if let Some((name, kind, operator_range, name_range)) = classify_member(&token) {
            return Some(Identifier::Member {
                name: Name::new(db, name.as_str()),
                kind,
                operator_range,
                name_range,
            });
        }

        if let Some((package, name, visibility, range)) = classify_namespace(&token) {
            return Some(Identifier::NamespaceAccess {
                package: Name::new(db, package.as_str()),
                name: Name::new(db, name.as_str()),
                visibility,
                range,
            });
        }

        None
    }
}

impl<'db> File {
    /// The variable at `offset` and the definitions it resolves to.
    ///
    /// `None` when the cursor isn't on a `Variable` (a member name, a namespace
    /// access, or a non-name). The semantic index only tracks variables, so
    /// they're the only names this untyped probe resolves.
    #[cfg(any(test, feature = "fuzz"))]
    pub(crate) fn resolve_variable_at(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<(Name<'db>, TextRange, Vec<Definition<'db>>)> {
        let Some(Identifier::Variable { name, range }) = Identifier::classify(db, self, offset)
        else {
            return None;
        };
        let defs = self.resolve_at(db, range.start());
        Some((name, range, defs))
    }

    /// How the name at `range` is written, or `None` unless `range` covers
    /// exactly one name token or a `%...%` operator.
    ///
    /// The token alone doesn't tell which name an edit there would change.
    /// `nm` in `assign(nm, 1)` spells the variable `nm`, not the name that
    /// the call binds. For a definition, also check
    /// [`Definition::has_computed_name()`].
    pub fn name_spelling_at(self, db: &'db dyn Db, range: TextRange) -> Option<NameSpelling> {
        let root = self.parse(db).syntax();
        let token = root.token_at_offset(range.start()).right_biased()?;
        if token.text_trimmed_range() != range {
            return None;
        }
        if token.kind() == RSyntaxKind::SPECIAL {
            return Some(NameSpelling::InfixOperator);
        }
        if !is_name_token(&token) {
            return None;
        }
        if is_replacement_function(&token) {
            return Some(NameSpelling::ReplacementCall);
        }
        // A string call head names a function directly. Unlike a string
        // binding in `assign()` or a string argument a callee looks up, it
        // can be replaced by an identifier. Only syntax tells them apart.
        if token.kind() == RSyntaxKind::IDENT || is_call_function(&token) {
            return Some(NameSpelling::Identifier);
        }
        match token.kind() {
            RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL => Some(NameSpelling::Quoted('"')),
            RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL => Some(NameSpelling::Quoted('\'')),
            RSyntaxKind::R_RAW_STRING_LITERAL => Some(NameSpelling::RawString),
            _ => None,
        }
    }

    /// The binding written at this position, without looking up any use.
    pub fn definition_at(self, db: &'db dyn Db, offset: TextSize) -> Option<Definition<'db>> {
        let (scope, id, _) = self.semantic_index(db).definition_at(offset)?;
        self.definition(db, scope, id)
    }

    /// The written occurrences of `name` in scope order, each with the write
    /// whose replacement root is its expression use. Only an expression use
    /// can root a replacement.
    pub fn occurrences_with_replacements(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
    ) -> impl Iterator<Item = (Occurrence, Option<Definition<'db>>)> + 'db {
        let roots = self.replacement_roots(db, name);
        self.semantic_index(db)
            .occurrences_of(name.text(db).as_str())
            .into_iter()
            .map(move |occurrence| {
                let root = occurrence.expression().and_then(|use_id| {
                    roots
                        .get(&ScopedUseId {
                            scope: occurrence.scope(),
                            use_id,
                        })
                        .copied()
                });
                (occurrence, root)
            })
    }

    /// The range of each written occurrence of `name` in this file, across
    /// every scope. A name with two lookups is one occurrence.
    pub fn uses_of(self, db: &'db dyn Db, name: Name<'db>) -> Vec<TextRange> {
        self.semantic_index(db)
            .occurrences_of(name.text(db).as_str())
            .into_iter()
            .map(|occurrence| occurrence.range())
            .collect()
    }

    /// The occurrences of `name` in this file, across every scope, in the
    /// order of [`File::uses_of()`], each with the definitions its ordinary
    /// lookup may resolve to and the replacement write it is the root of.
    /// Like [`File::resolve_at()`], this untyped probe doesn't decide
    /// whether a fallback applies.
    #[cfg(any(test, feature = "fuzz"))]
    pub(crate) fn resolve_uses_of(self, db: &'db dyn Db, name: Name<'db>) -> Vec<ResolvedUse<'db>> {
        self.occurrences_with_replacements(db, name)
            .map(|(occurrence, replacement)| {
                let Some(ordinary) = occurrence.use_ids().next() else {
                    panic!("An occurrence without uses")
                };
                ResolvedUse {
                    range: occurrence.range(),
                    definitions: self.resolve_use(db, occurrence.scope(), ordinary),
                    replacement,
                }
            })
            .collect()
    }

    /// The replacement write whose root is the use of `name` at `range`, as
    /// `uses_with_replacements()` reports it, without resolving any use.
    pub fn replacement_rooted_at(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
        range: TextRange,
    ) -> Option<Definition<'db>> {
        let occurrence = self.semantic_index(db).occurrence_at(range.start())?;
        if occurrence.range() != range {
            return None;
        }
        let use_id = occurrence.expression()?;
        self.replacement_roots(db, name)
            .get(&ScopedUseId {
                scope: occurrence.scope(),
                use_id,
            })
            .copied()
    }

    /// The replacement writes of `name` in this file, keyed by their root
    /// use. A root can lie in another scope than its write, as in
    /// `on.exit(x$a <- v)`, so roots are keyed by their scoped use.
    fn replacement_roots(
        self,
        db: &'db dyn Db,
        name: Name<'db>,
    ) -> HashMap<ScopedUseId, Definition<'db>> {
        let index = self.semantic_index(db);
        let name = name.text(db).as_str();
        let mut roots = HashMap::new();
        for scope_id in index.scope_ids() {
            let Some(symbol_id) = index.symbols(scope_id).id(name) else {
                continue;
            };
            for (def_id, def) in index.definitions(scope_id).iter() {
                if def.symbol() != symbol_id {
                    continue;
                }
                let DefinitionKind::Replacement { root_use, .. } = *def.kind() else {
                    continue;
                };
                if let Some(replacement) = self.definition(db, scope_id, def_id) {
                    roots.insert(root_use, replacement);
                }
            }
        }
        roots
    }

    /// All ranges where `name` appears as the RHS of a `$` or `@` with the
    /// given `kind` in this file. Structural scan of the parse tree.
    pub fn member_uses_of(self, db: &'db dyn Db, name: &str, kind: MemberKind) -> Vec<TextRange> {
        let root = self.parse(db).syntax();
        root.descendants()
            .filter_map(RExtractExpression::cast)
            .filter_map(|extract| {
                let op = extract.operator().ok()?;
                let op_kind = match op.kind() {
                    RSyntaxKind::DOLLAR => MemberKind::Dollar,
                    RSyntaxKind::AT => MemberKind::At,
                    _ => return None,
                };
                if op_kind != kind {
                    return None;
                }
                let right = extract.right().ok()?;
                let right_name = right.identifier_text()?;
                if right_name != name {
                    return None;
                }
                Some(right.syntax().text_trimmed_range())
            })
            .collect()
    }

    /// All ranges where `name` appears as the RHS symbol of a `::` or `:::`
    /// with `namespace` on the left, in this file. Structural scan of the
    /// parse tree. `::` and `:::` both count: they name the same symbol.
    pub fn namespace_uses_of(self, db: &'db dyn Db, namespace: &str, name: &str) -> Vec<TextRange> {
        let root = self.parse(db).syntax();
        root.descendants()
            .filter_map(RNamespaceExpression::cast)
            .filter_map(|namespace_expr| {
                let left = namespace_expr.left().ok()?;
                let left_name = left.identifier_text()?;
                if left_name != namespace {
                    return None;
                }
                let right = namespace_expr.right().ok()?;
                let right_name = right.identifier_text()?;
                if right_name != name {
                    return None;
                }
                Some(right.syntax().text_trimmed_range())
            })
            .collect()
    }
}

/// A use site from the untyped database probe.
#[cfg(any(test, feature = "fuzz"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedUse<'db> {
    pub range: TextRange,
    /// The definitions the use may resolve to, as [`File::resolve_at()`]
    /// returns them. A replacement write among them is not traced to the
    /// bindings it modifies.
    pub definitions: Vec<Definition<'db>>,
    /// The replacement write whose root is this use, as for `x` in
    /// `x$a <- v`. The write's [`Definition::name_range()`] is the use's
    /// range.
    pub replacement: Option<Definition<'db>>,
}

/// How a name is written at a site that rename must check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSpelling {
    /// A bare or backticked identifier, including for a string call head.
    Identifier,
    /// A string literal opened by this quote character.
    Quoted(char),
    /// A raw string literal such as `r"(x)"`.
    RawString,
    /// The call head `p` in an assignment target such as `p(x) <- v`.
    /// Changing it to `q` would make R call `` `q<-`() `` instead of
    /// `` `p<-`() ``, even though only `p` is being renamed.
    ReplacementCall,
    /// An operator between percent signs, such as `%>%` in `x %>% f()`. A new
    /// name would need percent signs too, or the expression would have to
    /// become an ordinary call.
    InfixOperator,
}

/// Check whether `token` is the RHS name of an `RExtractExpression`.
/// Returns `(name, kind, operator_range, name_range)` on a match.
fn classify_member(token: &RSyntaxToken) -> Option<(String, MemberKind, TextRange, TextRange)> {
    // For `foo$bar`: token `bar` -> parent `RIdentifier` -> parent `RExtractExpression`.
    let selector_node = token.parent()?;
    let extract = RExtractExpression::cast(selector_node.parent()?)?;

    // Token is after the operator -> it's on the RHS, not LHS
    let op = extract.operator().ok()?;
    if token.text_trimmed_range().start() < op.text_trimmed_range().end() {
        return None;
    }

    let kind = match op.kind() {
        RSyntaxKind::DOLLAR => MemberKind::Dollar,
        RSyntaxKind::AT => MemberKind::At,
        _ => return None,
    };

    let right = extract.right().ok()?;
    let name = right.identifier_text()?;
    let range = right.syntax().text_trimmed_range();

    Some((name, kind, op.text_trimmed_range(), range))
}

/// Return `(package, name, visibility, range)` when `token` is either name
/// in a `pkg::sym` or `pkg:::sym` expression. The range covers the whole
/// expression without leading or trailing trivia, so callers can distinguish
/// it from a name inside a larger expression.
fn classify_namespace(
    token: &RSyntaxToken,
) -> Option<(String, String, NamespaceVisibility, TextRange)> {
    // `snap_to_name_token()` already moves a cursor inside `::` or `:::`
    // onto the right-hand name.
    let identifier = token.parent()?;
    let expr = RNamespaceExpression::cast(identifier.parent()?)?;

    let (package, name, visibility) = namespace_selectors(&expr)?;
    Some((
        package,
        name,
        visibility,
        expr.syntax().text_trimmed_range(),
    ))
}

/// Decode both selectors of `pkg::name` or `pkg:::name`, including quoted names.
pub fn namespace_selectors(
    expr: &RNamespaceExpression,
) -> Option<(String, String, NamespaceVisibility)> {
    let left = expr.left().ok()?;
    let package: String = left.identifier_text()?;

    let right = expr.right().ok()?;
    let name = right.identifier_text()?;

    let op = expr.operator().ok()?;
    let visibility = match op.text_trimmed() {
        "::" => NamespaceVisibility::Exported,
        ":::" => NamespaceVisibility::Internal,
        _ => return None,
    };

    Some((package, name, visibility))
}

/// The name token the cursor is on, if any
///
/// Requires that the cursor actually touch the name token. For example, with
/// `x @ <- 1` the cursor is in the trailing whitespace owned by `x`, so
/// [RSyntaxNode::token_at_offset()] reports `x`'s token as the owner. But the
/// cursor isn't actually touching `x`, so [is_name_token_touching_cursor()]
/// rejects it.
///
/// In ambiguous cases like `x@<-1` where a cursor sits between two tokens,
/// we prefer the name on either side (left wins if both are names), so we'd
/// snap to `x` here.
fn snap_to_name_token(root: &RSyntaxNode, offset: TextSize) -> Option<RSyntaxToken> {
    match root.token_at_offset(offset) {
        TokenAtOffset::None => None,
        TokenAtOffset::Single(token) => {
            if is_name_token_touching_cursor(&token, offset) {
                Some(token)
            } else if matches!(token.kind(), RSyntaxKind::COLON2 | RSyntaxKind::COLON3) {
                // Cursor is at one of these positions:
                // - `pkg:@:sym`
                // - `pkg:@::sym` or `pkg::@:sym`
                // - `pkg::@ sym` (in the whitespace)
                // We snap all of these to the `sym`
                token.next_token().filter(is_name_token)
            } else {
                None
            }
        },
        TokenAtOffset::Between(left, right) => {
            if is_name_token_touching_cursor(&left, offset) {
                Some(left)
            } else if is_name_token_touching_cursor(&right, offset) {
                Some(right)
            } else {
                None
            }
        },
    }
}

/// Whether `token` is the whole function node of a call, as `"f"` is in
/// `"f"()`.
fn is_call_function(token: &RSyntaxToken) -> bool {
    function_call(token).is_some()
}

/// Whether `token` is the whole function node of a call that is itself the
/// target of an assignment, as `p` is in `p(x) <- v`, `v -> p(x)` or
/// `x |> p() <- v`.
fn is_replacement_function(token: &RSyntaxToken) -> bool {
    let Some(call) = function_call(token) else {
        return false;
    };
    let target = call
        .syntax()
        .parent()
        .and_then(RBinaryExpression::cast)
        .filter(|pipe| piped_call(pipe).as_ref() == Some(&call))
        .map_or_else(|| call.syntax().clone(), RBinaryExpression::into_syntax);
    is_assignment_target(&target)
}

fn function_call(token: &RSyntaxToken) -> Option<RCall> {
    let node = token.parent()?;
    let call = RCall::cast(node.parent()?)?;
    (call.function().ok()?.syntax() == &node).then_some(call)
}

fn is_name_token(token: &RSyntaxToken) -> bool {
    // FIXME: Right now we're too liberal with strings. We should only match
    // them when they stand for an identifier, e.g. in the LHS of `<-` or in
    // function call position.
    matches!(
        token.kind(),
        RSyntaxKind::IDENT |
            RSyntaxKind::R_SINGLE_QUOTED_STRING_LITERAL |
            RSyntaxKind::R_DOUBLE_QUOTED_STRING_LITERAL |
            RSyntaxKind::R_RAW_STRING_LITERAL
    )
}

// `offset` must be in the inclusive range (`start <= offset <= end`) of
// `token`'s actual content, excluding trivia (whitespace!). In other words, the
// cursor must TOUCH the `token`!
fn is_name_token_touching_cursor(token: &RSyntaxToken, offset: TextSize) -> bool {
    is_name_token(token) && token.text_trimmed_range().contains_inclusive(offset)
}
