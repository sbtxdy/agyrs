//! Session-scoped diagnostic probe tracker: links per-request and session cancellation,
//! tracks live child probe handles, and drains every in-flight probe on session close
//! without cross-session interference.

use super::doctor::{DoctorQuery, DoctorReport, diagnose_host};
use super::system_checks::{
    FileLocksDiagnosis, PortListenersDiagnosis, diagnose_file_locks, diagnose_port_listeners,
};
use super::wsl_doctor::{WslDoctorReport, diagnose_wsl};
use parking_lot::Mutex;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct TrackerInner {
    closed: bool,
    active_count: usize,
}

/// Per-session tracker coordinating cancellation and teardown of all in-flight diagnostics.
///
/// Cloning shares the same session scope; creating a new [`DiagnosticsTracker::new`] isolates
/// a separate session so closing session A never cancels probes belonging to session B.
#[derive(Clone)]
pub struct DiagnosticsTracker {
    inner: Arc<Mutex<TrackerInner>>,
    session_cancel: CancellationToken,
    idle_notify: Arc<Notify>,
}

impl Default for DiagnosticsTracker {
    fn default() -> Self {
        Self::new()
    }
}

struct ProbeGuard {
    probe_cancel: CancellationToken,
    forwarder: Option<JoinHandle<()>>,
    inner: Arc<Mutex<TrackerInner>>,
    idle_notify: Arc<Notify>,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if let Some(task) = self.forwarder.take() {
            task.abort();
        }
        self.probe_cancel.cancel();

        let became_idle = {
            let mut inner = self.inner.lock();
            inner.active_count = inner.active_count.saturating_sub(1);
            inner.active_count == 0
        };
        if became_idle {
            self.idle_notify.notify_waiters();
        }
    }
}

impl DiagnosticsTracker {
    /// Create a fresh session-scoped diagnostics tracker.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TrackerInner::default())),
            session_cancel: CancellationToken::new(),
            idle_notify: Arc::new(Notify::new()),
        }
    }

    fn begin_probe(&self, request_cancel: CancellationToken) -> (ProbeGuard, CancellationToken) {
        let probe_cancel = self.session_cancel.child_token();

        let already_closed = {
            let mut inner = self.inner.lock();
            let closed = inner.closed;
            if closed || request_cancel.is_cancelled() {
                probe_cancel.cancel();
            }
            inner.active_count += 1;
            closed
        };

        let forwarder = (!already_closed && !probe_cancel.is_cancelled()).then(|| {
            let target = probe_cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    () = request_cancel.cancelled() => target.cancel(),
                    () = target.cancelled() => {}
                }
            })
        });

        let guard = ProbeGuard {
            probe_cancel: probe_cancel.clone(),
            forwarder,
            inner: Arc::clone(&self.inner),
            idle_notify: Arc::clone(&self.idle_notify),
        };

        (guard, probe_cancel)
    }

    async fn run_tracked<F, Fut, T>(&self, request_cancel: CancellationToken, probe: F) -> T
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = T>,
    {
        let (_guard, probe_cancel) = self.begin_probe(request_cancel);
        probe(probe_cancel).await
    }

    /// Run host Bash / PowerShell `doctor` under session tracking.
    pub async fn diagnose_host(
        &self,
        query: DoctorQuery,
        default_cwd: Option<PathBuf>,
        request_cancel: CancellationToken,
    ) -> DoctorReport {
        self.run_tracked(request_cancel, |cancel| {
            diagnose_host(query, default_cwd, cancel)
        })
        .await
    }

    /// Run `wsl_doctor` under session tracking.
    pub async fn diagnose_wsl(
        &self,
        cwd: Option<&str>,
        default_cwd: Option<&Path>,
        request_cancel: CancellationToken,
    ) -> WslDoctorReport {
        self.run_tracked(request_cancel, |cancel| {
            diagnose_wsl(cwd, default_cwd, cancel)
        })
        .await
    }

    /// Run `port_listeners` under session tracking.
    pub async fn diagnose_port_listeners(
        &self,
        port: u16,
        check_excluded: bool,
        request_cancel: CancellationToken,
    ) -> PortListenersDiagnosis {
        self.run_tracked(request_cancel, |cancel| {
            diagnose_port_listeners(port, check_excluded, cancel)
        })
        .await
    }

    /// Run `file_locks` under session tracking.
    pub async fn diagnose_file_locks(
        &self,
        path: &Path,
        request_cancel: CancellationToken,
    ) -> FileLocksDiagnosis {
        self.run_tracked(request_cancel, |cancel| diagnose_file_locks(path, cancel))
            .await
    }

    /// Immediately cancel all in-flight diagnostics in this session and wait for every
    /// in-flight probe (and any child process cleanup) to finish unwinding.
    pub async fn close(&self) {
        self.inner.lock().closed = true;
        self.session_cancel.cancel();

        loop {
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            // Register waiter before reading active count so a concurrent drop cannot slip past.
            notified.as_mut().enable();
            let remaining = self.inner.lock().active_count;
            if remaining == 0 {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::error_code::ErrorCode;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    fn is_closed(tracker: &DiagnosticsTracker) -> bool {
        tracker.inner.lock().closed
    }

    fn active_probes(tracker: &DiagnosticsTracker) -> usize {
        tracker.inner.lock().active_count
    }

    #[tokio::test]
    async fn close_cancels_and_awaits_in_flight_probes_without_affecting_other_sessions() {
        let session_a = DiagnosticsTracker::new();
        let session_b = DiagnosticsTracker::new();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_clone = Arc::clone(&cleaned_up);

        let a_clone = session_a.clone();
        let task_a = tokio::spawn(async move {
            a_clone
                .run_tracked(CancellationToken::new(), |cancel| async move {
                    let _ = started_tx.send(());
                    cancel.cancelled().await;
                    // Simulate async cleanup work that `close()` must wait for before returning.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    cleaned_up_clone.store(true, Ordering::SeqCst);
                    "cancelled-a"
                })
                .await
        });

        let (b_started_tx, b_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (b_release_tx, b_release_rx) = tokio::sync::oneshot::channel::<()>();
        let b_clone = session_b.clone();
        let task_b = tokio::spawn(async move {
            b_clone
                .run_tracked(CancellationToken::new(), |cancel| async move {
                    let _ = b_started_tx.send(());
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => "cancelled-b",
                        _ = b_release_rx => "completed-b",
                    }
                })
                .await
        });

        started_rx.await.unwrap();
        b_started_rx.await.unwrap();
        assert_eq!(active_probes(&session_a), 1);
        assert_eq!(active_probes(&session_b), 1);

        // Closing session A cancels A's probe, waits for cleanup, and leaves session B running.
        session_a.close().await;
        assert!(is_closed(&session_a));
        assert_eq!(active_probes(&session_a), 0);
        assert!(cleaned_up.load(Ordering::SeqCst));
        assert_eq!(task_a.await.unwrap(), "cancelled-a");

        assert!(!is_closed(&session_b));
        assert_eq!(active_probes(&session_b), 1);
        let _ = b_release_tx.send(());
        assert_eq!(task_b.await.unwrap(), "completed-b");
        assert_eq!(active_probes(&session_b), 0);
    }

    #[tokio::test]
    async fn closed_tracker_immediately_cancels_subsequent_diagnoses() {
        let tracker = DiagnosticsTracker::new();
        tracker.close().await;

        let host = tracker
            .diagnose_host(DoctorQuery::default(), None, CancellationToken::new())
            .await;
        assert!(!host.ok);
        assert_eq!(host.error_code, Some(ErrorCode::Cancelled));

        let wsl = tracker
            .diagnose_wsl(Some("/tmp"), None, CancellationToken::new())
            .await;
        assert!(!wsl.ok);
        assert_eq!(wsl.error_code, Some(ErrorCode::Cancelled));

        let port = tracker
            .diagnose_port_listeners(80, false, CancellationToken::new())
            .await;
        assert!(!port.ok);
        assert_eq!(port.error_code, Some(ErrorCode::Cancelled));

        let locks = tracker
            .diagnose_file_locks(Path::new(r"C:\Windows\win.ini"), CancellationToken::new())
            .await;
        assert!(!locks.ok);
        assert_eq!(locks.error_code, Some(ErrorCode::Cancelled));
    }

    #[tokio::test]
    async fn per_request_cancellation_cancels_only_that_probe() {
        let tracker = DiagnosticsTracker::new();
        let req_cancel = CancellationToken::new();
        let req_cancel_trigger = req_cancel.clone();

        let t1 = tracker.clone();
        let probe1 = tokio::spawn(async move {
            t1.run_tracked(req_cancel, |cancel| async move {
                cancel.cancelled().await;
                "req-cancelled"
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(active_probes(&tracker), 1);
        req_cancel_trigger.cancel();

        assert_eq!(probe1.await.unwrap(), "req-cancelled");
        assert_eq!(active_probes(&tracker), 0);
        assert!(!is_closed(&tracker));
    }
}
