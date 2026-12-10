//! Large-result spill storage in `PLUGIN_DATA/results` for read-only inspection via `read_file`.

use crate::budget::slice_utf8_bytes;
use crate::paths::{is_safe_private_storage_dir, resolve_plugin_data_dir};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::fs::{self, OpenOptions};
use std::hash::BuildHasher;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default character ceiling when spilling oversized tool results to read-only files.
pub const DEFAULT_SPILL_MAX_CHARS: usize = 262_144;
/// Single spilled file byte ceiling (4 MiB).
const MAX_SPILL_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Session-wide spilled byte ceiling (64 MiB).
const MAX_SPILL_SESSION_BYTES: usize = 64 * 1024 * 1024;
/// Stale spill session age threshold for startup cleanup (24 hours).
const STALE_SPILL_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Metadata describing one spilled result file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillResult {
    pub path: PathBuf,
    pub bytes: usize,
    pub lines: usize,
}

#[derive(Default)]
struct SpillManager {
    base_results_dir: Option<PathBuf>,
    session_dir: Option<PathBuf>,
    seq: u64,
    total_bytes: usize,
    entries: VecDeque<(PathBuf, usize)>,
}

static SPILL_MANAGER: Mutex<SpillManager> = Mutex::new(SpillManager {
    base_results_dir: None,
    session_dir: None,
    seq: 0,
    total_bytes: 0,
    entries: VecDeque::new(),
});

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn sanitize_tool_tag(tool_name: &str) -> String {
    let clean: String = tool_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "tool".to_string()
    } else {
        clean
    }
}

fn set_file_readonly(path: &Path, readonly: bool) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() != readonly {
            perms.set_readonly(readonly);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

fn remove_spill_file(path: &Path) {
    set_file_readonly(path, false);
    let _ = fs::remove_file(path);
}

fn remove_spill_dir_all(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&p);
                } else if meta.is_dir() {
                    remove_spill_dir_all(&p);
                } else {
                    remove_spill_file(&p);
                }
            }
        }
    }
    let _ = fs::remove_dir_all(dir);
}

fn ensure_real_dir(path: &Path) -> Option<()> {
    fs::create_dir_all(path).ok()?;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return None;
    }
    Some(())
}

fn trim_text_to_cap(full_text: &str, max_bytes: usize) -> &str {
    let slice = crate::budget::slice_utf8_bytes(full_text, max_bytes);
    if slice.len() == full_text.len() {
        return slice;
    }
    if let Some(nl) = slice.rfind('\n')
        && nl * 10 > slice.len() * 6
    {
        return &slice[..nl + 1];
    }
    slice
}

fn spill_large_output_in_base(
    base_results_dir: &Path,
    tool_name: &str,
    workspace_root: &Path,
    full_text: &str,
) -> Option<SpillResult> {
    if full_text.is_empty() || !is_safe_private_storage_dir(base_results_dir, workspace_root) {
        return None;
    }
    ensure_real_dir(base_results_dir)?;

    let body = trim_text_to_cap(full_text, MAX_SPILL_FILE_BYTES);
    let bytes = body.len();
    let lines = body.lines().count().max(1);
    let tag = sanitize_tool_tag(tool_name);

    let (session_dir, seq) = {
        let mut mgr = SPILL_MANAGER.lock();
        let need_new_session = mgr.base_results_dir.as_deref() != Some(base_results_dir)
            || !mgr
                .session_dir
                .as_ref()
                .is_some_and(|d| fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()));
        if need_new_session {
            mgr.base_results_dir = Some(base_results_dir.to_path_buf());
            mgr.entries.clear();
            mgr.total_bytes = 0;
            mgr.seq = 0;
            let salt = RandomState::new().hash_one((std::process::id(), now_nanos()));
            let dir = base_results_dir.join(format!("{}-{salt:016x}", std::process::id()));
            ensure_real_dir(&dir)?;
            mgr.session_dir = Some(dir);
        }
        while mgr.total_bytes.saturating_add(bytes) > MAX_SPILL_SESSION_BYTES {
            let Some((old_path, old_len)) = mgr.entries.pop_front() else {
                break;
            };
            mgr.total_bytes = mgr.total_bytes.saturating_sub(old_len);
            remove_spill_file(&old_path);
        }
        mgr.seq = mgr.seq.saturating_add(1);
        (mgr.session_dir.clone()?, mgr.seq)
    };

    let tmp_path = session_dir.join(format!(".tmp-{tag}-{seq:04}"));
    let final_path = session_dir.join(format!("{tag}-{seq:04}.txt"));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(body.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return None;
    }
    set_file_readonly(&final_path, true);

    {
        let mut mgr = SPILL_MANAGER.lock();
        if mgr.session_dir.as_deref() == Some(session_dir.as_path()) {
            mgr.total_bytes = mgr.total_bytes.saturating_add(bytes);
            mgr.entries.push_back((final_path.clone(), bytes));
        }
    }

    Some(SpillResult {
        path: final_path,
        bytes,
        lines,
    })
}

/// Spills `full_text` into a read-only private file under `PLUGIN_DATA/results` outside `workspace_root`.
pub fn spill_large_output(
    tool_name: &str,
    workspace_root: &Path,
    full_text: &str,
) -> Option<SpillResult> {
    let data_dir = resolve_plugin_data_dir()?;
    let results_dir = data_dir.join("results");
    spill_large_output_in_base(&results_dir, tool_name, workspace_root, full_text)
}

/// Formats the standard read-file spill footer line.
pub fn format_spill_footer(res: &SpillResult) -> String {
    format!(
        "\n[full output spilled ({} B, {} lines): {} — read ranges with read_file]",
        res.bytes,
        res.lines,
        res.path.display()
    )
}

/// Attaches the spill footer to `inline_text` while guaranteeing total UTF-8 bytes stay `<= max_bytes`.
pub fn attach_spill_footer_within_budget(
    inline_text: &str,
    max_bytes: usize,
    res: &SpillResult,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let footer = format_spill_footer(res);
    let marker = footer.trim_start_matches('\n');
    let body = inline_text.trim_end_matches('\n');
    if body.is_empty() {
        return slice_utf8_bytes(marker, max_bytes).to_string();
    }
    if body.len().saturating_add(1).saturating_add(marker.len()) <= max_bytes {
        return format!("{body}\n{marker}");
    }
    if max_bytes <= marker.len().saturating_add(1) {
        return slice_utf8_bytes(marker, max_bytes).to_string();
    }
    let cutoff = max_bytes - marker.len() - 1;
    let mut trimmed = slice_utf8_bytes(body, cutoff);
    if let Some(last_nl) = trimmed.rfind('\n')
        && last_nl.saturating_mul(10) > cutoff.saturating_mul(6)
    {
        trimmed = &trimmed[..last_nl];
    }
    format!("{trimmed}\n{marker}")
}

/// Removes stale `PLUGIN_DATA/results/*` session directories older than 24 hours.
pub fn sweep_stale_spill_dirs() {
    let Some(data_dir) = resolve_plugin_data_dir() else {
        return;
    };
    sweep_stale_spill_dirs_in(&data_dir.join("results"), STALE_SPILL_MAX_AGE);
}

fn sweep_stale_spill_dirs_in(results_dir: &Path, max_age: Duration) {
    let Ok(meta) = fs::symlink_metadata(results_dir) else {
        return;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return;
    }
    let Ok(entries) = fs::read_dir(results_dir) else {
        return;
    };
    for item in entries.flatten() {
        let path = item.path();
        let Ok(ent_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !ent_meta.is_dir() || ent_meta.file_type().is_symlink() {
            continue;
        }
        let is_stale = ent_meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if is_stale {
            remove_spill_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "agyrs-spill-test-{tag}-{}-{}",
            std::process::id(),
            now_nanos()
        ));
        fs::create_dir_all(&p).expect("create temp test dir");
        p
    }

    #[test]
    fn spill_writes_readonly_file_and_enforces_budget_and_workspace_isolation() {
        let root = temp_test_dir("ws");
        let base = temp_test_dir("data").join("results");
        let full = "line alpha\n".repeat(400);

        // Must refuse spilling inside the workspace.
        let inside = root.join("results");
        assert!(spill_large_output_in_base(&inside, "batch_search", &root, &full).is_none());

        let spilled = spill_large_output_in_base(&base, "batch_search", &root, &full)
            .expect("spill outside workspace succeeds");
        assert!(spilled.path.is_file());
        assert_eq!(spilled.bytes, full.len());
        assert_eq!(spilled.lines, 400);
        assert!(
            fs::metadata(&spilled.path)
                .expect("meta")
                .permissions()
                .readonly(),
            "spilled file must be read-only"
        );
        assert_eq!(fs::read_to_string(&spilled.path).expect("read"), full);

        let attached = attach_spill_footer_within_budget("short inline\n", 512, &spilled);
        assert!(attached.len() <= 512);
        assert!(attached.contains("[full output spilled ("));
        assert!(attached.contains("read ranges with read_file]"));

        // Even when `inline_text` already nears `max_bytes`, the footer must still fit cleanly.
        let near_cap = "line\n".repeat(98);
        let tight = attach_spill_footer_within_budget(&near_cap, 500, &spilled);
        assert!(tight.len() <= 500, "tight len {}", tight.len());
        assert!(tight.contains("[full output spilled ("), "{tight}");

        // Clear manager entries by deleting via helper.
        remove_spill_dir_all(base.parent().expect("data parent"));
        let _ = fs::remove_dir_all(&root);
    }
}
