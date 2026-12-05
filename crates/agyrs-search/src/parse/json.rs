//! Tolerant JSON argument parsing, host-corruption detection, and query decoding.

use super::types::{
    DEFAULT_MAX_LINE_CHARS, DEFAULT_MAX_RESULTS, EnclosingRole, GlobKind, MAX_MAX_DEPTH,
    MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH, OutputMode, SearchQuery, SearchQueryType, SortBy,
};
use super::{EXAMPLE_BATCH_SEARCH, validate_and_normalize_query};
use agyrs_core::args::{
    ArrayParseError, CorruptedItem, collect_unknown_key_errors, format_corrupted_array_error,
    parse_maybe_json_array, parse_strict_optional_usize, with_validation_example,
};
use agyrs_core::encoding::{RequestedEncoding, normalize_requested_encoding};
use serde_json::{Map, Value};
use std::str::FromStr;

const CORRUPTED_FALLBACK_ADVICE: &str =
    "split into smaller queries or use a single compound read-only run_command.";

fn corrupted_queries_err(items: &[CorruptedItem]) -> String {
    format_corrupted_array_error(
        "Validation failed",
        "batch_search",
        items,
        CORRUPTED_FALLBACK_ADVICE,
    )
}

fn example_err(msg: &str) -> String {
    with_validation_example(msg, EXAMPLE_BATCH_SEARCH)
}

pub fn parse_batch_queries(raw_input: Option<&Value>) -> Result<Vec<Map<String, Value>>, String> {
    let corrupted_root = |value: Value| {
        corrupted_queries_err(&[CorruptedItem {
            label: "queries".to_string(),
            value,
            expected: "an array of query objects".to_string(),
        }])
    };
    let raw_queries = match parse_maybe_json_array(raw_input) {
        Ok(arr) => arr,
        Err(ArrayParseError::CorruptedLiteral { value, .. }) => return Err(corrupted_root(value)),
        Err(ArrayParseError::WrongType { .. })
            if matches!(raw_input, Some(Value::Bool(_) | Value::Null)) =>
        {
            return Err(corrupted_root(raw_input.cloned().unwrap_or(Value::Null)));
        }
        Err(_) => {
            return Err(example_err(
                "Error: 'queries' must be a non-empty array of search queries.",
            ));
        }
    };

    if raw_queries.is_empty() {
        return Err(example_err(
            "Error: 'queries' must be a non-empty array of search queries.",
        ));
    }
    if raw_queries.len() > MAX_QUERIES_PER_CALL {
        return Err(format!(
            "Error: 'queries' supports at most {MAX_QUERIES_PER_CALL} queries per call."
        ));
    }

    let mut queries = Vec::with_capacity(raw_queries.len());
    let mut corrupted = Vec::new();
    for (idx, entry) in raw_queries.into_iter().enumerate() {
        match entry {
            Value::Object(map) => queries.push(map),
            other => corrupted.push(CorruptedItem {
                label: format!("queries[{idx}]"),
                value: other,
                expected: "a query object ({ type, pattern, ... })".to_string(),
            }),
        }
    }
    if !corrupted.is_empty() {
        return Err(corrupted_queries_err(&corrupted));
    }
    Ok(queries)
}

pub fn format_query_header(index: usize, raw: &Map<String, Value>) -> String {
    let display_field = |key: &str| match raw.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    };
    let path_suffix = match raw.get("path") {
        Some(Value::String(s)) if !s.is_empty() => format!(" (in {s})"),
        Some(other) if !other.is_null() && !matches!(other, Value::String(_)) => {
            format!(" (in {other})")
        }
        _ => String::new(),
    };
    format!(
        "## Query {} [{}] {}{path_suffix}",
        index + 1,
        display_field("type"),
        display_field("pattern")
    )
}

fn parse_opt_bool(raw: &Map<String, Value>, field: &str, default: bool) -> Result<bool, String> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(example_err(&format!("{field} must be a boolean"))),
    }
}

fn parse_opt_string(
    raw: &Map<String, Value>,
    field: &str,
    err_msg: &str,
) -> Result<Option<String>, String> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err_msg.to_string()),
    }
}

fn parse_opt_enum<T: FromStr>(
    raw: &Map<String, Value>,
    field: &str,
    default: T,
    supported: &str,
) -> Result<T, String> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => s.parse::<T>().map_err(|_| {
            example_err(&format!(
                "Invalid {field} '{}' (supported: {supported})",
                s.trim().to_ascii_lowercase()
            ))
        }),
        Some(_) => Err(example_err(&format!(
            "Invalid {field} (supported: {supported})"
        ))),
    }
}

pub const QUERY_KEYS: &[&str] = &[
    "type",
    "pattern",
    "path",
    "glob",
    "kind",
    "maxDepth",
    "multiline",
    "outputMode",
    "fileType",
    "sortBy",
    "caseSensitive",
    "contextLines",
    "maxResults",
    "maxLineChars",
    "includeIgnored",
    "withStats",
    "encoding",
    "wordBoundary",
    "enclosing",
    "enclosingRole",
    "excludeComments",
    "excludeStrings",
];

pub fn parse_single_query(raw: &Map<String, Value>) -> Result<SearchQuery, String> {
    let unknown = collect_unknown_key_errors(raw, QUERY_KEYS, &[], &[], "");
    if !unknown.is_empty() {
        return Err(example_err(&unknown.join("; ")));
    }

    let pattern = match raw.get("pattern") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(example_err("Query 'pattern' must be a non-empty string")),
    };

    let query_type = match raw.get("type") {
        Some(Value::String(s)) => s
            .parse::<SearchQueryType>()
            .map_err(|_| example_err(&format!("Unsupported query type: {s}")))?,
        Some(other) => return Err(example_err(&format!("Unsupported query type: {other}"))),
        None => return Err(example_err("Unsupported query type: undefined")),
    };

    let output_mode: OutputMode = parse_opt_enum(
        raw,
        "outputMode",
        OutputMode::Content,
        "content, files_with_matches, count, summary",
    )?;
    let sort_by: SortBy = parse_opt_enum(raw, "sortBy", SortBy::Path, "path, mtime")?;
    let kind: GlobKind = parse_opt_enum(raw, "kind", GlobKind::File, "file, directory, all")?;
    let enclosing_role: EnclosingRole =
        parse_opt_enum(raw, "enclosingRole", EnclosingRole::All, "all, def, ref")?;

    let path = parse_opt_string(raw, "path", "Query 'path' must be a string")?;
    let glob = parse_opt_string(raw, "glob", "Query 'glob' must be a string")?;
    let file_type = parse_opt_string(raw, "fileType", "fileType must be a string")?;

    let (encoding, encoding_label) = match parse_opt_string(
        raw,
        "encoding",
        "encoding must be a string",
    )? {
        None => (RequestedEncoding::Auto, None),
        Some(s) => {
            let normalized = normalize_requested_encoding(&s).ok_or_else(|| {
                format!(
                    "Unsupported encoding '{s}' (supported: auto, utf-8, utf-16le, utf-16be, gb18030, gbk)"
                )
            })?;
            (normalized, Some(s.trim().to_ascii_lowercase()))
        }
    };

    let max_depth = match raw.get("maxDepth") {
        None | Some(Value::Null) => None,
        Some(other) => Some(
            other
                .as_u64()
                .and_then(|u| usize::try_from(u).ok())
                .ok_or_else(|| {
                    example_err(&format!(
                        "maxDepth must be an integer between {MIN_MAX_DEPTH} and {MAX_MAX_DEPTH}"
                    ))
                })?,
        ),
    };

    let default_case_sensitive = query_type != SearchQueryType::Glob;
    let case_sensitive_explicit = matches!(raw.get("caseSensitive"), Some(Value::Bool(_)));

    let context_lines =
        parse_strict_optional_usize(raw.get("contextLines"), "contextLines")?.unwrap_or(0);
    let raw_max_results = parse_strict_optional_usize(raw.get("maxResults"), "maxResults")?;
    let max_results_explicit = raw_max_results.is_some();
    let max_results = raw_max_results.unwrap_or(DEFAULT_MAX_RESULTS);
    let max_line_chars = parse_strict_optional_usize(raw.get("maxLineChars"), "maxLineChars")?
        .unwrap_or(DEFAULT_MAX_LINE_CHARS);

    validate_and_normalize_query(SearchQuery {
        query_type,
        pattern,
        path,
        glob,
        file_type,
        multiline: parse_opt_bool(raw, "multiline", false)?,
        output_mode,
        sort_by,
        case_sensitive: parse_opt_bool(raw, "caseSensitive", default_case_sensitive)?,
        case_sensitive_explicit,
        context_lines,
        max_results,
        max_results_explicit,
        max_line_chars,
        include_ignored: parse_opt_bool(raw, "includeIgnored", false)?,
        with_stats: parse_opt_bool(raw, "withStats", false)?,
        encoding,
        encoding_label,
        word_boundary: parse_opt_bool(raw, "wordBoundary", false)?,
        enclosing: parse_opt_bool(raw, "enclosing", false)?,
        enclosing_role,
        exclude_comments: parse_opt_bool(raw, "excludeComments", false)?,
        exclude_strings: parse_opt_bool(raw, "excludeStrings", false)?,
        kind,
        max_depth,
    })
}

#[cfg(test)]
mod strict_arg_tests {
    use super::parse_single_query;
    use serde_json::json;

    #[test]
    fn batch_search_query_rejects_unknown_keys_with_suggestion_and_invalid_numeric_types() {
        let typo = json!({ "type": "text", "pattern": "foo", "caseSensetive": true });
        let err = parse_single_query(typo.as_object().expect("obj")).unwrap_err();
        assert!(err.contains("did you mean 'caseSensitive'"), "{err}");

        let bad_num = json!({ "type": "text", "pattern": "foo", "maxResults": "many" });
        let err_num = parse_single_query(bad_num.as_object().expect("obj")).unwrap_err();
        assert!(err_num.contains("'maxResults'"), "{err_num}");
    }

    #[test]
    fn batch_search_query_enum_errors_list_supported_values() {
        for bad in [
            json!({ "type": "text", "pattern": "foo", "outputMode": "bad" }),
            json!({ "type": "text", "pattern": "foo", "outputMode": 123 }),
        ] {
            let err = parse_single_query(bad.as_object().expect("obj")).unwrap_err();
            assert!(
                err.contains("Invalid outputMode")
                    && err.contains("(supported: content, files_with_matches, count, summary)"),
                "{err}"
            );
        }

        for bad in [
            json!({ "type": "text", "pattern": "foo", "sortBy": "size" }),
            json!({ "type": "text", "pattern": "foo", "sortBy": true }),
        ] {
            let err = parse_single_query(bad.as_object().expect("obj")).unwrap_err();
            assert!(
                err.contains("Invalid sortBy") && err.contains("(supported: path, mtime)"),
                "{err}"
            );
        }
    }
}
