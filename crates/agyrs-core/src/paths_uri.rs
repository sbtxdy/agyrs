//! RFC 8089 `file://` URI <-> local/UNC filesystem path conversion.

use std::path::{Path, PathBuf};

fn strip_verbatim_posix(raw: &str) -> String {
    let posix = raw.replace('\\', "/");
    if let Some(unc) = posix
        .strip_prefix("//?/UNC/")
        .or_else(|| posix.strip_prefix("//?/unc/"))
    {
        return format!("//{unc}");
    }
    if let Some(rest) = posix.strip_prefix("//?/") {
        return rest.to_string();
    }
    posix
}

/// Parses an RFC 8089 `file://` URI into a local or UNC filesystem path.
///
/// Handles Windows drive letters (`file:///D:/repo`, `file://localhost/D:/repo`, `file:///D:` -> `D:\`),
/// UNC hosts (`file://server/share/dir`), and UTF-8 `%XX` decoding while stripping
/// `#fragment`/`?query` and rejecting invalid percent sequences, NUL bytes, or encoded path separators.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let prefix = uri.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let after_scheme = &uri[7..];
    let without_frag = after_scheme.split('#').next().unwrap_or(after_scheme);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);

    let slash_pos = without_query.find('/')?;
    let host = &without_query[..slash_pos];
    let raw_path = &without_query[slash_pos..];

    let decoded_path = percent_decode(raw_path)?;
    let is_local_host = host.is_empty() || host.eq_ignore_ascii_case("localhost");

    if is_local_host {
        let stripped = decoded_path.strip_prefix('/')?;
        let bytes = stripped.as_bytes();
        let is_windows_drive = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes.get(2), None | Some(b'/'));
        if is_windows_drive {
            let mut win = stripped.replace('/', "\\");
            if win.len() == 2 {
                win.push('\\');
            }
            return Some(PathBuf::from(win));
        }
        return None;
    }
    let decoded_host = percent_decode(host)?;
    if decoded_host.is_empty() || decoded_host.contains('\\') {
        return None;
    }
    let share_tail = decoded_path.strip_prefix('/')?;
    if share_tail.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!(
        r"\\{decoded_host}\{}",
        share_tail.replace('/', "\\")
    )))
}

/// Converts a local Windows/POSIX or UNC path into a canonical RFC 8089 `file://` URI.
pub fn path_to_file_uri(path: &Path) -> Option<String> {
    let posix = strip_verbatim_posix(&path.to_string_lossy());
    if posix.is_empty() {
        return None;
    }
    if let Some(unc_rest) = posix.strip_prefix("//") {
        let mut parts = unc_rest.splitn(2, '/');
        let host = parts.next().filter(|s| !s.is_empty())?;
        let tail = parts.next().filter(|s| !s.is_empty())?;
        let encoded_host = percent_encode_uri_component(host);
        let encoded_tail = encode_uri_path_segments(tail);
        return Some(format!("file://{encoded_host}/{encoded_tail}"));
    }
    let bytes = posix.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = &posix[2..];
        let trimmed = rest.trim_start_matches('/');
        if trimmed.is_empty() {
            return Some(format!("file:///{drive}:/"));
        }
        let encoded = encode_uri_path_segments(trimmed);
        return Some(format!("file:///{drive}:/{encoded}"));
    }
    if let Some(abs_rest) = posix.strip_prefix('/') {
        let encoded = encode_uri_path_segments(abs_rest);
        return Some(format!("file:///{encoded}"));
    }
    None
}

fn encode_uri_path_segments(raw: &str) -> String {
    raw.split('/')
        .map(percent_encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Decodes UTF-8 `%XX` escapes in a `file://` URI path, rejecting NUL bytes and encoded separators.
pub fn percent_decode_uri_path(input: &str) -> Option<String> {
    percent_decode(input)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0 => return None,
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = (bytes[i + 1] as char).to_digit(16)? as u8;
                let lo = (bytes[i + 2] as char).to_digit(16)? as u8;
                let decoded = (hi << 4) | lo;
                if decoded == 0 || decoded == b'/' || decoded == b'\\' {
                    return None;
                }
                out.push(decoded);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}
