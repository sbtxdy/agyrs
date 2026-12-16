//! Worker process lifecycle, immutable executable path tracking, and SHA-256 fingerprinting.

use agyrs_core::mcp_proto::{MAX_MCP_FRAME_BYTES, ReadFrame, read_frame};
use agyrs_win32::win32::{CREATE_NO_WINDOW, file_change_stamp};
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

const SERIAL_SHUTDOWN_DRAIN_SECS: u64 = agyrs_core::mcp_proto::MCP_REQUEST_DRAIN_TIMEOUT.as_secs()
    + agyrs_core::mcp_proto::MCP_OUTPUT_DRAIN_TIMEOUT.as_secs()
    + agyrs_mcp::ipc::server::IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS
    + agyrs_mcp::ipc::server::IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS
    + agyrs_mcp::ipc::server::IPC_SHUTDOWN_CANCEL_GRACE_SECS
    + crate::session::SHUTDOWN_CLEANUP_TIMEOUT_SECS;

pub(crate) const WORKER_SHUTDOWN_GRACE: Duration =
    Duration::from_secs(SERIAL_SHUTDOWN_DRAIN_SECS + 2);

pub enum WorkerFrame {
    Message(Vec<u8>),
    Invalid,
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
                // The supervisor observes completion independently of the bounded
                // data channel, then consumes its tail before classifying failures.
                Ok(ReadFrame::Eof) | Err(_) => break,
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
pub type WorkerShutdown = Pin<Box<dyn Future<Output = ()> + Send>>;
/// Volume, file ID and change time distinguish same-size replacements with a preserved mtime.
pub type FileStamp = [u64; 3];

/// Start the deadline once, when the input pipe closes. Joining the supervisor later
/// neither shortens the grace period nor grants another one. A timed-out process is
/// killed by the child handle's kill_on_drop setting.
pub(super) fn schedule_shutdown(tasks: &mut JoinSet<()>, pid: u32, shutdown: WorkerShutdown) {
    let deadline = Instant::now() + WORKER_SHUTDOWN_GRACE;
    tasks.spawn(async move {
        if tokio::time::timeout_at(deadline, shutdown).await.is_err() {
            eprintln!("Warning: worker {pid} exceeded its shutdown deadline [effects: unknown]");
        }
    });
}

/// Live worker stdio transport and lifecycle handle owned by the supervisor loop.
pub struct WorkerIo {
    pub stdin: BoxAsyncWrite,
    pub stdout: BoxAsyncBufRead,
    pub pid: u32,
    pub ipc_starts_paused: bool,
    pub sha256: Option<String>,
    pub file_stamp: Option<FileStamp>,
    pub shutdown: WorkerShutdown,
}

/// Abstract worker spawner so unit tests can drive the supervisor with mock duplex workers.
pub trait WorkerSpawner: Send + Sync {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>>;

    fn spawn_candidate(
        &self,
        _expected: Option<String>,
    ) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        self.spawn_worker()
    }

    fn codex_version(&self) -> Option<&str> {
        None
    }

    fn codex_root(&self) -> Option<&Path> {
        None
    }

    fn codex_target(&self, _version: &str, _sha: &str) -> Result<Arc<dyn WorkerSpawner>, String> {
        Err("worker does not support Codex version changes".into())
    }

    fn disk_stamp(&self) -> Option<FileStamp> {
        None
    }

    fn disk_sha256(&self) -> Option<String> {
        None
    }

    /// Run on the blocking pool. Never attribute a digest to a different worker image
    /// if sync renamed/replaced the target while the hash was pending or in progress.
    fn sha256_at(&self, stamp: FileStamp) -> Option<String> {
        if self.disk_stamp() != Some(stamp) {
            return None;
        }
        let digest = self.disk_sha256()?;
        (self.disk_stamp() == Some(stamp)).then_some(digest)
    }
}

/// The persistent spawner carries a package path. A SHA belongs to one launch only.
#[derive(Debug, Clone)]
pub struct ProcessWorkerSpawner {
    target_exe: PathBuf,
    worker_args: Vec<String>,
    codex_cache: Option<PathBuf>,
}

impl ProcessWorkerSpawner {
    pub fn new(target_exe: PathBuf, worker_args: Vec<String>) -> Self {
        let codex_cache = super::codex::managed_cache(&target_exe);
        let target_exe = if codex_cache.is_some() {
            agyrs_core::paths::canonicalize_best_effort(&target_exe)
        } else {
            target_exe
        };
        Self {
            codex_cache,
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
        if self.codex_cache.is_some() || grand.join("plugin.json").is_file() {
            return Some(grand.to_path_buf());
        }
        None
    }
}

impl WorkerSpawner for ProcessWorkerSpawner {
    fn codex_version(&self) -> Option<&str> {
        self.codex_root()?.file_name()?.to_str()
    }

    fn codex_root(&self) -> Option<&Path> {
        self.codex_cache.as_ref()?;
        self.target_exe.ancestors().nth(2)
    }

    fn codex_target(&self, version: &str, sha: &str) -> Result<Arc<dyn WorkerSpawner>, String> {
        super::codex::validate(version, Some(sha))?;
        let cache = self
            .codex_cache
            .as_ref()
            .ok_or("not a managed Codex supervisor")?;
        Ok(Arc::new(Self {
            target_exe: cache.join(version).join("bin/agyrs.exe"),
            ..self.clone()
        }))
    }

    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        self.spawn_candidate(None)
    }

    fn spawn_candidate(
        &self,
        expected: Option<String>,
    ) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        Box::pin(async move {
            let mut cmd = tokio::process::Command::new(&self.target_exe);
            cmd.args(&self.worker_args)
                .env_remove("AGYRS_HOT_RELOAD")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .creation_flags(CREATE_NO_WINDOW);
            agyrs_mcp::ipc::broker::configure_worker(&mut cmd);

            // Keep the verified image and all its package directories stable through CreateProcess.
            let (_pins, sha256) = if let Some(cache) = self.codex_cache.clone() {
                let exe = self.target_exe.clone();
                tokio::task::spawn_blocking(move || super::codex::pin_image(&cache, &exe, expected))
                    .await??
            } else if expected.is_some() {
                return Err(io::Error::other("missing Codex cache"));
            } else {
                (Vec::new(), None)
            };
            let before = self.disk_stamp();
            let mut child = cmd.spawn()?;
            let file_stamp = before.filter(|_| self.disk_stamp() == before);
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

            let shutdown: WorkerShutdown = Box::pin(async move {
                if let Err(err) = child.wait().await {
                    eprintln!("Warning: failed to wait for worker {pid}: {err}");
                }
                if let Some(dir) = bin_dir {
                    let _ = tokio::task::spawn_blocking(move || {
                        cleanup_stale_old_binaries_in_dir(&dir);
                    })
                    .await;
                }
            });

            Ok(WorkerIo {
                stdin: Box::pin(child_stdin),
                stdout: Box::pin(BufReader::new(child_stdout)),
                pid,
                ipc_starts_paused: self.worker_args.iter().any(|arg| arg == "--ipc"),
                sha256,
                file_stamp,
                shutdown,
            })
        })
    }

    fn disk_stamp(&self) -> Option<FileStamp> {
        file_change_stamp(&fs::File::open(&self.target_exe).ok()?)
    }

    fn disk_sha256(&self) -> Option<String> {
        agyrs_core::rev::sha256_file(&self.target_exe).ok()
    }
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
            agyrs_core::mcp_proto::MCP_REQUEST_DRAIN_TIMEOUT.as_secs()
                + agyrs_core::mcp_proto::MCP_OUTPUT_DRAIN_TIMEOUT.as_secs()
                + agyrs_mcp::ipc::server::IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS
                + agyrs_mcp::ipc::server::IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS
                + agyrs_mcp::ipc::server::IPC_SHUTDOWN_CANCEL_GRACE_SECS
                + crate::session::SHUTDOWN_CLEANUP_TIMEOUT_SECS,
        );
        assert_eq!(WORKER_SHUTDOWN_GRACE, Duration::from_secs(48));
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
