use aether_syntax::RCall;
use biome_rowan::AstNode;

use crate::Db;
use crate::File;
use crate::FunctionId;
use crate::Scope;

impl<'db> File {
    /// The analyzed calls of this file that `keep` accepts, in source order,
    /// each with the scope that looks up its head. This leaves out a call in
    /// captured code, such as `f()` in `quote(f())`, but not one in a hole,
    /// such as `f()` in `bquote(.(f()))`.
    ///
    /// `keep` runs before the scope search, which walks the children of each
    /// enclosing scope until one contains the call.
    ///
    /// Nodes are request-local, as for [`File::syntax_tree()`].
    pub fn analyzed_calls(
        self,
        db: &'db dyn Db,
        keep: impl Fn(&RCall) -> bool,
    ) -> impl Iterator<Item = (Scope<'db>, RCall)> {
        self.parse(db)
            .syntax()
            .descendants()
            .filter_map(RCall::cast)
            .filter(move |call| keep(call))
            .filter_map(move |call| {
                let range = call.syntax().text_trimmed_range();
                let (scope, analyzed) = self.analysis_scope_at(db, range.start())?;
                // A hole that holds only the start of the call leaves the
                // rest captured.
                analyzed.contains_range(range).then_some((scope, call))
            })
    }
}

impl<'db> FunctionId<'db> {
    /// The calls from [`File::analyzed_calls()`] that run in this function's
    /// frame, including calls in parameter defaults. Calls inside `local()`
    /// or a nested function run in a different frame.
    ///
    /// Each call comes with the scope that looks up its head. For example,
    /// `f()` in `on.exit(f())` has a separate scope but runs in this
    /// function's frame.
    pub fn frame_calls(self, db: &'db dyn Db) -> impl Iterator<Item = (Scope<'db>, RCall)> {
        let file = self.file(db);
        let function = self.range(db);
        // Without the range filter, each invocation of `frame_calls()` would
        // look up the scope of every call in the file.
        let in_function =
            move |call: &RCall| function.contains_range(call.syntax().text_trimmed_range());
        file.analyzed_calls(db, in_function)
            .filter(move |(scope, _)| {
                let frame = file.semantic_index(db).frame_scope_id(scope.scope_id(db));
                frame == self.scope_id(db)
            })
    }
}
