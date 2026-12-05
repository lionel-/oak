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

use aether_r_process::ResultFile;

const SCRIPT: &str = include_str!("../scripts/lazy_data.R");

/// Returns the lazy data index path for an installed package without checking
/// whether the file exists.
pub fn rdata_file(package_dir: &Path) -> PathBuf {
    package_dir.join("data").join("Rdata.rds")
}

/// Reads lazy data object names with the R executable `r`, in one process.
/// Returns one list per input file, in input order. An unreadable file or a
/// path that is not single-line UTF-8 gives `None`. A successfully read empty
/// index gives `Some([])`. Process or output errors fail the entire batch.
pub fn read_object_names(
    r: &Path,
    rdata_files: &[PathBuf],
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    if rdata_files.is_empty() {
        return Ok(Vec::new());
    }

    let paths = crate::write_paths_file(rdata_files, "lazy data")?;
    let paths_arg = paths.path().to_string_lossy();
    let result = ResultFile::new()?;

    let output = aether_r_process::run_text(r, SCRIPT, &aether_r_process::RunOptions {
        args: &[paths_arg.as_ref(), result.arg()],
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

    let Some(contents) = result.read()? else {
        return Err(anyhow::anyhow!("Lazy data script exited without a result"));
    };
    crate::parse_name_records(&contents, rdata_files.len(), "lazy data")
}
