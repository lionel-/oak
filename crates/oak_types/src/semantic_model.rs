use aether_syntax::AnyRExpression;
use aether_syntax::RArgumentNameClause;
use aether_syntax::RParameters;
use biome_rowan::AstNode;
use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;

use crate::infer::infer_scope_types;
use crate::infer::ExpressionKey;
use crate::Type;

/// Expression types for IDE features, queried by source offset. Inference
/// regions and query selection are hidden from callers.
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
}
