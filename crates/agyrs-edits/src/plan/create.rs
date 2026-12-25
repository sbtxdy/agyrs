//! Planning whole-file create and overwrite edits, including safe shrink checks.

use crate::commit::fs_ops::{DirCaseCache, normalize_path_key, read_overwrite_original};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::LockConflicts;
use crate::plan::hunk_plan::count_lines;
use crate::plan::planner::{check_max_edit_file_size, check_whole_file_rev};
use crate::types::{DiskSnapshot, MergedEditEntry, PlanOp, PlannedWrite};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, Utf16BomKind, decode_text_buffer_with_gb_fallback,
    detect_bomless_utf16_sample, detect_utf16_bom, encode_text_buffer, encode_text_buffer_strict,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use tokio_util::sync::CancellationToken;

fn has_vacated_ancestor(path: &Path, confirmed_vacated_keys: &HashSet<String>) -> bool {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if confirmed_vacated_keys.contains(&normalize_path_key(dir)) {
            return true;
        }
        cur = dir.parent();
    }
    false
}

fn inspect_existing_create_target(
    item: &MergedEditEntry,
    confirmed_vacated_keys: &HashSet<String>,
    conflicts: &LockConflicts,
    cancel: Option<&CancellationToken>,
) -> Result<DiskSnapshot, String> {
    let lst = match fs::symlink_metadata(&item.write_target_path) {
        Ok(m) => m,
        Err(err)
            if err.kind() == io::ErrorKind::NotFound
                || (err.kind() == io::ErrorKind::NotADirectory
                    && has_vacated_ancestor(&item.write_target_path, confirmed_vacated_keys)) =>
        {
            return Ok(DiskSnapshot::Absent);
        }
        Err(err) => {
            return Err(format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(&item.write_target_path, &err)
            ));
        }
    };

    if lst.file_type().is_symlink() {
        let mut is_dangling = false;
        match fs::metadata(&item.write_target_path) {
            Ok(st) if st.is_dir() => {
                return Err(format!("{}: target path is a directory", item.rel_path));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => is_dangling = true,
            Err(err) => {
                return Err(format!(
                    "{}: {}",
                    item.rel_path,
                    conflicts.format(&item.write_target_path, &err)
                ));
            }
        }
        if !item.overwrite {
            let kind = if is_dangling {
                "dangling symlink"
            } else {
                "symlink"
            };
            return Err(format!(
                "{}: {kind} already exists (set overwrite: true to replace it)",
                item.rel_path
            ));
        }
        let target = fs::read_link(&item.write_target_path).map_err(|e| {
            format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(&item.write_target_path, &e)
            )
        })?;
        return Ok(DiskSnapshot::symlink(target));
    }

    if lst.is_dir() {
        return Err(format!("{}: target path is a directory", item.rel_path));
    }
    if !item.overwrite {
        return Err(format!(
            "{}: file already exists (set overwrite: true to replace it)",
            item.rel_path
        ));
    }
    reject_if_hardlinked(&item.write_target_path, false, &item.rel_path, "overwrite")?;
    let (orig_bytes, read_meta) = read_overwrite_original(
        &item.write_target_path,
        lst.len(),
        &item.rel_path,
        conflicts,
        cancel,
    )?;
    Ok(DiskSnapshot::regular(orig_bytes, Some(read_meta)))
}

const OVERWRITE_PLACEHOLDER_MIN_OLD_LINES: usize = 30;
const OVERWRITE_PLACEHOLDER_MIN_DROP_LINES: usize = 10;
const OVERWRITE_BLOCK_MIN_OLD_LINES: usize = 60;
const OVERWRITE_SHRINK_MIN_OLD_LINES: usize = 100;

fn is_truncation_placeholder_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed == "..." || trimmed == "…" {
        return true;
    }
    let body = if let Some(rest) = trimmed.strip_prefix("//") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("/*") {
        rest.strip_suffix("*/").unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix('*')
        && rest.starts_with([' ', '\t'])
    {
        rest
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("--") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("<!--") {
        rest.strip_suffix("-->").unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix(';') {
        rest
    } else {
        return false;
    }
    .trim();

    if body == "..." || body == "…" {
        return true;
    }
    if !(body.contains("...") || body.contains('…')) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    [
        "rest of",
        "existing",
        "unchanged",
        "omitted",
        "remaining",
        "same as before",
        "keep ",
        "more code",
        "other ",
        "previous",
        "truncat",
        "elided",
        "snip",
        "其余",
        "省略",
        "保持不变",
        "同上",
        "以下略",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn has_new_truncation_placeholder(old_text: &str, new_text: &str) -> bool {
    // Only advisory warnings discount occurrences already present in the original.
    let mut placeholders = HashMap::new();
    for line in new_text
        .lines()
        .map(str::trim)
        .filter(|line| is_truncation_placeholder_line(line))
    {
        *placeholders.entry(line).or_insert(0usize) += 1;
    }
    if placeholders.is_empty() {
        return false;
    }
    for line in old_text.lines().map(str::trim) {
        if let Some(count) = placeholders.get_mut(line) {
            *count = count.saturating_sub(1);
        }
    }
    placeholders.values().any(|&count| count > 0)
}

fn count_undecodable_lines(bytes: &[u8]) -> usize {
    // Match count_lines, including an unterminated last line. In UTF-16 only a full
    // LF code unit ends a line, even when a malformed surrogate prevents decoding.
    let utf16 = detect_utf16_bom(bytes).or_else(|| detect_bomless_utf16_sample(bytes, None));
    let Some(kind) = utf16 else {
        return bytes.split_inclusive(|&byte| byte == b'\n').count();
    };
    let lf = match kind {
        Utf16BomKind::Le => [b'\n', 0],
        Utf16BomKind::Be => [0, b'\n'],
    };
    let (units, _) = bytes.as_chunks::<2>();
    units.split_inclusive(|&unit| unit == lf).count()
}

fn plan_create_lines(
    old_text: Option<&str>,
    new_text: &str,
    allow_truncation: bool,
    plan: &mut PlannedWrite,
) -> Result<(), String> {
    let old_lines = match old_text {
        Some(text) => count_lines(text),
        None => plan.source.bytes().map_or(0, count_undecodable_lines),
    };
    let new_lines = count_lines(new_text);
    plan.line_delta = new_lines as isize - old_lines as isize;
    if new_lines >= old_lines {
        return Ok(());
    }
    let dropped = old_lines - new_lines;
    let large_shrink = old_lines >= OVERWRITE_BLOCK_MIN_OLD_LINES && new_lines <= old_lines / 2;
    let warn_on_placeholder = old_lines >= OVERWRITE_PLACEHOLDER_MIN_OLD_LINES
        && dropped >= OVERWRITE_PLACEHOLDER_MIN_DROP_LINES
        && new_lines.saturating_mul(5) <= old_lines.saturating_mul(4);
    if large_shrink && !allow_truncation {
        if new_text.lines().any(is_truncation_placeholder_line) {
            return Err(format!(
                "{}: overwrite would shrink {old_lines}->{new_lines} lines with a truncation placeholder. Use 'hunks' for partial changes or set 'allow_truncation: true' on this edit for an intentional overwrite.",
                plan.rel_path
            ));
        }
    } else if warn_on_placeholder
        && old_text.is_some_and(|old| has_new_truncation_placeholder(old, new_text))
    {
        plan.match_notes.push(format!(
            "warning: overwrite shrank {old_lines}->{new_lines} lines with truncation placeholder; verify no unintended truncation"
        ));
        return Ok(());
    }
    if old_lines >= OVERWRITE_SHRINK_MIN_OLD_LINES && dropped > old_lines / 2 {
        let drop_pct = (dropped * 100) / old_lines;
        plan.match_notes.push(format!(
            "warning: overwrite shrank {old_lines}->{new_lines} lines (-{drop_pct}%); verify no unintended truncation"
        ));
    }
    Ok(())
}

pub(crate) fn plan_create_entry(
    item: &MergedEditEntry,
    plans: &mut Vec<PlannedWrite>,
    confirmed_vacated_keys: &HashSet<String>,
    errors: &mut Vec<String>,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
    cancel: Option<&CancellationToken>,
) {
    let Some(create_text) = item.create.as_deref() else {
        return;
    };
    let mut write_target_path = item.write_target_path.clone();
    let mut vacated_in_batch =
        confirmed_vacated_keys.contains(&normalize_path_key(&write_target_path));
    if !vacated_in_batch
        && let Some(actual) = dir_cache.resolve_windows_short_alias_path(&write_target_path)
        && confirmed_vacated_keys.contains(&normalize_path_key(&actual))
    {
        write_target_path = actual;
        vacated_in_batch = true;
    }
    let source_snapshot = if vacated_in_batch {
        DiskSnapshot::VacatedInBatch
    } else {
        match inspect_existing_create_target(item, confirmed_vacated_keys, conflicts, cancel) {
            Ok(snap) => {
                if snap.existed()
                    && let Some(actual) =
                        dir_cache.resolve_actual_disk_path(&item.write_target_path)
                {
                    write_target_path = actual;
                }
                snap
            }
            Err(err) => {
                errors.push(err);
                return;
            }
        }
    };

    let existed = source_snapshot.existed();
    let orig_decoded = source_snapshot.bytes().and_then(|buf| {
        decode_text_buffer_with_gb_fallback(buf, &item.rel_path, RequestedEncoding::Auto, true).ok()
    });
    let old_text = orig_decoded.as_ref().map(|d| d.raw_content.as_str());
    if let Err(error) = check_whole_file_rev(item, old_text) {
        errors.push(error);
        return;
    }
    let create_body = create_text.strip_prefix('\u{FEFF}').unwrap_or(create_text);
    let mut plan = item.new_plan(PlanOp::Write { created: !existed }, write_target_path);
    plan.source = source_snapshot;
    if let Err(error) = plan_create_lines(old_text, create_body, item.allow_truncation, &mut plan) {
        errors.push(error);
        return;
    }
    let new_bytes = match orig_decoded.as_ref() {
        Some(d) => {
            match encode_text_buffer_strict(create_body, d.encoding, d.has_bom, &item.rel_path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    errors.push(format!("{}: {err}", item.rel_path));
                    return;
                }
            }
        }
        None if !existed => create_text.as_bytes().to_vec(),
        None => encode_text_buffer(create_body, DetectedEncoding::Utf8, false),
    };

    if let Err(error) = check_max_edit_file_size(&item.rel_path, new_bytes.len() as u64) {
        errors.push(error);
        return;
    }
    plan.new_bytes = new_bytes;
    plan.hunk_count = 1;
    plan.replace_symlink_entry = true;
    plan.diff_old_text = orig_decoded.map(|d| d.raw_content);
    plan.diff_new_text = Some(create_body.to_string());
    plans.push(plan);
}
