use super::*;

#[test]
fn startup_checkpoint_sweep_respects_workspace_storage_boundary() {
    let fixture = TempDirGuard::new("startup-sweep");
    let ws = fixture.path().join("ws");
    std::fs::create_dir(&ws).expect("mkdir workspace");
    for (data, explicit_workspace, expect_stamp) in [
        (ws.join("private"), true, false),
        (ws.join("private"), false, false),
        (fixture.path().join("private"), true, true),
    ] {
        let checkpoints = data.join("checkpoints");
        std::fs::create_dir_all(&checkpoints).expect("mkdir checkpoints");
        let mut cmd = sandboxed_bin_cmd(fixture.path());
        cmd.current_dir(&ws)
            .env("AGYRS_PLUGIN_DATA", &data)
            .env_remove("AGYRS_WORKSPACE");
        if explicit_workspace {
            cmd.arg("--workspace").arg(&ws);
        }
        let out = cmd
            .arg("mcp")
            .stdin(Stdio::null())
            .output()
            .expect("start MCP");
        assert!(out.status.success(), "{}", stderr_str(&out));
        assert_eq!(
            checkpoints.join(".sweep-stamp").exists(),
            expect_stamp,
            "{data:?}"
        );
    }
}

#[test]
fn help_version_and_unknown_subcommand_exit_codes() {
    let help = run_bin(&["--help"], None, None);
    assert_eq!(help.status.code(), Some(0));
    let out = stdout_str(&help);
    for sub in [
        "snapshot",
        "search",
        "outline",
        "apply",
        "verify",
        "diff-impact",
        "dep-graph",
        "schema",
        "mcp",
    ] {
        assert!(out.contains(sub), "help missing {sub}: {out}");
    }

    let ver = run_bin(&["--version"], None, None);
    assert_eq!(ver.status.code(), Some(0));
    assert!(stdout_str(&ver).starts_with("agyrs "));

    let build_info = run_bin(&["--build-info"], None, None);
    assert_eq!(build_info.status.code(), Some(0));
    let bi_json: serde_json::Value =
        serde_json::from_str(stdout_str(&build_info).trim()).expect("valid --build-info JSON");
    assert_eq!(bi_json["name"], "agyrs");
    assert_eq!(bi_json["version"], env!("CARGO_PKG_VERSION"));
    assert!(bi_json["git_sha"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(bi_json["profile"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(bi_json["target"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(bi_json["git_dirty"].is_boolean() || bi_json["git_dirty"].is_null());

    let sub_help = run_bin(&["help", "search"], None, None);
    assert_eq!(sub_help.status.code(), Some(0));
    assert!(stdout_str(&sub_help).contains("--enclosing"));

    for help_args in [&["help", "help"][..], &["help", "--help"][..]] {
        let help_root = run_bin(help_args, None, None);
        assert_eq!(
            help_root.status.code(),
            Some(0),
            "args={help_args:?}, stderr={}",
            stderr_str(&help_root)
        );
        assert!(
            stdout_str(&help_root).contains("agyrs affected-tests"),
            "args={help_args:?} missing root help: {}",
            stdout_str(&help_root)
        );
    }

    for moved in [
        ("refs", "agyrs refs --help"),
        ("doctor", "agyrs doctor --help"),
    ] {
        let schema_moved = run_bin(&["schema", moved.0], None, None);
        assert_eq!(schema_moved.status.code(), Some(2));
        assert!(
            stderr_str(&schema_moved).contains(moved.1),
            "schema {} stderr={}",
            moved.0,
            stderr_str(&schema_moved)
        );
    }

    let affected_help = run_bin(&["affected-tests", "--help"], None, None);
    assert_eq!(affected_help.status.code(), Some(0));
    assert!(
        stdout_str(&affected_help).contains("--max-chars")
            && stdout_str(&affected_help).contains("--json-stdin"),
        "{}",
        stdout_str(&affected_help)
    );
    let affected_ws = TempDirGuard::new("affected-json");
    std::fs::create_dir_all(affected_ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        affected_ws.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(affected_ws.path().join("src/lib.rs"), "pub fn ok() {}\n")
        .expect("write lib.rs");
    let affected_json = run_bin(
        &[
            "affected-tests",
            "--no-ipc",
            "--max-chars",
            "1500",
            "--json-stdin",
        ],
        Some(affected_ws.path()),
        Some(br#"{"paths":["src/lib.rs"]}"#),
    );
    assert_eq!(
        affected_json.status.code(),
        Some(0),
        "stderr={}",
        stderr_str(&affected_json)
    );

    let unknown = run_bin(&["does-not-exist"], None, None);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        stderr_str(&unknown)
            .to_ascii_lowercase()
            .contains("unknown subcommand")
    );

    let reload = run_bin(&["reload"], None, None);
    assert_eq!(reload.status.code(), Some(2));
    assert!(stderr_str(&reload).contains("reload") && stderr_str(&reload).contains("retired"));

    let repo_map = run_bin(&["repo-map"], None, None);
    assert_eq!(repo_map.status.code(), Some(2));
    let repo_map_error = stderr_str(&repo_map);
    assert!(repo_map_error.contains("'outline'"));
    assert!(!repo_map_error.contains("quick_outline"));
}

#[test]
fn retired_analyze_action_takes_precedence_over_its_old_flags() {
    for args in [
        &["analyze", "repo_map", "--mode", "names"][..],
        &["analyze", "--cwd", ".", "repo_map", "--focus", "src"],
        &["analyze", "--action", "repo_map", "--mode", "names"],
        &["analyze", "--action=repo_map", "--exported-only"],
        &["analyze", "--mode", "names", "--action=repo_map"],
        &["analyze", "-m", "names", "--mode", "auto", "repo_map"],
        &["analyze", "-m", "names", "repo_map"],
        &[
            "analyze",
            "--exported-only=false",
            "--focus",
            "src",
            "repo_map",
        ],
        &["analyze", "--all-symbols", "--action", "repo_map"],
    ] {
        let result = run_bin(args, None, None);
        let err = stderr_str(&result);
        assert_eq!(result.status.code(), Some(2));
        assert!(
            err.contains("retired") && err.contains("task_context"),
            "{args:?}: {err}"
        );
    }
    // A path or query named repo_map is still valid input for other actions.
    for args in [
        &[
            "analyze",
            "--action",
            "pack_context",
            "repo_map",
            "--mode",
            "names",
        ][..],
        &[
            "analyze",
            "task_context",
            "--query",
            "repo_map",
            "--mode",
            "names",
        ],
        &[
            "analyze",
            "repo_map",
            "--mode",
            "names",
            "--action",
            "pack_context",
        ],
        &["analyze", "--focus", "repo_map", "task_context"],
    ] {
        let result = run_bin(args, None, None);
        assert_eq!(result.status.code(), Some(2));
        assert!(stderr_str(&result).contains("unknown option"));
    }
}

#[test]
fn cli_usage_errors_return_exit_code_2_consistently() {
    let ws = TempDirGuard::new("cli-usage-exit2");
    let root = ws.path();
    std::fs::write(root.join("a.ts"), "export const x = 1;\n").expect("write a.ts");

    // Mixing query-level flags with --json-stdin must fail explicitly (exit 2), not silently drop flags.
    let mixed = run_bin(
        &["search", "--json-stdin", "--mode", "summary"],
        Some(root),
        Some(br#"[{"type":"text","pattern":"x"}]"#),
    );
    assert_eq!(
        mixed.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&mixed)
    );
    assert!(stderr_str(&mixed).contains("cannot be mixed"));

    // Invalid enum values across search, outline, and dep-graph must all return exit 2.
    let bad_mode = run_bin(&["search", "--mode", "bogus", "x"], Some(root), None);
    assert_eq!(bad_mode.status.code(), Some(2));

    let bad_enc = run_bin(
        &["outline", "--encoding", "latin9", "a.ts"],
        Some(root),
        None,
    );
    assert_eq!(bad_enc.status.code(), Some(2));

    let bad_dir = run_bin(&["dep-graph", "-d", "sideways", "a.ts"], Some(root), None);
    assert_eq!(bad_dir.status.code(), Some(2));
}

#[test]
fn cli_mcp_flag_misuse_emits_actionable_hints() {
    let ws = TempDirGuard::new("cli-mcp-hints");
    let cases: &[(&[&str], &str)] = &[
        (&["search", "--outputMode", "summary", "foo"], "'--mode'"),
        (&["search", "--output_mode", "summary", "foo"], "'--mode'"),
        (&["search", "--maxResults", "10", "foo"], "'--max-results'"),
        (&["outline", "--exportedOnly", "a.rs"], "'--exported'"),
        (&["apply", "--dryRun"], "'--dry-run'"),
        (&["apply", "--verifyCwd", "sub"], "'--verify-cwd <DIR>'"),
        (
            &["apply", "--verify_timeout_ms", "5000"],
            "'--verify-timeout-ms <MS>'",
        ),
        (&["apply", "--strict_rev"], "'--strict-rev'"),
        (&["apply", "--maxChars", "1000"], "'--max-verify-chars <N>'"),
        (&["snapshot", "--maxChars", "1000"], "'--max-bytes <N>'"),
        (&["diff-impact", "--withCallers"], "'--with-callers'"),
        (&["dep-graph", "--detectCycles", "a.rs"], "'--no-cycles'"),
        (
            &["search", "--toolSummary", "hi", "foo"],
            "MCP-only metadata",
        ),
    ];
    for (args, expected_hint) in cases {
        let out = run_bin(args, Some(ws.path()), None);
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?}, stderr={}",
            stderr_str(&out)
        );
        let err = stderr_str(&out);
        assert!(
            err.contains("Hint:") && err.contains(expected_hint),
            "args={args:?}, expected {expected_hint} in stderr: {err}"
        );
    }
}

#[test]
fn non_tty_missing_positionals_return_usage_error_instead_of_reading_stdin() {
    let ws = TempDirGuard::new("non-tty-usage");
    let cases: &[(&[&str], &str)] = &[
        (&["search"], "missing search <PATTERN>"),
        (&["outline"], "provide at least one file path"),
        (
            &["dep-graph"],
            "provide at least one file or directory path",
        ),
    ];

    for (args, expected) in cases {
        for stdin_payload in [None, Some(&b""[..]), Some(&b"{\"ignored\":true}"[..])] {
            let out = run_bin(args, Some(ws.path()), stdin_payload);
            assert_eq!(
                out.status.code(),
                Some(2),
                "args={args:?}, stdin={stdin_payload:?}, stderr={}",
                stderr_str(&out)
            );
            let err = stderr_str(&out);
            assert!(
                err.contains(expected)
                    && !err.contains("empty JSON input")
                    && !err.contains("invalid JSON input"),
                "args={args:?}, stdin={stdin_payload:?}, expected usage error '{expected}', got: {err}"
            );
        }
    }
}

#[test]
fn unified_help_and_hook_post_tool_help_work_without_blocking() {
    let root_help = run_bin(&["--help"], None, None);
    assert_eq!(root_help.status.code(), Some(0));
    let root_out = stdout_str(&root_help);
    for token in [
        "hook-post-tool",
        "batch_search",
        "checkpoint",
        "exec",
        "exec_batch",
        "job_start",
        "log_read",
        "job_wait",
        "job_list",
        "job_kill",
    ] {
        assert!(
            root_out.contains(token),
            "unified --help missing '{token}': {root_out}"
        );
    }

    for args in [&["mcp", "--help"][..], &["help", "mcp"][..]] {
        let mcp_help = run_bin(args, None, None);
        assert_eq!(
            mcp_help.status.code(),
            Some(0),
            "args={args:?}, stderr={}",
            stderr_str(&mcp_help)
        );
        let mcp_out = stdout_str(&mcp_help);
        for token in [
            "Usage: agyrs mcp",
            "--profile <MODE>",
            "batch_search",
            "checkpoint",
            "exec",
            "job_kill",
        ] {
            assert!(
                mcp_out.contains(token),
                "args={args:?} missing '{token}': {mcp_out}"
            );
        }
    }

    let help_cmd = run_bin(&["help", "hook-post-tool"], None, None);
    assert_eq!(
        help_cmd.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&help_cmd)
    );
    assert!(
        stdout_str(&help_cmd).contains("Usage: agyrs hook-post-tool"),
        "{}",
        stdout_str(&help_cmd)
    );

    for flag in ["--help", "-h"] {
        let state = TempDirGuard::new("hook-post-help-state");
        let mut child = sandboxed_bin_cmd(state.path())
            .args(["hook-post-tool", flag])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook-post-tool help");
        let _keep_stdin_open = child.stdin.take().expect("piped stdin");
        let out = child.wait_with_output().expect("wait hook-post-tool help");
        assert_eq!(
            out.status.code(),
            Some(0),
            "flag={flag}, stderr={}",
            stderr_str(&out)
        );
        let text = stdout_str(&out);
        assert!(
            text.contains("Usage: agyrs hook-post-tool"),
            "flag={flag}, stdout={text}"
        );
        assert_ne!(
            text.trim(),
            "{}",
            "hook-post-tool {flag} must not fall through to stdin hook handler"
        );
    }
}

#[test]
fn apply_rejects_mcp_server_flags_as_usage_errors() {
    let ws = TempDirGuard::new("apply-reject-mcp-flags");
    let patch = br#"{"edits":[{"path":"a.txt","create":"hi"}]}"#;

    let ro = run_bin(
        &["apply", "--read-only", "--json-stdin"],
        Some(ws.path()),
        Some(patch),
    );
    assert_eq!(
        ro.status.code(),
        Some(2),
        "apply --read-only must exit 2 (usage error), stderr={}",
        stderr_str(&ro)
    );
    let ro_err = stderr_str(&ro);
    assert!(ro_err.contains("--read-only"), "{ro_err}");
    assert!(ro_err.contains("--dry-run"), "{ro_err}");
    assert!(
        !ro_err.contains("disabled on this tool surface"),
        "apply must not swallow --read-only as a server flag: {ro_err}"
    );
    assert!(!ws.path().join("a.txt").exists());

    for extra_args in [
        &["apply", "--profile", "code", "--json-stdin"][..],
        &["apply", "--tools", "apply_edits", "--json-stdin"][..],
        &["apply", "--eager-tools", "none", "--json-stdin"][..],
    ] {
        let out = run_bin(extra_args, Some(ws.path()), Some(patch));
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={extra_args:?}, stderr={}",
            stderr_str(&out)
        );
        assert!(
            !stderr_str(&out).contains("disabled on this tool surface"),
            "args={extra_args:?}, stderr={}",
            stderr_str(&out)
        );
    }
}

#[test]
fn apply_help_accepts_writable_dir_and_read_only_host_flags() {
    let ws = TempDirGuard::new("apply-help-dir-flags");
    let dir = ws.path().to_string_lossy().into_owned();

    for args in [
        ["--writable-dir", dir.as_str(), "apply_edits", "--help"].as_slice(),
        [
            "--read-only",
            "--writable-dir",
            dir.as_str(),
            "apply",
            "--help",
        ]
        .as_slice(),
        [
            "--read-only",
            "--writable-dir",
            dir.as_str(),
            "apply_edits",
            "--help",
        ]
        .as_slice(),
        [
            "--tools",
            "batch_search",
            "--writable-dir",
            dir.as_str(),
            "apply",
            "--help",
        ]
        .as_slice(),
    ] {
        let out = run_bin(args, Some(ws.path()), None);
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?}, stdout={}, stderr={}",
            stdout_str(&out),
            stderr_str(&out)
        );
        assert!(
            stdout_str(&out).contains("Usage: agyrs apply"),
            "args={args:?}, stdout={}",
            stdout_str(&out)
        );
    }

    let non_apply = run_bin(
        &["--writable-dir", &dir, "search", "--help"],
        Some(ws.path()),
        None,
    );
    assert_eq!(
        non_apply.status.code(),
        Some(2),
        "non-apply subcommand with --writable-dir must exit 2: stderr={}",
        stderr_str(&non_apply)
    );
}

#[test]
fn fail_closed_bool_env_switches_and_yes_scrub_env() {
    let ws = TempDirGuard::new("bool-env-fail-closed");
    for (var, val) in [
        ("AGYRS_SHELL_SCRUB_ENV", "banana"),
        ("AGYRS_SHELL_REQUIRE_CWD", "maybe"),
        ("AGYRS_ALLOW_OUTSIDE_CWD", "nah"),
    ] {
        let out = run_bin_with_env(&["mcp"], Some(ws.path()), Some(b""), &[(var, val)], &[]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{var}={val} must fail closed with exit 2; stderr={}",
            stderr_str(&out)
        );
        assert!(
            stderr_str(&out).contains(var),
            "error must name {var}: {}",
            stderr_str(&out)
        );
    }

    // `--help` remains callable even when unrelated or app env flags are invalid.
    let help = run_bin_with_env(
        &["--help"],
        Some(ws.path()),
        None,
        &[
            ("AGYRS_SHELL_SCRUB_ENV", "banana"),
            ("AGYRS_SESSION_IPC", "banana"),
        ],
        &[],
    );
    assert_eq!(help.status.code(), Some(0));

    // `AGYRS_SHELL_SCRUB_ENV=yes` actually scrubs credential-shaped env vars.
    let state = TempDirGuard::new("mcp-scrub-state");
    let mut cmd = sandboxed_bin_cmd(state.path());
    cmd.args(["mcp", "--workspace", &ws.path().to_string_lossy()])
        .current_dir(ws.path())
        .env("AGYRS_SHELL_SCRUB_ENV", "yes")
        .env("OPENAI_API_KEY", "sk-audit-secret-1234")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn mcp scrub check");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let wire = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"pwsh","command":"if ($env:OPENAI_API_KEY) { $env:OPENAI_API_KEY } else { 'SCRUBBED' }"}}}"#,
        "\n"
    );
    stdin.write_all(wire.as_bytes()).expect("write wire");
    stdin.flush().expect("flush wire");
    let mut reader = std::io::BufReader::new(stdout);
    let mut lines = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).expect("read mcp line");
        lines.push(serde_json::from_str::<Value>(&line).expect("valid json"));
    }
    drop(stdin);
    let status = child.wait().expect("wait mcp scrub");
    assert_eq!(status.code(), Some(0));
    assert!(lines[1]["result"].get("isError").is_none(), "{}", lines[1]);
    let exec_text = lines[1]["result"]["content"][0]["text"]
        .as_str()
        .expect("exec text");
    assert!(
        exec_text.contains("SCRUBBED") && !exec_text.contains("sk-audit-secret-1234"),
        "AGYRS_SHELL_SCRUB_ENV=yes must scrub secret: {exec_text}"
    );
}

#[test]
fn test_processes_isolate_state_dirs_and_clear_inherited_ipc() {
    let fake_host = TempDirGuard::new("fake-host");
    let fake_audit = fake_host
        .path()
        .join("localappdata/agyrs-shell/audit.jsonl");
    let fake_ipc = fake_host.path().join("ipc/session-999999.json");
    std::fs::create_dir_all(fake_audit.parent().expect("audit parent")).expect("mkdir audit");
    std::fs::create_dir_all(fake_ipc.parent().expect("ipc parent")).expect("mkdir ipc");
    let sentinel_audit = b"sentinel-audit-entry\n";
    let sentinel_ipc = br#"{"version":1,"pid":999999,"endpoint":"\\\\.\\pipe\\sentinel-bogus","token":"sentinel"}"#;
    std::fs::write(&fake_audit, sentinel_audit).expect("write sentinel audit");
    std::fs::write(&fake_ipc, sentinel_ipc).expect("write sentinel ipc");

    let sandbox = TempDirGuard::new("isolated-state");
    let mut cmd = sandboxed_bin_cmd(fake_host.path());
    cmd.env("AGYRS_IPC_ENDPOINT", r"\\.\pipe\poisoned-endpoint")
        .env("AGYRS_IPC_TOKEN", "poisoned-token");
    configure_sandbox_env(&mut cmd, sandbox.path());
    let envs: std::collections::HashMap<_, _> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|x| x.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        envs.get("LOCALAPPDATA").and_then(|v| v.as_deref()),
        Some(
            sandbox
                .path()
                .join("localappdata")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        envs.get("AGYRS_IPC_DIR").and_then(|v| v.as_deref()),
        Some(sandbox.path().join("ipc").to_string_lossy().as_ref())
    );
    assert_eq!(envs.get("AGYRS_IPC_ENDPOINT"), Some(&None));
    assert_eq!(envs.get("AGYRS_IPC_TOKEN"), Some(&None));

    let ws = TempDirGuard::new("isolated-ws");
    std::fs::write(ws.path().join("subject.txt"), "before\n").expect("write subject");
    let wire = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"exec","arguments":{"command":"echo sandbox-exec"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"apply_edits","arguments":{"edits":[{"path":"subject.txt","target":"before","replacement":"after"}],"verify":"echo inline-verify-ok"}}}"#,
        "\n"
    );
    let mut child = cmd
        .args(["mcp", "--ipc", "--workspace", &ws.path().to_string_lossy()])
        .current_dir(ws.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sandboxed mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    stdin.write_all(wire.as_bytes()).expect("write wire");
    stdin.flush().expect("flush wire");
    let mut reader = std::io::BufReader::new(stdout);
    let mut replies = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).expect("read mcp line");
        replies.push(serde_json::from_str::<Value>(&line).expect("valid json"));
    }
    let discovery = format!("session-{}.json", child.id());
    assert!(sandbox.path().join("ipc").join(&discovery).is_file());
    assert!(!fake_host.path().join("ipc").join(&discovery).exists());
    drop(stdin);
    let status = child.wait().expect("wait sandboxed mcp");
    assert_eq!(status.code(), Some(0));
    let exec_reply = replies
        .iter()
        .find(|r| r["id"] == json!(2))
        .expect("exec reply");
    let edit_reply = replies
        .iter()
        .find(|r| r["id"] == json!(3))
        .expect("apply_edits reply");
    assert!(
        exec_reply["result"].get("isError").is_none(),
        "{exec_reply}"
    );
    assert_eq!(
        edit_reply["result"]["isError"],
        json!(false),
        "{edit_reply}"
    );

    assert_eq!(
        edit_reply["result"]["structuredContent"]["verify_status"], "passed",
        "{edit_reply}"
    );
    assert_eq!(
        std::fs::read(ws.path().join("subject.txt")).unwrap(),
        b"after\n"
    );
    assert_eq!(
        std::fs::read(&fake_audit).expect("read fake audit"),
        sentinel_audit,
        "fake host audit.jsonl must remain untouched"
    );
    assert_eq!(
        std::fs::read(&fake_ipc).expect("read fake ipc"),
        sentinel_ipc,
        "fake host ipc discovery must remain untouched"
    );
    let sandbox_audit = sandbox.path().join("localappdata/agyrs-shell/audit.jsonl");
    let audit_text = std::fs::read_to_string(&sandbox_audit).expect("sandbox audit.jsonl created");
    let records: Vec<Value> = audit_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid audit record"))
        .collect();
    for (tool, command) in [
        ("exec", "echo sandbox-exec"),
        ("apply_edits.verify", "echo inline-verify-ok"),
    ] {
        assert!(
            records.iter().any(|r| r["tool"] == tool
                && r["command"] == command
                && r["phase"] == "finish"
                && r["exit_code"] == 0),
            "missing successful {tool} audit entry: {audit_text}"
        );
    }
}
