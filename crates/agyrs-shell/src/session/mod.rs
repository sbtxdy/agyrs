//! Tier 5 session execution orchestration: strict FIFO concurrency gate, pre-launch
//! admission, foreground result/handoff assembly, parallel `exec_batch` engine, and
//! `ExecutionService`.

mod admission;
mod background;
mod batch;
mod batch_dag;
mod batch_fit;
mod foreground;
mod foreground_queue;
mod foreground_result;
mod inline_verify;
mod outcomes;
mod semaphore;
mod service;
mod validate;
mod verify_compact;

pub use crate::output::{BuildOutputCompactor, CompactCommandInput};
pub use admission::WorkspaceError;
pub(crate) use admission::{
    StaticWorkspaceProvider, WorkspaceDefault, WorkspaceFuture, WorkspaceProvider,
};
#[cfg(test)]
pub(crate) use batch::BatchCommandItem;
pub(crate) use batch::BatchRequest;
#[cfg(test)]
pub(crate) use batch::prepare_batch_items;
pub(crate) use foreground_result::base_result_map;
pub use inline_verify::{InlineVerifyRequest, PendingRetainedLog};
#[cfg(test)]
pub(crate) use semaphore::FifoSemaphore;
pub(crate) use service::{
    ExecuteRequest, JobStartReady, OneShotExecInput, validate_execute_request,
};
pub use service::{ExecutionService, ExecutionServiceConfig, ensure_server_job_attached};
