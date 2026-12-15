use super::types::{
    MAX_MAX_RESULTS, OutputMode, SearchQuery, SearchQueryType, TextCost, TextSearchResult,
};
use agyrs_core::args::parse_strict_optional_usize;
use agyrs_core::budget::json_string_encoded_len;
use agyrs_core::continuation;
use agyrs_core::rev::content_rev;
use agyrs_core::spill::exceeds_wire_budget;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;

pub(crate) const STALE_PAGE: &str =
    "Search cursor expected_rev mismatch or incomplete prefix; restart the original query.";
pub(crate) const TEXT_CURSOR_BUDGET: usize = 80;

#[derive(Debug)]
pub(crate) struct ResultPage {
    pub offset: usize,
    pub body_budget: TextCost,
    expected_rev: Option<String>,
    arguments: Value,
}

type ResultKey<'a> = (&'a str, &'a str, usize);

impl ResultPage {
    pub fn prepare(
        query: &mut SearchQuery,
        raw: Map<String, Value>,
        args: &Map<String, Value>,
        cwd: &Path,
        page_budget: TextCost,
    ) -> Result<(), String> {
        let offset = parse_strict_optional_usize(args.get("result_offset"), "result_offset")?;
        let expected_rev = args.get("expected_rev").filter(|value| !value.is_null());
        let supported = matches!(
            query.query_type,
            SearchQueryType::Text
                | SearchQueryType::Regex
                | SearchQueryType::Symbol
                | SearchQueryType::Ast
        ) && query.output_mode == OutputMode::Content
            && !query.multiline;
        let (offset, expected_rev) = match (offset, expected_rev) {
            (None, None)
                if !supported
                    || (query.max_results == MAX_MAX_RESULTS
                        && query.query_type != SearchQueryType::Ast) =>
            {
                return Ok(());
            }
            (None, None) => (0, None),
            (Some(offset), Some(Value::String(rev)))
                if supported
                    && (1..MAX_MAX_RESULTS).contains(&offset)
                    && rev.len() == 12
                    && rev.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                (offset, Some(rev.to_ascii_lowercase()))
            }
            _ => {
                return Err(format!(
                    "Use result_offset (1..{}) and expected_rev (12 hex digits) together for one ast, symbol or single-line text/regex content query.",
                    MAX_MAX_RESULTS - 1
                ));
            }
        };
        let mut arguments = json!({"cwd":cwd,"queries":[raw]});
        if let Some(max_chars) = args.get("max_chars") {
            arguments["max_chars"] = max_chars.clone();
        }
        arguments.sort_all_objects();
        let cursor_bytes = arguments.to_string().len() + 160 + TEXT_CURSOR_BUDGET;
        if offset == 0 && cursor_bytes > page_budget.bytes / 2 {
            return Ok(());
        }
        query.max_results = (query.max_results + offset).min(MAX_MAX_RESULTS);
        query.result_page = Some(Arc::new(Self {
            offset,
            body_budget: TextCost {
                chars: page_budget.chars.saturating_sub(TEXT_CURSOR_BUDGET),
                bytes: page_budget.bytes.saturating_sub(cursor_bytes),
            },
            expected_rev,
            arguments,
        }));
        Ok(())
    }

    fn revision(&self, keys: &[ResultKey<'_>]) -> String {
        content_rev(&json!([self.arguments["cwd"], self.arguments["queries"], keys]).to_string())
    }

    pub fn cursor(
        &self,
        keys: &[ResultKey<'_>],
        partial: bool,
        has_more: bool,
        remaining: Option<usize>,
    ) -> Result<Option<Value>, &'static str> {
        if let Some(rev) = &self.expected_rev
            && (partial || keys.len() <= self.offset || &self.revision(&keys[..self.offset]) != rev)
        {
            return Err(STALE_PAGE);
        }
        if partial || !has_more || keys.len() >= MAX_MAX_RESULTS || keys.is_empty() {
            return Ok(None);
        }
        let mut arguments = self.arguments.clone();
        arguments["result_offset"] = json!(keys.len());
        arguments["expected_rev"] = json!(self.revision(keys));
        let mut page = continuation::page(
            "batch_search",
            arguments,
            remaining.unwrap_or_default() as u64,
        );
        if remaining.is_none() {
            page["remaining"] = Value::Null;
        }
        Ok(Some(page))
    }

    pub fn slice_content(
        &self,
        query: &SearchQuery,
        result: &mut TextSearchResult,
    ) -> Result<Option<Value>, &'static str> {
        let partial = result.budget_exceeded
            || result.discovery_truncated
            || result.total_matched_files_lower_bound
            || result.skip_notes.unreachable_dirs > 0
            || result.skip_notes.skipped_errors > 0;
        let has_more = result.truncated
            && result.total_matches == query.max_results
            && (!result.omitted_files.is_empty()
                || result.total_matched_files_lower_bound
                || result
                    .files
                    .last()
                    .is_some_and(|last| !result.per_file_cap_files.contains(&last.file)));
        if self.offset == 0 && !has_more {
            return Ok(None);
        }
        let keys: Vec<_> = result
            .files
            .iter()
            .flat_map(|file| {
                file.lines.iter().filter(|line| line.is_match).map(|line| {
                    (
                        file.file.as_str(),
                        file.source_rev.as_str(),
                        line.line_number,
                    )
                })
            })
            .collect();
        if keys.len() != result.total_matches || keys.iter().any(|(_, rev, _)| rev.is_empty()) {
            return if self.offset == 0 {
                Ok(None)
            } else {
                Err(STALE_PAGE)
            };
        }
        let cursor = self.cursor(&keys, partial, has_more, None)?;
        if self.offset == 0 {
            return Ok(cursor);
        }
        let mut skip = self.offset;
        result.files.retain_mut(|file| {
            if skip >= file.count {
                skip -= file.count;
                return false;
            }
            if skip > 0 {
                let first = file
                    .lines
                    .iter()
                    .filter(|line| line.is_match)
                    .nth(skip)
                    .map_or(usize::MAX, |line| line.line_number);
                file.lines.retain_mut(|line| {
                    if line.line_number >= first {
                        return true;
                    }
                    if first - line.line_number > query.context_lines {
                        return false;
                    }
                    if line.is_match {
                        *line = super::types::SearchLine::context(
                            line.line_number,
                            std::mem::take(&mut line.text),
                        );
                    }
                    true
                });
                file.count -= skip;
                skip = 0;
            }
            true
        });
        result.total_matches -= self.offset;
        Ok(cursor)
    }
}

pub(crate) fn format_text_cursor(metadata: &Value) -> Option<String> {
    if let Some(queries) = metadata.get("queries").and_then(Value::as_array) {
        let hints = queries
            .iter()
            .filter_map(|page| {
                let index = page["query_index"].as_u64()?;
                let hint = result_hint(page)?;
                Some(format!("\n[Query {index} next page: {hint}]"))
            })
            .collect::<String>();
        return (!hints.is_empty()).then_some(hints);
    }
    result_hint(metadata).map(|hint| format!("\n[next page: {hint}]"))
}

fn result_hint(metadata: &Value) -> Option<String> {
    let cursor = metadata.get("cursor")?;
    if cursor.get("tool").and_then(Value::as_str) != Some("batch_search") {
        return None;
    }
    let args = cursor.get("arguments")?;
    let offset = args.get("result_offset").and_then(Value::as_u64)?;
    let rev = args.get("expected_rev").and_then(Value::as_str)?;
    if let Some(remaining) = metadata.get("remaining").and_then(Value::as_u64) {
        Some(format!(
            "result_offset={offset}, expected_rev={rev}, remaining={remaining}"
        ))
    } else {
        Some(format!("result_offset={offset}, expected_rev={rev}"))
    }
}

pub(crate) fn text_cursor_overflows(
    text: &str,
    metadata: &Value,
    max_chars: usize,
    inline_max_bytes: usize,
) -> bool {
    let Some(hint) = format_text_cursor(metadata) else {
        return false;
    };
    let candidate = format!("{}{hint}", text.trim_end_matches('\n'));
    let wire_limit = inline_max_bytes.saturating_sub(continuation::overhead(metadata));
    candidate.chars().count() > max_chars
        || candidate.len() > inline_max_bytes
        || exceeds_wire_budget(&candidate, wire_limit)
}

pub(crate) fn attach_text_cursor_if_fits(
    text: String,
    metadata: &Value,
    max_chars: usize,
    inline_max_bytes: usize,
) -> String {
    let Some(hint) = format_text_cursor(metadata) else {
        return text;
    };
    let candidate = format!("{}{hint}", text.trim_end_matches('\n'));
    let wire_limit = inline_max_bytes.saturating_sub(continuation::overhead(metadata));
    if candidate.chars().count() <= max_chars
        && candidate.len() <= inline_max_bytes
        && !exceeds_wire_budget(&candidate, wire_limit)
    {
        candidate
    } else {
        text
    }
}

pub(crate) fn render_spilled_preview(
    hint: Option<&str>,
    chars: usize,
    bytes: usize,
    mut render: impl FnMut(usize, usize) -> String,
) -> String {
    if let Some(hint) = hint {
        let hint_chars = hint.chars().count();
        let hint_bytes = json_string_encoded_len(hint).saturating_sub(2);
        if chars > hint_chars && bytes > hint_bytes {
            let body = render(chars - hint_chars, bytes - hint_bytes);
            let trimmed = body.trim_end_matches('\n');
            if !trimmed.is_empty() {
                let candidate = format!("{trimmed}{hint}");
                if candidate.chars().count() <= chars && candidate.len() <= bytes {
                    return candidate;
                }
            }
        }
    }
    render(chars, bytes)
}
