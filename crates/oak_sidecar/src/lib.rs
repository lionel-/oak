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

/// Parses the result of a script that reports names per input path, as
/// NUL-terminated records written with R's `writeBin()`. A successful read of
/// input `i` writes the record `i` alone, then one `i\t<name>` record per name,
/// so an input without its index record gets `None` and a read that found no
/// names gets `Some([])`. NUL terminators let names contain tabs and newlines.
/// Contents that don't end in NUL are an error, since the last record may be
/// cut short. Empty contents are valid: every input failed to read.
/// `script` names the script in errors.
fn parse_name_records(
    contents: &str,
    count: usize,
    script: &str,
) -> anyhow::Result<Vec<Option<Vec<String>>>> {
    if !contents.is_empty() && !contents.ends_with('\0') {
        return Err(anyhow::anyhow!(
            "The {script} script's result has an unterminated record"
        ));
    }

    let mut names = vec![None; count];
    for record in contents.split_terminator('\0') {
        let (index, name) = match record.split_once('\t') {
            Some((index, name)) => (index, Some(name)),
            None => (record, None),
        };
        let Some(input_names) = index
            .parse::<usize>()
            .ok()
            .and_then(|index| names.get_mut(index))
        else {
            return Err(anyhow::anyhow!(
                "The {script} script's result has an invalid index: {record:?}"
            ));
        };
        match (name, input_names) {
            (None, slot @ None) => *slot = Some(Vec::new()),
            (Some(name), Some(input_names)) => input_names.push(name.to_string()),
            _ => {
                return Err(anyhow::anyhow!(
                    "The {script} script's result has a misplaced record: {record:?}"
                ));
            },
        }
    }

    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::parse_name_records;

    #[test]
    fn missing_empty_and_populated() {
        assert_eq!(
            parse_name_records("1\x002\x002\tobj\nline\x00", 3, "test").unwrap(),
            [None, Some(vec![]), Some(vec![String::from("obj\nline")])]
        );
    }

    #[test]
    fn empty_contents_are_all_missing() {
        assert_eq!(parse_name_records("", 2, "test").unwrap(), [None, None]);
    }

    #[test]
    fn unterminated_record_is_an_error() {
        assert!(parse_name_records("0", 1, "test").is_err());
        assert!(parse_name_records("0\x000\tobj", 1, "test").is_err());
    }

    #[test]
    fn name_before_index_is_an_error() {
        assert!(parse_name_records("0\tobj\x00", 1, "test").is_err());
    }

    #[test]
    fn repeated_index_is_an_error() {
        assert!(parse_name_records("0\x000\x00", 1, "test").is_err());
    }

    #[test]
    fn out_of_range_index_is_an_error() {
        assert!(parse_name_records("1\x00", 1, "test").is_err());
    }
}
