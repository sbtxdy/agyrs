//! Shared prefixes and spill previews for static analysis reports.
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::spill::{pack_spilled_output, spill_large_output};
use serde_json::Value;
use std::path::Path;

pub(super) const STATIC_PREFIX: &str = "[static] ";
pub(super) const PARTIAL_PREFIX: &str = "[static] [partial] ";

pub(super) fn spill_preview(
    text: &str,
    metadata: &mut Value,
    cwd: &Path,
    max_chars: usize,
    wire_limit: usize,
    preview: fn(&str, usize, usize) -> String,
) -> Option<String> {
    let spilled = spill_large_output("analyze", &canonicalize_best_effort(cwd), text)?;
    let page = spilled.paged_output(text, wire_limit, |limit| {
        pack_spilled_output(max_chars, limit, &spilled, |chars, bytes| {
            preview(text, chars, bytes)
        })
    });
    if let Some(Value::Object(cursor)) = page.structured_content {
        metadata
            .as_object_mut()
            .expect("continuation metadata")
            .extend(cursor);
    }
    Some(page.text)
}
