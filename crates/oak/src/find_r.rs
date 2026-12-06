//! Choose the R installation Oak runs for library resolution and source
//! recovery. Prefer `--r-executable`, then use [`find_default_r()`].

use std::fmt;
use std::path::PathBuf;

use oak_r_versions::DefaultR;
use oak_r_versions::DefaultRSource;
use oak_r_versions::find_default_r;

#[derive(Debug, PartialEq)]
pub(crate) struct FoundR {
    pub(crate) path: PathBuf,
    pub(crate) source: RSource,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RSource {
    Option,
    Default(DefaultRSource),
}

impl fmt::Display for RSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RSource::Option => f.write_str("--r-executable"),
            RSource::Default(source) => source.fmt(f),
        }
    }
}

/// `configured` comes from `--r-executable` and is used as given, so a wrong
/// path surfaces as a failed R startup that names it rather than as a silent
/// fallback to another installation.
pub(crate) fn find_r(configured: Option<PathBuf>) -> Option<FoundR> {
    if let Some(path) = configured {
        return Some(FoundR {
            path,
            source: RSource::Option,
        });
    }

    find_default_r().map(|DefaultR { path, source }| FoundR {
        path,
        source: RSource::Default(source),
    })
}

#[cfg(test)]
mod tests;
