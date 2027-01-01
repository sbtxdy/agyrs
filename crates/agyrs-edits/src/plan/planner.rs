//! Phase 1 in-memory batch planning (delete, hunk writes, and CAS snapshots).

use crate::commit::fs_ops::{
    DirCaseCache, format_capped_read_error, normalize_path_key, read_file_for_plan,
};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::LockConflicts;
use crate::plan::create::plan_create_entry;
use crate::plan::diagnostics::{compute_line_starts, get_content_line_count};
use crate::plan::eol_splice::apply_spans_lossless_bytes;
use crate::plan::hunk_plan::{count_lines, plan_hunks_for_content};
use crate::plan::matcher::get_line_info;
use crate::plan::rename_plan::plan_rename_batch;
use crate::types::{
    CasMetadata, DiskSnapshot, EditFailure, InsertMode, MAX_EDIT_FILE_BYTES, MatchSpan,
    MergedEditEntry, PlanOp, PlannedWrite, SymbolEditKind,
};
use agyrs_core::encoding::{
    RequestedEncoding, decode_text_buffer_with_gb_fallback, normalize_crlf_cow,
};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{AstAnalyzer, NoiseKind, OutlineSymbol, SymbolRangeKind};
use rayon::prelude::*;
use std::cell::OnceCell;
use std::collections::HashSet;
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
    pub(crate) analyzer: Option<&'a dyn AstAnalyzer>,
    pub(crate) cancel: Option<&'a CancellationToken>,
}

/// Symbol operations, scoped hunks and ambiguity hints share one in-memory outline.
pub(crate) struct HunkSource<'a> {
    pub(super) path: &'a Path,
    pub(super) text: &'a str,
    pub(super) analyzer: Option<&'a dyn AstAnalyzer>,
    symbols: OnceCell<Vec<OutlineSymbol>>,
}

impl<'a> HunkSource<'a> {
    pub(crate) fn new(
        path: &'a Path,
        text: &'a str,
        analyzer: Option<&'a dyn AstAnalyzer>,
    ) -> Self {
        Self {
            path,
            text,
            analyzer,
            symbols: OnceCell::new(),
        }
    }

    pub(super) fn symbols(&self) -> &[OutlineSymbol] {
        self.symbols.get_or_init(|| {
            self.analyzer
                .filter(|analyzer| analyzer.is_supported_path(self.path))
                .map_or_else(Vec::new, |analyzer| {
                    analyzer.extract_symbols_from_str(self.path, self.text)
                })
        })
    }

    pub(super) fn resolve_symbol(&self, selector: &str) -> Option<(usize, usize)> {
        let analyzer = self
            .analyzer
            .filter(|analyzer| analyzer.is_supported_path(self.path))?;
        analyzer
            .resolve_symbol_range(selector, self.symbols(), self.path, self.text)
            .ok()
    }

    fn symbol_analyzer(&self, unsupported: &str) -> Result<&dyn AstAnalyzer, String> {
        if let Some(analyzer) = self.analyzer {
            if analyzer.is_supported_path(self.path) {
                return Ok(analyzer);
            }
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, self.path) {
                return Err(agyrs_core::lang::grammar_unavailable(name));
            }
        }
        Err(unsupported.into())
    }
}

fn scoped_hunks<'a>(
    source: &HunkSource<'_>,
    item: &'a MergedEditEntry,
) -> Result<std::borrow::Cow<'a, [crate::EditHunk]>, Vec<String>> {
    if item.hunks.iter().all(|h| h.symbol.is_none()) {
        return Ok(std::borrow::Cow::Borrowed(&item.hunks));
    }
    let rev_error = |msg: String| {
        vec![format!(
            "{}: {msg} [rev:{}]",
            item.rel_path,
            agyrs_core::rev::content_rev(source.text)
        )]
    };
    let analyzer = source
        .symbol_analyzer("symbol scope is unsupported for this file")
        .map_err(rev_error)?;
    let symbols = source.symbols();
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
                    .resolve_symbol_range(name, symbols, source.path, source.text)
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
    source: &HunkSource<'_>,
    item: &MergedEditEntry,
) -> Result<Vec<(MatchSpan, String)>, Vec<String>> {
    let normalized_original = source.text;
    let rev_error = |msg: String| {
        vec![format!(
            "{}: {msg} [rev:{}]",
            item.rel_path,
            agyrs_core::rev::content_rev(normalized_original)
        )]
    };
    let analyzer = source
        .symbol_analyzer("symbol operations are unsupported for this file")
        .map_err(rev_error)?;
    if item.symbol_ops.len() > crate::MAX_EDITS_PER_CALL {
        return Err(rev_error(format!(
            "at most {} symbol edits per file",
            crate::MAX_EDITS_PER_CALL
        )));
    }
    let symbols = source.symbols();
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
        let range_kind = match op.kind {
            SymbolEditKind::Insert(InsertMode::Before) => SymbolRangeKind::InsertBefore,
            SymbolEditKind::Insert(InsertMode::After) => SymbolRangeKind::InsertAfter,
            SymbolEditKind::Replace
                if op.replacement.trim().is_empty()
                    || (matches!(
                        detect_file_lang(source.path),
                        Some(FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript)
                    ) && replacement_is_comments_only(
                        analyzer,
                        source.path,
                        &op.replacement,
                    )) =>
            {
                SymbolRangeKind::Delete
            }
            _ => SymbolRangeKind::Declaration,
        };
        let (start_line, end_line) = analyzer
            .resolve_symbol_edit_range(&op.symbol, symbols, source.path, source.text, range_kind)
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

fn replacement_is_comments_only(
    analyzer: &dyn AstAnalyzer,
    path: &Path,
    replacement: &str,
) -> bool {
    let mut comments: Vec<_> = analyzer
        .extract_noise_spans(path, replacement)
        .into_iter()
        .filter(|span| span.kind == NoiseKind::Comment)
        .collect();
    if comments.is_empty() {
        return false;
    }
    comments.sort_unstable_by_key(|span| (span.line, span.start_byte));

    let mut comments = comments.into_iter().peekable();
    for (line_index, line) in replacement.lines().enumerate() {
        let line_number = line_index + 1;
        let mut cursor = 0;
        while comments.peek().is_some_and(|span| span.line == line_number) {
            let span = comments.next().expect("peeked comment span");
            let Some(uncommented) = line.get(cursor..span.start_byte) else {
                return false;
            };
            if !uncommented.trim().is_empty() {
                return false;
            }
            cursor = span.end_byte;
        }
        let Some(uncommented) = line.get(cursor..) else {
            return false;
        };
        if !uncommented.trim().is_empty() {
            return false;
        }
    }
    comments.next().is_none()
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
        && let Some((expected, actual)) = stale.as_ref()
    {
        let policy = if options.strict_rev {
            "under strict_rev: true"
        } else if !item.ast_ops.is_empty() {
            "for 'ast' (requires an exact revision)"
        } else {
            "for 'config_path' (requires an exact revision)"
        };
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
            "{}: 'expected_rev' mismatch {policy}. Expected {expected} [rev:{actual}]\n{snippet}",
            item.rel_path
        )]);
    }
    let source = HunkSource::new(src_path, &normalized_original, options.analyzer);
    let symbol_spans = if item.symbol_ops.is_empty() {
        Vec::new()
    } else {
        if stale.is_some() {
            check_whole_file_rev(item, Some(&normalized_original)).map_err(|err| vec![err])?;
        }
        resolve_symbol_spans(&source, item)?
    };
    let hunks = scoped_hunks(&source, item)?;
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
        &source,
        &hunks,
        &item.rel_path,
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
        // Rollback must be able to read the committed bytes back under the same cap.
        check_max_edit_file_size(&item.rel_path, encoded.len() as u64).map_err(|err| vec![err])?;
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

#[cfg(test)]
pub(crate) fn plan_batch_entries(
    all_entries: &[MergedEditEntry],
    options: HunkOptions<'_>,
    conflicts: &LockConflicts,
) -> (Vec<PlannedWrite>, Vec<String>) {
    let (plans, failures) = plan_batch_entries_indexed(all_entries, options, conflicts);
    (plans, failures.into_iter().map(|f| f.message).collect())
}

pub(crate) fn plan_batch_entries_indexed(
    all_entries: &[MergedEditEntry],
    options: HunkOptions<'_>,
    conflicts: &LockConflicts,
) -> (Vec<PlannedWrite>, Vec<EditFailure>) {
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
        let mut delete_errors = Vec::new();
        plan_delete_entry(
            item,
            &mut plans,
            &mut confirmed_vacated_keys,
            &mut delete_errors,
            conflicts,
            &dir_cache,
            options.cancel,
        );
        errors.extend(
            delete_errors
                .into_iter()
                .map(|err| EditFailure::for_entry(item, err)),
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
        read_and_plan_text_hunks(&item.write_target_path, item, false, options, conflicts)
            .map(|planned| {
                build_write_plan_from_hunks(item.write_target_path.clone(), item, planned)
            })
            .map_err(|errs| {
                errs.into_iter()
                    .map(|err| EditFailure::for_entry(item, err))
                    .collect::<Vec<_>>()
            })
    };
    let planned_hunks: Vec<Result<PlannedWrite, Vec<EditFailure>>> = if hunks.len() >= 2 {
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
        let failures = e
            .into_iter()
            .map(|err| EditFailure::for_entry(item, err))
            .collect::<Vec<_>>();
        (p, failures)
    };
    let planned_creates: Vec<(Vec<PlannedWrite>, Vec<EditFailure>)> = if creates.len() >= 2 {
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
