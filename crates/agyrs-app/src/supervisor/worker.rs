//! Worker process lifecycle, immutable executable path tracking, and SHA-256 fingerprinting.

use agyrs_core::mcp_proto::{MAX_MCP_FRAME_BYTES, ReadFrame, read_frame};
use agyrs_win32::win32::CREATE_NO_WINDOW;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const SERIAL_SHUTDOWN_DRAIN_SECS: u64 =
    agyrs_mcp::ipc::server::IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS
        + agyrs_mcp::ipc::server::IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS
        + agyrs_mcp::ipc::server::IPC_SHUTDOWN_CANCEL_GRACE_SECS
        + crate::session::SHUTDOWN_CLEANUP_TIMEOUT_SECS;

pub(crate) const WORKER_SHUTDOWN_GRACE: Duration =
    Duration::from_secs(SERIAL_SHUTDOWN_DRAIN_SECS + 2);

pub enum WorkerFrame {
    Message(Vec<u8>),
    Invalid,
    Eof,
}

pub struct WorkerReadEvent {
    pub generation: u64,
    pub frame: WorkerFrame,
}

pub fn spawn_worker_reader(
    generation: u64,
    mut stdout: BoxAsyncBufRead,
    tx: mpsc::Sender<WorkerReadEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            let frame = match read_frame(&mut stdout, &mut buf, MAX_MCP_FRAME_BYTES).await {
                Ok(ReadFrame::Eof) | Err(_) => {
                    let _ = tx
                        .send(WorkerReadEvent {
                            generation,
                            frame: WorkerFrame::Eof,
                        })
                        .await;
                    break;
                }
                Ok(ReadFrame::Invalid(_, _)) => WorkerFrame::Invalid,
                Ok(ReadFrame::Message(_)) => WorkerFrame::Message(std::mem::take(&mut buf)),
            };
            if tx
                .send(WorkerReadEvent { generation, frame })
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

pub type BoxAsyncWrite = Pin<Box<dyn AsyncWrite + Send + Unpin>>;
pub type BoxAsyncBufRead = Pin<Box<dyn AsyncBufRead + Send + Unpin>>;
pub type WorkerExitFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Live worker stdio transport and lifecycle handle owned by the supervisor loop.
pub struct WorkerIo {
    pub stdin: BoxAsyncWrite,
    pub stdout: BoxAsyncBufRead,
    pub pid: u32,
    pub sha256: Option<String>,
    pub file_stamp: Option<(u64, u128)>,
    pub shutdown: Box<dyn FnOnce(BoxAsyncWrite) -> WorkerExitFuture + Send>,
}

/// Abstract worker spawner so unit tests can drive the supervisor with mock duplex workers.
pub trait WorkerSpawner: Send + Sync {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>>;

    fn disk_stamp(&self) -> Option<(u64, u128)> {
        None
    }

    fn disk_sha256(&self) -> Option<String> {
        None
    }
}

/// Spawns `agyrs.exe mcp --hot-reload-worker ...` from the immutable startup `target_exe` path.
#[derive(Debug, Clone)]
pub struct ProcessWorkerSpawner {
    target_exe: PathBuf,
    worker_args: Vec<String>,
}

impl ProcessWorkerSpawner {
    pub fn new(target_exe: PathBuf, worker_args: Vec<String>) -> Self {
        Self {
            target_exe,
            worker_args,
        }
    }

    pub fn detect_plugin_root(&self) -> Option<PathBuf> {
        let parent = self.target_exe.parent()?;
        if parent.join("plugin.json").is_file() {
            return Some(parent.to_path_buf());
        }
        let grand = parent.parent()?;
        if grand.join("plugin.json").is_file() {
            return Some(grand.to_path_buf());
        }
        None
    }
}

impl WorkerSpawner for ProcessWorkerSpawner {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        Box::pin(async move {
            let exe_for_hash = self.target_exe.clone();
            let (file_stamp, sha256) = tokio::task::spawn_blocking(move || {
                let stamp = read_file_stamp(&exe_for_hash);
                let hash = sha256_file(&exe_for_hash).ok();
                (stamp, hash)
            })
            .await
            .unwrap_or((None, None));

            let mut cmd = tokio::process::Command::new(&self.target_exe);
            cmd.args(&self.worker_args)
                .env_remove("AGYRS_HOT_RELOAD")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .creation_flags(CREATE_NO_WINDOW);

            let mut child = cmd.spawn()?;
            let pid = child.id().unwrap_or(0);
            let child_stdin = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("worker stdin pipe missing"))?;
            let child_stdout = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("worker stdout pipe missing"))?;
            let bin_dir = self
                .target_exe
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| n.eq_ignore_ascii_case("agyrs.exe"))
                .and_then(|_| self.target_exe.parent().map(Path::to_path_buf));

            let shutdown: Box<dyn FnOnce(BoxAsyncWrite) -> WorkerExitFuture + Send> =
                Box::new(move |stdin_handle: BoxAsyncWrite| {
                    Box::pin(async move {
                        drop(stdin_handle);
                        if tokio::time::timeout(WORKER_SHUTDOWN_GRACE, child.wait())
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        }
                        if let Some(dir) = bin_dir {
                            let _ = tokio::task::spawn_blocking(move || {
                                cleanup_stale_old_binaries_in_dir(&dir);
                            })
                            .await;
                        }
                    })
                });

            Ok(WorkerIo {
                stdin: Box::pin(child_stdin),
                stdout: Box::pin(BufReader::new(child_stdout)),
                pid,
                sha256,
                file_stamp,
                shutdown,
            })
        })
    }

    fn disk_stamp(&self) -> Option<(u64, u128)> {
        read_file_stamp(&self.target_exe)
    }

    fn disk_sha256(&self) -> Option<String> {
        sha256_file(&self.target_exe).ok()
    }
}

pub fn read_file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), mtime_nanos))
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hasher
        .try_finalize()
        .map(|oid| oid.to_hex().to_string())
        .map_err(io::Error::other)
}

pub(crate) fn cleanup_stale_old_binaries_in_dir(bin_dir: &Path) {
    let Ok(entries) = fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let lower = name_str.to_ascii_lowercase();
        if lower.starts_with("agyrs.exe.old.") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_shutdown_grace_exceeds_ipc_drain_timeout() {
        let serial_drain_budget = Duration::from_secs(
            agyrs_mcp::ipc::server::IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS
                + agyrs_mcp::ipc::server::IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS
                + agyrs_mcp::ipc::server::IPC_SHUTDOWN_CANCEL_GRACE_SECS
                + crate::session::SHUTDOWN_CLEANUP_TIMEOUT_SECS,
        );
        assert_eq!(WORKER_SHUTDOWN_GRACE, Duration::from_secs(40));
        assert!(
            WORKER_SHUTDOWN_GRACE > serial_drain_budget,
            "WORKER_SHUTDOWN_GRACE ({WORKER_SHUTDOWN_GRACE:?}) must exceed serial drain+cleanup budget ({serial_drain_budget:?})"
        );
        const _: () = assert!(
            agyrs_mcp::ipc::server::IPC_SHUTDOWN_CANCEL_GRACE_SECS > 5,
            "IPC cancel grace must cover MUTATING_ROLLBACK_GRACE (5s)"
        );
    }
}
