//! Pure Windows / UNC / MSYS2 lexical path classification predicates (Tier 0 SSOT).

/// Returns `true` for UNC / SMB network paths (`\\server\share`, `//server/share`, `\\?\UNC\...`,
/// `\\.\UNC\...`) and `false` for local paths including extended local device paths
/// (`\\?\C:\...`, `\\.\pipe\...`).
pub fn is_network_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let starts_double_sep =
        (bytes[0] == b'\\' && bytes[1] == b'\\') || (bytes[0] == b'/' && bytes[1] == b'/');
    if !starts_double_sep || bytes[2] == b'\\' || bytes[2] == b'/' {
        return false;
    }
    // Check Win32 device / extended-length prefix: `\\?\` or `\\.\` (with `/` or `\`).
    if (bytes[2] == b'?' || bytes[2] == b'.')
        && bytes.len() >= 4
        && (bytes[3] == b'\\' || bytes[3] == b'/')
    {
        let rest = &path[4..];
        let Some(after_unc) = rest.get(..3) else {
            return false;
        };
        if !after_unc.eq_ignore_ascii_case("UNC") {
            return false;
        }
        return matches!(rest.as_bytes().get(3), Some(b'\\' | b'/'));
    }
    true
}

/// Returns `true` for an exact bare Windows drive specifier like `C:` or `d:`.
pub fn is_bare_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Returns `true` when `s` starts with an ASCII Windows drive prefix (`C:`, `D:\...`, `D:/...`, `D:rel`).
pub fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Returns `true` when `s` starts with a rooted Windows drive prefix (`C:\...` or `C:/...`).
pub fn has_drive_root_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// Returns `true` for a Windows drive-relative path where an ASCII drive prefix is immediately
/// followed by a non-separator relative tail (`D:subdir`, `c:foo\bar`).
pub fn is_drive_relative(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && !matches!(b[2], b'\\' | b'/')
}

/// Returns `true` for a single-separator root-relative Windows path (`\foo` or `/foo`),
/// excluding double-separator UNC/device prefixes (`\\...` or `//...`).
pub fn is_root_relative(s: &str) -> bool {
    let b = s.as_bytes();
    matches!(b.first(), Some(b'\\' | b'/')) && !matches!(b.get(1), Some(b'\\' | b'/'))
}

/// Match `/x`, `/x/...`, `/cygdrive/x`, `/cygdrive/x/...` MSYS2 drive paths,
/// returning `(UPPERCASE_DRIVE, optional_tail_after_slash)`.
pub fn parse_msys_drive_path(raw: &str) -> Option<(char, Option<&str>)> {
    let rest = raw.strip_prefix('/')?;
    let after_prefix = match rest.split_at_checked(9) {
        Some((prefix, tail)) if prefix.eq_ignore_ascii_case("cygdrive/") => tail,
        _ => rest,
    };
    let bytes = after_prefix.as_bytes();
    let drive = *bytes.first()?;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    match bytes.get(1) {
        None => Some(((drive as char).to_ascii_uppercase(), None)),
        Some(b'/') => Some((
            (drive as char).to_ascii_uppercase(),
            Some(&after_prefix[2..]),
        )),
        _ => None,
    }
}

/// Returns `true` when `raw` matches an MSYS2 drive path (`/c`, `/c/...`, `/cygdrive/c/...`).
pub fn is_msys_drive_path(raw: &str) -> bool {
    parse_msys_drive_path(raw).is_some()
}

/// Returns `true` when a raw Windows `cwd` argument is self-contained and does not need
/// a workspace base directory from MCP `roots/list`.
pub fn is_self_contained_windows_cwd(raw: &str) -> bool {
    if raw.contains('\0') {
        return true;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    is_bare_drive(trimmed)
        || trimmed == "/tmp"
        || trimmed.starts_with("/tmp/")
        || trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || is_msys_drive_path(trimmed)
        || is_network_path(trimmed)
        || trimmed.starts_with(r"\\?\")
        || trimmed.starts_with(r"\\.\")
        || has_drive_root_prefix(trimmed)
}

/// Collapse `.` and `..` segments in a backslash-separated Windows path tail.
/// When `rooted` is `true`, leading `..` segments are clamped at the root.
pub fn collapse_windows_segments(tail: &str, rooted: bool) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in tail.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.last().is_some_and(|last| *last != "..") {
                    stack.pop();
                } else if !rooted {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    stack.join("\\")
}

/// Split a backslash-normalized Windows path into `(root, tail, rooted)`.
/// Handles `\\?\UNC\server\share`, `\\.\UNC\server\share`, `\\server\share`,
/// `\\?\X:\`, `\\.\device\`, `X:\`, `X:`, root-relative `\`, and relative paths.
pub fn split_windows_root(slashed: &str) -> (String, &str, bool) {
    if is_network_path(slashed) {
        let bytes = slashed.as_bytes();
        let (prefix_len, unc_prefix) = if bytes.len() >= 8
            && matches!(bytes[2], b'?' | b'.')
            && bytes[3] == b'\\'
            && slashed[4..7].eq_ignore_ascii_case("UNC")
            && bytes[7] == b'\\'
        {
            (8, &slashed[..8])
        } else {
            (2, r"\\")
        };
        let rest = slashed[prefix_len..].trim_start_matches('\\');
        if let Some((server, after_s)) = rest.split_once('\\') {
            let after_s = after_s.trim_start_matches('\\');
            let (share, tail) = after_s.split_once('\\').unwrap_or((after_s, ""));
            if !server.is_empty() && !share.is_empty() {
                return (
                    format!("{unc_prefix}{server}\\{share}\\"),
                    tail.trim_start_matches('\\'),
                    true,
                );
            }
        }
        return (unc_prefix.to_string(), rest, true);
    }
    if slashed.starts_with(r"\\?\") || slashed.starts_with(r"\\.\") {
        let prefix = &slashed[..4];
        let rest = &slashed[4..];
        if has_drive_prefix(rest) {
            let has_sep = rest.as_bytes().get(2) == Some(&b'\\');
            let root_len = if has_sep { 7 } else { 6 };
            return (
                slashed[..root_len].to_string(),
                &slashed[root_len..],
                has_sep,
            );
        }
        if let Some((dev, after)) = rest.split_once('\\')
            && !dev.is_empty()
        {
            return (
                format!("{prefix}{dev}\\"),
                after.trim_start_matches('\\'),
                true,
            );
        }
        return (prefix.to_string(), rest, true);
    }
    if has_drive_prefix(slashed) {
        let has_sep = slashed.as_bytes().get(2) == Some(&b'\\');
        let root = if has_sep {
            &slashed[..3]
        } else {
            &slashed[..2]
        };
        let tail = &slashed[root.len()..];
        return (root.to_string(), tail, has_sep);
    }
    if let Some(tail) = slashed.strip_prefix('\\') {
        return ("\\".to_string(), tail, true);
    }
    (String::new(), slashed, false)
}

/// Replace `/` with `\`, split root, and collapse `.` / `..` segments into `(root, collapsed)`.
pub fn collapse_windows_path(raw: &str) -> (String, String) {
    let slashed = raw.replace('/', "\\");
    let (root, tail, rooted) = split_windows_root(&slashed);
    let collapsed = collapse_windows_segments(tail, rooted);
    (root, collapsed)
}

pub fn is_transient_sharing_error(err: &std::io::Error) -> bool {
    // Windows ERROR_ACCESS_DENIED (5) / ERROR_SHARING_VIOLATION (32) / ERROR_LOCK_VIOLATION (33).
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// Retries a synchronous filesystem operation on transient Windows sharing/AV locks with
/// exponential backoff (`base_ms * 2^attempt`).
pub fn retry_sharing<T, F>(attempts: usize, base_ms: u64, mut op: F) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if attempt + 1 < attempts && is_transient_sharing_error(&err) => {
                let wait_ms = base_ms.saturating_mul(1u64 << attempt);
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Removes a file, treating `NotFound` as success and retrying transient Windows sharing/AV locks
/// with bounded exponential backoff (`5ms -> 10ms -> 20ms -> 40ms`).
pub fn remove_file_with_retry(path: &std::path::Path) -> std::io::Result<()> {
    retry_sharing(5, 5, || match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    })
}

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows NTFS
/// reparse point (including directory junctions created via `mklink /J`).
pub fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_drive_unc_and_root_relative_paths() {
        assert!(is_bare_drive("C:"));
        assert!(is_bare_drive("d:"));
        assert!(!is_bare_drive("C:\\"));
        assert!(has_drive_prefix("C:"));
        assert!(has_drive_prefix("C:rel"));
        assert!(has_drive_root_prefix("C:\\work"));
        assert!(has_drive_root_prefix("D:/work"));
        assert!(!has_drive_root_prefix("D:rel"));
        assert!(is_drive_relative("D:subdir"));
        assert!(is_drive_relative(r"c:foo\bar"));
        assert!(!is_drive_relative("D:"));
        assert!(!is_drive_relative(r"D:\subdir"));
        assert!(!is_drive_relative("D:/subdir"));

        assert!(is_network_path(r"\\server\share"));
        assert!(is_network_path("//server/share/dir"));
        assert!(is_network_path(r"\\?\UNC\server\share"));
        assert!(!is_network_path(r"\\?\C:\dir"));
        assert!(!is_network_path(r"\\.\pipe\demo"));

        assert!(is_root_relative(r"\foo"));
        assert!(is_root_relative("/foo"));
        assert!(!is_root_relative(r"\\server\share"));
        assert!(!is_root_relative("//server/share"));
    }

    #[test]
    fn parses_msys_and_workspace_base_predicates() {
        assert_eq!(parse_msys_drive_path("/d"), Some(('D', None)));
        assert_eq!(
            parse_msys_drive_path("/d/work/repo"),
            Some(('D', Some("work/repo")))
        );
        assert_eq!(
            parse_msys_drive_path("/CYGDRIVE/c/Users"),
            Some(('C', Some("Users")))
        );
        assert!(is_msys_drive_path("/c/foo"));
        assert!(!is_msys_drive_path("/tmp/foo"));

        assert!(is_self_contained_windows_cwd("D:/repo"));
        assert!(is_self_contained_windows_cwd(r"D:\subdir"));
        assert!(is_self_contained_windows_cwd(r"\\?\D:\subdir"));
        assert!(!is_self_contained_windows_cwd("D:subdir"));
        assert!(!is_self_contained_windows_cwd(r"c:foo\bar"));
        assert!(is_self_contained_windows_cwd("/tmp/work"));
        assert!(is_self_contained_windows_cwd("~/proj"));
        assert!(!is_self_contained_windows_cwd("sub/dir"));
        assert!(!is_self_contained_windows_cwd("   "));
    }

    #[test]
    fn splits_and_collapses_windows_paths() {
        assert_eq!(
            split_windows_root(r"\\server\share\a\..\b"),
            (r"\\server\share\".to_string(), r"a\..\b", true)
        );
        assert_eq!(
            split_windows_root(r"\\?\UNC\srv\sh\dir"),
            (r"\\?\UNC\srv\sh\".to_string(), "dir", true)
        );
        assert_eq!(
            split_windows_root(r"D:\work\..\repo"),
            (r"D:\".to_string(), r"work\..\repo", true)
        );
        assert_eq!(
            split_windows_root(r"D:rel\sub"),
            ("D:".to_string(), r"rel\sub", false)
        );
        assert_eq!(collapse_windows_segments(r"a\.\b\..\c", true), r"a\c");
        assert_eq!(collapse_windows_segments(r"..\..\a", true), "a");
        assert_eq!(collapse_windows_segments(r"..\a\..\b", false), r"..\b");
    }

    #[test]
    fn preserves_non_unc_device_prefixes_and_clamps_parent_traversal() {
        let cases = [
            (
                r"\\?\C:\work\..\repo",
                r"\\?\C:\",
                r"work\..\repo",
                true,
                r"\\?\C:\repo",
            ),
            (
                r"\\?\C:\a\..\..\b",
                r"\\?\C:\",
                r"a\..\..\b",
                true,
                r"\\?\C:\b",
            ),
            (
                r"\\.\pipe\demo",
                r"\\.\pipe\",
                "demo",
                true,
                r"\\.\pipe\demo",
            ),
            (
                r"\\.\pipe\a\..\..\b",
                r"\\.\pipe\",
                r"a\..\..\b",
                true,
                r"\\.\pipe\b",
            ),
            (
                r"\\?\Volume{1234}\foo\..\bar",
                r"\\?\Volume{1234}\",
                r"foo\..\bar",
                true,
                r"\\?\Volume{1234}\bar",
            ),
            (
                r"\\.\PhysicalDrive0",
                r"\\.\",
                "PhysicalDrive0",
                true,
                r"\\.\PhysicalDrive0",
            ),
        ];
        for (input, exp_root, exp_tail, exp_rooted, exp_joined) in cases {
            let (root, tail, rooted) = split_windows_root(input);
            assert_eq!(
                (root.as_str(), tail, rooted),
                (exp_root, exp_tail, exp_rooted)
            );
            let collapsed = collapse_windows_segments(tail, rooted);
            assert_eq!(format!("{root}{collapsed}"), exp_joined);
        }
        assert_eq!(
            split_windows_root(r"\\.\C:"),
            (r"\\.\C:".to_string(), "", false)
        );
    }

    #[test]
    fn handles_non_ascii_utf8_msys_and_device_prefix_matrix_without_panicking() {
        type MsysCase<'a> = (&'a str, Option<(char, Option<&'a str>)>, bool);
        let msys_cases: [MsysCase<'_>; 11] = [
            ("/项目", None, false),
            ("/cygd中文/a", None, false),
            ("/中/x", None, false),
            ("/a中文", None, false),
            (
                "/cygdrive/c/中文目录/测试",
                Some(('C', Some("中文目录/测试"))),
                true,
            ),
            ("/CyGdRiVe/d/work", Some(('D', Some("work"))), true),
            ("/CyGdRiVe/e", Some(('E', None)), true),
            ("/d/repo", Some(('D', Some("repo"))), true),
            ("  /cygdrive/c/work  ", None, true),
            ("//?/C:/work/../repo", None, false),
            (r"\\?\C:", None, true),
        ];
        for (input, expected_parse, expected_self_contained) in msys_cases {
            assert_eq!(
                parse_msys_drive_path(input),
                expected_parse,
                "parse_msys_drive_path({input:?})"
            );
            assert_eq!(
                is_msys_drive_path(input),
                expected_parse.is_some(),
                "is_msys_drive_path({input:?})"
            );
            assert_eq!(
                is_self_contained_windows_cwd(input),
                expected_self_contained,
                "is_self_contained_windows_cwd({input:?})"
            );
        }

        // Forward-slash extended device prefix and bare extended drive are local (non-network).
        assert!(!is_network_path("//?/C:/work/../repo"));
        assert!(!is_root_relative("//?/C:/work/../repo"));
        assert!(is_network_path("//?/UNC/server/share"));
        assert!(is_self_contained_windows_cwd("//?/UNC/server/share"));

        assert!(!is_network_path(r"\\?\C:"));
        assert_eq!(
            split_windows_root(r"\\?\C:"),
            (r"\\?\C:".to_string(), "", false)
        );

        let slashed = "//?/C:/work/../repo".replace('/', "\\");
        let (root, tail, rooted) = split_windows_root(&slashed);
        assert_eq!(
            (root.as_str(), tail, rooted),
            (r"\\?\C:\", r"work\..\repo", true)
        );
        assert_eq!(
            format!("{root}{}", collapse_windows_segments(tail, rooted)),
            r"\\?\C:\repo"
        );
    }
}
