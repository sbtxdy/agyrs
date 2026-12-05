//! Named Pipe control client implementing `agyrs reload [--status]`.

use super::control::{
    DEFAULT_RELOAD_TIMEOUT_MS, MAX_RELOAD_TIMEOUT_MS, MIN_RELOAD_TIMEOUT_MS,
    PIPE_CONNECT_BUDGET_MS, RELOAD_USAGE, SUPERVISOR_DISCOVERY_PREFIX, SupervisorDiscoveryRecord,
};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_mcp::cli::CliOutcome;
use agyrs_mcp::detect_plugin_root_from_exe;
use agyrs_mcp::ipc::{
    IPC_PROTOCOL_VERSION, MAX_DISCOVERY_FILE_BYTES, MAX_DISCOVERY_SCAN_FILES, MAX_IPC_FRAME_BYTES,
    STALE_DISCOVERY_GRACE_MS, is_safe_discovery_dir, now_unix_ms, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_ndjson_value,
};
use agyrs_win32::win32::{is_pid_alive, process_start_ms};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio::io::BufReader;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::time::{Duration, Instant, timeout};

pub(super) struct CliOpts {
    pub(super) plugin_dir: Option<PathBuf>,
    pub(super) expected_sha256: Option<String>,
    pub(super) force: bool,
    pub(super) status_only: bool,
    pub(super) timeout_ms: u64,
    pub(super) json: bool,
}

pub(super) fn parse_reload_args(args: &[String]) -> Result<Option<CliOpts>, String> {
    let mut opts = CliOpts {
        plugin_dir: None,
        expected_sha256: None,
        force: false,
        status_only: false,
        timeout_ms: DEFAULT_RELOAD_TIMEOUT_MS,
        json: false,
    };
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline) = agyrs_mcp::cli::split_flag(arg);
        let take = |i: &mut usize| -> Result<String, String> {
            if let Some(val) = inline {
                return Ok(val.to_string());
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("{flag} requires a non-empty value."))
        };
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(None),
            "--plugin-dir" => opts.plugin_dir = Some(PathBuf::from(take(&mut i)?)),
            "--expected-sha256" => opts.expected_sha256 = Some(take(&mut i)?),
            "--force" if inline.is_none() => opts.force = true,
            "--status" if inline.is_none() => opts.status_only = true,
            "--timeout-ms" => {
                let raw = take(&mut i)?;
                let parsed: u64 = raw
                    .parse()
                    .map_err(|_| format!("Invalid --timeout-ms value '{raw}'."))?;
                if !(MIN_RELOAD_TIMEOUT_MS..=MAX_RELOAD_TIMEOUT_MS).contains(&parsed) {
                    return Err(format!(
                        "--timeout-ms must be between {MIN_RELOAD_TIMEOUT_MS} and {MAX_RELOAD_TIMEOUT_MS}."
                    ));
                }
                opts.timeout_ms = parsed;
            }
            "--json" if inline.is_none() => opts.json = true,
            _ => return Err(format!("Unknown option '{arg}'. {RELOAD_USAGE}")),
        }
        i += 1;
    }
    Ok(Some(opts))
}

fn matches_target_dir(rec: &SupervisorDiscoveryRecord, target_dir: &Path) -> bool {
    let canon_target = canonicalize_best_effort(target_dir);
    if let Some(ref root) = rec.plugin_root
        && canonicalize_best_effort(Path::new(root)) == canon_target
    {
        return true;
    }
    let canon_exe = canonicalize_best_effort(Path::new(&rec.exe_path));
    canon_exe == canon_target || rel_posix_under(&canon_target, &canon_exe).is_some()
}

fn collect_supervisor_records(
    target_dir: Option<&Path>,
) -> Vec<(PathBuf, SupervisorDiscoveryRecord)> {
    let Some(dir) = resolve_ipc_runtime_dir() else {
        return Vec::new();
    };
    if !is_safe_discovery_dir(&dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    let mut scanned = 0usize;
    for entry in entries.flatten().take(512) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(SUPERVISOR_DISCOVERY_PREFIX) || !name.ends_with(".json") {
            continue;
        }
        scanned += 1;
        if scanned > MAX_DISCOVERY_SCAN_FILES {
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
        let Some(rec) = SupervisorDiscoveryRecord::from_json_str(&raw) else {
            continue;
        };
        if let Some(dir_filter) = target_dir
            && !matches_target_dir(&rec, dir_filter)
        {
            continue;
        }
        matched.push((path, rec));
    }
    matched
}

fn reclaim_if_dead(path: &Path, rec: &SupervisorDiscoveryRecord) -> bool {
    const PID_REUSE_CLOCK_SKEW_MS: u64 = 2_000;
    let pid_reused = process_start_ms(rec.pid).is_some_and(|start_ms| {
        start_ms > rec.created_at_ms.saturating_add(PID_REUSE_CLOCK_SKEW_MS)
    });
    if !pid_reused && is_pid_alive(rec.pid) {
        return false;
    }
    if now_unix_ms().saturating_sub(rec.created_at_ms) < STALE_DISCOVERY_GRACE_MS {
        return false;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return true;
    };
    if let Some(current) = SupervisorDiscoveryRecord::from_json_str(&raw)
        && current.token == rec.token
        && current.created_at_ms == rec.created_at_ms
        && current.endpoint == rec.endpoint
    {
        let _ = fs::remove_file(path);
    }
    true
}

async fn connect_pipe(endpoint: &str, deadline: Instant) -> Result<NamedPipeClient, ErrorKind> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(ErrorKind::TimedOut);
                };
                if rem.is_zero() {
                    return Err(ErrorKind::TimedOut);
                }
                tokio::time::sleep(rem.min(Duration::from_millis(2))).await;
            }
            Err(err) => return Err(err.kind()),
        }
    }
}

pub(super) fn build_control_frame(token: &str, opts: &CliOpts) -> Value {
    if opts.status_only {
        json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": "status",
            "token": token,
        })
    } else {
        json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": "reload",
            "token": token,
            "expected_sha256": opts.expected_sha256,
            "force": opts.force,
            "timeout_ms": opts.timeout_ms,
        })
    }
}

async fn send_control_request(
    path: &Path,
    rec: &SupervisorDiscoveryRecord,
    opts: &CliOpts,
) -> Option<Value> {
    let connect_deadline = Instant::now() + Duration::from_millis(PIPE_CONNECT_BUDGET_MS);
    let stream = match connect_pipe(&rec.endpoint, connect_deadline).await {
        Ok(s) => s,
        Err(kind) => {
            if matches!(kind, ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                && reclaim_if_dead(path, rec)
            {
                return None;
            }
            return Some(json!({
                "ok": false,
                "status": "failed",
                "pid": rec.pid,
                "error": format!("failed to connect to supervisor pipe ({kind:?})"),
            }));
        }
    };

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let frame = build_control_frame(&rec.token, opts);

    let total_budget = Duration::from_millis(opts.timeout_ms);
    let exchange = timeout(total_budget, async {
        write_ndjson_value(&mut write_half, &frame)
            .await
            .map_err(|e| format!("write error: {e}"))?;
        let line = read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES)
            .await
            .map_err(|e| format!("read error: {e:?}"))?
            .ok_or_else(|| "supervisor closed control pipe".to_string())?;
        serde_json::from_str::<Value>(&line).map_err(|e| format!("invalid response JSON: {e}"))
    })
    .await;

    match exchange {
        Ok(Ok(val)) => Some(val),
        Ok(Err(err)) => Some(json!({
            "ok": false,
            "status": "failed",
            "pid": rec.pid,
            "error": err,
        })),
        Err(_) => Some(json!({
            "ok": false,
            "status": "failed",
            "pid": rec.pid,
            "error": format!("timed out after {}ms waiting for supervisor reply", opts.timeout_ms),
        })),
    }
}

/// Runs `agyrs reload ...` against live local hot-reload supervisors.
pub async fn run_reload_cli(args: &[String]) -> CliOutcome {
    let opts = match parse_reload_args(args) {
        Ok(Some(o)) => o,
        Ok(None) => return CliOutcome::ok(RELOAD_USAGE),
        Err(msg) => return CliOutcome::usage_err(msg),
    };
    let target_dir = opts.plugin_dir.clone().or_else(detect_plugin_root_from_exe);
    let records = collect_supervisor_records(target_dir.as_deref());

    let mut results = Vec::new();
    for (path, rec) in records {
        if let Some(res) = send_control_request(&path, &rec, &opts).await {
            results.push(res);
        }
    }

    let all_ok = results
        .iter()
        .all(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
    if opts.json {
        return format_json_outcome(&results, all_ok);
    }
    if results.is_empty() {
        return CliOutcome::ok("No running agyrs hot-reload supervisor found.");
    }

    let lines: Vec<String> = results
        .iter()
        .map(|r| format_human_line(r, opts.status_only))
        .collect();
    let text = lines.join("\n");
    if all_ok {
        CliOutcome::ok(text)
    } else {
        CliOutcome::tool_err(text)
    }
}

fn aggregate_status(results: &[Value]) -> &'static str {
    if results.is_empty() {
        return "none";
    }
    if results
        .iter()
        .any(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
    {
        return "failed";
    }
    for candidate in ["reloaded", "deferred", "unchanged"] {
        if results
            .iter()
            .any(|r| r.get("status").and_then(Value::as_str) == Some(candidate))
        {
            return candidate;
        }
    }
    "ok"
}

pub(super) fn format_json_outcome(results: &[Value], all_ok: bool) -> CliOutcome {
    let mut root = Map::new();
    root.insert("ok".to_string(), Value::Bool(all_ok));
    root.insert("matched".to_string(), json!(results.len()));
    root.insert("status".to_string(), json!(aggregate_status(results)));
    if results.len() == 1
        && let Some(single) = results[0].as_object()
    {
        for (k, v) in single {
            if !matches!(k.as_str(), "ok" | "matched" | "results") {
                root.insert(k.clone(), v.clone());
            }
        }
    }
    if results.iter().any(|r| r.get("checkpoints_reset").is_some()) {
        let any_checkpoints_reset = results
            .iter()
            .any(|r| r.get("checkpoints_reset").and_then(Value::as_bool) == Some(true));
        root.insert(
            "checkpoints_reset".to_string(),
            Value::Bool(any_checkpoints_reset),
        );
    }
    root.insert("results".to_string(), Value::Array(results.to_vec()));
    let text = Value::Object(root).to_string();
    CliOutcome {
        exit_code: if all_ok { 0 } else { 1 },
        stdout: text,
        stderr: String::new(),
    }
}

pub(super) fn format_human_line(r: &Value, status_only: bool) -> String {
    let pid = r.get("pid").and_then(Value::as_u64).unwrap_or(0);
    if status_only {
        let state = r.get("state").and_then(Value::as_str).unwrap_or("unknown");
        let worker = r.get("worker_pid").and_then(Value::as_u64).unwrap_or(0);
        let pending = r
            .get("reload_pending")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return format!(
            "Supervisor pid={pid}: state={state}, worker_pid={worker}, reload_pending={pending}"
        );
    }
    match r.get("status").and_then(Value::as_str).unwrap_or("failed") {
        "reloaded" => {
            let old_p = r.get("old_worker_pid").and_then(Value::as_u64).unwrap_or(0);
            let new_p = r.get("new_worker_pid").and_then(Value::as_u64).unwrap_or(0);
            let ms = r.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0);
            let line = format!("Reloaded supervisor pid={pid}: worker {old_p} -> {new_p} ({ms}ms)");
            if r.get("checkpoints_reset").and_then(Value::as_bool) == Some(true) {
                format!(
                    "{line}\nWarning: active in-memory checkpoints for supervisor pid={pid} were reset by hot-reload."
                )
            } else {
                line
            }
        }
        "deferred" => {
            let jobs = r.get("active_jobs").and_then(Value::as_u64).unwrap_or(0);
            let fg = r
                .get("running_foreground")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!(
                "Deferred reload for supervisor pid={pid}: {jobs} active job(s), {fg} foreground call(s)"
            )
        }
        "unchanged" => format!("Supervisor pid={pid}: worker already matches expected build"),
        _ => {
            let err = r
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown reload error");
            format!("Reload failed for supervisor pid={pid}: {err}")
        }
    }
}
