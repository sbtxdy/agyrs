//! Multi-query floored water-filling budget allocation, broad-scan tip, and hard UTF-8 ceiling.

use super::budget_pack::format_budgeted_content_section;
use super::diff_nav::format_omitted_diff_nav;
use crate::parse::paging::{
    attach_text_cursor_if_fits, format_text_cursor, render_spilled_preview, text_cursor_overflows,
};
use crate::parse::types::{DefinitionPreview, EnclosingTag, ExecutedQuerySection, measure_cost};
use agyrs_core::budget::{
    compute_floored_water_fill_budgets, fit_sections, truncate_with_byte_notice,
    truncate_with_char_notice,
};
use agyrs_core::continuation::{self, Coverage};
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use serde_json::{Value, json};
use std::path::Path;

const BROAD_SCAN_TIP: &str = "\n... [tip: for broad scans, use output_mode: \"summary\", \"files_with_matches\", \"count\", or \"totals\"]";
const INLINE_OUTPUT_MODE_HINT: &str = "use output_mode: \"files_with_matches\"]";
const MIN_BODY_FOR_TIP: usize = 400;

fn compute_section_floors(
    executed: &[ExecutedQuerySection],
    raw_char_lens: &[usize],
    raw_byte_lens: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let mut char_floors = Vec::with_capacity(executed.len());
    let mut byte_floors = Vec::with_capacity(executed.len());

    for (idx, ex) in executed.iter().enumerate() {
        if ex.is_error {
            char_floors.push(raw_char_lens[idx]);
            byte_floors.push(raw_byte_lens[idx]);
            continue;
        }
        let header_cost = measure_cost(&ex.header);
        let (mut floor_chars, mut floor_bytes) = (header_cost.chars, header_cost.bytes);
        let mut protected_head = false;
        if let Some(after_nl) = ex
            .text
            .strip_prefix(&ex.header)
            .and_then(|rest| rest.strip_prefix('\n'))
        {
            for line in after_nl.split('\n').take(2) {
                if line.starts_with("[incomplete scan:") || line.starts_with("[Base: \"") {
                    let c = measure_cost(line);
                    floor_chars += 1 + c.chars;
                    floor_bytes += 1 + c.bytes;
                    protected_head = true;
                } else {
                    break;
                }
            }
        }
        let (extra_chars, extra_bytes) = if protected_head {
            // Reserve room for `truncate_with_{char,byte}_notice`'s trailer so head-truncation
            // never slices through `[incomplete scan: ...]` or `[Base: "..."]`, including
            // `OutputMode::Content` fallback truncation under tight multi-query budgets.
            let total_chars = raw_char_lens[idx];
            let total_bytes = raw_byte_lens[idx];
            (
                format!("\n... [truncated: showed {total_chars} of {total_chars} chars]").len()
                    + 16,
                format!("\n... [truncated: showed {total_bytes} of {total_bytes} bytes]").len()
                    + 16,
            )
        } else {
            (16, 16)
        };
        char_floors.push(raw_char_lens[idx].min(floor_chars + extra_chars));
        byte_floors.push(raw_byte_lens[idx].min(floor_bytes + extra_bytes));
    }
    (char_floors, byte_floors)
}

fn should_emit_broad_scan_tip(executed: &[ExecutedQuerySection], over_budget: bool) -> bool {
    executed.iter().any(|ex| {
        let Some(cr) = &ex.content_result else {
            return false;
        };
        if cr.result.truncated && cr.result.total_matches >= 40 {
            return true;
        }
        over_budget
            && (cr.result.total_matches >= 10
                || (cr.result.total_matches >= 4 && ex.text.chars().count() >= 1_200))
    })
}

fn apply_section_budgets(
    executed: &[ExecutedQuerySection],
    max_chars: usize,
    max_bytes: usize,
    separator: &str,
    clipped: &mut [bool],
) -> Vec<String> {
    let raw_sections: Vec<String> = executed.iter().map(|e| e.text.clone()).collect();
    let joined = raw_sections.join(separator);
    let over_chars = joined.chars().count() > max_chars;
    let over_bytes = joined.len() > max_bytes;
    if !over_chars && !over_bytes {
        return raw_sections;
    }

    let raw_char_lens: Vec<usize> = raw_sections.iter().map(|s| s.chars().count()).collect();
    let raw_byte_lens: Vec<usize> = raw_sections.iter().map(String::len).collect();
    let (char_floors, byte_floors) =
        compute_section_floors(executed, &raw_char_lens, &raw_byte_lens);

    let sep_count = raw_sections.len().saturating_sub(1);
    let avail_chars = max_chars.saturating_sub(separator.chars().count() * sep_count);
    let avail_bytes = max_bytes.saturating_sub(separator.len() * sep_count);

    let byte_budgets = if over_bytes {
        compute_floored_water_fill_budgets(&raw_byte_lens, &byte_floors, avail_bytes)
    } else {
        vec![max_bytes; raw_byte_lens.len()]
    };
    let char_budgets = if over_chars {
        compute_floored_water_fill_budgets(&raw_char_lens, &char_floors, avail_chars)
    } else {
        let adjusted: Vec<usize> = raw_char_lens
            .iter()
            .enumerate()
            .map(|(i, &len)| {
                if raw_byte_lens[i] > byte_budgets[i] {
                    max_chars
                } else {
                    len
                }
            })
            .collect();
        compute_floored_water_fill_budgets(&adjusted, &char_floors, avail_chars)
    };

    executed
        .iter()
        .enumerate()
        .map(|(idx, ex)| {
            let (char_budget, byte_budget) = (char_budgets[idx], byte_budgets[idx]);
            if raw_char_lens[idx] <= char_budget && raw_byte_lens[idx] <= byte_budget {
                return ex.text.clone();
            }
            clipped[idx] = true;
            let mut trimmed = ex
                .content_result
                .as_ref()
                .and_then(|cr| {
                    format_budgeted_content_section(&ex.header, cr, char_budget, byte_budget)
                })
                .unwrap_or_else(|| ex.text.clone());
            if trimmed.chars().count() > char_budget {
                trimmed = truncate_with_char_notice(&trimmed, char_budget);
            }
            if trimmed.len() > byte_budget {
                trimmed = truncate_with_byte_notice(&trimmed, byte_budget);
            }
            if let Some(banner) = ex
                .text
                .strip_prefix(&ex.header)
                .and_then(|body| body.strip_prefix('\n'))
                .and_then(|body| body.lines().next())
                .filter(|line| line.starts_with("[incomplete scan:"))
                && !trimmed.contains(banner)
            {
                let compact = format!("## Query {} [partial]\n{banner}", idx + 1);
                if compact.len() <= byte_budget && compact.chars().count() <= char_budget {
                    return compact;
                }
            }
            trimmed
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn format_batch_search_output(
    executed: &[ExecutedQuerySection],
    max_chars: usize,
    inline_max_bytes: usize,
) -> (String, bool) {
    let batch = render_batch(executed, max_chars, inline_max_bytes, None);
    (batch.text, batch.all_failed)
}

struct RenderedBatch {
    text: String,
    all_failed: bool,
    clipped: Vec<bool>,
}

impl RenderedBatch {
    fn metadata(&self, executed: &[ExecutedQuerySection]) -> Value {
        let mut combined = Coverage::default();
        let mut queries = Vec::with_capacity(executed.len());
        for (idx, section) in executed.iter().enumerate() {
            let mut coverage = section.coverage.clone();
            // A result cursor advances past the whole section. Only offer it when
            // every row of this section was actually delivered on this page.
            let mut page = if self.clipped[idx] {
                coverage.omit("output_budget");
                coverage.metadata()
            } else if let Some(mut page) = section.result_page.clone() {
                coverage.attach(&mut page);
                page
            } else {
                coverage.metadata()
            };
            if executed.len() == 1 {
                return page;
            }
            combined.merge(&coverage);
            page["query_index"] = json!(idx + 1);
            queries.push(page);
        }
        let mut metadata = combined.metadata();
        metadata["queries"] = Value::Array(queries);
        metadata
    }
}

/// When the list of cursors alone would displace the spill reader, keep it
/// inside the same versioned snapshot as one replayable JSON object per line.
fn spill_continuations(
    text: &mut String,
    mut next: Value,
    inline_max_bytes: usize,
) -> (Value, Option<String>) {
    let mut extra = json!({
        "scan_complete":next["scan_complete"],
        "results_omitted":next["results_omitted"],
        "reasons":next["reasons"]
    });
    let hint = format_text_cursor(&next);
    if hint.is_none() && !next["queries"].is_array() {
        return (extra, None);
    }
    // Reserve space for the read_slices cursor, envelope and spill footer.
    let reserve = 768 + continuation::overhead(&extra);
    if continuation::overhead(&next) + reserve <= inline_max_bytes {
        extra["next_results"] = next;
        return (extra, hint);
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let start = text.lines().count() + 1;
    let rows = if let Some(queries) = next.get_mut("queries").and_then(Value::as_array_mut) {
        std::mem::take(queries)
    } else {
        next["query_index"] = json!(1);
        vec![next]
    };
    let end = start + rows.len() - 1;
    for row in rows {
        text.push_str(&row.to_string());
        text.push('\n');
    }
    extra["next_results"] = json!({"format":"jsonl", "start_line":start, "end_line":end});
    (
        extra,
        Some(format!("\n[query pages: spill L{start}-L{end}]")),
    )
}

fn render_batch(
    executed: &[ExecutedQuerySection],
    max_chars: usize,
    inline_max_bytes: usize,
    spill_ranges: Option<&mut Vec<(usize, usize)>>,
) -> RenderedBatch {
    let failed_count = executed.iter().filter(|e| e.is_error).count();
    let all_failed = !executed.is_empty() && failed_count == executed.len();
    let separator = "\n\n";
    let raw_joined = executed
        .iter()
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join(separator);
    let partial_note = if failed_count > 0 && !all_failed {
        format!(
            "\n[partial] {failed_count}/{} queries failed",
            executed.len()
        )
    } else if !all_failed
        && (raw_joined.len() > inline_max_bytes || raw_joined.chars().count() > max_chars)
    {
        "\n[partial]".to_string()
    } else {
        String::new()
    };

    let body_max_chars = max_chars.saturating_sub(partial_note.chars().count());
    let body_max_bytes = inline_max_bytes.saturating_sub(partial_note.len());
    let over_budget =
        raw_joined.chars().count() > body_max_chars || raw_joined.len() > body_max_bytes;
    let tip = measure_cost(BROAD_SCAN_TIP);
    let reserve_tip = should_emit_broad_scan_tip(executed, over_budget)
        && body_max_chars >= MIN_BODY_FOR_TIP + tip.chars
        && body_max_bytes >= MIN_BODY_FOR_TIP + tip.bytes;

    let (target_chars, target_bytes) = if reserve_tip && over_budget {
        (body_max_chars - tip.chars, body_max_bytes - tip.bytes)
    } else {
        (body_max_chars, body_max_bytes)
    };
    let mut clipped = vec![false; executed.len()];
    let sections = apply_section_budgets(
        executed,
        target_chars,
        target_bytes,
        separator,
        &mut clipped,
    );
    let mut body = fit_sections(&sections, target_chars, target_bytes, separator);
    let sections_len = sections.iter().map(String::len).sum::<usize>()
        + separator.len() * sections.len().saturating_sub(1);
    if body.len() < sections_len {
        clipped.fill(true);
    } else if let Some(ranges) = spill_ranges
        && sections.len() > 1
    {
        // Track the final sections, not header-like text in filenames or matches.
        // The two newlines between sections leave one blank row off each range.
        let mut start = 1;
        for section in &sections {
            let end = start + section.lines().count() - 1;
            ranges.push((start, end));
            start = end + 2 + usize::from(section.ends_with('\n'));
        }
    }
    if reserve_tip
        && !body.contains(INLINE_OUTPUT_MODE_HINT)
        && body.chars().count() + tip.chars <= body_max_chars
        && body.len() + tip.bytes <= body_max_bytes
    {
        body.push_str(BROAD_SCAN_TIP);
    }

    let mut final_text = format!("{body}{partial_note}");
    if final_text.len() > inline_max_bytes {
        final_text = truncate_with_byte_notice(&final_text, inline_max_bytes);
        clipped.fill(true);
    }
    RenderedBatch {
        text: final_text,
        all_failed,
        clipped,
    }
}

#[derive(Default)]
struct Extras {
    notes: bool,
    short: bool,
}

// Keep typed ranges until every query has finished. Never parse locators from
// matched source text. read_slices accepts at most 30 selectors and one encoding.
fn group_definition_reads(sections: &mut [ExecutedQuerySection]) -> Extras {
    const MAX_SLICES: usize = 30;
    let mut batches = std::collections::HashMap::<_, (usize, &mut Vec<Value>)>::new();
    let mut seen = std::collections::HashSet::new();
    let mut changed = vec![false; sections.len()];
    let mut extras = Extras::default();
    let mut signatures = std::collections::HashSet::new();
    let mut scopes = std::collections::HashSet::new();
    for (index, section) in sections.iter_mut().enumerate() {
        let Some(data) = &mut section.content_result else {
            continue;
        };
        for (path, line) in data.result.files.iter_mut().flat_map(|file| {
            let path = &file.abs_path;
            file.lines.iter_mut().map(move |line| (path, line))
        }) {
            let read = match line.definition.as_deref() {
                Some(
                    preview @ (DefinitionPreview::Short(_)
                    | DefinitionPreview::Requested { body: Some(_), .. }),
                ) => {
                    extras.short |= matches!(preview, DefinitionPreview::Short(_));
                    if let Some(EnclosingTag::Def { signature, .. }) = &mut line.annotation
                        && let Some(sig) = signature.as_ref()
                    {
                        if signatures.len() < 4 && signatures.insert((path, sig.clone())) {
                            extras.notes = true;
                        } else {
                            *signature = None;
                            changed[index] = true;
                        }
                    }
                    continue;
                }
                Some(DefinitionPreview::Scope { line: number, text }) => {
                    if scopes.len() < 8 && scopes.insert((path, *number, text.clone())) {
                        extras.notes = true;
                    } else {
                        line.definition = None;
                        changed[index] = true;
                    }
                    continue;
                }
                Some(DefinitionPreview::Requested { body: None, read }) => read,
                _ => continue,
            };
            let [slice] = read.slices.as_slice() else {
                continue;
            };
            if seen.insert((read.encoding, slice.clone())) {
                if let Some((owner, batch)) = batches.get_mut(&read.encoding)
                    && batch.len() < MAX_SLICES
                {
                    batch.push(slice.clone());
                    changed[*owner] = true;
                } else {
                    // Anchor the next batch at its first missing definition.
                    if let Some(DefinitionPreview::Requested { read, .. }) =
                        line.definition.as_deref_mut()
                    {
                        batches.insert(read.encoding, (index, &mut read.slices));
                    }
                    continue;
                }
            }
            line.definition = None;
            changed[index] = true;
        }
    }
    for (section, dirty) in sections.iter_mut().zip(changed) {
        if dirty {
            super::format::refresh_definition_text(section);
        }
    }
    extras
}

fn omit_optional_previews(sections: &mut [ExecutedQuerySection], extras: &mut Extras) {
    for section in sections {
        let Some(data) = &mut section.content_result else {
            continue;
        };
        let mut changed = false;
        for line in data.result.files.iter_mut().flat_map(|f| &mut f.lines) {
            if extras.notes {
                if let Some(EnclosingTag::Def { signature, .. }) = &mut line.annotation {
                    changed |= signature.take().is_some();
                }
                if matches!(
                    line.definition.as_deref(),
                    Some(DefinitionPreview::Scope { .. })
                ) {
                    line.definition = None;
                    changed = true;
                }
            } else if matches!(
                line.definition.as_deref(),
                Some(DefinitionPreview::Short(_))
            ) {
                line.definition = None;
                changed = true;
            }
        }
        if changed {
            super::format::refresh_definition_text(section);
        }
    }
    if extras.notes {
        extras.notes = false;
    } else {
        extras.short = false;
    }
}

pub(crate) fn finalize_batch_search_output(
    final_executed: &mut [ExecutedQuerySection],
    validated_cwd: &Path,
    max_chars: usize,
    inline_max_bytes: usize,
    config: &ToolRuntimeConfig,
) -> ToolOutput {
    let mut extras = group_definition_reads(final_executed);
    let (mut inline, mut metadata, wire_overflow, cursor_overflow) = loop {
        let inline = render_batch(final_executed, max_chars, inline_max_bytes, None);
        if inline.all_failed {
            return ToolOutput::err(inline.text);
        }
        let metadata = inline.metadata(final_executed);
        let optional = extras.notes || extras.short;
        let wire = (optional || config.spill_enabled)
            && agyrs_core::spill::exceeds_wire_budget(
                &inline.text,
                inline_max_bytes.saturating_sub(continuation::overhead(&metadata)),
            );
        let cursor = (optional || config.spill_enabled)
            && text_cursor_overflows(&inline.text, &metadata, max_chars, inline_max_bytes);
        if !optional || !(inline.clipped.contains(&true) || wire || cursor) {
            break (inline, metadata, wire, cursor);
        }
        // Redo only formatting. Optional previews must never cost a page or a hit.
        omit_optional_previews(final_executed, &mut extras);
    };
    if config.spill_enabled && (inline.clipped.contains(&true) || wire_overflow || cursor_overflow)
    {
        let spill_chars = config.spill_max_chars.max(1);
        let spill_bytes = spill_chars.saturating_mul(4).max(inline_max_bytes);
        let mut ranges = Vec::new();
        let mut full = render_batch(final_executed, spill_chars, spill_bytes, Some(&mut ranges));
        let next = full.metadata(final_executed);
        let body_bytes = full.text.len();
        let (extra, hint) = spill_continuations(&mut full.text, next, inline_max_bytes);
        if (full.text != inline.text || wire_overflow || cursor_overflow)
            && let Some(spilled) =
                agyrs_core::spill::spill_large_output("batch_search", validated_cwd, &full.text)
        {
            let full_body = &full.text[..body_bytes.min(spilled.bytes)];
            ranges.truncate(ranges.partition_point(|&(_, end)| end <= spilled.lines));
            let limit = inline_max_bytes.saturating_sub(continuation::overhead(&extra));
            let mut output = spilled.paged_output(&full.text, limit, |limit| {
                agyrs_core::spill::pack_spilled_output(
                    max_chars,
                    limit,
                    &spilled,
                    |chars, bytes| {
                        render_spilled_preview_with_nav(
                            full_body,
                            &ranges,
                            hint.as_deref(),
                            chars,
                            bytes,
                        )
                    },
                )
            });
            if let Some(Value::Object(page)) = &mut output.structured_content
                && let Value::Object(fields) = extra
            {
                page.extend(fields);
            }
            return output;
        }
    }
    if wire_overflow {
        inline.clipped.fill(true);
        metadata = inline.metadata(final_executed);
    }
    let text = attach_text_cursor_if_fits(inline.text, &metadata, max_chars, inline_max_bytes);
    ToolOutput {
        text,
        is_error: false,
        structured_content: Some(metadata),
    }
}

fn matched_prefix_lines(full_body: &str, preview: &str) -> usize {
    full_body
        .lines()
        .zip(preview.lines())
        .take_while(|(left, right)| left == right)
        .count()
}

fn query_navigation(ranges: &[(usize, usize)], shown: usize, budget: usize) -> String {
    let mut nav = String::new();
    for (i, &(start, end)) in ranges.iter().enumerate() {
        // A visible query header without any of its results still needs a locator.
        if start < shown || end <= shown || start > end {
            continue;
        }
        let separator = if nav.is_empty() { "\n[spill " } else { ", " };
        let entry = format!("{separator}Q{} L{start}-{end}", i + 1);
        if nav.len() + entry.len() + 1 > budget {
            break;
        }
        nav.push_str(&entry);
    }
    if !nav.is_empty() {
        nav.push(']');
    }
    nav
}

fn render_spilled_preview_with_nav(
    full_body: &str,
    ranges: &[(usize, usize)],
    hint: Option<&str>,
    chars: usize,
    bytes: usize,
) -> String {
    let base = render_spilled_preview(hint, chars, bytes, |c, b| {
        continuation::preview(full_body, c, b)
    });
    let has_diff = full_body.contains("diff --git ");
    if !has_diff && ranges.is_empty() {
        return base;
    }
    let navigation = |shown, budget| {
        let mut nav = query_navigation(ranges, shown, budget);
        if has_diff
            && let Some(diff) = format_omitted_diff_nav(full_body, shown, budget - nav.len())
        {
            nav.push_str(&diff);
        }
        (!nav.is_empty()).then_some(nav)
    };
    let nav_budget = (bytes.min(chars) / 4).min(512);
    let initial_seen = matched_prefix_lines(full_body, &base);
    let Some(initial_nav) = navigation(initial_seen, nav_budget) else {
        return base;
    };
    let combined_initial = match hint {
        Some(h) => format!("{initial_nav}{h}"),
        None => initial_nav,
    };
    let with_nav = render_spilled_preview(Some(&combined_initial), chars, bytes, |c, b| {
        continuation::preview(full_body, c, b)
    });
    let final_seen = matched_prefix_lines(full_body, &with_nav);
    if final_seen == initial_seen {
        return with_nav;
    }
    // Recompute line numbers and omitted counts against the shrunk prefix while keeping
    // the suffix within the same budget so `read_slices` start_line stays exact.
    let refined_budget = combined_initial
        .len()
        .saturating_sub(hint.map_or(0, str::len))
        .min(nav_budget);
    let Some(refined_nav) = navigation(final_seen, refined_budget) else {
        return base;
    };
    let combined_refined = match hint {
        Some(h) => format!("{refined_nav}{h}"),
        None => refined_nav,
    };
    render_spilled_preview(Some(&combined_refined), chars, bytes, |c, b| {
        continuation::preview(full_body, c, b)
    })
}

#[cfg(test)]
mod diff_nav_tests {
    use super::*;

    #[test]
    fn spill_keeps_a_locator_when_only_the_query_header_fits() {
        let ranges = [(1, 5), (7, 10), (12, 12)];
        assert_eq!(
            query_navigation(&ranges, 7, 100),
            "\n[spill Q2 L7-10, Q3 L12-12]"
        );
        assert_eq!(query_navigation(&ranges, 8, 100), "\n[spill Q3 L12-12]");
        assert!(query_navigation(&ranges, 12, 100).is_empty());
    }
    use crate::parse::types::ExecutedQuerySection;
    use agyrs_core::continuation::Coverage;

    #[test]
    fn finalize_batch_search_output_attaches_omitted_diff_nav_on_spill() {
        let mut diff = String::from("## Query 1 [git] diff\n");
        for idx in 0..8 {
            diff.push_str(&format!(
                "diff --git a/crates/mod_{idx}.rs b/crates/mod_{idx}.rs\n\
                 index 1111111..2222222 100644\n\
                 --- a/crates/mod_{idx}.rs\n\
                 +++ b/crates/mod_{idx}.rs\n\
                 @@ -1,2 +1,12 @@\n"
            ));
            for line in 0..12 {
                diff.push_str(&format!(
                    "+pub fn item_{idx}_{line}() -> usize {{ {line} }}\n"
                ));
            }
        }
        let section = ExecutedQuerySection {
            header: "## Query 1 [git] diff".to_string(),
            text: diff.clone(),
            is_error: false,
            content_result: None,
            coverage: Coverage::default(),
            result_page: None,
        };
        let cwd = std::env::temp_dir();
        let config = ToolRuntimeConfig {
            spill_enabled: true,
            spill_max_chars: 65_536,
            ..ToolRuntimeConfig::default()
        };
        let out = finalize_batch_search_output(&mut [section], &cwd, 1_400, 1_800, &config);
        assert!(!out.is_error);
        assert!(
            out.text.contains("[omitted diff ("),
            "spilled git diff must include omitted file navigation: {}",
            out.text
        );
        assert!(
            out.text.contains("crates/mod_1.rs +"),
            "split file must appear in omitted diff navigation: {}",
            out.text
        );
        assert!(
            out.text.contains("crates/mod_2.rs +12 -0 L"),
            "omitted diff navigation must include file stats and spill line number: {}",
            out.text
        );
        let meta = out.structured_content.expect("spill continuation metadata");
        let slice = &meta["cursor"]["arguments"]["slices"][0];
        let spill_path = slice["path"].as_str().expect("spill path");
        let start_line = slice["start_line"].as_u64().expect("start_line") as usize;
        let spilled_lines: Vec<String> = std::fs::read_to_string(spill_path)
            .expect("read spilled file")
            .lines()
            .map(str::to_owned)
            .collect();
        // Extract `crates/mod_2.rs +12 -0 L<N>` and verify line N in the spilled file is its header.
        let marker = "crates/mod_2.rs +12 -0 L";
        let pos = out.text.find(marker).expect("mod_2 marker") + marker.len();
        let line_no: usize = out.text[pos..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .expect("parse L line number");
        assert!(
            line_no >= start_line,
            "omitted file line {line_no} must be at or after continuation start_line {start_line}"
        );
        assert_eq!(
            spilled_lines[line_no - 1],
            "diff --git a/crates/mod_2.rs b/crates/mod_2.rs"
        );
    }
}
