//! Streaming ANSI escape stripping (CSI, OSC, and single-char escapes),
//! visible-to-source byte offset mapping, and bounded prefix state recovery.

use crate::output::encoding::StreamEncoding;

/// Parser state for ANSI escape sequences split across pages or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnsiMode {
    #[default]
    Normal,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnsiState {
    pub mode: AnsiMode,
}

impl AnsiState {
    pub const fn is_normal(self) -> bool {
        matches!(self.mode, AnsiMode::Normal)
    }
}

/// One contiguous visible slice linking byte positions in the decoded source and stripped text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleSpan {
    pub source_start: usize,
    pub visible_start: usize,
    pub len: usize,
}

/// Stripped text paired with exact byte-offset mapping back to its decoded input string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleText {
    pub text: String,
    pub spans: Vec<VisibleSpan>,
    pub source_len: usize,
}

impl VisibleText {
    /// Return the identity mapping when no ANSI stripping occurred.
    pub fn identity(source: &str) -> Self {
        let spans = if source.is_empty() {
            Vec::new()
        } else {
            vec![VisibleSpan {
                source_start: 0,
                visible_start: 0,
                len: source.len(),
            }]
        };
        Self {
            text: source.to_string(),
            spans,
            source_len: source.len(),
        }
    }

    /// Map a UTF-8 byte end position in `self.text` back to the end offset in the decoded source string.
    pub fn source_end_for_visible(&self, visible_idx: usize) -> usize {
        if visible_idx == 0 {
            return 0;
        }
        for span in &self.spans {
            if visible_idx <= span.visible_start + span.len {
                return span.source_start + (visible_idx - span.visible_start);
            }
        }
        self.source_len
    }

    /// Map a UTF-8 byte offset in the decoded source string to its position in `self.text`.
    pub fn visible_at_source(&self, source_idx: usize) -> usize {
        for span in &self.spans {
            if source_idx < span.source_start + span.len {
                return span.visible_start + source_idx.saturating_sub(span.source_start);
            }
        }
        self.text.len()
    }
}

/// Quick byte-level SIMD check for any 7-bit ESC (`0x1B`) or 8-bit C1 CSI/OSC introducer
/// (`U+009B` = `[0xC2, 0x9B]`, `U+009D` = `[0xC2, 0x9D]`).
pub fn has_ansi_introducer(input: &str) -> bool {
    find_ansi_introducer(input.as_bytes(), 0).is_some()
}

#[inline]
pub(super) fn find_ansi_introducer(
    bytes: &[u8],
    mut pos: usize,
) -> Option<(usize, usize, AnsiMode)> {
    while pos < bytes.len() {
        let rel = memchr::memchr2(0x1B, 0xC2, &bytes[pos..])?;
        let idx = pos + rel;
        let b = bytes[idx];
        if b == 0x1B {
            return Some((idx, idx + 1, AnsiMode::Escape));
        }
        if let Some(&next) = bytes.get(idx + 1) {
            if next == 0x9B {
                return Some((idx, idx + 2, AnsiMode::Csi));
            }
            if next == 0x9D {
                return Some((idx, idx + 2, AnsiMode::Osc));
            }
            pos = idx + 2;
        } else {
            return None;
        }
    }
    None
}

#[inline]
fn introducer_at(bytes: &[u8], idx: usize) -> Option<(usize, AnsiMode)> {
    match *bytes.get(idx)? {
        0x1B => Some((idx + 1, AnsiMode::Escape)),
        0xC2 => match *bytes.get(idx + 1)? {
            0x9B => Some((idx + 2, AnsiMode::Csi)),
            0x9D => Some((idx + 2, AnsiMode::Osc)),
            _ => None,
        },
        _ => None,
    }
}

/// Consume an OSC through BEL, ESC + backslash, or C1 ST. A trailing ESC carries
/// over to the next chunk so its first backslash can still close the sequence.
pub(super) fn scan_osc(bytes: &[u8], mut i: usize, mut mode: AnsiMode) -> (usize, AnsiMode) {
    while i < bytes.len() {
        if mode == AnsiMode::Osc {
            let Some(skip) = memchr::memchr3(0x07, 0x1B, 0xC2, &bytes[i..]) else {
                return (bytes.len(), AnsiMode::Osc);
            };
            i += skip;
        }
        match bytes[i] {
            0x07 => return (i + 1, AnsiMode::Normal),
            b'\\' if mode == AnsiMode::OscEscape => return (i + 1, AnsiMode::Normal),
            0xC2 if bytes.get(i + 1) == Some(&0x9C) => return (i + 2, AnsiMode::Normal),
            0x1B => mode = AnsiMode::OscEscape,
            _ => mode = AnsiMode::Osc,
        }
        i += 1;
    }
    (i, mode)
}

/// Scan `input`, updating `state` and invoking `append(start, end)` for each visible UTF-8 byte span.
pub fn scan_ansi<F>(input: &str, state: &mut AnsiState, mut append: F)
where
    F: FnMut(usize, usize),
{
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut mode = state.mode;
    let mut i = 0usize;

    while i < len {
        match mode {
            AnsiMode::Normal => {
                if let Some((esc_idx, next_idx, next_mode)) = find_ansi_introducer(bytes, i) {
                    if esc_idx > i {
                        append(i, esc_idx);
                    }
                    mode = next_mode;
                    i = next_idx;
                } else {
                    append(i, len);
                    i = len;
                }
            }
            AnsiMode::Osc | AnsiMode::OscEscape => {
                (i, mode) = scan_osc(bytes, i, mode);
            }
            AnsiMode::Escape | AnsiMode::Csi => {
                let is_esc = mode == AnsiMode::Escape;
                let b = bytes[i];
                if is_esc && b == b'[' {
                    mode = AnsiMode::Csi;
                    i += 1;
                } else if is_esc && b == b']' {
                    mode = AnsiMode::Osc;
                    i += 1;
                } else if (is_esc && (b'0'..=b'~').contains(&b))
                    || (!is_esc && (b'@'..=b'~').contains(&b))
                {
                    mode = AnsiMode::Normal;
                    i += 1;
                } else if (b' '..=b'?').contains(&b) {
                    i += 1;
                } else if let Some((next_idx, next_mode)) = introducer_at(bytes, i) {
                    mode = next_mode;
                    i = next_idx;
                } else {
                    // Malformed escape/CSI sequence: terminate and reconsider current UTF-8 char as visible.
                    mode = AnsiMode::Normal;
                }
            }
        }
    }

    state.mode = mode;
}

/// Strip ANSI sequences into a reusable destination buffer without allocating on steady state.
pub(crate) fn strip_ansi_into(input: &str, state: &mut AnsiState, out: &mut String) {
    out.clear();
    scan_ansi(input, state, |s, e| out.push_str(&input[s..e]));
}

/// Strip ANSI sequences across a complete multi-line UTF-8 block starting in `AnsiMode::Normal`
/// into `out`, verifying 1:1 line correspondence (`\n` count and `AnsiMode::Normal` at every line
/// boundary). Returns `false` if any OSC sequence spans a newline or the block ends outside
/// `AnsiMode::Normal`, signaling the caller to fall back to the per-line scanner.
pub(crate) fn strip_ansi_block_line_aligned(input: &str, out: &mut String) -> bool {
    out.clear();
    if out.capacity() < input.len() {
        out.reserve(input.len() - out.capacity());
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut mode = AnsiMode::Normal;
    let mut i = 0usize;
    let mut osc_start = 0usize;

    while i < len {
        match mode {
            AnsiMode::Normal => {
                if let Some((esc_idx, next_idx, next_mode)) = find_ansi_introducer(bytes, i) {
                    if esc_idx > i {
                        out.push_str(&input[i..esc_idx]);
                    }
                    if next_mode == AnsiMode::Osc {
                        osc_start = next_idx;
                    }
                    mode = next_mode;
                    i = next_idx;
                } else {
                    out.push_str(&input[i..len]);
                    i = len;
                }
            }
            AnsiMode::Osc | AnsiMode::OscEscape => {
                (i, mode) = scan_osc(bytes, i, mode);
                if mode != AnsiMode::Normal || memchr::memchr(b'\n', &bytes[osc_start..i]).is_some()
                {
                    return false;
                }
            }
            AnsiMode::Escape | AnsiMode::Csi => {
                let is_esc = mode == AnsiMode::Escape;
                let b = bytes[i];
                if is_esc && b == b'[' {
                    mode = AnsiMode::Csi;
                    i += 1;
                } else if is_esc && b == b']' {
                    osc_start = i + 1;
                    mode = AnsiMode::Osc;
                    i += 1;
                } else if (is_esc && (b'0'..=b'~').contains(&b))
                    || (!is_esc && (b'@'..=b'~').contains(&b))
                {
                    mode = AnsiMode::Normal;
                    i += 1;
                } else if (b' '..=b'?').contains(&b) {
                    i += 1;
                } else if let Some((next_idx, next_mode)) = introducer_at(bytes, i) {
                    if next_mode == AnsiMode::Osc {
                        osc_start = next_idx;
                    }
                    mode = next_mode;
                    i = next_idx;
                } else {
                    mode = AnsiMode::Normal;
                }
            }
        }
    }
    mode == AnsiMode::Normal
}

/// Strip ANSI sequences across chunks while preserving unclosed escape state in `state`.
pub fn strip_ansi_streaming(input: &str, state: &mut AnsiState) -> String {
    if state.mode == AnsiMode::Normal && !has_ansi_introducer(input) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    scan_ansi(input, state, |s, e| out.push_str(&input[s..e]));
    out
}

/// Strip ANSI sequences from a standalone string starting from clean state.
pub fn strip_ansi(input: &str) -> String {
    let mut state = AnsiState::default();
    strip_ansi_streaming(input, &mut state)
}

/// Strip ANSI sequences from `input` while recording exact visible-to-source byte spans.
pub fn visible_line_with_byte_map(input: &str, state: &mut AnsiState) -> VisibleText {
    if state.mode == AnsiMode::Normal && !has_ansi_introducer(input) {
        return VisibleText::identity(input);
    }
    let mut text = String::with_capacity(input.len());
    let mut spans = Vec::new();
    scan_ansi(input, state, |s, e| {
        if e > s {
            spans.push(VisibleSpan {
                source_start: s,
                visible_start: text.len(),
                len: e - s,
            });
            text.push_str(&input[s..e]);
        }
    });
    VisibleText {
        text,
        spans,
        source_len: input.len(),
    }
}

/// Fast raw-byte check for 7-bit ESC (`0x1B`) and 8-bit C1 CSI/OSC (`U+009B`/`U+009D`) introducers.
pub fn has_ansi_start_bytes(bytes: &[u8], encoding: StreamEncoding, offset: u64) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // Auto may discover either byte order after a split BOM. Include standalone
    // C1 bytes so a split UTF-16 introducer cannot disappear from later pages.
    if encoding == StreamEncoding::Utf16Be {
        return memchr::memchr3(0x1B, 0x9B, 0x9D, bytes).is_some();
    }
    if encoding == StreamEncoding::Utf16Le {
        let parity = (offset % 2) as usize;
        let mut scan = parity;
        while scan + 1 < bytes.len() {
            let Some(rel) = memchr::memchr3(0x1B, 0x9B, 0x9D, &bytes[scan..]) else {
                break;
            };
            let idx = scan + rel;
            if idx % 2 == parity && idx + 1 < bytes.len() && bytes[idx + 1] == 0 {
                return true;
            }
            scan = idx + 1;
        }
        // Conservative check on trailing odd byte in case an introducer landed at a chunk boundary.
        return matches!(bytes.last(), Some(0x1B | 0x9B | 0x9D));
    }
    let mut scan = 0usize;
    while scan < bytes.len() {
        let Some(rel) = memchr::memchr2(0x1B, 0xC2, &bytes[scan..]) else {
            return false;
        };
        let idx = scan + rel;
        if bytes[idx] == 0x1B {
            return true;
        }
        // UTF-8 C1 CSI (`0xC2 0x9B`), C1 OSC (`0xC2 0x9D`), or trailing split `0xC2` at chunk end.
        match bytes.get(idx + 1) {
            None | Some(0x9B | 0x9D) => return true,
            Some(_) => scan = idx + 1,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_single_char_escapes() {
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m"), "error");
        assert!(has_ansi_start_bytes(
            "\u{009B}31mERROR\u{009B}0m".as_bytes(),
            StreamEncoding::Auto,
            0
        ));
        assert!(has_ansi_start_bytes(
            "\u{009D}0;title\u{009C}done".as_bytes(),
            StreamEncoding::Auto,
            0
        ));
        assert!(has_ansi_start_bytes(
            &[0x9B, 0x00, b'0', 0x00],
            StreamEncoding::Utf16Le,
            0
        ));
        assert!(!has_ansi_start_bytes(
            "plain utf8 café".as_bytes(),
            StreamEncoding::Auto,
            0
        ));
        assert_eq!(strip_ansi("\x1b]0;title\x07ok"), "ok");
        assert_eq!(
            strip_ansi("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi("a\x1bMb\x1b(Bc"), "abc");
        assert_eq!(strip_ansi("\u{009B}32mgreen\u{009B}0m"), "green");
        assert_eq!(strip_ansi("\u{009D}0;osc\u{009C}done"), "done");
    }

    #[test]
    fn handles_malformed_sequences_without_swallowing_text() {
        assert_eq!(strip_ansi("\x1b[\nnext"), "\nnext");
        assert_eq!(strip_ansi("\x1b\x1b[31mred\x1b[0m"), "red");
    }

    #[test]
    fn streams_ansi_state_across_page_boundaries() {
        let mut state = AnsiState::default();
        assert_eq!(strip_ansi_streaming("hi \x1b[3", &mut state), "hi ");
        assert_eq!(state.mode, AnsiMode::Csi);
        assert_eq!(
            strip_ansi_streaming("1mworld\x1b]0;ti", &mut state),
            "world"
        );
        assert_eq!(state.mode, AnsiMode::Osc);
        assert_eq!(strip_ansi_streaming("tle\x1b", &mut state), "");
        assert_eq!(state.mode, AnsiMode::OscEscape);
        assert_eq!(strip_ansi_streaming("\\!", &mut state), "!");
        assert_eq!(state.mode, AnsiMode::Normal);
    }

    #[test]
    fn maps_visible_and_source_byte_offsets() {
        let src = "\x1b[31mabc\x1b[0mdef";
        let mut state = AnsiState::default();
        let view = visible_line_with_byte_map(src, &mut state);
        assert_eq!(view.text, "abcdef");
        assert_eq!(view.source_end_for_visible(0), 0);
        assert_eq!(view.source_end_for_visible(3), 8); // right after "abc"
        assert_eq!(view.source_end_for_visible(6), src.len());
        assert_eq!(view.visible_at_source(0), 0);
        assert_eq!(view.visible_at_source(6), 1); // 'b'
        assert_eq!(view.visible_at_source(12), 3); // 'd'
    }
}
