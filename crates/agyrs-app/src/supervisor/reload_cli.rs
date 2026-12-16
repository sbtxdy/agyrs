//! Named Pipe control client implementing `agyrs reload [--status]`.

use super::control::{
    DEFAULT_RELOAD_TIMEOUT_MS, MAX_RELOAD_TIMEOUT_MS, MIN_RELOAD_TIMEOUT_MS,
    PIPE_CONNECT_BUDGET_MS, RELOAD_USAGE, SUPERVISOR_DISCOVERY_PREFIX, SupervisorDiscoveryRecord,
};
use agyrs_core::limits::{HostKind, HostProfile};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_mcp::cli::CliOutcome;
use agyrs_mcp::detect_plugin_root_from_exe;
pub(super) use agyrs_mcp::ipc::is_owned_process_record_alive;
use agyrs_mcp::ipc::{
    IPC_PROTOCOL_VERSION, MAX_DISCOVERY_SCAN_FILES, MAX_IPC_FRAME_BYTES, STALE_DISCOVERY_GRACE_MS,
    collect_discovery_files_newest_first, connect_named_pipe, now_unix_ms,
    read_bounded_ndjson_line_buf, reclaim_stale_discovery_file_if_unchanged,
    resolve_ipc_runtime_dir, write_ndjson_value,
};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio::time::{Duration, Instant, timeout};

pub(super) struct CliOpts {
    pub(super) plugin_dir: Option<PathBuf>,
    pub(super) codex_version: Option<String>,
    pub(super) expected_sha256: Option<String>,
    pub(super) force: bool,
    pub(super) status_only: bool,
    pub(super) timeout_ms: u64,
    pub(super) json: bool,
}

pub(super) fn parse_reload_args(args: &[String]) -> Result<Option<CliOpts>, String> {
    let mut opts = CliOpts {
        plugin_dir: None,
        codex_version: None,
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
            inline
                .or_else(|| {
                    *i += 1;
                    args.get(*i).map(String::as_str)
                })
                .filter(|s| !s.trim().is_empty() && !s.starts_with("--"))
                .map(str::to_owned)
                .ok_or_else(|| format!("{flag} requires a non-empty value."))
        };
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(None),
            "--plugin-dir" => opts.plugin_dir = Some(PathBuf::from(take(&mut i)?)),
            "--codex-version" => opts.codex_version = Some(take(&mut i)?),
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
    if opts.status_only
        && (opts.force || opts.codex_version.is_some() || opts.expected_sha256.is_some())
    {
        return Err(
            "--status cannot be used with --force, --codex-version or --expected-sha256".into(),
        );
    }
    if let Some(version) = &opts.codex_version {
        super::codex::validate(version, opts.expected_sha256.as_deref())?;
    } else if let Some(sha) = &opts.expected_sha256
        && (sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("--expected-sha256 requires 64 hex digits".into());
    }
    Ok(Some(opts))
}

fn matches_target_dir(rec: &SupervisorDiscoveryRecord, target_dir: &Path) -> bool {
    let canon_target = canonicalize_best_effort(target_dir);
    if let Some(ref root) = rec.plugin_root
        && rel_posix_under(&canon_target, &canonicalize_best_effort(Path::new(root))).is_some()
    {
        return true;
    }
    let canon_exe = canonicalize_best_effort(Path::new(&rec.exe_path));
    canon_exe == canon_target || rel_posix_under(&canon_target, &canon_exe).is_some()
}

fn collect_supervisor_records(
    target_dir: Option<&Path>,
    opts: &CliOpts,
) -> Vec<(PathBuf, SupervisorDiscoveryRecord)> {
    let scan = |dir: PathBuf| {
        collect_supervisor_records_in_dir(
            &dir,
            target_dir,
            opts.status_only,
            now_unix_ms(),
            is_owned_process_record_alive,
        )
    };
    let host = HostProfile::environment_override().map(|p| p.kind);
    if opts.codex_version.is_some()
        || host == Some(HostKind::Codex)
        || target_dir.is_some_and(super::codex::in_managed_cache)
    {
        return crate::codex_startup::ipc_directory()
            .map(scan)
            .unwrap_or_default();
    }
    let records = resolve_ipc_runtime_dir().map(scan).unwrap_or_default();
    // A standalone CLI can lack package and host information. Never send
    // --force to both hosts or fall through from an explicit IPC directory.
    if records.is_empty()
        && target_dir.is_none()
        && host.is_none()
        && std::env::var_os(agyrs_mcp::ipc::ENV_IPC_DIR).is_none()
    {
        return crate::codex_startup::ipc_directory()
            .map(scan)
            .unwrap_or_default();
    }
    records
}

fn collect_supervisor_records_in_dir<F>(
    dir: &Path,
    target_dir: Option<&Path>,
    status_only: bool,
    now_ms: u64,
    is_alive: F,
) -> Vec<(PathBuf, SupervisorDiscoveryRecord)>
where
    F: Fn(u32, u64, Option<u64>) -> bool,
{
    let files = collect_discovery_files_newest_first(dir, &[SUPERVISOR_DISCOVERY_PREFIX]);
    let mut matched = Vec::new();
    let mut live_scanned = 0usize;
    let self_pid = std::process::id();
    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(rec) = SupervisorDiscoveryRecord::from_json_str(&raw) else {
            continue;
        };
        if rec.pid != self_pid
            && !is_alive(rec.pid, rec.created_at_ms, rec.process_creation_100ns)
            && skip_dead_record(&path, &rec, status_only, now_ms)
        {
            continue;
        }
        live_scanned += 1;
        if live_scanned > MAX_DISCOVERY_SCAN_FILES {
            break;
        }
        if let Some(dir_filter) = target_dir
            && !matches_target_dir(&rec, dir_filter)
        {
            continue;
        }
        matched.push((path, rec));
    }
    matched
}

fn skip_dead_record(
    path: &Path,
    rec: &SupervisorDiscoveryRecord,
    status_only: bool,
    now_ms: u64,
) -> bool {
    if status_only {
        return now_ms.saturating_sub(rec.created_at_ms) >= STALE_DISCOVERY_GRACE_MS;
    }
    reclaim_stale_discovery_file_if_unchanged(
        path,
        &rec.token,
        rec.created_at_ms,
        &rec.endpoint,
        now_ms,
    )
}

pub(super) fn build_control_frame(token: &str, opts: &CliOpts) -> Value {
    if opts.status_only {
        json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": "status",
            "token": token,
        })
    } else {
        let mut frame = json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": "reload",
            "token": token,
            "expected_sha256": opts.expected_sha256,
            "force": opts.force,
            "timeout_ms": opts.timeout_ms,
        });
        // Older supervisors must reject this operation instead of silently
        // reloading their startup image and ignoring the version selector.
        if let Some(version) = &opts.codex_version {
            frame["op"] = json!("reload_codex");
            frame["codex_version"] = json!(version);
        }
        frame
    }
}

async fn send_control_request(
    path: &Path,
    rec: &SupervisorDiscoveryRecord,
    opts: &CliOpts,
) -> Option<Value> {
    let connect_deadline = Instant::now() + Duration::from_millis(PIPE_CONNECT_BUDGET_MS);
    let stream = match connect_named_pipe(&rec.endpoint, connect_deadline).await {
        Ok(s) => s,
        Err(kind) => {
            if matches!(kind, ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                && !is_owned_process_record_alive(
                    rec.pid,
                    rec.created_at_ms,
                    rec.process_creation_100ns,
                )
                && skip_dead_record(path, rec, opts.status_only, now_unix_ms())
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

async fn request_supervisors(
    records: Vec<(PathBuf, SupervisorDiscoveryRecord)>,
    opts: &Arc<CliOpts>,
) -> Vec<Value> {
    // Discovery is capped at MAX_DISCOVERY_SCAN_FILES. Start all pipe exchanges before
    // awaiting any one window, then collect in the original discovery order.
    let mut requests = Vec::with_capacity(records.len());
    for (path, rec) in records {
        let opts = Arc::clone(opts);
        let pid = rec.pid;
        let request = tokio::spawn(async move { send_control_request(&path, &rec, &opts).await });
        requests.push((pid, request));
    }
    let mut results = Vec::with_capacity(requests.len());
    for (pid, request) in requests {
        match request.await {
            Ok(Some(res)) => results.push(res),
            Ok(None) => {}
            Err(err) => results.push(json!({
                "ok": false, "status": "failed", "pid": pid,
                "error": format!("supervisor request failed: {err}"),
            })),
        }
    }

    results
}

/// Runs `agyrs reload ...` against live local hot-reload supervisors.
pub async fn run_reload_cli(args: &[String]) -> CliOutcome {
    let opts = match parse_reload_args(args) {
        Ok(Some(o)) => Arc::new(o),
        Ok(None) => return CliOutcome::ok(RELOAD_USAGE),
        Err(msg) => return CliOutcome::usage_err(msg),
    };
    let target_dir = if opts.codex_version.is_some() {
        let Some(dir) = opts.plugin_dir.clone().or_else(super::codex::cache_dir) else {
            return CliOutcome::usage_err("Cannot locate Codex plugin cache.");
        };
        Some(dir)
    } else {
        opts.plugin_dir
            .clone()
            .or_else(super::codex::cli_package_root)
            .or_else(detect_plugin_root_from_exe)
    };
    let records = collect_supervisor_records(target_dir.as_deref(), &opts);
    let results = request_supervisors(records, &opts).await;
    let all_ok = results
        .iter()
        .all(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
    if opts.json {
        return format_json_outcome(&results, all_ok);
    }
    if results.is_empty() {
        return CliOutcome::ok("No running agyrs hot-reload supervisor found.");
    }

    let mut lines: Vec<String> = results
        .iter()
        .map(|r| format_human_line(r, opts.status_only))
        .collect();
    if !opts.status_only {
        let counts = ReloadCounts::from_results(&results);
        lines.push(format!(
            "Reloaded {}/{} sessions, unchanged {}, deferred {}, failed {}",
            counts.reloaded,
            results.len(),
            counts.unchanged,
            counts.deferred,
            counts.failed
        ));
    }
    let text = lines.join("\n");
    if all_ok {
        CliOutcome::ok(text)
    } else {
        CliOutcome::tool_err(text)
    }
}

#[derive(Default, serde::Serialize)]
struct ReloadCounts {
    reloaded: usize,
    unchanged: usize,
    deferred: usize,
    failed: usize,
}

impl ReloadCounts {
    fn from_results(results: &[Value]) -> Self {
        let mut counts = Self::default();
        for result in results {
            match (result["ok"].as_bool(), result["status"].as_str()) {
                (Some(true), Some("reloaded")) => counts.reloaded += 1,
                (Some(true), Some("unchanged")) => counts.unchanged += 1,
                (Some(true), Some("deferred")) => counts.deferred += 1,
                (Some(true), None) => {} // --status reports state without switching workers.
                _ => counts.failed += 1,
            }
        }
        counts
    }

    fn status(&self, matched: usize) -> &'static str {
        if matched == 0 {
            "none"
        } else if self.failed > 0 {
            "failed"
        } else if self.deferred > 0 {
            "deferred"
        } else if self.reloaded > 0 {
            "reloaded"
        } else if self.unchanged > 0 {
            "unchanged"
        } else {
            "ok"
        }
    }
}

pub(super) fn format_json_outcome(results: &[Value], all_ok: bool) -> CliOutcome {
    let mut root = Map::new();
    root.insert("ok".to_string(), Value::Bool(all_ok));
    root.insert("matched".to_string(), json!(results.len()));
    let counts = ReloadCounts::from_results(results);
    root.insert("status".to_string(), json!(counts.status(results.len())));
    root.insert("counts".to_string(), json!(counts));
    if results.len() == 1
        && let Some(single) = results[0].as_object()
    {
        for (k, v) in single {
            if !matches!(
                k.as_str(),
                "ok" | "matched" | "results" | "counts" | "status"
            ) {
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
    if status_only && r["ok"] == true {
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

#[cfg(test)]
mod tests {
    use super::super::control::SupervisorDiscoveryRecord;
    use super::collect_supervisor_records_in_dir;
    use agyrs_mcp::ipc::{IPC_PROTOCOL_VERSION, now_unix_ms};
    use std::fs;

    #[test]
    fn codex_reload_requires_a_managed_version_and_sha_on_a_distinct_control_op() {
        use super::{build_control_frame, parse_reload_args};
        let sha = "a".repeat(64);
        let version = "5.0.1-local.123.habcdef012345";
        let args = |v: &str, digest: &str| {
            [
                "--codex-version".into(),
                v.into(),
                "--expected-sha256".into(),
                digest.into(),
            ]
        };
        for invalid in [
            "",
            "..",
            "D:/agyrs",
            "../5.0.1-local.123.habcdef012345",
            "5.0.1-local.123.habcdef012345:stream",
        ] {
            assert!(parse_reload_args(&args(invalid, &sha)).is_err());
        }
        assert!(parse_reload_args(&args(version, "abcd")).is_err());
        assert!(parse_reload_args(&args(version, &"x".repeat(64))).is_err());
        assert!(parse_reload_args(&args(version, &sha)[..2]).is_err());
        let opts = parse_reload_args(&args(version, &sha)).unwrap().unwrap();
        let frame = build_control_frame("fixture", &opts);
        assert_eq!(frame["op"], "reload_codex");
        assert_eq!(frame["codex_version"], version);
        assert_eq!(frame["expected_sha256"], sha);
    }

    #[test]
    fn status_rejects_every_mutating_selector_and_bad_hashes_are_never_silent() {
        use super::{RELOAD_USAGE, parse_reload_args};
        let sha = "a".repeat(64);
        for raw in [
            vec!["--force", "--status"],
            vec!["--status", "--expected-sha256", &sha],
            vec![
                "--status",
                "--codex-version",
                "5.0.1-local.123.habcdef012345",
            ],
            vec!["--plugin-dir="],
            vec!["--plugin-dir", "--force"],
            vec!["--expected-sha256", "abcdef"],
        ] {
            let args: Vec<_> = raw.into_iter().map(str::to_owned).collect();
            assert!(parse_reload_args(&args).is_err(), "{args:?}");
        }
        assert!(parse_reload_args(&["--status".into(), "--timeout-ms=400".into()]).is_ok());
        assert!(RELOAD_USAGE.contains("Mandatory for --codex-version"));
        assert!(RELOAD_USAGE.contains("AGYRS_HOT_RELOAD=1"));
    }

    #[tokio::test]
    async fn concurrent_reload_waits_for_all_windows_and_preserves_discovery_order() {
        use super::{parse_reload_args, request_supervisors};
        use std::sync::Arc;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::windows::named_pipe::ServerOptions;
        use tokio::sync::Barrier;
        use tokio::time::{Duration, timeout};

        let ready = Arc::new(Barrier::new(2));
        let mut windows = Vec::new();
        let mut records = Vec::new();
        for pid in [42, 13] {
            let endpoint = format!(r"\\.\pipe\agyrs-reload-test-{}-{pid}", std::process::id());
            let mut pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(&endpoint)
                .unwrap();
            let both_windows = Arc::clone(&ready);
            windows.push(tokio::spawn(async move {
                pipe.connect().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut pipe)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&line).unwrap()["op"],
                    "reload"
                );
                both_windows.wait().await;
                pipe.write_all(format!("{{\"ok\":true,\"pid\":{pid}}}\n").as_bytes())
                    .await
                    .unwrap();
            }));
            records.push((
                std::path::PathBuf::new(),
                SupervisorDiscoveryRecord {
                    version: IPC_PROTOCOL_VERSION,
                    pid,
                    endpoint,
                    token: "reload-fixture-token".into(),
                    exe_path: String::new(),
                    plugin_root: None,
                    worker_pid: pid + 1,
                    worker_sha256: None,
                    created_at_ms: now_unix_ms(),
                    process_creation_100ns: None,
                },
            ));
        }
        let opts = Arc::new(parse_reload_args(&[]).unwrap().unwrap());
        let replies = timeout(Duration::from_secs(3), request_supervisors(records, &opts))
            .await
            .expect("both windows must receive reload before either replies");
        for window in windows {
            window.await.unwrap();
        }
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["ok"], true);
        assert_eq!(replies[0]["pid"], 42);
        assert_eq!(replies[1]["ok"], true);
        assert_eq!(replies[1]["pid"], 13);
    }

    #[test]
    fn collect_supervisor_records_reclaims_dead_and_finds_live_beyond_64() {
        let base = std::env::temp_dir().join(format!(
            "ag-sup-scan-{}-{}",
            std::process::id(),
            now_unix_ms() % 100_000
        ));
        let target = base.join("plugin");
        let stale_other = base.join("other-plugin");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&stale_other).unwrap();
        let now = now_unix_ms();

        // Discovery exempts the caller's PID from the liveness check.
        let first_dead = if std::process::id() < 21_000 {
            21_000
        } else {
            20_000
        };
        let stale_path = base.join(format!("supervisor-{first_dead}.json"));
        for pid in first_dead..first_dead + 75u32 {
            let rec = SupervisorDiscoveryRecord {
                version: IPC_PROTOCOL_VERSION,
                pid,
                endpoint: format!(r"\\.\pipe\agyrs-sup-dead-{pid}"),
                token: format!("{pid:032x}"),
                exe_path: stale_other.join("agyrs.exe").to_string_lossy().into_owned(),
                plugin_root: Some(stale_other.to_string_lossy().into_owned()),
                worker_pid: pid + 1,
                worker_sha256: None,
                created_at_ms: now.saturating_sub(60_000),
                process_creation_100ns: None,
            };
            fs::write(
                base.join(format!("supervisor-{pid}.json")),
                serde_json::to_vec(&rec).unwrap(),
            )
            .unwrap();
        }

        let live_pid = 99_991u32;
        let live_rec = SupervisorDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid: live_pid,
            endpoint: format!(r"\\.\pipe\agyrs-sup-live-{live_pid}"),
            token: format!("{live_pid:032x}"),
            exe_path: target.join("agyrs.exe").to_string_lossy().into_owned(),
            plugin_root: Some(target.to_string_lossy().into_owned()),
            worker_pid: live_pid + 1,
            worker_sha256: None,
            created_at_ms: now.saturating_sub(10_000),
            process_creation_100ns: Some(123456),
        };
        fs::write(
            base.join(format!("supervisor-{live_pid}.json")),
            serde_json::to_vec(&live_rec).unwrap(),
        )
        .unwrap();

        let is_alive = |pid, _, _| pid == live_pid;
        let status = collect_supervisor_records_in_dir(&base, None, true, now, is_alive);
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].1.pid, live_pid);
        assert!(stale_path.exists());

        let found = collect_supervisor_records_in_dir(&base, Some(&target), false, now, is_alive);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.pid, live_pid);
        assert!(!stale_path.exists());
        assert!(base.join(format!("supervisor-{live_pid}.json")).exists());
        let _ = fs::remove_dir_all(&base);
    }
}
