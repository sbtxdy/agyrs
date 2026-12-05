//! Live process handle owning pipe readers, stdin delivery, bounded exit drain,
//! timeout timers, Job Object / WSL scope tree stopping, and temp-script cleanup.

mod stop;

use crate::exec::runtimes::Runtime;
use crate::exec::wsl_process::WslScopeControl;
use crate::output::{ChannelConfig, OutputChannel, RawByteTap, StreamEncoding};
use crate::shared::limits::{EXIT_DRAIN_HARD_CAP_MS, EXIT_DRAIN_MS, WSL_EXIT_WATCH_WAIT_MS};
use crate::win32::{
    CommandJob, SpawnedProcess, is_same_process_alive, process_handle_creation_time_100ns,
    terminate_process_handle, wait_process_handle,
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot, watch};

const PIPE_READ_CHUNK_BYTES: usize = 64 * 1024;
const STDIN_WRITE_CHUNK_BYTES: usize = 64 * 1024;

/// Cause of an explicit or automatic process-tree termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KillReason {
    Timeout,
    Kill,
    Shutdown,
}

impl KillReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Kill => "kill",
            Self::Shutdown => "shutdown",
        }
    }
}

impl fmt::Display for KillReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured outcome returned by [`ProcessHandle::stop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopResult {
    pub stopped: bool,
    pub already_exited: bool,
    pub method: Option<&'static str>,
    pub kill_failed: bool,
    pub hint: Option<String>,
}

mod rfc3339_utc {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(dt: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&dt.to_rfc3339_opts(SecondsFormat::Millis, true))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let raw = String::deserialize(d)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }
}

/// Terminal execution snapshot published once a process handle settles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitSnapshot {
    pub exit_code: i32,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
    pub kill_failed: bool,
    pub duration_ms: u64,
    #[serde(with = "rfc3339_utc")]
    pub ended_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Running,
    Killing,
    Draining,
    Settled,
}

#[derive(Debug)]
struct HandleState {
    lifecycle: LifecycleState,
    direct_exited: bool,
    raw_exit_code: Option<i32>,
    killed_by: Option<KillReason>,
    kill_failed: bool,
    kill_pending: bool,
    kill_queued: u64,
    kill_attempt: u64,
    stop_method: Option<&'static str>,
    requested_timeout_ms: u64,
    active_timeout_ms: u64,
    timeout_gen: u64,
    settled_snapshot: Option<ExitSnapshot>,
}

pub(crate) struct ProcessHandleArgs {
    pub spawned: SpawnedProcess,
    pub runtime: Runtime,
    pub cwd: PathBuf,
    pub merge_stderr: bool,
    pub stdout_encoding: StreamEncoding,
    pub stderr_encoding: StreamEncoding,
    pub strip_ansi: bool,
    pub spill_dir: Option<PathBuf>,
    pub stdout_tap: Option<RawByteTap>,
    pub stderr_tap: Option<RawByteTap>,
    pub stdin_bytes: Option<Vec<u8>>,
    pub temp_script: Option<PathBuf>,
    pub wsl: Option<Arc<WslScopeControl>>,
}

/// Shared handle to a launched child process, its captured output channels, Job Object / WSL
/// scope ownership, timeout timer, and drain/settlement machinery.
///
/// Internal `parking_lot::Mutex` locks guard only tiny scalar state updates and are NEVER held
/// across `.await` points.
pub struct ProcessHandle {
    pid: u32,
    creation_time_100ns: Option<u64>,
    runtime: Runtime,
    cwd: PathBuf,
    merge_stderr: bool,
    stdout: OutputChannel,
    stderr: OutputChannel,
    started_at: DateTime<Utc>,
    started_instant: Instant,
    job: Option<CommandJob>,
    wsl: Option<Arc<WslScopeControl>>,
    temp_script: Mutex<Option<PathBuf>>,
    state: Mutex<HandleState>,
    timeout_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    streams_remaining: AtomicUsize,
    readers_pending: AtomicUsize,
    streams_done_notify: Notify,
    done_tx: watch::Sender<Option<ExitSnapshot>>,
    done_rx: watch::Receiver<Option<ExitSnapshot>>,
    kill_fail_tx: watch::Sender<u64>,
    kill_fail_rx: watch::Receiver<u64>,
    stop_in_flight_tx: watch::Sender<bool>,
    stop_in_flight_rx: watch::Receiver<bool>,
    stop_mutex: tokio::sync::Mutex<()>,
}

impl fmt::Debug for ProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessHandle")
            .field("pid", &self.pid)
            .field("runtime", &self.runtime)
            .field("cwd", &self.cwd)
            .field("merge_stderr", &self.merge_stderr)
            .field("has_job", &self.job.is_some())
            .field("has_wsl", &self.wsl.is_some())
            .finish()
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        let task = self.timeout_task.lock().take();
        if let Some(handle) = task {
            handle.abort();
        }
        self.cleanup_temp_script();
    }
}

impl ProcessHandle {
    pub(crate) fn from_spawned(args: ProcessHandleArgs) -> std::io::Result<Arc<Self>> {
        let ProcessHandleArgs {
            mut spawned,
            runtime,
            cwd,
            merge_stderr,
            stdout_encoding,
            stderr_encoding,
            strip_ansi,
            spill_dir,
            stdout_tap,
            stderr_tap,
            stdin_bytes,
            temp_script,
            wsl,
        } = args;

        let stdout = OutputChannel::with_config(ChannelConfig {
            encoding: stdout_encoding,
            strip_ansi,
            spill_dir: spill_dir.clone(),
            raw_tap: stdout_tap,
            ..ChannelConfig::default()
        });
        let stderr = OutputChannel::with_config(ChannelConfig {
            encoding: stderr_encoding,
            strip_ansi,
            spill_dir,
            raw_tap: stderr_tap,
            ..ChannelConfig::default()
        });

        let stderr_file = if merge_stderr {
            stderr.finish();
            None
        } else {
            spawned.stderr.take()
        };
        let initial_streams = if stderr_file.is_some() { 2 } else { 1 };
        if !merge_stderr && stderr_file.is_none() {
            stderr.finish();
        }

        let (done_tx, done_rx) = watch::channel(None);
        let (kill_fail_tx, kill_fail_rx) = watch::channel(0u64);
        let (stop_in_flight_tx, stop_in_flight_rx) = watch::channel(false);

        let creation_time_100ns = process_handle_creation_time_100ns(&spawned.process_handle);
        let handle = Arc::new(Self {
            pid: spawned.pid,
            creation_time_100ns,
            runtime,
            cwd,
            merge_stderr,
            stdout,
            stderr,
            started_at: Utc::now(),
            started_instant: Instant::now(),
            job: spawned.job.take(),
            wsl,
            temp_script: Mutex::new(temp_script),
            state: Mutex::new(HandleState {
                lifecycle: LifecycleState::Running,
                direct_exited: false,
                raw_exit_code: None,
                killed_by: None,
                kill_failed: false,
                kill_pending: false,
                kill_queued: 0,
                kill_attempt: 0,
                stop_method: None,
                requested_timeout_ms: 0,
                active_timeout_ms: 0,
                timeout_gen: 0,
                settled_snapshot: None,
            }),
            timeout_task: Mutex::new(None),
            streams_remaining: AtomicUsize::new(initial_streams),
            readers_pending: AtomicUsize::new(initial_streams),
            streams_done_notify: Notify::new(),
            done_tx,
            done_rx,
            kill_fail_tx,
            kill_fail_rx,
            stop_in_flight_tx,
            stop_in_flight_rx,
            stop_mutex: tokio::sync::Mutex::new(()),
        });

        let proc_handle = Arc::new(spawned.process_handle);
        let abort_child = |err: std::io::Error| -> std::io::Error {
            if let Some(ref wsl) = handle.wsl {
                wsl.abort_spawn();
            }
            if let Some(ref job) = handle.job {
                let _ = job.terminate(1);
            } else {
                let _ = terminate_process_handle(&proc_handle, 1);
            }
            handle.cleanup_temp_script();
            err
        };

        // 1. Async stdin delivery thread (always closes pipe after writing; swallows BrokenPipe).
        if let Some(stdin_file) = spawned.stdin.take() {
            let payload = stdin_bytes.unwrap_or_default();
            std::thread::Builder::new()
                .name(format!("gitbash-stdin-{}", handle.pid))
                .spawn(move || write_stdin_and_close(stdin_file, payload))
                .map_err(&abort_child)?;
        }

        // 2. Stdout reader thread.
        let stdout_handle = Arc::clone(&handle);
        let stdout_file = spawned.stdout;
        std::thread::Builder::new()
            .name(format!("gitbash-out-{}", handle.pid))
            .spawn(move || pump_pipe_to_channel(stdout_file, &stdout_handle.stdout, &stdout_handle))
            .map_err(&abort_child)?;

        // 3. Stderr reader thread (when separate).
        if let Some(err_file) = stderr_file {
            let stderr_handle = Arc::clone(&handle);
            std::thread::Builder::new()
                .name(format!("gitbash-err-{}", handle.pid))
                .spawn(move || {
                    pump_pipe_to_channel(err_file, &stderr_handle.stderr, &stderr_handle)
                })
                .map_err(&abort_child)?;
        }

        // 4. Process wait thread -> async drain & settlement task.
        let (exit_tx, exit_rx) = oneshot::channel::<i32>();
        let wait_proc = Arc::clone(&proc_handle);
        let wait_pid = handle.pid;
        std::thread::Builder::new()
            .name(format!("gitbash-wait-{wait_pid}"))
            .spawn(move || {
                let code = match wait_process_handle(&wait_proc) {
                    Ok(raw) => raw as i32,
                    Err(_) => -1,
                };
                let _ = exit_tx.send(code);
            })
            .map_err(&abort_child)?;

        let settle_handle = Arc::clone(&handle);
        tokio::spawn(async move {
            let code = exit_rx.await.unwrap_or(-1);
            settle_handle.on_direct_process_exit(code).await;
        });

        Ok(handle)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Raw Windows FILETIME creation timestamp (100ns ticks) captured at process spawn to guard
    /// against PID reuse during liveness checks.
    pub fn creation_time_100ns(&self) -> Option<u64> {
        self.creation_time_100ns
    }

    /// Returns `true` only if the exact OS process instance spawned by this handle is still alive
    /// (verified via `GetProcessTimes` `CreationTime` + `WaitForSingleObject` / `GetExitCodeProcess`).
    pub fn is_os_process_alive(&self) -> bool {
        match self.creation_time_100ns {
            Some(created) => is_same_process_alive(self.pid, created),
            None => crate::win32::is_pid_alive(self.pid),
        }
    }

    pub fn runtime(&self) -> Runtime {
        self.runtime
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn merge_stderr(&self) -> bool {
        self.merge_stderr
    }

    pub fn stdout(&self) -> &OutputChannel {
        &self.stdout
    }

    pub fn stderr(&self) -> &OutputChannel {
        &self.stderr
    }

    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started_instant
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    /// Access the Windows `CommandJob` assigned to this process (used by port ownership checks).
    pub fn command_job(&self) -> Option<&CommandJob> {
        self.job.as_ref()
    }

    /// Access the WSL systemd scope controller when `runtime == Runtime::Wsl`.
    pub fn wsl_control(&self) -> Option<&Arc<WslScopeControl>> {
        self.wsl.as_ref()
    }

    pub fn is_exited(&self) -> bool {
        self.state.lock().direct_exited
    }

    pub fn is_settled(&self) -> bool {
        self.state.lock().lifecycle == LifecycleState::Settled
    }

    pub fn requested_timeout_ms(&self) -> u64 {
        self.state.lock().requested_timeout_ms
    }

    pub fn active_timeout_ms(&self) -> u64 {
        self.state.lock().active_timeout_ms
    }

    pub fn snapshot(&self) -> Option<ExitSnapshot> {
        self.state.lock().settled_snapshot.clone()
    }

    pub fn subscribe_done(&self) -> watch::Receiver<Option<ExitSnapshot>> {
        self.done_rx.clone()
    }

    /// Wait until this process handle reaches its terminal [`ExitSnapshot`].
    pub async fn wait_settled(&self) -> ExitSnapshot {
        let mut rx = self.done_rx.clone();
        if let Some(snap) = rx.borrow().clone() {
            return snap;
        }
        let _ = rx.wait_for(|v| v.is_some()).await;
        rx.borrow().clone().unwrap_or_else(|| ExitSnapshot {
            exit_code: -1,
            timed_out: false,
            killed_by: self.killed_by(),
            kill_failed: self.kill_failed(),
            duration_ms: self.elapsed_ms(),
            ended_at: Utc::now(),
        })
    }

    /// Arm (or re-arm) the process lifetime timeout timer. Zero disables the timer.
    pub fn arm_timeout(self: &Arc<Self>, duration: Duration) {
        let ms = duration.as_millis().min(u128::from(u64::MAX)) as u64;
        if ms == 0 {
            self.clear_timeout();
            return;
        }
        let (settled, my_gen) = {
            let mut st = self.state.lock();
            if st.requested_timeout_ms == 0 {
                st.requested_timeout_ms = ms;
            }
            st.active_timeout_ms = ms;
            st.timeout_gen = st.timeout_gen.wrapping_add(1);
            (st.lifecycle == LifecycleState::Settled, st.timeout_gen)
        };

        let mut task_slot = self.timeout_task.lock();
        if let Some(prev) = task_slot.take() {
            prev.abort();
        }
        if settled {
            return;
        }

        let weak = Arc::downgrade(self);
        let spawned = tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            let Some(handle) = weak.upgrade() else {
                return;
            };
            // Verify generation matches and mark `kill_pending` atomically under `state`
            // before spawning the un-abortable stop task so a racing foreground budget
            // expiry cannot observe `!is_kill_pending()` and hand off a doomed process.
            let should_stop = {
                let mut st = handle.state.lock();
                let eligible = st.timeout_gen == my_gen
                    && st.lifecycle != LifecycleState::Settled
                    && !st.direct_exited;
                if eligible {
                    st.kill_queued += 1;
                    st.kill_pending = true;
                    st.kill_failed = false;
                }
                eligible
            };
            if should_stop {
                tokio::spawn(async move {
                    let _ = handle.stop(KillReason::Timeout, 0).await;
                });
            }
        });
        *task_slot = Some(spawned);
    }

    /// Clear any active lifetime timeout (used when handing off a foreground command with only the
    /// default 120s lifetime).
    pub fn clear_timeout(&self) {
        {
            let mut st = self.state.lock();
            st.active_timeout_ms = 0;
            st.timeout_gen = st.timeout_gen.wrapping_add(1);
        }
        let prev = self.timeout_task.lock().take();
        if let Some(prev) = prev {
            prev.abort();
        }
    }

    /// Remove any temporary command script file owned by this process.
    pub fn cleanup_temp_script(&self) {
        let path = self.temp_script.lock().take();
        if let Some(script) = path
            && let Err(err) = std::fs::remove_file(&script)
            && crate::shared::win_path::is_transient_sharing_error(&err)
        {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = crate::shared::win_path::remove_file_with_retry(&script);
                });
            } else {
                let _ = crate::shared::win_path::remove_file_with_retry(&script);
            }
        }
    }

    fn total_output_bytes(&self) -> u64 {
        self.stdout
            .total_bytes()
            .saturating_add(self.stderr.total_bytes())
    }

    fn note_reader_started(&self) {
        let _ = self
            .readers_pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }

    fn note_stream_eof(&self) {
        if self.streams_remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.streams_done_notify.notify_waiters();
        }
    }

    async fn wait_for_streams_drain(&self, idle_budget: Duration, hard_cap: Duration) {
        let streams_done = || self.streams_remaining.load(Ordering::Acquire) == 0;
        if streams_done() {
            return;
        }
        let hard_deadline = tokio::time::Instant::now() + hard_cap;
        let mut last_bytes = self.total_output_bytes();
        let mut idle_deadline = (tokio::time::Instant::now() + idle_budget).min(hard_deadline);
        loop {
            let mut notified = std::pin::pin!(self.streams_done_notify.notified());
            notified.as_mut().enable();
            if streams_done() || tokio::time::Instant::now() >= hard_deadline {
                return;
            }
            let tick_until = idle_deadline.min(hard_deadline);
            tokio::select! {
                biased;
                () = &mut notified => {
                    if streams_done() {
                        return;
                    }
                }
                () = tokio::time::sleep_until(tick_until) => {
                    let cur_bytes = self.total_output_bytes();
                    let now = tokio::time::Instant::now();
                    if (cur_bytes > last_bytes || self.should_keep_draining()) && now < hard_deadline {
                        last_bytes = cur_bytes;
                        idle_deadline = (now + idle_budget).min(hard_deadline);
                    } else {
                        return;
                    }
                }
            }
        }
    }

    async fn on_direct_process_exit(&self, exit_code: i32) {
        {
            let mut st = self.state.lock();
            st.direct_exited = true;
            st.raw_exit_code = Some(exit_code);
            if st.lifecycle == LifecycleState::Running {
                st.lifecycle = LifecycleState::Draining;
            }
        }
        if let Some(ref wsl) = self.wsl {
            wsl.notify_shell_exited();
        }
        // Wait until an in-flight graceful stop releases before cutting off stream drain.
        let mut in_flight_rx = self.stop_in_flight_rx.clone();
        if *in_flight_rx.borrow() {
            let _ = in_flight_rx.wait_for(|active| !*active).await;
        }
        if self.is_settled() {
            return;
        }
        let wsl_wait = async {
            if let Some(ref wsl) = self.wsl {
                wsl.wait_exit_watch(Duration::from_millis(WSL_EXIT_WATCH_WAIT_MS))
                    .await;
            }
        };
        tokio::join!(
            self.wait_for_streams_drain(
                Duration::from_millis(EXIT_DRAIN_MS),
                Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS),
            ),
            wsl_wait,
        );
        self.finalize_settlement(Some(exit_code));
    }

    fn finalize_settlement(&self, observed_code: Option<i32>) {
        // Flush and seal output channels before publishing the terminal snapshot.
        self.stdout.flush_spill();
        self.stderr.flush_spill();
        self.stdout.finish();
        self.stderr.finish();
        self.cleanup_temp_script();

        let snapshot = {
            let mut st = self.state.lock();
            if st.settled_snapshot.is_some() {
                return;
            }
            st.lifecycle = LifecycleState::Settled;
            st.kill_pending = false;
            let exit_code = if st.killed_by.is_some() {
                -1
            } else {
                observed_code.or(st.raw_exit_code).unwrap_or(-1)
            };
            let snap = ExitSnapshot {
                exit_code,
                timed_out: st.killed_by == Some(KillReason::Timeout),
                killed_by: st.killed_by,
                kill_failed: st.kill_failed,
                duration_ms: self.elapsed_ms(),
                ended_at: Utc::now(),
            };
            st.settled_snapshot = Some(snap.clone());
            snap
        };

        let prev = self.timeout_task.lock().take();
        if let Some(prev) = prev {
            prev.abort();
        }

        let _ = self.done_tx.send(Some(snapshot));
    }
}

fn write_stdin_and_close(mut file: File, bytes: Vec<u8>) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + STDIN_WRITE_CHUNK_BYTES).min(bytes.len());
        match file.write(&bytes[offset..end]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // Child may exit early (e.g. syntax error or `head -n 1`) -> swallow BrokenPipe cleanly.
            Err(_) => break,
        }
    }
    let _ = file.flush();
    drop(file);
}

fn pump_pipe_to_channel(mut file: File, channel: &OutputChannel, handle: &ProcessHandle) {
    handle.note_reader_started();
    let mut buf = vec![0u8; PIPE_READ_CHUNK_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => channel.push(&buf[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    channel.finish();
    handle.note_stream_eof();
}

#[cfg(test)]
#[path = "process_handle_tests.rs"]
mod tests;
