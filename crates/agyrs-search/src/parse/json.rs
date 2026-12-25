//! Tolerant JSON argument parsing, host-corruption detection, and query decoding.

use super::types::{
    DEFAULT_FUZZY_MAX_RESULTS, DEFAULT_MAX_LINE_CHARS, DEFAULT_MAX_RESULTS, EnclosingRole,
    GlobKind, MAX_QUERIES_PER_CALL, OutputMode, SearchQuery, SearchQueryType, SortBy,
};
use super::{EXAMPLE_BATCH_SEARCH, check_param_support, validate_and_normalize_query};
use agyrs_core::args::{
    ArrayParseError, CorruptedItem, collect_unknown_key_errors, format_corrupted_array_error,
    parse_maybe_json_array, parse_strict_optional_usize, with_validation_example,
};
use agyrs_core::encoding::{RequestedEncoding, normalize_requested_encoding};
use serde_json::{Map, Value};
use std::str::FromStr;

const CORRUPTED_FALLBACK_ADVICE: &str =
    "split into smaller queries or use a single compound read-only command.";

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

fn missing_queries_error() -> String {
    with_validation_example(
        "Error: 'queries' must be a non-empty array of search queries (use glob to list files).",
        r#"{"queries":[{"type":"glob","pattern":"**/*"}]}"#,
    )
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
        Err(_) => return Err(missing_queries_error()),
    };

    if raw_queries.is_empty() {
        return Err(missing_queries_error());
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
    "language",
    "path",
    "glob",
    "kind",
    "max_depth",
    "multiline",
    "output_mode",
    "file_type",
    "sort_by",
    "case_sensitive",
    "context_lines",
    "max_results",
    "max_line_chars",
    "include_ignored",
    "with_stats",
    "encoding",
    "word_boundary",
    "enclosing",
    "enclosing_role",
    "exclude_comments",
    "exclude_tests",
    "definition_body",
    "exclude_strings",
];

const QUERY_FOLDED_HINTS: &[(&str, &str)] = &[("caseinsensitive", "case_sensitive")];

pub fn parse_single_query(raw: &Map<String, Value>) -> Result<SearchQuery, String> {
    if raw.contains_key("cwd") {
        return Err("Move 'cwd' to the top-level batch_search arguments beside 'queries'.".into());
    }
    let unknown = collect_unknown_key_errors(raw, QUERY_KEYS, &[], QUERY_FOLDED_HINTS, "");
    if !unknown.is_empty() {
        return Err(example_err(&unknown.join("; ")));
    }

    let pattern = match raw.get("pattern") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(example_err("Query 'pattern' must be a non-empty string")),
    };

    let query_type = match raw.get("type") {
        Some(Value::String(s)) => match s.parse::<SearchQueryType>() {
            Ok(query_type) => query_type,
            Err(()) if s.parse::<OutputMode>().is_ok() => {
                return Err(example_err(&format!(
                    "The type field selects a search operation. Set output_mode to '{s}' and choose a search type such as 'text' or 'regex'."
                )));
            }
            Err(()) => {
                return Err(example_err(&format!(
                    "Unsupported query type '{s}'. Supported types are text, regex, glob, git, fuzzy, symbol and ast."
                )));
            }
        },
        Some(other) => {
            return Err(example_err(&format!(
                "Unsupported query type {other}. Set type to a supported search operation."
            )));
        }
        None => {
            return Err(example_err(
                "Set type to a search operation such as 'text', 'regex' or 'glob'. Use output_mode to select the result format.",
            ));
        }
    };

    let language = parse_opt_string(raw, "language", "language must be a string")?;
    if query_type == SearchQueryType::Ast {
        if language
            .as_deref()
            .is_none_or(|name| name.trim().is_empty())
        {
            return Err("ast requires an explicit language (for example, ts or rs). See the batch_search schema for available languages.".into());
        }
    } else if language.is_some() {
        return Err("language is only supported for type: \"ast\"".into());
    }
    if matches!(
        query_type,
        SearchQueryType::Fuzzy | SearchQueryType::Symbol | SearchQueryType::Ast
    ) {
        // Ranked JSON queries reject explicit defaults before parsing field values.
        check_param_support(query_type, |(name, _)| {
            raw.get(name).is_some_and(|value| !value.is_null())
        })?;
    }

    let output_mode: OutputMode = parse_opt_enum(
        raw,
        "output_mode",
        OutputMode::Content,
        "content, files_with_matches, count, summary, totals",
    )?;
    let sort_by: SortBy = parse_opt_enum(raw, "sort_by", SortBy::Path, "path, mtime")?;
    let kind: GlobKind = parse_opt_enum(raw, "kind", GlobKind::File, "file, directory, all")?;
    let enclosing_role: EnclosingRole =
        parse_opt_enum(raw, "enclosing_role", EnclosingRole::All, "all, def, ref")?;

    let path = parse_opt_string(raw, "path", "Query 'path' must be a string")?;
    let glob = parse_opt_string(raw, "glob", "Query 'glob' must be a string")?;
    let file_type = parse_opt_string(raw, "file_type", "file_type must be a string")?;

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

    let max_depth = parse_strict_optional_usize(raw.get("max_depth"), "max_depth")?;

    let default_case_sensitive = query_type != SearchQueryType::Glob;
    let case_sensitive_explicit = matches!(raw.get("case_sensitive"), Some(Value::Bool(_)));

    let context_lines =
        parse_strict_optional_usize(raw.get("context_lines"), "context_lines")?.unwrap_or(0);
    let raw_max_results = parse_strict_optional_usize(raw.get("max_results"), "max_results")?;
    let max_results_explicit = raw_max_results.is_some();
    let max_results = raw_max_results.unwrap_or(match query_type {
        SearchQueryType::Fuzzy => DEFAULT_FUZZY_MAX_RESULTS,
        _ => DEFAULT_MAX_RESULTS,
    });
    let max_line_chars = parse_strict_optional_usize(raw.get("max_line_chars"), "max_line_chars")?
        .unwrap_or(DEFAULT_MAX_LINE_CHARS);

    validate_and_normalize_query(SearchQuery {
        query_type,
        pattern,
        language,
        path,
        glob,
        file_type,
        multiline: parse_opt_bool(raw, "multiline", false)?,
        output_mode,
        sort_by,
        case_sensitive: parse_opt_bool(raw, "case_sensitive", default_case_sensitive)?,
        case_sensitive_explicit,
        context_lines,
        max_results,
        max_results_explicit,
        result_page: None,
        max_line_chars,
        include_ignored: parse_opt_bool(raw, "include_ignored", false)?,
        with_stats: parse_opt_bool(raw, "with_stats", false)?,
        encoding,
        encoding_label,
        word_boundary: parse_opt_bool(raw, "word_boundary", false)?,
        enclosing: parse_opt_bool(raw, "enclosing", false)?,
        enclosing_role,
        definition_body: parse_opt_bool(raw, "definition_body", false)?,
        exclude_tests: parse_opt_bool(raw, "exclude_tests", false)?,
        exclude_comments: parse_opt_bool(raw, "exclude_comments", false)?,
        exclude_strings: parse_opt_bool(raw, "exclude_strings", false)?,
        kind,
        max_depth,
    })
}

#[cfg(test)]
mod strict_arg_tests {
    use super::{RequestedEncoding, SearchQuery, SearchQueryType, parse_single_query};
    use crate::parse::validate_and_normalize_query;
    use serde_json::json;

    #[test]
    fn totals_distinguishes_enclosing_annotations_from_role_filters() {
        for kind in ["text", "regex"] {
            let mut raw = json!({
                "type": kind, "pattern": "foo", "output_mode": "totals", "enclosing": true
            });
            let error = parse_single_query(raw.as_object().unwrap()).unwrap_err();
            assert!(error.contains("summary"), "{error}");
            for role in ["def", "ref"] {
                raw["enclosing_role"] = json!(role);
                let query = parse_single_query(raw.as_object().unwrap()).unwrap();
                assert!(query.enclosing && query.has_ast_filters());
            }
        }
    }

    #[test]
    fn fuzzy_json_default_preserves_explicit_limits_and_other_modes() {
        let query = |kind: &str, limit: Option<usize>| {
            let mut raw = json!({"type":kind,"pattern":"foo"});
            if let Some(limit) = limit {
                raw["max_results"] = json!(limit);
            }
            parse_single_query(raw.as_object().unwrap()).unwrap()
        };
        let default = query("fuzzy", None);
        assert_eq!(default.max_results, 10);
        assert!(!default.max_results_explicit);
        assert!(!default.has_explicit_max_results());
        for limit in [1, 10, 40, 150] {
            let explicit = query("fuzzy", Some(limit));
            assert_eq!(explicit.max_results, limit);
            assert!(explicit.max_results_explicit);
            assert!(explicit.has_explicit_max_results());
        }
        assert_eq!(
            query("symbol", None).max_results,
            super::DEFAULT_MAX_RESULTS
        );
    }

    #[test]
    fn inapplicable_params_keep_mode_specific_order_on_both_input_paths() {
        use SearchQueryType::{Ast, Fuzzy, Git, Glob, Regex, Symbol, Text};
        let ranked = "multiline, context_lines, word_boundary, enclosing, definition_body, encoding, with_stats, case_sensitive";
        for (mode, expected) in [
            (
                Git,
                "case_sensitive, context_lines, multiline, word_boundary, enclosing, with_stats, encoding",
            ),
            (
                Glob,
                "enclosing, context_lines, multiline, word_boundary, encoding",
            ),
            (Text, "with_stats"),
            (Regex, "with_stats"),
            (Fuzzy, ranked),
            (Symbol, ranked),
            (
                Ast,
                "multiline, context_lines, word_boundary, enclosing, definition_body, with_stats, case_sensitive",
            ),
        ] {
            let mut query = SearchQuery::new(mode, "foo");
            query.multiline = true;
            query.context_lines = 1;
            query.word_boundary = true;
            query.enclosing = true;
            query.definition_body = true;
            query.encoding = RequestedEncoding::Utf8;
            query.with_stats = true;
            query.case_sensitive = false;
            query.case_sensitive_explicit = true;
            let typed = validate_and_normalize_query(query).expect_err("unsupported parameters");
            let mut raw = json!({
                "type": mode.as_str(), "pattern": "foo", "multiline": true, "context_lines": 1,
                "word_boundary": true, "enclosing": true, "definition_body": true,
                "encoding": "utf-8", "with_stats": true, "case_sensitive": false
            });
            if mode == Ast {
                raw["language"] = json!("rs");
            }
            let parsed = parse_single_query(raw.as_object().expect("query")).expect_err("invalid");
            assert_eq!(typed, parsed);
            assert!(typed.contains(&format!("queries: {expected} (")), "{typed}");
        }
    }

    #[test]
    fn batch_search_query_rejects_unknown_keys_with_suggestion_and_invalid_numeric_types() {
        let typo = json!({ "type": "text", "pattern": "foo", "caseSensetive": true });
        let err = parse_single_query(typo.as_object().expect("obj")).unwrap_err();
        assert!(err.contains("did you mean 'case_sensitive'"), "{err}");

        let legacy_shell_style =
            json!({ "type": "text", "pattern": "foo", "case_insensitive": true });
        let err_ci = parse_single_query(legacy_shell_style.as_object().expect("obj")).unwrap_err();
        assert!(err_ci.contains("did you mean 'case_sensitive'"), "{err_ci}");

        let bad_num = json!({ "type": "text", "pattern": "foo", "max_results": "many" });
        let err_num = parse_single_query(bad_num.as_object().expect("obj")).unwrap_err();
        assert!(err_num.contains("'max_results'"), "{err_num}");
    }

    #[test]
    fn batch_search_query_enum_errors_list_supported_values() {
        for bad in [
            json!({ "type": "text", "pattern": "foo", "output_mode": "bad" }),
            json!({ "type": "text", "pattern": "foo", "output_mode": 123 }),
        ] {
            let err = parse_single_query(bad.as_object().expect("obj")).unwrap_err();
            assert!(
                err.contains("Invalid output_mode")
                    && err.contains(
                        "(supported: content, files_with_matches, count, summary, totals)"
                    ),
                "{err}"
            );
        }

        for bad in [
            json!({ "type": "text", "pattern": "foo", "sort_by": "size" }),
            json!({ "type": "text", "pattern": "foo", "sort_by": true }),
        ] {
            let err = parse_single_query(bad.as_object().expect("obj")).unwrap_err();
            assert!(
                err.contains("Invalid sort_by") && err.contains("(supported: path, mtime)"),
                "{err}"
            );
        }
    }

    #[test]
    fn common_batch_search_field_misuse_points_to_the_correct_location() {
        let count_as_type = json!({ "type": "count", "pattern": "needle" });
        let error = parse_single_query(count_as_type.as_object().unwrap()).unwrap_err();
        assert!(error.contains("Set output_mode to 'count'"), "{error}");
        assert!(error.contains("search type"), "{error}");

        let misplaced_cwd = json!({
            "type": "text", "pattern": "needle", "cwd": "src"
        });
        let error = parse_single_query(misplaced_cwd.as_object().unwrap()).unwrap_err();
        assert!(
            error.contains("top-level batch_search arguments"),
            "{error}"
        );
        assert!(error.contains("beside 'queries'"), "{error}");

        let missing_type = json!({ "pattern": "needle" });
        let error = parse_single_query(missing_type.as_object().unwrap()).unwrap_err();
        assert!(error.contains("Set type to a search operation"), "{error}");
    }
}
