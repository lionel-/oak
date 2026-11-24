use std::collections::HashMap;
use std::fs;
use std::path::Path;

use aether_path::AbsPathBuf;
use anyhow::anyhow;
use camino::Utf8Path;
use oak_db::Root;

/// Keeps workspace scans from claiming cached files and watcher events from
/// removing those files from library packages.
///
/// Matching compares path components after the same lexical normalization
/// that [`AbsPathBuf`] applies to file identities. It checks three forms of
/// the cache path.
///
/// - The configured path, normalized without resolving symlinks. This covers
///   paths under a symlinked home or an `XDG_CACHE_HOME` containing `..`.
/// - The canonical cache path, for paths that omit the symlinks in the
///   configured path.
/// - The cache path relative to a workspace root, under the root's stored
///   spelling. If the root resolves to or inside the cache, the entire root
///   matches. This covers symlinked roots without changing file identities.
///
/// Matching does not fold case or resolve symlinks below workspace roots.
#[derive(Clone, Debug)]
pub struct CacheExclusion {
    dir: AbsPathBuf,
    canonical: AbsPathBuf,
    root_spellings: HashMap<Root, AbsPathBuf>,
}

impl CacheExclusion {
    /// Build an exclusion for `dir`. Both `dir` and its canonical path must
    /// be absolute UTF-8 paths, and `dir` must exist.
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        let canonical = fs::canonicalize(dir)
            .map_err(|err| anyhow!("Can't resolve cache directory {dir:?}: {err}"))?;
        Ok(Self {
            dir: abs_path(dir)?,
            canonical: abs_path(&canonical)?,
            root_spellings: HashMap::new(),
        })
    }

    /// Match the cache or any descendant without filesystem I/O. Relative and
    /// non-UTF-8 paths do not match.
    pub(crate) fn contains(&self, path: &Path) -> bool {
        let Some(path) = normalize(path) else {
            return false;
        };
        let path = path.as_path();
        [&self.dir, &self.canonical]
            .into_iter()
            .chain(self.root_spellings.values())
            .any(|spelling| path.starts_with(spelling.as_path()))
    }

    /// Canonicalize `root_path` to locate the cache without changing the
    /// root's stored path. If the root contains the cache, match its relative
    /// path under `root_path`. If the root is inside the cache, match all of
    /// `root_path`. If neither applies or the root cannot be resolved, discard
    /// any previous spelling for `root`.
    pub(crate) fn update_root(&mut self, root: Root, root_path: &Utf8Path) {
        match self.spelling_under(root_path) {
            Some(spelling) => self.root_spellings.insert(root, spelling),
            None => self.root_spellings.remove(&root),
        };
    }

    pub(crate) fn remove_root(&mut self, root: Root) {
        self.root_spellings.remove(&root);
    }

    /// Copy the configured and canonical paths and this root's spelling, if
    /// it has one. Only watcher filtering needs the other roots' spellings.
    pub(crate) fn for_root(&self, root: Root) -> Self {
        Self {
            dir: self.dir.clone(),
            canonical: self.canonical.clone(),
            root_spellings: self
                .root_spellings
                .get_key_value(&root)
                .map(|(root, spelling)| (*root, spelling.clone()))
                .into_iter()
                .collect(),
        }
    }

    fn spelling_under(&self, root_path: &Utf8Path) -> Option<AbsPathBuf> {
        let canonical_root = match fs::canonicalize(root_path) {
            Ok(canonical_root) => canonical_root,
            Err(err) => {
                log::trace!("Can't resolve workspace root {root_path}: {err}");
                return None;
            },
        };
        let canonical_root = normalize(&canonical_root)?;
        let cache = self.canonical.as_path();

        if let Ok(relative) = cache.strip_prefix(canonical_root.as_path()) {
            return AbsPathBuf::from_utf8_path_buf(root_path.join(relative));
        }
        if canonical_root.as_path().starts_with(cache) {
            return AbsPathBuf::from_utf8_path_buf(root_path.to_path_buf());
        }
        None
    }
}

fn abs_path(path: &Path) -> anyhow::Result<AbsPathBuf> {
    normalize(path)
        .ok_or_else(|| anyhow!("Cache directory is not an absolute UTF-8 path: {path:?}"))
}

// Avoid `AbsPathBuf::from_path_buf()` here so repeated scans do not log
// the same non-UTF-8 paths.
fn normalize(path: &Path) -> Option<AbsPathBuf> {
    let path = Utf8Path::from_path(path)?;
    AbsPathBuf::from_utf8_path_buf(path.to_path_buf())
}
