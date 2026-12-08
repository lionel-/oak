use biome_rowan::TextRange;
use oak_db::Db;
use oak_db::File;
use oak_semantic::semantic_index::DefinitionKind;

use crate::SemanticModel;

/// The type of each binding and each use of `file`, one line each in source
/// order, as `line:column kind text: type` with a one-based line and column.
/// For snapshot tests and for agents inspecting what the type layer infers.
///
/// A binding is the bound name of a definition held by any scope of the file,
/// so a `source()` import, which has no name in the file, isn't listed. The
/// type is what [`SemanticModel::type_at()`] gives at the name's start, `-`
/// when it gives none.
///
/// A replacement write's root, `x` in `x[1] <- v`, is listed only as a use
/// because [`SemanticModel::type_at()`] gives the type read at that offset,
/// not the type bound by the replacement definition.
pub fn print_types(db: &dyn Db, file: File) -> String {
    let mut sites: Vec<(TextRange, &str)> = Vec::new();
    for scope in file.scopes(db) {
        sites.extend(
            scope
                .definitions(db)
                .into_iter()
                .filter(|definition| {
                    !matches!(definition.kind(db), DefinitionKind::Replacement { .. })
                })
                .filter_map(|definition| definition.name_range(db))
                .map(|range| (range, "binding")),
        );
        sites.extend(
            scope
                .use_sites(db)
                .iter()
                .map(|(_, use_site)| (use_site.range(), "use")),
        );
    }
    sites.sort_by_key(|(range, kind)| (range.start(), range.end(), *kind));
    sites.dedup();

    let source = file.source_text(db);
    let line_index = file.line_index(db);
    let model = SemanticModel::new(db, file);

    let mut out = String::new();
    for (range, kind) in sites {
        let position = match line_index.line_col(range.start()) {
            Some(position) => format!("{}:{}", position.line + 1, position.col + 1),
            None => "?".to_string(),
        };
        let text = &source[range];
        let ty = match model.type_at(range.start()) {
            Some(ty) => ty.display(db).to_string(),
            None => "-".to_string(),
        };
        out.push_str(&format!("{position} {kind} {text}: {ty}\n"));
    }
    out
}
