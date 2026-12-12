//! Input parsing, typed query schema, validation, and host-corruption diagnostics.

pub mod json;
pub(crate) mod paging;
pub mod types;

pub use json::{format_query_header, parse_batch_queries, parse_single_query};
#[cfg(test)]
pub(crate) use types::BatchSearchRequest;
pub use types::{
    DEFAULT_MAX_RESULTS, EnclosingRole, GlobKind, MAX_CONTEXT_LINES, MAX_MAX_DEPTH,
    MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS,
    MIN_MAX_RESULTS, OutputMode, SearchQuery, SearchQueryType, SortBy,
};

use agyrs_core::args::with_validation_example;
use agyrs_core::encoding::RequestedEncoding;
use types::{DEFAULT_MAX_LINE_CHARS, encoding_cache_key};

pub const EXAMPLE_BATCH_SEARCH: &str =
    r#"{"cwd":"C:\\path\\to\\repo","queries":[{"type":"text","pattern":"foo"}]}"#;

#[cfg(test)]
pub(crate) fn format_parsed_query_header(index: usize, query: &SearchQuery) -> String {
    let type_label = query.query_type.as_str();
    let path_suffix = match query.path.as_deref() {
        Some(s) if !s.is_empty() => format!(" (in {s})"),
        _ => String::new(),
    };
    format!(
        "## Query {} [{type_label}] {}{path_suffix}",
        index + 1,
        query.pattern
    )
}

fn collect_inapplicable_params(query: &SearchQuery) -> Vec<&'static str> {
    let mut bad = Vec::new();
    match query.query_type {
        SearchQueryType::Git => {
            if query.glob.is_some() {
                bad.push("glob");
            }
            if query.file_type.is_some() {
                bad.push("file_type");
            }
            if query.output_mode != OutputMode::Content {
                bad.push("output_mode");
            }
            if query.sort_by != SortBy::Path {
                bad.push("sort_by");
            }
            if !query.case_sensitive {
                bad.push("case_sensitive");
            }
            if query.context_lines > 0 {
                bad.push("context_lines");
            }
            if query.multiline {
                bad.push("multiline");
            }
            if query.word_boundary {
                bad.push("word_boundary");
            }
            if query.enclosing {
                bad.push("enclosing");
            }
            if query.enclosing_role != EnclosingRole::All {
                bad.push("enclosing_role");
            }
            if query.exclude_comments {
                bad.push("exclude_comments");
            }
            if query.exclude_strings {
                bad.push("exclude_strings");
            }
            if query.include_ignored {
                bad.push("include_ignored");
            }
            if query.with_stats {
                bad.push("with_stats");
            }
            if query.encoding != RequestedEncoding::Auto {
                bad.push("encoding");
            }
            if query.max_line_chars != DEFAULT_MAX_LINE_CHARS {
                bad.push("max_line_chars");
            }
        }
        SearchQueryType::Glob => {
            if query.enclosing {
                bad.push("enclosing");
            }
            if query.enclosing_role != EnclosingRole::All {
                bad.push("enclosing_role");
            }
            if query.exclude_comments {
                bad.push("exclude_comments");
            }
            if query.exclude_strings {
                bad.push("exclude_strings");
            }
            if query.context_lines > 0 {
                bad.push("context_lines");
            }
            if query.multiline {
                bad.push("multiline");
            }
            if query.word_boundary {
                bad.push("word_boundary");
            }
            if query.encoding != RequestedEncoding::Auto {
                bad.push("encoding");
            }
            if query.max_line_chars != DEFAULT_MAX_LINE_CHARS {
                bad.push("max_line_chars");
            }
        }
        SearchQueryType::Text | SearchQueryType::Regex => {
            if query.with_stats {
                bad.push("with_stats");
            }
        }
        SearchQueryType::Fuzzy | SearchQueryType::Symbol | SearchQueryType::Ast => {
            if query.multiline {
                bad.push("multiline");
            }
            if query.context_lines > 0 {
                bad.push("context_lines");
            }
            if query.word_boundary {
                bad.push("word_boundary");
            }
            if query.enclosing {
                bad.push("enclosing");
            }
            if query.definition_body {
                bad.push("definition_body");
            }
            if query.enclosing_role != EnclosingRole::All {
                bad.push("enclosing_role");
            }
            if query.exclude_comments {
                bad.push("exclude_comments");
            }
            if query.exclude_strings {
                bad.push("exclude_strings");
            }
            if query.query_type != SearchQueryType::Ast && query.encoding != RequestedEncoding::Auto
            {
                bad.push("encoding");
            }
            if query.with_stats {
                bad.push("with_stats");
            }
            if query.kind != GlobKind::File {
                bad.push("kind");
            }
            if query.output_mode != OutputMode::Content {
                bad.push("output_mode");
            }
            if query.sort_by != SortBy::Path {
                bad.push("sort_by");
            }
            if query.case_sensitive_explicit {
                bad.push("case_sensitive");
            }
        }
    }
    bad
}

pub fn validate_and_normalize_query(mut query: SearchQuery) -> Result<SearchQuery, String> {
    if query.pattern.is_empty() {
        return Err(with_validation_example(
            "Query 'pattern' must be a non-empty string",
            EXAMPLE_BATCH_SEARCH,
        ));
    }
    if query.kind != GlobKind::File
        && !matches!(
            query.query_type,
            SearchQueryType::Glob | SearchQueryType::Fuzzy | SearchQueryType::Symbol
        )
    {
        return Err("kind is only supported for type: \"glob\" queries".to_string());
    }
    if query.path.as_deref().is_some_and(str::is_empty) {
        query.path = None;
    }
    if query.glob.as_deref().is_some_and(str::is_empty) {
        query.glob = None;
    }
    if query
        .file_type
        .as_deref()
        .is_some_and(|s| s.trim().is_empty())
    {
        query.file_type = None;
    }
    if query.query_type == SearchQueryType::Glob
        && query.kind == GlobKind::Directory
        && query.file_type.is_some()
    {
        return Err("file_type is not supported with kind: \"directory\"".to_string());
    }
    if let Some(depth) = query.max_depth {
        if query.query_type == SearchQueryType::Git {
            return Err("max_depth is not supported for type: \"git\" queries".to_string());
        }
        if !(MIN_MAX_DEPTH..=MAX_MAX_DEPTH).contains(&depth) {
            return Err(format!(
                "max_depth must be between {MIN_MAX_DEPTH} and {MAX_MAX_DEPTH} (got {depth})"
            ));
        }
    }
    let inapplicable = collect_inapplicable_params(&query);
    if !inapplicable.is_empty() {
        let list = inapplicable.join(", ");
        let type_name = query.query_type.as_str();
        let hint = match query.query_type {
            SearchQueryType::Git => {
                "type: \"git\" only uses 'pattern', optional 'path', and 'max_results' — put git flags/paths inside 'pattern'"
            }
            SearchQueryType::Glob => {
                "these are content-search parameters for type: \"text\" / \"regex\""
            }
            SearchQueryType::Text | SearchQueryType::Regex => {
                "with_stats is only supported for type: \"glob\" queries"
            }
            SearchQueryType::Fuzzy => "fuzzy only matches file paths/names",
            SearchQueryType::Symbol => "symbol ranks AST declarations by name, path and docs",
            SearchQueryType::Ast => "ast matches syntax nodes, not text",
        };
        return Err(format!(
            "Parameter(s) not supported for type: \"{type_name}\" queries: {list} ({hint})"
        ));
    }
    if query.encoding_label.is_none() && query.encoding != RequestedEncoding::Auto {
        query.encoding_label = Some(encoding_cache_key(query.encoding).to_string());
    }
    if query.definition_body
        && (!matches!(
            query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex
        ) || query.output_mode != OutputMode::Content
            || query.enclosing_role == EnclosingRole::Ref)
    {
        return Err("definition_body requires text/regex content results with definitions".into());
    }
    if query.exclude_tests && query.query_type == SearchQueryType::Git {
        return Err("exclude_tests is unavailable for git commands".into());
    }
    query.enclosing |= query.enclosing_role != EnclosingRole::All || query.definition_body;
    query.context_lines = query.context_lines.min(MAX_CONTEXT_LINES);
    query.max_results = query.max_results.clamp(MIN_MAX_RESULTS, MAX_MAX_RESULTS);
    query.max_line_chars = query
        .max_line_chars
        .clamp(MIN_MAX_LINE_CHARS, MAX_MAX_LINE_CHARS);
    Ok(query)
}
