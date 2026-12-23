//! Tier 4 job and retained foreground log registry, event-driven text/port readiness
//! waiters, and protocol-independent job query/list/stop services.

mod error_regex;
mod failure_context;
mod kill;
mod list;
mod outcomes;
mod port_wait;
mod read;
mod read_pages;
mod registry;
mod service;
mod verify_compact;
mod wait;
mod wait_many;

pub(crate) use error_regex::error_abort_regex;
pub(crate) use kill::{StopJobRequest, StopJobsRequest, stop_job, stop_jobs, stop_jobs_with_wire};
pub(crate) use list::{JobListRequest, JobListStatus, list_job_summaries};
pub(crate) use outcomes::StreamPair;
#[cfg(test)]
pub(crate) use read::read_job;
pub(crate) use read::{
    PreparedRead, ReadJobRequest, ReadPreparedOptions, prepare_read, read_prepared_job,
    read_prepared_job_with_wire,
};
pub use registry::{AuditTarget, JobRegistry, RegistryLimits};
pub(crate) use registry::{
    JobMode, JobRecord, JobRegistration, JobRegistrationOptions, RetainedLogRecord,
    RetainedLogRegistration,
};
#[cfg(test)]
pub(crate) use service::test_support;
pub(crate) use service::{
    ReadOptions, ReadTarget, ReadySpec, StreamSelection, suggested_log_page_bytes,
};
pub(crate) use wait::validate_readiness;
pub(crate) use wait_many::wait_many as wait_for_exits;
