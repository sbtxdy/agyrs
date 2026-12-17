//! One-shot host notifications, root discovery and resident acknowledgements.

use super::{
    DiscoveryPurpose, IpcCandidate, MAX_DISCOVERY_CANDIDATES, collect_candidates,
    connect_named_pipe,
};
use crate::ipc::{
    self, IPC_PROTOCOL_VERSION, MAX_DISCOVERY_SCAN_FILES, SessionDiscoveryRecord,
    collect_discovery_files_newest_first, ipc_disabled_by_env, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_ndjson_value,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use tokio::io::BufReader;
use tokio::time::{Duration, Instant, timeout};

pub(super) fn ambiguous_servers(candidates: &[IpcCandidate]) -> String {
    let pids: Vec<_> = candidates.iter().filter_map(|c| c.pid).take(4).collect();
    format!(
        "Ambiguous checkpoint session: {} candidate servers (PIDs {pids:?}). Specify session_id (CLI --session-id) using the current full ID from CODEX_THREAD_ID, Antigravity conversationId or AGYRS_SESSION_ID. [effects: none]",
        candidates.len()
    )
}

/// Recheck on each unbound request. A peer may have started or exited since
/// the previous call, even if neither host has delivered a lifecycle event.
pub(in crate::ipc) fn check_default_scope(dir: &Path, root: &Path) -> Result<(), String> {
    let candidates = super::discover_residents(
        root,
        dir,
        Some(&ipc::is_owned_process_record_alive),
        DiscoveryPurpose::DefaultScope,
    );
    if candidates
        .iter()
        .any(|server| server.pid != Some(std::process::id()))
    {
        return Err(ambiguous_servers(&candidates));
    }
    Ok(())
}

fn collect_unverified_session_candidates(runtime_dir_override: Option<&Path>) -> Vec<IpcCandidate> {
    let Some(dir) = runtime_dir_override
        .map(Path::to_path_buf)
        .or_else(resolve_ipc_runtime_dir)
    else {
        return Vec::new();
    };
    let files = collect_discovery_files_newest_first(&dir, &["session-"]);
    let self_pid = std::process::id();
    let mut empty_roots = Vec::new();
    let mut unverified_fallback = Vec::new();
    for path in files.into_iter().take(MAX_DISCOVERY_SCAN_FILES) {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(record) = SessionDiscoveryRecord::from_json_str(&raw) else {
            continue;
        };
        if !record.roots.is_empty() && record.roots_verified {
            continue;
        }
        if record.pid != self_pid
            && !ipc::is_owned_process_record_alive(
                record.pid,
                record.created_at_ms,
                record.process_creation_100ns,
            )
        {
            continue;
        }
        let is_empty = record.roots.is_empty();
        let cand = IpcCandidate {
            endpoint: record.endpoint,
            token: record.token,
            discovery_path: Some(path),
            pid: Some(record.pid),
            created_at_ms: record.created_at_ms,
            specificity: 0,
            roots_verified: false,
            build_profile: record.build_profile,
            sessions: record.sessions,
        };
        if is_empty {
            empty_roots.push(cand);
        } else {
            unverified_fallback.push(cand);
        }
    }
    empty_roots.extend(unverified_fallback);
    empty_roots
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registration {
    Bind,
    RootsOnly,
    Ambiguous,
}

struct Target {
    server: IpcCandidate,
    registration: Registration,
}

fn registration_targets(
    mut matched: Vec<IpcCandidate>,
    cold: impl FnOnce() -> Vec<IpcCandidate>,
    owner: Option<(u32, u64)>,
    identify: impl Fn(u32) -> Option<(u32, u64)>,
) -> Vec<Target> {
    let profile = ipc::current_ipc_build_profile();
    let compatible = |c: &IpcCandidate| c.build_profile.as_deref().is_none_or(|p| p == profile);
    matched.retain(compatible);
    // A caller-specified endpoint is already an exclusive connection.
    if matched.len() == 1 && matched[0].pid.is_none() {
        return vec![Target {
            server: matched.remove(0),
            registration: Registration::Bind,
        }];
    }
    // Include cold workers even on a retry. A previous root-only claim must
    // not make one of two unidentified workers look like an exclusive match.
    let mut residents: Vec<_> = matched.into_iter().map(|server| (server, false)).collect();
    for server in cold().into_iter().filter(compatible) {
        if let Some((_, unverified)) = residents
            .iter_mut()
            .find(|(known, _)| known.endpoint == server.endpoint && known.token == server.token)
        {
            // A matching fallback cwd is still unverified.
            *unverified = true;
        } else {
            residents.push((server, true));
        }
    }
    let total = residents.len();
    let mut peers = Vec::new();
    let mut same_host = Vec::new();
    let mut unknown = Vec::new();
    for (server, cold) in residents {
        match server.pid.and_then(&identify) {
            Some(host) if Some(host) == owner => same_host.push((server, cold)),
            None => unknown.push((server, cold)),
            Some(_) if !cold => peers.push(Target {
                server,
                registration: Registration::RootsOnly,
            }),
            Some(_) => {}
        }
    }
    let (candidates, unique) = if same_host.is_empty() {
        (unknown, total == 1)
    } else {
        peers.extend(
            unknown
                .into_iter()
                .filter(|(_, cold)| !cold)
                .map(|(server, _)| Target {
                    server,
                    registration: Registration::RootsOnly,
                }),
        );
        let unique = same_host.len() == 1;
        (same_host, unique)
    };
    // One announcement can discover at most one new workspace. Other known
    // windows receive roots, never the announcing window's conversation ID.
    let registration = if unique {
        Registration::Bind
    } else {
        Registration::Ambiguous
    };
    let mut targets = Vec::new();
    for (server, cold) in candidates {
        if !cold || targets.is_empty() {
            targets.push(Target {
                server,
                registration,
            });
        }
    }
    targets.extend(peers);
    targets.truncate(MAX_DISCOVERY_CANDIDATES);
    targets
}

fn collect_session_candidates(
    workspace_roots: &[PathBuf],
    runtime_dir_override: Option<&Path>,
) -> Vec<Target> {
    let mut matched = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in workspace_roots {
        for cand in collect_candidates(root, runtime_dir_override) {
            if seen.insert((cand.endpoint.clone(), cand.token.clone())) {
                matched.push(cand);
            }
        }
    }
    registration_targets(
        matched,
        || collect_unverified_session_candidates(runtime_dir_override),
        agyrs_win32::win32::host_process_identity(std::process::id()),
        agyrs_win32::win32::host_process_identity,
    )
}

async fn send_register_session_one(
    target: &Target,
    root_strings: &[String],
    conversation_id: Option<&str>,
    deadline: Instant,
) -> bool {
    let candidate = &target.server;
    let Ok(mut stream) = connect_named_pipe(&candidate.endpoint, deadline).await else {
        return false;
    };
    let mut frame = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": ipc::REGISTER_SESSION_OP,
        "token": candidate.token,
        "workspace_roots": root_strings,
        "warm_index": true,
    });
    let id = conversation_id.map(str::trim).filter(|s| !s.is_empty());
    match (target.registration, id) {
        (Registration::Bind, Some(cid)) => frame["conversation_id"] = Value::String(cid.to_owned()),
        (Registration::Ambiguous, _) => frame["ambiguous_session"] = Value::Bool(true),
        _ => {}
    }
    let Some(rem_write) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    if !matches!(
        timeout(rem_write, write_ndjson_value(&mut stream, &frame)).await,
        Ok(Ok(()))
    ) {
        return false;
    }
    let Some(rem_read) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    let mut reader = BufReader::new(stream);
    let Ok(Ok(Some(line))) =
        timeout(rem_read, read_bounded_ndjson_line_buf(&mut reader, 4096)).await
    else {
        return false;
    };
    let Ok(reply) = serde_json::from_str::<Value>(&line) else {
        return false;
    };
    reply["ok"] == true
        && (target.registration != Registration::Bind
            || id.is_none()
            || reply["session_bound"] == true)
}

/// Announces session start roots and conversation ID to a matching warm IPC session within 150 ms.
/// Always silent on error (zero stderr).
pub async fn notify_session_start(workspace_roots: &[PathBuf], conversation_id: Option<&str>) {
    notify_session_start_in_dir(workspace_roots, conversation_id, None).await;
}

pub(crate) async fn notify_session_start_in_dir(
    workspace_roots: &[PathBuf],
    conversation_id: Option<&str>,
    runtime_dir_override: Option<&Path>,
) {
    let _ = announce_session_in_dir(workspace_roots, conversation_id, runtime_dir_override).await;
}

/// Resident MCP server that acknowledged a `RegisterSession` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionAck {
    pub(crate) discovery_path: PathBuf,
    pub(crate) pid: u32,
    #[serde(default)]
    bound: bool,
    pub(crate) created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) endpoint: Option<String>,
}

fn session_ack_for(target: &Target) -> Option<SessionAck> {
    let candidate = &target.server;
    Some(SessionAck {
        bound: target.registration == Registration::Bind,
        discovery_path: candidate.discovery_path.clone()?,
        pid: candidate.pid?,
        created_at_ms: candidate.created_at_ms,
        endpoint: Some(candidate.endpoint.clone()),
    })
}

fn session_ack_matches(known: &SessionAck, candidate: &SessionAck) -> bool {
    if known.pid != candidate.pid
        || known.created_at_ms != candidate.created_at_ms
        || known.bound != candidate.bound
    {
        return false;
    }
    if let (Some(k_ep), Some(c_ep)) = (known.endpoint.as_deref(), candidate.endpoint.as_deref()) {
        return k_ep.eq_ignore_ascii_case(c_ep);
    }
    known
        .discovery_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&candidate.discovery_path.to_string_lossy())
}

/// Returns `true` while the acknowledging server still owns its discovery record and is alive.
/// A restarted or hot-swapped server publishes a new record, so its acknowledgement goes stale.
pub(crate) fn session_ack_is_live(ack: &SessionAck) -> bool {
    let Ok(raw) = fs::read_to_string(&ack.discovery_path) else {
        return false;
    };
    let Some(record) = SessionDiscoveryRecord::from_json_str(&raw) else {
        return false;
    };
    if record.pid != ack.pid || record.created_at_ms != ack.created_at_ms {
        return false;
    }
    if let Some(ref ep) = ack.endpoint
        && !record.endpoint.eq_ignore_ascii_case(ep)
    {
        return false;
    }
    ipc::is_owned_process_record_alive(
        record.pid,
        record.created_at_ms,
        record.process_creation_100ns,
    )
}

/// Returns `true` when the IPC runtime directory contains any live eligible server for
/// `workspace_roots` that has not yet been acknowledged in `acknowledged`.
pub(crate) fn has_unacknowledged_live_server(
    workspace_roots: &[PathBuf],
    acknowledged: &[SessionAck],
    runtime_dir_override: Option<&Path>,
) -> bool {
    if workspace_roots.is_empty() || ipc_disabled_by_env() {
        return false;
    }
    collect_session_candidates(workspace_roots, runtime_dir_override)
        .into_iter()
        .any(|cand| {
            let Some(ack) = session_ack_for(&cand) else {
                return false;
            };
            !acknowledged
                .iter()
                .any(|known| session_ack_matches(known, &ack))
        })
}

/// Sends `RegisterSession` like [`notify_session_start`] and returns the servers that accepted it.
/// Broadcast roots to peers and identify an exclusive resident, including cold workers.
pub(crate) async fn announce_session_in_dir(
    workspace_roots: &[PathBuf],
    conversation_id: Option<&str>,
    runtime_dir_override: Option<&Path>,
) -> Vec<SessionAck> {
    if workspace_roots.is_empty() || ipc_disabled_by_env() {
        return Vec::new();
    }
    let deadline = Instant::now() + Duration::from_millis(150);
    let roots_owned = workspace_roots.to_vec();
    let dir_override = runtime_dir_override.map(Path::to_path_buf);
    let conv_owned = conversation_id.map(str::to_owned);

    tokio::time::timeout_at(deadline, async move {
        let discover_roots = roots_owned.clone();
        let Ok(candidates) = tokio::task::spawn_blocking(move || {
            collect_session_candidates(&discover_roots, dir_override.as_deref())
        })
        .await
        else {
            return Vec::new();
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let root_strings: Vec<String> = roots_owned
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let mut acks = Vec::new();
        let mut pending = tokio::task::JoinSet::new();
        for candidate in candidates {
            let roots_for_task = root_strings.clone();
            let conv_for_task = conv_owned.clone();
            pending.spawn(async move {
                let ok = send_register_session_one(
                    &candidate,
                    &roots_for_task,
                    conv_for_task.as_deref(),
                    deadline,
                )
                .await;
                ok.then(|| session_ack_for(&candidate)).flatten()
            });
        }
        while let Some(joined) = pending.join_next().await {
            if let Ok(Some(ack)) = joined {
                acks.push(ack);
            }
        }
        acks
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(pid: u32) -> IpcCandidate {
        IpcCandidate {
            endpoint: format!("pipe-{pid}"),
            token: String::new(),
            discovery_path: Some(PathBuf::from(format!("session-{pid}.json"))),
            pid: Some(pid),
            created_at_ms: 100,
            specificity: 1,
            roots_verified: true,
            build_profile: None,
            sessions: Vec::new(),
        }
    }

    #[test]
    fn terminal_bridge_requires_one_verified_workspace_and_keeps_exact_host_priority() {
        let hosts = ipc::HostProcesses {
            identify: |pid| match pid {
                1 => Some((10, 100)),
                2 => Some((10, 200)),
                _ => Some((20, 300)),
            },
            terminal_peer: |caller, worker| caller == (20, 300) && worker == (10, 100),
        };
        let route = |servers: &[IpcCandidate]| {
            super::super::implicit_route(servers, &hosts).and_then(|s| s.pid)
        };
        assert_eq!(route(&[candidate(1)]), Some(1));
        assert_eq!(route(&[candidate(2)]), None);
        assert_eq!(route(&[candidate(1), candidate(2)]), None);
        assert_eq!(route(&[candidate(1), candidate(3)]), Some(3));
        let mut unverified = candidate(1);
        unverified.roots_verified = false;
        assert_eq!(route(&[unverified]), None);
    }

    #[test]
    fn register_only_the_matching_host_even_when_the_other_window_is_warm() {
        let identify = |pid| Some((10, u64::from(pid)));
        for warm in [false, true] {
            let mut matched = vec![candidate(1)];
            if warm {
                matched.push(candidate(2));
            }
            let targets =
                registration_targets(matched, || vec![candidate(2)], Some((10, 2)), identify);
            assert_eq!(targets.len(), 2);
            assert_eq!(targets[0].server.pid, Some(2));
            assert_eq!(targets[0].registration, Registration::Bind);
            assert_eq!(targets[1].server.pid, Some(1));
            assert_eq!(targets[1].registration, Registration::RootsOnly);
        }
    }

    #[test]
    fn unknown_host_cannot_turn_a_cold_claim_into_an_exclusive_binding_by_retrying() {
        let discover = || vec![candidate(1), candidate(2)];
        for matched in [vec![], vec![candidate(1)], discover()] {
            let targets = registration_targets(matched, discover, None, |_| None);
            assert_eq!(
                targets.len(),
                1,
                "matching the fallback cwd is still a cold claim"
            );
            assert!(
                targets
                    .iter()
                    .all(|t| t.registration == Registration::Ambiguous)
            );
        }
        let targets = registration_targets(discover(), Vec::new, None, |pid| {
            (pid == 1).then_some((10, 1))
        });
        assert_eq!(targets[0].registration, Registration::Ambiguous);
        assert_eq!(targets[1].registration, Registration::RootsOnly);
        let single = registration_targets(vec![candidate(1)], Vec::new, None, |_| None);
        assert_eq!(single[0].registration, Registration::Bind);
        let known = session_ack_for(&single[0]).unwrap();
        let mut roots_only = known.clone();
        roots_only.bound = false;
        assert!(!session_ack_matches(&known, &roots_only));
    }

    #[test]
    fn explicit_session_routing_prefers_registered_session_then_same_host() {
        let hosts = ipc::HostProcesses {
            identify: |pid| match pid {
                1 => Some((10, 100)),
                2 => Some((10, 200)),
                3 => Some((20, 300)),
                _ => Some((20, 300)),
            },
            terminal_peer: |caller, worker| caller == (20, 300) && worker == (10, 100),
        };
        let mut left = candidate(1);
        left.created_at_ms = 100;
        left.sessions = vec![agyrs_core::paths::short_str_hash("left")];
        let mut right = candidate(2);
        right.created_at_ms = 200;
        right.sessions = vec![agyrs_core::paths::short_str_hash("right")];
        let mut same_host = candidate(3);
        same_host.created_at_ms = 50;

        let mut by_session = vec![right.clone(), same_host.clone(), left.clone()];
        super::super::prioritize_session_candidates(&mut by_session, "left", &hosts);
        assert_eq!(by_session[0].pid, Some(1));

        let mut by_host = vec![right.clone(), left.clone(), same_host];
        super::super::prioritize_session_candidates(&mut by_host, "unregistered", &hosts);
        assert_eq!(by_host[0].pid, Some(3));
        assert_eq!(by_host[1].pid, Some(1));

        let msg = ambiguous_servers(&[left, right]);
        for hint in [
            "Ambiguous checkpoint session",
            "session_id",
            "--session-id",
            "CODEX_THREAD_ID",
            "conversationId",
            "AGYRS_SESSION_ID",
        ] {
            assert!(msg.contains(hint), "{msg}");
        }
    }
}
