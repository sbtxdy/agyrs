//! Path helpers, Windows safety checks, and MCP `cwd` guard.

use serde_json::Value;
use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

/// Output directories can be spelled with mixed case in Windows watcher events.
pub fn is_output_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("target") || name.eq_ignore_ascii_case("node_modules")
}

pub fn default_ignored_dir(name: &str) -> bool {
    is_output_dir(name)
        || DEFAULT_IGNORE_DIRS
            .iter()
            .any(|dir| name.eq_ignore_ascii_case(dir))
}

/// Shared default directory names ignored by `batch_search`, `agyrs-analyze`, and `session-start`.
pub const DEFAULT_IGNORE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    "obj",
    ".gradle",
    "target",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".cache",
    ".turbo",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "coverage",
    ".idea",
    ".vscode",
    "vendor",
];

pub fn to_posix_path(p: &str) -> String {
    p.replace('\\', "/")
}

/// Walks upward from `dir` looking for a `.git` file or directory.
pub fn find_git_root(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// Computes a root-relative POSIX path if `target` lies inside `root`.
/// Handles Windows drive-letter and case-insensitive prefix differences on UTF-8 boundaries.
pub fn rel_posix_under(root: &Path, target: &Path) -> Option<String> {
    let root_buf;
    let root = if root.to_string_lossy().starts_with(r"\\?\") {
        root_buf = strip_windows_verbatim(root.to_path_buf());
        root_buf.as_path()
    } else {
        root
    };
    let target_buf;
    let target = if target.to_string_lossy().starts_with(r"\\?\") {
        target_buf = strip_windows_verbatim(target.to_path_buf());
        target_buf.as_path()
    } else {
        target
    };
    let normalized_root;
    let normalized_target;
    let needs_norm = |p: &Path| {
        p.components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    };
    let root = if needs_norm(root) {
        normalized_root = normalize_lexical(root);
        &normalized_root
    } else {
        root
    };
    let target = if needs_norm(target) {
        normalized_target = normalize_lexical(target);
        &normalized_target
    } else {
        target
    };
    if let Ok(rel) = target.strip_prefix(root) {
        let posix = to_posix_path(&rel.to_string_lossy());
        return Some(posix.trim_start_matches('/').to_string());
    }
    let root_raw = root.to_string_lossy();
    let target_raw = target.to_string_lossy();
    let root_norm = to_posix_path(strip_verbatim_str(&root_raw).as_ref());
    let target_norm = to_posix_path(strip_verbatim_str(&target_raw).as_ref());
    let root_trimmed = root_norm.trim_end_matches('/');
    let target_trimmed = target_norm.trim_end_matches('/');
    if target_trimmed.eq_ignore_ascii_case(root_trimmed) {
        return Some(String::new());
    }
    if target_trimmed.len() > root_trimmed.len()
        && target_trimmed.as_bytes()[root_trimmed.len()] == b'/'
        && target_trimmed[..root_trimmed.len()].eq_ignore_ascii_case(root_trimmed)
    {
        return Some(target_trimmed[root_trimmed.len() + 1..].to_string());
    }
    None
}

/// Normalizes a relative POSIX path, collapsing `.` and `..`.
/// Returns `None` if `..` would escape above the repository root.
pub fn normalize_rel_posix(raw: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let normalized_slashes = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized_slashes.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

pub fn parent_posix(rel_posix: &str) -> &str {
    match rel_posix.rfind('/') {
        Some(idx) => &rel_posix[..idx],
        None => "",
    }
}

pub fn join_posix(dir: &str, child: &str) -> String {
    let d = dir.trim_matches('/');
    let c = child.trim_start_matches('/');
    if d.is_empty() {
        c.to_string()
    } else if c.is_empty() {
        d.to_string()
    } else {
        format!("{d}/{c}")
    }
}

/// Extracts a shared POSIX parent directory prefix for high-density `[Base: "..."]` rendering.
///
/// Triggers only when all strict net-savings criteria hold:
/// 1. At least 2 distinct paths are provided;
/// 2. All paths share at least 2 directory segments (e.g. `crates/agyrs-search/src`);
/// 3. Every path retains a non-empty relative suffix after stripping `<prefix>/`;
/// 4. Removing `<prefix>/` from every path saves strictly more UTF-8 bytes than the
///    `[Base: "<prefix>"]\n` header line costs.
pub fn extract_common_base_dir<'a>(paths: &[&'a str]) -> Option<(String, Vec<&'a str>)> {
    if paths.len() < 2 {
        return None;
    }

    let first_parent = parent_posix(paths[0].trim_end_matches('/'));
    if !first_parent.contains('/') {
        return None;
    }

    let mut distinct_count = 0usize;
    let first_path = paths[0];
    let mut common_segs: Vec<&str> = first_parent.split('/').filter(|s| !s.is_empty()).collect();
    if common_segs.len() < 2 {
        return None;
    }

    for &p in &paths[1..] {
        if p != first_path {
            distinct_count += 1;
        }
        let parent = parent_posix(p.trim_end_matches('/'));
        if parent.is_empty() {
            return None;
        }
        let mut matched = 0usize;
        for (a, b) in common_segs
            .iter()
            .zip(parent.split('/').filter(|s| !s.is_empty()))
        {
            if a == &b {
                matched += 1;
            } else {
                break;
            }
        }
        common_segs.truncate(matched);
        if common_segs.len() < 2 {
            return None;
        }
    }

    if distinct_count == 0 {
        return None;
    }

    let prefix = common_segs.join("/");
    let strip_len = prefix.len() + 1;
    let header_cost = "[Base: \"\"]\n".len() + prefix.len();
    let total_saved = strip_len.saturating_mul(paths.len());
    if total_saved <= header_cost {
        return None;
    }

    let mut stripped = Vec::with_capacity(paths.len());
    for &p in paths {
        let rest = p.strip_prefix(&prefix)?.strip_prefix('/')?;
        if rest.is_empty() {
            return None;
        }
        stripped.push(rest);
    }

    Some((prefix, stripped))
}

pub fn get_home_dir() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("USERPROFILE") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let (Ok(d), Ok(p)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let combined = format!("{}{}", d.trim(), p.trim());
        if !combined.is_empty() {
            return Some(PathBuf::from(combined));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Converts Git Bash / MSYS2 drive paths such as `/d/repo/src` or `/c`
/// into standard Windows drive paths (`D:\repo\src`, `C:\`).
/// Leaves non-MSYS paths (e.g. `/foo/bar`, `//server/share`, `C:\foo`) untouched.
pub fn normalize_msys_path(p: &str) -> Cow<'_, str> {
    let b = p.as_bytes();
    if b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/')
    {
        let drive = (b[1] as char).to_ascii_uppercase();
        let rest = if b.len() > 3 { &p[3..] } else { "" };
        if rest.is_empty() {
            return Cow::Owned(format!("{drive}:\\"));
        }
        return Cow::Owned(format!("{drive}:\\{}", rest.replace('/', "\\")));
    }
    Cow::Borrowed(p)
}

pub fn is_full_abs_path(p: &str) -> bool {
    let norm = normalize_msys_path(p);
    let b = norm.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    let unc = b.len() >= 3
        && ((b[0] == b'\\' && b[1] == b'\\' && b[2] != b'\\')
            || (b[0] == b'/' && b[1] == b'/' && b[2] != b'/'));
    drive || unc
}

pub fn is_windows_drive_relative_path(p: &str) -> bool {
    let norm = normalize_msys_path(p);
    if (norm.starts_with('/') || norm.starts_with('\\')) && !is_full_abs_path(&norm) {
        return true;
    }
    let b = norm.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || (b[2] != b'\\' && b[2] != b'/'))
}

pub fn is_windows_unc_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let starts_double_sep =
        (bytes[0] == b'\\' && bytes[1] == b'\\') || (bytes[0] == b'/' && bytes[1] == b'/');
    if !starts_double_sep || bytes[2] == b'\\' || bytes[2] == b'/' {
        return false;
    }
    if (bytes[2] == b'?' || bytes[2] == b'.')
        && bytes.len() >= 4
        && (bytes[3] == b'\\' || bytes[3] == b'/')
    {
        let rest = &path[4..];
        return rest
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC"))
            && matches!(rest.as_bytes().get(3), Some(b'\\' | b'/'));
    }
    true
}

pub fn is_windows_reserved_device_path(file_path: &str) -> bool {
    for raw_seg in file_path.split(['\\', '/']) {
        if raw_seg.is_empty() {
            continue;
        }
        let b = raw_seg.as_bytes();
        if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            continue;
        }
        let seg_after_drive = if b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            &raw_seg[2..]
        } else {
            raw_seg
        };
        let no_stream = seg_after_drive.split(':').next().unwrap_or(seg_after_drive);
        let cleaned = no_stream.trim_end_matches(['.', ' ']);
        let stem = cleaned.split('.').next().unwrap_or(cleaned);
        let lower = stem.to_ascii_lowercase();
        let reserved = matches!(
            lower.as_str(),
            "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
        ) || (lower.len() == 4
            && (lower.starts_with("com") || lower.starts_with("lpt"))
            && matches!(lower.as_bytes()[3], b'1'..=b'9'));
        if reserved {
            return true;
        }
    }
    false
}
/// Returns true if `file_path` contains an NTFS Alternate Data Stream (`:`)
/// outside a valid leading Windows drive prefix (`X:` or `\\?\X:` / `\\.\X:`).
pub fn has_windows_ntfs_ads(file_path: &str) -> bool {
    let b = file_path.as_bytes();
    let is_sep = |byte: u8| byte == b'\\' || byte == b'/';
    let rest = if b.len() >= 4
        && is_sep(b[0])
        && is_sep(b[1])
        && (b[2] == b'?' || b[2] == b'.')
        && is_sep(b[3])
    {
        let after_dev = &file_path[4..];
        let ab = after_dev.as_bytes();
        if ab.len() >= 4 && ab[..3].eq_ignore_ascii_case(b"UNC") && is_sep(ab[3]) {
            return after_dev[4..].contains(':');
        }
        after_dev
    } else {
        file_path
    };
    let rb = rest.as_bytes();
    if rb.len() >= 2 && is_sep(rb[0]) && is_sep(rb[1]) {
        return rest.contains(':');
    }
    if rb.len() >= 2 && rb[0].is_ascii_alphabetic() && rb[1] == b':' {
        return rest[2..].contains(':');
    }
    rest.contains(':')
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return get_home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = get_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Lexically normalizes `.` and `..` without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    out.push(comp.as_os_str());
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn resolve_path(target: &str, base_cwd: &Path) -> PathBuf {
    let msys_norm = normalize_msys_path(target);
    let expanded = expand_tilde(&msys_norm);
    if expanded.is_absolute() || is_full_abs_path(&msys_norm) {
        normalize_lexical(&strip_windows_verbatim(expanded))
    } else {
        let clean_base = strip_windows_verbatim(base_cwd.to_path_buf());
        normalize_lexical(&clean_base.join(expanded))
    }
}

/// Validates and resolves `target` against `base_cwd`, rejecting empty paths, embedded control
/// characters, and Windows drive-relative paths (e.g. `C:foo`, `\foo`, `/foo/bar`) before resolution.
pub fn resolve_checked_path(target: &str, base_cwd: &Path) -> Result<PathBuf, String> {
    if target.trim().is_empty() {
        return Err("Error: path cannot be empty.".to_string());
    }
    if target.chars().any(char::is_control) {
        return Err(format!(
            "Error: path contains invalid control characters: {target:?}"
        ));
    }
    let msys_norm = normalize_msys_path(target);
    if is_windows_drive_relative_path(&msys_norm) {
        return Err(format!(
            "Error: path cannot be a Windows drive-relative path ({target:?}). Pass a relative path or a full drive-letter (e.g. C:\\path\\to\\repo or D:/path/to/repo) or UNC (e.g. \\\\server\\share) absolute path."
        ));
    }
    let expanded = expand_tilde(&msys_norm);
    if expanded.is_absolute() || is_full_abs_path(&msys_norm) {
        Ok(normalize_lexical(&strip_windows_verbatim(expanded)))
    } else {
        let clean_base = strip_windows_verbatim(base_cwd.to_path_buf());
        Ok(normalize_lexical(&clean_base.join(expanded)))
    }
}

pub fn to_display_rel_path(base_cwd: &Path, abs_path: &Path) -> String {
    if let Some(rel) = rel_posix_under(base_cwd, abs_path).filter(|s| !s.is_empty()) {
        return rel;
    }
    abs_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            to_posix_path(&strip_windows_verbatim(abs_path.to_path_buf()).to_string_lossy())
        })
}

/// Expand Windows 8.3 components without redirecting a lexical search scope
/// through a junction or substituting a different hard link.
pub fn expand_windows_short_names(path: PathBuf) -> PathBuf {
    use agyrs_win32::win32::{file_identity_and_links, long_path_name};

    if !path.as_os_str().as_encoded_bytes().contains(&b'~') {
        return path;
    }
    let Ok(long) = long_path_name(&path) else {
        return path;
    };
    let expanded = strip_windows_verbatim(long);
    // Do not switch entries if a name changed between lookups.
    if expanded != path
        && let Ok(id) = file_identity_and_links(&path, false)
        && id.file_index != 0
        && file_identity_and_links(&expanded, false).ok() == Some(id)
    {
        expanded
    } else {
        path
    }
}

pub fn validate_existing_dir(dir: &Path, label: &str) -> Result<PathBuf, String> {
    let io_dir = to_windows_io_path(dir);
    match std::fs::metadata(io_dir.as_ref()) {
        Ok(meta) if meta.is_dir() => Ok(dir.to_path_buf()),
        Ok(_) => Err(format!(
            "Error: {label} is not a directory: {}",
            dir.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("Error: {label} does not exist: {}", dir.display()))
        }
        Err(err) => Err(format!(
            "Error: cannot access {label} {}: {err}",
            dir.display()
        )),
    }
}

/// Minimum stripped UTF-16 path length at which Windows I/O paths keep or receive a `\\?\` prefix.
pub const WINDOWS_LONG_PATH_THRESHOLD_UTF16: usize = 240;

fn strip_verbatim_str(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    if b.len() >= 8 && b[..4] == *br"\\?\" && b[4..7].eq_ignore_ascii_case(b"UNC") && b[7] == b'\\'
    {
        return Cow::Owned(format!(r"\\{}", &s[8..]));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(s)
}

/// Strips Windows `\\?\` verbatim prefix from `canonicalize` results for clean comparisons/display.
pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    match strip_verbatim_str(&s) {
        Cow::Borrowed(stripped) if stripped.len() == s.len() => path,
        stripped => PathBuf::from(stripped.as_ref()),
    }
}

/// Strips Windows `\\?\` / `\\?\UNC\` only when the stripped path is strictly shorter than
/// [`WINDOWS_LONG_PATH_THRESHOLD_UTF16`] UTF-16 code units; longer paths keep their verbatim prefix.
pub fn strip_windows_verbatim_if_short(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    let stripped = strip_verbatim_str(&s);
    if stripped.len() == s.len() {
        return path;
    }
    if stripped.encode_utf16().count() < WINDOWS_LONG_PATH_THRESHOLD_UTF16 {
        PathBuf::from(stripped.as_ref())
    } else {
        path
    }
}

fn normalize_and_prefix_windows_io_path(path: &Path) -> PathBuf {
    let norm = normalize_lexical(path);
    let norm_s = norm.to_string_lossy().replace('/', "\\");
    if norm_s.encode_utf16().count() < WINDOWS_LONG_PATH_THRESHOLD_UTF16 {
        return PathBuf::from(norm_s);
    }
    if let Some(unc_tail) = norm_s.strip_prefix(r"\\") {
        if !unc_tail.is_empty() {
            return PathBuf::from(format!(r"\\?\UNC\{unc_tail}"));
        }
        return PathBuf::from(norm_s);
    }
    let b = norm_s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return PathBuf::from(format!(r"\\?\{norm_s}"));
    }
    PathBuf::from(norm_s)
}

/// Converts an absolute Windows path at or above [`WINDOWS_LONG_PATH_THRESHOLD_UTF16`] UTF-16
/// code units into a lexically normalized `\\?\` (or `\\?\UNC\`) verbatim path for safe disk I/O.
pub fn to_windows_io_path(path: &Path) -> Cow<'_, Path> {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\.\") {
        return Cow::Borrowed(path);
    }
    if let Some(after_verbatim) = raw.strip_prefix(r"\\?\") {
        let needs_repair = after_verbatim.contains('/')
            || after_verbatim
                .split(['\\', '/'])
                .any(|seg| seg == "." || seg == "..");
        if !needs_repair {
            return Cow::Borrowed(path);
        }
        let stripped = strip_verbatim_str(&raw);
        return Cow::Owned(normalize_and_prefix_windows_io_path(Path::new(
            stripped.as_ref(),
        )));
    }
    if !path.is_absolute() || raw.encode_utf16().count() < WINDOWS_LONG_PATH_THRESHOLD_UTF16 {
        return Cow::Borrowed(path);
    }
    Cow::Owned(normalize_and_prefix_windows_io_path(path))
}

pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let io_path = to_windows_io_path(path);
    if let Ok(canon) = std::fs::canonicalize(io_path.as_ref()) {
        return strip_windows_verbatim_if_short(canon);
    }
    let normalized = normalize_lexical(path);
    let mut missing_suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    while let Some(parent) = cur.parent() {
        let Some(name) = cur.file_name() else {
            break;
        };
        missing_suffix.push(name.to_os_string());
        if !parent.as_os_str().is_empty() {
            let parent_io = to_windows_io_path(parent);
            if let Ok(canon_parent) = std::fs::canonicalize(parent_io.as_ref()) {
                let mut resolved = strip_windows_verbatim(canon_parent);
                for seg in missing_suffix.into_iter().rev() {
                    resolved.push(seg);
                }
                return strip_windows_verbatim_if_short(to_windows_io_path(&resolved).into_owned());
            }
        }
        cur = parent;
    }
    strip_windows_verbatim_if_short(to_windows_io_path(&normalized).into_owned())
}

pub fn is_same_dir(a: &Path, b: &Path) -> bool {
    let sa = to_posix_path(&strip_windows_verbatim(canonicalize_best_effort(a)).to_string_lossy());
    let sb = to_posix_path(&strip_windows_verbatim(canonicalize_best_effort(b)).to_string_lossy());
    let sa = sa.trim_end_matches('/');
    let sb = sb.trim_end_matches('/');
    sa.eq_ignore_ascii_case(sb)
}

pub use crate::paths_uri::{file_uri_to_path, path_to_file_uri, percent_decode_uri_path};

pub fn is_installed_plugin_path(dir: &Path) -> bool {
    let lower = to_posix_path(&dir.to_string_lossy()).to_ascii_lowercase();
    lower.contains("/.gemini/config/plugins/")
        || lower.contains("/.gemini/antigravity") && lower.contains("/plugins/")
        || lower.contains("/.agents/plugins/")
}

pub fn is_filesystem_root(dir: &Path) -> bool {
    let canon = canonicalize_best_effort(dir);
    canon.parent().is_none()
}

fn windows_system_dirs_from(
    system_root_env: Option<&str>,
    windir_env: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for raw in [system_root_env, windir_env].into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            continue;
        }
        let norm = normalize_msys_path(trimmed);
        if is_full_abs_path(&norm) {
            let p = normalize_lexical(Path::new(norm.as_ref()));
            if !roots.iter().any(|existing| is_same_dir(existing, &p)) {
                roots.push(p);
            }
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(r"C:\Windows"));
    }

    let mut blocked = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        blocked.push(root.join("System32"));
        blocked.push(root);
    }
    blocked
}

fn is_windows_system_dir_with(
    dir: &Path,
    system_root_env: Option<&str>,
    windir_env: Option<&str>,
) -> bool {
    let canon = canonicalize_best_effort(dir);
    windows_system_dirs_from(system_root_env, windir_env)
        .iter()
        .any(|sys_dir| is_same_dir(&canon, sys_dir))
}

/// Returns true on Windows when `dir` resolves to `%SystemRoot%` (e.g. `C:\Windows`) or
/// `%SystemRoot%\System32` (e.g. `C:\Windows\System32`).
pub fn is_windows_system_dir(dir: &Path) -> bool {
    let system_root = std::env::var("SystemRoot").ok();
    let windir = std::env::var("WINDIR").ok();
    is_windows_system_dir_with(dir, system_root.as_deref(), windir.as_deref())
}

pub fn detect_unsafe_fallback_cwd(
    current_cwd: &Path,
    plugin_root: Option<&Path>,
) -> Option<String> {
    let canon = canonicalize_best_effort(current_cwd);
    if is_installed_plugin_path(&canon) || plugin_root.is_some_and(|pr| is_same_dir(&canon, pr)) {
        return Some(format!(
            "the MCP server started inside the plugin directory ({})",
            canon.display()
        ));
    }
    if is_filesystem_root(&canon) {
        return Some(format!(
            "the MCP server started in the filesystem root ({}), which is not a workspace",
            canon.display()
        ));
    }
    if is_windows_system_dir(&canon) {
        return Some(format!(
            "the MCP server started in a Windows system directory ({}), which is not a workspace",
            canon.display()
        ));
    }
    if let Some(home) = get_home_dir()
        && is_same_dir(&canon, &home)
    {
        return Some(format!(
            "the MCP server started in the home directory ({}), which is not a workspace",
            canon.display()
        ));
    }
    None
}

pub fn should_request_roots_for_args(args: &serde_json::Map<String, Value>) -> bool {
    match args.get("cwd") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return true;
            }
            let is_home = trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\");
            !is_full_abs_path(trimmed) && !is_home
        }
        Some(_) => false,
    }
}

/// Normalizes an optional JSON string value into a lexical absolute path (expanding `~` and MSYS drive paths).
/// Returns `None` for missing, non-string, relative, or Windows drive-relative values.
pub fn normalize_abs_target(raw: Option<&Value>) -> Option<PathBuf> {
    let s = raw?.as_str()?.trim();
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    let msys_norm = normalize_msys_path(s);
    let expanded =
        if msys_norm == "~" || msys_norm.starts_with("~/") || msys_norm.starts_with("~\\") {
            expand_tilde(&msys_norm).to_string_lossy().into_owned()
        } else {
            msys_norm.into_owned()
        };
    if is_windows_drive_relative_path(&expanded) || !is_full_abs_path(&expanded) {
        return None;
    }
    Some(normalize_lexical(Path::new(&expanded)))
}

fn target_to_existing_dir(target: &Path) -> Option<PathBuf> {
    if target.is_dir() {
        return Some(target.to_path_buf());
    }
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn find_common_ancestor_dir(dirs: &[PathBuf]) -> Option<PathBuf> {
    let first = dirs.first()?;
    if dirs.len() == 1 {
        return Some(first.clone());
    }
    let mut common: Vec<_> = first.components().collect();
    for dir in &dirs[1..] {
        let comps: Vec<_> = dir.components().collect();
        let mut k = 0;
        while k < common.len() && k < comps.len() {
            let a = common[k].as_os_str().to_string_lossy();
            let b = comps[k].as_os_str().to_string_lossy();
            if !a.eq_ignore_ascii_case(&b) {
                break;
            }
            k += 1;
        }
        common.truncate(k);
    }
    if common.is_empty() {
        None
    } else {
        Some(common.into_iter().collect())
    }
}

/// Infers a safe, existing common ancestor directory for a non-empty list of absolute target paths.
/// Returns `None` if any target lies inside an installed plugin directory, has no existing parent,
/// or resolves only to an unsafe fallback root (filesystem root / home / plugin directory).
pub fn infer_common_existing_dir(
    targets: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Option<PathBuf> {
    if targets.is_empty() {
        return None;
    }
    let mut existing_dirs = Vec::with_capacity(targets.len());
    for t in targets {
        if is_installed_plugin_path(t) {
            return None;
        }
        existing_dirs.push(target_to_existing_dir(t)?);
    }
    if let Some(common) = find_common_ancestor_dir(&existing_dirs)
        && common.is_dir()
        && detect_unsafe_fallback_cwd(&common, plugin_root).is_none()
    {
        return Some(common);
    }
    None
}

pub fn resolve_tool_cwd(
    args: &serde_json::Map<String, Value>,
    default_workspace_root: Option<&Path>,
    process_cwd: &Path,
    plugin_root: Option<&Path>,
    extract_absolute_targets: impl FnOnce(&serde_json::Map<String, Value>) -> Option<Vec<PathBuf>>,
) -> Result<PathBuf, String> {
    let raw_cwd = match args.get("cwd") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(other) => {
            let kind = if other.is_array() {
                "array"
            } else if other.is_boolean() {
                "boolean"
            } else if other.is_number() {
                "number"
            } else {
                "object"
            };
            return Err(format!(
                "Error: 'cwd' must be a string path (received {kind})."
            ));
        }
    };

    if raw_cwd.is_empty() {
        if let Some(root) = default_workspace_root {
            return Ok(root.to_path_buf());
        }
        if let Some(reason) = detect_unsafe_fallback_cwd(process_cwd, plugin_root) {
            if let Some(targets) = extract_absolute_targets(args)
                && let Some(inferred) = infer_common_existing_dir(&targets, plugin_root)
            {
                return Ok(inferred);
            }
            return Err(format!(
                "Error: 'cwd' is required because this host did not report a workspace root via MCP roots/list and {reason}. Pass the active workspace root explicitly in 'cwd'."
            ));
        }
        return Ok(process_cwd.to_path_buf());
    }

    let norm_cwd = normalize_msys_path(&raw_cwd);

    if is_windows_drive_relative_path(&norm_cwd) {
        return Err(format!(
            "Error: 'cwd' cannot be a Windows drive-relative path ({raw_cwd:?}). Pass a full drive-letter (e.g. C:\\path\\to\\repo or D:/path/to/repo) or UNC (e.g. \\\\server\\share) absolute path."
        ));
    }

    let is_home = norm_cwd == "~" || norm_cwd.starts_with("~/") || norm_cwd.starts_with("~\\");
    if is_home {
        return Ok(normalize_lexical(&expand_tilde(&norm_cwd)));
    }
    if is_full_abs_path(&norm_cwd) {
        let clean = normalize_lexical(&strip_windows_verbatim(PathBuf::from(norm_cwd.as_ref())));
        return Ok(strip_windows_verbatim_if_short(
            to_windows_io_path(&clean).into_owned(),
        ));
    }

    if let Some(root) = default_workspace_root {
        let clean_root = strip_windows_verbatim(root.to_path_buf());
        let joined = normalize_lexical(&clean_root.join(norm_cwd.as_ref()));
        return Ok(strip_windows_verbatim_if_short(
            to_windows_io_path(&joined).into_owned(),
        ));
    }
    if let Some(reason) = detect_unsafe_fallback_cwd(process_cwd, plugin_root) {
        return Err(format!(
            "Error: 'cwd' must be an absolute workspace path because this host did not report a workspace root via MCP roots/list and {reason}. Received relative cwd: {raw_cwd:?}."
        ));
    }
    let clean_proc = strip_windows_verbatim(process_cwd.to_path_buf());
    let joined = normalize_lexical(&clean_proc.join(norm_cwd.as_ref()));
    Ok(strip_windows_verbatim_if_short(
        to_windows_io_path(&joined).into_owned(),
    ))
}

fn validate_private_dir_candidate(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let norm = normalize_msys_path(trimmed);
    if is_windows_drive_relative_path(&norm) || !is_full_abs_path(&norm) {
        return None;
    }
    let clean = strip_windows_verbatim_if_short(
        to_windows_io_path(&normalize_lexical(Path::new(norm.as_ref()))).into_owned(),
    );
    if let Ok(meta) = std::fs::symlink_metadata(&clean)
        && (!meta.is_dir() || meta.file_type().is_symlink())
    {
        return None;
    }
    Some(clean)
}

pub(crate) fn resolve_plugin_data_dir_with(
    mut get_env: impl FnMut(&str) -> Option<String>,
) -> Option<PathBuf> {
    for key in ["AGYRS_PLUGIN_DATA", "PLUGIN_DATA"] {
        if let Some(raw) = get_env(key)
            && let Some(dir) = validate_private_dir_candidate(&raw)
        {
            return Some(dir);
        }
    }
    get_env("LOCALAPPDATA")
        .and_then(|raw| validate_private_dir_candidate(&raw))
        .map(|base| base.join("agyrs").join("data"))
}

/// Resolves the private plugin persistent data root (`AGYRS_PLUGIN_DATA` -> `PLUGIN_DATA` -> `%LOCALAPPDATA%\agyrs\data`).
pub fn resolve_plugin_data_dir() -> Option<PathBuf> {
    resolve_plugin_data_dir_with(|key| {
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    })
}

/// Ensures `storage_dir` resolves strictly outside `workspace_root` (catching junctions/symlinks).
pub fn is_safe_private_storage_dir(storage_dir: &Path, workspace_root: &Path) -> bool {
    let norm_storage = normalize_lexical(&strip_windows_verbatim(storage_dir.to_path_buf()));
    let norm_ws = normalize_lexical(&strip_windows_verbatim(workspace_root.to_path_buf()));
    if rel_posix_under(&norm_ws, &norm_storage).is_some() {
        return false;
    }
    let canon_storage = canonicalize_best_effort(storage_dir);
    let canon_ws = canonicalize_best_effort(workspace_root);
    rel_posix_under(&canon_ws, &canon_storage).is_none()
}

/// Returns a deterministic 16-hex SHA-256 prefix for `raw`.
pub fn short_str_hash(raw: &str) -> String {
    crate::rev::sha256_hex(raw.as_bytes())[..16].to_string()
}

/// Returns a deterministic 16-hex SHA-256 key for a canonicalized path (case-folded on Windows).
pub fn short_path_hash(path: &Path) -> String {
    let canon = strip_windows_verbatim(canonicalize_best_effort(path));
    let posix = to_posix_path(&canon.to_string_lossy());
    let trimmed = posix.trim_end_matches('/');
    short_str_hash(&trimmed.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignore_prunes_dotnet_and_gradle_outputs() {
        for name in ["obj", "Obj", "OBJ", ".gradle", ".Gradle"] {
            assert!(default_ignored_dir(name));
            assert!(crate::ignore_rules::path_has_default_ignored_segment(
                &format!("app/{name}/nested/file")
            ));
        }
        assert!(!default_ignored_dir("objects"));
        assert!(!default_ignored_dir("gradle"));
    }

    #[test]
    fn windows_device_and_file_uri_checks() {
        assert!(is_windows_reserved_device_path("C:\\repo\\CON.txt"));
        assert!(is_windows_reserved_device_path("D:CON.txt"));
        assert!(is_windows_reserved_device_path("nul"));
        assert!(is_windows_reserved_device_path("C:\\repo\\CONIN$"));
        assert!(is_windows_reserved_device_path("C:\\repo\\conout$.log"));
        assert!(!is_windows_reserved_device_path("C:\\repo\\config.ts"));
        assert!(is_windows_unc_path(r"\\server\share\repo"));
        assert!(is_windows_unc_path("//server/share/repo"));
        assert!(is_windows_unc_path(r"\\?\UNC\server\share\file"));
        assert!(!is_windows_unc_path(r"\\?\C:\repo\file"));
        assert!(!is_windows_unc_path(r"\\.\pipe\demo"));
        assert!(!is_windows_unc_path(r"C:\repo\file"));
        assert!(is_windows_drive_relative_path("C:foo"));
        assert!(is_windows_drive_relative_path("\\foo"));
        assert!(is_windows_drive_relative_path("/foo/bar"));
        assert!(!is_windows_drive_relative_path("C:\\foo"));
        assert!(!is_windows_drive_relative_path("//server/share/repo"));
        assert!(is_full_abs_path("//server/share/repo"));
        assert!(is_full_abs_path(r"\\server\share\repo"));
        assert!(!is_windows_drive_relative_path("/d/agyrs/src"));
        assert!(!is_windows_drive_relative_path("/c"));
        assert!(!is_windows_drive_relative_path("/c/"));
        assert!(is_full_abs_path("/d/agyrs/src"));
        assert_eq!(normalize_msys_path("/d/agyrs/src"), r"D:\agyrs\src");
        assert_eq!(normalize_msys_path("/c"), r"C:\");
        assert_eq!(normalize_msys_path("/c/"), r"C:\");
        assert_eq!(normalize_msys_path("/d/中文/文件.rs"), r"D:\中文\文件.rs");
        assert_eq!(normalize_msys_path("/foo/bar"), "/foo/bar");
        assert_eq!(
            resolve_path("/d/agyrs/src", Path::new(r"C:\other")),
            PathBuf::from(r"D:\agyrs\src")
        );
        assert_eq!(
            file_uri_to_path("file:///D:/agyrs%20test"),
            Some(PathBuf::from(r"D:\agyrs test"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/D:/agyrs"),
            Some(PathBuf::from(r"D:\agyrs"))
        );
        assert_eq!(
            file_uri_to_path("File:///D:/agyrs"),
            Some(PathBuf::from(r"D:\agyrs"))
        );
        assert_eq!(
            path_to_file_uri(Path::new(r"D:\agyrs test\中文.rs")).as_deref(),
            Some("file:///D:/agyrs%20test/%E4%B8%AD%E6%96%87.rs")
        );
        assert_eq!(
            path_to_file_uri(Path::new(r"\\?\d:\agyrs\a#1.rs")).as_deref(),
            Some("file:///D:/agyrs/a%231.rs")
        );
        assert_eq!(
            file_uri_to_path(
                path_to_file_uri(Path::new(r"D:\agyrs test\中文.rs"))
                    .as_deref()
                    .unwrap()
            ),
            Some(PathBuf::from(r"D:\agyrs test\中文.rs"))
        );
        assert_eq!(
            path_to_file_uri(Path::new(r"\\server\share\dir name\f.rs")).as_deref(),
            Some("file://server/share/dir%20name/f.rs")
        );
        assert_eq!(path_to_file_uri(Path::new("relative/a.rs")), None);
        // Regression: non-ASCII base path whose byte length lands inside a multi-byte char
        // of an unrelated path must never panic on UTF-8 boundary slicing.
        let rel = to_display_rel_path(Path::new(r"D:\中文a"), Path::new(r"D:\a\测试.ts"));
        assert_eq!(rel, "测试.ts");
    }
    #[test]
    fn windows_ntfs_ads_checks() {
        for safe in [
            r"C:\repo\src\lib.rs",
            "D:/repo/a.txt",
            r"\\?\C:\repo\a.rs",
            r"\\?\UNC\server\share\a.rs",
            r"\\.\pipe\demo",
            r"\\?\Volume{1234-5678}\a.rs",
            "/d/repo/a.rs",
            "C:foo",
            "relative/path/file.txt",
        ] {
            assert!(
                !has_windows_ntfs_ads(safe),
                "expected non-ADS path to pass: {safe}"
            );
        }

        for ads in [
            "notes.txt:hidden",
            "notes.txt:$DATA",
            r"C:\repo\notes.txt:ads",
            r"C:\repo\.git:hidden",
            r"C:\repo\dir:ads\file.txt",
            r"C:\repo\:stream",
            ":stream",
            r".\a:stream",
            r"\\?\C:\repo\a.txt:stream",
            r"\\server\share\a.txt:stream",
            r"\\?\UNC\server\share\a.txt:stream",
            "C::stream",
            "C:foo:bar",
            "/d/repo/a:stream",
        ] {
            assert!(
                has_windows_ntfs_ads(ads),
                "expected NTFS ADS path to be rejected: {ads}"
            );
        }
    }

    #[test]
    fn normalize_lexical_preserves_leading_parent_segments_for_relative_paths() {
        assert_eq!(
            rel_posix_under(Path::new("repo/sub/.."), Path::new("repo/src/main.rs")).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            rel_posix_under(Path::new("repo"), Path::new("repo/../outside")),
            None
        );
        assert_eq!(
            normalize_lexical(Path::new("../foo/bar")),
            PathBuf::from("../foo/bar")
        );
        assert_eq!(
            normalize_lexical(Path::new("../../a/../b")),
            PathBuf::from("../../b")
        );
        assert_eq!(
            normalize_lexical(Path::new("./../x")),
            PathBuf::from("../x")
        );
        assert_eq!(
            normalize_lexical(Path::new(r"C:\..\foo")),
            PathBuf::from(r"C:\foo")
        );
    }

    #[test]
    fn extract_common_base_dir_enforces_depth_and_net_savings() {
        // Requires >= 2 paths.
        assert!(extract_common_base_dir(&["crates/agyrs-search/src/lib.rs"]).is_none());
        // Duplicate single path should not trigger.
        assert!(
            extract_common_base_dir(&[
                "crates/agyrs-search/src/lib.rs",
                "crates/agyrs-search/src/lib.rs"
            ])
            .is_none()
        );
        // Single-segment shared dir ("src") is too shallow.
        assert!(extract_common_base_dir(&["src/a.rs", "src/b.rs"]).is_none());
        // Short 2-segment prefix ("a/b") with only 2 files: saved 8B <= header 14B.
        assert!(extract_common_base_dir(&["a/b/x.rs", "a/b/y.rs"]).is_none());
        // 3 files under "crates/agyrs-search/src" save 22*3=66B > header 32B.
        let (base, rels) = extract_common_base_dir(&[
            "crates/agyrs-search/src/scan/engine.rs",
            "crates/agyrs-search/src/render/format.rs",
            "crates/agyrs-search/src/lib.rs",
        ])
        .expect("should extract common base");
        assert_eq!(base, "crates/agyrs-search/src");
        assert_eq!(rels, vec!["scan/engine.rs", "render/format.rs", "lib.rs"]);
        // Directory paths with trailing slash (e.g. glob kind="directory") must preserve non-empty suffix.
        let (dir_base, dir_rels) = extract_common_base_dir(&[
            "crates/agyrs-search/src/scan/",
            "crates/agyrs-search/src/render/",
            "crates/agyrs-search/src/parse/",
        ])
        .expect("should extract base for directory paths");
        assert_eq!(dir_base, "crates/agyrs-search/src");
        assert_eq!(dir_rels, vec!["scan/", "render/", "parse/"]);
        // Parent + child directory paths should step up to the shared ancestor.
        let (nested_base, nested_rels) = extract_common_base_dir(&[
            "crates/agyrs-search/src/",
            "crates/agyrs-search/src/scan/",
            "crates/agyrs-search/src/render/",
        ])
        .expect("should step up to shared ancestor for nested dir paths");
        assert_eq!(nested_base, "crates/agyrs-search");
        assert_eq!(nested_rels, vec!["src/", "src/scan/", "src/render/"]);
    }

    #[test]
    fn infer_common_existing_dir_rejects_unsafe_common_ancestors() {
        let base = std::env::temp_dir().join(format!("agyrs-core-infer-{}", std::process::id()));
        let a = base.join("pkg-a");
        let b = base.join("pkg-b");
        std::fs::create_dir_all(&a).expect("mkdir a");
        std::fs::create_dir_all(&b).expect("mkdir b");
        let file_a = a.join("a.rs");
        let file_b = b.join("b.rs");
        std::fs::write(&file_a, "").expect("write a");
        std::fs::write(&file_b, "").expect("write b");

        assert_eq!(
            infer_common_existing_dir(&[file_a.clone(), file_b], None),
            Some(base.clone())
        );

        let fs_root = base.ancestors().last().expect("fs root");
        // When two targets only share an unsafe ancestor (filesystem root), must return None
        // instead of silently returning the first target's directory.
        assert_eq!(
            infer_common_existing_dir(&[file_a, fs_root.to_path_buf()], None),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_checked_path_rejects_empty_control_and_windows_drive_relative() {
        let base = Path::new(r"D:\repo");

        assert!(resolve_checked_path("", base).is_err());
        assert!(resolve_checked_path("   \t\n  ", base).is_err());
        assert!(resolve_checked_path("src/a\0b.rs", base).is_err());
        assert!(resolve_checked_path("src/a\nb.rs", base).is_err());
        assert!(resolve_checked_path("src/\x07bell.rs", base).is_err());

        let rel = resolve_checked_path("src/../src/lib.rs", base).expect("valid relative path");
        assert_eq!(rel, base.join("src").join("lib.rs"));

        for bad in ["C:foo", r"\foo", "/foo/bar"] {
            let err = resolve_checked_path(bad, base)
                .expect_err("drive-relative path must be rejected on Windows");
            assert!(
                err.contains("D:/path/to/repo"),
                "error must include full drive-letter example: {err}"
            );
        }
        assert_eq!(
            resolve_checked_path("/d/agyrs/src", base).expect("msys drive path"),
            PathBuf::from(r"D:\agyrs\src")
        );
        assert_eq!(
            resolve_checked_path("D:/path/to/repo/lib.rs", base).expect("full windows path"),
            PathBuf::from(r"D:\path\to\repo\lib.rs")
        );
    }
    #[test]
    fn resolve_path_and_checked_preserve_leading_spaces() {
        let base = Path::new(r"D:\repo");
        assert_eq!(
            resolve_path(" leading.txt", base),
            base.join(" leading.txt")
        );
        assert_eq!(
            resolve_checked_path(" leading.txt", base).expect("leading space file"),
            base.join(" leading.txt")
        );
        assert_eq!(
            resolve_checked_path("sub/ leading.txt", base).expect("nested leading space"),
            base.join("sub").join(" leading.txt")
        );
        assert_eq!(resolve_path(" ~", base), base.join(" ~"));
        assert!(resolve_checked_path("   \t\n  ", base).is_err());
        assert!(resolve_checked_path("\tleading.txt", base).is_err());
        assert!(resolve_checked_path("\nleading.txt", base).is_err());
    }

    #[test]
    fn windows_long_path_verbatim_threshold_and_comparison_symmetry() {
        let drive_prefix = r"D:\";
        let pad_239 = "a".repeat(WINDOWS_LONG_PATH_THRESHOLD_UTF16 - 1 - drive_prefix.len());
        let short_drive = format!("{drive_prefix}{pad_239}");
        assert_eq!(
            short_drive.encode_utf16().count(),
            WINDOWS_LONG_PATH_THRESHOLD_UTF16 - 1
        );
        assert_eq!(
            strip_windows_verbatim_if_short(PathBuf::from(format!(r"\\?\{short_drive}"))),
            PathBuf::from(&short_drive)
        );
        assert!(matches!(
            to_windows_io_path(Path::new(&short_drive)),
            Cow::Borrowed(_)
        ));

        let long_drive = format!("{short_drive}b");
        assert_eq!(
            long_drive.encode_utf16().count(),
            WINDOWS_LONG_PATH_THRESHOLD_UTF16
        );
        let verbatim_drive = PathBuf::from(format!(r"\\?\{long_drive}"));
        assert_eq!(
            strip_windows_verbatim_if_short(verbatim_drive.clone()),
            verbatim_drive
        );
        assert_eq!(
            to_windows_io_path(Path::new(&long_drive)).as_ref(),
            verbatim_drive.as_path()
        );

        let unc_prefix = r"\\server\share\";
        let pad_unc = "u".repeat(WINDOWS_LONG_PATH_THRESHOLD_UTF16 - unc_prefix.len());
        let long_unc = format!("{unc_prefix}{pad_unc}");
        assert_eq!(
            long_unc.encode_utf16().count(),
            WINDOWS_LONG_PATH_THRESHOLD_UTF16
        );
        let verbatim_unc = PathBuf::from(format!(r"\\?\UNC\server\share\{pad_unc}"));
        assert_eq!(
            strip_windows_verbatim_if_short(verbatim_unc.clone()),
            verbatim_unc
        );
        assert_eq!(
            to_windows_io_path(Path::new(&long_unc)).as_ref(),
            verbatim_unc.as_path()
        );

        let short_unc = format!(
            r"\\server\share\{}",
            "s".repeat(WINDOWS_LONG_PATH_THRESHOLD_UTF16 - 1 - unc_prefix.len())
        );
        assert_eq!(
            strip_windows_verbatim_if_short(PathBuf::from(format!(r"\\?\UNC\{}", &short_unc[2..]))),
            PathBuf::from(&short_unc)
        );

        // Comparison helpers remain symmetric when one side carries `\\?\` or `\\?\UNC\`.
        assert_eq!(
            rel_posix_under(Path::new(r"D:\repo"), Path::new(r"\\?\D:\repo\src\lib.rs")),
            Some("src/lib.rs".to_string())
        );
        assert_eq!(
            rel_posix_under(Path::new(r"\\?\D:\repo"), Path::new(r"D:\repo\src\lib.rs")),
            Some("src/lib.rs".to_string())
        );
        assert_eq!(
            rel_posix_under(
                Path::new(r"\\?\UNC\server\share\repo"),
                Path::new(r"\\server\share\repo\src\lib.rs")
            ),
            Some("src/lib.rs".to_string())
        );
        assert!(is_same_dir(
            Path::new(r"D:\repo\sub"),
            Path::new(r"\\?\D:\repo\sub")
        ));
    }
    #[test]
    fn verbatim_long_base_cwd_joins_posix_rel_without_forward_slashes() {
        let long_base = format!(r"D:\repo\{}", "a".repeat(240));
        let verbatim_base = PathBuf::from(format!(r"\\?\{long_base}"));
        let expected = PathBuf::from(format!(r"{long_base}\src\lib.rs"));

        assert_eq!(resolve_path("src/../src/lib.rs", &verbatim_base), expected);
        assert_eq!(
            resolve_checked_path("src/../src/lib.rs", &verbatim_base).expect("checked long join"),
            expected
        );

        let args =
            serde_json::Map::from_iter([("cwd".to_string(), Value::String("src/sub".into()))]);
        let tool_cwd =
            resolve_tool_cwd(&args, Some(&verbatim_base), Path::new(r"D:\"), None, |_| {
                None
            })
            .expect("resolve_tool_cwd with verbatim root");
        assert_eq!(tool_cwd, PathBuf::from(format!(r"\\?\{long_base}\src\sub")));

        // `to_windows_io_path` repairs accidental `/` or `..` inside verbatim paths and folds `..`
        // that shrink below the long-path threshold.
        assert_eq!(
            to_windows_io_path(Path::new(&format!(r"\\?\{long_base}\src/../lib.rs"))).as_ref(),
            Path::new(&format!(r"\\?\{long_base}\lib.rs"))
        );
        let collapsed = format!(r"D:\repo\{}\..\short.txt", "b".repeat(240));
        assert_eq!(
            to_windows_io_path(Path::new(&collapsed)).as_ref(),
            Path::new(r"D:\repo\short.txt")
        );
    }

    #[test]
    fn windows_system_dirs_are_rejected_as_unsafe_fallback_cwd() {
        assert!(is_windows_system_dir_with(
            Path::new(r"D:\WinSys"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new("d:/winsys/"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new(r"D:\WinSys\System32"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new("d:/winsys/system32/"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new(r"D:\WinSys\Temp\..\System32"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(!is_windows_system_dir_with(
            Path::new(r"D:\WinSys\Temp"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(!is_windows_system_dir_with(
            Path::new(r"D:\Projects\WinSys"),
            Some(r"D:\WinSys"),
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new(r"C:\Windows\System32"),
            None,
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new(r"c:\windows"),
            None,
            None,
        ));
        assert!(is_windows_system_dir_with(
            Path::new(r"E:\CustomWin\System32"),
            None,
            Some(r"E:\CustomWin"),
        ));

        let sys_root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| r"C:\Windows".to_string());
        let sys_root_path = PathBuf::from(&sys_root);
        let sys32_path = sys_root_path.join("System32");
        for blocked in [&sys_root_path, &sys32_path] {
            let reason = detect_unsafe_fallback_cwd(blocked, None)
                .expect("Windows system dir must be rejected as fallback cwd");
            assert!(
                reason.contains("Windows system directory"),
                "unexpected reason for {}: {reason}",
                blocked.display()
            );
        }
    }

    use proptest::prelude::*;

    fn paths_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn rel_segment_strategy() -> impl Strategy<Value = &'static str> {
        prop::sample::select(
            &[
                "a", "src", ".", "..", "..hidden", "中文", "测试", "🚀", "", "\\", "/", "\0",
            ][..],
        )
    }

    fn unicode_abs_or_rel_path_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just(r"D:\".to_string()),
                Just("d:/".to_string()),
                Just("/".to_string()),
                Just("repo".to_string()),
                Just("中文a".to_string()),
                Just("测试".to_string()),
                Just("🚀".to_string()),
                Just(r"\".to_string()),
                Just("/".to_string()),
                any::<String>(),
            ],
            0..6,
        )
        .prop_map(|v| v.concat())
    }

    proptest! {
        #![proptest_config(paths_prop_cfg())]

        #[test]
        fn prop_normalize_rel_posix_invariants_and_rel_posix_under_utf8_safety(
            segs in prop::collection::vec(rel_segment_strategy(), 0..10),
            sep in prop::sample::select(&["/", "\\"][..]),
            arb_rel in any::<String>(),
            root in unicode_abs_or_rel_path_strategy(),
            target in unicode_abs_or_rel_path_strategy(),
            bad_sep in prop::sample::select(&["%2f", "%2F", "%5c", "%5C", "%00", "\0"][..]),
            uri_seg in prop::sample::select(&["repo", "中文", "sub%20dir"][..]),
            use_unc in any::<bool>(),
        ) {
            for candidate in [segs.join(sep), arb_rel] {
                if let Some(norm) = normalize_rel_posix(&candidate) {
                    prop_assert_eq!(normalize_rel_posix(&norm), Some(norm.clone()));
                    prop_assert!(norm.split('/').all(|s| s != ".."));
                    prop_assert!(!norm.contains('\0'));
                    prop_assert!(!norm.contains('\\'));
                }
            }

            let _ = rel_posix_under(Path::new(&root), Path::new(&target));

            let bad_uri = if use_unc {
                format!("file://server/share/{uri_seg}{bad_sep}file.rs")
            } else {
                format!("file:///D:/{uri_seg}{bad_sep}file.rs")
            };
            prop_assert_eq!(file_uri_to_path(&bad_uri), None);
        }
    }

    #[test]
    fn plugin_data_resolution_isolation_and_hashing() {
        let base = std::env::temp_dir().join(format!("agyrs-paths-pdata-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("repo");
        let p1 = base.join("pdata1");
        let p2 = base.join("pdata2");
        let p3 = base.join("localapp");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&p1).unwrap();
        std::fs::create_dir_all(&p2).unwrap();
        std::fs::create_dir_all(&p3).unwrap();

        let resolved1 = resolve_plugin_data_dir_with(|k| match k {
            "AGYRS_PLUGIN_DATA" => Some(p1.to_string_lossy().into_owned()),
            "PLUGIN_DATA" => Some(p2.to_string_lossy().into_owned()),
            "LOCALAPPDATA" => Some(p3.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(resolved1.as_deref(), Some(p1.as_path()));

        let resolved2 = resolve_plugin_data_dir_with(|k| match k {
            "AGYRS_PLUGIN_DATA" => Some("relative/dir".to_string()),
            "PLUGIN_DATA" => Some(p2.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(resolved2.as_deref(), Some(p2.as_path()));

        let resolved3 = resolve_plugin_data_dir_with(|k| match k {
            "LOCALAPPDATA" => Some(p3.to_string_lossy().into_owned()),
            _ => None,
        });
        assert_eq!(resolved3, Some(p3.join("agyrs").join("data")));

        assert!(is_safe_private_storage_dir(&p1, &ws));
        assert!(!is_safe_private_storage_dir(&ws, &ws));
        assert!(!is_safe_private_storage_dir(&ws.join("sub"), &ws));

        let lower = PathBuf::from(ws.to_string_lossy().to_ascii_lowercase());
        assert_eq!(short_path_hash(&ws), short_path_hash(&lower));
        assert_eq!(short_str_hash("abc").len(), 16);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn percent_decode_uri_path_decodes_utf8_and_rejects_encoded_separators_nul_and_truncation() {
        assert_eq!(
            percent_decode_uri_path("D:/my%20repo/src/a%2Bb.rs"),
            Some("D:/my repo/src/a+b.rs".to_string())
        );
        assert_eq!(
            percent_decode_uri_path("D:/%E4%B8%AD%E6%96%87/file%20name.rs"),
            Some("D:/中文/file name.rs".to_string())
        );
        assert_eq!(
            percent_decode_uri_path("D:/%e4%b8%ad%e6%96%87/lower.rs"),
            Some("D:/中文/lower.rs".to_string())
        );
        assert_eq!(
            percent_decode_uri_path("/usr/local/src/lib.rs"),
            Some("/usr/local/src/lib.rs".to_string())
        );

        for rejected in [
            "D:/repo/a%2Fb.rs",
            "D:/repo/a%2fb.rs",
            "D:/repo/a%5Cb.rs",
            "D:/repo/a%5cb.rs",
            "D:/repo/a%00b.rs",
            "D:/repo/a\0b.rs",
            "D:/repo/trailing%",
            "D:/repo/short%2",
            "D:/repo/bad%ZZhex",
            "D:/repo/bad%2Ghex",
            "D:/repo/invalid%FF%FEutf8",
        ] {
            assert_eq!(
                percent_decode_uri_path(rejected),
                None,
                "expected percent_decode_uri_path to reject {rejected:?}"
            );
        }
    }

    mod path_key_proptests {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn prop_rel_posix_under_collapses_dotdot_and_ignores_windows_case_and_verbatim(
                drive in prop_oneof![Just('C'), Just('c'), Just('D'), Just('d')],
                root_seg in "[A-Za-z][A-Za-z0-9_-]{1,8}",
                sub_segs in proptest::collection::vec("[A-Za-z][A-Za-z0-9_-]{1,8}", 1..4),
                detour in "[A-Za-z][A-Za-z0-9_-]{1,8}",
                file_stem in "[A-Za-z][A-Za-z0-9_-]{1,8}",
                verbatim_base in any::<bool>(),
                verbatim_target in any::<bool>(),
            ) {
                let base_plain = format!("{drive}:\\{root_seg}");
                let base = PathBuf::from(if verbatim_base {
                    format!(r"\\?\{base_plain}")
                } else {
                    base_plain
                });
                let expected_rel = format!("{}/{file_stem}.rs", sub_segs.join("/"));
                let alt_drive = if drive.is_ascii_uppercase() {
                    drive.to_ascii_lowercase()
                } else {
                    drive.to_ascii_uppercase()
                };
                let messy_tail = format!(
                    "{}\\{detour}\\..\\{file_stem}.rs",
                    sub_segs.join("\\")
                );
                let target = PathBuf::from(if verbatim_target {
                    format!(r"\\?\{alt_drive}:\{}\{}", root_seg.to_ascii_uppercase(), messy_tail)
                } else {
                    format!(
                        "{alt_drive}:/{}/{}",
                        root_seg.to_ascii_lowercase(),
                        messy_tail.replace('\\', "/")
                    )
                });
                let rel = rel_posix_under(&base, &target);
                prop_assert_eq!(rel.as_deref(), Some(expected_rel.as_str()));

                let escaped = PathBuf::from(if verbatim_target {
                    format!(r"\\?\{alt_drive}:\{}\sub\..\..\outside.rs", root_seg.to_ascii_uppercase())
                } else {
                    format!("{alt_drive}:/{}/sub/../../outside.rs", root_seg.to_ascii_lowercase())
                });
                prop_assert_eq!(rel_posix_under(&base, &escaped), None);
            }
        }
    }
}
