//! Persistent per-session WSL 2 systemd guard daemon multiplexing scope liveness checks,
//! graceful SIGTERM signaling, and forced scope stops over a single warm `wsl.exe` pipe while
//! preserving crash-proof `BindsTo=<session-guard>.service` cleanup on Windows host exit.

use crate::env::{invalidate_wsl_probe_cache, windows_root};
use crate::exec::wsl_process::{WSL_CONTROL_TIMEOUT, WslScopeControl, wsl_exec_prefix};
use crate::win32::{
    OwnedHandle, SpawnSpec, spawn_process_no_console, terminate_process_handle,
    wait_process_handle, wait_process_handle_timeout,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SESSION_GUARD_READY_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_GUARD_RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
const SESSION_GUARD_STDIN_QUEUE: usize = 256;

const SESSION_GUARD_PY: &str = include_str!("../../assets/wsl-session-guard.py");

type SessionDaemonKey = (u64, String);

static WSL_SESSION_DAEMONS: LazyLock<Mutex<HashMap<SessionDaemonKey, Arc<SessionWslGuard>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Multiplexed per-session WSL guard running inside `agyrs-shell-sess-<uuid>.service`.
#[derive(Debug)]
pub(super) struct SessionWslGuard {
    key: SessionDaemonKey,
    service_unit: String,
    stdin_tx: Mutex<Option<SyncSender<String>>>,
    guard_proc: Arc<OwnedHandle>,
    ready_state: (Mutex<Option<bool>>, Condvar),
    ended_rx: watch::Receiver<bool>,
    unhealthy: AtomicBool,
    closing: AtomicBool,
    watchers: Mutex<HashMap<String, Weak<WslScopeControl>>>,
    next_seq: AtomicU64,
    pending_replies: Mutex<HashMap<u64, oneshot::Sender<String>>>,
}

impl SessionWslGuard {
    pub(super) fn service_unit(&self) -> &str {
        &self.service_unit
    }

    pub(super) fn ended_rx(&self) -> watch::Receiver<bool> {
        self.ended_rx.clone()
    }

    pub(super) fn is_alive(&self) -> bool {
        !self.unhealthy.load(Ordering::Acquire) && !*self.ended_rx.borrow()
    }

    fn has_live_watchers(&self) -> bool {
        let mut map = self.watchers.lock();
        map.retain(|_, weak| weak.strong_count() > 0);
        !map.is_empty()
    }

    pub(super) fn register_scope(&self, unit_name: &str, control: &Arc<WslScopeControl>) {
        let mut map = self.watchers.lock();
        if map.len() >= 64 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        map.insert(unit_name.to_string(), Arc::downgrade(control));
    }

    pub(super) fn send_watch(&self, unit_name: &str) -> bool {
        self.write_line(&format!("WATCH {unit_name}\n")).is_ok()
    }

    pub(super) fn fire_stop_best_effort(&self, unit_name: &str) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let _ = self.write_line(&format!("STOP {seq} {unit_name}\n"));
    }

    pub(super) async fn query_active_state(
        &self,
        unit_name: &str,
        timeout: Duration,
    ) -> Option<String> {
        self.query_active_state_inner(unit_name, timeout, true)
            .await
    }

    /// Query scope state during a caller-bounded graceful stop window.
    ///
    /// A short caller-imposed timeout (`< WSL_CONTROL_TIMEOUT`) MUST NOT evict/kill
    /// the shared session guard, which would SIGKILL every healthy sibling WSL job
    /// bound via `BindsTo=<session-guard>.service`.
    pub(super) async fn query_active_state_soft(
        &self,
        unit_name: &str,
        timeout: Duration,
    ) -> Option<String> {
        self.query_active_state_inner(unit_name, timeout, timeout >= WSL_CONTROL_TIMEOUT)
            .await
    }

    async fn query_active_state_inner(
        &self,
        unit_name: &str,
        timeout: Duration,
        evict_on_timeout: bool,
    ) -> Option<String> {
        let reply = self
            .rpc("STATE", unit_name, timeout, evict_on_timeout)
            .await?;
        let mut parts = reply.splitn(2, ' ');
        let rc: i32 = parts.next()?.parse().ok()?;
        let state = parts.next().unwrap_or("").trim();
        (rc == 0).then(|| state.to_string())
    }

    pub(super) async fn send_grace(&self, unit_name: &str, timeout: Duration) -> Option<bool> {
        let reply = self
            .rpc("GRACE", unit_name, timeout, timeout >= WSL_CONTROL_TIMEOUT)
            .await?;
        let rc: i32 = reply.split_whitespace().next()?.parse().ok()?;
        Some(rc == 0)
    }

    pub(super) async fn stop_scope(&self, unit_name: &str, timeout: Duration) -> Option<String> {
        let reply = self
            .rpc("STOP", unit_name, timeout, timeout >= WSL_CONTROL_TIMEOUT)
            .await?;
        let mut parts = reply.splitn(2, ' ');
        let rc: i32 = parts.next()?.parse().ok()?;
        let state = parts.next().unwrap_or("").trim();
        (rc == 0).then(|| state.to_string())
    }

    async fn verify_cwd(
        &self,
        linux_candidate: &str,
        timeout: Duration,
    ) -> Option<Result<String, ()>> {
        let encoded = BASE64_STANDARD.encode(linux_candidate.as_bytes());
        let evict_on_timeout = timeout >= WSL_CONTROL_TIMEOUT || !self.has_live_watchers();
        let reply = self.rpc("CWD", &encoded, timeout, evict_on_timeout).await?;
        let mut parts = reply.splitn(2, ' ');
        let rc: i32 = parts.next()?.parse().ok()?;
        if rc != 0 {
            return Some(Err(()));
        }
        let b64 = parts.next()?.trim();
        let bytes = BASE64_STANDARD.decode(b64).ok()?;
        let real = String::from_utf8(bytes).ok()?;
        real.starts_with('/').then_some(Ok(real))
    }

    async fn rpc(
        &self,
        verb: &str,
        unit_name: &str,
        timeout: Duration,
        evict_on_timeout: bool,
    ) -> Option<String> {
        if !self.is_alive() || timeout.is_zero() {
            return None;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_replies.lock().insert(seq, tx);
        if self
            .write_line(&format!("{verb} {seq} {unit_name}\n"))
            .is_err()
        {
            self.pending_replies.lock().remove(&seq);
            self.mark_unhealthy();
            return None;
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(payload)) => Some(payload),
            Ok(Err(_)) => {
                // Reply sender was dropped because the monitor exited or the guard failed.
                self.pending_replies.lock().remove(&seq);
                self.mark_unhealthy();
                None
            }
            Err(_) => {
                self.pending_replies.lock().remove(&seq);
                if evict_on_timeout {
                    self.mark_unhealthy();
                }
                None
            }
        }
    }

    fn spawn_stdin_writer(self: &Arc<Self>, stdin: Option<File>) -> bool {
        let Some(mut file) = stdin else {
            return false;
        };
        let (tx, rx) = sync_channel::<String>(SESSION_GUARD_STDIN_QUEUE);
        let writer_guard = Arc::clone(self);
        if std::thread::Builder::new()
            .name("gitbash-wsl-sguard-in".to_string())
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    if writer_guard.unhealthy.load(Ordering::Acquire)
                        || writer_guard.closing.load(Ordering::Acquire)
                    {
                        break;
                    }
                    if file.write_all(line.as_bytes()).is_err() || file.flush().is_err() {
                        writer_guard.mark_unhealthy();
                        break;
                    }
                }
                drop(file);
            })
            .is_err()
        {
            self.mark_unhealthy();
            return false;
        }
        let mut slot = self.stdin_tx.lock();
        if !self.closing.load(Ordering::Acquire) && !self.unhealthy.load(Ordering::Acquire) {
            *slot = Some(tx);
        }
        true
    }

    fn write_line(&self, line: &str) -> std::io::Result<()> {
        if !self.is_alive() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WSL session guard unhealthy or closed",
            ));
        }
        let tx = {
            let guard = self.stdin_tx.lock();
            guard.clone()
        }
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WSL session guard stdin closed",
            )
        })?;
        if tx.try_send(line.to_string()).is_err() {
            self.mark_unhealthy();
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WSL session guard stdin writer closed or saturated",
            ));
        }
        Ok(())
    }

    fn close_stdin(&self) {
        self.closing.store(true, Ordering::Release);
        let tx = self.stdin_tx.lock().take();
        drop(tx);
    }

    pub(super) fn mark_unhealthy(&self) {
        if !self.unhealthy.swap(true, Ordering::AcqRel) {
            self.close_stdin();
            self.pending_replies.lock().clear();
            remove_daemon_if_same_ptr(&self.key, self);
            let watchers: Vec<Weak<WslScopeControl>> =
                self.watchers.lock().drain().map(|(_, weak)| weak).collect();
            for weak in watchers {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.on_session_guard_exited();
                }
            }
            if !*self.ended_rx.borrow() {
                let _ = terminate_process_handle(&self.guard_proc, 1);
            }
        }
    }

    fn set_ready(&self, ok: bool) {
        let (lock, cvar) = &self.ready_state;
        let mut state = lock.lock();
        if state.is_none() {
            *state = Some(ok);
            cvar.notify_all();
        }
    }

    fn wait_ready_blocking(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.ready_state;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock();
        while state.is_none() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let wait_res = cvar.wait_for(&mut state, rem);
            if wait_res.timed_out() && state.is_none() {
                return false;
            }
        }
        *state == Some(true)
    }

    async fn shutdown_and_wait(&self) {
        self.close_stdin();
        let mut rx = self.ended_rx.clone();
        let finished = if *rx.borrow() {
            true
        } else {
            tokio::select! {
                biased;
                res = rx.wait_for(|done| *done) => res.is_ok(),
                () = tokio::time::sleep(SESSION_GUARD_RELEASE_TIMEOUT) => false,
            }
        };
        if !finished && !*rx.borrow() {
            let _ = terminate_process_handle(&self.guard_proc, 1);
            let _ =
                tokio::time::timeout(Duration::from_millis(500), rx.wait_for(|done| *done)).await;
        }
    }

    fn handle_stdout_line(&self, line: &str) {
        if line == "ready" {
            self.set_ready(true);
            return;
        }
        if let Some(unit) = line.strip_prefix("RETAINED ") {
            let weak = self.watchers.lock().get(unit).cloned();
            if let Some(ctrl) = weak.and_then(|w| w.upgrade()) {
                ctrl.on_session_guard_retained();
            }
            return;
        }
        if let Some(unit) = line.strip_prefix("STOPPED ") {
            let weak = self.watchers.lock().remove(unit);
            if let Some(ctrl) = weak.and_then(|w| w.upgrade()) {
                ctrl.on_session_guard_stopped();
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("REPLY ") {
            let mut parts = rest.splitn(2, ' ');
            if let Some(seq_str) = parts.next()
                && let Ok(seq) = seq_str.parse::<u64>()
                && let Some(tx) = self.pending_replies.lock().remove(&seq)
            {
                let payload = parts.next().unwrap_or("").to_string();
                let _ = tx.send(payload);
            }
        }
    }
}

fn remove_daemon_if_same_ptr(key: &SessionDaemonKey, target: *const SessionWslGuard) {
    let mut map = WSL_SESSION_DAEMONS.lock();
    if map
        .get(key)
        .is_some_and(|cur| std::ptr::eq(Arc::as_ptr(cur), target))
    {
        map.remove(key);
    }
}

fn remove_daemon_if_same(key: &SessionDaemonKey, target: &Arc<SessionWslGuard>) {
    remove_daemon_if_same_ptr(key, Arc::as_ptr(target));
}

/// Obtain or lazily start the persistent `SessionWslGuard` for `(session_id, distro)`.
/// Returns `None` if session is closing or guard startup fails (caller falls back to per-job guard).
pub(super) fn acquire_session_guard(
    session_id: u64,
    executable: &Path,
    distro: &str,
    launcher_env: &[(String, String)],
    session_close: Option<&CancellationToken>,
) -> Option<Arc<SessionWslGuard>> {
    if session_close.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let key: SessionDaemonKey = (session_id, distro.to_ascii_lowercase());
    let existing = {
        let map = WSL_SESSION_DAEMONS.lock();
        map.get(&key).filter(|g| g.is_alive()).cloned()
    };
    if let Some(guard) = existing {
        let ready = guard.wait_ready_blocking(SESSION_GUARD_READY_TIMEOUT);
        if !ready || !guard.is_alive() || session_close.is_some_and(CancellationToken::is_cancelled)
        {
            if !ready {
                guard.mark_unhealthy();
            }
            return None;
        }
        return Some(guard);
    }

    let service_unit = format!("agyrs-shell-sess-{}.service", Uuid::new_v4().simple());
    let mut args = wsl_exec_prefix(distro);
    args.extend(
        [
            "/usr/bin/systemd-run",
            "--user",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--wait",
            "--pipe",
        ]
        .into_iter()
        .map(str::to_string),
    );
    args.push(format!("--unit={service_unit}"));
    args.extend(
        ["--", "/usr/bin/python3", "-I", "-S", "-c", SESSION_GUARD_PY]
            .into_iter()
            .map(str::to_string),
    );

    let spec = SpawnSpec {
        executable: executable.to_path_buf(),
        args,
        cwd: windows_root(),
        env: launcher_env.to_vec(),
        has_stdin: true,
        merge_stderr: false,
        use_job: false,
    };
    let mut spawned = match spawn_process_no_console(&spec) {
        Ok(proc) => proc,
        Err(_) => {
            invalidate_wsl_probe_cache();
            return None;
        }
    };
    let (ended_tx, ended_rx) = watch::channel(false);
    let guard_proc = Arc::new(spawned.process_handle);
    let guard = Arc::new(SessionWslGuard {
        key: key.clone(),
        service_unit,
        stdin_tx: Mutex::new(None),
        guard_proc: Arc::clone(&guard_proc),
        ready_state: (Mutex::new(None), Condvar::new()),
        ended_rx,
        unhealthy: AtomicBool::new(false),
        closing: AtomicBool::new(false),
        watchers: Mutex::new(HashMap::new()),
        next_seq: AtomicU64::new(1),
        pending_replies: Mutex::new(HashMap::new()),
    });

    // Race check: another concurrent batch worker may have inserted an alive daemon first,
    // or the session may have closed before registration.
    enum InsertOutcome {
        Inserted,
        UseExisting(Arc<SessionWslGuard>),
        Aborted,
    }
    let outcome = {
        let mut map = WSL_SESSION_DAEMONS.lock();
        if session_close.is_some_and(CancellationToken::is_cancelled) {
            InsertOutcome::Aborted
        } else if let Some(cur) = map.get(&key).filter(|g| g.is_alive()) {
            InsertOutcome::UseExisting(Arc::clone(cur))
        } else {
            map.insert(key.clone(), Arc::clone(&guard));
            InsertOutcome::Inserted
        }
    };
    match outcome {
        InsertOutcome::Aborted => {
            drop(spawned.stdin.take());
            guard.close_stdin();
            let _ = terminate_process_handle(&guard.guard_proc, 1);
            return None;
        }
        InsertOutcome::UseExisting(other) => {
            drop(spawned.stdin.take());
            guard.close_stdin();
            let _ = terminate_process_handle(&guard.guard_proc, 1);
            let ready = other.wait_ready_blocking(SESSION_GUARD_READY_TIMEOUT);
            if !ready
                || !other.is_alive()
                || session_close.is_some_and(CancellationToken::is_cancelled)
            {
                if !ready {
                    other.mark_unhealthy();
                }
                return None;
            }
            return Some(other);
        }
        InsertOutcome::Inserted => {}
    }

    if !guard.spawn_stdin_writer(spawned.stdin.take()) {
        remove_daemon_if_same(&key, &guard);
        guard.set_ready(false);
        return None;
    }

    if let Some(mut stderr) = spawned.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("gitbash-wsl-sguard-err".to_string())
            .spawn(move || {
                let mut sink = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            });
    }

    let monitor_guard = Arc::clone(&guard);
    let stdout = spawned.stdout;
    if std::thread::Builder::new()
        .name("gitbash-wsl-sguard".to_string())
        .spawn(move || run_session_guard_monitor(monitor_guard, stdout, ended_tx))
        .is_err()
    {
        remove_daemon_if_same(&key, &guard);
        guard.set_ready(false);
        guard.close_stdin();
        let _ = terminate_process_handle(&guard.guard_proc, 1);
        return None;
    }

    if !guard.wait_ready_blocking(SESSION_GUARD_READY_TIMEOUT) || !guard.is_alive() {
        invalidate_wsl_probe_cache();
        guard.mark_unhealthy();
        return None;
    }
    if session_close.is_some_and(CancellationToken::is_cancelled) {
        remove_daemon_if_same(&key, &guard);
        guard.close_stdin();
        if !wait_process_handle_timeout(&guard.guard_proc, 200) {
            let _ = terminate_process_handle(&guard.guard_proc, 1);
        }
        return None;
    }
    Some(guard)
}

fn run_session_guard_monitor(
    guard: Arc<SessionWslGuard>,
    mut stdout: File,
    ended_tx: watch::Sender<bool>,
) {
    let mut buf = [0u8; 1024];
    let mut pending = String::new();
    while let Ok(n) = stdout.read(&mut buf) {
        if n == 0 {
            break;
        }
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(nl) = pending.find('\n') {
            let line = pending[..nl].trim_end_matches('\r').to_string();
            pending.drain(..=nl);
            if !line.is_empty() {
                guard.handle_stdout_line(&line);
            }
        }
    }
    let _ = wait_process_handle(&guard.guard_proc);
    let was_ready = *guard.ready_state.0.lock() == Some(true);
    if !was_ready {
        invalidate_wsl_probe_cache();
    }
    guard.set_ready(false);
    guard.close_stdin();
    guard.pending_replies.lock().clear();
    let watchers: Vec<Weak<WslScopeControl>> = guard
        .watchers
        .lock()
        .drain()
        .map(|(_, weak)| weak)
        .collect();
    for weak in watchers {
        if let Some(ctrl) = weak.upgrade() {
            ctrl.on_session_guard_exited();
        }
    }
    remove_daemon_if_same(&guard.key, &guard);
    let _ = ended_tx.send(true);
}

/// Verify and canonicalize a Linux directory inside an already-warm per-session WSL guard via
/// real Linux `os.chdir` + `os.getcwd()`, avoiding a cold `wsl-probe.py` spawn while preserving
/// exact symlink, case-sensitivity, and POSIX permission semantics.
pub async fn probe_wsl_cwd_via_session_guard(
    session_id: u64,
    distro: &str,
    linux_candidate: &str,
    timeout: Duration,
) -> Option<Result<String, ()>> {
    let key: SessionDaemonKey = (session_id, distro.to_ascii_lowercase());
    let guard = {
        let map = WSL_SESSION_DAEMONS.lock();
        map.get(&key).filter(|g| g.is_alive()).cloned()
    }?;
    if *guard.ready_state.0.lock() != Some(true) {
        return None;
    }
    guard.verify_cwd(linux_candidate, timeout).await
}

#[cfg(test)]
pub(crate) use tests::{is_session_guard_registered_for_test, spawn_mock_session_guard_for_test};

#[cfg(test)]
pub(super) fn get_registered_session_guard_for_test(
    session_id: u64,
    distro: &str,
) -> Option<Arc<SessionWslGuard>> {
    let key: SessionDaemonKey = (session_id, distro.to_ascii_lowercase());
    WSL_SESSION_DAEMONS.lock().get(&key).cloned()
}

fn take_session_daemons(session_id: u64) -> Vec<Arc<SessionWslGuard>> {
    let mut map = WSL_SESSION_DAEMONS.lock();
    let keys: Vec<SessionDaemonKey> = map
        .keys()
        .filter(|(sid, _)| *sid == session_id)
        .cloned()
        .collect();
    keys.into_iter().filter_map(|k| map.remove(&k)).collect()
}

/// Synchronously close and terminate all persistent WSL session guards for `session_id` (for `Drop`).
pub fn drain_session_daemons_sync(session_id: u64) {
    for daemon in take_session_daemons(session_id) {
        daemon.close_stdin();
        if !wait_process_handle_timeout(&daemon.guard_proc, 200) {
            let _ = terminate_process_handle(&daemon.guard_proc, 1);
        }
    }
}

/// Shut down and drain all persistent WSL session guards belonging to `session_id`.
pub(super) async fn drain_session_daemons(session_id: u64) {
    let daemons = take_session_daemons(session_id);
    let mut tasks = Vec::with_capacity(daemons.len());
    for daemon in daemons {
        tasks.push(tokio::spawn(async move {
            daemon.shutdown_and_wait().await;
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
}

#[cfg(test)]
#[path = "wsl_session_guard_tests.rs"]
mod tests;
