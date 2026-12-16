//! Git patch path decoding shared by diff analysis and shell log navigation.

/// Decode a Git path with optional C-style quoting and octal byte escapes.
pub fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if let Some(unescaped) = match next {
                b'\\' | b'"' => Some(next),
                b't' => Some(b'\t'),
                b'n' => Some(b'\n'),
                b'r' => Some(b'\r'),
                b'a' => Some(0x07),
                b'b' => Some(0x08),
                b'f' => Some(0x0c),
                b'v' => Some(0x0b),
                _ => None,
            } {
                out.push(unescaped);
                i += 2;
            } else if matches!(next, b'0'..=b'7')
                && i + 3 < bytes.len()
                && matches!(bytes[i + 2], b'0'..=b'7')
                && matches!(bytes[i + 3], b'0'..=b'7')
            {
                let val = ((next - b'0') as u16) * 64
                    + ((bytes[i + 2] - b'0') as u16) * 8
                    + ((bytes[i + 3] - b'0') as u16);
                out.push((val & 0xFF) as u8);
                i += 4;
            } else {
                out.push(b'\\');
                out.push(next);
                i += 2;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unquote a unified diff path and remove a leading `a/` or `b/` marker.
pub fn strip_ab_prefix(raw: &str, prefix: &str) -> String {
    let unquoted = unquote_git_path(raw);
    unquoted
        .strip_prefix(prefix)
        .unwrap_or(&unquoted)
        .to_string()
}

/// Parse the old and new paths of a `diff --git` header, including embedded spaces.
pub fn parse_diff_git_header(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?;
    // Handle quoted paths: diff --git "a/..." "b/..." or "a/..." b/...
    if rest.starts_with('"') {
        let mut idx = 1usize;
        let bytes = rest.as_bytes();
        let mut escaped = false;
        while idx < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[idx] == b'\\' {
                escaped = true;
            } else if bytes[idx] == b'"' {
                idx += 1;
                break;
            }
            idx += 1;
        }
        let first = rest[..idx].trim();
        let second = rest[idx..].trim();
        if !first.is_empty() && !second.is_empty() {
            return Some((strip_ab_prefix(first, "a/"), strip_ab_prefix(second, "b/")));
        }
    }

    // Handle mixed quoting where only the destination path is quoted: diff --git a/plain "b/..."
    if rest.ends_with('"')
        && let Some((left, right)) = rest.split_once(" \"b/")
    {
        let old = strip_ab_prefix(left, "a/");
        let quoted_right = format!("\"b/{right}");
        let new = strip_ab_prefix(&quoted_right, "b/");
        return Some((old, new));
    }

    // Fast exact midpoint check handles unchanged paths containing spaces (`a/my file b/my file`).
    if rest.len() >= 5 && !rest.len().is_multiple_of(2) {
        let mid = rest.len() / 2;
        if rest.as_bytes()[mid] == b' ' {
            let left = &rest[..mid];
            let right = &rest[mid + 1..];
            if let (Some(a), Some(b)) = (left.strip_prefix("a/"), right.strip_prefix("b/"))
                && a == b
            {
                return Some((a.to_string(), b.to_string()));
            }
        }
    }

    if let Some((left, right)) = rest.split_once(" b/") {
        let old = strip_ab_prefix(left, "a/");
        let new = unquote_git_path(right);
        return Some((old, new));
    }
    None
}
