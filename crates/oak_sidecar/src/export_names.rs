//! Read the names installed packages export, by loading their namespaces.
//!
//! `base` has no `NAMESPACE` export list, and a package with
//! `exportPattern()` exports whatever of its objects match the patterns. In
//! both cases the list is only known once the namespace is loaded, so a
//! sidecar R process loads every given package in one run and reports
//! `getNamespaceExports()`.
//!
//! Loading runs each package's `.onLoad` hook and loads its dependencies, so a
//! run is slower than [`crate::lazy_data`]'s and can fail for one package
//! without failing the others. A package that fails reports unknown names.

use std::path::Path;
use std::path::PathBuf;

const SCRIPT: &str = include_str!("../scripts/export_names.R");

/// Reads the export names of the installed packages in `package_dirs` with
/// the R executable `r`, in one process. Returns one entry per input
/// directory, in input order: `Some(names)` when the package's namespace
/// loaded from that directory, `None` when it couldn't be read. A directory
/// that is not single-line UTF-8 gives `None`. Names containing tabs or line
/// breaks are omitted because they cannot fit the output format.
/// Process or output errors fail the entire batch.
pub fn read_export_names(
    r: &Path,
    package_dirs: &[PathBuf],
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    let mut names = vec![None; package_dirs.len()];
    if package_dirs.is_empty() {
        return Ok(names);
    }

    let paths = crate::write_paths_file(package_dirs, "export names")?;
    let paths_arg = paths.path().to_string_lossy();

    let output_file = tempfile::Builder::new()
        .suffix(".txt")
        .tempfile()
        .map_err(|err| anyhow::anyhow!("Failed to create temporary file: {err}"))?;
    let output_arg = output_file.path().to_string_lossy();

    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[paths_arg.as_ref(), output_arg.as_ref()],
        timeout: Some(crate::R_TIMEOUT),
        ..Default::default()
    })?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "Export names script failed with {status}: {stderr}",
            status = output.status
        ));
    }
    if !stderr.trim().is_empty() {
        log::warn!("Export names script reported: {stderr}");
    }

    let contents = std::fs::read(output_file.path())
        .map_err(|err| anyhow::anyhow!("Failed to read export names output: {err}"))?;
    let contents = String::from_utf8(contents)
        .map_err(|err| anyhow::anyhow!("Export names output was not valid UTF-8: {err}"))?;

    for line in contents.lines() {
        // A line with an index alone marks the package as read, so a package
        // that exports nothing still gets `Some`.
        let (index, name) = match line.split_once('\t') {
            Some((index, name)) => (index, Some(name)),
            None => (line, None),
        };
        let Some(package_names) = index
            .parse::<usize>()
            .ok()
            .and_then(|index| names.get_mut(index))
        else {
            return Err(anyhow::anyhow!(
                "Export names output line has an invalid index: {line:?}"
            ));
        };

        match name {
            None => *package_names = Some(Vec::new()),
            Some(name) => {
                let Some(package_names) = package_names else {
                    return Err(anyhow::anyhow!(
                        "Export names output has a name before its package: {line:?}"
                    ));
                };
                package_names.push(name.to_string());
            },
        }
    }

    Ok(names)
}
