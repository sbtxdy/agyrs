//! Failure-line candidate compaction and budget-convergent command output rendering.

mod cargo;

use crate::line_budget::{
    clamp_head, clip_tail, collect_narrow_tail, decimal_digits, fits, fold_oversized_line, gap_sep,
    omitted_marker_len, pack_tail, render_indices, render_indices_with, rendered_indices_bytes,
    rendered_indices_bytes_with,
};
use crate::log_rules::{
    FailureLineSignal, PROTECTED_TAIL_LINES, TestEvidence, classify_failure_line,
    is_test_runner_summary_line, mark_warning_section_lines, normalize_and_fold_failure_lines,
    normalize_terminal_output, test_evidence,
};
use crate::passing::{
    PASS_SUMMARY_MAX_CHARS, PASS_VERBATIM_MAX_CHARS, PASS_VERBATIM_MAX_LINES,
    prepare_passing_output, render_passing_summary,
};
use crate::root_cause::{
    DiagnosticKind, collect_diagnostic_diff_lines, diagnostics, find_node_test_error_line,
    group_failure_lines, is_bare_rust_eq_assertion, is_dedup_summary_line, is_go_test_error_line,
    is_go_test_frame_line, is_hint, is_js_test_error_line, is_js_test_frame_line,
    is_nextest_error_line, is_nextest_frame_line, is_node_test_frame_line, is_pytest_error_line,
    is_pytest_frame_line, is_rust_panic_header, is_rust_panic_payload_line,
};
use crate::source_context::{extract_top_error_contexts, is_dependency_frame_line};
use crate::template_fold::fold_repetitive_log_templates;
use agyrs_core::budget::{
    enforce_char_and_byte_budget, truncate_head_tail_with_byte_notice,
    truncate_head_tail_with_char_notice,
};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedKind {
    Error,
    Timeout,
    PassEmpty,
    PassVerbatim,
    PassSummary,
    FailEmpty,
    FailLines,
}

#[derive(Debug, Clone)]
pub struct PreparedCommandOutput {
    pub kind: PreparedKind,
    pub body_text: String,
    pub folded_lines: Vec<String>,
    pub source_context: Option<String>,
    pub(crate) tests: TestEvidence,
    passing_banner_bytes: usize,
    cwd: Option<PathBuf>,
}

impl PreparedCommandOutput {
    fn plain(kind: PreparedKind, body_text: impl Into<String>) -> Self {
        Self {
            kind,
            body_text: body_text.into(),
            folded_lines: Vec::new(),
            source_context: None,
            tests: TestEvidence::default(),
            passing_banner_bytes: 0,
            cwd: None,
        }
    }

    pub fn attach_source_context(&mut self, cwd: &Path) {
        self.attach_source_context_with_budget(cwd, agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES);
    }

    pub fn attach_source_context_with_budget(&mut self, cwd: &Path, max_bytes: usize) {
        self.cwd = Some(cwd.to_path_buf());
        if self.kind == PreparedKind::FailLines && self.source_context.is_none() {
            let count = if max_bytes > agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES {
                5
            } else {
                3
            };
            let contexts = extract_top_error_contexts(&self.body_text, cwd, count, max_bytes);
            if !contexts.is_empty() {
                self.source_context = Some(contexts.join("\n\n"));
            }
        }
    }

    /// Returns `true` when `rendered` contains the full prepared diagnostic without truncation
    /// (with or without the optional trailing source context block).
    pub fn is_unclipped_render(&self, rendered: &str) -> bool {
        rendered == self.body_text
            || self.source_context.as_deref().is_some_and(|ctx| {
                rendered
                    .strip_prefix(&self.body_text)
                    .and_then(|rest| rest.strip_prefix("\n\n"))
                    .is_some_and(|suffix| {
                        suffix == ctx
                            || ctx
                                .strip_prefix(suffix)
                                .is_some_and(|rest| rest.starts_with("\n\n"))
                    })
            })
    }
}

fn select_preferred_frame(
    indices: impl Iterator<Item = usize>,
    lines: &[String],
    cwd: Option<&Path>,
    is_frame: impl Fn(&str) -> bool,
) -> Option<usize> {
    let mut fallback = None;
    for i in indices {
        if !is_frame(&lines[i]) {
            continue;
        }
        if !is_dependency_frame_line(&lines[i], cwd) {
            return Some(i);
        }
        fallback.get_or_insert(i);
    }
    fallback
}

struct BlockSlots {
    header: usize,
    primary: Vec<usize>,
    hints: Vec<usize>,
    diffs: Vec<usize>,
}

fn collect_block_primary(
    lines: &[String],
    block: &crate::root_cause::Diagnostic,
    cwd: Option<&Path>,
) -> Vec<usize> {
    let mut primary = Vec::new();
    let header = block.start;
    let mut body = block.start + 1..block.end;
    let mut add = |cand: Option<usize>| {
        if let Some(idx) = cand
            && idx != header
            && !primary.contains(&idx)
        {
            primary.push(idx);
        }
    };
    match block.kind {
        DiagnosticKind::Traceback => {
            add(Some(block.end - 1));
            add(select_preferred_frame(
                (header..block.end).rev(),
                lines,
                cwd,
                |l| l.trim_start().starts_with("File \""),
            ));
        }
        DiagnosticKind::JsTest => {
            add(body.clone().find(|&i| is_js_test_error_line(&lines[i])));
            add(select_preferred_frame(
                body,
                lines,
                cwd,
                is_js_test_frame_line,
            ));
        }
        DiagnosticKind::Pytest => {
            add(body.clone().find(|&i| is_pytest_error_line(&lines[i])));
            add(select_preferred_frame(
                body.rev(),
                lines,
                cwd,
                is_pytest_frame_line,
            ));
        }
        DiagnosticKind::Nextest => {
            if let Some(p) = body.clone().find(|&i| is_rust_panic_header(&lines[i])) {
                let has_lr = body.clone().any(|i| {
                    let t = lines[i].trim_start();
                    t.starts_with("left:") || t.starts_with("right:")
                });
                if p + 1 < block.end
                    && is_rust_panic_payload_line(&lines[p + 1])
                    && !(has_lr && is_bare_rust_eq_assertion(&lines[p + 1]))
                {
                    add(Some(p + 1));
                }
                add(Some(p));
                if !is_nextest_frame_line(&lines[p]) || is_dependency_frame_line(&lines[p], cwd) {
                    add(select_preferred_frame(
                        body,
                        lines,
                        cwd,
                        is_nextest_frame_line,
                    ));
                }
            } else {
                add(body.clone().find(|&i| is_nextest_error_line(&lines[i])));
                add(select_preferred_frame(
                    body,
                    lines,
                    cwd,
                    is_nextest_frame_line,
                ));
            }
        }
        DiagnosticKind::GoTest => {
            add(body.clone().find(|&i| is_go_test_error_line(&lines[i])));
            let frame = select_preferred_frame(body.clone(), lines, cwd, |l| {
                l.trim_start().starts_with("Error Trace:") && is_go_test_frame_line(l)
            })
            .filter(|&i| !is_dependency_frame_line(&lines[i], cwd))
            .or_else(|| select_preferred_frame(body, lines, cwd, is_go_test_frame_line));
            add(frame);
        }
        DiagnosticKind::NodeTest => {
            add(find_node_test_error_line(lines, header + 1, block.end));
            add(select_preferred_frame(
                body,
                lines,
                cwd,
                is_node_test_frame_line,
            ));
        }
        DiagnosticKind::Compiler => {
            add(select_preferred_frame(body.clone(), lines, cwd, |l| {
                l.trim_start().starts_with("-->")
            }));
            if is_rust_panic_header(&lines[header]) {
                add(body.find(|&i| is_rust_panic_payload_line(&lines[i])));
            } else {
                add(body.find(|&i| lines[i].trim_start().starts_with("assertion ")));
            }
        }
    }
    primary
}

fn try_pack_with_extras(
    lines: &[String],
    mut core: BTreeSet<usize>,
    block_extras: &[Vec<usize>],
    max_chars: usize,
    max_bytes: usize,
    compact_gaps: bool,
) -> Option<String> {
    let base_indices: Vec<_> = core.iter().copied().collect();
    if rendered_indices_bytes_with(lines, &base_indices, true, compact_gaps) > max_bytes {
        return None;
    }
    let mut best = render_indices_with(lines, &base_indices, true, compact_gaps);
    if !fits(&best, max_chars, max_bytes) {
        return None;
    }
    if block_extras.is_empty() {
        return Some(best);
    }
    let mut all = core.clone();
    for extras in block_extras {
        all.extend(extras.iter().copied());
    }
    let all_indices: Vec<_> = all.iter().copied().collect();
    if rendered_indices_bytes_with(lines, &all_indices, true, compact_gaps) <= max_bytes {
        let rendered = render_indices_with(lines, &all_indices, true, compact_gaps);
        if fits(&rendered, max_chars, max_bytes) {
            return Some(rendered);
        }
    }
    let max_slots = block_extras.iter().map(Vec::len).max().unwrap_or(0);
    for slot in 0..max_slots {
        for extras in block_extras {
            let Some(&idx) = extras.get(slot) else {
                continue;
            };
            if !core.insert(idx) {
                continue;
            }
            let cand_indices: Vec<_> = core.iter().copied().collect();
            if rendered_indices_bytes_with(lines, &cand_indices, true, compact_gaps) <= max_bytes {
                let cand = render_indices_with(lines, &cand_indices, true, compact_gaps);
                if fits(&cand, max_chars, max_bytes) {
                    best = cand;
                    continue;
                }
            }
            core.remove(&idx);
        }
    }
    Some(best)
}

const TIGHT_OMIT_PREFIX: &str = "... (+";
const TIGHT_OMIT_SUFFIX: &str = " more diagnostics omitted)";

fn tight_omit_len(omitted: usize) -> usize {
    TIGHT_OMIT_PREFIX.len() + decimal_digits(omitted) + TIGHT_OMIT_SUFFIX.len()
}

fn line_metrics(line: &str) -> (usize, usize) {
    (line.chars().count(), line.len())
}

fn render_tight_headers(
    lines: &[String],
    headers: &[usize],
    head_count: usize,
    tail_count: usize,
    head_anchors: &[usize],
    tail_anchors: &[usize],
) -> String {
    let mut out = String::new();
    let push_line = |buf: &mut String, s: &str| {
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(s);
    };
    for &idx in head_anchors {
        push_line(&mut out, &lines[idx]);
    }
    for &idx in &headers[..head_count] {
        push_line(&mut out, &lines[idx]);
    }
    let omitted = headers.len().saturating_sub(head_count + tail_count);
    if omitted > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        let _ = write!(out, "{TIGHT_OMIT_PREFIX}{omitted}{TIGHT_OMIT_SUFFIX}");
    }
    for &idx in &headers[headers.len() - tail_count..] {
        push_line(&mut out, &lines[idx]);
    }
    for &idx in tail_anchors {
        push_line(&mut out, &lines[idx]);
    }
    out
}

fn try_pack_tight_headers(
    lines: &[String],
    headers: &[usize],
    head_anchors: &[usize],
    tail_anchors: &[usize],
    max_chars: usize,
    max_bytes: usize,
) -> Option<String> {
    let n = headers.len();
    if n < 2 {
        return None;
    }
    let mut anchor_count = 0usize;
    let mut anchor_c = 0usize;
    let mut anchor_b = 0usize;
    for &idx in head_anchors.iter().chain(tail_anchors.iter()) {
        let (c, b) = line_metrics(&lines[idx]);
        anchor_count += 1;
        anchor_c += c;
        anchor_b += b;
    }

    let total_fits = |hc: usize, tc: usize, hdr_c: usize, hdr_b: usize| -> bool {
        let omitted = n - hc - tc;
        let has_omit = usize::from(omitted > 0);
        let omit_len = if omitted > 0 {
            tight_omit_len(omitted)
        } else {
            0
        };
        let line_count = anchor_count + hc + tc + has_omit;
        let seps = line_count.saturating_sub(1);
        anchor_c + hdr_c + omit_len + seps <= max_chars
            && anchor_b + hdr_b + omit_len + seps <= max_bytes
    };

    let (first_c, first_b) = line_metrics(&lines[headers[0]]);
    let (last_c, last_b) = line_metrics(&lines[headers[n - 1]]);

    let (mut head, mut tail, mut hdr_c, mut hdr_b) =
        if total_fits(1, 1, first_c + last_c, first_b + last_b) {
            (1usize, 1usize, first_c + last_c, first_b + last_b)
        } else if total_fits(1, 0, first_c, first_b) {
            (1usize, 0usize, first_c, first_b)
        } else if total_fits(0, 1, last_c, last_b) {
            (0usize, 1usize, last_c, last_b)
        } else {
            return None;
        };

    while head + tail < n {
        let sides = if head <= tail {
            [true, false]
        } else {
            [false, true]
        };
        let mut added = false;
        for take_head in sides {
            let idx = if take_head {
                headers[head]
            } else {
                headers[n - 1 - tail]
            };
            let (c, b) = line_metrics(&lines[idx]);
            let (next_h, next_t) = if take_head {
                (head + 1, tail)
            } else {
                (head, tail + 1)
            };
            if total_fits(next_h, next_t, hdr_c + c, hdr_b + b) {
                head = next_h;
                tail = next_t;
                hdr_c += c;
                hdr_b += b;
                added = true;
                break;
            }
        }
        if !added {
            break;
        }
    }

    if head + tail < 2 {
        return None;
    }

    let rendered = render_tight_headers(lines, headers, head, tail, head_anchors, tail_anchors);
    fits(&rendered, max_chars, max_bytes).then_some(rendered)
}

fn pack_tight_diagnostic_headers(
    lines: &[String],
    slots: &[BlockSlots],
    last_block_end: usize,
    essential_anchors: &BTreeSet<usize>,
    trailing_root: &BTreeSet<usize>,
    budget: (usize, usize),
) -> Option<String> {
    if slots.len() < 2 {
        return None;
    }
    let (max_chars, max_bytes) = budget;
    let headers: Vec<usize> = slots.iter().map(|s| s.header).collect();
    let header_set: BTreeSet<usize> = headers.iter().copied().collect();
    let first_block_start = headers[0];

    let head_anchors: Vec<usize> = essential_anchors
        .iter()
        .copied()
        .filter(|&idx| idx < first_block_start && !header_set.contains(&idx))
        .collect();
    let tail_essential: Vec<usize> = essential_anchors
        .iter()
        .copied()
        .filter(|&idx| idx >= last_block_end && !header_set.contains(&idx))
        .collect();
    let tail_full: Vec<usize> = essential_anchors
        .iter()
        .chain(trailing_root.iter())
        .copied()
        .filter(|&idx| idx >= last_block_end && !header_set.contains(&idx))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let final_tail = &tail_essential[tail_essential.len().saturating_sub(1)..];
    let empty: &[usize] = &[];

    let tiers: [(&[usize], &[usize]); 4] = [
        (head_anchors.as_slice(), tail_full.as_slice()),
        (head_anchors.as_slice(), tail_essential.as_slice()),
        (empty, final_tail),
        (empty, empty),
    ];
    for (i, &(ha, ta)) in tiers.iter().enumerate() {
        if i > 0 && tiers[..i].contains(&(ha, ta)) {
            continue;
        }
        if let Some(rendered) =
            try_pack_tight_headers(lines, &headers, ha, ta, max_chars, max_bytes)
        {
            return Some(rendered);
        }
    }
    None
}

fn pack_diagnostic_headers(
    lines: &[String],
    blocks: &[crate::root_cause::Diagnostic],
    in_warning: &[bool],
    max_chars: usize,
    max_bytes: usize,
    cwd: Option<&Path>,
) -> Option<String> {
    let mut slots: Vec<BlockSlots> = Vec::with_capacity(blocks.len());
    let mut essential_anchors = BTreeSet::new();
    let mut outside_root = BTreeSet::new();
    let mut outside_err = BTreeSet::new();
    let mut end = 0;
    for block in blocks {
        for (i, line) in lines[end..block.start].iter().enumerate() {
            let idx = end + i;
            if is_dedup_summary_line(line)
                || (is_test_runner_summary_line(line) && !in_warning[idx])
            {
                essential_anchors.insert(idx);
                continue;
            }
            let sig = classify_failure_line(line);
            if sig == FailureLineSignal::RootCause {
                outside_root.insert(idx);
            } else if sig == FailureLineSignal::Error && !in_warning[idx] {
                outside_err.insert(idx);
            }
        }
        let primary = collect_block_primary(lines, block, cwd);
        let mut existing = BTreeSet::new();
        existing.insert(block.start);
        existing.extend(primary.iter().copied());
        let hints: Vec<usize> = (block.start + 1..block.end)
            .filter(|&i| !existing.contains(&i) && is_hint(&lines[i]))
            .take(2)
            .collect();
        existing.extend(hints.iter().copied());
        let diffs =
            collect_diagnostic_diff_lines(block.kind, lines, block.start + 1, block.end, &existing);
        slots.push(BlockSlots {
            header: block.start,
            primary,
            hints,
            diffs,
        });
        end = block.end;
    }
    let mut trailing_root = BTreeSet::new();
    for (i, line) in lines[end..].iter().enumerate() {
        let idx = end + i;
        if is_dedup_summary_line(line) || (is_test_runner_summary_line(line) && !in_warning[idx]) {
            essential_anchors.insert(idx);
            continue;
        }
        let sig = classify_failure_line(line);
        if sig == FailureLineSignal::RootCause {
            outside_root.insert(idx);
            trailing_root.insert(idx);
        } else if sig == FailureLineSignal::Error && !in_warning[idx] {
            outside_err.insert(idx);
        }
    }
    essential_anchors.insert(lines.len() - 1);
    let budget = (max_chars, max_bytes);
    if let Some(text) = cargo::pack_tight(lines, &slots, &essential_anchors, budget) {
        return Some(text);
    }

    // Progressive packing: (0, full gaps) full core + diffs, (1, full gaps) drop outside Error
    // noise & demote hints, (1, compact gaps) preserve every block's primary + diffs before
    // shedding detail, (2, compact gaps) headers + essential summary + cause-first round-robin.
    for (stage, compact_gaps) in [(0, false), (1, false), (1, true), (2, true)] {
        let mut core = essential_anchors.clone();
        if stage < 2 {
            core.extend(outside_root.iter().copied());
        } else {
            core.extend(trailing_root.iter().copied());
        }
        if stage == 0 {
            core.extend(outside_err.iter().copied());
        }
        let mut extras = Vec::new();
        for s in &slots {
            core.insert(s.header);
            let mut extra = Vec::new();
            if stage < 2 {
                core.extend(s.primary.iter().copied());
                extra.extend(s.diffs.iter().copied());
            } else if !s.diffs.is_empty()
                && s.primary
                    .first()
                    .is_some_and(|&i| is_rust_panic_header(&lines[i]))
            {
                extra.extend(s.diffs.iter().copied());
                extra.extend(s.primary.iter().copied());
            } else {
                if let Some(&first_primary) = s.primary.first() {
                    extra.push(first_primary);
                }
                extra.extend(s.diffs.iter().copied());
                extra.extend(s.primary.iter().skip(1).copied());
            }
            if stage == 0 {
                core.extend(s.hints.iter().copied());
            } else {
                extra.extend(s.hints.iter().copied());
            }
            if !extra.is_empty() {
                extras.push(extra);
            }
        }
        if let Some(rendered) =
            try_pack_with_extras(lines, core, &extras, max_chars, max_bytes, compact_gaps)
        {
            return Some(rendered);
        }
    }
    // Stage 5 (tight-budget fallback): preserve outer summary anchors and pack as many
    // head/tail independent diagnostic headers as fit with an explicit omission marker.
    pack_tight_diagnostic_headers(
        lines,
        &slots,
        end,
        &essential_anchors,
        &trailing_root,
        budget,
    )
}

#[cfg(test)]
fn compact_failure_lines(lines: &[String], max_chars: usize, max_bytes: usize) -> String {
    compact_failure_lines_with_cwd(lines, max_chars, max_bytes, None)
}

fn compact_failure_lines_with_cwd(
    lines: &[String],
    max_chars: usize,
    max_bytes: usize,
    cwd: Option<&Path>,
) -> String {
    let min_cap = max_chars.min(max_bytes);
    if min_cap == 0 || lines.is_empty() {
        return String::new();
    }
    let total_bytes: usize =
        lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1);
    if total_bytes <= max_bytes {
        let total_chars: usize =
            lines.iter().map(|l| l.chars().count()).sum::<usize>() + lines.len().saturating_sub(1);
        if total_chars <= max_chars {
            return lines.join("\n");
        }
    }
    if min_cap < 80 {
        let tail_slice = collect_narrow_tail(lines, max_bytes.saturating_add(4));
        return if min_cap <= 3 {
            clip_tail(&tail_slice, max_chars, max_bytes).to_string()
        } else {
            format!(
                "...{}",
                clip_tail(&tail_slice, max_chars - 3, max_bytes - 3)
            )
        };
    }

    let in_warning = mark_warning_section_lines(lines);
    let (mut first_root, mut first_err, mut keep) = (None, None, BTreeSet::new());
    for (i, line) in lines.iter().enumerate() {
        if is_dedup_summary_line(line) || (is_test_runner_summary_line(line) && !in_warning[i]) {
            keep.insert(i);
            continue;
        }
        let after = match classify_failure_line(line) {
            FailureLineSignal::RootCause => {
                first_root.get_or_insert(i);
                8
            }
            FailureLineSignal::Error if !in_warning[i] => {
                first_err.get_or_insert(i);
                3
            }
            FailureLineSignal::Error | FailureLineSignal::None => continue,
        };
        keep.extend(i.saturating_sub(1)..=(i + after).min(lines.len() - 1));
    }
    keep.extend(lines.len().saturating_sub(PROTECTED_TAIL_LINES)..lines.len());

    let anchor = first_root.or(first_err);
    let candidates: Vec<usize> = if anchor.is_some() {
        keep.into_iter().collect()
    } else {
        (0..lines.len()).collect()
    };
    if anchor.is_some() && rendered_indices_bytes(lines, &candidates, true) <= max_bytes {
        let full_cand = render_indices(lines, &candidates, true);
        if fits(&full_cand, max_chars, max_bytes) {
            return full_cand;
        }
    }

    // When the rich diagnostic windows cannot all fit, keep each independent diagnostic
    // (including multi-error single-line compiler logs) with its primary location and
    // suggested repairs before spending space on excerpts or falling back to 2-zone truncation.
    let blocks = diagnostics(lines);
    if (blocks.len() > 1
        || blocks.iter().any(|b| {
            b.kind == DiagnosticKind::Traceback || is_hint(&lines[b.start]) || b.end > b.start + 1
        }))
        && let Some(compact) =
            pack_diagnostic_headers(lines, &blocks, &in_warning, max_chars, max_bytes, cwd)
    {
        return compact;
    }

    let tail_only = pack_tail(lines, &candidates, max_chars, max_bytes, true);
    let Some(anchor) = anchor else {
        return if !tail_only.is_empty() {
            render_indices(lines, &tail_only, true)
        } else {
            fold_oversized_line(
                &lines[lines.len() - 1],
                lines.len() - 1,
                max_chars,
                max_bytes,
            )
        };
    };
    if tail_only.first().is_some_and(|&idx| idx <= anchor) {
        return render_indices(lines, &tail_only, true);
    }

    // 2-zone packing: preserve a head window around the first root cause/error plus a packed tail.
    let max_sep = omitted_marker_len(lines.len()) + 2;
    let head_c = max_chars.saturating_sub(max_sep).saturating_mul(28) / 100;
    let head_b = max_bytes.saturating_sub(max_sep).saturating_mul(28) / 100;
    let mut head_idx = Vec::new();
    let mut head_used_c = 0usize;
    let mut head_used_b = 0usize;
    if head_c.min(head_b) >= 24 {
        let start = if anchor > 0
            && fits(
                &lines[anchor - 1],
                head_c.saturating_mul(35) / 100,
                head_b.saturating_mul(35) / 100,
            ) {
            let hdr = if anchor - 1 > 0 {
                omitted_marker_len(anchor - 1) + 1
            } else {
                0
            };
            let pair_b = hdr + lines[anchor - 1].len() + 1 + lines[anchor].len();
            let pair_c =
                hdr + lines[anchor - 1].chars().count() + 1 + lines[anchor].chars().count();
            if pair_b <= head_b && pair_c <= head_c {
                anchor - 1
            } else {
                anchor
            }
        } else {
            anchor
        };
        let leading_hdr = if start > 0 {
            omitted_marker_len(start) + 1
        } else {
            0
        };
        head_used_c = leading_hdr;
        head_used_b = leading_hdr;
        for &idx in candidates.iter().skip_while(|&&c| c < start) {
            if head_idx.last().is_some_and(|&last| idx > last + 1) {
                break;
            }
            let sep = usize::from(!head_idx.is_empty());
            let add_b = sep + lines[idx].len();
            let add_c = sep + lines[idx].chars().count();
            if head_used_b + add_b > head_b || head_used_c + add_c > head_c {
                break;
            }
            head_idx.push(idx);
            head_used_b += add_b;
            head_used_c += add_c;
        }
    }

    let head_last = head_idx.last().copied().unwrap_or(anchor);
    let rem = &candidates[candidates.partition_point(|&idx| idx <= head_last)..];
    if !head_idx.is_empty() {
        let tail_idx = pack_tail(
            lines,
            rem,
            max_chars.saturating_sub(head_used_c.saturating_add(max_sep)),
            max_bytes.saturating_sub(head_used_b.saturating_add(max_sep)),
            false,
        );
        head_idx.extend(tail_idx);
        return clamp_head(render_indices(lines, &head_idx, true), max_chars, max_bytes);
    }

    let tail_idx = pack_tail(
        lines,
        rem,
        max_chars.saturating_sub(head_c.max(40).saturating_add(max_sep)),
        max_bytes.saturating_sub(head_b.max(40).saturating_add(max_sep)),
        false,
    );
    if let Some(&tail_first) = tail_idx.first() {
        let tail_text = render_indices(lines, &tail_idx, false);
        let sep = gap_sep(anchor, tail_first);
        let avail_c = max_chars.saturating_sub(tail_text.chars().count().saturating_add(sep.len()));
        let avail_b = max_bytes.saturating_sub(tail_text.len().saturating_add(sep.len()));
        if avail_c.min(avail_b) >= 24 {
            let head = fold_oversized_line(&lines[anchor], anchor, avail_c, avail_b);
            return clamp_head(format!("{head}{sep}{tail_text}"), max_chars, max_bytes);
        }
    }

    if !tail_only.is_empty() {
        render_indices(lines, &tail_only, true)
    } else {
        fold_oversized_line(&lines[anchor], anchor, max_chars, max_bytes)
    }
}

#[cfg(test)]
fn compact_long_failure_lines(lines: &[String], max_chars: usize) -> String {
    compact_failure_lines(lines, max_chars, max_chars.saturating_mul(4))
}

use agyrs_core::process::describe_fatal_exit_code;

pub(crate) fn format_exit_failure_label(exit_code: Option<i32>) -> String {
    describe_fatal_exit_code(exit_code).map_or_else(
        || exit_code.map_or_else(|| "exit err".to_string(), |c| format!("exit {c}")),
        str::to_string,
    )
}

pub fn prepare_compact_command_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    error: Option<&str>,
) -> PreparedCommandOutput {
    if let Some(spawn_err) = error {
        return PreparedCommandOutput::plain(
            PreparedKind::Error,
            format!("spawn error: {spawn_err}"),
        );
    }

    if !timed_out && exit_code != Some(0) {
        let folded_lines = fold_repetitive_log_templates(group_failure_lines(
            normalize_and_fold_failure_lines(stdout, stderr),
        ));
        if folded_lines.is_empty() {
            let body = describe_fatal_exit_code(exit_code).map_or_else(
                || match exit_code {
                    Some(code) => format!("Exited with code {code}"),
                    None => "Exited with code unknown".to_string(),
                },
                |fatal| format!("Terminated ({fatal})"),
            );
            return PreparedCommandOutput::plain(PreparedKind::FailEmpty, body);
        }
        let body_text = folded_lines.join("\n");
        let out = normalize_terminal_output(stdout);
        let err = normalize_terminal_output(stderr);
        let lines: Vec<_> = out.lines().chain(err.lines()).map(str::trim).collect();
        let mut tests = test_evidence(&lines, false);
        // Failed runs may have stopped before the remaining suites started.
        tests.ran = tests.ran.filter(|&ran| ran);
        return PreparedCommandOutput {
            kind: PreparedKind::FailLines,
            body_text,
            folded_lines,
            source_context: None,
            tests,
            passing_banner_bytes: 0,
            cwd: None,
        };
    }

    let out = normalize_terminal_output(stdout);
    let err = normalize_terminal_output(stderr);
    let split_at = (!out.is_empty() && !err.is_empty()).then_some(out.len());
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, _) => err,
        (_, true) => out,
        (false, false) => format!("{out}\n{err}"),
    };

    if timed_out {
        let body = if combined.is_empty() {
            "TIMED OUT (no output)".to_string()
        } else {
            let all: Vec<&str> = combined.split('\n').collect();
            format!(
                "TIMED OUT\n{}",
                all[all.len().saturating_sub(20)..].join("\n")
            )
        };
        return PreparedCommandOutput::plain(PreparedKind::Timeout, body);
    }

    if combined.is_empty() {
        return PreparedCommandOutput::plain(PreparedKind::PassEmpty, "OK");
    }
    let verbatim = combined.split('\n').count() <= PASS_VERBATIM_MAX_LINES
        && combined.chars().count() <= PASS_VERBATIM_MAX_CHARS;
    let passing = match split_at {
        Some(idx) => prepare_passing_output(
            &[&combined[..idx], &combined[idx + 1..]],
            &combined,
            verbatim,
        ),
        None => prepare_passing_output(&[combined.as_str()], &combined, verbatim),
    };
    if passing.empty {
        return PreparedCommandOutput::plain(PreparedKind::PassEmpty, "OK");
    }
    let kind = if passing.verbatim {
        PreparedKind::PassVerbatim
    } else {
        PreparedKind::PassSummary
    };
    let mut prepared = PreparedCommandOutput::plain(kind, passing.body_text);
    prepared.passing_banner_bytes = passing.banner_bytes;
    prepared.tests = passing.tests;
    prepared
}

pub fn render_prepared_to_bytes(
    prepared: &PreparedCommandOutput,
    max_chars: usize,
    max_bytes: usize,
) -> String {
    if max_chars == 0 || max_bytes == 0 {
        return String::new();
    }
    let (main_c, main_b) = (max_chars, max_bytes);
    let mut text = match prepared.kind {
        PreparedKind::Error | PreparedKind::FailEmpty | PreparedKind::PassEmpty => {
            enforce_char_and_byte_budget(&prepared.body_text, main_c, main_b)
        }
        PreparedKind::Timeout => {
            let mut out = truncate_head_tail_with_char_notice(&prepared.body_text, main_c);
            if out.len() > main_b {
                out = truncate_head_tail_with_byte_notice(&prepared.body_text, main_b);
                if out.chars().count() > main_c {
                    out = truncate_head_tail_with_char_notice(&out, main_c);
                }
            }
            out
        }
        PreparedKind::PassVerbatim
            if fits(
                &prepared.body_text,
                main_c.min(PASS_VERBATIM_MAX_CHARS),
                main_b,
            ) =>
        {
            prepared.body_text.clone()
        }
        PreparedKind::PassVerbatim => {
            let raw_body = &prepared.body_text[prepared.passing_banner_bytes..];
            let repacked = prepare_passing_output(&[raw_body], raw_body, false);
            render_passing_summary(
                &repacked.body_text,
                repacked.banner_bytes,
                main_c.min(PASS_SUMMARY_MAX_CHARS),
                main_b,
            )
        }
        PreparedKind::PassSummary => render_passing_summary(
            &prepared.body_text,
            prepared.passing_banner_bytes,
            main_c.min(PASS_SUMMARY_MAX_CHARS),
            main_b,
        ),
        PreparedKind::FailLines if fits(&prepared.body_text, main_c, main_b) => {
            prepared.body_text.clone()
        }
        PreparedKind::FailLines => compact_failure_lines_with_cwd(
            &prepared.folded_lines,
            main_c,
            main_b,
            prepared.cwd.as_deref(),
        ),
    };

    if text.len() > main_b {
        text = truncate_head_tail_with_byte_notice(&text, main_b);
    }
    // Fit complete windows in the space left by diagnostics. A tight budget must never
    // clip a primary error or its suggested fix to make space for supplementary source.
    if let Some(contexts) = &prepared.source_context {
        let mut remaining_chars = max_chars.saturating_sub(text.chars().count());
        for snippet in contexts.split("\n\n") {
            let need_chars = snippet.chars().count() + 2;
            if need_chars > remaining_chars
                || snippet.len() + 2 > max_bytes.saturating_sub(text.len())
            {
                break;
            }
            text.push_str("\n\n");
            text.push_str(snippet);
            remaining_chars -= need_chars;
        }
    }
    text
}

#[cfg(test)]
mod tests;
