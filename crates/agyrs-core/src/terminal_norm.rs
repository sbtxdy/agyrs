//! Single-pass ANSI escape stripping and CR/line-erase terminal line normalization.

/// Matches standard ANSI CSI, OSC, and 2-byte ESC escape sequences at the start of `bytes`.
/// Returns the matched byte length (always ending on an ASCII UTF-8 boundary).
pub fn match_ansi_escape_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || bytes[0] != 0x1B {
        return None;
    }
    match bytes[1] {
        // CSI: ESC '[' [0-?]* [ -/]* [@-~]
        b'[' => {
            let mut i = 2;
            while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
                i += 1;
            }
            while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
                i += 1;
            }
            (i < bytes.len() && (0x40..=0x7E).contains(&bytes[i])).then_some(i + 1)
        }
        // OSC: ESC ']' [^\x07\x1B]* (\x07 | ESC '\\')
        b']' => {
            let mut i = 2;
            while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1B {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == 0x07 {
                Some(i + 1)
            } else if i + 1 < bytes.len() && bytes[i] == 0x1B && bytes[i + 1] == b'\\' {
                Some(i + 2)
            } else {
                None
            }
        }
        // 2-byte ESC sequences: ESC [@-Z\\-_]
        0x40..=0x5A | 0x5C..=0x5F => Some(2),
        _ => None,
    }
}

/// Chunk-copies ANSI-stripped `text` into reusable `out` without per-char pushing.
pub fn strip_ansi_into(text: &str, out: &mut String) {
    out.clear();
    let bytes = text.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1B) else {
            break;
        };
        let esc_pos = i + rel;
        if let Some(esc_len) = match_ansi_escape_len(&bytes[esc_pos..]) {
            if esc_pos > seg_start {
                out.push_str(&text[seg_start..esc_pos]);
            }
            i = esc_pos + esc_len;
            seg_start = i;
        } else {
            i = esc_pos + 1;
        }
    }
    if seg_start < bytes.len() {
        out.push_str(&text[seg_start..]);
    }
}

/// Strips ANSI CSI, OSC, and 2-byte ESC escape sequences from `text`.
pub fn strip_ansi(text: &str) -> String {
    if !text.as_bytes().contains(&0x1B) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    strip_ansi_into(text, &mut out);
    out
}

fn has_line_erase_seq(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1B) else {
            return false;
        };
        let pos = i + rel;
        if bytes.get(pos + 1) == Some(&b'[') {
            match bytes.get(pos + 2) {
                Some(b'K') => return true,
                Some(b'0' | b'2') if bytes.get(pos + 3) == Some(&b'K') => return true,
                _ => {}
            }
        }
        i = pos + 1;
    }
    false
}

fn strip_leading_clear_seqs(mut s: &str) -> (&str, bool) {
    let mut stripped = false;
    loop {
        if let Some(rest) = s.strip_prefix("\x1b[0K") {
            s = rest;
            stripped = true;
        } else if let Some(rest) = s.strip_prefix("\x1b[K") {
            s = rest;
            stripped = true;
        } else {
            return (s, stripped);
        }
    }
}

enum SimpleLine<'a> {
    Borrowed(&'a str),
    StrippedIntoBuf,
    NeedsFrameFold,
}

/// Single-pass ANSI strip that borrows plain lines zero-copy and falls back only on `\r` or
/// CSI line-erase (`\x1b[K` / `0K` / `2K`).
fn normalize_simple_line<'a>(text: &'a str, out: &mut String) -> SimpleLine<'a> {
    let bytes = text.as_bytes();
    let mut seg_start = 0usize;
    let mut copied = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\r' {
            return SimpleLine::NeedsFrameFold;
        }
        if b == 0x1B {
            if bytes.get(i + 1) == Some(&b'[') {
                match bytes.get(i + 2) {
                    Some(b'K') => return SimpleLine::NeedsFrameFold,
                    Some(b'0' | b'2') if bytes.get(i + 3) == Some(&b'K') => {
                        return SimpleLine::NeedsFrameFold;
                    }
                    _ => {}
                }
            }
            if let Some(esc_len) = match_ansi_escape_len(&bytes[i..]) {
                if !copied {
                    out.clear();
                    copied = true;
                }
                if i > seg_start {
                    out.push_str(&text[seg_start..i]);
                }
                i += esc_len;
                seg_start = i;
                continue;
            }
        }
        i += 1;
    }
    if !copied {
        return SimpleLine::Borrowed(text);
    }
    if seg_start < bytes.len() {
        out.push_str(&text[seg_start..]);
    }
    SimpleLine::StrippedIntoBuf
}

/// Streams normalized lines from `raw` with exact `normalize_terminal_output(raw).split('\n')`
/// semantics (excluding trailing whitespace/blank lines, emitting zero lines when empty).
pub fn for_each_normalized_line(raw: &str, mut emit: impl FnMut(&str)) {
    if raw.is_empty() {
        return;
    }
    let mut ansi_buf = String::new();
    let mut frame_buf = String::new();
    let mut seg_buf = String::new();
    let mut pending_non_blank = String::new();
    let mut has_pending = false;
    let mut trailing_blanks: Vec<String> = Vec::new();

    for raw_chunk in raw.split_inclusive('\n') {
        let raw_line = match raw_chunk.strip_suffix('\n') {
            Some(without_nl) => without_nl.strip_suffix('\r').unwrap_or(without_nl),
            None => raw_chunk,
        };

        let normalized: &str = if raw_line.is_empty() {
            ""
        } else {
            match normalize_simple_line(raw_line, &mut ansi_buf) {
                SimpleLine::Borrowed(s) => s,
                SimpleLine::StrippedIntoBuf => ansi_buf.as_str(),
                SimpleLine::NeedsFrameFold => {
                    let had_line_erase = has_line_erase_seq(raw_line);
                    let working = if had_line_erase {
                        raw_line
                            .rfind("\x1b[2K")
                            .map_or(raw_line, |pos| &raw_line[pos + 4..])
                    } else {
                        raw_line
                    };
                    frame_buf.clear();
                    for (idx, raw_seg) in working.split('\r').enumerate() {
                        if idx > 0 {
                            let (after_clear, cleared) = strip_leading_clear_seqs(raw_seg);
                            if cleared {
                                strip_ansi_into(after_clear, &mut frame_buf);
                                continue;
                            }
                        }
                        if raw_seg.as_bytes().contains(&0x1B) {
                            strip_ansi_into(raw_seg, &mut seg_buf);
                            if !seg_buf.is_empty() {
                                std::mem::swap(&mut frame_buf, &mut seg_buf);
                            }
                        } else if !raw_seg.is_empty() {
                            frame_buf.clear();
                            frame_buf.push_str(raw_seg);
                        }
                    }
                    if had_line_erase && frame_buf.is_empty() {
                        continue;
                    }
                    frame_buf.as_str()
                }
            }
        };

        if normalized.trim().is_empty() {
            trailing_blanks.push(normalized.to_owned());
        } else {
            if has_pending {
                emit(&pending_non_blank);
            }
            for blank in trailing_blanks.drain(..) {
                emit(&blank);
            }
            pending_non_blank.clear();
            pending_non_blank.push_str(normalized);
            has_pending = true;
        }
    }

    if has_pending {
        let trimmed_len = pending_non_blank.trim_end().len();
        emit(&pending_non_blank[..trimmed_len]);
    }
}

pub fn normalize_terminal_output(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len().min(256 * 1024));
    let mut first = true;
    for_each_normalized_line(raw, |line| {
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(line);
    });
    out
}
