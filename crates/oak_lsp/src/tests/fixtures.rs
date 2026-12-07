//! Downloaded fixtures that tests and benchmarks share, kept in
//! `<cache_dir>/oak-dev/fixtures/`. `<cache_dir>` is the base of the server's
//! `oak_cache::cache_dir()`, `$XDG_CACHE_HOME` or `~/.cache` on macOS and
//! Linux. Unlike `target/`, this survives `cargo clean` and holds one copy for every worktree of the
//! repository. It's separate from the server's own `<cache_dir>/oak/`, so
//! clearing the server's caches leaves the fixtures alone.

use std::path::Path;
use std::path::PathBuf;

use anyhow::anyhow;
use etcetera::BaseStrategy;

/// dplyr v1.1.4. Cloned by tag and checked against this SHA, so the corpus
/// can't drift under a moved tag.
const DPLYR_URL: &str = "https://github.com/tidyverse/dplyr";
const DPLYR_TAG: &str = "v1.1.4";
const DPLYR_SHA: &str = "74de24448833278fc03c8ba5f455aa7c888295b8";

pub fn fixtures_dir() -> anyhow::Result<PathBuf> {
    Ok(etcetera::choose_base_strategy()?
        .cache_dir()
        .join("oak-dev")
        .join("fixtures"))
}

/// Where [dplyr()] keeps the checkout inside `fixtures_dir`. The tag is part
/// of the name, so bumping the pin clones afresh instead of failing the SHA
/// check against the old checkout.
pub fn dplyr_path(fixtures_dir: &Path) -> PathBuf {
    fixtures_dir.join(format!("dplyr-{DPLYR_TAG}"))
}

/// [dplyr()] for tests over the corpus. Panics on CI (`CI` set) when the
/// checkout can't be had, and returns `None` elsewhere so that a first run
/// offline skips these tests instead of failing.
pub fn dplyr_for_test() -> Option<PathBuf> {
    match dplyr() {
        Ok(dplyr) => Some(dplyr),
        Err(err) if std::env::var_os("CI").is_some() => {
            panic!("Can't get the dplyr corpus: {err:?}")
        },
        Err(err) => {
            eprintln!("Skipping: can't get the dplyr corpus: {err:?}");
            None
        },
    }
}

/// The dplyr checkout, cloned on first use. Uses the network only when the
/// checkout is missing.
pub fn dplyr() -> anyhow::Result<PathBuf> {
    let checkout = dplyr_path(&fixtures_dir()?);
    if !checkout.is_dir() {
        clone_dplyr(&checkout)?;
    }

    let head = run_git(&["-C", &checkout.to_string_lossy(), "rev-parse", "HEAD"])?;
    if head.trim() != DPLYR_SHA {
        return Err(anyhow!(
            "{DPLYR_TAG} resolved to {head}, expected {DPLYR_SHA}. Delete {dir} and retry.",
            head = head.trim(),
            dir = checkout.display()
        ));
    }

    Ok(checkout)
}

/// Clone into a temporary sibling and rename it into place, so that runs in
/// other worktrees never see a partial checkout. When another run renames
/// its clone into place first, the rename fails and that clone is kept.
fn clone_dplyr(checkout: &Path) -> anyhow::Result<()> {
    let Some(dir) = checkout.parent() else {
        return Err(anyhow!("No parent for {}", checkout.display()));
    };
    std::fs::create_dir_all(dir)?;
    let staging = tempfile::Builder::new().prefix(".dplyr-").tempdir_in(dir)?;
    let clone = staging.path().join("dplyr");

    eprintln!("Cloning dplyr {DPLYR_TAG} into {}", checkout.display());
    run_git(&[
        "clone",
        "--filter=blob:none",
        "--single-branch",
        "--branch",
        DPLYR_TAG,
        DPLYR_URL,
        &clone.to_string_lossy(),
    ])?;

    if let Err(err) = std::fs::rename(&clone, checkout) {
        if !checkout.is_dir() {
            return Err(err.into());
        }
    }
    Ok(())
}

fn run_git(args: &[&str]) -> anyhow::Result<String> {
    let output = std::process::Command::new("git").args(args).output()?;

    if !output.status.success() {
        return Err(anyhow!(
            "`git {args}` failed: {stderr}",
            args = args.join(" "),
            stderr = String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(String::from_utf8(output.stdout)?)
}
