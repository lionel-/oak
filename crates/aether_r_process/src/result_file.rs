use std::fs;
use std::io;
use std::path::Path;

use tempfile::TempDir;

/// A path, passed to an R script as an argument, where the script writes its
/// result.
///
/// Scripts don't return results on stdout because other code writes there too:
/// R's `bin/R` wrapper, startup files and package hooks such as `.onLoad`. The
/// file isolates the result from that incidental output, since only the
/// script is meant to open it.
///
/// The file is in a fresh temporary directory and doesn't exist until the
/// script creates it. A missing file therefore means the script never wrote a
/// result, for example because a startup file quit R with status 0, as
/// opposed to a script that wrote an empty one.
#[derive(Debug)]
pub struct ResultFile {
    _dir: TempDir,
    path: String,
}

impl ResultFile {
    pub fn new() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()
            .map_err(|err| anyhow::anyhow!("Can't create a temporary directory: {err}"))?;
        let path = dir.path().join("result");

        // Arguments reach R as strings, see `RunOptions::args`.
        let Some(path) = path.to_str().map(String::from) else {
            return Err(anyhow::anyhow!(
                "The temporary directory {dir} isn't valid UTF-8",
                dir = dir.path().display()
            ));
        };

        Ok(Self { _dir: dir, path })
    }

    /// The path to pass to the script.
    pub fn arg(&self) -> &str {
        &self.path
    }

    /// Reads the result as UTF-8, or `None` if the script didn't create the
    /// file. Read only after R has exited, since the file may otherwise be
    /// incomplete.
    pub fn read(&self) -> anyhow::Result<Option<String>> {
        let bytes = match fs::read(Path::new(&self.path)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(anyhow::anyhow!("Can't read the R script's result: {err}")),
        };
        let contents = String::from_utf8(bytes)
            .map_err(|err| anyhow::anyhow!("The R script's result isn't valid UTF-8: {err}"))?;
        Ok(Some(contents))
    }
}
