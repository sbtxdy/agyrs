//! Large-result spill storage in `PLUGIN_DATA/results` for read-only inspection via `read_file`.

use crate::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, fit_wire_tail, json_string_encoded_len,
    slice_prefix_for_json_budget, slice_safe_chars, slice_utf8_bytes, split_truncation_tail,
};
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

impl SpillResult {
    pub fn paged_output(
        &self,
        full_text: &str,
        max_bytes: usize,
        render: impl FnOnce(usize) -> String,
    ) -> crate::ToolOutput {
        let reserve = crate::continuation::overhead(&self.continuation(full_text, "")) + 8;
        let text = render(max_bytes.saturating_sub(reserve));
        let mut output = crate::ToolOutput::ok(text);
        output.structured_content = Some(self.continuation(full_text, &output.text));
        output
    }

    fn continuation(&self, full_text: &str, preview: &str) -> serde_json::Value {
        let body = trim_text_to_cap(full_text, MAX_SPILL_FILE_BYTES);
        let seen = body
            .lines()
            .zip(preview.lines())
            .take_while(|(left, right)| left == right)
            .count();
        if seen == self.lines {
            return crate::continuation::end(true);
        }
        let rev = crate::rev::content_rev(&crate::encoding::normalize_crlf_cow(body));
        crate::continuation::page(
            "read_slices",
            serde_json::json!({"slices":[{
                "path": self.path, "start_line":seen + 1, "end_line":self.lines, "expected_rev":rev
            }]}),
            (self.lines - seen) as u64,
        )
    }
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

/// Fit an inspect or trace report, preserving the exact whole-line continuation
/// and any scan evidence (e.g. timings) already attached by the caller.
pub fn report_output(
    tool: &str,
    cwd: &Path,
    cfg: crate::ToolRuntimeConfig,
    chars: usize,
    mut output: crate::ToolOutput,
    fallback: impl FnOnce(&str, usize, usize) -> String,
) -> crate::ToolOutput {
    use crate::budget::clamp_tool_output_to_wire_bytes;
    use crate::continuation::{Coverage, omit_for_budget, overhead, preview};
    use crate::paths::canonicalize_best_effort;
    use serde_json::Value;

    let bytes = cfg.inline_max_bytes;
    let metadata = output
        .structured_content
        .get_or_insert_with(|| Coverage::default().metadata());
    let available = bytes.saturating_sub(overhead(metadata));
    let wire_overflow = cfg.spill_enabled && exceeds_wire_budget(&output.text, available);
    if output.text.len() <= bytes && output.text.chars().count() <= chars && !wire_overflow {
        return output;
    }
    if !output.text.starts_with("[partial]") {
        output.text.insert_str(0, "[partial] ");
    }
    let complete = metadata["complete"].as_bool().unwrap_or(true);
    // Some reports only supply complete. The cursor covers the rendered
    // report, so it must preserve any omissions from collection.
    if let Some(fields) = metadata.as_object_mut() {
        fields
            .entry("scan_complete")
            .or_insert(Value::Bool(complete));
        fields
            .entry("results_omitted")
            .or_insert(Value::Bool(false));
        fields
            .entry("reasons")
            .or_insert_with(|| serde_json::json!([]));
    }
    // A replay cursor is useful only when the entire report can be recovered.
    if cfg.spill_enabled
        && output.text.len() <= MAX_SPILL_FILE_BYTES
        && output.text.chars().count() <= cfg.spill_max_chars
        && let Some(spill) = spill_large_output(tool, &canonicalize_best_effort(cwd), &output.text)
    {
        let page = spill.paged_output(
            &output.text,
            bytes.saturating_sub(overhead(metadata)),
            |limit| {
                pack_spilled_output(chars, limit, &spill, |chars, bytes| {
                    preview(&output.text, chars, bytes)
                })
            },
        );
        if let Some(Value::Object(fields)) = page.structured_content
            && let Some(data) = metadata.as_object_mut()
        {
            data.extend(fields);
            if !complete {
                metadata["complete"] = Value::Bool(false);
            }
            if !exceeds_wire_budget(&page.text, bytes.saturating_sub(overhead(metadata))) {
                output.text = page.text;
                return output;
            }
        }
    }
    omit_for_budget(metadata);
    metadata["cursor"] = Value::Null;
    output.text = fallback(&output.text, chars, bytes);
    if cfg.spill_enabled {
        output = clamp_tool_output_to_wire_bytes(output, bytes);
        output
            .text
            .truncate(slice_safe_chars(&output.text, chars).len());
    }
    output
}
const SPILL_READER: &str = "read_slices by line range]";

pub fn use_host_reader(output: &mut crate::ToolOutput, host: crate::limits::HostKind) {
    if let Some(data) = &mut output.structured_content
        && data
            .pointer("/cursor/tool")
            .and_then(serde_json::Value::as_str)
            == Some("read_slices")
    {
        data["cursor"] = serde_json::Value::Null;
    }
    use_host_range_hint(&mut output.text, host);
}

pub fn use_host_range_hint(text: &mut String, host: crate::limits::HostKind) {
    if text.ends_with(SPILL_READER)
        && text
            .lines()
            .next_back()
            .is_some_and(|line| line.starts_with("[full output spilled ("))
    {
        text.truncate(text.len() - SPILL_READER.len());
        text.push_str(match host {
            crate::limits::HostKind::Antigravity => "read_file by line range]",
            _ => "read by line range]",
        });
    }
}

pub fn format_spill_footer(res: &SpillResult) -> String {
    format!(
        "\n[full output spilled ({} B, {} lines): {} — {SPILL_READER}",
        res.bytes,
        res.lines,
        res.path.display()
    )
}

fn slice_within_char_and_byte_budget(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    let byte_sliced = slice_utf8_bytes(text, max_bytes);
    if max_chars == usize::MAX {
        byte_sliced
    } else {
        slice_safe_chars(byte_sliced, max_chars)
    }
}

pub fn exceeds_wire_budget(text: &str, max_bytes: usize) -> bool {
    json_string_encoded_len(text)
        > max_bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES)
}

fn compact_footer(spilled: &SpillResult, chars: usize, json_bytes: usize) -> String {
    let marker = format_spill_footer(spilled);
    let path = spilled.path.display().to_string();
    [
        marker.trim_start(),
        &path,
        "[truncated: increase max_chars or inline byte budget]",
    ]
    .into_iter()
    .find(|text| text.chars().count() <= chars && json_string_encoded_len(text) <= json_bytes)
    .unwrap_or_default()
    .to_owned()
}

pub fn attach_spill_within_wire_budget(
    text: &str,
    max_chars: usize,
    max_bytes: usize,
    spilled: &SpillResult,
) -> String {
    let budget = max_bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES);
    let marker = format_spill_footer(spilled);
    if marker.chars().count() > max_chars || json_string_encoded_len(&marker) > budget {
        return compact_footer(spilled, max_chars, budget);
    }
    let attached =
        attach_spill_footer_within_char_and_byte_budget(text, max_chars, max_bytes, spilled);
    if json_string_encoded_len(&attached) <= budget {
        return attached;
    }
    fit_wire_tail(&attached, budget)
        .unwrap_or_else(|| slice_prefix_for_json_budget(&attached, budget).to_owned())
}

pub fn pack_spilled_output(
    max_chars: usize,
    max_bytes: usize,
    spilled: &SpillResult,
    mut render: impl FnMut(usize, usize) -> String,
) -> String {
    let footer = format_spill_footer(spilled);
    let chars = max_chars.saturating_sub(footer.chars().count());
    let json_budget = max_bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES);
    let bytes = json_budget.saturating_sub(json_string_encoded_len(&footer));
    if chars == 0 || bytes == 0 {
        return compact_footer(spilled, max_chars, json_budget);
    }
    let mut raw = bytes;
    for _ in 0..3 {
        let body = render(chars, raw);
        let body = body.trim_end_matches('\n');
        let fitted = slice_prefix_for_json_budget(body, bytes + 2);
        if fitted.len() == body.len() {
            return attach_spill_footer_within_char_and_byte_budget(
                body, max_chars, max_bytes, spilled,
            );
        }
        raw = fitted.len();
    }
    let body = render(chars, bytes / 6);
    attach_spill_within_wire_budget(&body, max_chars, max_bytes, spilled)
}

fn trim_prefix_to_budget(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    let mut trimmed = slice_within_char_and_byte_budget(text, max_chars, max_bytes);
    if trimmed.len() == text.len() {
        return trimmed;
    }
    if let Some(last_nl) = trimmed.rfind('\n')
        && last_nl.saturating_mul(10) > trimmed.len().saturating_mul(6)
    {
        trimmed = &trimmed[..last_nl];
    }
    trimmed
}

/// Attaches the spill footer to `inline_text` while guaranteeing total Unicode scalar count
/// stays `<= max_chars` and UTF-8 bytes stay `<= max_bytes`.
///
/// When `inline_text` must be trimmed to fit the footer and carries a trailing `[truncated...]`
/// summary line, that summary line is preserved (trimming only the preceding body) whenever the
/// summary line and footer fit within both budgets.
pub fn attach_spill_footer_within_char_and_byte_budget(
    inline_text: &str,
    max_chars: usize,
    max_bytes: usize,
    res: &SpillResult,
) -> String {
    if max_chars == 0 || max_bytes == 0 {
        return String::new();
    }
    let footer = format_spill_footer(res);
    let marker = footer.trim_start_matches('\n');
    let marker_chars = marker.chars().count();
    let marker_bytes = marker.len();
    let body = inline_text.trim_end_matches('\n');
    if body.is_empty() {
        return slice_within_char_and_byte_budget(marker, max_chars, max_bytes).to_string();
    }
    let body_bytes = body.len();
    let body_chars = if max_chars == usize::MAX {
        0
    } else {
        body.chars().count()
    };
    if body_bytes.saturating_add(1).saturating_add(marker_bytes) <= max_bytes
        && (max_chars == usize::MAX
            || body_chars.saturating_add(1).saturating_add(marker_chars) <= max_chars)
    {
        return format!("{body}\n{marker}");
    }
    if max_bytes <= marker_bytes.saturating_add(1) || max_chars <= marker_chars.saturating_add(1) {
        return slice_within_char_and_byte_budget(marker, max_chars, max_bytes).to_string();
    }

    let avail_bytes = max_bytes - marker_bytes - 1;
    let avail_chars = if max_chars == usize::MAX {
        usize::MAX
    } else {
        max_chars - marker_chars - 1
    };

    if let Some((prefix, trunc_line)) = split_truncation_tail(body) {
        let tail_bytes = trunc_line.len();
        let tail_chars = if avail_chars == usize::MAX {
            0
        } else {
            trunc_line.chars().count()
        };
        if tail_bytes <= avail_bytes && (avail_chars == usize::MAX || tail_chars <= avail_chars) {
            if !prefix.is_empty()
                && avail_bytes > tail_bytes.saturating_add(1)
                && (avail_chars == usize::MAX || avail_chars > tail_chars.saturating_add(1))
            {
                let prefix_max_bytes = avail_bytes - tail_bytes - 1;
                let prefix_max_chars = if avail_chars == usize::MAX {
                    usize::MAX
                } else {
                    avail_chars - tail_chars - 1
                };
                let trimmed_prefix =
                    trim_prefix_to_budget(prefix, prefix_max_chars, prefix_max_bytes);
                if !trimmed_prefix.is_empty() {
                    return format!("{trimmed_prefix}\n{trunc_line}\n{marker}");
                }
            }
            return format!("{trunc_line}\n{marker}");
        }
    }

    let trimmed = trim_prefix_to_budget(body, avail_chars, avail_bytes);
    if trimmed.is_empty() {
        slice_within_char_and_byte_budget(marker, max_chars, max_bytes).to_string()
    } else {
        format!("{trimmed}\n{marker}")
    }
}

/// Attaches the spill footer to `inline_text` while guaranteeing total UTF-8 bytes stay `<= max_bytes`.
pub fn attach_spill_footer_within_budget(
    inline_text: &str,
    max_bytes: usize,
    res: &SpillResult,
) -> String {
    attach_spill_footer_within_char_and_byte_budget(inline_text, usize::MAX, max_bytes, res)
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
        assert!(attached.contains("read_slices by line range]"));

        // Even when `inline_text` already nears `max_bytes`, the footer must still fit cleanly.
        let near_cap = "line\n".repeat(98);
        let tight = attach_spill_footer_within_budget(&near_cap, 500, &spilled);
        assert!(tight.len() <= 500, "tight len {}", tight.len());
        assert!(tight.contains("[full output spilled ("), "{tight}");

        // Clear manager entries by deleting via helper.
        remove_spill_dir_all(base.parent().expect("data parent"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wire_clamp_preserves_metadata_after_escaping() {
        let spilled = SpillResult {
            path: PathBuf::from(r"C:\数据\results\read_slices.txt"),
            bytes: 9000,
            lines: 400,
        };
        for summary in [
            "[src.rs truncated at L8/400] [resume slice: src.rs]",
            "... [truncated: showed 8 of 45]",
            "... (+25 more; use filter)",
        ] {
            let text = format!(
                "{}{summary}{}",
                "\"\\\n\x01中文\n".repeat(500),
                format_spill_footer(&spilled)
            );
            let out =
                crate::budget::clamp_tool_output_to_wire_bytes(crate::ToolOutput::ok(text), 700);
            assert!(
                out.text.contains(summary) && out.text.ends_with(&format_spill_footer(&spilled)),
                "{}",
                out.text
            );
            assert!(!exceeds_wire_budget(&out.text, 700));
        }
    }

    #[test]
    fn attach_spill_footer_enforces_char_and_byte_budget_and_preserves_truncated_summary() {
        let spilled = SpillResult {
            path: PathBuf::from("/tmp/agyrs/results/batch_search-0001.txt"),
            bytes: 12_345,
            lines: 200,
        };
        let trunc_line = "... [truncated: showed 8 of 45 matches across 8 of 45 files]";
        let body = format!(
            "{}{trunc_line}\n... [tip: for broad scans, use output_mode: \"summary\"]",
            "src/item.rs\n  1: 中文测试行🚀 payload\n".repeat(12)
        );

        let char_cap = 260;
        let byte_cap = 2_000;
        let out =
            attach_spill_footer_within_char_and_byte_budget(&body, char_cap, byte_cap, &spilled);
        assert!(
            out.chars().count() <= char_cap && out.len() <= byte_cap,
            "exceeded budget: chars={} bytes={}\n{out}",
            out.chars().count(),
            out.len()
        );
        assert!(
            out.contains(trunc_line),
            "expected preserved truncation summary line:\n{out}"
        );
        assert!(
            out.contains("[full output spilled (12345 B, 200 lines):"),
            "expected spill footer:\n{out}"
        );

        // Byte-only helper also preserves trailing `[truncated: ...]` summary line when trimming.
        let byte_tight_body = format!(
            "{}{trunc_line}",
            "src/line.rs\n  1: match_value\n".repeat(15)
        );
        let byte_out = attach_spill_footer_within_budget(&byte_tight_body, 280, &spilled);
        assert!(byte_out.len() <= 280, "byte_out len={}", byte_out.len());
        assert!(byte_out.contains(trunc_line), "{byte_out}");
        assert!(byte_out.contains("[full output spilled ("), "{byte_out}");

        // Tighter than marker + trunc_line still obeys both caps without panicking.
        let tiny = attach_spill_footer_within_char_and_byte_budget(&body, 40, 40, &spilled);
        assert!(tiny.chars().count() <= 40 && tiny.len() <= 40, "{tiny}");
    }
}
