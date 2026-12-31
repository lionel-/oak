use std::collections::HashMap;

use biome_rowan::TextRange;
use oak_core::identifier::RName;
use oak_db::connected_deferred_reload;
use oak_db::workspace_analysis_limit;
use oak_db::Db;
use oak_db::File;
use oak_db::NameSpelling;
use oak_semantic::ExpandableArgumentName;
use oak_semantic::SemanticModel;

use crate::rename::may_forward_caller_arguments;
use crate::rename::render;
use crate::FileRange;

/// An edit that writes a parameter's full name in place of an abbreviation,
/// such as `width` for `w` in `h(w = 10)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullArgumentNameEdit {
    /// The written name, including quotes or backticks.
    pub range: TextRange,
    /// The replacement text. String literals keep their quote character.
    /// Identifiers get backticks if the full name needs them or has a
    /// non-ASCII character.
    pub new_text: String,
    /// The name of the parameter, without quotes or escapes.
    pub full_name: String,
}

/// Edits that expand abbreviated argument names touching `range`, in source
/// order. A cursor at either end of a name counts. Apply one edit at a time
/// and request the others again after each edit.
///
/// [`SemanticModel::expandable_argument_names()`] excludes changes to
/// argument matching. Oak also withholds an edit in these cases.
///
/// - Oak recognizes that the function with the parameter may pass its
///   caller's arguments to a method. For example, given
///   `h <- function(x, width) UseMethod("h")` and
///   `h.default <- function(x, wide = 0, ...) wide`, `h(1, w = 2)` returns 2
///   but `h(1, width = 2)` returns 0. Oak misses some forms of dispatch.
///
/// - Oak finds that one evaluation captures the enclosing argument as code
///   and another evaluates it. Editing the name changes the captured code too.
///
/// - The name is inside an operand of `~`. Expanding `w` in
///   `fit <- lm(y ~ h(w = x))` can change the coefficient's name, so
///   `coef(fit)["h(w = x)"]` returns `NA`. Oak also withholds the edit
///   when the formula represents a function rather than a model.
///
/// - Oak can't rewrite the name in place, as with a raw string.
///
/// - Any workspace file has an analysis limit. Oak may then have missed another
///   definition of the function.
///
/// - Oak skipped a reload in `file` or in a file connected to it by
///   `source()` calls (see [`connected_deferred_reload()`]). The reload
///   can redefine the function. Oak still warns, even though the warning
///   can be wrong.
pub fn full_argument_name_edits(
    db: &dyn Db,
    file: File,
    range: TextRange,
) -> Vec<FullArgumentNameEdit> {
    let matches = SemanticModel::new(db, file).expandable_argument_names(range);
    // Several calls can reach the same function. Check it for dispatch
    // only once per request.
    let mut forwards = HashMap::new();
    let mut may_forward = |function| {
        *forwards
            .entry(function)
            .or_insert_with(|| may_forward_caller_arguments(db, function))
    };
    let edits: Vec<_> = matches
        .iter()
        .filter_map(|matched| {
            let edit = full_name_edit(db, file, matched)?;
            (!may_forward(matched.function)).then_some(edit)
        })
        .collect();
    // Avoid indexing the whole workspace when there are no edits to offer.
    if edits.is_empty() ||
        workspace_analysis_limit(db).is_some() ||
        connected_deferred_reload(db, file).is_some()
    {
        return Vec::new();
    }
    edits
}

fn full_name_edit(
    db: &dyn Db,
    file: File,
    matched: &ExpandableArgumentName,
) -> Option<FullArgumentNameEdit> {
    if matched.is_in_formula {
        return None;
    }
    let range = matched.range;
    let delimiter = match file.name_spelling_at(db, range)? {
        // R can reject a bare name that Rust's `is_alphabetic()` accepts.
        // Which non-ASCII characters R accepts depends on the platform.
        NameSpelling::Identifier => (!matched.parameter.is_ascii()).then_some('`'),
        NameSpelling::Quoted(delimiter) => Some(delimiter),
        NameSpelling::RawString | NameSpelling::ReplacementCall | NameSpelling::InfixOperator => {
            return None
        },
    };
    if file.overlaps_also_captured(db, range) {
        return None;
    }
    // Use backticks so `RName::parse()` accepts reserved words such as `if`.
    let name = RName::parse(&format!("`{}`", matched.parameter)).ok()?;
    Some(FullArgumentNameEdit {
        range,
        new_text: render(db, &FileRange { file, range }, delimiter, &name),
        full_name: name.semantic().to_string(),
    })
}
