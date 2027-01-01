//! Bounded (`<= 50 ms` connect + handshake) CLI IPC client with silent fallback to local execution.

use super::{
    ENV_IPC_ENDPOINT, ENV_IPC_TOKEN, FrameReadError, IPC_CONNECT_HANDSHAKE_TIMEOUT_MS,
    IPC_PROTOCOL_VERSION, MAX_DISCOVERY_SCAN_FILES, MAX_IPC_FRAME_BYTES, SessionDiscoveryRecord,
    collect_discovery_files_newest_first, ipc_disabled_by_env, is_forwardable_tool,
    match_root_specificity_canon, now_unix_ms, read_bounded_ndjson_line_buf,
    reclaim_stale_discovery_file_if_unchanged, resolve_ipc_runtime_dir, write_ndjson_value,
};
use agyrs_core::ToolOutput;
use agyrs_core::paths::{
    canonicalize_best_effort, find_git_root, normalize_lexical, rel_posix_under,
    resolve_checked_path, short_path_hash, strip_windows_verbatim,
};
mod mutations;
mod peer_invalidation;
mod registration;

pub(crate) use mutations::{mutation_paths, notify_external_mutation};
pub(super) use peer_invalidation::uses_default_ipc_dir;
use peer_invalidation::{peer_invalidation_targets, resident_invalidation_dir};

pub(super) use registration::check_default_scope;
pub use registration::notify_session_start;
#[cfg(test)]
pub(crate) use registration::notify_session_start_in_dir;
pub(crate) use registration::{
    SessionAck, announce_session_in_dir, has_unacknowledged_live_server, session_ack_is_live,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::time::{Duration, Instant, timeout};

const MAX_DISCOVERY_CANDIDATES: usize = 3;

#[derive(Debug, Clone)]
pub(super) struct IpcCandidate {
    pub(super) endpoint: String,
    pub(super) token: String,
    pub(super) discovery_path: Option<PathBuf>,
    pub(super) pid: Option<u32>,
    pub(super) created_at_ms: u64,
    pub(super) specificity: usize,
    pub(super) roots_verified: bool,
    pub(super) build_profile: Option<String>,
    pub(super) sessions: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct IpcCallRequest<'a> {
    tool_name: &'a str,
    args: &'a Map<String, Value>,
    cwd: &'a Path,
    max_bytes: usize,
    timeout_secs: u64,
}

#[derive(Debug)]
enum CandidateAttempt {
    Handled(ToolOutput),
    Fallback,
    Disabled,
    DeadEndpoint,
}

impl CandidateAttempt {
    fn fallback_for(reply: &Value, tool: &str) -> Self {
        // A different candidate may still provide a session-only tool.
        if matches!(tool, "checkpoint" | "changes")
            && reply.get("disabled_tool").and_then(Value::as_str) == Some(tool)
        {
            Self::Disabled
        } else {
            Self::Fallback
        }
    }
}

fn collect_candidates(cwd: &Path, runtime_dir_override: Option<&Path>) -> Vec<IpcCandidate> {
    collect_candidates_with(
        cwd,
        runtime_dir_override,
        Some(&super::is_owned_process_record_alive),
        DiscoveryPurpose::Routing,
    )
}

pub(super) fn collect_candidates_with(
    cwd: &Path,
    runtime_dir_override: Option<&Path>,
    alive_checker: Option<&dyn Fn(u32, u64, Option<u64>) -> bool>,
    purpose: DiscoveryPurpose,
) -> Vec<IpcCandidate> {
    if let (Ok(ep), Ok(tok)) = (
        std::env::var(ENV_IPC_ENDPOINT),
        std::env::var(ENV_IPC_TOKEN),
    ) {
        let ep = ep.trim();
        let tok = tok.trim();
        if !ep.is_empty() && !tok.is_empty() {
            return vec![IpcCandidate {
                endpoint: ep.to_string(),
                token: tok.to_string(),
                discovery_path: None,
                pid: None,
                created_at_ms: u64::MAX,
                specificity: usize::MAX,
                roots_verified: true,
                build_profile: None,
                sessions: Vec::new(),
            }];
        }
    }

    let Some(dir) = runtime_dir_override
        .map(Path::to_path_buf)
        .or_else(resolve_ipc_runtime_dir)
    else {
        return Vec::new();
    };

    discover_residents(cwd, &dir, alive_checker, purpose)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DiscoveryPurpose {
    Routing,
    DefaultScope,
    PeerInvalidation,
}

fn discover_residents(
    cwd: &Path,
    dir: &Path,
    alive_checker: Option<&dyn Fn(u32, u64, Option<u64>) -> bool>,
    purpose: DiscoveryPurpose,
) -> Vec<IpcCandidate> {
    let records = live_residents(dir, alive_checker, purpose);
    matching_residents(
        &canonicalize_best_effort(cwd),
        &records,
        purpose,
        &mut HashMap::new(),
    )
}

fn live_residents(
    dir: &Path,
    alive_checker: Option<&dyn Fn(u32, u64, Option<u64>) -> bool>,
    purpose: DiscoveryPurpose,
) -> Vec<(PathBuf, SessionDiscoveryRecord)> {
    let files = collect_discovery_files_newest_first(dir, &["session-"]);
    let mut records = Vec::new();
    let now_ms = now_unix_ms();
    let self_pid = std::process::id();
    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(record) = SessionDiscoveryRecord::from_json_str(&raw) else {
            continue;
        };
        if let Some(is_alive) = alive_checker
            && record.pid != self_pid
            && !is_alive(
                record.pid,
                record.created_at_ms,
                record.process_creation_100ns,
            )
        {
            if purpose == DiscoveryPurpose::Routing {
                reclaim_stale_discovery_file_if_unchanged(
                    &path,
                    &record.token,
                    record.created_at_ms,
                    &record.endpoint,
                    now_ms,
                );
            }
            continue;
        }
        // Never resolve a resident's relative paths in the notifying process.
        if purpose == DiscoveryPurpose::PeerInvalidation
            && (!record.roots_verified
                || record
                    .roots
                    .iter()
                    .any(|root| !Path::new(root).is_absolute()))
        {
            continue;
        }
        records.push((path, record));
        if records.len() == MAX_DISCOVERY_SCAN_FILES {
            break;
        }
    }
    records
}

fn matching_residents(
    canon_cwd: &Path,
    records: &[(PathBuf, SessionDiscoveryRecord)],
    purpose: DiscoveryPurpose,
    canon_root_cache: &mut HashMap<String, PathBuf>,
) -> Vec<IpcCandidate> {
    let scope_key = std::cell::LazyCell::new(|| short_path_hash(canon_cwd));
    let mut candidates = Vec::new();
    for (path, record) in records {
        // Before the first successful tool call, a host may advertise only the
        // plugin directory. It can still share this journal, but a fallback
        // directory must never become a route to an unrelated workspace.
        let depth = match_root_specificity_canon(canon_cwd, &record.roots, canon_root_cache);
        // Local CLI routing accepts ancestors. Peer writes require an exact root.
        if purpose == DiscoveryPurpose::PeerInvalidation
            && depth != Some(canon_cwd.components().count())
        {
            continue;
        }
        if depth.is_none() {
            let possible_owner = purpose == DiscoveryPurpose::DefaultScope
                && (!record.roots_verified
                    || record.roots.is_empty()
                    || (!record.default_scopes.is_empty()
                        && record.default_scopes.contains(&scope_key)));
            if !possible_owner {
                continue;
            }
        }
        candidates.push(IpcCandidate {
            endpoint: record.endpoint.clone(),
            token: record.token.clone(),
            discovery_path: Some(path.clone()),
            pid: Some(record.pid),
            created_at_ms: record.created_at_ms,
            specificity: depth.unwrap_or(0),
            roots_verified: record.roots_verified,
            build_profile: record.build_profile.clone(),
            sessions: record.sessions.clone(),
        });
    }

    candidates.sort_by(|a, b| {
        b.specificity
            .cmp(&a.specificity)
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
    });
    candidates
}

/// Wake the matching resident session after an external editor writes a file.
pub(crate) async fn notify_external_write(cwd: &Path, path: &Path) {
    notify_external_writes_in_dir(cwd, &[path], None).await;
}

async fn send_invalidate_chunk(
    endpoint: &str,
    token: &str,
    cwd: &Path,
    paths: &[String],
    connect_deadline: Instant,
    ack_deadline: Instant,
) -> Option<String> {
    let frame = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": super::INVALIDATE_PATHS_OP,
        "token": token,
        "cwd": cwd,
        "paths": paths,
    });
    let mut stream = connect_named_pipe(endpoint, connect_deadline).await.ok()?;
    let rem_write = connect_deadline.saturating_duration_since(Instant::now());
    if rem_write.is_zero() {
        return None;
    }
    timeout(rem_write, write_ndjson_value(&mut stream, &frame))
        .await
        .ok()?
        .ok()?;
    let rem_read = ack_deadline.saturating_duration_since(Instant::now());
    if rem_read.is_zero() {
        return None;
    }
    let mut reader = BufReader::new(stream);
    timeout(rem_read, read_bounded_ndjson_line_buf(&mut reader, 4096))
        .await
        .ok()?
        .ok()?
}

fn narrow_subworkspace_dir(cwd: &Path, paths: &[String]) -> Option<(PathBuf, Vec<String>)> {
    let norm_cwd = normalize_lexical(&strip_windows_verbatim(cwd.to_path_buf()));
    let canon_cwd = canonicalize_best_effort(&norm_cwd);
    let mut resolved_paths = Vec::with_capacity(paths.len());
    for raw in paths {
        let stripped = strip_windows_verbatim(PathBuf::from(raw));
        let resolved = resolve_checked_path(&stripped.to_string_lossy(), &norm_cwd).ok()?;
        resolved_paths.push(resolved);
    }
    let first_parent = resolved_paths.first()?.parent()?.to_path_buf();
    let mut common_parent = first_parent.clone();
    for p in &resolved_paths[1..] {
        let p_parent = p.parent().unwrap_or(p);
        while rel_posix_under(&common_parent, p_parent).is_none() {
            if !common_parent.pop() {
                return None;
            }
        }
    }
    let is_strictly_inside_cwd = |dir: &Path| {
        let canon_dir = canonicalize_best_effort(dir);
        rel_posix_under(&canon_cwd, &canon_dir).is_some_and(|r| !r.is_empty())
    };
    let contains_all_paths = |dir: &Path| {
        let canon_dir = canonicalize_best_effort(dir);
        resolved_paths.iter().all(|p| {
            rel_posix_under(&canon_dir, &canonicalize_best_effort(p)).is_some()
                || rel_posix_under(dir, p).is_some()
        })
    };
    let narrow = if let Some(git_root) = find_git_root(&first_parent)
        .map(|g| normalize_lexical(&strip_windows_verbatim(g)))
        .filter(|g| is_strictly_inside_cwd(g) && contains_all_paths(g))
    {
        git_root
    } else if is_strictly_inside_cwd(&common_parent) && contains_all_paths(&common_parent) {
        common_parent
    } else {
        return None;
    };
    let narrow_paths: Vec<String> = resolved_paths
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    Some((narrow, narrow_paths))
}

enum InvalidationScope<'a> {
    Local,
    Peer(&'a [PathBuf]),
    Mutation(&'a [PathBuf]),
}

/// Resident edits have already updated their own workspace and language server.
pub(crate) async fn notify_peer_writes(cwd: &Path, declared: &[PathBuf], paths: &[PathBuf]) {
    notify_with_ack(
        cwd,
        paths,
        None,
        InvalidationScope::Peer(declared),
        Duration::from_millis(250),
    )
    .await;
}

pub(crate) async fn notify_external_writes_in_dir<P: AsRef<Path>>(
    cwd: &Path,
    paths: &[P],
    runtime_dir_override: Option<&Path>,
) {
    notify_with_ack(
        cwd,
        paths,
        runtime_dir_override,
        InvalidationScope::Local,
        Duration::from_millis(250),
    )
    .await;
}

/// The saved Git fingerprint is local to this host. Its ACK depends on local residents only.
pub(crate) async fn notify_git_drift_with_ack(
    root: &Path,
    runtime_dir_override: Option<&Path>,
) -> bool {
    notify_with_ack(
        root,
        &[root],
        runtime_dir_override,
        InvalidationScope::Local,
        Duration::from_secs(4),
    )
    .await
}

async fn notify_with_ack<P: AsRef<Path>>(
    cwd: &Path,
    paths: &[P],
    runtime_dir_override: Option<&Path>,
    scope: InvalidationScope<'_>,
    budget: Duration,
) -> bool {
    if paths.is_empty() || ipc_disabled_by_env() {
        return false;
    }
    let paths: Arc<[String]> = paths
        .iter()
        .map(|p| p.as_ref().to_string_lossy().into_owned())
        .collect();
    let ack_deadline = Instant::now() + budget;
    let discover_deadline = (Instant::now() + Duration::from_millis(150)).min(ack_deadline);
    let root = cwd.to_path_buf();
    let dir_override = runtime_dir_override.map(Path::to_path_buf);
    // A resident already updated its own LSP. An external mutation must also
    // reach each declared grant, including nested roots served by one process.
    let discovery = match scope {
        InvalidationScope::Peer(roots) => {
            let Some(dir) = resident_invalidation_dir() else {
                return false;
            };
            Some((dir, roots.to_vec(), Some(std::process::id())))
        }
        InvalidationScope::Mutation(roots) => resident_invalidation_dir()
            .map(|dir| (dir_override.clone().unwrap_or(dir), roots.to_vec(), None)),
        InvalidationScope::Local => None,
    };
    let local_discovery = if let Some((dir, declared, exclude_pid)) = discovery {
        tokio::task::spawn_blocking(move || {
            peer_invalidation_targets(&root, &declared, &dir, &paths, exclude_pid)
        })
    } else {
        tokio::task::spawn_blocking(move || {
            let mut targets = Vec::new();
            let mut seen = HashSet::new();
            let mut add = |cwd: &Path, paths: &Arc<[String]>| {
                for candidate in collect_candidates(cwd, dir_override.as_deref()) {
                    // Local routing can find the same endpoint via a narrower alias.
                    if seen.insert((candidate.pid, candidate.endpoint.to_ascii_lowercase())) {
                        targets.push((candidate, cwd.to_owned(), Arc::clone(paths)));
                    }
                }
            };
            add(&root, &paths);
            if let Some((narrow_cwd, narrow_paths)) = narrow_subworkspace_dir(&root, &paths) {
                add(&narrow_cwd, &Arc::from(narrow_paths));
            }
            targets
        })
    };
    let targets = tokio::time::timeout_at(discover_deadline, local_discovery)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    if targets.is_empty() {
        return false;
    }
    let connect_deadline = (Instant::now()
        + Duration::from_millis(IPC_CONNECT_HANDSHAKE_TIMEOUT_MS))
    .min(ack_deadline);
    let mut pending = tokio::task::JoinSet::new();
    let mut seen = HashSet::new();
    for (candidate, cwd_owned, path_strings_owned) in targets {
        // Distinct verified roots carry independent filtered path sets.
        let root = cwd_owned.to_string_lossy().to_ascii_lowercase();
        if !seen.insert((candidate.endpoint.to_ascii_lowercase(), root)) {
            continue;
        }
        pending.spawn(async move {
            const FALLBACK_CHUNK_SIZE: usize = 30;
            let single_frame = json!({
                "v": IPC_PROTOCOL_VERSION,
                "op": super::INVALIDATE_PATHS_OP,
                "token": candidate.token,
                "cwd": cwd_owned,
                "paths": path_strings_owned.as_ref(),
            });
            let fits_single = serde_json::to_vec(&single_frame)
                .is_ok_and(|bytes| bytes.len().saturating_add(1) <= MAX_IPC_FRAME_BYTES);
            if fits_single {
                let reply = send_invalidate_chunk(
                    &candidate.endpoint,
                    &candidate.token,
                    &cwd_owned,
                    &path_strings_owned,
                    connect_deadline,
                    ack_deadline,
                )
                .await;
                let needs_legacy_chunking = path_strings_owned.len() > FALLBACK_CHUNK_SIZE
                    && reply.as_deref().is_some_and(|line| {
                        serde_json::from_str::<Value>(line).is_ok_and(|v| {
                            v.get("ok").and_then(Value::as_bool) == Some(false)
                                && v.get("error")
                                    .and_then(Value::as_str)
                                    .is_some_and(|e| e.contains("1-30"))
                        })
                    });
                if !needs_legacy_chunking {
                    return invalidate_ack(reply.as_deref());
                }
            }
            for chunk in path_strings_owned.chunks(FALLBACK_CHUNK_SIZE) {
                let reply = send_invalidate_chunk(
                    &candidate.endpoint,
                    &candidate.token,
                    &cwd_owned,
                    chunk,
                    connect_deadline.max(Instant::now() + Duration::from_millis(10)),
                    ack_deadline,
                )
                .await;
                if !invalidate_ack(reply.as_deref()) {
                    return false;
                }
            }
            true
        });
    }
    tokio::time::timeout_at(ack_deadline + Duration::from_millis(50), async {
        let mut acknowledged = true;
        while let Some(result) = pending.join_next().await {
            acknowledged &= result.unwrap_or(false);
        }
        acknowledged
    })
    .await
    .unwrap_or(false)
}

fn invalidate_ack(line: Option<&str>) -> bool {
    line.and_then(|line| serde_json::from_str::<Value>(line).ok())
        .is_some_and(|v| v.get("ok") == Some(&Value::Bool(true)))
}

fn maybe_reclaim_stale_discovery(candidate: &IpcCandidate) {
    let Some(path) = &candidate.discovery_path else {
        return;
    };
    if candidate.pid == Some(std::process::id()) {
        return;
    }
    let _ = reclaim_stale_discovery_file_if_unchanged(
        path,
        &candidate.token,
        candidate.created_at_ms,
        &candidate.endpoint,
        now_unix_ms(),
    );
}

pub async fn connect_named_pipe(
    endpoint: &str,
    deadline: Instant,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, ErrorKind> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;

    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(ErrorKind::TimedOut);
                };
                if remaining.is_zero() {
                    return Err(ErrorKind::TimedOut);
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(2))).await;
            }
            Err(err) => return Err(err.kind()),
        }
    }
}

fn uncertain_dispatch(req: IpcCallRequest<'_>, msg: &str) -> Option<ToolOutput> {
    let dry = req.args.get("dry_run") == Some(&Value::Bool(true));
    let action = req.args.get("action").and_then(Value::as_str);
    let recovery = match req.tool_name {
        "checkpoint" if action == Some("mark") || (!dry && action == Some("rollback")) => {
            "Reconnect to the same resident session, run 'agyrs checkpoint list' and inspect workspace state before retrying."
        }
        "apply_edits" if dry && req.args.get("preview_format") == Some(&Value::Bool(true)) => {
            "The project formatter may already have run. Check its effects before retrying the preview."
        }
        tool if !dry && crate::protocol::is_file_write_tool(tool) => {
            "Inspect workspace state before retrying."
        }
        _ => return None,
    };
    Some(ToolOutput::err(format!("{msg} {recovery}")))
}

fn non_idempotent_or_fallback(req: IpcCallRequest<'_>, msg: &str) -> CandidateAttempt {
    uncertain_dispatch(req, msg).map_or(CandidateAttempt::Fallback, CandidateAttempt::Handled)
}

async fn run_handshake_and_call<S>(
    stream: S,
    candidate: &IpcCandidate,
    req: IpcCallRequest<'_>,
    handshake_deadline: Instant,
) -> CandidateAttempt
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    // Phase 1: Auth + tool-availability handshake strictly bounded within the 50 ms budget.
    let hello = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": "hello",
        "token": candidate.token,
        "tool": req.tool_name,
        "profile": super::current_ipc_build_profile(),
    });
    let Some(rem_write) = handshake_deadline.checked_duration_since(Instant::now()) else {
        return CandidateAttempt::Fallback;
    };
    if !matches!(
        timeout(rem_write, write_ndjson_value(&mut write_half, &hello)).await,
        Ok(Ok(()))
    ) {
        return CandidateAttempt::Fallback;
    }

    let Some(rem_read) = handshake_deadline.checked_duration_since(Instant::now()) else {
        return CandidateAttempt::Fallback;
    };
    let ack_line = match timeout(
        rem_read,
        read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        _ => return CandidateAttempt::Fallback,
    };
    let Ok(ack_val) = serde_json::from_str::<Value>(&ack_line) else {
        return CandidateAttempt::Fallback;
    };
    if ack_val.get("ok").and_then(Value::as_bool) != Some(true) {
        if ack_val.get("fallback") == Some(&Value::Bool(false)) {
            let reason = ack_val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Host IPC denied the request [effects: none]");
            return CandidateAttempt::Handled(ToolOutput::err(reason));
        }
        return CandidateAttempt::fallback_for(&ack_val, req.tool_name);
    }
    if crate::protocol::is_file_write_tool(req.tool_name)
        && ack_val.get("can_apply") == Some(&Value::Bool(false))
    {
        return CandidateAttempt::Handled(ToolOutput::err(format!(
            "{} is disabled on this host. [effects: none]",
            req.tool_name
        )));
    }
    if crate::protocol::is_file_write_tool(req.tool_name)
        && let Some(out) = agyrs_edits::check_execution_permission(
            ack_val
                .get("can_verify")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            req.args.get("dry_run").and_then(Value::as_bool) == Some(true)
                && req.args.get("preview_format") != Some(&Value::Bool(true)),
            ["verify", "verify_cwd"]
                .iter()
                .any(|key| req.args.get(*key).is_some_and(|v| !v.is_null())),
            req.args.get("format").and_then(Value::as_bool) == Some(true),
        )
    {
        return CandidateAttempt::Handled(out);
    }

    // Phase 2: Send tool call payload over the already-authenticated connection.
    let mut call_frame = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": "call",
        "tool": req.tool_name,
        "arguments": req.args,
        "cwd": req.cwd.to_string_lossy(),
        "max_bytes": req.max_bytes,
        "timeout_secs": req.timeout_secs,
    });
    if crate::protocol::is_session_tool(req.tool_name)
        && req.args.get("session_id").is_none_or(|id| {
            id.is_null()
                || (req.tool_name == "read_slices" && crate::protocol::blank_read_session(id))
        })
        && let Some(id) = agyrs_edits::environment_session_id()
    {
        call_frame["arguments"]["session_id"] = Value::String(id);
    } else if crate::protocol::tracks_source(req.tool_name, req.args)
        && let Some(id) = agyrs_edits::environment_session_id()
    {
        call_frame["coverage_session_id"] = Value::String(id);
    }
    let serialized = match serde_json::to_vec(&call_frame) {
        Ok(bytes) if bytes.len() <= MAX_IPC_FRAME_BYTES => bytes,
        _ => return CandidateAttempt::Fallback,
    };
    let mut framed = serialized;
    framed.push(b'\n');
    let write_call = timeout(Duration::from_secs(5), async {
        use tokio::io::AsyncWriteExt;
        write_half.write_all(&framed).await?;
        write_half.flush().await
    })
    .await;
    if !matches!(write_call, Ok(Ok(()))) {
        return non_idempotent_or_fallback(req, "Error: host IPC write failed during dispatch.");
    }

    let response_budget = Duration::from_secs(req.timeout_secs.saturating_add(15).min(615));
    let resp_line = match timeout(
        response_budget,
        read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Err(FrameReadError::TooLarge)) => {
            let msg = "Error: host IPC response exceeded 4 MiB frame limit.";
            return CandidateAttempt::Handled(
                uncertain_dispatch(req, msg).unwrap_or_else(|| ToolOutput::err(msg)),
            );
        }
        _ => {
            return non_idempotent_or_fallback(
                req,
                "Error: host IPC connection dropped after dispatch.",
            );
        }
    };

    let Ok(resp_val) = serde_json::from_str::<Value>(&resp_line) else {
        return non_idempotent_or_fallback(
            req,
            "Error: malformed host IPC response after dispatch.",
        );
    };

    if resp_val.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(text) = resp_val.get("text").and_then(Value::as_str)
    {
        let is_error = resp_val
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return CandidateAttempt::Handled(ToolOutput {
            text: text.to_string(),
            is_error,
            structured_content: resp_val.get("structuredContent").cloned(),
        });
    }

    if resp_val.get("fallback").and_then(Value::as_bool) == Some(true) {
        return CandidateAttempt::fallback_for(&resp_val, req.tool_name);
    }

    if resp_val.get("fallback").and_then(Value::as_bool) == Some(false) {
        let err_msg = resp_val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("host IPC rejected request");
        return CandidateAttempt::Handled(ToolOutput::err(format!("Error: {err_msg}")));
    }

    non_idempotent_or_fallback(req, "Error: ambiguous host IPC response after dispatch.")
}

async fn try_candidate(candidate: &IpcCandidate, req: IpcCallRequest<'_>) -> CandidateAttempt {
    let deadline = Instant::now() + Duration::from_millis(IPC_CONNECT_HANDSHAKE_TIMEOUT_MS);
    let stream = match connect_named_pipe(&candidate.endpoint, deadline).await {
        Ok(s) => s,
        Err(ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            return CandidateAttempt::DeadEndpoint;
        }
        Err(_) => return CandidateAttempt::Fallback,
    };

    run_handshake_and_call(stream, candidate, req, deadline).await
}

/// Attempts to forward a CLI tool invocation to a warm resident `agyrs` MCP session via local IPC.
/// Returns `None` for opt-out, unavailable peers or eligible local fallback.
/// Preserve policy denials and disabled session-only tool errors.
pub async fn try_forward_tool(
    tool_name: &str,
    args: &Map<String, Value>,
    cwd: &Path,
    max_bytes: usize,
    timeout_secs: u64,
    no_ipc: bool,
) -> Option<ToolOutput> {
    if no_ipc || ipc_disabled_by_env() || !is_forwardable_tool(tool_name) {
        return None;
    }
    try_forward_tool_in_dir(tool_name, args, cwd, max_bytes, timeout_secs, None).await
}

fn implicit_route<'a>(
    candidates: &'a [IpcCandidate],
    hosts: &super::HostProcesses,
) -> Option<&'a IpcCandidate> {
    let owner = (hosts.identify)(std::process::id());
    let single = candidates.len() == 1;
    let mut eligible = candidates.iter().filter(|candidate| {
        let Some(owner) = owner else {
            return true;
        };
        let Some(host) = candidate.pid.and_then(hosts.identify) else {
            return single;
        };
        host == owner || (single && candidate.roots_verified && (hosts.terminal_peer)(owner, host))
    });
    let route = eligible.next()?;
    (route.specificity > 0 && eligible.next().is_none()).then_some(route)
}

fn host_affinity(
    candidate: &IpcCandidate,
    owner: Option<(u32, u64)>,
    hosts: &super::HostProcesses,
) -> u8 {
    let Some(owner) = owner else {
        return 0;
    };
    let Some(host) = candidate.pid.and_then(hosts.identify) else {
        return 0;
    };
    if host == owner {
        2
    } else if candidate.roots_verified && (hosts.terminal_peer)(owner, host) {
        1
    } else {
        0
    }
}

fn prioritize_session_candidates(
    candidates: &mut [IpcCandidate],
    session: &str,
    hosts: &super::HostProcesses,
) {
    if candidates.len() <= 1 {
        return;
    }
    let target_hash = agyrs_core::paths::short_str_hash(session);
    let owner = (hosts.identify)(std::process::id());
    candidates.sort_by_key(|candidate| {
        std::cmp::Reverse((
            candidate.sessions.iter().any(|hash| hash == &target_hash),
            host_affinity(candidate, owner, hosts),
            candidate.specificity,
            candidate.created_at_ms,
        ))
    });
}

/// Testable helper accepting an explicit discovery directory override.
pub async fn try_forward_tool_in_dir(
    tool_name: &str,
    args: &Map<String, Value>,
    cwd: &Path,
    max_bytes: usize,
    timeout_secs: u64,
    runtime_dir_override: Option<&Path>,
) -> Option<ToolOutput> {
    let req = IpcCallRequest {
        tool_name,
        args,
        cwd,
        max_bytes,
        timeout_secs,
    };
    let tracks_source = crate::protocol::tracks_source(tool_name, args);
    let session_tool = crate::protocol::is_session_tool(tool_name);
    let explicit_session = session_tool
        .then(|| {
            args.get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten();
    let env_session = agyrs_edits::environment_session_id();
    let requested_session = explicit_session.or(if tracks_source || session_tool {
        env_session.as_deref()
    } else {
        None
    });
    let implicit = (tracks_source || session_tool) && requested_session.is_none();
    let purpose = if implicit {
        DiscoveryPurpose::DefaultScope
    } else {
        DiscoveryPurpose::Routing
    };
    let current_profile = super::current_ipc_build_profile();
    let mut candidates: Vec<_> = collect_candidates_with(
        cwd,
        runtime_dir_override,
        Some(&super::is_owned_process_record_alive),
        purpose,
    )
    .into_iter()
    .filter(|c| {
        c.build_profile
            .as_deref()
            .is_none_or(|p| p == current_profile)
    })
    .collect();
    if !implicit && let Some(session) = requested_session {
        prioritize_session_candidates(&mut candidates, session, &super::HOST_PROCESS);
    }
    let routes = if implicit && !candidates.is_empty() {
        if candidates.len() == 1 && candidates[0].specificity == 0 {
            return None;
        }
        match implicit_route(&candidates, &super::HOST_PROCESS) {
            Some(route) => std::slice::from_ref(route),
            // An unscoped source read can run locally without recording it in another window.
            _ if tracks_source || tool_name == "read_slices" => return None,
            _ => {
                return Some(ToolOutput::err(registration::ambiguous_servers(
                    &candidates,
                )));
            }
        }
    } else {
        &candidates[..]
    };
    let mut disabled = false;
    for candidate in routes.iter().take(MAX_DISCOVERY_CANDIDATES) {
        match try_candidate(candidate, req).await {
            CandidateAttempt::Handled(out) => return Some(out),
            CandidateAttempt::Disabled => disabled = true,
            CandidateAttempt::DeadEndpoint => {
                maybe_reclaim_stale_discovery(candidate);
            }
            CandidateAttempt::Fallback => {}
        }
    }
    disabled.then(|| ToolOutput::err(format!(
        "The resident MCP server has '{tool_name}' disabled. Check its --tools selection and --read-only setting. [effects: none]"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pure_edit_previews_can_be_replayed_after_dispatch() {
        for preview_format in [false, true] {
            let args = json!({"dry_run":true,"format":true,"preview_format":preview_format});
            let req = IpcCallRequest {
                tool_name: "apply_edits",
                args: args.as_object().unwrap(),
                cwd: Path::new("."),
                max_bytes: 9800,
                timeout_secs: 30,
            };
            match non_idempotent_or_fallback(req, "Dropped.") {
                CandidateAttempt::Fallback => assert!(!preview_format),
                CandidateAttempt::Handled(out) => {
                    assert!(preview_format && out.is_error && out.text.contains("formatter"));
                }
                other => panic!("unexpected result: {other:?}"),
            }
        }
    }

    #[test]
    fn uncertain_checkpoint_writes_require_the_original_session() {
        for action in ["mark", "rollback"] {
            let args = Map::from_iter([("action".into(), json!(action))]);
            let req = IpcCallRequest {
                tool_name: "checkpoint",
                args: &args,
                cwd: Path::new("."),
                max_bytes: 9800,
                timeout_secs: 30,
            };
            let CandidateAttempt::Handled(out) = non_idempotent_or_fallback(req, "Dropped.") else {
                panic!("must not replay {action}");
            };
            assert!(out.is_error && out.text.contains("agyrs checkpoint list"));
            assert!(!out.text.contains("--no-ipc"));
        }
    }
}
