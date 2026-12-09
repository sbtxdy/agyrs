//! Non-build structured output digest (`options.digest`) for `exec`, `exec_batch`, and `log_read`:
//! classifies JSON, NDJSON, delimited/aligned tables, Markdown/TOML/YAML outlines, and long logs,
//! rendering a bounded skeleton while preserving the full raw stream behind `log_id`.

use super::ansi::strip_ansi;
use super::channel::OutputChannel;
use super::compact::{
    CapturedStream, DEFAULT_VERIFY_SUMMARY_BYTES, MIN_VERIFY_SUMMARY_BYTES, capture_stream,
    coverage_note, shrink_verify_summary_with,
};
use super::digest_outline::{clip_row, render_text_digest, try_render_outline};
use super::encoding::StreamEncoding;
use super::sanitize::{collapse_bare_cr, has_bare_cr};
use agyrs_core::budget::{compute_water_fill_budgets, slice_safe_chars, truncate_fence_safe_bytes};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;

const MAX_JSON_DEPTH: usize = 4;
const MAX_JSON_KEYS: usize = 12;
const MAX_JSON_STR_CHARS: usize = 80;
const MAX_NDJSON_KEY_SCAN: usize = 2_000;
const MAX_TABLE_COLS: usize = 40;

/// Detected structure class for [`digest_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestKind {
    Json,
    Ndjson,
    Table,
    Outline,
    Text,
}

/// Stream channels and budget options for [`digest_channels_to_budget`].
pub struct DigestChannelsArgs<'a> {
    pub stdout: &'a OutputChannel,
    pub stderr: &'a OutputChannel,
    pub merge_stderr: bool,
    pub include_stdout: bool,
    pub include_stderr: bool,
    pub strip_ansi: bool,
    pub screen_budget: Option<usize>,
    pub encoding: Option<StreamEncoding>,
}

/// Digest raw text into a structured skeleton bounded to `max_bytes` UTF-8 bytes.
pub fn digest_text(raw: &str, max_bytes: usize) -> String {
    classify_and_digest(raw, max_bytes).1
}

/// Classify `raw` and return both the detected [`DigestKind`] and bounded digest text.
pub fn classify_and_digest(raw: &str, max_bytes: usize) -> (DigestKind, String) {
    if max_bytes == 0 || raw.is_empty() {
        return (DigestKind::Text, String::new());
    }
    let normalized = normalize_text(raw);
    let (kind, body) = classify_and_render(&normalized, raw.len(), max_bytes);
    (kind, truncate_fence_safe_bytes(&body, max_bytes))
}

/// Digest captured stdout/stderr channels within `screen_budget`, shrinking iteratively against
/// `measure_wire_len` just like `compact_channels_to_budget`.
pub fn digest_channels_to_budget(
    args: &DigestChannelsArgs<'_>,
    mut measure_wire_len: impl FnMut(&str) -> usize,
) -> Option<String> {
    let stdout_raw = if args.include_stdout {
        capture_digest_stream(args.stdout, args.encoding, args.strip_ansi)
    } else {
        CapturedStream::default()
    };
    let stderr_raw = if args.merge_stderr || !args.include_stderr {
        CapturedStream::default()
    } else {
        capture_digest_stream(args.stderr, args.encoding, args.strip_ansi)
    };
    if stdout_raw.text.is_empty() && stderr_raw.text.is_empty() {
        return None;
    }

    let initial_cap = match args.screen_budget {
        Some(budget) => {
            let upper = budget.saturating_sub(384).max(MIN_VERIFY_SUMMARY_BYTES);
            ((budget * 70) / 100).clamp(MIN_VERIFY_SUMMARY_BYTES, upper)
        }
        None => DEFAULT_VERIFY_SUMMARY_BYTES,
    };

    let coverage = coverage_note(&stdout_raw, &stderr_raw);
    let render = |max_bytes: usize| -> String {
        let mut body = render_dual_digest(
            &stdout_raw.text,
            &stderr_raw.text,
            max_bytes.saturating_sub(coverage.len()),
        );
        body.insert_str(0, &coverage);
        body
    };

    let mut summary = render(initial_cap);
    if let Some(budget) = args.screen_budget {
        let target_envelope = budget.saturating_sub(384).max(MIN_VERIFY_SUMMARY_BYTES);
        let mut probe_cap = initial_cap;
        for _ in 0..3 {
            let wire_len = measure_wire_len(&summary);
            if wire_len <= target_envelope || probe_cap <= MIN_VERIFY_SUMMARY_BYTES {
                break;
            }
            let ratio = target_envelope as f64 / wire_len.max(1) as f64;
            probe_cap = ((probe_cap as f64) * ratio * 0.90)
                .floor()
                .max(MIN_VERIFY_SUMMARY_BYTES as f64) as usize;
            summary = render(probe_cap);
        }
    }
    Some(summary)
}

/// Secondary UTF-8 safe budget trim for `digest` after metadata fields have been attached.
pub fn shrink_digest_with(
    digest: &str,
    budget: usize,
    measure_wire_len: impl FnMut(Option<&str>) -> usize,
) -> Option<Option<String>> {
    shrink_verify_summary_with(digest, budget, measure_wire_len)
}

fn capture_digest_stream(
    ch: &OutputChannel,
    encoding: Option<StreamEncoding>,
    strip: bool,
) -> CapturedStream {
    let mut captured = capture_stream(ch, encoding);
    if strip {
        captured.text = strip_ansi(&captured.text);
    }
    captured
}

fn render_dual_digest(stdout_raw: &str, stderr_raw: &str, max_bytes: usize) -> String {
    match (stdout_raw.is_empty(), stderr_raw.is_empty()) {
        (false, true) => digest_text(stdout_raw, max_bytes),
        (true, false) => format!(
            "[stderr]\n{}",
            digest_text(stderr_raw, max_bytes.saturating_sub(9))
        ),
        (false, false) => {
            const HEADERS: usize = 22; // "[stdout]\n" + "\n\n[stderr]\n"
            let inner = max_bytes.saturating_sub(HEADERS);
            let full_out = digest_text(stdout_raw, inner);
            let full_err = digest_text(stderr_raw, inner);
            let alloc = compute_water_fill_budgets(&[full_out.len(), full_err.len()], inner);
            let out_part = if full_out.len() <= alloc[0] {
                full_out
            } else {
                digest_text(stdout_raw, alloc[0])
            };
            let err_part = if full_err.len() <= alloc[1] {
                full_err
            } else {
                digest_text(stderr_raw, alloc[1])
            };
            let combined = format!("[stdout]\n{out_part}\n\n[stderr]\n{err_part}");
            truncate_fence_safe_bytes(&combined, max_bytes)
        }
        (true, true) => String::new(),
    }
}

fn normalize_text(raw: &str) -> String {
    let lf = raw.replace("\r\n", "\n");
    if has_bare_cr(&lf) {
        collapse_bare_cr(&lf).into_owned()
    } else {
        lf
    }
}

fn classify_and_render(
    normalized: &str,
    raw_bytes: usize,
    max_bytes: usize,
) -> (DigestKind, String) {
    let trimmed = normalized.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        return (DigestKind::Json, render_json_digest(&val, raw_bytes));
    }

    let lines: Vec<&str> = normalized.lines().collect();
    if let Some(ndjson) = try_render_ndjson(&lines, raw_bytes) {
        return (DigestKind::Ndjson, ndjson);
    }
    if let Some(table) = try_render_table(&lines, raw_bytes) {
        return (DigestKind::Table, table);
    }
    if let Some(outline) = try_render_outline(&lines, raw_bytes, max_bytes) {
        return (DigestKind::Outline, outline);
    }
    (DigestKind::Text, render_text_digest(&lines, raw_bytes))
}

// ---------------------------------------------------------------------------
// 1. JSON & NDJSON skeletons
// ---------------------------------------------------------------------------

fn json_shape_summary(val: &Value) -> String {
    match val {
        Value::Object(map) => format!("object ({} keys)", map.len()),
        Value::Array(items) => format!("array ({} items)", items.len()),
        Value::String(s) => format!("string ({} chars)", s.chars().count()),
        Value::Number(n) => format!("number ({n})"),
        Value::Bool(b) => format!("bool ({b})"),
        Value::Null => "null".to_string(),
    }
}

fn preview_json_str(s: &str) -> String {
    let escaped = s.replace('\n', "\\n").replace('\r', "\\r");
    let char_len = escaped.chars().count();
    if char_len <= MAX_JSON_STR_CHARS {
        format!("\"{escaped}\"")
    } else {
        let head = slice_safe_chars(&escaped, MAX_JSON_STR_CHARS);
        format!("\"{head}...(len={})\"", s.chars().count())
    }
}

fn same_object_shape(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            ma.len() == mb.len() && ma.keys().all(|k| mb.contains_key(k))
        }
        _ => false,
    }
}

fn format_json_skeleton(val: &Value, depth: usize, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => out.push_str(&preview_json_str(s)),
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) if depth >= MAX_JSON_DEPTH => {
            let _ = write!(out, "{{{} keys}}", map.len());
        }
        Value::Object(map) => {
            out.push_str("{\n");
            for (idx, (k, v)) in map.iter().take(MAX_JSON_KEYS).enumerate() {
                if idx > 0 {
                    out.push_str(",\n");
                }
                let _ = write!(out, "{pad}  {k}: ");
                format_json_skeleton(v, depth + 1, indent + 2, out);
            }
            if map.len() > MAX_JSON_KEYS {
                let _ = write!(
                    out,
                    "\n{pad}  ... (+{} more keys)",
                    map.len() - MAX_JSON_KEYS
                );
            }
            let _ = write!(out, "\n{pad}}}");
        }
        Value::Array(items) if items.is_empty() => out.push_str("[]"),
        Value::Array(items) if depth >= MAX_JSON_DEPTH => {
            let _ = write!(out, "[{} items]", items.len());
        }
        Value::Array(items) => {
            let _ = writeln!(out, "[ // {} items", items.len());
            let _ = write!(out, "{pad}  [0]: ");
            format_json_skeleton(&items[0], depth + 1, indent + 2, out);
            if items.len() == 2 {
                out.push_str(",\n");
                let _ = write!(out, "{pad}  [1]: ");
                format_json_skeleton(&items[1], depth + 1, indent + 2, out);
            } else if items.len() > 2 {
                let show_second = !same_object_shape(&items[0], &items[1]);
                if show_second {
                    out.push_str(",\n");
                    let _ = write!(out, "{pad}  [1]: ");
                    format_json_skeleton(&items[1], depth + 1, indent + 2, out);
                }
                let omitted = items.len() - if show_second { 3 } else { 2 };
                if omitted > 0 {
                    let _ = write!(out, "\n{pad}  ... ({omitted} more items)");
                }
                out.push('\n');
                let last_idx = items.len() - 1;
                let _ = write!(out, "{pad}  [{last_idx}]: ");
                format_json_skeleton(&items[last_idx], depth + 1, indent + 2, out);
            }
            let _ = write!(out, "\n{pad}]");
        }
    }
}

fn render_json_digest(val: &Value, raw_bytes: usize) -> String {
    let mut out = format!(
        "[digest: json | {raw_bytes} B | {}]\n",
        json_shape_summary(val)
    );
    format_json_skeleton(val, 0, 0, &mut out);
    out
}

fn try_render_ndjson(lines: &[&str], raw_bytes: usize) -> Option<String> {
    let non_empty: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let t = line.trim();
            (!t.is_empty()).then_some((idx + 1, t))
        })
        .collect();
    if non_empty.len() < 3 {
        return None;
    }

    let sample_check = non_empty.iter().take(5);
    for &(_, line) in sample_check {
        if !(line.starts_with('{') || line.starts_with('[')) {
            return None;
        }
        let parsed: Value = serde_json::from_str(line).ok()?;
        if !matches!(parsed, Value::Object(_) | Value::Array(_)) {
            return None;
        }
    }

    let mut key_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut parsed_count = 0usize;
    for &(_, line) in non_empty.iter().take(MAX_NDJSON_KEY_SCAN) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            parsed_count += 1;
            for key in map.keys() {
                *key_counts.entry(key.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut top_keys: Vec<(String, usize)> = key_counts.into_iter().collect();
    top_keys.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = format!(
        "[digest: ndjson | {} records | {raw_bytes} B]\n",
        non_empty.len()
    );
    if !top_keys.is_empty() {
        let keys_desc: Vec<String> = top_keys
            .iter()
            .take(MAX_JSON_KEYS)
            .map(|(k, c)| format!("{k}({c}/{parsed_count})"))
            .collect();
        let _ = writeln!(out, "Keys: {}", keys_desc.join(", "));
    }

    let mut show_indices = vec![0usize];
    if non_empty.len() > 2 {
        show_indices.push(1);
    }
    show_indices.push(non_empty.len() - 1);
    show_indices.dedup();

    for (pos, &idx) in show_indices.iter().enumerate() {
        if pos > 0 && idx > show_indices[pos - 1] + 1 {
            let omitted = idx - show_indices[pos - 1] - 1;
            let _ = writeln!(out, "... ({omitted} records omitted) ...");
        }
        let (line_no, raw_line) = non_empty[idx];
        let _ = write!(out, "L{line_no}: ");
        match serde_json::from_str::<Value>(raw_line) {
            Ok(v) => format_json_skeleton(&v, 1, 0, &mut out),
            Err(_) => out.push_str(clip_row(raw_line)),
        }
        out.push('\n');
    }
    Some(out.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// 2. Delimited & whitespace-aligned tables
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum TableFormat {
    Csv,
    Tsv,
    Pipe,
    Aligned,
}

impl TableFormat {
    const fn label(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Pipe => "pipe",
            Self::Aligned => "aligned",
        }
    }
}

fn split_csv_row(line: &str, delim: char) -> Vec<String> {
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            if in_quotes && chars.peek() == Some(&'"') {
                cur.push('"');
                let _ = chars.next();
            } else {
                in_quotes = !in_quotes;
            }
        } else if ch == delim && !in_quotes {
            cols.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cols.push(cur.trim().to_string());
    cols
}

fn split_pipe_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let no_prefix = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = no_prefix.strip_suffix('|').unwrap_or(no_prefix);
    inner.split('|').map(|s| s.trim().to_string()).collect()
}

fn is_markdown_table_divider(line: &str) -> bool {
    let t = line.trim();
    t.contains('|')
        && t.contains('-')
        && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_aligned_cols(line: &str) -> Vec<String> {
    let mut cols = Vec::new();
    let mut start = 0usize;
    let mut spaces = 0usize;
    for (idx, ch) in line.char_indices() {
        if ch == ' ' || ch == '\t' {
            spaces += 1;
        } else {
            if spaces >= 2 {
                let seg = line[start..idx].trim();
                if !seg.is_empty() {
                    cols.push(seg.to_string());
                }
                start = idx;
            }
            spaces = 0;
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        cols.push(tail.to_string());
    }
    cols
}

type DetectedTable<'a> = (TableFormat, Vec<String>, Vec<(usize, &'a str)>);

fn detect_table<'a>(non_empty: &[(usize, &'a str)]) -> Option<DetectedTable<'a>> {
    if non_empty.len() < 4 {
        return None;
    }
    let header_line = non_empty[0].1;

    for (fmt, delim) in [(TableFormat::Tsv, '\t'), (TableFormat::Csv, ',')] {
        let header = split_csv_row(header_line, delim);
        if (2..=MAX_TABLE_COLS).contains(&header.len()) {
            let sample: Vec<_> = non_empty[1..].iter().take(10).collect();
            let matching = sample
                .iter()
                .filter(|(_, l)| split_csv_row(l, delim).len() == header.len())
                .count();
            if matching * 4 >= sample.len() * 3 {
                return Some((fmt, header, non_empty[1..].to_vec()));
            }
        }
    }

    if header_line.contains('|') {
        let header = split_pipe_row(header_line);
        if (2..=MAX_TABLE_COLS).contains(&header.len()) {
            let rows: Vec<(usize, &str)> = non_empty[1..]
                .iter()
                .copied()
                .filter(|(_, l)| !is_markdown_table_divider(l))
                .collect();
            if rows.len() >= 3 {
                let sample: Vec<_> = rows.iter().take(10).collect();
                let matching = sample
                    .iter()
                    .filter(|(_, l)| split_pipe_row(l).len() == header.len())
                    .count();
                if matching * 4 >= sample.len() * 3 {
                    return Some((TableFormat::Pipe, header, rows));
                }
            }
        }
    }

    let aligned_header = split_aligned_cols(header_line);
    if (2..=20).contains(&aligned_header.len()) {
        let sample: Vec<_> = non_empty[1..].iter().take(10).collect();
        let matching = sample
            .iter()
            .filter(|(_, l)| {
                let c = split_aligned_cols(l).len();
                c >= 2 && c + 1 >= aligned_header.len() && c <= aligned_header.len() + 1
            })
            .count();
        if matching * 4 >= sample.len() * 3 {
            return Some((
                TableFormat::Aligned,
                aligned_header,
                non_empty[1..].to_vec(),
            ));
        }
    }

    None
}

fn try_render_table(lines: &[&str], raw_bytes: usize) -> Option<String> {
    let non_empty: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let t = l.trim();
            (!t.is_empty()).then_some((i + 1, t))
        })
        .collect();
    let (fmt, header, rows) = detect_table(&non_empty)?;

    let mut out = format!(
        "[digest: table ({}) | {} rows x {} cols | {raw_bytes} B]\n",
        fmt.label(),
        rows.len(),
        header.len()
    );
    let _ = writeln!(out, "Columns: {}", header.join(" | "));

    let head_count = rows.len().min(5);
    for &(line_no, line) in &rows[..head_count] {
        let _ = writeln!(out, "L{line_no}: {}", clip_row(line));
    }
    if rows.len() > 8 {
        let omitted = rows.len() - 8;
        let _ = writeln!(out, "... ({omitted} rows omitted) ...");
        for &(line_no, line) in &rows[rows.len() - 3..] {
            let _ = writeln!(out, "L{line_no}: {}", clip_row(line));
        }
    } else if rows.len() > head_count {
        for &(line_no, line) in &rows[head_count..] {
            let _ = writeln!(out, "L{line_no}: {}", clip_row(line));
        }
    }

    Some(out.trim_end().to_string())
}

#[cfg(test)]
#[path = "digest_tests.rs"]
mod tests;
