use std::collections::HashMap;

use aether_lsp_utils::proto::to_proto;
use aether_path::FilePath;
use biome_text_size::TextRange;
use legacy_ide::diagnostics::includes_oak_diagnostics;
use oak_ide::full_argument_name_edits;
use tower_lsp_server::ls_types::CodeAction;
use tower_lsp_server::ls_types::CodeActionContext;
use tower_lsp_server::ls_types::CodeActionKind;
use tower_lsp_server::ls_types::CodeActionOrCommand;
use tower_lsp_server::ls_types::DocumentChanges;
use tower_lsp_server::ls_types::OneOf;
use tower_lsp_server::ls_types::OptionalVersionedTextDocumentIdentifier;
use tower_lsp_server::ls_types::TextDocumentEdit;
use tower_lsp_server::ls_types::TextEdit;
use tower_lsp_server::ls_types::WorkspaceEdit;

use crate::analysis::is_console_input;
use crate::capabilities::Capabilities;
use crate::open_file::OpenFile;
use crate::state::WorldState;

/// Whether the client accepts code action literals and the request allows
/// quick fixes. The request's `only` filter matters, but the client's
/// `valueSet` doesn't. LSP requires clients to handle unlisted kinds.
pub(crate) fn accepts_quick_fixes(
    context: &CodeActionContext,
    capabilities: &Capabilities,
) -> bool {
    let is_requested = context.only.as_ref().is_none_or(|kinds| {
        kinds.contains(&CodeActionKind::QUICKFIX) || kinds.contains(&CodeActionKind::EMPTY)
    });
    is_requested && capabilities.code_action_literal_support()
}

/// Quick fixes for abbreviated argument names touching `range`. Skip documents
/// where Oak suppresses the warning.
///
/// Check the open document rather than the diagnostics in the request.
/// The client may have edited the document since it received them.
pub(crate) fn quick_fixes(
    state: &WorldState,
    path: &FilePath,
    open_file: &OpenFile,
    range: TextRange,
    capabilities: &Capabilities,
) -> anyhow::Result<Vec<CodeActionOrCommand>> {
    let db = state.db();
    let file = open_file.file();
    if is_console_input(path) || !includes_oak_diagnostics(db, file, &state.config.diagnostics) {
        return Ok(Vec::new());
    }

    let line_index = file.line_index(db);
    let edits = full_argument_name_edits(db, file, range).into_iter();
    edits
        .map(|edit| {
            let range = to_proto::range(edit.range, line_index, state.config.position_encoding)?;
            let text_edit = TextEdit::new(range, edit.new_text);
            Ok(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Use the full argument name `{}`", edit.full_name),
                kind: Some(CodeActionKind::QUICKFIX),
                edit: Some(workspace_edit(open_file, text_edit, capabilities)),
                ..Default::default()
            }))
        })
        .collect()
}

/// When the client supports `documentChanges`, include the document version
/// if known so the client can reject a stale edit.
fn workspace_edit(
    open_file: &OpenFile,
    edit: TextEdit,
    capabilities: &Capabilities,
) -> WorkspaceEdit {
    let uri = open_file.wire_uri().clone();
    if !capabilities.workspace_edit_document_changes() {
        return WorkspaceEdit {
            changes: Some(HashMap::from([(uri, vec![edit])])),
            ..Default::default()
        };
    }
    let edit = TextDocumentEdit {
        text_document: OptionalVersionedTextDocumentIdentifier {
            uri,
            version: open_file.version(),
        },
        edits: vec![OneOf::Left(edit)],
    };
    WorkspaceEdit {
        document_changes: Some(DocumentChanges::Edits(vec![edit])),
        ..Default::default()
    }
}
