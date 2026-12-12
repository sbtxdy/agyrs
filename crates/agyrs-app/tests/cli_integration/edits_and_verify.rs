use super::*;

#[test]
fn apply_dry_run_commit_and_failure_rollback() {
    let ws = TempDirGuard::new("apply");
    let root = ws.path();
    let target = root.join("hello.txt");
    std::fs::write(&target, "line1\nold_val = 1\nline3\n").expect("write hello.txt");

    let patch = json!([
        {
            "path": "hello.txt",
            "hunks": [
                { "target": "old_val = 1", "replacement": "new_val = 42" }
            ]
        }
    ])
    .to_string();

    // Dry-run via stdin with diff preview leaves disk untouched.
    let dry = run_bin(
        &["apply", "--json-stdin", "--dry-run", "--show-diff"],
        Some(root),
        Some(patch.as_bytes()),
    );
    assert_eq!(dry.status.code(), Some(0), "stderr: {}", stderr_str(&dry));
    let dry_out = stdout_str(&dry);
    assert!(dry_out.contains("Dry run validated"), "{dry_out}");
    assert!(dry_out.contains("-old_val = 1"), "{dry_out}");
    assert!(dry_out.contains("+new_val = 42"), "{dry_out}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("read"),
        "line1\nold_val = 1\nline3\n"
    );

    // Real commit via --json-file.
    let patch_file = root.join("patch.json");
    std::fs::write(&patch_file, &patch).expect("write patch.json");
    let commit = run_bin(
        &["apply", "--json-file", patch_file.to_str().expect("utf8")],
        Some(root),
        None,
    );
    assert_eq!(
        commit.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&commit)
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("read"),
        "line1\nnew_val = 42\nline3\n"
    );

    // Re-applying same patch fails cleanly with exit 1 on stderr.
    let again = run_bin(
        &["apply", "--json-file", patch_file.to_str().expect("utf8")],
        Some(root),
        None,
    );
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr_str(&again).contains("0 files modified"));
}

#[test]
fn verify_pass_and_fail_exit_codes() {
    let ws = TempDirGuard::new("verify");
    let root = ws.path();

    let pass = run_bin(&["verify", "echo", "cli-verify-pass"], Some(root), None);
    assert_eq!(pass.status.code(), Some(0), "stderr: {}", stderr_str(&pass));
    assert!(stdout_str(&pass).contains("Verify [PASS in "));

    let fail = run_bin(
        &["verify", "echo cli-verify-fail >&2 && exit 1"],
        Some(root),
        None,
    );
    assert_eq!(fail.status.code(), Some(1));
    let err = stderr_str(&fail);
    assert!(err.contains("Verify [FAIL"), "{err}");
    assert!(err.contains("cli-verify-fail"), "{err}");
}

#[test]
fn verify_quotes_shell_metacharacters_in_multi_token_commands() {
    let ws = TempDirGuard::new("verify-quote");
    let root = ws.path();

    let cases: &[&[&str]] = &[
        &["verify", "test", "console.log(1)", "=", "console.log(1)"],
        &["verify", "test", "a;b&c|d", "=", "a;b&c|d"],
        &["verify", "test", "don't", "=", "don't"],
        &["verify", "test", "x", "!=", "x$AGY_UNSET_VAR_TEST"],
        &["verify", "test", "", "=", ""],
    ];
    for args in cases {
        let out = run_bin(args, Some(root), None);
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?}, stdout={}, stderr={}",
            stdout_str(&out),
            stderr_str(&out)
        );
        assert!(stdout_str(&out).contains("Verify [PASS in "));
    }
}

#[test]
fn apply_cwd_boundary_blocks_by_default_and_allows_env_opt_out() {
    let parent = TempDirGuard::new("apply-cwd-env");
    let ws = parent.path().join("ws");
    let outside = parent.path().join("outside");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let target = outside.join("ext.txt");
    std::fs::write(&target, "val = 1\n").expect("seed ext.txt");

    let payload = json!({
        "edits": [{
            "path": "../outside/ext.txt",
            "hunks": [{ "target": "val = 1", "replacement": "val = 2" }]
        }]
    })
    .to_string();

    // 1. Default (env unset): rejected with exit 1 and 0 disk changes.
    let blocked = run_bin_with_env(
        &["apply", "--json-stdin"],
        Some(&ws),
        Some(payload.as_bytes()),
        &[],
        &["AGYRS_ALLOW_OUTSIDE_CWD"],
    );
    assert_eq!(
        blocked.status.code(),
        Some(1),
        "stderr: {}",
        stderr_str(&blocked)
    );
    assert!(
        stderr_str(&blocked).contains("outside workspace cwd")
            && stderr_str(&blocked).contains("AGYRS_ALLOW_OUTSIDE_CWD=1"),
        "stderr: {}",
        stderr_str(&blocked)
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("unchanged"),
        "val = 1\n"
    );

    // 2. With AGYRS_ALLOW_OUTSIDE_CWD=1: succeeds with exit 0.
    let allowed = run_bin_with_env(
        &["apply", "--json-stdin"],
        Some(&ws),
        Some(payload.as_bytes()),
        &[("AGYRS_ALLOW_OUTSIDE_CWD", "1")],
        &[],
    );
    assert_eq!(
        allowed.status.code(),
        Some(0),
        "stdout={}, stderr={}",
        stdout_str(&allowed),
        stderr_str(&allowed)
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("updated"),
        "val = 2\n"
    );
}

#[test]
fn cli_writable_dirs_allow_cross_repo_edits_and_keep_other_boundaries() {
    let parent = TempDirGuard::new("writable-dirs");
    let ws = parent.path().join("workspace");
    for name in ["workspace", "lib", "ui", "deny", "lib/private"] {
        std::fs::create_dir_all(parent.path().join(name)).expect("mkdir fixture");
    }
    let apply = |args: Value| {
        run_bin_with_env(
            &[
                "apply",
                "--json-stdin",
                "--writable-dir",
                "../lib",
                "--writable-dir=../ui",
                "--read-only-dir",
                "../lib/private",
            ],
            Some(&ws),
            Some(args.to_string().as_bytes()),
            &[],
            &["AGYRS_ALLOW_OUTSIDE_CWD"],
        )
    };
    let create = apply(json!({"edits": [
        {"path": "local.txt", "create": "local"},
        {"path": "../lib/a.txt", "create": "external"},
        {"path": "../ui/b.txt", "create": "external"}
    ]}));
    assert!(create.status.success(), "{}", stderr_str(&create));
    for (path, message) in [
        ("../deny/file.txt", "outside workspace cwd"),
        ("../lib/private/file.txt", "read-only directory"),
        ("../ui/.git/config", "Git internal"),
    ] {
        let blocked = apply(json!({"edits":[{"path":"../lib/a.txt","rename_to":path}]}));
        assert!(
            stderr_str(&blocked).contains(message),
            "{}",
            stderr_str(&blocked)
        );
        assert!(!ws.join(path).exists());
        assert_eq!(
            std::fs::read_to_string(ws.join("../lib/a.txt")).expect("source intact"),
            "external"
        );
    }
    let verify_allowed = apply(
        json!({"edits":[{"path":"allowed-verify.txt","create":"ok"}],
        "verify":{"command":"echo checked","cwd":"../lib"}}),
    );
    assert!(
        verify_allowed.status.success() && stdout_str(&verify_allowed).contains("Verify [PASS"),
        "expected verify.cwd inside --writable-dir to succeed: stdout={} stderr={}",
        stdout_str(&verify_allowed),
        stderr_str(&verify_allowed)
    );
    assert!(ws.join("allowed-verify.txt").exists());
    let verify_blocked = apply(json!({"edits":[{"path":"new.txt","create":"new"}],
        "verify":{"command":"echo checked","cwd":"../deny"}}));
    assert!(
        stderr_str(&verify_blocked).contains("verify_cwd"),
        "{}",
        stderr_str(&verify_blocked)
    );
    assert!(!ws.join("new.txt").exists());
    let alias = std::os::windows::fs::symlink_dir(ws.join("../deny"), ws.join("../lib/link"));
    if require_or_skip_symlink(
        alias,
        "cli_writable_dirs_allow_cross_repo_edits_and_keep_other_boundaries",
    ) {
        let escaped =
            apply(json!({"edits":[{"path":"../lib/link/escape.txt","create":"escaped"}]}));
        assert!(
            stderr_str(&escaped).contains("via symlink"),
            "{}",
            stderr_str(&escaped)
        );
        assert!(!ws.join("../deny/escape.txt").exists());
    }
}

#[test]
fn apply_verify_cwd_flag_and_validation() {
    let parent = TempDirGuard::new("apply-verify-cwd");
    let ws = parent.path().join("ws");
    let sub = ws.join("sub");
    let outside = parent.path().join("outside");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    std::fs::write(sub.join("marker.txt"), "ok\n").expect("seed marker");
    let target = ws.join("hello.txt");
    std::fs::write(&target, "val = 1\n").expect("seed hello.txt");

    let patch = json!([
        {
            "path": "hello.txt",
            "hunks": [{ "target": "val = 1", "replacement": "val = 2" }]
        }
    ])
    .to_string();

    // 1. `--verify-cwd` without `--verify` fails fast with exit 2.
    let no_verify = run_bin(
        &["apply", "--json-stdin", "--verify-cwd", "sub"],
        Some(&ws),
        Some(patch.as_bytes()),
    );
    assert_eq!(
        no_verify.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&no_verify)
    );
    assert!(
        stderr_str(&no_verify).contains("--verify-cwd")
            && stderr_str(&no_verify).contains("--verify"),
        "stderr: {}",
        stderr_str(&no_verify)
    );

    // 2. Blank `--verify-cwd` fails fast with exit 2.
    let blank_cwd = run_bin(
        &[
            "apply",
            "--json-stdin",
            "--verify",
            "echo ok",
            "--verify-cwd",
            "   ",
        ],
        Some(&ws),
        Some(patch.as_bytes()),
    );
    assert_eq!(
        blank_cwd.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&blank_cwd)
    );
    assert!(stderr_str(&blank_cwd).contains("--verify-cwd"));

    // 3. Escaping `--verify-cwd` is blocked by workspace boundary (exit 1, zero disk writes).
    let escaped = run_bin_with_env(
        &[
            "apply",
            "--json-stdin",
            "--verify",
            "echo ok",
            "--verify-cwd",
            "../outside",
        ],
        Some(&ws),
        Some(patch.as_bytes()),
        &[],
        &["AGYRS_ALLOW_OUTSIDE_CWD"],
    );
    assert_eq!(
        escaped.status.code(),
        Some(1),
        "stderr: {}",
        stderr_str(&escaped)
    );
    assert!(
        stderr_str(&escaped).contains("verify_cwd")
            && stderr_str(&escaped).contains("escape workspace cwd"),
        "stderr: {}",
        stderr_str(&escaped)
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("unchanged"),
        "val = 1\n"
    );

    // 4. Valid `--verify` + `--verify-cwd sub` executes inside `sub` and commits edits.
    let ok = run_bin(
        &[
            "apply",
            "--json-stdin",
            "--verify",
            "test -f marker.txt",
            "--verify-cwd",
            "sub",
        ],
        Some(&ws),
        Some(patch.as_bytes()),
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stdout={}, stderr={}",
        stdout_str(&ok),
        stderr_str(&ok)
    );
    assert!(
        stdout_str(&ok).contains("Verify [PASS in "),
        "{}",
        stdout_str(&ok)
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("updated"),
        "val = 2\n"
    );
}

#[test]
fn env_writable_dirs_authorizes_scoped_external_edits_and_rejects_unlisted_dirs() {
    let ws = TempDirGuard::new("env-writable-dirs");
    let main_repo = ws.path().join("main-repo");
    let allowed_ext = ws.path().join("allowed-ext");
    let denied_ext = ws.path().join("denied-ext");
    for d in [&main_repo, &allowed_ext, &denied_ext] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    let allowed_file = allowed_ext.join("note.txt");
    let denied_file = denied_ext.join("secret.txt");
    std::fs::write(&allowed_file, "before\n").expect("write allowed");
    std::fs::write(&denied_file, "before\n").expect("write denied");

    let run_with_env = |payload: Value| {
        let state = TempDirGuard::new("writable-dirs-state");
        let mut cmd = sandboxed_bin_cmd(state.path());
        cmd.args(["apply", "--json-stdin"])
            .current_dir(&main_repo)
            .env("AGYRS_WRITABLE_DIRS", &allowed_ext)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn agyrs apply");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(payload.to_string().as_bytes())
            .expect("write payload");
        child.wait_with_output().expect("wait apply")
    };

    let ok_out = run_with_env(json!({
        "edits": [{ "path": allowed_file, "target": "before", "replacement": "after" }]
    }));
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "AGYRS_WRITABLE_DIRS should authorize listed dir: {}",
        stderr_str(&ok_out)
    );
    assert_eq!(
        std::fs::read_to_string(&allowed_file).expect("read allowed"),
        "after\n"
    );

    let err_out = run_with_env(json!({
        "edits": [{ "path": denied_file, "target": "before", "replacement": "after" }]
    }));
    assert_eq!(
        err_out.status.code(),
        Some(1),
        "unlisted external dir must remain rejected"
    );
    assert!(
        stderr_str(&err_out).contains("AGYRS_WRITABLE_DIRS"),
        "rejection error should mention AGYRS_WRITABLE_DIRS: {}",
        stderr_str(&err_out)
    );
    assert_eq!(
        std::fs::read_to_string(&denied_file).expect("read denied"),
        "before\n"
    );
}

#[test]
fn inline_verify_sets_no_ipc_preventing_nested_apply_verify_deadlock() {
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("nested-verify-ws");
    let ipc_dir = TempDirGuard::new("nested-verify-rt");
    let state = TempDirGuard::new("nested-verify-state");
    std::fs::write(ws.path().join("main.txt"), "v1\n").expect("seed main.txt");
    std::fs::write(
        ws.path().join("nested.json"),
        json!({
            "edits": [{ "path": "sibling.txt", "create": "nested-ok\n" }],
            "verify": "echo nested"
        })
        .to_string(),
    )
    .expect("seed nested.json");

    let bin_dir = Path::new(BIN).parent().expect("BIN parent dir");
    let host_path = match std::env::var_os("PATH") {
        Some(orig) => std::env::join_paths(
            std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&orig)),
        )
        .expect("join PATH"),
        None => std::ffi::OsString::from(bin_dir.as_os_str()),
    };

    let mut host = sandboxed_bin_cmd(state.path())
        .args(["mcp", "--ipc"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .env("PATH", &host_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ipc mcp host");

    let discovery = ipc_dir.path().join(format!("session-{}.json", host.id()));
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !discovery.is_file() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        discovery.is_file(),
        "expected discovery file {}",
        discovery.display()
    );

    let payload = json!({
        "edits": [{
            "path": "main.txt",
            "hunks": [{ "target": "v1", "replacement": "v2" }]
        }],
        "verify": "agyrs.exe apply --json-file nested.json",
        "verify_timeout_ms": 10_000
    })
    .to_string();

    let started = Instant::now();
    let mut apply_child = sandboxed_bin_cmd(state.path())
        .args(["apply", "--json-stdin"])
        .current_dir(ws.path())
        .env("AGYRS_IPC_DIR", ipc_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn outer cli apply");
    apply_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write apply payload");

    let apply_out = apply_child.wait_with_output().expect("wait outer apply");
    let elapsed = started.elapsed();

    drop(host.stdin.take());
    let host_out = host.wait_with_output().expect("wait host shutdown");
    assert!(
        host_out.status.success(),
        "host stderr: {}",
        stderr_str(&host_out)
    );

    assert_eq!(
        apply_out.status.code(),
        Some(0),
        "outer apply failed (elapsed={elapsed:?}): stdout={} stderr={}",
        stdout_str(&apply_out),
        stderr_str(&apply_out)
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "nested apply --verify took too long ({elapsed:?}), likely deadlocked on verify_slots"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("main.txt")).expect("read main.txt"),
        "v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("sibling.txt")).expect("read sibling.txt"),
        "nested-ok\n"
    );
}
