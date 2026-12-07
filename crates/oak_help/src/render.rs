use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use aether_r_process::CleanupError;
use aether_r_process::RunOptions;
use aether_r_process::run_text;
use aether_r_process::run_text_async_until_cancelled;
use anyhow::anyhow;
use tempfile::TempDir;

use crate::AliasIndex;
use crate::InstalledPackage;
use crate::entry::Entry;
use crate::entry::MANIFEST_FILENAME;
use crate::entry::Status;

pub(crate) const SCRIPT: &str = include_str!("../scripts/render.R");

/// The script's exit status when the package can't be rendered as requested,
/// with the reason on stderr. R itself never exits with it, while it exits with
/// 2 on a fatal error.
pub(crate) const STATUS_UNAVAILABLE: i32 = 10;

/// R's environment for renders. Scripts set their library paths before
/// attaching the default packages.
pub(crate) const R_ENV: &[(&str, &str)] = &[
    ("R_LIBS", ""),
    ("R_LIBS_USER", "NULL"),
    ("R_LIBS_SITE", "NULL"),
    ("R_DEFAULT_PACKAGES", "NULL"),
];

/// R writes to a private directory on the same filesystem as the entry.
/// An R process that outlives Oak can write only to its own staging directory,
/// not to another process's entry. Staging left after a crash has no `.complete`
/// file, so the cache cleaner treats it like any crashed partial entry.
pub(crate) struct Staging(TempDir);

impl Staging {
    pub(crate) fn new(root: &Path, package: &InstalledPackage) -> anyhow::Result<Option<Self>> {
        if !matches_description(package)? {
            return Ok(None);
        }

        let dir = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(root)
            .map_err(|err| anyhow!("Can't create staging directory: {err}"))?;
        Ok(Some(Self(dir)))
    }

    pub(crate) fn run(
        &self,
        r: &Path,
        timeout: Duration,
        package: &InstalledPackage,
        library_paths: &[PathBuf],
    ) -> anyhow::Result<Output> {
        let package_dir = package.dir();
        let args = render_args(package.name(), &package_dir, library_paths)?;
        run_text(r, SCRIPT, &options(self.0.path(), timeout, &args))
    }

    pub(crate) async fn run_async(
        &mut self,
        r: &Path,
        timeout: Duration,
        package: &InstalledPackage,
        library_paths: &[PathBuf],
        cancelled: impl Future<Output = ()>,
    ) -> anyhow::Result<Output> {
        let package_dir = package.dir();
        let args = render_args(package.name(), &package_dir, library_paths)?;
        let dir = self.0.path().to_path_buf();
        let options = options(&dir, timeout, &args);
        run_in_staging(&mut self.0, r, SCRIPT, &options, cancelled).await
    }

    /// Reject a changed build or incomplete render before it can be installed.
    /// R reports an unavailable build when the package location or library
    /// path order doesn't match what was requested.
    pub(crate) fn validate(
        self,
        output: Output,
        package: &InstalledPackage,
        index: &AliasIndex,
    ) -> anyhow::Result<Option<StagedHelp>> {
        let name = package.name();
        let version = package.version();

        if output.status.code() == Some(STATUS_UNAVAILABLE) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let package_dir = package.dir();
            log::warn!(
                "Can't render help for '{name}' {version} from '{package_dir}': {stderr}",
                package_dir = package_dir.display()
            );
            return Ok(None);
        }

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "Help render failed with {status} for '{name}' {version}: {stderr}",
                status = output.status
            ));
        }

        if !matches_description(package)? {
            return Ok(None);
        }

        let entry = Entry::read(self.0.path().to_path_buf())?;
        for (stem, status) in entry.statuses() {
            match status {
                Status::Html(file) => {
                    if !entry.dir().join(file).is_file() {
                        return Err(anyhow!(
                            "Help render for '{name}' {version} listed missing file '{file}' for '{stem}'"
                        ));
                    }
                },
                Status::Failed(message) => {
                    log::warn!("Can't render help topic '{stem}' of '{name}' {version}: {message}");
                },
            }
        }
        check_coverage(&entry, index.stems())?;
        Ok(Some(StagedHelp {
            staging: self,
            entry,
        }))
    }
}

/// Validated output. Owning staging keeps the files alive until publication
/// finishes, or removes them if another writer won.
pub(crate) struct StagedHelp {
    staging: Staging,
    entry: Entry,
}

impl StagedHelp {
    /// Move the listed HTML files into the entry, then the manifest. Files the
    /// manifest doesn't list stay behind and are removed with staging.
    pub(crate) fn install(&self, dir: &Path) -> anyhow::Result<bool> {
        let files = self
            .entry
            .statuses()
            .filter_map(|(_, status)| match status {
                Status::Html(file) => Some(file.as_str()),
                Status::Failed(_) => None,
            });

        for file in files.chain(std::iter::once(MANIFEST_FILENAME)) {
            std::fs::rename(self.staging.0.path().join(file), dir.join(file))
                .map_err(|err| anyhow!("Can't move help file '{file}' into the cache: {err}"))?;
        }
        Ok(true)
    }
}

fn options<'a>(staging: &'a Path, timeout: Duration, args: &'a [&'a str]) -> RunOptions<'a> {
    // Rd2HTML() first looks for ./<name>/DESCRIPTION, so run in empty staging.
    // The script sets its library paths before attaching the default packages.
    RunOptions {
        working_dir: Some(staging),
        timeout: Some(timeout),
        args,
        env: R_ENV,
        ..Default::default()
    }
}

/// Run `script` while R may write to `staging`.
///
/// If the task is dropped while R may still be using staging, let the cache
/// cleaner reclaim it later. Ark cleans up the process, but cannot keep
/// caller-owned files alive. When awaited, it waits for cleanup on timeout or
/// cancellation before returning, so we can remove staging normally.
pub(crate) async fn run_in_staging(
    staging: &mut TempDir,
    r: &Path,
    script: &str,
    options: &RunOptions<'_>,
    cancelled: impl Future<Output = ()>,
) -> anyhow::Result<Output> {
    staging.disable_cleanup(true);
    let output = run_text_async_until_cancelled(r, script, options, cancelled).await;
    if !output.as_ref().is_err_and(|err| err.is::<CleanupError>()) {
        staging.disable_cleanup(false);
    }
    output
}

fn render_args<'a>(
    name: &'a str,
    package_dir: &'a Path,
    library_paths: &'a [PathBuf],
) -> anyhow::Result<Vec<&'a str>> {
    let mut args = vec![name, path_str(package_dir)?];
    for path in library_paths {
        args.push(path_str(path)?);
    }
    Ok(args)
}

/// The subprocess API accepts only UTF-8 strings for arguments and environment values.
pub(crate) fn path_str(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow!("Path '{path}' isn't valid UTF-8", path = path.display()))
}

fn check_coverage<'a>(staged: &Entry, stems: impl Iterator<Item = &'a str>) -> anyhow::Result<()> {
    let missing: Vec<&str> = stems.filter(|stem| staged.status(stem).is_none()).collect();

    if !missing.is_empty() {
        return Err(anyhow!(
            "Help render didn't account for topics: {missing}",
            missing = missing.join(", ")
        ));
    }

    Ok(())
}

fn matches_description(package: &InstalledPackage) -> anyhow::Result<bool> {
    let Some(mismatch) = package.installed_mismatch()? else {
        return Ok(true);
    };
    log::warn!("{mismatch}");
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    use stdext::panic::spawn_blocking;
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use crate::HelpCache;
    use crate::InstalledPackage;
    use crate::Topic;
    use crate::entry::Entry;
    use crate::entry::MANIFEST_FILENAME;
    use crate::key;
    use crate::render::StagedHelp;
    use crate::render::Staging;
    use crate::render::check_coverage;

    fn staged(manifest: &str) -> (TempDir, Entry) {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(MANIFEST_FILENAME), manifest).unwrap();
        let entry = Entry::read(dir.path().to_path_buf()).unwrap();
        (dir, entry)
    }

    #[tokio::test]
    async fn test_async_publication_reuses_winner_after_lock_contention() {
        let root = TempDir::new().unwrap();
        let cache = Arc::new(HelpCache::open_in(root.path().to_owned()).unwrap());
        let package = InstalledPackage::new(
            root.path().join("library"),
            "fixture".into(),
            "1.0.0".into(),
            "dummy".into(),
        )
        .unwrap();
        let (dir, entry) = staged("html\tplain\t1.html\n");
        std::fs::write(dir.path().join("1.html"), "loser").unwrap();
        let staging_path = dir.path().to_owned();
        let staged = StagedHelp {
            staging: Staging(dir),
            entry,
        };

        let (held, locked) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let winner = {
            let cache = Arc::clone(&cache);
            let key = key(&package);
            spawn_blocking(move || {
                cache.cache.insert(&key, |dir| {
                    held.send(()).unwrap();
                    proceed.blocking_recv()?;
                    std::fs::write(dir.join(MANIFEST_FILENAME), "html\tplain\t1.html\n")?;
                    std::fs::write(dir.join("1.html"), "winner")?;
                    Ok(true)
                })
            })
        };
        let busy = Notify::new();
        let mut polls = 0;
        let cancelled = poll_fn(|_| {
            polls += 1;
            if polls == 2 {
                // Publication polls again only after the first lock attempt failed.
                busy.notify_one();
            }
            Poll::Pending
        });
        timeout(Duration::from_secs(3), async {
            locked.await.unwrap();
            let publish = async {
                assert!(
                    cache
                        .publish_async(&package, staged, cancelled)
                        .await
                        .unwrap()
                );
            };
            let unlock = async {
                busy.notified().await;
                assert!(staging_path.exists());
                release.send(()).unwrap();
                winner.await.unwrap().unwrap().unwrap();
            };
            tokio::join!(publish, unlock);
        })
        .await
        .unwrap();
        assert_eq!(
            cache.get(&package).unwrap().topic("plain").unwrap(),
            Topic::Html("winner".into())
        );
        assert!(!staging_path.exists());
    }

    #[test]
    fn test_check_coverage_requires_a_line_per_stem() {
        let (_dir, entry) = staged("html\ta\t1.html\nfailed\tb\toops\n");
        assert!(check_coverage(&entry, ["a", "b"].into_iter()).is_ok());
        assert!(check_coverage(&entry, ["a", "c"].into_iter()).is_err());
    }
}
