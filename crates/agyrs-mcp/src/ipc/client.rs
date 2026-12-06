//! Bounded (`<= 50 ms` connect + handshake) CLI IPC client with silent fallback to local execution.

use super::{
    ENV_IPC_ENDPOINT, ENV_IPC_TOKEN, ENV_NO_IPC, FrameReadError, IPC_CONNECT_HANDSHAKE_TIMEOUT_MS,
    IPC_PROTOCOL_VERSION, MAX_DISCOVERY_FILE_BYTES, MAX_DISCOVERY_SCAN_FILES, MAX_IPC_FRAME_BYTES,
    STALE_DISCOVERY_GRACE_MS, SessionDiscoveryRecord, env_flag_enabled, is_forwardable_tool,
    is_safe_discovery_dir, match_root_specificity_canon, now_unix_ms, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_ndjson_value,
};
use agyrs_core::ToolOutput;
use agyrs_core::paths::canonicalize_best_effort;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::time::{Duration, Instant, timeout};

const MAX_DISCOVERY_CANDIDATES: usize = 3;
const MAX_DISCOVERY_DIR_ENTRIES: usize = 512;

#[derive(Debug, Clone)]
struct IpcCandidate {
    endpoint: String,
    token: String,
    discovery_path: Option<PathBuf>,
    pid: Option<u32>,
    created_at_ms: u64,
    specificity: usize,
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
            }];
        }
    }

    let Some(dir) = runtime_dir_override
        .map(Path::to_path_buf)
        .or_else(resolve_ipc_runtime_dir)
    else {
        return Vec::new();
    };
    if !is_safe_discovery_dir(&dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };

    let canon_cwd = canonicalize_best_effort(cwd);
    let mut canon_root_cache: HashMap<String, PathBuf> = HashMap::new();
    let mut candidates = Vec::new();
    let mut matched_files = 0usize;
    for entry in entries.flatten().take(MAX_DISCOVERY_DIR_ENTRIES) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("session-") || !name.ends_with(".json") {
            continue;
        }
        matched_files += 1;
        if matched_files > MAX_DISCOVERY_SCAN_FILES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_DISCOVERY_FILE_BYTES {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(record) = SessionDiscoveryRecord::from_json_str(&raw) else {
            continue;
        };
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
    let mut stream = connect_endpoint(endpoint, connect_deadline).await.ok()?;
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

pub(crate) async fn notify_external_writes_in_dir<P: AsRef<Path>>(
    cwd: &Path,
    paths: &[P],
    runtime_dir_override: Option<&Path>,
) {
    if paths.is_empty() || env_flag_enabled(ENV_NO_IPC) {
        return;
    }
    let path_strings: Vec<String> = paths
        .iter()
        .map(|p| p.as_ref().to_string_lossy().into_owned())
        .collect();
    let connect_deadline = Instant::now() + Duration::from_millis(IPC_CONNECT_HANDSHAKE_TIMEOUT_MS);
    let ack_deadline = Instant::now() + Duration::from_millis(250);
    let root = cwd.to_path_buf();
    let dir_override = runtime_dir_override.map(Path::to_path_buf);
    let candidates =
        tokio::task::spawn_blocking(move || collect_candidates(&root, dir_override.as_deref()));
    let Ok(Ok(candidates)) = tokio::time::timeout_at(connect_deadline, candidates).await else {
        return;
    };
    if candidates.is_empty() {
        return;
    }
    let mut pending = tokio::task::JoinSet::new();
    for candidate in candidates {
        let cwd_owned = cwd.to_path_buf();
        let path_strings_owned = path_strings.clone();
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
                    return;
                }
            }
            let chunk_deadline = Instant::now() + Duration::from_millis(250);
            for chunk in path_strings_owned.chunks(FALLBACK_CHUNK_SIZE) {
                let _ = send_invalidate_chunk(
                    &candidate.endpoint,
                    &candidate.token,
                    &cwd_owned,
                    chunk,
                    connect_deadline.max(Instant::now() + Duration::from_millis(10)),
                    chunk_deadline,
                )
                .await;
            }
        });
    }
    let _ = tokio::time::timeout_at(ack_deadline + Duration::from_millis(50), async {
        while pending.join_next().await.is_some() {}
    })
    .await;
}

fn maybe_reclaim_stale_discovery(candidate: &IpcCandidate) {
    let Some(path) = &candidate.discovery_path else {
        return;
    };
    if candidate.pid == Some(std::process::id()) {
        return;
    }
    let age_ms = now_unix_ms().saturating_sub(candidate.created_at_ms);
    if age_ms < STALE_DISCOVERY_GRACE_MS {
        return;
    }
    // Re-read and confirm identity before removing so a freshly spawned session reusing the
    // same PID/filename cannot be accidentally unlinked.
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let Some(current) = SessionDiscoveryRecord::from_json_str(&raw) else {
        return;
    };
    if current.token == candidate.token
        && current.created_at_ms == candidate.created_at_ms
        && current.endpoint == candidate.endpoint
    {
        let _ = fs::remove_file(path);
    }
}

async fn connect_endpoint(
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
    (tool_name == "apply_edits"
        || tool_name == "checkpoint"
            && args.get("action").and_then(Value::as_str) == Some("rollback"))
        && args.get("dry_run") != Some(&Value::Bool(true))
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
    if req.tool_name == "apply_edits" && ack_val.get("can_apply") == Some(&Value::Bool(false)) {
        return CandidateAttempt::Handled(ToolOutput::err(
            "apply_edits is disabled on this host. [effects: none]",
        ));
    }
    if req.tool_name == "apply_edits"
        && let Some(out) = agyrs_edits::check_verify_permission(
            ack_val
                .get("can_verify")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            req.args.get("dry_run").and_then(Value::as_bool) == Some(true),
            ["verify", "verify_cwd"]
                .iter()
                .any(|key| req.args.get(*key).is_some_and(|v| !v.is_null())),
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
    let stream = match connect_endpoint(&candidate.endpoint, deadline).await {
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
    if no_ipc || env_flag_enabled(ENV_NO_IPC) || !is_forwardable_tool(tool_name) {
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
    for candidate in candidates.iter().take(MAX_DISCOVERY_CANDIDATES) {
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
