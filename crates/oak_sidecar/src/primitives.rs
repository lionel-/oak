//! Stubs for base R's primitive functions
//!
//! Primitives are implemented in C, so base's R sources don't define them. A sidecar R
//! process writes one stub per primitive into an R file that joins `base`'s files, so
//! name resolution and function detection treat primitives like other base functions.
//! [`PrimitivesCache`] caches that file per R build, under `primitives/v2/`.

use std::path::Path;
use std::path::PathBuf;

use aether_r_process::ResultFile;
use oak_cache::set_readonly;
use oak_cache::short_hash;
use oak_cache::Cache;

const SCRIPT: &str = include_str!("../scripts/primitives.R");

const CACHE_VERSION: &str = "v2";

const STUBS_FILE_NAME: &str = "primitives.R";

/// Generates and caches primitive stubs for an R build.
#[derive(Debug)]
pub struct PrimitivesCache {
    cache: Cache,
}

impl PrimitivesCache {
    pub fn open() -> anyhow::Result<Self> {
        Ok(Self {
            cache: Cache::open(&Path::new("primitives").join(CACHE_VERSION))?,
        })
    }

    /// Open an isolated cache at `root`, without touching the shared cache.
    pub fn open_in(root: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            cache: Cache::open_in(root)?,
        })
    }

    /// Return the cached stub directory for base's `Version:` and `Built:`
    /// fields, or `None` if absent.
    pub fn get(&self, version: &str, built: &str) -> Option<PathBuf> {
        self.cache.get(&key(version, built))
    }

    /// Cache stubs under base's `Version:` and `Built:` fields, generating
    /// them with `r` if absent. The caller must pass the fields from `r`'s
    /// base package because the cache key does not include the executable.
    ///
    /// When generating, reject a base version mismatch. Return `None` if
    /// generation or caching fails.
    pub fn insert(&self, r: &Path, version: &str, built: &str) -> Option<PathBuf> {
        self.cache
            .insert(&key(version, built), |dir| populate(r, version, dir))
            .unwrap_or_else(|err| {
                log::error!("Failed to generate primitive stubs for R {version}: {err:?}");
                None
            })
    }
}

/// Cache key `{version}_{built_hash}`, from base's `DESCRIPTION`
///
/// R-devel builds can report the same version, but each build stamps its own `Built:`
/// field, so two builds get separate entries unless the 8-character hashes of their
/// `Built:` fields collide.
fn key(version: &str, built: &str) -> String {
    let built_hash = short_hash(built);
    format!("{version}_{built_hash}")
}

fn populate(r: &Path, version: &str, dir: &Path) -> anyhow::Result<bool> {
    let result = ResultFile::new()?;
    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[version, result.arg()],
        timeout: Some(crate::R_TIMEOUT),
        ..Default::default()
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "R script failed with {status} for R {version}: {stderr}",
            status = output.status
        ));
    }

    let Some(stubs) = result.read()? else {
        return Err(anyhow::anyhow!(
            "R script exited without writing stubs for R {version}"
        ));
    };

    let path = dir.join(STUBS_FILE_NAME);
    std::fs::write(&path, stubs)?;
    set_readonly(&path)?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use crate::primitives::key;

    #[test]
    fn key_is_version_and_built_hash() {
        let key = key("4.5.2", "dummy");

        let (version, built_hash) = key.rsplit_once('_').unwrap();
        assert_eq!(version, "4.5.2");
        assert_eq!(built_hash.len(), 8);

        assert_eq!(crate::primitives::key("4.5.2", "dummy"), key);
        assert_ne!(crate::primitives::key("4.5.2", "dummy2"), key);
    }
}
