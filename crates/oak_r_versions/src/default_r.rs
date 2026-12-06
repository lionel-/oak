//! Find the machine's default R without starting R, in the order RStudio and
//! Positron use to find the "current" R.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;

use aether_r_process::r_executable;

use crate::installations::STANDARD_LOCATIONS;

#[derive(Debug, PartialEq)]
pub struct DefaultR {
    pub path: PathBuf,
    pub source: DefaultRSource,
}

#[derive(Debug, PartialEq)]
pub enum DefaultRSource {
    RHome,
    Registry,
    Path,
    StandardLocation,
}

impl fmt::Display for DefaultRSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self {
            DefaultRSource::RHome => "R_HOME",
            DefaultRSource::Registry => "the Windows registry",
            DefaultRSource::Path => "PATH",
            DefaultRSource::StandardLocation => "a standard install location",
        };
        f.write_str(source)
    }
}

/// Return the first R found, checking `R_HOME`, the Windows registry's default
/// installation, `PATH`, then standard install locations, in that order.
/// [`crate::Installations::discover()`] searches the same standard locations.
pub fn find_default_r() -> Option<DefaultR> {
    let found = |path: PathBuf, source| DefaultR { path, source };

    std::env::var_os("R_HOME")
        .and_then(|home| r_executable(home.as_ref()))
        .map(|path| found(path, DefaultRSource::RHome))
        .or_else(|| registry_r().map(|path| found(path, DefaultRSource::Registry)))
        .or_else(|| {
            which::which_global("R")
                .ok()
                .map(|path| found(path, DefaultRSource::Path))
        })
        .or_else(|| {
            first_existing(STANDARD_LOCATIONS)
                .map(|path| found(path, DefaultRSource::StandardLocation))
        })
}

fn first_existing(locations: &[impl AsRef<Path>]) -> Option<PathBuf> {
    locations
        .iter()
        .map(|location| location.as_ref())
        .find(|location| location.is_file())
        .map(Path::to_path_buf)
}

#[cfg(not(windows))]
fn registry_r() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn registry_r() -> Option<PathBuf> {
    crate::windows_registry::default_homes()
        .iter()
        .find_map(|home| r_executable(home))
}

#[cfg(test)]
mod tests;
