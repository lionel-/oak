//! Surgical single-file updates from file-watcher events.
//!
//!
//! Dispatch (`DESCRIPTION`, `.Rprofile`, and `.Renviron` rescans vs surgical
//! add/remove, plus mid-scan buffering) lives on [`crate::ScanScheduler`]. This module just exposes
//! [`add_watched_file`] / [`remove_watched_file`] for the scheduler to call
//! after it has decided a single event can apply surgically against the live
//! root, and [`sync_watched_rd`] for hosts that index Rd files.

use aether_path::FilePath;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use oak_db::classify_in_package;
use oak_db::Db;
use oak_db::DbInputs;
use oak_db::File;
use oak_db::Package;
use oak_db::PackagePlacement;
use oak_db::Root;
use rustc_hash::FxHashSet;
use salsa::Setter;
use same_file::is_same_file;

use crate::cache_exclusion::CacheExclusion;
use crate::inputs::remove_from_orphan;
use crate::inputs::remove_from_pkg_files;
use crate::inputs::upsert_root_file;
use crate::inputs::with_cow_filter;
use crate::inputs::with_cow_push;
use crate::inputs::FileEntry;
use crate::packages::file_revision;
use crate::packages::is_r_file;
use crate::packages::rd_package_dir;
use crate::packages::read_rd_files;

/// Sync a watched R file with disk and all containing workspace roots.
///
/// New files use the scanner's placement rules within each root, except that
/// `Collate` is not consulted. A new file directly under a package's `R/`
/// directory enters `pkg.files` even if `Collate` omits it. A rescan applies
/// the `Collate` restriction.
///
/// Existing files keep their entity, package placement, and editor override.
/// Their disk revision is refreshed, and missing `root.scripts` memberships
/// are added. Nested roots share file entities but can have different scan
/// results, so an existing entity does not imply membership in every root.
///
/// Files in `OrphanRoot` count as new, though they keep their entity and
/// editor override.
pub(crate) fn add_watched_file<DB: Db + DbInputs>(db: &mut DB, path: FilePath) {
    let Some(fs_path) = path.as_path() else {
        log::warn!("Skipping add_watched_file: URL is not a file path");
        return;
    };

    let revision = file_revision(fs_path.as_std_path());

    // A file can belong to a package in an outer root and to `root.scripts`
    // in an inner root, where the package directory lies outside the root.
    let placements: Vec<Placement> = workspace_roots_containing(db, fs_path)
        .into_iter()
        .filter_map(|root| classify(db, root, fs_path))
        .collect();

    // A file only `OrphanRoot` holds (an open buffer no root lists yet) is
    // placed like a new file. `upsert_root_file()` reuses its entity, keeps its
    // editor override, and takes it out of `OrphanRoot`.
    let existing = db
        .file_by_path(&path)
        .filter(|file| !db.orphan_root().files(db).contains(file));
    if let Some(existing) = existing {
        // Duplicate watcher events can report the same mtime. Avoid invalidating
        // `source_text()` when the disk revision has not changed.
        if existing.revision(db) != revision {
            existing.set_revision(db).to(revision);
        }
        // Preserve the scanner's package placement. `classify()` ignores
        // `Collate`, so applying its package placement could also add a file
        // omitted by `Collate` to `pkg.files` when it is already in `pkg.scripts`.
        // Only `root.scripts` memberships need repair because nested roots share
        // `Package` entities.
        for placement in placements {
            let Placement::Script(root) = placement else {
                continue;
            };
            if !root_script_set(db, root).contains(&existing) {
                append_to_container(db, existing, placement);
            }
        }
        return;
    }

    if placements.is_empty() {
        // The URL isn't an R file, falls outside every workspace, or lives
        // in a package subdir we don't track (e.g. nested under `R/`).
        return;
    }

    // `File` has a single package backpointer. Point it at the package whose
    // container lists the file, if any, so `remove_watched_file()` finds it.
    let package = placements
        .iter()
        .find_map(|placement| placement.package_backpointer());
    let entry = FileEntry { path, revision };
    let file = upsert_root_file(db, package, entry);
    for placement in placements {
        append_to_container(db, file, placement);
    }
}

/// Append `file` to whichever container `placement` points at, if it
/// isn't already listed. The watcher's single-file equivalent of the
/// scanner's bulk `pkg.set_source_files()` / `root.set_scripts()` atomic replace.
fn append_to_container<DB: Db + DbInputs>(db: &mut DB, file: File, placement: Placement) {
    match placement {
        Placement::Script(root) => {
            if let Some(scripts) = with_cow_push(root.scripts(db), file) {
                root.set_scripts(db).to(scripts);
            }
        },
        Placement::PackageFile(pkg) => {
            pkg.add_source_file(db, file);
        },
        Placement::PackageScript(pkg) => {
            if let Some(scripts) = with_cow_push(pkg.scripts(db), file) {
                pkg.set_scripts(db).to(scripts);
            }
        },
    }
}

/// `root.scripts()` as a set. A batch of events for files the root already
/// lists would otherwise scan the list once per file. Cached until
/// `root.scripts` changes, which those events don't do.
#[salsa::tracked(returns(ref))]
fn root_script_set(db: &dyn Db, root: Root) -> FxHashSet<File> {
    root.scripts(db).iter().copied().collect()
}

/// Unlink a deleted file so [`oak_db::SourceDb::file_by_path()`] no longer finds it.
///
/// Package removal relies on the file's package backpointer. Other packages
/// are not searched. Root script memberships and orphan membership are removed
/// independently because the same file can appear in multiple roots.
///
/// Salsa does not support deleting inputs, so the [`File`] entity remains in
/// the graph even after its container references are removed.
pub(crate) fn remove_watched_file<DB: Db + DbInputs>(db: &mut DB, path: FilePath) {
    let Some(file) = db.file_by_path(&path) else {
        return;
    };

    if let Some(pkg) = file.package(db) {
        remove_from_pkg_files(db, pkg, file);
        file.set_package(db).to(None);
    }
    for &root in &db.workspace_roots().roots(db).clone() {
        if let Some(scripts) = with_cow_filter(root.scripts(db), file) {
            root.set_scripts(db).to(scripts);
        }
    }
    remove_from_orphan(db, file);
}

/// Relist the indexed Rd files of each package in `roots` whose Rd listing a
/// path in `paths` can change (see [`rd_package_dir()`]).
///
/// Each such package is relisted once per batch from disk with
/// [`read_rd_files()`], as in discovery, whatever the paths report. Watcher
/// updates therefore agree with discovery on ignored and hidden files and on
/// stored spellings, and a removed or restored directory updates its files
/// even when the client reports only the directory.
///
/// Packages are matched by their registered directory rather than by a
/// `DESCRIPTION` on disk, so updates still apply while a package directory is
/// being removed. As in [`package_at()`], file identity is the fallback when
/// spellings differ, which also finds the package of a deleted file. Nested
/// roots share `Package` entities, and an unchanged listing writes nothing.
pub(crate) fn sync_watched_rd<DB: Db + DbInputs>(
    db: &mut DB,
    cache: Option<&CacheExclusion>,
    roots: &[(Utf8PathBuf, Root)],
    paths: &[FilePath],
) {
    let mut dirs: Vec<&Utf8Path> = Vec::new();
    for fs_path in paths.iter().filter_map(FilePath::as_path) {
        let Some(dir) = rd_package_dir(fs_path.as_std_path()).and_then(Utf8Path::from_path) else {
            continue;
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }

    let mut packages: Vec<(Package, Utf8PathBuf)> = Vec::new();
    for dir in dirs {
        let Some((pkg, pkg_dir)) = package_in_dir(db, roots, dir) else {
            continue;
        };
        if !packages.iter().any(|(seen, _)| *seen == pkg) {
            packages.push((pkg, pkg_dir));
        }
    }

    for (pkg, pkg_dir) in packages {
        let files = read_rd_files(pkg_dir.as_std_path(), cache);
        pkg.set_rd_files(db, files.topics, files.macros);
    }
}

/// The package registered in a root of `roots` at `dir`, with its registered
/// directory. Exact spellings are matched first, then file identity.
fn package_in_dir<DB: Db + DbInputs>(
    db: &DB,
    roots: &[(Utf8PathBuf, Root)],
    dir: &Utf8Path,
) -> Option<(Package, Utf8PathBuf)> {
    let packages: Vec<(Package, &Utf8Path)> = roots
        .iter()
        .filter(|(root_path, _)| dir.starts_with(root_path))
        .flat_map(|(_, root)| root.packages(db))
        .filter_map(|&pkg| {
            let pkg_dir = pkg.description_path(db).as_path()?.parent()?;
            Some((pkg, pkg_dir))
        })
        .collect();
    let exact = packages.iter().find(|(_, pkg_dir)| *pkg_dir == dir);
    let (pkg, pkg_dir) = match exact {
        Some(exact) => exact,
        None => packages
            .iter()
            .find(|(_, pkg_dir)| is_same_file(pkg_dir, dir).unwrap_or(false))?,
    };
    Some((*pkg, pkg_dir.to_path_buf()))
}

#[derive(Copy, Clone)]
enum Placement {
    Script(Root),
    PackageFile(Package),
    PackageScript(Package),
}

impl Placement {
    fn package_backpointer(self) -> Option<Package> {
        match self {
            Placement::Script(_) => None,
            Placement::PackageFile(pkg) | Placement::PackageScript(pkg) => Some(pkg),
        }
    }
}

/// Classify a file path against workspace root `root`, which contains it.
///
/// Returns the placement, or `None` if the file isn't an R file or sits
/// in a package subdir we don't track (e.g. `<pkg>/R/subdir/` nested
/// below the flat namespace).
fn classify<DB: Db + DbInputs>(db: &DB, root: Root, path: &Utf8Path) -> Option<Placement> {
    if !is_r_file(path.as_std_path()) {
        return None;
    }

    let root_path = root.path(db).as_path()?;

    // Find the nearest ancestor (within `root_path`) that contains a
    // `DESCRIPTION`. None means no package above the file, so it's a
    // top-level workspace script.
    let pkg_dir = path
        .ancestors()
        .skip(1)
        .take_while(|ancestor| ancestor.starts_with(root_path))
        .find(|ancestor| ancestor.join("DESCRIPTION").is_file());

    let Some(pkg_dir) = pkg_dir else {
        return Some(Placement::Script(root));
    };

    let pkg = package_at(db, root, &pkg_dir.join("DESCRIPTION"))?;

    match classify_in_package(pkg_dir.as_std_path(), path.as_std_path()) {
        PackagePlacement::File => Some(Placement::PackageFile(pkg)),
        PackagePlacement::Script => Some(Placement::PackageScript(pkg)),
        PackagePlacement::Skip => None,
    }
}

/// Match by `DESCRIPTION`, not package name, to avoid assigning a file to a
/// different directory with the same package name. Each root retains one
/// package per name, and nested roots can retain different directories.
///
/// File identity is the fallback when path spellings differ. On APFS, an NFC
/// watcher path can name the same file as the scan's NFD path, so path equality
/// alone would leave the file unassigned.
fn package_at<DB: Db + DbInputs>(db: &DB, root: Root, description: &Utf8Path) -> Option<Package> {
    let packages = root.packages(db);
    let exact = packages
        .iter()
        .find(|pkg| pkg.description_path(db).as_path() == Some(description));
    if let Some(&pkg) = exact {
        return Some(pkg);
    }
    packages
        .iter()
        .find(|pkg| {
            pkg.description_path(db)
                .as_path()
                .is_some_and(|registered| is_same_file(registered, description).unwrap_or(false))
        })
        .copied()
}

fn workspace_roots_containing<DB: Db + DbInputs>(db: &DB, path: &Utf8Path) -> Vec<Root> {
    db.workspace_roots()
        .roots(db)
        .iter()
        .filter(|root| match root.path(db).as_path() {
            Some(root_path) => path.starts_with(root_path),
            None => false,
        })
        .copied()
        .collect()
}
