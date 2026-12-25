use super::*;

fn create_junction(link: &Path, target: &Path) {
    let out = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("spawn mklink /J");
    assert!(
        out.status.success(),
        "mklink /J failed: {} {}",
        stdout_str(&out),
        stderr_str(&out)
    );
}

#[test]
fn hook_post_tool_handles_multi_root_oversized_payload_and_junction_subdir() {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    let base = TempDirGuard::new("hook-post-tool-e2e");
    let root_a = base.path().join("root-a");
    let root_b = base.path().join("root-b");
    let ext = base.path().join("ext-target");
    let ipc_dir = TempDirGuard::new("hook-post-tool-rt");
    std::fs::create_dir_all(root_a.join("src")).expect("mkdir root_a/src");
    std::fs::create_dir_all(root_b.join("src")).expect("mkdir root_b/src");
    std::fs::create_dir_all(&ext).expect("mkdir ext");

    let junc = root_b.join("junc_sub");
    create_junction(&junc, &ext);

    std::fs::write(
        root_a.join("src/only_a.rs"),
        "pub fn only_in_a_marker() -> i32 { 1 }\n",
    )
    .expect("write only_a.rs");
    std::fs::write(
        root_b.join("src/only_b.rs"),
        "pub fn before_b_hook_v1() -> i32 { 10 }\n",
    )
    .expect("write only_b.rs");
    std::fs::write(
        ext.join("junc_file.rs"),
        "pub fn before_junc_hook_v1() -> i32 { 20 }\n",
    )
    .expect("write junc_file.rs");

    let state = TempDirGuard::new("junc-hook-state");
    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc"])
        .current_dir(&root_a)
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ipc host");

    let mut host_stdin = host.stdin.take().expect("host stdin");
    let mut host_stdout = BufReader::new(host.stdout.take().expect("host stdout"));

    let mut rpc = |msg: Value, expect_reply: bool| -> Option<Value> {
        let line = format!("{msg}\n");
        host_stdin
            .write_all(line.as_bytes())
            .expect("write rpc line");
        host_stdin.flush().expect("flush rpc line");
        if !expect_reply {
            return None;
        }
        let mut resp_line = String::new();
        host_stdout
            .read_line(&mut resp_line)
            .expect("read rpc reply");
        Some(serde_json::from_str(&resp_line).expect("parse rpc reply"))
    };

    let init = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "hook-e2e", "version": "1.0"}
            }
        }),
        true,
    )
    .expect("init reply");
    assert!(init.get("result").is_some(), "init failed: {init}");
    rpc(
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        false,
    );

    let disc_path = ipc_dir.path().join(format!("session-{}.json", host.id()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !disc_path.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(disc_path.is_file(), "expected discovery file");

    // Warm both root_a and root_b, plus AST cache for `root_b/junc_sub/junc_file.rs`.
    let _ = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": root_a,
                    "queries": [{"type": "text", "pattern": "only_in_a_marker"}]
                }
            }
        }),
        true,
    );
    let _ = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": root_b,
                    "queries": [{"type": "text", "pattern": "before_b_hook_v1"}]
                }
            }
        }),
        true,
    );
    let outline_warm = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "quick_outline",
                "arguments": {
                    "cwd": root_b,
                    "paths": ["junc_sub/junc_file.rs"]
                }
            }
        }),
        true,
    )
    .expect("outline warm");
    let warm_text = outline_warm["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(warm_text.contains("before_junc_hook_v1"), "{warm_text}");

    let canon_b = std::fs::canonicalize(&root_b)
        .unwrap_or_else(|_| root_b.clone())
        .to_string_lossy()
        .into_owned();
    let roots_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < roots_deadline {
        if let Ok(raw) = std::fs::read_to_string(&disc_path)
            && raw.contains(&canon_b)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    let ipc = ipc_dir.path().to_str().expect("UTF-8 ipc dir");
    let run_hook = |payload: &[u8]| {
        let out = run_bin_with_env(
            &["hook-post-tool"],
            Some(&root_a),
            Some(payload),
            &[("AGYRS_IPC_DIR", ipc)],
            &["AGYRS_NO_IPC"],
        );
        assert_eq!(out.status.code(), Some(0), "{}", stderr_str(&out));
        assert_eq!(stdout_str(&out).trim(), "{}");
        assert!(stderr_str(&out).is_empty(), "{}", stderr_str(&out));
    };

    // 1. Multi-root relative Path without cwd resolves to root_b by probing disk existence.
    std::fs::write(
        root_b.join("src/only_b.rs"),
        "pub fn after_multi_root_hook_v2() -> i32 { 11 }\n",
    )
    .expect("update only_b.rs v2");
    let multi_payload = json!({
        "workspacePaths": [root_a, root_b],
        "toolCall": {"name": "edit_file", "args": {"Path": "src/only_b.rs"}}
    })
    .to_string();
    run_hook(multi_payload.as_bytes());
    let res_multi = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": root_b,
                    "queries": [{"type": "text", "pattern": "after_multi_root_hook_v2"}]
                }
            }
        }),
        true,
    )
    .expect("search v2");
    let multi_text = res_multi["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        multi_text.contains("after_multi_root_hook_v2"),
        "multi-root relative hook should invalidate root_b: {multi_text}"
    );

    // 2. Oversized >8 MiB truncated JSON payload triggers scanner fallback and invalidates target.
    std::fs::write(
        root_b.join("src/only_b.rs"),
        "pub fn after_oversized_hook_v3() -> i32 { 12 }\n",
    )
    .expect("update only_b.rs v3");
    let prefix = format!(
        "{{\"workspacePaths\":[{},{}],\"toolCall\":{{\"name\":\"write_file\",\"args\":{{\"note\":\"\\\"Path\\\": \\\"fake.rs\\\"\",\"TargetFile\":\"src\\\\only_b.rs\",\"CodeContent\":\"",
        json!(root_a.to_string_lossy().into_owned()),
        json!(root_b.to_string_lossy().into_owned()),
    );
    let mut oversized = String::with_capacity(8 * 1024 * 1024 + 256 * 1024);
    oversized.push_str(&prefix);
    oversized.extend(std::iter::repeat_n('x', 8 * 1024 * 1024 + 128 * 1024));
    run_hook(oversized.as_bytes());
    let res_over = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": root_b,
                    "queries": [{"type": "text", "pattern": "after_oversized_hook_v3"}]
                }
            }
        }),
        true,
    )
    .expect("search v3");
    let over_text = res_over["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        over_text.contains("after_oversized_hook_v3"),
        "oversized truncated hook should invalidate target: {over_text}"
    );

    // 3. Junction/symlink subdirectory inside repo invalidates AST cache without OS watcher event.
    std::fs::write(
        ext.join("junc_file.rs"),
        "pub fn after_junc_hook_v4() -> i32 { 21 }\n",
    )
    .expect("update junc_file.rs v4");
    let junc_payload = json!({
        "workspacePaths": [root_a, root_b],
        "toolCall": {"name": "write_file", "args": {"file_path": "junc_sub/junc_file.rs"}}
    })
    .to_string();
    run_hook(junc_payload.as_bytes());
    let res_junc = rpc(
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "quick_outline",
                "arguments": {
                    "cwd": root_b,
                    "paths": ["junc_sub/junc_file.rs"]
                }
            }
        }),
        true,
    )
    .expect("outline v4");
    let junc_text = res_junc["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        junc_text.contains("after_junc_hook_v4") && !junc_text.contains("before_junc_hook_v1"),
        "junction subdir hook should refresh AST cache: {junc_text}"
    );

    drop(host_stdin);
    let host_out = host.wait_with_output().expect("wait host exit");
    assert!(host_out.status.success(), "{}", stderr_str(&host_out));
    let _ = std::fs::remove_dir(&junc);
}

fn run_sandboxed_with_stdin(sandbox: &Path, args: &[&str], stdin_bytes: &[u8]) -> Output {
    let mut child = sandboxed_bin_cmd(sandbox)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {args:?}: {e}"));
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin_bytes)
        .expect("write stdin");
    child.wait_with_output().expect("wait child")
}

fn canonicalize_best_effort_path(path: &Path) -> PathBuf {
    let mut cur = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        cur = parent;
    }
}

fn wait_for_hook_policy(state: &Path, expected_dir: &Path) {
    let canon = canonicalize_best_effort_path(expected_dir);
    let expected_raw = canon.to_string_lossy();
    let expected = expected_raw.strip_prefix(r"\\?\").unwrap_or(&expected_raw);
    let policy_dir = state.join("plugin-data").join("hook-state");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let published = std::fs::read_dir(&policy_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("policy-"))
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .any(|contents| contents.replace("\\\\", "\\").contains(expected));
        if published {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hook policy was not published for {}",
            expected_dir.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn hook_codex_single_root_receipt_counts_unique_snapshots_and_can_be_silenced() {
    let ws = TempDirGuard::new("codex-receipt");
    let state = TempDirGuard::new("codex-receipt-state");
    let root = ws.path();
    let call = |phase: &str, id: &str, receipt: Option<&str>, success: bool| {
        let payload = json!({
            "cwd": root, "workspace_roots": [root], "session_id": "receipt",
            "hook_event_name": phase, "tool_name": "apply_patch", "tool_use_id": id,
            "tool_input": {"command": concat!(
                "*** Begin Patch\n*** Add File: A.txt\n+a\n*** Update File: ./a.txt\n@@\n-a\n+A\n",
                "*** Add File: B.txt\n+b\n*** End Patch\n"
            )},
            "tool_response": {"success": success}
        });
        let mut env = vec![(
            "AGYRS_PLUGIN_DATA",
            state.path().to_str().expect("state path"),
        )];
        if let Some(value) = receipt {
            env.push(("AGYRS_CODEX_PATCH_RECEIPT", value));
        }
        let out = run_bin_with_env(
            &["hook-codex", phase],
            Some(root),
            Some(payload.to_string().as_bytes()),
            &env,
            &["AGYRS_CODEX_PATCH_RECEIPT"],
        );
        assert!(out.status.success(), "{}", stderr_str(&out));
        serde_json::from_slice::<Value>(&out.stdout).expect("hook JSON")
    };
    assert_eq!(call("PreToolUse", "patch", None, true), json!({}));
    std::fs::write(root.join("A.txt"), "A\n").expect("write first file");
    std::fs::write(root.join("B.txt"), "b\n").expect("write second file");
    let failed = call("PostToolUse", "patch", Some("0"), false);
    assert!(failed.to_string().contains("host reported failure"));
    assert!(!failed.to_string().contains("checkpoint recorded"));
    let silent = call("PostToolUse", "patch", Some("0"), true);
    assert!(!silent.to_string().contains("checkpoint recorded"));
    assert!(!silent.to_string().contains("partial"));
    let replay = call("PostToolUse", "patch", None, true);
    let context = &replay["hookSpecificOutput"];
    assert_eq!(context["hookEventName"], "PostToolUse");
    assert_eq!(
        context["additionalContext"]
            .as_str()
            .expect("receipt")
            .lines()
            .next(),
        Some("[agyrs] t001 · 2 files · checkpoint recorded")
    );
    assert_eq!(call("PostToolUse", "patch", Some("1"), true), replay);
    let missing = call("PostToolUse", "other", Some("off"), true);
    assert!(missing.to_string().contains("partial patch checkpoint"));
}

#[test]
fn hook_codex_replays_a_multifile_patch_once_per_root_and_rolls_back() {
    use std::io::{BufRead, BufReader};

    let ws = TempDirGuard::new("codex-batch");
    let state = TempDirGuard::new("codex-batch-state");
    let root = ws.path();
    let nested = root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let real = root.join("real");
    std::fs::create_dir(&real).unwrap();
    create_junction(&root.join("linked"), &real);
    let original = b"\xef\xbb\xbfold\r\n";
    std::fs::write(root.join("A.txt"), original).unwrap();
    std::fs::write(root.join("B.txt"), b"\xff\xfeB\0").unwrap();
    let command = concat!(
        "*** Begin Patch\n*** Update File: A.txt\n@@\n-old\n+new\n",
        "*** Update File: A.txt.\n@@\n-new\n+newer\n",
        "*** Add File: real/F.txt\n+one\n*** Update File: linked/F.txt\n@@\n-one\n+two\n",
        "*** Update File: b.txt\n*** Move to: c.txt\n@@\n-B\n+C\n",
        "*** Add File: D.txt\n+d\n*** Add File: nested/sibling.txt\n+s\n*** End Patch\n",
    );
    let hook = |phase: &str, call: &str| {
        let mut payload = json!({
            "cwd": root, "workspace_roots": [root, nested], "session_id": "codex-batch",
            "hook_event_name": phase, "tool_name": "apply_patch", "tool_use_id": call,
            "tool_input": {"command": command}
        });
        if phase == "PostToolUse" {
            payload["tool_response"] = json!({"success":true});
        }
        let out = run_sandboxed_with_stdin(
            state.path(),
            &["hook-codex"],
            payload.to_string().as_bytes(),
        );
        assert!(out.status.success(), "{}", stderr_str(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(hook("PreToolUse", "patch-1"), json!({}));
    std::fs::write(root.join("A.txt"), b"newer\n").unwrap();
    std::fs::write(real.join("F.txt"), b"two\n").unwrap();
    // A repeated pre event must not replace the initial snapshot even after a partial write.
    assert_eq!(hook("PreToolUse", "patch-1"), json!({}));
    std::fs::rename(root.join("B.txt"), root.join("C.txt")).unwrap();
    std::fs::write(root.join("C.txt"), b"C\n").unwrap();
    std::fs::write(root.join("D.txt"), b"d\n").unwrap();
    std::fs::write(nested.join("sibling.txt"), b"s\n").unwrap();
    let missed = hook("PostToolUse", "wrong-id");
    assert!(missed.to_string().contains("partial"), "{missed}");
    let first = std::thread::scope(|threads| {
        let repeated = threads.spawn(|| hook("PostToolUse", "patch-1"));
        let first = hook("PostToolUse", "patch-1");
        let other = repeated.join().unwrap();
        assert!(!other.to_string().contains("partial"), "{other}");
        first
    });
    let report = first["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(report.matches("t001").count(), 2, "{report}");
    assert!(report.contains("nested"), "{report}");
    let repeated = hook("PostToolUse", "patch-1");
    assert!(!repeated.to_string().contains("partial"), "{repeated}");

    // Fresh process: exercise IPC forwarding and CLI flag parsing together.
    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc", "--workspace"])
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = host.stdin.take().unwrap();
    let mut output = BufReader::new(host.stdout.take().unwrap());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )
    .unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 1);
    let checkpoint = |args: &[&str]| {
        let out = sandboxed_bin_cmd(state.path())
            .args(["checkpoint", "--cwd"])
            .arg(root)
            .args(["--session-id", "codex-batch"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr_str(&out));
        stdout_str(&out)
    };
    let listed = checkpoint(&["list"]);
    assert!(
        listed.contains("t001") && !listed.contains("t002"),
        "{listed}"
    );
    let diff = checkpoint(&["diff", "last"]);
    for path in ["A.txt", "B.txt", "C.txt", "D.txt", "F.txt"] {
        assert!(diff.contains(path), "{diff}");
    }
    assert!(
        diff.lines()
            .any(|line| line.contains("B.txt -> ") && line.ends_with("C.txt")),
        "{diff}"
    );
    assert!(!diff.contains("sibling.txt"), "{diff}");
    let dry = checkpoint(&["rollback", "last", "--dry-run"]);
    let revision = dry
        .lines()
        .find_map(|line| line.strip_prefix("plan_rev: "))
        .unwrap();
    checkpoint(&["rollback", "last", "--plan-rev", revision]);
    drop(input);
    assert!(host.wait().unwrap().success());
    assert_eq!(std::fs::read(root.join("A.txt")).unwrap(), original);
    assert_eq!(std::fs::read(root.join("B.txt")).unwrap(), b"\xff\xfeB\0");
    assert!(!root.join("C.txt").exists());
    assert!(!root.join("D.txt").exists());
    assert!(!real.join("F.txt").exists());
    std::fs::remove_dir(root.join("linked")).unwrap();
    assert_eq!(std::fs::read(nested.join("sibling.txt")).unwrap(), b"s\n");
}

#[test]
fn hook_codex_truncated_response_uses_complete_patch_metadata() {
    let ws = TempDirGuard::new("codex-large-response");
    let state = TempDirGuard::new("codex-large-response-state");
    let root = ws.path();
    let nested = root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let mut event = json!({
        "cwd": root, "workspace_roots": [root, nested], "session_id": "codex-large",
        "hook_event_name": "PreToolUse", "tool_name": "apply_patch", "tool_use_id": "large",
        "tool_input": {"command": "*** Begin Patch\n*** Add File: A.txt\n+a\n*** Add File: nested/B.txt\n+b\n*** End Patch\n"}
    });
    let run = |raw: &str| {
        let out = run_sandboxed_with_stdin(state.path(), &["hook-codex"], raw.as_bytes());
        assert!(out.status.success(), "{}", stderr_str(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(run(&event.to_string()), json!({}));
    std::fs::write(root.join("A.txt"), b"a\n").unwrap();
    std::fs::write(nested.join("B.txt"), b"b\n").unwrap();
    event["hook_event_name"] = json!("PostToolUse");
    let mut raw = event.to_string();
    raw.pop();
    for partial in [r#"{"output":"unfinished"#, r#"{"success":fal"#] {
        let result = run(&format!("{raw},\"tool_response\":{partial}"));
        let output = &result["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PostToolUse", "{result}");
        let report = output["additionalContext"].as_str().unwrap();
        assert!(
            report.contains("partial") && !report.contains("t001"),
            "{report}"
        );
    }
    raw.push_str(",\"tool_response\":{\"success\":true,\"output\":\"");
    raw.extend(std::iter::repeat_n('x', 8 * 1024 * 1024 - raw.len()));
    let result = run(&raw);
    let output = &result["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], "PostToolUse", "{result}");
    let report = output["additionalContext"].as_str().unwrap();
    assert_eq!(report.matches("t001").count(), 2, "{report}");
    let retry = run(&event.to_string());
    assert_eq!(retry["hookSpecificOutput"]["additionalContext"], report);
}

#[test]
fn hook_codex_retains_pending_on_unconfirmed_post_and_rejects_retargeted_junction() {
    let ws = TempDirGuard::new("codex-retarget");
    let state = TempDirGuard::new("codex-retarget-state");
    let root = ws.path();
    let link = root.join("linked");
    let original = root.join("original");
    let other = root.join("other");
    std::fs::create_dir(&original).unwrap();
    std::fs::create_dir(&other).unwrap();
    create_junction(&link, &original);
    let run = |raw: &str| {
        let out = run_sandboxed_with_stdin(state.path(), &["hook-codex"], raw.as_bytes());
        assert!(out.status.success(), "{}", stderr_str(&out));
        stdout_str(&out)
    };
    let mut event = json!({
        "cwd": root, "session_id": "retarget", "tool_name": "apply_patch",
        "hook_event_name": "PreToolUse", "tool_use_id": "replay",
        "tool_input": {"command":"*** Begin Patch\n*** Add File: linked/A.txt\n+a\n*** End Patch\n"}
    });
    assert_eq!(run(&event.to_string()).trim(), "{}");
    event["hook_event_name"] = json!("PostToolUse");
    let mut prefix = event.to_string();
    prefix.pop();
    prefix.push_str(",\"tool_response\":{\"output\":\"unfinished");
    assert!(run(&prefix).contains("partial"));
    std::fs::remove_dir(&link).unwrap();
    create_junction(&link, &other);
    std::fs::write(other.join("A.txt"), b"a\n").unwrap();
    event["tool_response"] = json!({"success": true});
    let retargeted = run(&event.to_string());
    assert!(
        retargeted.contains("incomplete pre-edit snapshots"),
        "{retargeted}"
    );
    std::fs::remove_dir(&link).unwrap();
    create_junction(&link, &original);
    std::fs::write(original.join("A.txt"), b"a\n").unwrap();
    let confirmed = run(&event.to_string());
    assert!(!confirmed.contains("partial"), "{confirmed}");
    std::fs::remove_dir(&link).unwrap();
}

#[test]
fn hook_codex_preserves_skip_rules_policy_and_context_format() {
    let state = TempDirGuard::new("codex-state");
    let workspace = TempDirGuard::new("codex-workspace");
    let root = workspace.path();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname='hook-demo'\n").unwrap();
    let run = |event: &Value| {
        let out =
            run_sandboxed_with_stdin(state.path(), &["hook-codex"], event.to_string().as_bytes());
        assert!(out.status.success(), "{}", stderr_str(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let guarded = json!({
        "session_id":"test-guard", "cwd":root, "tool_name":"apply_patch", "hook_event_name":"PreToolUse",
        "tool_input":{"command":"*** Begin Patch\n*** Update File: A.txt\n*** Move to: .git/目标.txt\n*** End Patch\n"}
    });
    for (key, value) in [
        ("review_only", json!(true)),
        ("tool_target_is_remote", json!(true)),
        ("tool_name", json!("read_file")),
        ("cwd", json!("relative")),
    ] {
        let mut ignored = guarded.clone();
        ignored[key] = value;
        assert_eq!(run(&ignored), json!({}));
    }
    let mut missing = guarded.clone();
    missing["tool_input"] = Value::Null;
    let rejected = run(&missing);
    assert_eq!(rejected["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(
        rejected["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("tool_input.command")
    );
    let denial = run(&guarded);
    let decision = &denial["hookSpecificOutput"];
    assert_eq!(decision["hookEventName"], "PreToolUse");
    assert_eq!(decision["permissionDecision"], "deny");
    assert!(
        decision["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("目标.txt")
    );
    let snapshot =
        run(&json!({"cwd":root,"session_id":"test-guard","hook_event_name":"SessionStart"}));
    assert_eq!(
        snapshot["hookSpecificOutput"]["hookEventName"],
        "SessionStart"
    );
    assert!(
        snapshot["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("[agyrs startup snapshot]")
    );
    assert_eq!(
        run(&json!({"cwd":root,"hook_event_name":"UserPromptSubmit"})),
        json!({})
    );
    let mut failed = json!({
        "session_id":"test-guard", "cwd":root, "tool_name":"apply_patch", "hook_event_name":"PreToolUse",
        "tool_use_id":"failed", "tool_input":{"command":"*** Begin Patch\n*** Delete File: Cargo.toml\n*** End Patch\n"}
    });
    assert_eq!(run(&failed), json!({}));
    failed["hook_event_name"] = json!("PostToolUse");
    failed["tool_response"] = json!({"success":false});
    assert!(run(&failed).to_string().contains("host reported failure"));
    let manifest = root.join("Cargo.toml");
    let before = std::fs::read(&manifest).unwrap();
    std::fs::remove_file(&manifest).unwrap();
    failed["tool_response"] = json!({"success":true});
    let confirmed = run(&failed);
    assert!(!confirmed.to_string().contains("partial"), "{confirmed}");
    assert_eq!(
        run(&failed),
        confirmed,
        "replayed completion must be idempotent"
    );
    std::fs::write(&manifest, before).unwrap();
    failed["hook_event_name"] = json!("PreToolUse");
    failed["tool_use_id"] = json!("truncated-failure");
    failed.as_object_mut().unwrap().remove("tool_response");
    assert_eq!(run(&failed), json!({}));
    failed["hook_event_name"] = json!("PostToolUse");
    let mut raw = failed.to_string();
    raw.pop();
    raw.push_str(",\"tool_response\":{\"success\":false,\"output\":\"unfinished");
    let out = run_sandboxed_with_stdin(state.path(), &["hook-codex"], raw.as_bytes());
    assert!(out.status.success(), "{}", stderr_str(&out));
    assert!(stdout_str(&out).contains("host reported failure"));
}

#[test]
fn hook_relative_read_only_dirs_follow_nested_cwd() {
    let workspace = TempDirGuard::new("hook-nested-cwd");
    let repo = workspace.path().join("child");
    let cwd = repo.join("src");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(cwd.join("generated")).unwrap();
    let payload = json!({
        "workspacePaths": [workspace.path()], "cwd": cwd,
        "toolCall": {"name":"write_file", "args":{"path":"generated/file.txt"}}
    });
    let result = run_bin_with_env(
        &["hook-pre-tool"],
        Some(workspace.path()),
        Some(payload.to_string().as_bytes()),
        &[("AGYRS_READ_ONLY_DIRS", "generated")],
        &[],
    );
    let reply: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(reply["decision"], "deny", "{reply}");
}

#[test]
fn hook_policy_tracks_env_changes_and_live_hosts() {
    use std::io::{BufRead, BufReader};
    let ws = TempDirGuard::new("policy-ws");
    let state = TempDirGuard::new("policy-state");
    let start = |dirs: &str| {
        let mut host = sandboxed_bin_cmd(state.path())
            .args(["mcp", "--workspace"])
            .arg(ws.path())
            .env("AGYRS_READ_ONLY_DIRS", dirs)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start MCP");
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"policy","version":"1"}}}"#;
        writeln!(host.stdin.as_mut().expect("stdin"), "{request}").expect("initialize");
        let mut reply = String::new();
        BufReader::new(host.stdout.as_mut().expect("stdout"))
            .read_line(&mut reply)
            .expect("reply");
        assert!(serde_json::from_str::<Value>(&reply).expect("response")["result"].is_object());
        if !dirs.is_empty() {
            wait_for_hook_policy(state.path(), &ws.path().join(dirs));
        }
        host
    };
    let decision = |dir: &str| {
        let payload = json!({"workspacePaths":[ws.path()], "toolCall":{"name":"write_file",
            "args":{"Path":ws.path().join(dir).join("file.txt")}}});
        let result = run_sandboxed_with_stdin(
            state.path(),
            &["hook-pre-tool"],
            payload.to_string().as_bytes(),
        );
        serde_json::from_slice::<Value>(&result.stdout).expect("hook decision")["decision"].clone()
    };
    let mut first = start("first");
    assert_eq!(decision("first"), "deny");
    let mut second = start("second");
    assert_eq!(decision("first"), "deny");
    assert_eq!(decision("second"), "deny");
    drop(first.stdin.take());
    assert!(first.wait().expect("wait first").success());
    assert_eq!(decision("first"), "allow");
    let mut empty = start("");
    assert_eq!(decision("second"), "deny");
    drop(second.stdin.take());
    assert!(second.wait().expect("wait second").success());
    assert_eq!(decision("second"), "allow");
    drop(empty.stdin.take());
    assert!(empty.wait().expect("wait empty").success());
}

#[test]
fn hook_pre_tool_post_tool_and_pre_invocation_end_to_end() {
    use std::io::{BufRead, BufReader};

    let ws = TempDirGuard::new("hook-lifecycle-ws");
    let state = TempDirGuard::new("hook-lifecycle-state");
    let ro_dir = ws.path().join("ro");
    let src_dir = ws.path().join("src");
    std::fs::create_dir_all(&ro_dir).expect("mkdir ro");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    let secret = ro_dir.join("secret.txt");
    let lib_rs = src_dir.join("lib.rs");
    std::fs::write(&secret, "keep\n").expect("write secret");
    std::fs::write(&lib_rs, "pub fn ok() -> i32 { 1 }\n").expect("write lib.rs");

    // Start resident MCP with --read-only-dir so policy-<ws_hash>.json is written to sandboxed AGYRS_PLUGIN_DATA.
    let mut host = sandboxed_bin_cmd(state.path())
        .args([
            "mcp",
            "--ipc",
            "--workspace",
            &ws.path().to_string_lossy(),
            "--read-only-dir",
            &ro_dir.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn host");
    let mut host_in = host.stdin.take().expect("host stdin");
    let mut host_out = BufReader::new(host.stdout.take().expect("host stdout"));
    let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"hook-it","version":"1.0"}}}"#;
    writeln!(host_in, "{init_req}").expect("write init");
    host_in.flush().expect("flush init");
    let mut line = String::new();
    host_out.read_line(&mut line).expect("read init reply");
    let init_reply: Value = serde_json::from_str(line.trim()).expect("valid init json");
    assert_eq!(init_reply["id"], 1);
    wait_for_hook_policy(state.path(), &ro_dir);

    let ws_str = ws.path().to_string_lossy().into_owned();
    let conv_id = "conv-hook-lifecycle-it";

    // 1. PreToolUse denies writes under --read-only-dir via policy-<ws_hash>.json.
    let deny_payload = json!({
        "toolCall": {
            "id": "call-ro-1",
            "name": "write_file",
            "args": { "Path": secret.to_string_lossy() }
        },
        "workspacePaths": [ws_str],
        "conversationId": conv_id
    })
    .to_string();
    let deny_out =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-tool"], deny_payload.as_bytes());
    assert_eq!(
        deny_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&deny_out)
    );
    let deny_json: Value =
        serde_json::from_str(stdout_str(&deny_out).trim()).expect("valid deny json");
    assert_eq!(deny_json["decision"], "deny");
    assert!(
        deny_json["reason"]
            .as_str()
            .is_some_and(|r| r.contains("read-only")),
        "{deny_json}"
    );

    // 2. PreToolUse allows writable src/lib.rs and captures pending before-snapshot.
    let allow_payload = json!({
        "toolCall": {
            "id": "call-edit-1",
            "name": "edit_file",
            "args": { "Path": lib_rs.to_string_lossy() }
        },
        "workspacePaths": [ws_str],
        "conversationId": conv_id
    })
    .to_string();
    let allow_out =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-tool"], allow_payload.as_bytes());
    assert_eq!(
        allow_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&allow_out)
    );
    let allow_json: Value =
        serde_json::from_str(stdout_str(&allow_out).trim()).expect("valid allow json");
    assert_eq!(allow_json["decision"], "allow");
    let hook_state_dir = state.path().join("plugin-data").join("hook-state");
    let has_pending = std::fs::read_dir(&hook_state_dir)
        .expect("read hook-state")
        .flatten()
        .any(|e| {
            let n = e.file_name();
            let s = n.to_string_lossy();
            s.starts_with("pending-") && s.ends_with(".json")
        });
    assert!(has_pending, "hook-pre-tool must persist pending snapshot");

    // 3. Simulate broken external edit and run hook-post-tool -> commits checkpoint + queues AST notice.
    std::fs::write(&lib_rs, "pub fn ok() -> i32 {\n").expect("write broken lib.rs");
    let post_out =
        run_sandboxed_with_stdin(state.path(), &["hook-post-tool"], allow_payload.as_bytes());
    assert_eq!(
        post_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&post_out)
    );
    assert_eq!(stdout_str(&post_out).trim(), "{}");

    // 4. Verify checkpoint was committed and can roll back src/lib.rs.
    let cp_list = sandboxed_bin_cmd(state.path())
        .args([
            "checkpoint",
            "--cwd",
            &ws_str,
            "--session-id",
            conv_id,
            "list",
        ])
        .output()
        .expect("run checkpoint list");
    assert_eq!(
        cp_list.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&cp_list)
    );
    let cp_list_out = stdout_str(&cp_list);
    assert!(
        cp_list_out.contains("t001") && cp_list_out.contains("src/lib.rs"),
        "{cp_list_out}"
    );

    let cp_rollback = sandboxed_bin_cmd(state.path())
        .args([
            "checkpoint",
            "--cwd",
            &ws_str,
            "--session-id",
            conv_id,
            "rollback",
            "last",
        ])
        .output()
        .expect("run checkpoint rollback");
    assert_eq!(
        cp_rollback.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&cp_rollback)
    );
    assert_eq!(
        std::fs::read_to_string(&lib_rs).expect("read restored lib.rs"),
        "pub fn ok() -> i32 { 1 }\n"
    );

    // 5. hook-pre-invocation drains the AST syntax notice once, then returns {}.
    let pre_inv_1 = json!({
        "invocationNum": 1,
        "workspacePaths": [ws_str],
        "conversationId": conv_id
    })
    .to_string();
    let inv_out_1 =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-invocation"], pre_inv_1.as_bytes());
    assert_eq!(
        inv_out_1.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&inv_out_1)
    );
    let inv_json_1: Value =
        serde_json::from_str(stdout_str(&inv_out_1).trim()).expect("valid pre-inv json");
    let msg_1 = inv_json_1["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    assert!(
        msg_1.contains("src/lib.rs"),
        "missing AST notice: {inv_json_1}"
    );

    let inv_out_2 =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-invocation"], pre_inv_1.as_bytes());
    assert_eq!(inv_out_2.status.code(), Some(0));
    assert_eq!(stdout_str(&inv_out_2).trim(), "{}");

    // 6. invocationNum == 0 records baseline git fingerprint then emits drift notice after ref change.
    let git_refs_heads = ws.path().join(".git").join("refs").join("heads");
    std::fs::create_dir_all(&git_refs_heads).expect("mkdir .git/refs/heads");
    std::fs::write(
        ws.path().join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("write HEAD");
    std::fs::write(
        git_refs_heads.join("main"),
        "0000000000000000000000000000000000000001\n",
    )
    .expect("write main ref 1");

    let pre_inv_0 = json!({
        "invocationNum": 0,
        "workspacePaths": [ws_str],
        "conversationId": "conv-hook-drift-it"
    })
    .to_string();
    let drift_init =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-invocation"], pre_inv_0.as_bytes());
    assert_eq!(drift_init.status.code(), Some(0));
    assert_eq!(stdout_str(&drift_init).trim(), "{}");

    std::fs::write(
        git_refs_heads.join("main"),
        "0000000000000000000000000000000000000002\n",
    )
    .expect("write main ref 2");
    let drift_hit =
        run_sandboxed_with_stdin(state.path(), &["hook-pre-invocation"], pre_inv_0.as_bytes());
    assert_eq!(drift_hit.status.code(), Some(0));
    let drift_json: Value =
        serde_json::from_str(stdout_str(&drift_hit).trim()).expect("valid drift json");
    let drift_msg = drift_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    assert!(
        drift_msg.contains("External git/workspace state changed"),
        "missing git drift notice: {drift_json}"
    );

    drop(host_in);
    let status = host.wait().expect("wait host");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn hook_pre_tool_stays_fail_open_and_logs_stderr_when_hook_state_dir_is_blocked() {
    let ws = TempDirGuard::new("hook-stderr-ws");
    let target = ws.path().join("demo.txt");
    std::fs::write(&target, "before\n").expect("write demo.txt");

    let blocked_plugin_data = TempDirGuard::new("hook-stderr-data");
    std::fs::write(blocked_plugin_data.path().join("hook-state"), "not a dir")
        .expect("block hook-state directory with regular file");

    let payload = json!({
        "conversationId": "conv-hook-stderr",
        "workspacePaths": [ws.path().to_string_lossy()],
        "toolCall": {
            "id": "call-hook-stderr",
            "name": "edit_file",
            "args": { "Path": target.to_string_lossy() }
        }
    })
    .to_string();
    let data_str = blocked_plugin_data.path().to_string_lossy().into_owned();
    let out = run_bin_with_env(
        &["hook-pre-tool"],
        Some(ws.path()),
        Some(payload.as_bytes()),
        &[("AGYRS_PLUGIN_DATA", &data_str), ("PLUGIN_DATA", &data_str)],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));
    assert_eq!(
        stdout_str(&out).trim(),
        r#"{"decision":"allow"}"#,
        "hook must remain fail-open with clean JSON stdout"
    );
    let stderr = stderr_str(&out);
    assert!(
        stderr.contains("[agyrs-hook] write pending hook state"),
        "expected structured hook stderr diagnostic, got: {stderr}"
    );
}
