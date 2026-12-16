//! Session-bound operations on registered jobs and retained logs.

use super::ExecutionService;
use crate::exec::Heartbeat;
use crate::jobs::{
    JobListRequest, PreparedRead, ReadJobRequest, StopJobRequest, StopJobsRequest, WriteJobRequest,
    list_job_summaries, prepare_read, read_prepared_job, stop_job, stop_jobs, write_job,
};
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
        read_prepared_job(
            req,
            &self.jobs,
            prepared,
            cancel,
            heartbeat,
            compact_screen_budget,
            self.output_compactor.as_deref(),
        )
        .await
    }

    /// `job_list` query against this session's jobs and retained foreground logs.
    pub fn list_jobs(&self, req: &JobListRequest, compact_screen_budget: Option<usize>) -> Value {
        list_job_summaries(&self.jobs, req, compact_screen_budget)
    }

    /// Write only to a job started with interactive stdin in this session.
    pub(crate) async fn write_job(
        &self,
        req: &WriteJobRequest,
        cancel: CancellationToken,
    ) -> Value {
        write_job(req, &self.jobs, &cancel, &self.shutdown).await
    }

    /// Stop one job's owned process tree in this session.
    pub async fn stop_job(&self, req: &StopJobRequest) -> Value {
        stop_job(req, &self.jobs).await
    }

    /// Stop 1–16 jobs concurrently in this session.
    pub async fn stop_jobs(&self, req: &StopJobsRequest) -> Value {
        stop_jobs(req, &self.jobs).await
    }
}
