use super::{LspDetectedServer, LspError, LspTransport};
use agyrs_win32::win32::{CommandJob, is_same_process_alive, process_creation_time_100ns};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::process::ExitStatus;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

pub(super) const REAP_TIMEOUT: Duration = Duration::from_millis(1_500);

pub(super) struct JobTree {
    pub(super) job: CommandJob,
    members: HashMap<u32, u64>,
}

impl JobTree {
    pub(super) fn new(job: CommandJob) -> Self {
        Self {
            job,
            members: HashMap::new(),
        }
    }

    // Accounting can reach zero before all process handles are signaled. Save
    // identities before graceful exit and again just before TerminateJobObject.
    pub(super) fn remember_members(&mut self) {
        match self.job.job_pids() {
            Ok(pids) => {
                for pid in pids {
                    if let Some(created) = process_creation_time_100ns(pid) {
                        self.members.insert(pid, created);
                    }
                }
            }
            Err(err) => eprintln!("LSP: failed to enumerate job members: {err}"),
        }
    }

    async fn wait_until_empty(mut self) -> io::Result<()> {
        let deadline = Instant::now() + REAP_TIMEOUT;
        loop {
            let active = self.job.active_processes()?;
            if active == 0 {
                self.members
                    .retain(|&pid, created| is_same_process_alive(pid, *created));
                if self.members.is_empty() {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "job has {active} active processes, {} unconfirmed exits",
                        self.members.len()
                    ),
                ));
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
}

// Track the OS waiter from spawn, including starts cancelled before an LspClient
// exists and clients already evicted from the slot. Never keep a server alive.
#[derive(Default)]
pub(crate) struct TransportRegistry(Mutex<Vec<Weak<LspTransport>>>);

impl TransportRegistry {
    pub(crate) fn spawn(
        &self,
        detected: &LspDetectedServer,
    ) -> Result<Arc<LspTransport>, LspError> {
        let transport = LspTransport::spawn(detected)?;
        let mut entries = self.0.lock();
        entries.retain(|entry| entry.strong_count() > 0);
        entries.push(Arc::downgrade(&transport));
        Ok(transport)
    }

    pub(crate) fn pending(&self) -> Vec<Arc<LspTransport>> {
        self.0
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|transport| !transport.is_reaped())
            .collect()
    }
}

impl LspTransport {
    pub(crate) async fn terminate_and_wait(transports: &[Arc<Self>]) {
        for transport in transports {
            transport.force_kill_now();
        }
        // All OS waits run concurrently. Charge a single grace period to the CLI.
        let deadline = Instant::now() + REAP_TIMEOUT;
        for transport in transports {
            transport
                .wait_for_reap(deadline.saturating_duration_since(Instant::now()))
                .await;
        }
    }

    pub(super) async fn wait_for_reap(&self, budget: Duration) {
        let mut result = self.reap_result.subscribe();
        let _ = timeout(budget, result.wait_for(Option::is_some)).await;
    }

    pub(super) fn terminate_job(&self) {
        let result = self.job.lock().as_mut().map(|tree| {
            tree.remember_members();
            tree.job.terminate(1)
        });
        if let Some(Err(err)) = result {
            self.handle_termination_failure(err);
        }
    }

    pub(super) fn handle_termination_failure(&self, err: io::Error) {
        let mut owned = self.job.lock();
        if let Some(tree) = owned.as_ref()
            && !matches!(tree.job.active_processes(), Ok(0))
        {
            // KILL_ON_JOB_CLOSE is the fallback. Without a handle we cannot
            // verify the job is empty, so this path must never report reaped.
            eprintln!(
                "LSP {}: terminating job failed, closing handle: {err}",
                self.server_name
            );
            owned.take();
        }
    }

    pub(super) async fn finish_reap(&self, status: io::Result<ExitStatus>) {
        self.force_kill_now();
        let tree = self.job.lock().take();
        let result = match (status, tree) {
            (Err(err), _) => Err(err),
            (Ok(_), None) => Err(io::Error::other("job handle closed before verification")),
            (Ok(_), Some(tree)) => tree.wait_until_empty().await,
        };
        if let Err(err) = &result {
            eprintln!(
                "LSP {}: process exit verification failed: {err}",
                self.server_name
            );
        }
        self.reap_result.send_replace(Some(result.is_ok()));
    }
}
