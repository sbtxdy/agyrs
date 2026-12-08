//! Background job lifecycle observation, history/spill eviction, post-exit descendant
//! tracking, and asynchronous finish/stop-failure audit emission.

use super::record::{JobMode, JobRecord, JobStatus, RetainedLogRecord};
use super::{AuditTarget, EXITED_KILL_FAILED_HINT, RegistryLimits};
use crate::audit::{AuditRecord, spawn_audit_append};
use crate::exec::{ExitSnapshot, KillReason, ProcessHandle, diagnose_handle_failure_hint};
use crate::output::describe_fatal_exit_code;
use crate::shared::error_code::ErrorCode;
use crate::shared::settings::configured_preview_bytes;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpillKind {
    Job,
    Log,
}

#[derive(Debug, Clone)]
pub(super) struct SpillEntry {
    pub(super) kind: SpillKind,
    pub(super) id: String,
    pub(super) bytes: u64,
}

#[derive(Debug)]
pub(super) struct EvictedLog {
    pub(super) id: String,
    pub(super) stdout_bytes: u64,
    pub(super) stderr_bytes: u64,
}

#[derive(Debug)]
pub(super) struct RegistryState {
    pub(super) sequence: u64,
    pub(super) jobs: HashMap<String, Arc<JobRecord>>,
    pub(super) evicted_controls: HashMap<String, Arc<JobRecord>>,
    pub(super) completed: VecDeque<String>,
    pub(super) logs: HashMap<String, Arc<RetainedLogRecord>>,
    pub(super) log_order: VecDeque<String>,
    pub(super) evicted_logs: VecDeque<EvictedLog>,
    pub(super) spill_order: VecDeque<SpillEntry>,
}

impl RegistryState {
    pub(super) fn new() -> Self {
        Self {
            sequence: 0,
            jobs: HashMap::new(),
            evicted_controls: HashMap::new(),
            completed: VecDeque::new(),
            logs: HashMap::new(),
            log_order: VecDeque::new(),
            evicted_logs: VecDeque::new(),
            spill_order: VecDeque::new(),
        }
    }

    pub(super) fn running_job_count(&self, mode: Option<JobMode>) -> usize {
        self.jobs
            .values()
            .filter(|job| {
                job.is_running() && !job.kill_lost_control() && mode.is_none_or(|m| job.mode == m)
            })
            .count()
    }

    pub(super) fn prune_settled_evicted_controls(&mut self) {
        self.evicted_controls.retain(|_, job| {
            if let Some(wsl) = job.handle.wsl_control() {
                if wsl.is_confirmed_stopped() {
                    job.evicted_control.store(false, Ordering::Release);
                    job.clear_retained_descendants();
                    return false;
                }
                return true;
            }
            if job.handle.command_job().is_some() && probe_windows_descendants(job) == Some(false) {
                job.evicted_control.store(false, Ordering::Release);
                job.clear_retained_descendants();
                return false;
            }
            true
        });
    }

    pub(super) fn active_job_count(&mut self, include_completed_descendants: bool) -> usize {
        self.prune_settled_evicted_controls();
        let running = self.jobs.values().filter(|job| job.is_running()).count();
        let evicted = self.evicted_controls.len();
        let completed_descendants = if include_completed_descendants {
            self.completed
                .iter()
                .filter_map(|id| self.jobs.get(id))
                .filter(|job| {
                    if let Some(wsl) = job.handle.wsl_control() {
                        if wsl.is_confirmed_stopped() {
                            job.clear_retained_descendants();
                            return false;
                        }
                        if wsl.has_live_wsl_members() == Some(true) {
                            job.retained_descendants.store(true, Ordering::Release);
                            return true;
                        }
                        return job.has_retained_descendants();
                    }
                    if !job.has_retained_descendants() {
                        return false;
                    }
                    if job.handle.command_job().is_some()
                        && probe_windows_descendants(job) == Some(false)
                    {
                        job.clear_retained_descendants();
                        return false;
                    }
                    true
                })
                .count()
        } else {
            0
        };
        running + evicted + completed_descendants
    }

    pub(super) fn evict_log(&mut self, id: &str, actions: &mut Vec<EvictionPostAction>) {
        if let Some(log) = self.logs.remove(id) {
            if self.evicted_logs.len() >= crate::shared::limits::MAX_RETAINED_JOBS {
                self.evicted_logs.pop_front();
            }
            self.evicted_logs.push_back(EvictedLog {
                id: log.log_id.clone(),
                stdout_bytes: log.stdout.total_bytes(),
                stderr_bytes: log.stderr.total_bytes(),
            });
            actions.push(EvictionPostAction::ReleaseLogSpill(log));
        }
    }

    pub(super) fn remove_spill_entry(&mut self, kind: SpillKind, id: &str) {
        if let Some(pos) = self
            .spill_order
            .iter()
            .position(|entry| entry.kind == kind && entry.id == id)
        {
            self.spill_order.remove(pos);
        }
    }

    pub(super) fn remove_completed(&mut self, id: &str) {
        if let Some(pos) = self.completed.iter().position(|cid| cid == id) {
            self.completed.remove(pos);
        }
    }
}

pub(super) struct RegistryInner {
    pub(super) limits: RegistryLimits,
    pub(super) state: Mutex<RegistryState>,
}

pub(super) enum EvictionPostAction {
    ReleaseJobSpill(Arc<JobRecord>),
    ReleaseLogSpill(Arc<RetainedLogRecord>),
}

fn spill_size(handle: &ProcessHandle) -> u64 {
    handle
        .stdout()
        .spill_bytes()
        .saturating_add(handle.stderr().spill_bytes())
}

pub(super) fn remove_job_spill_files(job: &JobRecord) {
    job.handle.stdout().remove_spill_file();
    job.handle.stderr().remove_spill_file();
}

/// Probe whether a Windows `CommandJob` still owns at least one real live descendant process.
///
/// Ignores already-dead PIDs whose kernel accounting hasn't drained yet and Windows' own transient
/// `conhost.exe` console host created by `CREATE_NEW_CONSOLE`.
fn probe_windows_descendants(job: &JobRecord) -> Option<bool> {
    let cmd_job = job.handle.command_job()?;
    match cmd_job.job_pids() {
        Ok(pids) => {
            for pid in pids {
                if pid == 0 {
                    continue;
                }
                if !crate::win32::is_pid_alive(pid) {
                    continue;
                }
                if let Some(meta) = crate::win32::query_process_metadata(pid)
                    && meta.name.eq_ignore_ascii_case("conhost.exe")
                {
                    continue;
                }
                return Some(true);
            }
            Some(false)
        }
        Err(_) => match cmd_job.active_processes() {
            Ok(0) => Some(false),
            Ok(_) => Some(true),
            Err(_) => None,
        },
    }
}

fn has_managed_tree_control(job: &JobRecord) -> bool {
    if job.handle.command_job().is_some() && job.handle.wsl_control().is_none() {
        return !matches!(probe_windows_descendants(job), Some(false));
    }
    if let Some(wsl) = job.handle.wsl_control() {
        if wsl.is_confirmed_stopped() {
            return false;
        }
        return match wsl.has_live_wsl_members() {
            Some(true) | None => true,
            Some(false) => job.killed_by().is_none() || job.kill_failed(),
        };
    }
    false
}

fn evict_history_job(st: &mut RegistryState, id: &str, actions: &mut Vec<EvictionPostAction>) {
    let Some(job) = st.jobs.remove(id) else {
        st.remove_completed(id);
        st.remove_spill_entry(SpillKind::Job, id);
        return;
    };
    st.remove_completed(id);
    st.remove_spill_entry(SpillKind::Job, id);
    actions.push(EvictionPostAction::ReleaseJobSpill(Arc::clone(&job)));

    if has_managed_tree_control(&job) {
        job.evicted_control.store(true, Ordering::Release);
        st.evicted_controls.insert(job.job_id.clone(), job);
    } else {
        job.clear_retained_descendants();
    }
}

pub(super) fn enforce_spill_budget(
    st: &mut RegistryState,
    max_retained_spill_bytes: u64,
    actions: &mut Vec<EvictionPostAction>,
) {
    let mut total: u64 = st
        .spill_order
        .iter()
        .fold(0u64, |acc, e| acc.saturating_add(e.bytes));
    if total <= max_retained_spill_bytes {
        return;
    }
    while total > max_retained_spill_bytes && st.spill_order.len() > 1 {
        let Some(entry) = st.spill_order.pop_front() else {
            break;
        };
        if entry.bytes == 0 {
            continue;
        }
        total = total.saturating_sub(entry.bytes);
        match entry.kind {
            SpillKind::Job => {
                evict_history_job(st, &entry.id, actions);
            }
            SpillKind::Log => {
                if let Some(pos) = st.log_order.iter().position(|lid| lid == &entry.id) {
                    st.log_order.remove(pos);
                }
                st.evict_log(&entry.id, actions);
            }
        }
    }
}

pub(super) fn execute_eviction_actions(actions: Vec<EvictionPostAction>) {
    for action in actions {
        match action {
            EvictionPostAction::ReleaseJobSpill(job) => {
                remove_job_spill_files(&job);
            }
            EvictionPostAction::ReleaseLogSpill(log) => {
                log.stdout.remove_spill_file();
                log.stderr.remove_spill_file();
            }
        }
    }
}

pub(super) async fn observe_job_lifecycle(weak_inner: Weak<RegistryInner>, job: Arc<JobRecord>) {
    let mut done_rx = job.handle.subscribe_done();
    let mut kill_fail_rx = job.handle.subscribe_kill_failure();

    let maybe_snapshot = loop {
        if let Some(snap) = done_rx.borrow().clone() {
            break Some(snap);
        }
        tokio::select! {
            biased;
            changed = done_rx.changed() => {
                if let Some(snap) = done_rx.borrow().clone() {
                    break Some(snap);
                }
                if changed.is_err() {
                    break None;
                }
            }
            changed = kill_fail_rx.changed() => {
                if changed.is_ok()
                    && let Some(inner) = weak_inner.upgrade()
                {
                    emit_stop_failed_audit(&inner.limits.audit_target, &job);
                }
            }
        }
    };
    let snapshot = match maybe_snapshot {
        Some(snap) => snap,
        None => job.handle.wait_settled().await,
    };

    if let Some(inner) = weak_inner.upgrade() {
        finalize_job_record(&inner, &job, snapshot);
    } else {
        // Registry already dropped: still mark the standalone record finished for any waiter.
        let status = status_from_snapshot(&snapshot);
        job.apply_finish(&snapshot, status, None, None);
        job.clear_runtime_guards();
        job.notify_finished();
    }
}

fn status_from_snapshot(snapshot: &ExitSnapshot) -> JobStatus {
    match snapshot.killed_by {
        Some(KillReason::Timeout) => JobStatus::Timeout,
        Some(KillReason::Kill | KillReason::Shutdown) => JobStatus::Killed,
        None => JobStatus::Exited,
    }
}

pub(super) fn finalize_job_record(
    inner: &Arc<RegistryInner>,
    job: &Arc<JobRecord>,
    snapshot: ExitSnapshot,
) {
    let status = status_from_snapshot(&snapshot);
    let (error_code, hint) = if snapshot.kill_failed {
        (None, Some(EXITED_KILL_FAILED_HINT.to_string()))
    } else if let Some((code, ref msg)) = job.spawn_error {
        (Some(code), Some(msg.clone()))
    } else if status == JobStatus::Timeout {
        (
            None,
            Some(
                "The background job reached its timeout and the process tree was stopped. Prior side effects may exist; inspect state before retrying."
                    .to_string(),
            ),
        )
    } else if status == JobStatus::Exited && snapshot.exit_code != 0 {
        let diag = diagnose_handle_failure_hint(
            &job.handle,
            snapshot.exit_code,
            &job.command,
            inner.limits.reachable_exits,
            configured_preview_bytes(),
            None,
        )
        .or_else(|| {
            describe_fatal_exit_code(Some(snapshot.exit_code)).map(|fatal| {
                format!(
                    "Process terminated abnormally ({fatal}). Prior side effects may exist; inspect state before retrying."
                )
            })
        });
        (None, diag)
    } else {
        (None, None)
    };

    // Synchronously seed Windows / WSL retained-descendant flag before notifying waiters so
    // `active_total` reflects live descendants immediately upon settlement.
    if job.handle.command_job().is_some() && job.handle.wsl_control().is_none() {
        if probe_windows_descendants(job) == Some(true) {
            job.retained_descendants.store(true, Ordering::Release);
        }
    } else if let Some(wsl) = job.handle.wsl_control()
        && wsl.has_live_wsl_members() == Some(true)
    {
        job.retained_descendants.store(true, Ordering::Release);
    }

    let spill_bytes = spill_size(&job.handle);
    let actions = {
        let mut st = inner.state.lock();
        if !job.apply_finish(&snapshot, status, error_code, hint.clone()) {
            return;
        }
        st.prune_settled_evicted_controls();
        let mut actions = Vec::new();
        if st.jobs.contains_key(&job.job_id) {
            st.completed.push_back(job.job_id.clone());
            if spill_bytes > 0 {
                st.spill_order.push_back(SpillEntry {
                    kind: SpillKind::Job,
                    id: job.job_id.clone(),
                    bytes: spill_bytes,
                });
            }
            while st.completed.len() > inner.limits.max_retained_jobs {
                if let Some(oldest_id) = st.completed.pop_front() {
                    evict_history_job(&mut st, &oldest_id, &mut actions);
                }
            }
            enforce_spill_budget(&mut st, inner.limits.max_retained_spill_bytes, &mut actions);
        }
        actions
    };

    job.clear_runtime_guards();
    job.notify_finished();
    execute_eviction_actions(actions);

    emit_finish_audit(
        &inner.limits.audit_target,
        job,
        status,
        &snapshot,
        error_code,
        hint.as_deref(),
    );
}

fn base_job_audit(job: &JobRecord, phase: &str) -> AuditRecord {
    let mut rec = AuditRecord::now_utc();
    rec.audit_id = job.audit_id.clone();
    rec.tool = Some("job".to_string());
    rec.phase = Some(phase.to_string());
    rec.shell = Some(job.runtime.as_str().to_string());
    rec.cwd = Some(job.cwd.clone());
    rec.command = Some(job.command.clone());
    rec.job_id = Some(job.job_id.clone());
    rec.pid = Some(job.pid());
    rec
}

fn emit_finish_audit(
    target: &AuditTarget,
    job: &JobRecord,
    status: JobStatus,
    snapshot: &ExitSnapshot,
    error_code: Option<ErrorCode>,
    hint: Option<&str>,
) {
    if matches!(target, AuditTarget::Disabled) {
        return;
    }
    let mut rec = base_job_audit(job, "finish");
    rec.status = Some(status.as_str().to_string());
    rec.exit_code = Some(snapshot.exit_code);
    rec.error_code = error_code.map(|c| c.as_str().to_string());
    rec.duration_ms = Some(snapshot.duration_ms);
    rec.stdout_log_path = job
        .handle
        .stdout()
        .spill_path()
        .map(|p| p.to_string_lossy().into_owned());
    rec.stderr_log_path = job
        .handle
        .stderr()
        .spill_path()
        .map(|p| p.to_string_lossy().into_owned());
    if error_code.is_some() {
        rec.reason = hint.map(str::to_string);
    }
    spawn_audit_write(target.clone(), rec);
}

fn emit_stop_failed_audit(target: &AuditTarget, job: &JobRecord) {
    if matches!(target, AuditTarget::Disabled) {
        return;
    }
    spawn_audit_write(target.clone(), base_job_audit(job, "stop-failed"));
}

fn spawn_audit_write(target: AuditTarget, record: AuditRecord) {
    match target {
        AuditTarget::Default => spawn_audit_append(None, record),
        AuditTarget::Path(path) => spawn_audit_append(Some(path), record),
        AuditTarget::Disabled => {}
    }
}
