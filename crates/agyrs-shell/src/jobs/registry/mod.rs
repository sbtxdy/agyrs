//! Per-session job and retained foreground log registry with quota accounting,
//! finish-order and spill-budget eviction, post-exit managed descendant tracking,
//! and session-wide parallel shutdown teardown.

mod lifecycle;
mod record;
mod resources;
mod resources_tail;

pub use record::{JobMode, JobRecord, JobStateSnapshot, JobStatus, RetainedLogRecord};
pub use resources::ResourceLogReadResult;

use crate::exec::{KillReason, ProcessHandle, Runtime};
use crate::jobs::service::StreamSelection;
use crate::output::OutputChannel;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    EXIT_DRAIN_HARD_CAP_MS, KILL_GRACE_MS, MAX_ACTIVE_PROCESSES, MAX_BACKGROUND_JOBS,
    MAX_RETAINED_JOBS, MAX_RETAINED_SPILL_BYTES,
};
use crate::shared::tools::ReachableExits;
use chrono::Utc;
use lifecycle::{
    RegistryInner, RegistryState, SpillEntry, SpillKind, enforce_spill_budget,
    execute_eviction_actions, finalize_job_record, observe_job_lifecycle, remove_job_spill_files,
};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const EXITED_KILL_FAILED_HINT: &str = "the shell already exited while the tree kill could not be confirmed (kill_failed: true): a child process may still be alive. Check and stop any leftover process by its pid.";

/// Destination for asynchronous job finish and stop-failure audit records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AuditTarget {
    /// Append to the default audit log path (`%LOCALAPPDATA%\agyrs-shell\audit.jsonl`).
    #[default]
    Default,
    /// Append to a specific JSONL file path (primarily for isolated tests).
    Path(PathBuf),
    /// Disable audit writes (for unit tests that do not exercise auditing).
    Disabled,
}

/// Configurable capacity and audit limits for [`JobRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryLimits {
    pub max_retained_jobs: usize,
    pub max_retained_spill_bytes: u64,
    pub max_background_jobs: usize,
    pub max_active_processes: usize,
    pub audit_target: AuditTarget,
    pub reachable_exits: ReachableExits,
}

impl Default for RegistryLimits {
    fn default() -> Self {
        Self {
            max_retained_jobs: MAX_RETAINED_JOBS,
            max_retained_spill_bytes: MAX_RETAINED_SPILL_BYTES,
            max_background_jobs: MAX_BACKGROUND_JOBS,
            max_active_processes: MAX_ACTIVE_PROCESSES,
            audit_target: AuditTarget::Default,
            reachable_exits: ReachableExits::all_mcp(),
        }
    }
}

/// Input parameters for registering a live or already-settled [`ProcessHandle`] in [`JobRegistry`].
#[derive(Debug, Clone)]
pub struct JobRegistration {
    pub mode: JobMode,
    pub audit_id: Option<String>,
    pub runtime: Runtime,
    pub distro: Option<String>,
    pub command: String,
    pub cwd: String,
    pub handle: Arc<ProcessHandle>,
    pub requested_timeout_ms: u64,
    pub queued_ms: u64,
    pub warnings: Vec<String>,
    pub spawn_error: Option<(ErrorCode, String)>,
}

/// Input parameters for retaining a completed foreground command's read-only log handle.
#[derive(Debug, Clone)]
pub struct RetainedLogRegistration {
    pub audit_id: Option<String>,
    pub runtime: Runtime,
    pub cwd: String,
    pub merge_stderr: bool,
    pub stdout: OutputChannel,
    pub stderr: OutputChannel,
    pub exit_code: i32,
    pub failed: bool,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
}

/// Per-session registry managing live jobs, completed history, evicted live process trees,
/// and retained read-only foreground logs.
#[derive(Clone)]
pub struct JobRegistry {
    inner: Arc<RegistryInner>,
}

impl fmt::Debug for JobRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobRegistry")
            .field("running_total", &self.running_total())
            .field("active_total", &self.active_total())
            .field("limits", &self.inner.limits)
            .finish()
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Point-in-time consistent snapshot of jobs, optional logs, and active counters for `job_list`.
pub(crate) struct JobListSnapshot {
    pub jobs: Vec<Arc<JobRecord>>,
    pub logs: Vec<Arc<RetainedLogRecord>>,
    pub running_total: usize,
    pub active_total: usize,
    pub running_background: usize,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::with_limits(RegistryLimits::default())
    }

    pub fn with_limits(limits: RegistryLimits) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                limits,
                state: Mutex::new(RegistryState::new()),
            }),
        }
    }

    pub fn limits(&self) -> &RegistryLimits {
        &self.inner.limits
    }

    /// Register a job handle in the session registry.
    ///
    /// Background jobs enforce `max_background_jobs` and `max_active_processes`.
    /// Foreground handoffs (`JobMode::Foreground`) reuse their pre-launch slot and are never
    /// rejected by quotas.
    pub fn register_job(&self, reg: JobRegistration) -> Result<Arc<JobRecord>, ErrorCode> {
        self.register_job_with_foreground_active(reg, 0)
    }

    /// Variant of [`Self::register_job`] accounting for in-flight foreground commands during
    /// background admission checks.
    pub fn register_job_with_foreground_active(
        &self,
        reg: JobRegistration,
        extra_foreground_active: usize,
    ) -> Result<Arc<JobRecord>, ErrorCode> {
        let record = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if reg.mode == JobMode::Background {
                check_background_admission(&mut st, &self.inner.limits, extra_foreground_active)?;
            }
            st.sequence += 1;
            let seq = st.sequence;
            let job_id = new_job_id();
            let job = Arc::new(JobRecord::new(job_id.clone(), seq, reg));
            st.jobs.insert(job_id, Arc::clone(&job));
            job
        };

        if let Some(snapshot) = record.handle.snapshot() {
            finalize_job_record(&self.inner, &record, snapshot);
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let weak_inner = Arc::downgrade(&self.inner);
            let job_ref = Arc::clone(&record);
            rt.spawn(async move {
                observe_job_lifecycle(weak_inner, job_ref).await;
            });
        }

        Ok(record)
    }

    /// Retain a completed foreground command's output channels as a read-only `log_id` handle.
    pub fn register_log(&self, reg: RetainedLogRegistration) -> Arc<RetainedLogRecord> {
        let spill_bytes = reg
            .stdout
            .spill_bytes()
            .saturating_add(reg.stderr.spill_bytes());
        let log_id = new_log_id();

        let (record, actions) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.sequence += 1;
            let seq = st.sequence;
            let rec = Arc::new(RetainedLogRecord {
                log_id: log_id.clone(),
                seq,
                audit_id: reg.audit_id,
                runtime: reg.runtime,
                cwd: reg.cwd,
                merge_stderr: reg.merge_stderr,
                stdout: reg.stdout,
                stderr: reg.stderr,
                created_at: Utc::now(),
                spill_bytes,
                exit_code: reg.exit_code,
                failed: reg.failed,
                timed_out: reg.timed_out,
                killed_by: reg.killed_by,
            });
            st.logs.insert(log_id.clone(), Arc::clone(&rec));
            st.log_order.push_back(log_id.clone());
            if spill_bytes > 0 {
                st.spill_order.push_back(SpillEntry {
                    kind: SpillKind::Log,
                    id: log_id,
                    bytes: spill_bytes,
                });
            }

            let mut actions = Vec::new();
            while st.log_order.len() > self.inner.limits.max_retained_jobs {
                if let Some(oldest_id) = st.log_order.pop_front() {
                    st.remove_spill_entry(SpillKind::Log, &oldest_id);
                    st.evict_log(&oldest_id, &mut actions);
                }
            }
            enforce_spill_budget(
                &mut st,
                self.inner.limits.max_retained_spill_bytes,
                &mut actions,
            );
            (rec, actions)
        };

        execute_eviction_actions(actions);
        record
    }

    /// Look up a job by `job_id`, including evicted handles retained for live descendants.
    pub fn get_job(&self, id: &str) -> Option<Arc<JobRecord>> {
        if id.is_empty() {
            return None;
        }
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.prune_settled_evicted_controls();
        st.jobs
            .get(id)
            .or_else(|| st.evicted_controls.get(id))
            .cloned()
    }

    /// Resolve a live PID using Job Object membership, including descendants of an exited shell.
    pub fn job_id_for_pid(&self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        self.list_snapshot(false).jobs.into_iter().find_map(|job| {
            let owns = job
                .handle
                .command_job()
                .and_then(|tree| tree.contains_pid(pid))
                == Some(true);
            owns.then(|| job.job_id.clone())
        })
    }

    /// Look up a retained read-only foreground log by `log_id`.
    pub fn get_log(&self, id: &str) -> Option<Arc<RetainedLogRecord>> {
        if id.is_empty() {
            return None;
        }
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.logs.get(id).cloned()
    }

    pub(crate) fn evicted_log_bytes(&self, id: &str) -> Option<(u64, u64)> {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.evicted_logs
            .iter()
            .rev()
            .find(|item| item.id == id)
            .map(|item| (item.stdout_bytes, item.stderr_bytes))
    }

    /// Capture jobs, optional logs, and active counters under a single lock so `job_list`
    /// never mixes counts and entries from different instants.
    pub(crate) fn list_snapshot(&self, include_logs: bool) -> JobListSnapshot {
        let mut snap = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_settled_evicted_controls();
            let mut jobs = Vec::with_capacity(st.jobs.len() + st.evicted_controls.len());
            jobs.extend(st.jobs.values().cloned());
            jobs.extend(st.evicted_controls.values().cloned());
            let logs = if include_logs {
                st.logs.values().cloned().collect()
            } else {
                Vec::new()
            };
            JobListSnapshot {
                jobs,
                logs,
                running_total: st.running_job_count(None),
                active_total: st.active_job_count(true),
                running_background: st.running_job_count(Some(JobMode::Background)),
            }
        };
        snap.jobs.sort_by_key(|job| job.seq);
        snap.logs.sort_by_key(|log| log.seq);
        snap
    }

    /// Controlled running jobs across both foreground handoffs and background starts.
    pub fn running_total(&self) -> usize {
        self.running_job_count(None)
    }

    /// Controlled running explicit background jobs (counted against `MAX_BACKGROUND_JOBS`).
    pub fn running_background(&self) -> usize {
        self.running_job_count(Some(JobMode::Background))
    }

    pub fn running_job_count(&self, mode: Option<JobMode>) -> usize {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.running_job_count(mode)
    }

    /// Active jobs for `job_list.active_total`: running (including kill-failed), confirmed
    /// completed descendants, and evicted process-tree control handles.
    pub fn active_total(&self) -> usize {
        self.active_job_count(true)
    }

    pub fn active_job_count(&self, include_completed_descendants: bool) -> usize {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_job_count(include_completed_descendants)
    }

    /// Number of evicted job handles currently held solely for live/unverified descendants.
    pub fn evicted_control_count(&self) -> usize {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.prune_settled_evicted_controls();
        st.evicted_controls.len()
    }

    fn discard_job_inner(&self, id: &str, evicted_only: bool) -> bool {
        let removed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !evicted_only && let Some(job) = st.jobs.get(id) {
                if job.is_running() {
                    return false;
                }
                let removed = st.jobs.remove(id);
                st.remove_completed(id);
                st.remove_spill_entry(SpillKind::Job, id);
                removed
            } else {
                st.evicted_controls.remove(id)
            }
        };
        let Some(job) = removed else {
            return false;
        };
        job.evicted_control.store(false, Ordering::Release);
        job.clear_retained_descendants();
        remove_job_spill_files(&job);
        true
    }

    /// Discard a finished job from the registry and delete its retained spill files.
    /// Returns `false` if the job does not exist or is still running.
    pub fn discard_job(&self, id: &str) -> bool {
        self.discard_job_inner(id, false)
    }

    /// Release an evicted control handle once OS verification confirms its tree is stopped/empty.
    pub fn discard_evicted_job(&self, id: &str) -> bool {
        self.discard_job_inner(id, true)
    }

    /// Return PIDs of all currently running jobs whose direct shell has not yet exited.
    pub fn running_pids(&self) -> Vec<u32> {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.jobs
            .values()
            .filter(|job| job.is_running() && !job.handle.is_exited() && job.pid() != 0)
            .map(|job| job.pid())
            .collect()
    }

    /// Read a bounded UTF-8 slice from a registered job or retained log handle.
    /// Returns `None` if `id` is not registered in this session (never reads arbitrary disk paths).
    pub fn read_resource_log(
        &self,
        id: &str,
        stream: StreamSelection,
        offset: usize,
        limit: usize,
    ) -> Option<ResourceLogReadResult> {
        resources::read_resource_log(self, id, stream, offset, limit)
    }

    /// Read a bounded UTF-8 slice from a registered job or retained log handle,
    /// optionally appending a truncation/continuation notice when capped.
    pub fn read_resource_log_with_notice(
        &self,
        id: &str,
        stream: StreamSelection,
        offset: usize,
        limit: usize,
        append_notice_on_cap: bool,
    ) -> Option<ResourceLogReadResult> {
        resources::read_resource_log_with_notice(
            self,
            id,
            stream,
            offset,
            limit,
            append_notice_on_cap,
        )
    }

    /// Read a bounded UTF-8 tail slice from a registered job or retained log handle.
    pub fn read_resource_log_tail(
        &self,
        id: &str,
        stream: StreamSelection,
        limit: usize,
        append_notice_on_cap: bool,
    ) -> Option<ResourceLogReadResult> {
        resources::read_resource_log_tail(self, id, stream, limit, append_notice_on_cap)
    }

    /// Stop all running jobs, finished history jobs with live managed descendants, and all
    /// evicted control trees in parallel during session shutdown.
    pub async fn kill_all_jobs(&self) {
        let all_jobs = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_settled_evicted_controls();
            let mut jobs = Vec::with_capacity(st.jobs.len() + st.evicted_controls.len());
            jobs.extend(st.jobs.values().cloned());
            jobs.extend(st.evicted_controls.values().cloned());
            jobs
        };

        let mut join_set = JoinSet::new();
        for job in &all_jobs {
            let needs_stop = job.is_running()
                || job.is_evicted_control()
                || job.has_retained_descendants()
                || job.handle.has_live_descendants();
            if !needs_stop {
                continue;
            }
            let job_clone = Arc::clone(job);
            join_set.spawn(async move {
                let was_running = job_clone.is_running();
                let mut res = job_clone.handle.stop(KillReason::Shutdown, 0).await;
                if was_running {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS + KILL_GRACE_MS),
                        job_clone.handle.wait_settled(),
                    )
                    .await;
                    if job_clone.handle.is_exited()
                        && job_clone.handle.command_job().is_some()
                        && job_clone.handle.wsl_control().is_none()
                        && job_clone.handle.has_live_descendants()
                    {
                        res = job_clone.handle.stop(KillReason::Shutdown, 0).await;
                    }
                }
                if !res.kill_failed && !job_clone.handle.has_live_descendants() {
                    job_clone.clear_retained_descendants();
                }
                (job_clone.job_id.clone(), !res.kill_failed)
            });
        }

        let mut stopped_evicted = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok((id, ok)) = joined
                && ok
            {
                stopped_evicted.push(id);
            }
        }

        if !stopped_evicted.is_empty() {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            for id in stopped_evicted {
                if let Some(job) = st.evicted_controls.remove(&id) {
                    job.evicted_control.store(false, Ordering::Release);
                }
            }
        }
    }
}

/// Snapshot of a job's output stream progress used to prevent TOCTOU lost wakeups
/// between inspecting buffers and registering `Notify` listeners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputSnapshot {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_finished: bool,
    pub stderr_finished: bool,
}

impl OutputSnapshot {
    pub fn capture(stdout: &OutputChannel, stderr: &OutputChannel) -> Self {
        Self {
            stdout_bytes: stdout.total_bytes(),
            stderr_bytes: stderr.total_bytes(),
            stdout_finished: stdout.is_finished(),
            stderr_finished: stderr.is_finished(),
        }
    }

    pub fn from_job(job: &JobRecord) -> Self {
        Self::capture(job.handle.stdout(), job.handle.stderr())
    }
}

/// Event-driven wait on a running job until completion, optional output arrival, timeout,
/// or cancellation. Cancelling stops waiting only; the job keeps running independently.
pub async fn wait_for_job_event(
    job: &JobRecord,
    wait_ms: u64,
    cancel: &CancellationToken,
    wake_on_output: bool,
) {
    let observed = wake_on_output.then(|| OutputSnapshot::from_job(job));
    wait_for_job_event_since(job, wait_ms, cancel, observed).await;
}

/// Event-driven wait on a running job that re-checks `observed` AFTER enabling `Notify`
/// waiters so pushes/EOF occurring between buffer inspection and `enable()` never get lost.
pub async fn wait_for_job_event_since(
    job: &JobRecord,
    wait_ms: u64,
    cancel: &CancellationToken,
    observed: Option<OutputSnapshot>,
) {
    if !job.is_running() || cancel.is_cancelled() || wait_ms == 0 {
        return;
    }

    let mut finished_rx = job.subscribe_finished();
    if *finished_rx.borrow() || !job.is_running() {
        return;
    }

    let sleep = tokio::time::sleep(Duration::from_millis(wait_ms));
    tokio::pin!(sleep);

    if let Some(prev) = observed {
        let out_notified = job.handle.stdout().notified();
        let err_notified = job.handle.stderr().notified();
        tokio::pin!(out_notified);
        tokio::pin!(err_notified);
        out_notified.as_mut().enable();
        err_notified.as_mut().enable();

        if !job.is_running() || cancel.is_cancelled() || OutputSnapshot::from_job(job) != prev {
            return;
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            _ = finished_rx.wait_for(|&done| done) => {}
            () = &mut out_notified => {}
            () = &mut err_notified => {}
            () = &mut sleep => {}
        }
    } else {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            _ = finished_rx.wait_for(|&done| done) => {}
            () = &mut sleep => {}
        }
    }
}

fn check_background_admission(
    st: &mut RegistryState,
    limits: &RegistryLimits,
    extra_foreground_active: usize,
) -> Result<(), ErrorCode> {
    if st.running_job_count(Some(JobMode::Background)) >= limits.max_background_jobs {
        return Err(ErrorCode::TooManyJobs);
    }
    if st
        .active_job_count(false)
        .saturating_add(extra_foreground_active)
        >= limits.max_active_processes
    {
        return Err(ErrorCode::TooManyJobs);
    }
    Ok(())
}

fn new_job_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let suffix = Uuid::new_v4().simple().to_string();
    format!("job-{millis:x}-{}", &suffix[..6])
}

fn new_log_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("log-{}", &hex[..24])
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
