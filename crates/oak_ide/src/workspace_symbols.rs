use biome_rowan::TextRange;
use oak_core::identifier::sym_quote_invalid;
use oak_db::workspace_root_files;
use oak_db::Db;
use oak_db::ExportedSymbolKind;
use oak_db::File;

/// A top-level definition site or comment section in a workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSymbol {
    pub file: File,
    /// The name to display. A defined name is backticked when
    /// `sym_quote_invalid()` considers it non-syntactic (`"my fun" <- ...`
    /// shows `` `my fun` ``).
    /// A section's title is shown as written. Queries match the unquoted
    /// name, so `my` matches `` `my fun` ``.
    pub name: String,
    pub kind: WorkspaceSymbolKind,
    /// The byte range of the defined name or the whole section comment.
    pub range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSymbolKind {
    Function,
    Variable,
    /// A comment heading such as `# Section ----`.
    Section,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceSymbolOptions {
    /// Also list top-level comment headings such as `# Section ----`. See
    /// [`File::top_level_sections()`].
    pub include_comment_sections: bool,
}

/// Searches exported definitions in workspace-root files. The characters of
/// `query` must appear in the name in order, ignoring ASCII case. An empty
/// query matches every symbol.
///
/// Results follow file order. Within each file, definitions come first in
/// definition order, then sections in source order.
///
/// A name with several live definitions (both arms of an `if`/`else`) yields
/// one symbol per definition. Loop variables and `source()` forwards are not
/// symbols. Orphan buffers (untitled buffers, files opened from outside the
/// workspace) and library files are not searched, because they belong to no
/// workspace root.
///
/// When [`WorkspaceSymbolOptions::include_comment_sections`] is enabled,
/// sections are matched by title under the same rules. A section and a
/// definition with the same name are both listed.
///
/// Results are unranked so clients can apply their own ranking.
pub fn workspace_symbols(
    db: &dyn Db,
    query: &str,
    options: WorkspaceSymbolOptions,
) -> Vec<WorkspaceSymbol> {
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
                name: sym_quote_invalid(&exported.name),
                kind,
                range: name_range,
            });
        }

        if !options.include_comment_sections {
            continue;
        }

        for section in file.top_level_sections(db) {
            if !matches_query(&section.title, query) {
                continue;
            }

            symbols.push(WorkspaceSymbol {
                file,
                name: section.title.clone(),
                kind: WorkspaceSymbolKind::Section,
                range: section.range,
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
