//! CLI-only host profile preview and bounded, metadata-only IPC discovery sample.

use crate::diag::{BlockingOutcome, run_blocking_cancellable};
use crate::shared::win_path::has_drive_root_prefix;
use crate::win32::pin_directory;
use agyrs_core::limits::{HostKind, HostProfile, validate_output_settings};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::json;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(super) const USAGE: &str = "Use doctor --host codex|antigravity --performance [--json].";
const SAMPLE_BUDGET: Duration = Duration::from_millis(250);
const ENTRY_LIMIT: usize = 64;
const OUTPUT_LIMIT: usize = 1024;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum PerformanceHost {
    Codex,
    Antigravity,
}

#[derive(Debug, Default, Serialize)]
struct Discovery {
    elapsed_us: u128,
    entries_scanned: usize,
    session_files: usize,
    supervisor_files: usize,
    limit_reached: bool,
}

// Count discovery files, never open their contents or infer liveness from them.
fn scan_default_ipc(
    local: &Path,
    namespace: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> io::Result<Discovery> {
    let start = Instant::now();
    if !has_drive_root_prefix(&local.to_string_lossy()) {
        return Err(ErrorKind::Unsupported.into());
    }
    let check_budget = || -> io::Result<()> {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(())
    };
    let root = local.join(namespace);
    let ipc = root.join("ipc");
    // Pin each parent before resolving the next component. Keep the guards until enumeration ends.
    let mut guards = Vec::with_capacity(3);
    for dir in [local, &root, &ipc] {
        check_budget()?;
        guards.push(pin_directory(dir)?);
    }
    check_budget()?;
    let mut sample = Discovery::default();
    let mut entries = fs::read_dir(ipc)?;
    while sample.entries_scanned < ENTRY_LIMIT {
        check_budget()?;
        let Some(entry) = entries.next().transpose()? else {
            break;
        };
        sample.entries_scanned += 1;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some((prefix, pid)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".json"))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        match prefix {
            "session" => sample.session_files += 1,
            "supervisor" => sample.supervisor_files += 1,
            _ => {}
        }
    }
    sample.limit_reached = sample.entries_scanned == ENTRY_LIMIT;
    sample.elapsed_us = start.elapsed().as_micros();
    Ok(sample)
}

pub(super) async fn run(
    host: PerformanceHost,
    as_json: bool,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    sample(host, local, as_json, cancel).await
}

async fn sample(
    host: PerformanceHost,
    local: Option<PathBuf>,
    as_json: bool,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let start = Instant::now();
    let (name, kind, namespace) = match host {
        PerformanceHost::Codex => ("codex", HostKind::Codex, "agyrs-codex"),
        PerformanceHost::Antigravity => ("antigravity", HostKind::Antigravity, "agyrs"),
    };
    let inline = HostProfile::for_plugin_tool(kind, "batch_search").inline_max_bytes;
    let read = HostProfile::for_plugin_tool(kind, "read_slices").inline_max_bytes;
    let settings_valid = validate_output_settings().is_ok();
    let parallelism = std::thread::available_parallelism().ok().map(usize::from);
    // An inherited override may belong to the other host. Only inspect the selected default.
    let override_set = std::env::var_os("AGYRS_IPC_DIR").is_some_and(|s| !s.is_empty());
    let remaining = SAMPLE_BUDGET.saturating_sub(start.elapsed());
    let worker_cancel = cancel.clone();
    let outcome = run_blocking_cancellable(&cancel, Some(remaining), move || {
        let local = local.as_deref().ok_or(ErrorKind::Unsupported)?;
        scan_default_ipc(local, namespace, start + SAMPLE_BUDGET, &worker_cancel)
    })
    .await;
    let (status, discovery) = match outcome {
        BlockingOutcome::Cancelled => ("cancelled", None),
        BlockingOutcome::TimedOut => ("timeout", None),
        _ if start.elapsed() >= SAMPLE_BUDGET => ("timeout", None),
        BlockingOutcome::Done(Ok(Ok(found))) => ("sampled", Some(found)),
        BlockingOutcome::Done(Ok(Err(err))) => match err.kind() {
            ErrorKind::NotFound => ("missing", None),
            ErrorKind::Unsupported => ("skipped", None),
            ErrorKind::TimedOut => ("timeout", None),
            _ => ("unavailable", None),
        },
        BlockingOutcome::Done(Err(_)) => ("unavailable", None),
    };
    let ok = settings_valid && matches!(status, "sampled" | "missing");
    let elapsed = start.elapsed().as_micros();
    let budget = SAMPLE_BUDGET.as_millis();
    let output = if as_json {
        json!({
            "ok": ok,
            "host": name,
            "performance": {
                "elapsed_us": elapsed,
                "budget_ms": budget,
                "available_parallelism": parallelism,
                "output_settings_valid": settings_valid,
                "plugin_inline_max_bytes": inline,
                "read_slices_max_bytes": read,
                "ipc_dir_override_set": override_set,
                "default_ipc_status": status,
                "default_ipc": discovery,
                "entry_limit": ENTRY_LIMIT,
            }
        })
        .to_string()
    } else {
        let cpus = parallelism.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let mut text = format!(
            "{name} performance sample  {elapsed} us (budget {budget} ms)\n\
             Available parallelism  {cpus}\n\
             Plugin limits  inline {inline} B, read_slices {read} B, output settings valid={settings_valid}\n\
             Default IPC directory  {status} (AGYRS_IPC_DIR set={override_set})"
        );
        if let Some(d) = discovery {
            text.push_str(&format!(
                "\nDiscovery metadata  {} us, {}/{ENTRY_LIMIT} entries, limit reached={}\n\
                 Registration files  {} session, {} supervisor",
                d.elapsed_us,
                d.entries_scanned,
                d.limit_reached,
                d.session_files,
                d.supervisor_files
            ));
        }
        text
    };
    if output.len() >= OUTPUT_LIMIT {
        return Err("Performance report exceeds the output limit.".into());
    }
    Ok((output, i32::from(!ok)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use uuid::Uuid;

    #[tokio::test]
    async fn samples_only_selected_default_without_exposing_or_changing_files() {
        let local = std::env::temp_dir().join(format!("private-doctor-{}", Uuid::new_v4()));
        let codex = local.join("agyrs-codex/ipc");
        let antigravity = local.join("agyrs/ipc");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("session-12345.json"), "private contents").unwrap();
        fs::write(codex.join("session-private.json"), "private").unwrap();
        fs::create_dir(codex.join("session-456.json")).unwrap();
        let probe = |host, json| sample(host, Some(local.clone()), json, CancellationToken::new());
        let (missing, _) = probe(PerformanceHost::Antigravity, true).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&missing).unwrap()["performance"]["default_ipc_status"],
            "missing"
        );
        assert!(!antigravity.exists());
        fs::create_dir_all(&antigravity).unwrap();
        fs::write(antigravity.join("supervisor-12345.json"), "private").unwrap();
        for (host, name, kind, sessions, supervisors) in [
            (PerformanceHost::Codex, "codex", HostKind::Codex, 1, 0),
            (
                PerformanceHost::Antigravity,
                "antigravity",
                HostKind::Antigravity,
                0,
                1,
            ),
        ] {
            let (json, exit) = probe(host, true).await.unwrap();
            let (plain, plain_exit) = probe(host, false).await.unwrap();
            for output in [&json, &plain] {
                assert!(output.len() < OUTPUT_LIMIT);
                assert!(!output.contains("private"));
                assert!(!output.contains(".json"));
                assert!(!output.contains('\\'));
            }
            let doc: Value = serde_json::from_str(&json).unwrap();
            assert_eq!(doc["host"], name);
            assert_eq!(doc["ok"], validate_output_settings().is_ok());
            assert_eq!(exit, i32::from(!validate_output_settings().is_ok()));
            assert_eq!(exit, plain_exit);
            let perf = &doc["performance"];
            assert_eq!(
                perf["read_slices_max_bytes"],
                HostProfile::for_plugin_tool(kind, "read_slices").inline_max_bytes
            );
            assert!(perf["elapsed_us"].is_u64());
            assert_eq!(perf["default_ipc"]["session_files"], sessions);
            assert_eq!(perf["default_ipc"]["supervisor_files"], supervisors);
            assert!(plain.contains(name));
            assert!(plain.contains(&format!("{sessions} session, {supervisors} supervisor")));
        }
        assert_eq!(
            fs::read_to_string(codex.join("session-12345.json")).unwrap(),
            "private contents"
        );
        for i in 0..=ENTRY_LIMIT {
            fs::write(antigravity.join(format!("session-{i}.json")), "").unwrap();
        }
        let (bounded, _) = probe(PerformanceHost::Antigravity, true).await.unwrap();
        let doc: Value = serde_json::from_str(&bounded).unwrap();
        let ipc = &doc["performance"]["default_ipc"];
        assert_eq!(ipc["entries_scanned"], ENTRY_LIMIT);
        assert_eq!(ipc["limit_reached"], true);
        fs::remove_dir_all(local).unwrap();
    }

    #[tokio::test]
    async fn cancellation_deadline_and_nonlocal_paths_fail_closed() {
        let cancel = CancellationToken::new();
        let expired = scan_default_ipc(Path::new(r"C:\private"), "agyrs", Instant::now(), &cancel);
        assert_eq!(expired.unwrap_err().kind(), ErrorKind::TimedOut);
        let remote = PathBuf::from(r"\\private\share");
        let (output, code) = sample(PerformanceHost::Codex, Some(remote), true, cancel.clone())
            .await
            .unwrap();
        assert_eq!(code, 1);
        assert!(!output.contains("private"));
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap()["performance"]["default_ipc_status"],
            "skipped"
        );
        cancel.cancel();
        let (output, code) = sample(PerformanceHost::Codex, None, true, cancel)
            .await
            .unwrap();
        assert_eq!(code, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap()["performance"]["default_ipc_status"],
            "cancelled"
        );
    }
}
