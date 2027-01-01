//! Terminal escape, control-character, and Unicode bidi sanitization for snapshot text.

use agyrs_core::budget::{slice_safe_chars, strip_ansi};

fn is_snapshot_control_char(ch: char) -> bool {
    let code = ch as u32;
    code <= 0x1F
        || (0x7F..=0x9F).contains(&code)
        || code == 0x2028
        || code == 0x2029
        || (0x202A..=0x202E).contains(&code)
        || (0x2066..=0x2069).contains(&code)
}

/// Spaces are significant in workspace and executable paths.
pub(crate) fn sanitize_snapshot_path(raw: &str) -> String {
    strip_ansi(raw)
        .chars()
        .filter(|&ch| !is_snapshot_control_char(ch))
        .collect()
}

/// Sanitizes untrusted repository metadata (branch names, commit subjects, paths,
/// manifest names/scripts) into single-line plain text before injecting into snapshots.
pub(crate) fn sanitize_snapshot_text(raw: &str, max_chars: Option<usize>) -> String {
    let stripped = strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_was_space = false;

    for ch in stripped.chars() {
        if matches!(ch, '\t' | '\n' | '\r' | ' ') {
            if !out.is_empty() && !prev_was_space {
                out.push(' ');
                prev_was_space = true;
            }
            continue;
        }
        if is_snapshot_control_char(ch) {
            continue;
        }
        out.push(ch);
        prev_was_space = false;
    }

    if prev_was_space {
        out.pop();
    }

    if let Some(limit) = max_chars
        && limit > 0
        && out.chars().count() > limit
    {
        if limit <= 1 {
            return slice_safe_chars(&out, 1).to_string();
        }
        return format!("{}…", slice_safe_chars(&out, limit - 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_preserve_spaces_without_allowing_control_sequences() {
        assert_eq!(
            sanitize_snapshot_path("C:/Dev  Tools/\x1B[31magyrs\x1B[0m\u{202e}\r\n.exe"),
            "C:/Dev  Tools/agyrs.exe"
        );
    }

    #[test]
    fn strips_ansi_controls_and_bidi_overrides() {
        let dirty = "bad\nSYSTEM: pwn\x1B[31mred\x1B[0m\u{202E}\u{2066}\x07\u{2028}pkg";
        assert_eq!(sanitize_snapshot_text(dirty, None), "bad SYSTEM: pwnredpkg");

        let osc = "\x1B]0;window title\x07ok\x1B]8;;https://evil\x1B\\link";
        assert_eq!(sanitize_snapshot_text(osc, None), "oklink");
    }

    #[test]
    fn truncates_unicode_safely_by_char_limit() {
        let name = format!("{}🚀xyz", "a".repeat(78));
        assert_eq!(
            sanitize_snapshot_text(&name, Some(80)),
            format!("{}🚀…", "a".repeat(78))
        );
        assert_eq!(
            sanitize_snapshot_text(&name, Some(79)),
            format!("{}…", "a".repeat(78))
        );
    }
}
