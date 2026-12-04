use aether_path::FilePath;
use aether_syntax::AnyRExpression;
use aether_syntax::RSyntaxNode;
use biome_rowan::TextRange;
use oak_semantic::semantic_index::Definition as SemanticDefinition;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::value::Value;
use oak_semantic::ExportWrites;
use rustc_hash::FxHashMap;

use crate::definition::value_node;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::Db;
use crate::File;
use crate::Name;

/// One exported definition from [`File::exports_classified()`].
///
/// Contains no syntax nodes or `AstPtr`s, so it remains usable after the
/// file's parse tree is evicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedSymbol {
    pub kind: ExportedSymbolKind,
    /// The exported name, unquoted (`"foo" <- 1` and `` `foo` <- 1 `` both
    /// export `foo`).
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportedSymbolKind {
    /// The assigned expression is a function literal, possibly parenthesized.
    /// References to other functions are not classified as functions.
    Function { name_range: TextRange },
    /// Any other bound value, including a missing one.
    Variable { name_range: TextRange },
    /// The variable of a top-level `for` loop.
    LoopVariable { name_range: TextRange },
    /// A name forwarded by `source()`. There is no name token at the call
    /// site. Its definition lives in `file` under `name`.
    Import { file: File, name: String },
}

/// Names bound at top-level in a file.
///
/// When the file is sourced, these names and associated definitions get
/// injected in the calling scope.
///
/// Exports do not include source ranges so they are stable across
/// internal edits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileExports {
    entries: FxHashMap<String, ExportedName>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportedName {
    definitions: Vec<ExportEntry>,
    is_bound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportEntry {
    /// A top-level definition local to this file.
    Local,
    /// A forwarding entry from a `source()` call. The name appears
    /// here, but its definition lives in `file` under `name`.
    Import { file: File, name: String },
}

impl FileExports {
    /// Every entry bound to `name` in this file, deduplicated. A `Local`
    /// marker appears at most once even when the name has several top-level
    /// definitions; `File::resolve_export()` fans those back out by re-reading
    /// the semantic index. `Import` entries are distinct per `(file, name)`.
    pub fn get(&self, name: &str) -> Option<&[ExportEntry]> {
        self.entries
            .get(name)
            .map(|entry| entry.definitions.as_slice())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[ExportEntry])> {
        self.entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.definitions.as_slice()))
    }

    pub(crate) fn names_with_boundness(&self) -> impl Iterator<Item = (&str, bool)> {
        self.entries
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.is_bound))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[salsa::tracked]
impl File {
    /// Names this file exports.
    ///
    /// Reads the same definitions as [`Self::exports_classified()`], without
    /// classes or ranges. When an edit only shifts name ranges, the result
    /// compares equal, so Salsa backdates it. Sourcing files are not
    /// invalidated through this query. This requires [`FileExports`] to remain
    /// position-independent and its equality to ignore map iteration order.
    ///
    /// `cycle_result` (FallbackImmediate) recovers from cyclic `source()`
    /// chains by returning empty exports for every cycle participant.
    #[salsa::tracked(returns(ref), cycle_result = exports_cycle_result)]
    pub fn exports(self, db: &dyn Db) -> FileExports {
        let mut entries: FxHashMap<String, ExportedName> = FxHashMap::default();
        let index = self.semantic_index(db);

        for (name, definition) in export_definitions(db, index) {
            let entry = match definition {
                ExportDefinition::Local(_) => ExportEntry::Local,
                ExportDefinition::Import { file, name } => ExportEntry::Import {
                    file,
                    name: name.to_string(),
                },
            };

            let exported = entries
                .entry(name.to_string())
                .or_insert_with(|| ExportedName {
                    definitions: Vec::new(),
                    is_bound: index.export_is_bound(name),
                });

            // Several live definitions can map to the same entry, such as
            // two local bindings on different branches. Keep one of each
            // entry in definition order.
            if !exported.definitions.contains(&entry) {
                exported.definitions.push(entry);
            }
        }

        FileExports { entries }
    }

    /// Exported definitions with their classes and name ranges, in the order
    /// the semantic index recorded them. This can differ from source order.
    /// In `f <- function() g <<- 1`, `g` is recorded first.
    ///
    /// Sequential rebindings retain only the last definition. Alternative
    /// bindings, such as those in the two arms of an `if`/`else`, retain a
    /// separate entry for each live definition. Definitions inside top-level
    /// blocks and loops count, as does a `<<-` in a function body when it
    /// targets the file scope.
    ///
    /// Import targets are resolved through [`crate::SourceDb::file_by_path()`].
    /// An import whose target file is not interned is omitted.
    /// [`SalsaImportsResolver`] only injects imports for resolvable targets,
    /// so this omission is defensive.
    ///
    /// The result holds name ranges, so it changes on any edit that moves a
    /// definition. Files that `source()` this one read [`Self::exports()`]
    /// instead, which drops the ranges.
    ///
    /// [`SalsaImportsResolver`]: crate::imports::SalsaImportsResolver
    #[salsa::tracked(returns(ref))]
    pub fn exports_classified(self, db: &dyn Db) -> Vec<ExportedSymbol> {
        let index = self.semantic_index(db);
        let root = self.parse(db).syntax();

        export_definitions(db, index)
            .into_iter()
            .map(|(name, definition)| {
                let kind = match definition {
                    ExportDefinition::Local(definition) => classify(definition, &root),
                    ExportDefinition::Import { file, name } => ExportedSymbolKind::Import {
                        file,
                        name: name.to_string(),
                    },
                };
                ExportedSymbol {
                    kind,
                    name: name.to_string(),
                }
            })
            .collect()
    }

    /// Read certainty for one name without depending on other exports.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn export_is_bound(self, db: &dyn Db, name: Name<'_>) -> bool {
        self.semantic_index(db).export_is_bound(name.text(db))
    }

    /// Possible writes this file reports to its caller in addition to its exported definitions.
    /// See [`SemanticIndex::export_writes()`]. This query isolates the write
    /// summary, so edits that leave it unchanged do not invalidate sourcing
    /// files through this dependency.
    ///
    /// Read while the sourcing file's index is built, so a cyclic `source()`
    /// chain can re-enter this query, as it can [`Self::exports()`]. The
    /// fallback reports incomplete write targets without clearing known bindings.
    ///
    /// [`SemanticIndex::export_writes()`]: oak_semantic::semantic_index::SemanticIndex::export_writes
    #[salsa::tracked(returns(ref), cycle_result = export_writes_cycle_result)]
    pub(crate) fn export_writes(self, db: &dyn Db) -> ExportWrites {
        self.semantic_index(db).export_writes().clone()
    }

    /// The constants the exports hold when this file ends (see
    /// [`SemanticIndex::export_values()`]). A sourcing file reads every
    /// export's constant, so one query serves it. This query isolates the
    /// constants, so edits that leave them unchanged do not invalidate
    /// sourcing files through this dependency.
    ///
    /// Resolving a source reads this map even when the target's write report is
    /// incomplete. If that read re-enters the query through a source cycle,
    /// the fallback supplies no constants.
    ///
    /// [`SemanticIndex::export_values()`]: oak_semantic::semantic_index::SemanticIndex::export_values
    #[salsa::tracked(returns(ref), cycle_result = export_values_cycle_result)]
    pub(crate) fn export_values(self, db: &dyn Db) -> FxHashMap<String, Value> {
        self.semantic_index(db).export_values().clone()
    }
}

/// One live top-level definition, as [`SemanticIndex::exports()`] reports it.
enum ExportDefinition<'index> {
    Local(&'index SemanticDefinition),
    /// A name forwarded by `source()`, bound under `name` in `file`.
    Import {
        file: File,
        name: &'index str,
    },
}

/// The definitions behind both [`File::exports()`] and
/// [`File::exports_classified()`], with their exported names, in
/// `DefinitionId` order. An import whose target file is not interned is
/// dropped.
///
/// [`SemanticIndex::exports()`] returns a hash map. `DefinitionId` order
/// makes the result deterministic and preserves per-name definition order,
/// including imports recorded at `source()` calls.
fn export_definitions<'index>(
    db: &dyn Db,
    index: &'index SemanticIndex,
) -> Vec<(&'index str, ExportDefinition<'index>)> {
    let mut definitions: Vec<_> = index
        .exports()
        .into_iter()
        .flat_map(|(name, defs)| {
            defs.into_iter()
                .map(move |(def_id, def)| (def_id, name, def))
        })
        .filter_map(|(def_id, name, def)| {
            let definition = match def.kind() {
                DefinitionKind::Import {
                    file: target_url,
                    name: target_name,
                    ..
                } => ExportDefinition::Import {
                    file: db.file_by_path(&FilePath::from_url(target_url))?,
                    name: target_name,
                },
                _ => ExportDefinition::Local(def),
            };
            Some((def_id, name, definition))
        })
        .collect();
    definitions.sort_unstable_by_key(|(def_id, ..)| *def_id);

    definitions
        .into_iter()
        .map(|(_, name, definition)| (name, definition))
        .collect()
}

/// Classifies a local definition. Imports carry no value to classify.
fn classify(def: &SemanticDefinition, root: &RSyntaxNode) -> ExportedSymbolKind {
    let kind = def.kind();

    // The semantic index records every non-import definition at the trimmed
    // range of its bound name.
    let name_range = def.range();

    if let DefinitionKind::ForVariable(_) = kind {
        return ExportedSymbolKind::LoopVariable { name_range };
    }

    // In `(function() 1) -> f`, the parentheses are required by R's grammar
    // and must not hide the function literal from classification.
    let value = value_node(kind, root).map(strip_parentheses);
    match value {
        Some(AnyRExpression::RFunctionDefinition(_)) => ExportedSymbolKind::Function { name_range },
        _ => ExportedSymbolKind::Variable { name_range },
    }
}

/// Strips nested parentheses, so `((x))` gives `x`. A parenthesis without a
/// body, as in malformed code, is left intact.
pub(crate) fn strip_parentheses(mut expr: AnyRExpression) -> AnyRExpression {
    while let AnyRExpression::RParenthesizedExpression(paren) = &expr {
        let Ok(body) = paren.body() else {
            break;
        };
        expr = body;
    }
    expr
}

fn exports_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> FileExports {
    record(db, Recovery::Exports(file));
    FileExports::default()
}

fn export_writes_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> ExportWrites {
    record(db, Recovery::ExportWrites(file));
    ExportWrites::unknown()
}

fn export_values_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> FxHashMap<String, Value> {
    record(db, Recovery::ExportValues(file));
    FxHashMap::default()
}
