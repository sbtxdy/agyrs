//! Tolerant JSON argument parsers and host-corruption diagnostics.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

fn parse_optional_bool(val: Option<&Value>) -> Option<bool> {
    match val? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_optional_usize(val: Option<&Value>) -> Option<usize> {
    const U64_UPPER_BOUND_F64: f64 = (1u128 << 64) as f64;
    match val? {
        Value::Number(n) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .or_else(|| {
                n.as_f64()
                    .filter(|f| {
                        f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f < U64_UPPER_BOUND_F64
                    })
                    .and_then(|f| usize::try_from(f as u64).ok())
            }),
        Value::String(s) => s.trim().parse::<usize>().ok(),
        _ => None,
    }
}

fn parse_finite_f64(val: Option<&Value>) -> Option<f64> {
    let parsed = match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    parsed.filter(|f| f.is_finite())
}

pub fn parse_clamped_usize(val: Option<&Value>, min: usize, max: usize, default: usize) -> usize {
    parse_clamped_u64(val, min as u64, max as u64, default as u64) as usize
}

fn parse_clamped_u64(val: Option<&Value>, min: u64, max: u64, default: u64) -> u64 {
    match parse_finite_f64(val) {
        Some(f) if f <= min as f64 => min,
        Some(f) if f >= max as f64 => max,
        Some(f) => (f.trunc() as u64).clamp(min, max),
        None => default.clamp(min, max),
    }
}

/// JSON type only, for diagnostics where even a scalar value may be sensitive.
pub fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub fn describe_value_type(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => format!("boolean ({b})"),
        Some(Value::Number(n)) => format!("number ({n})"),
        Some(Value::String(s)) => format!("string (len={})", s.chars().count()),
        Some(Value::Array(a)) => format!("array (len={})", a.len()),
        Some(Value::Object(_)) => "object".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ArrayParseError {
    Missing,
    CorruptedLiteral { detail: String, value: Value },
    InvalidJson { detail: String },
    WrongType { detail: String },
}

pub fn parse_maybe_json_array(value: Option<&Value>) -> Result<Vec<Value>, ArrayParseError> {
    let Some(v) = value else {
        return Err(ArrayParseError::Missing);
    };
    match v {
        Value::Array(arr) => Ok(arr.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(ArrayParseError::WrongType {
                    detail: "empty string".to_string(),
                });
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Array(arr)) => Ok(arr),
                Ok(other @ (Value::Null | Value::Bool(_))) => {
                    Err(ArrayParseError::CorruptedLiteral {
                        detail: describe_value_type(Some(&other)),
                        value: other,
                    })
                }
                Ok(other) => Err(ArrayParseError::InvalidJson {
                    detail: format!(
                        "decoded to {} instead of a JSON array",
                        describe_value_type(Some(&other))
                    ),
                }),
                Err(e) => Err(ArrayParseError::InvalidJson {
                    detail: e.to_string(),
                }),
            }
        }
        other => Err(ArrayParseError::WrongType {
            detail: describe_value_type(Some(other)),
        }),
    }
}

fn bare_bracketed_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\[(?:\[[^\[\]"'{},\s]+\]|[^\[\]"'{},\s]+)\][./\\_-][^\r\n"'{}]*$"#)
            .expect("valid static regex")
    })
}

pub fn parse_maybe_string_or_json_array(
    value: Option<&Value>,
) -> Result<Vec<Value>, ArrayParseError> {
    match parse_maybe_json_array(value) {
        Ok(arr) => Ok(arr),
        Err(err @ (ArrayParseError::Missing | ArrayParseError::CorruptedLiteral { .. })) => {
            Err(err)
        }
        Err(err) => {
            if let Some(Value::String(s)) = value {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(err);
                }
                if (trimmed.starts_with('[') && !bare_bracketed_path_re().is_match(trimmed))
                    || trimmed.starts_with('{')
                    || trimmed.starts_with("```")
                    || trimmed.contains('\r')
                    || trimmed.contains('\n')
                {
                    return Err(err);
                }
                if let ArrayParseError::InvalidJson { ref detail } = err
                    && detail.starts_with("decoded to ")
                {
                    return Err(err);
                }
                return Ok(vec![Value::String(trimmed.to_string())]);
            }
            Err(err)
        }
    }
}

pub struct CorruptedItem {
    pub label: String,
    pub value: Value,
    pub expected: String,
}

pub fn format_corrupted_array_error(
    header: &str,
    tool_name: &str,
    items: &[CorruptedItem],
    fallback_advice: &str,
) -> String {
    let mut lines = vec![format!(
        "{header}: nested argument serialization corruption detected in call_mcp_tool."
    )];
    for item in items.iter().take(8) {
        lines.push(format!(
            "- {}: received {} instead of {}",
            item.label,
            describe_value_type(Some(&item.value)),
            item.expected
        ));
    }
    if items.len() > 8 {
        lines.push(format!(
            "- ... (+{} more corrupted entries)",
            items.len() - 8
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "Hint: untyped call_mcp_tool Arguments can occasionally collapse nested objects/arrays into booleans, null, or an empty array. Do NOT retry the same {tool_name} payload — {fallback_advice}"
    ));
    lines.join("\n")
}

/// Host-injected metadata keys accepted silently on top-level MCP tool calls.
pub const HOST_TOP_LEVEL_EXTRA_KEYS: &[&str] = &["toolSummary"];

pub fn parse_strict_optional_bool(
    val: Option<&Value>,
    field: &str,
) -> Result<Option<bool>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    parse_optional_bool(Some(v)).map(Some).ok_or_else(|| {
        format!(
            "Error: '{field}' must be a boolean (got {}).",
            describe_value_type(Some(v))
        )
    })
}

pub fn parse_strict_optional_usize(
    val: Option<&Value>,
    field: &str,
) -> Result<Option<usize>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    parse_optional_usize(Some(v)).map(Some).ok_or_else(|| {
        format!(
            "Error: '{field}' must be a non-negative integer (got {}).",
            describe_value_type(Some(v))
        )
    })
}

fn fold_key_ident(key: &str) -> String {
    key.chars()
        .filter(|&c| c != '_' && c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub(crate) fn damerau_levenshtein(a: &[char], b: &[char]) -> usize {
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev_prev = vec![0usize; n + 1];
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(prev_prev[j - 2] + 1);
            }
            curr[j] = best;
        }
        std::mem::swap(&mut prev_prev, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

fn suggest_known_key(
    unknown: &str,
    candidates: &[&'static str],
    extra_folded_hints: &[(&str, &'static str)],
) -> Option<&'static str> {
    let folded = fold_key_ident(unknown);
    if folded.is_empty() {
        return None;
    }
    if let Some(&cand) = candidates.iter().find(|&&c| fold_key_ident(c) == folded) {
        return Some(cand);
    }
    if let Some(&(_, canonical)) = extra_folded_hints.iter().find(|&&(h, _)| h == folded) {
        return Some(canonical);
    }

    let u_chars: Vec<char> = folded.chars().collect();
    let mut best: Option<(&'static str, usize)> = None;
    for &cand in candidates {
        let c_chars: Vec<char> = fold_key_ident(cand).chars().collect();
        let max_dist = match u_chars.len().min(c_chars.len()) {
            0..=2 => 0,
            3..=4 => 1,
            5..=8 => 2,
            _ => 3,
        };
        if max_dist == 0 || u_chars.len().abs_diff(c_chars.len()) > max_dist {
            continue;
        }
        let dist = damerau_levenshtein(&u_chars, &c_chars);
        if dist <= max_dist && best.is_none_or(|(_, best_dist)| dist < best_dist) {
            best = Some((cand, dist));
        }
    }
    best.map(|(cand, _)| cand)
}

/// Checks a JSON object for unknown parameter keys and returns actionable diagnostics
/// with Damerau-Levenshtein `did you mean '...'?` suggestions.
pub fn collect_unknown_key_errors(
    obj: &serde_json::Map<String, Value>,
    suggest_candidates: &[&'static str],
    extra_allowed: &[&str],
    extra_folded_hints: &[(&str, &'static str)],
    key_prefix: &str,
) -> Vec<String> {
    let mut errors = Vec::new();
    for key in obj.keys() {
        if suggest_candidates.contains(&key.as_str()) || extra_allowed.contains(&key.as_str()) {
            continue;
        }
        let display_key = if key_prefix.is_empty() {
            key.clone()
        } else {
            format!("{key_prefix}{key}")
        };
        if let Some(suggestion) = suggest_known_key(key, suggest_candidates, extra_folded_hints) {
            errors.push(format!(
                "Unknown parameter '{display_key}' (did you mean '{suggestion}'?)"
            ));
        } else {
            errors.push(format!("Unknown parameter '{display_key}'"));
        }
    }
    errors
}

pub fn format_unknown_keys_error(tool_name: &str, errors: &[String]) -> String {
    format!(
        "Error: invalid {tool_name} arguments:\n- {}",
        errors.join("\n- ")
    )
}

pub fn with_validation_example(message: &str, example_json: &str) -> String {
    format!("{message}\nExample: {example_json}")
}

/// Options controlling `parse_path_list` validation and error diagnostics.
pub struct PathListOptions<'a> {
    pub tool_name: &'a str,
    pub example_json: &'a str,
    pub fallback_advice: &'a str,
    pub max_items: usize,
    pub item_label: &'a str,
}

/// Validates a string-or-JSON-array `paths` field with host-corruption diagnostics and item limits.
pub fn parse_path_list(raw: &Value, opts: &PathListOptions<'_>) -> Result<Vec<String>, String> {
    parse_named_path_list(raw, "paths", opts)
}

/// Keep the original argument name in errors for fields such as `focus` and `include`.
pub fn parse_named_path_list(
    raw: &Value,
    field: &str,
    opts: &PathListOptions<'_>,
) -> Result<Vec<String>, String> {
    let corrupt_err = |items: &[CorruptedItem]| {
        format_corrupted_array_error(
            "Validation failed",
            opts.tool_name,
            items,
            opts.fallback_advice,
        )
    };
    let parsed = match parse_maybe_string_or_json_array(Some(raw)) {
        Ok(items) => {
            let mut corrupted_items = Vec::new();
            let mut valid = Vec::with_capacity(items.len());
            let mut format_error: Option<String> = None;
            for (i, item) in items.iter().enumerate() {
                if matches!(item, Value::Null | Value::Bool(_)) {
                    corrupted_items.push(CorruptedItem {
                        label: format!("{field}[{i}]"),
                        value: item.clone(),
                        expected: format!("a non-empty {}", opts.item_label),
                    });
                } else if let Some(trimmed) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                {
                    valid.push(trimmed.to_string());
                } else if format_error.is_none() {
                    format_error = Some(with_validation_example(
                        &format!(
                            "Error: {field}[{i}] must be a non-empty {}.",
                            opts.item_label
                        ),
                        opts.example_json,
                    ));
                }
            }
            if !corrupted_items.is_empty() {
                return Err(corrupt_err(&corrupted_items));
            }
            if let Some(err) = format_error {
                return Err(err);
            }
            valid
        }
        Err(ArrayParseError::CorruptedLiteral { value, .. }) => {
            return Err(corrupt_err(&[CorruptedItem {
                label: field.to_string(),
                value,
                expected: format!("an array of {}s", opts.item_label),
            }]));
        }
        Err(ArrayParseError::WrongType { .. }) if matches!(raw, Value::Null | Value::Bool(_)) => {
            return Err(corrupt_err(&[CorruptedItem {
                label: field.to_string(),
                value: raw.clone(),
                expected: format!("an array of {}s", opts.item_label),
            }]));
        }
        Err(err) => {
            let detail = match err {
                ArrayParseError::Missing => "missing".to_string(),
                ArrayParseError::CorruptedLiteral { detail, .. }
                | ArrayParseError::InvalidJson { detail }
                | ArrayParseError::WrongType { detail } => detail,
            };
            return Err(with_validation_example(
                &format!(
                    "Error: '{field}' must be an array of non-empty {}s ({detail}).",
                    opts.item_label
                ),
                opts.example_json,
            ));
        }
    };

    if parsed.len() > opts.max_items {
        return Err(path_list_limit_error(field, opts.max_items));
    }
    Ok(parsed)
}

/// Use the same field names for JSON payloads and typed CLI requests.
pub fn path_list_limit_error(field: &str, max: usize) -> String {
    if field == "paths" {
        format!("Error: limit exceeded (max {max} paths per call).")
    } else {
        format!("Error: '{field}' limit exceeded (max {max} items per call).")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn handles_stringified_arrays_and_bracketed_paths() {
        let parsed = parse_maybe_json_array(Some(&json!(r#"[{"type":"text","pattern":"a"}]"#)))
            .expect("json array string");
        assert_eq!(parsed.len(), 1);

        let corrupted = parse_maybe_json_array(Some(&json!("true")));
        assert!(matches!(
            corrupted,
            Err(ArrayParseError::CorruptedLiteral { .. })
        ));

        let nextjs_path =
            parse_maybe_string_or_json_array(Some(&json!("[id]/page.tsx"))).expect("bracket path");
        assert_eq!(nextjs_path, vec![json!("[id]/page.tsx")]);

        let broken = parse_maybe_string_or_json_array(Some(&json!(r#"["a.ts""#)));
        assert!(broken.is_err());

        assert_eq!(parse_clamped_usize(Some(&json!(500)), 1, 200, 40), 200);
        assert_eq!(parse_clamped_usize(Some(&json!(-5)), 1, 200, 40), 1);
        assert_eq!(parse_clamped_usize(Some(&json!("12")), 1, 200, 40), 12);
        assert_eq!(parse_clamped_usize(None, 1, 200, 40), 40);
        assert_eq!(parse_clamped_u64(Some(&json!(999)), 1, 150, 60), 150);

        let opts = PathListOptions {
            tool_name: "test_tool",
            example_json: r#"{"paths":["src/a.rs"]}"#,
            fallback_advice: "use fallback",
            max_items: 2,
            item_label: "path string",
        };
        assert_eq!(
            parse_path_list(&json!(["a.rs", " b.rs "]), &opts).expect("valid"),
            vec!["a.rs", "b.rs"]
        );
        assert!(parse_path_list(&json!(["a.rs", "b.rs", "c.rs"]), &opts).is_err());
        assert!(
            parse_path_list(&json!(true), &opts)
                .unwrap_err()
                .contains("serialization corruption")
        );
    }

    #[test]
    fn strict_optional_bool_and_usize_reject_fractional_and_out_of_range_floats() {
        assert_eq!(parse_strict_optional_bool(None, "flag"), Ok(None));
        assert_eq!(
            parse_strict_optional_bool(Some(&json!(null)), "flag"),
            Ok(None)
        );
        assert_eq!(
            parse_strict_optional_bool(Some(&json!(true)), "flag"),
            Ok(Some(true))
        );
        assert_eq!(
            parse_strict_optional_bool(Some(&json!(" FALSE ")), "flag"),
            Ok(Some(false))
        );
        assert!(parse_strict_optional_bool(Some(&json!("yes")), "flag").is_err());
        assert!(parse_strict_optional_bool(Some(&json!(1)), "flag").is_err());

        assert_eq!(parse_strict_optional_usize(None, "limit"), Ok(None));
        assert_eq!(
            parse_strict_optional_usize(Some(&json!(null)), "limit"),
            Ok(None)
        );
        assert_eq!(
            parse_strict_optional_usize(Some(&json!(12.0)), "limit"),
            Ok(Some(12))
        );
        assert_eq!(
            parse_strict_optional_usize(Some(&json!(0.0)), "limit"),
            Ok(Some(0))
        );
        assert_eq!(
            parse_strict_optional_usize(Some(&json!(" 42 ")), "limit"),
            Ok(Some(42))
        );

        assert!(parse_strict_optional_usize(Some(&json!(12.9)), "limit").is_err());
        assert!(parse_strict_optional_usize(Some(&json!(1e30)), "limit").is_err());
        assert!(parse_strict_optional_usize(Some(&json!((1u128 << 64) as f64)), "limit").is_err());
        assert!(parse_strict_optional_usize(Some(&json!(-1.0)), "limit").is_err());
        assert!(parse_strict_optional_usize(Some(&json!("12.5")), "limit").is_err());
    }
}
