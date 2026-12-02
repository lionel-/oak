//
// package_names.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use std::collections::HashSet;

use oak_db::Db;
use oak_db::File;
use oak_db::ImportLayer;
use oak_db::NamespaceVisibility;
use oak_db::Package;

use super::pool::AnalysisPool;
use crate::open_file::OpenFile;
use crate::state::WorldState;

/// Evaluate [`Package::names()`] on the analysis pool for each package whose
/// exports an open file's completions can list.
///
/// Completion answers on the main loop, and listing names reads
/// `Package::names()` for every attached and imported package. When those are
/// cold, as after package sources or sidecar facts land, evaluating them parses
/// and indexes every R file of every such package, long enough to stall the
/// main loop. Once this task has run, the completion's reads at the same
/// revision are memo hits.
///
/// The packages come from [`File::imports()`], the offset-independent layers,
/// because the cursor of the next completion isn't known. Completion reads the
/// cursor-specific [`File::imports_at()`], so a package that only some cursor
/// positions see, such as one attached inside a function body, is still
/// computed by the completion itself.
///
/// A later write cancels the task, and `refresh_if_due()` queues one task per
/// refreshed revision, so a burst of writes leaves at most one task running.
pub(crate) fn warm_package_names(state: &WorldState, pool: &AnalysisPool) {
    let files: Vec<File> = state.open_files.values().map(OpenFile::file).collect();
    if files.is_empty() {
        return;
    }

    pool.spawn(state.snapshot(), move |snapshot| {
        let db = snapshot.db();
        let mut warmed = HashSet::new();
        for file in files {
            for package in visible_packages(db, file) {
                if warmed.insert(package) {
                    package.names(db, NamespaceVisibility::Exported);
                }
            }
        }
    });
}

/// The packages whose names `File::visible_names_at()` lists from `file`'s
/// import layers, including the sources of NAMESPACE `importFrom()` entries.
fn visible_packages(db: &dyn Db, file: File) -> Vec<Package> {
    let mut packages = Vec::new();
    for layer in file.imports(db) {
        match layer {
            ImportLayer::Import(package) | ImportLayer::Package(package) => {
                packages.push(*package);
            },
            ImportLayer::From(importer) => {
                let sources = importer.imported_from(db);
                packages.extend(
                    sources
                        .values()
                        .filter_map(|source| importer.dependency(db, source)),
                );
            },
            ImportLayer::File(_) | ImportLayer::SourcingFile { .. } => {},
        }
    }
    packages
}
