//! Regex prefilter and complete-block scanning for bounded lines.

use super::{LineScanCtx, decode_gb18030_into};
use crate::output::ansi::{AnsiState, strip_ansi_block_line_aligned};
use crate::output::encoding::StreamEncoding;
use crate::output::line_scan::strip_line_ending;
use crate::output::log_lines_fast::push_tail_context_lines;
use crate::output::terminal_line::has_terminal_cursor_control;
use crate::output::window_read::ansi_state_at_with_fallback_encoding;
use crate::shared::limits::MAX_REGEX_LINE;
use regex::{Regex, RegexBuilder};

const OVERLONG_STEP_BYTES: usize = MAX_REGEX_LINE / 2;

pub(super) struct BlockPrefilter {
    ml_re: Regex,
    crlf_re: Option<Regex>,
    has_dollar: bool,
}

/// Returns `true` if `pat` contains an inline flag group (e.g. `(?-m)`, `(?i-m)`, `(?m)`)
/// that explicitly mentions `m` or disables any flag via `-`, which could override `.multi_line(true)`.
fn has_inline_multiline_or_negated_flag(pat: &str) -> bool {
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'(' && bytes[i + 1] == b'?' {
            let mut j = i + 2;
            while j < bytes.len() {
                match bytes[j] {
                    b':' | b')' => break,
                    b'm' | b'-' => return true,
                    b'i' | b's' | b'U' | b'u' | b'x' | b'R' => j += 1,
                    _ => break,
                }
            }
        }
        i += 1;
    }
    false
}

impl BlockPrefilter {
    pub fn from_regex(re: &Regex) -> Option<Self> {
        let pat = re.as_str();
        if pat.contains(r"\A")
            || pat.contains(r"\z")
            || pat.contains(r"\Z")
            || has_inline_multiline_or_negated_flag(pat)
        {
            return None;
        }
        let ml_re = RegexBuilder::new(pat).multi_line(true).build().ok()?;
        let has_dollar = pat.contains('$');
        let crlf_re = if has_dollar && !pat.contains('.') {
            RegexBuilder::new(pat)
                .multi_line(true)
                .crlf(true)
                .build()
                .ok()
        } else {
            None
        };
        Some(Self {
            ml_re,
            crlf_re,
            has_dollar,
        })
    }

    pub fn pick_for_bytes(&self, bytes: &[u8]) -> Option<&Regex> {
        if !self.has_dollar || memchr::memchr(b'\r', bytes).is_none() {
            Some(&self.ml_re)
        } else {
            self.crlf_re.as_ref()
        }
    }
}

/// Sound O(len / 8192) step check proving no `\n`-delimited line in `bytes` exceeds `MAX_REGEX_LINE`.
/// Any span > `2 * OVERLONG_STEP_BYTES` without `\n` must completely cover at least one aligned window.
fn no_overlong_lines(bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + OVERLONG_STEP_BYTES <= bytes.len() {
        if memchr::memchr(b'\n', &bytes[pos..pos + OVERLONG_STEP_BYTES]).is_none() {
            return false;
        }
        pos += OVERLONG_STEP_BYTES;
    }
    true
}

impl LineScanCtx<'_> {
    /// Block-level SIMD regex fast path over complete LF-terminated bytes.
    pub(super) fn try_scan_block_fast(
        &mut self,
        complete: &[u8],
        block_base: u64,
        re: &Regex,
        pf: &BlockPrefilter,
    ) -> Option<(usize, bool)> {
        let complete_len = complete.len();
        let block_end = block_base + complete_len as u64;
        if !no_overlong_lines(complete) {
            return None;
        }
        let ansi_free = !self.selection.params.strip_ansi
            || self.first_ansi_offset.is_none_or(|off| block_end <= off);

        match self.selection.encoding {
            StreamEncoding::Auto => {
                let block_str = std::str::from_utf8(complete).ok()?;
                if self.selection.params.strip_ansi && has_terminal_cursor_control(block_str) {
                    return None;
                }
                if ansi_free {
                    let prefilter = pf.pick_for_bytes(complete)?;
                    return self.scan_utf8_block(complete, None, block_base, re, prefilter);
                }
                if !self.ensure_normal_ansi_at(block_base)
                    || !strip_ansi_block_line_aligned(block_str, &mut self.ansi_block_buf)
                {
                    return None;
                }
                let stripped = std::mem::take(&mut self.ansi_block_buf);
                let res = pf.pick_for_bytes(stripped.as_bytes()).and_then(|pf_re| {
                    self.scan_utf8_block(complete, Some(stripped.as_str()), block_base, re, pf_re)
                });
                self.ansi_block_buf = stripped;
                res
            }
            StreamEncoding::Gb18030 => {
                if !ansi_free && !self.ensure_normal_ansi_at(block_base) {
                    return None;
                }
                decode_gb18030_into(complete, &mut self.gb_block_decoded);
                if self.selection.params.strip_ansi
                    && has_terminal_cursor_control(&self.gb_block_decoded)
                {
                    return None;
                }
                let search_text = if ansi_free {
                    self.gb_block_decoded.as_str()
                } else {
                    if !strip_ansi_block_line_aligned(
                        &self.gb_block_decoded,
                        &mut self.ansi_block_buf,
                    ) {
                        return None;
                    }
                    self.ansi_block_buf.as_str()
                };
                let prefilter = pf.pick_for_bytes(search_text.as_bytes())?;
                if prefilter.is_match(search_text) {
                    return None;
                }
                push_tail_context_lines(
                    &mut self.selection.preceding,
                    complete,
                    block_base,
                    0,
                    complete_len,
                    !ansi_free,
                );
                self.finish_block_ansi(block_end);
                Some((complete_len, false))
            }
            StreamEncoding::Utf16Le | StreamEncoding::Utf16Be => None,
        }
    }

    fn finish_block_ansi(&mut self, offset: u64) {
        if self.selection.params.strip_ansi {
            self.ansi_state = AnsiState::default();
            self.ansi_offset = Some(offset);
        }
    }

    fn ensure_normal_ansi_at(&mut self, block_base: u64) -> bool {
        if self.ansi_offset != Some(block_base) {
            self.ansi_state = ansi_state_at_with_fallback_encoding(
                self.channel,
                block_base,
                self.selection.fallback,
                self.selection.encoding,
            );
            self.ansi_offset = Some(block_base);
        }
        self.ansi_state.is_normal()
    }

    fn flush_block_gap(
        &mut self,
        complete: &[u8],
        block_base: u64,
        emitted: &mut usize,
        until: usize,
        strip_ansi: bool,
    ) -> bool {
        while self.selection.trailing > 0 && *emitted < until {
            let t_end = memchr::memchr(b'\n', &complete[*emitted..until])
                .map_or(until, |r| *emitted + r + 1);
            let stopped = self.push(
                &complete[*emitted..t_end],
                block_base + *emitted as u64,
                block_base + t_end as u64,
                false,
                strip_ansi,
                AnsiState::default(),
            );
            *emitted = t_end;
            if stopped {
                self.finish_block_ansi(block_base + *emitted as u64);
                return true;
            }
        }
        push_tail_context_lines(
            &mut self.selection.preceding,
            complete,
            block_base,
            *emitted,
            until,
            strip_ansi,
        );
        false
    }

    fn scan_utf8_block(
        &mut self,
        complete: &[u8],
        stripped: Option<&str>,
        block_base: u64,
        re: &Regex,
        prefilter: &Regex,
    ) -> Option<(usize, bool)> {
        let complete_len = complete.len();
        let strip_ansi = stripped.is_some();
        let search_str = match stripped {
            Some(s) => s,
            None => std::str::from_utf8(complete).ok()?,
        };
        let search_bytes = search_str.as_bytes();
        let search_len = search_bytes.len();
        let (mut search_pos, mut mapped_s, mut mapped_r, mut emitted) = (0, 0, 0, 0);

        while search_pos < search_len
            && let Some(m) = prefilter.find_at(search_str, search_pos)
        {
            if m.start() >= search_len {
                break;
            }
            let s_start = memchr::memrchr(b'\n', &search_bytes[..m.start()]).map_or(0, |i| i + 1);
            let s_end = memchr::memchr(b'\n', &search_bytes[m.start()..])
                .map_or(search_len, |r| m.start() + r + 1);
            search_pos = s_end;
            if !re.is_match(strip_line_ending(&search_str[s_start..s_end])) {
                continue;
            }
            let (l_rel_start, l_rel_end) = if strip_ansi {
                let skip = memchr::memchr_iter(b'\n', &search_bytes[mapped_s..s_start]).count();
                if skip > 0 {
                    mapped_r +=
                        memchr::memchr_iter(b'\n', &complete[mapped_r..]).nth(skip - 1)? + 1;
                }
                let r_end = memchr::memchr(b'\n', &complete[mapped_r..])
                    .map_or(complete_len, |r| mapped_r + r + 1);
                let pair = (mapped_r, r_end);
                (mapped_s, mapped_r) = (s_end, r_end);
                pair
            } else {
                (s_start, s_end)
            };

            if self.flush_block_gap(complete, block_base, &mut emitted, l_rel_start, strip_ansi) {
                return Some((emitted, true));
            }
            let stopped = self.push(
                &complete[l_rel_start..l_rel_end],
                block_base + l_rel_start as u64,
                block_base + l_rel_end as u64,
                true,
                strip_ansi,
                AnsiState::default(),
            );
            emitted = l_rel_end;
            if stopped {
                self.finish_block_ansi(block_base + emitted as u64);
                return Some((emitted, true));
            }
        }
        if self.flush_block_gap(complete, block_base, &mut emitted, complete_len, strip_ansi) {
            return Some((emitted, true));
        }
        self.finish_block_ansi(block_base + complete_len as u64);
        Some((complete_len, false))
    }
}
