//! UTF-8 safe truncation and water-filling budget allocators.

use crate::ToolOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncateMode {
    Head,
    HeadTail,
}

/// Returns the longest UTF-8 prefix of `text` whose byte length is `<= max_bytes`.
pub fn slice_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 || text.is_empty() {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Returns the longest UTF-8 suffix of `text` whose byte length is `<= max_bytes`.
pub fn slice_utf8_bytes_tail(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 || text.is_empty() {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Returns the prefix of `text` containing at most `max_chars` Unicode scalar values.
pub fn slice_safe_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 || text.is_empty() {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// Returns the suffix of `text` containing at most `max_chars` Unicode scalar values.
pub fn slice_safe_chars_tail(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 || text.is_empty() {
        return "";
    }
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text;
    }
    let skip = total_chars - max_chars;
    match text.char_indices().nth(skip) {
        Some((byte_idx, _)) => &text[byte_idx..],
        None => "",
    }
}

#[derive(Clone, Copy)]
enum BudgetUnit {
    Bytes,
    Chars,
}

impl BudgetUnit {
    fn len(self, text: &str) -> usize {
        match self {
            Self::Bytes => text.len(),
            Self::Chars => text.chars().count(),
        }
    }

    fn slice_head(self, text: &str, max: usize) -> &str {
        match self {
            Self::Bytes => slice_utf8_bytes(text, max),
            Self::Chars => slice_safe_chars(text, max),
        }
    }

    fn slice_tail(self, text: &str, max: usize) -> &str {
        match self {
            Self::Bytes => slice_utf8_bytes_tail(text, max),
            Self::Chars => slice_safe_chars_tail(text, max),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bytes => "bytes",
            Self::Chars => "chars",
        }
    }

    fn min_notice_limit(self) -> usize {
        match self {
            Self::Bytes => 56,
            Self::Chars => 48,
        }
    }
}

fn truncate_with_notice(text: &str, max: usize, unit: BudgetUnit) -> String {
    if max == 0 {
        return String::new();
    }
    let total = unit.len(text);
    if total <= max {
        return text.to_string();
    }
    if max < unit.min_notice_limit() {
        return if max <= 3 {
            unit.slice_head(text, max).to_string()
        } else {
            format!("{}...", unit.slice_head(text, max - 3))
        };
    }

    let label = unit.label();
    let max_notice = format!("\n... [truncated: showed {total} of {total} {label}]").len();
    let cutoff = max.saturating_sub(max_notice);
    if cutoff < 8 {
        return format!("{}...", unit.slice_head(text, max - 3));
    }
    let mut slice = unit.slice_head(text, cutoff);
    if let Some(last_nl) = slice.rfind('\n')
        && unit.len(&slice[..last_nl]) * 10 > cutoff * 6
    {
        slice = &slice[..last_nl];
    }
    let shown = unit.len(slice);
    let result = format!("{slice}\n... [truncated: showed {shown} of {total} {label}]");
    if unit.len(&result) <= max {
        result
    } else {
        unit.slice_head(&result, max).to_string()
    }
}

fn truncate_head_tail_with_notice(text: &str, max: usize, unit: BudgetUnit) -> String {
    if max == 0 {
        return String::new();
    }
    let total = unit.len(text);
    if total <= max {
        return text.to_string();
    }
    if max < 120 {
        return truncate_with_notice(text, max, unit);
    }

    let label = unit.label();
    let max_marker =
        format!("\n... [truncated: folded {total} middle {label}; total {total} {label}] ...\n")
            .len();
    let content_budget = max.saturating_sub(max_marker);
    if content_budget < 40 {
        return truncate_with_notice(text, max, unit);
    }

    let head_budget = ((content_budget * 38) / 100).max(16);
    let tail_budget = content_budget.saturating_sub(head_budget).max(24);

    let mut head = unit.slice_head(text, head_budget);
    if let Some(last_nl) = head.rfind('\n')
        && unit.len(&head[..last_nl]) * 2 > head_budget
    {
        head = &head[..last_nl];
    }

    let mut tail = unit.slice_tail(text, tail_budget);
    if let Some(first_nl) = tail.find('\n')
        && unit.len(&tail[first_nl + 1..]) * 2 > tail_budget
    {
        tail = &tail[first_nl + 1..];
    }

    let omitted = total.saturating_sub(unit.len(head) + unit.len(tail)).max(1);
    let marker =
        format!("\n... [truncated: folded {omitted} middle {label}; total {total} {label}] ...\n");
    let result = format!("{head}{marker}{tail}");
    if unit.len(&result) <= max {
        result
    } else {
        truncate_with_notice(&result, max, unit)
    }
}

pub fn truncate_with_byte_notice(text: &str, max_bytes: usize) -> String {
    truncate_with_notice(text, max_bytes, BudgetUnit::Bytes)
}

/// Truncates `text` to `<= max_bytes` UTF-8 bytes, breaking at a newline when possible
/// and appending `\n{marker}`.
pub fn truncate_with_byte_marker(text: &str, max_bytes: usize, marker: &str) -> String {
    if max_bytes == 0 || text.is_empty() {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= marker.len().saturating_add(1) {
        return slice_utf8_bytes(text, max_bytes).to_string();
    }
    let cutoff = max_bytes - marker.len() - 1;
    let mut trimmed = slice_utf8_bytes(text, cutoff);
    if let Some(last_nl) = trimmed.rfind('\n')
        && last_nl.saturating_mul(10) > cutoff.saturating_mul(6)
    {
        trimmed = &trimmed[..last_nl];
    }
    let result = format!("{trimmed}\n{marker}");
    if result.len() <= max_bytes {
        result
    } else {
        slice_utf8_bytes(&result, max_bytes).to_string()
    }
}

pub fn truncate_head_tail_with_byte_notice(text: &str, max_bytes: usize) -> String {
    truncate_head_tail_with_notice(text, max_bytes, BudgetUnit::Bytes)
}

pub fn truncate_with_char_notice(text: &str, max_chars: usize) -> String {
    truncate_with_notice(text, max_chars, BudgetUnit::Chars)
}

pub fn truncate_head_tail_with_char_notice(text: &str, max_chars: usize) -> String {
    truncate_head_tail_with_notice(text, max_chars, BudgetUnit::Chars)
}

/// Pure water-filling budget allocator: items smaller than the current fair share keep their
/// exact size and donate unused share to larger items.
pub fn compute_water_fill_budgets(sizes: &[usize], total_budget: usize) -> Vec<usize> {
    if sizes.is_empty() {
        return Vec::new();
    }
    let mut budgets = vec![0usize; sizes.len()];
    if total_budget == 0 {
        return budgets;
    }

    let mut order: Vec<(usize, usize)> = sizes.iter().copied().enumerate().collect();
    order.sort_by_key(|&(idx, size)| (size, idx));

    let mut remaining_budget = total_budget;
    for (i, &(idx, size)) in order.iter().enumerate() {
        let remaining_count = order.len() - i;
        let share = remaining_budget / remaining_count;
        if size <= share {
            budgets[idx] = size;
            remaining_budget -= size;
        } else {
            for (j, &(rem_idx, _)) in order[i..].iter().enumerate() {
                let rem = order.len() - (i + j);
                let alloc = remaining_budget / rem;
                budgets[rem_idx] = alloc;
                remaining_budget -= alloc;
            }
            break;
        }
    }
    budgets
}

/// Water-filling with guaranteed per-item floors when total floors fit within `total_budget`.
pub fn compute_floored_water_fill_budgets(
    raw_lens: &[usize],
    floors: &[usize],
    total_budget: usize,
) -> Vec<usize> {
    let clamped_floors: Vec<usize> = raw_lens
        .iter()
        .zip(floors.iter())
        .map(|(&len, &floor)| len.min(floor))
        .collect();
    let floor_sum: usize = clamped_floors.iter().sum();
    if floor_sum > total_budget {
        return compute_water_fill_budgets(raw_lens, total_budget);
    }
    let surplus_demands: Vec<usize> = raw_lens
        .iter()
        .zip(clamped_floors.iter())
        .map(|(&len, &floor)| len.saturating_sub(floor))
        .collect();
    let surplus_alloc = compute_water_fill_budgets(&surplus_demands, total_budget - floor_sum);
    clamped_floors
        .into_iter()
        .zip(surplus_alloc)
        .map(|(f, s)| f + s)
        .collect()
}

fn fit_sections_by_unit(
    sections: &[String],
    limit: usize,
    separator: &str,
    mode: TruncateMode,
    unit: BudgetUnit,
) -> (Vec<String>, String) {
    let trunc = |s: &str, cap: usize| match mode {
        TruncateMode::Head => truncate_with_notice(s, cap, unit),
        TruncateMode::HeadTail => truncate_head_tail_with_notice(s, cap, unit),
    };
    let sep_total = unit.len(separator) * sections.len().saturating_sub(1);
    if sep_total >= limit {
        let joined = sections.join(separator);
        let fitted = trunc(&joined, limit);
        return (Vec::new(), fitted);
    }
    let lens: Vec<usize> = sections.iter().map(|s| unit.len(s)).collect();
    let budgets = compute_water_fill_budgets(&lens, limit - sep_total);
    let fitted_sections: Vec<String> = sections
        .iter()
        .zip(budgets)
        .map(|(sec, b)| trunc(sec, b))
        .collect();
    let joined = fitted_sections.join(separator);
    let final_str = if unit.len(&joined) <= limit {
        joined
    } else {
        trunc(&joined, limit)
    };
    (fitted_sections, final_str)
}

pub fn fit_sections_to_budget(
    sections: &[String],
    max_chars: usize,
    separator: &str,
    mode: TruncateMode,
) -> String {
    if sections.is_empty() || max_chars == 0 {
        return String::new();
    }
    let joined = sections.join(separator);
    if joined.chars().count() <= max_chars {
        return joined;
    }
    fit_sections_by_unit(sections, max_chars, separator, mode, BudgetUnit::Chars).1
}

pub fn fit_sections_to_byte_budget(
    sections: &[String],
    max_chars: usize,
    max_bytes: usize,
    separator: &str,
    mode: TruncateMode,
) -> String {
    if sections.is_empty() || max_chars == 0 || max_bytes == 0 {
        return String::new();
    }
    let char_fitted = fit_sections_to_budget(sections, max_chars, separator, mode);
    if char_fitted.len() <= max_bytes {
        return char_fitted;
    }
    let (byte_sections, mut fitted) =
        fit_sections_by_unit(sections, max_bytes, separator, mode, BudgetUnit::Bytes);
    if fitted.chars().count() > max_chars {
        fitted = if !byte_sections.is_empty() {
            fit_sections_to_budget(&byte_sections, max_chars, separator, mode)
        } else {
            match mode {
                TruncateMode::Head => truncate_with_char_notice(&fitted, max_chars),
                TruncateMode::HeadTail => truncate_head_tail_with_char_notice(&fitted, max_chars),
            }
        };
    }
    if fitted.len() > max_bytes {
        fitted = match mode {
            TruncateMode::Head => truncate_with_byte_notice(&fitted, max_bytes),
            TruncateMode::HeadTail => truncate_head_tail_with_byte_notice(&fitted, max_bytes),
        };
    }
    if fitted.chars().count() > max_chars {
        fitted = match mode {
            TruncateMode::Head => truncate_with_char_notice(&fitted, max_chars),
            TruncateMode::HeadTail => truncate_head_tail_with_char_notice(&fitted, max_chars),
        };
    }
    fitted
}

/// Strictly enforces both `max_chars` (Unicode scalar count) and `max_bytes` (UTF-8 byte cap).
pub fn enforce_char_and_byte_budget(text: &str, max_chars: usize, max_bytes: usize) -> String {
    if max_chars == 0 || max_bytes == 0 {
        return String::new();
    }
    let mut out = if text.chars().count() > max_chars {
        truncate_with_char_notice(text, max_chars)
    } else {
        text.to_string()
    };
    if out.len() > max_bytes {
        out = truncate_with_byte_notice(&out, max_bytes);
    }
    if out.chars().count() > max_chars {
        out = truncate_with_char_notice(&out, max_chars);
    }
    out
}

/// Ensures `output.text` never exceeds `max_bytes` UTF-8 bytes.
pub fn clamp_output_to_bytes(mut output: ToolOutput, max_bytes: usize) -> ToolOutput {
    if output.text.len() > max_bytes {
        output.text = truncate_with_byte_notice(&output.text, max_bytes);
    }
    output
}

/// Matches standard ANSI CSI, OSC, and 2-byte ESC escape sequences at the start of `rest`.
/// Returns the matched byte length (always ending on an ASCII UTF-8 boundary).
fn match_ansi_escape_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() < 2 || bytes[0] != 0x1B {
        return None;
    }

    match bytes[1] {
        // CSI: ESC '[' [0-?]* [ -/]* [@-~]
        b'[' => {
            let mut i = 2;
            while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
                i += 1;
            }
            while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7E).contains(&bytes[i]) {
                Some(i + 1)
            } else {
                None
            }
        }
        // OSC: ESC ']' [^\x07\x1B]* (\x07 | ESC '\\')
        b']' => {
            let mut i = 2;
            while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1B {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == 0x07 {
                Some(i + 1)
            } else if i + 1 < bytes.len() && bytes[i] == 0x1B && bytes[i + 1] == b'\\' {
                Some(i + 2)
            } else {
                None
            }
        }
        // 2-byte ESC sequences: ESC [@-Z\\-_]
        0x40..=0x5A | 0x5C..=0x5F => Some(2),
        _ => None,
    }
}

/// Strips ANSI CSI, OSC, and 2-byte ESC escape sequences from `text`.
pub fn strip_ansi(text: &str) -> String {
    if !text.as_bytes().contains(&0x1B) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == 0x1B
            && let Some(skip_len) = match_ansi_escape_len(&text[i..])
        {
            i += skip_len;
            continue;
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Conservative UTF-8 byte overhead reserved for the JSON-RPC `tools/call` envelope
/// (`{"jsonrpc":"2.0","id":...,"result":{"content":[{"type":"text","text":""}],"isError":false,"resultType":"complete"}}`).
pub const MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES: usize = 192;

/// Computes the exact UTF-8 byte length of `serde_json::to_string(text)` (including outer quotes)
/// without allocating.
pub fn json_string_encoded_len(text: &str) -> usize {
    let mut total = 2usize;
    for &b in text.as_bytes() {
        total += match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6, // \u00XX
            _ => 1,
        };
    }
    total
}

/// Returns the longest UTF-8 prefix of `text` whose JSON-encoded byte length (including quotes)
/// is `<= max_json_bytes`.
pub fn slice_prefix_for_json_budget(text: &str, max_json_bytes: usize) -> &str {
    if max_json_bytes <= 2 || text.is_empty() {
        return "";
    }
    let mut encoded = 2usize;
    let mut last_valid_end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_encoded = if ch.is_ascii() {
            match ch as u8 {
                b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
                0x00..=0x1f => 6,
                _ => 1,
            }
        } else {
            ch.len_utf8()
        };
        if encoded.saturating_add(ch_encoded) > max_json_bytes {
            break;
        }
        encoded += ch_encoded;
        last_valid_end = idx + ch.len_utf8();
    }
    &text[..last_valid_end]
}

/// Clamps `out.text` so the serialized MCP JSON-RPC `tools/call` response stays within
/// `max_wire_bytes` UTF-8 bytes even when source code contains dense quotes/backslashes/newlines.
pub fn clamp_tool_output_to_wire_bytes(mut out: ToolOutput, max_wire_bytes: usize) -> ToolOutput {
    if max_wire_bytes == 0 {
        out.text.clear();
        return out;
    }
    let structured_overhead = out
        .structured_content
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok())
        .map_or(0, |s| s.len().saturating_add(24));
    let mut fixed_overhead =
        MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES.saturating_add(structured_overhead);
    let current_encoded = json_string_encoded_len(&out.text);
    if current_encoded.saturating_add(fixed_overhead) <= max_wire_bytes {
        return out;
    }

    // If structuredContent alone consumes almost the entire wire budget, drop it so `out.text`
    // stays readable and the serialized JSON-RPC response still fits within `max_wire_bytes`.
    if out.structured_content.is_some() && fixed_overhead.saturating_add(128) > max_wire_bytes {
        out.structured_content = None;
        fixed_overhead = MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES;
        if current_encoded.saturating_add(fixed_overhead) <= max_wire_bytes {
            return out;
        }
    }

    let text_json_budget = max_wire_bytes.saturating_sub(fixed_overhead);
    if text_json_budget <= 2 {
        out.text.clear();
        return out;
    }

    const WIRE_NOTICE: &str = "\n... [truncated for wire budget]";
    let notice_extra = json_string_encoded_len(WIRE_NOTICE).saturating_sub(2);
    if text_json_budget > notice_extra + 16 {
        let prefix_budget = text_json_budget.saturating_sub(notice_extra);
        let mut prefix = slice_prefix_for_json_budget(&out.text, prefix_budget);
        if let Some(last_nl) = prefix.rfind('\n')
            && last_nl * 10 > prefix.len() * 6
        {
            prefix = &prefix[..last_nl];
        }
        let candidate = format!("{prefix}{WIRE_NOTICE}");
        if json_string_encoded_len(&candidate) <= text_json_budget {
            out.text = candidate;
            return out;
        }
    }

    out.text = slice_prefix_for_json_budget(&out.text, text_json_budget).to_string();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_and_cjk_truncation_stays_valid_and_within_budget() {
        let s = "🚀中文测试行\n".repeat(400);
        let t1 = truncate_with_byte_notice(&s, 512);
        assert!(t1.len() <= 512);
        let t2 = truncate_head_tail_with_byte_notice(&s, 512);
        assert!(t2.len() <= 512);
        assert!(t2.contains("folded"));
    }

    #[test]
    fn water_fill_donates_unused_budget() {
        let budgets = compute_water_fill_budgets(&[10, 200, 200], 100);
        assert_eq!(budgets, vec![10, 45, 45]);
        let floored = compute_floored_water_fill_budgets(&[100, 100], &[60, 10], 100);
        assert_eq!(floored, vec![75, 25]);
    }

    #[test]
    fn strip_ansi_removes_csi_osc_and_two_byte_escapes() {
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(strip_ansi("\x1b[31merr\x1b[0m ok"), "err ok");
        assert_eq!(
            strip_ansi("\x1b]0;title\x07hi\x1b]8;;https://example.com\x1b\\link"),
            "hilink"
        );
    }

    #[test]
    fn fit_sections_to_byte_budget_enforces_max_chars_when_separator_exceeds_max_bytes() {
        let sections = vec!["abcdef".to_string(), "gh".to_string()];
        for mode in [TruncateMode::Head, TruncateMode::HeadTail] {
            let out = fit_sections_to_byte_budget(&sections, 4, 5, "中中", mode);
            assert!(
                out.chars().count() <= 4 && out.len() <= 5,
                "mode={mode:?} violated budget: out={out:?}"
            );
        }
    }

    #[test]
    fn json_wire_budget_clamp_accounts_for_dense_escapes_and_utf8() {
        let samples = [
            "",
            "plain ascii",
            "\"quotes\" and \\backslashes\\\n\t\r\x00\x01\x08\x0c\x1f",
            "中文🚀\"quoted\\line\"\n",
        ];
        for s in samples {
            let exact = serde_json::to_string(s).expect("serialize").len();
            assert_eq!(json_string_encoded_len(s), exact, "mismatch for {s:?}");
        }

        // 8,400 raw bytes of dense quotes+newlines expand past 10 KB in JSON without wire clamping.
        let dense = "\"\\\"\n中文🚀".repeat(600);
        assert!(dense.len() <= 9_800);
        let clamped = clamp_tool_output_to_wire_bytes(ToolOutput::ok(dense), 9_800);
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 999999,
            "result": {
                "content": [{ "type": "text", "text": clamped.text }],
                "isError": clamped.is_error,
                "resultType": "complete",
            }
        })
        .to_string();
        assert!(
            frame.len() <= 9_800,
            "wire frame exceeded 9800 bytes: {}",
            frame.len()
        );
        assert!(clamped.text.contains("[truncated for wire budget]"));

        // Short outputs pass through untouched.
        let short = clamp_tool_output_to_wire_bytes(ToolOutput::ok("short ok"), 9_800);
        assert_eq!(short.text, "short ok");

        // Oversized structuredContent must be dropped instead of blanking out.text and overflowing.
        let mut with_huge_structured = ToolOutput::ok("primary error message");
        with_huge_structured.structured_content =
            Some(serde_json::json!({ "blob": "x".repeat(12_000) }));
        let clamped_structured = clamp_tool_output_to_wire_bytes(with_huge_structured, 9_800);
        assert!(clamped_structured.structured_content.is_none());
        assert_eq!(clamped_structured.text, "primary error message");
    }

    #[test]
    fn truncate_with_byte_marker_preserves_long_line_instead_of_collapsing_to_header() {
        let long_second_line = "Project:\n  - package.json (demo) scripts: build, test, lint, format, typecheck, bench, release, publish";
        let out = truncate_with_byte_marker(long_second_line, 90, "  ... [project capped]");
        assert!(out.len() <= 90, "exceeded max_bytes: {}", out.len());
        assert!(out.ends_with("\n  ... [project capped]"), "out={out:?}");
        assert!(
            out.contains("package.json (demo)"),
            "single oversized line must not collapse to header only: {out:?}"
        );

        let multi = "line1: alpha\nline2: bravo\nline3: charlie\nline4: delta-overflow-tail";
        assert_eq!(
            truncate_with_byte_marker(multi, 56, "..."),
            "line1: alpha\nline2: bravo\nline3: charlie\n..."
        );

        let cjk = format!(
            "Git: branch `main`\nModified (1): {}",
            "中文路径🚀/".repeat(20)
        );
        let capped_cjk = truncate_with_byte_marker(&cjk, 96, "  ... [git capped]");
        assert!(capped_cjk.len() <= 96);
        assert!(capped_cjk.contains("Modified (1): 中文路径🚀/"));
        assert!(capped_cjk.ends_with("\n  ... [git capped]"));

        assert_eq!(truncate_with_byte_marker("short", 20, "..."), "short");
        assert_eq!(truncate_with_byte_marker("abcdef", 0, "..."), "");
        assert_eq!(truncate_with_byte_marker("abcdef", 4, "..."), "abcd");
    }
}
