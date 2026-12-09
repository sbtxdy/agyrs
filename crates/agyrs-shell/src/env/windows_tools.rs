//! Canonical Windows system executable path resolution.

use std::path::PathBuf;

const DEFAULT_WINDOWS_ROOT: &str = r"C:\Windows";

/// Resolve the Windows root directory from a custom environment lookup (`SystemRoot` -> `WINDIR` -> fallback).
pub fn windows_root_from<S: AsRef<str>>(get: impl Fn(&str) -> Option<S>) -> PathBuf {
    ["SystemRoot", "WINDIR", "windir"]
        .into_iter()
        .find_map(|k| {
            let v = get(k)?;
            let trimmed = v.as_ref().trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WINDOWS_ROOT))
}

/// Resolve the Windows installation root (`SystemRoot` / `WINDIR`, falling back to `C:\Windows`).
pub fn windows_root() -> PathBuf {
    windows_root_from(|k| std::env::var(k).ok())
}

/// Resolve `<WindowsRoot>\System32` from a custom environment lookup.
pub fn system32_dir_from<S: AsRef<str>>(get: impl Fn(&str) -> Option<S>) -> PathBuf {
    windows_root_from(get).join("System32")
}

/// Resolve `<WindowsRoot>\System32`.
pub fn system32_dir() -> PathBuf {
    windows_root().join("System32")
}

/// Build a path under `<WindowsRoot>\System32`.
pub fn system_tool(parts: &[&str]) -> PathBuf {
    let mut path = system32_dir();
    for part in parts {
        path.push(part);
    }
    path
}

/// Resolve `<WindowsRoot>\System32\cmd.exe` from a custom environment lookup.
pub fn cmd_executable_from<S: AsRef<str>>(get: impl Fn(&str) -> Option<S>) -> PathBuf {
    system32_dir_from(get).join("cmd.exe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_windows_root_with_precedence_and_fallback() {
        assert_eq!(
            windows_root_from(|k| match k {
                "SystemRoot" => Some(r"D:\WinRoot"),
                "WINDIR" => Some(r"E:\Windir"),
                _ => None,
            }),
            PathBuf::from(r"D:\WinRoot")
        );
        assert_eq!(
            windows_root_from(|k| match k {
                "WINDIR" => Some(r"E:\Windir"),
                _ => None,
            }),
            PathBuf::from(r"E:\Windir")
        );
        assert_eq!(
            windows_root_from(|_| None::<&str>),
            PathBuf::from(r"C:\Windows")
        );
        assert_eq!(
            windows_root_from(|_| Some("   ")),
            PathBuf::from(r"C:\Windows")
        );
    }

    #[test]
    fn constructs_system_tool_paths() {
        let sys32 = system32_dir_from(|_| Some(r"C:\Windows"));
        assert_eq!(sys32, PathBuf::from(r"C:\Windows").join("System32"));
        assert_eq!(
            cmd_executable_from(|_| Some(r"C:\Windows")),
            PathBuf::from(r"C:\Windows")
                .join("System32")
                .join("cmd.exe")
        );
    }
}
