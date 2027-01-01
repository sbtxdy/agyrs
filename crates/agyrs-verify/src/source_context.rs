//! Workspace-bounded source context extraction for failed verify/build logs.

use crate::root_cause::{Diagnostic, DiagnosticKind, diagnostics};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::{
    RequestedEncoding, decode_text_buffer, decode_text_buffer_with_gb_fallback, normalize_crlf_cow,
};
use agyrs_core::paths::{
    get_home_dir, has_windows_ntfs_ads, is_filesystem_root, is_same_dir,
    is_windows_drive_relative_path, is_windows_reserved_device_path, is_windows_unc_path,
    normalize_lexical, rel_posix_under, strip_windows_verbatim, to_posix_path,
};
use agyrs_core::rev::content_rev;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_CONTEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REV_FILE_BYTES: u64 = 512 * 1024;
const MAX_WORKSPACE_ASCENT: usize = 16;
const MAX_MANIFEST_PROBE_BYTES: u64 = 64 * 1024;
const CONTEXT_RADIUS_LINES: usize = 3;
const MAX_LINE_DISPLAY_CHARS: usize = 160;
const MAX_SCAN_LINES: usize = 400;
const MAX_UNRESOLVED_PROBES: usize = 30;
const FALLBACK_HEAD_LINES: usize = 800;
const FALLBACK_TAIL_LINES: usize = 1_200;
const ALWAYS_DEPENDENCY_DIR_SEGMENTS: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "site-packages",
    "dist-packages",
    ".tox",
    "__pycache__",
];
const BUILD_DEPENDENCY_DIR_SEGMENTS: &[&str] = &["target", "vendor"];
const SOURCE_ROOT_SEGMENTS: &[&str] = &[
    "src", "lib", "app", "tests", "test", "spec", "pkg", "internal", "cmd",
];

struct LocationPatterns {
    header_location: Regex,
    rust_arrow: Regex,
    python_file: Regex,
    ts_paren: Regex,
    ts_paren_compact: Regex,
    paren_colon_line: Regex,
    colon_line: Regex,
    colon_line_compact: Regex,
}

fn patterns() -> &'static LocationPatterns {
    static PATS: OnceLock<LocationPatterns> = OnceLock::new();
    PATS.get_or_init(|| LocationPatterns {
        // Whole diagnostic path, including spaces in MSVC/TS/GCC/Go source directories.
        header_location: Regex::new(r"^\s*(.+?\.[A-Za-z0-9_]+)(?:\((\d+)(?:,\d+)?\)|:(\d+)(?::\d+)?):\s+")
            .expect("valid compiler location pattern"),
        // Rust compiler: `  --> src/main.rs:42:5` or `  --> C:\My Repo\src\main.rs:42:5`
        rust_arrow: Regex::new(
            r"(?:-->|:::)\s+((?:[A-Za-z]:[\\/])?[^\r\n:]+?):(\d+)(?::\d+)?(?:\s|$)",
        )
        .expect("valid rust_arrow regex"),
        // Python traceback: `File "/path/to/app.py", line 42`
        python_file: Regex::new(r#"File "([^"]+)", line (\d+)"#).expect("valid python_file regex"),
        // TypeScript / MSVC: `src/app.ts(42,10): error TS...` or `1>D:\My Repo\main.cpp(42):`
        ts_paren: Regex::new(
            r#"(?:^|[\s(>])((?:[A-Za-z]:[\\/][^\r\n()<>:"|?*]+?|[^\s()<>:"|?*]+?)\.[A-Za-z0-9_]+)\((\d+)(?:,\d+)?\)"#,
        )
        .expect("valid ts_paren regex"),
        // Compact non-whitespace fallback so a leading `C:\dir` on the same line never hides a later `src/app.ts(12,3)`.
        ts_paren_compact: Regex::new(
            r#"(?:^|[\s(>])((?:[A-Za-z]:[\\/])?[^\s()<>:"|?*]+?\.[A-Za-z0-9_]+)\((\d+)(?:,\d+)?\)"#,
        )
        .expect("valid ts_paren_compact regex"),
        // Parenthesized stack frame path, allowing spaces inside `(...)`:
        // `at fn (D:\My Repo\src\a.ts:10:3)`, `at fn (my dir/src/a.ts:10:3)`
        paren_colon_line: Regex::new(
            r#"\(\s*((?:file:///(?:[A-Za-z]:[\\/])?|[A-Za-z]:[\\/])?[^\r\n()<>:"'|?*\[\]]+?\.[A-Za-z0-9_]+):(\d+)(?::\d+)?\s*\)"#,
        )
        .expect("valid paren_colon_line regex"),
        // Generic `file:///path/foo.ts:42:5`, `src/foo.rs:42:5`, `C:\My Repo\b.rs:42:5`, `foo.go:42:`
        colon_line: Regex::new(
            r#"(?:^|[\s(\['"])((?:(?:file:///(?:[A-Za-z]:[\\/])?|[A-Za-z]:[\\/])[^\r\n()<>:"'|?*\[\]]+?|[^\s()<>:"'|?*\[\]]+?)\.[A-Za-z0-9_]+):(\d+)(?::\d+)?(?:$|[\s:)\],'"`])"#,
        )
        .expect("valid colon_line regex"),
        // Compact non-whitespace fallback so a leading `C:\dir` / `file:///dir` never swallows a later `src/main.rs:42`.
        colon_line_compact: Regex::new(
            r#"(?:^|[\s(\['"])((?:file:///)?(?:[A-Za-z]:[\\/])?[^\s()<>:"'|?*\[\]]+?\.[A-Za-z0-9_]+):(\d+)(?::\d+)?(?:$|[\s:)\],'"`])"#,
        )
        .expect("valid colon_line_compact regex"),
    })
}

fn normalize_raw_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(|c| matches!(c, '\'' | '"' | '`'));
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("node:")
        || trimmed.starts_with('<')
    {
        return None;
    }
    if lower.starts_with("file:///") {
        if let Some(win_path) = agyrs_core::paths::file_uri_to_path(trimmed) {
            return Some(win_path.to_string_lossy().into_owned());
        }
        let without_frag = trimmed[8..].split('#').next().unwrap_or("");
        let without_query = without_frag.split('?').next().unwrap_or(without_frag);
        let decoded = agyrs_core::paths::percent_decode_uri_path(without_query)?;
        if decoded.is_empty() || decoded.contains('\0') {
            return None;
        }
        let is_win_drive = decoded.as_bytes().get(1) == Some(&b':')
            && decoded
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic);
        if is_win_drive {
            return Some(decoded);
        }
        return Some(format!("/{decoded}"));
    }
    Some(trimmed.to_string())
}

fn is_always_dependency_dir_segment(seg: &str) -> bool {
    ALWAYS_DEPENDENCY_DIR_SEGMENTS
        .iter()
        .any(|dir| seg.eq_ignore_ascii_case(dir))
}

fn is_build_dependency_dir_segment(seg: &str) -> bool {
    BUILD_DEPENDENCY_DIR_SEGMENTS
        .iter()
        .any(|dir| seg.eq_ignore_ascii_case(dir))
}

fn is_source_root_segment(seg: &str) -> bool {
    SOURCE_ROOT_SEGMENTS
        .iter()
        .any(|dir| seg.eq_ignore_ascii_case(dir))
}

fn is_absolute_raw_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with('\\')
        || (path.len() >= 3
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'))
}

fn is_dependency_path_scoped(path: &str, check_build_dirs: bool) -> bool {
    let segments: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.len() < 2 {
        return false;
    }
    let dir_segments = &segments[..segments.len() - 1];
    let mut under_source_root = false;
    for (idx, &seg) in dir_segments.iter().enumerate() {
        if is_always_dependency_dir_segment(seg)
            || (check_build_dirs && !under_source_root && is_build_dependency_dir_segment(seg))
            || (idx == 0 && seg.eq_ignore_ascii_case("rustc"))
            || (seg.eq_ignore_ascii_case(".cargo")
                && dir_segments
                    .get(idx + 1)
                    .is_some_and(|n| n.eq_ignore_ascii_case("registry")))
            || (seg.eq_ignore_ascii_case(".rustup")
                && dir_segments
                    .get(idx + 1)
                    .is_some_and(|n| n.eq_ignore_ascii_case("toolchains")))
            || (seg.eq_ignore_ascii_case("pkg")
                && dir_segments
                    .get(idx + 1)
                    .is_some_and(|n| n.eq_ignore_ascii_case("mod"))
                && dir_segments[idx + 2..].iter().any(|s| s.contains('@')))
            || ((seg.eq_ignore_ascii_case("go") || seg.eq_ignore_ascii_case("libexec"))
                && dir_segments
                    .get(idx + 1)
                    .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                && dir_segments.get(idx + 2).is_some_and(|n| {
                    n.eq_ignore_ascii_case("testing") || n.eq_ignore_ascii_case("runtime")
                }))
        {
            return true;
        }
        if is_source_root_segment(seg) {
            under_source_root = true;
        }
    }
    false
}

pub(crate) fn is_dependency_path(path: &str) -> bool {
    is_dependency_path_scoped(path, true)
}

fn is_dependency_workspace_file(canon_cwd: &Path, canon_file: &Path) -> bool {
    rel_posix_under(canon_cwd, canon_file).is_some_and(|rel| is_dependency_path(&rel))
}

fn strip_cwd_prefix_for_dep_check(raw_path: &str, cwd: &Path) -> Option<String> {
    let norm_cand = normalize_lexical(Path::new(raw_path));
    let norm_cwd = normalize_lexical(cwd);
    if let Some(rel) = rel_posix_under(&norm_cwd, &norm_cand) {
        return Some(rel);
    }
    let cwd_posix = to_posix_path(&norm_cwd.to_string_lossy());
    let cand_posix = to_posix_path(&norm_cand.to_string_lossy());
    let cwd_trimmed = cwd_posix.trim_end_matches('/');
    if cwd_trimmed.is_empty() {
        return None;
    }
    let cand_bytes = cand_posix.as_bytes();
    let cwd_len = cwd_trimmed.len();
    if cand_bytes.len() > cwd_len
        && cand_bytes[cwd_len] == b'/'
        && cand_posix.is_char_boundary(cwd_len)
        && cand_posix[..cwd_len].eq_ignore_ascii_case(cwd_trimmed)
    {
        return Some(cand_posix[cwd_len + 1..].to_string());
    }
    None
}

pub(crate) fn is_dependency_frame_line(line: &str, cwd: Option<&Path>) -> bool {
    let candidates = extract_line_candidates(line);
    if candidates.is_empty() {
        let trimmed = line.trim();
        return trimmed.contains("node:")
            || trimmed.contains("<anonymous>")
            || trimmed.ends_with("(native)")
            || trimmed.contains("File \"<");
    }
    candidates.iter().any(|(path, _)| {
        if let Some(base) = cwd
            && is_absolute_raw_path(path)
            && let Some(rel) = strip_cwd_prefix_for_dep_check(path, base)
        {
            return is_dependency_path_scoped(&rel, true);
        }
        // Without a stripped workspace prefix on an absolute path, skip `target`/`vendor`
        // so workspaces located under e.g. `D:\vendor\my-app` aren't misclassified.
        let check_build_dirs = !is_absolute_raw_path(path);
        is_dependency_path_scoped(path, check_build_dirs)
    })
}

/// Parse candidate source paths and one-based line numbers without opening files.
/// The paths come from untrusted diagnostic output and still need workspace checks.
pub fn extract_line_candidates(line: &str) -> Vec<(String, usize)> {
    let bytes = line.as_bytes();
    let has_colon = bytes.contains(&b':');
    let has_paren = bytes.contains(&b'(');
    let has_quote = bytes.contains(&b'"');
    if !has_colon && !has_paren && !has_quote {
        return Vec::new();
    }
    let has_dot = bytes.contains(&b'.');
    let pats = patterns();
    let mut out = Vec::new();
    let mut push = |raw: &str, line_str: &str| {
        if let Some(norm) = normalize_raw_path(raw)
            && let Ok(line_no) = line_str.parse::<usize>()
            && line_no >= 1
            && !out.iter().any(|(p, l)| p == &norm && *l == line_no)
        {
            out.push((norm, line_no));
        }
    };

    if has_colon
        && has_dot
        && let Some(cap) = pats.header_location.captures(line)
        && let Some(num) = cap.get(2).or_else(|| cap.get(3))
    {
        push(&cap[1], num.as_str());
    }
    if has_colon
        && (line.contains("-->") || line.contains(":::"))
        && let Some(cap) = pats.rust_arrow.captures(line)
    {
        push(&cap[1], &cap[2]);
    }
    if has_quote
        && line.contains("File \"")
        && let Some(cap) = pats.python_file.captures(line)
    {
        push(&cap[1], &cap[2]);
    }
    if has_paren && has_dot {
        for cap in pats.ts_paren.captures_iter(line) {
            push(&cap[1], &cap[2]);
        }
        for cap in pats.ts_paren_compact.captures_iter(line) {
            push(&cap[1], &cap[2]);
        }
    }
    if has_colon && has_dot {
        if has_paren {
            for cap in pats.paren_colon_line.captures_iter(line) {
                push(&cap[1], &cap[2]);
            }
        }
        for cap in pats.colon_line.captures_iter(line) {
            push(&cap[1], &cap[2]);
        }
        for cap in pats.colon_line_compact.captures_iter(line) {
            push(&cap[1], &cap[2]);
        }
    }
    out
}

fn reject_windows_source_path(raw_path: &str, cwd: &Path) -> bool {
    // Device and verbatim paths must be screened before even a metadata lookup.
    if matches!(
        raw_path.as_bytes(),
        [b'\\' | b'/', b'\\' | b'/', b'.' | b'?', b'\\' | b'/', ..]
    ) || is_windows_reserved_device_path(raw_path)
        || has_windows_ntfs_ads(raw_path)
        || is_windows_drive_relative_path(raw_path)
    {
        return true;
    }
    if !is_windows_unc_path(raw_path) {
        return false;
    }
    let cwd_str = cwd.to_string_lossy();
    let cwd_is_unc = is_windows_unc_path(&cwd_str)
        || cwd_str.starts_with(r"\\?\UNC\")
        || cwd_str.starts_with(r"\\?\unc\");
    if !cwd_is_unc {
        return true;
    }
    let norm_cand = normalize_lexical(Path::new(raw_path));
    let norm_cwd = normalize_lexical(cwd);
    !norm_cand.starts_with(&norm_cwd)
}

fn read_bounded_manifest(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_PROBE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_MANIFEST_PROBE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn is_cargo_workspace_manifest(path: &Path) -> bool {
    let Some(text) = read_bounded_manifest(path) else {
        return false;
    };
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[workspace]" || trimmed.starts_with("[workspace.")
    })
}

fn is_package_json_workspace(path: &Path) -> bool {
    let Some(text) = read_bounded_manifest(path) else {
        return false;
    };
    static WORKSPACES_RE: OnceLock<Regex> = OnceLock::new();
    WORKSPACES_RE
        .get_or_init(|| Regex::new(r#""workspaces"\s*:"#).expect("valid workspaces regex"))
        .is_match(&text)
}

fn is_workspace_root_marker(dir: &Path) -> (bool, bool) {
    let has_git = dir.join(".git").exists();
    if has_git {
        return (true, true);
    }
    let has_workspace_file = dir.join("pnpm-workspace.yaml").is_file()
        || dir.join("go.work").is_file()
        || dir.join("nx.json").is_file()
        || dir.join("turbo.json").is_file()
        || dir.join("lerna.json").is_file()
        || is_cargo_workspace_manifest(&dir.join("Cargo.toml"))
        || is_package_json_workspace(&dir.join("package.json"));
    (has_workspace_file, false)
}

fn is_disallowed_ascent_stop(dir: &Path) -> bool {
    if is_filesystem_root(dir) {
        return true;
    }
    let temp = std::env::temp_dir();
    if is_same_dir(dir, &temp) {
        return true;
    }
    if let Some(home) = get_home_dir()
        && is_same_dir(dir, &home)
    {
        return true;
    }
    false
}

/// Walks ancestors of `canon_cwd` up to the enclosing git/workspace root (bounded safely).
fn find_enclosing_workspace_roots(canon_cwd: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut current = canon_cwd.parent();
    for _ in 0..MAX_WORKSPACE_ASCENT {
        let Some(dir) = current else {
            break;
        };
        if is_disallowed_ascent_stop(dir) {
            break;
        }
        let (is_root, is_git) = is_workspace_root_marker(dir);
        if is_root {
            roots.push(dir.to_path_buf());
            if is_git {
                break;
            }
        }
        current = dir.parent();
    }
    roots
}

fn is_sensitive_source_path(path: &Path) -> bool {
    let has_sensitive_dir = path.components().any(|comp| {
        let std::path::Component::Normal(part) = comp else {
            return false;
        };
        let Some(seg) = part.to_str() else {
            return false;
        };
        matches!(
            seg.to_ascii_lowercase().as_str(),
            ".git" | ".ssh" | ".aws" | ".gnupg" | ".docker" | ".kube"
        )
    });
    if has_sensitive_dir {
        return true;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), ".env" | ".npmrc" | ".netrc" | ".pypirc")
        || lower.starts_with(".env.")
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_dsa")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".jks")
        || lower.ends_with(".keystore")
}

fn verify_candidate_under_root(candidate: &Path, canon_root: &Path) -> Option<PathBuf> {
    if is_sensitive_source_path(candidate) {
        return None;
    }
    let meta = fs::metadata(candidate).ok()?;
    if !meta.is_file() || meta.len() > MAX_CONTEXT_FILE_BYTES {
        return None;
    }
    let canon_file = fs::canonicalize(candidate).ok()?;
    if !canon_file.starts_with(canon_root) || is_sensitive_source_path(&canon_file) {
        return None;
    }
    Some(canon_file)
}

fn resolve_workspace_file(
    raw_path: &str,
    cwd: &Path,
    canon_cwd: &Path,
    fallback_roots: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    if reject_windows_source_path(raw_path, cwd) || is_sensitive_source_path(Path::new(raw_path)) {
        return None;
    }
    let path = Path::new(raw_path);
    if path.is_absolute() {
        if let Some(canon) = verify_candidate_under_root(path, canon_cwd) {
            return Some((canon, canon_cwd.to_path_buf()));
        }
        for root in fallback_roots {
            if let Some(canon) = verify_candidate_under_root(path, root) {
                return Some((canon, root.clone()));
            }
        }
        return None;
    }
    let cwd_candidate = cwd.join(path);
    if let Some(canon) = verify_candidate_under_root(&cwd_candidate, canon_cwd) {
        return Some((canon, canon_cwd.to_path_buf()));
    }
    for root in fallback_roots {
        if let Some(canon) = verify_candidate_under_root(&cwd_candidate, root) {
            return Some((canon, root.clone()));
        }
        if let Some(canon) = verify_candidate_under_root(&root.join(path), root) {
            return Some((canon, root.clone()));
        }
    }
    None
}

fn preview(line: &str) -> String {
    let clipped = slice_safe_chars(line, MAX_LINE_DISPLAY_CHARS);
    if clipped.len() == line.len() {
        line.to_owned()
    } else {
        format!(
            "{}...",
            slice_safe_chars(clipped, MAX_LINE_DISPLAY_CHARS - 3)
        )
    }
}

struct SourceFile {
    lines: BTreeMap<usize, String>,
    rev: Option<String>,
}

fn collect_wanted_lines(text: &str, wanted: &BTreeSet<usize>) -> BTreeMap<usize, String> {
    let mut found = BTreeMap::new();
    if text.is_empty() {
        if wanted.contains(&1) {
            found.insert(1, String::new());
        }
        return found;
    }
    for (idx, line) in text.lines().enumerate() {
        if wanted.contains(&(idx + 1)) {
            found.insert(idx + 1, preview(line));
        }
    }
    found
}

/// Reads small files in full to compute exact `content_rev` (`<= MAX_REV_FILE_BYTES`), while
/// lazily reading larger UTF-8/ASCII files line-by-line without hashing the whole file.
fn read_source_lines(path: &Path, wanted: &BTreeSet<usize>) -> Option<SourceFile> {
    let file = fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len > MAX_CONTEXT_FILE_BYTES {
        return None;
    }
    let mut reader = BufReader::new(file.take(MAX_CONTEXT_FILE_BYTES + 1));
    let probe = reader.fill_buf().ok()?;
    if probe.starts_with(&[0xff, 0xfe]) || probe.starts_with(&[0xfe, 0xff]) {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_CONTEXT_FILE_BYTES {
            return None;
        }
        let text = decode_text_buffer(
            &bytes,
            &path.to_string_lossy(),
            RequestedEncoding::Auto,
            false,
        )
        .ok()?;
        let rev = (bytes.len() as u64 <= MAX_REV_FILE_BYTES)
            .then(|| content_rev(&normalize_crlf_cow(&text.raw_content)));
        return Some(SourceFile {
            lines: collect_wanted_lines(&text.raw_content, wanted),
            rev,
        });
    }
    if probe.contains(&0) {
        return None;
    }
    if file_len <= MAX_REV_FILE_BYTES {
        let mut bytes = Vec::with_capacity(file_len as usize);
        reader.read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_CONTEXT_FILE_BYTES || bytes.contains(&0) {
            return None;
        }
        if let Ok(decoded) = decode_text_buffer_with_gb_fallback(
            &bytes,
            &path.to_string_lossy(),
            RequestedEncoding::Auto,
            true,
        ) {
            let rev = (bytes.len() as u64 <= MAX_REV_FILE_BYTES)
                .then(|| content_rev(&normalize_crlf_cow(&decoded.raw_content)));
            return Some(SourceFile {
                lines: collect_wanted_lines(&decoded.raw_content, wanted),
                rev,
            });
        }
        let mut found = BTreeMap::new();
        let last = wanted.last().copied().unwrap_or_default();
        if bytes.is_empty() {
            if wanted.contains(&1) {
                found.insert(1, String::new());
            }
            return Some(SourceFile {
                lines: found,
                rev: None,
            });
        }
        for (idx, raw) in bytes.split(|&b| b == b'\n').enumerate() {
            let line_no = idx + 1;
            if line_no > last {
                break;
            }
            if wanted.contains(&line_no) {
                let line = String::from_utf8_lossy(raw);
                let line = line.trim_end_matches('\r');
                let line = if line_no == 1 {
                    line.trim_start_matches('\u{feff}')
                } else {
                    line
                };
                found.insert(line_no, preview(line));
            }
        }
        return Some(SourceFile {
            lines: found,
            rev: None,
        });
    }
    let mut found = BTreeMap::new();
    let mut bytes = Vec::new();
    let mut count = 0;
    let last = wanted.last().copied().unwrap_or_default();
    for line_no in 1..=last {
        bytes.clear();
        let n = reader.read_until(b'\n', &mut bytes).ok()?;
        if n == 0 {
            if line_no == 1 {
                found.insert(1, String::new());
            }
            break;
        }
        count += n as u64;
        if count > MAX_CONTEXT_FILE_BYTES || bytes.contains(&0) {
            return None;
        }
        if wanted.contains(&line_no) {
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim_end_matches(['\n', '\r']);
            let line = if line_no == 1 {
                line.trim_start_matches('\u{feff}')
            } else {
                line
            };
            found.insert(line_no, preview(line));
        }
    }
    Some(SourceFile {
        lines: found,
        rev: None,
    })
}

struct Window {
    file: PathBuf,
    root: PathBuf,
    targets: Vec<usize>,
    from: usize,
    to: usize,
}

impl Window {
    fn render(&self, source: &SourceFile) -> String {
        let path = rel_posix_under(&self.root, &self.file).unwrap_or_else(|| {
            to_posix_path(&strip_windows_verbatim(self.file.clone()).to_string_lossy())
        });
        let mut out = match &source.rev {
            Some(rev) => format!("Source context ({path}:{}): [rev:{rev}]", self.targets[0]),
            None => format!("Source context ({path}:{}):", self.targets[0]),
        };
        let to = source
            .lines
            .range(..=self.to)
            .next_back()
            .map_or(self.to, |(&line, _)| line);
        let width = to.to_string().len();
        for (&line_no, line) in source.lines.range(self.from..=to) {
            let marker = if self.targets.contains(&line_no) {
                '>'
            } else {
                ' '
            };
            let _ = write!(out, "\n{marker} {line_no:>width$} | {line}");
        }
        out
    }
}

type SourceCache = HashMap<PathBuf, Option<SourceFile>>;

fn fallback_location_groups(lines: &[&str]) -> Vec<Vec<(String, usize)>> {
    let total = lines.len();
    let head_end = total.min(FALLBACK_HEAD_LINES);
    let tail_start = total.saturating_sub(FALLBACK_TAIL_LINES).max(head_end);
    lines[..head_end]
        .iter()
        .chain(lines[tail_start..].iter())
        .map(|line| extract_line_candidates(line))
        .filter(|g| !g.is_empty())
        .collect()
}

fn block_location_groups(lines: &[&str], blocks: &[Diagnostic]) -> Vec<Vec<(String, usize)>> {
    let mut seen = HashSet::new();
    blocks
        .iter()
        .filter_map(|block| {
            if let Some(key) = &block.key
                && !seen.insert(key)
            {
                return None;
            }
            let mut candidates: Vec<_> = lines[block.start..block.end]
                .iter()
                .flat_map(|line| extract_line_candidates(line))
                .collect();
            if matches!(
                block.kind,
                DiagnosticKind::Traceback | DiagnosticKind::Pytest
            ) {
                // Python tracebacks and pytest sections print the innermost frame last.
                candidates.reverse();
            }
            (!candidates.is_empty()).then_some(candidates)
        })
        .take(MAX_SCAN_LINES)
        .collect()
}

type ResolvedWorkspacePath = Option<(PathBuf, PathBuf, bool)>;

struct WindowResolveState<'a> {
    cwd: &'a Path,
    canon_cwd: &'a Path,
    fallback_roots: &'a [PathBuf],
    paths: HashMap<String, ResolvedWorkspacePath>,
    unresolved_probes: usize,
}

impl<'a> WindowResolveState<'a> {
    fn new(cwd: &'a Path, canon_cwd: &'a Path, fallback_roots: &'a [PathBuf]) -> Self {
        Self {
            cwd,
            canon_cwd,
            fallback_roots,
            paths: HashMap::new(),
            unresolved_probes: 0,
        }
    }

    fn resolve(&mut self, raw: &str) -> Option<&(PathBuf, PathBuf, bool)> {
        if !self.paths.contains_key(raw) {
            if self.unresolved_probes >= MAX_UNRESOLVED_PROBES {
                return None;
            }
            let res = resolve_workspace_file(raw, self.cwd, self.canon_cwd, self.fallback_roots)
                .map(|(canon, resolved_root)| {
                    let dep = is_dependency_workspace_file(&resolved_root, &canon);
                    (canon, resolved_root, dep)
                });
            if res.is_none() {
                self.unresolved_probes += 1;
            }
            self.paths.insert(raw.to_owned(), res);
        }
        self.paths.get(raw).and_then(Option::as_ref)
    }
}

fn pick_readable_candidate(
    candidates: &[(PathBuf, PathBuf, usize, bool)],
    dep_only: bool,
    wanted: &HashMap<PathBuf, BTreeSet<usize>>,
    sources: &mut SourceCache,
) -> Option<(PathBuf, PathBuf, usize)> {
    candidates
        .iter()
        .find(|(path, _, line, is_dep)| {
            *is_dep == dep_only
                && sources
                    .entry(path.clone())
                    .or_insert_with(|| {
                        wanted
                            .get(path)
                            .and_then(|set| read_source_lines(path, set))
                    })
                    .as_ref()
                    .is_some_and(|source| source.lines.contains_key(line))
        })
        .map(|(path, root, line, _)| (path.clone(), root.clone(), *line))
}

fn push_window(
    windows: &mut Vec<Window>,
    seen_targets: &mut HashSet<(PathBuf, usize)>,
    file: PathBuf,
    root: PathBuf,
    n: usize,
) {
    if !seen_targets.insert((file.clone(), n)) {
        return;
    }
    let radius = if windows.is_empty() {
        CONTEXT_RADIUS_LINES
    } else {
        2
    };
    let from = n.saturating_sub(radius).max(1);
    let to = n.saturating_add(radius);
    let mut merged = Window {
        file,
        root,
        targets: vec![n],
        from,
        to,
    };
    let mut insert_at = windows.len();
    for i in (0..windows.len()).rev() {
        let window = &windows[i];
        if window.file == merged.file && window.targets.iter().any(|target| target.abs_diff(n) <= 6)
        {
            let mut earlier = windows.remove(i);
            earlier.targets.extend(merged.targets);
            earlier.from = earlier.from.min(merged.from);
            earlier.to = earlier.to.max(merged.to);
            merged = earlier;
            insert_at = i;
        }
    }
    windows.insert(insert_at, merged);
}

fn collect_windows(
    raw_groups: Vec<Vec<(String, usize)>>,
    limit: usize,
    demote_dep_groups: bool,
    resolver: &mut WindowResolveState<'_>,
) -> (Vec<Window>, SourceCache) {
    let mut wanted = HashMap::<PathBuf, BTreeSet<usize>>::new();
    let groups: Vec<Vec<_>> = raw_groups
        .into_iter()
        .map(|group| {
            group
                .into_iter()
                .filter_map(|(raw, n)| {
                    let (path, root, is_dep) = resolver.resolve(&raw)?;
                    let radius = CONTEXT_RADIUS_LINES;
                    wanted
                        .entry(path.clone())
                        .or_default()
                        .extend(n.saturating_sub(radius).max(1)..=n.saturating_add(radius));
                    Some((path.clone(), root.clone(), n, *is_dep))
                })
                .collect()
        })
        .collect();
    let mut sources = HashMap::new();
    let mut windows: Vec<Window> = Vec::new();
    let mut seen_targets = HashSet::new();
    if demote_dep_groups {
        for candidates in &groups {
            if let Some((file, root, n)) =
                pick_readable_candidate(candidates, false, &wanted, &mut sources)
            {
                push_window(&mut windows, &mut seen_targets, file, root, n);
                if seen_targets.len() == limit {
                    break;
                }
            }
        }
        if windows.is_empty() {
            for candidates in &groups {
                if let Some((file, root, n)) =
                    pick_readable_candidate(candidates, true, &wanted, &mut sources)
                {
                    push_window(&mut windows, &mut seen_targets, file, root, n);
                    if seen_targets.len() == limit {
                        break;
                    }
                }
            }
        }
    } else {
        for candidates in &groups {
            let Some((file, root, n)) =
                pick_readable_candidate(candidates, false, &wanted, &mut sources)
                    .or_else(|| pick_readable_candidate(candidates, true, &wanted, &mut sources))
            else {
                continue;
            };
            push_window(&mut windows, &mut seen_targets, file, root, n);
            if seen_targets.len() == limit {
                break;
            }
        }
    }
    (windows, sources)
}

/// Collect up to min(max_snippets, 5) independent workspace-local diagnostics in log order.
/// Nearby targets share a displayed window. Both separators and complete windows count against
/// the byte limit.
pub(crate) fn extract_top_error_contexts(
    text: &str,
    cwd: &Path,
    max_snippets: usize,
    budget_bytes: usize,
) -> Vec<String> {
    let limit = max_snippets.min(5);
    if limit == 0 || budget_bytes == 0 {
        return Vec::new();
    }
    let Ok(canon_cwd) = fs::canonicalize(cwd) else {
        return Vec::new();
    };
    let fallback_roots = find_enclosing_workspace_roots(&canon_cwd);
    let lines: Vec<_> = text.lines().collect();
    let blocks = diagnostics(&lines);
    let mut resolver = WindowResolveState::new(cwd, &canon_cwd, &fallback_roots);
    let (mut windows, mut sources) = if blocks.is_empty() {
        collect_windows(fallback_location_groups(&lines), limit, true, &mut resolver)
    } else {
        collect_windows(
            block_location_groups(&lines, &blocks),
            limit,
            false,
            &mut resolver,
        )
    };
    if windows.is_empty() && !blocks.is_empty() {
        (windows, sources) =
            collect_windows(fallback_location_groups(&lines), limit, true, &mut resolver);
    }
    let mut snippets = Vec::new();
    let mut remaining = budget_bytes;
    for window in windows {
        let Some(source) = sources.get(&window.file).and_then(Option::as_ref) else {
            continue;
        };
        let snippet = window.render(source);
        let cost = snippet.len() + if snippets.is_empty() { 0 } else { 2 };
        if cost > remaining {
            break;
        }
        remaining -= cost;
        snippets.push(snippet);
    }
    snippets
}

#[cfg(test)]
fn extract_first_error_source_context(text: &str, cwd: &Path) -> Option<String> {
    extract_top_error_contexts(text, cwd, 1, usize::MAX)
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agyrs-verify-ctx-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn contexts_follow_distinct_causes_merge_nearby_and_yield_to_the_main_message() {
        use crate::{prepare_compact_command_output, render_prepared_to_bytes};

        let work = TempDir::new("groups");
        fs::write(
            work.path().join("a.rs"),
            (1..=30).map(|i| format!("行{i}\n")).collect::<String>(),
        )
        .expect("source");
        fs::write(work.path().join("mod.py"), "caller\nmid\ninner\n").expect("Python source");
        let log = concat!(
            "error[E0425]: cannot find value BAD in this scope\n --> a.rs:4:5\n",
            "error[E0425]: cannot find value BAD in this scope\n --> a.rs:24:9\n = help: import BAD\n",
            "error[E0412]: cannot find type NAME in this scope\n --> a.rs:10:3\n",
            "Traceback (most recent call last):\n  File \"mod.py\", line 1, in main\n  File \"mod.py\", line 3, in run\nNameError: name 'missing' is not defined\n",
            "error: aborting due to 4 previous errors"
        );
        let contexts = extract_top_error_contexts(log, work.path(), 3, 9800);
        assert_eq!(contexts.len(), 2, "{contexts:?}");
        assert!(contexts[0].contains(">  4 | 行4") && contexts[0].contains("> 10 | 行10"));
        assert!(contexts[0].ends_with(" 12 | 行12"));
        assert!(contexts[1].contains("> 3 | inner"));
        assert!(extract_top_error_contexts(log, work.path(), 3, 8).is_empty());
        let mut prepared = prepare_compact_command_output(log, "", Some(1), false, None);
        let body = prepared.body_text.clone();
        assert!(body.contains("(+1 cascaded/similar errors omitted)"));
        assert!(body.contains("help: import BAD") && body.contains("Compiler errors reported: 4"));
        assert!(!body.contains("a.rs:24:9") && !body.contains("aborting due"));
        prepared.attach_source_context(work.path());
        assert_eq!(
            render_prepared_to_bytes(&prepared, body.chars().count(), body.len()),
            body
        );
        let one =
            render_prepared_to_bytes(&prepared, usize::MAX, body.len() + contexts[0].len() + 2);
        assert_eq!(one, format!("{body}\n\n{}", contexts[0]));
        assert!(prepared.is_unclipped_render(&one));
        let both = render_prepared_to_bytes(&prepared, 4000, 9800);
        assert_eq!(both, format!("{body}\n\n{}", contexts.join("\n\n")));
    }

    #[test]
    fn tight_cargo_failure_keeps_target_results_and_runtime_values_before_source() {
        use crate::{prepare_compact_command_output, render_prepared_to_bytes};

        let work = TempDir::new("cargo-targets");
        let mut source = (0..238)
            .map(|n| format!("#[test] fn probe_case_later_{n}(){{assert_eq!(2+2,4);}}\n"))
            .collect::<String>();
        source.push_str("#[test] fn probe_case_broken_parser(){assert_eq!(13,42);}");
        fs::write(work.path().join("late.rs"), source).expect("test source");

        let mut stdout = String::from(concat!(
            "running 0 tests\n\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.00s\n\n",
            "running 138 tests\n"
        ));
        for n in 0..138 {
            let status = if n < 136 { "ok" } else { "ignored" };
            let _ = writeln!(stdout, "test probe_case_early_{n} ... {status}");
        }
        stdout.push_str(concat!(
            "test result: ok. 136 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.03s\n\n",
            "running 239 tests\ntest probe_case_broken_parser ... FAILED\n"
        ));
        for n in 0..238 {
            let _ = writeln!(stdout, "test probe_case_later_{n} ... ok");
        }
        stdout.push_str(concat!(
            "\nfailures:\n\n---- probe_case_broken_parser stdout ----\n\n",
            "thread 'probe_case_broken_parser' (25776) panicked at late.rs:239:39:\n",
            "assertion `left == right` failed\n  left: 13\n right: 42\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
            "\nfailures:\n    probe_case_broken_parser\n\n",
            "test result: FAILED. 238 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n\n",
            "running 0 tests\n\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
        ));
        let stderr = concat!(
            "    Finished test profile in 0.23s\n     Running unittests suite.rs\n",
            "     Running alpha.rs\n     Running late.rs\n",
            "error: test failed, to rerun pass `--test late_error`\n   Doc-tests local_failure_context\n",
            "error: 1 target failed:\n    `--test late_error`\n",
            "mbx[cache]: 0 hits, 0 misses, 4 not looked up, 1 bypassed; 0 B downloaded, 0 B uploaded, 7.8 MiB stored locally\n",
            "mbx[savings]: 171.1 GiB logical of outputs had survived their checkouts. an unnatural state, now corrected.\n"
        );
        let mut prepared = prepare_compact_command_output(&stdout, stderr, Some(101), false, None);
        prepared.attach_source_context_with_budget(work.path(), 640);
        assert!(prepared.source_context.is_some());
        // A 1 KiB MCP envelope starts at 640 bytes and may retry down to 320.
        for budget in [640, 520, 435, 320] {
            let view = render_prepared_to_bytes(&prepared, budget, budget);
            assert!(view.len() <= budget);
            let diagnostics = view.split("\n\nSource context").next().unwrap();
            for evidence in [
                "0 tests",
                "12 filtered out",
                "2 ignored",
                "1 failed",
                "late.rs:239:39",
                "assertion `left == right` failed",
                "left: 13",
                "right: 42",
            ] {
                assert!(
                    diagnostics.contains(evidence),
                    "missing {evidence} at {budget} B:\n{view}"
                );
            }
            assert!(!diagnostics.contains("mbx[savings]"), "{view}");
        }
    }

    #[test]
    fn uncoded_rust_error_precedes_other_diagnostics_in_mixed_logs() {
        let work = TempDir::new("syntax");
        fs::write(work.path().join("bad macro.rs"), "bad syntax\n").expect("fixture");
        fs::write(work.path().join("other.rs"), "bad type\n").expect("fixture");
        let log = concat!(
            "error: expected semicolon\n --> bad macro.rs:1:1\n",
            "error[E0308]: mismatched types\n --> other.rs:1:2\n",
            "test parser ... FAILED\n",
        );
        let contexts = extract_top_error_contexts(log, work.path(), 2, 4096);
        assert_eq!(contexts.len(), 2, "{contexts:?}");
        assert!(contexts[0].contains("bad macro.rs:1"));
        assert!(contexts[1].contains("other.rs:1"));
    }

    #[test]
    fn distinct_source_budget_defaults_to_three_and_expands_to_five() {
        use crate::{prepare_compact_command_output, render_prepared_to_bytes};
        let work = TempDir::new("five");
        let mut log = String::new();
        for i in 1..=6 {
            fs::write(work.path().join(format!("case{i}.go")), "bad: 模块\n").expect("source");
            let _ = writeln!(log, "case{i}.go:1:1: undefined: variable{i}");
        }
        let mut normal = prepare_compact_command_output(&log, "", Some(1), false, None);
        let mut large = normal.clone();
        normal.attach_source_context(work.path());
        large.attach_source_context_with_budget(work.path(), 20_000);
        assert_eq!(
            render_prepared_to_bytes(&normal, 4000, 9800)
                .matches("Source context")
                .count(),
            3
        );
        assert_eq!(
            render_prepared_to_bytes(&large, 8000, 20_000)
                .matches("Source context")
                .count(),
            5
        );
    }

    #[test]
    fn rejects_windows_device_namespaces_before_probing_diagnostic_paths() {
        let cwd = Path::new(r"C:\repo");
        for raw in [
            r"\\.\pipe\test",
            r"\\?\C:\repo\main.rs",
            "//./pipe/test",
            "//?/C:/repo/main.rs",
            r"/\./pipe\test",
        ] {
            assert!(reject_windows_source_path(raw, cwd), "{raw}");
        }
        assert!(!reject_windows_source_path(r"C:\repo\main.rs", cwd));
        assert!(!reject_windows_source_path("./src/main.rs", cwd));
    }

    #[test]
    fn extracts_workspace_bounded_context_across_languages_and_rejects_escapes() {
        let root = TempDir::new("langs");
        let work = root.path().join("repo");
        let outside = root.path().join("secret.rs");
        fs::create_dir_all(work.join("src")).expect("mkdir src");
        fs::write(&outside, "fn secret() {}\n").expect("write outside");

        let rs_file = work.join("src/lib.rs");
        fs::write(
            &rs_file,
            "fn l1() {}\nfn l2() {}\nfn l3() {}\nfn l4() { broken(); }\nfn l5() {}\nfn l6() {}\nfn l7() {}\n",
        )
        .expect("write lib.rs");

        // 1. Rust compiler arrow format.
        let rust_log = "error[E0425]: cannot find function `broken`\n --> src/lib.rs:4:11\n";
        let rust_ctx =
            extract_first_error_source_context(rust_log, &work).expect("rust source context");
        assert!(rust_ctx.contains("Source context (src/lib.rs:4):"));
        assert!(rust_ctx.contains("> 4 | fn l4() { broken(); }"));
        assert!(rust_ctx.contains("  1 | fn l1() {}"));
        assert!(rust_ctx.contains("  7 | fn l7() {}"));

        // 2. Python traceback format.
        let py_file = work.join("src/app.py");
        fs::write(&py_file, "x = 1\ny = 2\nraise ValueError('boom')\n").expect("write app.py");
        let py_log = format!(
            "Traceback (most recent call last):\n  File \"{}\", line 3, in <module>\nValueError: boom\n",
            py_file.display()
        );
        let py_ctx =
            extract_first_error_source_context(&py_log, &work).expect("python source context");
        assert!(py_ctx.contains("Source context (src/app.py:3):"));
        assert!(py_ctx.contains("> 3 | raise ValueError('boom')"));

        // 3. TypeScript `file(line,col)` format.
        let ts_file = work.join("src/index.ts");
        fs::write(&ts_file, "const a = 1;\nconst b: number = 'bad';\n").expect("write index.ts");
        let ts_log = "src/index.ts(2,7): error TS2322: Type 'string' is not assignable";
        let ts_ctx = extract_first_error_source_context(ts_log, &work).expect("ts source context");
        assert!(ts_ctx.contains("Source context (src/index.ts:2):"));
        assert!(ts_ctx.contains("> 2 | const b: number = 'bad';"));

        // 4. Rejects workspace escape (`../secret.rs` and absolute outside path) and URLs.
        let escape_log = format!(
            "error: see https://example.com/foo.rs:1:1\n --> ../secret.rs:1:1\n --> {}:1:1\n",
            outside.display()
        );
        assert!(
            extract_first_error_source_context(&escape_log, &work).is_none(),
            "outside-workspace files and URLs must be rejected"
        );

        // 5. Rejects binary files containing NUL bytes.
        let bin_file = work.join("src/data.bin");
        fs::write(&bin_file, b"\0\x01\x02hello\n").expect("write bin");
        assert!(
            extract_first_error_source_context("src/data.bin:1:1: err", &work).is_none(),
            "binary files must be skipped"
        );

        // Reject external UNC paths before querying filesystem metadata.
        assert!(
            reject_windows_source_path(r"\\192.0.2.1\share\evil.rs", &work),
            "external UNC must be blocked lexically before fs::metadata"
        );
        assert!(
            extract_first_error_source_context(
                "error: boom\n --> \\\\192.0.2.1\\share\\evil.rs:1:1\n",
                &work,
            )
            .is_none(),
            "UNC diagnostic path must never resolve to a workspace snippet"
        );
        let spaced_dir = work.join("my dir");
        fs::create_dir_all(&spaced_dir).expect("mkdir spaced");
        let spaced_rs = spaced_dir.join("mod.rs");
        fs::write(&spaced_rs, "fn ok() {}\nfn err() { bad(); }\n").expect("write spaced");
        let spaced_log = format!("error: boom\n --> {}:2:12\n", spaced_rs.display());
        let spaced_ctx = extract_first_error_source_context(&spaced_log, &work)
            .expect("spaced absolute path context");
        assert!(spaced_ctx.contains("> 2 | fn err() { bad(); }"));

        let cpp_file = work.join("src/main.cpp");
        fs::write(&cpp_file, "int a = 0;\n#include <missing.h>\n").expect("write cpp");
        let msvc_ctx = extract_first_error_source_context(
            "src/main.cpp(2): fatal error C1083: Cannot open include file",
            &work,
        )
        .expect("msvc line-only context");
        assert!(msvc_ctx.contains("> 2 | #include <missing.h>"));
    }

    #[test]
    fn falls_back_to_full_log_when_diagnostic_blocks_miss_workspace_files_and_scans_long_tail() {
        let work = TempDir::new("fallback-tail");
        fs::create_dir_all(work.path().join("src")).expect("mkdir src");
        fs::write(
            work.path().join("src/handler.rs"),
            "fn a() {}\nfn b() {}\nfn trigger() { panic_helper(); }\n",
        )
        .expect("write handler.rs");
        fs::write(
            work.path().join("src/late.go"),
            "package late\nfunc failHere() {}\n",
        )
        .expect("write late.go");

        // 1. Non-empty diagnostic blocks contain only external crate / bare test FAILED lines;
        //    workspace backtrace frame sits outside those blocks and must still be extracted.
        let rust_external_panic = concat!(
            "test api::fails ... FAILED\n",
            "failures:\n",
            "---- api::fails stdout ----\n",
            "thread 'api::fails' panicked at /external/registry/dep-1.0/src/lib.rs:99:5:\n",
            "boom\n",
            "stack backtrace:\n",
            "   0: std::panicking::begin_panic\n",
            "   1: app::trigger\n",
            "             at ./src/handler.rs:3:16\n",
        );
        let ctx = extract_top_error_contexts(rust_external_panic, work.path(), 3, 4096);
        assert_eq!(ctx.len(), 1, "{ctx:?}");
        assert!(
            ctx[0].contains("Source context (src/handler.rs:3):")
                && ctx[0].contains("> 3 | fn trigger() { panic_helper(); }"),
            "{}",
            ctx[0]
        );

        // 2. Unblocked log with >2000 preamble lines must still extract source context from tail.
        let mut long_log = String::new();
        for i in 0..2_200 {
            let _ = writeln!(long_log, "INFO setup step {i} completed ok");
        }
        long_log.push_str("    late failure at src/late.go:2:1\n");
        let tail_ctx = extract_top_error_contexts(&long_log, work.path(), 3, 4096);
        assert_eq!(tail_ctx.len(), 1, "{tail_ctx:?}");
        assert!(
            tail_ctx[0].contains("Source context (src/late.go:2):")
                && tail_ctx[0].contains("> 2 | func failHere() {}"),
            "{}",
            tail_ctx[0]
        );
    }

    #[test]
    fn extracts_innermost_workspace_context_for_vitest_jest_and_pytest_blocks() {
        let work = TempDir::new("js-pytest-ctx");
        fs::create_dir_all(work.path().join("src")).expect("mkdir src");
        fs::create_dir_all(work.path().join("tests")).expect("mkdir tests");
        fs::write(
            work.path().join("src/auth.ts"),
            "export function verify(tok: string) {\n  return tok.trim();\n}\n",
        )
        .expect("write auth.ts");
        fs::write(
            work.path().join("src/auth.test.ts"),
            "import { verify } from './auth';\nit('works', () => {\n  verify('');\n});\n",
        )
        .expect("write auth.test.ts");
        fs::write(
            work.path().join("src/math.py"),
            "def divide(a, b):\n    if b == 0:\n        return a / b\n",
        )
        .expect("write math.py");
        fs::write(
            work.path().join("tests/test_math.py"),
            "from src.math import divide\ndef test_div():\n    assert divide(1, 0) == 0\n",
        )
        .expect("write test_math.py");

        let vitest_log = concat!(
            "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯\n",
            " FAIL  src/auth.test.ts > auth > works\n",
            "TypeError: Cannot read properties of undefined (reading 'trim')\n",
            " ❯ verify src/auth.ts:2:10\n",
            " ❯ src/auth.test.ts:3:3\n",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/1]⎯\n",
        );
        let vitest_ctx = extract_top_error_contexts(vitest_log, work.path(), 3, 4096);
        assert_eq!(vitest_ctx.len(), 1, "{vitest_ctx:?}");
        assert!(
            vitest_ctx[0].contains("Source context (src/auth.ts:2):")
                && vitest_ctx[0].contains("> 2 |   return tok.trim();"),
            "{}",
            vitest_ctx[0]
        );

        let jest_log = concat!(
            "FAIL src/auth.test.ts\n",
            "  ● auth › case 1\n",
            "    TypeError: Cannot read properties of undefined (reading 'trim')\n",
            "      at verify (src/auth.ts:2:10)\n",
            "      at Object.<anonymous> (src/auth.test.ts:3:3)\n",
            "  ● auth › case 2\n",
            "    TypeError: Cannot read properties of undefined (reading 'trim')\n",
            "      at verify (src/auth.ts:2:10)\n",
            "      at Object.<anonymous> (src/auth.test.ts:3:3)\n",
        );
        let jest_ctx = extract_top_error_contexts(jest_log, work.path(), 3, 4096);
        assert_eq!(jest_ctx.len(), 1, "{jest_ctx:?}");
        assert!(
            jest_ctx[0].contains("Source context (src/auth.ts:2):"),
            "{}",
            jest_ctx[0]
        );

        let pytest_log = concat!(
            "=================================== FAILURES ===================================\n",
            "__________________________________ test_div ____________________________________\n",
            "    def test_div():\n",
            ">       assert divide(1, 0) == 0\n",
            "tests/test_math.py:3:\n",
            "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
            "    def divide(a, b):\n",
            ">       return a / b\n",
            "E       ZeroDivisionError: division by zero\n",
            "src/math.py:3: ZeroDivisionError\n",
        );
        let pytest_ctx = extract_top_error_contexts(pytest_log, work.path(), 3, 4096);
        assert_eq!(pytest_ctx.len(), 1, "{pytest_ctx:?}");
        assert!(
            pytest_ctx[0].contains("Source context (src/math.py:3):")
                && pytest_ctx[0].contains("> 3 |         return a / b"),
            "{}",
            pytest_ctx[0]
        );
    }

    #[test]
    fn demotes_dependency_frames_and_falls_back_when_all_frames_are_in_deps() {
        let work = TempDir::new("dep-demote");
        fs::create_dir_all(work.path().join("src")).expect("mkdir src");
        fs::create_dir_all(work.path().join("tests")).expect("mkdir tests");
        fs::create_dir_all(work.path().join("node_modules/zod/lib")).expect("mkdir zod");
        fs::create_dir_all(work.path().join(".venv/lib/site-packages/pydantic"))
            .expect("mkdir pydantic");

        fs::write(
            work.path().join("node_modules/zod/lib/types.js"),
            "export function parse() {\n  throw new Error('zod invalid');\n}\n",
        )
        .expect("write zod");
        fs::write(
            work.path().join("src/user.ts"),
            "import { parse } from 'zod';\nexport function loadUser() {\n  return parse();\n}\n",
        )
        .expect("write user.ts");
        fs::write(
            work.path().join("src/user.test.ts"),
            "import { loadUser } from './user';\nit('loads', () => loadUser());\n",
        )
        .expect("write user.test.ts");
        fs::write(
            work.path().join(".venv/lib/site-packages/pydantic/main.py"),
            "def validate(v):\n    raise ValueError('bad field')\n",
        )
        .expect("write pydantic");
        fs::write(
            work.path().join("src/api.py"),
            "from pydantic import validate\ndef parse_req(x):\n    return validate(x)\n",
        )
        .expect("write api.py");
        fs::write(
            work.path().join("tests/test_api.py"),
            "from src.api import parse_req\ndef test_req():\n    parse_req(None)\n",
        )
        .expect("write test_api.py");

        // 1. Vitest/Jest: dependency frame comes first, business frame second -> prefers business frame.
        let vitest_mixed = concat!(
            " FAIL  src/user.test.ts > user > loads\n",
            "Error: zod invalid\n",
            " ❯ parse node_modules/zod/lib/types.js:2:9\n",
            " ❯ loadUser src/user.ts:3:10\n",
            " ❯ src/user.test.ts:2:19\n",
        );
        let ctx = extract_top_error_contexts(vitest_mixed, work.path(), 3, 4096);
        assert_eq!(ctx.len(), 1, "{ctx:?}");
        assert!(
            ctx[0].contains("Source context (src/user.ts:3):")
                && ctx[0].contains("> 3 |   return parse();"),
            "{}",
            ctx[0]
        );

        let jest_mixed = concat!(
            "FAIL src/user.test.ts\n",
            "  ● user › loads\n",
            "    Error: zod invalid\n",
            "      at parse (node_modules/zod/lib/types.js:2:9)\n",
            "      at loadUser (src/user.ts:3:10)\n",
            "      at Object.<anonymous> (src/user.test.ts:2:19)\n",
        );
        let jest_ctx = extract_top_error_contexts(jest_mixed, work.path(), 3, 4096);
        assert_eq!(jest_ctx.len(), 1, "{jest_ctx:?}");
        assert!(
            jest_ctx[0].contains("Source context (src/user.ts:3):"),
            "{}",
            jest_ctx[0]
        );

        // 2. Vitest dep-only block falls back to the dependency frame.
        let vitest_dep_only = concat!(
            " FAIL  src/user.test.ts > user > dep only\n",
            "Error: zod invalid\n",
            " ❯ parse node_modules/zod/lib/types.js:2:9\n",
        );
        let dep_ctx = extract_top_error_contexts(vitest_dep_only, work.path(), 3, 4096);
        assert_eq!(dep_ctx.len(), 1, "{dep_ctx:?}");
        assert!(
            dep_ctx[0].contains("Source context (node_modules/zod/lib/types.js:2):"),
            "{}",
            dep_ctx[0]
        );

        // 3. Pytest: innermost frame is in `.venv/site-packages`, caller is in `src/api.py`.
        let pytest_mixed = concat!(
            "=================================== FAILURES ===================================\n",
            "__________________________________ test_req ____________________________________\n",
            "tests/test_api.py:3:\n",
            "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
            "src/api.py:3:\n",
            "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
            "E       ValueError: bad field\n",
            ".venv/lib/site-packages/pydantic/main.py:2: ValueError\n",
        );
        let py_ctx = extract_top_error_contexts(pytest_mixed, work.path(), 3, 4096);
        assert_eq!(py_ctx.len(), 1, "{py_ctx:?}");
        assert!(
            py_ctx[0].contains("Source context (src/api.py:3):")
                && py_ctx[0].contains("> 3 |     return validate(x)"),
            "{}",
            py_ctx[0]
        );

        // 4. Pytest dep-only block falls back to `.venv` frame.
        let pytest_dep_only = concat!(
            "=================================== FAILURES ===================================\n",
            "__________________________________ test_dep ____________________________________\n",
            "E       ValueError: bad field\n",
            ".venv/lib/site-packages/pydantic/main.py:2: ValueError\n",
        );
        let py_dep_ctx = extract_top_error_contexts(pytest_dep_only, work.path(), 3, 4096);
        assert_eq!(py_dep_ctx.len(), 1, "{py_dep_ctx:?}");
        assert!(
            py_dep_ctx[0].contains("Source context (.venv/lib/site-packages/pydantic/main.py:2):"),
            "{}",
            py_dep_ctx[0]
        );

        // 5. Unblocked raw stack trace still prefers project frame over leading dep frame.
        let unblocked = concat!(
            "Error: zod invalid\n",
            "    at parse (node_modules/zod/lib/types.js:2:9)\n",
            "    at loadUser (src/user.ts:3:10)\n",
        );
        let raw_ctx =
            extract_first_error_source_context(unblocked, work.path()).expect("raw context");
        assert!(
            raw_ctx.contains("Source context (src/user.ts:3):"),
            "{raw_ctx}"
        );

        // 6. Case-insensitive segment check ignores filename itself (e.g. `src/target.rs`).
        assert!(is_dependency_path("NODE_MODULES/Pkg/index.js"));
        assert!(is_dependency_path(r".VENV\Lib\site-packages\pkg.py"));
        assert!(is_dependency_path("target/debug/build/x/out/gen.rs"));
        assert!(!is_dependency_path("src/target.rs"));
    }

    #[test]
    fn extracts_js_ts_contexts_from_spaced_paths_without_matching_plain_prose() {
        let root = TempDir::new("spaced-js");
        let work = root.path().join("My Repo");
        fs::create_dir_all(work.join("src")).expect("mkdir src");
        fs::create_dir_all(work.join("my dir")).expect("mkdir my dir");

        let app_test = work.join("src/app.test.ts");
        fs::write(
            &app_test,
            "import { run } from './a';\nit('runs', () => {\n  run();\n});\n",
        )
        .expect("write app.test.ts");
        let rel_spaced = work.join("my dir/util.ts");
        fs::write(
            &rel_spaced,
            "export function run() {\n  throw new Error('x');\n}\n",
        )
        .expect("write util.ts");

        // 1. Direct candidate extraction for Windows drive-letter spaced paths on all platforms.
        let win_direct = extract_line_candidates(r"C:\Users\Alice Smith\repo\src\app.test.ts:12:5");
        assert!(
            win_direct.contains(&(r"C:\Users\Alice Smith\repo\src\app.test.ts".to_string(), 12)),
            "{win_direct:?}"
        );
        let win_jest = extract_line_candidates(r"      at fn (D:\My Repo\src\a.ts:10:3)");
        assert!(
            win_jest.contains(&(r"D:\My Repo\src\a.ts".to_string(), 10)),
            "{win_jest:?}"
        );
        let win_vitest = extract_line_candidates(r" ❯ D:\My Repo\tests\a.test.ts:8:2");
        assert!(
            win_vitest.contains(&(r"D:\My Repo\tests\a.test.ts".to_string(), 8)),
            "{win_vitest:?}"
        );
        let win_ts_paren =
            extract_line_candidates(r"[tsc] D:\My Repo\src\a.ts(14,3): error TS2322: bad");
        assert!(
            win_ts_paren.contains(&(r"D:\My Repo\src\a.ts".to_string(), 14)),
            "{win_ts_paren:?}"
        );
        assert!(extract_line_candidates("Expected result: 42 (not 10)").is_empty());
        assert!(extract_line_candidates("See (Section 2.1: overview) for details").is_empty());

        // 2. End-to-end parenthesized spaced paths (absolute + relative) and file:/// URIs.
        let jest_spaced = format!(
            "FAIL src/app.test.ts\n  ● suite › runs\n    Error: boom\n      at fn ({}:3:3)\n",
            app_test.display()
        );
        let ctx_abs_paren = extract_top_error_contexts(&jest_spaced, &work, 3, 4096);
        assert_eq!(ctx_abs_paren.len(), 1, "{ctx_abs_paren:?}");
        assert!(
            ctx_abs_paren[0].contains("Source context (src/app.test.ts:3):")
                && ctx_abs_paren[0].contains("> 3 |   run();"),
            "{}",
            ctx_abs_paren[0]
        );

        let rel_paren_log = concat!(
            "FAIL my dir/util.ts\n",
            "  ● suite › util\n",
            "    Error: x\n",
            "      at run (my dir/util.ts:2:9)\n",
        );
        let ctx_rel_paren = extract_top_error_contexts(rel_paren_log, &work, 3, 4096);
        assert_eq!(ctx_rel_paren.len(), 1, "{ctx_rel_paren:?}");
        assert!(
            ctx_rel_paren[0].contains("Source context (my dir/util.ts:2):")
                && ctx_rel_paren[0].contains("> 2 |   throw new Error('x');"),
            "{}",
            ctx_rel_paren[0]
        );

        let posix_abs = to_posix_path(&app_test.to_string_lossy());
        let uri_base = posix_abs.trim_start_matches('/');
        for uri in [
            format!("file:///{uri_base}"),
            format!("file:///{}", uri_base.replace(' ', "%20")),
        ] {
            let log = format!("Error: boom\n    at fn ({uri}:3:3)\n");
            let ctx = extract_first_error_source_context(&log, &work).expect("file URI context");
            assert!(ctx.contains("Source context (src/app.test.ts:3):"), "{ctx}");
        }

        let vitest_win = format!(
            " FAIL  src/app.test.ts > suite > runs\nError: boom\n ❯ {}:3:3\n",
            app_test.display()
        );
        let ctx_win = extract_top_error_contexts(&vitest_win, &work, 3, 4096);
        assert_eq!(ctx_win.len(), 1, "{ctx_win:?}");
        assert!(
            ctx_win[0].contains("Source context (src/app.test.ts:3):"),
            "{}",
            ctx_win[0]
        );

        // 3. Leading Windows/file URI directory on the same line must not swallow a later relative path:line.
        let mixed_colon = extract_line_candidates(r"error in C:\out\log — see src/app.test.ts:3:3");
        assert!(
            mixed_colon.contains(&("src/app.test.ts".to_string(), 3)),
            "{mixed_colon:?}"
        );
        let mixed_paren =
            extract_line_candidates(r"Build dir C:\My Repo\dist failed at src/app.test.ts(3,2)");
        assert!(
            mixed_paren.contains(&("src/app.test.ts".to_string(), 3)),
            "{mixed_paren:?}"
        );
        let mixed_uri =
            extract_line_candidates("Check file:///tmp/build failed in src/app.test.ts:3:2");
        assert!(
            mixed_uri.contains(&("src/app.test.ts".to_string(), 3)),
            "{mixed_uri:?}"
        );
        let ctx_mixed = extract_top_error_contexts(
            r"Error: error in C:\out\log — see src/app.test.ts:3:3",
            &work,
            3,
            4096,
        );
        assert_eq!(ctx_mixed.len(), 1, "{ctx_mixed:?}");
        assert!(
            ctx_mixed[0].contains("Source context (src/app.test.ts:3):"),
            "{}",
            ctx_mixed[0]
        );
    }

    #[test]
    fn dependency_frame_check_preserves_source_submodules_and_vendor_ancestor_workspaces() {
        assert!(!is_dependency_path("src/target/lowering.rs"));
        assert!(!is_dependency_path("crates/foo/src/vendor/stripe.ts"));
        assert!(is_dependency_path("target/debug/build/out.rs"));
        assert!(is_dependency_path("vendor/github.com/pkg/errors.go"));
        assert!(is_dependency_path("src/node_modules/pkg/index.js"));

        let vendor_ws = Path::new(r"D:\vendor\my-app");
        assert!(!is_dependency_frame_line(
            r"      at validate (D:\vendor\my-app\src\a.ts:10:3)",
            Some(vendor_ws)
        ));
        assert!(!is_dependency_frame_line(
            r"      at validate (D:\vendor\my-app\src\a.ts:10:3)",
            None
        ));
        assert!(is_dependency_frame_line(
            r"      at dep (D:\vendor\my-app\vendor\lib\x.ts:10:3)",
            Some(vendor_ws)
        ));
        assert!(is_dependency_frame_line(
            r"      at dep (D:\vendor\my-app\node_modules\zod\index.js:10:3)",
            Some(vendor_ws)
        ));
        assert!(is_dependency_path("/usr/local/go/src/testing/testing.go"));
        assert!(is_dependency_path(
            "/home/u/go/pkg/mod/github.com/stretchr/testify@v1.9.0/assert/assertions.go"
        ));
        assert!(!is_dependency_path("/repo/pkg/mod/helper.go"));
        assert!(is_dependency_path(
            "/home/u/.cargo/registry/src/index.crates.io/tokio-1.0/src/lib.rs"
        ));
        assert!(is_dependency_path(
            "/rustc/abc123/library/core/src/panicking.rs"
        ));
    }

    #[test]
    fn source_context_attaches_for_nextest_go_test_and_node_test_failures() {
        let work = TempDir::new("modern_runners");
        fs::create_dir_all(work.path().join("src")).expect("src dir");
        fs::create_dir_all(work.path().join("test")).expect("test dir");
        fs::write(
            work.path().join("src/auth.rs"),
            "fn a() {}\nfn b() {}\nfn check() { assert_eq!(200, 401); }\n",
        )
        .expect("write auth.rs");
        fs::write(
            work.path().join("auth_test.go"),
            "package auth\nfunc TestAuth() {\n\tt.Fatalf(\"got 200, want 401\")\n}\n",
        )
        .expect("write auth_test.go");
        fs::write(
            work.path().join("test/auth.test.mjs"),
            "import assert from 'node:assert/strict';\nassert.strictEqual(200, 401);\n",
        )
        .expect("write auth.test.mjs");

        let nextest_log = concat!(
            "        FAIL [   0.012s] my-crate auth::check\n",
            "  stdout ───\n",
            "    thread 'auth::check' panicked at src/auth.rs:3:14:\n",
            "    assertion `left == right` failed\n",
        );
        let nx_ctx = extract_top_error_contexts(nextest_log, work.path(), 3, 4_000);
        assert_eq!(nx_ctx.len(), 1, "{nx_ctx:?}");
        assert!(nx_ctx[0].contains("src/auth.rs:3") && nx_ctx[0].contains("assert_eq!(200, 401)"));

        let go_log = concat!(
            "--- FAIL: TestAuth (0.01s)\n",
            "    auth_test.go:3: got 200, want 401\n",
            "FAIL\tgithub.com/org/app\t0.010s\n",
        );
        let go_ctx = extract_top_error_contexts(go_log, work.path(), 3, 4_000);
        assert_eq!(go_ctx.len(), 1, "{go_ctx:?}");
        assert!(go_ctx[0].contains("auth_test.go:3") && go_ctx[0].contains("t.Fatalf"));

        let node_uri = format!(
            "file:///{}",
            to_posix_path(&work.path().join("test/auth.test.mjs").to_string_lossy())
                .trim_start_matches('/')
        );
        let node_log = format!(
            "✖ rejects expired (2.1ms)\n  AssertionError [ERR_ASSERTION]: 200 !== 401\n      at Test.run (node:internal/test_runner/test:811:25)\n      at TestContext.<anonymous> ({node_uri}:2:8)\n"
        );
        let node_ctx = extract_top_error_contexts(&node_log, work.path(), 3, 4_000);
        assert_eq!(node_ctx.len(), 1, "{node_ctx:?}");
        assert!(
            node_ctx[0].contains("test/auth.test.mjs:2")
                && node_ctx[0].contains("assert.strictEqual(200, 401)")
        );
    }

    #[test]
    fn subdir_verify_cwd_resolves_relative_paths_from_enclosing_workspace_root() {
        let root = TempDir::new("ws_fallback");
        let ws = root.path().join("repo");
        let sub = ws.join("crates/sub");
        let other = ws.join("crates/other/src");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::create_dir_all(&other).expect("mkdir other");
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/sub\", \"crates/other\"]\n",
        )
        .expect("write workspace Cargo.toml");
        let content = "fn ok() {}\nfn broken() { missing_symbol(); }\n";
        fs::write(other.join("lib.rs"), content).expect("write other lib.rs");

        let log = "error[E0425]: cannot find function `missing_symbol`\n --> crates/other/src/lib.rs:2:15\n";
        let ctx =
            extract_first_error_source_context(log, &sub).expect("workspace fallback context");
        let expected_rev = content_rev(content);
        assert!(
            ctx.contains(&format!(
                "Source context (crates/other/src/lib.rs:2): [rev:{expected_rev}]"
            )),
            "unexpected header:\n{ctx}"
        );
        assert!(
            ctx.contains("> 2 | fn broken() { missing_symbol(); }"),
            "{ctx}"
        );

        // Also verify `.git` file (worktree/submodule marker) acts as enclosing root boundary.
        let git_ws = root.path().join("git_repo");
        let git_sub = git_ws.join("packages/web");
        let git_target = git_ws.join("packages/shared/index.ts");
        fs::create_dir_all(&git_sub).expect("mkdir git_sub");
        fs::create_dir_all(git_target.parent().expect("parent")).expect("mkdir shared");
        fs::write(git_ws.join(".git"), "gitdir: ../main/.git/worktrees/wt\n").expect("write .git");
        let ts_content = "export const value: number = 'bad';\n";
        fs::write(&git_target, ts_content).expect("write index.ts");

        let ts_log = "packages/shared/index.ts(1,14): error TS2322: Type 'string' is not assignable to type 'number'.\n";
        let ts_ctx = extract_first_error_source_context(ts_log, &git_sub)
            .expect("git root fallback context");
        assert!(
            ts_ctx.contains("Source context (packages/shared/index.ts:1):"),
            "{ts_ctx}"
        );
        assert!(
            ts_ctx.contains(&format!("[rev:{}]", content_rev(ts_content))),
            "{ts_ctx}"
        );
    }

    #[test]
    fn workspace_fallback_still_rejects_escapes_outside_verified_root() {
        let root = TempDir::new("ws_escape");
        let outside = root.path().join("secret.rs");
        fs::write(&outside, "fn secret_token() {}\n").expect("write outside");

        let ws = root.path().join("repo");
        let sub = ws.join("crates/sub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::create_dir_all(ws.join(".git")).expect("mkdir .git");

        let abs_escape = format!("error: fail\n --> {}:1:1\n", outside.display());
        for escape_log in [
            "error: fail\n --> ../secret.rs:1:1\n",
            "error: fail\n --> ../../../secret.rs:1:1\n",
            abs_escape.as_str(),
            "error: fail\n --> \\\\server\\share\\secret.rs:1:1\n",
            "error: fail\n --> C:secret.rs:1:1\n",
            "error: fail\n --> CON.rs:1:1\n",
        ] {
            assert!(
                extract_first_error_source_context(escape_log, &sub).is_none(),
                "escape must be rejected: {escape_log}"
            );
        }
    }

    #[test]
    fn source_context_attaches_normalized_rev_for_small_files_and_omits_for_oversized_files() {
        let work = TempDir::new("rev_header");
        let src = work.path().join("src");
        fs::create_dir_all(&src).expect("mkdir src");

        // Small CRLF file: rev must match normalized LF content_rev exactly.
        let crlf_content = "fn first() {}\r\nfn boom() { bad(); }\r\n";
        fs::write(src.join("small.rs"), crlf_content).expect("write small.rs");
        let expected_rev = content_rev(&normalize_crlf_cow(crlf_content));
        let small_ctx = extract_first_error_source_context(
            "error[E0425]: cannot find function `bad`\n --> src/small.rs:2:13\n",
            work.path(),
        )
        .expect("small file context");
        assert!(
            small_ctx.contains(&format!(
                "Source context (src/small.rs:2): [rev:{expected_rev}]"
            )),
            "expected matching normalized rev:\n{small_ctx}"
        );

        // Oversized file (> MAX_REV_FILE_BYTES, <= MAX_CONTEXT_FILE_BYTES): still extracts
        // context lazily without hashing the full file or emitting `[rev:...]`.
        let mut huge = String::from("fn line_one() { fail_here(); }\n");
        let pad_line = format!("// {}\n", "x".repeat(120));
        while huge.len() as u64 <= MAX_REV_FILE_BYTES + 4096 {
            huge.push_str(&pad_line);
        }
        assert!((huge.len() as u64) > MAX_REV_FILE_BYTES);
        assert!((huge.len() as u64) < MAX_CONTEXT_FILE_BYTES);
        fs::write(src.join("huge.rs"), &huge).expect("write huge.rs");

        let huge_ctx = extract_first_error_source_context(
            "error[E0425]: cannot find function `fail_here`\n --> src/huge.rs:1:17\n",
            work.path(),
        )
        .expect("oversized file context");
        assert!(
            huge_ctx.contains("Source context (src/huge.rs:1):"),
            "{huge_ctx}"
        );
        assert!(
            !huge_ctx.contains("[rev:"),
            "oversized file must omit [rev:...]:\n{huge_ctx}"
        );
        assert!(
            huge_ctx.contains("> 1 | fn line_one() { fail_here(); }"),
            "{huge_ctx}"
        );
    }

    #[test]
    fn source_context_resolves_absolute_sibling_crate_path_under_workspace_root() {
        let base = TempDir::new("abs_ws_fallback");
        let ws = base.path().join("repo");
        let sub = ws.join("crates").join("sub");
        let sibling_src = ws.join("crates").join("other").join("src");
        fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::create_dir_all(&sibling_src).expect("mkdir sibling src");

        let sibling_file = sibling_src.join("lib.rs");
        fs::write(&sibling_file, "pub fn broken() {\n    missing();\n}\n")
            .expect("write sibling lib.rs");
        let outside = base.path().join("outside.rs");
        fs::write(&outside, "secret()\n").expect("write outside.rs");

        let log = format!(
            "error[E0425]: cannot find function `missing`\n --> {}:2:5\n",
            sibling_file.display()
        );
        let ctx = extract_first_error_source_context(&log, &sub)
            .expect("absolute sibling path inside workspace root must resolve");
        assert!(ctx.contains("crates/other/src/lib.rs:2"), "{ctx}");
        assert!(ctx.contains("[rev:"), "{ctx}");
        assert!(ctx.contains("> 2 |     missing();"), "{ctx}");

        let outside_log = format!("error: fail\n --> {}:1:1\n", outside.display());
        assert!(
            extract_first_error_source_context(&outside_log, &sub).is_none(),
            "absolute path outside enclosing workspace root must still be rejected"
        );
    }

    #[test]
    fn subdir_verify_cwd_resolves_sibling_relative_paths_and_rejects_outside_escape() {
        let base = TempDir::new("sibling_rel");
        let repo = base.path().join("repo");
        let web = repo.join("packages").join("web");
        let shared_src = repo.join("packages").join("shared").join("src");
        fs::create_dir_all(repo.join(".git")).expect("mkdir .git");
        fs::create_dir_all(&web).expect("mkdir web");
        fs::create_dir_all(&shared_src).expect("mkdir shared_src");

        let util_content = "export const answer: number = 'bad';\n";
        fs::write(shared_src.join("util.ts"), util_content).expect("write util.ts");
        fs::write(base.path().join("outside.ts"), "export const secret = 1;\n")
            .expect("write outside.ts");

        let ts_log = "../shared/src/util.ts(1,14): error TS2322: Type 'string' is not assignable to type 'number'.\n";
        let ctx = extract_first_error_source_context(ts_log, &web)
            .expect("sibling relative path under enclosing repo root must resolve");
        assert!(
            ctx.contains(&format!(
                "Source context (packages/shared/src/util.ts:1): [rev:{}]",
                content_rev(util_content)
            )),
            "unexpected sibling context:\n{ctx}"
        );
        assert!(
            ctx.contains("> 1 | export const answer: number = 'bad';"),
            "{ctx}"
        );

        let escape_log = "../../../outside.ts(1,14): error TS2322: Type 'string' is not assignable to type 'number'.\n";
        assert!(
            extract_first_error_source_context(escape_log, &web).is_none(),
            "relative path escaping enclosing repo root must be rejected"
        );
    }

    #[test]
    fn skips_sensitive_workspace_files_including_symlinks_while_hydrating_normal_code() {
        let work = TempDir::new("sensitive_guard");
        fs::create_dir_all(work.path().join("certs")).expect("mkdir certs");
        fs::create_dir_all(work.path().join("tls")).expect("mkdir tls");
        fs::create_dir_all(work.path().join("keys")).expect("mkdir keys");
        fs::create_dir_all(work.path().join(".git")).expect("mkdir .git");
        fs::create_dir_all(work.path().join(".aws")).expect("mkdir .aws");
        fs::create_dir_all(work.path().join(".ssh")).expect("mkdir .ssh");
        fs::create_dir_all(work.path().join(".kube")).expect("mkdir .kube");
        fs::create_dir_all(work.path().join(".docker")).expect("mkdir .docker");
        fs::create_dir_all(work.path().join(".gnupg")).expect("mkdir .gnupg");
        fs::create_dir_all(work.path().join(".github")).expect("mkdir .github");
        fs::create_dir_all(work.path().join("src")).expect("mkdir src");

        fs::write(work.path().join(".env"), "API_TOKEN=super-secret-env\n").expect("write .env");
        fs::write(
            work.path().join(".env.local"),
            "DB_PASS=super-secret-local\n",
        )
        .expect("write .env.local");
        fs::write(
            work.path().join("certs").join("server.key"),
            "PRIVATE_KEY=super-secret-key\n",
        )
        .expect("write server.key");
        fs::write(
            work.path().join("tls").join("ca.pem"),
            "CERT_DATA=super-secret-pem\n",
        )
        .expect("write ca.pem");
        fs::write(
            work.path().join(".npmrc"),
            "//registry/:_authToken=secret\n",
        )
        .expect("write .npmrc");
        fs::write(
            work.path().join("keys").join("id_ed25519"),
            "OPENSSH_PRIVATE_KEY=secret\n",
        )
        .expect("write id_ed25519");
        fs::write(
            work.path().join(".git").join("config"),
            "git-secret-marker-xyz\n",
        )
        .expect("write .git/config");
        fs::write(
            work.path().join(".aws").join("credentials"),
            "aws_secret_access_key = super-secret-aws\n",
        )
        .expect("write .aws/credentials");
        fs::write(
            work.path().join(".ssh").join("config"),
            "IdentityFile ~/.ssh/secret-ssh-cfg\n",
        )
        .expect("write .ssh/config");
        fs::write(
            work.path().join(".kube").join("config"),
            "token: super-secret-kube\n",
        )
        .expect("write .kube/config");
        fs::write(
            work.path().join(".docker").join("config.json"),
            "{\"auth\":\"super-secret-docker\"}\n",
        )
        .expect("write .docker/config.json");
        fs::write(
            work.path().join(".gnupg").join("secring.gpg"),
            "super-secret-gnupg\n",
        )
        .expect("write .gnupg/secring.gpg");
        fs::write(
            work.path().join(".github").join("ci.yml"),
            "name: ci\non: push\n",
        )
        .expect("write .github/ci.yml");
        fs::write(
            work.path().join("src").join("app.rs"),
            "fn run() {\n    broken_call();\n}\n",
        )
        .expect("write app.rs");

        assert!(!extract_line_candidates(" --> .env:1:1").is_empty());
        assert!(!extract_line_candidates(" --> keys/id_ed25519:1:1").is_empty());

        let mut log = String::from(concat!(
            "error: parse failure\n --> .env:1:1\n",
            "error: parse failure\n --> .env.local:1:1\n",
            "error: key failure\n --> certs/server.key:1:1\n",
            "error: cert failure\n --> tls/ca.pem:1:1\n",
            "error: npmrc failure\n --> .npmrc:1:1\n",
            "error: ssh key failure\n --> keys/id_ed25519:1:1\n",
            "error: git config\n --> .git/config:1:1\n",
            "error: aws creds\n --> .aws/credentials:1:1\n",
            "error: ssh config\n --> .ssh/config:1:1\n",
            "error: kube config\n --> .kube/config:1:1\n",
            "error: docker config\n --> .docker/config.json:1:1\n",
            "error: gnupg secring\n --> .gnupg/secring.gpg:1:1\n",
        ));

        let symlink_res = std::os::windows::fs::symlink_file(
            work.path().join(".env"),
            work.path().join("safe.txt"),
        );
        if require_or_skip_symlink(
            symlink_res,
            "skips_sensitive_workspace_files_including_symlinks_while_hydrating_normal_code",
        ) {
            log.push_str("error: symlink failure\n --> safe.txt:1:1\n");
        }
        log.push_str("error: ci yaml\n --> .github/ci.yml:2:1\n");
        log.push_str("error[E0425]: cannot find function `broken_call`\n --> src/app.rs:2:5\n");

        let contexts = extract_top_error_contexts(&log, work.path(), 5, 9800);
        let joined = contexts.join("\n");
        assert!(
            joined.contains("Source context (src/app.rs:2):"),
            "normal source file must still hydrate:\n{joined}"
        );
        assert!(
            joined.contains("Source context (.github/ci.yml:2):"),
            "non-sensitive dot-prefixed dir like .github must still hydrate:\n{joined}"
        );
        for leaked in [
            "super-secret-env",
            "super-secret-local",
            "super-secret-key",
            "super-secret-pem",
            "_authToken=secret",
            "OPENSSH_PRIVATE_KEY",
            "git-secret-marker-xyz",
            "Source context (.git/config",
            "super-secret-aws",
            "secret-ssh-cfg",
            "super-secret-kube",
            "super-secret-docker",
            "super-secret-gnupg",
        ] {
            assert!(
                !joined.contains(leaked),
                "sensitive content '{leaked}' must never be hydrated:\n{joined}"
            );
        }
    }

    fn require_or_skip_symlink(res: std::io::Result<()>, context: &str) -> bool {
        let err = match res {
            Ok(()) => return true,
            Err(err) => err,
        };
        let require = agyrs_core::env_flags::env_var_is_truthy("CI")
            || agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_SYMLINKS");
        let is_win_priv_err =
            err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314);
        assert!(
            !require && is_win_priv_err,
            "{context}: symlink creation failed: {err}"
        );
        eprintln!("[SKIP] {context}: unprivileged Windows symlink creation unavailable ({err})");
        false
    }

    #[test]
    fn strip_cwd_prefix_handles_non_ascii_sibling_paths_without_panic() {
        assert!(!is_dependency_frame_line(
            r" --> D:\测试\src\lib.rs:12:5",
            Some(Path::new(r"D:\repo")),
        ));
        assert!(is_dependency_frame_line(
            r" --> D:\测试\node_modules\pkg\index.js:12:5",
            Some(Path::new(r"D:\repo")),
        ));
        assert!(!is_dependency_frame_line(
            r" --> D:\测试\target\debug\out.rs:12:5",
            Some(Path::new(r"D:\repo")),
        ));
        assert_eq!(
            strip_cwd_prefix_for_dep_check(r"D:\测试\src\lib.rs", Path::new(r"D:\repo")),
            None
        );

        let zh_cwd = Path::new(r"D:\中文目录");
        assert_eq!(
            strip_cwd_prefix_for_dep_check(r"D:\english_sibling\src\lib.rs", zh_cwd),
            None
        );
        assert!(!is_dependency_frame_line(
            r" --> D:\english_sibling\src\lib.rs:10:2",
            Some(zh_cwd),
        ));
        assert_eq!(
            strip_cwd_prefix_for_dep_check(r"D:\中文目录\target\debug\out.rs", zh_cwd),
            Some("target/debug/out.rs".to_string())
        );
        assert!(is_dependency_frame_line(
            r" --> D:\中文目录\target\debug\out.rs:10:2",
            Some(zh_cwd),
        ));
        assert_eq!(
            strip_cwd_prefix_for_dep_check(r"D:\a\测试.ts", Path::new(r"D:\中文a")),
            None
        );
    }

    use proptest::prelude::*;

    fn source_context_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn unicode_path_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just(r"D:\".to_string()),
                Just("repo".to_string()),
                Just("测试".to_string()),
                Just("中文目录".to_string()),
                Just("🚀".to_string()),
                Just("node_modules".to_string()),
                Just("target".to_string()),
                Just("src".to_string()),
                Just("/".to_string()),
                Just(r"\".to_string()),
                any::<String>(),
            ],
            0..6,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        #![proptest_config(source_context_prop_cfg())]

        #[test]
        fn prop_strip_cwd_prefix_and_dependency_frame_never_panic_on_unicode_paths(
            raw_path in unicode_path_strategy(),
            cwd in unicode_path_strategy(),
            arbitrary_line in any::<String>(),
        ) {
            let _ = strip_cwd_prefix_for_dep_check(&raw_path, Path::new(&cwd));
            let arrow_line = format!(" --> {raw_path}:12:5");
            let _ = is_dependency_frame_line(&arrow_line, Some(Path::new(&cwd)));
            let _ = is_dependency_frame_line(&arbitrary_line, Some(Path::new(&cwd)));
        }
    }

    #[test]
    fn caps_unresolved_file_probes_for_adversarial_logs() {
        let work = TempDir::new("probe_cap");
        fs::create_dir_all(work.path().join("src")).expect("mkdir src");
        fs::write(work.path().join("src").join("real.rs"), "fn ok() {}\n").expect("write real.rs");

        let mut adversarial = String::new();
        for i in 0..50 {
            let _ = writeln!(
                adversarial,
                "error[E0001]: bad\n --> src/missing_{i:02}.rs:1:1"
            );
        }
        adversarial.push_str("error[E0002]: real\n --> src/real.rs:1:1\n");
        let capped = extract_top_error_contexts(&adversarial, work.path(), 3, 9800);
        assert!(
            capped.is_empty(),
            "expected probe budget to stop before 51st distinct path: {capped:?}"
        );

        let mut moderate = String::new();
        for i in 0..10 {
            let _ = writeln!(
                moderate,
                "error[E0001]: bad\n --> src/missing_{i:02}.rs:1:1"
            );
        }
        moderate.push_str("error[E0002]: real\n --> src/real.rs:1:1\n");
        let hydrated = extract_top_error_contexts(&moderate, work.path(), 3, 9800);
        assert_eq!(hydrated.len(), 1, "{hydrated:?}");
        assert!(hydrated[0].contains("src/real.rs:1"), "{hydrated:?}");
    }

    #[test]
    fn normalize_raw_path_decodes_non_drive_file_uris_strips_query_fragment_and_rejects_bad_escapes()
     {
        assert_eq!(
            normalize_raw_path("file:///workspace/my%20app/src/%E4%B8%AD%E6%96%87.ts"),
            Some("/workspace/my app/src/中文.ts".to_string())
        );
        assert_eq!(
            normalize_raw_path("file:///workspace/my%20app/src/index.ts?t=12345#L10"),
            Some("/workspace/my app/src/index.ts".to_string())
        );
        assert_eq!(
            normalize_raw_path("file:///workspace/app.js#section?ignored=1"),
            Some("/workspace/app.js".to_string())
        );
        assert_eq!(
            normalize_raw_path("FILE:///workspace/my%20dir/a.rs?v=1"),
            Some("/workspace/my dir/a.rs".to_string())
        );
        assert_eq!(
            normalize_raw_path("file:///D:/my%20repo/src/lib.rs?v=1#top"),
            Some(r"D:\my repo\src\lib.rs".to_string())
        );

        for rejected in [
            "file:///workspace/a%00b.rs",
            "file:///workspace/a\0b.rs",
            "file:///workspace/a%2Fb.rs",
            "file:///workspace/a%2fb.rs",
            "file:///workspace/a%5Cb.rs",
            "file:///workspace/a%5cb.rs",
            "file:///workspace/bad%2",
            "file:///?query=only",
            "file:///#frag",
        ] {
            assert_eq!(
                normalize_raw_path(rejected),
                None,
                "expected normalize_raw_path to reject {rejected:?}"
            );
        }
    }
}
