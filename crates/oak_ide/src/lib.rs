mod argument_values;
mod call_site;
mod callee_description;
mod document_symbols;
mod documentation_target;
mod file_path_completions;
mod find_references;
mod full_argument_names;
mod goto_definition;
mod help_topic;
mod name_resolution;
mod namespace_completions;
mod pipe_stage;
mod rename;
mod signature_help;
mod type_hover;
mod workspace_symbols;

pub use argument_values::argument_values;
pub use argument_values::ArgumentValues;
pub use argument_values::ValueSyntax;
use biome_rowan::TextRange;
pub use call_site::call_site;
pub use call_site::call_site_at;
pub use call_site::enclosing_call;
pub use call_site::ActiveFormal;
pub use call_site::ArgumentPosition;
pub use call_site::CallArgument;
pub use call_site::CallSite;
pub use call_site::PipePlacement;
pub use callee_description::callee_description;
pub use callee_description::callee_help;
pub use callee_description::CalleeDescription;
pub use callee_description::CalleeHelp;
pub use callee_description::CalleeLookup;
pub use callee_description::InsertionPreference;
pub use callee_description::ResolvedCall;
pub use document_symbols::document_symbols;
pub use document_symbols::DocumentSymbol;
pub use document_symbols::DocumentSymbolKind;
pub use document_symbols::DocumentSymbolOptions;
pub use documentation_target::documentation_target;
pub use documentation_target::environment_library_paths;
pub use documentation_target::namespace_documentation_target;
pub use documentation_target::package_documentation_target;
pub use documentation_target::visible_name_documentation;
pub use documentation_target::BindingOwner;
pub use documentation_target::DocumentationLookup;
pub use documentation_target::DocumentationTarget;
pub use documentation_target::DocumentingPackage;
pub use documentation_target::VisibleNameDocumentation;
pub use file_path_completions::file_path_completions;
pub use file_path_completions::FilePathItem;
pub use find_references::find_references;
pub use full_argument_names::full_argument_name_edits;
pub use full_argument_names::FullArgumentNameEdit;
pub use goto_definition::goto_definition;
pub use help_topic::help_topic_range;
pub use help_topic::static_hover;
pub use help_topic::CalleeTopic;
pub use help_topic::StaticHover;
pub use namespace_completions::namespace_completions;
pub use namespace_completions::NamespaceCompletions;
pub use namespace_completions::NamespaceItem;
use oak_db::File;
pub use oak_index::signature::Signature;
use oak_semantic::NameSite;
#[cfg(feature = "testing")]
pub use rename::parameter_rename_calls;
pub use rename::prepare_rename;
pub use rename::rename;
pub use signature_help::signature_label;
pub use signature_help::static_signature_help;
pub use signature_help::SignatureLabel;
pub use signature_help::SignatureParameter;
pub use signature_help::StaticSignatureHelp;
pub use type_hover::type_hover;
pub use workspace_symbols::workspace_symbols;
pub use workspace_symbols::WorkspaceSymbol;
pub use workspace_symbols::WorkspaceSymbolKind;
pub use workspace_symbols::WorkspaceSymbolOptions;

/// A span in the workspace: a file and a byte range within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRange {
    pub file: File,
    pub range: TextRange,
}

impl From<NameSite> for FileRange {
    fn from(NameSite { file, range }: NameSite) -> Self {
        Self { file, range }
    }
}

/// One edit produced by [`rename`]: a span to replace and the text to write.
///
/// When `w` in `h(w = 1)` abbreviates the parameter being renamed, the edit
/// replaces `w` with the full new name.
///
/// The text is already rendered in the site's own spelling, a bare identifier,
/// or a quoted string when the site writes the name in string form. So the LSP
/// layer only converts ranges and wires files, it makes no decision about how
/// the name should appear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameEdit {
    pub file: File,
    pub range: TextRange,
    pub new_text: String,
}

/// A location in source code that the editor can navigate to.
///
/// Shared result type for IDE features like goto-definition, hover,
/// etc., where the editor distinguishes the full extent of the binding
/// from the focus (the name selection). The LSP layer converts this into
/// `LocationLink`. For features without that distinction (find-refs,
/// document-highlight), use `FileRange` directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationTarget {
    pub file: File,
    pub name: String,
    pub full_range: TextRange,
    pub focus_range: TextRange,
}
