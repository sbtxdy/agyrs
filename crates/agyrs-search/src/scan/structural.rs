use super::discover::{SingleFileDiscovery, TargetFile, discover_static_targets};
use super::engine::TextSearchParams;
use crate::parse::paging::STALE_PAGE;
use crate::parse::types::{DIR_SEARCH_MAX_FILE_BYTES, ExecutedQuerySection, TextCost};
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, json_string_encoded_len, slice_safe_chars,
};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, normalize_crlf_cow, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::rev::content_rev;
use agyrs_core::structural::{StructuralMatch, StructuralMatches, StructuralPattern, match_id};
use rayon::prelude::*;
use serde_json::{Map, Value, json};

fn render_hit(
    file: &str,
    rev: &str,
    source: &str,
    hit: &StructuralMatch,
    line: usize,
    max_chars: usize,
) -> String {
    let mut captures = Map::new();
    let preview = max_chars / hit.captures.len().max(1);
    for (name, range) in &hit.captures {
        let text = &source[range.clone()];
        let shown = slice_safe_chars(text, preview);
        let mut value = json!({"range":[range.start, range.end], "text":shown});
        if shown.len() != text.len() {
            value["truncated"] = Value::Bool(true);
        }
        captures.insert(name.clone(), value);
    }
    json!({
        "path":file, "rev":rev, "line":line,
        "match_id": match_id(rev, hit.range.clone()),
        "range":[hit.range.start, hit.range.end], "captures":captures
    })
    .to_string()
}

struct Scan {
    keys: Vec<(String, String, usize)>,
    lines: Vec<String>,
    offset: usize,
    cost: TextCost,
}

impl Scan {
    fn parse_file(
        target: &TargetFile,
        params: &TextSearchParams<'_>,
        pattern: &dyn StructuralPattern,
        max_matches: usize,
    ) -> Result<(String, StructuralMatches), String> {
        let query = params.query;
        let decoded = match read_text_file_bounded_auto_gb_with_meta(
            &target.abs,
            DIR_SEARCH_MAX_FILE_BYTES as u64,
            query.encoding,
            true,
        )
        .map_err(|error| error.to_string())?
        {
            BoundedTextReadWithMeta::Ok(decoded, _) => decoded,
            BoundedTextReadWithMeta::TooLarge(size) => {
                return Err(format!("file too large ({size} B)"));
            }
            BoundedTextReadWithMeta::NotRegularFile => return Err("not a regular file".into()),
        };
        let source = match normalize_crlf_cow(&decoded.raw_content) {
            std::borrow::Cow::Borrowed(_) => decoded.raw_content,
            std::borrow::Cow::Owned(normalized) => normalized,
        };
        let matches = pattern.find(
            &target.abs,
            &source,
            max_matches,
            &params.budget.cancel.clone().unwrap_or_default(),
        )?;
        Ok((source, matches))
    }

    fn append_file(
        &mut self,
        target: &TargetFile,
        params: &TextSearchParams<'_>,
        (source, matches): (String, StructuralMatches),
    ) -> Result<bool, String> {
        let query = params.query;
        if matches.matches.is_empty() {
            return Ok(matches.truncated);
        }
        let rev = content_rev(&source);
        let mut line = 1;
        let mut previous = 0;
        for hit in matches.matches {
            if self.keys.len() == query.max_results {
                return Ok(true);
            }
            let start = hit.range.start;
            if self.keys.len() >= self.offset {
                line += source[previous..start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                previous = start;
                let mut preview = query.max_line_chars;
                loop {
                    let row = render_hit(&target.rel, &rev, &source, &hit, line, preview);
                    let cost = self.cost
                        + TextCost {
                            chars: row.chars().count() + 1,
                            bytes: json_string_encoded_len(&row),
                        };
                    if query.result_page.as_ref().is_none_or(|page| {
                        cost.fits(page.body_budget.chars, page.body_budget.bytes)
                    }) {
                        self.cost = cost;
                        self.lines.push(row);
                        break;
                    }
                    if self.keys.len() > self.offset {
                        return Ok(true);
                    }
                    if preview == 0 || hit.captures.is_empty() {
                        return Err(
                            "AST row exceeds budget; increase max_chars or byte limit".into()
                        );
                    }
                    preview /= 2;
                }
            }
            self.keys.push((target.rel.clone(), rev.clone(), start));
        }
        Ok(matches.truncated)
    }
}

pub(crate) fn search(
    params: &TextSearchParams<'_>,
    header: String,
) -> Result<ExecutedQuerySection, String> {
    let query = params.query;
    let language = query.language.as_deref().ok_or("ast requires language")?;
    let pattern = params
        .ast_analyzer
        .compile_ast(language, &normalize_crlf_cow(&query.pattern))?;
    let single = params.target_meta.is_file();
    if single && !pattern.supports_path(params.search_root) {
        return Err(format!(
            "path is not supported for AST language '{language}'"
        ));
    }
    let window = query.result_page.as_deref();
    let offset = window.map_or(0, |page| page.offset);
    let discovery = match discover_static_targets(params)? {
        SingleFileDiscovery::Ready(discovery) => discovery,
        SingleFileDiscovery::EarlyReturn(result) => {
            if let Some(note) = result.single_file_skip_note {
                return Err(note);
            }
            if offset != 0 {
                return Err(STALE_PAGE.into());
            }
            return Ok(ExecutedQuerySection::ok(header, "(no AST matches)"));
        }
    };
    let mut partial = discovery.truncated
        || discovery.budget_exceeded
        || discovery.skipped_errors > 0
        || discovery.unreachable_dirs > 0;
    let mut prefix_incomplete = partial;
    let mut scan = Scan {
        keys: Vec::new(),
        lines: Vec::new(),
        offset,
        cost: TextCost {
            chars: header.chars().count() + 64,
            bytes: json_string_encoded_len(&header) + MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 64,
        },
    };
    if let Some(base) = discovery.external_base {
        let line = format!("Base: {base}");
        scan.cost.bytes += json_string_encoded_len(&line);
        scan.cost.chars += line.chars().count() + 1;
        scan.lines.push(line);
    }
    let mut more = false;
    let mut skipped = 0;
    // Bound both concurrent parsers and speculative decoded source. Rayon
    // collects indexed slices in discovery order, so only this loop pages hits.
    let mut targets = discovery.target_files;
    targets.retain(|target| pattern.supports_path(&target.abs));
    'batches: for batch in targets.chunks(4) {
        if params.budget.is_cancelled() || params.budget.is_expired() {
            partial = true;
            break;
        }
        let max_matches = query.max_results + 1 - scan.keys.len();
        let parsed: Vec<_> = batch
            .par_iter()
            .map(|target| Scan::parse_file(target, params, pattern.as_ref(), max_matches))
            .collect();
        for (target, result) in batch.iter().zip(parsed) {
            match result.and_then(|file| scan.append_file(target, params, file)) {
                Ok(true) => {
                    more = true;
                    break 'batches;
                }
                Ok(false) => {}
                Err(error) if single => return Err(format!("{}: {error}", target.rel)),
                Err(error) => {
                    partial = true;
                    prefix_incomplete |= scan.keys.len() < offset;
                    skipped += 1;
                    if skipped == 1 {
                        scan.lines
                            .push(format!("[incomplete scan: {}: {error}]", target.rel));
                    }
                }
            }
        }
    }
    if discovery.cancelled || params.budget.is_cancelled() {
        return Err("Search cancelled.".into());
    }
    let page = if let Some(window) = window {
        let keys: Vec<_> = scan
            .keys
            .iter()
            .map(|(path, rev, start)| (path.as_str(), rev.as_str(), *start))
            .collect();
        window.cursor(&keys, prefix_incomplete, more && !partial, None)?
    } else {
        None
    };
    let mut coverage = agyrs_core::continuation::Coverage::default();
    if partial {
        coverage.scan_gap(if skipped > 0 {
            "skipped_files"
        } else {
            "scan_budget"
        });
        scan.lines.push(format!(
            "[incomplete scan: discovery/budget or skipped files ({skipped})]"
        ));
    } else if scan.keys.is_empty() {
        scan.lines.push("(no AST matches)".into());
    }
    if more {
        coverage.omit(if scan.keys.len() == query.max_results {
            "max_results"
        } else {
            "output_budget"
        });
        scan.lines.push("... [truncated: more AST matches]".into());
    }
    let mut section = ExecutedQuerySection::ok(header, &scan.lines.join("\n"));
    section.result_page = page;
    Ok(section.with_coverage(coverage))
}
