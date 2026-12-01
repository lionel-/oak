use oak_db::Db;
use oak_db::File;
use tower_lsp_server::ls_types as lsp_types;

use crate::config::DocumentConfig;

/// An editor-managed buffer: the salsa `File` plus the editor and transport
/// state that should not cross into the analysis layer.
#[derive(Clone, Debug)]
pub struct OpenFile {
    file: File,
    version: Option<i32>,
    config: DocumentConfig,
    wire_uri: lsp_types::Uri,
}

impl OpenFile {
    pub(crate) fn new(file: File, version: Option<i32>, wire_uri: lsp_types::Uri) -> Self {
        Self {
            file,
            version,
            config: DocumentConfig::default(),
            wire_uri,
        }
    }

    pub fn file(&self) -> File {
        self.file
    }

    /// `OpenFile` forwards the salsa read query so a caller holding a buffer
    /// can ask for its text directly instead of reaching through `file()`.
    pub(crate) fn source_text<'db>(&self, db: &'db dyn Db) -> &'db String {
        self.file.source_text(db)
    }

    /// The version of the last `didOpen` or `didChange` the client sent for
    /// this buffer, which hosts compare with a request's document version to
    /// decline requests made against older text.
    pub fn version(&self) -> Option<i32> {
        self.version
    }

    /// The document's editor settings, pulled from the client per document and
    /// updated from the formatting options of on-type formatting requests.
    pub fn config(&self) -> &DocumentConfig {
        &self.config
    }

    /// The verbatim `Uri` the editor sent us, preserved so wire output
    /// replays it exactly. See [`crate::state::WorldState::wire_uri`].
    pub(crate) fn wire_uri(&self) -> &lsp_types::Uri {
        &self.wire_uri
    }

    pub(crate) fn set_version(&mut self, version: Option<i32>) {
        self.version = version;
    }
    pub(crate) fn config_mut(&mut self) -> &mut DocumentConfig {
        &mut self.config
    }
}
