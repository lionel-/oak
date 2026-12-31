use aether_syntax::AnyRExpression;
use aether_syntax::RArgumentNameClause;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RParameters;
use biome_rowan::AstNode;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_db::Scope;

use crate::infer::indexed_head_type;
use crate::infer::infer_scope_types;
use crate::infer::qualified_type;
use crate::infer::ExpressionKey;
use crate::name_sites;
use crate::partial_arguments;
use crate::pipe_operator;
use crate::DefinitionTargets;
use crate::ExpandableArgumentName;
use crate::PartialArgumentMatch;
use crate::PipeOperator;
use crate::References;
use crate::RenameConflict;
use crate::RenameCursor;
use crate::Type;

/// Expression types and the sites related to a name, for IDE features, queried
/// by source offset. Inference regions, query selection and the choice of
/// lookups at a name are hidden from callers.
///
/// Definition, reference and rename queries snap `offset` to the name it
/// touches, so a cursor at the end of a name still asks about it.
pub struct SemanticModel<'db> {
    db: &'db dyn Db,
    file: File,
}

impl<'db> SemanticModel<'db> {
    pub fn new(db: &'db dyn Db, file: File) -> Self {
        Self { db, file }
    }

    /// The type of the innermost expression containing the token at
    /// `offset`, such as the identifier under the cursor. The bound name of
    /// an assignment has the type it binds. `None` when `offset` isn't on a
    /// token, is on an argument name such as `recursive` in
    /// `c(1, recursive = TRUE)`, is on parameter-list punctuation, is
    /// captured outside a hole, or no inferred expression contains it.
    ///
    /// Infers the whole scope containing `offset`.
    pub fn type_at(&self, offset: TextSize) -> Option<Type<'db>> {
        let root = self.file.syntax_tree(self.db);
        let token = root.token_at_offset(offset).right_biased()?;
        if !token.text_trimmed_range().contains(offset) {
            return None;
        }
        // An argument name is an identifier or string node but not an
        // expression of the call. Without this check, the call would supply
        // its type.
        let parent = token.parent()?;
        if parent
            .ancestors()
            .any(|ancestor| RArgumentNameClause::can_cast(ancestor.kind()))
        {
            return None;
        }

        let (scope, range) = self.file.analysis_scope_at(self.db, offset)?;
        let inference = infer_scope_types(self.db, scope);
        parent
            .ancestors()
            // A default can supply a type, but parameter punctuation must
            // not fall through to the type of the whole function.
            .take_while(|node| {
                !RParameters::can_cast(node.kind()) &&
                    range.contains_range(node.text_trimmed_range())
            })
            .filter_map(AnyRExpression::cast)
            .find_map(|expression| inference.expression_type(&ExpressionKey::new(&expression)))
    }

    /// The type of the function of `call`, a call of `scope` from
    /// [`File::analyzed_calls()`]. `Unknown` when the head didn't parse.
    ///
    /// A qualified head, or one that the index records as a use, needs only the
    /// lookup of its name. Any other head, as in `(f)(x)`, infers the whole
    /// scope.
    pub fn call_head_type(&self, scope: Scope<'db>, call: &RCall) -> Type<'db> {
        let Ok(function) = call.function() else {
            return Type::Unknown;
        };
        if let AnyRExpression::RNamespaceExpression(namespace) = &function {
            return qualified_type(self.db, self.file, namespace);
        }
        indexed_head_type(self.db, scope, &function)
            .or_else(|| {
                infer_scope_types(self.db, scope).expression_type(&ExpressionKey::new(&function))
            })
            .unwrap_or(Type::Unknown)
    }

    /// Whether Oak can identify magrittr's `%>%` and which installed packages
    /// the lookup consulted. Pass the link that [`PipeStage::operator()`]
    /// selects.
    ///
    /// Without an indexed use, as in quoted code, Oak can't identify the
    /// operator. See [`PipeOperator::is_magrittr`] for the lookup requirements.
    ///
    /// [`PipeStage::operator()`]: oak_index::magrittr::PipeStage::operator()
    pub fn pipe_operator(&self, pipe: &RBinaryExpression) -> PipeOperator {
        pipe_operator::pipe_operator(self.db, self.file, pipe)
    }

    /// The argument names in this file that abbreviate a parameter name, in
    /// source order. In `h <- function(width) width; h(w = 10)`, `w`
    /// abbreviates `width`.
    ///
    /// The call must identify exactly one source function, even if several
    /// candidates have the same parameter. For an argument passed through
    /// `...`, Oak follows at most one wrapper. Its whole body must be a call
    /// that passes `...` to one known source function.
    ///
    /// If a function reloads its own file, Oak can miss a redefinition
    /// and report a partial match where R finds an exact one (see
    /// [`oak_db::connected_deferred_reload()`]).
    ///
    /// Resolves each call from [`File::analyzed_calls()`] that has a named
    /// argument.
    pub fn partial_argument_matches(&self) -> Vec<PartialArgumentMatch<'db>> {
        partial_arguments::partial_argument_matches(self.db, self.file)
    }

    /// The names from [`Self::partial_argument_matches()`] that touch `range`
    /// and can be written in full without changing which parameter receives
    /// each argument. A cursor at either end of a name counts.
    ///
    /// For example, suppose `h()` has a parameter `width` and
    /// `relay <- function(..., width = 99) h(...)`. Oak excludes `w` in
    /// `relay(w = 10)` because `relay()` passes `w` to `h()` but keeps
    /// `width` for itself.
    ///
    /// Oak follows at most one wrapper. It checks argument matching, not
    /// what the receiving function does with the names. For example, it
    /// doesn't check how a method selected by `UseMethod()` matches them.
    ///
    /// Only calls with an argument name touching `range` start a lookup.
    pub fn expandable_argument_names(&self, range: TextRange) -> Vec<ExpandableArgumentName<'db>> {
        partial_arguments::expandable_argument_names(self.db, self.file, range)
    }

    /// The bindings to show for the name at `offset`. Empty when `offset`
    /// isn't on a name, is on a member such as `a` in `x$a`, or lookup reaches
    /// no definition site.
    pub fn definition_targets_at(&self, offset: TextSize) -> DefinitionTargets<'db> {
        name_sites::definition_targets(self.db, self.file, offset)
    }

    /// The definitions of the name at `offset` and the bare uses that share
    /// one of them. After `if (c) x <- 1 else x <- 2; x`, the references to
    /// the first `x` don't include the second. Qualified uses match by name
    /// and defining package. For members and qualified names without a
    /// definition site, see [`References::SameSpelling`].
    ///
    /// `None` when `offset` isn't on a name.
    ///
    /// Searches the workspace, its dependencies and the package of this file.
    /// If all definitions are local, searches only this file for bare uses.
    /// For a workspace parameter, also searches every workspace file for
    /// argument names that may select it. Skips bare uses in installed
    /// packages other than this file's.
    pub fn references_at(&self, offset: TextSize) -> Option<References<'db>> {
        name_sites::references(self.db, self.file, offset)
    }

    /// The variable at `offset`, as the start of a rename. `None` when `offset`
    /// isn't on a variable. An error when the variable's own bindings conflict
    /// with a rename.
    ///
    /// Checks the bindings at the cursor, tracing replacement writes to
    /// their origins. [`RenameCursor::expand()`] searches for linked uses.
    pub fn rename_cursor_at(
        &self,
        offset: TextSize,
    ) -> Result<Option<RenameCursor<'db>>, RenameConflict<'db>> {
        name_sites::rename_cursor(self.db, self.file, offset)
    }
}
