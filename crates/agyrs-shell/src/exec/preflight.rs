//! Working directory normalization and bounded async preflight validation for Windows.

use crate::env::{StatError, filesystem_root, shared_stat_info};
use crate::shared::error_code::ErrorCode;
use crate::shared::win_path::{
    collapse_windows_segments, has_drive_root_prefix, is_bare_drive, is_drive_relative,
    is_network_path, is_root_relative, parse_msys_drive_path, split_windows_root,
};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Errors returned while normalizing or verifying a working directory before process launch.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PreflightError {
    #[error("working directory check timed out")]
    Timeout,
    #[error("working directory check cancelled")]
    Cancelled,
    #[error("{message}")]
    InvalidCwd {
        cwd: String,
        message: String,
        hint: String,
    },
}

impl PreflightError {
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::Timeout => ErrorCode::ExecQueueTimeout,
            Self::Cancelled => ErrorCode::ExecCancelled,
            Self::InvalidCwd { .. } => ErrorCode::InvalidCwd,
        }
    }

    pub fn hint(&self) -> &str {
        match self {
            Self::Timeout => {
                "The working directory check timed out, so nothing was started. A network or offline working directory is the usual cause; verify the path or re-run with a local cwd."
            }
            Self::Cancelled => {
                "The request was cancelled before the command started. Nothing was started."
            }
            Self::InvalidCwd { hint, .. } => hint.as_str(),
        }
    }
}

fn invalid_cwd(
    cwd: impl Into<String>,
    message: impl Into<String>,
    hint: impl Into<String>,
) -> PreflightError {
    PreflightError::InvalidCwd {
        cwd: cwd.into(),
        message: message.into(),
        hint: hint.into(),
    }
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn resolve_base_dir(base: Option<&Path>) -> PathBuf {
    match base {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\")),
    }
}

fn strip_win32_device_prefix(s: &str) -> Option<(char, &str)> {
    let b = s.as_bytes();
    if b.len() >= 4
        && matches!(b[0], b'\\' | b'/')
        && matches!(b[1], b'\\' | b'/')
        && matches!(b[2], b'?' | b'.')
        && matches!(b[3], b'\\' | b'/')
    {
        Some((b[2] as char, &s[4..]))
    } else {
        None
    }
}

fn reject_drive_relative_cwd(raw: &str, trimmed: &str, drive: char, tail: &str) -> PreflightError {
    let example_tail = tail.replace('/', "\\");
    let abs_example = match strip_win32_device_prefix(trimmed) {
        Some((kind, _)) => format!(r"\\{kind}\{drive}:\{example_tail}"),
        None => format!(r"{drive}:\{example_tail}"),
    };
    invalid_cwd(
        raw,
        format!(
            "Windows drive-relative paths like '{trimmed}' are not supported; pass an absolute path like '{abs_example}'."
        ),
        format!(
            "Drive-relative paths like '{trimmed}' depend on the per-drive working directory and are not supported. Pass an absolute path like '{abs_example}'. The command was not started."
        ),
    )
}
fn check_drive_relative_cwd(raw: &str, trimmed: &str) -> Result<(), PreflightError> {
    if let Some((_, after)) = strip_win32_device_prefix(trimmed)
        && is_drive_relative(after)
    {
        let drive = after.as_bytes()[0].to_ascii_uppercase() as char;
        return Err(reject_drive_relative_cwd(raw, trimmed, drive, &after[2..]));
    }
    if is_drive_relative(trimmed) {
        let drive = trimmed.as_bytes()[0].to_ascii_uppercase() as char;
        return Err(reject_drive_relative_cwd(
            raw,
            trimmed,
            drive,
            &trimmed[2..],
        ));
    }
    Ok(())
}

const WINDOWS_CWD_HINT: &str =
    "Set cwd to an existing, accessible directory. The command was not started.";

fn lexical_clean_windows(raw: &str) -> PathBuf {
    let slashed = raw.replace('/', "\\");
    if !is_network_path(&slashed) && (slashed.starts_with(r"\\?\") || slashed.starts_with(r"\\.\"))
    {
        let mut out = PathBuf::new();
        for comp in Path::new(&slashed).components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() {
                        out.push(comp.as_os_str());
                    }
                }
                other => out.push(other.as_os_str()),
            }
        }
        return out;
    }
    let (mut root, tail, mut rooted) = split_windows_root(&slashed);
    if has_drive_root_prefix(&root) {
        let drive = (root.as_bytes()[0] as char).to_ascii_uppercase();
        root = format!(r"{drive}:\");
        rooted = true;
    }
    let collapsed = collapse_windows_segments(tail, rooted);
    PathBuf::from(format!("{root}{collapsed}"))
}

fn join_root_relative(base: &Path, root_rel: &str) -> PathBuf {
    let base_str = base.to_string_lossy();
    let root = filesystem_root(&base_str);
    let tail = root_rel.trim_start_matches(['\\', '/']).replace('/', "\\");
    if root.is_empty() {
        return lexical_clean_windows(&format!(r"\{tail}"));
    }
    let sep = if root.ends_with('\\') || root.ends_with('/') {
        ""
    } else {
        "\\"
    };
    lexical_clean_windows(&format!("{root}{sep}{tail}"))
}

fn join_relative(base: &Path, rel: &str) -> PathBuf {
    let base_str = base.to_string_lossy().replace('/', "\\");
    let rel_str = rel.replace('/', "\\");
    let sep = if base_str.ends_with('\\') { "" } else { "\\" };
    lexical_clean_windows(&format!("{base_str}{sep}{rel_str}"))
}

fn has_valid_unc_share(raw: &str) -> bool {
    let slashed = raw.replace('/', "\\");
    let root = filesystem_root(&slashed);
    // Valid UNC roots are `\\server\share\` or `\\?\UNC\server\share\`; bare `\` is incomplete.
    root.len() > 2 && root.starts_with(r"\\")
}

/// Purely lexical normalization of a requested Windows working directory against an optional `base`.
///
/// Performs **no** blocking disk I/O so it is safe to call from async contexts.
pub fn normalize_windows_cwd(raw: &str, base: Option<&Path>) -> Result<PathBuf, PreflightError> {
    if raw.contains('\0') {
        return Err(invalid_cwd(
            raw,
            "The working directory contains a NUL byte.",
            "Set cwd to an existing, accessible directory without NUL characters.",
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(lexical_clean_windows(
            &resolve_base_dir(base).to_string_lossy(),
        ));
    }

    // 1. Bare drive letter (`D:` -> `D:\`)
    if is_bare_drive(trimmed) {
        let drive = trimmed.as_bytes()[0].to_ascii_uppercase() as char;
        return Ok(PathBuf::from(format!(r"{drive}:\")));
    }

    // 2. `/tmp` and `/tmp/...` -> system temp dir
    if trimmed == "/tmp" || trimmed.starts_with("/tmp/") {
        let tmp = std::env::temp_dir();
        let rest = trimmed
            .strip_prefix("/tmp")
            .unwrap_or("")
            .trim_start_matches('/');
        return if rest.is_empty() {
            Ok(lexical_clean_windows(&tmp.to_string_lossy()))
        } else {
            Ok(join_relative(&tmp, rest))
        };
    }

    // 3. Tilde home shorthand (`~`, `~/...`, `~\...`)
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let Some(home) = home_directory() else {
            return Err(invalid_cwd(
                raw,
                "Could not resolve home directory for '~' cwd.",
                "Pass an explicit absolute Windows directory path.",
            ));
        };
        let rest = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
            .unwrap_or("");
        return if rest.is_empty() {
            Ok(lexical_clean_windows(&home.to_string_lossy()))
        } else {
            Ok(join_relative(&home, rest))
        };
    }

    // 4. MSYS drive paths (`/x`, `/x/...`, `/cygdrive/x/...`)
    if let Some((drive, rest)) = parse_msys_drive_path(trimmed) {
        let converted = match rest {
            Some(sub) if !sub.is_empty() => lexical_clean_windows(&format!(r"{drive}:\{sub}")),
            _ => PathBuf::from(format!(r"{drive}:\")),
        };
        return Ok(converted);
    }

    // 5. UNC / extended paths and full drive paths (`C:\...`, `C:/...`, `\\server\share\...`)
    if is_network_path(trimmed) {
        if !has_valid_unc_share(trimmed) {
            return Err(invalid_cwd(
                raw,
                format!("Incomplete UNC working directory (missing share name): {trimmed}"),
                "Set cwd to a full UNC share path such as \\\\server\\share or a local Windows directory.",
            ));
        }
        return Ok(lexical_clean_windows(trimmed));
    }
    check_drive_relative_cwd(raw, trimmed)?;
    if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
        return Ok(lexical_clean_windows(trimmed));
    }
    if has_drive_root_prefix(trimmed) {
        return Ok(lexical_clean_windows(trimmed));
    }

    // 6. Windows root-relative path (`\logs`, `/logs`) based on workspace drive or UNC share root
    if is_root_relative(trimmed) {
        let base_dir = resolve_base_dir(base);
        return Ok(join_root_relative(&base_dir, trimmed));
    }

    let base_dir = resolve_base_dir(base);
    Ok(join_relative(&base_dir, trimmed))
}

/// Verify asynchronously that `cwd` exists and is a directory within `timeout`, honoring `cancel`.
pub async fn check_windows_cwd(
    cwd: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<PathBuf, PreflightError> {
    let cwd_display = cwd.to_string_lossy().into_owned();
    let trimmed = cwd_display.trim();
    check_drive_relative_cwd(&cwd_display, trimmed)?;
    match shared_stat_info(cwd.to_path_buf(), timeout, cancel).await {
        Ok(Some(info)) if info.is_dir => Ok(cwd.to_path_buf()),
        Ok(Some(_)) => Err(invalid_cwd(
            &cwd_display,
            format!("The working directory path is not a directory. cwd: {cwd_display}"),
            WINDOWS_CWD_HINT,
        )),
        Ok(None) => Err(invalid_cwd(
            &cwd_display,
            format!("The working directory does not exist. cwd: {cwd_display}"),
            WINDOWS_CWD_HINT,
        )),
        Err(StatError::Timeout) => Err(PreflightError::Timeout),
        Err(StatError::Cancelled) => Err(PreflightError::Cancelled),
        Err(StatError::Io { kind, message }) => Err(invalid_cwd(
            &cwd_display,
            format!(
                "The working directory cannot be accessed ({kind:?}: {message}). cwd: {cwd_display}"
            ),
            WINDOWS_CWD_HINT,
        )),
    }
}

#[cfg(test)]
#[path = "preflight_tests.rs"]
mod tests;
