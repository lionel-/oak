//! Visible names and top-level workspace names outside the file's reach.

use std::collections::HashSet;

use oak_db::BindingKind;
use oak_db::Db;
use oak_db::Definition;
use oak_db::File;
use oak_db::Formal;
use oak_db::VisibleBinding;
use oak_db::VisibleNames;
use oak_db::workspace_files;
use stdext::result::ResultExt;
use tower_lsp_server::ls_types::CompletionItem;

use crate::answer::Candidates;
use crate::answer::Exactness;
use crate::answer::Fit;
use crate::answer::ItemDocumentation;
use crate::answer::NameShape;
use crate::answer::Origin;
use crate::answer::Reach;
use crate::answer::Relevance;
use crate::answer::Source;
use crate::documentation::visible_name_item_documentation;
use crate::item::CompletionData;
use crate::item::ItemBuilder;
use crate::item::markdown;
use crate::symbol::is_reserved_word;

/// Builds each visible name from its first binding in lookup order. Names
/// starting with `.` are excluded unless the typed name starts with `.`,
/// and reserved words are left to the keyword source. Package-help targets
/// follow [`visible_name_documentation()`]: a single package-export binding
/// that no higher-priority layer may bind unseen, or function definitions
/// that identify one package's namespace. A name a definition outside
/// package namespaces may bind keeps its item's documentation
/// ([`crate::ItemDocumentation::Undocumented`]).
pub(crate) fn add_visible(
    db: &dyn Db,
    file: File,
    visible: &VisibleNames,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    out.retry.packages_unsettled |= visible.incomplete;

    for entry in &visible.entries {
        let name = entry.name.text(db).as_str();
        if !is_offered(name, items) {
            continue;
        }
        let Some(binding) = entry.bindings.first() else {
            continue;
        };

        let (item, origin) = match binding {
            VisibleBinding::Definition {
                definition, kind, ..
            } => {
                let item = definition_item(db, file, name, *definition, *kind, items);
                (item, Origin::File)
            },
            VisibleBinding::PackageExport { package, kind } => {
                let package_name = package.name(db);
                let item = match kind {
                    BindingKind::Function => {
                        let data = CompletionData::Function {
                            name: name.to_string(),
                        };
                        items.function(name, Some(package_name), data)
                    },
                    BindingKind::Unknown => items.namespace_object(name, package_name),
                };
                (item, Origin::Package)
            },
        };
        let Some(item) = item.log_err() else {
            continue;
        };

        let relevance = Relevance {
            fit: Fit::General,
            exact: Exactness::of(name, items.cursor),
            reach: Reach::Visible,
            shape: NameShape::of(name),
            origin,
        };
        let documentation = visible_name_item_documentation(db, file, entry);
        out.push_with_documentation(Source::Names, relevance, item, documentation);
    }
}

fn definition_item(
    db: &dyn Db,
    file: File,
    name: &str,
    definition: Definition,
    kind: BindingKind,
    items: &ItemBuilder,
) -> anyhow::Result<CompletionItem> {
    let documentation = defined_at(db, file, definition);

    match kind {
        BindingKind::Function => {
            // Package-file functions can be resolved by name for parameter
            // hints even when a local binding has no package help target.
            let data = match definition.file(db).package(db) {
                Some(_) => CompletionData::Function {
                    name: name.to_string(),
                },
                None => CompletionData::ScopeVariable {
                    name: name.to_string(),
                },
            };

            let mut item = items.function(name, None, data)?;
            item.detail = definition
                .function(db)
                .and_then(|function| function.formals(db))
                .map(|formals| signature(name, &formals));
            item.documentation = documentation.map(markdown);
            Ok(item)
        },
        BindingKind::Unknown => items.scope_variable(name, documentation),
    }
}

/// Adds workspace names admitted by [Gate], excluding visible names and the
/// request file. Excluding the request file keeps its later top-level
/// bindings out of script completions. Marks the answer incomplete even
/// when no names pass the gate, so the editor asks again as the user types.
///
/// Every item is [`ItemDocumentation::Undocumented`] and keeps its "Defined
/// in" text: Oak knows the workspace definition that produced it, and a
/// session object of the same name may be unrelated, as when the file isn't
/// in the namespace of the package it sits in.
pub(crate) fn add_workspace(
    db: &dyn Db,
    file: File,
    visible: &VisibleNames,
    items: &ItemBuilder,
    out: &mut Candidates,
) {
    out.retry.narrowed_by_typed_text = true;

    let Some(gate) = Gate::new(items.cursor.typed_name()) else {
        return;
    };

    let visible: HashSet<&str> = visible
        .entries
        .iter()
        .map(|entry| entry.name.text(db).as_str())
        .collect();
    let mut seen: HashSet<String> = HashSet::new();

    for &other in workspace_files(db) {
        if other == file {
            continue;
        }

        for (name, kind) in other.bindings(db).iter() {
            if visible.contains(name) || seen.contains(name) {
                continue;
            }
            if !is_offered(name, items) || !gate.admits(name) {
                continue;
            }
            seen.insert(name.to_string());

            let item = match kind {
                BindingKind::Function => {
                    let data = match other.package(db) {
                        Some(_) => CompletionData::Function {
                            name: name.to_string(),
                        },
                        None => CompletionData::Object {
                            name: name.to_string(),
                        },
                    };
                    items.function(name, None, data).map(|mut item| {
                        item.documentation = Some(markdown(format!(
                            "Defined in `{}`.",
                            display_path(db, other)
                        )));
                        item
                    })
                },
                BindingKind::Unknown => items.variable(name),
            };
            let Some(item) = item.log_err() else {
                continue;
            };

            let relevance = Relevance {
                fit: Fit::General,
                exact: Exactness::of(name, items.cursor),
                reach: Reach::Workspace,
                shape: NameShape::of(name),
                origin: Origin::Workspace,
            };
            out.push_with_documentation(
                Source::Workspace,
                relevance,
                item,
                ItemDocumentation::Undocumented,
            );
        }
    }
}

fn is_offered(name: &str, items: &ItemBuilder) -> bool {
    !is_reserved_word(name) && (items.cursor.dot_prefixed() || !name.starts_with('.'))
}

/// With no typed text, admits no workspace names. Uses prefix matching for
/// one or two characters and subsequence matching for three or more. An
/// uppercase character in the typed text makes matching case-sensitive.
enum Gate {
    Prefix { typed: String, case_sensitive: bool },
    Fuzzy { typed: String, case_sensitive: bool },
}

impl Gate {
    fn new(typed: &str) -> Option<Gate> {
        let case_sensitive = typed.chars().any(char::is_uppercase);
        let typed = if case_sensitive {
            typed.to_string()
        } else {
            typed.to_lowercase()
        };

        match typed.chars().count() {
            0 => None,
            1 | 2 => Some(Gate::Prefix {
                typed,
                case_sensitive,
            }),
            _ => Some(Gate::Fuzzy {
                typed,
                case_sensitive,
            }),
        }
    }

    fn admits(&self, name: &str) -> bool {
        match self {
            Gate::Prefix {
                typed,
                case_sensitive,
            } => fold_case(name, *case_sensitive).starts_with(typed.as_str()),
            Gate::Fuzzy {
                typed,
                case_sensitive,
            } => is_subsequence(typed, &fold_case(name, *case_sensitive)),
        }
    }
}

fn fold_case(name: &str, case_sensitive: bool) -> String {
    if case_sensitive {
        name.to_string()
    } else {
        name.to_lowercase()
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut haystack = haystack.chars();
    needle
        .chars()
        .all(|wanted| haystack.any(|char| char == wanted))
}

/// `name(x, y = 1)`, the signature shown beside a local function.
fn signature(name: &str, formals: &[Formal]) -> String {
    let formals: Vec<String> = formals
        .iter()
        .map(|formal| match &formal.default {
            Some(default) => format!("{} = {default}", formal.name),
            None => formal.name.clone(),
        })
        .collect();
    format!("{name}({})", formals.join(", "))
}

fn defined_at(db: &dyn Db, file: File, definition: Definition) -> Option<String> {
    let range = definition.name_range(db)?;
    let definition_file = definition.file(db);
    let line = definition_file.line_index(db).line_col(range.start())?.line + 1;

    if definition_file == file {
        Some(format!("Defined in this document on line {line}."))
    } else {
        Some(format!(
            "Defined in `{}` on line {line}.",
            display_path(db, definition_file)
        ))
    }
}

/// `file`'s path relative to its root, or its full path, or its URL when it
/// has no path.
fn display_path(db: &dyn Db, file: File) -> String {
    let path = file.path(db);
    let Some(absolute) = path.as_path() else {
        return path.to_string();
    };
    let relative = file
        .root(db)
        .and_then(|root| absolute.strip_prefix(root.path(db).as_path()?).ok());
    relative.unwrap_or(absolute).to_string()
}
