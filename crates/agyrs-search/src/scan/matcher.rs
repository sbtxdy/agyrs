//! Pattern compilation, `grep-searcher` line sink, multiline span scanner, and context trimming.

use crate::parse::types::{OutputMode, SearchLine, SearchQuery, SearchQueryType};
use crate::pattern::{SpanRegex, word_line_pattern, word_pattern};
use agyrs_core::lang::{is_makefile_name, resolve_file_type_globs};
use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::{LineTerminator, Matcher};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const SINK_CANCEL_CHECK_HITS: usize = 256;
const SINK_CANCEL_CHECK_BYTES: usize = 64 * 1024;

pub enum CompiledMatcher {
    SingleLine {
        matcher: RegexMatcher,
        word_scan_regex: Option<SpanRegex>,
    },
    MultiLine {
        regex: SpanRegex,
    },
}

pub fn compile_matcher(query: &SearchQuery) -> Result<CompiledMatcher, String> {
    if query.multiline {
        return Ok(CompiledMatcher::MultiLine {
            regex: SpanRegex::compile(query)?,
        });
    }

    match query.query_type {
        SearchQueryType::Text | SearchQueryType::Regex if query.word_boundary => {
            let fragment = word_pattern(query)?;
            let matcher = RegexMatcherBuilder::new()
                .case_insensitive(!query.case_sensitive)
                .multi_line(true)
                .crlf(true)
                .build(&word_line_pattern(&fragment))
                .map_err(|e| format!("Invalid pattern '{}': {e}", query.pattern))?;
            Ok(CompiledMatcher::SingleLine {
                matcher,
                word_scan_regex: Some(SpanRegex::compile(query)?),
            })
        }
        SearchQueryType::Text | SearchQueryType::Regex => {
            let is_text = query.query_type == SearchQueryType::Text;
            let label = if is_text { "pattern" } else { "regex" };
            let matcher = RegexMatcherBuilder::new()
                .fixed_strings(is_text)
                .case_insensitive(!query.case_sensitive)
                .multi_line(true)
                .crlf(true)
                .build(&query.pattern)
                .map_err(|e| format!("Invalid {label} '{}': {e}", query.pattern))?;
            Ok(CompiledMatcher::SingleLine {
                matcher,
                word_scan_regex: None,
            })
        }
        _ => Err("Internal error: non-text query passed to text engine".to_string()),
    }
}

pub struct FileTypeMatcher {
    matchers: Vec<GlobMatcher>,
    accepts_makefiles: bool,
}

impl FileTypeMatcher {
    pub fn build(file_type: Option<&str>) -> Result<Self, String> {
        let Some(globs) = resolve_file_type_globs(file_type)? else {
            return Ok(Self {
                matchers: Vec::new(),
                accepts_makefiles: true,
            });
        };
        // Both the Makefile group and literal mk/mak extension filters are valid.
        let accepts_makefiles = globs.iter().any(|p| matches!(p.as_str(), "*.mk" | "*.mak"));
        let mut matchers = Vec::with_capacity(globs.len());
        for pat in globs {
            let matcher = GlobBuilder::new(&pat)
                .literal_separator(true)
                .backslash_escape(false)
                .case_insensitive(true)
                .build()
                .map_err(|e| format!("Invalid file_type glob '{pat}': {e}"))?
                .compile_matcher();
            matchers.push(matcher);
        }
        Ok(Self {
            matchers,
            accepts_makefiles,
        })
    }

    pub fn matches(&self, rel_posix: &str) -> bool {
        if self.matchers.is_empty() {
            return true;
        }
        let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
        // A named variant such as Makefile.rs has Makefile syntax, even in a Rust tree.
        self.matchers.iter().any(|m| m.is_match(base))
            && (self.accepts_makefiles || !is_makefile_name(base))
    }
}

pub fn build_searcher(context_lines: usize, output_mode: OutputMode) -> Searcher {
    let ctx = if output_mode == OutputMode::Content {
        context_lines
    } else {
        0
    };
    SearcherBuilder::new()
        .line_number(true)
        .line_terminator(LineTerminator::crlf())
        .multi_line(false)
        .before_context(ctx)
        .after_context(ctx)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .bom_sniffing(false)
        .build()
}

fn strip_line_ending(bytes: &[u8]) -> &[u8] {
    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    trimmed.strip_suffix(b"\r").unwrap_or(trimmed)
}

pub struct LineCollectSink<'a> {
    pub matcher: &'a RegexMatcher,
    pub word_scan_regex: Option<&'a SpanRegex>,
    pub output_mode: OutputMode,
    pub collect_lines: bool,
    pub per_file_cap: usize,
    pub cancel: Option<&'a CancellationToken>,
    pub lines: Vec<SearchLine>,
    pub match_count: usize,
    pub file_truncated: bool,
    pub cancelled: bool,
    pub checked_hits: usize,
    pub checked_bytes: usize,
}

impl LineCollectSink<'_> {
    #[inline]
    fn poll_cancelled(&mut self, bytes_added: usize) -> bool {
        let Some(token) = self.cancel else {
            return false;
        };
        self.checked_hits += 1;
        self.checked_bytes += bytes_added;
        if self.checked_hits >= SINK_CANCEL_CHECK_HITS
            || self.checked_bytes >= SINK_CANCEL_CHECK_BYTES
        {
            self.checked_hits = 0;
            self.checked_bytes = 0;
            if token.is_cancelled() {
                self.cancelled = true;
                return true;
            }
        }
        false
    }
}

impl Sink for LineCollectSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        if self.poll_cancelled(mat.bytes().len()) {
            return Ok(false);
        }
        if !self.collect_lines {
            if self.output_mode == OutputMode::FilesWithMatches {
                self.match_count = 1;
                return Ok(false);
            }
            if self.output_mode.counts_matches() {
                self.match_count += 1;
                return Ok(true);
            }
        }
        if self.match_count >= self.per_file_cap {
            self.file_truncated = true;
            return Ok(false);
        }
        let line_number = mat.line_number().unwrap_or(0) as usize;
        let clean = strip_line_ending(mat.bytes());
        let text: Arc<str> = String::from_utf8_lossy(clean).into();
        let match_span = if let Some(ws_re) = self.word_scan_regex {
            ws_re.spans(&text).next()
        } else {
            self.matcher
                .find(text.as_bytes())
                .ok()
                .flatten()
                .map(|m| (m.start(), m.end()))
        };
        self.lines.push(SearchLine::matched(
            line_number,
            text,
            match_span,
            Vec::new(),
        ));
        self.match_count += 1;
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if self.poll_cancelled(ctx.bytes().len()) {
            return Ok(false);
        }
        if self.output_mode != OutputMode::Content {
            return Ok(true);
        }
        let line_number = ctx.line_number().unwrap_or(0) as usize;
        let clean = strip_line_ending(ctx.bytes());
        let text = String::from_utf8_lossy(clean).into();
        self.lines.push(SearchLine::context(line_number, text));
        Ok(true)
    }
}

pub fn trim_lines_to_matches(
    raw_lines: Vec<SearchLine>,
    keep_matches: usize,
    context_lines: usize,
) -> (Vec<SearchLine>, usize) {
    let mut by_line: BTreeMap<usize, SearchLine> = BTreeMap::new();
    for line in raw_lines {
        match by_line.get(&line.line_number) {
            Some(prev) if prev.is_match && !line.is_match => {}
            _ => {
                by_line.insert(line.line_number, line);
            }
        }
    }

    let mut kept_match_nums: Vec<usize> = Vec::new();
    for line in by_line.values() {
        if line.is_match {
            if kept_match_nums.len() < keep_matches {
                kept_match_nums.push(line.line_number);
            } else {
                break;
            }
        }
    }

    let kept_count = kept_match_nums.len();
    let mut out = Vec::new();
    for line in by_line.into_values() {
        match kept_match_nums.binary_search(&line.line_number) {
            Ok(_) => out.push(line),
            Err(idx) if context_lines > 0 => {
                let nearby = &kept_match_nums[idx.saturating_sub(1)..(idx + 1).min(kept_count)];
                if nearby
                    .iter()
                    .any(|&hit| hit.abs_diff(line.line_number) <= context_lines)
                {
                    out.push(SearchLine::context(line.line_number, line.text));
                }
            }
            Err(_) => {}
        }
    }
    (out, kept_count)
}

#[derive(Debug, Clone)]
struct MatchedLineSpans {
    line_index: usize,
    spans: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Copy)]
pub struct MultilineScanParams<'a> {
    pub output_mode: OutputMode,
    pub collect_lines: bool,
    pub limit: usize,
    pub context_lines: usize,
    pub cancel: Option<&'a CancellationToken>,
}

pub struct MultilineScanOutcome {
    pub lines: Vec<SearchLine>,
    pub count: usize,
    pub file_truncated: bool,
    pub cancelled: bool,
}

pub fn scan_multiline_content(
    content: &str,
    regex: &SpanRegex,
    params: MultilineScanParams<'_>,
) -> MultilineScanOutcome {
    let bytes = content.as_bytes();
    let summary = params.output_mode.is_summary_like();
    let mut summary_lines: Vec<SearchLine> = Vec::new();
    let mut match_count = 0;
    let mut matched_spans: Vec<MatchedLineSpans> = Vec::new();
    let mut file_truncated = false;
    let mut previous_end = None;
    let mut line_start = 0;
    let mut line_ends = content
        .match_indices('\n')
        .map(|(offset, _)| offset)
        .chain([content.len()])
        .enumerate()
        .peekable();

    'matches: for (idx, (start, end)) in regex.spans(content).enumerate() {
        if idx.is_multiple_of(SINK_CANCEL_CHECK_HITS)
            && params.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return MultilineScanOutcome {
                lines: Vec::new(),
                count: 0,
                file_truncated: false,
                cancelled: true,
            };
        }
        if start == content.len() && (content.is_empty() || content.ends_with('\n')) {
            break;
        }
        if start == end
            && (previous_end == Some(start)
                || (start > 0 && bytes[start - 1] == b'\r' && bytes.get(start) == Some(&b'\n')))
        {
            continue;
        }
        previous_end = Some(end);

        if summary {
            match_count += 1;
            if !params.collect_lines {
                if params.output_mode == OutputMode::FilesWithMatches {
                    break;
                }
                continue;
            }
        }

        let last_byte = end.saturating_sub(1).max(start);
        let mut chosen = None;
        while let Some(&(line_idx, line_end)) = line_ends.peek() {
            if line_end >= start {
                let raw_line = &content[line_start..line_end];
                let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                let span = (
                    start.saturating_sub(line_start).min(text.len()),
                    end.saturating_sub(line_start).min(text.len()),
                );
                if summary {
                    // AST filtering needs one line per match. Prefer the first nonempty span.
                    let candidate = (line_idx + 1, text, span);
                    if span.1 > span.0 {
                        chosen = Some(candidate);
                        break;
                    }
                    chosen.get_or_insert(candidate);
                } else if let Some(last) = matched_spans.last_mut()
                    && last.line_index == line_idx
                {
                    last.spans.push(span);
                } else if matched_spans.len() >= params.limit {
                    file_truncated = true;
                    break 'matches;
                } else {
                    matched_spans.push(MatchedLineSpans {
                        line_index: line_idx,
                        spans: vec![span],
                    });
                }
            }
            // Keep the final line available for subsequent matches on the same line.
            if line_end >= last_byte {
                break;
            }
            line_start = line_end + 1;
            line_ends.next();
        }
        if let Some((ln, text, span)) = chosen {
            // Spans arrive in source order. Keep per-hit offsets for AST filtering,
            // but copy even a very long line only once.
            let text = summary_lines
                .last()
                .filter(|last| last.line_number == ln)
                .map_or_else(|| Arc::from(text), |last| Arc::clone(&last.text));
            summary_lines.push(SearchLine::matched(ln, text, Some(span), Vec::new()));
        }
    }

    if matched_spans.is_empty() {
        return MultilineScanOutcome {
            lines: summary_lines,
            count: match_count,
            file_truncated: false,
            cancelled: false,
        };
    }

    let mut all_lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if all_lines.last() == Some(&"") {
        all_lines.pop();
    }

    let mut line_map: BTreeMap<usize, SearchLine> = BTreeMap::new();
    for entry in &matched_spans {
        if entry.line_index >= all_lines.len() {
            continue;
        }
        let from = entry.line_index.saturating_sub(params.context_lines);
        let to = (entry.line_index + params.context_lines).min(all_lines.len() - 1);
        for (j, &line_str) in all_lines.iter().enumerate().take(to + 1).skip(from) {
            let ln = j + 1;
            if j == entry.line_index {
                let already_match = line_map.get(&ln).is_some_and(|p| p.is_match);
                if !already_match {
                    let (first_start, first_end) = entry.spans[0];
                    let extra_match_spans = if entry.spans.len() > 1 {
                        entry.spans[1..].to_vec()
                    } else {
                        Vec::new()
                    };
                    line_map.insert(
                        ln,
                        SearchLine::matched(
                            ln,
                            line_str.into(),
                            Some((first_start, first_end)),
                            extra_match_spans,
                        ),
                    );
                }
            } else {
                line_map
                    .entry(ln)
                    .or_insert_with(|| SearchLine::context(ln, line_str.into()));
            }
        }
    }

    let count = matched_spans.len();
    MultilineScanOutcome {
        lines: line_map.into_values().collect(),
        count,
        file_truncated,
        cancelled: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_statistics_share_one_text_buffer_per_matched_line() {
        let item = r#"{"key":"01234567890123456789012345678901"}"#;
        let first = format!("[{}]", vec![item; 256].join(","));
        let content = format!("{first}\r\n{item}\n");
        let regex = SpanRegex::Plain(regex::Regex::new("key").unwrap());
        for output_mode in [OutputMode::Count, OutputMode::Summary, OutputMode::Totals] {
            let result = scan_multiline_content(
                &content,
                &regex,
                MultilineScanParams {
                    output_mode,
                    collect_lines: true,
                    limit: 1,
                    context_lines: 0,
                    cancel: None,
                },
            );
            assert_eq!(result.count, 257);
            assert_eq!(result.lines.len(), result.count);
            assert!(!result.file_truncated);
            let mut buffers = std::collections::HashSet::new();
            for (index, line) in result.lines.iter().enumerate() {
                let (number, text, start) = if index < 256 {
                    (1, first.as_str(), 3 + index * (item.len() + 1))
                } else {
                    (2, item, 2)
                };
                assert_eq!(line.line_number, number);
                assert_eq!(&*line.text, text);
                assert_eq!(
                    (line.match_start, line.match_end),
                    (Some(start), Some(start + 3))
                );
                buffers.insert(line.text.as_ptr());
            }
            assert_eq!(buffers.len(), 2, "{output_mode:?} duplicated line text");
        }
    }

    #[test]
    fn multiline_summary_selects_text_per_match_and_content_groups_by_line() {
        let content = "前\r\n甲乙甲甲\r\n后\r\n";
        let regex = SpanRegex::Plain(regex::Regex::new(r"\r\n甲|甲").expect("valid regex"));
        let mut params = MultilineScanParams {
            output_mode: OutputMode::Summary,
            collect_lines: true,
            limit: 2,
            context_lines: 0,
            cancel: None,
        };
        let summary = scan_multiline_content(content, &regex, params);
        assert_eq!(summary.count, 3);
        assert_eq!(summary.lines.len(), 3);
        for (line, start) in summary.lines.iter().zip([0, 6, 9]) {
            assert_eq!((line.line_number, line.text.as_ref()), (2, "甲乙甲甲"));
            assert_eq!(line.match_start, Some(start));
            assert_eq!(line.match_end, Some(start + 3));
        }

        params.output_mode = OutputMode::Content;
        let grouped = scan_multiline_content(content, &regex, params);
        assert_eq!(grouped.count, 2);
        assert!(!grouped.file_truncated);
        assert_eq!(grouped.lines[0].match_start, Some(3));
        assert_eq!(grouped.lines[0].match_end, Some(3));
        assert_eq!(grouped.lines[1].extra_match_spans, [(6, 9), (9, 12)]);

        params.limit = 1;
        let capped = scan_multiline_content(content, &regex, params);
        assert!(capped.file_truncated);
        assert_eq!(capped.count, 1);
    }

    #[test]
    fn multiline_zero_width_skips_crlf_interior_and_trailing_empty_line() {
        let content = "甲\r\n乙\r\n";
        let regex = SpanRegex::Plain(regex::Regex::new("(?:)").expect("valid regex"));
        let cancel = CancellationToken::new();
        cancel.cancel();
        for (output_mode, collect_lines, expected) in [
            (OutputMode::Count, false, 4),
            (OutputMode::FilesWithMatches, false, 1),
            (OutputMode::Summary, true, 4),
            (OutputMode::Content, true, 2),
        ] {
            let mut params = MultilineScanParams {
                output_mode,
                collect_lines,
                limit: 2,
                context_lines: 0,
                cancel: None,
            };
            let result = scan_multiline_content(content, &regex, params);
            assert_eq!(result.count, expected);
            assert!(!result.file_truncated);
            params.cancel = Some(&cancel);
            let cancelled = scan_multiline_content(content, &regex, params);
            assert!(cancelled.cancelled);
            assert_eq!(cancelled.count, 0);
            assert!(cancelled.lines.is_empty());
        }
    }
}
