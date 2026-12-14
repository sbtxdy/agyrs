//! Non-build structured output digest (`options.digest`) for `exec`, `exec_batch`, and `log_read`:
//! classifies JSON, NDJSON, delimited/aligned tables, Markdown/TOML/YAML outlines, and long logs,
//! rendering a bounded skeleton while preserving the full raw stream behind `log_id`.

use super::channel::OutputChannel;
use super::compact::{capture_stream_pair, coverage_note, fit_summary_to_screen_budget};
use super::digest_outline::{Outline, clip_row, parse_outline, render_text_digest};
use super::encoding::StreamEncoding;
use super::sanitize::{collapse_bare_cr, has_bare_cr};
use agyrs_core::budget::{compute_water_fill_budgets, truncate_fence_safe_bytes};
use std::fmt::Write;

#[path = "digest_json.rs"]
mod json;

const MAX_TABLE_COLS: usize = 40;

/// Detected structure class of the captured stream.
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

// Only outlines change their structure with the budget. Always clip the original
// skeleton so retries retain accurate byte counts and fence boundaries.
enum PreparedDigest {
    Fixed(String),
    Outline(Outline),
}

impl PreparedDigest {
    fn render(&self, max_bytes: usize) -> String {
        match self {
            Self::Fixed(body) => truncate_fence_safe_bytes(body, max_bytes),
            Self::Outline(outline) => {
                truncate_fence_safe_bytes(&outline.render(max_bytes), max_bytes)
            }
        }
    }
}

#[cfg(test)]
pub fn digest_text(raw: &str, max_bytes: usize) -> String {
    classify_and_digest(raw, max_bytes).1
}

#[cfg(test)]
pub fn classify_and_digest(raw: &str, max_bytes: usize) -> (DigestKind, String) {
    if max_bytes == 0 || raw.is_empty() {
        return (DigestKind::Text, String::new());
    }
    let (kind, digest) = prepare_digest(raw);
    (kind, digest.render(max_bytes))
}

/// Digest captured stdout/stderr channels within `screen_budget`, shrinking iteratively against
/// `measure_wire_len` just like `compact_channels_to_budget`.
pub fn digest_channels_to_budget(
    args: &DigestChannelsArgs<'_>,
    measure_wire_len: impl FnMut(&str) -> usize,
) -> Option<String> {
    let (stdout_raw, stderr_raw) = capture_stream_pair(
        args.stdout,
        args.stderr,
        args.include_stdout,
        !args.merge_stderr && args.include_stderr,
        args.encoding,
        args.strip_ansi,
    );
    if stdout_raw.text.is_empty() && stderr_raw.text.is_empty() {
        return None;
    }
    let coverage = coverage_note(&stdout_raw, &stderr_raw);
    let stdout = (!stdout_raw.text.is_empty()).then(|| prepare_digest(&stdout_raw.text).1);
    let stderr = (!stderr_raw.text.is_empty()).then(|| prepare_digest(&stderr_raw.text).1);
    fit_summary_to_screen_budget(
        args.screen_budget,
        &coverage,
        |max_bytes| {
            Some(render_dual_digest(
                stdout.as_ref(),
                stderr.as_ref(),
                max_bytes,
            ))
        },
        measure_wire_len,
    )
}

fn render_dual_digest(
    stdout: Option<&PreparedDigest>,
    stderr: Option<&PreparedDigest>,
    max_bytes: usize,
) -> String {
    match (stdout, stderr) {
        (Some(out), None) => out.render(max_bytes),
        (None, Some(err)) => format!("[stderr]\n{}", err.render(max_bytes.saturating_sub(9))),
        (Some(out), Some(err)) => {
            const HEADERS: usize = 22; // "[stdout]\n" + "\n\n[stderr]\n"
            let inner = max_bytes.saturating_sub(HEADERS);
            let full_out = out.render(inner);
            let full_err = err.render(inner);
            let alloc = compute_water_fill_budgets(&[full_out.len(), full_err.len()], inner);
            let out_part = if full_out.len() <= alloc[0] {
                full_out
            } else {
                out.render(alloc[0])
            };
            let err_part = if full_err.len() <= alloc[1] {
                full_err
            } else {
                err.render(alloc[1])
            };
            let combined = format!("[stdout]\n{out_part}\n\n[stderr]\n{err_part}");
            truncate_fence_safe_bytes(&combined, max_bytes)
        }
        (None, None) => String::new(),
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

fn prepare_digest(raw: &str) -> (DigestKind, PreparedDigest) {
    let normalized = normalize_text(raw);
    let raw_bytes = raw.len();
    if let Some((kind, body)) = json::try_json_digest(&normalized, raw_bytes) {
        return (kind, PreparedDigest::Fixed(body));
    }
    let lines: Vec<&str> = normalized.lines().collect();
    if let Some(table) = try_render_table(&lines, raw_bytes) {
        return (DigestKind::Table, PreparedDigest::Fixed(table));
    }
    if let Some(outline) = parse_outline(&lines, raw_bytes) {
        return (DigestKind::Outline, PreparedDigest::Outline(outline));
    }
    let text = render_text_digest(&lines, raw_bytes);
    (DigestKind::Text, PreparedDigest::Fixed(text))
}

// ---------------------------------------------------------------------------
// Delimited & whitespace-aligned tables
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
