use aether_syntax::AnyRExpression;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_index_vec::Idx;
use oak_semantic::semantic_index::ScopeId;
use oak_semantic::semantic_index::ScopeKind;

use crate::Db;
use crate::Definition;
use crate::File;

/// A lexical scope of a file, usable as a Salsa query key.
///
/// A [`ScopeId`] is local to one file's semantic index. Pairing it with the
/// file gives per-scope queries a database-wide key.
///
/// Identity is `(file, scope_id)`, not syntax identity. Scopes are numbered in
/// preorder, so inserting a scope can make an existing key refer to a
/// different scope.
#[salsa::tracked(debug)]
pub struct Scope<'db> {
    #[returns(copy)]
    pub file: File,
    #[returns(copy)]
    pub scope_id: ScopeId,
    /// The scope's syntax range, from
    /// [`oak_semantic::semantic_index::Scope::range()`]. Tracking the range
    /// separately keeps offset changes out of the entity's identity.
    #[tracked]
    #[returns(copy)]
    pub range: TextRange,
    /// From [`oak_semantic::semantic_index::Scope::kind()`]. A nested scope
    /// can share its parent's range, as the function scope in
    /// `local(function(x) x)` shares the `local()` scope's range, so the kind
    /// tells which syntax roots the scope.
    #[tracked]
    #[returns(copy)]
    pub kind: ScopeKind,
}

impl<'db> Scope<'db> {
    /// The holes of a captured argument that this scope analyzes, or
    /// `None` for an ordinary argument. Reads the semantic index and needs
    /// an argument from this file's current syntax tree.
    pub fn captured_holes(
        self,
        db: &'db dyn Db,
        argument: &AnyRExpression,
    ) -> Option<impl Iterator<Item = AnyRExpression>> {
        self.file(db)
            .semantic_index(db)
            .scope(self.scope_id(db))
            .captured_regions()
            .captured_holes(argument)
    }

    /// The [`Definition`] entities bound in this scope, in [`DefinitionId`]
    /// order. The binding scope can differ from the scope containing the
    /// syntax. For example, `x <<- 1` in a function binds in an enclosing scope.
    ///
    /// Reads the whole semantic index, so a tracked query calling this reruns
    /// after every edit of the file.
    ///
    /// [`DefinitionId`]: oak_semantic::semantic_index::DefinitionId
    pub fn definitions(self, db: &'db dyn Db) -> Vec<Definition<'db>> {
        let file = self.file(db);
        let scope_id = self.scope_id(db);
        file.semantic_index(db)
            .definitions(scope_id)
            .iter()
            .filter_map(|(def_id, _)| file.definition(db, scope_id, def_id))
            .collect()
    }

    /// The scopes whose parent is this scope, in [`ScopeId`] order.
    ///
    /// Reads the whole semantic index, so a tracked query calling this reruns
    /// after every edit of the file.
    pub fn child_scopes(self, db: &'db dyn Db) -> Vec<Scope<'db>> {
        let file = self.file(db);
        file.semantic_index(db)
            .child_scope_ids(self.scope_id(db))
            .filter_map(|scope_id| file.scope(db, scope_id))
            .collect()
    }
}

#[salsa::tracked]
impl<'db> File {
    /// Every scope of this file, indexed by [`ScopeId`]. The file scope comes
    /// first. All scope entities are created here so Salsa can track their
    /// identity across edits.
    #[salsa::tracked(returns(deref))]
    pub fn scopes(self, db: &'db dyn Db) -> Vec<Scope<'db>> {
        let index = self.semantic_index(db);
        index
            .scope_ids()
            .map(|scope_id| {
                let scope = index.scope(scope_id);
                Scope::new(db, self, scope_id, scope.range(), scope.kind())
            })
            .collect()
    }
}

impl<'db> File {
    /// The scope entity for `scope_id`, such as the scope of a
    /// [`Definition`]. `None` when the file has no such scope.
    pub fn scope(self, db: &'db dyn Db, scope_id: ScopeId) -> Option<Scope<'db>> {
        self.scopes(db).get(scope_id.index()).copied()
    }

    /// The innermost scope containing `offset`, for an offset on a token.
    ///
    /// Reads the whole semantic index, so a tracked query calling this reruns
    /// after every edit of the file.
    pub fn scope_at(self, db: &'db dyn Db, offset: TextSize) -> Scope<'db> {
        let (scope_id, _) = self.semantic_index(db).scope_at(offset);
        match self.scope(db, scope_id) {
            Some(scope) => scope,
            None => panic!("`scopes()` has an entity for every scope of the index"),
        }
    }

    /// The scope analyzing the token at `offset` and the range within which
    /// its ancestors may supply a type. Captured code outside a hole has none.
    /// Like [`Self::scope_at()`], this reads the index to locate the scope.
    pub fn analysis_scope_at(
        self,
        db: &'db dyn Db,
        offset: TextSize,
    ) -> Option<(Scope<'db>, TextRange)> {
        let (scope_id, scope) = self.semantic_index(db).scope_at(offset);
        let range = scope
            .captured_regions()
            .analysis_range_at(scope.range(), offset)?;
        Some((self.scope(db, scope_id)?, range))
    }

    /// Whether `range` overlaps an argument that one evaluation of a call
    /// in a known helper captures whole and another evaluates. The index
    /// analyzes the argument as evaluated, but editing it also changes the
    /// captured code. Reads the whole semantic index.
    pub fn overlaps_also_captured(self, db: &'db dyn Db, range: TextRange) -> bool {
        self.semantic_index(db).overlaps_also_captured(range)
    }
}
