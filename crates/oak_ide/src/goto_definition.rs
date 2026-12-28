use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_semantic::SemanticModel;

use crate::NavigationTarget;

/// Resolve the name at `offset` in `file` and describe where to jump.
///
/// Each definition returned by [`SemanticModel::definition_targets_at()`]
/// with a source range becomes a [`NavigationTarget`] in its own file's
/// coordinates. A name defined on both arms of an `if`/`else` can have
/// several targets. A binding without a definition site has none.
///
/// A cursor resting on the trailing edge of an identifier still resolves. A
/// member name (`$`/`@` RHS) has no binding to jump to, so it yields nothing.
pub fn goto_definition(db: &dyn Db, file: File, offset: TextSize) -> Vec<NavigationTarget> {
    SemanticModel::new(db, file)
        .definition_targets_at(offset)
        .definitions
        .into_iter()
        .filter_map(|def| navigation_target(db, def))
        .collect()
}

fn navigation_target(db: &dyn Db, def: Definition) -> Option<NavigationTarget> {
    let range = def.name_range(db)?;
    Some(NavigationTarget {
        file: def.file(db),
        name: def.name(db).text(db).to_string(),
        full_range: range,
        focus_range: range,
    })
}
