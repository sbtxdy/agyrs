use super::*;
use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
use crate::mcp::{McpHandler, McpSession, McpSessionConfig, RequestContext, create_peer};
use crate::session::ExecutionServiceConfig;
use crate::shared::limits::{COMPACT_SCREEN_BYTES, MAX_STDIN_BYTES};
use crate::shared::present::compact_wire_len;
use crate::shared::tools::ToolFilter;

fn execution_config() -> ExecutionServiceConfig {
    ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..Default::default()
        })),
        audit_target: AuditTarget::Disabled,
        ..Default::default()
    }
}

#[test]
fn native_batch_merges_defaults_and_infers_inputs_without_expanding_argv() {
    let argv = [
        "",
        "two words",
        "$OUT_a",
        "os.environ['FILE_b']",
        "OUT_c_suffix",
    ];
    let req: BatchRequest = serde_json::from_value(json!({
        "cwd": "D:/work", "timeout_ms": 5000,
        "options": {"strip_ansi": true, "max_output_bytes": 400},
        "commands": [
            {"id":"a", "shell":"pwsh", "command":"echo a", "program":null, "args":null},
            {"id":"b", "command":null, "program":"tool", "args":[], "raw_file":true},
            {"id":"c", "command":"echo c"},
            {"program":"reader.exe", "args":argv, "after":["a","c"], "after_any":["b"],
             "stdin":"payload", "options":{"max_output_bytes":180, "filter_regex":"words"}},
            {"program":"reader.exe", "args":["OUT_c"], "after":["c"], "inputs":[]},
            {"program":"reader.exe", "args":[], "stdin":"OUT_a", "after":["a"]}
        ]
    }))
    .unwrap();
    let wire = json!(req);
    assert!(wire["commands"][1].get("command").is_none());
    let items = prepare_batch_items(&serde_json::from_value(wire).unwrap()).unwrap();
    assert_eq!(items[0].request.shell, Runtime::Pwsh);
    assert_eq!(items[1].request.native_args, Some(Vec::new()));
    assert_eq!(items[2].request.shell, Runtime::Bash);
    assert!(!items[2].capture_stdout);
    assert_eq!(items[3].inputs, [0, 1]);
    assert!(items[4].inputs.is_empty());
    assert_eq!(items[5].inputs, [0]);
    let native = &items[3].request;
    assert_eq!(native.shell, Runtime::Native);
    assert_eq!(native.command, "reader.exe");
    assert_eq!(json!(native.native_args), json!(argv));
    assert_eq!(native.stdin.as_deref(), Some("payload"));
    assert_eq!(native.cwd.as_deref(), Some("D:/work"));
    assert_eq!(native.timeout_ms, Some(5000));
    assert_eq!(native.options.max_output_bytes, Some(180));
    assert_eq!(native.options.strip_ansi, Some(true));
    assert!(items[3].filter.is_some());
    assert!(!native.one_shot && !native.run_in_background && !native.login);
}

#[test]
fn native_batch_validates_each_target_and_merged_limits_before_dispatch() {
    for invalid in [
        json!({}),
        json!({"program":"git"}),
        json!({"args":[]}),
        json!({"command":"git", "args":[]}),
        json!({"command":"git", "program":"git", "args":[]}),
        json!({"program":" ", "args":[]}),
        json!({"program":"a\0b", "args":[]}),
        json!({"program":"git", "args":["a\0b"]}),
        json!({"program":"git", "args":[], "shell":"bash"}),
        json!({"program":"git", "args":[], "login":false}),
        json!({"program":"git", "args":["💡".repeat(crate::win32::MAX_WIN32_CMDLINE_UTF16 / 2)]}),
        json!({"program":"git", "args":[], "stdin":"x".repeat(MAX_STDIN_BYTES + 1)}),
    ] {
        let req = serde_json::from_value(json!({
            "commands": [{"command":"echo first"}, invalid]
        }))
        .unwrap();
        let error = prepare_batch_items(&req).unwrap_err();
        assert!(error.starts_with("commands[1]:"), "{error}");
    }
    for mut request in [
        json!({"shell":"pwsh"}),
        json!({"login":false}),
        json!({"options":{"verify_compact":"always"}}),
    ] {
        request["commands"] = json!([{"program":"git", "args":[], "options":{"filter_regex":"x"}}]);
        let req = serde_json::from_value(request).unwrap();
        let error = prepare_batch_items(&req).unwrap_err();
        assert!(error.starts_with("commands[0]:"), "{error}");
    }
}

#[test]
fn native_batch_accounts_for_win32_quoting_before_dispatch() {
    let program = r"C:\Program Files\tools\reader.exe";
    let limit = crate::win32::MAX_WIN32_CMDLINE_UTF16;
    let request = |arg: String| -> BatchRequest {
        serde_json::from_value(json!({"commands": [
            {"command": "echo first"},
            {"program": program, "args": ["", "💡", arg]}
        ]}))
        .unwrap()
    };
    // Quoted program, empty argument, surrogate pair, three spaces, then a
    // quoted argument whose trailing backslash is doubled before the last quote.
    let fixed = format!(r#""{program}" "" 💡 "\\""#).encode_utf16().count();
    let at_limit = format!("{}\\", " ".repeat(limit - fixed));
    assert!(prepare_batch_items(&request(at_limit.clone())).is_ok());
    for arg in [format!("x{at_limit}"), "\"".repeat(16_384)] {
        let error = prepare_batch_items(&request(arg)).unwrap_err();
        assert!(
            error.starts_with("commands[1]:") && error.contains("command-line limit"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn native_batch_mcp_schema_and_synchronous_admission_agree() {
    let (peer, _driver) = create_peer();
    let session = McpSession::with_config(
        peer.clone(),
        McpSessionConfig {
            tool_filter: ToolFilter::parse(Some("exec_batch"), None).unwrap(),
            execution_config: Some(execution_config()),
            ..Default::default()
        },
    );
    let defs = session.list_tools();
    let props = &defs[0]["inputSchema"]["properties"];
    let item = &props["commands"]["items"];
    assert!(item.get("required").is_none());
    assert_eq!(item["additionalProperties"], false);
    assert_eq!(item["properties"]["command"]["minLength"], 1);
    assert_eq!(item["properties"]["program"]["minLength"], 1);
    assert_eq!(item["properties"]["args"]["type"], "array");
    assert_eq!(item["properties"]["args"]["items"]["type"], "string");
    assert_eq!(item["properties"]["timeout_ms"]["maximum"], FOREGROUND_MS);
    assert!(props.get("foreground_wait_ms").is_none());
    let call = |arguments| {
        session.call_tool(
            "exec_batch".into(),
            arguments,
            RequestContext {
                peer: peer.clone(),
                cancel: CancellationToken::new(),
                progress_token: None,
                modern_2026: true,
                entered_at: Instant::now(),
                turn: None,
            },
        )
    };
    for invalid in [
        json!({"command":"", "program":"git", "args":[]}),
        json!({"program":"git", "args":[1]}),
        json!({"program":"git", "args":[], "unknown":true}),
        json!({"command":"git", "shell":"native"}),
        json!({"command":"git", "mutex":""}),
        json!({"command":"git", "mutex":"1bad"}),
        json!({"command":"git", "mutex":"bad-tag"}),
        json!({"command":"git", "mutex":"x".repeat(33)}),
        json!({"program":"git", "args":[], "timeout_ms":FOREGROUND_MS + 1}),
    ] {
        let reply = call(json!({
            "cwd": std::env::temp_dir(), "commands": [{"command":"echo first"}, invalid]
        }))
        .await;
        assert_eq!(reply["isError"], true, "{reply}");
        let error = reply["content"][0]["text"].as_str().unwrap();
        assert!(
            error.contains("-32602") && error.contains("commands[1]:"),
            "{error}"
        );
    }
    let missing = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let reply = call(json!({
        "cwd":std::env::temp_dir(), "concurrency":1, "fail_fast":true,
        "commands":[
            {"id":"blocked", "program":missing.join("git.exe"), "args":["push", "argv-marker"]},
            {"program":missing.join("skipped.exe"), "args":[]},
            {"command":"echo skipped", "after":["blocked"]},
            {"program":missing.join("cleanup.exe"), "args":[], "finally":true}
        ]
    }))
    .await;
    session.close().await;
    let out: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        out["results"][0]["error_code"], "HOST_APPROVAL_REQUIRED",
        "{out}"
    );
    assert!(out["results"][0]["audit_id"].is_string());
    assert!(!out.to_string().contains("argv-marker"));
    assert_eq!(out["results"][1]["error_code"], "BATCH_FAIL_FAST");
    assert_eq!(out["results"][2]["error_code"], "BATCH_DEP_FAILED");
    assert_eq!(out["results"][3]["error_code"], "PROGRAM_NOT_FOUND");
}

#[tokio::test]
async fn native_batch_cmd_rejects_unrepresentable_argv_without_shell_fallback() {
    let cwd = std::env::temp_dir();
    let program = cwd.join(format!("agyrs-argv-{}.cmd", uuid::Uuid::new_v4()));
    std::fs::write(&program, b"@echo %1\r\n@exit /b 0\r\n").unwrap();
    let req = serde_json::from_value(json!({
        "cwd": cwd,
        "commands": [
            {"program": program, "args": ["two words"]},
            {"program": program, "args": ["embedded\"quote"]},
            {"program": program, "args": ["line\nbreak"]},
            {"program": program, "args": ["\"".repeat(16_384)]}
        ]
    }))
    .unwrap();
    let svc = ExecutionService::with_config(execution_config());
    let out = svc
        .execute_batch(req, CancellationToken::new(), None, None)
        .await;
    svc.close().await;
    std::fs::remove_file(program).unwrap();
    let out = out.unwrap();
    assert_eq!(out["succeeded"], 1, "{out}");
    assert_eq!(
        out["results"][0]["stdout"].as_str().unwrap().trim_end(),
        "\"two words\""
    );
    for i in [1, 2, 3] {
        assert_eq!(out["results"][i]["error_code"], "SPAWN_FAILED", "{out}");
        assert!(
            out["results"][i]["hint"]
                .as_str()
                .unwrap()
                .contains("Cannot safely launch")
        );
    }
}

#[tokio::test]
async fn native_batch_cancel_skips_launch_and_finalizer_without_resume() {
    let svc = ExecutionService::with_config(execution_config());
    let req = serde_json::from_value(json!({"commands":[
        {"program":"missing.exe", "args":[]},
        {"program":"cleanup.exe", "args":[], "finally":true}
    ]}))
    .unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let out = svc.execute_batch(req, cancel, None, None).await.unwrap();
    svc.close().await;
    assert_eq!(out["not_started"], 2, "{out}");
    for i in 0..2 {
        assert_eq!(out["results"][i]["error_code"], "EXEC_CANCELLED");
    }
    assert!(out.get("resume_id").is_none());
}

#[test]
fn mutex_cannot_resume_when_a_synchronous_stop_is_unconfirmed() {
    let slots = [
        BatchSlot {
            value: json!({"still_running":true,"kill_failed":true}),
            clean_success: false,
        },
        BatchSlot {
            value: json!({"status":"not_started", "reason":"waiting_mutex"}),
            clean_success: false,
        },
    ];
    assert!(resume::snapshot(&slots).is_none());
}

#[tokio::test]
async fn mutex_cancel_hands_off_only_the_owner_and_stops_dispatch() {
    if crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("batch mutex cancel: Python unavailable");
        return;
    }
    let svc = ExecutionService::with_config(execution_config());
    let req = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "concurrency":3, "fail_fast":true,
        "commands":[
            {"mutex":"m", "shell":"python", "command":"import time; time.sleep(10)"},
            {"mutex":"M", "program":"missing.exe", "args":[]},
            {"mutex":"m", "program":"cleanup.exe", "args":[], "finally":true}
        ]
    }))
    .unwrap();
    let cancel = CancellationToken::new();
    let stop = async {
        while svc.in_flight_count() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let run = svc.execute_batch(req, cancel.clone(), None, None);
    let (out, ()) = tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(run, stop) })
        .await
        .unwrap();
    svc.close().await;
    let out = out.unwrap();
    assert_eq!(out["handed_off"], 1, "{out}");
    assert_eq!(out["not_started"], 2);
    assert!(out["results"][0]["job_id"].is_string());
    for idx in [1, 2] {
        assert_eq!(out["results"][idx]["error_code"], "EXEC_CANCELLED");
    }
    assert!(out.get("resume_id").is_none());
}

#[tokio::test]
async fn mutex_resume_restores_dag_files_and_runs_finalizer_after_waiters() {
    if crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("batch mutex resume: Python unavailable");
        return;
    }
    let svc = ExecutionService::with_config(execution_config());
    let mut req: BatchRequest = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "foreground_wait_ms":1000, "shell":"python",
        "commands":[
            {"id":"src", "mutex":"build", "raw_file":true, "command":"import time; time.sleep(2); print('abc', end='')"},
            {"id":"peer", "mutex":"build", "command":"print('peer', end='')"},
            {"id":"read", "mutex":"build", "inputs":["src","peer"],
             "command":"import os; print(os.environ['OUT_src'], open(os.environ['FILE_src'], 'rb').read().hex(), os.environ['OUT_peer'], end='')"},
            {"finally":true, "mutex":"build", "inputs":["read"], "command":"import os; print(os.environ['OUT_read'])"}
        ]
    })).unwrap();
    let run = |req| svc.execute_batch(req, CancellationToken::new(), None, None);
    let first = run(req.clone()).await.unwrap();
    assert_eq!(first["handed_off"], 1, "{first}");
    assert_eq!(first["results"][1]["reason"], "waiting_mutex");
    assert_eq!(first["results"][2]["reason"], "waiting_upstream");
    assert_eq!(first["results"][3]["reason"], "finalizer_pending");
    let job = svc
        .jobs()
        .get_job(first["results"][0]["job_id"].as_str().unwrap())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), job.wait_finished())
        .await
        .unwrap();
    req.resume_id = Some(first["resume_id"].as_str().unwrap().to_owned());
    req.foreground_wait_ms = None;
    let resumed = run(req).await.unwrap();
    svc.close().await;
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["results"][0]["reused"], true);
    assert_eq!(
        resumed["results"][3]["stdout"].as_str().unwrap().trim(),
        "abc 616263 peer"
    );
}

#[tokio::test]
async fn mutex_without_ids_waits_for_handoff_timeout_and_resumes_only_its_peers() {
    let Ok(python) =
        crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("batch mutex: Python unavailable");
        return;
    };
    let svc = ExecutionService::with_config(execution_config());
    let mut req: BatchRequest = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "concurrency":2, "foreground_wait_ms":1200,
        "commands":[
            {"mutex":"Build", "program":python, "args":["-c", "import time; time.sleep(10)"], "timeout_ms":3000},
            {"mutex":"build", "shell":"python", "command":"print('second')"},
            {"mutex":"BUILD", "program":python, "args":["-c", "print('third')"]},
            {"program":python, "args":["-c", "print('free')"]}
        ]
    })).unwrap();
    let run = |req| {
        svc.execute_batch(
            req,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
    };
    let first = run(req.clone()).await.unwrap();
    assert_eq!(first["handed_off"], 1, "{first}");
    assert_eq!(first["succeeded"], 1);
    assert_eq!(first["not_started"], 2);
    for idx in [1, 2] {
        assert_eq!(first["results"][idx]["reason"], "waiting_mutex");
        assert!(first["results"][idx].get("audit_id").is_none());
    }
    let job_id = first["results"][0]["job_id"].as_str().unwrap();
    let job = svc.jobs().get_job(job_id).unwrap();
    req.resume_id = Some(first["resume_id"].as_str().unwrap().to_owned());
    req.foreground_wait_ms = None;
    let mut changed = req.clone();
    changed.commands[1].mutex = None;
    assert!(run(changed).await.unwrap_err().contains("changed"));
    assert!(run(req.clone()).await.unwrap_err().contains("Waiting"));
    tokio::time::timeout(Duration::from_secs(15), job.wait_finished())
        .await
        .unwrap();
    let resumed = run(req).await.unwrap();
    svc.close().await;
    assert_eq!(resumed["failed"], 1, "{resumed}");
    assert_eq!(resumed["succeeded"], 3);
    assert_eq!(resumed["results"][0]["timed_out"], true);
    assert_eq!(resumed["results"][0]["prior_job_id"], job_id);
    assert_eq!(resumed["results"][3]["reused"], true);
    for (idx, expected) in [(1, "second"), (2, "third")] {
        assert_eq!(
            resumed["results"][idx]["stdout"].as_str().unwrap().trim(),
            expected
        );
    }
    assert!(resumed.get("resume_id").is_none());
}

#[tokio::test]
async fn native_batch_handoff_binds_argv_and_resumes_mixed_dag_once() {
    let Ok(python) =
        crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("native batch handoff: Python unavailable");
        return;
    };
    let svc = ExecutionService::with_config(execution_config());
    let failure = "import sys; print('error: first failure marker', file=sys.stderr); sys.exit(7)";
    let producer = "import time,sys; time.sleep(2.5); sys.stdout.buffer.write(b'abc')";
    let reader = "import json,os,sys\n\
        data = open(os.environ['FILE_src'], 'rb').read().hex()\n\
        print(json.dumps([sys.argv[1:], sys.stdin.read(), os.environ['OUT_src'], data]))";
    let literals = ["", "a b", "中文💡", "quote\"", "end \\", "$OUT_src", "&|%*"];
    let mut args = vec!["-c", reader];
    args.extend(literals);
    let mut req: BatchRequest = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "foreground_wait_ms":1500, "timeout_ms":15000,
        "commands":[
            {"id":"failure", "program":python, "args":["-c", failure]},
            {"id":"src", "program":python, "args":["-c", producer], "raw_file":true},
            {"id":"reader", "program":python, "args":args,
             "after":["src"], "stdin":"payload"},
            {"shell":"python", "command":"import os; print(os.environ['OUT_' + 'reader'])", "inputs":["reader"]}
        ]
    })).unwrap();
    let run = |req| {
        svc.execute_batch(
            req,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
    };
    let first = run(req.clone()).await.unwrap();
    assert_eq!(first["handed_off"], 1, "{first}");
    assert_eq!(first["results"][2]["reason"], "waiting_upstream");
    assert!(compact_wire_len(&first, false) <= COMPACT_SCREEN_BYTES);
    assert_eq!(
        first["failure_summary"][0]["diagnostic"],
        "error: first failure marker"
    );
    let failure_log_id = first["results"][0]["log_id"].as_str().unwrap().to_owned();
    assert_eq!(first["failure_summary"][0]["log_id"], failure_log_id);
    let job_id = first["results"][1]["job_id"].as_str().unwrap();
    let job = svc.jobs().get_job(job_id).unwrap();
    assert_eq!(job.runtime, Runtime::Native);
    assert!(!job.command.contains("time.sleep"));
    req.resume_id = Some(first["resume_id"].as_str().unwrap().to_owned());
    req.foreground_wait_ms = None;
    tokio::time::timeout(Duration::from_secs(15), job.wait_finished())
        .await
        .unwrap();
    let mut changed = req.clone();
    changed.commands[2].args.as_mut().unwrap().swap(2, 3);
    assert!(run(changed).await.unwrap_err().contains("changed"));
    let mut changed = req.clone();
    changed.commands[1].program = Some("other.exe".into());
    assert!(run(changed).await.unwrap_err().contains("changed"));
    let resumed = run(req.clone()).await.unwrap();
    assert!(run(req).await.unwrap_err().contains("consumed"));
    svc.close().await;
    assert_eq!(resumed["ok"], false, "{resumed}");
    assert_eq!(resumed["failed"], 1, "{resumed}");
    assert_eq!(
        resumed["failure_summary"][0]["diagnostic"],
        "error: first failure marker"
    );
    assert_eq!(resumed["failure_summary"][0]["log_id"], failure_log_id);
    assert_eq!(resumed["results"][0]["log_id"], failure_log_id);
    assert_eq!(
        resumed["results"][0]["verify_summary"],
        "error: first failure marker"
    );
    assert_eq!(resumed["results"][1]["reused"], true);
    assert_eq!(resumed["results"][1]["prior_job_id"], job_id);
    let result: Value =
        serde_json::from_str(resumed["results"][3]["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(result, json!([literals, "payload", "abc", "616263"]));
    assert!(compact_wire_len(&resumed, false) <= COMPACT_SCREEN_BYTES);
}

#[tokio::test]
async fn batch_reserves_without_substituting_previews_for_dag_data_or_hiding_warnings() {
    if crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("batch reservation: Python unavailable");
        return;
    }
    let svc = ExecutionService::with_config(execution_config());
    let mut req: BatchRequest = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "concurrency":3, "shell":"python",
        "commands":[
            {"id":"src","raw_file":true,"command":"import sys; sys.stdout.buffer.write(b'a'*17500+b'\\0END  \\r\\n\\r\\n')", "options":{"digest":true}},
            {"inputs":["src"],"command":"import os; b=open(os.environ['FILE_src'],'rb').read(); print(len(b),b[-10:].hex(),end='')", "reserve_output_bytes":100},
            {"inputs":["src"],"command":"import os; print(os.environ.get('OUT_' + 'src', 'EMPTY'),end='')"},
            {"command":"import os; print(os.environ.get('OUT_src','no input'))"},
            {"command":"print('noise'*1300)"},
            {"command":"print('key'*1700)", "reserve_output_bytes":1200}
        ]
    })).unwrap();
    let run = |req| {
        svc.execute_batch(
            req,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
    };
    let out = run(req.clone()).await.unwrap();
    assert_eq!(out["ok"], true, "{out}");
    assert!(compact_wire_len(&out, false) <= COMPACT_SCREEN_BYTES);
    let rows = &out["results"];
    assert_eq!(rows[1]["stdout"], "17510 00454e4420200d0a0d0a");
    assert_eq!(rows[2]["stdout"], "EMPTY");
    assert!(rows[2]["warnings"].to_string().contains("FILE_src"));
    assert!(rows[3]["warnings"].to_string().contains("inputs"));
    let kept = ["stdout", "stdout_tail"]
        .iter()
        .map(|key| rows[5][key].as_str().map_or(0, str::len))
        .sum::<usize>();
    assert!(kept >= 1200, "{out}");
    let log = svc
        .jobs()
        .get_log(rows[5]["log_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        crate::output::capture_channel_for_compact(&log.stdout).trim_end(),
        "key".repeat(1700)
    );

    req.omit_passing_output = Some(true);
    let omitted = run(req).await.unwrap();
    svc.close().await;
    assert_eq!(omitted["ok"], true, "{omitted}");
    assert!(omitted["results"][5].get("stdout").is_none());
    assert!(
        omitted["results"][2]["warnings"]
            .to_string()
            .contains("FILE_src")
    );
    assert!(
        omitted["results"][3]["warnings"]
            .to_string()
            .contains("inputs")
    );
}

#[tokio::test]
async fn batch_warns_when_decoding_malformed_python_stdout_for_inputs() {
    if crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("batch decoding: Python unavailable");
        return;
    }
    let svc = ExecutionService::with_config(execution_config());
    let req = serde_json::from_value(json!({
        "cwd":std::env::temp_dir(), "shell":"python", "concurrency":2,
        "commands":[
            {"id":"x", "command":"import sys;sys.stdout.buffer.write(b'X\\xffY')"},
            {"id":"u", "command":"import sys;sys.stdout.buffer.write(b'A\\x00B')","options":{"encoding":"utf-16le"}},
            {"inputs":["x"], "command":"import os;print(os.environ['OUT_x'].encode().hex(),end='')"},
            {"inputs":["u"], "command":"import os;print(os.environ['OUT_u'].encode().hex(),end='')"}
        ]
    })).unwrap();
    let out = svc
        .execute_batch(
            req,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    svc.close().await;
    assert_eq!(out["ok"], true, "{out}");
    let rows = &out["results"];
    assert_eq!(rows[3]["stdout"], "41efbfbd", "{out}");
    assert!(
        rows[3]["warnings"].to_string().contains("raw_file:true"),
        "{out}"
    );
    // A legacy code page may decode 0xff cleanly. Warn only when the active
    // decoder actually had to replace a malformed sequence.
    assert_eq!(
        rows[2]["warnings"].to_string().contains("raw_file:true"),
        rows[2]["stdout"] == "58efbfbd59",
        "{out}"
    );
}

#[tokio::test]
async fn expired_batch_logs_drop_handles_and_keep_failure_diagnostics() {
    let svc = ExecutionService::with_config(execution_config());
    let mut result = json!({
        "results":[{"log_id":"log-expired", "read_hint":"stale", "omitted":"stale map"}, {"log_id":"log-evicted"}],
        "failure_summary":[{"index":0, "log_id":"log-expired", "diagnostic":"error: first"}],
        "success_log_summary":[{"index":1, "log_id":"log-evicted"}]
    });
    resume::check_log_ids(&mut result, &svc, true);
    assert_eq!(result["results"], json!([{}, {}]));
    assert_eq!(
        result["failure_summary"][0],
        json!({"index":0, "diagnostic":"error: first"})
    );
    assert!(result.get("success_log_summary").is_none());
    svc.close().await;
}

#[tokio::test]
async fn native_batch_resume_keeps_deferred_and_failed_handoff_evidence() {
    use crate::jobs::{ReadJobRequest, read_job};
    use crate::shared::tools::ReachableExits;

    let Ok(python) =
        crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("batch failure resume: Python unavailable");
        return;
    };
    let early = "import sys; print('error: early', file=sys.stderr); sys.exit(3)";
    let late = r"import sys,time; time.sleep(2.5); sys.stderr.buffer.write('error: 首错\nerror: later\n'.encode('utf-16-le')); sys.exit(9)";
    for (budget, log_read) in [
        (Some(COMPACT_SCREEN_BYTES), true),
        (None, true),
        (Some(COMPACT_SCREEN_BYTES), false),
    ] {
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            reachable_exits: Some(ReachableExits {
                log_read,
                ..ReachableExits::all_mcp()
            }),
            ..execution_config()
        });
        let mut req: BatchRequest = serde_json::from_value(json!({
            "cwd":std::env::temp_dir(), "foreground_wait_ms":1500, "timeout_ms":15000,
            "commands":[
                {"id":"early", "program":python, "args":["-c", early]},
                {"id":"late", "program":python, "args":["-c", late], "options":{"encoding":"utf-16le"}},
                {"program":python, "args":["-c", "print('a' * 2400)"]},
                {"program":python, "args":["-c", "print('b' * 2400)"]},
                {"program":python, "args":["-c", "print('done')"], "after_any":["late"]}
            ]
        })).unwrap();
        let run = |req| svc.execute_batch(req, CancellationToken::new(), None, budget);
        let first = run(req.clone()).await.unwrap();
        assert_eq!(first["handed_off"], 1, "{first}");
        assert_eq!(first["results"][4]["reason"], "waiting_upstream");
        assert_eq!(first["results"][0]["log_id"].is_string(), log_read);
        assert_eq!(
            first["results"][2]["log_id"].is_string(),
            log_read && budget.is_some()
        );
        let job_id = first["results"][1]["job_id"].as_str().unwrap();
        let job = svc.jobs().get_job(job_id).unwrap();
        req.resume_id = Some(first["resume_id"].as_str().unwrap().to_owned());
        req.foreground_wait_ms = None;
        tokio::time::timeout(Duration::from_secs(15), job.wait_finished())
            .await
            .unwrap();
        let resumed = run(req).await.unwrap();
        if let Some(limit) = budget {
            assert!(compact_wire_len(&first, false) <= limit, "{first}");
            assert!(compact_wire_len(&resumed, false) <= limit, "{resumed}");
        }
        assert_eq!(resumed["failed"], 2, "{resumed}");
        assert_eq!(resumed["results"][4]["exit_code"], 0);
        assert_eq!(resumed["results"][1]["prior_job_id"], job_id);
        assert_eq!(resumed["results"][1]["exit_code"], 9);
        for idx in [0, 2, 3] {
            assert_eq!(
                resumed["results"][idx]["log_id"],
                first["results"][idx]["log_id"]
            );
        }
        for (idx, message) in ["error: early", "error: 首错"].into_iter().enumerate() {
            let row = &resumed["results"][idx];
            let summary = &resumed["failure_summary"][idx];
            assert_eq!(row["reused"], true);
            assert_eq!(row["verify_summary"], message);
            assert_eq!(summary["diagnostic"], message);
            assert_eq!(row["log_id"].is_string(), log_read);
            assert_eq!(summary["log_id"], row["log_id"]);
            if log_read {
                let page = read_job(
                    &ReadJobRequest {
                        log_id: Some(row["log_id"].as_str().unwrap().to_owned()),
                        ..Default::default()
                    },
                    svc.jobs(),
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(page["log_id"], row["log_id"]);
                assert!(page["stderr"].as_str().unwrap().contains(message), "{page}");
            }
        }
        assert!(svc.jobs().discard_job(job_id));
        if let Some(id) = resumed["results"][1]["log_id"].as_str() {
            assert!(svc.jobs().get_log(id).is_none());
        }
        svc.close().await;
    }
}
