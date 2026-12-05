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

/// Registry key names are at most 255 characters.
const MAX_KEY_NAME: usize = 256;

/// Every registered home, the per-user hive before the machine hive, each in
/// both registry views. May contain duplicates, which discovery removes.
pub(crate) fn r_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for key in [r"SOFTWARE\R-core\R64", r"SOFTWARE\R-core\R"] {
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            for (open_view, get_view) in [
                (KEY_WOW64_64KEY, RRF_SUBKEY_WOW6464KEY),
                (KEY_WOW64_32KEY, RRF_SUBKEY_WOW6432KEY),
            ] {
                homes.extend(string(hive, key, "InstallPath", get_view));
                for version in subkeys(hive, key, open_view) {
                    let subkey = format!(r"{key}\{version}");
                    homes.extend(string(hive, &subkey, "InstallPath", get_view));
                }
            }
        }
    }
    homes
}

/// Names of the direct subkeys of `key`, empty when it doesn't exist.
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
        // SAFETY: `buffer` holds `len` UTF-16 units, the size `RegEnumKeyExW`
        // may write including the terminator. Class and time aren't requested.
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

/// Read a `REG_SZ` value, or `None` when the key or value is absent.
fn string(hive: HKEY, key: &str, value: &str, view: u32) -> Option<PathBuf> {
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
