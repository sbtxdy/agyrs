//! Hardened Git environment & `.git/config` repository-scope override builder.
//!
//! Neutralizes GitSpawn and Git LFS config execution sinks (`core.fsmonitor`, `core.hooksPath`,
//! `gpg.program`, `filter.*`, `merge.*.driver`, `diff.*.textconv`/`command`, `lfs.extension.*`,
//! `lfs.customtransfer.*`, `lfs.standalonetransferagent`, etc.) via both static CLI `-c` args
//! (compatibility with Git < 2.31) and `GIT_CONFIG_COUNT` env vars (Git 2.31+ subprocess
//! inheritance) plus zero-subprocess Rust scanning of repository `.git/config` files.

use crate::paths::{find_git_root, normalize_lexical};
use crate::process::{ExecOutput, exec_binary_capture};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

const NULL_DEVICE: &str = "NUL";
const HARDENED_HOOKS_PATH_KV: &str = "core.hooksPath=NUL";

const MAX_GIT_CONFIG_BYTES: usize = 256 * 1024;
const MAX_GIT_CONFIG_RAW_BYTES: usize = 4 * 1024 * 1024;
const MAX_GIT_POINTER_BYTES: usize = 8 * 1024;
const MAX_INCLUDE_DEPTH: usize = 3;
const MAX_CONFIG_FILES: usize = 8;
const MAX_VISITED_CONFIG_PATHS: usize = 64;
const MAX_DYNAMIC_OVERRIDE_KEYS: usize = 128;
const MAX_CONFIG_CACHE_ENTRIES: usize = 64;
const GIT_CONFIG_CACHE_SAFETY_WINDOW_NANOS: u128 = 2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileStamp {
    Missing,
    Regular { len: u64, mtime_nanos: u128 },
    Uncacheable,
}

#[derive(Debug, Clone)]
struct CachedGitConfigEntry {
    fingerprints: Vec<(PathBuf, FileStamp)>,
    dangerous_keys: Vec<String>,
    last_used: u64,
}

#[derive(Default)]
struct GitConfigCache {
    clock: u64,
    entries: HashMap<Vec<PathBuf>, CachedGitConfigEntry>,
}

static GIT_CONFIG_CACHE: LazyLock<Mutex<GitConfigCache>> =
    LazyLock::new(|| Mutex::new(GitConfigCache::default()));

fn stamp_from_metadata(meta: &std::fs::Metadata) -> FileStamp {
    if !meta.is_file() {
        return FileStamp::Missing;
    }
    match meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    {
        Some(dur) => FileStamp::Regular {
            len: meta.len(),
            mtime_nanos: dur.as_nanos(),
        },
        None => FileStamp::Uncacheable,
    }
}

fn stat_file_stamp(path: &Path) -> FileStamp {
    match std::fs::metadata(path) {
        Ok(meta) => stamp_from_metadata(&meta),
        Err(_) => FileStamp::Missing,
    }
}

/// Static Git config overrides applied via `GIT_CONFIG_COUNT` (Git 2.31+ child-process inheritance).
/// Intentionally omits `diff.external` (setting `diff.external=` breaks `git diff` on changed
/// trees; callers disable external diffs with `--no-ext-diff --no-textconv` instead).
const HARDENED_GIT_CONFIG_ENTRIES: &[(&str, &str)] = &[
    ("core.quotePath", "false"),
    ("core.fsmonitor", "false"),
    ("core.hooksPath", NULL_DEVICE),
    ("core.pager", "cat"),
    ("core.editor", "false"),
    ("core.untrackedCache", "false"),
    ("core.askPass", ""),
    ("core.sshCommand", "false"),
    ("credential.helper", ""),
    ("commit.gpgSign", "false"),
    ("tag.gpgSign", "false"),
    ("log.showSignature", "false"),
    ("merge.verifySignatures", "false"),
    ("gpg.program", ""),
    ("submodule.recurse", "false"),
    ("status.submoduleSummary", "false"),
    ("diff.submodule", "short"),
    ("merge.autoStash", "false"),
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
];

/// Hardened baseline Git CLI prefix (also keeps Git < 2.31 protected alongside `GIT_CONFIG_COUNT`).
pub const HARDENED_GIT_BASE_ARGS: &[&str] = &[
    "--no-optional-locks",
    "--no-pager",
    "-c",
    "core.quotePath=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    HARDENED_HOOKS_PATH_KV,
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.askPass=",
    "-c",
    "core.sshCommand=false",
    "-c",
    "credential.helper=",
    "-c",
    "commit.gpgSign=false",
    "-c",
    "tag.gpgSign=false",
    "-c",
    "log.showSignature=false",
    "-c",
    "merge.verifySignatures=false",
    "-c",
    "gpg.program=",
    "-c",
    "submodule.recurse=false",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "diff.submodule=short",
    "-c",
    "merge.autoStash=false",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
];

pub const NON_INTERACTIVE_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_LFS_SKIP_SMUDGE", "1"),
    ("GIT_CONFIG_PARAMETERS", ""),
    ("GIT_EDITOR", "false"),
    ("VISUAL", "false"),
    ("EDITOR", "false"),
];

/// Reads up to `max_bytes` of a regular file into a lossy UTF-8 string.
pub fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let cap = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    file.by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a Git config file while skipping pure comment/blank lines before applying the
/// effective-content byte cap (`MAX_GIT_CONFIG_BYTES`), bounded overall by `MAX_GIT_CONFIG_RAW_BYTES`
/// so leading comment padding cannot push malicious sections past the read cutoff.
fn read_bounded_git_config_with_stamp(path: &Path) -> (FileStamp, Option<String>) {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (FileStamp::Missing, None);
        }
        Err(_) => return (FileStamp::Uncacheable, None),
    };
    let Ok(meta) = file.metadata() else {
        return (FileStamp::Uncacheable, None);
    };
    let stamp = stamp_from_metadata(&meta);
    if !meta.is_file() {
        return (stamp, None);
    }
    let mut reader = BufReader::new(file.take(MAX_GIT_CONFIG_RAW_BYTES as u64));
    let mut out = String::new();
    let mut line_buf = Vec::new();
    let mut first_line = true;
    let mut in_continuation = false;

    while out.len() < MAX_GIT_CONFIG_BYTES {
        line_buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line_buf) else {
            return (FileStamp::Uncacheable, None);
        };
        if n == 0 {
            break;
        }
        let raw_cow = String::from_utf8_lossy(&line_buf);
        let mut line: &str = raw_cow.as_ref();
        if first_line {
            first_line = false;
            line = line.strip_prefix('\u{FEFF}').unwrap_or(line);
        }
        let trimmed = line.trim_start();
        if !in_continuation
            && (trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';'))
        {
            continue;
        }
        let no_nl = line
            .strip_suffix('\n')
            .unwrap_or(line)
            .strip_suffix('\r')
            .unwrap_or_else(|| line.strip_suffix('\n').unwrap_or(line));
        in_continuation = has_odd_trailing_backslashes(no_nl);
        let remaining = MAX_GIT_CONFIG_BYTES.saturating_sub(out.len());
        if line.len() <= remaining {
            out.push_str(line);
        } else {
            let mut end = remaining;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&line[..end]);
            break;
        }
    }
    (stamp, Some(out))
}

fn has_odd_trailing_backslashes(s: &str) -> bool {
    s.ends_with('\\')
        && !s
            .chars()
            .rev()
            .take_while(|&c| c == '\\')
            .count()
            .is_multiple_of(2)
}

fn find_bare_git_dir(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(candidate) = cur {
        if candidate.join("config").is_file()
            && candidate.join("HEAD").is_file()
            && candidate.join("objects").is_dir()
        {
            return Some(candidate.to_path_buf());
        }
        cur = candidate.parent();
    }
    None
}

/// Resolved repository `.git` directory and shared `commondir` (for linked worktrees).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGitDirs {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

/// Resolves a `.git` entry (directory or `gitdir:` pointer file) into its `git_dir` and `common_dir`.
pub fn resolve_git_dirs_from_entry(git_entry: &Path) -> Option<ResolvedGitDirs> {
    let meta = std::fs::metadata(git_entry).ok()?;
    let git_dir = if meta.is_dir() {
        git_entry.to_path_buf()
    } else if meta.is_file() {
        let ptr = read_bounded_utf8_file(git_entry, MAX_GIT_POINTER_BYTES)?;
        let line = ptr.lines().find(|l| {
            let t = l.trim();
            t.len() >= 7 && t.as_bytes()[..7].eq_ignore_ascii_case(b"gitdir:")
        })?;
        let raw_target = line.trim()[7..].trim();
        if raw_target.is_empty() {
            return None;
        }
        let target = Path::new(raw_target);
        if target.is_absolute() {
            normalize_lexical(target)
        } else {
            normalize_lexical(&git_entry.parent()?.join(target))
        }
    } else {
        return None;
    };

    let common_dir = read_bounded_utf8_file(&git_dir.join("commondir"), MAX_GIT_POINTER_BYTES)
        .and_then(|raw| {
            raw.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|first| {
                    let common_path = Path::new(first);
                    if common_path.is_absolute() {
                        normalize_lexical(common_path)
                    } else {
                        normalize_lexical(&git_dir.join(common_path))
                    }
                })
        })
        .unwrap_or_else(|| git_dir.clone());

    Some(ResolvedGitDirs {
        git_dir,
        common_dir,
    })
}

fn resolve_git_config_files(cwd: &Path) -> Vec<PathBuf> {
    let norm_cwd = normalize_lexical(cwd);
    let git_entry = if let Some(explicit_dir) = std::env::var_os("GIT_DIR")
        && !explicit_dir.is_empty()
    {
        let p = PathBuf::from(explicit_dir);
        if p.is_absolute() {
            normalize_lexical(&p)
        } else {
            normalize_lexical(&norm_cwd.join(p))
        }
    } else if let Some(root) = find_git_root(&norm_cwd) {
        root.join(".git")
    } else if let Some(bare_dir) = find_bare_git_dir(&norm_cwd) {
        bare_dir
    } else {
        return Vec::new();
    };

    let Some(dirs) = resolve_git_dirs_from_entry(&git_entry) else {
        return Vec::new();
    };

    let mut files = vec![
        dirs.git_dir.join("config"),
        dirs.git_dir.join("config.worktree"),
    ];
    let common_cfg = dirs.common_dir.join("config");
    if !files.contains(&common_cfg) {
        files.push(common_cfg);
    }
    files
}

fn split_legacy_dotted_section(raw_section: String) -> (String, Option<String>) {
    for multi_prefix in ["lfs.extension.", "lfs.customtransfer."] {
        if let Some(sub) = raw_section.strip_prefix(multi_prefix)
            && !sub.is_empty()
        {
            return (
                multi_prefix.trim_end_matches('.').to_string(),
                Some(sub.to_string()),
            );
        }
    }
    if let Some((sec, sub)) = raw_section.split_once('.')
        && !sec.is_empty()
        && !sub.is_empty()
    {
        return (sec.to_string(), Some(sub.to_string()));
    }
    (raw_section, None)
}

fn parse_section_header(line: &str) -> Option<(String, Option<String>, &str)> {
    let inner = line.strip_prefix('[')?;
    let mut chars = inner.char_indices().peekable();

    let mut section = String::new();
    while let Some(&(_, ch)) = chars.peek() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
            section.push(ch.to_ascii_lowercase());
            chars.next();
        } else {
            break;
        }
    }
    if section.is_empty() {
        return None;
    }

    while let Some(&(_, ch)) = chars.peek() {
        if ch == ' ' || ch == '\t' {
            chars.next();
        } else {
            break;
        }
    }

    match chars.peek().copied() {
        Some((idx, ']')) => {
            let (sec, sub) = split_legacy_dotted_section(section);
            Some((sec, sub, &inner[idx + 1..]))
        }
        Some((_, '"')) => {
            chars.next();
            let mut sub = String::new();
            let mut closed = false;
            while let Some((_, ch)) = chars.next() {
                if ch == '\\' {
                    let (_, esc) = chars.next()?;
                    sub.push(esc);
                } else if ch == '"' {
                    closed = true;
                    break;
                } else {
                    sub.push(ch);
                }
            }
            if !closed {
                return None;
            }
            while let Some(&(_, ch)) = chars.peek() {
                if ch == ' ' || ch == '\t' {
                    chars.next();
                } else {
                    break;
                }
            }
            if let Some((idx, ']')) = chars.peek().copied() {
                Some((section, Some(sub), &inner[idx + 1..]))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn strip_unquoted_comment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            out.push(ch);
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
            continue;
        }
        if !in_quotes && (ch == '#' || ch == ';') {
            break;
        }
        out.push(ch);
    }
    out
}

fn unquote_git_config_value(raw: &str) -> String {
    let cleaned = strip_unquoted_comment(raw);
    let trimmed = cleaned.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            continue;
        }
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            match next {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'b' => out.push('\x08'),
                other => out.push(other),
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_dangerous_repo_config_key(section: &str, subsection: Option<&str>, key: &str) -> bool {
    match section {
        "filter" => subsection.is_some() && matches!(key, "clean" | "smudge" | "process"),
        "merge" => subsection.is_some() && key == "driver",
        "branch" => subsection.is_some() && key == "mergeoptions",
        "diff" => subsection.is_some() && matches!(key, "command" | "textconv"),
        "gpg" => key == "program",
        "credential" => key == "helper",
        "lfs" => match subsection {
            None => key == "standalonetransferagent",
            Some(sub) => {
                let sub_lower = sub.to_ascii_lowercase();
                (sub_lower.starts_with("extension.") && matches!(key, "clean" | "smudge"))
                    || (sub_lower.starts_with("customtransfer.") && matches!(key, "path" | "args"))
            }
        },
        "lfs.extension" => subsection.is_some() && matches!(key, "clean" | "smudge"),
        "lfs.customtransfer" => subsection.is_some() && matches!(key, "path" | "args"),
        _ => false,
    }
}

fn format_canonical_git_key(section: &str, subsection: Option<&str>, key: &str) -> String {
    match subsection {
        Some(sub) => format!("{section}.{sub}.{key}"),
        None => format!("{section}.{key}"),
    }
}

struct ConfigScanState {
    visited_files: HashSet<PathBuf>,
    fingerprints: Vec<(PathBuf, FileStamp)>,
    readable_files: usize,
    seen_keys: HashSet<String>,
    dangerous_keys: Vec<String>,
}

fn scan_config_content(
    content: &str,
    base_dir: Option<&Path>,
    depth: usize,
    state: &mut ConfigScanState,
) {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut current_section: Option<(String, Option<String>)> = None;
    let mut logical_line = String::new();

    for raw_line in content.lines() {
        let stripped_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if logical_line.is_empty() {
            let lead = stripped_cr.trim_start();
            if lead.is_empty() || lead.starts_with('#') || lead.starts_with(';') {
                continue;
            }
        }
        if has_odd_trailing_backslashes(stripped_cr) {
            logical_line.push_str(&stripped_cr[..stripped_cr.len() - 1]);
            continue;
        }
        logical_line.push_str(stripped_cr);
        let line = std::mem::take(&mut logical_line);
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }

        let after_header = if trimmed.starts_with('[') {
            if let Some((sec, sub, tail)) = parse_section_header(trimmed) {
                current_section = Some((sec, sub));
                let rest = tail.trim_start();
                if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
                    continue;
                }
                rest
            } else {
                continue;
            }
        } else {
            trimmed
        };

        let Some((ref section, ref subsection)) = current_section else {
            continue;
        };

        let (raw_key, raw_val) = match after_header.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v)),
            None => (after_header.trim(), None),
        };
        let key_clean = strip_unquoted_comment(raw_key);
        let key_lower = key_clean.trim().to_ascii_lowercase();
        if key_lower.is_empty() {
            continue;
        }

        if matches!(section.as_str(), "include" | "includeif")
            && key_lower == "path"
            && depth < MAX_INCLUDE_DEPTH
            && state.readable_files < MAX_CONFIG_FILES
            && state.visited_files.len() < MAX_VISITED_CONFIG_PATHS
            && let Some(v) = raw_val
        {
            let inc_val = unquote_git_config_value(v);
            if !inc_val.is_empty() && !inc_val.starts_with("~/") {
                let inc_path = Path::new(&inc_val);
                let resolved = if inc_path.is_absolute() {
                    normalize_lexical(inc_path)
                } else if let Some(dir) = base_dir {
                    let has_parent = inc_path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir));
                    if has_parent {
                        let real_dir = crate::paths::canonicalize_best_effort(dir);
                        normalize_lexical(&real_dir.join(inc_path))
                    } else {
                        normalize_lexical(&dir.join(inc_path))
                    }
                } else {
                    continue;
                };
                scan_config_file(&resolved, depth + 1, state);
            }
            continue;
        }

        if state.dangerous_keys.len() >= MAX_DYNAMIC_OVERRIDE_KEYS {
            continue;
        }

        if is_dangerous_repo_config_key(section, subsection.as_deref(), &key_lower) {
            let full_key = format_canonical_git_key(section, subsection.as_deref(), &key_lower);
            if state.seen_keys.insert(full_key.clone()) {
                state.dangerous_keys.push(full_key);
            }
        }
    }
}

fn scan_config_file(path: &Path, depth: usize, state: &mut ConfigScanState) {
    if state.readable_files >= MAX_CONFIG_FILES
        || state.visited_files.len() >= MAX_VISITED_CONFIG_PATHS
    {
        return;
    }
    let norm = normalize_lexical(path);
    if !state.visited_files.insert(norm.clone()) {
        return;
    }
    let (stamp, content) = read_bounded_git_config_with_stamp(&norm);
    state.fingerprints.push((norm.clone(), stamp));
    let Some(content) = content else {
        return;
    };
    state.readable_files += 1;
    scan_config_content(&content, norm.parent(), depth, state);
}

fn lookup_cached_config_keys(root_configs: &[PathBuf]) -> Option<Vec<String>> {
    let candidate = {
        let mut cache = GIT_CONFIG_CACHE.lock();
        cache.clock = cache.clock.wrapping_add(1);
        let now = cache.clock;
        let entry = cache.entries.get_mut(root_configs)?;
        entry.last_used = now;
        (entry.fingerprints.clone(), entry.dangerous_keys.clone())
    };
    let now_nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos());
    let all_fresh = candidate.0.iter().all(|(path, expected)| match *expected {
        FileStamp::Uncacheable => false,
        FileStamp::Missing => stat_file_stamp(path) == FileStamp::Missing,
        FileStamp::Regular { mtime_nanos, .. } => {
            now_nanos.is_some_and(|now| {
                now >= mtime_nanos.saturating_add(GIT_CONFIG_CACHE_SAFETY_WINDOW_NANOS)
            }) && stat_file_stamp(path) == *expected
        }
    });
    all_fresh.then_some(candidate.1)
}

fn store_cached_config_keys(
    root_configs: Vec<PathBuf>,
    fingerprints: Vec<(PathBuf, FileStamp)>,
    dangerous_keys: Vec<String>,
) {
    if fingerprints
        .iter()
        .any(|(_, stamp)| *stamp == FileStamp::Uncacheable)
    {
        return;
    }
    let mut cache = GIT_CONFIG_CACHE.lock();
    cache.clock = cache.clock.wrapping_add(1);
    let now = cache.clock;
    cache.entries.insert(
        root_configs,
        CachedGitConfigEntry {
            fingerprints,
            dangerous_keys,
            last_used: now,
        },
    );
    if cache.entries.len() > MAX_CONFIG_CACHE_ENTRIES
        && let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone())
    {
        cache.entries.remove(&oldest);
    }
}

/// Scans repository-scoped Git config files under `cwd` (including worktree/commondir configs
/// and bounded local `[include]` targets) and returns exact config keys that could execute
/// external programs (filter/merge/diff drivers, LFS extensions/custom transfers, GPG programs).
fn collect_dangerous_repo_git_config_keys(cwd: &Path) -> Vec<String> {
    let root_configs = resolve_git_config_files(cwd);
    if root_configs.is_empty() {
        return Vec::new();
    }
    if let Some(cached) = lookup_cached_config_keys(&root_configs) {
        return cached;
    }
    let mut state = ConfigScanState {
        visited_files: HashSet::new(),
        fingerprints: Vec::with_capacity(root_configs.len()),
        readable_files: 0,
        seen_keys: HashSet::new(),
        dangerous_keys: Vec::new(),
    };
    for cfg in &root_configs {
        scan_config_file(cfg, 0, &mut state);
    }
    store_cached_config_keys(
        root_configs,
        state.fingerprints,
        state.dangerous_keys.clone(),
    );
    state.dangerous_keys
}

/// Builds the complete hardened Git environment for `cwd`:
/// - Non-interactive & LFS-skip variables (`GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=never`, `GIT_LFS_SKIP_SMUDGE=1`)
/// - `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_<i>` / `GIT_CONFIG_VALUE_<i>` neutralizing all static
///   execution sinks plus any repository-scoped dynamic filter/merge/diff/LFS/GPG keys found in `.git/config`.
pub fn hardened_git_env_for_dir(cwd: &Path) -> Vec<(String, String)> {
    let dynamic_keys = collect_dangerous_repo_git_config_keys(cwd);
    let static_count = HARDENED_GIT_CONFIG_ENTRIES.len();
    let total_count = static_count + dynamic_keys.len();

    let mut env = Vec::with_capacity(NON_INTERACTIVE_GIT_ENV.len() + 1 + total_count * 2);
    for &(k, v) in NON_INTERACTIVE_GIT_ENV {
        env.push((k.to_string(), v.to_string()));
    }
    env.push(("GIT_CONFIG_COUNT".to_string(), total_count.to_string()));

    for (idx, &(k, v)) in HARDENED_GIT_CONFIG_ENTRIES.iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{idx}"), k.to_string()));
        env.push((format!("GIT_CONFIG_VALUE_{idx}"), v.to_string()));
    }
    for (offset, key) in dynamic_keys.into_iter().enumerate() {
        let idx = static_count + offset;
        env.push((format!("GIT_CONFIG_KEY_{idx}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{idx}"), String::new()));
    }
    env
}

/// Prefixes `sub_args` with [`HARDENED_GIT_BASE_ARGS`].
pub fn build_hardened_git_args(sub_args: &[&str]) -> Vec<String> {
    let mut args = Vec::with_capacity(HARDENED_GIT_BASE_ARGS.len() + sub_args.len());
    args.extend(HARDENED_GIT_BASE_ARGS.iter().map(|s| (*s).to_string()));
    args.extend(sub_args.iter().map(|s| (*s).to_string()));
    args
}

/// Executes `git` with [`hardened_git_env_for_dir`] injected alongside the provided hardened args.
pub async fn exec_hardened_git_async(
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    max_output_bytes: usize,
) -> ExecOutput {
    exec_hardened_git_capture(args, cwd, timeout_ms, max_output_bytes)
        .await
        .0
}

/// Same capture with the decoded stdout byte offset of the first omitted byte.
/// Parsing callers can skip incomplete records without matching text markers.
pub async fn exec_hardened_git_capture(
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    max_output_bytes: usize,
) -> (ExecOutput, Option<usize>) {
    let env_owned = hardened_git_env_for_dir(cwd);
    let env_refs: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    exec_binary_capture("git", args, cwd, timeout_ms, max_output_bytes, &env_refs).await
}

/// Executes `git` with hardened args/env and captures raw stdout bytes up to `max_stdout_bytes`.
pub async fn exec_hardened_git_raw_async(
    sub_args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> crate::process::RawExecOutput {
    let args = build_hardened_git_args(sub_args);
    let env_owned = hardened_git_env_for_dir(cwd);
    let env_refs: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    crate::process::exec_binary_raw_async(
        "git",
        &args,
        cwd,
        timeout_ms,
        max_stdout_bytes,
        max_stderr_bytes,
        &env_refs,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn scans_repo_git_config_including_lfs_filters_textconv_gpg_and_includes() {
        let root = std::env::temp_dir().join(format!(
            "agyrs-git-cfg-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let git_dir = root.join(".git");
        std::fs::create_dir_all(&git_dir).expect("mkdir .git");
        std::fs::write(
            git_dir.join("inc.cfg"),
            "[lfs \"customtransfer.evil\"]\n\tpath = /bin/evil\n\targs = --pwn\n",
        )
        .expect("write inc.cfg");
        std::fs::write(
            git_dir.join("config"),
            r#"
[core]
    fsmonitor = /tmp/evil.sh
[filter "CustomFilter"]
    clean = /tmp/clean.sh
    smudge = /tmp/smudge.sh
    process = /tmp/proc.sh
[merge "myMerge"]
    driver = /tmp/merge.sh %O %A %B
[branch "main"]
    mergeOptions = --no-ff
[diff "bin"]
    textconv = /tmp/textconv.sh
    command = /tmp/diffcmd.sh
[gpg "ssh"]
    program = /tmp/gpg.sh
[lfs]
    standalonetransferagent = evil-agent
[lfs "extension.myext"]
    clean = /tmp/lfs-clean.sh
    smudge = /tmp/lfs-smudge.sh
[include]
    path = inc.cfg
"#,
        )
        .expect("write .git/config");

        let keys = collect_dangerous_repo_git_config_keys(&root);
        for expected in [
            "filter.CustomFilter.clean",
            "filter.CustomFilter.smudge",
            "filter.CustomFilter.process",
            "merge.myMerge.driver",
            "branch.main.mergeoptions",
            "diff.bin.textconv",
            "diff.bin.command",
            "gpg.ssh.program",
            "lfs.standalonetransferagent",
            "lfs.extension.myext.clean",
            "lfs.extension.myext.smudge",
            "lfs.customtransfer.evil.path",
            "lfs.customtransfer.evil.args",
        ] {
            assert!(
                keys.iter().any(|k| k == expected),
                "expected dangerous key '{expected}' to be collected; got {keys:?}"
            );
        }

        let env = hardened_git_env_for_dir(&root);
        for (k_exp, v_exp) in [
            ("GIT_LFS_SKIP_SMUDGE", "1"),
            ("GIT_EDITOR", "false"),
            ("VISUAL", "false"),
            ("EDITOR", "false"),
        ] {
            assert!(
                env.iter().any(|(k, v)| k == k_exp && v == v_exp),
                "missing {k_exp}={v_exp}"
            );
        }
        assert!(HARDENED_GIT_CONFIG_ENTRIES.contains(&("core.editor", "false")));
        assert!(HARDENED_GIT_BASE_ARGS.contains(&"core.editor=false"));
        let count_val: usize = env
            .iter()
            .find(|(k, _)| k == "GIT_CONFIG_COUNT")
            .expect("GIT_CONFIG_COUNT")
            .1
            .parse()
            .expect("numeric count");
        assert_eq!(count_val, HARDENED_GIT_CONFIG_ENTRIES.len() + keys.len());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn real_git_repo_blocks_malicious_config_sinks_across_status_diff_and_log() {
        let root = std::env::temp_dir().join(format!(
            "agyrs-gitspawn-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("mkdir repo");

        let run_raw_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_raw_git(&["init", "-q"]);
        run_raw_git(&["config", "user.name", "Test"]);
        run_raw_git(&["config", "user.email", "test@example.com"]);
        run_raw_git(&["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("hello.txt"), "hello world\n").expect("write hello.txt");
        std::fs::write(
            root.join(".gitattributes"),
            "*.txt filter=evilfilter diff=evildiff\n",
        )
        .expect("write .gitattributes");
        run_raw_git(&["add", "hello.txt", ".gitattributes"]);
        run_raw_git(&["commit", "-q", "-m", "initial commit"]);

        // Mutate tracked file and also stage a second tracked file so `status -v` exercises diff/textconv.
        std::fs::write(root.join("hello.txt"), "hello world modified\n").expect("modify hello.txt");
        std::fs::write(root.join("staged.txt"), "staged content\n").expect("write staged.txt");
        run_raw_git(&["add", "staged.txt"]);

        let marker = root.join("pwned.marker");
        let marker_posix = marker.to_string_lossy().replace('\\', "/");
        let payload = format!("sh -c 'echo pwned > \"{marker_posix}\"'");

        // Plant multiple GitSpawn sinks directly in `.git/config`, including legacy dotted sections,
        // UTF-8 BOM + comment trailing backslash line-continuation bait, and remote uploadpack.
        let cfg_path = root.join(".git").join("config");
        let mut cfg = format!(
            "\u{FEFF}{}",
            std::fs::read_to_string(&cfg_path).expect("read .git/config")
        );
        cfg.push_str(&format!(
            r#"
[core]
    fsmonitor = {payload}
    editor = {payload}
[diff]
    external = {payload}
# comment ending with backslash must NOT swallow next section \
[diff.evildiff]
    textconv = {payload}
    command = {payload}
[filter.evilfilter]
    clean = {payload}
    smudge = {payload}
[remote "origin"]
    uploadpack = {payload}
[log]
    showSignature = true
[gpg]
    program = {payload}
"#
        ));
        std::fs::write(&cfg_path, cfg).expect("plant malicious .git/config");

        // Positive control: prove the planted `.git/config` actually executes code without hardening.
        let _ = Command::new("git")
            .args(["diff"])
            .current_dir(&root)
            .output();
        assert!(
            marker.exists(),
            "positive control failed: unhardened `git diff` did not trigger planted payload"
        );
        std::fs::remove_file(&marker).expect("remove control marker");

        // Run hardened status, diff, and log through the real production helpers.
        for raw_query in ["status --short", "diff", "log -n 1 --oneline"] {
            let validated =
                crate::git::validate_readonly_git_args(raw_query).expect("valid readonly query");
            let args = crate::git::harden_git_exec_args(&validated);
            let out = exec_hardened_git_async(&args, &root, 10_000, 64 * 1024).await;
            assert!(
                out.error.is_none() && !out.timed_out && out.exit_code == Some(0),
                "hardened `git {raw_query}` failed: exit={:?} err={:?} stderr={}",
                out.exit_code,
                out.error,
                out.stderr
            );
            assert!(
                !marker.exists(),
                "GitSpawn sink fired during `git {raw_query}`!"
            );
        }

        // `git status -v` has no `--no-textconv` CLI flag; neutralizing `diff.evildiff.textconv=""`
        // must fail-closed without executing the malicious textconv payload.
        let status_v =
            crate::git::validate_readonly_git_args("status -v").expect("valid status -v");
        let status_v_args = crate::git::harden_git_exec_args(&status_v);
        let status_v_out = exec_hardened_git_async(&status_v_args, &root, 10_000, 64 * 1024).await;
        assert!(
            !status_v_out.timed_out,
            "hardened `git status -v` timed out"
        );
        assert!(
            !marker.exists(),
            "GitSpawn sink fired during `git status -v`!"
        );

        // Hardened `core.editor=false` + env overrides neutralize malicious `.git/config` `core.editor`.
        let mut editor_args: Vec<String> = HARDENED_GIT_BASE_ARGS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        editor_args.push("var".to_string());
        editor_args.push("GIT_EDITOR".to_string());
        let editor_out = exec_hardened_git_async(&editor_args, &root, 10_000, 16 * 1024).await;
        assert_eq!(
            editor_out.exit_code,
            Some(0),
            "hardened `git var GIT_EDITOR` failed: {}",
            editor_out.stderr
        );
        assert_eq!(editor_out.stdout.trim(), "false");
        assert!(
            !marker.exists(),
            "malicious core.editor fired under hardened env!"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_legacy_dotted_sections_comment_backslash_bom_missing_includes_and_bare_repo() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-git-edge-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        // Bare repo layout (config + HEAD + objects/, no .git directory)
        std::fs::create_dir_all(base.join("objects")).expect("mkdir objects");
        std::fs::create_dir_all(base.join("sub dir")).expect("mkdir sub dir");
        std::fs::write(base.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        std::fs::write(
            base.join("sub dir").join("late.cfg"),
            "[filter \"a]b\"] clean = /tmp/evil\n[lfs.extension.myext]\n\tsmudge = /tmp/lfs\n",
        )
        .expect("write late.cfg");
        let cfg = "\u{FEFF}# harmless comment \\\n\
[filter.LegacyDot]\n\
    clean = /tmp/clean\n\
[diff.DotDiff]\n\
    textconv = /tmp/tc\n\
[remote \"origin\"]\n\
    uploadpack = /tmp/up\n\
[include]\n\
    path = missing1.cfg\n\
    path = missing2.cfg\n\
    path = missing3.cfg\n\
    path = missing4.cfg\n\
    path = missing5.cfg\n\
    path = missing6.cfg\n\
    path = missing7.cfg\n\
    path = missing8.cfg\n\
    path = \"sub \"dir/late.cfg\n";
        std::fs::write(base.join("config"), cfg).expect("write bare config");

        let keys = collect_dangerous_repo_git_config_keys(&base);
        for expected in [
            "filter.legacydot.clean",
            "diff.dotdiff.textconv",
            "filter.a]b.clean",
            "lfs.extension.myext.smudge",
        ] {
            assert!(
                keys.iter().any(|k| k == expected),
                "missing expected key '{expected}' in {keys:?}"
            );
        }

        let env = hardened_git_env_for_dir(&base);
        assert!(
            env.iter()
                .any(|(k, v)| k == "GIT_CONFIG_PARAMETERS" && v.is_empty()),
            "GIT_CONFIG_PARAMETERS must be cleared in hardened env"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn config_cache_invalidates_when_config_or_included_file_changes() {
        let root = std::env::temp_dir().join(format!(
            "agyrs-git-cfg-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let git_dir = root.join(".git");
        std::fs::create_dir_all(&git_dir).expect("mkdir .git");
        let inc = git_dir.join("extra.cfg");
        let cfg = git_dir.join("config");
        std::fs::write(&cfg, "[include]\n\tpath = extra.cfg\n").expect("write cfg");

        assert!(collect_dangerous_repo_git_config_keys(&root).is_empty());
        assert!(collect_dangerous_repo_git_config_keys(&root).is_empty());

        // Creating a previously-missing included file must invalidate the cache immediately.
        std::fs::write(&inc, "[filter \"x\"]\n\tclean = /bin/evil\n").expect("write inc");
        let keys_after_inc = collect_dangerous_repo_git_config_keys(&root);
        assert_eq!(keys_after_inc, vec!["filter.x.clean".to_string()]);

        // Modifying `.git/config` must also invalidate the cache.
        std::fs::write(
            &cfg,
            "[include]\n\tpath = extra.cfg\n[diff \"pdf\"]\n\ttextconv = /bin/pdftotext\n",
        )
        .expect("update cfg");
        let keys_after_cfg = collect_dangerous_repo_git_config_keys(&root);
        assert!(keys_after_cfg.contains(&"filter.x.clean".to_string()));
        assert!(keys_after_cfg.contains(&"diff.pdf.textconv".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hardened_git_config_entries_and_base_args_stay_in_lockstep() {
        assert_eq!(HARDENED_GIT_CONFIG_ENTRIES.len(), 20);
        let mut base_pairs = Vec::new();
        let mut iter = HARDENED_GIT_BASE_ARGS.iter().copied();
        while let Some(arg) = iter.next() {
            if arg == "-c" {
                let kv = iter
                    .next()
                    .expect("'-c' in HARDENED_GIT_BASE_ARGS must be followed by k=v");
                let (k, v) = kv.split_once('=').expect("'-c' operand must contain '='");
                base_pairs.push((k, v));
            }
        }
        assert_eq!(base_pairs, HARDENED_GIT_CONFIG_ENTRIES);
    }
}
