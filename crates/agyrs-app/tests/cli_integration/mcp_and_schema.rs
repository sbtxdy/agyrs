use super::*;

const OUTPUT_ENV: &[&str] = &[
    "AGYRS_HOST_PROFILE",
    "AGYRS_OUTPUT_PROFILE",
    "AGYRS_OUTPUT_DEDUP",
    "AGYRS_READ_EXPAND",
    "AGYRS_MAX_INLINE_BYTES",
];

#[test]
fn schema_codex_host_and_qualified_names_follow_the_plugin_and_explicit_filters() {
    let schema = |args: &[&str], settings: &[(&str, &str)]| {
        let out = run_bin_with_env(args, None, None, settings, OUTPUT_ENV);
        assert!(out.status.success(), "{args:?}: {}", stderr_str(&out));
        serde_json::from_slice::<Value>(&out.stdout).expect("schema JSON")
    };
    let all = schema(
        &["schema", "--host", "codex"],
        &[("AGYRS_HOST_PROFILE", "generic")],
    );
    let tools = all["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 20);
    let tool = |name: &str| {
        tools
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("tool")
    };
    assert_eq!(
        tool("read_slices")["inputSchema"]["properties"]["max_chars"]["maximum"],
        32768
    );
    assert_eq!(
        tool("read_slices")["_meta"]["anthropic/maxResultSizeChars"],
        32768
    );
    assert_eq!(
        tool("analyze")["_meta"]["anthropic/maxResultSizeChars"],
        16384
    );
    assert!(
        tool("exec")["inputSchema"]["properties"]
            .get("foreground_wait_ms")
            .is_some()
    );
    assert_eq!(
        schema(&["schema", "mcp__agyrs__job_wait"], &[]),
        *tool("job_wait")
    );
    assert_eq!(
        schema(
            &["schema", "mcp__agyrs__inspect", "--host=codex", "--pretty"],
            &[]
        ),
        *tool("inspect")
    );
    assert_eq!(
        schema(&["schema", "mcp__agyrs__job_write"], &[]),
        *tool("job_write")
    );
    assert!(
        tool("job_write")["_meta"]
            .get("anthropic/alwaysLoad")
            .is_none()
    );
    assert_eq!(tool("job_write")["annotations"]["readOnlyHint"], false);
    assert_eq!(
        tool("job_start")["inputSchema"]["properties"]["interactive"]["type"],
        "boolean"
    );
    let filtered = schema(&["schema", "--host=codex", "--tools", "exec", "exec"], &[]);
    assert!(
        filtered["inputSchema"]["properties"]
            .get("foreground_wait_ms")
            .is_none()
    );
    let limited = schema(
        &["schema", "--host", "codex", "read_slices"],
        &[("AGYRS_MAX_INLINE_BYTES", "4096")],
    );
    assert_eq!(
        limited["inputSchema"]["properties"]["max_chars"]["maximum"],
        4096
    );
    let legacy = schema(
        &["schema", "--host=codex", "read_slices"],
        &[("AGYRS_READ_EXPAND", "off")],
    );
    assert_eq!(
        legacy["inputSchema"]["properties"]["max_chars"]["maximum"],
        16384
    );
    let agy = schema(
        &["schema", "--host=antigravity", "--eager-tools=exec", "exec"],
        &[("AGYRS_HOST_PROFILE", "codex")],
    );
    assert!(agy.get("_meta").is_none());
    let skills = schema(&["schema", "--host", "antigravity", "--skills"], &[]);
    assert!(
        skills["skills"]["agyrs-code-intel"]["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    for args in [
        &[
            "schema",
            "--host",
            "codex",
            "--profile",
            "code",
            "mcp__agyrs__job_wait",
        ][..],
        &["schema", "--read-only", "mcp__agyrs__apply_edits"],
        &["schema", "--tools=exec", "mcp__agyrs__job_wait"],
        &["schema", "--host=codex", "--skills", "mcp__agyrs__exec"],
        &["schema", "--host=codex", "--host=generic"],
        &["schema", "--host"],
        &["schema", "--host=unknown"],
        &["schema", "--", "--host=codex"],
        &["mcp", "--host", "codex"],
    ] {
        let out = run_bin_with_env(args, None, None, &[], OUTPUT_ENV);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr_str(&out));
    }
}

#[test]
fn schema_and_mcp_reject_invalid_adaptive_switches() {
    for flag in ["AGYRS_OUTPUT_DEDUP", "AGYRS_READ_EXPAND"] {
        for command in ["schema", "mcp"] {
            let out = run_bin_with_env(&[command], None, None, &[(flag, "maybe")], OUTPUT_ENV);
            assert_eq!(out.status.code(), Some(2));
            assert!(stderr_str(&out).contains(flag));
        }
    }
}

#[tokio::test]
async fn codex_adaptive_switches_separate_text_dedup_from_complete_read_expansion() {
    use agyrs_mcp::ipc::{MAX_IPC_FRAME_BYTES, read_bounded_ndjson_line_buf, write_ndjson_value};
    use tokio::io::BufReader;
    use tokio::time::{Duration, timeout};

    let workspace = TempDirGuard::new("adaptive-read");
    let root = workspace.path();
    let source = format!("{}\n", "a".repeat(35)).repeat(1200);
    std::fs::write(root.join("input.txt"), &source).expect("read fixture");
    for (adaptive, dedup, expand) in [
        (true, true, true),
        (true, false, true),
        (true, true, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let state = TempDirGuard::new("adaptive-state");
        let mut command = tokio::process::Command::from(sandboxed_bin_cmd(state.path()));
        for name in OUTPUT_ENV {
            command.env_remove(name);
        }
        command
            .env("AGYRS_HOT_RELOAD", "0")
            .env("AGYRS_LSP_DISABLE", "1");
        if adaptive {
            command.env("AGYRS_OUTPUT_PROFILE", "adaptive");
        }
        if dedup != adaptive {
            command.env("AGYRS_OUTPUT_DEDUP", if dedup { "1" } else { "0" });
        }
        if expand != adaptive {
            command.env("AGYRS_READ_EXPAND", if expand { "true" } else { "false" });
        }
        let mut child = command
            .current_dir(root)
            .args([
                "mcp",
                "--profile",
                "code",
                "--tools",
                "read_slices,apply_edits",
                "--workspace",
            ])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("MCP child");
        let mut input = child.stdin.take().expect("stdin");
        let mut replies = BufReader::new(child.stdout.take().expect("stdout"));
        let read = |end| json!({"name":"read_slices", "arguments":{"cwd":root, "slices":[{"path":"input.txt", "start_line":1, "end_line":end}]}});
        let mut limited = read(1200);
        limited["arguments"]["max_chars"] = json!(14000);
        let requests = [
            (
                "initialize",
                json!({"protocolVersion":"2025-11-25", "capabilities":{}, "clientInfo":{"name":"codex", "version":"1"}}),
            ),
            ("tools/list", json!({})),
            ("tools/call", read(1)),
            ("tools/call", read(720)),
            ("tools/call", read(1200)),
            ("tools/call", limited),
            (
                "tools/call",
                json!({"name":"apply_edits", "arguments":{"cwd":root, "format":true, "edits":[{"path":"input.txt", "target":"a", "replacement":"b"}]}}),
            ),
        ];
        let mut results = Vec::new();
        for (id, (method, params)) in requests.into_iter().enumerate() {
            let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
            write_ndjson_value(&mut input, &request)
                .await
                .expect("request");
            let line = timeout(
                Duration::from_secs(30),
                read_bounded_ndjson_line_buf(&mut replies, MAX_IPC_FRAME_BYTES),
            )
            .await
            .expect("timely reply")
            .expect("read")
            .expect("reply");
            let mut reply: Value = serde_json::from_str(&line).expect("MCP JSON");
            assert_eq!(reply["id"], id);
            assert!(reply.get("error").is_none(), "{reply}");
            results.push(reply["result"].take());
            if method == "initialize" {
                let ready = json!({"jsonrpc":"2.0", "method":"notifications/initialized"});
                write_ndjson_value(&mut input, &ready)
                    .await
                    .expect("initialized");
            }
        }
        drop(input);
        assert!(
            timeout(Duration::from_secs(45), child.wait())
                .await
                .expect("MCP shutdown")
                .expect("exit")
                .success()
        );
        let cap = if expand { 32768 } else { 16384 };
        let tools = results[1]["tools"].as_array().expect("tools");
        let slices = tools
            .iter()
            .find(|tool| tool["name"] == "read_slices")
            .expect("read_slices");
        assert_eq!(
            slices["inputSchema"]["properties"]["max_chars"]["maximum"],
            cap
        );
        let short = &results[2];
        assert_eq!(short["isError"], false);
        let body = short["structuredContent"]["text"]
            .as_str()
            .expect("structured body");
        assert!(body.contains("1:aaa"));
        assert_eq!(
            short["content"][0]["text"],
            if dedup {
                "See structuredContent.text"
            } else {
                body
            }
        );
        let long = &results[3];
        assert_eq!(long["isError"], false);
        assert!(long.to_string().len() <= cap);
        let data = &long["structuredContent"];
        assert_eq!(data["complete"], expand);
        assert_eq!(
            data["text"]
                .as_str()
                .expect("long read")
                .lines()
                .any(|line| line.starts_with("720:aaa")),
            expand
        );
        if expand {
            assert!(long.to_string().len() > 24 * 1024);
        } else {
            assert_eq!(data["cursor"]["tool"], "read_slices");
        }
        let paged = &results[4];
        assert_eq!(paged["isError"], false);
        assert!(paged.to_string().len() <= cap.min(24 * 1024));
        assert_eq!(paged["structuredContent"]["complete"], false);
        let cursor = &paged["structuredContent"]["cursor"];
        assert_eq!(cursor["tool"], "read_slices");
        let pending = &cursor["arguments"]["slices"][0];
        assert_eq!(
            pending["expected_rev"],
            agyrs_core::rev::content_rev(&source)
        );
        assert_eq!(pending["end_line"], 1200);
        assert!(pending["start_line"].as_u64().is_some_and(|line| line > 1));
        let limited = &results[5];
        assert_eq!(limited["isError"], false);
        assert_eq!(
            limited["structuredContent"]["cursor"]["tool"],
            "read_slices"
        );
        assert!(limited["structuredContent"]["cursor"]["arguments"]["cwd"].is_string());
        assert!(limited.to_string().len() <= cap.min(24 * 1024));
        if expand {
            let body = limited["structuredContent"]["text"]
                .as_str()
                .expect("limited read");
            assert!(body.len() > 12 * 1024 && body.chars().count() <= 14000);
            assert_eq!(limited["content"][0]["text"], "See structuredContent.text");
        }
        let denied = &results[6];
        assert_eq!(denied["isError"], true);
        assert_eq!(denied["structuredContent"]["write"], "none");
        assert!(
            denied["content"][0]["text"]
                .as_str()
                .expect("error")
                .contains("Command execution is disabled")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("input.txt")).expect("unchanged"),
            source
        );
    }
}

#[test]
fn mcp_default_and_explicit_subcommand_remain_compatible() {
    let wire = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"it","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        "\n",
    );

    // Default (no subcommand) still runs MCP with all registered tools.
    let def_out = run_bin(&[], None, Some(wire.as_bytes()));
    assert_eq!(
        def_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&def_out)
    );
    let def_lines: Vec<Value> = stdout_str(&def_out)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json"))
        .collect();
    assert_eq!(def_lines.len(), 2);
    let def_tools = def_lines[1]["result"]["tools"].as_array().expect("tools");
    assert_eq!(def_tools.len(), 15);
    for name in [
        "inspect",
        "code_actions",
        "trace",
        "verify_delta",
        "changes",
    ] {
        let tool = def_tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_ne!(tool["_meta"]["anthropic/alwaysLoad"], true);
    }

    // Explicit `mcp --tools quick_outline,read_slices` registers only those 2 tools.
    let mcp_out = run_bin(
        &["mcp", "--tools", "quick_outline,read_slices"],
        None,
        Some(wire.as_bytes()),
    );
    assert_eq!(
        mcp_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&mcp_out)
    );
    let mcp_lines: Vec<Value> = stdout_str(&mcp_out)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json"))
        .collect();
    let tools = mcp_lines[1]["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "quick_outline");
    assert_eq!(tools[1]["name"], "read_slices");
}

#[test]
fn schema_subcommand_end_to_end() {
    let all = run_bin(&["schema"], None, None);
    assert_eq!(all.status.code(), Some(0), "stderr: {}", stderr_str(&all));
    let all_stdout = stdout_str(&all);
    let trimmed_all = all_stdout.trim_end_matches(['\r', '\n']);
    assert!(
        !trimmed_all.contains('\n'),
        "default `agyrs schema` must emit single-line compact JSON: {all_stdout}"
    );
    let parsed_all: Value = serde_json::from_str(trimmed_all).expect("valid schema json");
    let tools = parsed_all["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 15);
    assert_eq!(tools[0]["name"], "batch_search");
    assert_eq!(tools[0]["cli_subcommand"], "search");

    let by_mcp = run_bin(&["schema", "batch_search"], None, None);
    assert_eq!(
        by_mcp.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&by_mcp)
    );
    let parsed_mcp: Value = serde_json::from_str(stdout_str(&by_mcp).trim()).expect("mcp json");
    assert_eq!(parsed_mcp, tools[0]);

    let by_cli_pretty = run_bin(&["schema", "search", "--pretty"], None, None);
    assert_eq!(
        by_cli_pretty.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&by_cli_pretty)
    );
    let pretty_stdout = stdout_str(&by_cli_pretty);
    assert!(
        pretty_stdout.lines().count() > 5,
        "--pretty must emit multi-line indented JSON: {pretty_stdout}"
    );
    let parsed_cli: Value = serde_json::from_str(&pretty_stdout).expect("pretty json");
    assert_eq!(parsed_cli, tools[0]);

    let explicit_job = run_bin(&["schema", "--tools", "job_wait", "job_wait"], None, None);
    assert_eq!(
        explicit_job.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&explicit_job)
    );
    let parsed_job: Value =
        serde_json::from_str(stdout_str(&explicit_job).trim()).expect("job json");
    assert_eq!(parsed_job["name"], "job_wait");

    let help = run_bin(&["schema", "--help"], None, None);
    assert_eq!(help.status.code(), Some(0));
    let help_out = stdout_str(&help);
    assert!(help_out.contains("Usage: agyrs schema"), "{help_out}");
    assert!(help_out.contains("--pretty"), "{help_out}");

    let unk = run_bin(&["schema", "unknown_tool_xyz"], None, None);
    assert_eq!(unk.status.code(), Some(2));
    let unk_err = stderr_str(&unk);
    for token in [
        "batch_search",
        "apply_edits",
        "quick_outline",
        "read_slices",
        "checkpoint",
        "changes",
        "analyze",
        "exec",
        "exec_batch",
        "log_read",
    ] {
        assert!(
            unk_err.contains(token),
            "unknown tool error missing valid name '{token}': {unk_err}"
        );
    }

    for (demoted, expected_cli) in [
        ("diff_impact", "agyrs diff-impact --help"),
        ("dep-graph", "agyrs dep-graph --help"),
    ] {
        let moved = run_bin(&["schema", demoted], None, None);
        assert_eq!(moved.status.code(), Some(2), "{demoted}");
        let err = stderr_str(&moved);
        assert!(
            err.contains("moved to CLI") && err.contains(expected_cli),
            "{demoted}: {err}"
        );
    }

    let extra = run_bin(&["schema", "search", "outline"], None, None);
    assert_eq!(extra.status.code(), Some(2));
    assert!(
        stderr_str(&extra)
            .to_ascii_lowercase()
            .contains("unexpected")
            && stderr_str(&extra).contains("outline"),
        "{}",
        stderr_str(&extra)
    );

    let bad_flag = run_bin(&["schema", "--unknown"], None, None);
    assert_eq!(bad_flag.status.code(), Some(2));
}

#[test]
fn mcp_resources_protocol_end_to_end() {
    let ws = TempDirGuard::new("mcp-resources");
    std::fs::write(ws.path().join("README.md"), "# MCP Resources E2E\n").expect("write readme");

    let wire = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"it","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"resources/templates/list"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"skill://agyrs-code-intel/SKILL.md"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"agyrs://snapshot"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"skill://../AGENTS.md"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":7,"method":"resources/read","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"skill://agyrs-recon/SKILL.md"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"file:///C:/sample.txt"}}"#,
        "\n",
    );

    let out = run_bin(
        &["mcp", "--profile", "code"],
        Some(ws.path()),
        Some(wire.as_bytes()),
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));
    let replies: Vec<Value> = stdout_str(&out)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json line"))
        .collect();
    assert_eq!(replies.len(), 9, "replies: {replies:?}");

    let by_id = |id: i64| -> &Value {
        replies
            .iter()
            .find(|r| r["id"] == json!(id))
            .unwrap_or_else(|| panic!("missing reply id {id}"))
    };

    assert_eq!(
        by_id(1)["result"]["capabilities"]["resources"],
        json!({"subscribe": false, "listChanged": false})
    );
    assert_eq!(
        by_id(1)["result"]["capabilities"]["prompts"],
        json!({"listChanged": false})
    );
    let listed_uris: Vec<&str> = by_id(2)["result"]["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert_eq!(
        listed_uris,
        vec![
            "skill://agyrs-code-intel/SKILL.md",
            "skill://agyrs-edit-shell/SKILL.md",
        ]
    );
    assert_eq!(by_id(3)["result"]["resourceTemplates"], json!([]));
    assert!(
        by_id(4)["result"]["contents"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("agyrs-code-intel"))
    );
    assert_eq!(by_id(5)["error"]["code"], -32002);
    assert_eq!(by_id(6)["error"]["code"], -32002);
    assert_eq!(by_id(7)["error"]["code"], -32602);
    assert_eq!(by_id(8)["error"]["code"], -32002);
    assert_eq!(by_id(9)["error"]["code"], -32002);
    assert!(
        by_id(9)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read_slices")
    );
}

#[test]
fn schema_supports_prefixed_aliases_and_inline_pretty_flags() {
    let by_prefixed = run_bin(&["schema", "agyrs_agyrs_batch_search"], None, None);
    assert_eq!(
        by_prefixed.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&by_prefixed)
    );
    let parsed: Value =
        serde_json::from_str(stdout_str(&by_prefixed).trim()).expect("prefixed json");
    assert_eq!(parsed["name"], "batch_search");

    let pretty_true = run_bin(&["schema", "agyrs_agyrs_exec", "--pretty=true"], None, None);
    assert_eq!(
        pretty_true.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&pretty_true)
    );
    let pretty_out = stdout_str(&pretty_true);
    assert!(pretty_out.lines().count() > 5, "{pretty_out}");
    let pretty_json: Value = serde_json::from_str(&pretty_out).expect("pretty json");
    assert_eq!(pretty_json["name"], "exec");

    let pretty_false = run_bin(&["schema", "batch_search", "--pretty=false"], None, None);
    assert_eq!(
        pretty_false.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&pretty_false)
    );
    assert!(
        !stdout_str(&pretty_false)
            .trim_end_matches(['\r', '\n'])
            .contains('\n')
    );

    let bad_pretty = run_bin(&["schema", "batch_search", "--pretty=maybe"], None, None);
    assert_eq!(bad_pretty.status.code(), Some(2));
}

#[test]
fn unified_disabled_and_retired_tools_return_is_error_with_cli_hint() {
    let ws = TempDirGuard::new("unified-disabled-tools");
    let wire = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"apply_edits","arguments":{"edits":[]}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"exec","arguments":{"command":"echo hi"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"doctor","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"port_listeners","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"file_locks","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"diff_impact","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"dep_graph","arguments":{"paths":["."]}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"symbol_refs","arguments":{"symbol":"ok"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"repo_map","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"pack_context","arguments":{"paths":["."]}}}"#,
        "\n",
    );
    let out = run_bin(
        &[
            "mcp",
            "--read-only",
            "--workspace",
            &ws.path().to_string_lossy(),
        ],
        Some(ws.path()),
        Some(wire.as_bytes()),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr_str(&out));
    let replies: Vec<Value> = stdout_str(&out)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json"))
        .collect();
    for (id, expected_hint) in [
        (2, "apply_edits"),
        (3, "exec"),
        (4, "agyrs doctor --json"),
        (6, "agyrs port-listeners <PORT> --json"),
        (7, "agyrs file-locks <PATH> --json"),
        (8, "agyrs diff-impact"),
        (9, "agyrs dep-graph"),
        (10, "agyrs refs"),
        (11, "agyrs repo-map"),
        (12, "agyrs pack"),
    ] {
        let reply = replies
            .iter()
            .find(|r| r["id"] == json!(id))
            .expect("reply");
        assert!(
            reply.get("error").is_none(),
            "disabled/retired tool id={id} should not emit JSON-RPC error: {reply}"
        );
        assert_eq!(reply["result"]["isError"], json!(true), "id={id}: {reply}");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        assert!(
            text.contains(expected_hint),
            "id={id} expected {expected_hint:?} in {text:?}"
        );
    }

    std::fs::write(ws.path().join("lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");
    for args in [
        ["diff_impact", "--help"].as_slice(),
        &["dep_graph", "--help"],
        &["--read-only", "diff-impact", "--help"],
        &["--read-only", "dep-graph", "--help"],
        &["--read-only", "dep-graph", "lib.rs"],
    ] {
        let out = run_bin(args, Some(ws.path()), None);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr_str(&out));
    }
    let shell_reject = run_bin(
        &["--profile", "shell", "diff-impact"],
        Some(ws.path()),
        None,
    );
    assert_eq!(shell_reject.status.code(), Some(2));
    assert!(stderr_str(&shell_reject).contains("belongs to the code engine"));
}
