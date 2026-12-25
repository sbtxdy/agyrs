//! Dual-stack (`127.0.0.1` + `::1`) loopback TCP port readiness waiter with
//! Windows Job Object / process-tree ownership verification and foreign-listener backoff.

use crate::jobs::registry::JobRecord;
use crate::jobs::wait::WaitOptions;
use crate::win32::{PortOwnerInfo, lookup_port_owner, probe_loopback_port_owners};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT_MS: u64 = 350;
const RETRY_DISCONNECTED_MS: u64 = 50;
const TABLE_POLL_SCHEDULE_MS: [u64; 6] = [2, 4, 8, 12, 16, 25];
const FOREIGN_BACKOFF_MIN_MS: u64 = 50;
const FOREIGN_BACKOFF_MAX_MS: u64 = 200;

/// Specification for waiting on a job-owned loopback TCP listener port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyPortSpec {
    pub port: u16,
}

/// Outcome of waiting for a job-owned loopback TCP listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortWaitOutcome {
    pub wait_reason: &'static str,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by_job: Option<bool>,
}

impl PortWaitOutcome {
    fn status(wait_reason: &'static str, port: u16) -> Self {
        Self {
            wait_reason,
            port,
            host: None,
            owner_pid: None,
            owned_by_job: None,
        }
    }
}

/// Wait until `job` owns a loopback TCP listener on `spec.port` (checking both
/// `127.0.0.1` and `::1`), process exit, timeout, and cancellation.
pub async fn wait_for_port(
    job: &JobRecord,
    spec: &ReadyPortSpec,
    opts: &WaitOptions,
    cancel: CancellationToken,
) -> PortWaitOutcome {
    wait_for_port_only(job, spec.port, opts.wait_ms, cancel).await
}

enum ProbeResult {
    Listening {
        host: &'static str,
        owner: PortOwnerInfo,
    },
    Exited,
}

// A failed connection on one address must not erase a listener on the other.
#[derive(Default)]
struct ForeignOwners {
    v4: Mutex<Option<PortOwnerInfo>>,
    v6: Mutex<Option<PortOwnerInfo>>,
}

impl ForeignOwners {
    fn current(&self) -> Option<PortOwnerInfo> {
        (*self.v4.lock()).or_else(|| *self.v6.lock())
    }
}

enum DualProbeStep {
    Listening {
        host: &'static str,
        owner: PortOwnerInfo,
    },
    Pending {
        v4: Option<PortOwnerInfo>,
        v6: Option<PortOwnerInfo>,
        backoff: bool,
    },
    TableUnavailable,
}

fn verify_and_connect_owned(
    host: &'static str,
    ip: IpAddr,
    port: u16,
    pid: u32,
    job: Option<&crate::win32::CommandJob>,
) -> Option<PortOwnerInfo> {
    let addr = SocketAddr::new(ip, port);
    let stream =
        TcpStream::connect_timeout(&addr, Duration::from_millis(CONNECT_TIMEOUT_MS)).ok()?;
    drop(stream);
    lookup_port_owner(host, port, pid, job).ok()
}

fn probe_dual_stack_once(
    port: u16,
    pid: u32,
    job: Option<&crate::win32::CommandJob>,
) -> DualProbeStep {
    let Ok((v4, v6)) = probe_loopback_port_owners(port, pid, job) else {
        return DualProbeStep::TableUnavailable;
    };

    // Check job-owned listeners first (127.0.0.1 preferred over ::1), confirming real TCP
    // accept readiness with a fast connect now that the kernel table guarantees `LISTEN`.
    let candidates = [
        ("127.0.0.1", IpAddr::V4(Ipv4Addr::LOCALHOST), v4),
        ("::1", IpAddr::V6(Ipv6Addr::LOCALHOST), v6),
    ];
    for (host, ip, info) in candidates {
        if info.owned_by_job == Some(true)
            && let Some(confirmed) = verify_and_connect_owned(host, ip, port, pid, job)
            && confirmed.owned_by_job == Some(true)
        {
            return DualProbeStep::Listening {
                host,
                owner: confirmed,
            };
        }
    }

    pending_probe(v4, v6)
}

fn pending_probe(v4: PortOwnerInfo, v6: PortOwnerInfo) -> DualProbeStep {
    // Retry unconfirmed job listeners quickly, keeping the other family's diagnostics.
    let unconfirmed = v4.owned_by_job == Some(true) || v6.owned_by_job == Some(true);
    let v4 = (v4.owned_by_job == Some(false)).then_some(v4);
    let v6 = (v6.owned_by_job == Some(false)).then_some(v6);
    DualProbeStep::Pending {
        v4,
        v6,
        backoff: !unconfirmed && (v4.is_some() || v6.is_some()),
    }
}

async fn probe_single_host_fallback(
    job: &JobRecord,
    host: &'static str,
    ip: IpAddr,
    port: u16,
    last_owner: &Mutex<Option<PortOwnerInfo>>,
    fallback_first: (Arc<AtomicUsize>, watch::Sender<bool>),
) -> ProbeResult {
    let addr = SocketAddr::new(ip, port);
    let mut foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
    let mut reported_first = false;

    loop {
        if !job.is_running() {
            return ProbeResult::Exited;
        }

        let handle = Arc::clone(&job.handle);
        let pid = job.pid();
        let probe_res = tokio::task::spawn_blocking(move || {
            let stream =
                TcpStream::connect_timeout(&addr, Duration::from_millis(CONNECT_TIMEOUT_MS))
                    .ok()?;
            drop(stream);
            lookup_port_owner(host, port, pid, handle.command_job()).ok()
        })
        .await
        .ok()
        .flatten();

        *last_owner.lock() = probe_res.filter(|owner| owner.owned_by_job == Some(false));
        if let Some(owner) = probe_res {
            if !job.is_running() {
                return ProbeResult::Exited;
            }
            if owner.owned_by_job == Some(true) {
                return ProbeResult::Listening { host, owner };
            }

            if !reported_first {
                reported_first = true;
                if fallback_first.0.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = fallback_first.1.send(true);
                }
            }
            let wait = Duration::from_millis(foreign_backoff_ms);
            foreign_backoff_ms = (foreign_backoff_ms.saturating_mul(2)).min(FOREIGN_BACKOFF_MAX_MS);
            tokio::time::sleep(wait).await;
        } else {
            if !reported_first {
                reported_first = true;
                if fallback_first.0.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = fallback_first.1.send(true);
                }
            }
            foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
            tokio::time::sleep(Duration::from_millis(RETRY_DISCONNECTED_MS)).await;
        }
    }
}

async fn probe_dual_stack(
    job: &JobRecord,
    port: u16,
    owners: &ForeignOwners,
    first_probe_tx: watch::Sender<bool>,
) -> ProbeResult {
    let mut poll_step = 0usize;
    let mut foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;

    loop {
        if !job.is_running() {
            return ProbeResult::Exited;
        }

        let handle = Arc::clone(&job.handle);
        let pid = job.pid();
        let step = tokio::task::spawn_blocking(move || {
            probe_dual_stack_once(port, pid, handle.command_job())
        })
        .await
        .unwrap_or(DualProbeStep::TableUnavailable);

        if !job.is_running() {
            return ProbeResult::Exited;
        }

        match step {
            DualProbeStep::Listening { host, owner } => {
                return ProbeResult::Listening { host, owner };
            }
            DualProbeStep::Pending { v4, v6, backoff } => {
                *owners.v4.lock() = v4;
                *owners.v6.lock() = v6;
                let _ = first_probe_tx.send(true);
                let wait_ms = if backoff {
                    poll_step = 0;
                    let wait_ms = foreign_backoff_ms;
                    foreign_backoff_ms =
                        (foreign_backoff_ms.saturating_mul(2)).min(FOREIGN_BACKOFF_MAX_MS);
                    wait_ms
                } else {
                    foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
                    let wait_ms =
                        TABLE_POLL_SCHEDULE_MS[poll_step.min(TABLE_POLL_SCHEDULE_MS.len() - 1)];
                    poll_step = poll_step.saturating_add(1);
                    wait_ms
                };
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            DualProbeStep::TableUnavailable => {
                let pending = Arc::new(AtomicUsize::new(2));
                let probe_v4 = probe_single_host_fallback(
                    job,
                    "127.0.0.1",
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port,
                    &owners.v4,
                    (Arc::clone(&pending), first_probe_tx.clone()),
                );
                let probe_v6 = probe_single_host_fallback(
                    job,
                    "::1",
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                    port,
                    &owners.v6,
                    (pending, first_probe_tx),
                );
                return tokio::select! {
                    biased;
                    res = probe_v4 => res,
                    res = probe_v6 => res,
                };
            }
        }
    }
}

async fn wait_for_port_only(
    job: &JobRecord,
    port: u16,
    wait_ms: u64,
    cancel: CancellationToken,
) -> PortWaitOutcome {
    if cancel.is_cancelled() {
        return PortWaitOutcome::status("cancelled", port);
    }
    if !job.is_running() {
        return PortWaitOutcome::status("exited", port);
    }

    let owners = ForeignOwners::default();
    let mut finished_rx = job.subscribe_finished();
    let start = tokio::time::Instant::now();
    let (first_probe_tx, mut first_probe_rx) = watch::channel(false);
    let probe = probe_dual_stack(job, port, &owners, first_probe_tx);
    let timeout = async {
        tokio::time::sleep_until(start + Duration::from_millis(wait_ms)).await;
        // Short waits still get one chance at owner diagnostics. Charge queueing
        // and probing to the same connect budget, measured from the start.
        if wait_ms < CONNECT_TIMEOUT_MS {
            let _ = tokio::time::timeout_at(
                start + Duration::from_millis(CONNECT_TIMEOUT_MS),
                first_probe_rx.wait_for(|done| *done),
            )
            .await;
        }
    };
    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => ("cancelled", None, None),
        _ = finished_rx.wait_for(|done| *done) => ("exited", None, None),
        res = probe => match res {
            ProbeResult::Listening { host, owner } => {
                ("listening", Some(host), Some(owner))
            }
            ProbeResult::Exited => ("exited", None, None),
        },
        () = timeout => ("timeout", None, None),
    };

    let owner_info = outcome.2.or_else(|| owners.current());

    PortWaitOutcome {
        host: outcome.1.map(str::to_string),
        owner_pid: owner_info.and_then(|o| o.owner_pid),
        owned_by_job: owner_info.and_then(|o| o.owned_by_job),
        ..PortWaitOutcome::status(outcome.0, port)
    }
}

#[cfg(test)]
#[path = "port_wait_tests.rs"]
mod tests;
