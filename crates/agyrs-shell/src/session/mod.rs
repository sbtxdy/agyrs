//! Tier 5 session execution orchestration: strict FIFO concurrency gate, pre-launch
//! admission, foreground result/handoff assembly, parallel `exec_batch` engine, and
//! `ExecutionService`.

mod admission;
mod background;
mod batch;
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

pub use crate::jobs::{ResourceLogReadResult, StreamSelection};
pub use crate::output::{BuildOutputCompactor, CompactCommandInput};
pub use admission::{
    AdmissionOutcome, AdmissionRequest, AdmittedLaunch, StaticWorkspaceProvider, WorkspaceDefault,
    WorkspaceError, WorkspaceFuture, WorkspaceProvider, admit_execution,
};
pub use batch::{
    BatchCommandItem, BatchRequest, PreparedBatchItem, prepare_batch_items, run_batch,
};
pub use foreground_result::{DeferredScreenLog, base_result_map};
pub use inline_verify::{InlineVerifyOutput, InlineVerifyRequest, PendingRetainedLog};
pub use outcomes::{
    BackgroundStartedOutcome, BatchFailureRow, BatchHandoffRow, BatchNotStartedRow, BatchOutcome,
    BatchSuccessLogRow, ExecOutcome, PreviewOverlap,
};
pub use semaphore::{AcquireError, FifoPermit, FifoSemaphore};
pub use service::{
    ExecuteRequest, ExecutionService, ExecutionServiceConfig, JobStartReady, OneShotExecInput,
    ValidatedExec, validate_execute_request,
};
