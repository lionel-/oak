use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use aether_r_process::RunOptions;
use oak_package_metadata::description::Description;

use crate::InstalledPackage;
use crate::entry::Entry;
use crate::entry::MANIFEST_FILENAME;
use crate::entry::Status;

pub(crate) const SCRIPT: &str = include_str!("../scripts/render.R");

/// The script's exit status when the package can't be rendered as requested,
/// with the reason on stderr. R itself never exits with it, while it exits with
/// 2 on a fatal error.
const STATUS_UNAVAILABLE: i32 = 10;

/// Check the installed name, version and `Built` before and after R runs.
/// If either check differs from `package`, return `Ok(false)` so the cache does
/// not commit this entry. Also return `Ok(false)` when R would read the package
/// from another directory than `package.dir()`, or when its library paths
/// don't come out as `package.library()`, then `library_paths`, then its
/// `.Library`.
///
/// Before publishing, checks that the manifest has an `html` or `failed` line
/// for every stem in `stems`. A run that misses one is an error and commits
/// nothing.
///
/// R writes into a staging directory beside the entry, unique to this call, and
/// this function moves the files into `dir` after validating them. An R process
/// that outlives a killed Oak can then only write into its own staging
/// directory, never into an entry another process committed since. A staging
/// directory left by a crash has no `.complete` file, so `Cache::clean()`
/// removes it like a crashed partial entry.
///
/// R starts without loading any package and with only `.Library` as library
/// path, and the script sets the library paths from its arguments before it
/// attaches the default packages. R runs in the empty staging directory and
/// writes its output there, also because `Rd2HTML()` first looks for
/// `./<name>/DESCRIPTION`.
pub(crate) fn populate(
    r: &Path,
    timeout: Duration,
    package: &InstalledPackage,
    library_paths: &[PathBuf],
    stems: &[&str],
    dir: &Path,
) -> anyhow::Result<bool> {
    if !matches_description(package)? {
        return Ok(false);
    }

    let name = package.name();
    let version = package.version();

    let root = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cache entry '{dir}' has no parent", dir = dir.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(root)
        .map_err(|err| anyhow::anyhow!("Can't create staging directory: {err}"))?;

    let package_dir = package.dir();
    let package_dir = path_str(&package_dir)?;
    let mut args = vec![name, package_dir];
    for path in library_paths {
        args.push(path_str(path)?);
    }

    let output = aether_r_process::run_text(r, SCRIPT, &RunOptions {
        working_dir: Some(staging.path()),
        timeout: Some(timeout),
        args: &args,
        env: &[
            ("R_LIBS", ""),
            ("R_LIBS_USER", "NULL"),
            ("R_LIBS_SITE", "NULL"),
            ("R_DEFAULT_PACKAGES", "NULL"),
        ],
        ..Default::default()
    })?;

    if output.status.code() == Some(STATUS_UNAVAILABLE) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!("Can't render help for '{name}' {version} from '{package_dir}': {stderr}");
        return Ok(false);
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "Help render failed with {status} for '{name}' {version}: {stderr}",
            status = output.status
        ));
    }

    if !matches_description(package)? {
        return Ok(false);
    }

    let staged = Entry::read(staging.path().to_path_buf())?;

    for (stem, status) in staged.statuses() {
        match status {
            Status::Html(file) => {
                if !staged.dir().join(file).is_file() {
                    return Err(anyhow::anyhow!(
                        "Help render for '{name}' {version} listed missing file '{file}' for '{stem}'"
                    ));
                }
            },
            Status::Failed(message) => {
                log::warn!("Can't render help topic '{stem}' of '{name}' {version}: {message}");
            },
        }
    }

    check_coverage(&staged, stems)?;

    publish(&staged, dir)?;

    Ok(true)
}

fn check_coverage(staged: &Entry, stems: &[&str]) -> anyhow::Result<()> {
    let missing: Vec<&str> = stems
        .iter()
        .copied()
        .filter(|stem| staged.status(stem).is_none())
        .collect();

    if !missing.is_empty() {
        return Err(anyhow::anyhow!(
            "Help render didn't account for topics: {missing}",
            missing = missing.join(", ")
        ));
    }

    Ok(())
}

/// Move the staged HTML files into the entry directory, then the manifest.
/// Files the manifest doesn't list stay behind and are removed with the
/// staging directory.
fn publish(staged: &Entry, dir: &Path) -> anyhow::Result<()> {
    let files = staged.statuses().filter_map(|(_, status)| match status {
        Status::Html(file) => Some(file.as_str()),
        Status::Failed(_) => None,
    });

    for file in files.chain(std::iter::once(MANIFEST_FILENAME)) {
        std::fs::rename(staged.dir().join(file), dir.join(file)).map_err(|err| {
            anyhow::anyhow!("Can't move help file '{file}' into the cache: {err}")
        })?;
    }

    Ok(())
}

/// The requested identity comes from `DESCRIPTION`, so compare fields verbatim.
///
/// Decodes leniently: a `DESCRIPTION` in another encoding, such as Latin-1
/// with an accent in `Title`, still has ASCII `Package`, `Version` and `Built`
/// fields, which are all this compares.
fn matches_description(package: &InstalledPackage) -> anyhow::Result<bool> {
    let path = package.dir().join("DESCRIPTION");
    let bytes = std::fs::read(&path)
        .map_err(|err| anyhow::anyhow!("Can't read '{path}': {err}", path = path.display()))?;
    let description = Description::parse(&String::from_utf8_lossy(&bytes))?;

    let matches = description.name == package.name() &&
        description.version == package.version() &&
        description.built.as_deref() == Some(package.built());

    if !matches {
        log::warn!(
            "Installed package at '{dir}' is '{installed_name}' {installed_version} built {installed_built:?}, \
             not the requested '{name}' {version} built {built:?}",
            dir = package.dir().display(),
            installed_name = description.name,
            installed_version = description.version,
            installed_built = description.built,
            name = package.name(),
            version = package.version(),
            built = package.built(),
        );
    }

    Ok(matches)
}

/// The subprocess API accepts only UTF-8 strings for arguments and environment values.
fn path_str(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("Path '{path}' isn't valid UTF-8", path = path.display()))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::entry::Entry;
    use crate::entry::MANIFEST_FILENAME;
    use crate::render::check_coverage;

    fn staged(manifest: &str) -> (TempDir, Entry) {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(MANIFEST_FILENAME), manifest).unwrap();
        let entry = Entry::read(dir.path().to_path_buf()).unwrap();
        (dir, entry)
    }

    #[test]
    fn test_check_coverage_requires_a_line_per_stem() {
        let (_dir, entry) = staged("html\ta\t1.html\nfailed\tb\toops\n");
        assert!(check_coverage(&entry, &["a", "b"]).is_ok());
        assert!(check_coverage(&entry, &["a", "c"]).is_err());
    }
}
