//! Lightweight scanners for Markdown/MDX, Vue/Svelte SFC, and Astro components.

use super::code::skip_quoted_bytes;
use crate::sfc::{attr_has_word, detect_sfc_script_lang, scan_sfc_top_tags};
use crate::ts::extract::{
    clean_name, extract_ts_js_from_str, leaf_symbol, make_symbol, shift_symbol_positions,
};
use crate::ts::markup_config::extract_css_from_str;
use agyrs_core::OutlineSymbol;
use agyrs_core::lang::FileLang;

// ---------- Markdown / MDX ----------

fn find_yaml_frontmatter_end(lines: &[&str]) -> Option<usize> {
    if lines.len() < 2 || lines[0].trim() != "---" {
        return None;
    }
    let mut has_yaml_key = false;
    let mut has_non_empty = false;
    for (j, line) in lines.iter().enumerate().skip(1) {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            return (!has_non_empty || has_yaml_key).then_some(j);
        }
        if trimmed.is_empty() {
            continue;
        }
        has_non_empty = true;
        if trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ') {
            return None;
        }
        if let Some((key, _)) = trimmed.split_once(':')
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            has_yaml_key = true;
        }
    }
    None
}

fn is_setext_heading_candidate(line: &str) -> bool {
    if line.is_empty() || line.starts_with('\t') || line.starts_with("    ") {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('>')
        || trimmed.starts_with('|')
        || trimmed.starts_with("<!--")
    {
        return false;
    }
    if (trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ "))
        || is_ordered_list_prefix(trimmed)
        || is_thematic_break(trimmed)
    {
        return false;
    }
    true
}

fn is_ordered_list_prefix(trimmed: &str) -> bool {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let rest = &trimmed[digits..];
    rest.starts_with(". ") || rest.starts_with(") ")
}

fn is_thematic_break(trimmed: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == b' ' || b == b'\t' {
            continue;
        }
        if matches!(b, b'-' | b'*' | b'_') {
            if let Some(m) = marker {
                if m != b {
                    return false;
                }
            } else {
                marker = Some(b);
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    (spaces <= 3).then(|| &line[spaces..])
}

fn parse_fence_line(line: &str) -> Option<(u8, usize, &str)> {
    let rest = strip_up_to_3_spaces(line)?;
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let run = rest.bytes().take_while(|&b| b == first).count();
    if run < 3 {
        return None;
    }
    Some((first, run, &rest[run..]))
}

fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let rest = strip_up_to_3_spaces(line)?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &rest[hashes..];
    if !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut title = after.trim();
    if let Some(stripped) = title.strip_suffix('#') {
        let without_hashes = stripped.trim_end_matches('#');
        if without_hashes.is_empty()
            || without_hashes.ends_with(' ')
            || without_hashes.ends_with('\t')
        {
            title = without_hashes.trim_end();
        }
    }
    let cleaned = title.trim();
    (!cleaned.is_empty()).then(|| (hashes, cleaned.to_string()))
}

fn parse_setext_underline(line: &str) -> Option<usize> {
    let trimmed = strip_up_to_3_spaces(line)?.trim_end();
    if trimmed.len() < 3 {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn pop_heading_into(stack: &mut Vec<(usize, OutlineSymbol)>, roots: &mut Vec<OutlineSymbol>) {
    if let Some((_, finished)) = stack.pop() {
        if let Some((_, parent)) = stack.last_mut() {
            parent.children.push(finished);
        } else {
            roots.push(finished);
        }
    }
}

pub(crate) fn extract_markdown_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut raw: Vec<(usize, String, usize)> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let start_idx = find_yaml_frontmatter_end(lines).map_or(0, |end| end + 1);

    let mut i = start_idx;
    while i < lines.len() {
        let line = lines[i];
        if let Some((ch, run, tail)) = parse_fence_line(line) {
            match fence {
                None => {
                    if ch != b'`' || !tail.contains('`') {
                        fence = Some((ch, run));
                    }
                }
                Some((fch, flen)) => {
                    if ch == fch && run >= flen && tail.trim().is_empty() {
                        fence = None;
                    }
                }
            }
            i += 1;
            continue;
        }
        if fence.is_some() {
            i += 1;
            continue;
        }

        if let Some((level, name)) = parse_atx_heading(line) {
            raw.push((level, name, i + 1));
            i += 1;
            continue;
        }

        if i + 1 < lines.len()
            && is_setext_heading_candidate(line)
            && let Some(level) = parse_setext_underline(lines[i + 1])
        {
            raw.push((level, line.trim().to_string(), i + 1));
            i += 2;
            continue;
        }
        i += 1;
    }

    let mut roots: Vec<OutlineSymbol> = Vec::new();
    let mut stack: Vec<(usize, OutlineSymbol)> = Vec::new();

    for (idx, (level, name, start_line)) in raw.iter().enumerate() {
        let mut end_line = lines.len();
        for (next_level, _, next_start) in raw.iter().skip(idx + 1) {
            if *next_level <= *level {
                end_line = next_start.saturating_sub(1);
                break;
            }
        }
        let sym = leaf_symbol(
            format!("h{level}"),
            name.clone(),
            (*start_line, end_line.max(*start_line)),
            true,
        );
        while stack
            .last()
            .is_some_and(|(top_level, _)| *top_level >= *level)
        {
            pop_heading_into(&mut stack, &mut roots);
        }
        stack.push((*level, sym));
    }

    while !stack.is_empty() {
        pop_heading_into(&mut stack, &mut roots);
    }

    roots
}

// ---------- Vue / Svelte SFC ----------

fn build_line_starts(lines: &[&str]) -> Vec<usize> {
    let mut starts = Vec::with_capacity(lines.len());
    let mut acc = 0usize;
    for line in lines {
        starts.push(acc);
        acc += line.len() + 1;
    }
    starts
}

fn offset_to_line_idx(line_starts: &[usize], pos: usize) -> usize {
    let idx = line_starts.partition_point(|&s| s <= pos);
    idx.saturating_sub(1)
}

fn format_sfc_tag_label(tag: &str, raw_attrs: &str) -> String {
    let compact = clean_name(raw_attrs, 40);
    if compact.is_empty() {
        format!("<{tag}>")
    } else {
        format!("<{tag} {compact}>")
    }
}

pub(crate) fn extract_sfc_symbols(lines: &[&str], is_svelte: bool) -> Vec<OutlineSymbol> {
    let text = lines.join("\n");
    let line_starts = build_line_starts(lines);
    let mut symbols = Vec::new();

    for tag in scan_sfc_top_tags(&text, is_svelte) {
        let start_line = offset_to_line_idx(&line_starts, tag.tag_start) + 1;
        let end_line = if tag.self_closing {
            offset_to_line_idx(&line_starts, tag.gt_pos) + 1
        } else if tag.close_end >= text.len() && tag.inner_end >= text.len() {
            lines.len()
        } else {
            offset_to_line_idx(&line_starts, tag.close_end.saturating_sub(1)) + 1
        };

        let (kind, label, children) = match tag.tag_lower.as_str() {
            "script" | "style" => {
                let mut children = Vec::new();
                let inner_start = tag.gt_pos + 1;
                if !tag.self_closing && tag.inner_end > inner_start {
                    let inner = &text[inner_start..tag.inner_end];
                    if !inner.trim().is_empty() {
                        let inner_offset = offset_to_line_idx(&line_starts, inner_start);
                        let inner_lines = inner.split('\n').count();
                        if tag.tag_lower == "script" && !attr_has_word(tag.raw_attrs, "src") {
                            children = extract_ts_js_from_str(
                                detect_sfc_script_lang(tag.raw_attrs),
                                inner,
                                inner_lines,
                            );
                        } else if tag.tag_lower == "style" {
                            children = extract_css_from_str(inner, inner_lines);
                        }
                        shift_symbol_positions(
                            &mut children,
                            inner_offset,
                            inner_start - line_starts[inner_offset],
                        );
                    }
                }
                let label = format_sfc_tag_label(&tag.tag_lower, tag.raw_attrs);
                (tag.tag_lower, label, children)
            }
            "template" => (
                "template".to_string(),
                format_sfc_tag_label("template", tag.raw_attrs),
                Vec::new(),
            ),
            _ => (
                "tag".to_string(),
                format!("<{}>", tag.tag_lower),
                Vec::new(),
            ),
        };

        symbols.push(make_symbol(
            kind,
            label,
            (start_line, end_line.max(start_line)),
            true,
            None,
            children,
        ));
    }

    symbols
}

// ---------- Astro ----------

fn find_astro_frontmatter(lines: &[&str]) -> Option<(usize, usize)> {
    let open_idx = lines.iter().position(|l| !l.trim().is_empty())?;
    if lines[open_idx].trim() != "---" {
        return None;
    }
    let mut in_block_comment = false;
    let mut in_template_str = false;
    for (idx, line) in lines.iter().enumerate().skip(open_idx + 1) {
        if !in_block_comment && !in_template_str && line.trim() == "---" {
            return Some((open_idx, idx));
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            let next = bytes.get(i + 1).copied();
            if in_block_comment {
                if b == b'*' && next == Some(b'/') {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_template_str {
                if b == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if b == b'`' {
                    in_template_str = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && next == Some(b'/') {
                break;
            }
            if b == b'/' && next == Some(b'*') {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if b == b'`' {
                in_template_str = true;
                i += 1;
                continue;
            }
            if b == b'"' || b == b'\'' {
                i = skip_quoted_bytes(bytes, i);
                continue;
            }
            i += 1;
        }
    }
    None
}

pub(crate) fn extract_astro_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut symbols = Vec::new();
    let mut body_start = 0usize;

    if let Some((open_idx, close_idx)) = find_astro_frontmatter(lines) {
        let inner_lines = &lines[open_idx + 1..close_idx];
        let mut children = Vec::new();
        if !inner_lines.is_empty() {
            let inner = inner_lines.join("\n");
            if !inner.trim().is_empty() {
                children = extract_ts_js_from_str(FileLang::TypeScript, &inner, inner_lines.len());
                shift_symbol_positions(&mut children, open_idx + 1, 0);
            }
        }
        symbols.push(make_symbol(
            "frontmatter".to_string(),
            "---".to_string(),
            (open_idx + 1, close_idx + 1),
            true,
            None,
            children,
        ));
        body_start = close_idx + 1;
    }

    if body_start < lines.len() {
        let mut body_syms = extract_sfc_symbols(&lines[body_start..], true);
        shift_symbol_positions(&mut body_syms, body_start, 0);
        symbols.extend(body_syms);
    }

    symbols
}
