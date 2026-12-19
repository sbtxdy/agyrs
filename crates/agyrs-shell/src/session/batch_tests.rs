use super::*;
use crate::output::StreamEncoding;
use crate::shared::limits::COMPACT_SCREEN_BYTES;
use crate::shared::preview::json_content_len;

#[test]
fn prepare_batch_validates_bounds_and_tags_item_index() {
    let empty = BatchRequest {
        commands: vec![],
        ..BatchRequest::default()
    };
    assert!(
        prepare_batch_items(&empty)
            .unwrap_err()
            .contains("commands")
    );

    let bad_conc = BatchRequest {
        commands: vec![BatchCommandItem {
            command: "echo ok".to_string(),
            ..BatchCommandItem::default()
        }],
        concurrency: Some(MAX_CONCURRENCY + 1),
        ..BatchRequest::default()
    };
    assert!(
        prepare_batch_items(&bad_conc)
            .unwrap_err()
            .contains("concurrency")
    );

    let bad_wait = BatchRequest {
        commands: vec![BatchCommandItem {
            command: "echo ok".to_string(),
            ..BatchCommandItem::default()
        }],
        foreground_wait_ms: Some(QUEUE_FLOOR_MS),
        ..BatchRequest::default()
    };
    assert!(
        prepare_batch_items(&bad_wait)
            .unwrap_err()
            .contains("foreground_wait_ms")
    );

    let bad_item = BatchRequest {
        commands: vec![
            BatchCommandItem {
                command: "echo 0".to_string(),
                ..BatchCommandItem::default()
            },
            BatchCommandItem {
                command: "   ".to_string(),
                ..BatchCommandItem::default()
            },
        ],
        ..BatchRequest::default()
    };
    let err = prepare_batch_items(&bad_item).unwrap_err();
    assert!(err.starts_with("commands[1]:"), "unexpected err: {err}");

    let shared = ExecOptions {
        encoding: Some(StreamEncoding::Utf16Le),
        ..ExecOptions::default()
    };
    let request = BatchRequest {
        commands: vec![
            BatchCommandItem {
                command: "echo ok".to_string(),
                ..BatchCommandItem::default()
            };
            2
        ],
        options: Some(shared.clone()),
        ..BatchRequest::default()
    };
    let items = prepare_batch_items(&request).unwrap();
    assert!(items.iter().all(|item| item.request.options == shared));
}

#[test]
fn batch_reservation_bounds_are_checked_before_dispatch() {
    for reserve in [0, 1, OUTPUT_CAP_BYTES, OUTPUT_CAP_BYTES + 1] {
        let req: BatchRequest = serde_json::from_value(json!({
            "commands": [{"command":"echo first"}, {"command":"echo second", "reserve_output_bytes":reserve}]
        })).unwrap();
        assert_eq!(req.commands[1].reserve_output_bytes, Some(reserve));
        if (1..=OUTPUT_CAP_BYTES).contains(&reserve) {
            assert!(prepare_batch_items(&req).is_ok());
        } else {
            let err = prepare_batch_items(&req).unwrap_err();
            assert!(
                err.starts_with("commands[1]: reserve_output_bytes"),
                "{err}"
            );
        }
    }
}

#[test]
fn item_options_override_fields_and_validate_the_combination_before_launch() {
    let make_request = |item_options| {
        serde_json::from_value::<BatchRequest>(serde_json::json!({
            "options": {"strip_ansi": true, "max_output_bytes": 400},
            "commands": [
                {"command": "echo first"},
                {"command": "echo second", "options": item_options}
            ]
        }))
        .unwrap()
    };
    let request = make_request(serde_json::json!({
        "max_output_bytes": 180, "strip_ansi": false, "filter_regex": "second"
    }));
    let items = prepare_batch_items(&request).unwrap();
    assert_eq!(items[0].request.options.max_output_bytes, Some(400));
    assert_eq!(items[1].request.options.max_output_bytes, Some(180));
    assert_eq!(items[1].request.options.strip_ansi, Some(false));
    assert!(items[1].filter.is_some());
    let mut invalid = make_request(serde_json::json!({"filter_regex": "second"}));
    invalid.options =
        Some(serde_json::from_value(serde_json::json!({"verify_compact": true})).unwrap());
    assert!(
        prepare_batch_items(&invalid)
            .unwrap_err()
            .contains("commands[1]")
    );
}

#[test]
fn failure_summary_preserves_the_error_before_followup_advice() {
    let row = summarize_failure(&json!({
        "stderr": "\x1b[31mfatal: detected dubious ownership in repository\x1b[0m\r\n\nTo trust this directory, run:\n  git config ...",
        "hint": "See the full log",
        "stderr_tail": "See followup text",
    }));
    assert_eq!(
        row["diagnostic"],
        "fatal: detected dubious ownership in repository"
    );
    let unclassified = summarize_failure(&json!({"stderr": "task output\nlast detail\n"}));
    assert_eq!(unclassified["diagnostic"], "last detail");
}
#[test]
fn maximal_failure_summaries_fit_inside_compact_screen_budgets() {
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;

    let long_name = "测试命令名称".repeat(20);
    let long_diag = format!(
        "\x1b[31merror line 1\n\x07{}\x1b[0m",
        "错误详情\"\\".repeat(30)
    );

    let summaries: Vec<Value> = (0..MAX_BATCH_COMMANDS)
        .map(|idx| {
            summarize_failure(&json!({
                "index": idx,
                "name": long_name,
                "exit_code": 1,
                "log_id": "log-0123456789abcdef01234567",
                "stderr": long_diag,
            }))
        })
        .collect();

    for row in &summaries {
        let name = row["name"].as_str().unwrap();
        let diag = row["diagnostic"].as_str().unwrap();
        assert!(json_content_len(name) <= FAILURE_NAME_JSON_BYTES);
        assert!(json_content_len(diag) <= FAILURE_DIAG_JSON_BYTES);
        assert!(diag.encode_utf16().count() <= FAILURE_DIAG_UTF16);
        assert!(!diag.contains('\x1b'));
        assert!(!diag.contains('\x07'));
    }

    let envelope_8 = json!({
        "ok": false,
        "total": 8,
        "succeeded": 0,
        "failed": 8,
        "handed_off": 0,
        "not_started": 0,
        "duration_ms": 123,
        "failure_summary": &summaries[..8],
    });
    let wire_bytes_8 = serde_json::to_string(&envelope_8).unwrap().len();
    assert!(
        wire_bytes_8 < COMPACT_SCREEN_BYTES,
        "8 failure summaries should fit inside 4 KiB screen (got {wire_bytes_8} bytes)"
    );

    let envelope_max = json!({
        "ok": false,
        "total": MAX_BATCH_COMMANDS,
        "succeeded": 0,
        "failed": MAX_BATCH_COMMANDS,
        "handed_off": 0,
        "not_started": 0,
        "duration_ms": 123,
        "failure_summary": summaries,
    });
    let wire_bytes_max = serde_json::to_string(&envelope_max).unwrap().len();
    assert!(
        wire_bytes_max < DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        "{MAX_BATCH_COMMANDS} failure summaries should fit inside {DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES}B plugin compact screen (got {wire_bytes_max} bytes)"
    );
}

#[test]
fn strip_passing_body_omits_read_hint_when_untruncated_and_keeps_when_truncated() {
    let short_pass = json!({
        "exit_code": 0,
        "audit_id": "aud-1",
        "stdout": "alpha-ok\n",
        "truncated": false,
        "spill_truncated": false,
        "log_id": "log-1",
        "read_hint": "log_read {\"log_id\":\"log-1\",\"stream\":\"stdout\",\"offset_bytes\":0,\"options\":{\"tail_bytes\":4096}}",
    });
    let stripped_short = strip_passing_body(
        BatchItemIdentity {
            index: 0,
            id: None,
            name: Some("pass-a"),
        },
        &short_pass,
    );
    assert_eq!(stripped_short["log_id"], json!("log-1"));
    assert!(stripped_short.get("read_hint").is_none());
    assert!(stripped_short.get("stdout").is_none());

    let trunc_pass = json!({
        "exit_code": 0,
        "audit_id": "aud-2",
        "stdout": "head...",
        "truncated": true,
        "spill_truncated": false,
        "log_id": "log-2",
        "read_hint": "log_read {\"log_id\":\"log-2\",\"stream\":\"stdout\",\"offset_bytes\":0,\"options\":{\"tail_bytes\":1536}}",
    });
    let stripped_trunc = strip_passing_body(
        BatchItemIdentity {
            index: 1,
            id: None,
            name: Some("pass-b"),
        },
        &trunc_pass,
    );
    assert_eq!(stripped_trunc["log_id"], json!("log-2"));
    assert_eq!(stripped_trunc["read_hint"], trunc_pass["read_hint"]);
}

#[test]
fn compact_batch_preserves_short_success_and_failure_before_large_successes() {
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::shared::present::compact_wire_len;

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let short = "branch-main\n";
    let diagnostic = "check failed: marker\n";
    let results = vec![
        json!({"exit_code": 0, "log_id": "log-short", "stdout": short}),
        json!({"exit_code": 0, "log_id": "log-a", "stdout": "a".repeat(15000)}),
        json!({"exit_code": 0, "log_id": "log-b", "stdout": "b".repeat(15000)}),
        json!({"exit_code": 1, "log_id": "log-fail", "stderr": diagnostic}),
    ];
    let outcome = BatchOutcome {
        ok: false,
        total: 4,
        succeeded: 3,
        failed: 1,
        handed_off: 0,
        not_started: 0,
        duration_ms: 0,
        handoff_summary: Vec::new(),
        not_started_summary: Vec::new(),
        failure_summary: Vec::new(),
        success_log_summary: Vec::new(),
        results,
    };
    for omit in [false, true] {
        let fitted = fit_batch_to_compact_screen(
            &mut outcome.clone(),
            &[],
            &reg,
            omit,
            BatchBudget::new(COMPACT_SCREEN_BYTES, COMPACT_SCREEN_BYTES, &[]),
            &[],
        );
        assert!(compact_wire_len(&fitted, false) <= COMPACT_SCREEN_BYTES);
        let items = &fitted["results"];
        assert_eq!(items[0]["stdout"].as_str(), (!omit).then_some(short));
        assert_eq!(items[1]["log_id"], "log-a");
        assert_eq!(items[2]["log_id"], "log-b");
        assert_eq!(items[3]["stderr"], diagnostic);
    }
}

#[tokio::test]
async fn exec_batch_fits_multiple_handoffs_within_compact_screen_budget() {
    use crate::env::detect_bash;
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::session::{ExecutionServiceConfig, FifoSemaphore, StaticWorkspaceProvider};
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;

    // 1. Direct fit check with empty `deferred_entries` (multiple handoffs + 0-output preflight failures).
    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let big_preview = "HANDOFF_PREVIEW_LINE_0123456789abcdef\n".repeat(220);
    let mut handoff_outcome = BatchOutcome {
        ok: false,
        total: 3,
        succeeded: 0,
        failed: 0,
        handed_off: 3,
        not_started: 0,
        duration_ms: 1200,
        handoff_summary: (0..3)
            .map(|i| BatchHandoffRow {
                index: i,
                job_id: format!("job-handoff-{i}"),
            })
            .collect(),
        not_started_summary: Vec::new(),
        failure_summary: Vec::new(),
        success_log_summary: Vec::new(),
        results: (0..3)
            .map(|i| {
                json!({
                    "index": i,
                    "name": format!("long-server-{i}"),
                    "exit_code": null,
                    "still_running": true,
                    "job_id": format!("job-handoff-{i}"),
                    "stdout": big_preview,
                    "stdout_bytes": big_preview.len(),
                    "hint": "Still running after foreground_wait_ms; inspect with log_read or wait with job_wait.",
                    "read_hint": format!("log_read {{\"job_id\":\"job-handoff-{i}\",\"options\":{{\"tail_bytes\":4096}}}}"),
                })
            })
            .collect(),
    };
    let fitted = fit_batch_to_compact_screen(
        &mut handoff_outcome,
        &[],
        &reg,
        false,
        BatchBudget::new(
            DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
            DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
            &[],
        ),
        &[],
    );
    let wire = serde_json::to_string(&fitted).expect("fitted batch must serialize to valid JSON");
    assert!(
        wire.len() <= DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        "multi-handoff batch exceeded {DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES}B budget: got {}B",
        wire.len()
    );
    let reparsed: Value =
        serde_json::from_str(&wire).expect("fitted batch wire must be valid JSON");
    assert_eq!(reparsed["handed_off"], 3);
    for i in 0..3 {
        assert_eq!(
            reparsed["results"][i]["job_id"],
            json!(format!("job-handoff-{i}"))
        );
    }

    // 2. End-to-end `ExecutionService::execute_batch` with 3 live handoffs producing large previews
    //    (zero `deferred_entries` because handoffs do not retain foreground logs).
    if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test(
            "batch_tests: Git Bash unavailable for execute_batch handoff test",
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("agyrs-batch-handoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        })),
        semaphore: Arc::new(FifoSemaphore::new(4)),
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        ..ExecutionServiceConfig::default()
    });
    let cmd = "head -c 7500 /dev/zero | tr '\\0' H; printf '\\n'; sleep 15";
    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: (0..3)
                    .map(|i| BatchCommandItem {
                        name: Some(format!("handoff-{i}")),
                        command: cmd.to_string(),
                        ..BatchCommandItem::default()
                    })
                    .collect(),
                shell: Some(Runtime::Bash),
                concurrency: Some(3),
                foreground_wait_ms: Some(1_200),
                timeout_ms: Some(15_000),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
        )
        .await
        .expect("execute_batch must succeed");
    let presented_e2e = crate::shared::present::present_value(
        batch.clone(),
        crate::shared::present::PresentOptions::compact_screen(false),
    );
    let e2e_wire = serde_json::to_string(&presented_e2e).expect("valid JSON");
    assert!(
        e2e_wire.len() <= DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        "end-to-end 3-handoff batch exceeded {DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES}B budget: got {}B",
        e2e_wire.len()
    );
    assert_eq!(batch["handed_off"], 3, "batch={batch}");
    for i in 0..3 {
        assert!(
            batch["results"][i]["job_id"].as_str().is_some(),
            "handoff item {i} must preserve job_id: {}",
            batch["results"][i]
        );
    }
    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_dag_spill_file_persists_through_downstream_handoff_and_cleans_up_on_exit() {
    use crate::env::detect_bash;
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::session::{ExecutionServiceConfig, FifoSemaphore, StaticWorkspaceProvider};

    if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test(
            "real_git_bash_dag_spill_file_persists_through_downstream_handoff_and_cleans_up_on_exit: Git Bash unavailable",
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("agyrs-dag-handoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path_file = dir.join("spill_file_path.txt");
    let marker_file = dir.join("downstream_len.txt");
    let path_posix = path_file.to_string_lossy().replace('\\', "/");
    let marker_posix = marker_file.to_string_lossy().replace('\\', "/");

    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        })),
        semaphore: Arc::new(FifoSemaphore::new(4)),
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        ..ExecutionServiceConfig::default()
    });

    let downstream_cmd = format!(
        "printf '%s' \"$FILE_gen\" > '{path_posix}'; sleep 6; len=$(wc -c < \"$FILE_gen\" | tr -d ' '); printf '%s' \"$len\" > '{marker_posix}'; printf 'LEN=%s\\n' \"$len\""
    );
    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("gen".to_string()),
                        command: "head -c 4500 /dev/zero | tr '\\0' D".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("reader".to_string()),
                        command: downstream_cmd,
                        after: Some(vec!["gen".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                shell: Some(Runtime::Bash),
                concurrency: Some(2),
                foreground_wait_ms: Some(4_000),
                timeout_ms: Some(30_000),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .expect("execute_batch must succeed");

    assert_eq!(batch["succeeded"], 1, "batch={batch}");
    assert_eq!(batch["handed_off"], 1, "batch={batch}");
    assert_eq!(batch["not_started"], 0, "batch={batch}");

    let job_id = batch["handoff_summary"][0]["job_id"]
        .as_str()
        .expect("handed off downstream job_id");
    let job = svc
        .jobs()
        .get_job(job_id)
        .expect("handed off downstream job must be registered");

    for _ in 0..100 {
        if path_file.exists() || !job.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let spill_path_raw = std::fs::read_to_string(&path_file)
        .expect("downstream handed-off job must record FILE_gen path");
    let spill_file = std::path::PathBuf::from(spill_path_raw.trim());
    let spill_dir = spill_file
        .parent()
        .expect("spill file must reside inside DagTempDir")
        .to_path_buf();
    assert!(
        spill_file.is_file(),
        "FILE_gen must remain alive after exec_batch returns while downstream job runs: {}",
        spill_file.display()
    );
    assert_eq!(
        std::fs::read(&spill_file)
            .expect("FILE_gen must stay readable after exec_batch returns")
            .len(),
        4_500
    );

    job.wait_finished().await;
    assert_eq!(job.state_snapshot().exit_code, Some(0));
    assert_eq!(
        std::fs::read_to_string(&marker_file)
            .expect("downstream must finish reading FILE_gen")
            .trim(),
        "4500"
    );
    assert!(
        !spill_dir.exists(),
        "DagTempDir must be cleaned up automatically after handed-off downstream job finishes: {}",
        spill_dir.display()
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn compact_batch_with_deferred_logs_preserves_medium_success_head_and_tail_previews() {
    use crate::env::system_tool;
    use crate::exec::{ProcessHandle, ProcessHandleArgs};
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::session::admission::AdmittedLaunch;
    use crate::session::foreground::ForegroundRunOpts;
    use crate::session::foreground_result::{CompletedResultContext, assemble_completed_result};
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    use crate::shared::present::compact_wire_len;
    use crate::shared::tools::ReachableExits;
    use crate::win32::{SpawnSpec, spawn_process};

    let dir = std::env::temp_dir().join(format!("agyrs-med-batch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let mut handles = Vec::with_capacity(3);
    let mut snaps = Vec::with_capacity(3);
    for i in 0..3 {
        let fname = format!("med_{i}.txt");
        let head_marker = format!("HEAD_MARKER_{i}:");
        let tail_marker = format!(":TAIL_MARKER_{i}\n");
        let filler_len = 3_500usize - head_marker.len() - tail_marker.len();
        let body = format!("{head_marker}{}{tail_marker}", "M".repeat(filler_len));
        std::fs::write(dir.join(&fname), body.as_bytes()).expect("write medium payload");

        let spawned = spawn_process(&SpawnSpec {
            executable: system_tool(&["cmd.exe"]),
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                "type".to_string(),
                fname,
            ],
            cwd: dir.clone(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn cmd type");
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Bash,
            cwd: dir.clone(),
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
        .expect("ProcessHandle::from_spawned");
        let snap = handle.wait_settled().await;
        assert_eq!(snap.exit_code, 0);
        handles.push(handle);
        snaps.push(snap);
    }

    let admitted = AdmittedLaunch {
        runtime: Runtime::Bash,
        native_target: None,
        executable: system_tool(&["cmd.exe"]),
        cwd: dir.clone(),
        cwd_display: dir.to_string_lossy().into_owned(),
        cwd_verified: true,
        env: Vec::new(),
        failure_hints: Default::default(),
        known_python_dir: None,
        warnings: Vec::new(),
        audit_id: "aud-med-batch".to_string(),
        requested_timeout_ms: 5_000,
        explicit_timeout: true,
        foreground_budget_ms: 5_000,
        call_start: Instant::now(),
        batch_deadline: None,
    };
    let req = ExecuteRequest::default();

    for budget in [DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES, COMPACT_SCREEN_BYTES] {
        let reg = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        let fg_opts = ForegroundRunOpts {
            compact_screen_budget: Some(budget),
            defer_screen_log: true,
            reachable_exits: ReachableExits::all_mcp(),
            ..ForegroundRunOpts::default()
        };

        let mut results = Vec::with_capacity(3);
        let mut deferred_entries = Vec::with_capacity(3);
        for i in 0..3 {
            let assembly = assemble_completed_result(
                &handles[i],
                &snaps[i],
                &CompletedResultContext {
                    admitted: &admitted,
                    req: &req,
                    fg_opts: &fg_opts,
                    queued_ms: 0,
                    registry: &reg,
                    shutdown_cancelled: false,
                    allow_screen_retention: true,
                    compactor: None,
                    verify_record: None,
                },
            );
            assert!(assembly.clean_success);
            let deferred = assembly
                .deferred_log
                .expect("medium passing output must produce DeferredScreenLog");
            let refit_ctx = deferred
                .refit_context()
                .expect("medium output below single-screen budget must remain refittable");
            assert!(!refit_ctx.was_fitted_for_screen);
            results.push(tag_result(
                BatchItemIdentity {
                    index: i,
                    id: None,
                    name: Some(&format!("med-{i}")),
                },
                assembly.payload,
            ));
            deferred_entries.push((i, deferred));
        }

        let mut outcome = BatchOutcome {
            ok: true,
            total: 3,
            succeeded: 3,
            failed: 0,
            handed_off: 0,
            not_started: 0,
            duration_ms: 10,
            handoff_summary: Vec::new(),
            not_started_summary: Vec::new(),
            failure_summary: Vec::new(),
            success_log_summary: Vec::new(),
            results,
        };
        let fitted = fit_batch_to_compact_screen(
            &mut outcome,
            &deferred_entries,
            &reg,
            false,
            BatchBudget::new(budget, budget, &[]),
            &[],
        );
        let wire_len = compact_wire_len(&fitted, false);
        assert!(
            wire_len <= budget,
            "fitted 3x3.5KB batch exceeded {budget} B budget: got {wire_len} B"
        );
        for i in 0..3 {
            let item = &fitted["results"][i];
            assert!(
                item.get("output_omitted").is_none(),
                "item {i} must keep refitted head+tail preview instead of output_omitted: {item}"
            );
            assert!(
                item["stdout"]
                    .as_str()
                    .is_some_and(|s| s.contains(&format!("HEAD_MARKER_{i}:"))),
                "item {i} lost head preview: {item}"
            );
            assert!(
                item["stdout_tail"]
                    .as_str()
                    .is_some_and(|s| s.contains(&format!(":TAIL_MARKER_{i}"))),
                "item {i} lost tail preview: {item}"
            );
            assert!(item["log_id"].as_str().is_some(), "item {i} lost log_id");
            assert_eq!(item["truncated"], json!(true));
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_item_refit_recomputes_stale_omitted_navigation() {
    use crate::env::system_tool;
    use crate::exec::{ProcessHandle, ProcessHandleArgs};
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::session::admission::AdmittedLaunch;
    use crate::session::foreground::ForegroundRunOpts;
    use crate::session::foreground_result::{CompletedResultContext, assemble_completed_result};
    use crate::shared::present::compact_wire_len;
    use crate::shared::tools::ReachableExits;
    use crate::win32::{SpawnSpec, spawn_process};

    let dir = std::env::temp_dir().join(format!("agyrs-single-refit-nav-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let mut diff_body = String::new();
    for file_idx in 0..10 {
        diff_body.push_str(&format!(
            "diff --git a/src/mod_{file_idx}.rs b/src/mod_{file_idx}.rs\r\n\
             --- a/src/mod_{file_idx}.rs\r\n\
             +++ b/src/mod_{file_idx}.rs\r\n\
             @@ -1,3 +1,6 @@\r\n"
        ));
        for line_idx in 0..14 {
            diff_body.push_str(&format!(
                "+pub fn file_{file_idx}_item_{line_idx}() -> usize {{ {line_idx} }}\r\n"
            ));
        }
    }
    let fname = "large.diff".to_string();
    std::fs::write(dir.join(&fname), &diff_body).expect("write diff fixture");

    let spawned = spawn_process(&SpawnSpec {
        executable: system_tool(&["cmd.exe"]),
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "type".to_string(),
            fname,
        ],
        cwd: dir.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn cmd type");
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: dir.clone(),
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
    .expect("ProcessHandle::from_spawned");
    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);

    let budget = COMPACT_SCREEN_BYTES;
    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let fg_opts = ForegroundRunOpts {
        compact_screen_budget: Some(budget),
        defer_screen_log: true,
        reachable_exits: ReachableExits::all_mcp(),
        ..ForegroundRunOpts::default()
    };
    let admitted = AdmittedLaunch {
        runtime: Runtime::Bash,
        native_target: None,
        executable: system_tool(&["cmd.exe"]),
        cwd: dir.clone(),
        cwd_display: dir.to_string_lossy().into_owned(),
        cwd_verified: true,
        env: Vec::new(),
        failure_hints: Default::default(),
        known_python_dir: None,
        warnings: Vec::new(),
        audit_id: "aud-single-refit-nav".to_string(),
        requested_timeout_ms: 5_000,
        explicit_timeout: true,
        foreground_budget_ms: 5_000,
        call_start: Instant::now(),
        batch_deadline: None,
    };
    let req = ExecuteRequest::default();
    let assembly = assemble_completed_result(
        &handle,
        &snap,
        &CompletedResultContext {
            admitted: &admitted,
            req: &req,
            fg_opts: &fg_opts,
            queued_ms: 0,
            registry: &reg,
            shutdown_cancelled: false,
            allow_screen_retention: true,
            compactor: None,
            verify_record: None,
        },
    );
    let deferred = assembly
        .deferred_log
        .expect("large output must produce DeferredScreenLog");
    assert!(
        deferred
            .refit_context()
            .is_some_and(|ctx| ctx.was_fitted_for_screen),
        "single item must start pre-fitted for screen"
    );
    let initial_omitted = assembly.payload["omitted"]
        .as_str()
        .expect("initial single item should attach omitted navigation")
        .to_string();
    let initial_head_len = assembly.payload["stdout"]
        .as_str()
        .unwrap_or_default()
        .len();

    let sibling = tag_result(
        BatchItemIdentity {
            index: 1,
            id: None,
            name: Some("sibling"),
        },
        json!({
            "exit_code": 0,
            "stdout": "S".repeat(1_200),
            "duration_ms": 2,
        }),
    );
    let mut outcome = BatchOutcome {
        ok: true,
        total: 2,
        succeeded: 2,
        failed: 0,
        handed_off: 0,
        not_started: 0,
        duration_ms: 12,
        handoff_summary: Vec::new(),
        not_started_summary: Vec::new(),
        failure_summary: Vec::new(),
        success_log_summary: Vec::new(),
        results: vec![
            tag_result(
                BatchItemIdentity {
                    index: 0,
                    id: None,
                    name: Some("diff"),
                },
                assembly.payload,
            ),
            sibling,
        ],
    };
    let deferred_entries = vec![(0, deferred)];
    let fitted = fit_batch_to_compact_screen(
        &mut outcome,
        &deferred_entries,
        &reg,
        false,
        BatchBudget::new(budget, budget, &[]),
        &[],
    );
    let wire_len = compact_wire_len(&fitted, false);
    assert!(
        wire_len <= budget,
        "single-item refit exceeded budget {budget}: got {wire_len}"
    );
    let item0 = &fitted["results"][0];
    let refitted_head = item0["stdout"].as_str().unwrap_or_default();
    assert!(
        refitted_head.len() < initial_head_len,
        "expected try_single_item_refit to shrink head preview"
    );
    let refitted_omitted = item0["omitted"]
        .as_str()
        .expect("refitted single item should recompute omitted navigation");
    assert_ne!(
        refitted_omitted, initial_omitted,
        "refitted omitted navigation must not keep stale pre-refit ranges"
    );
    // Any mod file whose header disappeared from the shrunk head/tail must now be indexed in
    // `omitted` (or omitted only after `navigation` switches to a `partial` budget summary).
    let refitted_tail = item0["stdout_tail"].as_str().unwrap_or_default();
    let mut newly_indexed = 0usize;
    for file_idx in 0..10 {
        let marker = format!("src/mod_{file_idx}.rs");
        if !refitted_head.contains(&marker) && !refitted_tail.contains(&marker) {
            if refitted_omitted.contains(&marker) {
                newly_indexed += 1;
            } else {
                assert!(
                    refitted_omitted.starts_with("partial "),
                    "newly omitted file {marker} missing from non-partial refitted navigation: {refitted_omitted}"
                );
            }
        }
    }
    assert!(
        newly_indexed >= 2,
        "expected refitted navigation to index omitted diff files: {refitted_omitted}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
