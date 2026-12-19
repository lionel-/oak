use aether_path::FilePath;
use aether_syntax::RSyntaxNode;
use biome_rowan::TextRange;
use oak_core::syntax_ext::function_literal;
use oak_semantic::semantic_index::CalleeKind;
use oak_semantic::semantic_index::Definition as SemanticDefinition;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::semantic_index::SemanticIndex;
use oak_semantic::value::Value;
use oak_semantic::DefinitionId;
use oak_semantic::ExportFact;
use oak_semantic::ExportWrites;
use oak_semantic::ScopeId;
use rustc_hash::FxHashMap;

use crate::definition::trace_replacements_locally;
use crate::definition::value_node;
use crate::definition::OriginOrder;
use crate::recovery::record;
use crate::recovery::Recovery;
use crate::Db;
use crate::Definition;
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
    callee: ExportFact<CalleeKind>,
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

    /// Whether every path binds `name` and its callee kind when bound at
    /// file exit. Use the kind as indexed for the file's own frame. For a
    /// `source()` into another frame, check [`ExportFact::holds_in()`].
    pub(crate) fn callee(&self, name: &str) -> Option<(bool, ExportFact<CalleeKind>)> {
        let entry = self.entries.get(name)?;
        Some((entry.is_bound, entry.callee))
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
    /// Replacement writes are local entries here. [`Self::exports_classified()`]
    /// instead lists the non-replacement top-level definitions they modify,
    /// with classes and name ranges. A name with no such definition, as in
    /// `y$a <- 1` with no other top-level binding of `y`, is exported here but
    /// has no classified symbol.
    ///
    /// When an edit only shifts name ranges, the result compares equal, so
    /// Salsa backdates it. Sourcing files are not invalidated through this
    /// query. This requires [`FileExports`] to remain position-independent
    /// and its equality to ignore map iteration order.
    ///
    /// `cycle_result` (FallbackImmediate) recovers from cyclic `source()`
    /// chains by returning empty exports for every cycle participant.
    #[salsa::tracked(returns(ref), cycle_result = exports_cycle_result)]
    pub fn exports(self, db: &dyn Db) -> FileExports {
        let mut entries: FxHashMap<String, ExportedName> = FxHashMap::default();
        let index = self.semantic_index(db);

        for (name, def_id) in export_definitions(index) {
            let Some(definition) = export_definition(db, index, def_id) else {
                continue;
            };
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
                    callee: index.export_callee(name),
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
    /// Replacement writes are classified at the top-level definitions in this
    /// file that they modify, from [`trace_replacements_locally()`]. A
    /// modified definition reached through a `source()` import, or outside
    /// this file, has no symbol here. A replaced name with no modified
    /// definition in this file is omitted.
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
        let file_scope = ScopeId::from(0);
        let definitions = index.definitions(file_scope);
        // Maps traced origins back to their sites. Built for the first
        // replacement, since most files have none.
        let mut site_ids: Option<FxHashMap<Definition<'_>, DefinitionId>> = None;

        let mut origins: Vec<(DefinitionId, &str)> = Vec::new();
        for (name, def_id) in export_definitions(index) {
            if !matches!(
                definitions[def_id].kind(),
                DefinitionKind::Replacement { .. }
            ) {
                origins.push((def_id, name));
                continue;
            }
            let site_ids = site_ids.get_or_insert_with(|| {
                definitions
                    .iter()
                    .filter_map(|(def_id, _)| {
                        Some((self.definition(db, file_scope, def_id)?, def_id))
                    })
                    .collect()
            });
            let replacement = self.definition(db, file_scope, def_id);
            // The local trace leaves out roots that read another file's
            // bindings, and `site_ids` leaves out origins outside the file
            // scope.
            let traced =
                trace_replacements_locally(db, replacement, OriginOrder::FirstSeen).origins;
            origins.extend(
                traced
                    .iter()
                    .filter_map(|origin| Some((*site_ids.get(origin)?, name))),
            );
        }
        origins.sort_unstable_by_key(|(origin, _)| *origin);
        origins.dedup_by_key(|(origin, _)| *origin);

        origins
            .into_iter()
            .filter_map(|(origin, name)| {
                let kind = match export_definition(db, index, origin)? {
                    ExportDefinition::Local(definition) => classify(definition, &root),
                    ExportDefinition::Import { file, name } => ExportedSymbolKind::Import {
                        file,
                        name: name.to_string(),
                    },
                };
                Some(ExportedSymbol {
                    kind,
                    name: name.to_string(),
                })
            })
            .collect()
    }

    /// Whether this file's top level definitely binds `name` once it has
    /// run to the end. Reads certainty for one name without depending on
    /// other exports.
    #[salsa::tracked(returns(copy))]
    pub fn export_is_bound(self, db: &dyn Db, name: Name<'_>) -> bool {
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
    /// sourcing files through this dependency. A constant includes its
    /// global frame requirement. Changing that alone can make the value
    /// available or unavailable to a private `source()`.
    ///
    /// Resolving a source reads this map even when the target's write report is
    /// incomplete. If that read re-enters the query through a source cycle,
    /// the fallback supplies no constants.
    ///
    /// [`SemanticIndex::export_values()`]: oak_semantic::semantic_index::SemanticIndex::export_values
    #[salsa::tracked(returns(ref), cycle_result = export_values_cycle_result)]
    pub(crate) fn export_values(self, db: &dyn Db) -> FxHashMap<String, ExportFact<Value>> {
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

/// The live top-level definitions behind both [`File::exports()`] and
/// [`File::exports_classified()`], with their exported names, in
/// `DefinitionId` order.
///
/// [`SemanticIndex::exports()`] returns a hash map. `DefinitionId` order
/// makes the result deterministic and preserves per-name definition order,
/// including imports recorded at `source()` calls.
fn export_definitions(index: &SemanticIndex) -> Vec<(&str, DefinitionId)> {
    let mut definitions: Vec<_> = index
        .exports()
        .into_iter()
        .flat_map(|(name, defs)| defs.into_iter().map(move |(def_id, _)| (name, def_id)))
        .collect();
    definitions.sort_unstable_by_key(|(_, def_id)| *def_id);
    definitions
}

/// Returns `None` for an import whose target file is not interned.
fn export_definition<'index>(
    db: &dyn Db,
    index: &'index SemanticIndex,
    def_id: DefinitionId,
) -> Option<ExportDefinition<'index>> {
    let def = &index.definitions(ScopeId::from(0))[def_id];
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
    Some(definition)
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

    if value_node(kind, root).and_then(function_literal).is_some() {
        ExportedSymbolKind::Function { name_range }
    } else {
        ExportedSymbolKind::Variable { name_range }
    }
}

fn exports_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> FileExports {
    record(db, Recovery::Exports(file));
    FileExports::default()
}

fn export_writes_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> ExportWrites {
    record(db, Recovery::ExportWrites(file));
    ExportWrites::unknown()
}

fn export_values_cycle_result(
    db: &dyn Db,
    _id: salsa::Id,
    file: File,
) -> FxHashMap<String, ExportFact<Value>> {
    record(db, Recovery::ExportValues(file));
    FxHashMap::default()
}
