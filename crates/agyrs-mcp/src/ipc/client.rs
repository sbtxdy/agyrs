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
    resolve_checked_path, strip_windows_verbatim,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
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
    pub(super) build_profile: Option<String>,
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
    DeadEndpoint,
}

fn collect_candidates(cwd: &Path, runtime_dir_override: Option<&Path>) -> Vec<IpcCandidate> {
    let hook = super::owned_process_alive_hook();
    collect_candidates_with(cwd, runtime_dir_override, hook.as_ref().map(|f| f as &_))
}

pub(super) fn collect_candidates_with(
    cwd: &Path,
    runtime_dir_override: Option<&Path>,
    alive_checker: Option<&dyn Fn(u32, u64, Option<u64>) -> bool>,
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
                build_profile: None,
            }];
        }
    }

    let Some(dir) = runtime_dir_override
        .map(Path::to_path_buf)
        .or_else(resolve_ipc_runtime_dir)
    else {
        return Vec::new();
    };

    let files = collect_discovery_files_newest_first(&dir, &["session-"]);
    let canon_cwd = canonicalize_best_effort(cwd);
    let mut canon_root_cache: HashMap<String, PathBuf> = HashMap::new();
    let mut candidates = Vec::new();
    let mut live_scanned = 0usize;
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
            && reclaim_stale_discovery_file_if_unchanged(
                &path,
                &record.token,
                record.created_at_ms,
                &record.endpoint,
                now_ms,
            )
        {
            continue;
        }
        live_scanned += 1;
        if live_scanned > MAX_DISCOVERY_SCAN_FILES {
            break;
        }
        let Some(specificity) =
            match_root_specificity_canon(&canon_cwd, &record.roots, &mut canon_root_cache)
        else {
            continue;
        };
        candidates.push(IpcCandidate {
            endpoint: record.endpoint,
            token: record.token,
            discovery_path: Some(path),
            pid: Some(record.pid),
            created_at_ms: record.created_at_ms,
            specificity,
            build_profile: record.build_profile,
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

/// Wake matching resident sessions after local file writes bypass IPC forwarding.
pub(crate) async fn notify_external_writes(cwd: &Path, paths: &[PathBuf]) {
    notify_external_writes_in_dir(cwd, paths, None).await;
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

pub(crate) async fn notify_external_writes_in_dir<P: AsRef<Path>>(
    cwd: &Path,
    paths: &[P],
    runtime_dir_override: Option<&Path>,
) {
    notify_with_ack(cwd, paths, runtime_dir_override, Duration::from_millis(250)).await;
}

pub(crate) async fn notify_with_ack<P: AsRef<Path>>(
    cwd: &Path,
    paths: &[P],
    runtime_dir_override: Option<&Path>,
    budget: Duration,
) -> bool {
    if paths.is_empty() || ipc_disabled_by_env() {
        return false;
    }
    let path_strings: Vec<String> = paths
        .iter()
        .map(|p| p.as_ref().to_string_lossy().into_owned())
        .collect();
    let discover_deadline = Instant::now() + Duration::from_millis(150);
    let ack_deadline = Instant::now() + budget;
    let root = cwd.to_path_buf();
    let paths_for_narrow = path_strings;
    let dir_override = runtime_dir_override.map(Path::to_path_buf);
    let discovery = tokio::task::spawn_blocking(move || {
        let mut targets: Vec<(IpcCandidate, PathBuf, Vec<String>)> = Vec::new();
        let mut seen: Vec<(Option<u32>, String)> = Vec::new();
        for cand in collect_candidates(&root, dir_override.as_deref()) {
            let dup = seen
                .iter()
                .any(|(pid, ep)| *pid == cand.pid && ep.eq_ignore_ascii_case(&cand.endpoint));
            if !dup {
                seen.push((cand.pid, cand.endpoint.clone()));
                targets.push((cand, root.clone(), paths_for_narrow.clone()));
            }
        }
        if let Some((narrow_cwd, narrow_paths)) = narrow_subworkspace_dir(&root, &paths_for_narrow)
        {
            for cand in collect_candidates(&narrow_cwd, dir_override.as_deref()) {
                let dup = seen
                    .iter()
                    .any(|(pid, ep)| *pid == cand.pid && ep.eq_ignore_ascii_case(&cand.endpoint));
                if !dup {
                    seen.push((cand.pid, cand.endpoint.clone()));
                    targets.push((cand, narrow_cwd.clone(), narrow_paths.clone()));
                }
            }
        }
        targets
    });
    let Ok(Ok(targets)) = tokio::time::timeout_at(discover_deadline, discovery).await else {
        return false;
    };
    if targets.is_empty() {
        return false;
    }
    let connect_deadline = (Instant::now()
        + Duration::from_millis(IPC_CONNECT_HANDSHAKE_TIMEOUT_MS))
    .min(ack_deadline);
    let mut pending = tokio::task::JoinSet::new();
    for (candidate, cwd_owned, path_strings_owned) in targets {
        pending.spawn(async move {
            const FALLBACK_CHUNK_SIZE: usize = 30;
            let single_frame = json!({
                "v": IPC_PROTOCOL_VERSION,
                "op": super::INVALIDATE_PATHS_OP,
                "token": candidate.token,
                "cwd": cwd_owned,
                "paths": path_strings_owned,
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

fn is_non_idempotent_write(tool_name: &str, args: &Map<String, Value>) -> bool {
    (crate::protocol::is_file_write_tool(tool_name)
        || tool_name == "checkpoint"
            && args.get("action").and_then(Value::as_str) == Some("rollback"))
        && args.get("dry_run").and_then(Value::as_bool) != Some(true)
        || tool_name == "checkpoint" && args.get("action").and_then(Value::as_str) == Some("mark")
}

fn non_idempotent_or_fallback(req: IpcCallRequest<'_>, msg: &str) -> CandidateAttempt {
    if is_non_idempotent_write(req.tool_name, req.args) {
        CandidateAttempt::Handled(ToolOutput::err(msg))
    } else {
        CandidateAttempt::Fallback
    }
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
        return CandidateAttempt::Fallback;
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
    let call_frame = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": "call",
        "tool": req.tool_name,
        "arguments": req.args,
        "cwd": req.cwd.to_string_lossy(),
        "max_bytes": req.max_bytes,
        "timeout_secs": req.timeout_secs,
    });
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
        return non_idempotent_or_fallback(
            req,
            "Error: host IPC write failed while dispatching a write; inspect workspace state before retrying (re-run with --no-ipc if needed).",
        );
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
            return CandidateAttempt::Handled(ToolOutput::err(
                "Error: host IPC response exceeded 4 MiB frame limit.",
            ));
        }
        _ => {
            return non_idempotent_or_fallback(
                req,
                "Error: host IPC connection dropped after dispatching a write; check workspace state before retrying (re-run with --no-ipc if needed).",
            );
        }
    };

    let Ok(resp_val) = serde_json::from_str::<Value>(&resp_line) else {
        return non_idempotent_or_fallback(
            req,
            "Error: malformed host IPC response after a write; inspect workspace before retrying.",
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
        return CandidateAttempt::Fallback;
    }

    if resp_val.get("fallback").and_then(Value::as_bool) == Some(false) {
        let err_msg = resp_val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("host IPC rejected request");
        return CandidateAttempt::Handled(ToolOutput::err(format!("Error: {err_msg}")));
    }

    non_idempotent_or_fallback(
        req,
        "Error: ambiguous host IPC response after dispatching a write; inspect workspace before retrying.",
    )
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
/// Returns `None` on opt-out, no matching session, auth/tool rejection, or `<= 50 ms` handshake
/// timeout so callers seamlessly fall back to stateless local execution.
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
    let candidates = collect_candidates(cwd, runtime_dir_override);
    let current_profile = super::current_ipc_build_profile();
    for candidate in candidates
        .iter()
        .filter(|c| {
            c.build_profile
                .as_deref()
                .is_none_or(|p| p == current_profile)
        })
        .take(MAX_DISCOVERY_CANDIDATES)
    {
        match try_candidate(candidate, req).await {
            CandidateAttempt::Handled(out) => return Some(out),
            CandidateAttempt::DeadEndpoint => {
                maybe_reclaim_stale_discovery(candidate);
            }
            CandidateAttempt::Fallback => {}
        }
    }
    None
}

fn collect_unverified_session_candidates(runtime_dir_override: Option<&Path>) -> Vec<IpcCandidate> {
    let Some(dir) = runtime_dir_override
        .map(Path::to_path_buf)
        .or_else(resolve_ipc_runtime_dir)
    else {
        return Vec::new();
    };
    let files = collect_discovery_files_newest_first(&dir, &["session-"]);
    let alive_checker = super::owned_process_alive_hook();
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
        if let Some(is_alive) = alive_checker
            && record.pid != self_pid
            && !is_alive(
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
            build_profile: record.build_profile,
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

fn collect_session_candidates(
    workspace_roots: &[PathBuf],
    runtime_dir_override: Option<&Path>,
) -> (Vec<IpcCandidate>, bool) {
    let mut matched = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for root in workspace_roots {
        for cand in collect_candidates(root, runtime_dir_override) {
            if !seen
                .iter()
                .any(|(ep, tok)| ep == &cand.endpoint && tok == &cand.token)
            {
                seen.push((cand.endpoint.clone(), cand.token.clone()));
                matched.push(cand);
            }
        }
    }
    if !matched.is_empty() {
        return (matched, false);
    }
    let mut fallback = Vec::new();
    for cand in collect_unverified_session_candidates(runtime_dir_override) {
        if !seen
            .iter()
            .any(|(ep, tok)| ep == &cand.endpoint && tok == &cand.token)
        {
            seen.push((cand.endpoint.clone(), cand.token.clone()));
            fallback.push(cand);
        }
    }
    (fallback, true)
}

async fn send_register_session_one(
    candidate: &IpcCandidate,
    root_strings: &[String],
    conversation_id: Option<&str>,
    deadline: Instant,
) -> bool {
    let Ok(mut stream) = connect_named_pipe(&candidate.endpoint, deadline).await else {
        return false;
    };
    let mut frame = json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": super::REGISTER_SESSION_OP,
        "token": candidate.token,
        "workspace_roots": root_strings,
        "warm_index": true,
    });
    if let Some(cid) = conversation_id.map(str::trim).filter(|s| !s.is_empty()) {
        frame["conversation_id"] = Value::String(cid.to_owned());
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
    serde_json::from_str::<Value>(&line)
        .ok()
        .and_then(|val| val.get("ok").and_then(Value::as_bool))
        == Some(true)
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
    pub(crate) created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) endpoint: Option<String>,
}

fn session_ack_for(candidate: &IpcCandidate) -> Option<SessionAck> {
    Some(SessionAck {
        discovery_path: candidate.discovery_path.clone()?,
        pid: candidate.pid?,
        created_at_ms: candidate.created_at_ms,
        endpoint: Some(candidate.endpoint.clone()),
    })
}

fn session_ack_matches(known: &SessionAck, candidate: &SessionAck) -> bool {
    if known.pid != candidate.pid || known.created_at_ms != candidate.created_at_ms {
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
    super::owned_process_alive_hook().is_none_or(|is_alive| {
        is_alive(
            record.pid,
            record.created_at_ms,
            record.process_creation_100ns,
        )
    })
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
    let (candidates, _) = collect_session_candidates(workspace_roots, runtime_dir_override);
    let current_profile = super::current_ipc_build_profile();
    candidates
        .into_iter()
        .filter(|c| {
            c.build_profile
                .as_deref()
                .is_none_or(|p| p == current_profile)
        })
        .take(MAX_DISCOVERY_CANDIDATES)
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
/// Root-matched servers are all notified; otherwise at most one unverified fallback server is claimed.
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
        let Ok((candidates, is_unverified_fallback)) = tokio::task::spawn_blocking(move || {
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
        let current_profile = super::current_ipc_build_profile();
        let eligible = candidates.into_iter().filter(|c| {
            c.build_profile
                .as_deref()
                .is_none_or(|p| p == current_profile)
        });
        let mut acks = Vec::new();
        if is_unverified_fallback {
            for candidate in eligible.take(MAX_DISCOVERY_CANDIDATES) {
                if send_register_session_one(
                    &candidate,
                    &root_strings,
                    conv_owned.as_deref(),
                    deadline,
                )
                .await
                {
                    acks.extend(session_ack_for(&candidate));
                    break;
                }
            }
            return acks;
        }
        let mut pending = tokio::task::JoinSet::new();
        for candidate in eligible.take(MAX_DISCOVERY_CANDIDATES) {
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
