//! Inspect the user's R installation without using the kernel's R session.
//!
//! Scripts run in a separate R process. [`primitives`] caches its output in an
//! [`oak_cache::Cache`] keyed by the R build it describes. [`lazy_data`] and
//! [`export_names`] read installed packages on every run.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

pub mod export_names;
pub mod lazy_data;
pub mod primitives;

/// Limit on each R run. The LSP runs sidecar batches one at a time on a single
/// thread, so a hung run would hold back every later batch and leave its
/// packages' answers incomplete. A timed-out run returns an error, which fails
/// only the requests that run serves: lazy data or export names for every
/// package that asked for them, or `base`'s primitive stubs.
const R_TIMEOUT: Duration = Duration::from_secs(60);

/// Writes one path per line for a script to read. Uses a file to avoid
/// Windows' 32,767-character command-line limit when hundreds of packages are
/// requested. Paths that are not single-line UTF-8 become empty lines,
/// preserving input indices while R reports a read error for them. `script`
/// names the script in the log message for such a path.
fn write_paths_file(paths: &[PathBuf], script: &str) -> anyhow::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .suffix(".txt")
        .tempfile()
        .map_err(|err| anyhow::anyhow!("Failed to create temporary file: {err}"))?;

    for path in paths {
        let line = match path.to_str() {
            Some(line) if !line.contains(['\n', '\r']) => line,
            _ => {
                log::warn!("Can't pass {path:?} to the {script} script");
                ""
            },
        };
        writeln!(file, "{line}")
            .map_err(|err| anyhow::anyhow!("Failed to write temporary file: {err}"))?;
    }

    file.flush()
        .map_err(|err| anyhow::anyhow!("Failed to write temporary file: {err}"))?;

    Ok(file)
}
