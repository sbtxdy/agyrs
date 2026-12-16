//! Tier 4 job and retained foreground log registry, event-driven text/port readiness
//! waiters, and protocol-independent job query/list/stop services.

mod failure_context;
mod kill;
mod list;
mod outcomes;
mod port_wait;
mod read;
mod read_pages;
mod registry;
mod service;
mod text_wait;
mod verify_compact;
mod wait;
mod wait_many;
mod write;

pub(crate) use kill::{StopJobRequest, StopJobsRequest, stop_job, stop_jobs};
pub(crate) use list::{JobListRequest, JobListStatus, list_job_summaries};
pub(crate) use outcomes::StreamPair;
#[cfg(test)]
pub(crate) use read::read_job;
pub(crate) use read::{PreparedRead, ReadJobRequest, prepare_read, read_prepared_job};
pub use registry::{AuditTarget, JobRegistry, RegistryLimits};
pub(crate) use registry::{
    JobMode, JobRecord, JobRegistration, RetainedLogRecord, RetainedLogRegistration,
};
pub(crate) use service::{
    ReadOptions, ReadTarget, ReadySpec, StreamSelection, suggested_log_page_bytes,
};
pub(crate) use text_wait::error_abort_regex;
pub(crate) use wait::validate_readiness;
pub(crate) use wait_many::wait_many as wait_for_exits;
pub(crate) use write::{WriteJobRequest, write_failure, write_job};
