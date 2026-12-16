//! Best-effort attribution for a single file named by a failed command.

use crate::audit::redact_text;
use crate::shared::win_path::{collapse_windows_path, has_drive_root_prefix};
use crate::win32::FileLocksInfo;
use agyrs_core::paths::{
    has_windows_ntfs_ads, is_windows_reserved_device_path, normalize_msys_path,
};
use regex::Regex;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const WAIT_BUDGET: Duration = Duration::from_millis(300);
const MAX_OWNERS: usize = 3;
const MANUAL_HINT: &str = "Run agyrs file-locks FILE --json with the absolute file path to check which process holds the file. Retry after it releases the handle.";

static LOCK_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:EBUSY|(?:os error|WinError)[ \t]+32|ERROR_SHARING_VIOLATION|",
        r"device or resource busy|text file busy|sharing[ -]violation|being used by another process)\b|",
        r"另一个程序正在使用|正由另一进程使用|另一个进程正在使用",
    ))
    .expect("valid file lock regex")
});

static LINK_OPEN_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bLNK1104\b").expect("valid linker error regex"));

static FILE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#""([^"]+)"|(?:^|[^a-zA-Z0-9])'([^']+)'|\x60([^\x60]+)\x60|“([^”]+)”|‘([^’]+)’|"#,
        r#"(?:^|[\s=(])((?:[a-zA-Z]:[\\/]|\.{1,2}[\\/]|/[a-zA-Z]/)[^\s:<>"|?*]+?)(?:$|[\s,;)]|:(?:\s|$))"#,
    ))
    .expect("valid file path regex")
});

fn paths(text: &str) -> impl Iterator<Item = &str> {
    FILE_PATH
        .captures_iter(text)
        .filter_map(|captures| captures.iter().skip(1).flatten().next().map(|m| m.as_str()))
}

static FILE_OPERATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:failed to|could not|cannot) (?:remove|delete|rename|open|write|copy)\b")
        .expect("valid file operation regex")
});

fn local_file(raw: &str, cwd: &Path) -> Option<PathBuf> {
    // Only a drive-rooted verbatim path can be safely reduced to a normal drive path.
    let raw = match raw.strip_prefix(r"\\?\") {
        Some(local) if has_drive_root_prefix(local) => local,
        Some(_) => return None,
        None => raw,
    };
    if raw.is_empty()
        || raw.chars().any(char::is_control)
        || raw.contains(['<', '>', '"', '|', '?', '*'])
        || has_windows_ntfs_ads(raw)
        || is_windows_reserved_device_path(raw)
    {
        return None;
    }
    let normalized = normalize_msys_path(raw);
    let path = Path::new(normalized.as_ref());
    // A single-separator root or a drive-relative path depends on state outside this command.
    if !has_drive_root_prefix(&normalized) && (path.has_root() || raw.contains(':')) {
        return None;
    }
    let resolved = cwd.join(path);
    let value = resolved.to_str()?;
    let value = value.strip_prefix(r"\\?\").unwrap_or(value);
    if !has_drive_root_prefix(value) {
        return None;
    }
    let (root, tail) = collapse_windows_path(value);
    (!tail.is_empty()).then(|| PathBuf::from(root).join(tail))
}

fn owners_hint(info: FileLocksInfo) -> Option<String> {
    if info.owners.is_empty() {
        return None;
    }
    let mut labels = Vec::new();
    for owner in info.owners.iter().take(MAX_OWNERS) {
        // Restart Manager can supply a free-form application title. Only show short executable
        // names, never paths, command lines or text returned by a failed query.
        let pid = owner.pid;
        let name = redact_text(&owner.name);
        if name.len() <= 64
            && name.to_ascii_lowercase().ends_with(".exe")
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || "._-+".contains(c))
        {
            labels.push(format!("{name} (PID {pid})"));
        } else {
            labels.push(format!("PID {pid}"));
        }
    }
    if info.total > labels.len() {
        labels.push(format!("+{} more", info.total - labels.len()));
    }
    Some(format!("locked_by={}.", labels.join(", ")))
}

// Cargo can put the OS error below the failed operation and a separate "Caused by:" line.
// Never associate a path on one stream with an error on the other.
fn lock_files<'a>(detail: &'a str, marker: &'a Regex) -> impl Iterator<Item = &'a str> {
    let mut previous = "";
    detail
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.eq_ignore_ascii_case("Caused by:"))
        .filter_map(move |line| {
            let prior = std::mem::replace(&mut previous, line);
            let error = marker.find(line)?;
            // A trailing (os error 32) refers to the preceding operand, even if a
            // log field follows. EBUSY and LNK1104 typically introduce the file.
            let before = &line[..error.start()];
            let after = &line[error.end()..];
            let trailing = before.ends_with('(') && after.starts_with(')');
            let operand = LINK_OPEN_ERROR.split(after).next()?;
            if !trailing && let Some(path) = paths(operand).next() {
                return Some(path);
            }
            if (trailing || !LINK_OPEN_ERROR.is_match(before))
                && let Some(path) = paths(before).last()
            {
                return Some(path);
            }
            let operation = FILE_OPERATION.find(prior)?;
            if LINK_OPEN_ERROR.is_match(prior) {
                return None;
            }
            paths(&prior[operation.end()..]).next()
        })
}

pub(super) fn hint(
    detail: &str,
    stdout: &str,
    cwd: Option<&Path>,
    query: impl FnOnce(&Path, Duration) -> io::Result<FileLocksInfo>,
) -> Option<String> {
    let started = Instant::now();
    // LNK1104 can also mean a missing linker input. Explicit sharing errors take
    // priority on either stream, even if the linker failure was printed first.
    let explicit = LOCK_ERROR.is_match(detail) || LOCK_ERROR.is_match(stdout);
    let marker = if explicit {
        &LOCK_ERROR
    } else {
        &LINK_OPEN_ERROR
    };
    let fallback = explicit.then(|| MANUAL_HINT.to_owned());
    let file = cwd.and_then(|cwd| {
        lock_files(detail, marker)
            .chain(lock_files(stdout, marker))
            .take_while(|_| started.elapsed() < WAIT_BUDGET)
            .find_map(|raw| local_file(raw, cwd))
    });
    let Some(file) = file else {
        return fallback;
    };

    // One probe per failure, even with repeated diagnostics or multiple files. Account for
    // parsing and the Tokio handoff before entering the bounded Restart Manager worker.
    let lookup = || {
        let remaining = WAIT_BUDGET.checked_sub(started.elapsed())?;
        let info = query(&file, remaining).ok()?;
        if started.elapsed() >= WAIT_BUDGET {
            return None;
        }
        owners_hint(info)
    };
    let owners = if tokio::runtime::Handle::try_current()
        .is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(lookup)
    } else {
        lookup()
    };
    owners.or(fallback)
}
