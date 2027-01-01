//! Comment and string-literal noise span extraction for AST and Vue/Svelte SFC files.

use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{NoiseKind, NoiseSpan};
use std::path::Path;
use tree_sitter::Node;

use super::extract::parse_tree_for_lang;
use super::walk::{
    LineByteSpan, MAX_AST_ANALYSIS_BYTES, WalkControl, build_line_index, strip_utf8_bom,
    walk_tree_preorder,
};
use crate::sfc::{SfcSections, extract_sfc_sections};

fn is_comment_node(node: Node<'_>) -> bool {
    if !node.is_named() {
        return false;
    }
    let kind = node.kind();
    kind.contains("comment") || kind.contains("shebang") || kind == "hash_bang_line"
}

fn is_always_plain_string_kind(kind: &str) -> bool {
    matches!(
        kind,
        "raw_string_literal"
            | "interpreted_string_literal"
            | "verbatim_string_literal"
            | "char_literal"
            | "character_literal"
            | "rune_literal"
            | "character"
            | "raw_string"
            | "ansi_c_string"
            | "nowdoc_string"
            | "string_value"
            | "double_quote_scalar"
            | "single_quote_scalar"
            | "block_scalar"
    )
}

fn is_interpolatable_string_kind(kind: &str) -> bool {
    matches!(
        kind,
        "string"
            | "template_string"
            | "template_literal_type"
            | "string_literal"
            | "interpolated_string_expression"
            | "encapsed_string"
            | "heredoc_body"
            | "bare_string"
    )
}

fn is_string_leaf_fragment_kind(kind: &str) -> bool {
    matches!(
        kind,
        "string_fragment"
            | "string_content"
            | "multiline_string_fragment"
            | "raw_string_content"
            | "heredoc_content"
            | "escape_sequence"
            | "escape_interpolation"
            | "string_start"
            | "string_end"
            | "interpolation_start"
            | "interpolation_quote"
    )
}

pub(crate) fn has_interpolation_child(node: Node<'_>, lang: FileLang) -> bool {
    let mut cursor = node.walk();
    if lang == FileLang::Php && matches!(node.kind(), "encapsed_string" | "heredoc_body") {
        return node
            .named_children(&mut cursor)
            .any(|ch| !matches!(ch.kind(), "string_content" | "escape_sequence"));
    }
    node.named_children(&mut cursor).any(|ch| {
        matches!(
            ch.kind(),
            "template_substitution"
                | "template_type"
                | "interpolation"
                | "string_interpolation"
                | "expansion"
                | "simple_expansion"
                | "command_substitution"
                | "arithmetic_expansion"
        )
    })
}

enum StringAction {
    NotString,
    EmitWhole,
    Descend,
}

fn classify_string_node(node: Node<'_>, lang: FileLang) -> StringAction {
    if !node.is_named() {
        return StringAction::NotString;
    }
    let kind = node.kind();
    if is_always_plain_string_kind(kind) {
        return StringAction::EmitWhole;
    }
    if is_interpolatable_string_kind(kind) {
        if has_interpolation_child(node, lang) {
            return StringAction::Descend;
        }
        return StringAction::EmitWhole;
    }
    if is_string_leaf_fragment_kind(kind)
        && node
            .parent()
            .is_some_and(|p| is_interpolatable_string_kind(p.kind()))
    {
        return StringAction::EmitWhole;
    }
    StringAction::NotString
}

fn push_byte_range_as_line_spans(
    abs_start: usize,
    abs_end: usize,
    kind: NoiseKind,
    line_index: &[LineByteSpan],
    out: &mut Vec<NoiseSpan>,
) {
    if abs_start >= abs_end || line_index.is_empty() {
        return;
    }
    let start_row = line_index
        .partition_point(|line| line.start <= abs_start)
        .saturating_sub(1);
    let end_row = line_index
        .partition_point(|line| line.start < abs_end)
        .saturating_sub(1);
    let last_row = end_row.min(line_index.len() - 1);

    for (row, line) in line_index
        .iter()
        .enumerate()
        .take(last_row + 1)
        .skip(start_row)
    {
        let seg_start = abs_start.max(line.start);
        let seg_end = abs_end.min(line.content_end);
        if seg_start < seg_end {
            out.push(NoiseSpan {
                line: row + 1,
                start_byte: seg_start - line.start,
                end_byte: seg_end - line.start,
                kind,
            });
        }
    }
}

// tree-sitter-powershell 0.26.6 consumes the first character after a newline
// (or after a leading quote) in the here-string text token. Keep the lexer
// away from '$' and '`' by padding just those lines in a private parse.
// Record synthetic byte offsets so even nested strings retain file positions.
fn padded_here_string(text: &str) -> Option<(tree_sitter::Tree, Vec<usize>)> {
    let mut padded = String::new();
    let mut padding = Vec::new();
    let mut from = 0;
    // The opener token consumes the first newline.
    for (newline, _) in text.match_indices('\n').skip(1) {
        let at = newline + 1;
        let tail = &text[at..];
        let after_quote = tail.strip_prefix('"').unwrap_or(tail);
        if after_quote.starts_with(['$', '`']) {
            padded.push_str(&text[from..at]);
            padding.push(padded.len());
            padded.push(' ');
            from = at;
        }
    }
    if padding.is_empty() {
        return None;
    }
    padded.push_str(&text[from..]);
    let tree = parse_tree_for_lang(FileLang::PowerShell, &padded)?;
    (!tree.root_node().has_error()).then_some((tree, padding))
}

fn visit_noise(
    node: Node<'_>,
    lang: FileLang,
    emit: &mut impl FnMut(usize, usize, NoiseKind),
) -> WalkControl {
    if is_comment_node(node) {
        emit(node.start_byte(), node.end_byte(), NoiseKind::Comment);
        return WalkControl::SkipChildren;
    }
    // PowerShell wraps expandable strings in string_literal. Only the gaps
    // between expressions are literal. Walk $() for nested strings and comments.
    if lang == FileLang::PowerShell
        && node.kind() == "string_literal"
        && let Some(parts) = node.named_child(0)
        && matches!(
            parts.kind(),
            "expandable_string_literal" | "expandable_here_string_literal"
        )
    {
        let mut start = node.start_byte();
        let mut cursor = parts.walk();
        for part in parts.named_children(&mut cursor) {
            if matches!(part.kind(), "variable" | "sub_expression") {
                emit(start, part.start_byte(), NoiseKind::StringLiteral);
                start = part.end_byte();
            }
        }
        emit(start, node.end_byte(), NoiseKind::StringLiteral);
        return WalkControl::Continue;
    }
    match classify_string_node(node, lang) {
        StringAction::EmitWhole => {
            emit(node.start_byte(), node.end_byte(), NoiseKind::StringLiteral);
            WalkControl::SkipChildren
        }
        StringAction::Descend | StringAction::NotString => WalkControl::Continue,
    }
}

pub(crate) fn collect_noise_spans_from_root(
    root: Node<'_>,
    lang: FileLang,
    source: &str,
    base_byte_offset: usize,
    line_index: &[LineByteSpan],
    out: &mut Vec<NoiseSpan>,
) {
    let mut emit = |start, end, kind| {
        push_byte_range_as_line_spans(
            base_byte_offset + start,
            base_byte_offset + end,
            kind,
            line_index,
            out,
        );
    };
    walk_tree_preorder(root, |node| {
        if lang == FileLang::PowerShell
            && node.kind() == "string_literal"
            && node
                .named_child(0)
                .is_some_and(|part| part.kind() == "expandable_here_string_literal")
            && let Some((tree, padding)) = padded_here_string(&source[node.byte_range()])
        {
            let original = |pos| node.start_byte() + pos - padding.partition_point(|&p| p < pos);
            let mut mapped = |start, end, kind| emit(original(start), original(end), kind);
            walk_tree_preorder(tree.root_node(), |part| {
                visit_noise(part, lang, &mut mapped)
            });
            return WalkControl::SkipChildren;
        }
        visit_noise(node, lang, &mut emit)
    });
}

pub(crate) fn finalize_noise_spans(mut spans: Vec<NoiseSpan>) -> Vec<NoiseSpan> {
    spans.sort_unstable_by_key(|s| (s.line, s.start_byte, s.end_byte));
    let mut merged: Vec<NoiseSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && last.line == span.line
            && last.kind == span.kind
            && span.start_byte <= last.end_byte
        {
            last.end_byte = last.end_byte.max(span.end_byte);
            continue;
        }
        merged.push(span);
    }
    merged
}

fn scan_css_noise_spans(
    content: &str,
    allow_line_comment: bool,
    base_byte_offset: usize,
    line_index: &[LineByteSpan],
    out: &mut Vec<NoiseSpan>,
) {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            let end = if i + 1 < bytes.len() {
                i += 2;
                i
            } else {
                i = bytes.len();
                bytes.len()
            };
            push_byte_range_as_line_spans(
                base_byte_offset + start,
                base_byte_offset + end,
                NoiseKind::Comment,
                line_index,
                out,
            );
            continue;
        }
        if allow_line_comment && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let after_colon = i > 0 && bytes[i - 1] == b':';
            if !after_colon {
                let start = i;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
                push_byte_range_as_line_spans(
                    base_byte_offset + start,
                    base_byte_offset + i,
                    NoiseKind::Comment,
                    line_index,
                    out,
                );
                continue;
            }
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            push_byte_range_as_line_spans(
                base_byte_offset + start,
                base_byte_offset + i,
                NoiseKind::StringLiteral,
                line_index,
                out,
            );
            continue;
        }
        i += 1;
    }
}

fn scan_html_comments(
    content: &str,
    base_byte_offset: usize,
    line_index: &[LineByteSpan],
    out: &mut Vec<NoiseSpan>,
) {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel_lt) = content[i..].find('<') else {
            break;
        };
        i += rel_lt;
        if content[i..].starts_with("<!--") {
            let start = i;
            let end = match content[i + 4..].find("-->") {
                Some(rel_end) => i + 4 + rel_end + 3,
                None => bytes.len(),
            };
            push_byte_range_as_line_spans(
                base_byte_offset + start,
                base_byte_offset + end,
                NoiseKind::Comment,
                line_index,
                out,
            );
            i = end;
            continue;
        }
        if bytes
            .get(i + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/')
        {
            let mut j = i + 2;
            let mut quote: Option<u8> = None;
            while j < bytes.len() {
                let b = bytes[j];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
}

pub(crate) fn collect_sfc_non_script_noise(
    clean: &str,
    sections: &SfcSections<'_>,
    bom_bytes: usize,
    line_index: &[LineByteSpan],
    out: &mut Vec<NoiseSpan>,
) {
    for style in &sections.styles {
        scan_css_noise_spans(
            style.content,
            style.allow_line_comment,
            bom_bytes + style.byte_offset,
            line_index,
            out,
        );
    }
    for &(start, end) in &sections.markup_ranges {
        scan_html_comments(&clean[start..end], bom_bytes + start, line_index, out);
    }
}

pub(crate) fn literal_indent_ranges(
    path: &Path,
    source: &str,
) -> Option<Vec<std::ops::RangeInclusive<usize>>> {
    let lang = detect_file_lang(path)?;
    if source.len() > MAX_AST_ANALYSIS_BYTES {
        return None;
    }
    let tree = parse_tree_for_lang(lang, source)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut ranges = Vec::new();
    walk_tree_preorder(root, |node| {
        if is_comment_node(node) {
            return WalkControl::SkipChildren;
        }
        let kind = node.kind();
        let start = node.start_position();
        let end = node.end_position();
        if matches!(
            kind,
            "block_scalar" | "heredoc_body" | "nowdoc_body" | "heredoc_end"
        ) {
            // Block scalars, heredoc end markers, and line-start heredoc bodies
            // make their starting line's indentation part of literal semantics.
            // Only skip the start row when the node begins at the opener's EOL
            // (e.g. Ruby's heredoc_body), never when the body line is indented.
            let starts_at_opener_eol = start.column > 0
                && matches!(
                    source.as_bytes().get(node.start_byte()),
                    Some(b'\n' | b'\r')
                );
            let include_start_line =
                matches!(kind, "block_scalar" | "heredoc_end") || !starts_at_opener_eol;
            let first = start.row + if include_start_line { 1 } else { 2 };
            let last = end.row + usize::from(end.column != 0);
            if first <= last {
                ranges.push(first..=last);
            }
            return WalkControl::SkipChildren;
        }
        if !matches!(classify_string_node(node, lang), StringAction::EmitWhole) {
            return WalkControl::Continue;
        }
        let first = start.row + 2;
        let last = end.row + 1;
        if first <= last {
            ranges.push(first..=last);
        }
        WalkControl::SkipChildren
    });
    ranges.sort_unstable_by_key(|r| (*r.start(), *r.end()));
    Some(ranges)
}

pub(crate) fn noise_language(path: &Path, source: &str) -> Option<FileLang> {
    let lang = detect_file_lang(path)?;
    (strip_utf8_bom(source).0.len() <= MAX_AST_ANALYSIS_BYTES
        && (matches!(lang, FileLang::Vue | FileLang::Svelte) || super::extract::is_ts_lang(lang)))
    .then_some(lang)
}

pub(crate) fn extract_noise_spans(path: &Path, source: &str) -> Vec<NoiseSpan> {
    let Some(lang) = noise_language(path, source) else {
        return Vec::new();
    };
    let (clean, bom_bytes) = strip_utf8_bom(source);
    if clean.is_empty() {
        return Vec::new();
    }

    let line_index = build_line_index(source);
    let mut spans = Vec::new();

    if matches!(lang, FileLang::Vue | FileLang::Svelte) {
        let sections = extract_sfc_sections(clean);
        for block in &sections.scripts {
            if let Some(tree) = parse_tree_for_lang(block.lang, block.content) {
                collect_noise_spans_from_root(
                    tree.root_node(),
                    block.lang,
                    block.content,
                    bom_bytes + block.byte_offset,
                    &line_index,
                    &mut spans,
                );
            }
        }
        collect_sfc_non_script_noise(clean, &sections, bom_bytes, &line_index, &mut spans);
    } else if let Some(tree) = parse_tree_for_lang(lang, clean) {
        collect_noise_spans_from_root(
            tree.root_node(),
            lang,
            clean,
            bom_bytes,
            &line_index,
            &mut spans,
        );
    }

    finalize_noise_spans(spans)
}
