//! Bounded, lexical landmarks for the actual raw gap between foreground previews.
//! Keep the original log as the source of truth: line numbers refer to the stream,
//! and jump offsets are counted before decoding, ANSI handling or JSON escaping.

use super::deferred_log::build_fit_read_hint;
use super::screen_fit::{HeadTailRender, outcome_measure_value};
use super::{BatchRefitContext, CompletedResultContext, set_stream_text, stream_channel};
use crate::exec::ProcessHandle;
use crate::jobs::{RetainedLogRecord, StreamPair, error_abort_regex};
use crate::output::{
    AnsiState, OutputChannel, RawReader, StreamEncoding, decode_bytes, detect_binary_stream,
    preview_head_and_tail, render_terminal_line_streaming, strip_ansi, strip_line_ending,
};
use crate::session::outcomes::{ExecOutcome, PreviewOverlap};
use crate::session::verify_compact::looks_machine_readable;
use crate::shared::present::compact_wire_len;
use crate::shared::preview::{clip_json_utf8_bytes, json_content_len};
use agyrs_core::git::{parse_diff_git_header, strip_ab_prefix, unquote_git_path};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

const MAX_SCAN_BYTES: usize = 256 * 1024;
const MAX_SCAN_LINES: usize = 16_384;
const MAX_NAV_BYTES: usize = 512;
const MAX_LANDMARKS: usize = 12;
const MAX_ROW_BYTES: usize = 136;

/// Keep the raw byte range so batch fitting can reuse the first error only
/// while the entire line is still between the two visible previews.
#[derive(Clone, Debug, Default)]
pub(in crate::session) struct GapDiagnostic {
    pub(in crate::session) text: String,
    pub(in crate::session) is_test_summary: bool,
    line: usize,
    bytes: Range<usize>,
}

#[derive(Default)]
struct Landmarks {
    errors: Vec<String>,
    diagnostic: Option<GapDiagnostic>,
    failed_result: Option<String>,
    inactive_result: Option<String>,
    result: Option<String>,
    locations: Vec<String>,
}

impl Landmarks {
    fn is_empty(&self) -> bool {
        self.errors.is_empty()
            && self.failed_result.is_none()
            && self.inactive_result.is_none()
            && self.result.is_none()
            && self.locations.is_empty()
    }

    fn observe(&mut self, line: &str, n: usize, offset: usize, end: usize) {
        let line = line.trim();
        let diagnostic = |is_test_summary| GapDiagnostic {
            text: clip_json_utf8_bytes(line, MAX_ROW_BYTES).0,
            is_test_summary,
            line: n,
            bytes: offset..end,
        };
        if let Some(result) = TestSummary::classify(line) {
            // Later green suites must not overwrite earlier failures or zero/skip evidence.
            let slot = match result {
                TestSummary::Failed => {
                    self.diagnostic.get_or_insert_with(|| diagnostic(true));
                    &mut self.failed_result
                }
                TestSummary::Inactive => &mut self.inactive_result,
                TestSummary::Other => &mut self.result,
            };
            *slot = Some(row(n, offset, line));
        } else if self.errors.len() < 3 && error_abort_regex().is_match(line) {
            if self.errors.is_empty() {
                self.diagnostic = Some(diagnostic(false));
            }
            self.errors.push(row(n, offset, line));
        } else if self.locations.len() < MAX_LANDMARKS
            && let Some(decl) = declaration(line)
        {
            self.locations.push(row(n, offset, decl));
        }
    }

    fn render(&self, stream: &str, budget: usize) -> Option<String> {
        let key = if stream == "stderr" {
            "stderr_offset_bytes"
        } else {
            "offset_bytes"
        };
        let mut text = format!("partial lexical {stream} (log_read @{key})");
        let mut left = budget.checked_sub(text.len())?;
        // Protect both the first error and the runner's aggregate, even on noisy builds.
        let primary = self.errors.first().or(self.failed_result.as_ref());
        for line in self
            .errors
            .iter()
            .take(1)
            .chain(self.failed_result.iter())
            .chain(self.inactive_result.iter())
            .chain(self.result.iter())
            .chain(self.errors.iter().skip(1))
            .chain(&self.locations)
        {
            let cost = json_content_len(line) + 2;
            if cost <= left {
                left -= cost;
                text.push('\n');
                text.push_str(line);
            } else if Some(line) == primary {
                // Never substitute a shorter, successful result for a clipped failure.
                if left < 50 {
                    return None;
                }
                text.push('\n');
                text.push_str(&clip_json_utf8_bytes(line, left - 2).0);
                break;
            }
        }
        text.contains('\n').then_some(text)
    }
}

fn row(n: usize, offset: usize, text: &str) -> String {
    let (preview, _) = clip_json_utf8_bytes(text, MAX_ROW_BYTES);
    format!("L{n} @{offset} {preview}")
}

pub(in crate::session) enum TestSummary {
    Failed,
    Inactive,
    Other,
}

impl TestSummary {
    pub(in crate::session) fn classify(line: &str) -> Option<Self> {
        if !is_test_result(line) {
            return None;
        }
        static FAILED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\b(?:FAILED|[1-9]\d* (?:failed|errors?))\b")
                .expect("valid failed test pattern")
        });
        static INACTIVE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\b(?:no tests ran|no test files|0 passed|running 0 tests|[1-9]\d* (?:ignored|skipped|deselected))\b")
                .expect("valid inactive test pattern")
        });
        if FAILED.is_match(line) {
            Some(Self::Failed)
        } else if INACTIVE.is_match(line) {
            Some(Self::Inactive)
        } else {
            Some(Self::Other)
        }
    }
}

fn is_test_result(line: &str) -> bool {
    static RESULTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:test result:\s*(?:ok|FAILED)\.|Tests:\s+\d+|",
            r"(?:=+\s*)?\d+ (?:passed|failed|skipped|deselected|errors?)\b|",
            r"(?:ok|\?)\s+\S+\s+(?:\d+\.\d+s|\(cached\)|\[no test files\])|",
            r"no tests ran\b|running 0 tests$)",
        ))
        .expect("valid test result pattern")
    });
    RESULTS.is_match(line)
}

fn declaration(line: &str) -> Option<&str> {
    // Shell output has no reliable file/language identity. Accept only recognisable
    // declaration syntax, and never look up a path or launch a parser from log text.
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?:pub(?:\([^)]*\))?|public|private|protected|internal|export|",
            r"default|async|unsafe|static|abstract|final|const|sealed)\s+)*",
            r"((?:fn|def|function|func|class|struct|enum|trait|interface)\s+",
            r"(?:\([^)]*\)\s*)?[\p{XID_Start}_$][\p{XID_Continue}$-]*)",
            r"\s*(?:[({:<\[]|extends\b|implements\b)",
        ))
        .expect("valid declaration pattern")
    });
    Some(DECL.captures(line)?.get(1)?.as_str())
}

struct FileDiff {
    name: String,
    in_hunk: bool,
    in_binary_patch: bool,
    first: Option<(usize, usize)>,
    added: usize,
    removed: usize,
}

impl FileDiff {
    fn new(header: &str) -> Self {
        Self {
            name: parse_diff_git_header(header).map_or_else(String::new, |(_, new)| new),
            in_hunk: false,
            in_binary_patch: false,
            first: None,
            added: 0,
            removed: 0,
        }
    }

    fn accepts_line(&self, line: &str) -> bool {
        if line.is_empty() {
            return true;
        }
        if self.in_hunk {
            return line.starts_with([' ', '+', '-', '\\']) || line.starts_with("@@ -");
        }
        if self.in_binary_patch {
            return line.starts_with("literal ")
                || line.starts_with("delta ")
                || line.as_bytes().first().is_some_and(|b| {
                    b.is_ascii_alphabetic() && line.bytes().all(|c| !c.is_ascii_whitespace())
                });
        }
        line.starts_with("diff --git ")
            || line.starts_with("@@ -")
            || line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("new file mode ")
            || line.starts_with("similarity index ")
            || line.starts_with("dissimilarity index ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ")
            || line.starts_with("copy from ")
            || line.starts_with("copy to ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("Binary files ")
            || line == "GIT binary patch"
    }

    fn observe(&mut self, line: &str, n: usize, offset: usize, omitted: bool) {
        if omitted {
            self.first.get_or_insert((n, offset));
        }
        if line == "GIT binary patch" {
            self.in_binary_patch = true;
        } else if line.starts_with("@@ -") {
            self.in_hunk = true;
            self.in_binary_patch = false;
        } else if self.in_hunk {
            // Inside a hunk, "+++ " and "--- " are changes too.
            if omitted {
                self.added += usize::from(line.starts_with('+'));
                self.removed += usize::from(line.starts_with('-'));
            }
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if path != "/dev/null" {
                self.name = strip_ab_prefix(path, "b/");
            }
        } else if let Some(path) = line.strip_prefix("--- ") {
            if path != "/dev/null" {
                self.name = strip_ab_prefix(path, "a/");
            }
        } else if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            self.name = unquote_git_path(path);
        }
    }

    fn finish(self, out: &mut Landmarks) {
        if let Some((n, offset)) = self.first
            && !self.name.is_empty()
            && out.locations.len() < MAX_LANDMARKS
        {
            // Quote controls, including C-escaped newlines decoded from a Git filename.
            let label = format!("diff +{} -{} {:?}", self.added, self.removed, self.name);
            out.locations.push(row(n, offset, &label));
        }
    }
}

fn decoded_line(raw: &[u8], encoding: StreamEncoding, first: bool) -> Cow<'_, str> {
    if encoding == StreamEncoding::Auto
        && let Ok(text) = std::str::from_utf8(raw)
    {
        return Cow::Borrowed(if first {
            text.trim_start_matches('\u{feff}')
        } else {
            text
        });
    }
    Cow::Owned(decode_bytes(raw, encoding, first))
}

// Multi-name imports can look like CSV. Require two entire import statements,
// so a source fragment in one table cell does not override the default guard.
fn starts_with_imports(prefix: &str) -> bool {
    static IMPORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?:pub(?:\([^)]*\))?\s+)?use\s+(?:[\w#]+::)*\{[^;{}]+\}\s*;|",
            r"import\s+(?:type\s+)?(?:[\w$]+\s*,\s*)?\{[^;{}]+\}\s*from\s*",
            r#"(?:"[^"]+"|'[^']+')\s*;?)$"#,
        ))
        .expect("valid import pattern")
    });
    let mut lines = prefix.lines().map(str::trim).filter(|s| !s.is_empty());
    (0..2).all(|_| lines.next().is_some_and(|line| IMPORT.is_match(line)))
}

fn scan(channel: &OutputChannel, gap: &Range<u64>) -> Option<Landmarks> {
    // Start at zero to retain line numbers, streaming ANSI state and the file
    // owning a hunk whose header was in the preview. Never rescan on log_read.
    let cap = gap
        .end
        .min(channel.readable_bytes())
        .min(MAX_SCAN_BYTES as u64) as usize;
    if cap as u64 <= gap.start || channel.spill_error().is_some() {
        return None;
    }
    let mut raw = Vec::new();
    RawReader::new(channel).read_into(0, cap, &mut raw);
    let encoding = channel.encoding();
    if raw.len() != cap || detect_binary_stream(&raw, encoding).is_some() {
        return None;
    }
    let prefix = decoded_line(&raw[..raw.len().min(4096)], encoding, true);
    let prefix = strip_ansi(&prefix);
    if looks_machine_readable(&prefix) && !starts_with_imports(&prefix) {
        return None;
    }

    let mut marks = Landmarks::default();
    let mut diff: Option<FileDiff> = None;
    let mut ansi = AnsiState::default();
    let mut start = 0;
    for n in 1..=MAX_SCAN_LINES {
        let Some(lf) = encoding.newline_forward(&raw, start) else {
            break;
        };
        let end = lf + encoding.unit_bytes();
        let decoded = decoded_line(&raw[start..end], encoding, start == 0);
        if decoded.contains('\0') {
            return None;
        }
        let visible = render_terminal_line_streaming(&decoded, &mut ansi);
        let line = strip_line_ending(&visible);
        let omitted = start as u64 >= gap.start;
        let header = line.starts_with("diff --git ");
        // A command can print a patch (with or without hunks) followed by diagnostics in the same stream.
        let outside_hunk = diff.as_ref().is_some_and(|file| !file.accepts_line(line));
        if (header || outside_hunk)
            && let Some(file) = diff.take()
        {
            file.finish(&mut marks);
        }
        if header {
            diff = Some(FileDiff::new(line));
        }
        if let Some(file) = &mut diff {
            file.observe(line, n, start, omitted);
        } else if omitted && !line.is_empty() {
            marks.observe(line, n, start, end);
        }
        start = end;
    }
    if let Some(file) = diff {
        file.finish(&mut marks);
    }
    (!marks.is_empty()).then_some(marks)
}

fn scan_gaps(
    handle: &ProcessHandle,
    gaps: &StreamPair<Range<u64>>,
) -> Vec<(&'static str, Landmarks)> {
    [("stderr", &gaps.stderr), ("stdout", &gaps.stdout)]
        .into_iter()
        .filter_map(|(stream, gap)| {
            let marks = scan(stream_channel(handle, stream), gap.as_ref()?)?;
            Some((stream, marks))
        })
        .collect()
}

fn safe_head_trim(old: &str, new: &str) -> bool {
    if !old.starts_with(new) || new.len() < 256 || new.len() * 3 < old.len() * 2 {
        return false;
    }
    // Guard the line straddling the cut and preceding diagnostic context.
    let boundary = new.floor_char_boundary(new.len().saturating_sub(256));
    let start = new[..boundary].rfind('\n').map_or(0, |pos| pos + 1);
    let removed = strip_ansi(&old[start..]);
    !removed.lines().any(|line| {
        let line = line.trim();
        is_test_result(line) || error_abort_regex().is_match(line)
    })
}

type HeadOffsets = (Option<u64>, Option<u64>);

struct HeadTrim {
    stream: &'static str,
    head: String,
    hint: String,
}

struct Navigation<'a> {
    handle: &'a ProcessHandle,
    log: &'a Arc<RetainedLogRecord>,
    streams: Vec<(&'static str, Landmarks)>,
    unread: &'a [&'a str],
    heads: [&'a str; 2],
    offsets: HeadOffsets,
    strip: bool,
    failed: bool,
    page_budget: Option<usize>,
}

impl Navigation<'_> {
    /// Scan each gap once, after the head/tail fit. Try complete rows first.
    /// Only a navigated stream's head may shrink, preserving both tails.
    /// The caller returns the excess bytes across the applicable screen and wire limits.
    fn fit<T>(
        &self,
        budget: Option<usize>,
        mut measure: impl FnMut(&str, Option<HeadTrim>) -> (T, usize),
    ) -> Option<(T, HeadOffsets)> {
        if budget.is_some_and(|b| b < 1024) {
            return None;
        }
        let handle = self.handle;
        let streams = &self.streams;
        if streams.is_empty() {
            return None;
        }
        // Include the property itself and any escaped separator in this allowance.
        let nav_bytes = MAX_NAV_BYTES
            .min(budget.unwrap_or(usize::MAX) / 8)
            .saturating_sub(r#","omitted":"""#.len() + 2 * (streams.len() - 1));
        let per_stream = nav_bytes / streams.len();
        let streams: Vec<_> = streams
            .iter()
            .filter_map(|(stream, marks)| Some((*stream, marks.render(stream, per_stream)?)))
            .collect();
        if streams.is_empty() {
            return None;
        }
        let text = streams
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let (candidate, excess) = measure(&text, None);
        if excess == 0 {
            return Some((candidate, self.offsets));
        }
        for (stream, _) in streams {
            let (old, raw) = if stream == "stdout" {
                (self.heads[0], self.offsets.0)
            } else {
                (self.heads[1], self.offsets.1)
            };
            let channel = stream_channel(handle, stream);
            let Some(head) = raw else { continue };
            // One bounded retry per stream. Leave escape-heavy data alone
            // if the measured wire length exceeds our estimate.
            let cap =
                (head as usize).saturating_sub((excess + 8) * channel.encoding().unit_bytes());
            if cap == 0 {
                continue;
            }
            let preview = preview_head_and_tail(channel, cap, self.failed, self.strip);
            if !safe_head_trim(old, &preview.head) || preview.head_next_offset >= head {
                continue;
            }
            let mut next = self.offsets;
            if stream == "stdout" {
                next.0 = Some(preview.head_next_offset);
            } else {
                next.1 = Some(preview.head_next_offset);
            }
            let hint = build_fit_read_hint(
                handle,
                self.log,
                self.unread,
                next,
                self.page_budget,
                self.strip,
            )?;
            let trim = HeadTrim {
                stream,
                head: preview.head,
                hint,
            };
            let (candidate, excess) = measure(&text, Some(trim));
            if excess == 0 {
                return Some((candidate, next));
            }
        }
        None
    }
}

pub(super) fn attach(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    outcome: &mut ExecOutcome,
    overlap: &PreviewOverlap,
    gaps: &StreamPair<Range<u64>>,
    offsets: &mut HeadOffsets,
    unread: &[&str],
) -> StreamPair<GapDiagnostic> {
    let mut diagnostics = StreamPair::default();
    let mut streams = scan_gaps(handle, gaps);
    if ctx.fg_opts.batch_deadline.is_some() && !outcome.is_clean_success() {
        for (stream, marks) in &mut streams {
            if let Some(error) = marks.diagnostic.take() {
                diagnostics.set(stream, error);
            }
        }
    }
    let Some(log) = outcome
        .log_id
        .as_deref()
        .filter(|_| outcome.read_hint.is_some())
        .and_then(|id| ctx.registry.get_log(id))
    else {
        return diagnostics;
    };
    let nav = Navigation {
        handle,
        log: &log,
        streams,
        unread,
        heads: [&outcome.stdout, &outcome.stderr],
        offsets: *offsets,
        strip: ctx.req.options.effective_strip_ansi(),
        failed: !outcome.is_clean_success(),
        page_budget: ctx.compact_screen_budget(),
    };
    let budget = nav.page_budget.filter(|_| ctx.req.compact != Some(false));
    let wire = ctx.fg_opts.wire_budget;
    let limit = budget.or_else(|| wire.map(|w| w.max_wire_bytes));
    if let Some((candidate, next)) = nav.fit(limit, |text, trim| {
        let mut trial = outcome.clone();
        trial.omitted = Some(text.to_owned());
        if let Some(trim) = trim {
            set_stream_text(&mut trial, trim.stream, trim.head);
            trial.read_hint = Some(trim.hint);
        }
        let include_overlap = ctx.req.compact != Some(false) || ctx.fg_opts.defer_screen_log;
        let value = outcome_measure_value(&trial, include_overlap.then_some(overlap));
        let screen_excess =
            budget.map_or(0, |cap| compact_wire_len(&value, false).saturating_sub(cap));
        let wire_excess = wire.map_or(0, |w| {
            let excess = w
                .measured_bytes(&value, false)
                .saturating_sub(w.max_wire_bytes);
            excess.div_ceil(1 + usize::from(w.include_structured))
        });
        (trial, screen_excess.max(wire_excess))
    }) {
        *outcome = candidate;
        *offsets = next;
    }
    diagnostics
}

/// Recompute optional navigation for a refitted batch item using its final head/tail gaps.
pub(in crate::session) fn attach_batch_navigation(
    ctx: &BatchRefitContext<'_>,
    log: &Arc<RetainedLogRecord>,
    item: &mut Value,
    rendered: &HeadTailRender,
    item_budget: usize,
) {
    if item_budget < 1024
        || !ctx.reachable_log_read
        || !item["read_hint"].is_string()
        || rendered.gaps.is_empty()
    {
        return;
    }
    let streams = if ctx.failed {
        let gaps = &rendered.gaps;
        let errors = ctx.diagnostics;
        [
            ("stderr", &gaps.stderr, &errors.stderr),
            ("stdout", &gaps.stdout, &errors.stdout),
        ]
        .into_iter()
        .filter_map(|(stream, gap, error)| {
            let gap = gap.as_ref()?;
            // A smaller head can hide an earlier cause. Stop at a known error still
            // inside the gap, but let a real error outrank a failed test summary.
            let cached = error.as_ref().filter(|e| {
                !e.is_test_summary
                    && gap.start <= e.bytes.start as u64
                    && e.bytes.end as u64 <= gap.end
            });
            let end = cached.map_or(gap.end, |e| e.bytes.start as u64);
            let found = scan(stream_channel(ctx.handle, stream), &(gap.start..end))
                .and_then(|marks| marks.diagnostic)
                .filter(|e| !e.is_test_summary || cached.is_none());
            let error = found.as_ref().or(cached)?;
            let marks = Landmarks {
                errors: vec![row(error.line, error.bytes.start, &error.text)],
                ..Default::default()
            };
            Some((stream, marks))
        })
        .collect()
    } else {
        scan_gaps(ctx.handle, &rendered.gaps)
    };
    let nav = Navigation {
        handle: ctx.handle,
        log,
        streams,
        unread: &rendered.gap_unread_streams,
        heads: [
            item["stdout"].as_str().unwrap_or_default(),
            item["stderr"].as_str().unwrap_or_default(),
        ],
        offsets: rendered.head_next_offsets,
        strip: ctx.strip_ansi,
        failed: ctx.failed,
        page_budget: ctx.fit_screen_budget,
    };
    if let Some((candidate, _)) = nav.fit(Some(item_budget), |text, trim| {
        let mut trial = item.clone();
        trial["omitted"] = Value::String(text.to_owned());
        if let Some(trim) = trim {
            trial[trim.stream] = Value::String(trim.head);
            trial["read_hint"] = Value::String(trim.hint);
        }
        let len = compact_wire_len(&trial, false);
        (trial, len.saturating_sub(item_budget))
    }) {
        *item = candidate;
    }
}

#[cfg(test)]
#[path = "navigation_tests.rs"]
mod tests;
