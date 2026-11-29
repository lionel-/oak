//! Library listing and reconciliation of a library root's packages.
//!
//! [`crate::DbScan::resolve_environment()`] applies each library's package
//! listing through [`set_installed_packages()`]. When no live environment
//! lists a library path, its root is evicted. [`oak_db::IdentityMap`] retains
//! its `File` and `Package` identities for reuse if the path returns.
//!
//! The LSP watches direct library entries, and [`crate::ScanScheduler`] rescans
//! the affected library. Changes inside an existing package directory are not
//! watched. Environment listings and rescans share [`list_library()`] and
//! [`set_installed_packages()`] to keep listing and reconciliation consistent.

use std::fs;
use std::io;
use std::path::Path;

use aether_path::FilePath;
use oak_db::Db;
use oak_db::DbInputs;
use oak_db::FactChange;
use oak_db::FileRevision;
use oak_db::Package;
use oak_db::Root;
use oak_package_metadata::namespace::Namespace;
use salsa::Setter;
use walkdir::WalkDir;

use crate::eviction::clear_package_contents;
use crate::inputs::invalidate_package_facts;
use crate::inputs::replace_package_membership;
use crate::inputs::upsert_package_metadata;
use crate::inputs::InstallObservation;
use crate::inputs::PackageObservation;
use crate::packages::file_revision;
use crate::packages::is_installed_package;

/// Metadata from [`list_library()`] that lets [`set_installed_packages()`]
/// register or refresh a [`Package`] without further filesystem access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPackageEntry {
    pub name: String,
    pub description_path: FilePath,
    pub description_revision: FileRevision,
    pub namespace_revision: FileRevision,
    /// `None` when `NAMESPACE` exists but couldn't be read.
    pub has_export_patterns: Option<bool>,
    pub has_lazy_data_index: bool,
    pub index_revision: FileRevision,
}

/// List installed packages without database access so rescans can run off the
/// main loop. The listing does not recurse into package directories.
///
/// R uses the directory basename as the package name. A directory qualifies
/// when it is an installed package ([`is_installed_package()`], which also
/// decides what workspace scans skip). The mtimes of `DESCRIPTION`,
/// `NAMESPACE`, and `INDEX` drive lazy metadata queries. The listing also
/// checks `NAMESPACE` for `exportPattern()` so the sidecar can select export
/// candidates without reading it on the main loop. Install locks, source
/// directories, and directories with non-UTF8 names are skipped.
///
/// Stable directory-name order lets [`set_installed_packages()`] skip the
/// `root.packages` write on unchanged rescans. Filesystem iteration order alone
/// is unspecified.
pub(crate) fn list_library(path: &Path) -> Vec<InstalledPackageEntry> {
    // renv libraries link each package directory into renv's global cache
    // (symlinks on Unix, junctions on Windows). Without `follow_links()`,
    // `file_type()` reports the link rather than a directory and the package is
    // skipped. `entry.path()` stays the link path inside the library, matching
    // what R reports for the installed package.
    let walker = WalkDir::new(path)
        .max_depth(1)
        .min_depth(1)
        .follow_links(true)
        .sort_by_file_name();

    let mut packages = Vec::new();
    for entry in walker {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let Some(package) = read_installed_package(entry.path()) else {
            continue;
        };
        packages.push(package);
    }
    packages
}

fn read_installed_package(package_dir: &Path) -> Option<InstalledPackageEntry> {
    if !is_installed_package(package_dir) {
        return None;
    }
    let description_file = package_dir.join("DESCRIPTION");

    let name = package_dir.file_name()?.to_str()?.to_string();
    let description_revision = file_revision(&description_file);
    let namespace_path = package_dir.join("NAMESPACE");
    let namespace_revision = file_revision(&namespace_path);
    let has_export_patterns = namespace_has_export_patterns(&namespace_path);
    let index_revision = file_revision(&package_dir.join("INDEX"));
    let description_path = FilePath::from_path_buf(description_file)?;

    Some(InstalledPackageEntry {
        name,
        description_path,
        description_revision,
        namespace_revision,
        has_export_patterns,
        // Don't mistake a permission error for an absent index: let the
        // sidecar attempt the read and report its outcome.
        has_lazy_data_index: package_dir
            .join("data/Rdata.rds")
            .try_exists()
            .unwrap_or(true),
        index_revision,
    })
}

fn namespace_has_export_patterns(path: &Path) -> Option<bool> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(false),
        Err(err) => {
            log::error!("Failed to read `{}`: {err:?}", path.display());
            return None;
        },
    };

    Some(Namespace::contains_export_pattern(&text))
}

/// Reconcile `root.packages` with [`list_library()`]'s entries, reusing
/// [`Package`] entities by `DESCRIPTION` path through [`oak_db::IdentityMap`]
/// and writing only changed inputs.
///
/// Preserve `files` and `scripts` fetched for the current `DESCRIPTION`
/// revision ([`Package::sources_revision()`]). The listing cannot reconstruct
/// them, and [`upsert_package()`](crate::inputs::upsert_package) would replace
/// them with empty lists.
///
/// [`upsert_package_metadata()`] invalidates sidecar facts made obsolete by
/// each observation. Only an install change clears stubs, and it also makes
/// sources stale by the source revision rule above. An installed `INDEX`
/// change at an unchanged `DESCRIPTION` revision clears lazy names and exports
/// but keeps stubs and fetched sources. [`clear_stale_sources()`] clears only
/// sources and scripts, so unfetched sources do not cause stub loss on each
/// rescan. The LSP source scheduler requests sources for the current revision.
///
/// Changes in package identity or revisions also invalidate exports for `base`
/// and pattern packages in libraries whose home environment lists this root.
///
/// Removed packages leave `root.packages`. Their sources are cleared with
/// [`clear_package_contents()`] unless a workspace root has adopted the
/// package. The cleared files become invisible to analysis, and the caller
/// keeps open buffers visible with
/// [`crate::inputs::keep_open_files_visible()`].
pub(crate) fn set_installed_packages<DB: Db + DbInputs>(
    db: &mut DB,
    root: Root,
    entries: Vec<InstalledPackageEntry>,
) {
    let mut stale: Vec<Package> = Vec::new();
    let mut packages: Vec<Package> = Vec::with_capacity(entries.len());

    // Compare before metadata writes, or an upgrade would go undetected and
    // other packages could retain exports computed against the old dependency.
    let installs_changed = root.packages(db).len() != entries.len() ||
        root.packages(db)
            .iter()
            .zip(&entries)
            .any(|(&package, entry)| {
                package.description_path(db) != &entry.description_path ||
                    package.name(db) != &entry.name ||
                    package.description_revision(db) != entry.description_revision ||
                    package.namespace_revision(db) != entry.namespace_revision ||
                    package.index_revision(db) != Some(entry.index_revision)
            });
    for entry in entries {
        let InstalledPackageEntry {
            name,
            description_path,
            description_revision,
            namespace_revision,
            has_export_patterns,
            has_lazy_data_index,
            index_revision,
        } = entry;
        let package = upsert_package_metadata(db, PackageObservation {
            description_path,
            name,
            description_revision,
            namespace_revision,
            install: Some(InstallObservation {
                index_revision,
                has_lazy_data_index,
                has_export_patterns,
            }),
        });

        if package.sources_revision(db) != Some(description_revision) {
            stale.push(package);
        }
        packages.push(package);
    }

    clear_stale_sources(db, &stale);

    if installs_changed {
        let mut affected = Vec::new();
        for &library in db.library_roots().roots(db) {
            if library
                .home_environment(db)
                .status(db)
                .library_roots()
                .contains(&root)
            {
                affected.extend(library.packages(db).iter().copied().filter(|package| {
                    package.name(db) == "base" || package.has_installed_export_patterns(db)
                }));
            }
        }
        for package in affected {
            invalidate_package_facts(db, package, FactChange::LibraryContext);
        }
    }

    if root.packages(db) == &packages {
        return;
    }

    let removed: Vec<Package> = root
        .packages(db)
        .iter()
        .filter(|package| !packages.contains(package))
        .copied()
        .collect();
    root.set_packages(db).to(packages);

    // Library and workspace roots list disjoint directories (see
    // `is_installed_package()`), so a surviving holder is a workspace root
    // whose listing overlaps this one's. A directory that turns from an
    // installed package into a source checkout is held by both for a while:
    // the workspace rescan adopts the library's `Package` through
    // `oak_db::IdentityMap` and fills its files, and only this rescan drops it
    // from the library. Those files belong to the workspace scan, which
    // recorded the adoption by writing `index_revision = None`.
    //
    // A workspace can also still list a package that this library observed
    // last, because a library entry event rescans only the library. That
    // workspace never adopted the install, so its facts are torn down here.
    // Otherwise a reinstall with the same `DESCRIPTION` mtime would look like
    // an unchanged install and revive them.
    let dropped: Vec<Package> = removed
        .into_iter()
        .filter(|package| package.is_observed_install(db) || db.root_by_package(*package).is_none())
        .collect();
    clear_package_contents(db, &dropped);
}

/// Clear sources and scripts not fetched for the current `DESCRIPTION`
/// revision and reset [`Package::sources_revision()`]. Preserve generated
/// files, because unfetched sources leave [`Package::sources_revision()`] at
/// `None` on every listing.
fn clear_stale_sources<DB: Db + DbInputs>(db: &mut DB, packages: &[Package]) {
    for &pkg in packages {
        if pkg.sources_revision(db).is_some() {
            pkg.set_sources_revision(db).to(None);
        }

        replace_package_membership(db, pkg, |db| {
            pkg.set_source_files(db, Vec::new());
            if !pkg.scripts(db).is_empty() {
                pkg.set_scripts(db).to(Vec::new());
            }
        });
    }
}
