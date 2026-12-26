//! Windows reparse point reader supporting `IO_REPARSE_TAG_APPEXECLINK` (WindowsApps aliases)
//! alongside standard symlinks and directory junctions.

use std::io;
use std::path::{Path, PathBuf};

use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use super::handle::{OwnedHandle, last_os_error, os_str_to_wide_null};

const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
const REPARSE_HEADER_BYTES: usize = 8;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

/// Extracts the target executable path from a raw `REPARSE_DATA_BUFFER` containing
/// an `IO_REPARSE_TAG_APPEXECLINK` (v3) payload.
///
/// Payload layout after the 8-byte header (`tag: u32, data_len: u16, reserved: u16`):
/// - `version: u32` (3)
/// - NUL-terminated UTF-16LE strings: `[PackageId, AppUserModelId, TargetPath, ...]`
pub(crate) fn parse_app_exec_link_buffer(buf: &[u8]) -> Option<PathBuf> {
    if buf.len() < REPARSE_HEADER_BYTES + 4 {
        return None;
    }
    let tag = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    if tag != IO_REPARSE_TAG_APPEXECLINK {
        return None;
    }
    let data_len = usize::from(u16::from_le_bytes(buf[4..6].try_into().ok()?));
    let payload_end = REPARSE_HEADER_BYTES.checked_add(data_len)?;
    if payload_end > buf.len() || data_len < 4 {
        return None;
    }
    let payload = &buf[REPARSE_HEADER_BYTES..payload_end];
    let version = u32::from_le_bytes(payload[0..4].try_into().ok()?);
    if version != 3 {
        return None;
    }
    let str_bytes = &payload[4..];
    let unit_count = str_bytes.len() / 2;
    let mut units = Vec::with_capacity(unit_count);
    for &chunk in str_bytes.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(chunk));
    }
    let mut strings = units.split(|&u| u == 0);
    let _package_id = strings.next()?;
    let _app_id = strings.next()?;
    let target_units = strings.next()?;
    if target_units.is_empty() {
        return None;
    }
    let target = String::from_utf16_lossy(target_units);
    Some(PathBuf::from(target))
}

/// Reads either a normal symlink target or a WindowsApps `IO_REPARSE_TAG_APPEXECLINK` target path.
pub fn read_link_or_app_exec_target(path: &Path) -> io::Result<PathBuf> {
    match std::fs::read_link(path) {
        Ok(target) => Ok(target),
        Err(first_err) => {
            if let Ok(Some(target)) = read_app_exec_link_target(path) {
                return Ok(target);
            }
            Err(first_err)
        }
    }
}

fn read_app_exec_link_target(path: &Path) -> io::Result<Option<PathBuf>> {
    let wide_path = os_str_to_wide_null(path.as_os_str());
    // `dwDesiredAccess = 0` queries metadata/reparse data without requiring read/execute access.
    // SAFETY: `wide_path` is NUL-terminated and all flags are valid `CreateFileW` constants.
    let raw = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    // SAFETY: `CreateFileW` returns a newly opened handle or `INVALID_HANDLE_VALUE`.
    let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;

    let mut aligned = vec![0u64; MAXIMUM_REPARSE_DATA_BUFFER_SIZE / 8];
    let out_bytes = (aligned.len() * 8) as u32;
    let mut returned: u32 = 0;
    // SAFETY: `handle` is valid and `aligned` provides `out_bytes` of 8-byte aligned writable memory.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_GET_REPARSE_POINT,
            ptr::null(),
            0,
            aligned.as_mut_ptr().cast(),
            out_bytes,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    let byte_len = (returned as usize).min(aligned.len() * 8);
    // SAFETY: `aligned` is initialized `u64` backing memory valid for `byte_len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), byte_len) };
    Ok(parse_app_exec_link_buffer(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_app_exec_link_v3(package: &str, app_id: &str, target: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&3u32.to_le_bytes());
        for s in [package, app_id, target] {
            for u in s.encode_utf16() {
                payload.extend_from_slice(&u.to_le_bytes());
            }
            payload.extend_from_slice(&0u16.to_le_bytes());
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&IO_REPARSE_TAG_APPEXECLINK.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&payload);
        buf
    }

    #[test]
    fn parses_v3_app_exec_link_payload() {
        let target = r"C:\Program Files\WindowsApps\Microsoft.DesktopAppInstaller_1.0\AppInstallerPythonRedirector.exe";
        let buf = encode_app_exec_link_v3("Pkg", "Pkg!python", target);
        assert_eq!(
            parse_app_exec_link_buffer(&buf),
            Some(PathBuf::from(target))
        );
    }

    #[test]
    fn rejects_non_app_exec_link_tags() {
        let mut buf = encode_app_exec_link_v3("Pkg", "App", r"C:\x.exe");
        buf[0..4].copy_from_slice(&0xA000_000Cu32.to_le_bytes());
        assert_eq!(parse_app_exec_link_buffer(&buf), None);
    }

    #[test]
    fn reads_real_windowsapps_alias_if_present() {
        let dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("Microsoft").join("WindowsApps"));
        let alias = dir.as_ref().and_then(|dir| {
            ["python.exe", "python3.exe", "winget.exe", "wt.exe"]
                .into_iter()
                .map(|name| dir.join(name))
                .find(|p| p.symlink_metadata().is_ok())
                .or_else(|| {
                    // Windows 11 ARM images can ship a different set of inbox apps.
                    // Accept only a real AppExecLink, never an ordinary file or symlink.
                    std::fs::read_dir(dir)
                        .ok()?
                        .flatten()
                        .map(|entry| entry.path())
                        .find(|path| {
                            path.extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                                && matches!(read_app_exec_link_target(path), Ok(Some(_)))
                        })
                })
        });
        let Some(alias) = alias else {
            let required = ["CI", "AGYRS_REQUIRE_ENV_TESTS"].iter().any(|name| {
                std::env::var(name).is_ok_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "on" | "yes"
                    )
                })
            });
            assert!(
                !required,
                "WindowsApps execution alias required to test reparse IO in {dir:?}"
            );
            eprintln!("[SKIP] no WindowsApps execution alias in {dir:?}");
            return;
        };
        let target = read_app_exec_link_target(&alias)
            .expect("read WindowsApps reparse data")
            .expect("expected an AppExecLink");
        assert_eq!(
            read_link_or_app_exec_target(&alias).expect("WindowsApps alias should resolve"),
            target
        );
        assert!(
            target
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".exe"),
            "unexpected target for {}: {}",
            alias.display(),
            target.display()
        );
    }
}
