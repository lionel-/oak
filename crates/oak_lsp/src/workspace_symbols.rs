use aether_lsp_utils::proto::to_proto;
use oak_ide::WorkspaceSymbolKind;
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

    // A range or URI conversion failure must not hide the other symbols.
    oak_ide::workspace_symbols(db, &params.query)
        .into_iter()
        .filter_map(|symbol| {
            let line_index = symbol.file.line_index(db);
            let range = to_proto::range(symbol.name_range, line_index, encoding).log_err()?;
            let uri = state.wire_uri(symbol.file).log_err()?;
            let kind = match symbol.kind {
                WorkspaceSymbolKind::Function => SymbolKind::FUNCTION,
                WorkspaceSymbolKind::Variable => SymbolKind::VARIABLE,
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
