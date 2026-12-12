//! Built-in `ready.abort_on_error` RE2 matcher and unified abort scanner
//! combining caller-supplied `abort_on_text` literals with built-in error-line detection.

use super::scanner::{LiteralStreamState, PageCfg, RegexLineState, offset_starts_line};
use super::{LiteralFinder, TextMatch};
use crate::output::{OutputChannel, RawReader, StreamEncoding, newline_forward};
use crate::shared::limits::{MAX_REGEX_LINE, OUTPUT_CAP_BYTES};
use regex::Regex;
use std::sync::OnceLock;

/// Wait reason emitted when a caller-supplied `ready.abort_on_text` literal matches.
pub(crate) const REASON_ABORTED_ON_TEXT: &str = "aborted_on_text";
/// Wait reason emitted when the built-in `ready.abort_on_error` matcher triggers.
pub(crate) const REASON_ABORTED_ON_ERROR: &str = "aborted_on_error";

const ERROR_ABORT_PATTERN: &str = concat!(
    r"(?:",
    // Rust compiler errors, panics, cargo test & nextest failures
    r"^\s*error(?:\[E\d{4}\])?:\s+\S|",
    r"^thread '[^']+' panicked at\b|",
    r"^panicked at\b|",
    r"^test\s+\S+\s+\.\.\.\s+FAILED$|",
    r"^test result:\s*FAILED\.|",
    r"^\s*FAIL\s+\[|",
    // Go test & runtime panics
    r"^---\s+FAIL:\s+\S|",
    r"^\s*FAIL\s+\S+\s+\[|",
    r"^panic:\s+\S|",
    // Jest / Vitest / pytest failure headers
    r"^FAIL\s+\S|",
    r"^\s*FAILED\s+\S|",
    // Python tracebacks & uncaught typed exceptions (e.g. `TypeError: ...`, `Error: ...`)
    r"^Traceback \(most recent call last\):|",
    r"^(?:[A-Za-z_][A-Za-z0-9_.]*)?(?:Error|Exception):\s+\S|",
    // TypeScript / GCC / Clang / MSVC file-positioned diagnostics
    r":\s+(?:fatal\s+)?error(?:\s+[A-Z]+\d+)?:\s+\S|",
    r"\s+-\s+error\s+TS\d+:\s+\S|",
    // Fatal / npm / pnpm / unhandled rejections
    r"^(?:FATAL|CRITICAL|PANIC)(?:\s|:)|",
    r"^fatal:\s+\S|",
    r"^npm (?:ERR!|error)\s|",
    r"^ERR_PNPM_|",
    r"^UnhandledPromiseRejection\b|",
    r"^Unhandled rejection\b",
    r")",
);

/// Compiled singleton RE2 regex for `ready.abort_on_error`.
pub(crate) fn error_abort_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(ERROR_ABORT_PATTERN).expect("built-in error abort regex must compile")
    })
}

/// Matched abort signal paired with its canonical `wait_reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AbortHit {
    pub(crate) reason: &'static str,
    pub(crate) matched: TextMatch,
}

fn first_abort(literal: Option<TextMatch>, error: Option<TextMatch>) -> Option<AbortHit> {
    match (literal, error) {
        (Some(text), err)
            if err
                .as_ref()
                .is_none_or(|e| text.next_offset <= e.next_offset) =>
        {
            Some(AbortHit {
                reason: REASON_ABORTED_ON_TEXT,
                matched: text,
            })
        }
        (_, Some(matched)) => Some(AbortHit {
            reason: REASON_ABORTED_ON_ERROR,
            matched,
        }),
        _ => None,
    }
}

/// Active abort matchers for a readiness/abort wait loop.
#[derive(Clone, Copy)]
pub(crate) struct AbortQuery<'a> {
    pub(crate) literals: Option<&'a LiteralFinder>,
    pub(crate) error_regex: Option<&'static Regex>,
}

impl AbortQuery<'_> {
    pub(crate) fn is_active(&self) -> bool {
        self.literals.is_some() || self.error_regex.is_some()
    }
}

/// Per-stream abort state running optional literal and/or error-line regex engines.
pub(crate) struct AbortEngine<'a> {
    literal: Option<LiteralStreamState<'a>>,
    error: Option<RegexLineState<'a>>,
}

impl<'a> AbortEngine<'a> {
    pub(crate) fn new(
        stream: &'static str,
        channel: &'a OutputChannel,
        start: u64,
        query: &AbortQuery<'_>,
    ) -> Option<Self> {
        if !query.is_active() {
            return None;
        }
        let literal = query
            .literals
            .map(|af| LiteralStreamState::new(stream, channel, start, af.max_utf16()));
        let error = query
            .error_regex
            .map(|_| RegexLineState::new(stream, channel, start));
        Some(Self { literal, error })
    }

    pub(crate) fn skipped(&self) -> usize {
        self.error.as_ref().map_or(0, |r| r.skipped)
    }

    pub(crate) fn resume_offset(&self) -> u64 {
        match (&self.literal, &self.error) {
            (Some(l), Some(e)) => l.resume_offset().min(e.resume_offset()),
            (Some(l), None) => l.resume_offset(),
            (None, Some(e)) => e.resume_offset(),
            (None, None) => 0,
        }
    }

    pub(crate) fn scan_page(
        &mut self,
        query: &AbortQuery<'_>,
        cfg: PageCfg,
    ) -> (Option<AbortHit>, bool) {
        let mut lit_hit = None;
        let mut lit_more = false;
        if let (Some(lit_state), Some(af)) = (&mut self.literal, query.literals) {
            (lit_hit, lit_more) = lit_state.scan_page(af, Some(false), cfg);
        }

        if let Some(lm) = lit_hit {
            let error = match (&mut self.error, query.error_regex) {
                (Some(state), Some(re)) => {
                    drain_regex_until(state, re, cfg.with_limit(lm.next_offset))
                }
                _ => None,
            };
            return (first_abort(Some(lm), error), false);
        }

        let mut err_more = false;
        if let (Some(err_state), Some(re)) = (&mut self.error, query.error_regex) {
            let (err_hit, more) = err_state.scan_page(re, cfg);
            err_more = more;
            if let Some(em) = err_hit {
                let literal = match (&mut self.literal, query.literals) {
                    (Some(state), Some(af)) => {
                        state.drain_buffered(af, cfg.with_limit(em.next_offset))
                    }
                    _ => None,
                };
                return (first_abort(literal, Some(em)), false);
            }
        }

        (None, lit_more || err_more)
    }

    pub(crate) fn drain_before_ready(
        &mut self,
        query: &AbortQuery<'_>,
        cfg: PageCfg,
        ready_match: &TextMatch,
    ) -> Option<AbortHit> {
        let lit_cfg = cfg.with_limit(ready_match.next_offset);
        let lit_hit = match (&mut self.literal, query.literals) {
            (Some(lit_state), Some(af)) => lit_state
                .drain_buffered(af, lit_cfg)
                .filter(|lm| lm.next_offset <= ready_match.next_offset),
            _ => None,
        };
        let err_hit = match (&mut self.error, query.error_regex) {
            (Some(err_state), Some(re)) => {
                let upper_bound = lit_hit
                    .as_ref()
                    .map_or(ready_match.next_offset, |lm| lm.next_offset);
                let (err_limit, sealed) = if ready_match.text.ends_with('\n')
                    || offset_starts_line(err_state.channel, upper_bound)
                {
                    (upper_bound, true)
                } else {
                    find_containing_line_end(err_state.channel, upper_bound, cfg.limit)
                };
                let err_cfg = cfg.with_limit(err_limit);
                drain_regex_until(err_state, re, err_cfg).or_else(|| {
                    (!sealed)
                        .then(|| check_partial_line(err_state, re, err_cfg))
                        .flatten()
                })
            }
            _ => None,
        };

        first_abort(lit_hit, err_hit)
    }

    pub(crate) fn drain_buffered(
        &mut self,
        query: &AbortQuery<'_>,
        cfg: PageCfg,
    ) -> Option<AbortHit> {
        let lit_hit = match (&mut self.literal, query.literals) {
            (Some(lit_state), Some(af)) => lit_state.drain_buffered(af, cfg),
            _ => None,
        };
        let err_cfg = lit_hit
            .as_ref()
            .map_or(cfg, |lm| cfg.with_limit(lm.next_offset));
        let err_hit = match (&mut self.error, query.error_regex) {
            (Some(err_state), Some(re)) => drain_regex_until(err_state, re, err_cfg),
            _ => None,
        };

        first_abort(lit_hit, err_hit)
    }
}

fn find_containing_line_end(
    channel: &OutputChannel,
    offset: u64,
    limit: Option<u64>,
) -> (u64, bool) {
    let wide = channel.encoding() == StreamEncoding::Utf16Le;
    let unit = if wide { 2u64 } else { 1u64 };
    let mut reader = RawReader::new(channel);
    let readable = limit.map_or(reader.readable(), |cap| cap.min(reader.readable()));
    if offset >= readable {
        return (readable, false);
    }
    let max_scan = 4 * MAX_REGEX_LINE as u64 + 8;
    let scan_end = readable.min(offset.saturating_add(max_scan));
    let mut cur = if wide { offset - (offset % 2) } else { offset };
    let mut buf = Vec::new();
    while cur < scan_end {
        let mut want = (scan_end - cur).min(OUTPUT_CAP_BYTES as u64) as usize;
        if wide {
            want -= want % 2;
            if want < 2 {
                break;
            }
        }
        reader.read_into(cur, want, &mut buf);
        let read_len = if wide {
            buf.len() - (buf.len() % 2)
        } else {
            buf.len()
        };
        if read_len == 0 {
            break;
        }
        if let Some(idx) = newline_forward(&buf[..read_len], 0, wide) {
            return ((cur + idx as u64 + unit).min(scan_end), true);
        }
        cur += read_len as u64;
    }
    (scan_end, false)
}

fn check_partial_line(
    state: &mut RegexLineState<'_>,
    re: &Regex,
    cfg: PageCfg,
) -> Option<TextMatch> {
    if state.skipping || state.line_raw_len == 0 {
        return None;
    }
    let raw = state.line_buf.clone();
    let trunc = state.cursor < state.channel.total_bytes();
    state.eval_line(&raw, (state.line_start, state.cursor, trunc), re, cfg)
}

fn drain_regex_until(
    state: &mut RegexLineState<'_>,
    re: &Regex,
    cfg: PageCfg,
) -> Option<TextMatch> {
    loop {
        let (hit, more) = state.scan_page(re, cfg);
        if hit.is_some() {
            return hit;
        }
        if !more {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::error_abort_regex;

    #[test]
    fn error_abort_regex_catches_common_failures_and_skips_green_summaries() {
        let re = error_abort_regex();
        for positive in [
            "error[E0308]: mismatched types",
            "error: could not compile `demo`",
            "thread 'main' panicked at src/main.rs:12:5:",
            "test jobs::tests::boom ... FAILED",
            "test result: FAILED. 10 passed; 1 failed;",
            "        FAIL [   0.015s] agyrs-shell::bin test_x",
            "--- FAIL: TestServer (0.02s)",
            "panic: runtime error: index out of range",
            "FAIL src/app.test.ts",
            "FAILED tests/test_api.py::test_login",
            "Traceback (most recent call last):",
            "TypeError: Cannot read properties of undefined",
            "Error: listen EADDRINUSE: address already in use",
            "src/index.ts(12,5): error TS2322: Type 'number' is not assignable",
            "src/index.ts:12:5 - error TS2322: Type 'number' is not assignable",
            "main.c:42:9: error: expected ';'",
            "main.cpp(42): fatal error C1083: Cannot open include file",
            "FATAL: database connection refused",
            "npm ERR! code ELIFECYCLE",
            "ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL",
        ] {
            assert!(re.is_match(positive), "expected match for: {positive}");
        }

        for negative in [
            "Found 0 errors. Watching for file changes.",
            "test result: ok. 734 passed; 0 failed; 0 ignored",
            "test jobs::read::tests::error_handling_works ... ok",
            "{\"error_code\": null, \"errors\": 0}",
            "Compiling error-chain v0.12.4",
            "warning: unused variable: error",
            "0 Error(s), 0 Warning(s)",
            "INFO listening on http://127.0.0.1:3000",
        ] {
            assert!(
                !re.is_match(negative),
                "unexpected false positive for: {negative}"
            );
        }
    }
}
