use std::collections::hash_map::Entry;
use std::collections::VecDeque;

use biome_rowan::TextRange;
use oak_semantic::semantic_index::ResourceDenial;
use rustc_hash::FxHashMap;

use crate::file_source_site::private_callers_by_target;
use crate::workspace_files;
use crate::Db;
use crate::File;

/// A file that may be missing imports and the reason why. See
/// [`workspace_analysis_limit()`] for the effect on other files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalysisLimit {
    pub file: File,
    pub reason: AnalysisLimitReason,
}

/// Why Oak may have missed imports in a file. If the scan refuses a helper
/// call even after a rebuild, Oak reports the call rather than the rebuild
/// so it can point to the exact location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnalysisLimitReason {
    /// A work limit prevented the scan from evaluating a helper call.
    /// See [`SemanticIndex::resource_denial()`].
    ///
    /// [`SemanticIndex::resource_denial()`]: oak_semantic::semantic_index::SemanticIndex::resource_denial
    Denied(ResourceDenial),

    /// To break a cycle, `semantic_index()` rebuilt the file without imports
    /// (see [`SemanticIndex::rebuilt_without_imports()`]). If only
    /// `cross_file_layers()` recovered, the index is intact and this limit
    /// doesn't apply.
    ///
    /// [`SemanticIndex::rebuilt_without_imports()`]: oak_semantic::semantic_index::SemanticIndex::rebuilt_without_imports
    RebuiltWithoutImports,
}

/// Returns the first file in [`workspace_files()`] order with an analysis
/// limit, or `None` if there is none. Missing imports in one file can hide
/// definitions in others, so Oak blocks rename and withholds diagnostics
/// that depend on those definitions throughout the workspace.
///
/// If several files qualify, changing workspace membership can change which
/// file this query returns. In a cycle every participant is rebuilt, so the
/// file named need not be the one whose edit would break the cycle.
///
/// Never call this query while building a semantic index. It can read that
/// same index through `File::analysis_limit_reason()`.
#[salsa::tracked(returns(copy))]
pub fn workspace_analysis_limit(db: &dyn Db) -> Option<AnalysisLimit> {
    workspace_files(db).iter().find_map(|&file| {
        Some(AnalysisLimit {
            file,
            reason: file.analysis_limit_reason(db)?,
        })
    })
}

#[salsa::tracked]
impl File {
    /// [`File::diagnostics()`] reports this file's reason even when
    /// [`workspace_analysis_limit()`] returns a different file. Tracking the
    /// reason separately lets Salsa reuse the workspace result when an edit
    /// changes the index but leaves the reason unchanged.
    #[salsa::tracked(returns(copy))]
    pub(crate) fn analysis_limit_reason(self, db: &dyn Db) -> Option<AnalysisLimitReason> {
        let index = self.semantic_index(db);
        if let Some(denial) = index.resource_denial() {
            return Some(AnalysisLimitReason::Denied(denial));
        }
        index
            .rebuilt_without_imports()
            .then_some(AnalysisLimitReason::RebuiltWithoutImports)
    }
}

/// A deferred reload of `file` at `call` that the scan didn't follow (see
/// [`SemanticIndex::deferred_self_reload()`]).
///
/// [`SemanticIndex::deferred_self_reload()`]: oak_semantic::semantic_index::SemanticIndex::deferred_self_reload
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredReload {
    pub file: File,
    pub call: TextRange,
}

/// Returns the nearest skipped reload that blocks rename in `file`, or
/// `None` if there is none. The reload can be in `file` itself or in a file
/// reachable by following known `source()` calls in either direction.
/// Ties go to the first file in path order.
pub fn connected_deferred_reload(db: &dyn Db, file: File) -> Option<DeferredReload> {
    let origin = *deferred_reload_groups(db).get(&file)?;
    let call = origin.semantic_index(db).deferred_self_reload()?;
    Some(DeferredReload { file: origin, call })
}

/// Maps each connected file to the nearest file with a skipped reload,
/// counting `source()` edges in either direction. A file with a reload maps
/// to itself. Path order breaks ties regardless of [`workspace_files()`] order.
/// Targets from [`File::observed_private_targets()`] count in both
/// directions too. A reload can read names from a file even if only
/// evaluating a helper call reveals which file ran.
///
/// Rename refuses edits in any file in the map without checking which
/// names the reload reads or writes. Unresolved paths and package collation
/// don't connect files because neither identifies both a `source()` call
/// and its target.
///
/// [`connected_deferred_reload()`] reads the call range from the current
/// index so an edit that only shifts the reload's offset leaves this map
/// unchanged.
///
/// Never call this query while building a semantic index. It reads the
/// index of every workspace file and the `source()` edges between them.
#[salsa::tracked(returns(ref))]
pub(crate) fn deferred_reload_groups(db: &dyn Db) -> FxHashMap<File, File> {
    let mut origins: Vec<File> = workspace_files(db)
        .iter()
        .copied()
        .filter(|file| file.semantic_index(db).deferred_self_reload().is_some())
        .collect();
    origins.sort_by_cached_key(|file| file.path(db).to_string());

    let mut groups: FxHashMap<File, File> =
        origins.iter().map(|&origin| (origin, origin)).collect();
    let mut queue: VecDeque<(File, File)> =
        origins.into_iter().map(|origin| (origin, origin)).collect();
    while let Some((file, origin)) = queue.pop_front() {
        let sources = file.source_targets(db).iter().chain(file.sourced_by(db));
        let private_callers = private_callers_by_target(db)
            .get(&file)
            .into_iter()
            .flatten();
        let neighbors = sources
            .chain(private_callers)
            .copied()
            .chain(file.observed_private_targets(db));
        for neighbor in neighbors {
            if let Entry::Vacant(entry) = groups.entry(neighbor) {
                entry.insert(origin);
                queue.push_back((neighbor, origin));
            }
        }
    }
    groups
}
