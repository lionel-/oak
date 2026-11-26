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

/// Reads export names using the requested directories' parent libraries in
/// input order. Prefer [`read_export_names_in()`] when the environment's full
/// ordered library list is known.
pub fn read_export_names(
    r: &Path,
    package_dirs: &[PathBuf],
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    let libraries = package_dirs
        .iter()
        .filter_map(|directory| directory.parent().map(Path::to_path_buf))
        .collect::<Vec<_>>();
    read_export_names_in(r, &libraries, package_dirs)
}

/// Reads exports in one R process using the environment's ordered libraries.
/// Returns one entry per directory, in input order. A package's names are
/// unknown if loading fails or lookup selects a different installation.
/// Process or output errors fail the entire batch.
pub fn read_export_names_in(
    r: &Path,
    library_paths: &[PathBuf],
    package_dirs: &[PathBuf],
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    let mut names = vec![None; package_dirs.len()];
    if package_dirs.is_empty() {
        return Ok(names);
    }

    let paths = crate::write_paths_file(package_dirs, "export names")?;
    let paths_arg = paths.path().to_string_lossy();
    let libraries = crate::write_paths_file(library_paths, "export names libraries")?;
    let libraries_arg = libraries.path().to_string_lossy();

    let output_file = tempfile::Builder::new()
        .suffix(".txt")
        .tempfile()
        .map_err(|err| anyhow::anyhow!("Failed to create temporary file: {err}"))?;
    let output_arg = output_file.path().to_string_lossy();

    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[
            paths_arg.as_ref(),
            output_arg.as_ref(),
            libraries_arg.as_ref(),
        ],
        // The default packages would load namespaces before we set .libPaths().
        env: &[("R_DEFAULT_PACKAGES", "NULL")],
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

    for record in contents.split_terminator('\0') {
        // An index alone marks the package as read, so a package
        // that exports nothing still gets `Some`.
        let (index, name) = match record.split_once('\t') {
            Some((index, name)) => (index, Some(name)),
            None => (record, None),
        };
        let Some(package_names) = index
            .parse::<usize>()
            .ok()
            .and_then(|index| names.get_mut(index))
        else {
            return Err(anyhow::anyhow!(
                "Export names output has an invalid index: {record:?}"
            ));
        };

        match name {
            None => *package_names = Some(Vec::new()),
            Some(name) => {
                let Some(package_names) = package_names else {
                    return Err(anyhow::anyhow!(
                        "Export names output has a name before its package: {record:?}"
                    ));
                };
                package_names.push(name.to_string());
            },
        }
    }

    Ok(names)
}
