//! Large-result spill helpers and MCP-escaped body re-packing for `quick_outline`.

use agyrs_core::budget::{json_string_encoded_len, slice_prefix_for_json_budget};
use agyrs_core::spill::{attach_spill_within_wire_budget, spill_large_output};
use std::path::Path;

/// Repacks sections if JSON escaping would cause the transport to clip the rendered result.
pub(crate) fn render_body_with_status(
    max_bytes: usize,
    mcp_response: bool,
    render: impl Fn(usize) -> (String, bool),
) -> (String, bool) {
    let mut raw_budget = max_bytes;
    for _ in 0..3 {
        let (body, degraded) = render(raw_budget);
        if !mcp_response || json_string_encoded_len(&body) - 2 <= max_bytes {
            return (body, degraded);
        }
        raw_budget = slice_prefix_for_json_budget(&body, max_bytes + 2).len();
    }
    // A single raw control byte can occupy six bytes as a JSON escape.
    render(max_bytes / 6)
}

/// Spills the full outline output to a private read-only file when inline rendering degraded.
pub(crate) fn maybe_spill_outline(
    inline_text: String,
    full_text: &str,
    base_cwd: &Path,
    max_chars: usize,
    max_bytes: usize,
) -> agyrs_core::ToolOutput {
    if full_text != inline_text
        && let Some(spilled) = spill_large_output("quick_outline", base_cwd, full_text)
    {
        return spilled.paged_output(full_text, max_bytes, |budget| {
            attach_spill_within_wire_budget(&inline_text, max_chars, budget, &spilled)
        });
    }
    agyrs_core::ToolOutput::ok(inline_text)
}
