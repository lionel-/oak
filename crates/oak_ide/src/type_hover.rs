use biome_rowan::TextSize;
use oak_db::Db;
use oak_db::File;
use oak_semantic::SemanticModel;
use oak_semantic::Type;

/// The inferred type of the innermost expression at `offset`, displayed as
/// text, such as `"helpers.R"` or `character[?]`. `None` when no expression
/// at `offset` has a type, or its type is `Unknown`, which would tell the
/// reader nothing. A union such as `"a" | Unknown` is shown because it
/// retains known alternatives.
pub fn type_hover(db: &dyn Db, file: File, offset: TextSize) -> Option<String> {
    let ty = SemanticModel::new(db, file).type_at(offset)?;
    if matches!(ty, Type::Unknown) {
        return None;
    }
    Some(ty.display(db).to_string())
}
