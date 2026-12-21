//! Session-bound operations on registered jobs and retained logs.

use super::ExecutionService;
use crate::exec::Heartbeat;
use crate::jobs::{
    JobListRequest, PreparedRead, ReadJobRequest, ReadPreparedOptions, StopJobRequest,
    StopJobsRequest, list_job_summaries, prepare_read, read_prepared_job_with_wire, stop_job,
    stop_jobs, stop_jobs_with_wire,
};
use crate::shared::present::ShellWireBudget;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

impl ExecutionService {
    /// Upfront validation and regex precompilation for `log_read` / `job_wait` against this session.
    pub fn prepare_read(&self, req: &ReadJobRequest) -> Result<PreparedRead, String> {
        prepare_read(req, &self.jobs)
    }

    /// Execute a previously validated `log_read` / `job_wait` request against this session's jobs/logs.
    pub async fn read_prepared(
        &self,
        req: &ReadJobRequest,
        prepared: PreparedRead,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
    ) -> Value {
        self.read_prepared_with_wire(
            req,
            prepared,
            cancel,
            heartbeat,
            compact_screen_budget,
            None,
        )
        .await
    }

    /// Execute a prepared read with an explicit final JSON-RPC wire budget.
    pub(crate) async fn read_prepared_with_wire(
        &self,
        req: &ReadJobRequest,
        prepared: PreparedRead,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
        wire_budget: Option<ShellWireBudget>,
    ) -> Value {
        read_prepared_job_with_wire(
            req,
            &self.jobs,
            prepared,
            cancel,
            ReadPreparedOptions {
                heartbeat,
                compact_screen_budget,
                compactor: self.output_compactor.as_deref(),
                wire_budget,
            },
        )
        .await
    }

    /// `job_list` query against this session's jobs and retained foreground logs.
    pub fn list_jobs(&self, req: &JobListRequest, compact_screen_budget: Option<usize>) -> Value {
        list_job_summaries(&self.jobs, req, compact_screen_budget)
    }

    /// Stop one job's owned process tree in this session.
    pub async fn stop_job(&self, req: &StopJobRequest) -> Value {
        stop_job(req, &self.jobs).await
    }

    /// Stop 1–16 jobs concurrently in this session.
    pub async fn stop_jobs(&self, req: &StopJobsRequest) -> Value {
        stop_jobs(req, &self.jobs).await
    }

    /// Stop 1–16 jobs concurrently and compact per-row fields to stay inside `wire`.
    pub(crate) async fn stop_jobs_with_wire(
        &self,
        req: &StopJobsRequest,
        wire: ShellWireBudget,
    ) -> Value {
        stop_jobs_with_wire(req, &self.jobs, Some(wire)).await
    }
}
