//! Tier 4 job and retained foreground log registry, event-driven text/port readiness
//! waiters, and protocol-independent job query/list/stop services.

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

pub use kill::{StopJobRequest, StopJobsRequest, stop_job, stop_jobs};
pub use list::{JobListRequest, JobListStatus, list_job_summaries};
pub use outcomes::{MissingHandleOutcome, StreamPair};
pub use port_wait::{PortWaitOutcome, ReadyPortSpec, wait_for_port};
pub use read::{
    PreparedRead, ReadJobRequest, prepare_read, read_job, read_job_with_compactor,
    read_prepared_job,
};
pub use registry::{
    AuditTarget, EXITED_KILL_FAILED_HINT, JobMode, JobRecord, JobRegistration, JobRegistry,
    JobStateSnapshot, JobStatus, OutputSnapshot, RegistryLimits, RetainedLogRecord,
    RetainedLogRegistration, wait_for_job_event, wait_for_job_event_since,
};
pub use service::{
    ReadOptions, ReadTarget, ReadySpec, StreamSelection, directory_key, job_payload,
    suggested_log_page_bytes, suggested_log_page_bytes_with_encoding,
};
pub(crate) use text_wait::error_abort_regex;
pub use text_wait::{
    ReadyTextSpec, SearchResume, TextMatch, TextWaitOutcome, WaitOptions, wait_for_text,
};
pub use wait::validate_readiness;
