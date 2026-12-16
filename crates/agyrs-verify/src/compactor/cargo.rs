//! Keep libtest target counts and actual panic values together on small screens.

use super::{
    BlockSlots, fits, is_rust_panic_header, render_indices_with, rendered_indices_bytes_with,
};
use crate::log_rules::{CargoTestResult, parse_cargo_target_result};
use std::collections::BTreeSet;
use std::fmt::Write;

pub(super) fn pack_tight(
    lines: &[String],
    slots: &[BlockSlots],
    anchors: &BTreeSet<usize>,
    (chars, bytes): (usize, usize),
) -> Option<String> {
    if !anchors
        .iter()
        .any(|&i| lines[i].starts_with("test result: FAILED."))
    {
        return None;
    }
    let mut core = BTreeSet::new();
    let mut panic = false;
    for slot in slots {
        let header = lines[slot.header].trim();
        if is_rust_panic_header(header) {
            panic = true;
        } else if !(header.starts_with("test ") && header.ends_with(" ... FAILED")) {
            // Mixed runners or independent compiler errors need the general packer.
            return None;
        }
        core.insert(slot.header);
        core.extend(slot.primary.iter().chain(&slot.diffs).copied());
    }
    if !panic {
        return None;
    }
    // Prefer the ordinary rendering when its anchors plus complete assertions fit.
    let full: Vec<_> = core.union(anchors).copied().collect();
    if rendered_indices_bytes_with(lines, &full, true, true) <= bytes
        && fits(&render_indices_with(lines, &full, true, true), chars, bytes)
    {
        return None;
    }

    let selected: Vec<_> = core.into_iter().collect();
    let mut text = render_indices_with(lines, &selected, false, true);
    let diagnostic_end = text.len();
    text.push_str("\nCargo results (excerpt)");
    let (mut targets, mut empty) = (0usize, 0usize);
    let mut total = CargoTestResult::default();
    for &index in anchors {
        let line = lines[index].trim();
        let Some(result) = line.strip_prefix("test result: ") else {
            continue;
        };
        let target = parse_cargo_target_result(line)?;
        let zero = target.passed == 0 && target.failed == 0 && target.measured == 0;
        targets += 1;
        empty += usize::from(zero);
        total.failed = total.failed.checked_add(target.failed)?;
        total.ignored = total.ignored.checked_add(target.ignored)?;
        total.filtered = total.filtered.checked_add(target.filtered)?;
        if text.len() > bytes {
            continue;
        }
        let (status, counts) = result.split_once(". ")?;
        let mut fields = Vec::new();
        if zero {
            fields.push("0 tests");
        }
        fields.extend(
            counts
                .split("; ")
                .filter(|field| !field.starts_with("0 ") && !field.starts_with("finished in ")),
        );
        let _ = write!(text, "\n{status}. {}", fields.join(", "));
    }
    if !fits(&text, chars, bytes) {
        // Ordinary passing targets may already be folded away. Summarize only
        // retained rows and never present their pass count as a workspace total.
        text.truncate(diagnostic_end);
        let _ = write!(
            text,
            "\nCargo excerpt ({targets} targets, {empty} with 0 tests)\n{} failed",
            total.failed
        );
        if total.ignored > 0 {
            let _ = write!(text, ", {} ignored", total.ignored);
        }
        if total.filtered > 0 {
            let _ = write!(text, ", {} filtered out", total.filtered);
        }
    }
    fits(&text, chars, bytes).then_some(text)
}
