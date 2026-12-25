//! Live process handle owning pipe readers, stdin delivery, bounded exit drain,
//! timeout timers, Job Object tree stopping, and temp-script cleanup.

mod iocp;
mod stdin;
mod stop;

use crate::exec::failure_hint::FailureHintSettings;
use crate::exec::runtimes::Runtime;
use crate::output::{ChannelConfig, OutputChannel, RawByteTap, StreamEncoding};
use crate::shared::limits::{EXIT_DRAIN_HARD_CAP_MS, EXIT_DRAIN_MS};
use crate::win32::{
    CommandJob, JobWatchRegistration, PipeRegistration, SpawnedProcess, terminate_process_handle,
};
use iocp::{register_pipe_watch, watch_process_exit};
use jiff::Timestamp;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};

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
    use jiff::{Timestamp, fmt::temporal::DateTimeParser};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(time: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{time:.3}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        let raw = String::deserialize(deserializer)?;
        DateTimeParser::new()
            .parse_timestamp(raw)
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
    pub ended_at: Timestamp,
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
}

/// Shared handle to a launched child process, its captured output channels, Job Object
/// ownership, timeout timer, and drain/settlement machinery.
///
/// Internal `parking_lot::Mutex` locks guard only tiny scalar state updates and are NEVER held
/// across `.await` points.
pub struct ProcessHandle {
    pid: u32,
    runtime: Runtime,
    pub(super) failure_hints: FailureHintSettings,
    cwd: PathBuf,
    merge_stderr: bool,
    stdout: OutputChannel,
    stderr: OutputChannel,
    started_at: Timestamp,
    started_instant: Instant,
    job: Option<CommandJob>,
    pipe_guards: Mutex<Vec<PipeRegistration>>,
    job_watch: Mutex<Option<JobWatchRegistration>>,
    temp_script: Mutex<Option<PathBuf>>,
    state: Mutex<HandleState>,
    timeout_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    streams_remaining: AtomicUsize,
    readers_pending: AtomicUsize,
    blocking_pushes_in_flight: AtomicUsize,
    streams_done_notify: Notify,
    blocking_pushes_done: Notify,
    done_tx: watch::Sender<Option<ExitSnapshot>>,
    done_rx: watch::Receiver<Option<ExitSnapshot>>,
    kill_fail_tx: watch::Sender<u64>,
    kill_fail_rx: watch::Receiver<u64>,
    stop_in_flight_tx: watch::Sender<bool>,
    stop_in_flight_rx: watch::Receiver<bool>,
    stop_gate: stop::StopGate,
}

impl fmt::Debug for ProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessHandle")
            .field("pid", &self.pid)
            .field("runtime", &self.runtime)
            .field("cwd", &self.cwd)
            .field("merge_stderr", &self.merge_stderr)
            .field("has_job", &self.job.is_some())
            .finish()
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        let task = self.timeout_task.lock().take();
        if let Some(handle) = task {
            handle.abort();
        }
        self.release_iocp_registrations();
        self.cleanup_temp_script();
    }
}

impl ProcessHandle {
    #[cfg(test)]
    pub(crate) fn from_spawned(args: ProcessHandleArgs) -> std::io::Result<Arc<Self>> {
        Self::from_spawned_with_hints(args, FailureHintSettings::default())
    }

    pub(super) fn from_spawned_with_hints(
        args: ProcessHandleArgs,
        failure_hints: FailureHintSettings,
    ) -> std::io::Result<Arc<Self>> {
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

        let stderr_pipe = if merge_stderr {
            stderr.finish();
            None
        } else {
            spawned.stderr.take()
        };
        let initial_streams = if stderr_pipe.is_some() { 2 } else { 1 };
        if !merge_stderr && stderr_pipe.is_none() {
            stderr.finish();
        }

        let (done_tx, done_rx) = watch::channel(None);
        let (kill_fail_tx, kill_fail_rx) = watch::channel(0u64);
        let (stop_in_flight_tx, stop_in_flight_rx) = watch::channel(false);

        let handle = Arc::new(Self {
            pid: spawned.pid,
            runtime,
            failure_hints,
            cwd,
            merge_stderr,
            stdout,
            stderr,
            started_at: Timestamp::now(),
            started_instant: Instant::now(),
            job: spawned.job.take(),
            pipe_guards: Mutex::new(Vec::with_capacity(initial_streams)),
            job_watch: Mutex::new(None),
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
            blocking_pushes_in_flight: AtomicUsize::new(0),
            streams_done_notify: Notify::new(),
            blocking_pushes_done: Notify::new(),
            done_tx,
            done_rx,
            kill_fail_tx,
            kill_fail_rx,
            stop_in_flight_tx,
            stop_in_flight_rx,
            stop_gate: stop::StopGate::default(),
        });

        let proc_handle = Arc::new(spawned.process_handle);
        let abort_child = |err: std::io::Error| -> std::io::Error {
            handle.release_iocp_registrations();
            if let Some(ref job) = handle.job {
                let _ = job.terminate(1);
            } else {
                let _ = terminate_process_handle(&proc_handle, 1);
            }
            handle.cleanup_temp_script();
            err
        };

        let rt = tokio::runtime::Handle::try_current().ok();

        // 1. Only ordinary executions use the one-shot writer thread.
        if let Some(stdin_file) = spawned.stdin.take() {
            let payload = stdin_bytes.unwrap_or_default();
            std::thread::Builder::new()
                .name(format!("agyrs-stdin-{}", handle.pid))
                .spawn(move || stdin::write_stdin_and_close(stdin_file, payload))
                .map_err(&abort_child)?;
        }

        // 2. Register stdout (and separate stderr) overlapped pipes on the shared IOCP reactor.
        let stdout_guard = register_pipe_watch(
            spawned.stdout,
            handle.stdout.clone(),
            Arc::downgrade(&handle),
            rt.clone(),
        )
        .map_err(&abort_child)?;
        handle.pipe_guards.lock().push(stdout_guard);

        if let Some(err_pipe) = stderr_pipe {
            let stderr_guard = register_pipe_watch(
                err_pipe,
                handle.stderr.clone(),
                Arc::downgrade(&handle),
                rt.clone(),
            )
            .map_err(&abort_child)?;
            handle.pipe_guards.lock().push(stderr_guard);
        }

        // 3. Observe the launcher's exit via the Job or fallback wait thread.
        let (job_guard, exit_rx) =
            watch_process_exit(handle.job.as_ref(), handle.pid, Arc::clone(&proc_handle))
                .map_err(&abort_child)?;
        *handle.job_watch.lock() = job_guard;

        let settle_handle = Arc::clone(&handle);
        let settle_fut = async move {
            let code = iocp::confirmed_exit_code(&settle_handle, proc_handle, exit_rx).await;
            if let Some(code) = code {
                settle_handle.on_direct_process_exit(code).await;
            }
        };
        if let Some(rt) = rt {
            rt.spawn(settle_fut);
        } else {
            tokio::spawn(settle_fut);
        }

        Ok(handle)
    }

    pub fn pid(&self) -> u32 {
        self.pid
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

    pub fn started_at(&self) -> Timestamp {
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
            ended_at: Timestamp::now(),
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
                // A graceful tree stop can outlive its launcher. Only an explicit
                // stop keeps its deadline active after direct exit.
                let eligible = st.timeout_gen == my_gen
                    && st.lifecycle != LifecycleState::Settled
                    && (!st.direct_exited || st.kill_pending);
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

    pub(super) fn note_blocking_push_started(&self) {
        self.blocking_pushes_in_flight
            .fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn note_blocking_push_finished(&self) {
        if self
            .blocking_pushes_in_flight
            .fetch_sub(1, Ordering::AcqRel)
            == 1
        {
            self.blocking_pushes_done.notify_waiters();
        }
    }

    fn note_stream_eof(&self) {
        if self.streams_remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.streams_done_notify.notify_waiters();
        }
    }

    fn release_iocp_registrations(&self) {
        let guards: Vec<PipeRegistration> = self.pipe_guards.lock().drain(..).collect();
        let job_watch = self.job_watch.lock().take();
        for guard in guards {
            guard.cancel();
        }
        if let Some(watch) = job_watch {
            watch.unregister();
        }
    }

    async fn wait_for_streams_drain(&self, idle_budget: Duration, hard_cap: Duration) {
        let streams_done = || self.streams_remaining.load(Ordering::Acquire) == 0;
        if streams_done() {
            return;
        }
        let started = tokio::time::Instant::now();
        let hard_deadline = started + hard_cap;
        // Give queued Job pipe completions one full exit window, even with a
        // shorter polling interval. Only actual I/O may extend that window.
        let first_wait = if self.job.is_some() {
            idle_budget.max(Duration::from_millis(EXIT_DRAIN_MS))
        } else {
            idle_budget
        };
        // A push can publish its bytes before a slow tap finishes. The next read
        // needs an idle interval after rearming even if the counter hasn't changed.
        let io_pending = || {
            self.readers_pending.load(Ordering::Acquire) > 0
                || self.blocking_pushes_in_flight.load(Ordering::Acquire) > 0
        };
        let sample_progress = || {
            // A push can start or finish while the two channels are sampled.
            let pending = io_pending();
            let bytes = self.total_output_bytes();
            (bytes, pending || io_pending())
        };
        let (mut last_bytes, mut was_pending) = sample_progress();
        let mut idle_deadline = tokio::time::Instant::now() + first_wait;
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
                    let (cur_bytes, pending) = sample_progress();
                    let now = tokio::time::Instant::now();
                    if now >= hard_deadline || (!was_pending && !pending && cur_bytes == last_bytes) {
                        return;
                    }
                    was_pending = pending;
                    last_bytes = cur_bytes;
                    idle_deadline = now + idle_budget;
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
        // Wait until an in-flight graceful stop releases before cutting off stream drain.
        let mut in_flight_rx = self.stop_in_flight_rx.clone();
        if *in_flight_rx.borrow() {
            let _ = in_flight_rx.wait_for(|active| !*active).await;
        }
        if self.is_settled() {
            return;
        }
        self.wait_for_streams_drain(
            Duration::from_millis(EXIT_DRAIN_MS),
            Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS),
        )
        .await;
        self.release_iocp_registrations();
        self.wait_for_cancelled_streams_and_pushes(Duration::from_millis(500))
            .await;
        self.finalize_settlement(Some(exit_code));
    }

    fn finalize_settlement(&self, observed_code: Option<i32>) {
        // Detach IOCP pipe/job watches without terminating `CommandJob` or background grandchildren,
        // then flush and seal output channels before publishing the terminal snapshot.
        self.release_iocp_registrations();
        self.stdout.flush_spill();
        self.stderr.flush_spill();
        self.stdout.finish_interrupted();
        self.stderr.finish_interrupted();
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
                ended_at: Timestamp::now(),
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

#[cfg(test)]
#[path = "outside_job_tests.rs"]
mod outside_job_tests;

#[cfg(test)]
#[path = "process_handle_tests.rs"]
mod tests;
