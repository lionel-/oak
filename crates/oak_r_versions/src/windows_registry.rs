//! Read the R installations the CRAN installer for Windows registers.
//!
//! The installer records each installation's home in
//! `SOFTWARE\R-core\R64\<version>` (and `R` for older installs) under
//! `InstallPath`, and the default one in `InstallPath` of the parent key.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::iter::once;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::null;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::RegCloseKey;
use windows_sys::Win32::System::Registry::RegEnumKeyExW;
use windows_sys::Win32::System::Registry::RegGetValueW;
use windows_sys::Win32::System::Registry::RegOpenKeyExW;
use windows_sys::Win32::System::Registry::HKEY;
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::Registry::KEY_READ;
use windows_sys::Win32::System::Registry::KEY_WOW64_32KEY;
use windows_sys::Win32::System::Registry::KEY_WOW64_64KEY;
use windows_sys::Win32::System::Registry::RRF_RT_REG_SZ;
use windows_sys::Win32::System::Registry::RRF_SUBKEY_WOW6432KEY;
use windows_sys::Win32::System::Registry::RRF_SUBKEY_WOW6464KEY;

/// Allow 255 characters for a registry key name plus its NUL terminator.
const MAX_KEY_NAME: usize = 256;

/// Registered installation homes, including each R key's default and
/// per-version entries. [`crate::Installations::discover()`] removes duplicates.
pub(crate) fn r_homes() -> Vec<PathBuf> {
    install_paths(true)
}

/// Default installation homes in the order [`crate::find_default_r()`] tries
/// them. Only the R keys' own `InstallPath` values count, not the per-version
/// subkeys.
///
/// The CRAN installer sets neither `PATH` nor `R_HOME`, so registry lookup
/// lets hosts find R without either environment variable.
pub(crate) fn default_homes() -> Vec<PathBuf> {
    install_paths(false)
}

/// Return homes in default-R lookup order. Check `SOFTWARE\R-core\R64` before
/// `SOFTWARE\R-core\R`, per-user before machine entries, and each hive's
/// 64-bit view before its 32-bit view. When `versions` is true, include each
/// view's per-version entries after its default.
fn install_paths(versions: bool) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for key in [r"SOFTWARE\R-core\R64", r"SOFTWARE\R-core\R"] {
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            for (open_view, get_view) in [
                (KEY_WOW64_64KEY, RRF_SUBKEY_WOW6464KEY),
                (KEY_WOW64_32KEY, RRF_SUBKEY_WOW6432KEY),
            ] {
                homes.extend(string(hive, key, "InstallPath", get_view));
                if !versions {
                    continue;
                }
                for version in subkeys(hive, key, open_view) {
                    let subkey = format!(r"{key}\{version}");
                    homes.extend(string(hive, &subkey, "InstallPath", get_view));
                }
            }
        }
    }
    homes
}

/// Read direct subkey names, stopping on the first registry error.
/// Return an empty list if the key cannot be opened.
fn subkeys(hive: HKEY, key: &str, view: u32) -> Vec<String> {
    let key = wide(key);
    let mut handle: HKEY = null_mut();
    // SAFETY: `key` is NUL-terminated and `handle` receives the opened key.
    let status = unsafe { RegOpenKeyExW(hive, key.as_ptr(), 0, KEY_READ | view, &mut handle) };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }

    let mut names = Vec::new();
    let mut index = 0;
    loop {
        let mut buffer = [0u16; MAX_KEY_NAME];
        let mut len = buffer.len() as u32;
        // SAFETY: `buffer` holds `len` UTF-16 units, including room for the
        // terminator. `RegEnumKeyExW()` receives valid output pointers for the
        // name and length. Null pointers omit the optional class and time.
        let status = unsafe {
            RegEnumKeyExW(
                handle,
                index,
                buffer.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(
            OsString::from_wide(&buffer[..len as usize])
                .to_string_lossy()
                .into_owned(),
        );
        index += 1;
    }

    // SAFETY: `handle` was opened above and isn't used after this.
    unsafe { RegCloseKey(handle) };
    names
}

/// Read a `REG_SZ` value, returning `None` on any registry error.
fn string(hive: HKEY, key: &str, value: &str, view: u32) -> Option<PathBuf> {
    let key = wide(key);
    let value = wide(value);
    let flags = RRF_RT_REG_SZ | view;

    let mut size: u32 = 0;
    // SAFETY: `key` and `value` are NUL-terminated. A null data pointer asks
    // only for the byte count, including the terminator, written to `size`.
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
    // SAFETY: `key` and `value` are NUL-terminated, and `buffer` holds at least
    // `size` bytes. `RegGetValueW()` receives that capacity and won't exceed it.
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
