//! Rust test detection shared by test selection, dependency analysis and task context.

fn skip_rust_comment_or_string(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
        let mut k = i + 2;
        while k < n && bytes[k] != b'\n' {
            k += 1;
        }
        return Some(k);
    }
    if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
        let mut depth = 1usize;
        let mut k = i + 2;
        while k < n && depth > 0 {
            if bytes[k] == b'/' && k + 1 < n && bytes[k + 1] == b'*' {
                depth += 1;
                k += 2;
            } else if bytes[k] == b'*' && k + 1 < n && bytes[k + 1] == b'/' {
                depth -= 1;
                k += 2;
            } else {
                k += 1;
            }
        }
        return Some(k);
    }
    let is_raw_prefix = (bytes[i] == b'r'
        || ((bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < n && bytes[i + 1] == b'r'))
        && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
    if is_raw_prefix {
        let mut j = if bytes[i] == b'r' { i + 1 } else { i + 2 };
        let mut hashes = 0usize;
        while j < n && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n && bytes[j] == b'"' {
            let mut k = j + 1;
            while k < n {
                if bytes[k] == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes && k + 1 + matched < n && bytes[k + 1 + matched] == b'#'
                    {
                        matched += 1;
                    }
                    if matched == hashes {
                        return Some(k + 1 + hashes);
                    }
                }
                k += 1;
            }
            return Some(n);
        }
    }
    if bytes[i] == b'"' {
        let mut k = i + 1;
        while k < n {
            if bytes[k] == b'\\' {
                k = (k + 2).min(n);
                continue;
            }
            if bytes[k] == b'"' {
                return Some(k + 1);
            }
            k += 1;
        }
        return Some(n);
    }
    if bytes[i] == b'\'' {
        if i + 1 < n && bytes[i + 1] == b'\\' {
            if i + 2 >= n {
                return Some(n);
            }
            let mut k = i + 3;
            while k < n && bytes[k] != b'\n' {
                if bytes[k] == b'\'' {
                    return Some(k + 1);
                }
                k += 1;
            }
            return Some(k);
        }
        if let Some(ch) = source[i + 1..].chars().next()
            && ch != '\n'
            && ch != '\r'
        {
            let close = i + 1 + ch.len_utf8();
            if close < n && bytes[close] == b'\'' {
                return Some(close + 1);
            }
        }
    }
    None
}

fn is_rust_test_attr_compact(compact: &str) -> bool {
    if compact.starts_with("#[cfg(") && agyrs_core::lang::is_rust_cfg_test_attr(compact) {
        return true;
    }
    let Some(inner) = compact.strip_prefix("#[").and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let head = inner.split('(').next().unwrap_or(inner);
    matches!(
        head,
        "test" | "tokio::test" | "rstest" | "rstest::rstest" | "async_std::test"
    )
}

pub(crate) fn rust_source_has_tests(source: &str) -> bool {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    while i < n {
        if let Some(next_i) = skip_rust_comment_or_string(source, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < n && bytes[j] == b'[' {
                let mut k = j + 1;
                let mut depth = 1usize;
                let mut compact = String::from("#[");
                while k < n && depth > 0 {
                    if let Some(next_k) = skip_rust_comment_or_string(source, k) {
                        k = next_k;
                        continue;
                    }
                    let b = bytes[k];
                    if b == b'[' {
                        depth += 1;
                        compact.push('[');
                    } else if b == b']' {
                        depth -= 1;
                        compact.push(']');
                    } else if !b.is_ascii_whitespace() && b.is_ascii() {
                        compact.push(b as char);
                    }
                    k += 1;
                }
                if depth == 0 && is_rust_test_attr_compact(&compact) {
                    return true;
                }
                i = k;
                continue;
            }
        }
        i += 1;
    }

    false
}
