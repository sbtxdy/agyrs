//! Readiness validation (`ready.text` / `ready.port`), text/port wait orchestration,
//! forward byte-cursor output waiting, and running-job heartbeat notifications.

use crate::exec::{Heartbeat, ProcessHandle};
use crate::jobs::outcomes::to_json_map;
use crate::jobs::port_wait::{ReadyPortSpec, wait_for_port};
use crate::jobs::registry::JobRecord;
use crate::jobs::service::{ReadySpec, StreamSelection};
use crate::jobs::text_wait::{ReadyTextSpec, WaitOptions, wait_for_abort, wait_for_text};
use crate::output::{compile_log_pattern, read_window};
use crate::shared::limits::{HEARTBEAT_MS, MAX_ABORT_TEXT_ITEMS, MAX_PATTERN_LENGTH};
use regex::Regex;
use serde_json::{Map, Value};
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(crate) fn validate_merged_readiness(ready: &ReadySpec) -> Result<(), String> {
    if (ready.text.is_some() || ready.abort_on_text.is_some() || ready.abort_on_error)
        && ready.stream == Some(StreamSelection::Stderr)
    {
        return Err(
            "stderr is merged into stdout. Use ready.stream \"stdout\" or \"both\".".to_string(),
        );
    }
    Ok(())
}

/// Validate a [`ReadySpec`] (text/port exclusivity, pure abort-only mode, pattern lengths,
/// abort markers, merged stderr, and RE2 regex compilation).
pub fn validate_readiness(ready: &ReadySpec, merged: bool) -> Result<Option<Regex>, String> {
    if ready.text.is_some() && ready.port.is_some() {
        return Err("Choose either ready.text or ready.port, not both.".to_string());
    }
    let has_abort = ready.abort_on_text.is_some() || ready.abort_on_error;
    if ready.text.is_none() && ready.port.is_none() && !has_abort {
        return Err(
            "Choose ready.text, ready.port, ready.abort_on_text, or ready.abort_on_error."
                .to_string(),
        );
    }
    if ready.text.is_none() && (ready.regex || ready.line_end.is_some()) {
        return Err("ready.regex and ready.line_end require ready.text.".to_string());
    }
    if let Some(ref text) = ready.text {
        let len = text.encode_utf16().count();
        if text.is_empty() || len > MAX_PATTERN_LENGTH {
            return Err(format!(
                "ready.text must be a string of 1 to {MAX_PATTERN_LENGTH} characters."
            ));
        }
    }
    if let Some(port) = ready.port
        && port == 0
    {
        return Err("ready.port must be between 1 and 65535.".to_string());
    }
    if let Some(ref aborts) = ready.abort_on_text {
        if aborts.is_empty() || aborts.len() > MAX_ABORT_TEXT_ITEMS {
            return Err(format!(
                "ready.abort_on_text must contain 1 to {MAX_ABORT_TEXT_ITEMS} strings."
            ));
        }
        for item in aborts {
            let len = item.encode_utf16().count();
            if item.is_empty() || len > MAX_PATTERN_LENGTH {
                return Err(format!(
                    "each ready.abort_on_text entry must be 1 to {MAX_PATTERN_LENGTH} characters."
                ));
            }
        }
    }
    if merged {
        validate_merged_readiness(ready)?;
    }
    if ready.regex
        && let Some(ref text) = ready.text
    {
        let compiled = compile_log_pattern(text, ready.case_insensitive)
            .map_err(|e| e.replacen("log regex", "ready.text", 1))?;
        return Ok(Some(compiled));
    }
    Ok(None)
}

pub(crate) async fn observe_readiness(
    job: &JobRecord,
    ready: &ReadySpec,
    ready_pattern: Option<&Regex>,
    opts: &WaitOptions,
    cancel: CancellationToken,
) -> Map<String, Value> {
    if let Some(ref text) = ready.text {
        let spec = ReadyTextSpec {
            pattern: text.clone(),
            is_regex: ready.regex,
            case_insensitive: ready.case_insensitive,
            line_end: ready.line_end,
            stream: ready.stream.unwrap_or(StreamSelection::Both),
            abort_on_text: ready.abort_on_text.clone().unwrap_or_default(),
            abort_on_error: ready.abort_on_error,
        };
        let out = wait_for_text(job, &spec, ready_pattern, opts, cancel).await;
        return to_json_map(&out);
    }

    if let Some(port) = ready.port {
        let spec = ReadyPortSpec {
            port,
            abort_on_text: ready.abort_on_text.clone().unwrap_or_default(),
            abort_on_error: ready.abort_on_error,
            abort_stream: ready.stream.unwrap_or(StreamSelection::Both),
            case_insensitive: ready.case_insensitive,
        };
        let out = wait_for_port(job, &spec, opts, cancel).await;
        return to_json_map(&out);
    }

    if ready.abort_on_text.is_some() || ready.abort_on_error {
        let out = wait_for_abort(
            job,
            ready.abort_on_text.as_deref().unwrap_or(&[]),
            ready.abort_on_error,
            ready.stream.unwrap_or(StreamSelection::Both),
            ready.case_insensitive,
            opts,
            cancel,
        )
        .await;
        return to_json_map(&out);
    }

    Map::new()
}

pub(crate) async fn wait_for_new_output(
    job: &JobRecord,
    offset_bytes: Option<u64>,
    stderr_offset_bytes: Option<u64>,
    wait_ms: u64,
    cancel: &CancellationToken,
) -> &'static str {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut finished_rx = job.subscribe_finished();

    loop {
        if cancel.is_cancelled() {
            return "cancelled";
        }
        // Enable channel notifications BEFORE inspecting buffers so pushes arriving
        // concurrently with our check never cause a lost wakeup.
        let out_notified = job.handle.stdout().notified();
        let err_notified = job.handle.stderr().notified();
        tokio::pin!(out_notified);
        tokio::pin!(err_notified);
        out_notified.as_mut().enable();
        err_notified.as_mut().enable();

        let mut watched_count = 0usize;
        let mut watch_stdout = false;
        let mut watch_stderr = false;
        for (is_stdout, channel, cursor_opt) in [
            (true, job.handle.stdout(), offset_bytes),
            (false, job.handle.stderr(), stderr_offset_bytes),
        ] {
            let Some(cursor) = cursor_opt else {
                continue;
            };
            watched_count += 1;
            if channel.readable_bytes() > cursor
                && read_window(channel, Some(cursor), 8, false, false).next_offset > cursor
            {
                return "output";
            }
            // Once `log_truncated()` is set, `readable_bytes()` is permanently capped and
            // cannot advance past `cursor` even while `total_bytes()` keeps growing.
            if !channel.log_truncated() {
                if is_stdout {
                    watch_stdout = true;
                } else {
                    watch_stderr = true;
                }
            }
        }
        if !job.is_running() {
            return "exited";
        }
        if watched_count > 0 && !watch_stdout && !watch_stderr {
            return "log_truncated";
        }
        let now = Instant::now();
        if now >= deadline {
            return "timeout";
        }
        let remaining = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;

        tokio::select! {
            biased;
            () = cancel.cancelled() => return "cancelled",
            _ = finished_rx.wait_for(|&done| done) => {}
            () = &mut out_notified, if watch_stdout => {}
            () = &mut err_notified, if watch_stderr => {}
            () = tokio::time::sleep(Duration::from_millis(remaining.max(1))) => {}
        }
    }
}

pub(crate) async fn with_heartbeat<T, F>(
    fut: F,
    handle: &ProcessHandle,
    phase: &str,
    heartbeat: Option<&dyn Heartbeat>,
) -> T
where
    F: Future<Output = T>,
{
    let Some(hb) = heartbeat else {
        return fut.await;
    };
    tokio::pin!(fut);
    let mut interval = tokio::time::interval(Duration::from_millis(HEARTBEAT_MS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return res,
            _ = interval.tick() => {
                let detail = crate::exec::format_heartbeat_detail(handle);
                hb.beat(phase, Some(&detail));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{ProcessHandleArgs, Runtime};
    use crate::jobs::registry::{
        AuditTarget, JobMode, JobRegistration, JobRegistry, RegistryLimits,
    };
    use crate::output::StreamEncoding;
    use crate::win32::{SpawnSpec, spawn_process};
    use std::sync::Arc;

    #[tokio::test]
    async fn wait_for_new_output_returns_immediately_on_spill_cap_saturation_without_spinning() {
        let ping_exe = crate::env::system_tool(&["ping.exe"]);
        assert!(ping_exe.is_file(), "ping.exe must exist");

        let reg = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        let spawned = spawn_process(&SpawnSpec {
            executable: ping_exe,
            args: vec!["-n".into(), "30".into(), "127.0.0.1".into()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn sleeping ping process");
        // With `spill_dir: None`, exceeding `CHANNEL_MEMORY_CAP_BYTES` saturates `readable_bytes()`
        // and flips `log_truncated() == true` just like hitting the 64 MiB spill cap.
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Pwsh,
            cwd: std::env::temp_dir(),
            merge_stderr: false,
            stdout_encoding: StreamEncoding::Auto,
            stderr_encoding: StreamEncoding::Auto,
            strip_ansi: true,
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            stdin_bytes: None,
            temp_script: None,
            wsl: None,
        })
        .expect("wrap handle");
        let job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: None,
                runtime: Runtime::Pwsh,
                distro: None,
                command: "spill saturation test".into(),
                cwd: std::env::temp_dir().display().to_string(),
                handle,
                requested_timeout_ms: 15_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .expect("register job");

        // Saturate stdout so `log_truncated() == true` and `readable_bytes()` is frozen while
        // subsequent `push()` calls continue advancing `total_bytes()` and waking waiters.
        let fill = vec![b'A'; 4096];
        job.handle.stdout().saturate_without_spill_for_test(&fill);
        assert!(job.handle.stdout().log_truncated());
        let cap = job.handle.stdout().readable_bytes();
        assert_eq!(cap, fill.len() as u64);

        // Continuously write past the cap to reproduce the old busy-wakeup loop.
        let spam_job = Arc::clone(&job);
        let stop_spam = CancellationToken::new();
        let spam_cancel = stop_spam.clone();
        let spammer = tokio::spawn(async move {
            while !spam_cancel.is_cancelled() {
                spam_job.handle.stdout().push(b"noisy-bytes-past-cap\n");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        // 1. Watching ONLY the saturated stdout returns `"log_truncated"` immediately.
        let started = Instant::now();
        let reason =
            wait_for_new_output(&job, Some(cap), None, 5_000, &CancellationToken::new()).await;
        assert_eq!(reason, "log_truncated");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "saturated wait_for_output must not spin until timeout: {:?}",
            started.elapsed()
        );

        // 2. Watching saturated stdout + uncapped stderr wakes cleanly on stderr without spinning.
        let err_job = Arc::clone(&job);
        let err_writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            err_job.handle.stderr().push(b"stderr-progress\n");
        });
        let mixed =
            wait_for_new_output(&job, Some(cap), Some(0), 5_000, &CancellationToken::new()).await;
        assert_eq!(mixed, "output");

        let _ = err_writer.await;
        stop_spam.cancel();
        let _ = spammer.await;
        reg.kill_all_jobs().await;
    }
}
