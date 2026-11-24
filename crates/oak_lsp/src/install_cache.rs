//! Separate file paths for each installed copy of a package.
//!
//! The source caches and primitive-stub cache share entries across installs
//! with the same content key. If two packages ingested those shared paths,
//! `oak_scan` would reuse the same `File` entities and move them to the
//! package that ingests them last.
//!
//! [`InstallCache`] gives each installed copy its own paths by hard-linking
//! or copying files from the shared entry. The source and sidecar handlers
//! use these paths even for the first copy. Waiting for a collision would
//! change paths when a second copy appears, invalidating analysis and
//! leaving open editors pointing at the old paths.

use std::path::Path;
use std::path::PathBuf;

use oak_cache::digest;
use oak_cache::link_files;
use oak_cache::Cache;
use oak_db::Db;
use oak_db::Package;
use stdext::result::ResultExt;

const CACHE_VERSION: &str = "v1";

/// A cache with its own capacity limit, separate from the shared caches.
///
/// The handler keeps the underlying [`Cache`] open for the session, which
/// prevents eviction while any handed-out paths are in use. A later fetch
/// recreates an entry if it was evicted between sessions.
#[derive(Debug)]
pub(crate) struct InstallCache {
    cache: Cache,
}

impl InstallCache {
    pub(crate) fn open() -> anyhow::Result<Self> {
        Ok(Self {
            cache: Cache::open(&Path::new("install").join(CACHE_VERSION))?,
        })
    }

    /// Use an explicit cache root so tests can leave the on-disk cache alone.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn open_in(root: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            cache: Cache::open_in(root)?,
        })
    }

    /// Return the entry for `install_dir` backed by files from `shared`, or
    /// `None` if it cannot be populated.
    ///
    /// Include the full `shared` path in the key to distinguish providers and
    /// cache versions. A reinstall that changes the content key gets a new
    /// per-install entry.
    pub(crate) fn entry(&self, install_dir: &Path, shared: &Path) -> Option<PathBuf> {
        // Preserve non-UTF-8 paths. `display()` could turn distinct paths into
        // the same cache key.
        let mut contents = install_dir.as_os_str().as_encoded_bytes().to_vec();
        contents.push(0);
        contents.extend_from_slice(shared.as_os_str().as_encoded_bytes());

        // The install directory's name is the package name, so editor paths
        // into the entry say which package they belong to. The digest alone
        // identifies the entry.
        let name = install_dir
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let key = format!("{name}_{digest}", digest = digest(&contents));

        if let Some(entry) = self.cache.get(&key) {
            return Some(entry);
        }

        self.cache
            .insert(&key, |entry| {
                link_files(shared, entry)?;
                Ok(true)
            })
            .log_err()
            .flatten()
    }
}

/// Identify the install by the directory containing its `DESCRIPTION`.
/// A virtual `DESCRIPTION` has no install directory.
pub(crate) fn install_dir(db: &dyn Db, package: Package) -> anyhow::Result<PathBuf> {
    let directory = package
        .description_path(db)
        .as_path()
        .and_then(|description| description.parent());
    let Some(directory) = directory else {
        return Err(anyhow::anyhow!(
            "Package {name} has no `DESCRIPTION` directory to identify its install.",
            name = package.name(db)
        ));
    };
    Ok(directory.as_std_path().to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use crate::install_cache::InstallCache;

    fn shared_entry(root: &Path) -> std::path::PathBuf {
        let shared = root.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("a.R"), "a <- 1").unwrap();
        shared
    }

    #[test]
    fn test_installs_of_one_content_key_get_distinct_entries() {
        let dir = TempDir::new().unwrap();
        let cache = InstallCache::open_in(dir.path().join("install")).unwrap();
        let shared = shared_entry(dir.path());

        let first = cache.entry(Path::new("/lib1/pkg"), &shared).unwrap();
        let second = cache.entry(Path::new("/lib2/pkg"), &shared).unwrap();

        assert_ne!(first, second);
        assert_eq!(
            std::fs::read_to_string(first.join("a.R")).unwrap(),
            "a <- 1"
        );
        assert_eq!(
            std::fs::read_to_string(second.join("a.R")).unwrap(),
            "a <- 1"
        );
    }

    #[test]
    fn test_entry_is_stable_for_one_install() {
        let dir = TempDir::new().unwrap();
        let cache = InstallCache::open_in(dir.path().join("install")).unwrap();
        let shared = shared_entry(dir.path());

        let first = cache.entry(Path::new("/lib1/pkg"), &shared).unwrap();
        let again = cache.entry(Path::new("/lib1/pkg"), &shared).unwrap();

        assert_eq!(first, again);
    }
}
