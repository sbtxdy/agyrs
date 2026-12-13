//! Disk spill file management and ownership-aware garbage collection for temporary
//! `.log` and script files.

use crate::shared::limits::SPILL_TOTAL_CAP_BYTES;
use crate::shared::win_path::{is_symlink_or_reparse_point, remove_file_with_retry, retry_sharing};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};

pub const SPILL_MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
pub const DEAD_OWNER_MAX_AGE_MS: u64 = 10 * 60 * 1000;
const PID_REUSE_JITTER_MS: u64 = 2_000;
const SPILL_WRITE_BUF_BYTES: usize = 64 * 1024;

static SPILL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(\d+)-)?(cmd-)?(\d{13,})-[a-fA-F\d]{8}\.(log|sh|ps1|py)$")
        .expect("static spill filename regex must compile")
});

/// Root directory for output spills and temporary command scripts.
pub fn spill_root_dir() -> PathBuf {
    std::env::temp_dir().join("agyrs-shell")
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

fn metadata_mtime_ms(meta: &Metadata) -> Result<u64, String> {
    let modified = meta
        .modified()
        .map_err(|e| format!("failed to read mtime: {e}"))?;
    let dur = modified
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("mtime predates UNIX_EPOCH: {e}"))?;
    Ok(dur.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Parsed ownership metadata encoded in a spill or temporary script filename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillNameInfo {
    pub owner_pid: Option<u32>,
    pub created_ms: u64,
    pub is_script: bool,
}

/// Parse a managed spill or temporary script filename (`{pid}-{ms}-{nonce}.log` or `{pid}-cmd-{ms}-{nonce}.{sh|ps1|py}`).
pub fn parse_spill_filename(name: &str) -> Option<SpillNameInfo> {
    let caps = SPILL_NAME_RE.captures(name)?;
    let has_cmd = caps.get(2).is_some();
    let ext = caps.get(4)?.as_str();
    let is_script = ext != "log";
    if has_cmd != is_script {
        return None;
    }
    let owner_pid = match caps.get(1) {
        Some(m) => {
            let s = m.as_str();
            let pid: u32 = s.parse().ok()?;
            if pid == 0 || pid.to_string() != s {
                return None;
            }
            Some(pid)
        }
        None => None,
    };
    let created_ms: u64 = caps.get(3)?.as_str().parse().ok()?;
    Some(SpillNameInfo {
        owner_pid,
        created_ms,
        is_script,
    })
}

fn generate_nonce_hex() -> String {
    let raw = Uuid::new_v4();
    let bytes = raw.as_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn open_exclusive_write(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Write a temporary over-long command script inside `spill_root_dir()`.
pub fn write_command_script(extension: &str, source: &str) -> Result<PathBuf, String> {
    write_command_script_in_dir(&spill_root_dir(), extension, source)
}

pub fn write_command_script_in_dir(
    dir: &Path,
    extension: &str,
    source: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Could not write the temporary script: {e}"))?;
    let file_name = format!(
        "{}-cmd-{}-{}.{}",
        std::process::id(),
        now_epoch_ms(),
        generate_nonce_hex(),
        extension
    );
    let path = dir.join(file_name);
    let mut file = open_exclusive_write(&path)
        .map_err(|e| format!("Could not write the temporary script: {e}"))?;
    if let Err(err) = file
        .write_all(source.as_bytes())
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = remove_file_with_retry(&path);
        return Err(format!("Could not write the temporary script: {err}"));
    }
    Ok(path)
}

#[derive(Debug)]
struct CachedReadHandle {
    file: Arc<File>,
    creation_time: u64,
}

/// Manages one optional capped disk spill file for a single `OutputChannel`.
#[derive(Debug)]
pub struct SpillSink {
    dir: PathBuf,
    spill_cap: u64,
    path: Option<PathBuf>,
    writer: Option<BufWriter<File>>,
    cached_reader: Option<CachedReadHandle>,
    bytes_written: u64,
    truncated: bool,
    error: Option<String>,
}

impl SpillSink {
    pub fn new_in_dir(dir: PathBuf, spill_cap: u64) -> Self {
        Self {
            dir,
            spill_cap,
            path: None,
            writer: None,
            cached_reader: None,
            bytes_written: 0,
            truncated: false,
            error: None,
        }
    }

    fn fail(&mut self, err: &dyn std::fmt::Display) {
        if self.error.is_some() {
            return;
        }
        self.error = Some(format!("[output spill failed] {err}"));
        self.truncated = true;
        self.writer = None;
        self.cached_reader = None;
        if let Some(path) = self.path.as_deref() {
            let _ = remove_file_with_retry(path);
        }
    }

    /// Lazily create and open the spill file on disk. Returns true when open and writable.
    pub fn open(&mut self) -> bool {
        if self.writer.is_some() {
            return true;
        }
        if self.error.is_some() {
            return false;
        }
        if let Err(err) = fs::create_dir_all(&self.dir) {
            self.fail(&err);
            return false;
        }
        let file_name = format!(
            "{}-{}-{}.log",
            std::process::id(),
            now_epoch_ms(),
            generate_nonce_hex()
        );
        let path = self.dir.join(file_name);
        let file = match open_exclusive_write(&path) {
            Ok(f) => f,
            Err(err) => {
                self.fail(&err);
                return false;
            }
        };
        self.path = Some(path);
        self.writer = Some(BufWriter::with_capacity(SPILL_WRITE_BUF_BYTES, file));
        true
    }

    /// Write raw bytes into the spill file up to `spill_cap`.
    pub fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.error.is_some() || self.truncated {
            return;
        }
        if self.writer.is_none() && !self.open() {
            return;
        }
        let room = self.spill_cap.saturating_sub(self.bytes_written);
        if room == 0 {
            self.truncated = true;
            return;
        }
        let to_write = (bytes.len() as u64).min(room) as usize;
        let slice = &bytes[..to_write];
        let write_result = match self.writer.as_mut() {
            Some(w) => w.write_all(slice),
            None => return,
        };
        match write_result {
            Ok(()) => {
                self.bytes_written += to_write as u64;
                if to_write < bytes.len() {
                    self.truncated = true;
                }
            }
            Err(err) => {
                self.fail(&err);
            }
        }
    }

    pub fn flush(&mut self) {
        if let Some(w) = self.writer.as_mut()
            && let Err(err) = w.flush()
        {
            self.fail(&err);
        }
    }

    pub fn finish(&mut self) {
        self.flush();
        self.writer = None;
    }

    pub fn remove_file(&mut self) {
        self.writer = None;
        self.cached_reader = None;
        if let Some(path) = self.path.as_deref() {
            let _ = remove_file_with_retry(path);
        }
    }

    pub fn path(&self) -> Option<&Path> {
        if self.error.is_some() {
            None
        } else {
            self.path.as_deref()
        }
    }

    pub fn bytes_written(&self) -> u64 {
        if self.error.is_some() {
            0
        } else {
            self.bytes_written
        }
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn require_path(&self) -> Result<&Path, String> {
        self.path().ok_or_else(|| {
            self.error
                .clone()
                .unwrap_or_else(|| "spill file is unavailable".to_string())
        })
    }

    fn open_spill_file(path: &Path) -> Result<(File, Metadata), String> {
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        let mut opts = OpenOptions::new();
        opts.read(true);
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        let file = opts.open(path).map_err(|e| format_read_error(path, &e))?;
        let meta = file.metadata().map_err(|e| format_read_error(path, &e))?;
        Ok((file, meta))
    }

    /// Flush buffered writes and return a reusable [`SpillReader`] pinned to the current file length.
    ///
    /// Reuses a single `FILE_SHARE_DELETE` read handle across calls once opened, validating path
    /// health via lightweight `fs::metadata` (`GetFileAttributesExW`) so sequential `log_read`
    /// paging avoids per-page `CreateFileW` / AV open scans while still detecting vanished files.
    pub fn open_reader(&mut self) -> Result<SpillReader, String> {
        if let Some(err) = self.error.as_deref() {
            return Err(err.to_string());
        }
        self.flush();
        let path = self.require_path()?.to_path_buf();

        if let Some(ref cached) = self.cached_reader {
            if let Ok(meta) = fs::metadata(&path)
                && meta.creation_time() == cached.creation_time
            {
                return Ok(SpillReader {
                    path,
                    file: Arc::clone(&cached.file),
                    len: meta.len(),
                });
            }
            // Release cached handle so NTFS completes any pending unlink before re-probing.
            self.cached_reader = None;
        }

        let (file, meta) = Self::open_spill_file(&path)?;
        let len = meta.len();
        let shared = Arc::new(file);
        self.cached_reader = Some(CachedReadHandle {
            file: Arc::clone(&shared),
            creation_time: meta.creation_time(),
        });
        Ok(SpillReader {
            path,
            file: shared,
            len,
        })
    }

    /// Check that the spill file still exists and return its current byte length.
    /// Releases any cached read handle on metadata failure so NTFS delete-pending settles to `NotFound`.
    pub fn stat_len(&mut self) -> Result<u64, String> {
        let path = self.require_path()?.to_path_buf();
        match fs::metadata(&path) {
            Ok(meta) => Ok(meta.len()),
            Err(first_err) => {
                if self.cached_reader.take().is_some() {
                    return fs::metadata(&path)
                        .map(|m| m.len())
                        .map_err(|e| format_read_error(&path, &e));
                }
                Err(format_read_error(&path, &first_err))
            }
        }
    }
}

/// Single-handle reader over a [`SpillSink`] snapshot.
/// On Windows uses stateless `FileExt::seek_read` over a shared handle (zero seek syscalls).
#[derive(Debug)]
pub struct SpillReader {
    path: PathBuf,
    file: Arc<File>,
    len: u64,
}

impl SpillReader {
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Read up to `dst.len()` bytes at `start` into a pre-allocated buffer without zero-filling.
    pub fn read_at_slice(&mut self, start: u64, dst: &mut [u8]) -> Result<usize, String> {
        if start >= self.len || dst.is_empty() {
            return Ok(0);
        }
        let want = (self.len - start).min(dst.len() as u64) as usize;
        let mut read_total = 0usize;
        while read_total < want {
            let off = start.saturating_add(read_total as u64);
            match self.file.seek_read(&mut dst[read_total..want], off) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format_read_error(&self.path, &e)),
            }
        }
        Ok(read_total)
    }

    pub fn read_at_into(
        &mut self,
        start: u64,
        max_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        out.clear();
        if start >= self.len || max_len == 0 {
            return Ok(());
        }
        let want = (self.len - start).min(max_len as u64) as usize;
        out.resize(want, 0);
        match self.read_at_slice(start, out) {
            Ok(n) => {
                out.truncate(n);
                Ok(())
            }
            Err(err) => {
                out.clear();
                Err(err)
            }
        }
    }
}

fn format_read_error(path: &Path, err: &io::Error) -> String {
    if err.kind() == ErrorKind::NotFound {
        format!("spill log disappeared: {}", path.display())
    } else {
        format!("spill log unreadable: {} ({err})", path.display())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillCleanError {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillCleanReport {
    pub spill_dir: PathBuf,
    pub removed: usize,
    pub removed_bytes: u64,
    pub total_bytes: u64,
    pub cap_bytes: u64,
    pub errors: Vec<SpillCleanError>,
}

impl SpillCleanReport {
    fn push_error(&mut self, path: &Path, message: impl Into<String>) {
        self.errors.push(SpillCleanError {
            path: path.display().to_string(),
            message: message.into(),
        });
    }
}

/// Garbage-collect expired or over-budget files in `spill_root_dir()`.
/// Files owned by other live processes are strictly skipped.
pub fn clean_spill_dir(force: bool) -> SpillCleanReport {
    clean_spill_dir_at(&spill_root_dir(), force)
}

pub(crate) fn maybe_spawn_auto_spill_gc() {
    static LAST_AUTO_SPILL_GC_MS: AtomicU64 = AtomicU64::new(0);
    const AUTO_SPILL_GC_INTERVAL_MS: u64 = 10 * 60 * 1_000;
    let now_ms = now_epoch_ms();
    let prev = LAST_AUTO_SPILL_GC_MS.load(Ordering::Relaxed);
    if prev != 0 && now_ms.saturating_sub(prev) < AUTO_SPILL_GC_INTERVAL_MS {
        return;
    }
    if LAST_AUTO_SPILL_GC_MS
        .compare_exchange(prev, now_ms.max(1), Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        rt.spawn_blocking(clean_orphaned_spill_dir);
    }
}

/// Automatic background GC for MCP sessions: enforces `SPILL_TOTAL_CAP_BYTES` and dead-owner
/// expiration while leaving files owned by this live server process untouched.
pub fn clean_orphaned_spill_dir() -> SpillCleanReport {
    clean_spill_dir_at_with_policy(
        &spill_root_dir(),
        false,
        true,
        now_epoch_ms(),
        SPILL_TOTAL_CAP_BYTES,
        crate::win32::is_owned_pid_alive,
        crate::win32::process_start_ms,
    )
}

pub fn clean_spill_dir_at(dir: &Path, force: bool) -> SpillCleanReport {
    clean_spill_dir_at_with(
        dir,
        force,
        now_epoch_ms(),
        SPILL_TOTAL_CAP_BYTES,
        crate::win32::is_owned_pid_alive,
        crate::win32::process_start_ms,
    )
}

struct CleanCandidate {
    path: PathBuf,
    bytes: u64,
    modified_ms: u64,
    dead_owner: bool,
}

/// Deterministic spill garbage collection entry point accepting custom clock, budget, and liveness probes.
pub fn clean_spill_dir_at_with<FAlive: Fn(u32) -> bool, FStart: Fn(u32) -> Option<u64>>(
    dir: &Path,
    force: bool,
    now_ms: u64,
    cap_bytes: u64,
    is_alive: FAlive,
    start_ms: FStart,
) -> SpillCleanReport {
    clean_spill_dir_at_with_policy(dir, force, false, now_ms, cap_bytes, is_alive, start_ms)
}

fn clean_spill_dir_at_with_policy<FAlive: Fn(u32) -> bool, FStart: Fn(u32) -> Option<u64>>(
    dir: &Path,
    force: bool,
    skip_current_pid: bool,
    now_ms: u64,
    cap_bytes: u64,
    is_alive: FAlive,
    start_ms: FStart,
) -> SpillCleanReport {
    let mut report = SpillCleanReport {
        spill_dir: dir.to_path_buf(),
        removed: 0,
        removed_bytes: 0,
        total_bytes: 0,
        cap_bytes,
        errors: Vec::new(),
    };

    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return report,
        Err(e) => {
            report.push_error(dir, e.to_string());
            return report;
        }
    };
    if is_symlink_or_reparse_point(&dir_meta) {
        report.push_error(dir, "refusing to clean symlinked or reparse spill dir");
        return report;
    }
    if !dir_meta.is_dir() {
        report.push_error(dir, "spill directory is not a directory");
        return report;
    }

    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return report,
        Err(e) => {
            report.push_error(dir, e.to_string());
            return report;
        }
    };

    let normal_cutoff = now_ms.saturating_sub(SPILL_MAX_AGE_MS);
    let dead_cutoff = now_ms.saturating_sub(DEAD_OWNER_MAX_AGE_MS);
    let current_pid = std::process::id();

    let mut owners: HashMap<u32, (bool, Option<u64>)> = HashMap::new();
    let mut candidates: Vec<CleanCandidate> = Vec::new();

    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                report.push_error(dir, e.to_string());
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(info) = parse_spill_filename(name_str) else {
            continue;
        };
        let full = entry.path();
        let meta = match retry_sharing(4, 5, || fs::symlink_metadata(&full)) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                report.push_error(&full, e.to_string());
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        let bytes = meta.len();
        let mtime_ms = match metadata_mtime_ms(&meta) {
            Ok(ms) => ms,
            Err(message) => {
                report.push_error(&full, message);
                continue;
            }
        };
        report.total_bytes = report.total_bytes.saturating_add(bytes);

        if skip_current_pid && info.owner_pid == Some(current_pid) {
            continue;
        }
        let foreign_pid = info.owner_pid.filter(|&pid| pid != current_pid);
        let dead_owner = if let Some(pid) = foreign_pid {
            let (alive, proc_start) = *owners.entry(pid).or_insert_with(|| {
                let alive = is_alive(pid);
                let start = if alive { start_ms(pid) } else { None };
                (alive, start)
            });
            // Windows reuses PIDs aggressively: if both filename creation time and
            // file mtime predate the live PID's start time (allowing 2s clock jitter),
            // the original owner exited and the PID was reused.
            let reused = alive
                && proc_start.is_some_and(|ps| {
                    mtime_ms.saturating_add(PID_REUSE_JITTER_MS) < ps
                        && info.created_ms.saturating_add(PID_REUSE_JITTER_MS) < ps
                });
            if alive && !reused {
                continue;
            }
            true
        } else {
            false
        };

        candidates.push(CleanCandidate {
            path: full,
            bytes,
            modified_ms: mtime_ms,
            dead_owner,
        });
    }

    candidates.sort_by(|a, b| {
        a.modified_ms
            .cmp(&b.modified_ms)
            .then_with(|| a.path.cmp(&b.path))
    });

    for cand in candidates {
        let cutoff = if cand.dead_owner {
            dead_cutoff
        } else {
            normal_cutoff
        };
        let expired = cand.modified_ms < cutoff || (force && cand.dead_owner);
        if !expired && report.total_bytes <= cap_bytes {
            continue;
        }
        match retry_sharing(4, 5, || fs::remove_file(&cand.path)) {
            Ok(()) => {
                report.removed += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(cand.bytes);
                report.total_bytes = report.total_bytes.saturating_sub(cand.bytes);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                report.total_bytes = report.total_bytes.saturating_sub(cand.bytes);
            }
            Err(e) => report.push_error(&cand.path, e.to_string()),
        }
    }

    report
}

#[cfg(test)]
#[path = "spill_tests.rs"]
mod tests;
