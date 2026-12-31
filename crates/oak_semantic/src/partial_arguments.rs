//! Partial matches between argument names and parameter names.

use aether_syntax::AnyRArgumentName;
use aether_syntax::RBinaryExpression;
use aether_syntax::RCall;
use aether_syntax::RSyntaxKind;
use aether_syntax::RSyntaxNode;
use aether_syntax::RUnaryExpression;
use biome_rowan::AstNode;
use biome_rowan::AstSeparatedList;
use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::File;
use oak_db::FunctionId;
use oak_index::signature::is_uncertain_name;
use oak_index::signature::supplied_name;
use rustc_hash::FxHashMap;

use crate::forwarding::NameMatch;
use crate::CallLookup;
use crate::CallMatches;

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
    /// `None` if Oak finds no name for the function literal, can't tell how R
    /// reads the name, or finds another definition of the name in the same
    /// scope.
    pub function_name: Option<&'db str>,
}

/// An abbreviation that Oak can expand without changing which parameter
/// receives each argument in the calls it checks. See
/// [`SemanticModel::expandable_argument_names()`].
///
/// [`SemanticModel::expandable_argument_names()`]: crate::SemanticModel::expandable_argument_names
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandableArgumentName<'db> {
    /// The written name, including quotes or backticks.
    pub range: TextRange,
    pub parameter: &'db str,
    /// The function that has the parameter. If a wrapper forwards the
    /// argument, this is the function the wrapper calls.
    pub function: FunctionId<'db>,
    /// Whether the name occurs anywhere inside an operand of unary or
    /// binary `~`. Oak checks the syntax without resolving `~`, so `w`
    /// counts in `~ h(w = 1)` but not in `` `~`(h(w = 1)) ``.
    pub is_in_formula: bool,
}

/// See [`SemanticModel::partial_argument_matches()`].
///
/// [`SemanticModel::partial_argument_matches()`]: crate::SemanticModel::partial_argument_matches
pub(crate) fn partial_argument_matches(db: &dyn Db, file: File) -> Vec<PartialArgumentMatch<'_>> {
    let has_name = |call: &RCall| argument_names(call).next().is_some();
    let mut function_names = FunctionNames::new(db);
    matches_in_calls(db, file, has_name, |_, name, written| {
        Some(PartialArgumentMatch {
            range: written.syntax().text_trimmed_range(),
            argument: supplied_name(written),
            parameter: parameter_name(db, name)?,
            function: name.function,
            function_name: function_names.get(name.function),
        })
    })
}

/// See [`SemanticModel::expandable_argument_names()`].
///
/// [`SemanticModel::expandable_argument_names()`]: crate::SemanticModel::expandable_argument_names
pub(crate) fn expandable_argument_names(
    db: &dyn Db,
    file: File,
    range: TextRange,
) -> Vec<ExpandableArgumentName<'_>> {
    // A cursor at either end of the name counts. `intersect()` returns
    // `Some` even when the intersection is empty.
    let is_requested = |name: TextRange| name.intersect(range).is_some();
    let has_requested_name = |call: &RCall| {
        argument_names(call).any(|name| is_requested(name.syntax().text_trimmed_range()))
    };
    matches_in_calls(db, file, has_requested_name, |call, name, written| {
        let range = written.syntax().text_trimmed_range();
        if !is_requested(range) || !call.full_name_keeps_matches(name) {
            return None;
        }
        Some(ExpandableArgumentName {
            range,
            parameter: parameter_name(db, name)?,
            function: name.function,
            is_in_formula: is_in_formula(written.syntax()),
        })
    })
}

fn is_in_formula(node: &RSyntaxNode) -> bool {
    node.ancestors().any(|ancestor| {
        let operator = match ancestor.kind() {
            RSyntaxKind::R_BINARY_EXPRESSION => {
                RBinaryExpression::cast(ancestor).and_then(|binary| binary.operator().ok())
            },
            RSyntaxKind::R_UNARY_EXPRESSION => {
                RUnaryExpression::cast(ancestor).and_then(|unary| unary.operator().ok())
            },
            _ => None,
        };
        operator.is_some_and(|operator| operator.kind() == RSyntaxKind::TILDE)
    })
}

/// Let `map()` build each result so edits can skip the scan of the function's
/// file for its name. Only warnings need that name.
///
/// Apply `keep_call()` before looking up the call's scope or callee.
/// A request for one name can skip unrelated calls.
fn matches_in_calls<'db, T>(
    db: &'db dyn Db,
    file: File,
    keep_call: impl Fn(&RCall) -> bool,
    mut map: impl FnMut(&CallMatches<'db>, &NameMatch<'db>, &AnyRArgumentName) -> Option<T>,
) -> Vec<T> {
    let lookup = CallLookup::new(db);
    let mut matches = Vec::new();
    for (scope, call) in file.analyzed_calls(db, keep_call) {
        let Some(answer) = lookup.resolve_single(scope, &call) else {
            continue;
        };
        let Some(arguments) = answer.arguments() else {
            continue;
        };
        let partial = answer.proven_partial_names();
        matches.extend(partial.into_iter().filter_map(|name| {
            let argument = arguments.syntax(name.argument)?;
            let written = argument.name_clause()?.name().ok()?;
            let start = written.syntax().text_trimmed_range().start();
            Some((start, map(&answer, &name, &written)?))
        }));
    }
    // Match order can differ from source order. We visit the outer call
    // before nested calls and collect direct matches before forwarded ones.
    matches.sort_by_key(|(start, _)| *start);
    matches.into_iter().map(|(_, matched)| matched).collect()
}

fn parameter_name<'db>(db: &'db dyn Db, name: &NameMatch<'db>) -> Option<&'db str> {
    let formals = name.function.signature(db).formals();
    Some(formals.get(name.slot)?.name())
}

fn argument_names(call: &RCall) -> impl Iterator<Item = AnyRArgumentName> {
    let arguments = call.arguments().into_iter();
    arguments
        .flat_map(|arguments| arguments.items().iter().flatten())
        .filter_map(|argument| argument.name_clause()?.name().ok())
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

/// With several definitions in one scope, naming the function can mislead
/// the reader. After `h <- function(width) 1; k <- h; h <- function(x) 2`,
/// a warning about `k(w = 1)` would attribute `width` to the wrong `h()`.
fn names_in_file(db: &dyn Db, file: File) -> FxHashMap<FunctionId<'_>, &str> {
    let mut names = FxHashMap::default();
    for scope in file.scopes(db) {
        let definitions = scope.definitions(db);
        let mut counts: FxHashMap<&str, usize> = FxHashMap::default();
        for definition in &definitions {
            *counts.entry(definition.name(db).text(db)).or_default() += 1;
        }
        names.extend(definitions.iter().filter_map(|definition| {
            let name = definition.name(db).text(db).as_str();
            let function = definition.function(db)?;
            (counts.get(name) == Some(&1)).then_some((function, name))
        }));
    }
    names
}
