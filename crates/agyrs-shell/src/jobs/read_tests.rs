use super::*;
use crate::exec::Runtime;
use crate::jobs::registry::RetainedLogRegistration;
use crate::jobs::service::test_support::test_registry;
use crate::output::{ChannelConfig, OutputChannel, StreamEncoding};
use crate::shared::present::compact_wire_len;

pub(super) fn finished_log(
    audit_id: &str,
    stdout: OutputChannel,
    stderr: OutputChannel,
    exit_code: i32,
) -> RetainedLogRegistration {
    RetainedLogRegistration {
        audit_id: Some(audit_id.to_owned()),
        runtime: Runtime::Bash,
        cwd: r"C:\Work".to_owned(),
        merge_stderr: false,
        stdout,
        stderr,
        exit_code,
        failed: exit_code != 0,
        timed_out: false,
        killed_by: None,
    }
}

#[test]
fn job_wait_ready_defaults_to_output_only_with_an_offset() {
    let mut req = ReadJobRequest::default();
    assert!(req.effective_include_output());
    req.ready = Some(ReadySpec { port: Some(8080) });
    assert!(!req.effective_include_output());
    assert!(req.needs_diagnostic_tail(Some(&json!("exited"))));
    assert!(req.needs_diagnostic_tail(Some(&json!("timeout"))));
    assert!(!req.needs_diagnostic_tail(Some(&json!("listening"))));
    assert!(!req.needs_diagnostic_tail(Some(&json!("cancelled"))));
    req.offset_bytes = Some(0);
    assert!(req.effective_include_output());
    req.offset_bytes = None;
    req.stderr_offset_bytes = Some(0);
    assert!(req.effective_include_output());
    req.include_output = Some(false);
    assert!(!req.effective_include_output());
    assert!(!req.needs_diagnostic_tail(Some(&json!("timeout"))));
}

#[test]
fn prepare_read_enforces_merged_stream_cursor_and_mutex_validation() {
    let reg = test_registry();
    let merged_log = reg.register_log(RetainedLogRegistration {
        merge_stderr: true,
        ..finished_log(
            "a-merged",
            OutputChannel::new(StreamEncoding::Auto, true),
            OutputChannel::new(StreamEncoding::Auto, true),
            0,
        )
    });

    // Merged handle rejects stream: stderr and stderr_offset_bytes.
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(merged_log.log_id.clone()),
                stream: Some(StreamSelection::Stderr),
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(merged_log.log_id.clone()),
                stderr_offset_bytes: Some(0),
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    // Cursor pointing at unselected stream is rejected.
    assert!(
        prepare_read(
            &ReadJobRequest {
                job_id: Some("job-any".to_string()),
                stream: Some(StreamSelection::Stdout),
                stderr_offset_bytes: Some(0),
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    // wait_for_output cannot be combined with ready or tail_lines.
    assert!(
        prepare_read(
            &ReadJobRequest {
                job_id: Some("job-any".to_string()),
                wait_for_output: true,
                options: ReadOptions {
                    tail_lines: Some(10),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    // log_id rejects wait_ms / ready / wait_for_output.
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(merged_log.log_id.clone()),
                wait_ms: Some(100),
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    // tail_lines cannot combine with byte offsets.
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(merged_log.log_id.clone()),
                offset_bytes: Some(0),
                options: ReadOptions {
                    tail_lines: Some(5),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    // Invalid filter_regex fails upfront.
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(merged_log.log_id.clone()),
                options: ReadOptions {
                    filter_regex: Some("[unclosed".to_string()),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );
}

#[tokio::test]
async fn log_read_supports_filtering_clipped_line_hint_screen_budget_and_wrong_kind_hints() {
    let reg = test_registry();
    let ch = OutputChannel::with_config(ChannelConfig {
        encoding: StreamEncoding::Auto,
        strip_ansi: true,
        memory_cap: 16 * 1024,
        tail_capacity: 8 * 1024,
        spill_cap: 0,
        spill_dir: None,
        raw_tap: None,
    });
    let prefix = "ok header\n";
    let long_line = format!("ERR_HEAD_{}_ERR_TAIL\n", "x".repeat(500));
    ch.push(prefix.as_bytes());
    ch.push(long_line.as_bytes());
    ch.finish();

    let log = reg.register_log(finished_log(
        "aud-log",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        1,
    ));

    // Tail regex filter clips head of long matching line -> emits read_hint jumping to `prefix.len()`.
    let res = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                filter_regex: Some("ERR_HEAD".to_string()),
                tail_bytes: Some(80),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["log_id"], log.log_id);
    assert_eq!(res["match_count"]["stdout"], 1);
    let hint = res["read_hint"]
        .as_str()
        .expect("clipped line must attach read_hint");
    assert!(
        hint.contains(&format!("\"offset_bytes\":{}", prefix.len())),
        "unexpected hint: {hint}"
    );

    // Passing a log_id as job_id returns JOB_NOT_FOUND with wrong-kind guidance.
    let wrong = read_job(
        &ReadJobRequest {
            job_id: Some(log.log_id.clone()),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(wrong["error_code"], "JOB_NOT_FOUND");
    assert_eq!(wrong["status_known"], false);
    assert!(wrong["hint"].as_str().unwrap().contains("log_id"));

    // Screen budget overflow on raw read attaches shrunk `read_hint` starting at offset 0.
    let big_ch = OutputChannel::new(StreamEncoding::Auto, true);
    big_ch.push(&vec![b'Z'; 6_000]);
    big_ch.finish();
    let big_log = reg.register_log(finished_log(
        "aud-big",
        big_ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));
    let over = read_job(
        &ReadJobRequest {
            log_id: Some(big_log.log_id.clone()),
            compact: Some(true),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let rh = over["read_hint"]
        .as_str()
        .expect("oversized 4KiB read must attach read_hint");
    assert!(rh.contains("\"offset_bytes\":0"));
    assert!(!rh.contains("\"compact\":"));
}

#[tokio::test]
async fn interrupted_drain_preserves_bytes_and_reports_incomplete_capture() {
    let registry = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    stdout.push(b"retained prefix");
    stdout.finish_interrupted();
    stdout.finish();
    let log = registry.register_log(finished_log(
        "interrupted",
        stdout,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));
    let result = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            ..Default::default()
        },
        &registry,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(result["stdout"], "retained prefix");
    assert_eq!(result["stdout_log_truncated"], true);
    assert_eq!(result["complete"], false, "{result}");
    assert!(result["cursor"].is_null());

    // A smaller preview budget can suggest a retry at zero. The wire page already
    // contains every retained byte, even though the interrupted log is incomplete.
    let req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        offset_bytes: Some(0),
        stream: Some(StreamSelection::Stdout),
        options: ReadOptions {
            tail_bytes: Some(4096),
            ..Default::default()
        },
        ..Default::default()
    };
    let prepared = prepare_read(&req, &registry).unwrap();
    let mut body =
        read_target_body(&req, &prepared, CancellationToken::new(), None, false, None).await;
    let wire = Some(ShellWireBudget::new(4096, false, true));
    attach_job_read_hint(
        &prepared.target,
        &req,
        &prepared,
        &mut body,
        Some(128),
        wire,
    );
    assert!(body.payload["read_hint"].is_string());
    let page = wire_fit::finish_read(&req, &prepared, body, wire, true);
    assert_eq!(page["stdout"], "retained prefix");
    assert_eq!(page["complete"], false);
    assert!(page["cursor"].is_null());
    assert!(page.get("read_hint").is_none(), "{page}");
}

#[tokio::test]
async fn discard_hides_job_but_readers_finish_the_spilled_tail_before_cleanup() {
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::{spawn_test_handle, system_exe};
    use crate::jobs::{StopJobRequest, stop_job};
    use crate::shared::limits::CHANNEL_MEMORY_CAP_BYTES;

    let registry = test_registry();
    let name = format!("agyrs-read-{}", uuid::Uuid::new_v4());
    let spill_dir = std::env::temp_dir().join(&name);
    std::fs::create_dir(&spill_dir).unwrap();
    let source = spill_dir.join("input.txt");
    let prefix = "x".repeat(CHANNEL_MEMORY_CAP_BYTES + 4096);
    std::fs::write(&source, format!("{prefix}FINAL")).unwrap();
    let command = format!(r"type {name}\input.txt");
    let handle = spawn_test_handle(
        system_exe("cmd.exe"),
        vec!["/d".into(), "/c".into(), command.clone()],
        false,
        Some(spill_dir.clone()),
    );
    let job = registry
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Bash,
            command,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), job.wait_finished())
        .await
        .unwrap();
    let path = job
        .handle
        .stdout()
        .spill_path()
        .expect("large output spills");
    let request = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        offset_bytes: Some(prefix.len() as u64),
        ..Default::default()
    };
    let first = prepare_read(&request, &registry).unwrap();
    let second = prepare_read(&request, &registry).unwrap();
    let stopped = stop_job(
        &StopJobRequest {
            job_id: job.job_id.clone(),
            discard: true,
            ..Default::default()
        },
        &registry,
    )
    .await;
    assert_eq!(stopped["discarded"], true);
    assert!(registry.get_job(&job.job_id).is_none());
    drop(first);
    assert!(path.exists(), "in-flight reader still needs the spill");
    let tail = read_prepared_job(
        &request,
        &registry,
        second,
        CancellationToken::new(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(tail["stdout"], "FINAL", "{tail}");
    assert!(tail.get("spill_error").is_none(), "{tail}");
    assert!(!path.exists(), "last reader releases spill");
    std::fs::remove_file(source).unwrap();
    std::fs::remove_dir(spill_dir).unwrap();
}

#[tokio::test]
async fn missing_job_has_unknown_status_and_only_reachable_recovery_steps() {
    use crate::jobs::RegistryLimits;
    use crate::shared::tools::{ReachableExits, ToolFilter};

    for enabled in ["job_wait", "job_wait,job_list", "log_read"] {
        let filter = ToolFilter::parse(Some(enabled), None).unwrap();
        let registry = JobRegistry::with_limits(RegistryLimits {
            reachable_exits: ReachableExits::from_tool_filter(&filter),
            ..Default::default()
        });
        for id in ["job-expired", "log-wrong-kind"] {
            let req = ReadJobRequest {
                job_id: Some(id.into()),
                ..Default::default()
            };
            let result = read_job(&req, &registry, CancellationToken::new(), None, None)
                .await
                .unwrap();
            assert_eq!(result["status_known"], false, "{result}");
            assert_eq!(result["still_running"], false);
            assert!(result.get("exit_code").is_none());
            let hint = result["hint"].as_str().unwrap();
            let wrong_kind = id.starts_with("log-");
            assert_eq!(
                hint.contains("job_list"),
                !wrong_kind && filter.is_enabled("job_list")
            );
            assert_eq!(
                hint.contains("log_read"),
                wrong_kind && filter.is_enabled("log_read")
            );
        }
    }
}

fn parse_read_hint_json(hint: &str) -> Value {
    let raw = hint
        .strip_prefix("log_read ")
        .unwrap_or_else(|| panic!("read_hint must start with `log_read `, got: {hint}"));
    serde_json::from_str(raw).unwrap_or_else(|err| panic!("invalid read_hint JSON ({err}): {hint}"))
}

#[tokio::test]
async fn fitted_tail_lines_resume_at_the_clipped_stderr_line_start() {
    let reg = test_registry();
    let stderr = OutputChannel::new(StreamEncoding::Auto, true);
    let prefix = b"previous line\n";
    stderr.push(prefix);
    stderr.push(&[b'X'; 9_000]);
    stderr.finish();
    let log = reg.register_log(finished_log(
        "a-fitted-stderr",
        OutputChannel::new(StreamEncoding::Auto, true),
        stderr,
        0,
    ));
    let snapshot = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stderr),
            compact: Some(true),
            options: ReadOptions {
                tail_lines: Some(1),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let hint = parse_read_hint_json(snapshot["read_hint"].as_str().unwrap());
    assert_eq!(snapshot["cursor"]["arguments"], hint);
    assert_eq!(hint["stderr_offset_bytes"], prefix.len());
    assert_eq!(snapshot["remaining"], 9_000);
    assert_eq!(snapshot["complete"], false);
}

#[tokio::test]
async fn heterogeneous_ascii_then_dense_json_paging_shrinks_read_hint_and_reconstructs_losslessly()
{
    let reg = test_registry();
    let mut expected = String::new();
    // >4 KiB plain ASCII prefix so head-4KiB sampling estimates a generous page size.
    for i in 0..105 {
        expected.push_str(&format!("plain-ascii-prefix-line-{i:04}-0123456789abcd\n"));
    }
    // Dense quotes/backslashes JSON tail (~2x JSON wire expansion) overflows the initial page size.
    for i in 0..90 {
        expected.push_str(&format!(
            "{{\"i\":{i:03},\"p\":\"\\\\\\\"\\\\\\\"\\\\\\\"\\\\\\\"\\\\\\\"\\\\\\\"\\\\\\\"\\\\\\\"\"}}\n"
        ));
    }

    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(expected.as_bytes());
    ch.finish();
    let total_bytes = ch.total_bytes();

    let log = reg.register_log(finished_log(
        "aud-hetero",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    // Initial full read overflows 4 KiB and provides starting page size from head sampling.
    let initial = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            compact: Some(true),
            options: ReadOptions {
                tail_bytes: Some(16_384),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let init_hint = parse_read_hint_json(
        initial["read_hint"]
            .as_str()
            .expect("initial oversized read must attach read_hint"),
    );
    assert_eq!(init_hint["offset_bytes"].as_u64(), Some(0));
    let mut page_size = init_hint["options"]["tail_bytes"]
        .as_u64()
        .expect("initial read_hint must include tail_bytes") as usize;
    assert!(
        page_size >= 2_400,
        "head ASCII sampling should allow large initial page, got {page_size}"
    );

    let mut offset = 0u64;
    let mut reconstructed = String::new();
    let mut saw_shrunk_hint = false;
    let mut steps = 0usize;

    while offset < total_bytes {
        steps += 1;
        assert!(steps <= 64, "paging loop did not converge within 64 steps");

        let page = read_job(
            &ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(offset),
                compact: Some(true),
                options: ReadOptions {
                    tail_bytes: Some(page_size),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

        let wire_len = compact_wire_len(&page, false);
        if wire_len > COMPACT_SCREEN_BYTES {
            let hint_str = page["read_hint"]
                .as_str()
                .expect("oversized heterogeneous page MUST still emit a shrunk read_hint");
            let hint = parse_read_hint_json(hint_str);
            assert_eq!(hint["offset_bytes"].as_u64(), Some(offset));
            let shrunk = hint["options"]["tail_bytes"].as_u64().unwrap() as usize;
            assert!(
                shrunk < page_size && shrunk >= 64,
                "shrunk tail_bytes must strictly decrease: {shrunk} vs {page_size}"
            );
            saw_shrunk_hint = true;
            page_size = shrunk;

            // Re-reading at the exact same offset with the shrunk hint must fit within 4 KiB.
            let retry = read_job(
                &ReadJobRequest {
                    log_id: Some(log.log_id.clone()),
                    stream: Some(StreamSelection::Stdout),
                    offset_bytes: Some(offset),
                    compact: Some(true),
                    options: ReadOptions {
                        tail_bytes: Some(page_size),
                        ..ReadOptions::default()
                    },
                    ..ReadJobRequest::default()
                },
                &reg,
                CancellationToken::new(),
                None,
                Some(COMPACT_SCREEN_BYTES),
            )
            .await
            .unwrap();
            let retry_len = compact_wire_len(&retry, false);
            assert!(
                retry_len <= COMPACT_SCREEN_BYTES,
                "re-reading with shrunk page_size={page_size} must fit 4 KiB, got {retry_len}"
            );
            assert!(retry.get("read_hint").is_none());
            reconstructed.push_str(retry["stdout"].as_str().unwrap());
            let next = retry["next_offset"].as_u64().unwrap();
            assert!(next > offset, "next_offset must advance");
            offset = next;
        } else {
            assert!(page.get("read_hint").is_none());
            reconstructed.push_str(page["stdout"].as_str().unwrap());
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset, "next_offset must advance");
            offset = next;
        }
    }

    assert!(
        saw_shrunk_hint,
        "dense JSON tail must trigger at least one shrunk read_hint"
    );
    assert_eq!(reconstructed, expected);
}

#[tokio::test]
async fn utf16le_stream_read_hint_uses_reasonable_page_size_and_reconstructs_losslessly() {
    let reg = test_registry();
    let mut expected = String::new();
    // >4 KiB raw UTF-16LE ASCII head (guards against miscounting NUL bytes as 6x control escapes -> 812 B)
    for i in 0..100 {
        expected.push_str(&format!("utf16-ascii-entry-{i:04} status=ok\n"));
    }
    // Followed by mixed CJK + ASCII lines in UTF-16LE.
    for i in 0..80 {
        expected.push_str(&format!("中文日志条目-{i:03}：处理完成 status=ok\n"));
    }
    let raw_utf16: Vec<u8> = expected.encode_utf16().flat_map(u16::to_le_bytes).collect();

    let ch = OutputChannel::new(StreamEncoding::Utf16Le, true);
    ch.push(&raw_utf16);
    ch.finish();
    let total_bytes = ch.total_bytes();

    let log = reg.register_log(RetainedLogRegistration {
        runtime: Runtime::Pwsh,
        ..finished_log(
            "aud-utf16",
            ch,
            OutputChannel::new(StreamEncoding::Auto, true),
            0,
        )
    });

    let initial = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            compact: Some(true),
            options: ReadOptions {
                tail_bytes: Some(16_384),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let init_hint = parse_read_hint_json(
        initial["read_hint"]
            .as_str()
            .expect("oversized UTF-16LE read must emit read_hint"),
    );
    let mut page_size = init_hint["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert!(
        page_size >= 1_500,
        "UTF-16LE read_hint tail_bytes should be >= 1500 (not degraded to ~812), got {page_size}"
    );

    let mut offset = 0u64;
    let mut reconstructed = String::new();
    let mut steps = 0usize;
    while offset < total_bytes {
        steps += 1;
        assert!(steps <= 64, "UTF-16LE paging did not converge");

        let page = read_job(
            &ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(offset),
                compact: Some(true),
                options: ReadOptions {
                    tail_bytes: Some(page_size),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

        if let Some(hint_str) = page["read_hint"].as_str() {
            let hint = parse_read_hint_json(hint_str);
            let shrunk = hint["options"]["tail_bytes"].as_u64().unwrap() as usize;
            assert!(shrunk < page_size && shrunk >= 64);
            page_size = shrunk;
            continue;
        }
        assert!(
            compact_wire_len(&page, false) <= COMPACT_SCREEN_BYTES,
            "returned UTF-16LE page without read_hint must fit 4 KiB"
        );
        reconstructed.push_str(page["stdout"].as_str().unwrap());
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > offset, "next_offset must advance");
        offset = next;
    }

    assert_eq!(reconstructed, expected);
}

async fn gated_output_job(
    registry: &JobRegistry,
    first: &str,
) -> (Arc<crate::jobs::registry::JobRecord>, std::fs::File) {
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::{system_exe, wrap_test_handle};
    use crate::win32::{SpawnSpec, spawn_cmd_command};
    let cwd = std::env::temp_dir();
    let command = format!("echo {first}&set /p line=&echo FINAL&echo FINAL_ERR>&2");
    let mut spawned = spawn_cmd_command(
        &SpawnSpec {
            executable: system_exe("cmd.exe"),
            args: Vec::new(),
            cwd: cwd.clone(),
            env: Vec::new(),
            has_stdin: true,
            merge_stderr: false,
            use_job: true,
        },
        &command,
    )
    .unwrap();
    // Hold the child at set /p until selection is done, before rendering the response.
    let gate = spawned.stdin.take().unwrap();
    let handle = wrap_test_handle(spawned, false, None);
    let job = registry
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Bash,
            command,
            cwd: cwd.display().to_string(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();
    let cancel = CancellationToken::new();
    let last_byte = first.len() as u64 + 1;
    assert_eq!(
        wait_for_new_output(&job, Some(last_byte), None, 5_000, &cancel).await,
        "output"
    );
    (job, gate)
}

async fn release_output_job(job: &crate::jobs::registry::JobRecord, mut gate: std::fs::File) {
    use std::io::Write;
    use std::time::Duration;

    assert!(job.is_running());
    gate.write_all(b"go\r\n").unwrap();
    drop(gate);
    tokio::time::timeout(Duration::from_secs(5), job.wait_finished())
        .await
        .unwrap();
    assert_eq!(job.exit_code(), Some(0));
}

#[tokio::test]
async fn job_wait_resumes_buffered_output_only_on_streams_with_explicit_offsets() {
    let registry = test_registry();
    let (job, gate) = gated_output_job(&registry, "first").await;
    job.handle.stderr().push(b"prior error\n");
    for (stdout, stderr, expected_out, expected_err) in [
        (Some(1), None, "irst\r\n", ""),
        (None, Some(6), "", "error\n"),
    ] {
        let req = ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            wait_for_output: true,
            offset_bytes: stdout,
            stderr_offset_bytes: stderr,
            wait_ms: Some(100),
            ..Default::default()
        };
        let page = read_job(&req, &registry, CancellationToken::new(), None, None)
            .await
            .unwrap();
        assert_eq!(page["wait_reason"], "output", "{page}");
        assert_eq!(page["stdout"], expected_out, "{page}");
        assert_eq!(page["stderr"], expected_err, "{page}");
    }
    release_output_job(&job, gate).await;
}

#[tokio::test]
async fn compact_filter_keeps_empty_stderr_if_job_exits_before_fitting() {
    let registry = test_registry();
    let first = "progress".repeat(384);
    let (job, gate) = gated_output_job(&registry, &first).await;
    let req = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        compact: Some(true),
        options: ReadOptions {
            filter_regex: Some("progress|FINAL".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let prepared = prepare_read(&req, &registry).unwrap();
    let cancel = CancellationToken::new();
    let budget = Some(2048);
    let mut body = read_target_body(&req, &prepared, cancel.clone(), budget, false, None).await;
    assert!(compact_wire_len(&body.payload, true) > 2048);
    assert_eq!(body.payload["stderr_readable_bytes"], 0);
    release_output_job(&job, gate).await;

    attach_job_read_hint(&prepared.target, &req, &prepared, &mut body, budget, None);
    assert!(body.resume.page_bytes.is_some());
    let mut page = wire_fit::finish_read(&req, &prepared, body, None, true);
    assert_eq!(
        page["cursor"]["arguments"]["stderr_offset_bytes"], 0,
        "{page}"
    );
    let (mut stdout, mut stderr) = (String::new(), String::new());
    for _ in 0..16 {
        stdout.push_str(page["stdout"].as_str().unwrap_or(""));
        stderr.push_str(page["stderr"].as_str().unwrap_or(""));
        if page["complete"] == true {
            break;
        }
        let next = serde_json::from_value(page["cursor"]["arguments"].clone()).unwrap();
        page = read_job(&next, &registry, cancel.clone(), None, budget)
            .await
            .unwrap();
    }
    assert_eq!(page["complete"], true, "{page}");
    assert_eq!(stdout, format!("{first}\r\nFINAL\r\n"));
    assert_eq!(stderr, "FINAL_ERR\r\n");
}

#[tokio::test]
async fn raw_window_keeps_its_capture_state_while_a_drain_is_interrupted() {
    let registry = test_registry();
    let (job, gate) = gated_output_job(&registry, "first").await;
    let target = ReadTarget::Job(std::sync::Arc::clone(&job));
    let stdout = job.handle.stdout();
    stdout.push(&b"pending\r".repeat(4096));
    let opts = PayloadRenderOptions {
        stream: Some(StreamSelection::Stdout),
        offset_bytes: Some(0),
        tail_bytes: Some(64 * 1024),
        ..Default::default()
    };
    let barrier = std::sync::Barrier::new(2);
    let page = std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            for _ in 0..4096 {
                stdout.push(b"x");
            }
            stdout.finish_interrupted();
        });
        barrier.wait();
        build_target_payload(&target, &opts, None)
    });
    release_output_job(&job, gate).await;
    assert_eq!(page["next_offset"], page["stdout_bytes"]);
    if page["stdout_bytes"].as_u64().unwrap() < stdout.total_bytes() {
        assert_eq!(page["stdout_log_truncated"], false);
    }
}

#[tokio::test]
async fn single_stream_pages_keep_unselected_stats_until_the_next_read() {
    let registry = test_registry();
    let (job, gate) = gated_output_job(&registry, "first").await;
    let req = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        stream: Some(StreamSelection::Stdout),
        options: ReadOptions {
            filter_regex: Some("first".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let prepared = prepare_read(&req, &registry).unwrap();
    let target = &prepared.target;
    let (pages, snapshot) = select_pages_with_snapshot(
        target,
        &req,
        prepared.filter_pattern.as_ref(),
        (None, None),
        None,
        true,
        true,
    );
    let opts = PayloadRenderOptions {
        stream: req.stream,
        offset_bytes: Some(0),
        ..Default::default()
    };
    let forward = forward_log_pages(target, &opts, &ReadOptions::default()).unwrap();
    job.handle.stderr().push(b"late");
    job.handle.stderr().finish_interrupted();
    job.handle
        .stderr()
        .record_spill_read_error("late error".into());
    release_output_job(&job, gate).await;
    for selected in [pages.unwrap(), snapshot.unwrap().render(64), forward] {
        let page = build_target_payload(target, &opts, Some(&selected));
        assert_eq!(page["status"], "running");
        assert_eq!(page["stderr_bytes"], 0);
        assert_eq!(page["stderr_readable_bytes"], 0);
        assert_eq!(page["stderr_log_truncated"], false);
        assert_eq!(page["log_truncated"], false);
        assert!(!page.contains_key("spill_error"));
    }
    let live = build_target_payload(target, &opts, None);
    assert_eq!(live["stderr_bytes"], 4);
    assert_eq!(live["log_truncated"], true);
    assert_eq!(live["spill_error"]["stderr"], "late error");
}

#[tokio::test]
async fn filtered_snapshot_keeps_its_stats_when_a_later_drain_is_interrupted() {
    let registry = test_registry();
    let (job, gate) = gated_output_job(&registry, "first").await;
    let req = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        options: ReadOptions {
            filter_regex: Some("first".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let prepared = prepare_read(&req, &registry).unwrap();
    let cancel = CancellationToken::new();
    let body = read_target_body(&req, &prepared, cancel.clone(), Some(1024), false, None).await;
    assert_eq!(body.payload["stdout_log_truncated"], false);
    job.handle.stdout().finish_interrupted();
    release_output_job(&job, gate).await;

    let pages = body.pages_snapshot.unwrap().render(64);
    let retry = build_target_payload(&prepared.target, &body.render_opts, Some(&pages));
    assert_eq!(retry["stdout_log_truncated"], false);
    assert_eq!(retry["stderr_readable_bytes"], 0);
    assert_eq!(retry["status"], "running");
    let current = read_job(&req, &registry, cancel, None, None).await.unwrap();
    assert_eq!(current["stdout_log_truncated"], true);
    assert_eq!(current["status"], "exited");

    // Summary reads ignore old pages, including their lack of an error.
    job.handle
        .stdout()
        .record_spill_read_error("late spill error".into());
    let summary = PayloadRenderOptions {
        summary: true,
        ..body.render_opts
    };
    let live = build_target_payload(&prepared.target, &summary, Some(&pages));
    assert_eq!(live["status"], "exited");
    assert_eq!(live["stdout_log_truncated"], true);
    assert_eq!(live["spill_error"]["stdout"], "late spill error");
}

#[tokio::test]
async fn pages_selected_before_job_exit_keep_a_cursor_to_final_output() {
    let registry = test_registry();
    let (job, gate) = gated_output_job(&registry, "first").await;
    let cancel = CancellationToken::new();
    let filtered = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        options: ReadOptions {
            filter_regex: Some("^FINAL".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let wait = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        wait_for_output: true,
        offset_bytes: Some(0),
        stderr_offset_bytes: Some(0),
        ..Default::default()
    };
    let prepared = prepare_read(&filtered, &registry).unwrap();
    let (pages, snapshot) = select_pages_with_snapshot(
        &prepared.target,
        &filtered,
        prepared.filter_pattern.as_ref(),
        (None, None),
        None,
        true,
        true,
    );
    let opts = |req: &ReadJobRequest| PayloadRenderOptions {
        offset_bytes: req.offset_bytes,
        stderr_offset_bytes: req.stderr_offset_bytes,
        ..Default::default()
    };
    let forward = forward_log_pages(&prepared.target, &opts(&wait), &wait.options).unwrap();
    assert_eq!(forward.stdout.as_ref().unwrap().text, "first\r\n");
    release_output_job(&job, gate).await;

    for (case, req, page) in [
        ("filtered", &filtered, pages.unwrap()),
        ("compact", &filtered, snapshot.unwrap().render(512)),
        ("wait", &wait, forward),
    ] {
        let prepared = prepare_read(req, &registry).unwrap();
        let render_opts = opts(req);
        let body = ReadBody {
            payload: Value::Object(build_target_payload(
                &prepared.target,
                &render_opts,
                Some(&page),
            )),
            resume: ReadResume::from_pages(Some(&page)),
            render_opts,
            observation: Map::new(),
            pages_snapshot: None,
            page_tail_bytes: None,
            replay_page_bytes: None,
            raw_window_skipped: false,
        };
        let response = wire_fit::finish_read(req, &prepared, body, None, true);
        assert_eq!(response["complete"], false, "{case}: {response}");
        assert_eq!(response["status"], "running", "{case}: {response}");
        let next: ReadJobRequest =
            serde_json::from_value(response["cursor"]["arguments"].clone()).unwrap();
        let replay = read_job(&next, &registry, cancel.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(replay["stdout"], "FINAL\r\n", "{case}: {replay}");
        assert_eq!(replay["stderr"], "FINAL_ERR\r\n", "{case}: {replay}");
        assert_eq!(replay["complete"], true, "{case}: {replay}");
        assert_eq!(replay["status"], "exited", "{case}: {replay}");
    }
}

#[tokio::test]
async fn job_wait_for_output_wakes_incrementally_across_stdout_stderr_timeout_cancel_and_exit() {
    use crate::exec::{KillReason, ProcessHandle, ProcessHandleArgs};
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::system_exe;
    use crate::win32::{SpawnSpec, spawn_process};
    use std::time::{Duration, Instant};

    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    assert!(
        ps_exe.is_file(),
        "Windows PowerShell built-in must exist at {}",
        ps_exe.display()
    );

    let reg = test_registry();
    let script = r#"
[Console]::Out.Write("chunk-one`n"); [Console]::Out.Flush()
Start-Sleep -Milliseconds 150
[Console]::Error.Write("err-two`n"); [Console]::Error.Flush()
Start-Sleep -Milliseconds 150
[Console]::Out.Write("chunk-three`n"); [Console]::Out.Flush()
"#;
    let spawned = spawn_process(&SpawnSpec {
        executable: ps_exe.clone(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script.to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn streaming test job");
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
    })
    .unwrap();
    let job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("aud-wait-out".to_string()),
            runtime: Runtime::Pwsh,
            command: "incremental output test".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();

    let mut out_cursor = 0u64;
    let mut err_cursor = 0u64;
    let mut out_all = String::new();
    let mut err_all = String::new();
    let mut output_wakeups = 0usize;
    let mut saw_exited = false;

    for _ in 0..16 {
        let res = read_job(
            &ReadJobRequest {
                job_id: Some(job.job_id.clone()),
                offset_bytes: Some(out_cursor),
                stderr_offset_bytes: Some(err_cursor),
                wait_for_output: true,
                wait_ms: Some(8_000),
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();

        let reason = res["wait_reason"]
            .as_str()
            .expect("wait_for_output must populate wait_reason");
        if let Some(s) = res["stdout"].as_str() {
            out_all.push_str(s);
        }
        if let Some(s) = res["stderr"].as_str() {
            err_all.push_str(s);
        }
        let next_out = res["next_offset"].as_u64().unwrap_or(out_cursor);
        let next_err = res["next_stderr_offset"].as_u64().unwrap_or(err_cursor);
        assert!(next_out >= out_cursor && next_err >= err_cursor);
        out_cursor = next_out;
        err_cursor = next_err;

        match reason {
            "output" => output_wakeups += 1,
            "exited" => {
                saw_exited = true;
                break;
            }
            other => panic!("unexpected wait_reason during streaming job: {other}, payload={res}"),
        }
    }

    assert!(
        output_wakeups >= 2,
        "expected multiple incremental output wakeups, got {output_wakeups}"
    );
    assert!(
        saw_exited,
        "expected final exited wait_reason after stream closed"
    );
    assert!(
        out_all.contains("chunk-one\n") && out_all.contains("chunk-three\n"),
        "stdout={out_all:?}"
    );
    assert!(err_all.contains("err-two\n"), "stderr={err_all:?}");

    // Verify `timeout` and `cancelled` branches on a quiet running job.
    let quiet_spawned = spawn_process(&SpawnSpec {
        executable: system_exe("ping.exe"),
        args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    })
    .unwrap();
    let quiet_handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned: quiet_spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .unwrap();
    let quiet_job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("aud-wait-quiet".to_string()),
            runtime: Runtime::Bash,
            command: "ping 30".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: quiet_handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();

    // Deterministically wait for the initial ping banner + first reply (after which ping is
    // silent for ~1s), then verify a short wait_for_output times out cleanly.
    let wait_initial = tokio::time::Instant::now() + Duration::from_secs(3);
    while quiet_job.handle.stdout().readable_bytes() < 60
        && tokio::time::Instant::now() < wait_initial
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(quiet_job.handle.stdout().readable_bytes() > 0);
    let t0 = Instant::now();
    let timed = read_job(
        &ReadJobRequest {
            job_id: Some(quiet_job.job_id.clone()),
            wait_for_output: true,
            wait_ms: Some(120),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(timed["wait_reason"], "timeout", "payload={timed}");
    assert!(t0.elapsed() >= Duration::from_millis(80));
    let timeout_args = &timed["cursor"]["arguments"];
    assert_eq!(timeout_args["offset_bytes"], timed["next_offset"]);
    assert!(timed["next_offset"].as_u64().unwrap() > 0);
    assert!(timeout_args.get("stderr_offset_bytes").is_none());
    assert_eq!(timed["remaining"], 0);

    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let cancelled = read_job(
        &ReadJobRequest {
            job_id: Some(quiet_job.job_id.clone()),
            wait_for_output: true,
            wait_ms: Some(5_000),
            ..ReadJobRequest::default()
        },
        &reg,
        pre_cancel,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(cancelled["wait_reason"], "cancelled", "payload={cancelled}");

    let _ = quiet_job.handle.stop(KillReason::Kill, 0).await;
    reg.discard_job(&quiet_job.job_id);
}

#[tokio::test]
async fn default_snapshot_log_read_20kib_fits_4kib_in_place_with_read_hint() {
    let reg = test_registry();

    // 1. Single-stream 20 KiB stdout log: default snapshot fits <= 4096 B in place with tail + read_hint.
    let mut big_stdout = String::new();
    for i in 0..400 {
        big_stdout.push_str(&format!(
            "LINE-{i:04}: 0123456789abcdefghijklmnopqrstuvwxyzABC\n"
        ));
    }
    big_stdout.push_str("SNAPSHOT_TAIL_END_MARKER\n");
    assert!(big_stdout.len() > 20_000);

    let out_ch = OutputChannel::new(StreamEncoding::Auto, true);
    out_ch.push(big_stdout.as_bytes());
    out_ch.finish();
    let log_one = reg.register_log(finished_log(
        "a-20k-single",
        out_ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    let snap_one = read_job(
        &ReadJobRequest {
            log_id: Some(log_one.log_id.clone()),
            compact: Some(true),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let wire_strict = compact_wire_len(&snap_one, false);
    let wire_omitted = compact_wire_len(&snap_one, true);
    assert!(
        wire_strict <= COMPACT_SCREEN_BYTES && wire_omitted <= COMPACT_SCREEN_BYTES,
        "20 KiB default log_read must fit <= 4096 B (strict={wire_strict}, omitted={wire_omitted})"
    );
    let shown = snap_one["stdout"].as_str().unwrap();
    assert!(shown.ends_with("SNAPSHOT_TAIL_END_MARKER\n"));
    let off = snap_one["stdout_offset"].as_u64().unwrap();
    let next = snap_one["next_offset"].as_u64().unwrap();
    assert!(off > 0 && off < next);
    assert_eq!(next, big_stdout.len() as u64);
    assert_eq!(shown.as_bytes(), &big_stdout.as_bytes()[off as usize..]);
    let rh = snap_one["read_hint"]
        .as_str()
        .expect("fitted default snapshot must keep read_hint inside 4 KiB");
    assert!(rh.contains("\"offset_bytes\":0"), "rh={rh}");
    assert_eq!(snap_one["cursor"]["tool"], "log_read");
    assert_eq!(snap_one["cursor"]["arguments"]["offset_bytes"], 0);
    assert_eq!(snap_one["complete"], false);

    // 2. Dual-stream 20 KiB stdout + 20 KiB stderr log: both tails fit together within <= 4096 B.
    let mut big_stderr = String::new();
    for i in 0..400 {
        big_stderr.push_str(&format!(
            "ERRR-{i:04}: 0123456789abcdefghijklmnopqrstuvwxyzABC\n"
        ));
    }
    big_stderr.push_str("STDERR_TAIL_END_MARKER\n");

    let out_ch2 = OutputChannel::new(StreamEncoding::Auto, true);
    out_ch2.push(big_stdout.as_bytes());
    out_ch2.finish();
    let err_ch2 = OutputChannel::new(StreamEncoding::Auto, true);
    err_ch2.push(big_stderr.as_bytes());
    err_ch2.finish();
    let log_two = reg.register_log(finished_log("a-20k-dual", out_ch2, err_ch2, 1));

    let snap_two = read_job(
        &ReadJobRequest {
            log_id: Some(log_two.log_id.clone()),
            compact: Some(true),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let wire_two = compact_wire_len(&snap_two, false);
    assert!(
        wire_two <= COMPACT_SCREEN_BYTES,
        "dual-stream 20 KiB default log_read must fit <= 4096 B, got {wire_two}"
    );
    assert!(
        snap_two["stdout"]
            .as_str()
            .unwrap()
            .ends_with("SNAPSHOT_TAIL_END_MARKER\n")
    );
    assert!(
        snap_two["stderr"]
            .as_str()
            .unwrap()
            .ends_with("STDERR_TAIL_END_MARKER\n")
    );
    assert!(snap_two["read_hint"].as_str().is_some());
}

#[test]
fn prepare_read_requires_a_valid_port_and_rejects_concurrent_output_wait() {
    let registry = test_registry();
    let request = |port| ReadJobRequest {
        job_id: Some("job-any".into()),
        ready: Some(ReadySpec { port }),
        ..Default::default()
    };
    assert!(prepare_read(&request(None), &registry).is_err());
    assert!(prepare_read(&request(Some(0)), &registry).is_err());
    let mut req = request(Some(8080));
    assert!(prepare_read(&req, &registry).is_ok());
    req.wait_for_output = true;
    let err = prepare_read(&req, &registry).unwrap_err();
    assert!(err.contains("wait_for_output cannot be combined with ready"));
}

#[tokio::test]
async fn default_snapshot_log_read_fits_9kib_screen_budget_with_scaled_read_hint() {
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;

    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    let line = "2026-12-03 INFO compiling crate agyrs-shell step=ok\n";
    stdout.push(line.repeat(500).as_bytes());
    stdout.finish();
    let log = reg.register_log(finished_log(
        "a-16kib-snap",
        stdout,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    let budget = DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    let out = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(budget),
    )
    .await
    .unwrap();

    let wire_strict = compact_wire_len(&out, false);
    let wire_omitted = compact_wire_len(&out, true);
    assert!(
        wire_strict <= budget && wire_omitted <= budget,
        "25 KiB default log_read must fit <= {budget} B (strict={wire_strict}, omitted={wire_omitted})"
    );
    assert!(
        wire_strict > COMPACT_SCREEN_BYTES,
        "9 KiB snapshot should use the expanded budget beyond 4 KiB (got {wire_strict} B)"
    );
    let hint = out["read_hint"].as_str().expect("read_hint present");
    let json_part = hint.strip_prefix("log_read ").expect("log_read prefix");
    let parsed: Value = serde_json::from_str(json_part).expect("valid read_hint json");
    let suggested = parsed["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert!(
        suggested > COMPACT_SCREEN_BYTES && suggested <= budget - 1_024,
        "9 KiB read_hint tail_bytes should scale beyond 4 KiB, got {suggested}"
    );
}

#[test]
fn verify_compact_rejects_conflicting_read_options() {
    let reg = test_registry();
    let log = reg.register_log(finished_log(
        "a-vc-conflict",
        OutputChannel::new(StreamEncoding::Auto, true),
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    for bad in [
        ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                filter_regex: Some("ERR".to_string()),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            offset_bytes: Some(0),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            include_output: Some(false),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
    ] {
        let err = prepare_read(&bad, &reg).unwrap_err();
        assert!(err.contains("verify_compact"), "unexpected error: {err}");
    }
}

#[tokio::test]
async fn log_read_and_job_wait_apply_verify_compact_and_missing_compactor_warning() {
    use crate::output::{BuildOutputCompactor, CompactCommandInput};

    struct ReadTestCompactor;
    impl BuildOutputCompactor for ReadTestCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            let line = input
                .stderr
                .lines()
                .find(|l| l.contains("ERROR_ROOT"))
                .unwrap_or("OK");
            Some(format!("COMPACT(code={:?}): {line}", input.exit_code))
        }
    }

    let reg = test_registry();
    let out = OutputChannel::new(StreamEncoding::Auto, true);
    out.push("NOISE_STDOUT\n".repeat(120).as_bytes());
    out.finish();
    let err = OutputChannel::new(StreamEncoding::Auto, true);
    err.push(b"ERROR_ROOT: bad symbol in log_read\n");
    err.finish();
    let log = reg.register_log(finished_log("a-vc-log", out, err, 2));

    // 1. Explicit verify_compact on log_read produces verify_summary and drops raw previews.
    let compacted = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        Some(&ReadTestCompactor),
    )
    .await
    .unwrap();
    assert!(compact_wire_len(&compacted, false) <= COMPACT_SCREEN_BYTES);
    assert_eq!(
        compacted["verify_summary"].as_str(),
        Some("COMPACT(code=Some(2)): ERROR_ROOT: bad symbol in log_read")
    );
    assert!(compacted.get("stdout").is_none());
    assert!(compacted.get("stderr").is_none());
    let hint = compacted["read_hint"].as_str().expect("raw read_hint kept");
    assert!(hint.contains("\"offset_bytes\":0"), "hint={hint}");

    // 2. Missing compactor with explicit verify_compact warns and falls back to standard preview.
    let no_compactor = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        None,
    )
    .await
    .unwrap();
    assert!(no_compactor.get("verify_summary").is_none());
    assert!(no_compactor["warnings"].as_array().is_some_and(|w| {
        w.iter()
            .any(|v| v.as_str().unwrap_or("").contains("verify_compact"))
    }));

    // 3. Explicit verify_compact on job_wait applies once the job exits.
    {
        use crate::exec::{ProcessHandle, ProcessHandleArgs};
        use crate::jobs::registry::{JobMode, JobRegistration};
        use crate::jobs::service::test_support::system_exe;
        use crate::win32::{SpawnSpec, spawn_process};

        let cmd_exe = system_exe("cmd.exe");
        assert!(
            cmd_exe.is_file(),
            "Windows cmd.exe built-in must exist at {}",
            cmd_exe.display()
        );
        let spawned = spawn_process(&SpawnSpec {
            executable: cmd_exe,
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                "echo NOISE_JOB&echo ERROR_ROOT: job_wait>&2&exit 2".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn job_wait verify_compact test");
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
        })
        .unwrap();
        let job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("a-vc-job".to_string()),
                runtime: Runtime::Pwsh,
                command: "verify_compact job_wait".to_string(),
                cwd: std::env::temp_dir().display().to_string(),
                handle,
                requested_timeout_ms: 10_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let waited = read_job_with_compactor(
            &ReadJobRequest {
                job_id: Some(job.job_id.clone()),
                wait_ms: Some(5_000),
                compact: Some(true),
                options: ReadOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
            Some(&ReadTestCompactor),
        )
        .await
        .unwrap();
        assert_eq!(waited["still_running"], false);
        assert_eq!(waited["exit_code"], 2);
        assert_eq!(
            waited["verify_summary"].as_str(),
            Some("COMPACT(code=Some(2)): ERROR_ROOT: job_wait")
        );
        assert!(waited.get("stdout").is_none());
        assert!(waited.get("stderr").is_none());
        assert!(waited["read_hint"].as_str().is_some());

        // A handed-off job can inherit on_fail. Explicit requests and the raw
        // replay cursor must still select the caller's stream and representation.
        job.set_default_verify_compact(crate::exec::VerifyCompact::OnFail);
        for (overrides, field) in [
            (json!({}), "verify_summary"),
            (json!({"stderr_offset_bytes": 0}), "stderr"),
            (json!({"wait_for_output": true}), "wait_reason"),
            (json!({"options": {"context_lines": 0}}), "stderr"),
            (json!({"options": {"verify_compact": "off"}}), "stderr"),
            (json!({"options": {"digest": true}}), "digest"),
        ] {
            let mut req: ReadJobRequest = serde_json::from_value(overrides).unwrap();
            req.job_id = Some(job.job_id.clone());
            req.stream = Some(StreamSelection::Stderr);
            let result = read_job_with_compactor(
                &req,
                &reg,
                CancellationToken::new(),
                None,
                Some(COMPACT_SCREEN_BYTES),
                Some(&ReadTestCompactor),
            )
            .await
            .unwrap();
            assert!(result[field].is_string(), "{field}: {result}");
            assert_eq!(
                result.get("verify_summary").is_some(),
                field == "verify_summary"
            );
            if field == "stderr" {
                assert!(result[field].as_str().unwrap().contains("ERROR_ROOT"));
            } else if field == "wait_reason" {
                // With no explicit offset the wait starts at EOF, even for a failed job.
                assert_eq!(result[field], "exited");
                assert_eq!(
                    result["next_stderr_offset"],
                    result["stderr_readable_bytes"]
                );
            } else {
                let hint = parse_read_hint_json(result["read_hint"].as_str().unwrap());
                assert_eq!(hint["stream"], "stderr");
                assert_eq!(hint["stderr_offset_bytes"], 0);
                assert!(hint.get("offset_bytes").is_none());
            }
        }
        reg.kill_all_jobs().await;
    }
}

#[tokio::test]
async fn filter_regex_without_offsets_overflowing_screen_budget_preserves_earliest_matches() {
    let reg = test_registry();
    let mut text = String::from("ERR_TAG_0000: earliest root cause first match\n");
    for i in 1..200 {
        text.push_str(&format!(
            "ERR_TAG_{i:04}: cascading error 0123456789abcdef0123456789abcdef\n"
        ));
    }
    text.push_str("ERR_TAG_LATEST_TAIL_MARKER\n");

    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(text.as_bytes());
    ch.finish();
    let log = reg.register_log(finished_log(
        "a-filter-earliest",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        1,
    ));

    let out = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("ERR_TAG".to_string()),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();

    assert!(compact_wire_len(&out, false) <= COMPACT_SCREEN_BYTES);
    let shown = out["stdout"].as_str().unwrap();
    assert!(
        shown.contains("ERR_TAG_0000: earliest root cause first match"),
        "filter_regex overflow must keep earliest matches, got: {shown}"
    );
    assert!(
        !shown.contains("ERR_TAG_LATEST_TAIL_MARKER"),
        "filter_regex overflow must not flip to latest tail matches: {shown}"
    );
    assert!(out["match_count"]["stdout"].as_u64().unwrap() < 200);
    let next_off = out["next_offset"].as_u64().expect("next_offset present");
    assert!(next_off > 0 && next_off < text.len() as u64);
    let hint = parse_read_hint_json(out["read_hint"].as_str().unwrap());
    assert_eq!(hint["offset_bytes"].as_u64(), Some(next_off));
    assert_eq!(hint["options"]["filter_regex"].as_str(), Some("ERR_TAG"));
}

#[tokio::test]
async fn forward_filter_regex_read_hint_advances_without_looping_across_pages() {
    let reg = test_registry();
    let mut text = String::new();
    for i in 0..200 {
        text.push_str(&format!(
            "ERR_TAG_{i:04}: cascading error 0123456789abcdef0123456789abcdef\n"
        ));
    }
    text.push_str("ERR_TAG_LATEST_TAIL_MARKER\n");

    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(text.as_bytes());
    ch.finish();
    let log = reg.register_log(finished_log(
        "a-filter-forward-loop",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        1,
    ));

    let mut page = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("ERR_TAG".to_string()),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();

    let mut collected = String::new();
    let mut prev_offset = 0u64;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 20, "forward filter paging did not terminate");
        assert!(compact_wire_len(&page, false) <= COMPACT_SCREEN_BYTES);
        collected.push_str(page["stdout"].as_str().unwrap_or(""));
        let Some(hint_str) = page["read_hint"].as_str() else {
            break;
        };
        let hint = parse_read_hint_json(hint_str);
        let next_offset = hint["offset_bytes"].as_u64().expect("hint offset_bytes");
        assert_eq!(page["cursor"]["arguments"]["offset_bytes"], next_offset);
        assert_eq!(
            page["cursor"]["arguments"]["options"]["filter_regex"],
            "ERR_TAG"
        );
        assert!(
            next_offset > prev_offset,
            "read_hint must strictly advance past {prev_offset}, got {next_offset}: {hint}"
        );
        assert_eq!(hint["options"]["filter_regex"].as_str(), Some("ERR_TAG"));
        let tail_bytes = hint["options"]["tail_bytes"]
            .as_u64()
            .expect("hint tail_bytes") as usize;
        prev_offset = next_offset;
        page = read_job(
            &ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(next_offset),
                compact: Some(true),
                options: ReadOptions {
                    filter_regex: Some("ERR_TAG".to_string()),
                    tail_bytes: Some(tail_bytes),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    }

    assert!(pages >= 2, "expected multiple forward filter pages");
    assert_eq!(collected, text);
}

#[tokio::test]
async fn filtered_page_replays_the_requested_render_mode_at_line_boundaries() {
    // Isolate the host default from other tests running in parallel.
    const FLAG: &str = "AGYRS_SHELL_STRIP_ANSI";
    if std::env::var(FLAG).as_deref() != Ok("false") {
        let name = concat!(
            module_path!(),
            "::filtered_page_replays_the_requested_render_mode_at_line_boundaries"
        );
        let test = name.split_once("::").unwrap().1;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .env(FLAG, "false")
            .args(["--exact", test])
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{child:?}"
        );
        return;
    }
    assert!(!ReadOptions::default().effective_strip_ansi());
    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, false);
    stdout.push(b"ERR one\nERR stale\rERR two\n");
    stdout.finish();
    let log = reg.register_log(finished_log(
        "filtered-mode",
        stdout,
        OutputChannel::new(StreamEncoding::Auto, false),
        0,
    ));
    for strip in [true, false] {
        let req = ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                filter_regex: Some("^ERR".into()),
                max_matches: Some(1),
                strip_ansi: Some(strip),
                ..Default::default()
            },
            ..Default::default()
        };
        let first = read_job(&req, &reg, CancellationToken::new(), None, None)
            .await
            .unwrap();
        assert_eq!(first["stdout"], "ERR one\n");
        let hint = parse_read_hint_json(first["read_hint"].as_str().unwrap());
        for args in [&first["cursor"]["arguments"], &hint] {
            assert_eq!(args["offset_bytes"], b"ERR one\n".len());
            assert!(args["options"].get("visible_offset_bytes").is_none());
            assert_eq!(args["options"]["strip_ansi"], strip);
            let replay = serde_json::from_value(args.clone()).unwrap();
            let last = read_job(&replay, &reg, CancellationToken::new(), None, None)
                .await
                .unwrap();
            assert_eq!(
                last["stdout"],
                if strip {
                    "ERR two\n"
                } else {
                    "ERR stale\rERR two\n"
                }
            );
            assert_eq!(last["complete"], true);
        }
    }
}

#[tokio::test]
async fn filter_regex_max_matches_under_screen_budget_emits_next_offset_read_hint() {
    let reg = test_registry();
    let text = "noise-0\nMATCH_01\nnoise-1\nMATCH_02\nMATCH_03\nnoise-2\nMATCH_04\nMATCH_05\n";
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(text.as_bytes());
    ch.finish();
    let log = reg.register_log(finished_log(
        "a-max-matches-hint",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    let p1 = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("match_".to_string()),
                case_sensitive: Some(false),
                context_lines: Some(0),
                max_matches: Some(2),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    assert!(compact_wire_len(&p1, false) <= COMPACT_SCREEN_BYTES);
    assert_eq!(p1["stdout"], "MATCH_01\nMATCH_02\n");
    assert_eq!(p1["match_count"]["stdout"], 2);
    assert_eq!(p1["selection_truncated"]["stdout"], true);
    let next1 = p1["next_offset"].as_u64().unwrap();
    assert!(next1 > 0 && next1 < text.len() as u64);
    let hint1 = parse_read_hint_json(
        p1["read_hint"]
            .as_str()
            .expect("max_matches truncation under budget must emit read_hint"),
    );
    assert_eq!(hint1["offset_bytes"].as_u64(), Some(next1));
    assert_eq!(hint1["options"]["filter_regex"].as_str(), Some("match_"));
    assert_eq!(hint1["options"]["case_sensitive"].as_bool(), Some(false));
    assert_eq!(hint1["options"]["context_lines"].as_u64(), Some(0));
    assert_eq!(hint1["options"]["max_matches"].as_u64(), Some(2));

    let p2 = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            offset_bytes: Some(next1),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("match_".to_string()),
                case_sensitive: Some(false),
                context_lines: Some(0),
                max_matches: Some(2),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    assert_eq!(p2["stdout"], "MATCH_03\nMATCH_04\n");
    assert_eq!(p2["selection_truncated"]["stdout"], true);
    let next2 = p2["next_offset"].as_u64().unwrap();
    assert!(next2 > next1);
    let hint2 = parse_read_hint_json(p2["read_hint"].as_str().expect("page 2 read_hint"));
    assert_eq!(hint2["offset_bytes"].as_u64(), Some(next2));

    let p3 = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            offset_bytes: Some(next2),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("match_".to_string()),
                case_sensitive: Some(false),
                context_lines: Some(0),
                max_matches: Some(2),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    assert_eq!(p3["stdout"], "MATCH_05\n");
    assert!(p3.get("selection_truncated").is_none());
    assert!(p3.get("read_hint").is_none());
}

#[tokio::test]
async fn read_hint_excludes_exhausted_finished_stderr_during_stdout_paging() {
    let reg = test_registry();
    let out_ch = OutputChannel::new(StreamEncoding::Auto, true);
    out_ch.push(
        "stdout-paging-line-0123456789abcdef\n"
            .repeat(250)
            .as_bytes(),
    );
    out_ch.finish();
    let err_ch = OutputChannel::new(StreamEncoding::Auto, true);
    err_ch.push(b"tiny err\n");
    err_ch.finish();

    let log = reg.register_log(finished_log("a-eof-exclude", out_ch, err_ch, 0));

    let page = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            offset_bytes: Some(0),
            stderr_offset_bytes: Some(9),
            compact: Some(true),
            options: ReadOptions {
                tail_bytes: Some(6_000),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();

    let hint = parse_read_hint_json(
        page["read_hint"]
            .as_str()
            .expect("oversized stdout page must emit read_hint"),
    );
    assert_eq!(hint["stream"].as_str(), Some("stdout"));
    assert!(hint.get("stderr_offset_bytes").is_none());
    assert_eq!(hint["offset_bytes"].as_u64(), Some(0));
    assert!(hint["options"]["tail_bytes"].as_u64().unwrap() < 6_000);
}

#[tokio::test]
async fn verify_compact_on_running_job_skips_compaction_and_preserves_live_output() {
    use crate::exec::{ProcessHandle, ProcessHandleArgs};
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::system_exe;
    use crate::output::{BuildOutputCompactor, CompactCommandInput};
    use crate::win32::{SpawnSpec, spawn_process};

    struct RunningTestCompactor;
    impl BuildOutputCompactor for RunningTestCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            Some(format!("COMPACT(code={:?})", input.exit_code))
        }
    }

    let reg = test_registry();
    let ping_exe = system_exe("ping.exe");
    let cmd_exe = system_exe("cmd.exe");
    assert!(
        cmd_exe.is_file(),
        "Windows cmd.exe built-in must exist at {}",
        cmd_exe.display()
    );
    assert!(
        ping_exe.is_file(),
        "Windows ping.exe built-in must exist at {}",
        ping_exe.display()
    );
    let spawned = spawn_process(&SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "(for /L %i in (1,1,100) do @echo LIVE_LINE_%i_0123456789abcdef0123456789abcdef)&ping -n 6 127.0.0.1 >NUL".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn running verify_compact test");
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
    })
    .unwrap();
    let job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("a-vc-running".to_string()),
            runtime: Runtime::Pwsh,
            command: "running verify_compact".to_string(),
            cwd: std::env::temp_dir().display().to_string(),
            handle,
            requested_timeout_ms: 10_000,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while job.handle.stdout().total_bytes() <= COMPACT_SCREEN_BYTES as u64
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let resp = read_job_with_compactor(
        &ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            wait_ms: Some(100),
            compact: Some(true),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        Some(&RunningTestCompactor),
    )
    .await
    .unwrap();

    assert_eq!(resp["still_running"], true);
    assert!(
        resp.get("verify_summary").is_none(),
        "running job must not emit verify_summary: {resp}"
    );
    assert!(
        resp["stdout"].as_str().unwrap_or("").contains("LIVE_LINE_"),
        "running job must retain live stdout: {resp}"
    );
    assert!(
        resp["read_hint"].as_str().is_some(),
        "expected read_hint: {resp}"
    );
    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn forward_filter_regex_omits_completed_companion_stream_from_read_hint() {
    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    stdout.push(b"MATCH stdout_only_once\n");
    stdout.finish();
    let stderr = OutputChannel::new(StreamEncoding::Auto, true);
    let mut err_buf = String::new();
    for i in 0..160 {
        err_buf.push_str(&format!(
            "MATCH stderr_item_{i:03} padding_to_overflow_screen_budget_1234567890\n"
        ));
    }
    stderr.push(err_buf.as_bytes());
    stderr.finish();
    let log = reg.register_log(finished_log("a-fwd-companion", stdout, stderr, 1));

    let out = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                filter_regex: Some("MATCH".to_string()),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();

    let hint = out["read_hint"]
        .as_str()
        .expect("overflowing stderr must emit read_hint");
    assert!(
        hint.contains(r#""stream":"stderr""#),
        "completed stdout must not be re-queried at offset 0: {hint}"
    );
    assert!(
        !hint.contains(r#""offset_bytes":0"#),
        "completed stdout must not reset to offset 0: {hint}"
    );
    let next_err = out["next_stderr_offset"]
        .as_u64()
        .expect("stderr next offset");
    assert!(
        next_err > 0 && hint.contains(&format!(r#""stderr_offset_bytes":{next_err}"#)),
        "stderr continuation must advance to next_stderr_offset={next_err}: {hint}"
    );
}

#[tokio::test]
async fn paging_log_read_without_tail_bytes_defaults_within_screen_budget_for_single_and_dual_streams()
 {
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;

    let reg = test_registry();
    let out_line = "2026-12-05 INFO paging-stdout-row 0123456789abcdef\n";
    let err_line = "2026-12-05 WARN paging-stderr-row 0123456789abcdef\n";

    // 1. Single active stream (20 KiB stdout, empty stderr): first page fits with no read_hint.
    let single_out = OutputChannel::new(StreamEncoding::Auto, true);
    single_out.push(out_line.repeat(400).as_bytes());
    single_out.finish();
    let single_log = reg.register_log(finished_log(
        "a-page-default-single",
        single_out,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));
    let budget = DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    let p_single = read_job(
        &ReadJobRequest {
            log_id: Some(single_log.log_id.clone()),
            offset_bytes: Some(0),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(budget),
    )
    .await
    .unwrap();
    let single_wire = compact_wire_len(&p_single, false);
    assert!(
        single_wire <= budget,
        "single-stream default paging exceeded {budget} B: got {single_wire} B"
    );
    assert!(
        p_single.get("read_hint").is_none(),
        "fitted single-stream first page should not force a re-read hint: {p_single}"
    );
    assert!(p_single["next_offset"].as_u64().unwrap() > 4_096);

    // 2. Dual active streams (20 KiB stdout + 20 KiB stderr): split within the plugin budget.
    let dual_out = OutputChannel::new(StreamEncoding::Auto, true);
    dual_out.push(out_line.repeat(400).as_bytes());
    dual_out.finish();
    let dual_err = OutputChannel::new(StreamEncoding::Auto, true);
    dual_err.push(err_line.repeat(400).as_bytes());
    dual_err.finish();
    let dual_log = reg.register_log(finished_log("a-page-default-dual", dual_out, dual_err, 1));
    let p_dual = read_job(
        &ReadJobRequest {
            log_id: Some(dual_log.log_id.clone()),
            offset_bytes: Some(0),
            stderr_offset_bytes: Some(0),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(budget),
    )
    .await
    .unwrap();
    let dual_wire = compact_wire_len(&p_dual, false);
    assert!(
        dual_wire <= budget,
        "dual-stream default paging exceeded {budget} B: got {dual_wire} B"
    );
    assert!(p_dual.get("read_hint").is_none());
    assert!(!p_dual["stdout"].as_str().unwrap_or("").is_empty());
    assert!(!p_dual["stderr"].as_str().unwrap_or("").is_empty());
}

#[tokio::test]
async fn verify_compact_falls_back_to_raw_preview_when_compactor_returns_none() {
    use crate::output::{BuildOutputCompactor, CompactCommandInput};

    struct NoneCompactor;
    impl BuildOutputCompactor for NoneCompactor {
        fn compact(&self, _input: &CompactCommandInput<'_>) -> Option<String> {
            None
        }
    }

    let reg = test_registry();
    let out = OutputChannel::new(StreamEncoding::Auto, true);
    out.push(b"RAW_STDOUT_FALLBACK\n");
    out.finish();
    let err = OutputChannel::new(StreamEncoding::Auto, true);
    err.push(b"RAW_STDERR_FALLBACK\n");
    err.finish();
    let log = reg.register_log(finished_log("a-vc-none", out, err, 1));

    let res = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        Some(&NoneCompactor),
    )
    .await
    .unwrap();
    assert!(res.get("verify_summary").is_none());
    assert_eq!(res["stdout"].as_str(), Some("RAW_STDOUT_FALLBACK\n"));
    assert_eq!(res["stderr"].as_str(), Some("RAW_STDERR_FALLBACK\n"));

    // Paged verify_compact fallback preserves fitted page_tail_bytes so dual streams stay <= budget.
    let out_big = OutputChannel::new(StreamEncoding::Auto, true);
    out_big.push("MATCH_OUT_LINE_0123456789abcdef\n".repeat(400).as_bytes());
    out_big.finish();
    let err_big = OutputChannel::new(StreamEncoding::Auto, true);
    err_big.push("MATCH_ERR_LINE_0123456789abcdef\n".repeat(400).as_bytes());
    err_big.finish();
    let paged_log = reg.register_log(finished_log("a-vc-none-paged", out_big, err_big, 1));
    let budget = crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    let paged_res = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(paged_log.log_id.clone()),
            compact: Some(true),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(budget),
        Some(&NoneCompactor),
    )
    .await
    .unwrap();
    let paged_wire = compact_wire_len(&paged_res, false);
    assert!(
        paged_wire <= budget,
        "verify_compact fallback on oversized dual-stream log exceeded {budget}B: got {paged_wire}B"
    );
}

#[tokio::test]
async fn unfiltered_cr_overwrite_resumes_at_the_remaining_source_bytes() {
    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    stdout.push(b"old");
    stdout.push(b"\rERR\n");
    stdout.finish();
    let log = reg.register_log(finished_log(
        "cr-window",
        stdout,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));
    let mut req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        stream: Some(StreamSelection::Stdout),
        offset_bytes: Some(0),
        options: ReadOptions {
            tail_bytes: Some(3),
            strip_ansi: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let first = read_job(&req, &reg, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert_eq!(first["stdout"], "ERR");
    assert_eq!(first["stdout_offset"], 0);
    assert_eq!(first["next_offset"], 7);
    assert_eq!(first["remaining"], 1);
    let args = &first["cursor"]["arguments"];
    assert_eq!(args["offset_bytes"], 7);
    assert!(args["options"].get("visible_offset_bytes").is_none());
    let replay = serde_json::from_value(args.clone()).unwrap();
    let last = read_job(&replay, &reg, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert_eq!(last["stdout"], "\n");
    assert_eq!(last["next_offset"], 8);
    assert_eq!(last["complete"], true);

    req.options.strip_ansi = Some(false);
    let raw = read_job(&req, &reg, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert_eq!(raw["stdout"], "old");
    assert_eq!(raw["next_offset"], 3);
}

#[tokio::test]
async fn unfiltered_windows_replay_rendered_cells_and_independent_byte_offsets() {
    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    let stderr = OutputChannel::new(StreamEncoding::Auto, true);
    stdout.push(b"abcde\n");
    stderr.push("x\nA\x1b[8C界\nobsolete\x1b[1GERRx\x08!\x1b[K\n".as_bytes());
    stdout.finish();
    stderr.finish();
    let log = reg.register_log(finished_log("mixed-log-windows", stdout, stderr, 0));
    let mut req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        offset_bytes: Some(0),
        stderr_offset_bytes: Some(0),
        options: ReadOptions {
            tail_bytes: Some(3),
            strip_ansi: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut out = String::new();
    let mut err = String::new();
    for index in 0..20 {
        let page = read_job(&req, &reg, CancellationToken::new(), None, None)
            .await
            .unwrap();
        out.push_str(page["stdout"].as_str().unwrap_or_default());
        err.push_str(page["stderr"].as_str().unwrap());
        if page["complete"] == true {
            assert!(page["cursor"].is_null());
            assert_eq!(out, "abcde\n");
            assert_eq!(err, "x\nA        界\nERR!\n");
            return;
        }
        let args = &page["cursor"]["arguments"];
        if index == 0 {
            assert_eq!(out, "abc");
            assert_eq!(err, "x\nA");
            assert_eq!(args["offset_bytes"], 3);
            assert_eq!(args["stderr_offset_bytes"], 2);
            assert_eq!(args["options"]["stderr_visible_offset_bytes"], 1);
            assert_eq!(args["options"]["strip_ansi"], true);
        }
        req = serde_json::from_value(args.clone()).unwrap();
    }
    panic!("rendered log window failed to reach EOF");
}

#[tokio::test]
async fn fitted_filter_replays_both_rendered_cursors_until_each_stream_ends() {
    let reg = test_registry();
    let stdout = OutputChannel::new(StreamEncoding::Auto, true);
    let stderr = OutputChannel::new(StreamEncoding::Auto, true);
    let expected_out = format!("ERR {}OUT-END\n", "界🚀".repeat(1500));
    let expected_err = format!("ERR {}ERR-END\n", "诊断".repeat(850));
    stdout.push(format!("pending\r\x1b[2K{expected_out}").as_bytes());
    stderr.push(format!("noise\nold\r{expected_err}").as_bytes());
    stdout.finish();
    stderr.finish();
    let log = reg.register_log(finished_log("rendered-filter", stdout, stderr, 1));
    let mut req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        options: ReadOptions {
            filter_regex: Some("^ERR".into()),
            strip_ansi: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut out = String::new();
    let mut err = String::new();
    let mut saw_stdout_only = false;
    for index in 0..64 {
        let budget = (index == 0).then_some(COMPACT_SCREEN_BYTES);
        let page = read_job(&req, &reg, CancellationToken::new(), None, budget)
            .await
            .unwrap();
        out.push_str(page["stdout"].as_str().unwrap());
        err.push_str(page["stderr"].as_str().unwrap_or_default());
        if page["complete"] == true {
            assert!(page["cursor"].is_null());
            assert!(saw_stdout_only);
            assert_eq!(out, expected_out);
            assert_eq!(err, expected_err);
            return;
        }
        let args = &page["cursor"]["arguments"];
        let hint = parse_read_hint_json(page["read_hint"].as_str().unwrap());
        assert_eq!(args, &hint);
        assert_eq!(args["offset_bytes"], 0);
        assert_eq!(args["options"]["visible_offset_bytes"], out.len());
        if index == 0 {
            assert!(compact_wire_len(&page, false) <= COMPACT_SCREEN_BYTES);
            assert_eq!(args["stream"], "both");
        }
        if args["stream"] == "both" {
            assert_eq!(args["stderr_offset_bytes"], b"noise\n".len());
            assert_eq!(args["options"]["stderr_visible_offset_bytes"], err.len());
        } else {
            saw_stdout_only = true;
            assert_eq!(args["stream"], "stdout");
            assert!(args["options"].get("stderr_visible_offset_bytes").is_none());
        }
        req = serde_json::from_value(args.clone()).unwrap();
    }
    panic!("rendered cursors failed to reach EOF");
}

#[tokio::test]
async fn log_read_tail_lines_and_filter_regex_render_terminal_cursor_edits() {
    let reg = test_registry();
    let out = OutputChannel::new(StreamEncoding::Auto, true);
    out.push(
        concat!(
            "header noise\n",
            "Downloading 10%\rDownloading 100%\n",
            "typx\x08o fixed\n",
            "\x1b[33mOLD_STATUS trailing\x1b[1G\x1b[32mFINAL_STATUS\x1b[K\n",
            "stale\x1b[1\x1b[1Gclean\x1b[K\n",
            "normal crlf\n",
        )
        .as_bytes(),
    );
    out.finish();
    let log = reg.register_log(RetainedLogRegistration {
        merge_stderr: true,
        ..finished_log(
            "a-cursor-render",
            out,
            OutputChannel::new(StreamEncoding::Auto, true),
            0,
        )
    });

    // 1. `log_read(tail_lines)` renders `\r`, `\x08`, and horizontal CSI edits cleanly.
    let tailed = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                tail_lines: Some(5),
                strip_ansi: Some(true),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        tailed["stdout"].as_str(),
        Some("Downloading 100%\ntypo fixed\nFINAL_STATUS\nclean\nnormal crlf\n")
    );

    // 2. `log_read(filter_regex)` matches final visible text and renders clean output.
    let hit = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                filter_regex: Some("Downloading 100%|typo fixed|FINAL_STATUS|clean".to_string()),
                strip_ansi: Some(true),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(hit["match_count"]["stdout"].as_u64(), Some(4));
    assert_eq!(
        hit["stdout"].as_str(),
        Some("Downloading 100%\ntypo fixed\nFINAL_STATUS\nclean\n")
    );

    // 3. Overwritten text (`\r`, `\x08`, `\x1b[K`) must NOT produce false-positive regex hits.
    let miss = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                filter_regex: Some("10%|typx|OLD_STATUS|trailing|stale".to_string()),
                strip_ansi: Some(true),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(miss["match_count"]["stdout"].as_u64(), Some(0));
    assert_eq!(miss["stdout"].as_str(), Some(""));

    // 4. `strip_ansi: false` keeps lossless raw stream matching and output.
    let raw = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                filter_regex: Some("OLD_STATUS".to_string()),
                strip_ansi: Some(false),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(raw["match_count"]["stdout"].as_u64(), Some(1));
    assert!(raw["stdout"].as_str().unwrap().contains("OLD_STATUS"));
}

#[tokio::test]
async fn log_read_redecodes_retained_utf16le_and_gb18030_across_paging_tail_filter_and_verify_compact()
 {
    use crate::output::{BuildOutputCompactor, CompactCommandInput};

    struct EchoCompactor;
    impl BuildOutputCompactor for EchoCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            let mut out = String::new();
            if !input.stdout.is_empty() {
                out.push_str(input.stdout);
            }
            if !input.stderr.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(input.stderr);
            }
            Some(out)
        }
    }

    let reg = test_registry();

    // 1. UTF-16LE raw bytes captured under default `StreamEncoding::Auto`.
    let u16_text = "line0-header\nWARN: 中文提示\nERROR: boom_utf16\n";
    let mut u16_raw = vec![0xFF, 0xFE];
    for unit in u16_text.encode_utf16() {
        u16_raw.extend_from_slice(&unit.to_le_bytes());
    }
    let ch_u16 = OutputChannel::new(StreamEncoding::Auto, true);
    ch_u16.push(&u16_raw);
    ch_u16.finish();
    let u16_log = reg.register_log(RetainedLogRegistration {
        runtime: Runtime::Pwsh,
        ..finished_log(
            "a-redecode-u16",
            ch_u16,
            OutputChannel::new(StreamEncoding::Auto, true),
            1,
        )
    });

    // Auto recognizes the retained BOM and reports raw offsets including the signature.
    let auto_read = read_job(
        &ReadJobRequest {
            log_id: Some(u16_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("auto read");
    assert_eq!(auto_read["stdout"], u16_text);
    assert_eq!(auto_read["next_offset"], u16_raw.len() as u64);

    // Byte-offset paging with `encoding: "utf-16le"` decodes cleanly across pages.
    let mut assembled = String::new();
    let mut cursor = 0u64;
    loop {
        let page = read_job(
            &ReadJobRequest {
                log_id: Some(u16_log.log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(cursor),
                options: ReadOptions {
                    tail_bytes: Some(24),
                    encoding: Some(StreamEncoding::Utf16Le),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .expect("utf16 paged read");
        assembled.push_str(page["stdout"].as_str().unwrap_or(""));
        let next = page["next_offset"].as_u64().expect("next_offset");
        if next <= cursor || next >= u16_raw.len() as u64 {
            break;
        }
        cursor = next;
    }
    assert_eq!(assembled, u16_text);

    // `tail_bytes` without offset, `tail_lines`, `filter_regex`, and `verify_compact`.
    let u16_tail_bytes = read_job(
        &ReadJobRequest {
            log_id: Some(u16_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                tail_bytes: Some(36),
                encoding: Some(StreamEncoding::Utf16Le),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("utf16 tail_bytes");
    assert!(
        u16_tail_bytes["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("boom_utf16"),
        "tail_bytes={u16_tail_bytes}"
    );

    let u16_tail_lines = read_job(
        &ReadJobRequest {
            log_id: Some(u16_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                tail_lines: Some(1),
                encoding: Some(StreamEncoding::Utf16Le),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("utf16 tail_lines");
    assert_eq!(
        u16_tail_lines["stdout"].as_str(),
        Some("ERROR: boom_utf16\n")
    );

    let u16_filtered = read_job(
        &ReadJobRequest {
            log_id: Some(u16_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                filter_regex: Some("boom_utf16".to_string()),
                encoding: Some(StreamEncoding::Utf16Le),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("utf16 filter_regex");
    assert_eq!(u16_filtered["match_count"]["stdout"].as_u64(), Some(1));
    assert_eq!(u16_filtered["stdout"].as_str(), Some("ERROR: boom_utf16\n"));

    let compactor = EchoCompactor;
    let u16_vc = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(u16_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                encoding: Some(StreamEncoding::Utf16Le),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        Some(&compactor),
    )
    .await
    .expect("utf16 verify_compact");
    assert!(
        u16_vc["verify_summary"]
            .as_str()
            .unwrap_or("")
            .contains("ERROR: boom_utf16"),
        "verify_compact must decode UTF-16LE override: {u16_vc}"
    );
    assert!(
        u16_vc["read_hint"]
            .as_str()
            .unwrap_or("")
            .contains(r#""encoding":"utf-16le""#),
        "read_hint should preserve encoding: {u16_vc}"
    );

    // 2. GB18030 raw bytes captured under `StreamEncoding::Auto`.
    let gb_text = "第一行\n错误: 构建失败\n";
    let (gb_bytes, _, _) = encoding_rs::GB18030.encode(gb_text);
    let ch_gb = OutputChannel::new(StreamEncoding::Auto, true);
    ch_gb.push(&gb_bytes);
    ch_gb.finish();
    let gb_log = reg.register_log(RetainedLogRegistration {
        runtime: Runtime::Pwsh,
        ..finished_log(
            "a-redecode-gb",
            ch_gb,
            OutputChannel::new(StreamEncoding::Auto, true),
            1,
        )
    });

    let gb_paged = read_job(
        &ReadJobRequest {
            log_id: Some(gb_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            offset_bytes: Some(0),
            options: ReadOptions {
                encoding: Some(StreamEncoding::Gb18030),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("gb18030 paged");
    assert_eq!(gb_paged["stdout"].as_str(), Some(gb_text));

    let gb_filtered = read_job(
        &ReadJobRequest {
            log_id: Some(gb_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                filter_regex: Some("构建失败".to_string()),
                encoding: Some(StreamEncoding::Gb18030),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .expect("gb18030 filter");
    assert_eq!(gb_filtered["match_count"]["stdout"].as_u64(), Some(1));
    assert_eq!(gb_filtered["stdout"].as_str(), Some("错误: 构建失败\n"));

    let gb_vc = read_job_with_compactor(
        &ReadJobRequest {
            log_id: Some(gb_log.log_id.clone()),
            stream: Some(StreamSelection::Stdout),
            options: ReadOptions {
                verify_compact: Some(crate::exec::VerifyCompact::Always),
                encoding: Some(StreamEncoding::Gb18030),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
        Some(&compactor),
    )
    .await
    .expect("gb18030 verify_compact");
    assert!(
        gb_vc["verify_summary"]
            .as_str()
            .unwrap_or("")
            .contains("构建失败"),
        "verify_compact must decode GB18030 override: {gb_vc}"
    );
}

#[tokio::test]
async fn job_wait_incremental_cursors_and_ready_timeout_diagnostic_tail() {
    use crate::exec::{ProcessHandle, ProcessHandleArgs};
    use crate::jobs::registry::JobRegistration;
    use crate::jobs::service::test_support::system_exe;
    use crate::win32::{SpawnSpec, spawn_process};

    let ping_exe = system_exe("ping.exe");
    assert!(ping_exe.is_file(), "ping.exe must exist");

    let reg = test_registry();
    let spawned = spawn_process(&SpawnSpec {
        executable: ping_exe,
        args: vec!["-n".into(), "30".into(), "127.0.0.1".into()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn sleeping job");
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
    })
    .expect("wrap handle");
    let job = reg
        .register_job(JobRegistration {
            audit_id: Some("a-wait-cursors".to_string()),
            mode: crate::jobs::JobMode::Background,
            runtime: Runtime::Pwsh,
            command: "wait cursors and timeout tail".to_string(),
            cwd: std::env::temp_dir().display().to_string(),
            handle,
            requested_timeout_ms: 15_000,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("register job");

    // 1. Incremental `offset_bytes` & `stderr_offset_bytes` via `job_wait` return exact unread slices.
    job.handle.stdout().push(b"out-chunk-1\n");
    job.handle.stderr().push(b"err-chunk-1\n");
    let step1 = read_job(
        &ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            offset_bytes: Some(0),
            stderr_offset_bytes: Some(0),
            wait_ms: Some(30),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .expect("step1");
    assert!(
        step1["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("out-chunk-1\n"),
        "step1={step1}"
    );
    assert_eq!(step1["stderr"].as_str(), Some("err-chunk-1\n"));
    let next_out = step1["next_offset"].as_u64().expect("next_offset");
    let next_err = step1["next_stderr_offset"]
        .as_u64()
        .expect("next_stderr_offset");

    job.handle.stdout().push(b"out-chunk-2\n");
    job.handle.stderr().push(b"err-chunk-2\n");
    let step2 = read_job(
        &ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            offset_bytes: Some(next_out),
            stderr_offset_bytes: Some(next_err),
            wait_ms: Some(30),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .expect("step2");
    assert!(
        step2["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("out-chunk-2\n"),
        "step2={step2}"
    );
    assert!(
        !step2["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("out-chunk-1"),
        "incremental cursor must not re-read prior stdout: {step2}"
    );
    assert_eq!(step2["stderr"].as_str(), Some("err-chunk-2\n"));

    // Poll the waiter first so both omitted offsets are captured before either push.
    let wait = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        wait_for_output: true,
        wait_ms: Some(1_000),
        ..Default::default()
    };
    let new_stderr = "err-chunk-3\n".repeat(400);
    let (increment, ()) = tokio::join!(
        biased;
        read_job(&wait, &reg, CancellationToken::new(), None, Some(COMPACT_SCREEN_BYTES)),
        async {
            job.handle.stdout().push(b"out-chunk-3\n");
            job.handle.stderr().push(new_stderr.as_bytes());
        }
    );
    let increment = increment.unwrap();
    assert_eq!(increment["wait_reason"], "output");
    let new_stdout = increment["stdout"].as_str().unwrap();
    assert!(new_stdout.contains("out-chunk-3\n"));
    let first_err = increment["stderr"].as_str().unwrap();
    assert!(!first_err.is_empty() && first_err.len() < new_stderr.len());
    assert!(new_stderr.starts_with(first_err));
    let args = &increment["cursor"]["arguments"];
    assert_eq!(args["stream"], "both");
    assert_eq!(args["offset_bytes"], increment["next_offset"]);
    assert_eq!(args["stderr_offset_bytes"], increment["next_stderr_offset"]);
    assert_eq!(increment["remaining"], new_stderr.len() - first_err.len());

    let mut replay: ReadJobRequest = serde_json::from_value(args.clone()).unwrap();
    replay.options.tail_bytes = Some(new_stderr.len());
    let next = read_job(&replay, &reg, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert_eq!(next["stderr"], &new_stderr[first_err.len()..]);
    assert!(!next["stdout"].as_str().unwrap().contains("out-chunk-"));

    // 2. `ready` timeout attaches compact diagnostic tail by default...
    job.handle
        .stdout()
        .push(format!("{}\nREADY_TIMEOUT_DIAG_STDOUT\n", "noise\n".repeat(400)).as_bytes());
    job.handle.stderr().push(b"READY_TIMEOUT_DIAG_STDERR\n");
    let timed_default = read_job(
        &ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            wait_ms: Some(80),
            ready: Some(ReadySpec { port: Some(65530) }),
            include_output: None,
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .expect("ready timeout default");
    assert_eq!(timed_default["wait_reason"], "timeout");
    assert!(
        timed_default["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("READY_TIMEOUT_DIAG_STDOUT"),
        "ready timeout must attach stdout diagnostic tail by default: {timed_default}"
    );
    assert!(
        timed_default["stderr"]
            .as_str()
            .unwrap_or("")
            .contains("READY_TIMEOUT_DIAG_STDERR"),
        "ready timeout must attach stderr diagnostic tail by default: {timed_default}"
    );
    assert!(
        compact_wire_len(&timed_default, false) <= COMPACT_SCREEN_BYTES,
        "ready timeout diagnostic tail must fit within compact screen budget: {}B",
        compact_wire_len(&timed_default, false)
    );

    // 3. ...and explicit `include_output: false` suppresses diagnostic tail output.
    let timed_quiet = read_job(
        &ReadJobRequest {
            job_id: Some(job.job_id.clone()),
            wait_ms: Some(60),
            ready: Some(ReadySpec { port: Some(65530) }),
            include_output: Some(false),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .expect("ready timeout quiet");
    assert_eq!(timed_quiet["wait_reason"], "timeout");
    assert!(
        timed_quiet.get("stdout").is_none() && timed_quiet.get("stderr").is_none(),
        "include_output: false must omit diagnostic tail on ready timeout: {timed_quiet}"
    );

    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn log_read_digest_renders_json_skeleton_with_read_hint_and_rejects_conflicts() {
    let reg = test_registry();
    let mut rows = Vec::new();
    for i in 0..40 {
        rows.push(serde_json::json!({ "id": i, "name": format!("item-{i}"), "active": true }));
    }
    let raw = serde_json::to_string_pretty(&serde_json::json!({ "items": rows })).unwrap();
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(raw.as_bytes());
    ch.finish();
    let log = reg.register_log(finished_log(
        "aud-digest",
        ch,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));

    // Mutual-exclusion check
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                offset_bytes: Some(0),
                options: ReadOptions {
                    digest: Some(true),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );
    assert!(
        prepare_read(
            &ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                options: ReadOptions {
                    digest: Some(true),
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            &reg,
        )
        .is_err()
    );

    let res = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                digest: Some(true),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let digest = res["digest"].as_str().expect("must emit digest");
    assert!(digest.contains("[digest: json |"), "digest={digest}");
    assert!(digest.contains("40 items"), "digest={digest}");
    assert!(res.get("stdout").is_none());
    let rh = res["read_hint"].as_str().expect("must emit read_hint");
    assert!(rh.contains("\"offset_bytes\":0"), "rh={rh}");
    assert!(
        compact_wire_len(&res, false) <= COMPACT_SCREEN_BYTES,
        "digest log_read must fit compact screen budget"
    );
}

#[tokio::test]
async fn log_read_preserves_credential_shaped_source_text() {
    let reg = test_registry();
    let out = OutputChannel::new(StreamEncoding::Auto, true);
    let source = "let secret_key = config.key;\n";
    out.push(source.as_bytes());
    out.finish();
    let log = reg.register_log(finished_log(
        "source-log",
        out,
        OutputChannel::new(StreamEncoding::Auto, true),
        0,
    ));
    let res = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            ..ReadJobRequest::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["stdout"], source);
}
