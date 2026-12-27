//! Ordered JSONL audit log storage, 5 MiB rotation under a Windows named-pipe mutex,
//! oversized record truncation, flush barrier and exclusive-probe writability checks.

use super::redaction::{redact_command, redact_text};
use crate::shared::limits::AUDIT_MAX_BYTES;
use crate::shared::win_path::retry_sharing;
use crate::win32::{NamedPipeLockError, with_named_pipe_lock};
use jiff::Timestamp;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::watch;

/// Maximum serialized size of a single audit record before replacing with a truncated summary.
pub const AUDIT_RECORD_MAX_BYTES: usize = 64 * 1024;

const AUDIT_LOCK_PREFIX: &str = "agyrs-shell-audit-";
const AUDIT_LOCK_WAIT: Duration = Duration::from_millis(1250);
const AUDIT_LOCK_RETRY: Duration = Duration::from_millis(10);
const SHARING_RETRY_ATTEMPTS: usize = 5;
const SHARING_RETRY_BASE_MS: u64 = 10;

fn is_false(v: &bool) -> bool {
    !*v
}

/// Modern audit record persisted as one JSON line in `audit.jsonl`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub record_truncated: bool,
}

impl AuditRecord {
    /// Only these fixed lifecycle tags may be copied into oversized summaries or
    /// rendered by the CLI. Other reasons can contain free-form diagnostics.
    pub(crate) fn lifecycle_reason(&self) -> Option<&str> {
        let reason = self.reason.as_deref()?;
        match (self.phase.as_deref()?, reason) {
            (
                "handoff",
                super::MCP_CANCELLED | super::FOREGROUND_WAIT_ELAPSED | super::STOP_FAILED,
            )
            | (
                "finish" | "session-closed" | "stop-failed" | "error",
                "timeout" | "kill" | "shutdown",
            ) => Some(reason),
            _ => None,
        }
    }

    /// Create a new record stamped with the current UTC RFC3339 millisecond timestamp.
    pub fn now_utc() -> Self {
        Self {
            ts: format!("{:.3}", Timestamp::now()),
            ..Self::default()
        }
    }
}

/// Result of probing an audit directory for NTFS writability via an exclusive temporary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditDirCheck {
    pub path: PathBuf,
    pub writable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_directory: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_writable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AuditDirCheck {
    fn err(path: &Path, checked_directory: Option<PathBuf>, error: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            writable: Some(false),
            checked_directory,
            parent_writable: None,
            error: Some(error.into()),
        }
    }
}

/// Use the local application data directory when set, falling back to the temporary directory.
pub fn audit_dir_from<'a, F>(get: F, temp_dir: PathBuf) -> PathBuf
where
    F: Fn(&str) -> Option<&'a str>,
{
    let base = get("LOCALAPPDATA")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or(temp_dir);
    base.join("agyrs-shell")
}

/// Resolve `%LOCALAPPDATA%\agyrs-shell`, falling back to `%TEMP%\agyrs-shell`.
pub fn audit_dir() -> PathBuf {
    let local = std::env::var("LOCALAPPDATA").ok();
    audit_dir_from(|_| local.as_deref(), std::env::temp_dir())
}

/// Path to the active audit JSONL log (`<audit_dir>\audit.jsonl`).
pub fn audit_file_path() -> PathBuf {
    audit_dir().join("audit.jsonl")
}

/// Compute the rotated sibling path (`<path>.1`, e.g. `audit.jsonl` -> `audit.jsonl.1`).
pub fn prev_file_path_for(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

fn bounded_short_str(opt: Option<String>) -> Option<String> {
    opt.filter(|s| s.len() <= 128)
}

fn build_truncated_summary(record: &AuditRecord) -> AuditRecord {
    AuditRecord {
        ts: record.ts.clone(),
        audit_id: bounded_short_str(record.audit_id.clone()),
        tool: bounded_short_str(record.tool.clone()),
        phase: bounded_short_str(record.phase.clone()),
        shell: bounded_short_str(record.shell.clone()),
        cwd: None,
        command: record
            .command
            .as_ref()
            .map(|_| "[command omitted: oversized audit record]".to_string()),
        status: bounded_short_str(record.status.clone()),
        exit_code: record.exit_code,
        error_code: bounded_short_str(record.error_code.clone()),
        duration_ms: record.duration_ms,
        job_id: bounded_short_str(record.job_id.clone()),
        pid: record.pid,
        stdout_log_path: None,
        stderr_log_path: None,
        reason: record.lifecycle_reason().map(str::to_owned),
        record_truncated: true,
    }
}

fn serialize_jsonl(record: &AuditRecord) -> io::Result<String> {
    let mut line =
        serde_json::to_string(record).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    Ok(line)
}

/// Sanitize, redact and serialize one [`AuditRecord`] to a single LF-terminated JSONL line,
/// collapsing records larger than [`AUDIT_RECORD_MAX_BYTES`] (64 KiB) to a correlatable summary.
pub(crate) fn format_audit_line(mut record: AuditRecord) -> io::Result<String> {
    if record.ts.is_empty() {
        record.ts = format!("{:.3}", Timestamp::now());
    }

    if let Some(cmd) = record.command.as_deref() {
        if cmd.len() > AUDIT_RECORD_MAX_BYTES {
            return serialize_jsonl(&build_truncated_summary(&record));
        }
        let redacted = redact_command(cmd, record.shell.as_deref().unwrap_or("bash"));
        record.command = Some(redacted);
    }
    if let Some(reason) = record.reason.as_deref() {
        record.reason = Some(redact_text(reason));
    }

    let line = serialize_jsonl(&record)?;
    if line.len() > AUDIT_RECORD_MAX_BYTES {
        return serialize_jsonl(&build_truncated_summary(&record));
    }
    Ok(line)
}

static CANON_DIR_LOCK_KEYS: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn resolve_audit_dir_lock_key(dir: &Path, force_refresh: bool) -> io::Result<String> {
    if !force_refresh && let Some(cached) = CANON_DIR_LOCK_KEYS.lock().get(dir).cloned() {
        return Ok(cached);
    }
    fs::create_dir_all(dir)?;
    let physical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    // Keep the key independent of the SID. TEMP and explicit audit paths can be
    // shared. A different user must still wait or time out instead of rotating
    // the same log concurrently, even though the pipe itself is user-only.
    let lock_key = physical_dir.to_string_lossy().to_ascii_lowercase();
    let mut cache = CANON_DIR_LOCK_KEYS.lock();
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(dir.to_path_buf(), lock_key.clone());
    Ok(lock_key)
}

fn append_line_locked_sync(path: &Path, line: &str, max_bytes: u64) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut lock_key = resolve_audit_dir_lock_key(dir, false)?;

    let run_locked = |key: &str| -> io::Result<()> {
        let write_body = || -> io::Result<()> {
            let open_append = || {
                retry_sharing(SHARING_RETRY_ATTEMPTS, SHARING_RETRY_BASE_MS, || {
                    OpenOptions::new()
                        .read(true)
                        .create(true)
                        .append(true)
                        .open(path)
                })
            };
            let mut file = open_append()?;
            let mut size = file.metadata()?.len();
            if size > 0 && size.saturating_add(line.len() as u64) > max_bytes {
                drop(file);
                let prev = prev_file_path_for(path);
                retry_sharing(SHARING_RETRY_ATTEMPTS, SHARING_RETRY_BASE_MS, || {
                    fs::rename(path, &prev)
                })?;
                file = open_append()?;
                size = file.metadata()?.len();
            }
            if size > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0u8; 1];
                if file.read(&mut last)? == 1 && last[0] != b'\n' {
                    file.write_all(b"\n")?;
                }
            }
            file.write_all(line.as_bytes())?;
            file.flush()
        };

        match with_named_pipe_lock(
            AUDIT_LOCK_PREFIX,
            key,
            AUDIT_LOCK_WAIT,
            AUDIT_LOCK_RETRY,
            write_body,
        ) {
            Ok(()) => Ok(()),
            Err(NamedPipeLockError::Inner(err)) => Err(err),
            Err(NamedPipeLockError::Io(err)) => Err(err),
            Err(NamedPipeLockError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for cross-process audit mutex",
            )),
        }
    };

    match run_locked(&lock_key) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Directory may have been removed externally after caching; recreate and retry once.
            lock_key = resolve_audit_dir_lock_key(dir, true)?;
            run_locked(&lock_key)
        }
        other => other,
    }
}

struct WriteCoordinator {
    tails: HashMap<String, watch::Receiver<bool>>,
    in_flight: usize,
    in_flight_tx: watch::Sender<usize>,
    in_flight_rx: watch::Receiver<usize>,
}

impl WriteCoordinator {
    fn new() -> Self {
        let (in_flight_tx, in_flight_rx) = watch::channel(0usize);
        Self {
            tails: HashMap::new(),
            in_flight: 0,
            in_flight_tx,
            in_flight_rx,
        }
    }
}

static COORDINATOR: LazyLock<Mutex<WriteCoordinator>> =
    LazyLock::new(|| Mutex::new(WriteCoordinator::new()));

struct InFlightGuard {
    key: String,
    done_tx: Option<watch::Sender<bool>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(true);
        }
        let mut coord = COORDINATOR.lock();
        coord.in_flight = coord.in_flight.saturating_sub(1);
        let remaining = coord.in_flight;
        if coord.tails.get(&self.key).is_some_and(|rx| *rx.borrow()) {
            coord.tails.remove(&self.key);
        }
        let _ = coord.in_flight_tx.send(remaining);
    }
}

fn queue_key_for(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn enqueue_audit_write(
    path: &Path,
    record: AuditRecord,
    max_bytes: u64,
    log_errors: bool,
) -> io::Result<tokio::task::JoinHandle<io::Result<()>>> {
    let line = format_audit_line(record)?;
    let key = queue_key_for(path);
    let path_owned = path.to_path_buf();

    let (prev_rx, done_tx) = {
        let mut coord = COORDINATOR.lock();
        let (tx, rx) = watch::channel(false);
        let prev = coord.tails.insert(key.clone(), rx);
        coord.in_flight += 1;
        let count = coord.in_flight;
        let _ = coord.in_flight_tx.send(count);
        (prev, tx)
    };

    // Spawn the serialized write task so dropping the caller's future never leaves a partial write
    // or stalls subsequent queued writes; `flush_audit()` tracks completion via `InFlightGuard`.
    Ok(tokio::spawn(async move {
        let _guard = InFlightGuard {
            key,
            done_tx: Some(done_tx),
        };
        if let Some(mut prev) = prev_rx {
            let _ = prev.wait_for(|&done| done).await;
        }
        let res = tokio::task::spawn_blocking(move || {
            append_line_locked_sync(&path_owned, &line, max_bytes)
        })
        .await
        .unwrap_or_else(|err| Err(io::Error::other(err.to_string())));
        if log_errors && let Err(ref err) = res {
            eprintln!("agyrs-shell: audit write failed: {err}");
        }
        res
    }))
}

/// Synchronously register an audit write with the global flush barrier before spawning its
/// background I/O task, ensuring [`flush_audit`] observes every fire-and-forget write.
pub fn spawn_audit_append(path: Option<PathBuf>, record: AuditRecord) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let resolved = path.unwrap_or_else(audit_file_path);
    if let Err(err) = enqueue_audit_write(&resolved, record, AUDIT_MAX_BYTES, true) {
        eprintln!("agyrs-shell: audit write failed: {err}");
    }
}

/// Append one [`AuditRecord`] to a specific JSONL file path, serialized per path and protected by
/// the cross-process Windows named-pipe mutex with 5 MiB rotation.
#[cfg(test)]
async fn append_audit_to(path: &Path, record: AuditRecord) -> io::Result<()> {
    enqueue_audit_write(path, record, AUDIT_MAX_BYTES, false)?
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
}

/// Wait until all queued in-process audit writes have finished flushing to disk.
pub async fn flush_audit() {
    let mut rx = {
        let coord = COORDINATOR.lock();
        if coord.in_flight == 0 {
            return;
        }
        coord.in_flight_rx.clone()
    };
    let _ = rx.wait_for(|&count| count == 0).await;
}

/// Verify audit directory writability using an exclusive temporary file probe (`create_new`),
/// following directory junctions/symlinks along the path.
pub fn check_audit_directory_writable(dir: &Path) -> AuditDirCheck {
    let mut existing = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(meta) => {
                let resolved_meta = if meta.file_type().is_symlink() {
                    match fs::metadata(&existing) {
                        Ok(m) => m,
                        Err(err) => return AuditDirCheck::err(dir, None, err.to_string()),
                    }
                } else {
                    meta
                };
                if !resolved_meta.is_dir() {
                    return AuditDirCheck::err(dir, None, "NOT_A_DIRECTORY");
                }
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent().filter(|p| *p != existing) else {
                    return AuditDirCheck::err(dir, None, err.to_string());
                };
                existing = parent.to_path_buf();
            }
            Err(err) => return AuditDirCheck::err(dir, None, err.to_string()),
        }
    }

    let probe = existing.join(format!(".agyrs-audit-probe-{}.tmp", uuid::Uuid::new_v4()));
    let probe_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|file| {
            drop(file);
            fs::remove_file(&probe)
        });
    if let Err(err) = probe_res {
        return AuditDirCheck::err(dir, Some(existing), err.to_string());
    }
    let is_exact = existing == dir;
    AuditDirCheck {
        path: dir.to_path_buf(),
        writable: is_exact.then_some(true),
        checked_directory: Some(existing),
        parent_writable: (!is_exact).then_some(true),
        error: None,
    }
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod tests;
