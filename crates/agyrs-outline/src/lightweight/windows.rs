//! Windows batch label ranges and XML/MSBuild elements. No shell or XML entity evaluation.

use crate::ts::extract::{MAX_CONTAINER_DEPTH, clean_name, leaf_symbol};
use agyrs_core::OutlineSymbol;

pub(crate) fn batch_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut labels: Vec<OutlineSymbol> = Vec::new();
    let mut continued = false;
    for (index, line) in lines.iter().enumerate() {
        let command = line.trim_start().trim_start_matches('@').trim_start();
        let continuation = continued;
        continued = line.bytes().rev().take_while(|&b| b == b'^').count() % 2 == 1;
        if continuation || command.starts_with("::") {
            continue;
        }
        let Some(label) = command
            .strip_prefix(':')
            .and_then(|s| s.split_whitespace().next())
        else {
            continue;
        };
        if label.starts_with(':') || label.eq_ignore_ascii_case("eof") {
            continue;
        }
        if let Some(previous) = labels.last_mut() {
            previous.end_line = index;
        }
        labels.push(leaf_symbol("label", label, (index + 1, lines.len()), true));
    }
    labels
}

/// Skip quoted attribute values and the internal subset of a DOCTYPE declaration.
fn tag_end(text: &str) -> Option<usize> {
    for (prefix, terminator) in [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return Some(prefix.len() + rest.find(terminator)? + terminator.len());
        }
    }
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut brackets = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(delimiter) = quote {
            if byte == delimiter {
                quote = None;
            }
            index += 1;
            continue;
        }
        if brackets > 0 && text[index..].starts_with("<!--") {
            let end = text[index + 4..].find("-->")?;
            index += 4 + end + 3;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'[' => brackets += 1,
            b']' => brackets = brackets.saturating_sub(1),
            b'>' if brackets == 0 => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

fn element_detail(mut attributes: &str) -> Option<String> {
    while let Some((key, rest)) = attributes.split_once('=') {
        let raw = rest.trim_start();
        let Some(key) = key.split_whitespace().last() else {
            attributes = raw.find(char::is_whitespace).map_or("", |end| &raw[end..]);
            continue;
        };
        let Some(quote) = raw.chars().next().filter(|c| matches!(*c, '\'' | '"')) else {
            attributes = raw.find(char::is_whitespace).map_or("", |end| &raw[end..]);
            continue;
        };
        let (value, tail) = raw[1..].split_once(quote)?;
        attributes = tail;
        if matches!(
            key,
            "Name" | "name" | "id" | "Id" | "Include" | "Update" | "Project" | "Label"
        ) {
            return Some(clean_name(value, 100));
        }
    }
    None
}

fn append_element(
    stack: &mut [OutlineSymbol],
    out: &mut Vec<OutlineSymbol>,
    element: OutlineSymbol,
) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(element);
    } else {
        out.push(element);
    }
}

pub(crate) fn xml_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let source = lines.join("\n");
    let mut rest = source.as_str();
    let mut line = 1;
    let mut output = Vec::new();
    let mut stack: Vec<OutlineSymbol> = Vec::new();
    let mut skipped = 0usize;
    while let Some(start) = rest.find('<') {
        line += rest[..start].matches('\n').count();
        let start_line = line;
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else { break };
        let tag = &rest[1..end - 1];
        line += tag.matches('\n').count();
        rest = &rest[end..];
        if tag.starts_with(['!', '?']) {
            continue;
        }
        if let Some(closing) = tag.strip_prefix('/') {
            if skipped > 0 {
                skipped -= 1;
            } else if stack
                .last()
                .is_some_and(|parent| parent.name == closing.trim())
                && let Some(mut parent) = stack.pop()
            {
                parent.end_line = line;
                append_element(&mut stack, &mut output, parent);
            }
            continue;
        }
        let empty = tag.ends_with('/');
        if stack.len() == MAX_CONTAINER_DEPTH {
            skipped += usize::from(!empty);
            continue;
        }
        let content = tag.trim_end_matches('/');
        let (name, attributes) = content
            .split_once(char::is_whitespace)
            .unwrap_or((content, ""));
        if name.is_empty() {
            continue;
        }
        let mut element = leaf_symbol("tag", name, (start_line, line), true);
        element.detail = element_detail(attributes);
        if empty {
            append_element(&mut stack, &mut output, element);
        } else {
            stack.push(element);
        }
    }
    while let Some(mut parent) = stack.pop() {
        parent.end_line = lines.len();
        append_element(&mut stack, &mut output, parent);
    }
    output
}
