//! Pure-text Vue/Svelte Single-File Component (SFC) section scanner shared by `ts` and `lightweight`.

use agyrs_core::lang::FileLang;

fn find_tag_gt(text: &str, start: usize) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut last_non_ws = b' ';
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
            last_non_ws = b;
        } else if b == b'>' {
            return Some((i, last_non_ws == b'/'));
        } else if !b.is_ascii_whitespace() {
            last_non_ws = b;
        }
        i += 1;
    }
    None
}

fn find_closing_tag_ci(text: &str, from: usize, tag: &str) -> Option<(usize, usize)> {
    let lower = text[from..].to_ascii_lowercase();
    let needle = format!("</{tag}");
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let after = pos + needle.len();
        let rest = &lower[after..];
        let ws = rest.bytes().take_while(u8::is_ascii_whitespace).count();
        if rest.as_bytes().get(ws) == Some(&b'>') {
            return Some((from + pos, from + after + ws + 1));
        }
        search_from = after;
    }
    None
}

fn find_matching_template_close(text: &str, from: usize) -> Option<(usize, usize)> {
    let lower = text[from..].to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut depth = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = lower[i..].find('<') else {
            break;
        };
        i += rel;
        if lower[i..].starts_with("<!--") {
            if let Some(end) = lower[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                continue;
            }
            break;
        }
        if lower[i..].starts_with("</template") {
            let after = i + "</template".len();
            let ws = lower[after..]
                .bytes()
                .take_while(u8::is_ascii_whitespace)
                .count();
            if bytes.get(after + ws) == Some(&b'>') {
                depth -= 1;
                let close_end = after + ws + 1;
                if depth == 0 {
                    return Some((from + i, from + close_end));
                }
                i = close_end;
                continue;
            }
        } else if lower[i..].starts_with("<template") {
            let after = i + "<template".len();
            if bytes
                .get(after)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
                && let Some((gt, self_closing)) = find_tag_gt(&text[from..], after)
            {
                if !self_closing {
                    depth += 1;
                }
                i = gt + 1;
                continue;
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn attr_has_word(raw_attrs: &str, name: &str) -> bool {
    let lower = raw_attrs.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|tok| tok == name)
}

pub(crate) fn detect_sfc_script_lang(raw_attrs: &str) -> FileLang {
    let lower = raw_attrs.to_ascii_lowercase();
    if lower.contains("tsx") || lower.contains("jsx") {
        FileLang::Tsx
    } else {
        FileLang::TypeScript
    }
}

pub(crate) struct SfcScriptBlock<'a> {
    pub lang: FileLang,
    pub raw_attrs: &'a str,
    pub content: &'a str,
    pub byte_offset: usize,
    pub line_offset: usize,
}

pub(crate) struct SfcStyleBlock<'a> {
    pub content: &'a str,
    pub byte_offset: usize,
    pub allow_line_comment: bool,
}

pub(crate) struct SfcSections<'a> {
    pub scripts: Vec<SfcScriptBlock<'a>>,
    pub styles: Vec<SfcStyleBlock<'a>>,
    pub markup_ranges: Vec<(usize, usize)>,
}

pub(crate) struct SfcRawTag<'a> {
    pub tag_lower: String,
    pub raw_attrs: &'a str,
    pub tag_start: usize,
    pub gt_pos: usize,
    pub self_closing: bool,
    pub inner_end: usize,
    pub close_end: usize,
}

pub(crate) fn scan_sfc_top_tags(text: &str, include_svelte_landmarks: bool) -> Vec<SfcRawTag<'_>> {
    let mut tags = Vec::new();
    let mut i = 0usize;
    let len = text.len();

    while i < len {
        let Some(rel_lt) = text[i..].find('<') else {
            break;
        };
        i += rel_lt;
        if text[i..].starts_with("<!--") {
            match text[i + 4..].find("-->") {
                Some(end) => {
                    i = i + 4 + end + 3;
                    continue;
                }
                None => break,
            }
        }
        let Some(first_byte) = text.as_bytes().get(i + 1) else {
            break;
        };
        if !first_byte.is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let mut name_end = i + 1;
        while text
            .as_bytes()
            .get(name_end)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
        {
            name_end += 1;
        }
        let tag_lower = text[i + 1..name_end].to_ascii_lowercase();
        let Some((gt_pos, self_closing)) = find_tag_gt(text, name_end) else {
            i = name_end;
            continue;
        };
        let attr_end = if self_closing {
            text[name_end..gt_pos]
                .rfind('/')
                .map_or(gt_pos, |pos| name_end + pos)
        } else {
            gt_pos
        };
        let raw_attrs = &text[name_end..attr_end];

        let is_sfc_section = matches!(tag_lower.as_str(), "script" | "style" | "template");
        let is_svelte_landmark = include_svelte_landmarks
            && matches!(
                tag_lower.as_str(),
                "main"
                    | "section"
                    | "header"
                    | "nav"
                    | "article"
                    | "aside"
                    | "footer"
                    | "form"
                    | "dialog"
            );
        if !is_sfc_section && !is_svelte_landmark {
            i = gt_pos + 1;
            continue;
        }

        let (inner_end, close_end) = if self_closing {
            (gt_pos + 1, gt_pos + 1)
        } else if tag_lower == "template" {
            find_matching_template_close(text, gt_pos + 1).unwrap_or((len, len))
        } else if is_sfc_section {
            find_closing_tag_ci(text, gt_pos + 1, &tag_lower).unwrap_or((len, len))
        } else {
            find_closing_tag_ci(text, gt_pos + 1, &tag_lower).unwrap_or((gt_pos + 1, gt_pos + 1))
        };

        tags.push(SfcRawTag {
            tag_lower,
            raw_attrs,
            tag_start: i,
            gt_pos,
            self_closing,
            inner_end,
            close_end,
        });
        i = close_end;
    }

    tags
}

pub(crate) fn extract_sfc_sections(source: &str) -> SfcSections<'_> {
    let mut scripts = Vec::new();
    let mut styles = Vec::new();
    let mut markup_ranges = Vec::new();
    let mut cursor = 0usize;

    for tag in scan_sfc_top_tags(source, false) {
        if !matches!(tag.tag_lower.as_str(), "script" | "style") {
            continue;
        }
        if tag.tag_start > cursor {
            markup_ranges.push((cursor, tag.tag_start));
        }
        cursor = tag.close_end.max(cursor);

        if tag.self_closing {
            continue;
        }
        let inner_start = tag.gt_pos + 1;
        if tag.inner_end <= inner_start {
            continue;
        }
        let content = &source[inner_start..tag.inner_end];
        if content.trim().is_empty() {
            continue;
        }
        if tag.tag_lower == "script" {
            if !attr_has_word(tag.raw_attrs, "src") {
                let line_offset = source[..inner_start]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count();
                scripts.push(SfcScriptBlock {
                    lang: detect_sfc_script_lang(tag.raw_attrs),
                    raw_attrs: tag.raw_attrs,
                    content,
                    byte_offset: inner_start,
                    line_offset,
                });
            }
        } else {
            let allow_line_comment = attr_has_word(tag.raw_attrs, "scss")
                || attr_has_word(tag.raw_attrs, "less")
                || attr_has_word(tag.raw_attrs, "sass")
                || attr_has_word(tag.raw_attrs, "stylus")
                || attr_has_word(tag.raw_attrs, "pcss");
            styles.push(SfcStyleBlock {
                content,
                byte_offset: inner_start,
                allow_line_comment,
            });
        }
    }

    if cursor < source.len() {
        markup_ranges.push((cursor, source.len()));
    }

    SfcSections {
        scripts,
        styles,
        markup_ranges,
    }
}

pub(crate) fn extract_sfc_script_blocks(source: &str) -> Vec<SfcScriptBlock<'_>> {
    extract_sfc_sections(source).scripts
}
