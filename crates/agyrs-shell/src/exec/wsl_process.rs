//! WSL 2 guest command launcher with per-job systemd user scope, lifetime guard service,
//! graceful SIGTERM drain signaling, cgroup verification and session-close guard draining.

use crate::env::{decode_wsl_output, windows_root};
use crate::exec::wsl_session_guard::{SessionWslGuard, drain_session_daemons};
use crate::exec::wsl_session_stop::stop_session_bound_scope;
#[cfg(test)]
use crate::shared::WSL_COMMAND_PY;
use crate::shared::limits::MAX_GRACEFUL_MS;
use crate::win32::{CREATE_NO_WINDOW, SpawnedProcess, wait_process_handle};
#[cfg(test)]
use crate::win32::{SpawnSpec, spawn_process_no_console};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use uuid::Uuid;

pub(super) const WSL_CONTROL_TIMEOUT: Duration = Duration::from_millis(5_000);
const WSL_GUARD_RELEASE_TIMEOUT: Duration = Duration::from_millis(3_000);
pub(super) const WSL_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) const GUARD_SCRIPT: &str = concat!(
    "printf 'ready\\n'\n",
    "IFS= read -r state || exit 0\n",
    "while /usr/bin/systemctl --user --quiet is-active \"$1\"; do\n",
    "  [[ \"$state\" != finished ]] || printf 'retained\\n'\n",
    "  IFS= read -r -t 5 state\n",
    "  (( $? > 128 )) || break\n",
    "done\n",
    "exit 0",
);

pub(super) const LAUNCH_GATE: &str = "IFS= read -r gate && [[ \"$gate\" == run ]] || { echo \"WSL job ownership failed before launch.\" >&2; exit 125; }; exec \"$@\"";

pub(super) const GRACEFUL_SIGNAL_SCRIPT: &str = concat!(
    "/usr/bin/mkdir -p -m 0700 -- \"/run/user/$UID/$1/grace\" || exit 1\n",
    "exec /usr/bin/systemctl --user kill --kill-whom=all --signal=SIGTERM \"$1.scope\"",
);

/// Outcome of stopping a WSL systemd user scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WslStopResult {
    /// `Some(true)` if an active scope or pre-gate launch was confirmed stopped,
    /// `Some(false)` if the scope was already inactive/empty,
    /// `None` if stop could not be verified.
    pub confirmed: Option<bool>,
    pub method: Option<&'static str>,
}

/// Spawned WSL command process paired with its systemd scope controller.
#[derive(Debug)]
pub struct WslSpawnedProcess {
    pub spawned: SpawnedProcess,
    pub control: Arc<WslScopeControl>,
    /// Framed command + user stdin bytes to deliver directly when using the warm session guard.
    pub stdin_bytes: Option<Vec<u8>>,
}

type SessionGuardMap = HashMap<u64, HashMap<String, Arc<WslScopeControl>>>;

static WSL_SESSION_GUARDS: LazyLock<Mutex<SessionGuardMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn register_session_guard(session_id: u64, control: &Arc<WslScopeControl>) {
    let mut map = WSL_SESSION_GUARDS.lock();
    map.entry(session_id)
        .or_default()
        .insert(control.unit_name.clone(), Arc::clone(control));
}

pub(super) fn unregister_session_guard(session_id: u64, unit_name: &str) {
    let mut map = WSL_SESSION_GUARDS.lock();
    if let Some(entries) = map.get_mut(&session_id) {
        entries.remove(unit_name);
        if entries.is_empty() {
            map.remove(&session_id);
        }
    }
}

/// Stop and drain every tracked WSL scope guard belonging to `session_id`.
pub async fn drain_wsl_guards(session_id: u64) {
    let controls: Vec<Arc<WslScopeControl>> = {
        let map = WSL_SESSION_GUARDS.lock();
        map.get(&session_id)
            .map(|entries| entries.values().cloned().collect())
            .unwrap_or_default()
    };
    let mut tasks = Vec::with_capacity(controls.len());
    for ctrl in controls {
        tasks.push(tokio::spawn(async move {
            let _ = ctrl.stop_wsl_scope(0).await;
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
    drain_session_daemons(session_id).await;
}

/// Controller for one WSL 2 command's isolated systemd user scope and guard service.
#[derive(Debug)]
pub struct WslScopeControl {
    executable: PathBuf,
    distro: String,
    unit_name: String,
    scope_unit: String,
    launcher_env: Vec<(String, String)>,
    session_id: Option<u64>,
    session_close: Option<CancellationToken>,
    opened: AtomicBool,
    closing: Arc<AtomicBool>,
    shell_exited: AtomicBool,
    retained: AtomicBool,
    confirmed_stopped: AtomicBool,
    last_stop_result: Mutex<Option<WslStopResult>>,
    guard_stdin: Arc<Mutex<Option<File>>>,
    guard_proc: Option<Arc<crate::win32::OwnedHandle>>,
    session_guard: Option<Arc<SessionWslGuard>>,
    pending_child_stdin: Mutex<Option<File>>,
    guard_ended_rx: watch::Receiver<bool>,
    exit_watch_tx: watch::Sender<bool>,
    exit_watch_rx: watch::Receiver<bool>,
    stop_lock: tokio::sync::Mutex<()>,
}

impl WslScopeControl {
    pub(super) fn on_session_guard_retained(&self) {
        if !self.confirmed_stopped.load(Ordering::Acquire) {
            self.retained.store(true, Ordering::Release);
        }
        let _ = self.exit_watch_tx.send(true);
    }

    pub(super) fn on_session_guard_stopped(&self) {
        self.retained.store(false, Ordering::Release);
        self.confirmed_stopped.store(true, Ordering::Release);
        let _ = self.exit_watch_tx.send(true);
    }

    pub(super) fn on_session_guard_exited(&self) {
        self.retained.store(false, Ordering::Release);
        let _ = self.exit_watch_tx.send(true);
    }

    pub(crate) fn is_session_bound(&self) -> bool {
        self.session_guard.is_some()
    }
    pub fn distro(&self) -> &str {
        &self.distro
    }

    pub(super) fn unit_name(&self) -> &str {
        &self.unit_name
    }

    pub(super) fn scope_unit(&self) -> &str {
        &self.scope_unit
    }

    pub(super) fn is_session_aborted(&self) -> bool {
        self.session_close
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    pub(super) fn finish_session_stop(
        &self,
        did_stop: bool,
        stopped_gracefully: bool,
    ) -> WslStopResult {
        self.retained.store(false, Ordering::Release);
        self.confirmed_stopped.store(true, Ordering::Release);
        let method = if !did_stop {
            None
        } else if stopped_gracefully {
            Some("graceful")
        } else {
            Some("forced")
        };
        let result = WslStopResult {
            confirmed: Some(did_stop),
            method,
        };
        if did_stop {
            *self.last_stop_result.lock() = Some(result);
        }
        result
    }

    fn close_pending_child_stdin_if_unopened(&self) {
        if !self.opened.load(Ordering::Acquire) {
            let child_in = self.pending_child_stdin.lock().take();
            drop(child_in);
        }
    }

    pub(super) fn close_guard(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let _ = self.exit_watch_tx.send(true);
        let guard_in = self.guard_stdin.lock().take();
        drop(guard_in);
        self.close_pending_child_stdin_if_unopened();
    }

    /// Inform the guard service that the direct `wsl.exe` command shell has exited.
    /// The guard stays alive and reports `retained\n` if cgroup descendants remain active.
    pub fn notify_shell_exited(&self) {
        if self.shell_exited.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ref sg) = self.session_guard {
            if self.closing.load(Ordering::Acquire) || !sg.send_watch(&self.unit_name) {
                let _ = self.exit_watch_tx.send(true);
            }
            return;
        }
        if !self.opened.load(Ordering::Acquire) {
            self.close_guard();
            return;
        }
        if self.closing.load(Ordering::Acquire) {
            let _ = self.exit_watch_tx.send(true);
            return;
        }
        let Some(mut file) = self.guard_stdin.lock().take() else {
            let _ = self.exit_watch_tx.send(true);
            return;
        };
        let slot = Arc::clone(&self.guard_stdin);
        let closing = Arc::clone(&self.closing);
        let exit_tx = self.exit_watch_tx.clone();
        let write_op = move || {
            let ok = file.write_all(b"finished\n").is_ok() && file.flush().is_ok();
            if ok && !closing.load(Ordering::Acquire) {
                let mut guard = slot.lock();
                if !closing.load(Ordering::Acquire) {
                    *guard = Some(file);
                    return;
                }
            }
            drop(file);
            let _ = exit_tx.send(true);
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(write_op);
        } else if std::thread::Builder::new()
            .name("gitbash-wsl-notify".to_string())
            .spawn(write_op)
            .is_err()
        {
            let _ = self.exit_watch_tx.send(true);
        }
    }

    /// Wait briefly for the guard's exit watch ack (`RETAINED`/`STOPPED`/guard exit) so
    /// post-exit `job_list.active_total` observes retained WSL descendants without a zero gap.
    pub(crate) async fn wait_exit_watch(&self, timeout: Duration) {
        let mut rx = self.exit_watch_rx.clone();
        if *rx.borrow()
            || *self.guard_ended_rx.borrow()
            || self.confirmed_stopped.load(Ordering::Acquire)
            || self.retained.load(Ordering::Acquire)
        {
            return;
        }
        let mut ended_rx = self.guard_ended_rx.clone();
        let _ = tokio::time::timeout(timeout, async {
            tokio::select! {
                biased;
                _ = rx.wait_for(|done| *done) => {}
                _ = ended_rx.wait_for(|done| *done) => {}
            }
        })
        .await;
    }

    /// Synchronously tear down the guard process if `ProcessHandle` construction fails mid-spawn.
    pub fn abort_spawn(&self) {
        if let Some(ref sg) = self.session_guard {
            self.closing.store(true, Ordering::SeqCst);
            sg.fire_stop_best_effort(&self.unit_name);
            return;
        }
        self.close_guard();
        if let Some(ref proc_handle) = self.guard_proc {
            let _ = crate::win32::terminate_process_handle(proc_handle, 1);
        }
        if let Some(sid) = self.session_id {
            unregister_session_guard(sid, &self.unit_name);
        }
    }

    /// Returns `true` once the WSL scope is confirmed inactive/stopped.
    pub fn is_confirmed_stopped(&self) -> bool {
        self.confirmed_stopped.load(Ordering::Acquire)
    }

    /// Fast synchronous query used by `job_list.active_total` to check whether the guard has
    /// confirmed retained WSL cgroup members after direct shell exit.
    ///
    /// Returns:
    /// - `Some(true)` if the guard reported retained live cgroup members,
    /// - `Some(false)` if the scope was confirmed stopped or has not reported retained members while guard lives,
    /// - `None` if the guard exited without a confirmed stop.
    pub fn has_live_wsl_members(&self) -> Option<bool> {
        if self.confirmed_stopped.load(Ordering::Acquire) {
            return Some(false);
        }
        if *self.guard_ended_rx.borrow() {
            return None;
        }
        if self.retained.load(Ordering::Acquire) {
            return Some(true);
        }
        Some(false)
    }

    /// Stop this WSL systemd user scope, optionally sending a graceful `SIGTERM` with a
    /// `/run/user/$UID/<unit>/grace` marker for up to `grace_ms` before escalating to `SIGKILL`.
    pub async fn stop_wsl_scope(&self, grace_ms: u64) -> WslStopResult {
        self.stop_wsl_scope_with_exit(grace_ms, self.shell_exited.load(Ordering::Acquire))
            .await
    }

    /// Stop this WSL scope with explicit knowledge of whether the direct shell has already exited.
    pub async fn stop_wsl_scope_with_exit(
        &self,
        grace_ms: u64,
        shell_exited: bool,
    ) -> WslStopResult {
        let _serial = self.stop_lock.lock().await;
        if let Some(prev) = *self.last_stop_result.lock() {
            return prev;
        }
        let shell_exited = shell_exited || self.shell_exited.load(Ordering::Acquire);
        if let Some(ref sg) = self.session_guard {
            return stop_session_bound_scope(self, sg, grace_ms, shell_exited).await;
        }

        let opened = self.opened.load(Ordering::Acquire);
        let cancelled_at_gate = !opened && !shell_exited;
        let session_aborted = self.is_session_aborted();
        let close_finished = shell_exited && session_aborted;

        if !opened || close_finished {
            self.close_guard();
        }

        let released_on_close = if close_finished {
            Some(self.wait_guard_ended(WSL_GUARD_RELEASE_TIMEOUT).await)
        } else {
            None
        };

        let initial = self.query_active_state(WSL_CONTROL_TIMEOUT).await;
        if released_on_close == Some(true) && initial.as_deref() == Some("inactive") {
            self.retained.store(false, Ordering::Release);
            self.confirmed_stopped.store(true, Ordering::Release);
            return WslStopResult {
                confirmed: Some(false),
                method: None,
            };
        }

        let mut stopped_gracefully = false;
        if initial.as_deref() == Some("active") && grace_ms > 0 && !session_aborted {
            let grace = Duration::from_millis(grace_ms.min(MAX_GRACEFUL_MS));
            let deadline = Instant::now() + grace;
            let signaled = self
                .run_guest_capture(
                    &[
                        "/bin/bash",
                        "-p",
                        "-c",
                        GRACEFUL_SIGNAL_SCRIPT,
                        "stop",
                        &self.unit_name,
                    ],
                    grace,
                )
                .await
                .is_ok_and(|(code, _)| code == Some(0));

            if signaled {
                loop {
                    if self.is_session_aborted() {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let probe_timeout = remaining.min(WSL_CONTROL_TIMEOUT);
                    if let Some(observed) = self.query_active_state(probe_timeout).await
                        && matches!(observed.as_str(), "inactive" | "failed")
                    {
                        stopped_gracefully = true;
                        break;
                    }
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(WSL_POLL_INTERVAL);
                    if sleep_for.is_zero() {
                        break;
                    }
                    tokio::time::sleep(sleep_for).await;
                }
            }
        }

        self.close_guard();
        let mut released = match released_on_close {
            Some(done) => done,
            None => self.wait_guard_ended(WSL_GUARD_RELEASE_TIMEOUT).await,
        };
        if !released && let Some(ref proc_handle) = self.guard_proc {
            let _ = crate::win32::terminate_process_handle(proc_handle, 1);
            released = self.wait_guard_ended(Duration::from_millis(500)).await;
        }

        if initial.as_deref() != Some("inactive") && !stopped_gracefully {
            let stop_args = ["/usr/bin/systemctl", "--user", "stop", &self.scope_unit];
            let _ = self
                .run_guest_capture(&stop_args, WSL_CONTROL_TIMEOUT)
                .await;
        }

        let final_state = self.query_active_state(WSL_CONTROL_TIMEOUT).await;
        if !released || !matches!(final_state.as_deref(), Some("inactive" | "failed")) {
            return WslStopResult {
                confirmed: None,
                method: None,
            };
        }

        self.retained.store(false, Ordering::Release);
        self.confirmed_stopped.store(true, Ordering::Release);
        let did_stop = cancelled_at_gate || initial.as_deref() != Some("inactive");
        let method = if !did_stop {
            None
        } else if stopped_gracefully {
            Some("graceful")
        } else {
            Some("forced")
        };
        let result = WslStopResult {
            confirmed: Some(did_stop),
            method,
        };
        if did_stop {
            *self.last_stop_result.lock() = Some(result);
        }
        result
    }

    async fn wait_guard_ended(&self, timeout: Duration) -> bool {
        let mut rx = self.guard_ended_rx.clone();
        if *rx.borrow() {
            return true;
        }
        let finished = tokio::select! {
            biased;
            res = rx.wait_for(|done| *done) => res.is_ok(),
            () = tokio::time::sleep(timeout) => false,
        };
        finished || *rx.borrow()
    }

    pub(super) async fn query_active_state(&self, timeout: Duration) -> Option<String> {
        let args = [
            "/usr/bin/systemctl",
            "--user",
            "show",
            "--property=ActiveState",
            "--value",
            &self.scope_unit,
        ];
        let (code, stdout) = self.run_guest_capture(&args, timeout).await.ok()?;
        (code == Some(0)).then(|| stdout.trim().to_string())
    }

    pub(super) async fn run_guest_capture(
        &self,
        guest_args: &[&str],
        timeout: Duration,
    ) -> io::Result<(Option<i32>, String)> {
        let mut cmd = Command::new(&self.executable);
        cmd.args(wsl_exec_prefix(&self.distro))
            .args(guest_args)
            .current_dir(windows_root())
            .env_clear()
            .envs(
                self.launcher_env
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW);

        let child = cmd.spawn()?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Ok((output.status.code(), decode_wsl_output(&output.stdout))),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "WSL control command timed out",
            )),
        }
    }
}

pub(super) fn wsl_exec_prefix(distro: &str) -> Vec<String> {
    ["--distribution", distro, "--cd", "/", "--exec"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Options controlling WSL guest shell flags, stderr merging and session shutdown tracking.
#[derive(Debug, Clone, Default)]
pub struct WslSpawnOptions {
    pub login: bool,
    pub merge_stderr: bool,
    pub session_id: Option<u64>,
    pub session_close: Option<CancellationToken>,
    pub extra_env: Vec<(String, String)>,
}

pub(super) struct ControlInit {
    pub(super) executable: PathBuf,
    pub(super) distro: String,
    pub(super) unit_name: String,
    pub(super) scope_unit: String,
    pub(super) launcher_env: Vec<(String, String)>,
    pub(super) session_id: Option<u64>,
    pub(super) session_close: Option<CancellationToken>,
    pub(super) opened: bool,
    pub(super) guard_stdin: Option<File>,
    pub(super) guard_proc: Option<Arc<crate::win32::OwnedHandle>>,
    pub(super) session_guard: Option<Arc<SessionWslGuard>>,
    pub(super) pending_child_stdin: Option<File>,
    pub(super) guard_ended_rx: watch::Receiver<bool>,
}

impl WslScopeControl {
    pub(super) fn from_init(init: ControlInit) -> Arc<Self> {
        let (exit_watch_tx, exit_watch_rx) = watch::channel(false);
        Arc::new(Self {
            executable: init.executable,
            distro: init.distro,
            unit_name: init.unit_name,
            scope_unit: init.scope_unit,
            launcher_env: init.launcher_env,
            session_id: init.session_id,
            session_close: init.session_close,
            opened: AtomicBool::new(init.opened),
            closing: Arc::new(AtomicBool::new(false)),
            shell_exited: AtomicBool::new(false),
            retained: AtomicBool::new(false),
            confirmed_stopped: AtomicBool::new(false),
            last_stop_result: Mutex::new(None),
            guard_stdin: Arc::new(Mutex::new(init.guard_stdin)),
            guard_proc: init.guard_proc,
            session_guard: init.session_guard,
            pending_child_stdin: Mutex::new(init.pending_child_stdin),
            guard_ended_rx: init.guard_ended_rx,
            exit_watch_tx,
            exit_watch_rx,
            stop_lock: tokio::sync::Mutex::new(()),
        })
    }
}

pub(super) fn run_wsl_guard_monitor(
    control: Arc<WslScopeControl>,
    mut guard_stdout: File,
    guard_proc: Arc<crate::win32::OwnedHandle>,
    mut command_bytes: Vec<u8>,
    mut user_stdin_bytes: Option<Vec<u8>>,
    guard_ended_tx: watch::Sender<bool>,
) {
    let mut buf = [0u8; 256];
    let mut greeting = String::new();
    let mut keep_reading_greeting = true;

    while let Ok(n) = guard_stdout.read(&mut buf) {
        if n == 0 {
            break;
        }
        if !keep_reading_greeting || control.closing.load(Ordering::Acquire) {
            continue;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]);
        greeting.push_str(&chunk);

        if control.opened.load(Ordering::Acquire) {
            if greeting == "retained\n" {
                control.retained.store(true, Ordering::Release);
                let _ = control.exit_watch_tx.send(true);
                keep_reading_greeting = false;
            } else if !"retained\n".starts_with(&greeting) {
                keep_reading_greeting = false;
            }
            continue;
        }

        if greeting == "ready\n" {
            control.opened.store(true, Ordering::Release);
            greeting.clear();
            let child_stdin = control.pending_child_stdin.lock().take();
            let cmd = std::mem::take(&mut command_bytes);
            let input = user_stdin_bytes.take();
            if let Some(mut pipe) = child_stdin {
                // Feed the framed command and caller stdin on a dedicated writer thread so large
                // payloads never block guard stdout monitoring.
                if std::thread::Builder::new()
                    .name("gitbash-wsl-stdin".to_string())
                    .spawn(move || {
                        let _ = pipe.write_all(b"run\n");
                        let _ = pipe.write_all(&cmd);
                        if let Some(ref extra) = input {
                            let _ = pipe.write_all(extra);
                        }
                        let _ = pipe.flush();
                    })
                    .is_err()
                {
                    control.close_guard();
                    keep_reading_greeting = false;
                }
            }
        } else if !"ready\n".starts_with(&greeting) {
            control.close_guard();
            keep_reading_greeting = false;
        }
    }

    let guard_exit = wait_process_handle(&guard_proc).ok();
    if guard_exit == Some(0)
        && control.opened.load(Ordering::Acquire)
        && control.shell_exited.load(Ordering::Acquire)
        && !control.closing.load(Ordering::Acquire)
    {
        control.confirmed_stopped.store(true, Ordering::Release);
    }
    control.retained.store(false, Ordering::Release);
    control.close_pending_child_stdin_if_unopened();
    if let Some(sid) = control.session_id {
        unregister_session_guard(sid, &control.unit_name);
    }
    let _ = control.exit_watch_tx.send(true);
    let _ = guard_ended_tx.send(true);
}

#[cfg(test)]
#[path = "wsl_process_tests.rs"]
mod tests;
