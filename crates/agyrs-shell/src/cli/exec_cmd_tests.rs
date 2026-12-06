use super::*;
use crate::env::detect_bash;
use std::time::Duration;

async fn has_git_bash() -> bool {
    detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_ok()
}

async fn require_git_bash(test_name: &str) -> bool {
    has_git_bash().await
        || crate::shared::require_env_test(&format!("{test_name}: Git Bash unavailable"))
}

fn stdin_json_args(log_dir: Option<&str>, pretty: bool) -> ExecArgs {
    ExecArgs {
        stdin_json: true,
        log_dir: log_dir.map(str::to_string),
        pretty,
        ..ExecArgs::default()
    }
}

#[tokio::test]
async fn rejects_missing_flag_unknown_fields_oversized_and_blank_log_dir() {
    let cwd = std::env::temp_dir();

    // 1. Missing input mode fails immediately without consuming stdin.
    let (out1, code1) = run_exec_with_args(
        &ExecArgs::default(),
        Some(br#"{"command":"echo ok"}"#),
        cwd.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code1, 1);
    let v1: Value = serde_json::from_str(&out1).unwrap();
    assert_eq!(v1["ok"], false);
    assert!(v1["error"].as_str().unwrap().contains("--stdin-json"));

    // 2. Mutual-exclusion conflicts: --stdin-json + --command, positional JSON + --command,
    //    --stdin-json + positional JSON, named flag without --command.
    let conflict_cases = [
        ExecArgs {
            stdin_json: true,
            command: Some("echo a".to_string()),
            ..ExecArgs::default()
        },
        ExecArgs {
            input: Some(r#"{"command":"echo a"}"#.to_string()),
            command: Some("echo b".to_string()),
            ..ExecArgs::default()
        },
        ExecArgs {
            stdin_json: true,
            input: Some(r#"{"command":"echo a"}"#.to_string()),
            ..ExecArgs::default()
        },
        ExecArgs {
            shell: Some("bash".to_string()),
            ..ExecArgs::default()
        },
    ];
    for bad in conflict_cases {
        let (out, code) = run_exec_with_args(
            &bad,
            None,
            cwd.clone(),
            AuditTarget::Disabled,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
        )
        .await;
        assert_eq!(code, 1, "expected exit 1 for {bad:?}, out={out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], false);
    }

    // 3. Unknown field rejected by deny_unknown_fields in both stdin-json and positional JSON.
    let (out2, code2) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(br#"{"command":"echo ok","extra_bad":1}"#),
        cwd.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code2, 1);
    let v2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(v2["ok"], false);
    assert!(v2["error"].as_str().unwrap().contains("extra_bad"));

    let (out2_pos, code2_pos) = run_exec_with_args(
        &ExecArgs {
            input: Some(r#"{"command":"echo ok","extra_pos":1}"#.to_string()),
            ..ExecArgs::default()
        },
        None,
        cwd.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code2_pos, 1);
    let v2_pos: Value = serde_json::from_str(&out2_pos).unwrap();
    assert_eq!(v2_pos["ok"], false);
    assert!(v2_pos["error"].as_str().unwrap().contains("extra_pos"));

    // 4. Blank --log-dir rejected before launch.
    let (out3, code3) = run_exec_with_args(
        &stdin_json_args(Some("   \t "), false),
        Some(br#"{"command":"echo ok"}"#),
        cwd.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code3, 1);
    assert_eq!(serde_json::from_str::<Value>(&out3).unwrap()["ok"], false);

    // 5. >16 MiB rejected cleanly for both stdin and positional JSON.
    let huge = vec![b' '; MAX_CLI_REQUEST_BYTES + 1];
    let (out4, code4) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(&huge),
        cwd.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code4, 1);
    assert!(out4.contains("16 MiB"));

    let huge_pos = " ".repeat(MAX_CLI_REQUEST_BYTES + 1);
    let (out4_pos, code4_pos) = run_exec_with_args(
        &ExecArgs {
            input: Some(huge_pos),
            ..ExecArgs::default()
        },
        None,
        cwd,
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code4_pos, 1);
    assert!(out4_pos.contains("16 MiB"));
}

#[tokio::test]
async fn real_bash_exec_all_three_input_modes_pretty_and_options_match() {
    if !require_git_bash("real_bash_exec_all_three_input_modes_pretty_and_options_match").await {
        return;
    }
    let work = std::env::temp_dir().join(format!("gitbash-cli-modes-{}", Uuid::new_v4()));
    fs::create_dir_all(&work).unwrap();

    // 1. Equivalent execution across --stdin-json, positional '-', positional JSON (with BOM), and --command.
    let cmd = "printf 'out-line\\n'; printf 'err-line\\n' >&2";
    let json_req = json!({ "command": cmd }).to_string();

    let (out_stdin, code_stdin) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(json_req.as_bytes()),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_stdin, 0, "out={out_stdin}");
    assert!(
        !out_stdin.contains('\n'),
        "default output must be single-line"
    );

    let (out_dash, code_dash) = run_exec_with_args(
        &ExecArgs {
            input: Some("-".to_string()),
            ..ExecArgs::default()
        },
        Some(json_req.as_bytes()),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_dash, 0, "out={out_dash}");

    let mut bom_pos = String::from('\u{feff}');
    bom_pos.push_str(&json_req);
    let (out_pos, code_pos) = run_exec_with_args(
        &ExecArgs {
            input: Some(bom_pos),
            pretty: true,
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_pos, 0, "out={out_pos}");
    assert!(out_pos.contains('\n'), "--pretty output must be multi-line");

    let (out_named, code_named) = run_exec_with_args(
        &ExecArgs {
            command: Some(cmd.to_string()),
            pretty: true,
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_named, 0, "out={out_named}");
    assert!(out_named.contains('\n'));

    for raw in [&out_stdin, &out_dash, &out_pos, &out_named] {
        let v: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["stdout"], "out-line\n");
        assert_eq!(v["stderr"], "err-line\n");
    }

    // 2. Named mode flags: --no-strip-ansi, --merge-stderr, --stdin, --filter-regex, --case-insensitive, --context-lines.
    let (out_ansi, code_ansi) = run_exec_with_args(
        &ExecArgs {
            command: Some(r"printf '\033[31mred\033[0m'".to_string()),
            no_strip_ansi: true,
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_ansi, 0, "out={out_ansi}");
    let v_ansi: Value = serde_json::from_str(&out_ansi).unwrap();
    assert!(v_ansi["stdout"].as_str().unwrap().contains("\x1b[31m"));

    let (out_opts, code_opts) = run_exec_with_args(
        &ExecArgs {
            command: Some("cat; printf 'WARN-ERR\\n' >&2".to_string()),
            stdin: Some("alpha\nMatchMe\nomega\n".to_string()),
            merge_stderr: true,
            filter_regex: Some("matchme".to_string()),
            case_insensitive: true,
            context_lines: Some(1),
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_opts, 0, "out={out_opts}");
    let v_opts: Value = serde_json::from_str(&out_opts).unwrap();
    let stdout_str = v_opts["stdout"].as_str().unwrap();
    assert!(stdout_str.contains("alpha"));
    assert!(stdout_str.contains("MatchMe"));
    assert!(stdout_str.contains("omega"));
    assert!(!stdout_str.contains("WARN-ERR"));

    let _ = fs::remove_dir_all(&work);
}

#[tokio::test]
async fn real_bash_exec_bom_exit_code_timeout_cancel_and_raw_log_dir() {
    if !require_git_bash("real_bash_exec_bom_exit_code_timeout_cancel_and_raw_log_dir").await {
        return;
    }
    let work = std::env::temp_dir().join(format!("gitbash-cli-exec-{}", Uuid::new_v4()));
    fs::create_dir_all(&work).unwrap();

    // 1. UTF-8 BOM input + ordered JSON output + exit code 0.
    let mut bom_req = vec![0xEF, 0xBB, 0xBF];
    bom_req.extend_from_slice(br#"{"command":"printf 'out-line\\n'; printf 'err-line\\n' >&2"}"#);
    let (out, code) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(&bom_req),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code, 0, "out={out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "out-line\n");
    assert_eq!(v["stderr"], "err-line\n");
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys[0], "ok");
    assert_eq!(keys[1], "exit_code");
    assert_eq!(keys[keys.len() - 2], "stderr");
    assert_eq!(keys[keys.len() - 1], "stdout");

    // 2. Non-zero natural exit returns child exit code.
    let (out_nz, code_nz) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(br#"{"command":"exit 7"}"#),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_nz, 7);
    let v_nz: Value = serde_json::from_str(&out_nz).unwrap();
    assert_eq!(v_nz["ok"], false);
    assert_eq!(v_nz["exit_code"], 7);

    // 3. Timeout returns exit code 124.
    let (out_to, code_to) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(br#"{"command":"sleep 10","timeout_ms":1000}"#),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_to, 124, "out={out_to}");
    let v_to: Value = serde_json::from_str(&out_to).unwrap();
    assert_eq!(v_to["timed_out"], true);

    // 4. Pre-launch Ctrl-C interruption returns EXEC_CANCELLED + signal hint + exit 130.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let (out_cc, code_cc) = run_exec_with_args(
        &stdin_json_args(None, false),
        Some(br#"{"command":"echo never"}"#),
        work.clone(),
        AuditTarget::Disabled,
        pre_cancel,
        Arc::new(Mutex::new(Some("SIGINT"))),
    )
    .await;
    assert_eq!(code_cc, 130, "out={out_cc}");
    let v_cc: Value = serde_json::from_str(&out_cc).unwrap();
    assert_eq!(v_cc["error_code"], "EXEC_CANCELLED");
    assert!(v_cc["hint"].as_str().unwrap().contains("SIGINT"));

    // 5. `--log-dir` captures FULL raw stdout/stderr independent of `max_output_bytes` & `filter_regex`.
    let log_root = work.join("logs");
    let (out_log, code_log) = run_exec_with_args(
        &stdin_json_args(Some(log_root.to_str().unwrap()), false),
        Some(
            br#"{"command":"printf 'raw-alpha\\nraw-beta\\n'; printf 'raw-err\\n' >&2","options":{"filter_regex":"beta","max_output_bytes":16}}"#,
        ),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_log, 0, "out={out_log}");
    let v_log: Value = serde_json::from_str(&out_log).unwrap();
    assert_eq!(v_log["stdout"], "raw-beta\n");
    let stdout_log = v_log["output_files"]["stdout"].as_str().unwrap();
    let stderr_log = v_log["output_files"]["stderr"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(stdout_log).unwrap(),
        "raw-alpha\nraw-beta\n"
    );
    assert_eq!(fs::read_to_string(stderr_log).unwrap(), "raw-err\n");

    // 6. `--log-dir` streams >64 KiB raw output directly through ExecutionService without truncation.
    let (out_big, code_big) = run_exec_with_args(
        &stdin_json_args(Some(log_root.to_str().unwrap()), false),
        Some(
            br#"{"command":"awk 'BEGIN { for (i = 0; i < 4000; i++) printf \"row-%04d-xxxxxxxxxxxxxxxx\\n\", i }'","options":{"max_output_bytes":64}}"#,
        ),
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_big, 0, "out={out_big}");
    let v_big: Value = serde_json::from_str(&out_big).unwrap();
    let big_stdout_log = v_big["output_files"]["stdout"].as_str().unwrap();
    let big_bytes = fs::read(big_stdout_log).unwrap();
    assert_eq!(big_bytes.len(), 4000 * 26);

    let _ = fs::remove_dir_all(&work);
}

#[tokio::test]
async fn real_git_bash_named_flags_tail_bytes_and_encoding() {
    if !require_git_bash("real_git_bash_named_flags_tail_bytes_and_encoding").await {
        return;
    }
    let work = std::env::temp_dir().join(format!("agyrs-cli-exec-n2-{}", Uuid::new_v4()));
    fs::create_dir_all(&work).unwrap();

    // 1. `--tail-bytes` returns only the trailing byte window.
    let (out_tail, code_tail) = run_exec_with_args(
        &ExecArgs {
            command: Some("printf 'HEAD_SECTION_0123456789_TAIL_END_MARKER'".to_string()),
            tail_bytes: Some(15),
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_tail, 0, "out_tail={out_tail}");
    let v_tail: Value = serde_json::from_str(&out_tail).unwrap();
    assert_eq!(v_tail["stdout"], "TAIL_END_MARKER");
    assert_eq!(v_tail["truncated"], true);

    // UTF-16LE on both captured streams.
    let (out_enc, code_enc) = run_exec_with_args(
        &ExecArgs {
            command: Some(
                r#"printf '\x2d\x4e\x87\x65'; printf '\x19\x95\xef\x8b' >&2"#.to_string(),
            ),
            encoding: Some("utf-16le".to_string()),
            ..ExecArgs::default()
        },
        None,
        work.clone(),
        AuditTarget::Disabled,
        CancellationToken::new(),
        Arc::new(Mutex::new(None)),
    )
    .await;
    assert_eq!(code_enc, 0, "out_enc={out_enc}");
    let v_enc: Value = serde_json::from_str(&out_enc).unwrap();
    assert_eq!(v_enc["stdout"], "中文");
    assert_eq!(v_enc["stderr"], "错误");

    let _ = fs::remove_dir_all(&work);
}

#[tokio::test]
async fn named_flag_validation_rejects_invalid_values_without_git_bash() {
    let work = std::env::temp_dir();

    // Invalid flag values report accurate flag names and exit 1 without requiring Git Bash.
    for (args, expected_flag) in [
        (
            ExecArgs {
                command: Some("echo hi".to_string()),
                encoding: Some("bogus".to_string()),
                ..ExecArgs::default()
            },
            "--encoding",
        ),
        (
            ExecArgs {
                command: Some("echo hi".to_string()),
                tail_bytes: Some(0),
                ..ExecArgs::default()
            },
            "--tail-bytes",
        ),
    ] {
        let (out_err, code_err) = run_exec_with_args(
            &args,
            None,
            work.clone(),
            AuditTarget::Disabled,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
        )
        .await;
        assert_eq!(
            code_err, 1,
            "expected exit 1 for {expected_flag}: {out_err}"
        );
        let v_err: Value = serde_json::from_str(&out_err).unwrap();
        assert_eq!(v_err["ok"], false);
        assert!(
            v_err["error"]
                .as_str()
                .unwrap_or("")
                .contains(expected_flag),
            "expected {expected_flag} in error: {out_err}"
        );
    }
}

struct StubVerifyCompactor;

impl crate::session::BuildOutputCompactor for StubVerifyCompactor {
    fn compact(&self, input: &crate::session::CompactCommandInput<'_>) -> Option<String> {
        let err_line = input
            .stderr
            .lines()
            .find(|line| line.contains("ROOT_CAUSE"))
            .unwrap_or("NO_MATCH");
        Some(format!("CLI_COMPACT({:?}): {err_line}", input.exit_code))
    }
}

#[tokio::test]
async fn exec_cli_injects_output_compactor_for_verify_compact() {
    if !require_git_bash("exec_cli_injects_output_compactor_for_verify_compact").await {
        return;
    }
    let work = std::env::temp_dir().join(format!("agyrs-cli-compact-{}", Uuid::new_v4()));
    fs::create_dir_all(&work).expect("create temp dir");

    let args = ExecArgs {
        command: Some(
            "printf 'Compiling noise\\n'; printf 'ROOT_CAUSE: missing symbol\\n' >&2; exit 2"
                .to_string(),
        ),
        verify_compact: true,
        ..ExecArgs::default()
    };

    let (out, code) = run_exec_with_context(
        &args,
        None,
        ExecRunContext {
            log_dir: None,
            pretty: false,
            cwd: work.clone(),
            audit_target: AuditTarget::Disabled,
            output_compactor: Some(Arc::new(StubVerifyCompactor)),
            cancel: CancellationToken::new(),
            interrupted: Arc::new(Mutex::new(None)),
        },
    )
    .await;
    assert_eq!(code, 2, "out={out}");
    let v: Value = serde_json::from_str(&out).expect("valid JSON output");
    assert_eq!(v["ok"], false);
    assert_eq!(v["exit_code"], 2);
    assert_eq!(
        v["verify_summary"].as_str(),
        Some("CLI_COMPACT(Some(2)): ROOT_CAUSE: missing symbol")
    );
    assert_eq!(v["stdout"], "");
    assert_eq!(v["stderr"], "");
    let has_unavailable_warning = v
        .get("warnings")
        .and_then(Value::as_array)
        .is_some_and(|ws| {
            ws.iter()
                .any(|w| w.as_str().unwrap_or("").contains("verify_compact"))
        });
    assert!(
        !has_unavailable_warning,
        "injected compactor must not emit compactor-unavailable warning: {out}"
    );

    let _ = fs::remove_dir_all(&work);
}
