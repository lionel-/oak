use aether_path::FilePath;
use biome_rowan::TextSize;
use oak_semantic::semantic_index::SemanticCallKind;
use oak_semantic::source_operation::SourceOperationLink;
use oak_semantic::ScopeId;
use rustc_hash::FxHashMap;

use crate::Db;
use crate::File;
use crate::SourceDb;

/// A `source()` call (or more generally a `Source` effect), from the file it's
/// written in to the file it names.
///
/// Both ends are carried so that a site is enough on its own to anchor a
/// diagnostic in the sourcing file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSite {
    file: File,
    target: Option<File>,
    path: String,
    offset: TextSize,
    scope: ScopeId,
    operation: Option<SourceOperationLink>,
}

impl SourceSite {
    /// The file the `source()` call is written in.
    pub fn file(&self) -> File {
        self.file
    }

    /// The workspace file the sourced path resolved to. `None` when the path
    /// didn't resolve, resolved outside the workspace, or names this file
    /// from deferred code (see [`SemanticIndex::deferred_self_reload()`]),
    /// so `None` alone doesn't mean the file is missing.
    ///
    /// [`SemanticIndex::deferred_self_reload()`]: oak_semantic::semantic_index::SemanticIndex::deferred_self_reload
    pub fn target(&self) -> Option<File> {
        self.target
    }

    /// The sourced path: the decoded string found by static evaluation,
    /// whether written as a literal or read from a binding.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn offset(&self) -> TextSize {
        self.offset
    }

    /// The scope where Oak records the imports. In a standalone script,
    /// a global `source()` imports into file scope if only eager blocks
    /// with known environments separate it from the top level. Otherwise
    /// Oak records the imports in the scope that contains the call.
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    /// The load-time operation's rank and this target's position in load
    /// order, including unresolved targets. `None` for a call in a lazy scope.
    pub(crate) fn operation(&self) -> Option<SourceOperationLink> {
        self.operation
    }
}

#[salsa::tracked]
impl File {
    /// The `source()` calls written in this file, each naming an immediate
    /// target. A file sourced by a file this one sources gets no entry.
    ///
    /// A call whose path is known but has no matching file is kept so a
    /// consumer can report the path. So is a deferred reload of this file,
    /// which matches a file the scan doesn't follow. This is the decoded string found by
    /// static evaluation, whether written as a literal or read from a binding.
    ///
    /// No `cycle_result`: `semantic_index` construction does not call this query.
    #[salsa::tracked(returns(ref))]
    pub fn source_sites(self, db: &dyn Db) -> Vec<SourceSite> {
        self.semantic_index(db)
            .semantic_calls()
            .iter()
            .filter_map(|call| {
                let SemanticCallKind::Source { path, resolved } = call.kind() else {
                    return None;
                };
                let target = resolved
                    .as_ref()
                    .and_then(|url| db.file_by_path(&FilePath::from_url(url)));
                Some(SourceSite {
                    file: self,
                    target,
                    path: path.clone(),
                    offset: call.offset(),
                    scope: call.scope(),
                    operation: call.source_operation(),
                })
            })
            .collect()
    }

    /// The workspace files `self` sources, sorted by path and deduplicated.
    ///
    /// Omits source-call offsets so text edits that preserve targets do not
    /// invalidate [`sourcing_files_by_target()`].
    #[salsa::tracked(returns(ref))]
    pub(crate) fn source_targets(self, db: &dyn Db) -> Vec<File> {
        collect_targets(db, self.source_sites(db).iter())
    }

    /// The workspace files `self` sources in its file scope, without offsets.
    #[salsa::tracked(returns(ref))]
    fn top_level_source_targets(self, db: &dyn Db) -> Vec<File> {
        let sites = self
            .source_sites(db)
            .iter()
            .filter(|site| site.scope() == ScopeId::from(0));
        collect_targets(db, sites)
    }

    /// The workspace files that source `self`.
    /// A call counts in any scope, including a function body.
    ///
    /// Sorted by path and deduped. This is a firewall query that deliberately
    /// does not carry offsets. Use [`File::source_sites`] to get the call
    /// positions.
    ///
    /// No `cycle_result` since `semantic_index` construction does not read this query.
    #[salsa::tracked(returns(ref))]
    pub fn sourced_by(self, db: &dyn Db) -> Vec<File> {
        sourcing_files_by_target(db)
            .get(&self)
            .cloned()
            .unwrap_or_default()
    }

    /// The workspace files where a call imports `self` into file scope
    /// (see [`SourceSite::scope()`]). Calls in top-level braces and branches
    /// count, as does `local(source("a.R"))` in a standalone script.
    /// Calls in function bodies and `local(source("a.R", local = TRUE))`
    /// do not.
    ///
    /// Sorted by path and deduplicated. As with [`File::sourced_by`], changes
    /// to call offsets do not change this list. Index construction reads
    /// neither reverse map, so this query needs no `cycle_result`.
    #[salsa::tracked(returns(ref))]
    pub(crate) fn sourced_by_at_top_level(self, db: &dyn Db) -> Vec<File> {
        top_level_sourcing_files_by_target(db)
            .get(&self)
            .cloned()
            .unwrap_or_default()
    }
}

fn collect_targets<'a>(
    db: &dyn SourceDb,
    sites: impl Iterator<Item = &'a SourceSite>,
) -> Vec<File> {
    let mut targets: Vec<_> = sites.filter_map(SourceSite::target).collect();
    targets.sort_by_cached_key(|target| target.path(db).to_string());
    targets.dedup();
    targets
}

/// For each workspace target, the files that source it in any scope, sorted by path.
#[salsa::tracked(returns(ref))]
fn sourcing_files_by_target(db: &dyn Db) -> FxHashMap<File, Vec<File>> {
    reverse_targets(db, |file| file.source_targets(db).iter().copied())
}

/// File-scope callers by target, in the same order as [`sourcing_files_by_target`].
#[salsa::tracked(returns(ref))]
fn top_level_sourcing_files_by_target(db: &dyn Db) -> FxHashMap<File, Vec<File>> {
    reverse_targets(db, |file| file.top_level_source_targets(db).iter().copied())
}

/// Maps each target in [`File::observed_private_targets()`] to its callers
/// in path order. Rename and the unknown-name check need to know which
/// files are connected. Lookup can't use this map because it doesn't say
/// which frame the target runs in.
///
/// This query reads semantic indexes but needs no `cycle_result` because
/// [`File::semantic_index()`] never calls it.
#[salsa::tracked(returns(ref))]
pub(crate) fn private_callers_by_target(db: &dyn Db) -> FxHashMap<File, Vec<File>> {
    reverse_targets(db, |file| file.observed_private_targets(db))
}

impl File {
    /// The workspace files in [`SemanticIndex::observed_private_sources()`].
    /// A target can also have a [`SourceSite`] if another call in this file
    /// sources it.
    ///
    /// [`SemanticIndex::observed_private_sources()`]: oak_semantic::semantic_index::SemanticIndex::observed_private_sources
    pub(crate) fn observed_private_targets<'db>(
        self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = File> + use<'db> {
        self.semantic_index(db)
            .observed_private_sources()
            .iter()
            .filter_map(|url| db.file_by_path(&FilePath::from_url(url)))
    }
}

/// Sort and deduplicate callers by path for each reverse map. Workspace file
/// order is not stable; a change in that order must not prevent backdating.
fn reverse_targets<Targets: Iterator<Item = File>>(
    db: &dyn SourceDb,
    targets: impl Fn(File) -> Targets,
) -> FxHashMap<File, Vec<File>> {
    let mut by_target: FxHashMap<File, Vec<File>> = FxHashMap::default();

    for &file in crate::workspace_files(db) {
        for target in targets(file) {
            by_target.entry(target).or_default().push(file);
        }
    }

    // Deduplicate because `workspace_files()` can include a file through its root
    // and package.
    for files in by_target.values_mut() {
        files.sort_by_cached_key(|file| file.path(db).to_string());
        files.dedup();
    }

    by_target
}
