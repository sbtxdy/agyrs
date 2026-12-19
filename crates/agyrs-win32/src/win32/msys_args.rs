//! Argument handling for programs linked to the MSYS2 runtime.

use super::super::cmd_batch::needs_win32_quotes;
use super::SpawnSpec;
use std::io;

#[path = "msys_imports.rs"]
mod imports;

// MSYS2 expands quoted arguments through a fixed glob buffer and silently
// drops text past about 8186 characters. Unquoted words skip that buffer.
const MAX_QUOTED_UNITS: usize = 8_000;

fn needs_msys_quotes(arg: &str) -> bool {
    arg.is_empty()
        || arg.starts_with('@')
        || arg.contains([
            ' ', '\t', '\r', '\n', '\x0B', '\x0C', '"', '\'', '*', '?', '[', '{', '}', '~',
        ])
}

fn requires_probe(args: &[String]) -> bool {
    // Plain arguments and short quoted words without escapes use the same
    // spelling for both parsers. Keep them off the executable I/O path.
    args.iter().any(|arg| {
        arg.contains(['~', '}'])
            || (arg.len() > MAX_QUOTED_UNITS || arg.contains(['\\', '"']))
                && needs_win32_quotes(arg)
    })
}

fn glob_enabled(spec: &SpawnSpec) -> bool {
    let inherited;
    let options = if spec.env.is_empty() {
        inherited = std::env::var("MSYS").unwrap_or_default();
        inherited.as_str()
    } else {
        spec.env
            .iter()
            .rev()
            .find(|(key, _)| key.eq_ignore_ascii_case("MSYS"))
            .map_or("", |(_, value)| value.as_str())
    };
    options
        .split_ascii_whitespace()
        .rev()
        .find_map(|option| {
            let name = option.split([':', '=']).next()?;
            if name.eq_ignore_ascii_case("noglob") {
                Some(false)
            } else if name.eq_ignore_ascii_case("glob") {
                Some(true)
            } else {
                None
            }
        })
        .unwrap_or(true)
}

pub(super) fn append_args(spec: &SpawnSpec, line: &mut String) -> io::Result<bool> {
    if !requires_probe(&spec.args) || !imports::imports_msys(&spec.executable)? {
        return Ok(false);
    }
    let glob = glob_enabled(spec);
    for arg in &spec.args {
        line.push(' ');
        if !needs_msys_quotes(arg) {
            line.push_str(arg);
            continue;
        }
        if !glob {
            // With noglob the parser removes quotes but treats backslashes
            // literally. Switch to single quotes around each literal '"'.
            line.push('"');
            line.push_str(&arg.replace('"', r#""'"'""#));
            line.push('"');
            continue;
        }
        if arg.encode_utf16().count() > MAX_QUOTED_UNITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MSYS2 quoted argument exceeds {MAX_QUOTED_UNITS} UTF-16 code units and risks truncation. Pass it via stdin or a file."
                ),
            ));
        }
        line.push('"');
        for ch in arg.chars() {
            if matches!(ch, '\\' | '"') {
                line.push('\\');
            }
            line.push(ch);
        }
        line.push('"');
    }
    Ok(true)
}
