//! Leading doc-comment scanning, head/tail summarization, and Python docstring extraction.

use agyrs_core::lang::FileLang;

const MAX_DOC_SCAN_LINES: usize = 120;
const MAX_DOC_DISPLAY_LINES: usize = 6;
const MAX_RUST_ATTR_SKIP_LINES: usize = 16;

fn uses_hash_comments(lang: Option<FileLang>) -> bool {
    matches!(
        lang,
        Some(
            FileLang::Python
                | FileLang::Ruby
                | FileLang::Bash
                | FileLang::PowerShell
                | FileLang::Toml
                | FileLang::Yaml
                | FileLang::Makefile
                | FileLang::Dockerfile
                | FileLang::GdScript
        )
    )
}

fn leading_ws(line: &str) -> &str {
    let n = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..n]
}

fn collect_doc_run<'a>(
    lines: &[&'a str],
    last_idx: usize,
    min_idx: usize,
    pred: impl Fn(&str) -> bool,
) -> Vec<&'a str> {
    let mut top = last_idx;
    while top > min_idx && pred(lines[top - 1].trim()) {
        top -= 1;
    }
    lines[top..=last_idx].to_vec()
}

fn block_doc_line_has_content(line: &str) -> bool {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix("/**").or_else(|| s.strip_prefix("/*!")) {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix("*/") {
        s = rest;
    }
    !s.trim_start_matches('*').trim().is_empty()
}

fn pick_preferred_tail_index(raw: &[&str], candidates: &[usize]) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    for &idx in candidates.iter().rev() {
        let lower = raw[idx].to_ascii_lowercase();
        if lower.contains("@returns") || lower.contains("@return") || lower.contains("returns:") {
            return Some(idx);
        }
    }
    for &idx in candidates.iter().rev() {
        let lower = raw[idx].to_ascii_lowercase();
        if lower.contains("@throws") || lower.contains("@exception") {
            return Some(idx);
        }
    }
    candidates.last().copied()
}

fn summarize_doc_lines(
    raw: &[&str],
    is_block: bool,
    ellipsis_prefix: &str,
    has_content: impl Fn(&str) -> bool,
) -> Vec<String> {
    if raw.len() <= MAX_DOC_DISPLAY_LINES {
        return raw.iter().map(|l| l.trim_end().to_string()).collect();
    }
    let doc_indent = leading_ws(raw[0]);
    let meaningful: Vec<usize> = raw
        .iter()
        .enumerate()
        .filter_map(|(i, l)| has_content(l).then_some(i))
        .collect();

    if meaningful.is_empty() {
        let mut out = vec![
            raw[0].trim_end().to_string(),
            format!("{doc_indent}{ellipsis_prefix} ..."),
        ];
        if is_block {
            out.push(raw[raw.len() - 1].trim_end().to_string());
        }
        return out;
    }

    let head_count = if is_block && meaningful.first() != Some(&0) {
        2
    } else {
        3
    };
    let head_indices: Vec<usize> = meaningful.iter().copied().take(head_count).collect();
    let last_head = head_indices.last().copied().unwrap_or(0);
    let remaining: Vec<usize> = meaningful
        .iter()
        .copied()
        .filter(|&i| i > last_head)
        .collect();
    let tail_idx = pick_preferred_tail_index(raw, &remaining);

    let mut out = Vec::with_capacity(MAX_DOC_DISPLAY_LINES);
    if is_block {
        out.push(raw[0].trim_end().to_string());
    }
    for &idx in &head_indices {
        if !is_block || idx != 0 {
            out.push(raw[idx].trim_end().to_string());
        }
    }
    out.push(format!("{doc_indent}{ellipsis_prefix} ..."));
    if let Some(t_idx) = tail_idx {
        out.push(raw[t_idx].trim_end().to_string());
    }
    if is_block && !out.last().is_some_and(|l| l.trim_end().ends_with("*/")) {
        out.push(raw[raw.len() - 1].trim_end().to_string());
    }
    out
}

fn summarize_block_doc_lines(raw: &[&str]) -> Vec<String> {
    summarize_doc_lines(raw, true, " *", block_doc_line_has_content)
}

fn summarize_line_doc_lines(raw: &[&str], prefix: &str) -> Vec<String> {
    summarize_doc_lines(raw, false, prefix, |l| {
        let trimmed = l.trim();
        let stripped = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//!"))
            .or_else(|| trimmed.strip_prefix("//"))
            .or_else(|| trimmed.strip_prefix('#'))
            .unwrap_or(trimmed)
            .trim();
        !stripped.is_empty()
    })
}

pub(super) fn extract_leading_doc_lines(
    lines: &[&str],
    start_line: usize,
    lang: Option<FileLang>,
) -> Vec<String> {
    let start_idx = start_line.saturating_sub(1);
    if start_idx == 0 || lines.is_empty() {
        return Vec::new();
    }
    let mut bottom = start_idx;

    if lang == Some(FileLang::Rust) {
        let attr_floor = start_idx.saturating_sub(MAX_RUST_ATTR_SKIP_LINES);
        while bottom > attr_floor && lines[bottom - 1].trim().starts_with("#[") {
            bottom -= 1;
        }
    }
    if bottom == 0 {
        return Vec::new();
    }

    let last_idx = bottom - 1;
    let min_idx = bottom.saturating_sub(MAX_DOC_SCAN_LINES);
    let last_trimmed = lines[last_idx].trim();

    if last_trimmed.starts_with("///") || last_trimmed.starts_with("//!") {
        let prefix = if last_trimmed.starts_with("//!") {
            "//!"
        } else {
            "///"
        };
        let run = collect_doc_run(lines, last_idx, min_idx, |s| {
            s.starts_with("///") || s.starts_with("//!")
        });
        return summarize_line_doc_lines(&run, prefix);
    }

    if last_trimmed.ends_with("*/") {
        if last_trimmed.starts_with("/**") || last_trimmed.starts_with("/*!") {
            return vec![lines[last_idx].trim_end().to_string()];
        }
        let mut top = last_idx;
        while top > min_idx {
            let prev = lines[top - 1].trim();
            if prev.starts_with("/**") || prev.starts_with("/*!") {
                return summarize_block_doc_lines(&lines[top - 1..=last_idx]);
            }
            if prev.starts_with("/*") || prev.ends_with("*/") || prev.is_empty() {
                break;
            }
            top -= 1;
        }
        return Vec::new();
    }

    if uses_hash_comments(lang) && last_trimmed.starts_with('#') && !last_trimmed.starts_with("#!")
    {
        let run = collect_doc_run(lines, last_idx, min_idx, |s| {
            s.starts_with('#') && !s.starts_with("#!")
        });
        return summarize_line_doc_lines(&run, "#");
    }

    if lang == Some(FileLang::Go) && last_trimmed.starts_with("//") {
        let run = collect_doc_run(lines, last_idx, min_idx, |s| s.starts_with("//"));
        return summarize_line_doc_lines(&run, "//");
    }

    Vec::new()
}

fn python_docstring_delimiter(trimmed: &str) -> Option<&'static str> {
    let rest = trimmed.trim_start_matches(['r', 'R', 'f', 'F', 'u', 'U', 'b', 'B']);
    if rest.starts_with("\"\"\"") {
        Some("\"\"\"")
    } else if rest.starts_with("'''") {
        Some("'''")
    } else {
        None
    }
}

pub(super) fn extract_python_docstring<'a>(
    lines: &[&'a str],
    after_sig_idx: usize,
    end_idx: usize,
) -> Vec<&'a str> {
    let mut j = after_sig_idx + 1;
    while j <= end_idx && j < lines.len() {
        let trimmed = lines[j].trim();
        if trimmed.is_empty() {
            j += 1;
            continue;
        }
        let Some(delim) = python_docstring_delimiter(trimmed) else {
            return Vec::new();
        };
        let mut out = vec![lines[j]];
        let after_prefix = trimmed.trim_start_matches(['r', 'R', 'f', 'F', 'u', 'U', 'b', 'B']);
        let after_open = &after_prefix[delim.len()..];
        if after_open.trim().is_empty() && j < end_idx && j + 1 < lines.len() {
            let next_trimmed = lines[j + 1].trim();
            if !next_trimmed.is_empty() && next_trimmed != delim {
                out.push(lines[j + 1]);
            }
        }
        return out;
    }
    Vec::new()
}
