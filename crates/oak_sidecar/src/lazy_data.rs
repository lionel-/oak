//! Read installed packages' lazy data object names without loading the objects.
//!
//! `pkg::name` reaches a package's lazy data objects as well as its exports.
//! An installed package with lazy data has `data/Rdata.rds`, a named list from
//! dataset names to the names of the objects each dataset creates (`BJsales`
//! creates `BJsales` and `BJsales.lead`). Reading it needs R's deserializer, so
//! a sidecar R process reads every given file in one run.
//!
//! Unlike [`crate::primitives`], these names are not cached. In a measured
//! 687-package library, reading its 114 lazy data indexes took 19 ms and
//! produced 14 KB of names.

use std::path::Path;
use std::path::PathBuf;

const SCRIPT: &str = include_str!("../scripts/lazy_data.R");

/// Returns the lazy data index path for an installed package without checking
/// whether the file exists.
pub fn rdata_file(package_dir: &Path) -> PathBuf {
    package_dir.join("data").join("Rdata.rds")
}

/// Reads lazy data object names with the R executable `r`, in one process.
/// Returns one list per input file, in input order. An unreadable file or a
/// path that is not single-line UTF-8 gives `None`, as does an index with a
/// name containing a line break. A successfully read empty index gives `Some([])`.
/// Process or output errors fail the entire batch.
pub fn read_object_names(
    r: &Path,
    rdata_files: &[PathBuf],
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    if rdata_files.is_empty() {
        return Ok(Vec::new());
    }

    let paths = crate::write_paths_file(rdata_files, "lazy data")?;
    let paths_arg = paths.path().to_string_lossy();
    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[paths_arg.as_ref()],
        timeout: Some(crate::R_TIMEOUT),
        ..Default::default()
    })?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "Lazy data script failed with {status}: {stderr}",
            status = output.status
        ));
    }
    if !stderr.trim().is_empty() {
        log::warn!("Lazy data script reported: {stderr}");
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|err| anyhow::anyhow!("Lazy data script output was not valid UTF-8: {err}"))?;

    parse_names(&stdout, rdata_files.len())
}

fn parse_names(stdout: &str, count: usize) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    let mut names = vec![None; count];
    for line in stdout.lines() {
        let (index, name) = line
            .split_once('\t')
            .map_or((line, None), |(index, name)| (index, Some(name)));
        let Some(package_names) = index
            .parse::<usize>()
            .ok()
            .and_then(|index| names.get_mut(index))
        else {
            return Err(anyhow::anyhow!(
                "Lazy data script line has an invalid index: {line:?}"
            ));
        };
        match (name, package_names) {
            (None, slot @ None) => *slot = Some(Vec::new()),
            (Some(name), Some(names)) => names.push(name.to_string()),
            _ => return Err(anyhow::anyhow!("Malformed lazy data script line: {line:?}")),
        }
    }

    Ok(names)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    use aether_r_process::capture_startup_environment;

    use super::parse_names;
    #[cfg(unix)]
    use super::read_object_names;

    #[test]
    fn missing_empty_and_populated() {
        assert_eq!(parse_names("1\n2\n2\tobj\n", 3).unwrap(), [
            None,
            Some(vec![]),
            Some(vec![String::from("obj")])
        ]);
        assert!(parse_names("0\tobj", 1).is_err());
    }

    /// The fake R prints the warning of R's `bin/R` wrapper when it sees an
    /// `R_HOME`, as a pinned R does when the inherited `R_HOME` belongs to
    /// another installation. `R_HOME` is only in the captured startup
    /// environment, which the runner restores for children.
    #[cfg(unix)]
    #[test]
    fn inherited_r_home_does_not_reach_r() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path().join("R");
        fs::write(
            &r,
            "#!/bin/sh\n\
             if [ -n \"${R_HOME+set}\" ]; then echo 'WARNING: ignoring environment value of R_HOME'; fi\n\
             printf '0\\n0\\tobj\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).unwrap();

        std::env::set_var("R_HOME", dir.path());
        capture_startup_environment();
        std::env::remove_var("R_HOME");

        let rdata = dir.path().join("Rdata.rds");
        assert_eq!(read_object_names(&r, &[rdata]).unwrap(), [Some(vec![
            String::from("obj")
        ])]);
    }
}
