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

use aether_r_process::ResultFile;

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
    if package_dirs.is_empty() {
        return Ok(Vec::new());
    }

    let paths = crate::write_paths_file(package_dirs, "export names")?;
    let paths_arg = paths.path().to_string_lossy();
    let libraries = crate::write_paths_file(library_paths, "export names libraries")?;
    let libraries_arg = libraries.path().to_string_lossy();
    let result = ResultFile::new()?;

    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[paths_arg.as_ref(), result.arg(), libraries_arg.as_ref()],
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

    let Some(contents) = result.read()? else {
        return Err(anyhow::anyhow!(
            "Export names script exited without a result"
        ));
    };
    crate::parse_name_records(&contents, package_dirs.len(), "export names")
}
