//! Structural outline (Markdown/INI/TOML/YAML) and generic repeated-line text digests
//! used by [`super::digest`].

use agyrs_core::budget::{slice_safe_chars, truncate_fence_safe_bytes};
use std::collections::BTreeSet;
use std::fmt::Write;

const MAX_ROW_PREVIEW_CHARS: usize = 200;

pub(super) fn clip_row(line: &str) -> &str {
    if line.chars().count() <= MAX_ROW_PREVIEW_CHARS {
        line
    } else {
        slice_safe_chars(line, MAX_ROW_PREVIEW_CHARS)
    }
}

struct SectionEntry {
    level: usize,
    title: String,
    start_line: usize,
    end_line: usize,
    preview: Option<String>,
}

fn parse_markdown_heading(trimmed: &str) -> Option<(usize, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix([' ', '\t'])?;
    let title = rest.trim().trim_end_matches('#').trim();
    (!title.is_empty()).then(|| (hashes, title.to_string()))
}

fn parse_toml_ini_section(trimmed: &str) -> Option<String> {
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = trimmed.trim_matches(|c| c == '[' || c == ']').trim();
        if !inner.is_empty() && !inner.contains('\n') {
            return Some(format!("[{inner}]"));
        }
    }
    None
}

fn parse_yaml_top_key(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim_end();
    if raw_line.starts_with([' ', '\t', '#', '-', '.']) || trimmed.is_empty() {
        return None;
    }
    let colon = trimmed.find(':')?;
    let key = &trimmed[..colon];
    let after = trimmed[colon + 1..].trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    (after.is_empty() || after.starts_with('#') || after == "|" || after == ">")
        .then(|| key.to_string())
}

fn collect_markdown_sections(lines: &[&str]) -> Option<(&'static str, Vec<SectionEntry>)> {
    let mut fence_marker: Option<(char, usize)> = None;
    let mut heads: Vec<(usize, usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let fence_ch = trimmed.chars().next().filter(|&c| c == '`' || c == '~');
        if let Some(fc) = fence_ch {
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= 3 {
                match fence_marker {
                    Some((open_ch, open_len)) if open_ch == fc && count >= open_len => {
                        fence_marker = None;
                    }
                    None => fence_marker = Some((fc, count)),
                    _ => {}
                }
                continue;
            }
        }
        if fence_marker.is_some() {
            continue;
        }
        if let Some((level, title)) = parse_markdown_heading(trimmed) {
            heads.push((idx + 1, level, title));
        }
    }
    (heads.len() >= 2).then(|| ("markdown", finalize_sections(lines, heads)))
}

fn finalize_sections(lines: &[&str], heads: Vec<(usize, usize, String)>) -> Vec<SectionEntry> {
    let total = lines.len();
    heads
        .iter()
        .enumerate()
        .map(|(i, (start, level, title))| {
            let end = heads
                .get(i + 1)
                .map_or(total, |(next_start, _, _)| next_start.saturating_sub(1));
            let preview = lines[*start..end]
                .iter()
                .map(|l| l.trim())
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| clip_row(l).to_string());
            SectionEntry {
                level: *level,
                title: title.clone(),
                start_line: *start,
                end_line: end.max(*start),
                preview,
            }
        })
        .collect()
}

pub(super) struct Outline {
    header: String,
    sections: Vec<SectionEntry>,
    markdown_depths: Option<(usize, usize)>,
}

pub(super) fn parse_outline(lines: &[&str], raw_bytes: usize) -> Option<Outline> {
    let (kind, sections) = if let Some(md) = collect_markdown_sections(lines) {
        md
    } else {
        let ini_heads: Vec<_> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| parse_toml_ini_section(l.trim()).map(|t| (i + 1, 1, t)))
            .collect();
        if ini_heads.len() >= 3 {
            ("ini/toml", finalize_sections(lines, ini_heads))
        } else {
            let yaml_heads: Vec<_> = lines
                .iter()
                .enumerate()
                .filter_map(|(i, l)| parse_yaml_top_key(l).map(|t| (i + 1, 1, t)))
                .collect();
            if yaml_heads.len() >= 3 && lines.iter().any(|l| l.starts_with("  ")) {
                ("yaml", finalize_sections(lines, yaml_heads))
            } else {
                return None;
            }
        }
    };

    let header = format!(
        "[digest: outline ({kind}) | {} lines | {raw_bytes} B]",
        lines.len()
    );
    let markdown_depths = if kind == "markdown" {
        let shallowest = sections.iter().map(|s| s.level).min()?;
        let deepest = sections.iter().map(|s| s.level).max()?;
        Some((shallowest, deepest))
    } else {
        None
    };
    Some(Outline {
        header,
        sections,
        markdown_depths,
    })
}

impl Outline {
    pub(super) fn render(&self, max_bytes: usize) -> String {
        let header = &self.header;
        let sections = &self.sections;
        let Some((shallowest, deepest)) = self.markdown_depths else {
            return render_sections(header, sections, usize::MAX, true, usize::MAX);
        };

        let full = render_sections(header, sections, deepest, true, max_bytes);
        if full.len() <= max_bytes {
            return full;
        }
        for depth in (shallowest + 1..=deepest).rev() {
            let headings = render_sections(header, sections, depth, false, max_bytes);
            if headings.len() <= max_bytes {
                return headings;
            }
        }
        let roots = render_sections(header, sections, shallowest, false, usize::MAX);
        keep_last_heading(roots, max_bytes)
    }
}

fn render_sections(
    header: &str,
    sections: &[SectionEntry],
    depth: usize,
    previews: bool,
    stop_after: usize,
) -> String {
    let mut out = header.to_string();
    let mut i = 0usize;
    while i < sections.len() {
        let cur = &sections[i];
        if cur.level > depth {
            i += 1;
            continue;
        }
        let mut run_end = i + 1;
        while run_end < sections.len()
            && sections[run_end].level == cur.level
            && sections[run_end].title == cur.title
        {
            run_end += 1;
        }
        let mut next = run_end;
        while next < sections.len() && sections[next].level > depth {
            next += 1;
        }
        let end_line = sections[next - 1].end_line;
        let indent = "  ".repeat(cur.level.saturating_sub(1));
        if run_end - i > 1 {
            let _ = write!(
                out,
                "\n{indent}- {} (x{}, L{}-L{end_line})",
                cur.title,
                run_end - i,
                cur.start_line
            );
        } else {
            let _ = write!(
                out,
                "\n{indent}- {} (L{}-L{end_line})",
                cur.title, cur.start_line
            );
            if previews && let Some(ref prev) = cur.preview {
                let _ = write!(out, " :: {prev}");
            }
        }
        if next > run_end {
            let _ = write!(out, " [+{} subsections]", next - run_end);
        }
        if out.len() > stop_after {
            break;
        }
        i = next;
    }
    out
}

/// Keep complete heading rows from the front and reserve space for the last one.
fn keep_last_heading(map: String, max_bytes: usize) -> String {
    if map.len() <= max_bytes {
        return map;
    }
    let (header, body) = map.split_once('\n').expect("outline contains heading rows");
    if body.len() <= max_bytes {
        return body.to_string();
    }
    let Some((prefix, last)) = body.rsplit_once('\n') else {
        return truncate_fence_safe_bytes(body, max_bytes);
    };
    const MARKER: &str = "\n...\n";
    let budget = max_bytes.saturating_sub(MARKER.len() + last.len());
    let mut rows = prefix.lines().peekable();
    let mut head = String::new();
    if rows
        .peek()
        .is_some_and(|first| header.len() + 1 + first.len() <= budget)
    {
        head.push_str(header);
    }
    for row in rows {
        if head.len() + usize::from(!head.is_empty()) + row.len() > budget {
            break;
        }
        if !head.is_empty() {
            head.push('\n');
        }
        head.push_str(row);
    }
    if head.is_empty() {
        return truncate_fence_safe_bytes(last.trim_start(), max_bytes);
    }
    format!("{head}{MARKER}{last}")
}

fn normalize_digits_key(line: &str) -> String {
    let mut key = String::with_capacity(line.len().min(120));
    let mut prev_digit = false;
    for ch in line.chars().take(120) {
        if ch.is_ascii_digit() {
            if !prev_digit {
                key.push('#');
                prev_digit = true;
            }
        } else {
            prev_digit = false;
            key.push(ch);
        }
    }
    key
}

fn is_signal_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["error", "warn", "fail", "panic", "exception", "traceback"]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn collapse_repeated_lines(lines: &[&str]) -> Vec<(usize, String)> {
    let mut collapsed: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if is_signal_line(line) {
            collapsed.push((i + 1, clip_row(line).to_string()));
            i += 1;
            continue;
        }
        let norm = normalize_digits_key(line);
        let mut j = i + 1;
        while j < lines.len() && !is_signal_line(lines[j]) && normalize_digits_key(lines[j]) == norm
        {
            j += 1;
        }
        let run = j - i;
        if run >= 3 {
            collapsed.push((i + 1, format!("{} [x{run} similar lines]", clip_row(line))));
        } else {
            for (k, raw) in lines.iter().enumerate().take(j).skip(i) {
                collapsed.push((k + 1, clip_row(raw).to_string()));
            }
        }
        i = j;
    }
    collapsed
}

pub(super) fn render_text_digest(lines: &[&str], raw_bytes: usize) -> String {
    let total_lines = lines.len();
    let collapsed = collapse_repeated_lines(lines);
    let mut out = format!("[digest: text | {total_lines} lines | {raw_bytes} B]\n");

    if collapsed.len() <= 24 {
        for (line_no, text) in collapsed {
            let _ = writeln!(out, "L{line_no}: {text}");
        }
        return out.trim_end().to_string();
    }

    let head_end = 8usize;
    let tail_start = collapsed.len() - 10;
    let mut shown: BTreeSet<usize> = BTreeSet::new();
    for i in 0..head_end {
        shown.insert(i);
    }
    let mut signal_count = 0usize;
    for (idx, (_, text)) in collapsed.iter().enumerate().take(tail_start).skip(head_end) {
        if is_signal_line(text) {
            shown.insert(idx);
            signal_count += 1;
            if signal_count >= 10 {
                break;
            }
        }
    }
    for i in tail_start..collapsed.len() {
        shown.insert(i);
    }

    let mut prev_shown: Option<usize> = None;
    for idx in shown {
        if let Some(prev) = prev_shown
            && idx > prev + 1
        {
            let omitted = idx - prev - 1;
            let _ = writeln!(out, "... ({omitted} collapsed lines omitted) ...");
        }
        let (line_no, ref text) = collapsed[idx];
        let _ = writeln!(out, "L{line_no}: {text}");
        prev_shown = Some(idx);
    }

    out.trim_end().to_string()
}
