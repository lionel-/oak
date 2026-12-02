use aether_path::FilePath;
use oak_semantic::semantic_index::DefinitionKind;
use oak_semantic::value::Value;
use oak_semantic::SourcedWrites;
use rustc_hash::FxHashMap;

use crate::recovery::record;
use crate::recovery::Recovery;
use crate::Db;
use crate::File;
use crate::Name;

/// Names bound at top-level in a file.
///
/// When the file is sourced, these names and associated definitions get
/// injected in the calling scope.
///
/// Exports do not include source ranges so they are stable across
/// internal edits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileExports {
    /// `FxHashMap` keeps [`FileExports::iter()`] stable across rebuilds. A
    /// sourcing file uses that order to mint `Import` definitions.
    entries: FxHashMap<String, Vec<ExportEntry>>,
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
        self.entries.get(name).map(Vec::as_slice)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[ExportEntry])> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_slice()))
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
    /// Delegates the walk to [`SemanticIndex::exports`], then translates
    /// each `DefinitionKind::Import { file, name }` into
    /// `ExportEntry::Import { file, name }` via [`crate::SourceDb::file_by_path`]. If
    /// the target file isn't interned yet, that Import is dropped
    /// silently. Expected, since [`SalsaImportsResolver`] only injects
    /// Imports when `file_by_path()` resolves the target.
    ///
    /// `cycle_result` (FallbackImmediate) recovers from cyclic `source()`
    /// chains by returning empty exports for every cycle participant.
    #[salsa::tracked(returns(ref), cycle_result = exports_cycle_result)]
    pub fn exports(self, db: &dyn Db) -> FileExports {
        let mut entries: FxHashMap<String, Vec<ExportEntry>> = FxHashMap::default();

        for (name, defs) in self.semantic_index(db).exports() {
            let list = entries.entry(name.to_string()).or_default();
            for (_def_id, def) in defs {
                let entry = match def.kind() {
                    DefinitionKind::Import {
                        file: target_url,
                        name: target_name,
                        ..
                    } => {
                        let target_url_id = FilePath::from_url(target_url);
                        let Some(target_file) = db.file_by_path(&target_url_id) else {
                            continue;
                        };
                        ExportEntry::Import {
                            file: target_file,
                            name: target_name.clone(),
                        }
                    },
                    _ => ExportEntry::Local,
                };
                // A name can have several live defs (e.g. both arms of an
                // `if`/`else`), and several can collapse to one marker: `Local`
                // and `Import` carry no `def_id`, so duplicates are byte-equal.
                // Dedup them, keeping definition order.
                if !list.contains(&entry) {
                    list.push(entry);
                }
            }
        }

        FileExports { entries }
    }

    /// Keep binding certainty separate from definition identity so changing a
    /// conditional assignment to an unconditional one invalidates resolution
    /// even when `exports()` and `resolve_export()` are unchanged.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn export_is_bound(self, db: &dyn Db, name: Name<'_>) -> bool {
        self.semantic_index(db).export_is_bound(name.text(db))
    }

    /// What sourcing this file may write besides binding its exports (see
    /// [`SemanticIndex::sourced_writes()`]). This query isolates the write
    /// summary, so edits that leave it unchanged do not invalidate sourcing
    /// files through this dependency.
    ///
    /// Read while the sourcing file's index is built, so a cyclic `source()`
    /// chain can re-enter this query, as it can [`Self::exports()`]. The
    /// fallback reports unknown writes, which invalidate all tracked values
    /// in the sourcing file.
    ///
    /// [`SemanticIndex::sourced_writes()`]: oak_semantic::semantic_index::SemanticIndex::sourced_writes
    #[salsa::tracked(returns(ref), cycle_result = sourced_writes_cycle_result)]
    pub(crate) fn sourced_writes(self, db: &dyn Db) -> SourcedWrites {
        self.semantic_index(db).sourced_writes().clone()
    }

    /// The constants the exports hold when this file ends (see
    /// [`SemanticIndex::export_values()`]). A sourcing file reads every
    /// export's constant, so one query serves it. This query isolates the
    /// constants, so edits that leave them unchanged do not invalidate
    /// sourcing files through this dependency.
    ///
    /// The resolver reads [`Self::exports()`] and [`Self::sourced_writes()`]
    /// for this file before the constants. These compute the index first,
    /// so a cyclic `source()` chain re-enters one of them or
    /// `semantic_index()` before this query. The cycle fallback reports no
    /// constants if a caller reads in another order.
    ///
    /// [`SemanticIndex::export_values()`]: oak_semantic::semantic_index::SemanticIndex::export_values
    #[salsa::tracked(returns(ref), cycle_result = export_values_cycle_result)]
    pub(crate) fn export_values(self, db: &dyn Db) -> FxHashMap<String, Value> {
        self.semantic_index(db).export_values().clone()
    }
}

fn exports_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> FileExports {
    record(db, Recovery::Exports(file));
    FileExports::default()
}

fn sourced_writes_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> SourcedWrites {
    record(db, Recovery::SourcedWrites(file));
    SourcedWrites::unknown()
}

fn export_values_cycle_result(db: &dyn Db, _id: salsa::Id, file: File) -> FxHashMap<String, Value> {
    record(db, Recovery::ExportValues(file));
    FxHashMap::default()
}
