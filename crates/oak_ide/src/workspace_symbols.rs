use biome_rowan::TextRange;
use oak_db::workspace_root_files;
use oak_db::Db;
use oak_db::ExportedSymbolKind;
use oak_db::File;

/// One definition site of a top-level name in a workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSymbol {
    pub file: File,
    pub name: String,
    pub kind: WorkspaceSymbolKind,
    pub name_range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSymbolKind {
    Function,
    Variable,
}

/// Searches exported definitions in workspace-root files. The characters of
/// `query` must appear in the name in order, ignoring ASCII case. An empty
/// query matches every symbol.
///
/// Results follow file order, then definition order within each file.
///
/// A name with several live definitions (both arms of an `if`/`else`) yields
/// one symbol per definition. Loop variables and `source()` forwards are not
/// symbols. Orphan buffers (untitled buffers, files opened from outside the
/// workspace) and library files are not searched, because they belong to no
/// workspace root.
///
/// Results are unranked so clients can apply their own ranking.
pub fn workspace_symbols(db: &dyn Db, query: &str) -> Vec<WorkspaceSymbol> {
    let mut symbols = Vec::new();

    for &file in workspace_root_files(db) {
        for exported in file.exports_classified(db) {
            let (kind, name_range) = match exported.kind {
                ExportedSymbolKind::Function { name_range } => {
                    (WorkspaceSymbolKind::Function, name_range)
                },
                ExportedSymbolKind::Variable { name_range } => {
                    (WorkspaceSymbolKind::Variable, name_range)
                },
                ExportedSymbolKind::LoopVariable { .. } | ExportedSymbolKind::Import { .. } => {
                    continue
                },
            };

            if !matches_query(&exported.name, query) {
                continue;
            }

            symbols.push(WorkspaceSymbol {
                file,
                name: exported.name.clone(),
                kind,
                name_range,
            });
        }
    }

    symbols
}

fn matches_query(name: &str, query: &str) -> bool {
    let mut name_chars = name.chars();
    query
        .chars()
        .all(|query_char| name_chars.any(|name_char| name_char.eq_ignore_ascii_case(&query_char)))
}
