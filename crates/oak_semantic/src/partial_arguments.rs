//! Partial matches between argument names and parameter names.

use aether_syntax::RCall;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::File;
use oak_db::FunctionId;
use oak_index::signature::is_uncertain_name;
use oak_index::signature::supplied_name;
use oak_index::signature::MatchKind;
use rustc_hash::FxHashMap;

use crate::CallLookup;

/// An argument name that R matches to a longer parameter name, such as `w` in
/// `h(w = 10)` when `h()` has a parameter `width`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialArgumentMatch<'db> {
    /// The written name, including quotes or backticks.
    pub range: TextRange,
    /// The name R matches, such as `w` for `"\x77"`.
    pub argument: String,
    pub parameter: &'db str,
    /// The function that has the parameter. For a name that a wrapper
    /// forwards, this is the function that the wrapper calls.
    pub function: FunctionId<'db>,
    /// The name in the definition, not an alias used at the call. In
    /// `h <- function(width) width; g <- h; g(w = 1)`, this is `h`.
    /// `None` if Oak finds no name for the function literal or can't tell
    /// how R reads the name.
    pub function_name: Option<&'db str>,
}

/// See [`SemanticModel::partial_argument_matches()`].
///
/// [`SemanticModel::partial_argument_matches()`]: crate::SemanticModel::partial_argument_matches
pub(crate) fn partial_argument_matches(db: &dyn Db, file: File) -> Vec<PartialArgumentMatch<'_>> {
    let lookup = CallLookup::new(db);
    let mut function_names = FunctionNames::new(db);
    let mut matches = Vec::new();
    for (scope, call) in file.analyzed_calls(db, has_named_argument) {
        let answer = lookup.resolve(scope, &call);
        let Some(arguments) = answer.arguments() else {
            continue;
        };
        let partial = answer
            .proven_names()
            .into_iter()
            .filter(|name| name.kind == MatchKind::Partial);
        matches.extend(partial.filter_map(|name| {
            let written = arguments
                .syntax(name.argument)?
                .name_clause()?
                .name()
                .ok()?;
            let parameter = name.function.signature(db).formals().get(name.slot)?;
            Some(PartialArgumentMatch {
                range: written.syntax().text_trimmed_range(),
                argument: supplied_name(&written),
                parameter: parameter.name(),
                function: name.function,
                function_name: function_names.get(name.function),
            })
        }));
    }
    // Match order can differ from source order. We visit the outer call
    // before nested calls and collect direct matches before forwarded ones.
    matches.sort_by_key(|matched| matched.range.start());
    matches
}

fn has_named_argument(call: &RCall) -> bool {
    call.arguments().is_ok_and(|arguments| {
        let mut items = arguments.items().iter().flatten();
        items.any(|argument| argument.name_clause().is_some())
    })
}

/// Cache function names by file so several matches in the same file need
/// only one scan of its definitions.
struct FunctionNames<'db> {
    db: &'db dyn Db,
    files: FxHashMap<File, FxHashMap<FunctionId<'db>, &'db str>>,
}

impl<'db> FunctionNames<'db> {
    fn new(db: &'db dyn Db) -> Self {
        Self {
            db,
            files: FxHashMap::default(),
        }
    }

    fn get(&mut self, function: FunctionId<'db>) -> Option<&'db str> {
        let db = self.db;
        let file = function.file(db);
        let names = self
            .files
            .entry(file)
            .or_insert_with(|| names_in_file(db, file));
        let name = names.get(&function).copied()?;
        (!is_uncertain_name(name)).then_some(name)
    }
}

fn names_in_file(db: &dyn Db, file: File) -> FxHashMap<FunctionId<'_>, &str> {
    let scopes = file.scopes(db).iter();
    let definitions = scopes.flat_map(|scope| scope.definitions(db));
    definitions
        .filter_map(|definition| {
            let name = definition.name(db).text(db).as_str();
            Some((definition.function(db)?, name))
        })
        .collect()
}
