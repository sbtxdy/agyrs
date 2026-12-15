//! Fit pack blocks and source spans together, before the host clamps the result.
use super::PackRequest;
use super::collect::CollectResult;
use super::format::{self, SourceBlock};
use crate::output::{PARTIAL_PREFIX, STATIC_PREFIX, spill_preview};
use crate::workspace_io::DualBudget;
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, clamp_tool_output_to_wire_bytes,
    slice_prefix_for_json_budget,
};
use agyrs_core::continuation;
use agyrs_core::spill::exceeds_wire_budget;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use std::path::Path;

pub(super) fn render(
    result: &CollectResult,
    request: &PackRequest,
    cwd: &Path,
    config: ToolRuntimeConfig,
    mut budget: DualBudget,
    analyze: bool,
) -> (ToolOutput, Vec<SourceBlock>) {
    let inline = config.inline_max_bytes;
    let max_chars = request.max_chars.unwrap_or(inline);
    let mut can_spill = analyze && config.spill_enabled;
    if can_spill && config.spill_max_chars > inline && max_chars >= inline {
        budget = DualBudget::new(config.spill_max_chars, config.spill_max_chars);
    }
    if analyze {
        budget = budget.sub(PARTIAL_PREFIX);
    }

    loop {
        let (report, offsets) = format::render(result, request.compress, budget, false);
        let prefix = if !analyze {
            ""
        } else if report.coverage.complete() {
            STATIC_PREFIX
        } else {
            PARTIAL_PREFIX
        };
        let mut output = report.into_output();
        output
            .text
            .insert_str(0, &prefix[..prefix.len().min(max_chars)]);
        let metadata = output.structured_content.as_mut().expect("pack coverage");
        let wire_limit = inline.saturating_sub(continuation::overhead(metadata));
        if !exceeds_wire_budget(&output.text, wire_limit) {
            return (output, offsets);
        }
        if can_spill {
            let (mut paged, blocks) = format::render(result, request.compress, budget, true);
            paged.text.insert_str(0, prefix);
            if let Some(preview) = spill_preview(&paged.text, metadata, cwd, max_chars, wire_limit)
            {
                output.text = preview;
                return (output, blocks);
            }
            can_spill = false;
        }
        if budget.bytes == 0 {
            return (clamp_tool_output_to_wire_bytes(output, inline), Vec::new());
        }
        // JSON escaping and coverage depend on which blocks fit. Each overflow
        // strictly shrinks the raw budget. Reuse the same collection throughout.
        let json_bytes = wire_limit.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES);
        budget.bytes = slice_prefix_for_json_budget(&output.text, json_bytes)
            .len()
            .saturating_sub(prefix.len());
    }
}
