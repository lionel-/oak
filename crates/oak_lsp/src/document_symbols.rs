use aether_lsp_utils::proto::to_proto;
use aether_lsp_utils::proto::PositionEncoding;
use biome_line_index::LineIndex;
use oak_ide::DocumentSymbol;
use oak_ide::DocumentSymbolKind;
use oak_ide::DocumentSymbolOptions;
use tower_lsp_server::ls_types as lsp_types;
use tower_lsp_server::ls_types::DocumentSymbolParams;
use tower_lsp_server::ls_types::DocumentSymbolResponse;
use tower_lsp_server::ls_types::Location;
use tower_lsp_server::ls_types::SymbolInformation;
use tower_lsp_server::ls_types::SymbolKind;
use tower_lsp_server::ls_types::Uri;

use crate::state::WorldState;
use crate::traits::url::UriExt;

/// The outline of the open document named by `params`, nested when
/// `hierarchical` is `true` and flat otherwise.
///
/// Fails if the URI cannot be converted to a document path, the document is
/// not open, or a range cannot be converted to the configured encoding.
pub(crate) fn document_symbols(
    params: &DocumentSymbolParams,
    state: &WorldState,
    hierarchical: bool,
) -> anyhow::Result<DocumentSymbolResponse> {
    let uri = &params.text_document.uri;
    let path = uri.to_document_path()?;
    let file = state.open_file(&path)?.file();

    let db = state.db();
    let options = DocumentSymbolOptions {
        include_assignments_in_blocks: state.config.symbols.include_assignments_in_blocks,
    };
    let symbols = oak_ide::document_symbols(db, file, options);

    let converter = Converter {
        line_index: file.line_index(db),
        encoding: state.config.position_encoding,
    };

    if hierarchical {
        let nested = symbols
            .into_iter()
            .map(|symbol| converter.nested(symbol))
            .collect::<anyhow::Result<_>>()?;
        Ok(DocumentSymbolResponse::Nested(nested))
    } else {
        let mut flat = Vec::new();
        for symbol in symbols {
            converter.flat(symbol, None, uri, &mut flat)?;
        }
        Ok(DocumentSymbolResponse::Flat(flat))
    }
}

struct Converter<'a> {
    line_index: &'a LineIndex,
    encoding: PositionEncoding,
}

impl Converter<'_> {
    fn nested(&self, symbol: DocumentSymbol) -> anyhow::Result<lsp_types::DocumentSymbol> {
        let range = to_proto::range(symbol.range, self.line_index, self.encoding)?;
        let selection_range = to_proto::range(symbol.name_range, self.line_index, self.encoding)?;
        let children = symbol
            .children
            .into_iter()
            .map(|child| self.nested(child))
            .collect::<anyhow::Result<_>>()?;

        // `DocumentSymbol` has no `Default`, so constructing it requires the
        // deprecated field.
        #[allow(deprecated)]
        let symbol = lsp_types::DocumentSymbol {
            name: symbol.name,
            detail: symbol.detail,
            kind: symbol_kind(symbol.kind),
            tags: None,
            deprecated: None,
            range,
            selection_range,
            children: Some(children),
        };
        Ok(symbol)
    }

    /// Appends `symbol` and its descendants in source order. Each entry names
    /// its parent as its container, since a flat list can't show nesting.
    fn flat(
        &self,
        symbol: DocumentSymbol,
        container_name: Option<&str>,
        uri: &Uri,
        out: &mut Vec<SymbolInformation>,
    ) -> anyhow::Result<()> {
        let range = to_proto::range(symbol.range, self.line_index, self.encoding)?;

        // `SymbolInformation` has no `Default`, so constructing it requires
        // the deprecated field.
        #[allow(deprecated)]
        out.push(SymbolInformation {
            name: symbol.name.clone(),
            kind: symbol_kind(symbol.kind),
            tags: None,
            deprecated: None,
            location: Location::new(uri.clone(), range),
            container_name: container_name.map(String::from),
        });

        for child in symbol.children {
            self.flat(child, Some(&symbol.name), uri, out)?;
        }
        Ok(())
    }
}

/// `SymbolKind` has no kind for tests or headings. Tests use
/// `SymbolKind::FUNCTION`, and `SymbolKind::STRING` marks headings as text
/// rather than code.
fn symbol_kind(kind: DocumentSymbolKind) -> SymbolKind {
    match kind {
        DocumentSymbolKind::Function => SymbolKind::FUNCTION,
        DocumentSymbolKind::Variable => SymbolKind::VARIABLE,
        DocumentSymbolKind::Method => SymbolKind::METHOD,
        DocumentSymbolKind::Test => SymbolKind::FUNCTION,
        DocumentSymbolKind::Section => SymbolKind::STRING,
    }
}
