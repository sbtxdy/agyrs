//! Parallel `batch_search` engine backed by ripgrep crates.

mod ast;
mod decode;
mod parse;
mod pattern;
mod render;
mod runner;
mod scan;

#[cfg(test)]
mod tests;

pub use crate::parse::json::QUERY_KEYS;
pub use crate::parse::{
    BatchSearchRequest, DEFAULT_MAX_LINE_CHARS, DEFAULT_MAX_RESULTS, EXAMPLE_BATCH_SEARCH,
    EnclosingRole, GlobKind, MAX_CONTEXT_LINES, MAX_MAX_DEPTH, MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS,
    MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS, MIN_MAX_RESULTS, OutputMode,
    SearchQuery, SearchQueryType, SortBy,
};
pub use crate::runner::{
    TOP_LEVEL_KEYS, run_batch_search, run_batch_search_request,
    run_batch_search_request_with_cancel, run_batch_search_with_cancel,
};
