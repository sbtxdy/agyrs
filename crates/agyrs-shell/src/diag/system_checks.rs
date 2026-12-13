//! Standalone Windows/host diagnostic checks: input validators, TCP listener enumeration,
//! `netsh` excluded port range parsing, and Windows Restart Manager file-lock queries.

use super::{BlockingOutcome, ServerIdentity, run_blocking_cancellable, server_identity};
use crate::audit::redact_text;
use crate::env::system_tool;
use crate::output::{StreamEncoding, decode_bytes};
use crate::shared::error_code::ErrorCode;
use crate::shared::preview::clip_utf16;
use crate::shared::win_path::collapse_windows_path;
use crate::win32::{
    CREATE_NO_WINDOW, FILE_LOCK_QUERY_TIMEOUT, enumerate_tcp_listeners, query_file_locks,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const DIAG_COMMAND_LINE_MAX_CHARS: usize = 256;
const NETSH_TIMEOUT: Duration = Duration::from_millis(4_000);

static WIN_ABS_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Za-z]:[\\/]|[\\/]{2}[^\\/]+[\\/][^\\/]+)")
        .expect("valid Windows absolute path regex")
});

static NETSH_HEADER_SEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*-{3,}\s+-{3,}\s*$").expect("valid netsh header separator regex")
});

static NETSH_RANGE_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\d+)\s+(\d+)[ \t]*(\*)?[ \t]*$").expect("valid netsh range row regex")
});

/// Canonical actionable repair hint for host diagnostic error codes.
pub const fn host_error_hint(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::InvalidCwd => {
            Some("Set cwd to an existing, accessible directory and retry the lookup.")
        }
        ErrorCode::BashDetectionTimeout => {
            Some("Check that the Git installation and PATH directories are accessible, then retry.")
        }
        ErrorCode::BashNotFound => {
            Some("Install Git for Windows or set AGYRS_BASH to an installed Git Bash executable.")
        }
        ErrorCode::BashProbeFailed => {
            Some("Check bash_path and set AGYRS_BASH to a working Git for Windows bash.exe.")
        }
        ErrorCode::PwshNotFound => Some("Install PowerShell 7 and put pwsh.exe on PATH."),
        ErrorCode::PwshDetectionTimeout => Some(
            "PowerShell 7 runtime detection timed out. Check PATH directories and retry the command lookup.",
        ),
        ErrorCode::PwshProbeFailed => Some(
            "Verify that pwsh starts cleanly in the selected directory without extra stdout or errors, then retry the command lookup.",
        ),
        ErrorCode::ProgramNotFound => Some(
            "Check the name and the selected shell. For an executable, verify its installation directory is on PATH.",
        ),
        ErrorCode::FileLockQueryFailed => {
            Some("Check that this file exists and is accessible to Windows Restart Manager.")
        }
        _ => None,
    }
}

/// Validate a single program name for `agyrs doctor --which`.
///
/// Rejects empty or whitespace-only strings, names over 255 UTF-16 code units, leading `-`,
/// path/drive separators (`/`, `\`, `:`), NUL bytes, and C0 control characters (`0x00..=0x1F`).
/// The returned error message always names `field`.
pub fn check_program_name(name: &str, field: &str) -> Result<String, String> {
    let has_disallowed_char = name
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | ':') || (ch as u32) <= 0x1F);
    if name.trim().is_empty()
        || name.encode_utf16().count() > 255
        || name.starts_with('-')
        || has_disallowed_char
    {
        return Err(format!(
            "{field} expects one program name, for example whoami.exe."
        ));
    }
    Ok(name.to_string())
}

fn has_c0_control(s: &str) -> bool {
    s.chars().any(|ch| (ch as u32) <= 0x1F)
}

fn normalize_windows_file_path(raw: &str) -> PathBuf {
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return PathBuf::from(raw);
    }
    let (root, collapsed) = collapse_windows_path(raw);
    PathBuf::from(format!("{root}{collapsed}"))
}

/// Validate a Windows absolute file path for `agyrs file-locks <PATH>`.
///
/// Rejects relative paths, NUL bytes, and C0 control characters (`0x00..=0x1F`).
/// The error message names `field`.
pub fn check_file_lock_path(path: &str, field: &str) -> Result<PathBuf, String> {
    if path.is_empty() || has_c0_control(path) || !WIN_ABS_PATH_RE.is_match(path) {
        return Err(format!("{field} expects an absolute Windows file path."));
    }
    Ok(normalize_windows_file_path(path))
}

fn sanitize_command_line(raw: &str, max_chars: usize) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let redacted = redact_text(raw);
    if redacted.is_empty() {
        None
    } else {
        Some(clip_utf16(&redacted, max_chars).0)
    }
}

/// One listening TCP socket and its owning Windows process metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortListenerEntry {
    pub pid: u32,
    pub protocol: String,
    pub address: String,
    pub port: u16,
    pub process_name: Option<String>,
    pub executable: Option<String>,
    pub command_line: Option<String>,
}

/// Listener table wrapper returned inside [`PortListenersDiagnosis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortListenersTable {
    pub port: u16,
    pub available: bool,
    pub listeners: Vec<PortListenerEntry>,
}

/// One `netsh` excluded TCP port range covering the queried port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedPortRange {
    pub start: u16,
    pub end: u16,
    pub administered: bool,
}

/// Exclusion query outcome for a single IP address family (`ipv4` or `ipv6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedPortFamily {
    pub family: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranges: Option<Vec<ExcludedPortRange>>,
}

/// Complete structured result of [`diagnose_port_listeners`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortListenersDiagnosis {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_ranges: Option<Vec<ExcludedPortFamily>>,
    pub port_listeners: PortListenersTable,
    pub server: ServerIdentity,
    #[serde(skip)]
    pub report: String,
}

impl PortListenersDiagnosis {
    fn cancelled(port: u16) -> Self {
        Self {
            ok: false,
            error_code: Some(ErrorCode::Cancelled),
            hint: None,
            port,
            excluded: None,
            excluded_ranges: None,
            port_listeners: PortListenersTable {
                port,
                available: false,
                listeners: Vec::new(),
            },
            server: server_identity(),
            report: "Port listener lookup cancelled.".to_string(),
        }
    }
}

/// One Windows process holding an open handle to a queried file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLockOwnerEntry {
    pub pid: u32,
    pub process_name: Option<String>,
    pub command_line: Option<String>,
}

/// Complete structured result of [`diagnose_file_locks`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLocksDiagnosis {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owners: Option<Vec<FileLockOwnerEntry>>,
    pub server: ServerIdentity,
    #[serde(skip)]
    pub report: String,
}

impl FileLocksDiagnosis {
    fn cancelled(path: String) -> Self {
        Self {
            error_code: Some(ErrorCode::Cancelled),
            path,
            report: "File lookup cancelled.".to_string(),
            ..Self::default()
        }
    }
}

/// Parse `netsh interface <ipv4|ipv6> show excludedportrange protocol=tcp` output (English,
/// Chinese, or any localized Windows output) and return all excluded ranges covering `port`.
///
/// Returns `None` if the expected table separator (`--- ---`) is missing, indicating an invalid or
/// unavailable `netsh` response.
pub fn parse_netsh_excluded_ranges(output: &str, port: u16) -> Option<Vec<ExcludedPortRange>> {
    let mut saw_separator = false;
    let mut ranges = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if !saw_separator {
            if NETSH_HEADER_SEP_RE.is_match(line) {
                saw_separator = true;
            }
            continue;
        }
        let Some(caps) = NETSH_RANGE_ROW_RE.captures(line) else {
            continue;
        };
        let Ok(start) = caps[1].parse::<u16>() else {
            continue;
        };
        let Ok(end) = caps[2].parse::<u16>() else {
            continue;
        };
        if start <= end && (start..=end).contains(&port) {
            ranges.push(ExcludedPortRange {
                start,
                end,
                administered: caps.get(3).is_some(),
            });
        }
    }
    saw_separator.then_some(ranges)
}

async fn query_tcp_listeners(
    port: u16,
    cancel: &CancellationToken,
) -> Result<Result<Vec<PortListenerEntry>, String>, ()> {
    let raw_rows =
        match run_blocking_cancellable(cancel, None, move || enumerate_tcp_listeners(port)).await {
            BlockingOutcome::Done(Ok(Ok(rows))) => rows,
            BlockingOutcome::Done(Ok(Err(err))) => return Ok(Err(err.to_string())),
            BlockingOutcome::Done(Err(join_err)) => return Ok(Err(join_err.to_string())),
            BlockingOutcome::Cancelled | BlockingOutcome::TimedOut => return Err(()),
        };
    let listeners = raw_rows
        .into_iter()
        .filter(|row| row.pid > 0)
        .map(|row| PortListenerEntry {
            pid: row.pid,
            protocol: row.protocol,
            address: row.address,
            port: row.port,
            process_name: (!row.name.is_empty()).then_some(row.name),
            executable: (!row.image_path.is_empty()).then_some(row.image_path),
            command_line: sanitize_command_line(&row.command_line, DIAG_COMMAND_LINE_MAX_CHARS),
        })
        .collect();
    Ok(Ok(listeners))
}

async fn query_netsh_excluded(
    port: u16,
    family: &'static str,
    cancel: &CancellationToken,
) -> Result<(ExcludedPortFamily, Option<String>), ()> {
    if cancel.is_cancelled() {
        return Err(());
    }
    let unavailable = |err: String| {
        (
            ExcludedPortFamily {
                family: family.to_string(),
                available: false,
                ranges: None,
            },
            Some(err),
        )
    };

    let mut cmd = Command::new(system_tool(&["netsh.exe"]));
    cmd.args([
        "interface",
        family,
        "show",
        "excludedportrange",
        "protocol=tcp",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true)
    .creation_flags(CREATE_NO_WINDOW);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return Ok(unavailable(format!("failed to start netsh: {err}"))),
    };

    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(()),
        res = child.wait_with_output() => match res {
            Ok(out) => out,
            Err(err) => return Ok(unavailable(format!("netsh I/O failed: {err}"))),
        },
        () = tokio::time::sleep(NETSH_TIMEOUT) => return Ok(unavailable("netsh timed out".to_string())),
    };

    if !output.status.success() {
        let stderr = decode_bytes(&output.stderr, StreamEncoding::Auto, true);
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("netsh exited with {}", output.status)
        } else {
            detail.to_string()
        };
        return Ok(unavailable(msg));
    }
    let decoded = decode_bytes(&output.stdout, StreamEncoding::Auto, true);
    match parse_netsh_excluded_ranges(&decoded, port) {
        Some(ranges) => Ok((
            ExcludedPortFamily {
                family: family.to_string(),
                available: true,
                ranges: Some(ranges),
            },
            None,
        )),
        None => Ok(unavailable("unexpected netsh output format".to_string())),
    }
}

fn format_port_report(
    port: u16,
    listeners_available: bool,
    listeners: &[PortListenerEntry],
    exclusions: Option<&[ExcludedPortFamily]>,
) -> String {
    let mut lines = Vec::new();
    if !listeners_available {
        lines.push(format!("port {port}    : listener information unavailable"));
    } else if listeners.is_empty() {
        lines.push(format!("port {port}    : no TCP listeners"));
    } else {
        lines.push(format!("port {port}    : {} listener(s)", listeners.len()));
        for row in listeners {
            let suffix = row
                .process_name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            lines.push(format!(
                "  pid={} {} {}:{}{suffix}",
                row.pid, row.protocol, row.address, row.port
            ));
        }
    }
    if let Some(families) = exclusions {
        for fam in families {
            let detail = match &fam.ranges {
                Some(ranges) if ranges.is_empty() => "none matching".to_string(),
                Some(ranges) => ranges
                    .iter()
                    .map(|r| format!("{}-{}", r.start, r.end))
                    .collect::<Vec<_>>()
                    .join(", "),
                None => "unavailable".to_string(),
            };
            lines.push(format!("{} exclusions: {detail}", fam.family));
        }
    }
    lines.join("\n")
}

/// Enumerate local Windows TCP listeners on `port` via `GetExtendedTcpTable`, redacting and
/// bounding each process command line, and optionally query Windows IPv4/IPv6 excluded TCP port
/// ranges via `netsh.exe`.
///
/// If either IPv4 or IPv6 exclusion query fails, that family reports `available: false` and top-level
/// `ok` becomes `false`, while already-obtained TCP listener rows remain intact.
pub async fn diagnose_port_listeners(
    port: u16,
    check_excluded: bool,
    cancel: CancellationToken,
) -> PortListenersDiagnosis {
    if cancel.is_cancelled() {
        return PortListenersDiagnosis::cancelled(port);
    }

    let (listeners_res, excluded_res) = if check_excluded {
        let (l, v4, v6) = tokio::join!(
            query_tcp_listeners(port, &cancel),
            query_netsh_excluded(port, "ipv4", &cancel),
            query_netsh_excluded(port, "ipv6", &cancel),
        );
        let ex = match (v4, v6) {
            (Ok((f4, e4)), Ok((f6, e6))) => Ok(Some((vec![f4, f6], [e4, e6]))),
            _ => Err(()),
        };
        (l, ex)
    } else {
        (query_tcp_listeners(port, &cancel).await, Ok(None))
    };

    let (Ok(listeners_out), Ok(excluded_pair)) = (listeners_res, excluded_res) else {
        return PortListenersDiagnosis::cancelled(port);
    };

    let mut errors = Vec::new();
    let (listeners_available, listeners) = match listeners_out {
        Ok(rows) => (true, rows),
        Err(err) => {
            errors.push(format!("TCP listener query failed: {err}"));
            (false, Vec::new())
        }
    };
    let excluded_ranges = excluded_pair.map(|(rows, errs)| {
        for (fam, err) in rows.iter().zip(errs) {
            if let Some(msg) = err {
                errors.push(format!("{} exclusion check failed: {msg}", fam.family));
            }
        }
        rows
    });

    let excluded = excluded_ranges.as_ref().map(|rows| {
        let matched = rows
            .iter()
            .any(|row| row.ranges.as_ref().is_some_and(|r| !r.is_empty()));
        if matched {
            Some(true)
        } else if rows.iter().all(|row| row.available) {
            Some(false)
        } else {
            None
        }
    });

    let exclusions_ok = excluded_ranges
        .as_ref()
        .is_none_or(|rows| rows.iter().all(|row| row.available));
    let ok = listeners_available && exclusions_ok;
    let mut report = format_port_report(
        port,
        listeners_available,
        &listeners,
        excluded_ranges.as_deref(),
    );
    if !errors.is_empty() {
        report.push('\n');
        report.push_str(&errors.join("\n"));
    }
    let hint = (!errors.is_empty()).then(|| errors.join("; "));

    PortListenersDiagnosis {
        ok,
        error_code: None,
        hint,
        port,
        excluded,
        excluded_ranges,
        port_listeners: PortListenersTable {
            port,
            available: listeners_available,
            listeners,
        },
        server: server_identity(),
        report,
    }
}

/// Query Windows Restart Manager for processes holding open handles on `path` via `spawn_blocking`,
/// redacting and clipping each owning process's command line.
pub async fn diagnose_file_locks(path: &Path, cancel: CancellationToken) -> FileLocksDiagnosis {
    let display_path = path.to_string_lossy().into_owned();
    let query_path = path.to_path_buf();
    let detail = match run_blocking_cancellable(&cancel, Some(FILE_LOCK_QUERY_TIMEOUT), move || {
        query_file_locks(&query_path)
    })
    .await
    {
        BlockingOutcome::Cancelled => {
            return FileLocksDiagnosis::cancelled(display_path);
        }
        BlockingOutcome::TimedOut => format!(
            "Restart Manager timed out after {} ms. File lock ownership is unknown.",
            FILE_LOCK_QUERY_TIMEOUT.as_millis()
        ),
        BlockingOutcome::Done(Ok(Ok(info))) => {
            let owners: Vec<FileLockOwnerEntry> = info
                .owners
                .into_iter()
                .map(|o| FileLockOwnerEntry {
                    pid: o.pid,
                    process_name: (!o.name.is_empty()).then_some(o.name),
                    command_line: sanitize_command_line(
                        &o.command_line,
                        DIAG_COMMAND_LINE_MAX_CHARS,
                    ),
                })
                .collect();
            let mut report_lines = Vec::with_capacity(owners.len() + 2);
            report_lines.push(display_path.clone());
            report_lines.push(format!("{} process(es) using this file", info.total));
            for owner in &owners {
                report_lines.push(format!(
                    "{} {}",
                    owner.pid,
                    owner.process_name.as_deref().unwrap_or("")
                ));
            }
            return FileLocksDiagnosis {
                ok: true,
                path: display_path,
                total: Some(info.total),
                truncated: Some(info.truncated),
                owners: Some(owners),
                report: report_lines.join("\n"),
                ..FileLocksDiagnosis::default()
            };
        }
        BlockingOutcome::Done(Ok(Err(err))) => err.to_string(),
        BlockingOutcome::Done(Err(join_err)) => join_err.to_string(),
    };
    if cancel.is_cancelled() {
        return FileLocksDiagnosis::cancelled(display_path);
    }
    let base_hint = host_error_hint(ErrorCode::FileLockQueryFailed).unwrap_or("");
    let hint = if base_hint.is_empty() {
        detail.clone()
    } else {
        format!("{base_hint} ({detail})")
    };
    FileLocksDiagnosis {
        error_code: Some(ErrorCode::FileLockQueryFailed),
        hint: Some(hint),
        report: format!("File owner lookup failed for {display_path}: {detail}"),
        path: display_path,
        ..FileLocksDiagnosis::default()
    }
}

#[cfg(test)]
#[path = "system_checks_tests.rs"]
mod tests;
