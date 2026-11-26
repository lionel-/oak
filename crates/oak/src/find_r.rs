//! Choose the R installation Oak runs for library resolution and source
//! recovery, following the order RStudio and Positron use to find the "current"
//! R: an explicit choice, then the platform's record of the default
//! installation, then `PATH`, then standard install locations.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;

use aether_r_process::r_executable;

#[derive(Debug, PartialEq)]
pub(crate) struct FoundR {
    pub(crate) path: PathBuf,
    pub(crate) source: RSource,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RSource {
    Option,
    RHome,
    Registry,
    Path,
    StandardLocation,
}

impl fmt::Display for RSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self {
            RSource::Option => "--r-executable",
            RSource::RHome => "R_HOME",
            RSource::Registry => "the Windows registry",
            RSource::Path => "PATH",
            RSource::StandardLocation => "a standard install location",
        };
        f.write_str(source)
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

    let found = |path: PathBuf, source| FoundR { path, source };

    std::env::var_os("R_HOME")
        .and_then(|home| r_executable(home.as_ref()))
        .map(|path| found(path, RSource::RHome))
        .or_else(|| registry_r().map(|path| found(path, RSource::Registry)))
        .or_else(|| {
            which::which_global("R")
                .ok()
                .map(|path| found(path, RSource::Path))
        })
        .or_else(|| {
            first_existing(STANDARD_LOCATIONS).map(|path| found(path, RSource::StandardLocation))
        })
}

/// Where R's own installers, Homebrew and rig put R when it isn't on `PATH`.
/// Editors started from a desktop launcher often get a minimal `PATH`. The
/// macOS framework path is the `Current` version, which the CRAN installer
/// and `rig default` point at.
#[cfg(target_os = "macos")]
const STANDARD_LOCATIONS: &[&str] = &[
    "/Library/Frameworks/R.framework/Resources/bin/R",
    "/opt/homebrew/bin/R",
    "/usr/local/bin/R",
];

#[cfg(all(unix, not(target_os = "macos")))]
const STANDARD_LOCATIONS: &[&str] = &["/opt/R/current/bin/R", "/usr/bin/R", "/usr/local/bin/R"];

/// The registry records the default installation on Windows, so versioned
/// directories under `Program Files` aren't scanned.
#[cfg(windows)]
const STANDARD_LOCATIONS: &[&str] = &[];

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

/// The CRAN installer for Windows records the default installation's home in
/// `SOFTWARE\R-core\R64` (and `R` for older installs) under `InstallPath`, and
/// puts R neither on `PATH` nor in `R_HOME`. Like RStudio and Positron, check
/// the per-user hive before the machine hive, each in both registry views.
#[cfg(windows)]
fn registry_r() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;
    use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    use windows_sys::Win32::System::Registry::RRF_SUBKEY_WOW6432KEY;
    use windows_sys::Win32::System::Registry::RRF_SUBKEY_WOW6464KEY;

    for key in [r"SOFTWARE\R-core\R64", r"SOFTWARE\R-core\R"] {
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            for view in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
                let Some(home) = registry::string(hive, key, "InstallPath", view) else {
                    continue;
                };
                if let Some(path) = r_executable(&home) {
                    return Some(path);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
mod registry {
    use std::ffi::OsStr;
    use std::ffi::OsString;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::HKEY;
    use windows_sys::Win32::System::Registry::RRF_RT_REG_SZ;
    use windows_sys::Win32::System::Registry::RegGetValueW;

    /// Read a `REG_SZ` value, or `None` when the key or value is absent.
    pub(super) fn string(hive: HKEY, key: &str, value: &str, view: u32) -> Option<PathBuf> {
        let key = wide(key);
        let value = wide(value);
        let flags = RRF_RT_REG_SZ | view;

        // The first call reports the size in bytes, including the terminator.
        let mut size: u32 = 0;
        // SAFETY: `key` and `value` are NUL-terminated, and a null data pointer
        // asks only for the size.
        let status = unsafe {
            RegGetValueW(
                hive,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }

        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: `buffer` holds `size` bytes, which `RegGetValueW` won't exceed.
        let status = unsafe {
            RegGetValueW(
                hive,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }

        let len = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
    }

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(once(0)).collect()
    }
}

#[cfg(test)]
mod tests;
