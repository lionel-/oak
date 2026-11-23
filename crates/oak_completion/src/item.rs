//! Building LSP completion items, and the data they carry for resolve.

use std::path::PathBuf;

use aether_lsp_utils::proto::PositionEncoding;
use aether_lsp_utils::proto::to_proto;
use anyhow::anyhow;
use biome_line_index::LineIndex;
use biome_rowan::TextRange;
use biome_rowan::TextSize;
use oak_db::Package;
use oak_db::RootKind;
use oak_db::SourceDb;
use oak_ide::FilePathItem;
use serde::Deserialize;
use serde::Serialize;
use tower_lsp_server::ls_types::Command;
use tower_lsp_server::ls_types::CompletionItem;
use tower_lsp_server::ls_types::CompletionItemKind;
use tower_lsp_server::ls_types::CompletionItemLabelDetails;
use tower_lsp_server::ls_types::CompletionTextEdit;
use tower_lsp_server::ls_types::Documentation;
use tower_lsp_server::ls_types::InsertTextFormat;
use tower_lsp_server::ls_types::MarkupContent;
use tower_lsp_server::ls_types::MarkupKind;
use tower_lsp_server::ls_types::TextEdit;

use crate::context::CursorFacts;
use crate::name_usage::ArgumentsStatus;
use crate::name_usage::Reference;
use crate::symbol::is_valid_symbol;
use crate::symbol::sym_quote;
use crate::symbol::sym_quote_invalid;

/// Serialized completion data decoded by [resolve_target()] to identify
/// documentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CompletionData {
    Directory {
        path: PathBuf,
    },
    File {
        path: PathBuf,
    },
    Function {
        name: String,
        package: Option<PackageBuild>,
    },
    Keyword {
        name: String,
    },
    /// A name of `package` not known to be a function, documented by its help
    /// topic `name`.
    NamespaceObject {
        name: String,
        package: Option<PackageBuild>,
    },
    Object {
        name: String,
    },
    Parameter {
        name: String,
        /// The callee's name, without its namespace.
        function: String,
        /// The package the callee comes from.
        package: Option<PackageBuild>,
    },
    RoxygenTag {
        tag: String,
    },
    ScopeVariable {
        name: String,
    },
    Snippet {
        text: String,
    },
}

/// The package build an item comes from, which keys the rendered help, so
/// that resolve documents the build the completion came from rather than
/// looking the name up again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageBuild {
    /// An installed package, identified as the help cache keys it: name,
    /// version and `Built`, plus the directory it is installed in.
    Installed {
        directory: String,
        name: String,
        version: Option<String>,
        built: Option<String>,
    },
    /// A workspace package, whose help comes from its `man/` directory.
    Workspace { directory: String, name: String },
}

impl PackageBuild {
    /// Returns `None` when no live root holds the package or its
    /// `DESCRIPTION` path has no filesystem directory.
    pub fn of(db: &dyn SourceDb, package: Package) -> Option<PackageBuild> {
        let kind = db.root_by_package(package)?.kind(db);
        let directory = package
            .description_path(db)
            .as_path()?
            .parent()?
            .to_string();
        let name = package.name(db).clone();

        Some(match kind {
            RootKind::Library => PackageBuild::Installed {
                directory,
                name,
                version: package.version(db).clone(),
                built: package.built(db).clone(),
            },
            RootKind::Workspace => PackageBuild::Workspace { directory, name },
        })
    }
}

/// A documentation request decoded from [CompletionData] without reading
/// the database.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveTarget {
    Function {
        name: String,
        package: Option<PackageBuild>,
    },
    Parameter {
        name: String,
        function: String,
        package: Option<PackageBuild>,
    },
    /// A package help topic, without requiring function usage information.
    Topic { name: String, package: PackageBuild },
}

/// What resolving `item` needs, or `None` when its kind has no documentation
/// to add.
pub fn resolve_target(item: &CompletionItem) -> anyhow::Result<Option<ResolveTarget>> {
    let Some(data) = item.data.clone() else {
        return Err(anyhow!(
            "Completion '{label}' has no associated data",
            label = item.label
        ));
    };

    let data: CompletionData = serde_json::from_value(data)
        .map_err(|err| anyhow!("Completion `data` can't be deserialized: {err:?}."))?;

    let target = match data {
        CompletionData::Function { name, package } => ResolveTarget::Function { name, package },
        CompletionData::Parameter {
            name,
            function,
            package,
        } => ResolveTarget::Parameter {
            name,
            function,
            package,
        },
        CompletionData::NamespaceObject {
            name,
            package: Some(package),
        } => ResolveTarget::Topic { name, package },
        CompletionData::NamespaceObject { package: None, .. } |
        CompletionData::Directory { .. } |
        CompletionData::File { .. } |
        CompletionData::Keyword { .. } |
        CompletionData::Object { .. } |
        CompletionData::RoxygenTag { .. } |
        CompletionData::ScopeVariable { .. } |
        CompletionData::Snippet { .. } => return Ok(None),
    };

    Ok(Some(target))
}

/// Builds the items of one request. Edits are converted to LSP ranges in the
/// request file with the client's position encoding.
pub(crate) struct ItemBuilder<'a> {
    pub(crate) cursor: &'a CursorFacts,
    line_index: &'a LineIndex,
    encoding: PositionEncoding,
}

impl<'a> ItemBuilder<'a> {
    pub(crate) fn new(
        cursor: &'a CursorFacts,
        line_index: &'a LineIndex,
        encoding: PositionEncoding,
    ) -> Self {
        Self {
            cursor,
            line_index,
            encoding,
        }
    }

    pub(crate) fn file_path(&self, entry: FilePathItem) -> anyhow::Result<CompletionItem> {
        if entry.is_dir {
            self.directory(entry)
        } else {
            completion_item_kind(
                entry.name,
                CompletionData::File { path: entry.path },
                CompletionItemKind::FILE,
            )
        }
    }

    fn directory(&self, entry: FilePathItem) -> anyhow::Result<CompletionItem> {
        let mut name = entry.name;
        name.push('/');

        let mut item = completion_item_kind(
            name,
            CompletionData::Directory { path: entry.path },
            CompletionItemKind::FOLDER,
        )?;
        item.command = Some(trigger_suggest());

        Ok(item)
    }

    /// Builds a function item from the cursor's [crate::NameUsage]. New calls
    /// insert `name($0)` with parameter hints, while value references insert
    /// plain `name`. Existing names or calls use a text edit. `package` is
    /// shown after the label, and `data` determines the resolve target.
    pub(crate) fn function(
        &self,
        name: &str,
        package: Option<&str>,
        data: CompletionData,
    ) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(name, data, CompletionItemKind::FUNCTION)?;
        item.label_details = Some(item_details(package));

        let usage = &self.cursor.name;
        let insert_text = sym_quote_invalid(name);

        // Accepting an exact existing name must not insert a second copy.
        let item_is_an_edit = usage.completes_existing_name(name);
        if item_is_an_edit {
            item.preselect = Some(true);
        }

        if usage.arguments == ArgumentsStatus::Absent {
            if item_is_an_edit {
                // In `dplyr::|across` or `debug(dplyr::|across)`, consume the
                // existing name without adding an argument list.
                item.text_edit = Some(self.edit(usage.range, insert_text)?);
                return Ok(item);
            }

            match usage.reference {
                Reference::Call => {
                    item.insert_text_format = Some(InsertTextFormat::SNIPPET);
                    item.insert_text = Some(format!("{insert_text}($0)"));
                    item.command = Some(trigger_parameter_hints());
                },
                Reference::Value => {
                    item.insert_text_format = Some(InsertTextFormat::PLAIN_TEXT);
                    item.insert_text = Some(insert_text);
                },
            }
            return Ok(item);
        }

        // Replacing the name of an existing call, as after backspacing
        // `some_|()` or adding `pkg::` in `pkg::|fcn()`. The edit covers the
        // `(` too, which moves the cursor inside the parentheses. Assumes the
        // `(` follows the name directly, which is wrong for `foo (x)`.
        if usage.reference == Reference::Call {
            let range = TextRange::new(usage.range.start(), usage.range.end() + TextSize::from(1));
            item.text_edit = Some(self.edit(range, format!("{insert_text}("))?);
            if usage.arguments == ArgumentsStatus::Empty {
                item.command = Some(trigger_parameter_hints());
            }
            return Ok(item);
        }

        item.insert_text_format = Some(InsertTextFormat::PLAIN_TEXT);
        item.insert_text = Some(insert_text);
        Ok(item)
    }

    /// A name of `package` whose function kind is unknown, documented by its
    /// help topic, which also covers non-function objects and help pages
    /// without a Usage section.
    pub(crate) fn namespace_object(
        &self,
        name: &str,
        package: &str,
        build: Option<PackageBuild>,
    ) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(
            name,
            CompletionData::NamespaceObject {
                name: name.to_string(),
                package: build,
            },
            CompletionItemKind::STRUCT,
        )?;
        item.label_details = Some(item_details(Some(package)));

        let insert_text = sym_quote_invalid(name);

        // Avoid inserting a second copy of an existing name. Unlike a known
        // function, an unknown kind must not add parentheses.
        if self.cursor.name.completes_existing_name(name) {
            item.preselect = Some(true);
            item.text_edit = Some(self.edit(self.cursor.name.range, insert_text)?);
            return Ok(item);
        }

        if !is_valid_symbol(name) {
            item.insert_text = Some(insert_text);
        }

        Ok(item)
    }

    /// A non-function name bound in this file or a file loaded with it.
    pub(crate) fn scope_variable(
        &self,
        name: &str,
        documentation: Option<String>,
    ) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(
            name,
            CompletionData::ScopeVariable {
                name: name.to_string(),
            },
            CompletionItemKind::VARIABLE,
        )?;
        item.detail = Some(name.to_string());
        item.documentation = documentation.map(markdown);
        if !is_valid_symbol(name) {
            item.insert_text = Some(sym_quote(name));
        }
        Ok(item)
    }

    /// A non-function name from a workspace file outside the file's reach.
    pub(crate) fn variable(&self, name: &str) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(
            name,
            CompletionData::Object {
                name: name.to_string(),
            },
            CompletionItemKind::VALUE,
        )?;
        if !is_valid_symbol(name) {
            item.insert_text = Some(sym_quote(name));
        }
        Ok(item)
    }

    /// The formal `parameter` of `function`, inserted as `parameter = `. The
    /// `...` item has an empty edit at the cursor instead, which shows its
    /// documentation without inserting text.
    pub(crate) fn parameter(
        &self,
        parameter: &str,
        function: &str,
        package: Option<PackageBuild>,
    ) -> anyhow::Result<CompletionItem> {
        let data = CompletionData::Parameter {
            name: parameter.to_string(),
            function: function.to_string(),
            package,
        };

        if parameter == "..." {
            let mut item = completion_item_kind(parameter, data, CompletionItemKind::FIELD)?;
            // Positron treats empty `insert_text` as `None`. An empty edit
            // lets the user select `...` without inserting its label.
            let empty = TextRange::empty(self.cursor.offset);
            item.text_edit = Some(self.edit(empty, String::new())?);
            return Ok(item);
        }

        let parameter = sym_quote_invalid(parameter);
        let label = format!("{parameter} = ");

        let mut item = completion_item_kind(&label, data, CompletionItemKind::FIELD)?;
        item.insert_text = Some(label);
        item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        item.filter_text = Some(parameter);

        Ok(item)
    }

    pub(crate) fn keyword(&self, keyword: &str) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(
            keyword,
            CompletionData::Keyword {
                name: keyword.to_string(),
            },
            CompletionItemKind::KEYWORD,
        )?;
        item.label_details = Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("[keyword]".to_string()),
        });
        Ok(item)
    }

    pub(crate) fn keyword_snippet(
        &self,
        label: &str,
        snippet: &str,
        description: &str,
    ) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item_kind(
            label,
            CompletionData::Snippet {
                text: snippet.to_string(),
            },
            CompletionItemKind::SNIPPET,
        )?;

        item.documentation = Some(markdown(["```r", snippet, "```"].join("\n")));
        item.insert_text = Some(snippet.to_string());
        item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        item.label_details = Some(CompletionItemLabelDetails {
            detail: None,
            description: Some(description.to_string()),
        });

        Ok(item)
    }

    /// The tag `name`, with `template` inserted after it as a snippet.
    /// `template` already has `#' ` after each of its newlines.
    pub(crate) fn roxygen_tag(
        &self,
        name: &str,
        template: Option<&str>,
        description: Option<&str>,
    ) -> anyhow::Result<CompletionItem> {
        let mut item = completion_item(name, CompletionData::RoxygenTag {
            tag: name.to_string(),
        })?;

        match template {
            Some(template) => {
                item.insert_text_format = Some(InsertTextFormat::SNIPPET);
                item.insert_text = Some(format!("{name}{template}"));
            },
            None => item.insert_text = Some(name.to_string()),
        }

        item.detail = Some(format!("roxygen @{name} (R)"));
        item.documentation = description.map(|description| markdown(description.to_string()));

        Ok(item)
    }

    fn edit(&self, range: TextRange, new_text: String) -> anyhow::Result<CompletionTextEdit> {
        let range = to_proto::range(range, self.line_index, self.encoding)?;
        Ok(CompletionTextEdit::Edit(TextEdit { range, new_text }))
    }
}

fn completion_item(
    label: impl Into<String>,
    data: CompletionData,
) -> anyhow::Result<CompletionItem> {
    Ok(CompletionItem {
        label: label.into(),
        data: Some(serde_json::to_value(data)?),
        ..Default::default()
    })
}

fn completion_item_kind(
    label: impl Into<String>,
    data: CompletionData,
    kind: CompletionItemKind,
) -> anyhow::Result<CompletionItem> {
    let mut item = completion_item(label, data)?;
    item.kind = Some(kind);
    Ok(item)
}

fn item_details(package: Option<&str>) -> CompletionItemLabelDetails {
    CompletionItemLabelDetails {
        detail: None,
        description: package.map(|package| format!("{{{package}}}")),
    }
}

pub(crate) fn markdown(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    })
}

fn trigger_suggest() -> Command {
    Command {
        title: "Trigger Suggest".to_string(),
        command: "editor.action.triggerSuggest".to_string(),
        ..Default::default()
    }
}

fn trigger_parameter_hints() -> Command {
    Command {
        title: "Trigger Parameter Hints".to_string(),
        command: "editor.action.triggerParameterHints".to_string(),
        ..Default::default()
    }
}
