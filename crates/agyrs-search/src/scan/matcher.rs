//! Pattern compilation, `grep-searcher` line sink, multiline span scanner, and context trimming.

use crate::parse::types::{OutputMode, SearchLine, SearchQuery, SearchQueryType};
use crate::pattern::{SpanRegex, word_line_pattern, word_pattern};
use agyrs_core::lang::resolve_file_type_globs;
use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::{LineTerminator, Matcher};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use std::collections::BTreeMap;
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
}

impl FileTypeMatcher {
    pub fn build(file_type: Option<&str>) -> Result<Self, String> {
        let Some(globs) = resolve_file_type_globs(file_type)? else {
            return Ok(Self {
                matchers: Vec::new(),
            });
        };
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
        Ok(Self { matchers })
    }

    pub fn matches(&self, rel_posix: &str) -> bool {
        if self.matchers.is_empty() {
            return true;
        }
        let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
        self.matchers.iter().any(|m| m.is_match(base))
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
            if matches!(self.output_mode, OutputMode::Count | OutputMode::Summary) {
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
        let text = String::from_utf8_lossy(clean).into_owned();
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
        let text = String::from_utf8_lossy(clean).into_owned();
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
    let max_kept_match = kept_match_nums.last().copied().unwrap_or(0);
    let mut out = Vec::new();
    for line in by_line.into_values() {
        if line.is_match {
            if line.line_number <= max_kept_match
                && kept_match_nums.binary_search(&line.line_number).is_ok()
            {
                out.push(line);
            }
        } else if context_lines > 0
            && kept_match_nums
                .iter()
                .any(|&m_ln| line.line_number.abs_diff(m_ln) <= context_lines)
        {
            out.push(line);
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

enum MultilineStep {
    Break,
    Skip,
    Match(usize, usize),
}

fn classify_multiline_match(
    content: &str,
    (start, raw_end): (usize, usize),
    previous_end: &mut Option<usize>,
) -> MultilineStep {
    if start == content.len() && (content.is_empty() || content.ends_with('\n')) {
        return MultilineStep::Break;
    }
    let bytes = content.as_bytes();
    if start == raw_end
        && (*previous_end == Some(start)
            || (start > 0 && bytes[start - 1] == b'\r' && bytes.get(start) == Some(&b'\n')))
    {
        return MultilineStep::Skip;
    }
    *previous_end = Some(raw_end);
    MultilineStep::Match(start, raw_end)
}

pub fn scan_multiline_content(
    content: &str,
    regex: &SpanRegex,
    params: MultilineScanParams<'_>,
) -> MultilineScanOutcome {
    let bytes = content.as_bytes();
    let mut previous_end: Option<usize> = None;

    if !params.collect_lines && params.output_mode.is_summary_like() {
        let mut count = 0usize;
        for (idx, m) in regex.spans(content).enumerate() {
            if (idx & 255) == 0 && params.cancel.is_some_and(CancellationToken::is_cancelled) {
                return MultilineScanOutcome {
                    lines: Vec::new(),
                    count: 0,
                    file_truncated: false,
                    cancelled: true,
                };
            }
            match classify_multiline_match(content, m, &mut previous_end) {
                MultilineStep::Break => break,
                MultilineStep::Skip => continue,
                MultilineStep::Match(_, _) => {
                    count += 1;
                    if params.output_mode == OutputMode::FilesWithMatches {
                        break;
                    }
                }
            }
        }
        return MultilineScanOutcome {
            lines: Vec::new(),
            count,
            file_truncated: false,
            cancelled: false,
        };
    }

    // In summary-like modes (`count`, `summary`, `files_with_matches`), emit one `SearchLine` per
    // regex match so AST filtering and `enclosing` preserve true match counts rather than
    // deduplicated physical line counts.
    if params.collect_lines && params.output_mode.is_summary_like() {
        let mut lines = Vec::new();
        let mut line_idx = 0usize;
        let mut line_start = 0usize;
        let mut next_break = content.find('\n');

        for (idx, m) in regex.spans(content).enumerate() {
            if (idx & 255) == 0 && params.cancel.is_some_and(CancellationToken::is_cancelled) {
                return MultilineScanOutcome {
                    lines: Vec::new(),
                    count: 0,
                    file_truncated: false,
                    cancelled: true,
                };
            }
            let (start, raw_end) = match classify_multiline_match(content, m, &mut previous_end) {
                MultilineStep::Break => break,
                MultilineStep::Skip => continue,
                MultilineStep::Match(s, e) => (s, e),
            };

            let end = start + raw_end.saturating_sub(start).saturating_sub(1);
            while let Some(nb) = next_break
                && nb < start
            {
                line_idx += 1;
                line_start = nb + 1;
                next_break = content[line_start..].find('\n').map(|o| line_start + o);
            }

            let mut chosen: Option<(usize, &str, usize, usize)> = None;
            loop {
                let raw_line_end = next_break.unwrap_or(content.len());
                let line_end = if raw_line_end > line_start && bytes[raw_line_end - 1] == b'\r' {
                    raw_line_end - 1
                } else {
                    raw_line_end
                };
                let line_len = line_end.saturating_sub(line_start);
                let m_start = start.saturating_sub(line_start).min(line_len);
                let m_end = raw_end.saturating_sub(line_start).clamp(m_start, line_len);
                let line_str = &content[line_start..line_end];

                if chosen.is_none() || m_end > m_start {
                    chosen = Some((line_idx + 1, line_str, m_start, m_end));
                }
                if m_end > m_start {
                    break;
                }
                let Some(nb) = next_break else {
                    break;
                };
                if nb >= end {
                    break;
                }
                line_idx += 1;
                line_start = nb + 1;
                next_break = content[line_start..].find('\n').map(|o| line_start + o);
            }

            if let Some((ln, text, m_start, m_end)) = chosen {
                lines.push(SearchLine::matched(
                    ln,
                    text.to_string(),
                    Some((m_start, m_end)),
                    Vec::new(),
                ));
            }
        }
        let count = lines.len();
        return MultilineScanOutcome {
            lines,
            count,
            file_truncated: false,
            cancelled: false,
        };
    }

    let mut matched_spans: Vec<MatchedLineSpans> = Vec::new();
    let mut line_idx = 0usize;
    let mut line_start = 0usize;
    let mut next_break = content.find('\n');
    let mut file_truncated = false;

    for (idx, m) in regex.spans(content).enumerate() {
        if (idx & 255) == 0 && params.cancel.is_some_and(CancellationToken::is_cancelled) {
            return MultilineScanOutcome {
                lines: Vec::new(),
                count: 0,
                file_truncated: false,
                cancelled: true,
            };
        }
        let (start, raw_end) = match classify_multiline_match(content, m, &mut previous_end) {
            MultilineStep::Break => break,
            MultilineStep::Skip => continue,
            MultilineStep::Match(s, e) => (s, e),
        };

        let end = start + raw_end.saturating_sub(start).saturating_sub(1);
        while let Some(nb) = next_break
            && nb < start
        {
            line_idx += 1;
            line_start = nb + 1;
            next_break = content[line_start..].find('\n').map(|o| line_start + o);
        }

        loop {
            let raw_line_end = next_break.unwrap_or(content.len());
            let line_end = if raw_line_end > line_start && bytes[raw_line_end - 1] == b'\r' {
                raw_line_end - 1
            } else {
                raw_line_end
            };
            let line_len = line_end.saturating_sub(line_start);
            let m_start = start.saturating_sub(line_start).min(line_len);
            let m_end = raw_end.saturating_sub(line_start).clamp(m_start, line_len);
            if let Some(last) = matched_spans.last_mut()
                && last.line_index == line_idx
            {
                last.spans.push((m_start, m_end));
            } else {
                if matched_spans.len() >= params.limit {
                    file_truncated = true;
                    break;
                }
                matched_spans.push(MatchedLineSpans {
                    line_index: line_idx,
                    spans: vec![(m_start, m_end)],
                });
            }
            let Some(nb) = next_break else {
                break;
            };
            if nb >= end {
                break;
            }
            line_idx += 1;
            line_start = nb + 1;
            next_break = content[line_start..].find('\n').map(|o| line_start + o);
        }
        if file_truncated {
            break;
        }
    }

    if matched_spans.is_empty() {
        return MultilineScanOutcome {
            lines: Vec::new(),
            count: 0,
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
                            line_str.to_string(),
                            Some((first_start, first_end)),
                            extra_match_spans,
                        ),
                    );
                }
            } else {
                line_map
                    .entry(ln)
                    .or_insert_with(|| SearchLine::context(ln, line_str.to_string()));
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
