//! Phase 1 in-memory batch planning (delete, hunk writes, create/overwrite) and CAS snapshots.

use crate::commit::fs_ops::{
    DirCaseCache, format_capped_read_error, normalize_path_key, read_file_for_plan,
    read_overwrite_original,
};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::LockConflicts;
use crate::plan::diagnostics::{compute_line_starts, get_content_line_count};
use crate::plan::eol_splice::apply_spans_lossless_bytes;
use crate::plan::hunk_plan::{count_lines, plan_hunks_for_content};
use crate::plan::matcher::get_line_info;
use crate::plan::rename_plan::plan_rename_batch;
use crate::types::{
    CasMetadata, DiskSnapshot, InsertMode, MAX_EDIT_FILE_BYTES, MatchSpan, MergedEditEntry, PlanOp,
    PlannedWrite, SymbolEditKind,
};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, Utf16BomKind, decode_text_buffer_with_gb_fallback,
    detect_bomless_utf16_sample, detect_utf16_bom, encode_text_buffer, encode_text_buffer_strict,
    normalize_crlf_cow,
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(crate) fn cas_meta_from_fs(meta: &Metadata) -> CasMetadata {
    // Metadata-only callers have no handle-bound stamp and must compare bytes.
    CasMetadata::from_fs(meta, Default::default())
}

pub(crate) fn check_max_edit_file_size(rel_path: &str, len: u64) -> Result<(), String> {
    if len > MAX_EDIT_FILE_BYTES {
        Err(format!(
            "{rel_path}: File exceeds maximum size ({len} bytes > {MAX_EDIT_FILE_BYTES} bytes)"
        ))
    } else {
        Ok(())
    }
}

pub(crate) struct PlannedTextHunks {
    pub(crate) raw_bytes: Vec<u8>,
    pub(crate) meta: CasMetadata,
    pub(crate) new_bytes: Vec<u8>,
    pub(crate) is_no_op: bool,
    pub(crate) applied_matches: usize,
    pub(crate) line_delta: isize,
    pub(crate) match_notes: Vec<String>,
    pub(crate) normalized_original: String,
    pub(crate) new_normalized: String,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HunkOptions<'a> {
    pub(crate) strict_rev: bool,
    pub(crate) analyzer: Option<&'a dyn agyrs_core::AstAnalyzer>,
    pub(crate) cancel: Option<&'a CancellationToken>,
}

impl<'a> HunkOptions<'a> {
    fn symbol_analyzer(
        self,
        path: &Path,
        unsupported: &str,
    ) -> Result<&'a dyn agyrs_core::AstAnalyzer, String> {
        if let Some(analyzer) = self.analyzer {
            if analyzer.is_supported_path(path) {
                return Ok(analyzer);
            }
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, path) {
                return Err(agyrs_core::lang::grammar_unavailable(name));
            }
        }
        Err(unsupported.into())
    }
}

fn scoped_hunks<'a>(
    path: &Path,
    source: &str,
    item: &'a MergedEditEntry,
    options: HunkOptions<'_>,
) -> Result<std::borrow::Cow<'a, [crate::EditHunk]>, Vec<String>> {
    if item.hunks.iter().all(|h| h.symbol.is_none()) {
        return Ok(std::borrow::Cow::Borrowed(&item.hunks));
    }
    let rev_error = |msg: String| {
        vec![format!(
            "{}: {msg} [rev:{}]",
            item.rel_path,
            agyrs_core::rev::content_rev(source)
        )]
    };
    let analyzer = options
        .symbol_analyzer(path, "symbol scope is unsupported for this file")
        .map_err(rev_error)?;
    let symbols = analyzer.extract_symbols_from_str(path, source);
    let mut ranges = std::collections::HashMap::new();
    let mut hunks = item.hunks.clone();
    for h in &mut hunks {
        if let Some(name) = h.symbol.as_deref() {
            if h.start_line.is_some() || h.end_line.is_some() {
                return Err(rev_error(
                    "'symbol' cannot be combined with line filters".into(),
                ));
            }
            let (start, end) = if let Some(range) = ranges.get(name) {
                *range
            } else {
                let range = analyzer
                    .resolve_symbol_range(name, &symbols, path, source)
                    .map_err(rev_error)?;
                ranges.insert(name.to_owned(), range);
                range
            };
            h.start_line = Some(start);
            h.end_line = Some(end);
        }
    }
    Ok(std::borrow::Cow::Owned(hunks))
}

fn resolve_symbol_spans(
    src_path: &Path,
    normalized_original: &str,
    item: &MergedEditEntry,
    options: HunkOptions<'_>,
) -> Result<Vec<(MatchSpan, String)>, Vec<String>> {
    let rev_error = |msg: String| {
        vec![format!(
            "{}: {msg} [rev:{}]",
            item.rel_path,
            agyrs_core::rev::content_rev(normalized_original)
        )]
    };
    let analyzer = options
        .symbol_analyzer(src_path, "symbol operations are unsupported for this file")
        .map_err(rev_error)?;
    if item.symbol_ops.len() > crate::MAX_EDITS_PER_CALL {
        return Err(rev_error(format!(
            "at most {} symbol edits per file",
            crate::MAX_EDITS_PER_CALL
        )));
    }
    let symbols = analyzer.extract_symbols_from_str(src_path, normalized_original);
    let line_starts = compute_line_starts(normalized_original);
    let line_count = get_content_line_count(normalized_original, &line_starts);

    struct ResolvedOp {
        start_line: usize,
        end_line: usize,
        kind: SymbolEditKind,
        symbol: String,
    }

    let mut resolved_ops = Vec::with_capacity(item.symbol_ops.len());
    let mut spans = Vec::with_capacity(item.symbol_ops.len());

    for (idx, op) in item.symbol_ops.iter().enumerate() {
        let (start_line, end_line) = analyzer
            .resolve_symbol_range(&op.symbol, &symbols, src_path, normalized_original)
            .map_err(&rev_error)?;
        if start_line == 0 || end_line < start_line || end_line > line_count {
            return Err(rev_error(format!(
                "resolved symbol '{}' range L{start_line}-L{end_line} is out of bounds for {line_count}-line file",
                op.symbol
            )));
        }

        let norm_rep = normalize_crlf_cow(&op.replacement);
        let (span_start, span_end, span_rep, note) = match op.kind {
            SymbolEditKind::Replace => {
                let start_info = get_line_info(normalized_original, &line_starts, start_line);
                let end_info = get_line_info(normalized_original, &line_starts, end_line);
                let (s, e, r) = if norm_rep.is_empty() {
                    if end_info.full_end > end_info.text_end {
                        (start_info.start, end_info.full_end, String::new())
                    } else if start_line > 1 {
                        (start_info.start - 1, end_info.text_end, String::new())
                    } else {
                        (start_info.start, end_info.text_end, String::new())
                    }
                } else {
                    let e = if norm_rep.ends_with('\n') && end_info.full_end > end_info.text_end {
                        end_info.full_end
                    } else {
                        end_info.text_end
                    };
                    (start_info.start, e, norm_rep.into_owned())
                };
                let action = if r.is_empty() {
                    "delete-symbol"
                } else {
                    "replace-symbol"
                };
                (s, e, r, action.to_owned())
            }
            SymbolEditKind::Insert(InsertMode::Before) => {
                let start_info = get_line_info(normalized_original, &line_starts, start_line);
                let r = if norm_rep.is_empty() {
                    String::new()
                } else if norm_rep.ends_with('\n') {
                    norm_rep.into_owned()
                } else {
                    format!("{norm_rep}\n")
                };
                (
                    start_info.start,
                    start_info.start,
                    r,
                    "insert-symbol-before".to_string(),
                )
            }
            SymbolEditKind::Insert(InsertMode::After) => {
                let end_info = get_line_info(normalized_original, &line_starts, end_line);
                let (pos, r) = if norm_rep.is_empty() {
                    (end_info.full_end, String::new())
                } else if end_info.full_end > end_info.text_end {
                    let r = if norm_rep.ends_with('\n') {
                        norm_rep.into_owned()
                    } else {
                        format!("{norm_rep}\n")
                    };
                    (end_info.full_end, r)
                } else {
                    let body = norm_rep.strip_suffix('\n').unwrap_or(norm_rep.as_ref());
                    (end_info.text_end, format!("\n{body}"))
                };
                (pos, pos, r, "insert-symbol-after".to_string())
            }
        };

        resolved_ops.push(ResolvedOp {
            start_line,
            end_line,
            kind: op.kind,
            symbol: op.symbol.clone(),
        });
        spans.push((
            MatchSpan {
                start: span_start,
                end: span_end,
                replacement: span_rep,
                hunk_index: item.hunks.len() + idx,
            },
            note,
        ));
    }

    for a in 0..resolved_ops.len() {
        for b in (a + 1)..resolved_ops.len() {
            let ra = &resolved_ops[a];
            let rb = &resolved_ops[b];
            let involves_replace =
                ra.kind == SymbolEditKind::Replace || rb.kind == SymbolEditKind::Replace;
            if involves_replace && ra.start_line <= rb.end_line && rb.start_line <= ra.end_line {
                return Err(rev_error(format!(
                    "symbol operations '{}' (L{}-L{}) and '{}' (L{}-L{}) overlap",
                    ra.symbol, ra.start_line, ra.end_line, rb.symbol, rb.start_line, rb.end_line
                )));
            }
        }
    }

    Ok(spans)
}

pub(crate) fn read_and_plan_text_hunks(
    src_path: &Path,
    item: &MergedEditEntry,
    is_rename: bool,
    options: HunkOptions<'_>,
    conflicts: &LockConflicts,
) -> Result<PlannedTextHunks, Vec<String>> {
    let (raw_bytes, meta) = read_file_for_plan(src_path, options.cancel).map_err(|err| {
        vec![format_capped_read_error(
            &item.rel_path,
            src_path,
            "target path is a directory",
            "File",
            err,
            conflicts,
        )]
    })?;
    reject_if_hardlinked(src_path, true, &item.rel_path, "modify").map_err(|e| vec![e])?;

    let decoded = match decode_text_buffer_with_gb_fallback(
        &raw_bytes,
        &item.rel_path,
        RequestedEncoding::Auto,
        true,
    ) {
        Ok(d) => d,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("not valid UTF-8") {
                let detail = if is_rename {
                    "hunk edits would corrupt non-UTF-8/GB18030 bytes"
                } else {
                    "hunk edits would corrupt non-UTF-8/GB18030 bytes; convert to UTF-8 first or rewrite the whole file with create + overwrite: true"
                };
                return Err(vec![format!(
                    "{}: file is not valid UTF-8 or GB18030 ({detail}; {msg})",
                    item.rel_path
                )]);
            }
            return Err(vec![format!("{}: {msg}", item.rel_path)]);
        }
    };

    let (raw_for_splice, normalized_original) = if !decoded.raw_content.as_bytes().contains(&b'\r')
    {
        (None, decoded.raw_content)
    } else {
        let norm = decoded.raw_content.replace("\r\n", "\n");
        (Some(decoded.raw_content), norm)
    };
    let stale = item.expected_rev.as_deref().and_then(|expected| {
        let actual = agyrs_core::rev::content_rev(&normalized_original);
        (actual != expected).then_some((expected, actual))
    });
    if (options.strict_rev
        || !item.ast_ops.is_empty()
        || item.hunks.iter().any(|h| h.config_path.is_some()))
        && let Some((expected, actual)) = stale
    {
        let (target_cow, near) =
            item.hunks
                .first()
                .map_or((std::borrow::Cow::Borrowed(""), Some(1)), |first| {
                    let near = first
                        .patch_anchor
                        .as_ref()
                        .and_then(|anchor| anchor.old_start)
                        .or(first.start_line);
                    let target = if first.regex {
                        std::borrow::Cow::Borrowed("")
                    } else {
                        agyrs_core::encoding::normalize_crlf_cow(&first.target)
                    };
                    (target, near)
                });
        let snippet =
            crate::plan::closest_region::revision_context(&normalized_original, &target_cow, near);
        return Err(vec![format!(
            "{}: 'expected_rev' mismatch under strict_rev: true; expected {expected} [rev:{actual}]\n{snippet}",
            item.rel_path
        )]);
    }
    let symbol_spans = if item.symbol_ops.is_empty() {
        Vec::new()
    } else {
        if stale.is_some() {
            check_whole_file_rev(item, Some(&normalized_original)).map_err(|err| vec![err])?;
        }
        resolve_symbol_spans(src_path, &normalized_original, item, options)?
    };
    let hunks = scoped_hunks(src_path, &normalized_original, item, options)?;
    let ast_spans =
        super::structural::resolve_ast_spans(src_path, &normalized_original, item, options)
            .map_err(|message| {
                vec![format!(
                    "{}: {message} [rev:{}]",
                    item.rel_path,
                    agyrs_core::rev::content_rev(&normalized_original)
                )]
            })?;
    let mut planned = plan_hunks_for_content(
        &normalized_original,
        &hunks,
        (src_path, &item.rel_path),
        stale.as_ref().map(|(_, rev)| rev.as_str()),
        options.strict_rev,
        symbol_spans,
        ast_spans,
    );
    if let Some((old, current)) = &stale {
        planned
            .match_notes
            .push(format!("rebased: {old} -> {current}"));
    }
    if !planned.errors.is_empty() {
        if stale.is_none() {
            let rev = agyrs_core::rev::content_rev(&normalized_original);
            for err in &mut planned.errors {
                err.insert_str(
                    err.find('\n').unwrap_or(err.len()),
                    &format!(" [rev:{rev}]"),
                );
            }
        }
        return Err(planned.errors);
    }

    let normalized_unchanged = planned.new_normalized == normalized_original;
    let (new_bytes, is_no_op) = if !normalized_unchanged {
        let raw_text_ref = raw_for_splice
            .as_deref()
            .unwrap_or(normalized_original.as_str());
        let encoded = apply_spans_lossless_bytes(
            &raw_bytes,
            raw_text_ref,
            &normalized_original,
            &planned.spans,
            decoded.encoding,
            decoded.has_bom,
            &item.rel_path,
        )
        .map_err(|err| vec![err])?;
        if !item.ast_ops.is_empty() {
            check_max_edit_file_size(&item.rel_path, encoded.len() as u64)
                .map_err(|err| vec![err])?;
        }
        let unchanged = encoded == raw_bytes;
        (encoded, unchanged)
    } else {
        (raw_bytes.clone(), true)
    };

    let line_delta = if normalized_unchanged {
        0
    } else {
        count_lines(&planned.new_normalized) as isize - count_lines(&normalized_original) as isize
    };

    Ok(PlannedTextHunks {
        raw_bytes,
        meta,
        new_bytes,
        is_no_op,
        applied_matches: planned.applied_matches,
        line_delta,
        match_notes: planned.match_notes,
        normalized_original,
        new_normalized: planned.new_normalized,
    })
}

pub(crate) fn build_write_plan_from_hunks(
    write_target_path: PathBuf,
    item: &MergedEditEntry,
    planned: PlannedTextHunks,
) -> PlannedWrite {
    let mut plan = item.new_plan(PlanOp::Write { created: false }, write_target_path);
    let cas_meta = item.ast_ops.is_empty().then_some(planned.meta);
    plan.source = DiskSnapshot::regular(planned.raw_bytes, cas_meta);
    plan.new_bytes = planned.new_bytes;
    plan.hunk_count = planned.applied_matches;
    plan.line_delta = planned.line_delta;
    plan.is_no_op = planned.is_no_op;
    plan.match_notes = planned.match_notes;
    plan.diff_old_text = Some(planned.normalized_original);
    plan.diff_new_text = Some(planned.new_normalized);
    plan
}

pub(crate) fn decode_optional_diff_text(raw: &[u8], path_label: &str) -> Option<String> {
    decode_text_buffer_with_gb_fallback(raw, path_label, RequestedEncoding::Auto, true)
        .ok()
        .map(|d| d.raw_content)
}

/// A whole-file operation has no text anchor to rebase, so require the exact snapshot.
pub(crate) fn check_whole_file_rev(
    item: &MergedEditEntry,
    text: Option<&str>,
) -> Result<(), String> {
    let Some(expected) = &item.expected_rev else {
        return Ok(());
    };
    let source = text.ok_or_else(|| {
        format!(
            "{}: 'expected_rev' requires an existing regular text file",
            item.rel_path
        )
    })?;
    let normalized = agyrs_core::encoding::normalize_crlf_cow(source);
    let actual = agyrs_core::rev::content_rev(&normalized);
    if &actual != expected {
        let snippet = crate::plan::closest_region::revision_context(&normalized, "", Some(1));
        return Err(format!(
            "{}: 'expected_rev' mismatch; expected {expected} [rev:{actual}]\n{snippet}",
            item.rel_path
        ));
    }
    Ok(())
}

pub(crate) fn plan_delete_entry(
    item: &MergedEditEntry,
    plans: &mut Vec<PlannedWrite>,
    confirmed_vacated_keys: &mut HashSet<String>,
    errors: &mut Vec<String>,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
    cancel: Option<&CancellationToken>,
) {
    let actual_path = dir_cache
        .resolve_actual_disk_path(&item.write_target_path)
        .unwrap_or_else(|| item.write_target_path.clone());
    let lst = match fs::symlink_metadata(&actual_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            errors.push(format!(
                "{}: file does not exist (cannot delete)",
                item.rel_path
            ));
            return;
        }
        Err(err) => {
            errors.push(format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(&actual_path, &err)
            ));
            return;
        }
    };
    if lst.is_dir() {
        errors.push(format!("{}: refusing to delete a directory", item.rel_path));
        return;
    }

    if lst.file_type().is_symlink() {
        if let Err(error) = check_whole_file_rev(item, None) {
            errors.push(error);
            return;
        }
        let link_target = match fs::read_link(&actual_path) {
            Ok(t) => t,
            Err(err) => {
                errors.push(format!(
                    "{}: {}",
                    item.rel_path,
                    conflicts.format(&actual_path, &err)
                ));
                return;
            }
        };
        confirmed_vacated_keys.insert(normalize_path_key(&actual_path));
        let mut plan = item.new_plan(PlanOp::Delete, actual_path);
        plan.source = DiskSnapshot::symlink(link_target);
        plans.push(plan);
        return;
    }

    if let Err(err) = check_max_edit_file_size(&item.rel_path, lst.len()) {
        errors.push(err);
        return;
    }
    let (orig_buf, read_meta) = match read_file_for_plan(&actual_path, cancel) {
        Ok(pair) => pair,
        Err(err) => {
            errors.push(format_capped_read_error(
                &item.rel_path,
                &actual_path,
                "refusing to delete a directory",
                "File",
                err,
                conflicts,
            ));
            return;
        }
    };
    let orig_text = decode_optional_diff_text(&orig_buf, &item.rel_path);
    if let Err(error) = check_whole_file_rev(item, orig_text.as_deref()) {
        errors.push(error);
        return;
    }
    let old_lines = orig_text.as_deref().map_or(0, count_lines) as isize;
    confirmed_vacated_keys.insert(normalize_path_key(&actual_path));

    let mut plan = item.new_plan(PlanOp::Delete, actual_path);
    plan.source = DiskSnapshot::regular(orig_buf, Some(read_meta));
    plan.line_delta = -old_lines;
    plan.diff_old_text = orig_text;
    plans.push(plan);
}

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

    plan.new_bytes = new_bytes;
    plan.hunk_count = 1;
    plan.replace_symlink_entry = true;
    plan.diff_old_text = orig_decoded.map(|d| d.raw_content);
    plan.diff_new_text = Some(create_body.to_string());
    plans.push(plan);
}

pub(crate) fn plan_batch_entries(
    all_entries: &[MergedEditEntry],
    options: HunkOptions<'_>,
    conflicts: &LockConflicts,
) -> (Vec<PlannedWrite>, Vec<String>) {
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    let mut confirmed_vacated_keys = HashSet::new();

    let (mut deletes, mut renames, mut hunks, mut creates) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for item in all_entries {
        if item.delete {
            deletes.push(item);
        } else if item.create.is_some() {
            creates.push(item);
        } else if item.rename_target_path.is_some() && item.rename_to_abs.is_some() {
            renames.push(item);
        } else {
            hunks.push(item);
        }
    }

    let dir_cache = DirCaseCache::default();
    for item in deletes {
        plan_delete_entry(
            item,
            &mut plans,
            &mut confirmed_vacated_keys,
            &mut errors,
            conflicts,
            &dir_cache,
            options.cancel,
        );
    }
    if !renames.is_empty() {
        plan_rename_batch(
            &renames,
            &mut plans,
            &mut confirmed_vacated_keys,
            &mut errors,
            options,
            conflicts,
            &dir_cache,
        );
    }
    let plan_hunk = |item: &&MergedEditEntry| {
        read_and_plan_text_hunks(&item.write_target_path, item, false, options, conflicts).map(
            |planned| build_write_plan_from_hunks(item.write_target_path.clone(), item, planned),
        )
    };
    let planned_hunks: Vec<Result<PlannedWrite, Vec<String>>> = if hunks.len() >= 2 {
        hunks.par_iter().map(plan_hunk).collect()
    } else {
        hunks.iter().map(plan_hunk).collect()
    };
    for outcome in planned_hunks {
        match outcome {
            Ok(plan) => plans.push(plan),
            Err(errs) => errors.extend(errs),
        }
    }

    let plan_create = |item: &&MergedEditEntry| {
        let mut p = Vec::with_capacity(1);
        let mut e = Vec::new();
        plan_create_entry(
            item,
            &mut p,
            &confirmed_vacated_keys,
            &mut e,
            conflicts,
            &dir_cache,
            options.cancel,
        );
        (p, e)
    };
    let planned_creates: Vec<(Vec<PlannedWrite>, Vec<String>)> = if creates.len() >= 2 {
        creates.par_iter().map(plan_create).collect()
    } else {
        creates.iter().map(plan_create).collect()
    };
    for (p, e) in planned_creates {
        plans.extend(p);
        errors.extend(e);
    }

    (plans, errors)
}
