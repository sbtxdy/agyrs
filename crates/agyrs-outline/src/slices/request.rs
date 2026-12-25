use agyrs_core::ToolOutput;
use agyrs_core::args::{
    ArrayParseError, CorruptedItem, HOST_TOP_LEVEL_EXTRA_KEYS, collect_unknown_key_errors,
    format_corrupted_array_error, format_unknown_keys_error, parse_maybe_json_array,
    parse_strict_optional_bool, value_kind,
};
use agyrs_core::encoding::{RequestedEncoding, normalize_requested_encoding};
use serde_json::{Map, Value, json};

pub const MAX_SLICE_RADIUS: usize = 200;
pub const MAX_SLICE_CONTEXT_LINES: usize = 200;
const CORRUPTED_FALLBACK_ADVICE: &str =
    "immediately fall back to parallel built-in read_file(StartLine, EndLine) calls.";

fn corrupted_slices_err(items: &[CorruptedItem]) -> ToolOutput {
    ToolOutput::err(format_corrupted_array_error(
        "Validation failed",
        "read_slices",
        items,
        CORRUPTED_FALLBACK_ADVICE,
    ))
}

#[derive(Debug, Clone)]
pub(super) enum Selector {
    From(usize),
    Range(usize, usize),
    Around {
        line: usize,
        radius: usize,
    },
    Symbol {
        name: String,
        kind: Option<String>,
        context: usize,
    },
}

#[derive(Debug, Clone)]
pub(super) struct ErrorCursor {
    pub start_char: usize,
    pub rev: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ReadSlice {
    pub(crate) path: String,
    pub(super) expected_rev: Option<String>,
    pub(super) start_char: usize,
    pub(super) input_index: usize,
    pub(super) selector: Selector,
    pub(super) error_cursor: Option<ErrorCursor>,
}

impl ReadSlice {
    // Replay the failed selector itself, including just the failing member of symbols[].
    pub(super) fn error_arguments(&self, rev: &str, start_char: usize) -> Value {
        let mut item = match &self.selector {
            Selector::From(1) => json!({}),
            Selector::From(start) => json!({"start_line":start}),
            Selector::Range(start, end) => json!({"start_line":start, "end_line":end}),
            Selector::Around { line, radius } => json!({"line":line, "radius":radius}),
            Selector::Symbol {
                name,
                kind,
                context,
            } => {
                let mut item = json!({"symbol":name});
                if let Some(kind) = kind {
                    item["kind"] = json!(kind);
                }
                if *context > 0 {
                    item["context_lines"] = json!(context);
                }
                item
            }
        };
        item["path"] = json!(self.path);
        item["error_cursor"] = json!(format!("{}:{rev}", self.input_index));
        if start_char > 0 {
            item["start_char"] = json!(start_char);
        }
        item
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReadSlicesRequest {
    pub(crate) slices: Vec<ReadSlice>,
    pub(super) explicit_cwd: bool,
    pub(super) since_rev: Option<String>,
    pub(super) dedup: bool,
    pub(super) session_id: Option<String>,
    pub(crate) encoding: Option<(RequestedEncoding, String)>,
    pub(crate) max_chars: Option<usize>,
    pub(crate) skeleton_fallback: bool,
    pub(super) preview_lines: Option<usize>,
}

fn number(obj: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "{key} must be a non-negative integer (got {})",
                    value_kind(value)
                )
            }),
    }
}

fn bounded_number(
    obj: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<usize>, String> {
    let value = number(obj, key)?;
    if let Some(n) = value
        && n > max
    {
        return Err(format!(
            "{key}={n} is outside 0..={max}. Set {key} <= {max} or omit it."
        ));
    }
    Ok(value)
}

fn parse_slice(
    obj: &Map<String, Value>,
    input_index: usize,
    has_since_rev: bool,
) -> Result<ReadSlice, String> {
    let unknown = collect_unknown_key_errors(
        obj,
        &[
            "path",
            "expected_rev",
            "error_cursor",
            "since_rev",
            "start_char",
            "start_line",
            "end_line",
            "line",
            "radius",
            "symbol",
            "kind",
            "context_lines",
        ],
        &[],
        &[],
        "",
    );
    if !unknown.is_empty() {
        return Err(unknown.join(", "));
    }
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
        .ok_or("path must be a non-empty string")?;
    let start = number(obj, "start_line")?;
    let expected_rev = match obj.get("expected_rev") {
        None | Some(Value::Null) => None,
        Some(Value::String(value))
            if value.len() == 12 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(value.to_ascii_lowercase())
        }
        _ => return Err("expected_rev must be a 12-hex revision".into()),
    };
    let offset = number(obj, "start_char")?.unwrap_or(0);
    let (input_index, start_char, error_cursor) = match obj.get("error_cursor") {
        None | Some(Value::Null) => (input_index, offset, None),
        Some(Value::String(cursor)) if expected_rev.is_none() => {
            let (index, rev) = cursor.split_once(':').ok_or("invalid error_cursor")?;
            let index = index
                .parse::<usize>()
                .ok()
                .filter(|index| *index < 30)
                .ok_or("invalid error_cursor slice index")?;
            if rev.len() != 12 || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("invalid error_cursor revision".into());
            }
            // Diagnostic offsets apply to the rendered error, never to the source line.
            (
                index,
                0,
                Some(ErrorCursor {
                    start_char: offset,
                    rev: rev.to_ascii_lowercase(),
                }),
            )
        }
        _ => return Err("invalid error_cursor; replay the exact continuation".into()),
    };
    if start_char > 0 && ((start.is_none() && !has_since_rev) || expected_rev.is_none()) {
        return Err("start_char requires start_line and expected_rev".into());
    }
    let end = number(obj, "end_line")?;
    let line = number(obj, "line")?;
    let radius = bounded_number(obj, "radius", MAX_SLICE_RADIUS)?;
    let context = bounded_number(obj, "context_lines", MAX_SLICE_CONTEXT_LINES)?;
    let symbol = obj.get("symbol").filter(|v| !v.is_null());
    let kind = match obj.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(kind)) if symbol.is_some() && !kind.trim().is_empty() => {
            Some(kind.trim().to_owned())
        }
        _ => return Err("kind requires a symbol selector and a non-empty kind name".into()),
    };
    let selector = match (start, end, line, radius, symbol, context) {
        (start, None, None, None, None, None) if start != Some(0) => {
            Selector::From(start.unwrap_or(1))
        }
        (Some(start), Some(end), None, None, None, None) if start > 0 && end >= start => {
            Selector::Range(start, end)
        }
        (None, None, Some(line), radius, None, None) if line > 0 => Selector::Around {
            line,
            radius: radius.unwrap_or(8),
        },
        (None, None, None, None, Some(Value::String(name)), context) if !name.trim().is_empty() => {
            Selector::Symbol {
                name: name.trim().to_owned(),
                kind,
                context: context.unwrap_or(0),
            }
        }
        _ => {
            return Err(format!(
                "use path alone, start_line >= 1 with optional end_line >= start_line, line >= 1 with radius <= {MAX_SLICE_RADIUS}, or symbol with context_lines <= {MAX_SLICE_CONTEXT_LINES}"
            ));
        }
    };
    Ok(ReadSlice {
        path: path.to_owned(),
        expected_rev,
        start_char,
        input_index,
        selector,
        error_cursor,
    })
}

pub(crate) fn parse_read_slices_from_json(args: &Value) -> Result<ReadSlicesRequest, ToolOutput> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolOutput::err("Error: expected an object"))?;
    let unknown = collect_unknown_key_errors(
        obj,
        &[
            "cwd",
            "slices",
            "since_rev",
            "dedup",
            "session_id",
            "encoding",
            "max_chars",
            "preview_lines",
            "skeleton_fallback",
        ],
        HOST_TOP_LEVEL_EXTRA_KEYS,
        &[],
        "",
    );
    if !unknown.is_empty() {
        return Err(ToolOutput::err(format_unknown_keys_error(
            "read_slices",
            &unknown,
        )));
    }
    let raw_slices = obj.get("slices");
    let items = match parse_maybe_json_array(raw_slices) {
        Ok(arr) if arr.is_empty() => {
            return Err(corrupted_slices_err(&[CorruptedItem {
                label: "slices".to_string(),
                value: Value::Array(arr),
                expected: "a non-empty array of slice objects".to_string(),
            }]));
        }
        Ok(arr) => arr,
        Err(ArrayParseError::CorruptedLiteral { value, .. }) => {
            return Err(corrupted_slices_err(&[CorruptedItem {
                label: "slices".to_string(),
                value,
                expected: "an array of slice objects".to_string(),
            }]));
        }
        Err(ArrayParseError::WrongType { .. })
            if matches!(raw_slices, Some(Value::Bool(_) | Value::Null)) =>
        {
            return Err(corrupted_slices_err(&[CorruptedItem {
                label: "slices".to_string(),
                value: raw_slices.cloned().unwrap_or(Value::Null),
                expected: "an array of slice objects".to_string(),
            }]));
        }
        Err(_) => {
            return Err(ToolOutput::err(
                "Error: slices must be an array of 1–30 items",
            ));
        }
    };
    if items.len() > 30 {
        return Err(ToolOutput::err(
            "Error: slices must be an array of 1–30 items",
        ));
    }
    let mut corrupted = Vec::new();
    let mut slice_objs = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        match item {
            Value::Object(map) => slice_objs.push((i, map)),
            other => corrupted.push(CorruptedItem {
                label: format!("slices[{i}]"),
                value: other,
                expected: "a slice object ({ path, ... })".to_string(),
            }),
        }
    }
    if !corrupted.is_empty() {
        return Err(corrupted_slices_err(&corrupted));
    }
    let session_id = match obj.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.trim().is_empty() && id.len() <= 256 => {
            Some(id.trim().to_owned())
        }
        _ => {
            return Err(ToolOutput::err(
                "Error: session_id must be a non-empty string (<=256 bytes)",
            ));
        }
    };
    let nested_revs: Vec<&Value> = slice_objs
        .iter()
        .filter_map(|(_, item)| item.get("since_rev").filter(|v| !v.is_null()))
        .collect();
    let top_rev = obj.get("since_rev").filter(|v| !v.is_null());
    if nested_revs.len() + usize::from(top_rev.is_some()) > 1 {
        return Err(ToolOutput::err("Error: pass since_rev only once"));
    }
    let since_rev = match nested_revs.first().copied().or(top_rev) {
        None => None,
        Some(Value::String(rev))
            if rev.len() == 12 && rev.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            if slice_objs.len() != 1
                || slice_objs[0].1.iter().any(|(key, value)| {
                    !value.is_null()
                        && !matches!(
                            key.as_str(),
                            "path" | "since_rev" | "start_char" | "expected_rev"
                        )
                })
            {
                return Err(ToolOutput::err(
                    "Error: since_rev requires one path and no line or symbol selector",
                ));
            }
            Some(rev.to_ascii_lowercase())
        }
        _ => {
            return Err(ToolOutput::err(
                "Error: since_rev must be a 12-hex revision",
            ));
        }
    };
    let preview_lines = number(obj, "preview_lines").map_err(ToolOutput::err)?;
    if preview_lines == Some(0) {
        return Err(ToolOutput::err("Error: preview_lines must be positive"));
    }
    if preview_lines.is_some()
        && (since_rev.is_some()
            || slice_objs.len() != 1
            || slice_objs[0].1.iter().any(|(key, value)| {
                !value.is_null() && !matches!(key.as_str(), "path" | "expected_rev")
            }))
    {
        return Err(ToolOutput::err(
            "Error: preview_lines requires one path without since_rev or other selectors",
        ));
    }
    let has_since_rev = since_rev.is_some();
    let dedup = parse_strict_optional_bool(obj.get("dedup"), "dedup")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    if has_since_rev && dedup {
        return Err(ToolOutput::err("Use dedup or since_rev, not both."));
    }
    let mut slices = Vec::new();
    for (i, mut map) in slice_objs {
        let parse = |obj: &Map<String, Value>| {
            parse_slice(obj, i, has_since_rev)
                .map_err(|err| ToolOutput::err(format!("Error: slices[{i}]: {err}")))
        };
        if let Some(names) = map.remove("symbols").filter(|v| !v.is_null()) {
            if map.get("error_cursor").is_some_and(|v| !v.is_null()) {
                return Err(ToolOutput::err("error_cursor requires a single selector"));
            }
            let names = names.as_array().filter(|v| !v.is_empty()).ok_or_else(|| {
                ToolOutput::err(format!(
                    "Error: slices[{i}].symbols must be a non-empty array of names"
                ))
            })?;
            if map.get("symbol").is_some_and(|v| !v.is_null()) || names.len() + slices.len() > 30 {
                return Err(ToolOutput::err(
                    "Use symbol or symbols, with at most 30 expanded slices",
                ));
            }
            for name in names {
                if !name.is_string() {
                    return Err(ToolOutput::err(format!(
                        "Error: slices[{i}].symbols requires string names"
                    )));
                }
                map.insert("symbol".into(), name.clone());
                slices.push(parse(&map)?);
            }
        } else {
            slices.push(parse(&map)?);
        }
    }
    if slices.len() > 30 {
        return Err(ToolOutput::err(
            "Error: at most 30 expanded slices are supported",
        ));
    }
    let encoding = match obj.get("encoding") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let encoding = normalize_requested_encoding(raw).ok_or_else(|| {
                ToolOutput::err(format!(
                    "Error: unsupported encoding '{raw}' (supported: auto, utf-8, utf-16le, utf-16be, gb18030, gbk)."
                ))
            })?;
            Some((encoding, raw.trim().to_owned()))
        }
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: unsupported encoding {other} (supported: auto, utf-8, utf-16le, utf-16be, gb18030, gbk)."
            )));
        }
    };
    let max_chars = number(obj, "max_chars").map_err(ToolOutput::err)?;
    if max_chars == Some(0) {
        return Err(ToolOutput::err("Error: max_chars must be positive"));
    }
    let skeleton_fallback =
        parse_strict_optional_bool(obj.get("skeleton_fallback"), "skeleton_fallback")
            .map_err(ToolOutput::err)?
            .unwrap_or(false);
    Ok(ReadSlicesRequest {
        slices,
        explicit_cwd: obj
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|cwd| !cwd.trim().is_empty()),
        since_rev,
        dedup,
        session_id,
        encoding,
        max_chars,
        preview_lines,
        skeleton_fallback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invalid_slice_number_identifies_the_input_without_echoing_values() {
        let err = parse_read_slices_from_json(&json!({
            "toolSummary":"PRIVATE_SUMMARY",
            "slices":[
                {"path":"a.rs", "start_line":null},
                {"path":"b.rs", "symbols":["f", "g"]},
                {"path":"c.rs", "start_line":{"token":"PRIVATE_LINE"}}
            ]
        }))
        .unwrap_err();
        assert!(
            err.is_error
                && err
                    .text
                    .contains("slices[2]: start_line must be a non-negative integer (got object)"),
            "{}",
            err.text
        );
        assert!(!err.text.contains("PRIVATE_"), "{}", err.text);
    }

    #[test]
    fn read_slices_encoding_error_echoes_value_and_lists_supported() {
        for (input, expected_fragment) in [(json!("latin1"), "'latin1'"), (json!(123), "123")] {
            let err = parse_read_slices_from_json(&json!({
                "slices": [{ "path": "a.rs" }],
                "encoding": input,
            }))
            .expect_err("unsupported encoding must fail");
            assert!(err.is_error);
            assert!(
                err.text.contains("unsupported encoding")
                    && err.text.contains(expected_fragment)
                    && err
                        .text
                        .contains("auto, utf-8, utf-16le, utf-16be, gb18030, gbk"),
                "unexpected error text: {}",
                err.text
            );
        }
    }
}
