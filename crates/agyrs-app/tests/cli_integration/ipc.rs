use super::*;

#[test]
fn interleaved_cli_edits_follow_caller_scope_after_a_second_window_exits() {
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("session-windows");
    let state = TempDirGuard::new("session-store");
    let cli = || {
        let mut cmd = sandboxed_bin_cmd(state.path());
        cmd.current_dir(ws.path())
            .env_remove("AGYRS_NO_IPC")
            .env_remove("AGYRS_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("AGYRS_WRITABLE_DIRS")
            .env_remove("AGYRS_READ_ONLY_DIRS");
        cmd
    };
    let launch = |thread: &str| {
        let host = cli()
            .args(["mcp", "--ipc", "--workspace"])
            .arg(ws.path())
            .env("CODEX_THREAD_ID", thread)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let discovery = state.path().join(format!("ipc/session-{}.json", host.id()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !discovery.is_file() {
            assert!(Instant::now() < deadline, "missing {discovery:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        host
    };
    let run = |thread: &str, args: &[&str]| {
        let output = cli()
            .env("AGYRS_SESSION_ID", "inherited-parent")
            .env("CODEX_THREAD_ID", thread)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            stdout_str(&output),
            stderr_str(&output)
        );
        stdout_str(&output)
    };
    let parent = launch("parent-window");
    let child = launch("child-window");
    for name in ["first.txt", "second.txt", "explicit.txt"] {
        std::fs::write(ws.path().join(name), "original").unwrap();
    }
    let edit = |name| {
        [
            "apply",
            "--path",
            name,
            "--target",
            "original",
            "--replacement",
            "updated",
        ]
    };
    let ambiguous = cli().args(edit("first.txt")).output().unwrap();
    assert!(!ambiguous.status.success());
    assert!(format!("{}{}", stdout_str(&ambiguous), stderr_str(&ambiguous)).contains("session_id"));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("first.txt")).unwrap(),
        "original"
    );

    let first = run("parent-window", &edit("first.txt"));
    assert!(
        first.contains("[tx: t001]") && first.contains("[session:"),
        "{first}"
    );
    let second = run("child-window", &edit("second.txt"));
    assert!(second.contains("[tx: t001]"), "{second}");
    let mut explicit = edit("explicit.txt").to_vec();
    explicit.extend(["--session-id", "parent-window"]);
    assert!(run("child-window", &explicit).contains("[tx: t002]"));

    let rejected = cli()
        .args(["checkpoint", "rollback", "last"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(
        std::fs::read_to_string(ws.path().join("explicit.txt")).unwrap(),
        "updated"
    );
    assert!(child.wait_with_output().unwrap().status.success());
    let list = run("parent-window", &["checkpoint", "list"]);
    assert!(
        list.contains("first.txt") && list.contains("explicit.txt") && !list.contains("second.txt"),
        "{list}"
    );
    let other = run("child-window", &["checkpoint", "list"]);
    assert!(
        other.contains("second.txt") && !other.contains("first.txt"),
        "{other}"
    );
    let preview = run(
        "child-window",
        &["checkpoint", "rollback", "last", "--dry-run"],
    );
    assert!(
        preview.contains("[Checkpoint root:") && preview.contains("[session:"),
        "{preview}"
    );
    let rev = preview
        .lines()
        .find_map(|line| line.strip_prefix("plan_rev: "))
        .unwrap();
    let rollback = run(
        "child-window",
        &["checkpoint", "rollback", "last", "--plan-rev", rev],
    );
    assert!(rollback.contains("[Checkpoint root:"), "{rollback}");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("second.txt")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("first.txt")).unwrap(),
        "updated"
    );
    assert!(parent.wait_with_output().unwrap().status.success());
}

#[test]
fn phase_c_ipc_bridge_live_host_forwarding_write_through_and_cleanup() {
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("ipc-bridge-ws");
    let ipc_dir = TempDirGuard::new("ipc-bridge-rt");
    let state = TempDirGuard::new("ipc-bridge-state");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        ws.path().join("src/lib.rs"),
        "pub fn alpha_marker() -> i32 { 1 }\n",
    )
    .expect("write lib.rs");

    // 1. Default `agyrs mcp` (without --ipc) must NOT create any discovery files.
    let quiet_out = sandboxed_bin_cmd(state.path())
        .args(["mcp"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .env_remove("AGYRS_SESSION_IPC")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quiet mcp");
    let quiet_res = quiet_out.wait_with_output().expect("wait quiet mcp");
    assert!(quiet_res.status.success());
    let files_after_quiet: Vec<_> = std::fs::read_dir(ipc_dir.path())
        .expect("read ipc dir")
        .flatten()
        .collect();
    assert!(
        files_after_quiet.is_empty(),
        "default MCP without --ipc must stay opt-in off"
    );

    // 2. Start live `agyrs mcp --ipc` and wait for session-<pid>.json to appear.
    let grant = TempDirGuard::new("ipc-writable-root");
    let alias_dir = TempDirGuard::new("ipc-grant-alias");
    let alias = alias_dir.path().join("sibling");
    let link_dir = std::os::windows::fs::symlink_dir;
    let using_symlink = require_or_skip_symlink(
        link_dir(grant.path(), &alias),
        "phase_c_ipc_bridge_live_host_forwarding_write_through_and_cleanup grant symlink",
    );
    let grant_name = if using_symlink {
        alias.as_path()
    } else {
        grant.path()
    };
    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc", "--writable-dir"])
        .arg(grant_name)
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ipc mcp host");

    let expected_discovery = ipc_dir.path().join(format!("session-{}.json", host.id()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !expected_discovery.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        expected_discovery.is_file(),
        "expected discovery file {}",
        expected_discovery.display()
    );

    // Warm the host cache and verify CLI search + outline + apply write-through via IPC.
    let search1 = sandboxed_bin_cmd(state.path())
        .args(["search", "alpha_marker"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .output()
        .expect("run cli search 1");
    assert_eq!(search1.status.code(), Some(0), "{}", stderr_str(&search1));
    assert!(stdout_str(&search1).contains("alpha_marker"));

    let outline = sandboxed_bin_cmd(state.path())
        .args(["outline", "src/lib.rs"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .output()
        .expect("run cli outline");
    assert_eq!(outline.status.code(), Some(0), "{}", stderr_str(&outline));
    assert!(stdout_str(&outline).contains("alpha_marker"));

    // Apply edit through IPC; host WorkspaceEngine must invalidate immediately.
    let patch = r#"{"edits":[{"path":"src/lib.rs","hunks":[{"target":"alpha_marker","replacement":"beta_marker"}]}]}"#;
    let mut apply_child = sandboxed_bin_cmd(state.path())
        .args(["apply", "--json-stdin"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cli apply");
    apply_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(patch.as_bytes())
        .expect("write patch");
    let apply_out = apply_child.wait_with_output().expect("wait apply");
    assert_eq!(
        apply_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&apply_out)
    );

    let search2 = sandboxed_bin_cmd(state.path())
        .args(["search", "beta_marker"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .output()
        .expect("run cli search 2");
    assert_eq!(search2.status.code(), Some(0), "{}", stderr_str(&search2));
    assert!(
        stdout_str(&search2).contains("beta_marker"),
        "expected write-through search hit, got: {}",
        stdout_str(&search2)
    );

    let ipc = ipc_dir.path().to_str().expect("UTF-8 fixture");
    let scoped = |args: &[&str], input: Option<&[u8]>| {
        run_bin_with_env(
            args,
            Some(ws.path()),
            input,
            &[("AGYRS_IPC_DIR", ipc)],
            &[
                "AGYRS_ALLOW_OUTSIDE_CWD",
                "AGYRS_READ_ONLY_DIRS",
                "AGYRS_WRITABLE_DIRS",
            ],
        )
    };
    let mark = scoped(&["checkpoint", "mark", "before-external"], None);
    assert!(mark.status.success(), "{}", stderr_str(&mark));
    let external_file = grant_name.join("child/file.txt");
    let edit = json!({"edits":[{"path":external_file,"create":"granted"}]}).to_string();
    let changed = scoped(&["apply", "--json-stdin"], Some(edit.as_bytes()));
    assert!(changed.status.success(), "{}", stderr_str(&changed));
    assert_eq!(
        std::fs::read_to_string(&external_file).expect("external content"),
        "granted"
    );
    let dir_selector = grant_name.join("child");
    let selectors = [
        dir_selector.to_str().expect("UTF-8 directory"),
        external_file.to_str().expect("UTF-8 file"),
    ];
    if using_symlink {
        std::fs::remove_dir(&alias).expect("remove directory symlink");
        link_dir(alias_dir.path(), &alias).expect("retarget grant alias");
        let denied = scoped(
            &[
                "checkpoint",
                "rollback",
                "before-external",
                "--path",
                selectors[1],
            ],
            None,
        );
        assert!(
            !denied.status.success(),
            "changed alias must not select a tracked file"
        );
        assert!(grant.path().join("child/file.txt").exists());
        std::fs::remove_dir(&alias).expect("remove redirected symlink");
        link_dir(grant.path(), &alias).expect("restore original alias");
    }
    let rolled = scoped(
        &[
            "checkpoint",
            "rollback",
            "before-external",
            "--path",
            selectors[0],
            "--path",
            selectors[1],
        ],
        None,
    );
    assert!(rolled.status.success(), "{}", stderr_str(&rolled));
    assert!(
        !grant.path().join("child").exists(),
        "rollback removes transaction-created directory"
    );

    let local_grant = TempDirGuard::new("ipc-cli-local-grant");
    let local_file = local_grant.path().join("local.txt");
    let local_edit = json!({"edits":[{"path":local_file,"create":"local grant"}]}).to_string();
    let local = scoped(
        &[
            "apply",
            "--json-stdin",
            "--writable-dir",
            local_grant.path().to_str().expect("UTF-8 fixture"),
        ],
        Some(local_edit.as_bytes()),
    );
    assert!(local.status.success(), "{}", stderr_str(&local));
    let deletion = json!({"edits":[{"path":local_file,"delete":true}]}).to_string();
    let denied = scoped(&["apply", "--json-stdin"], Some(deletion.as_bytes()));
    assert!(
        stderr_str(&denied).contains("outside workspace cwd"),
        "{}",
        stderr_str(&denied)
    );
    assert!(
        local_file.exists(),
        "a CLI grant must never change the resident host policy"
    );

    // 3. Wrong explicit token and `--no-ipc` must both silently fall back and still succeed.
    let disc_raw = std::fs::read_to_string(&expected_discovery).expect("read discovery json");
    let disc_json: Value = serde_json::from_str(&disc_raw).expect("parse discovery json");
    let endpoint = disc_json["endpoint"].as_str().expect("endpoint");

    let bad_tok_out = sandboxed_bin_cmd(state.path())
        .args(["search", "beta_marker"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .env("AGYRS_IPC_ENDPOINT", endpoint)
        .env("AGYRS_IPC_TOKEN", "wrong-token-0000000000000000000000")
        .output()
        .expect("run search with wrong token");
    assert_eq!(
        bad_tok_out.status.code(),
        Some(0),
        "bad token must silently fall back: {}",
        stderr_str(&bad_tok_out)
    );
    assert!(stdout_str(&bad_tok_out).contains("beta_marker"));

    let no_ipc_out = sandboxed_bin_cmd(state.path())
        .args(["search", "--no-ipc", "beta_marker"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .output()
        .expect("run search --no-ipc");
    assert_eq!(no_ipc_out.status.code(), Some(0));
    assert!(stdout_str(&no_ipc_out).contains("beta_marker"));

    // 4. Close host MCP stdin and verify graceful exit removes session-<pid>.json.
    drop(host.stdin.take());
    let host_out = host.wait_with_output().expect("wait host shutdown");
    assert!(
        host_out.status.success(),
        "host stderr: {}",
        stderr_str(&host_out)
    );
    assert!(
        !expected_discovery.exists(),
        "discovery file must be cleaned up on host exit"
    );
}

#[test]
fn rename_only_ipc_accepts_rename_and_respects_cli_directory_policy() {
    use std::time::{Duration, Instant};

    let workspace = TempDirGuard::new("rename-only");
    let state = TempDirGuard::new("rename-ipc");
    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc", "--tools", "rename_symbol"])
        .current_dir(workspace.path())
        .env_remove("AGYRS_NO_IPC")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let discovery = state.path().join(format!("ipc/session-{}.json", host.id()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !discovery.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(discovery.is_file());
    let rename = |policy: Option<&str>| {
        let mut command = sandboxed_bin_cmd(state.path());
        command
            .current_dir(workspace.path())
            .env_remove("AGYRS_NO_IPC")
            .env_remove("AGYRS_READ_ONLY_DIRS")
            .env_remove("AGYRS_WRITABLE_DIRS")
            .args([
                "rename-symbol",
                "missing.rs",
                "new_name",
                "--verify",
                "echo skip",
                "--verify-shell",
                "invalid",
            ]);
        if let Some(key) = policy {
            command.env(key, workspace.path());
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        format!("{}{}", stdout_str(&output), stderr_str(&output))
    };
    let forwarded = rename(None);
    assert!(
        forwarded.contains("Command execution is disabled"),
        "{forwarded}"
    );
    for key in ["AGYRS_READ_ONLY_DIRS", "AGYRS_WRITABLE_DIRS"] {
        let local = rename(Some(key));
        assert!(local.contains("invalid verify_shell"), "{key}: {local}");
    }
    drop(host.stdin.take());
    let output = host.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr_str(&output));
}

#[test]
fn local_apply_with_dir_policy_notifies_resident_ipc_cache() {
    use std::time::{Duration, Instant};

    let parent = TempDirGuard::new("local-apply-ipc");
    let ws = parent.path().join("ws");
    let ro = ws.join("sub/ro");
    let extra = parent.path().join("extra");
    let ipc_dir = TempDirGuard::new("local-apply-ipc-rt");
    std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    std::fs::create_dir_all(&extra).expect("mkdir extra");
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn policy_old_alpha() -> i32 { 1 }\n",
    )
    .expect("write lib.rs");
    std::fs::write(
        ws.join("src/rename_me.rs"),
        "pub fn policy_rename_marker() -> i32 { 2 }\n",
    )
    .expect("write rename_me.rs");
    std::fs::write(ro.join("locked.txt"), "untouched_ro_token\n").expect("write ro");
    std::fs::write(extra.join("outside.txt"), "outside_v1\n").expect("write outside");

    let state = TempDirGuard::new("local-apply-ipc-state");
    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc"])
        .current_dir(&ws)
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ipc host");

    let expected_discovery = ipc_dir.path().join(format!("session-{}.json", host.id()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !expected_discovery.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(expected_discovery.is_file(), "expected discovery file");

    let ipc = ipc_dir.path().to_str().expect("UTF-8 ipc dir");
    let scoped = |args: &[&str], stdin_bytes: Option<&[u8]>, extra_env: &[(&str, &str)]| {
        let mut envs = vec![("AGYRS_IPC_DIR", ipc)];
        envs.extend_from_slice(extra_env);
        run_bin_with_env(
            args,
            Some(&ws),
            stdin_bytes,
            &envs,
            &["AGYRS_ALLOW_OUTSIDE_CWD", "AGYRS_READ_ONLY_DIRS"],
        )
    };

    // Warm resident index + AST cache.
    let warm_search = scoped(&["search", "policy_old_alpha"], None, &[]);
    assert_eq!(warm_search.status.code(), Some(0));
    assert!(stdout_str(&warm_search).contains("src/lib.rs"));
    let warm_outline = scoped(&["outline", "src/lib.rs"], None, &[]);
    assert_eq!(warm_outline.status.code(), Some(0));
    assert!(stdout_str(&warm_outline).contains("policy_old_alpha"));

    // 1. Dry-run and failed local apply must not corrupt or invalidate cache.
    let dry_payload = json!({
        "edits": [{"path": "src/lib.rs", "hunks": [{"target": "policy_old_alpha", "replacement": "policy_dry_marker"}]}]
    })
    .to_string();
    let dry_out = scoped(
        &[
            "apply",
            "--read-only-dir",
            "sub/ro",
            "--dry-run",
            "--json-stdin",
        ],
        Some(dry_payload.as_bytes()),
        &[],
    );
    assert_eq!(dry_out.status.code(), Some(0), "{}", stderr_str(&dry_out));
    let dry_search = scoped(&["search", "policy_dry_marker"], None, &[]);
    assert!(!stdout_str(&dry_search).contains("src/lib.rs"));

    let fail_payload = json!({
        "edits": [{"path": "sub/ro/locked.txt", "hunks": [{"target": "untouched_ro_token", "replacement": "blocked"}]}]
    })
    .to_string();
    let fail_out = scoped(
        &["apply", "--read-only-dir", "sub/ro", "--json-stdin"],
        Some(fail_payload.as_bytes()),
        &[],
    );
    assert_eq!(fail_out.status.code(), Some(1));

    // 2. Local apply bypassing IPC via `--read-only-dir` invalidates both `path` and `rename_to`.
    let ro_payload = json!({
        "edits": [
            {"path": "src/lib.rs", "hunks": [{"target": "policy_old_alpha", "replacement": "policy_new_beta"}]},
            {"path": "src/rename_me.rs", "rename_to": "src/renamed_ok.rs"}
        ]
    })
    .to_string();
    let ro_apply = scoped(
        &["apply", "--read-only-dir", "sub/ro", "--json-stdin"],
        Some(ro_payload.as_bytes()),
        &[],
    );
    assert_eq!(ro_apply.status.code(), Some(0), "{}", stderr_str(&ro_apply));

    let s_new = scoped(&["search", "policy_new_beta"], None, &[]);
    assert!(
        stdout_str(&s_new).contains("src/lib.rs"),
        "{}",
        stdout_str(&s_new)
    );
    let s_old = scoped(&["search", "policy_old_alpha"], None, &[]);
    assert!(
        !stdout_str(&s_old).contains("src/lib.rs"),
        "stale hit: {}",
        stdout_str(&s_old)
    );
    let o_new = scoped(&["outline", "src/lib.rs"], None, &[]);
    assert!(
        stdout_str(&o_new).contains("policy_new_beta")
            && !stdout_str(&o_new).contains("policy_old_alpha"),
        "{}",
        stdout_str(&o_new)
    );
    let s_ren = scoped(&["search", "policy_rename_marker"], None, &[]);
    assert!(
        stdout_str(&s_ren).contains("src/renamed_ok.rs")
            && !stdout_str(&s_ren).contains("src/rename_me.rs"),
        "{}",
        stdout_str(&s_ren)
    );

    // 3. Local apply bypassing IPC via `--writable-dir` invalidates resident cache.
    let w_payload = json!({
        "edits": [
            {"path": "src/lib.rs", "hunks": [{"target": "policy_new_beta", "replacement": "policy_writable_gamma"}]},
            {"path": "../extra/outside.txt", "hunks": [{"target": "outside_v1", "replacement": "outside_v2"}]}
        ]
    })
    .to_string();
    let w_apply = scoped(
        &["apply", "--writable-dir", "../extra", "--json-stdin"],
        Some(w_payload.as_bytes()),
        &[],
    );
    assert_eq!(w_apply.status.code(), Some(0), "{}", stderr_str(&w_apply));
    let s_gamma = scoped(&["search", "policy_writable_gamma"], None, &[]);
    assert!(
        stdout_str(&s_gamma).contains("src/lib.rs"),
        "{}",
        stdout_str(&s_gamma)
    );
    let s_beta = scoped(&["search", "policy_new_beta"], None, &[]);
    assert!(
        !stdout_str(&s_beta).contains("src/lib.rs"),
        "{}",
        stdout_str(&s_beta)
    );

    // 4. Local apply bypassing IPC via `AGYRS_READ_ONLY_DIRS` invalidates resident cache.
    let env_payload = json!({
        "edits": [
            {"path": "src/lib.rs", "hunks": [{"target": "policy_writable_gamma", "replacement": "policy_env_ro_delta"}]}
        ]
    })
    .to_string();
    let env_apply = scoped(
        &["apply", "--json-stdin"],
        Some(env_payload.as_bytes()),
        &[("AGYRS_READ_ONLY_DIRS", "sub/ro")],
    );
    assert_eq!(
        env_apply.status.code(),
        Some(0),
        "{}",
        stderr_str(&env_apply)
    );
    let s_delta = scoped(&["search", "policy_env_ro_delta"], None, &[]);
    assert!(
        stdout_str(&s_delta).contains("src/lib.rs"),
        "{}",
        stdout_str(&s_delta)
    );
    let s_gamma_old = scoped(&["search", "policy_writable_gamma"], None, &[]);
    assert!(
        !stdout_str(&s_gamma_old).contains("src/lib.rs"),
        "{}",
        stdout_str(&s_gamma_old)
    );

    drop(host.stdin.take());
    let host_out = host.wait_with_output().expect("wait host exit");
    assert!(host_out.status.success(), "{}", stderr_str(&host_out));
}
