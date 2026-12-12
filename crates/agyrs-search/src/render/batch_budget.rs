//! Multi-query floored water-filling budget allocation, broad-scan tip, and hard UTF-8 ceiling.

use super::budget_pack::format_budgeted_content_section;
use crate::parse::paging::{
    attach_text_cursor_if_fits, format_text_cursor, render_spilled_preview, text_cursor_overflows,
};
use crate::parse::types::{ExecutedQuerySection, measure_cost};
use agyrs_core::budget::{
    TruncateMode, compute_floored_water_fill_budgets, fit_sections_to_byte_budget,
    truncate_with_byte_notice, truncate_with_char_notice,
};
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use std::path::Path;

const BROAD_SCAN_TIP: &str = "\n... [tip: for broad scans, use output_mode: \"summary\", \"files_with_matches\", or \"count\"]";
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
    let (text, all_failed, _) =
        format_batch_search_output_with_status(executed, max_chars, inline_max_bytes);
    (text, all_failed)
}

pub fn format_batch_search_output_with_status(
    executed: &[ExecutedQuerySection],
    max_chars: usize,
    inline_max_bytes: usize,
) -> (String, bool, bool) {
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
    let sections = apply_section_budgets(executed, target_chars, target_bytes, separator);
    let mut body = fit_sections_to_byte_budget(
        &sections,
        target_chars,
        target_bytes,
        separator,
        TruncateMode::Head,
    );
    if reserve_tip
        && !body.contains(INLINE_OUTPUT_MODE_HINT)
        && body.chars().count() + tip.chars <= body_max_chars
        && body.len() + tip.bytes <= body_max_bytes
    {
        body.push_str(BROAD_SCAN_TIP);
    }

    let mut final_text = format!("{body}{partial_note}");
    let mut was_truncated = over_budget || final_text.contains("... [truncated");
    if final_text.len() > inline_max_bytes {
        final_text = truncate_with_byte_notice(&final_text, inline_max_bytes);
        was_truncated = true;
    }
    (final_text, all_failed, was_truncated)
}

pub(crate) fn finalize_batch_search_output(
    final_executed: &[ExecutedQuerySection],
    validated_cwd: &Path,
    max_chars: usize,
    inline_max_bytes: usize,
    config: &ToolRuntimeConfig,
) -> ToolOutput {
    let result_page = final_executed
        .first()
        .and_then(|section| section.result_page.clone());
    let (text, all_failed, was_truncated) =
        format_batch_search_output_with_status(final_executed, max_chars, inline_max_bytes);
    let metadata = result_page.unwrap_or_else(|| {
        agyrs_core::continuation::end(
            !was_truncated
                && !final_executed
                    .iter()
                    .any(|section| section.is_error || section.header.ends_with(" [partial]")),
        )
    });
    let wire_overflow = config.spill_enabled
        && agyrs_core::spill::exceeds_wire_budget(
            &text,
            inline_max_bytes.saturating_sub(agyrs_core::continuation::overhead(&metadata)),
        );
    let cursor_overflow = config.spill_enabled
        && text_cursor_overflows(&text, &metadata, max_chars, inline_max_bytes);
    if !all_failed && config.spill_enabled && (was_truncated || wire_overflow || cursor_overflow) {
        let spill_chars = config.spill_max_chars.max(1);
        let spill_bytes = spill_chars.saturating_mul(4).max(inline_max_bytes);
        let (full_text, _, _) =
            format_batch_search_output_with_status(final_executed, spill_chars, spill_bytes);
        if (full_text != text || wire_overflow || cursor_overflow)
            && let Some(spilled) =
                agyrs_core::spill::spill_large_output("batch_search", validated_cwd, &full_text)
        {
            let next_results =
                metadata["cursor"].is_object() && full_text.starts_with(&final_executed[0].text);
            let hint = next_results
                .then(|| format_text_cursor(&metadata))
                .flatten();
            let limit = if next_results {
                inline_max_bytes.saturating_sub(agyrs_core::continuation::overhead(&metadata))
            } else {
                inline_max_bytes
            };
            let mut output = spilled.paged_output(&full_text, limit, |limit| {
                agyrs_core::spill::pack_spilled_output(
                    max_chars,
                    limit,
                    &spilled,
                    |chars, bytes| {
                        render_spilled_preview(hint.as_deref(), chars, bytes, |c, b| {
                            format_batch_search_output_with_status(final_executed, c, b).0
                        })
                    },
                )
            });
            if next_results && let Some(page) = &mut output.structured_content {
                page["next_results"] = metadata;
            }
            return output;
        }
    }
    if all_failed {
        ToolOutput::err(text)
    } else {
        let clipped = metadata["cursor"].is_object() && !text.starts_with(&final_executed[0].text);
        let structured = if wire_overflow || clipped {
            agyrs_core::continuation::end(false)
        } else {
            metadata
        };
        let text = attach_text_cursor_if_fits(text, &structured, max_chars, inline_max_bytes);
        ToolOutput {
            text,
            is_error: false,
            structured_content: Some(structured),
        }
    }
}
