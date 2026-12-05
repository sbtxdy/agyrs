//! Windows registry reader for system (`HKLM`) / user (`HKCU`) `Path` values and `LongPathsEnabled`.

use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_EXPAND_SZ, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};

use super::handle::{from_wide_slice, to_wide_null};

const SYSTEM_ENV_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const USER_ENV_SUBKEY: &str = "Environment";
const PATH_VALUE_NAME: &str = "Path";
const FILESYSTEM_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\FileSystem";
const LONG_PATHS_VALUE_NAME: &str = "LongPathsEnabled";
const MAX_REG_STRING_BYTES: u32 = 1024 * 1024;
const MAX_EXPAND_CHARS: u32 = 512 * 1024;
const MAX_QUERY_RETRIES: usize = 2;

/// Snapshot of Windows system (`HKLM`) and user (`HKCU`) `Path` registry values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryPathSnapshot {
    pub system_path: Option<String>,
    pub user_path: Option<String>,
}

/// RAII owner of a Win32 registry key handle (`HKEY`), closing it via `RegCloseKey` on `Drop`.
struct OwnedHkey(HKEY);

impl OwnedHkey {
    fn open_read(root: HKEY, subkey: &str) -> Option<Self> {
        let wide_subkey = to_wide_null(subkey);
        let mut raw: HKEY = ptr::null_mut();
        // SAFETY: `root` is a valid predefined hive key, `wide_subkey` is NUL-terminated UTF-16,
        // and `raw` is a writable output pointer for `RegOpenKeyExW`.
        let status = unsafe { RegOpenKeyExW(root, wide_subkey.as_ptr(), 0, KEY_READ, &mut raw) };
        if status != ERROR_SUCCESS || raw.is_null() {
            return None;
        }
        Some(Self(raw))
    }

    fn as_raw(&self) -> HKEY {
        self.0
    }
}

impl Drop for OwnedHkey {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned non-null key handle returned by `RegOpenKeyExW`.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

fn decode_reg_wide(units: &[u16], byte_len: usize) -> String {
    let valid_units = (byte_len / 2).min(units.len());
    from_wide_slice(&units[..valid_units])
}

fn expand_env_strings(raw: &str) -> Option<String> {
    if raw.is_empty() || !raw.contains('%') {
        return Some(raw.to_string());
    }
    let wide_src = to_wide_null(raw);
    // SAFETY: `wide_src` is NUL-terminated UTF-16; passing null `lpdst` with `nsize = 0` queries
    // the required UTF-16 code unit count including the terminating NUL.
    let required = unsafe { ExpandEnvironmentStringsW(wide_src.as_ptr(), ptr::null_mut(), 0) };
    if required == 0 || required > MAX_EXPAND_CHARS {
        return None;
    }
    let mut dst = vec![0u16; required as usize];
    // SAFETY: `wide_src` is NUL-terminated and `dst` has capacity for `required` UTF-16 units.
    let written =
        unsafe { ExpandEnvironmentStringsW(wide_src.as_ptr(), dst.as_mut_ptr(), required) };
    if written == 0 || written > required {
        return None;
    }
    let valid_len = (written as usize).min(dst.len());
    Some(from_wide_slice(&dst[..valid_len]))
}

fn read_string_value(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let key = OwnedHkey::open_read(root, subkey)?;
    let wide_name = to_wide_null(value_name);

    let mut value_type: REG_VALUE_TYPE = 0;
    let mut byte_len: u32 = 0;
    // SAFETY: `key` is an open registry key handle, `wide_name` is NUL-terminated UTF-16, and
    // passing null `lpdata` queries the value type and required size without writing data.
    let initial_status = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide_name.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if initial_status != ERROR_SUCCESS && initial_status != ERROR_MORE_DATA {
        return None;
    }

    for _ in 0..=MAX_QUERY_RETRIES {
        if !matches!(value_type, REG_SZ | REG_EXPAND_SZ)
            || byte_len == 0
            || byte_len > MAX_REG_STRING_BYTES
        {
            return None;
        }
        let unit_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; unit_len];
        let mut cb_data = u32::try_from(unit_len.checked_mul(2)?).ok()?;
        // SAFETY: `key` is valid, `wide_name` is NUL-terminated, and `buf` provides `cb_data`
        // writable bytes backed by aligned `u16` storage.
        let status = unsafe {
            RegQueryValueExW(
                key.as_raw(),
                wide_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut cb_data,
            )
        };
        if status == ERROR_MORE_DATA {
            byte_len = cb_data;
            continue;
        }
        if status != ERROR_SUCCESS || !matches!(value_type, REG_SZ | REG_EXPAND_SZ) {
            return None;
        }
        let decoded = decode_reg_wide(&buf, cb_data as usize);
        if value_type == REG_EXPAND_SZ {
            return Some(expand_env_strings(&decoded).unwrap_or(decoded));
        }
        return Some(decoded);
    }

    None
}

fn read_dword_value(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let key = OwnedHkey::open_read(root, subkey)?;
    let wide_name = to_wide_null(value_name);
    let mut value_type: REG_VALUE_TYPE = 0;
    let mut buf = [0u8; 4];
    let mut cb_data: u32 = 4;
    // SAFETY: `key` is an open registry key handle, `wide_name` is NUL-terminated UTF-16, and
    // `buf` provides 4 writable bytes matching `cb_data`.
    let status = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide_name.as_ptr(),
            ptr::null(),
            &mut value_type,
            buf.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if status != ERROR_SUCCESS || value_type != REG_DWORD || cb_data != 4 {
        return None;
    }
    Some(u32::from_le_bytes(buf))
}

/// Reads the current Windows system (`HKLM`) and user (`HKCU`) `Path` registry values, expanding
/// `%VAR%` references for `REG_EXPAND_SZ` entries.
pub fn read_registry_paths() -> RegistryPathSnapshot {
    RegistryPathSnapshot {
        system_path: read_string_value(HKEY_LOCAL_MACHINE, SYSTEM_ENV_SUBKEY, PATH_VALUE_NAME),
        user_path: read_string_value(HKEY_CURRENT_USER, USER_ENV_SUBKEY, PATH_VALUE_NAME),
    }
}

/// Reads `HKLM\SYSTEM\CurrentControlSet\Control\FileSystem\LongPathsEnabled`.
/// Returns `Some(true)` when non-zero, `Some(false)` when `0`, or `None` when absent/unreadable.
pub fn read_long_paths_enabled() -> Option<bool> {
    read_dword_value(HKEY_LOCAL_MACHINE, FILESYSTEM_SUBKEY, LONG_PATHS_VALUE_NAME).map(|v| v != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_reg_wide_with_multiple_nuls_missing_nul_and_odd_bytes() {
        let with_nuls = [b'C' as u16, b':' as u16, 0, 0];
        assert_eq!(decode_reg_wide(&with_nuls, with_nuls.len() * 2), "C:");

        let no_nul = [b'D' as u16, b':' as u16];
        assert_eq!(decode_reg_wide(&no_nul, no_nul.len() * 2), "D:");

        // Odd byte count safely drops the trailing partial code unit.
        assert_eq!(decode_reg_wide(&no_nul, 3), "D");
    }

    #[test]
    fn expands_environment_strings_and_preserves_plain_paths() {
        if let Ok(root) = std::env::var("SystemRoot") {
            let expanded = expand_env_strings(r"%SystemRoot%\System32")
                .expect("SystemRoot expansion should succeed");
            assert_eq!(expanded, format!(r"{root}\System32"));
        }
        assert_eq!(
            expand_env_strings(r"C:\Plain\Path").as_deref(),
            Some(r"C:\Plain\Path")
        );
    }

    #[test]
    fn reads_real_windows_registry_paths_without_panicking() {
        let snap = read_registry_paths();
        let sys = snap
            .system_path
            .as_deref()
            .expect("HKLM system Path should be readable on Windows");
        assert!(
            !sys.trim().is_empty(),
            "system registry Path should be non-empty"
        );
        assert!(
            !sys.to_ascii_lowercase().contains("%systemroot%"),
            "expected %SystemRoot% to be expanded in system Path: {sys}"
        );
        let _ = read_long_paths_enabled();
    }
}
