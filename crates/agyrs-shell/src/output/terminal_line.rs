//! Two-tier single-line terminal horizontal cursor overwrite restoration for `strip_ansi: true`.
//!
//! - Tier 1 (fast path): plain text without escapes/cursor controls returns `Cow::Borrowed` with
//!   zero allocations; pure SGR/OSC colored lines without horizontal cursor controls delegate to
//!   streaming ANSI stripping; pure bare-`\r` progress frames collapse cleanly via `collapse_bare_cr`.
//! - Tier 2 (sparse horizontal cell renderer): lines containing `\x08` (BS) or horizontal CSI
//!   controls (`CSI K` erase-in-line, `CSI G` cursor horizontal absolute, `CSI D` cursor left,
//!   `CSI C` cursor right) are rendered through a bounded cell buffer alongside `\r` and SGR/OSC
//!   stripping so progress bars and spinners collapse to their final visible text.
//!
//! Raw `OutputChannel` buffers are never mutated, so `strip_ansi: false` remains strictly lossless.

use crate::output::ansi::{
    AnsiMode, AnsiState, find_ansi_introducer, has_ansi_introducer, scan_osc, strip_ansi_streaming,
};
use crate::output::sanitize::{collapse_bare_cr, has_bare_cr};
use crate::shared::limits::MAX_REGEX_LINE;
use std::borrow::Cow;

/// Bound synthetic padding independently from columns filled by real text.
const MAX_TERMINAL_LINE_COLS: usize = 16_384;
/// Keep one excess cell so a jump followed by real text can trigger the regex length warning.
const MAX_RENDERED_CELLS: usize = MAX_REGEX_LINE + 1;

/// Returns `true` when `text` contains any bare `\r`, backspace (`\x08`), or horizontal CSI
/// cursor/erase sequence (`K`, `G`, `D`, `C`).
pub fn has_terminal_cursor_control(text: &str) -> bool {
    has_bare_cr(text) || has_bs_or_horizontal_csi(text)
}

fn has_bs_or_horizontal_csi(text: &str) -> bool {
    let bytes = text.as_bytes();
    if memchr::memchr(0x08, bytes).is_some() {
        return true;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = memchr::memchr2(0x1B, 0xC2, &bytes[i..]) else {
            return false;
        };
        let idx = i + rel;
        let is_csi = (bytes[idx] == 0x1B && bytes.get(idx + 1) == Some(&b'['))
            || (bytes[idx] == 0xC2 && bytes.get(idx + 1) == Some(&0x9B));
        let Some(mut j) = is_csi.then_some(idx + 2) else {
            i = idx + 1;
            continue;
        };
        while j < bytes.len() && (b' '..=b'?').contains(&bytes[j]) {
            j += 1;
        }
        if let Some(&final_b) = bytes.get(j) {
            if matches!(final_b, b'K' | b'G' | b'D' | b'C') {
                return true;
            }
            i = if matches!(final_b, 0x1B | 0xC2) {
                j
            } else {
                j + 1
            };
        } else {
            return false;
        }
    }
    false
}

/// Renders a standalone string with `strip_ansi: true` and horizontal cursor overwrite restoration.
pub fn render_terminal_line(input: &str) -> Cow<'_, str> {
    let mut state = AnsiState::default();
    render_terminal_line_streaming(input, &mut state)
}

/// Streaming ANSI strip + horizontal cursor overwrite restoration across chunk boundaries.
///
/// Updates `state` consistently with `strip_ansi_streaming` while rendering each `\n`-delimited
/// line through the fastest applicable tier.
pub fn render_terminal_line_streaming<'a>(input: &'a str, state: &mut AnsiState) -> Cow<'a, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    let has_ansi = !state.is_normal() || has_ansi_introducer(input);
    let has_cr = has_bare_cr(input);
    let has_cursor_ops = has_bs_or_horizontal_csi(input);

    // Tier 1a: zero-allocation fast path for plain text (LF or CRLF).
    if !has_ansi && !has_cr && !has_cursor_ops {
        return Cow::Borrowed(input);
    }
    // Tier 1b: pure ANSI (e.g. SGR colors / OSC hyperlinks) with no horizontal cursor control.
    if !has_cr && !has_cursor_ops {
        return Cow::Owned(strip_ansi_streaming(input, state));
    }
    // Tier 1c: pure bare-CR progress frames without BS or horizontal CSI ops.
    if !has_cursor_ops {
        let stripped = if has_ansi {
            Cow::Owned(strip_ansi_streaming(input, state))
        } else {
            Cow::Borrowed(input)
        };
        return match collapse_bare_cr(&stripped) {
            Cow::Borrowed(_) => stripped,
            Cow::Owned(collapsed) => Cow::Owned(collapsed),
        };
    }

    // Tier 2: line-scoped horizontal cursor renderer with streaming ANSI state tracking.
    let mut out = String::with_capacity(input.len());
    let mut start = 0usize;
    let bytes = input.as_bytes();
    while start < bytes.len() {
        let (line_end, eol) = match memchr::memchr(b'\n', &bytes[start..]) {
            Some(rel_nl) => {
                let nl = start + rel_nl;
                if nl > start && bytes[nl - 1] == b'\r' {
                    (nl - 1, "\r\n")
                } else {
                    (nl, "\n")
                }
            }
            None => (bytes.len(), ""),
        };
        let line = &input[start..line_end];
        if !has_bs_or_horizontal_csi(line) {
            let line_ansi = !state.is_normal() || has_ansi_introducer(line);
            let stripped = if line_ansi {
                Cow::Owned(strip_ansi_streaming(line, state))
            } else {
                Cow::Borrowed(line)
            };
            if has_bare_cr(&stripped) {
                out.push_str(&collapse_bare_cr(&stripped));
            } else {
                out.push_str(&stripped);
            }
        } else {
            let mut buf = HorizontalLineBuf::new(line.len());
            write_cursor_line(line, state, &mut buf);
            buf.flush_into(&mut out);
        }
        append_line_ending(eol, state, &mut out);
        start = line_end + eol.len();
    }
    Cow::Owned(out)
}

fn append_line_ending(eol: &str, state: &mut AnsiState, out: &mut String) {
    // A newline inside an open OSC advances the parser but belongs to its hidden payload.
    if !eol.is_empty() {
        let in_osc = matches!(state.mode, AnsiMode::Osc | AnsiMode::OscEscape);
        if !state.is_normal() {
            let _ = strip_ansi_streaming(eol, state);
        }
        if !in_osc {
            out.push_str(eol);
        }
    }
}

fn parse_first_csi_param(params: &[u8]) -> Option<usize> {
    if params.is_empty() {
        return None;
    }
    let mut value = 0usize;
    let mut saw_digit = false;
    for &b in params {
        if b.is_ascii_digit() {
            saw_digit = true;
            value = value.saturating_mul(10).saturating_add((b - b'0') as usize);
        } else if b == b';' {
            break;
        } else {
            // Private prefix (`?`, `>`, etc.) or intermediate byte: ignore as cursor op.
            return None;
        }
    }
    saw_digit.then_some(value)
}

fn is_plain_csi_params(params: &[u8]) -> bool {
    params.iter().all(|&b| b.is_ascii_digit() || b == b';')
}

struct HorizontalLineBuf {
    cells: Vec<char>,
    cursor: usize,
    padding_left: usize,
    frame_units: usize,
    frame_overflow: bool,
    saw_cr: bool,
}

impl HorizontalLineBuf {
    fn new(cap: usize) -> Self {
        Self {
            cells: Vec::with_capacity(cap.min(256)),
            cursor: 0,
            padding_left: MAX_TERMINAL_LINE_COLS,
            frame_units: 0,
            frame_overflow: false,
            saw_cr: false,
        }
    }

    fn write_char(&mut self, ch: char) {
        self.frame_units += ch.len_utf16();
        self.frame_overflow |= self.frame_units > MAX_REGEX_LINE;
        if self.cursor >= MAX_RENDERED_CELLS {
            return;
        }
        if self.cursor > self.cells.len() {
            self.padding_left = self
                .padding_left
                .saturating_sub(self.cursor - self.cells.len());
            self.cells.resize(self.cursor, ' ');
        }
        if self.cursor == self.cells.len() {
            self.cells.push(ch);
        } else {
            self.cells[self.cursor] = ch;
        }
        self.cursor += 1;
    }

    fn write_str(&mut self, text: &str) {
        for ch in text.chars() {
            match ch {
                '\r' => {
                    self.saw_cr = true;
                    self.frame_units = 0;
                    self.cursor = 0;
                }
                '\x08' => self.cursor = self.cursor.saturating_sub(1),
                other => self.write_char(other),
            }
        }
    }

    fn apply_csi(&mut self, params: &[u8], final_b: u8) {
        if !is_plain_csi_params(params) {
            return;
        }
        match final_b {
            b'K' => {
                let mode = parse_first_csi_param(params).unwrap_or(0);
                match mode {
                    0 => {
                        if self.cursor < self.cells.len() {
                            self.cells.truncate(self.cursor);
                        }
                    }
                    1 => {
                        let end = self.cursor.saturating_add(1).min(self.cells.len());
                        for cell in &mut self.cells[..end] {
                            *cell = ' ';
                        }
                    }
                    2 => {
                        self.cells.clear();
                        self.padding_left = MAX_TERMINAL_LINE_COLS;
                    }
                    _ => {}
                }
            }
            b'G' => {
                let col_1 = parse_first_csi_param(params).unwrap_or(1).max(1);
                self.cursor = col_1
                    .saturating_sub(1)
                    .min(MAX_TERMINAL_LINE_COLS)
                    .min(self.cells.len() + self.padding_left);
            }
            b'D' => {
                let n = parse_first_csi_param(params).unwrap_or(1).max(1);
                self.cursor = self.cursor.saturating_sub(n);
            }
            b'C' => {
                let n = parse_first_csi_param(params).unwrap_or(1).max(1);
                // A relative right move must never jump back into a long written prefix.
                let limit = (self.cells.len() + self.padding_left).min(MAX_REGEX_LINE);
                self.cursor = self.cursor.saturating_add(n).min(limit.max(self.cursor));
            }
            _ => {}
        }
    }

    fn flush_into(self, out: &mut String) {
        for ch in self.cells {
            out.push(ch);
        }
    }
}

fn write_cursor_line(line: &str, state: &mut AnsiState, buf: &mut HorizontalLineBuf) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut mode = state.mode;
    let mut i = 0usize;
    let mut csi_params: Vec<u8> = Vec::new();

    while i < len {
        match mode {
            AnsiMode::Normal => {
                let Some((start, next, next_mode)) = find_ansi_introducer(bytes, i) else {
                    buf.write_str(&line[i..]);
                    break;
                };
                buf.write_str(&line[i..start]);
                if next_mode == AnsiMode::Csi {
                    csi_params.clear();
                }
                mode = next_mode;
                i = next;
            }
            AnsiMode::Osc | AnsiMode::OscEscape => {
                (i, mode) = scan_osc(bytes, i, mode);
            }
            AnsiMode::Escape => {
                let b = bytes[i];
                if b == b'[' {
                    mode = AnsiMode::Csi;
                    csi_params.clear();
                    i += 1;
                } else if b == b']' {
                    mode = AnsiMode::Osc;
                    i += 1;
                } else if (b'0'..=b'~').contains(&b) {
                    mode = AnsiMode::Normal;
                    i += 1;
                } else if (b' '..=b'?').contains(&b) || b == 0x1B {
                    i += 1;
                } else {
                    mode = AnsiMode::Normal;
                }
            }
            AnsiMode::Csi => {
                let b = bytes[i];
                if (b'@'..=b'~').contains(&b) {
                    buf.apply_csi(&csi_params, b);
                    csi_params.clear();
                    mode = AnsiMode::Normal;
                    i += 1;
                } else if (b' '..=b'?').contains(&b) {
                    if csi_params.len() < 32 {
                        csi_params.push(b);
                    }
                    i += 1;
                } else if b == 0x1B {
                    csi_params.clear();
                    mode = AnsiMode::Escape;
                    i += 1;
                } else {
                    csi_params.clear();
                    mode = AnsiMode::Normal;
                }
            }
        }
    }

    state.mode = mode;
}

/// Incremental equivalent of the two rendering tiers for a single long progress line.
/// Each non-final block ends at a CR, so CSI parameters and encoded characters stay intact.
pub(super) struct ProgressRenderer {
    pub(super) ansi: AnsiState,
    cells: HorizontalLineBuf,
    horizontal: bool,
    frame: String,
    pending: String,
    ending: &'static str,
}

impl ProgressRenderer {
    pub(super) fn new(ansi: AnsiState) -> Self {
        Self {
            ansi,
            cells: HorizontalLineBuf::new(0),
            horizontal: false,
            frame: String::new(),
            pending: String::new(),
            ending: "",
        }
    }

    pub(super) fn write(&mut self, text: &str) -> bool {
        let body = if let Some(body) = text.strip_suffix("\r\n") {
            self.ending = "\r\n";
            body
        } else if let Some(body) = text.strip_suffix('\n') {
            self.ending = "\n";
            body
        } else {
            text
        };
        self.horizontal |= has_bs_or_horizontal_csi(body);
        if self.horizontal {
            write_cursor_line(body, &mut self.ansi, &mut self.cells);
            return !self.cells.frame_overflow;
        }
        let visible = if self.ansi.is_normal() && !has_ansi_introducer(body) {
            Cow::Borrowed(body)
        } else {
            Cow::Owned(strip_ansi_streaming(body, &mut self.ansi))
        };
        // Later cursor edits can expose a previous frame's cells. Pure CR output
        // instead keeps the last non-blank frame across trailing blank redraws.
        self.cells.write_str(&visible);
        if self.cells.frame_overflow {
            return false;
        }
        for part in visible.split_inclusive('\r') {
            // A block boundary inside an OSC is hidden, so the visible frame can
            // continue in the next block. Bound that frame independently too.
            let complete = part.strip_suffix('\r');
            self.pending.push_str(complete.unwrap_or(part));
            if complete.is_some() {
                self.end_frame();
            }
        }
        true
    }

    fn end_frame(&mut self) {
        if !self.pending.is_empty()
            && (!self.pending.trim().is_empty() || self.frame.trim().is_empty())
        {
            std::mem::swap(&mut self.frame, &mut self.pending);
        }
        self.pending.clear();
    }

    pub(super) fn saw_cr(&self) -> bool {
        self.cells.saw_cr
    }

    pub(super) fn finish(mut self) -> (String, AnsiState) {
        if self.horizontal {
            self.frame.clear();
            self.cells.flush_into(&mut self.frame);
        } else {
            self.end_frame();
        }
        append_line_ending(self.ending, &mut self.ansi, &mut self.frame);
        self.frame.shrink_to_fit();
        (self.frame, self.ansi)
    }
}

/// Compute a UTF-8 char-boundary start offset retaining at most `limit` trailing bytes of `text`.
pub(crate) fn clip_tail_utf8_start(text: &str, limit: usize) -> usize {
    let mut from = text.len().saturating_sub(limit);
    while from < text.len() && !text.is_char_boundary(from) {
        from += 1;
    }
    from
}

/// Compute a UTF-8 char-boundary end offset retaining at most `limit` leading bytes of `text`
/// (always taking at least one character when `text` is non-empty).
pub(crate) fn clip_head_utf8_end(text: &str, limit: usize) -> usize {
    let len = text.len();
    if len <= limit {
        return len;
    }
    let mut to = limit;
    while to > 0 && !text.is_char_boundary(to) {
        to -= 1;
    }
    if to == 0 && len > 0 {
        text.chars().next().map_or(0, char::len_utf8)
    } else {
        to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_path_borrows_plain_text_without_allocating() {
        let plain = "line 1\nline 2\r\n中文\n";
        assert!(matches!(render_terminal_line(plain), Cow::Borrowed(s) if s == plain));
        assert!(!has_terminal_cursor_control(plain));
    }

    #[test]
    fn strips_sgr_and_restores_backspace_csi_k_g_d_c_overwrites() {
        // Pure SGR fast path
        assert_eq!(render_terminal_line("\x1b[32mPASS\x1b[0m\n"), "PASS\n");

        // Backspace overwrite
        assert_eq!(render_terminal_line("abc\x08\x08XY\n"), "aXY\n");

        // CSI D (cursor left)
        assert_eq!(
            render_terminal_line("Loading.....\x1b[5Ddone!\n"),
            "Loadingdone!\n"
        );

        // CSI G (cursor horizontal absolute) + CSI K (erase to EOL)
        assert_eq!(
            render_terminal_line("Step 1 (working...)\x1b[1GStep 2\x1b[K\n"),
            "Step 2\n"
        );

        // CSI 2 K (erase entire line) + \r + SGR progress bar (tqdm / cargo / npm style)
        let progress = "\x1b[36mCompiling\x1b[0m foo 10%\r\x1b[2K\x1b[32mCompiling\x1b[0m foo 100%\r\x1b[2K\x1b[1;32mFinished\x1b[0m dev\n";
        assert_eq!(render_terminal_line(progress), "Finished dev\n");

        // CSI C (cursor forward) pads skipped columns with spaces
        assert_eq!(render_terminal_line("foo\x1b[3Cbar\n"), "foo   bar\n");

        // CSI 1 K (erase start of line through cursor)
        assert_eq!(render_terminal_line("abcdef\x1b[4D\x1b[1K\n"), "   def\n");

        // Multi-byte UTF-8 overwrite preserves character boundaries
        assert_eq!(render_terminal_line("进度中\x08完\n"), "进度完\n");
    }

    #[test]
    fn cursor_jumps_bound_padding_and_do_not_rewind_real_text() {
        let input = "a\x1b[99999999Cz\x1b[99999999CEND\n";
        let rendered = render_terminal_line(input);
        assert!(rendered.ends_with("zEND\n"));
        assert!(rendered.len() <= MAX_TERMINAL_LINE_COLS + "azEND\n".len());
        let prefix = "x".repeat(MAX_TERMINAL_LINE_COLS + 5);
        let input = format!("{prefix}\x1b[2CEND");
        assert_eq!(render_terminal_line(&input), format!("{prefix}  END"));
    }

    #[test]
    fn bounds_adversarial_cursor_jump_and_preserves_streaming_state() {
        let huge = "a\x1b[99999999Cb\n";
        let rendered = render_terminal_line(huge);
        assert!(rendered.len() <= MAX_TERMINAL_LINE_COLS + 4);
        assert!(rendered.starts_with('a'));

        // Cross-chunk ANSI sequence state preservation
        let mut st = AnsiState::default();
        assert_eq!(render_terminal_line_streaming("hi \x1b[3", &mut st), "hi ");
        assert_eq!(st.mode, AnsiMode::Csi);
        assert_eq!(
            render_terminal_line_streaming("1merr\x08\x08OK\x1b[0m\n", &mut st),
            "eOK\n"
        );
        assert_eq!(st.mode, AnsiMode::Normal);

        // Unclosed OSC spanning a newline on a Tier-2 line must not leak the payload newline.
        assert_eq!(
            render_terminal_line("\x1b]0;title\npart2\x07ok\x08!\n"),
            "o!\n"
        );
    }

    #[test]
    fn detects_and_renders_horizontal_csi_after_malformed_csi_introducer() {
        assert!(has_terminal_cursor_control("\x1b[1\x1b[K"));
        assert!(has_terminal_cursor_control("old\x1b[1\x1b[1Gnew\x1b[K\n"));
        assert!(has_terminal_cursor_control("old\x1b[1\u{009B}K\n"));
        assert!(!has_terminal_cursor_control("\x1b[1\x1b[31mred\x1b[0m\n"));
        assert_eq!(render_terminal_line("prefix\x1b[1\x1b[K\n"), "prefix\n");
        assert_eq!(render_terminal_line("old\x1b[1\x1b[1Gnew\x1b[K\n"), "new\n");
        assert_eq!(
            render_terminal_line("old\x1b[1\u{009B}1Gnew\u{009B}K\n"),
            "new\n"
        );
    }
}
