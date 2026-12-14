//! Stream JSON into the visible skeleton, retaining complete key sets for shape comparisons.

use super::{DigestKind, clip_row};
use agyrs_core::budget::slice_safe_chars;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Number;
use std::collections::BTreeMap;
use std::fmt::{self, Write};

const MAX_JSON_DEPTH: usize = 4;
const MAX_JSON_KEYS: usize = 12;
const MAX_JSON_STR_CHARS: usize = 80;
const NDJSON_SAMPLE_SIZE: usize = 5;
const MAX_NDJSON_KEY_SCAN: usize = 2_000;

enum Preview {
    Object {
        // The first occurrence fixes the display position, the last supplies the value.
        positions: BTreeMap<String, usize>,
        values: Vec<Preview>,
    },
    Array {
        len: usize,
        items: Vec<Preview>,
    },
    String(String),
    Number(Number),
    Bool(bool),
    Null,
}

#[derive(Clone, Copy)]
enum Capture {
    Preview(usize),
    KeysOnly,
    Skip,
}

impl Capture {
    fn child(self) -> Self {
        match self {
            Self::Preview(depth) if depth < MAX_JSON_DEPTH => Self::Preview(depth + 1),
            _ => Self::Skip,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Capture {
    type Value = Preview;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Preview, D::Error> {
        // Keep serde_json's number, surrogate and recursion checks even for discarded
        // subtrees. Its specialized deserialize_ignored_any relaxes those checks.
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Capture {
    type Value = Preview;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Preview, E> {
        Ok(Preview::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Preview, E> {
        Ok(Preview::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Preview, E> {
        Ok(Preview::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Preview, E> {
        Ok(Preview::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Preview, E> {
        Ok(Number::from_f64(value).map_or(Preview::Null, Preview::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Preview, E> {
        if !matches!(self, Self::Preview(_)) {
            return Ok(Preview::Null);
        }
        let prefix = slice_safe_chars(value, MAX_JSON_STR_CHARS + 1);
        let escaped = prefix.replace('\n', "\\n").replace('\r', "\\r");
        let head = slice_safe_chars(&escaped, MAX_JSON_STR_CHARS);
        let text = if head.len() < escaped.len() {
            format!("\"{head}...(len={})\"", value.chars().count())
        } else {
            format!("\"{head}\"")
        };
        Ok(Preview::String(text))
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Preview, M::Error> {
        if matches!(self, Self::Skip) {
            while map.next_entry_seed(Self::Skip, Self::Skip)?.is_some() {}
            return Ok(Preview::Null);
        }
        let child = self.child();
        let mut positions = BTreeMap::new();
        let mut values = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let next = positions.len();
            let index = *positions.entry(key).or_insert(next);
            if index >= MAX_JSON_KEYS || matches!(child, Self::Skip) {
                map.next_value_seed(Self::Skip)?;
            } else if index == values.len() {
                values.push(map.next_value_seed(child)?);
            } else {
                values[index] = map.next_value_seed(child)?;
            }
        }
        Ok(Preview::Object { positions, values })
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Preview, S::Error> {
        let child = self.child();
        let mut len = 0;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(child)? {
            len += 1;
            if !matches!(child, Self::Skip) {
                // Keep the first two and a rolling last item, regardless of array length.
                items.truncate(2);
                items.push(item);
            }
        }
        Ok(Preview::Array { len, items })
    }
}

impl Preview {
    fn same_object_shape(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Object { positions: a, .. }, Self::Object { positions: b, .. }) => {
                a.keys().eq(b.keys())
            }
            _ => false,
        }
    }

    fn render(&self, indent: usize, out: &mut String) {
        let pad = " ".repeat(indent);
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(n) => {
                let _ = write!(out, "{n}");
            }
            Self::String(text) => out.push_str(text),
            Self::Object { positions, .. } if positions.is_empty() => out.push_str("{}"),
            Self::Object { positions, values } if values.is_empty() => {
                let _ = write!(out, "{{{} keys}}", positions.len());
            }
            Self::Object { positions, values } => {
                let mut names = [""; MAX_JSON_KEYS];
                for (key, &index) in positions {
                    if index < MAX_JSON_KEYS {
                        names[index] = key;
                    }
                }
                out.push_str("{\n");
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push_str(",\n");
                    }
                    let _ = write!(out, "{pad}  {}: ", names[index]);
                    value.render(indent + 2, out);
                }
                let omitted = positions.len() - values.len();
                if omitted > 0 {
                    let _ = write!(out, "\n{pad}  ... (+{omitted} more keys)");
                }
                let _ = write!(out, "\n{pad}}}");
            }
            Self::Array { len: 0, .. } => out.push_str("[]"),
            Self::Array { len, items } if items.is_empty() => {
                let _ = write!(out, "[{len} items]");
            }
            Self::Array { len, items } => {
                let _ = write!(out, "[ // {len} items\n{pad}  [0]: ");
                items[0].render(indent + 2, out);
                let show_second = *len == 2 || (*len > 2 && !items[0].same_object_shape(&items[1]));
                if show_second {
                    let _ = write!(out, ",\n{pad}  [1]: ");
                    items[1].render(indent + 2, out);
                }
                if *len > 2 {
                    let omitted = len - 2 - usize::from(show_second);
                    if omitted > 0 {
                        let _ = write!(out, "\n{pad}  ... ({omitted} more items)");
                    }
                    let _ = write!(out, "\n{pad}  [{}]: ", len - 1);
                    items[2].render(indent + 2, out);
                }
                let _ = write!(out, "\n{pad}]");
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static PARSE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse(text: &str, capture: Capture) -> Option<Preview> {
    #[cfg(test)]
    PARSE_COUNT.set(PARSE_COUNT.get() + 1);
    let mut de = serde_json::Deserializer::from_str(text);
    let preview = capture.deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(preview)
}

pub(super) fn try_json_digest(normalized: &str, raw_bytes: usize) -> Option<(DigestKind, String)> {
    let trimmed = normalized.trim();
    if !trimmed.starts_with(['{', '[']) {
        return None;
    }
    // Adjacent containers without a comma cannot belong to one JSON document.
    // Validate the records once in the same pass that counts their keys.
    if let Some((first, rest)) = trimmed.split_once('\n')
        && first.trim_end().ends_with(['}', ']'])
        && rest.trim_start().starts_with(['{', '['])
    {
        let body = render_ndjson(normalized, raw_bytes)?;
        return Some((DigestKind::Ndjson, body));
    }
    let preview = parse(trimmed, Capture::Preview(0))?;
    let shape = match &preview {
        Preview::Object { positions, .. } => format!("object ({} keys)", positions.len()),
        Preview::Array { len, .. } => format!("array ({len} items)"),
        _ => return None,
    };
    let mut body = format!("[digest: json | {raw_bytes} B | {shape}]\n");
    preview.render(0, &mut body);
    Some((DigestKind::Json, body))
}

fn render_ndjson(normalized: &str, raw_bytes: usize) -> Option<String> {
    let mut records = normalized
        .lines()
        .enumerate()
        .map(|(i, line)| (i + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty())
        .peekable();
    let mut count = 0;
    let mut objects = 0;
    let mut key_counts = BTreeMap::<String, usize>::new();
    let mut rows = String::new();
    while let Some((line_no, line)) = records.next() {
        count += 1;
        let show = count <= 2 || records.peek().is_none();
        let sample = count <= NDJSON_SAMPLE_SIZE;
        let scan_keys = count <= MAX_NDJSON_KEY_SCAN && line.starts_with('{');
        if !show && !sample && !scan_keys {
            continue;
        }
        let capture = if show {
            Capture::Preview(1)
        } else {
            Capture::KeysOnly
        };
        let record = parse(line, capture);
        if sample && !matches!(record, Some(Preview::Object { .. } | Preview::Array { .. })) {
            return None;
        }
        if show {
            if count > 3 {
                let _ = writeln!(rows, "... ({} records omitted) ...", count - 3);
            }
            let _ = write!(rows, "L{line_no}: ");
            match &record {
                Some(value) => value.render(0, &mut rows),
                None => rows.push_str(clip_row(line)),
            }
            rows.push('\n');
        }
        if scan_keys && let Some(Preview::Object { positions, .. }) = record {
            objects += 1;
            for key in positions.into_keys() {
                *key_counts.entry(key).or_default() += 1;
            }
        }
    }
    if count < 3 {
        return None;
    }
    let mut out = format!("[digest: ndjson | {count} records | {raw_bytes} B]\n");
    if !key_counts.is_empty() {
        let mut top_keys: Vec<_> = key_counts.into_iter().collect();
        // A stable sort preserves the map's lexical order for equal frequencies.
        top_keys.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let keys: Vec<_> = top_keys
            .into_iter()
            .take(MAX_JSON_KEYS)
            .map(|(key, n)| format!("{key}({n}/{objects})"))
            .collect();
        let _ = writeln!(out, "Keys: {}", keys.join(", "));
    }
    out.push_str(rows.trim_end());
    Some(out)
}
