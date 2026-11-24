//! Help for installed R packages.
//!
//! [`AliasIndex`] maps help aliases to Rd topics without starting R.
//! [`HelpCache::lookup()`] searches a [`HelpTarget`] for an alias. The target
//! snapshots the installed build identities in an [`oak_ide::DocumentationTarget`].
//! It returns cached HTML, a [`HelpJob`] when rendering is needed, or
//! [`HelpLookup::NotReady`] if rendering must wait for the environment's
//! library paths.
//! [`HelpCache`] renders topics to HTML in separate R processes and stores them
//! in an [`oak_cache::Cache`] under `help/v2/` in the shared cache directory.
//! Cached topics can be read without R.
//!
//! One entry holds every topic of one package build, keyed by the build alone.
//! A render-stage `\Sexpr` runs R code during rendering and can load the
//! package's namespace, so the render runs with the library paths of the
//! environment that first asks for the build, and every environment reuses the
//! entry. Render-stage code can read the library paths directly, but in the
//! installed packages measured, its output in a fresh R process depends on them
//! only through whether the package's imports load and which versions load.
//! When they don't load in that first environment, the topics that need them
//! stay [`Topic::Failed`] until the build changes or the entry is evicted.

mod alias_index;
mod entry;
mod lookup;
mod package;
mod render;

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use oak_cache::Cache;
use oak_cache::short_hash;

pub use crate::alias_index::AliasIndex;
use crate::entry::Entry;
pub use crate::entry::PackageHelp;
pub use crate::entry::Topic;
pub use crate::lookup::HelpCandidate;
pub use crate::lookup::HelpJob;
pub use crate::lookup::HelpJobId;
pub use crate::lookup::HelpLookup;
pub use crate::lookup::HelpTarget;
pub use crate::package::InstalledPackage;

/// Bump when the manifest format, the key format or the entry layout changes.
/// Changes to the render script's output need no bump: [`key()`] hashes the
/// script.
const CACHE_VERSION: &str = "v2";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Renders and caches help for installed packages.
///
/// Reading needs no R. [`HelpCache::insert()`] takes the R executable that
/// renders.
#[derive(Debug)]
pub struct HelpCache {
    timeout: Duration,
    cache: Cache,
}

impl HelpCache {
    pub fn open() -> anyhow::Result<Self> {
        Ok(Self {
            timeout: DEFAULT_TIMEOUT,
            cache: Cache::open(&Path::new("help").join(CACHE_VERSION))?,
        })
    }

    /// Open a [`HelpCache`] at an explicit directory instead of the shared cache.
    pub fn open_in(root: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            timeout: DEFAULT_TIMEOUT,
            cache: Cache::open_in(root)?,
        })
    }

    /// Limit each render's R process to `timeout` instead of 60 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Read cached help for a package build, if its entry is complete.
    ///
    /// Never starts R or waits on a lock. Every environment reuses the entry,
    /// regardless of the library paths used to render it.
    pub fn get(&self, package: &InstalledPackage) -> Option<PackageHelp<'_>> {
        let dir = self.cache.get(&key(package))?;

        match Entry::read(dir) {
            Ok(entry) => Some(PackageHelp::new(self, entry)),
            Err(err) => {
                log::error!("Can't read cached help: {err:?}");
                None
            },
        }
    }

    /// Render and cache a package build, unless its entry already exists.
    ///
    /// This blocks while one R process runs, limited by the timeout.
    /// [`Cache::insert()`] can also wait for another process rendering the same
    /// entry. Keep this work off request-handling threads.
    ///
    /// `r` is the R executable used for rendering. `library_paths` are the
    /// environment's resolved library paths in search order, such as its
    /// `.libPaths()`. The process runs with `--vanilla` and searches the
    /// package's own library first, then `library_paths`, then the `.Library`
    /// of `r`. R appends `.Library` even when the paths end with a replacement,
    /// such as a sandbox created by renv. Returns `Ok(None)` when the script
    /// can't set R's library paths to this order.
    ///
    /// An existing entry is returned whatever `library_paths` it was rendered
    /// with, without reading the alias index, without starting R and without
    /// the identity and location checks below.
    ///
    /// Returns `Ok(None)` without starting R when the alias index is empty or
    /// missing. Before and after the R process, checks the installed name,
    /// version and `Built` against `package`, returning `Ok(None)` on a mismatch.
    ///
    /// Also returns `Ok(None)` when R would read the package from another
    /// directory than [`InstalledPackage::dir()`], as for a base package of
    /// another R installation, whose topics this R can't render.
    ///
    /// Individual topic failures are logged and cached as [`Topic::Failed`]
    /// without preventing other topics from being cached. An R run that doesn't
    /// account for every topic is an error and commits nothing.
    pub fn insert(
        &self,
        r: &Path,
        package: &InstalledPackage,
        library_paths: &[PathBuf],
    ) -> anyhow::Result<Option<PackageHelp<'_>>> {
        if let Some(help) = self.get(package) {
            return Ok(Some(help));
        }

        let dir = package.dir();
        let index = AliasIndex::read(&dir)?;
        if index.is_empty() {
            log::trace!("No help topics in '{dir}'", dir = dir.display());
            return Ok(None);
        }

        let stems: Vec<&str> = index.stems().collect();

        let dir = self.cache.insert(&key(package), |dir| {
            render::populate(r, self.timeout, package, library_paths, &stems, dir)
        })?;

        let Some(dir) = dir else {
            return Ok(None);
        };

        Ok(Some(PackageHelp::new(self, Entry::read(dir)?)))
    }
}

/// `{name}_{version}_{hash}`, with a hash of the render script, the exact name
/// and `Built`.
///
/// `Built` gives a rebuild with a different build timestamp a new key even when
/// the name and version are unchanged. The name is hashed too because on a
/// case-insensitive file system `oakfixture` and `Oakfixture` would otherwise
/// share an entry directory, and a cache hit skips the identity check. The
/// script's hash gives every build a new entry when the script changes, so
/// entries rendered by an older script are never read and age out through
/// [`Cache`]'s eviction in the same root. [`InstalledPackage`] validates the name
/// and version, so the key is a single path component. Neither the script hash
/// nor a valid name contains a newline, so joining with one keeps different
/// triples apart.
fn key(package: &InstalledPackage) -> String {
    let hash = short_hash(&format!(
        "{script}\n{name}\n{built}",
        script = short_hash(render::SCRIPT),
        name = package.name(),
        built = package.built()
    ));
    format!(
        "{name}_{version}_{hash}",
        name = package.name(),
        version = package.version()
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::InstalledPackage;
    use crate::key;

    fn package(built: &str) -> InstalledPackage {
        named("generics", built)
    }

    /// An absolute path on every platform, unlike `/lib` on Windows
    fn lib() -> PathBuf {
        std::env::temp_dir().join("lib")
    }

    fn named(name: &str, built: &str) -> InstalledPackage {
        InstalledPackage::new(
            lib(),
            String::from(name),
            String::from("0.1.4"),
            String::from(built),
        )
        .unwrap()
    }

    #[test]
    fn test_key_differs_for_names_differing_only_by_case() {
        let lower = key(&named("oakfixture", "dummy"));
        let upper = key(&named("Oakfixture", "dummy"));
        assert_ne!(lower.to_lowercase(), upper.to_lowercase());
    }

    #[test]
    fn test_key_changes_with_built() {
        assert_eq!(key(&package("dummy")), key(&package("dummy")));
        assert_ne!(key(&package("dummy")), key(&package("dummy2")));
    }
}
