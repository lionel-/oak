//! Per-scope views that isolate callers from unrelated semantic-index changes.
//!
//! [`crate::File::semantic_index()`] changes after every edit of the file.
//! These queries compare one scope's tables, so an unchanged table does not
//! invalidate its callers. Other dependencies can still invalidate a caller.
//! The `oak_tidy::index_callers()` snapshot lists non-test callers outside
//! `oak_db`.

use std::sync::Arc;

use oak_index::semantic_index::SymbolTable;
use oak_index::semantic_index::Use;
use oak_index::semantic_index::UseId;
use oak_index::use_def_map::UseDefMap;
use oak_index_vec::IndexVec;

use crate::scope::Scope;
use crate::Db;

#[salsa::tracked]
impl<'db> Scope<'db> {
    /// The symbols named in this scope.
    #[salsa::tracked(returns(deref))]
    pub fn symbol_table(self, db: &'db dyn Db) -> Arc<SymbolTable> {
        let index = self.file(db).semantic_index(db);
        Arc::clone(index.symbols(self.scope_id(db)))
    }

    /// The definitions reaching each use of this scope, within this scope.
    #[salsa::tracked(returns(deref))]
    pub fn use_def_map(self, db: &'db dyn Db) -> Arc<UseDefMap> {
        let index = self.file(db).semantic_index(db);
        Arc::clone(index.use_def_map(self.scope_id(db)))
    }

    /// The uses of this scope, with their symbols and ranges, in the order of the
    /// index walk. This can differ from source order: in `a |> f(b, x = _)`, the
    /// walk visits `f`, `b` and then `a`. Sort by range for source order.
    #[salsa::tracked(returns(deref))]
    pub fn use_sites(self, db: &'db dyn Db) -> Arc<IndexVec<UseId, Use>> {
        let index = self.file(db).semantic_index(db);
        Arc::clone(index.uses(self.scope_id(db)))
    }
}
