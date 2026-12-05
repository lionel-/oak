//! Filesystem-level R package discovery. Pure I/O, no salsa access. Reused by
//! both the library scanner (which walks the package folders of a library
//! directory) and the workspace scanner (which walks the workspace tree looking
//! for `DESCRIPTION` files at any depth).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use aether_path::FilePath;
use filetime::FileTime;
use ignore::WalkBuilder;
use oak_db::classify_in_package;
use oak_db::FileRevision;
use oak_db::PackagePlacement;
use oak_db::RdFile;
use oak_package_metadata::description::Description;
use oak_r_versions::PIN_FILES;
use stdext::result::ResultExt;

use crate::cache_exclusion::CacheExclusion;
use crate::inputs::FileEntry;

/// One package discovered on disk: its `DESCRIPTION`-derived metadata
/// plus the R files under `R/`, plus any package-internal R files in
/// `tests/`, `inst/`, etc. (populated only by the workspace scanner).
#[derive(Debug)]
pub(crate) struct PackageEntry {
    /// URL of the `DESCRIPTION` file. This is the identity key for the
    /// `Package` entity: the same path produces the same entity across
    /// rescans, even when the package's version or files change. So a
    /// version bump updates the existing entity in place rather than
    /// minting a new one (see `Package::description_path`). The `name`
    /// can't serve as identity because two packages can declare the
    /// same `Package:` field, and dedup picks one of them per root.
    pub description_path: FilePath,
    pub name: String,
    /// Mtime of `DESCRIPTION`, stat'd during the walk. Drives the lazy
    /// `Package::description()` query (and `version` / `collation` on top).
    pub description_revision: FileRevision,
    /// See [PackageEntry::description_revision]
    pub namespace_revision: FileRevision,
    /// `R/*.R` files: the package's loadable namespace.
    pub files: Vec<FileEntry>,
    /// R files inside the package directory but outside `R/`: tests/,
    /// inst/, vignettes/, data-raw/. They get LSP analysis but aren't
    /// loaded with the package. Empty for library packages (the library
    /// scanner doesn't recurse into pkg_dir for these).
    pub scripts: Vec<FileEntry>,
    pub collation: Option<Vec<String>>,
    /// Saved Rd files, empty unless the scan indexes them. See
    /// [`read_rd_files()`].
    pub rd: RdFiles,
}

/// A package's saved Rd topics and local macro files, as classified by
/// [`classify_rd_file()`].
#[derive(Debug, Default)]
pub(crate) struct RdFiles {
    pub topics: Vec<RdFile>,
    pub macros: Vec<RdFile>,
}

/// Read a package's `DESCRIPTION` for its name and `Collate:` order, and stat
/// `DESCRIPTION` / `NAMESPACE` for their revisions. Returns `None` if
/// `DESCRIPTION` is missing or malformed. The returned entry has empty `files`
/// and `scripts`; callers fill those separately.
///
/// `NAMESPACE` is only stat'd here, never read or parsed. The lazy
/// [`oak_db::Package::namespace`] query does the parse. `DESCRIPTION` is read
/// and parsed because the walk needs the `Package:` name (the workspace
/// directory name isn't authoritative, unlike an installed package's folder
/// name) and the `Collate:` order to sort
/// `R/*.R`. The parsed `collation` only orders this walk's files. It isn't
/// pushed to salsa. [`oak_db::Package::version`] and
/// [`oak_db::Package::collation`] re-read `DESCRIPTION` lazily off the
/// revision.
///
/// Workspace-only: [`read_workspace_package`] wraps this and discovers sources
/// by walking the tree. The library scanner skips it entirely and registers
/// installed packages without reading `DESCRIPTION` (it takes the name from
/// the directory).
pub(crate) fn read_package_metadata(package_dir: &Path) -> Option<PackageEntry> {
    let description_file = package_dir.join("DESCRIPTION");
    let description_text = fs::read_to_string(&description_file).ok()?;
    let description = Description::parse(&description_text).log_err()?;

    let description_revision = file_revision(&description_file);
    let namespace_revision = file_revision(&package_dir.join("NAMESPACE"));
    let description_path = FilePath::from_path_buf(description_file)?;

    let collation = description.collate();

    Some(PackageEntry {
        description_path,
        name: description.name,
        description_revision,
        namespace_revision,
        files: Vec::new(),
        scripts: Vec::new(),
        collation,
        rd: RdFiles::default(),
    })
}

pub(crate) fn is_r_file(path: &Path) -> bool {
    path.is_file() && oak_core::is_r_file(path)
}

/// Walk a workspace root for its packages: every directory that contains a
/// `DESCRIPTION`, at any depth.
///
/// For each package:
/// - `pkg.files` is `{pkg_dir}/R/*.R` (the loadable namespace).
/// - `pkg.scripts` is every other `.R` file under `pkg_dir/` (tests/,
///   inst/, vignettes/, data-raw/, etc.).
///
/// - `pkg.rd` lists the saved Rd files when `index_rd` is set.
///
/// If two `DESCRIPTION` files in the workspace declare the same `Package:`
/// name, the one whose directory sorts first wins and the rest are dropped with
/// a warn log. See [`dedup_packages_by_name`] for the rationale.
pub(crate) fn scan_workspace_packages(
    root: &Path,
    cache: Option<&CacheExclusion>,
    index_rd: bool,
) -> Vec<PackageEntry> {
    let mut description_dirs = collect_description_dirs(root, cache);
    description_dirs.sort();

    let pairs: Vec<(PathBuf, PackageEntry)> = description_dirs
        .iter()
        .filter_map(|dir| {
            read_workspace_package(dir, cache, index_rd).map(|pkg| (dir.clone(), pkg))
        })
        .collect();

    dedup_packages_by_name(pairs)
}

/// Read a workspace package: metadata plus a single gitignore-aware walk of
/// `package_dir` that classifies every `.R` file through [`classify_in_package`].
///
/// `R/*.R` lands in `files` (sorted by basename, the order R loads a flat `R/`
/// in), everything else under the package lands in `scripts`, and files nested
/// below `R/` are dropped. Honouring `.gitignore` here is what keeps `R/` files
/// and scripts consistent: both come out of the same walk, so a gitignored R
/// file is excluded either way.
fn read_workspace_package(
    package_dir: &Path,
    cache: Option<&CacheExclusion>,
    index_rd: bool,
) -> Option<PackageEntry> {
    let mut package = read_package_metadata(package_dir)?;

    let mut files: Vec<(PathBuf, FileEntry)> = Vec::new();
    let mut scripts: Vec<FileEntry> = Vec::new();

    for entry in workspace_walker(package_dir, cache).flatten() {
        let path = entry.path();
        if !is_r_file(path) {
            continue;
        }
        let placement = classify_in_package(package_dir, path);
        if placement == PackagePlacement::Skip {
            continue;
        }

        let Some(file_path) = FilePath::from_path_buf(path.to_path_buf()) else {
            log::warn!("Skipping R file, can't build a URL: {}", path.display());
            continue;
        };
        let file = FileEntry {
            path: file_path,
            revision: file_revision(path),
        };

        if placement == PackagePlacement::File {
            files.push((path.to_path_buf(), file));
        } else {
            scripts.push(file);
        }
    }

    // `package.files` supplies cross-file lookup order, so a file sees only its
    // predecessors. `Collate:` supplies that order explicitly. Without it,
    // `tools:::.install_package_code_files()` forces `LC_COLLATE=C` and lists
    // `R/` in byte order. Files omitted from `Collate:` are not loaded into the
    // namespace and become `scripts`.
    let (loadable, leftover) = match package.collation.as_deref() {
        Some(order) => order_by_collation(files, order),
        None => order_alphabetically(files),
    };
    scripts.extend(leftover);

    package.files = loadable;
    package.scripts = scripts;
    if index_rd {
        package.rd = read_rd_files(package_dir, cache);
    }

    Some(package)
}

/// Watcher globs for the paths [`rd_package_dir()`] accepts. Clients that
/// report a removed directory without its files still deliver the directory
/// event.
pub const RD_WATCHER_GLOBS: [&str; 5] = [
    "**/man/*.[Rr][Dd]",
    "**/{man,help}/macros/*.[Rr][Dd]",
    "**/man",
    "**/help",
    "**/{man,help}/macros",
];

/// The role of an Rd file in its package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdKind {
    /// A help topic directly under `man/`.
    Topic,
    /// A local macro file under `man/macros/` or `help/macros/`.
    Macro,
}

/// The package-relative directories that hold indexed Rd files or their
/// directories.
const RD_DIRS: [&str; 4] = ["man", "help", "man/macros", "help/macros"];

/// Classify a path in the package at `package_dir` as an Rd topic directly
/// under `man/`, a local macro file directly under `man/macros/` or
/// `help/macros/`, or neither. The extension is matched ignoring ASCII case.
///
/// Discovery ([`read_rd_files()`]) and watcher updates share this rule. Neither
/// reads the file here, and callers check that it is a regular file.
pub(crate) fn classify_rd_file(package_dir: &Path, path: &Path) -> Option<RdKind> {
    if !has_rd_extension(path) {
        return None;
    }
    let parent = path.strip_prefix(package_dir).ok()?.parent()?;
    if parent == Path::new("man") {
        Some(RdKind::Topic)
    } else if parent == Path::new("man/macros") || parent == Path::new("help/macros") {
        Some(RdKind::Macro)
    } else {
        None
    }
}

/// The directory whose Rd listing a watcher event on `path` can change, judged
/// from the path alone. That is the directory above a file that
/// [`classify_rd_file()`] would accept, or above `man/`, `help/` or one of
/// their `macros/` directories. The directory isn't necessarily a package.
pub(crate) fn rd_package_dir(path: &Path) -> Option<&Path> {
    let is_file = has_rd_extension(path);
    let dir = if is_file { path.parent()? } else { path };
    let name = dir.file_name()?;
    let parent = dir.parent()?;
    if name == "man" || (name == "help" && !is_file) {
        return Some(parent);
    }
    let in_rd_dir = parent
        .file_name()
        .is_some_and(|parent_name| parent_name == "man" || parent_name == "help");
    if name == "macros" && in_rd_dir {
        return parent.parent();
    }
    None
}

fn has_rd_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rd"))
}

/// List the saved Rd files of the package at `package_dir` from disk.
///
/// Walks the package directory with the workspace walker, pruned to `man/`,
/// `help/` and their `macros/` directories. Starting at the package directory
/// subjects those directories to ignore rules, as in the rest of the package
/// scan, and ignored and hidden entries are skipped. Discovery and watcher
/// updates both list Rd files with this function, so they agree on which files
/// are indexed.
pub(crate) fn read_rd_files(package_dir: &Path, cache: Option<&CacheExclusion>) -> RdFiles {
    let mut rd = RdFiles::default();
    let root = package_dir.to_path_buf();
    let keep_dir = move |dir: &Path| {
        dir.strip_prefix(&root)
            .is_ok_and(|relative| RD_DIRS.iter().any(|rd_dir| relative == Path::new(rd_dir)))
    };
    for entry in pruned_workspace_walker(package_dir, cache, keep_dir).flatten() {
        let path = entry.path();
        let Some(kind) = classify_rd_file(package_dir, path) else {
            continue;
        };
        // Follows symlinks, like `is_r_file()` and the watcher's disk check.
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(file_path) = FilePath::from_path_buf(path.to_path_buf()) else {
            log::warn!("Skipping Rd file, can't build a URL: {}", path.display());
            continue;
        };
        let file = RdFile {
            path: file_path,
            revision: metadata_revision(&metadata),
        };
        match kind {
            RdKind::Topic => rd.topics.push(file),
            RdKind::Macro => rd.macros.push(file),
        }
    }
    rd
}

/// Walk `directory`, collecting `.R` files
///
/// `.R` files are split into either `files` or `scripts` based on `collation`,
/// matching [read_workspace_package()].
///
/// The `directory` is not walked recursively. We expect that this is a flat directory of
/// `.R` files.
pub(crate) fn read_package_sources(
    directory: &Path,
    collation: Option<&[String]>,
) -> (Vec<FileEntry>, Vec<FileEntry>) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        // A data-only package has no `R/`. `datasets` is always on the search
        // path, so this is the common case, not an error.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(err) => {
            log::warn!(
                "Cannot read sources directory {}: {err:?}",
                directory.display()
            );
            return (Vec::new(), Vec::new());
        },
    };

    let mut files: Vec<(PathBuf, FileEntry)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !is_r_file(&path) {
            continue;
        }
        let Some(file_path) = FilePath::from_path_buf(path.clone()) else {
            log::warn!("Skipping R file, can't build a URL: {}", path.display());
            continue;
        };
        let revision = file_revision(&path);
        files.push((path, FileEntry {
            path: file_path,
            revision,
        }));
    }

    match collation {
        Some(order) => order_by_collation(files, order),
        None => order_alphabetically(files),
    }
}

/// Split the package's `R/*.R` files into `(loadable, leftover)` using the
/// `Collate:` directive: `loadable` is the listed files in that order, and
/// `leftover` is the R/ files not listed. Logs mismatches in either direction:
/// `Collate:` entries with no file on disk, and R/ files absent from `Collate:`
/// (which become standalone scripts, see [`read_workspace_package`]).
///
/// TODO(diagnostics): surface these as LSP diagnostics on `DESCRIPTION`
/// instead of just log lines.
fn order_by_collation(
    files: Vec<(PathBuf, FileEntry)>,
    order: &[String],
) -> (Vec<FileEntry>, Vec<FileEntry>) {
    let mut by_name: HashMap<String, (PathBuf, FileEntry)> = HashMap::with_capacity(files.len());
    for (path, file) in files {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            log::warn!("Skipping R file with non-UTF8 basename: {}", path.display());
            continue;
        };
        by_name.insert(name.to_string(), (path, file));
    }

    let mut loadable = Vec::with_capacity(order.len());
    for name in order {
        match by_name.remove(name) {
            Some((_, file)) => loadable.push(file),
            None => {
                log::warn!("`Collate:` lists `{name}` but no matching file is present under `R/`")
            },
        }
    }

    // Anything left in `by_name` is on disk but not in `Collate:`. R won't load
    // it into the namespace, so it can't go in `files`; keep it as a standalone
    // script instead of dropping it. Sorted for a deterministic order.
    let mut leftover: Vec<(PathBuf, FileEntry)> = by_name.into_values().collect();
    leftover.sort_by_cached_key(|(path, _)| basename_key(path));
    for (path, _) in &leftover {
        log::warn!(
            "R file `{}` is not listed in `Collate:`; treating it as a standalone \
             script (R will not load it into the namespace)",
            path.display(),
        );
    }

    (
        loadable,
        leftover.into_iter().map(|(_, file)| file).collect(),
    )
}

/// Without `Collate:`, every `R/` file is loadable in raw basename byte order.
fn order_alphabetically(mut files: Vec<(PathBuf, FileEntry)>) -> (Vec<FileEntry>, Vec<FileEntry>) {
    files.sort_by_cached_key(|(path, _)| basename_key(path));
    (
        files.into_iter().map(|(_, file)| file).collect(),
        Vec::new(),
    )
}

/// Raw basename byte-order key for R's `LC_COLLATE=C` package installation.
/// `AllGenerics.R` precedes `aaa-utils.R`, letting S4 packages load generics
/// before methods.
fn basename_key(path: &Path) -> Option<std::ffi::OsString> {
    path.file_name().map(|name| name.to_os_string())
}

/// Walk a workspace root for its top-level scripts: every `.R` file that isn't
/// inside a package directory.
///
/// Package-internal files belong to their package (`R/*.R` as `files`, the rest
/// as `scripts`), so we skip any `.R` file under a directory that has a
/// `DESCRIPTION`. We re-derive those directories here rather than taking them
/// from [`scan_workspace_packages`]: that keeps the two scans independent, and
/// it excludes the losing side of a same-name package duplicate too. That loser
/// is dropped by `scan_workspace_packages`, but its files are still package
/// internals, not loose scripts. The walk is filename-only, so it's cheap next
/// to reading every script's contents.
pub(crate) fn scan_workspace_scripts(
    root: &Path,
    cache: Option<&CacheExclusion>,
) -> Vec<FileEntry> {
    let package_dirs = collect_description_dirs(root, cache);
    collect_scripts(root, &package_dirs, cache)
}

/// R startup files that identify [`oak_db::Root::environment_dirs()`].
const STARTUP_SENTINELS: [&str; 2] = [".Rprofile", ".Renviron"];

/// File names used to identify [`oak_db::Root::environment_dirs()`]: R startup
/// files, and R version pin files, so a nested project whose only marker is
/// its lock file (a fresh clone before activation) gets its own environment.
fn environment_sentinels() -> impl Iterator<Item = &'static str> {
    STARTUP_SENTINELS.iter().chain(PIN_FILES).copied()
}

/// Compares ignoring ASCII case. On a case-insensitive volume,
/// [`is_environment_dir()`] finds `.rprofile` through its `.Rprofile` probe, so
/// an event for `.rprofile` must count as a sentinel event too. On a
/// case-sensitive volume this only costs an unneeded rescan.
pub fn is_environment_sentinel(file_name: &str) -> bool {
    environment_sentinels().any(|sentinel| sentinel.eq_ignore_ascii_case(file_name))
}

pub(crate) fn is_environment_dir(dir: &Path) -> bool {
    environment_sentinels().any(|sentinel| dir.join(sentinel).is_file())
}

/// Find environment directories without traversing hidden or ignored directories.
///
/// Probe visited directories for sentinels because the walker excludes the
/// hidden `.Rprofile` and `.Renviron`. Disabling that filter would also traverse
/// `.git/` and other hidden directories.
pub(crate) fn scan_workspace_environment_dirs(
    root: &Path,
    cache: Option<&CacheExclusion>,
) -> Vec<FilePath> {
    let mut dirs: Vec<PathBuf> = workspace_walker(root, cache)
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
        })
        .map(|entry| entry.into_path())
        .filter(|dir| is_environment_dir(dir))
        .collect();
    dirs.sort();

    dirs.into_iter()
        .filter_map(FilePath::from_path_buf)
        .collect()
}

/// Keep the first occurrence of each `Package:` name, dropping duplicates with
/// a warn log naming both directories.
///
/// `Package` identity is the `DESCRIPTION` path, so two same-name packages
/// would get two entities, but the name index used by package lookup keeps one
/// package per name in a root and would silently keep the later one. Dropping
/// the duplicate here makes the choice explicit and logged. First-wins gives a
/// stable, predictable outcome at the cost of ignoring one of the two.
fn dedup_packages_by_name(pairs: Vec<(PathBuf, PackageEntry)>) -> Vec<PackageEntry> {
    let mut winners: HashMap<String, PathBuf> = HashMap::new();
    let mut packages: Vec<PackageEntry> = Vec::with_capacity(pairs.len());

    for (dir, pkg) in pairs {
        if let Some(existing) = winners.get(&pkg.name) {
            log::warn!(
                "Duplicate package name `{name}` in workspace: keeping {first}, skipping {dup}",
                name = pkg.name,
                first = existing.display(),
                dup = dir.display(),
            );
            continue;
        }
        winners.insert(pkg.name.clone(), dir);
        packages.push(pkg);
    }

    packages
}

/// Walk `root` and return every directory that contains a `DESCRIPTION`
/// file.
fn collect_description_dirs(root: &Path, cache: Option<&CacheExclusion>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in workspace_walker(root, cache).flatten() {
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if entry.file_name() != "DESCRIPTION" {
            continue;
        }
        if let Some(parent) = entry.path().parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    dirs
}

/// Collect `*.R` files anywhere under `root` that aren't inside any package
/// directory. Files inside `pkg_dir/R/` are owned by that package; files
/// elsewhere in `pkg_dir` (tests/, inst/, etc.) are skipped entirely to avoid
/// double-registering package-internal R sources as workspace scripts.
fn collect_scripts(
    root: &Path,
    package_dirs: &[PathBuf],
    cache: Option<&CacheExclusion>,
) -> Vec<FileEntry> {
    let mut scripts = Vec::new();
    for entry in workspace_walker(root, cache).flatten() {
        let path = entry.path();
        if !is_r_file(path) {
            continue;
        }
        if package_dirs.iter().any(|pkg| path.starts_with(pkg)) {
            continue;
        }
        let Some(file_path) = FilePath::from_path_buf(path.to_path_buf()) else {
            continue;
        };
        scripts.push(FileEntry {
            path: file_path,
            revision: file_revision(path),
        });
    }
    scripts
}

/// The file's last-modification time as a [`FileRevision`], or
/// [`FileRevision::zero`] if the metadata can't be read. A zero revision means
/// the next `source_text` still reads disk, it just doesn't get re-invalidated
/// until a real mtime lands.
///
/// We go through `filetime::FileTime::from_last_modification_time` rather than
/// `std::fs::Metadata::modified` to match ty: `FileTime` carries signed
/// seconds, so a pre-epoch mtime stays distinct instead of collapsing onto the
/// `zero()` sentinel the way a `SystemTime` before `UNIX_EPOCH` would.
pub(crate) fn file_revision(path: &Path) -> FileRevision {
    fs::metadata(path)
        .map(|metadata| metadata_revision(&metadata))
        .unwrap_or_else(|_| FileRevision::zero())
}

/// See [`file_revision()`].
fn metadata_revision(metadata: &fs::Metadata) -> FileRevision {
    FileRevision::from(FileTime::from_last_modification_time(metadata))
}

/// Build a directory walker for workspace discovery.
///
/// Uses the `ignore` crate's default `WalkBuilder`, which honours `.gitignore`
/// / `.ignore` and skips hidden directories. Matches the ty / Astral / ruff
/// convention.
///
/// The walker also prunes installed packages ([`is_installed_package()`]),
/// including a root that is one, so a library inside the workspace contributes
/// no workspace packages or scripts even when nothing ignores it: a
/// project-local `lib/`, or a copied `renv/library/` in a project without git.
/// Symlinked package entries, as renv creates by default, are never walked
/// because the walker doesn't follow links. Pruned packages belong to no root
/// when their library isn't on the library paths.
///
/// Prune Oak's cache so scanning a workspace does not move fetched files
/// out of their library packages. The hidden-directory filter alone misses
/// a non-hidden cache path and does not protect a root opened inside the
/// cache. Apply [`CacheExclusion::contains()`] to the root as well as the
/// directories the walk encounters.
///
/// rust-analyzer takes the opposite approach: walk everything, hardcoded
/// exclusions for `.git` and `target`. We may want to revisit if the implicit
/// `.gitignore` filtering surprises users, in which case the natural next step
/// is an opt-out config (similar to ty's `respect-ignore-files`) and / or a
/// hardcoded exclusion list.
fn workspace_walker(root: &Path, cache: Option<&CacheExclusion>) -> ignore::Walk {
    pruned_workspace_walker(root, cache, |_| true)
}

/// [`workspace_walker()`], also pruning the directories below `root` for which
/// `keep_dir` returns `false`.
fn pruned_workspace_walker(
    root: &Path,
    cache: Option<&CacheExclusion>,
    keep_dir: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> ignore::Walk {
    let is_cached = {
        let cache = cache.cloned();
        move |path: &Path| cache.as_ref().is_some_and(|cache| cache.contains(path))
    };

    // `filter_entry()` does not run on the root. Cap the depth at zero to
    // keep the root's children out while still yielding the root entry.
    let skip_root = is_cached(root) || is_installed_package(root);

    let mut builder = WalkBuilder::new(root);
    builder.filter_entry(move |entry| {
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        let path = entry.path();
        !(is_dir && (!keep_dir(path) || is_cached(path) || is_installed_package(path)))
    });
    if skip_root {
        builder.max_depth(Some(0));
    }

    builder.build()
}

/// Whether `dir` is an installed package rather than package sources: it has a
/// `DESCRIPTION` and `Meta/package.rds`. `library()` rejects a directory
/// without `Meta/package.rds` as "not a valid installed package", so this is
/// R's own criterion.
///
/// This predicate partitions packages between root kinds. Library listing
/// ([`crate::library::list_library()`]) accepts exactly these directories and
/// the workspace walk ([`workspace_walker()`]) prunes exactly these, so each
/// `DESCRIPTION` belongs to either library roots or workspace roots. Installed
/// packages get their sources from the LSP source fetcher, because an installed
/// `R/` holds a lazy-load database rather than `.R` files.
///
/// Requiring `DESCRIPTION` keeps the prune in step with the watcher's
/// `classify()`, which places a file by its nearest `DESCRIPTION` ancestor.
pub(crate) fn is_installed_package(dir: &Path) -> bool {
    dir.join("DESCRIPTION").is_file() && dir.join("Meta").join("package.rds").is_file()
}
