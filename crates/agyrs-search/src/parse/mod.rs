//! Input parsing, typed query schema, validation, and host-corruption diagnostics.

pub mod json;
pub(crate) mod paging;
pub mod types;

#[cfg(test)]
pub use json::parse_single_query;
pub(crate) use json::{format_query_header, parse_batch_queries, parse_indexed_query};
#[cfg(test)]
pub(crate) use types::BatchSearchRequest;
pub use types::{
    DEFAULT_FUZZY_MAX_RESULTS, DEFAULT_MAX_RESULTS, EnclosingRole, GlobKind, MAX_CONTEXT_LINES,
    MAX_MAX_DEPTH, MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH,
    MIN_MAX_LINE_CHARS, MIN_MAX_RESULTS, OutputMode, SearchQuery, SearchQueryType, SortBy,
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

// The order of these rules is the order of parameter names in diagnostics.
type ParamRule = (&'static str, fn(&SearchQuery) -> bool);

fn unsupported_params(query_type: SearchQueryType) -> &'static [ParamRule] {
    const OUTPUT_MODE: ParamRule = ("output_mode", |q| q.output_mode != OutputMode::Content);
    const SORT_BY: ParamRule = ("sort_by", |q| q.sort_by != SortBy::Path);
    const CONTEXT_LINES: ParamRule = ("context_lines", |q| q.context_lines > 0);
    const MULTILINE: ParamRule = ("multiline", |q| q.multiline);
    const WORD_BOUNDARY: ParamRule = ("word_boundary", |q| q.word_boundary);
    const ENCLOSING: ParamRule = ("enclosing", |q| q.enclosing);
    const ENCLOSING_ROLE: ParamRule =
        ("enclosing_role", |q| q.enclosing_role != EnclosingRole::All);
    const EXCLUDE_COMMENTS: ParamRule = ("exclude_comments", |q| q.exclude_comments);
    const EXCLUDE_STRINGS: ParamRule = ("exclude_strings", |q| q.exclude_strings);
    const WITH_STATS: ParamRule = ("with_stats", |q| q.with_stats);
    const ENCODING: ParamRule = ("encoding", |q| q.encoding != RequestedEncoding::Auto);
    const MAX_LINE_CHARS: ParamRule = ("max_line_chars", |q| {
        q.max_line_chars != DEFAULT_MAX_LINE_CHARS
    });

    match query_type {
        SearchQueryType::Git => &[
            ("glob", |q| q.glob.is_some()),
            ("file_type", |q| q.file_type.is_some()),
            OUTPUT_MODE,
            SORT_BY,
            ("case_sensitive", |q| !q.case_sensitive),
            CONTEXT_LINES,
            MULTILINE,
            WORD_BOUNDARY,
            ENCLOSING,
            ENCLOSING_ROLE,
            EXCLUDE_COMMENTS,
            EXCLUDE_STRINGS,
            ("include_ignored", |q| q.include_ignored),
            WITH_STATS,
            ENCODING,
            MAX_LINE_CHARS,
        ],
        SearchQueryType::Glob => &[
            ENCLOSING,
            ENCLOSING_ROLE,
            EXCLUDE_COMMENTS,
            EXCLUDE_STRINGS,
            CONTEXT_LINES,
            MULTILINE,
            WORD_BOUNDARY,
            ENCODING,
            MAX_LINE_CHARS,
        ],
        SearchQueryType::Text | SearchQueryType::Regex => &[WITH_STATS],
        SearchQueryType::Fuzzy | SearchQueryType::Symbol | SearchQueryType::Ast => &[
            MULTILINE,
            CONTEXT_LINES,
            WORD_BOUNDARY,
            ENCLOSING,
            ("definition_body", |q| q.definition_body),
            ENCLOSING_ROLE,
            EXCLUDE_COMMENTS,
            EXCLUDE_STRINGS,
            ENCODING,
            WITH_STATS,
            ("kind", |q| q.kind != GlobKind::File),
            OUTPUT_MODE,
            SORT_BY,
            ("case_sensitive", |q| q.case_sensitive_explicit),
        ],
    }
}

fn check_param_support(
    query_type: SearchQueryType,
    is_set: impl Fn(ParamRule) -> bool,
) -> Result<(), String> {
    let mut bad = Vec::new();
    for &(name, active) in unsupported_params(query_type) {
        if query_type == SearchQueryType::Ast && matches!(name, "encoding" | "output_mode") {
            continue;
        }
        if is_set((name, active)) {
            bad.push(name);
        }
    }
    if bad.is_empty() {
        return Ok(());
    }
    let hint = match query_type {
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
    Err(format!(
        "Parameter(s) not supported for type: \"{}\" queries: {} ({hint})",
        query_type.as_str(),
        bad.join(", ")
    ))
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
                "max_depth must be between {MIN_MAX_DEPTH} and {MAX_MAX_DEPTH} (got {depth}). Set max_depth in this range or omit it."
            ));
        }
    }
    check_param_support(query.query_type, |(_, active)| active(&query))?;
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
    if query.output_mode == OutputMode::Totals
        && query.enclosing
        && query.enclosing_role == EnclosingRole::All
    {
        return Err(
            "totals has no enclosing annotations. Use summary or filter by enclosing_role (def/ref)."
                .into(),
        );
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
