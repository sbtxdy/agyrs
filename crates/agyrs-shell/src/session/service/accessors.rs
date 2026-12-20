use super::ExecutionService;
use crate::jobs::JobRegistry;
use crate::session::semaphore::FifoSemaphore;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

impl ExecutionService {
    /// Session job and retained-log registry shared with `log_read`, `job_wait`, `job_list`, and `job_kill`.
    pub fn jobs(&self) -> &Arc<JobRegistry> {
        &self.jobs
    }

    /// Session foreground FIFO semaphore.
    pub fn semaphore(&self) -> &Arc<FifoSemaphore> {
        &self.semaphore
    }

    /// Session shutdown cancellation token.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Number of currently running foreground handles not yet handed off or settled.
    pub fn in_flight_count(&self) -> usize {
        self.tracked_handles.in_flight_count()
    }

    /// Number of currently active inline `apply_edits --verify` runs (including slot waiters).
    pub fn verify_in_flight_count(&self) -> usize {
        self.verify_in_flight.load(Ordering::Acquire)
    }

    /// Active inline `apply_edits --verify` runs not yet registered in `tracked_handles`, so
    /// callers summing `in_flight_count() + verify_untracked_in_flight_count()` do not double-count
    /// a running verify child process.
    pub fn verify_untracked_in_flight_count(&self) -> usize {
        self.verify_in_flight
            .load(Ordering::Acquire)
            .saturating_sub(self.verify_tracked_in_flight.load(Ordering::Acquire))
    }

    /// Live PIDs across both in-flight foreground commands and registered running jobs.
    pub fn running_pids(&self) -> Vec<u32> {
        let mut seen = HashSet::new();
        self.tracked_handles.collect_running_pids(&mut seen);
        for pid in self.jobs.running_pids() {
            if pid != 0 {
                seen.insert(pid);
            }
        }
        seen.into_iter().collect()
    }
}
