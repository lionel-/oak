use aether_lsp_utils::proto::to_proto;
use oak_ide::WorkspaceSymbolKind;
use oak_ide::WorkspaceSymbolOptions;
use stdext::result::ResultExt;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::SymbolInformation;
use tower_lsp_server::ls_types::SymbolKind;
use tower_lsp_server::ls_types::WorkspaceSymbolParams;

use crate::state::WorldState;

pub(crate) fn workspace_symbols(
    params: WorkspaceSymbolParams,
    state: &WorldState,
) -> Vec<SymbolInformation> {
    let db = state.db();
    let encoding = state.config.position_encoding;
    let options = WorkspaceSymbolOptions {
        include_comment_sections: state.config.workspace_symbols.include_comment_sections,
    };

    // A range or URI conversion failure must not hide the other symbols.
    oak_ide::workspace_symbols(db, &params.query, options)
        .into_iter()
        .filter_map(|symbol| {
            let line_index = symbol.file.line_index(db);
            let range = to_proto::range(symbol.range, line_index, encoding).log_err()?;
            let uri = state.wire_uri(symbol.file).log_err()?;
            let kind = match symbol.kind {
                WorkspaceSymbolKind::Function => SymbolKind::FUNCTION,
                WorkspaceSymbolKind::Variable => SymbolKind::VARIABLE,
                // `SymbolKind` has no kind for headings; `STRING` marks them
                // as text rather than as code.
                WorkspaceSymbolKind::Section => SymbolKind::STRING,
            };

            // `SymbolInformation` has no `Default`, so constructing it
            // requires the deprecated field.
            #[allow(deprecated)]
            let information = SymbolInformation {
                name: symbol.name,
                kind,
                tags: None,
                deprecated: None,
                location: Location::new(uri, range),
                container_name: None,
            };
            Some(information)
        })
        .collect()
}
