//! End-to-end binary integration tests for `agyrs` dual-shell CLI and MCP compatibility.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_agyrs");

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-cli-it-{prefix}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn configure_sandbox_env(cmd: &mut Command, sandbox: &Path) {
    let local_app_data = sandbox.join("localappdata");
    let xdg_state = sandbox.join("xdg-state");
    let ipc_dir = sandbox.join("ipc");
    let plugin_data = sandbox.join("plugin-data");
    for dir in [&local_app_data, &xdg_state, &ipc_dir, &plugin_data] {
        std::fs::create_dir_all(dir).expect("create test sandbox dir");
    }
    cmd.env("LOCALAPPDATA", &local_app_data)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("AGYRS_IPC_DIR", &ipc_dir)
        .env("AGYRS_PLUGIN_DATA", &plugin_data)
        .env("PLUGIN_DATA", &plugin_data)
        .env_remove("AGYRS_IPC_ENDPOINT")
        .env_remove("AGYRS_IPC_TOKEN");
}

fn sandboxed_bin_cmd(sandbox: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    configure_sandbox_env(&mut cmd, sandbox);
    cmd
}

fn run_bin(args: &[&str], cwd: Option<&Path>, stdin_bytes: Option<&[u8]>) -> Output {
    run_bin_with_env(args, cwd, stdin_bytes, &[], &[])
}

fn run_bin_with_env(
    args: &[&str],
    cwd: Option<&Path>,
    stdin_bytes: Option<&[u8]>,
    set_envs: &[(&str, &str)],
    remove_envs: &[&str],
) -> Output {
    let state = TempDirGuard::new("state");
    let mut cmd = sandboxed_bin_cmd(state.path());
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for key in remove_envs {
        cmd.env_remove(key);
    }
    for (k, v) in set_envs {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn agyrs binary");
    if let Some(bytes) = stdin_bytes {
        let mut stdin = child.stdin.take().expect("take stdin");
        if let Err(err) = stdin.write_all(bytes)
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            panic!("write stdin: {err}");
        }
    }
    child.wait_with_output().expect("wait agyrs")
}

fn stdout_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn require_or_skip_symlink(res: std::io::Result<()>, context: &str) -> bool {
    let err = match res {
        Ok(()) => return true,
        Err(err) => err,
    };
    let require = std::env::var_os("CI").is_some_and(|v| !v.is_empty())
        || std::env::var("AGYRS_REQUIRE_SYMLINKS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
    let is_win_priv_err =
        err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314);
    assert!(
        !require && is_win_priv_err,
        "{context}: symlink creation failed: {err}"
    );
    eprintln!("[SKIP] {context}: unprivileged Windows symlink creation unavailable ({err})");
    false
}

#[test]
fn diagnostics_preserves_path_order_and_hyphenated_values() {
    let ws = TempDirGuard::new("diagnostic-order");
    for name in ["first.toml", "-second.toml", "--from-deps"] {
        std::fs::write(ws.path().join(name), "bad = [}\n").expect("seed invalid file");
    }
    for prefix in [
        &["diagnostics"][..],
        &["analyze", "diagnostics"],
        &["analyze", "--action=diagnostics"],
    ] {
        for (paths, expected, excluded) in [
            (
                &["first.toml", "--path", "-second.toml"][..],
                "first.toml",
                "-second.toml",
            ),
            (
                &["-p=-second.toml", "first.toml"],
                "-second.toml",
                "first.toml",
            ),
            (
                &["--path", "-second.toml", "--", "first.toml"],
                "-second.toml",
                "first.toml",
            ),
        ] {
            let args = [prefix, &["--no-ipc", "--max-results", "1"], paths].concat();
            let out = run_bin_with_env(
                &args,
                Some(ws.path()),
                None,
                &[("AGYRS_LSP_DISABLE", "1")],
                &[],
            );
            assert!(out.status.success(), "{args:?}: {}", stderr_str(&out));
            let text = stdout_str(&out);
            assert!(
                text.contains(&format!("  {expected}:1:")),
                "{args:?}: {text}"
            );
            assert!(
                !text.contains(&format!("  {excluded}:1:")),
                "{args:?}: {text}"
            );
        }
    }

    for (pattern, expected) in [("-*", "-second.toml"), ("--from-deps", "--from-deps")] {
        let out = run_bin(
            &["pack", "--no-ipc", "--include", pattern],
            Some(ws.path()),
            None,
        );
        assert!(out.status.success(), "{}", stderr_str(&out));
        assert!(stdout_str(&out).contains(expected), "{}", stdout_str(&out));
    }
}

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
}

#[test]
fn snapshot_reports_git_ownership_refusal_at_repo_root_and_in_subdirectories() {
    let repo = TempDirGuard::new("snapshot-ownership");
    run_git_sync(repo.path(), &["init", "-b", "main"]);
    let nested = repo.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let empty_config = repo.path().join("empty-git-config");
    std::fs::write(&empty_config, "").unwrap();
    let env = [
        ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
        ("GIT_CONFIG_GLOBAL", empty_config.to_str().unwrap()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    for cwd in [repo.path(), nested.as_path()] {
        let out = run_bin_with_env(
            &["snapshot", "--git-timeout-ms", "3000"],
            Some(cwd),
            None,
            &env,
            &["GIT_DIR", "GIT_WORK_TREE"],
        );
        let text = stdout_str(&out);
        assert!(
            out.status.success()
                && text.contains("Git: branch `main`")
                && text.contains("Working tree: unknown (Git refused dubious ownership"),
            "{text}"
        );
    }
}
#[test]
fn snapshot_and_outline_subcommands() {
    let ws = TempDirGuard::new("snap-outline");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn exported_fn(x: i32) -> i32 {\n    private_helper(x)\n}\n\nfn private_helper(x: i32) -> i32 {\n    x + 1\n}\n",
    )
    .expect("write lib.rs");

    let snap = run_bin(&["snapshot", "--max-bytes", "1500"], Some(root), None);
    assert_eq!(snap.status.code(), Some(0), "stderr: {}", stderr_str(&snap));
    let snap_out = stdout_str(&snap);
    assert!(snap_out.contains("Cargo.toml (demo-cli)"), "{snap_out}");
    assert!(snap_out.len() <= 1505, "len={}", snap_out.len());

    let outline = run_bin(&["outline", "src/lib.rs", "--exported"], Some(root), None);
    assert_eq!(
        outline.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&outline)
    );
    let out_text = stdout_str(&outline);
    assert!(out_text.contains("exported_fn"), "{out_text}");
    assert!(!out_text.contains("private_helper"), "{out_text}");

    let missing = run_bin(&["outline", "src/missing.rs"], Some(root), None);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr_str(&missing).contains("ERROR"));

    // Explicit --max-chars > 9800 must auto-raise default inline_max_bytes without --max-bytes.
    let mut big_src = String::new();
    for i in 0..400 {
        big_src.push_str(&format!(
            "pub fn generated_symbol_name_for_budget_test_{i:03}(value: i32) -> i32 {{ value + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/big.rs"), big_src).expect("write big.rs");
    let big_outline = run_bin(
        &["outline", "src/big.rs", "--max-chars", "12000"],
        Some(root),
        None,
    );
    assert_eq!(
        big_outline.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&big_outline)
    );
    let big_out = stdout_str(&big_outline);
    assert!(
        big_out.len() > 9_800,
        "outline --max-chars 12000 should exceed default 9800B cap (got {}B)",
        big_out.len()
    );
}

#[test]
fn outline_directory_view_and_kinds_subcommand() {
    let ws = TempDirGuard::new("outline-dir-kinds");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src/sub")).expect("mkdir src/sub");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub struct Engine;\npub fn boot() {}\nfn internal_boot() {}\n",
    )
    .expect("write lib.rs");
    std::fs::write(
        root.join("src/sub/worker.rs"),
        "pub enum Status { Idle, Busy }\npub fn tick() {}\n",
    )
    .expect("write worker.rs");
    std::fs::write(root.join("src/sub/priv.rs"), "struct PrivateOnly;\n").expect("write priv.rs");

    // 1. Directory input defaults to compact names view + exported focus.
    let dir_auto = run_bin(&["outline", "src"], Some(root), None);
    assert_eq!(
        dir_auto.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&dir_auto)
    );
    let auto_text = stdout_str(&dir_auto);
    assert!(auto_text.contains("struct: Engine"), "{auto_text}");
    assert!(auto_text.contains("enum: Status"), "{auto_text}");
    assert!(!auto_text.contains("PrivateOnly"), "{auto_text}");

    // 2. --no-exported + --kinds (and --type alias) includes private structs and filters out fns.
    let kinds_out = run_bin(
        &["outline", "src", "--no-exported", "--type", "struct,enum"],
        Some(root),
        None,
    );
    assert_eq!(
        kinds_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&kinds_out)
    );
    let kinds_text = stdout_str(&kinds_out);
    assert!(kinds_text.contains("Engine"), "{kinds_text}");
    assert!(kinds_text.contains("Status"), "{kinds_text}");
    assert!(kinds_text.contains("PrivateOnly"), "{kinds_text}");
    assert!(!kinds_text.contains("boot"), "{kinds_text}");

    // 3. --view standard forces line-ranged outline on directory.
    let std_out = run_bin(
        &["outline", "src", "--view", "standard", "-k", "fn"],
        Some(root),
        None,
    );
    assert_eq!(
        std_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&std_out)
    );
    let std_text = stdout_str(&std_out);
    assert!(std_text.contains("L2 [fn] boot"), "{std_text}");
    assert!(std_text.contains("L2 [fn] tick"), "{std_text}");
    assert!(!std_text.contains("Engine"), "{std_text}");

    // 4. Invalid --view returns CLI usage exit code 2.
    let bad_view = run_bin(&["outline", "src", "--view", "bogus"], Some(root), None);
    assert_eq!(bad_view.status.code(), Some(2));
    assert!(stderr_str(&bad_view).contains("invalid --view"));

    // 5. CLI --json-stdin with higher-priority mode must not be downgraded by --view,
    //    and CLI emits matching precedence notes.
    let json_prec = run_bin(
        &["outline", "--json-stdin", "--view", "names"],
        Some(root),
        Some(br#"{"paths":["src/lib.rs"],"signatures":true}"#),
    );
    assert_eq!(
        json_prec.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&json_prec)
    );
    let json_prec_text = stdout_str(&json_prec);
    assert!(
        json_prec_text.contains("[note: signatures takes precedence over view]"),
        "{json_prec_text}"
    );
    assert!(json_prec_text.contains("pub fn boot()"), "{json_prec_text}");
}

#[test]
fn search_single_flags_and_bom_json_stdin_batch() {
    let ws = TempDirGuard::new("search");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/app.rs"),
        "pub fn compute_total(a: i32) -> i32 {\n    a * 2\n}\n\npub fn caller() -> i32 {\n    compute_total(21)\n}\n",
    )
    .expect("write app.rs");

    let single = run_bin(
        &["search", "-w", "--enclosing", "compute_total", "-p", "src"],
        Some(root),
        None,
    );
    assert_eq!(
        single.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&single)
    );
    let single_out = stdout_str(&single);
    assert!(single_out.contains("1 def, 1 ref"), "{single_out}");
    assert!(single_out.contains("caller"), "{single_out}");

    // Batch JSON via stdin with leading UTF-8 BOM (Windows PowerShell scenario).
    let batch_json = format!(
        "\u{feff}{}",
        json!([
            { "type": "glob", "pattern": "**/*.rs", "with_stats": true },
            { "type": "text", "pattern": "compute_total", "output_mode": "count" }
        ])
    );
    let batch = run_bin(
        &["search", "--json-stdin"],
        Some(root),
        Some(batch_json.as_bytes()),
    );
    assert_eq!(
        batch.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&batch)
    );
    let batch_out = stdout_str(&batch);
    assert!(batch_out.contains("## Query 1 [glob]"), "{batch_out}");
    assert!(batch_out.contains("## Query 2 [text]"), "{batch_out}");
    assert!(batch_out.contains("src/app.rs"), "{batch_out}");
}

#[test]
fn search_fuzzy_ranks_paths_and_respects_scope_and_ignores() {
    let ws = TempDirGuard::new("fuzzy");
    let root = ws.path();
    for rel in [
        "src/UserProfile.rs",
        "src/user_profile.rs",
        "src/makeup.rs",
        "src/a/UP.rs",
        "src/z/UP.rs",
        "src/setup.rs",
        "src/upper.rs",
        "src/ignored/up",
        "elsewhere/up",
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, []).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    let search = |args: &[&str]| {
        let out = run_bin(args, Some(root), None);
        assert!(out.status.success(), "{}", stderr_str(&out));
        stdout_str(&out).trim().to_owned()
    };
    let query = ["search", "--fuzzy", "-p", "src", "up"];
    let top = search(&query);
    assert_eq!(top.lines().count(), 5);
    assert_eq!(
        top.lines().take(3).collect::<Vec<_>>(),
        ["src/a/UP.rs", "src/z/UP.rs", "src/upper.rs"]
    );
    assert!(top.lines().any(|p| p == "src/UserProfile.rs"));
    assert_eq!(top, search(&query));
    assert_eq!(
        search(&["search", "--fuzzy", "-p", "src", "up", "--max-chars", "12"]),
        "src/a/UP.rs"
    );
    let tiny = run_bin(
        &["search", "--fuzzy", "up", "--max-chars", "2"],
        Some(root),
        None,
    );
    assert!(!tiny.status.success());
    assert!(tiny.stdout.is_empty());
    assert!(stderr_str(&tiny).contains("--max-chars"));
    assert_eq!(
        search(&[
            "search",
            "--fuzzy",
            "-p",
            "src",
            "--include-ignored",
            "--max-results",
            "1",
            "up"
        ]),
        "src/ignored/up"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "profile", "src", "--max-results", "1"]),
        "src/UserProfile.rs"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "src\\z", "up", "--max-results", "1"]),
        "src/z/UP.rs"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "-p", "src", "--max-depth", "1", "z/up"]),
        "(no files matched)"
    );
}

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
fn new_cli_flags_and_analyze_subcommands_end_to_end() {
    let ws = TempDirGuard::new("analyze-e2e");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/a.ts"),
        "import { helper } from './b';\n/** Adds one. */\nexport function alpha(x: number): number {\n  // helper comment\n  const s = 'helper';\n  return helper(x);\n}\n",
    )
    .expect("write a.ts");
    std::fs::write(
        root.join("src/b.ts"),
        "import { alpha } from './a';\nexport function helper(n: number): number {\n  return n > 0 ? alpha(n - 1) : 0;\n}\n",
    )
    .expect("write b.ts");

    // Outline API signatures and read the named implementation.
    let sigs = run_bin(&["outline", "src/a.ts", "--signatures"], Some(root), None);
    assert_eq!(sigs.status.code(), Some(0), "stderr: {}", stderr_str(&sigs));
    let sigs_out = stdout_str(&sigs);
    assert!(sigs_out.contains("Adds one."), "{sigs_out}");
    assert!(sigs_out.contains("export function alpha"), "{sigs_out}");
    assert!(!sigs_out.contains("return helper(x);"), "{sigs_out}");

    let body = run_bin(&["read", "src/a.ts::alpha"], Some(root), None);
    assert_eq!(body.status.code(), Some(0), "stderr: {}", stderr_str(&body));
    assert!(stdout_str(&body).contains("return helper(x);"));

    // search --code-only --role ref
    let searched = run_bin(
        &[
            "search",
            "helper",
            "-p",
            "src",
            "--code-only",
            "--role",
            "ref",
        ],
        Some(root),
        None,
    );
    assert_eq!(
        searched.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&searched)
    );
    let searched_out = stdout_str(&searched);
    assert!(searched_out.contains("return helper(x);"), "{searched_out}");
    assert!(!searched_out.contains("helper comment"), "{searched_out}");
    assert!(
        !searched_out.contains("const s = 'helper'"),
        "{searched_out}"
    );

    // dep-graph with cycle detection
    let dg = run_bin(&["dep-graph", "src/a.ts"], Some(root), None);
    assert_eq!(dg.status.code(), Some(0), "stderr: {}", stderr_str(&dg));
    let dg_out = stdout_str(&dg);
    assert!(dg_out.contains("src/b.ts"), "{dg_out}");
    assert!(dg_out.contains("Cycles"), "{dg_out}");

    // apply --syntax-check strict rejects broken TS without modifying disk
    let bad_patch = json!([
        {
            "path": "src/a.ts",
            "hunks": [
                { "target": "return helper(x);", "replacement": "return helper(x;" }
            ]
        }
    ])
    .to_string();
    let strict_err = run_bin(
        &["apply", "--json-stdin", "--syntax-check", "strict"],
        Some(root),
        Some(bad_patch.as_bytes()),
    );
    assert_eq!(strict_err.status.code(), Some(1));
    assert!(stderr_str(&strict_err).contains("Syntax check failed"));
    assert!(
        std::fs::read_to_string(root.join("src/a.ts"))
            .expect("read a.ts")
            .contains("return helper(x);")
    );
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

fn run_git_sync(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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
fn search_git_preserves_subcommand_flags_and_apostrophe_queries() {
    let ws = TempDirGuard::new("search-git-flags");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/hello.txt"), "HELLO_WORLD\n").expect("write hello.txt");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "don't break quoting"]);
    std::fs::write(root.join("untracked.txt"), "pending\n").expect("write untracked.txt");

    // `-s` after `status` must pass through to `git status -s` instead of search's `-s`.
    let status_short = run_bin(&["search", "-t", "git", "status", "-s"], Some(root), None);
    assert_eq!(
        status_short.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&status_short)
    );
    assert!(
        stdout_str(&status_short).contains("?? untracked.txt"),
        "expected short git status output, got: {}",
        stdout_str(&status_short)
    );

    // `-i` after `grep` must pass through to `git grep -i` instead of search's `-i`.
    let grep_ci = run_bin(
        &["search", "-t", "git", "grep", "-i", "hello_world"],
        Some(root),
        None,
    );
    assert_eq!(
        grep_ci.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&grep_ci)
    );
    assert!(
        stdout_str(&grep_ci).contains("HELLO_WORLD"),
        "expected case-insensitive git grep match, got: {}",
        stdout_str(&grep_ci)
    );

    // Single quotes in git flags (`--grep=don't`) must round-trip without Unterminated quote.
    let log_grep = run_bin(
        &["search", "-t", "git", "log", "--oneline", "--grep=don't"],
        Some(root),
        None,
    );
    assert_eq!(
        log_grep.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&log_grep)
    );
    assert!(
        stdout_str(&log_grep).contains("don't break quoting"),
        "expected commit message match, got: {}",
        stdout_str(&log_grep)
    );

    // Search options before the git subcommand and explicit `--` must still work.
    let with_cwd = run_bin(
        &[
            "search",
            "-t",
            "git",
            "--cwd",
            root.to_str().expect("utf8 root"),
            "status",
            "-s",
        ],
        None,
        None,
    );
    assert_eq!(
        with_cwd.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&with_cwd)
    );
    assert!(stdout_str(&with_cwd).contains("?? untracked.txt"));

    let with_sep = run_bin(
        &["search", "-t", "git", "--", "status", "-s"],
        Some(root),
        None,
    );
    assert_eq!(
        with_sep.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&with_sep)
    );
    assert!(stdout_str(&with_sep).contains("?? untracked.txt"));
}

#[test]
fn search_max_depth_cli_valid_and_invalid_bounds() {
    let ws = TempDirGuard::new("search-max-depth");
    let root = ws.path();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    std::fs::write(root.join("top.txt"), "needle_depth\n").expect("write top.txt");
    std::fs::write(root.join("a/level2.txt"), "needle_depth\n").expect("write level2.txt");
    std::fs::write(root.join("a/b/level3.txt"), "needle_depth\n").expect("write level3.txt");

    let d1 = run_bin(
        &["search", "--max-depth", "1", "needle_depth"],
        Some(root),
        None,
    );
    assert_eq!(d1.status.code(), Some(0), "stderr: {}", stderr_str(&d1));
    let d1_out = stdout_str(&d1);
    assert!(d1_out.contains("top.txt"), "{d1_out}");
    assert!(!d1_out.contains("level2.txt"), "{d1_out}");
    assert!(!d1_out.contains("level3.txt"), "{d1_out}");

    let d2 = run_bin(
        &["search", "--max-depth=2", "needle_depth"],
        Some(root),
        None,
    );
    assert_eq!(d2.status.code(), Some(0), "stderr: {}", stderr_str(&d2));
    let d2_out = stdout_str(&d2);
    assert!(d2_out.contains("top.txt"), "{d2_out}");
    assert!(d2_out.contains("level2.txt"), "{d2_out}");
    assert!(!d2_out.contains("level3.txt"), "{d2_out}");

    for bad in ["0", "33", "not-a-number"] {
        let out = run_bin(
            &["search", "--max-depth", bad, "needle_depth"],
            Some(root),
            None,
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for --max-depth {bad}, stderr: {}",
            stderr_str(&out)
        );
    }

    let mixed = run_bin(
        &["search", "--json-stdin", "--max-depth", "2"],
        Some(root),
        Some(br#"[{"type":"text","pattern":"needle_depth"}]"#),
    );
    assert_eq!(
        mixed.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&mixed)
    );
    assert!(stderr_str(&mixed).contains("cannot be mixed"));
}

#[test]
fn cli_regressions_diff_impact_ext_diff_single_json_cwd_and_flag_checks() {
    let ws = TempDirGuard::new("cli-regressions");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/api.ts"),
        "export function fetchItem(id: string): string {\n  return id;\n}\n",
    )
    .expect("write api.ts");
    std::fs::write(
        root.join("src/caller.ts"),
        "import { fetchItem } from './api';\nexport const res = fetchItem('1');\n",
    )
    .expect("write caller.ts");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "init"]);

    // Modify signature + add untracked code file, then run `diff-impact --base HEAD`.
    std::fs::write(
        root.join("src/api.ts"),
        "export function fetchItem(id: string, strict: boolean): string {\n  return strict ? id : '';\n}\n",
    )
    .expect("modify api.ts");
    std::fs::write(
        root.join("src/extra.ts"),
        "export function brandNewFn(): number { return 1; }\n",
    )
    .expect("write extra.ts");

    let di = run_bin(&["diff-impact", "--base", "HEAD"], Some(root), None);
    assert_eq!(di.status.code(), Some(0), "stderr: {}", stderr_str(&di));
    let di_out = stdout_str(&di);
    assert!(di_out.contains("SIG CHANGED"), "{di_out}");
    assert!(di_out.contains("src/caller.ts"), "{di_out}");
    assert!(di_out.contains("brandNewFn"), "{di_out}");

    // Real git config diff.external must NOT execute under `search -t git diff` (--no-ext-diff).
    let marker = root.join("pwned-ext-diff.txt");
    run_git_sync(
        root,
        &[
            "config",
            "diff.external",
            &format!(
                "sh -c 'echo PWNED > \"{}\"'",
                marker.to_string_lossy().replace('\\', "/")
            ),
        ],
    );
    let git_diff = run_bin(
        &["search", "-t", "GIT", "diff", "--", "src/api.ts"],
        Some(root),
        None,
    );
    assert_eq!(
        git_diff.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&git_diff)
    );
    assert!(
        stdout_str(&git_diff).contains("strict: boolean"),
        "{}",
        stdout_str(&git_diff)
    );
    assert!(!marker.exists(), "diff.external must never execute");

    // Single-query JSON stdin with `cwd` inside the object must honor `cwd`.
    let single_json = json!({
        "type": "text",
        "pattern": "brandNewFn",
        "cwd": root.to_string_lossy()
    })
    .to_string();
    let single = run_bin(
        &["search", "--json-stdin"],
        Some(&std::env::temp_dir()),
        Some(single_json.as_bytes()),
    );
    assert_eq!(
        single.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&single)
    );
    assert!(
        stdout_str(&single).contains("src/extra.ts"),
        "{}",
        stdout_str(&single)
    );

    // Unknown root / mcp flags fail fast with exit 2 instead of hanging in stdio MCP server.
    for args in [&["--definitely-unknown-flag"][..], &["mcp", "--bogus"][..]] {
        let out = run_bin(args, Some(root), None);
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?}, stderr={}",
            stderr_str(&out)
        );
    }

    // apply --max-verify-chars below MIN_VERIFY_MAX_CHARS (200) must exit 2.
    let bad_mvc = run_bin(
        &["apply", "--max-verify-chars", "50"],
        Some(root),
        Some(b"[]"),
    );
    assert_eq!(
        bad_mvc.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&bad_mvc)
    );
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
fn outline_rejects_removed_source_selectors() {
    for flag in ["--start-line", "--end-line", "--include-body", "--body"] {
        let out = run_bin(&["outline", "lib.rs", flag], None, None);
        assert_eq!(out.status.code(), Some(2), "{}", stderr_str(&out));
        assert!(stderr_str(&out).contains(flag));
    }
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
fn cli_json_max_chars_raises_default_max_bytes_across_read_tools() {
    let ws = TempDirGuard::new("json-max-chars");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/impact.rs"),
        "pub fn seed_fn() -> i32 { 0 }\n",
    )
    .expect("write seed impact.rs");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "init"]);

    // 1. Seed large Rust file for `outline` and `search`.
    let mut big_symbols = String::new();
    for i in 0..750 {
        big_symbols.push_str(&format!(
            "pub fn generated_budget_symbol_{i:03}(longer_argument_name: i32) -> i32 {{ longer_argument_name + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/big_symbols.rs"), big_symbols).expect("write big_symbols.rs");

    // Generate one complete symbol section well above the 9,800 B default (and 16 KiB) within the 20,000-byte override.
    let mut big_impact = String::from("pub fn seed_fn() -> i32 { 0 }\n");
    for i in 0..400 {
        big_impact.push_str(&format!(
            "pub fn added_diff_impact_budget_fn_{i:03}(input_val: i32) -> i32 {{ input_val + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/impact.rs"), big_impact).expect("write big impact.rs");

    // 3. Seed 750 TypeScript modules imported by `src/entry.ts` for `dep-graph`.
    let mut entry_ts = String::new();
    for i in 0..750 {
        let mod_name = format!("dep_graph_budget_module_{i:03}");
        std::fs::write(
            root.join(format!("src/{mod_name}.ts")),
            format!("export const v = {i};\n"),
        )
        .expect("write ts module");
        entry_ts.push_str(&format!(
            "import {{ v as v_{i:03} }} from './{mod_name}';\n"
        ));
    }
    entry_ts.push_str("export const total = v_000;\n");
    std::fs::write(root.join("src/entry.ts"), entry_ts).expect("write entry.ts");

    let cases: [(&str, String); 4] = [
        (
            "search",
            json!({
                "queries": [{
                    "type": "text",
                    "pattern": "generated_budget_symbol_",
                    "path": "src/big_symbols.rs",
                    "max_results": 200
                }],
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "outline",
            json!({
                "paths": ["src/big_symbols.rs"],
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "diff-impact",
            json!({
                "base": "HEAD",
                "paths": ["src/impact.rs"],
                "with_callers": false,
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "dep-graph",
            json!({
                "paths": ["src/entry.ts"],
                "direction": "deps",
                "detect_cycles": false,
                "max_chars": 20000
            })
            .to_string(),
        ),
    ];

    for (subcmd, payload) in &cases {
        let raised = run_bin_with_env(
            &[subcmd, "--json-stdin", "--no-ipc"],
            Some(root),
            Some(payload.as_bytes()),
            &[],
            &["AGYRS_MAX_INLINE_BYTES"],
        );
        assert_eq!(
            raised.status.code(),
            Some(0),
            "{subcmd} raised stderr: {}",
            stderr_str(&raised)
        );
        let raised_out = stdout_str(&raised);
        let raised_len = raised_out.trim_end_matches(['\r', '\n']).len();
        assert!(
            raised_len > 16_384,
            "{subcmd} JSON max_chars=20000 should exceed 16384B (well above the 9800B default; got {raised_len}B)"
        );
        assert!(
            raised_len <= 20_000,
            "{subcmd} JSON max_chars=20000 must stay within 20000B budget (got {raised_len}B)"
        );

        let capped = run_bin_with_env(
            &[subcmd, "--json-stdin", "--no-ipc", "--max-bytes", "9800"],
            Some(root),
            Some(payload.as_bytes()),
            &[],
            &["AGYRS_MAX_INLINE_BYTES"],
        );
        assert_eq!(
            capped.status.code(),
            Some(0),
            "{subcmd} capped stderr: {}",
            stderr_str(&capped)
        );
        let capped_out = stdout_str(&capped);
        let capped_len = capped_out.trim_end_matches(['\r', '\n']).len();
        assert!(
            capped_len <= 9_800,
            "{subcmd} explicit --max-bytes 9800 must cap output (got {capped_len}B)"
        );
    }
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
    {
        let out = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junc)
            .arg(&ext)
            .output()
            .expect("spawn mklink /J");
        assert!(
            out.status.success(),
            "mklink /J failed: {} {}",
            stdout_str(&out),
            stderr_str(&out)
        );
    }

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
fn long_path_aware_manifest_is_embedded_in_agyrs_binary() {
    let bytes = std::fs::read(BIN).expect("read agyrs.exe binary");
    let needle = b"longPathAware";
    assert!(
        bytes.windows(needle.len()).any(|w| w == needle),
        "agyrs.exe PE binary must embed <longPathAware>true</longPathAware> manifest"
    );
    let true_needle = b">true</longPathAware>";
    assert!(
        bytes.windows(true_needle.len()).any(|w| w == true_needle),
        "agyrs.exe PE manifest must set longPathAware to true"
    );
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
        "--hot-reload",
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
            "--hot-reload",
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
fn fail_closed_bool_env_switches_and_yes_scrub_env() {
    let ws = TempDirGuard::new("bool-env-fail-closed");
    for (var, val) in [
        ("AGYRS_SHELL_SCRUB_ENV", "banana"),
        ("AGYRS_SHELL_DIRECT_SPAWN", "banana"),
        ("AGYRS_HOT_RELOAD", "banana"),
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
            ("AGYRS_HOT_RELOAD", "banana"),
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
        envs.get("XDG_STATE_HOME").and_then(|v| v.as_deref()),
        Some(sandbox.path().join("xdg-state").to_string_lossy().as_ref())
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
        .env("AGYRS_HOT_RELOAD", "0") // The spawned PID must own the IPC registration.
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

#[test]
fn cli_refs_repo_map_and_pack_work_end_to_end() {
    let ws = TempDirGuard::new("cli-refs-repomap-pack");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("package.json"),
        "{\n  \"name\": \"e2e-cli-pack\",\n  \"private\": true\n}\n",
    )
    .expect("write package.json");
    std::fs::write(
        root.join("src/hub.ts"),
        "export function computeScore(val: number): number {\n  const internalScale = 10;\n  return val * internalScale;\n}\n",
    )
    .expect("write hub.ts");
    std::fs::write(
        root.join("src/entry.ts"),
        "import { computeScore } from './hub';\nexport function runEntry(): number {\n  return computeScore(3);\n}\n",
    )
    .expect("write entry.ts");

    let refs = run_bin(
        &["refs", "computeScore", "--def-file", "src/hub.ts"],
        Some(root),
        None,
    );
    assert_eq!(refs.status.code(), Some(0), "stderr: {}", stderr_str(&refs));
    let refs_out = stdout_str(&refs);
    assert!(refs_out.contains("Confirmed Importers"), "{refs_out}");
    assert!(refs_out.contains("src/entry.ts:3"), "{refs_out}");

    let rmap = run_bin(
        &["repo-map", "--focus", "src/entry.ts", "--max-files", "10"],
        Some(root),
        None,
    );
    assert_eq!(rmap.status.code(), Some(0), "stderr: {}", stderr_str(&rmap));
    let rmap_out = stdout_str(&rmap);
    assert!(rmap_out.contains("## src/entry.ts [seed"), "{rmap_out}");
    assert!(rmap_out.contains("## src/hub.ts"), "{rmap_out}");

    let out_file = root.join("context-pack.md");
    let pack = run_bin(
        &[
            "pack",
            "src/entry.ts",
            "--from-deps",
            "--compress",
            "deps",
            "--out",
            &out_file.to_string_lossy(),
        ],
        Some(root),
        None,
    );
    assert_eq!(pack.status.code(), Some(0), "stderr: {}", stderr_str(&pack));
    let pack_stdout = stdout_str(&pack);
    assert!(
        pack_stdout.contains("Wrote packed context to"),
        "{pack_stdout}"
    );
    let packed = std::fs::read_to_string(&out_file).expect("read packed output file");
    assert!(packed.contains("Pack Context: 2/2 files"), "{packed}");
    assert!(packed.contains("## src/entry.ts [seed,"), "{packed}");
    assert!(
        packed.contains("## src/hub.ts [dep hop:1, skeleton"),
        "{packed}"
    );
    assert!(
        !packed.contains("internalScale"),
        "deps compression must skeletonize dependency:\n{packed}"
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

fn pe_u16(bytes: &[u8], offset: usize) -> u16 {
    let slice = bytes
        .get(offset..offset + 2)
        .unwrap_or_else(|| panic!("PE u16 out of bounds at {offset:#x}"));
    u16::from_le_bytes([slice[0], slice[1]])
}

fn pe_u32(bytes: &[u8], offset: usize) -> u32 {
    let slice = bytes
        .get(offset..offset + 4)
        .unwrap_or_else(|| panic!("PE u32 out of bounds at {offset:#x}"));
    u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

struct PeSection {
    virtual_size: u32,
    virtual_address: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
}

fn rva_to_file_offset(sections: &[PeSection], rva: u32) -> usize {
    for sec in sections {
        let span = sec.virtual_size.max(sec.size_of_raw_data);
        if rva >= sec.virtual_address && rva < sec.virtual_address.saturating_add(span) {
            let delta = rva - sec.virtual_address;
            assert!(
                delta < sec.size_of_raw_data,
                "RVA {rva:#x} falls outside raw data of section at {:#x}",
                sec.virtual_address
            );
            return (sec.pointer_to_raw_data + delta) as usize;
        }
    }
    panic!("RVA {rva:#x} did not map to any PE section");
}

fn find_rsrc_dir_entry(
    bytes: &[u8],
    rsrc_base: usize,
    dir_rel: usize,
    target_id: Option<u16>,
) -> Option<(u16, u32)> {
    let dir_off = rsrc_base + dir_rel;
    let num_named = usize::from(pe_u16(bytes, dir_off + 12));
    let num_id = usize::from(pe_u16(bytes, dir_off + 14));
    let entries_off = dir_off + 16 + num_named * 8;
    for idx in 0..num_id {
        let entry_off = entries_off + idx * 8;
        let id_field = pe_u32(bytes, entry_off);
        let offset_field = pe_u32(bytes, entry_off + 4);
        assert_eq!(id_field & 0x8000_0000, 0, "expected integer resource ID");
        let id = (id_field & 0xFFFF) as u16;
        if target_id.is_none_or(|want| want == id) {
            return Some((id, offset_field));
        }
    }
    None
}

fn extract_pe_resource(
    bytes: &[u8],
    sections: &[PeSection],
    rsrc_base: usize,
    res_type: u16,
    res_id: u16,
) -> Vec<u8> {
    let (_, type_off) = find_rsrc_dir_entry(bytes, rsrc_base, 0, Some(res_type))
        .unwrap_or_else(|| panic!("missing PE resource type {res_type}"));
    assert_ne!(
        type_off & 0x8000_0000,
        0,
        "type {res_type} must point to subdir"
    );
    let (_, id_off) = find_rsrc_dir_entry(
        bytes,
        rsrc_base,
        (type_off & 0x7FFF_FFFF) as usize,
        Some(res_id),
    )
    .unwrap_or_else(|| panic!("missing PE resource id {res_id} under type {res_type}"));
    assert_ne!(id_off & 0x8000_0000, 0, "id {res_id} must point to subdir");
    let lang_dir_rel = (id_off & 0x7FFF_FFFF) as usize;
    let (_, lang_off) = find_rsrc_dir_entry(bytes, rsrc_base, lang_dir_rel, Some(0x0409))
        .or_else(|| find_rsrc_dir_entry(bytes, rsrc_base, lang_dir_rel, None))
        .unwrap_or_else(|| panic!("missing language entry for resource {res_type}/{res_id}"));
    assert_eq!(
        lang_off & 0x8000_0000,
        0,
        "language entry must point to IMAGE_RESOURCE_DATA_ENTRY"
    );
    let data_entry_off = rsrc_base + lang_off as usize;
    let data_rva = pe_u32(bytes, data_entry_off);
    let data_size = pe_u32(bytes, data_entry_off + 4) as usize;
    let data_off = rva_to_file_offset(sections, data_rva);
    bytes
        .get(data_off..data_off + data_size)
        .unwrap_or_else(|| panic!("resource {res_type}/{res_id} data out of bounds"))
        .to_vec()
}

fn contains_utf16le(haystack: &[u8], needle: &str) -> bool {
    let utf16_bytes: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
    !utf16_bytes.is_empty()
        && haystack
            .windows(utf16_bytes.len())
            .any(|window| window == utf16_bytes.as_slice())
}

#[test]
fn embedded_pe_version_info_and_manifest_resources_are_valid() {
    let bytes = std::fs::read(BIN).expect("read agyrs binary");
    assert_eq!(
        bytes.get(0..2),
        Some(b"MZ".as_slice()),
        "expected MZ header"
    );
    let pe_off = pe_u32(&bytes, 0x3C) as usize;
    assert_eq!(
        bytes.get(pe_off..pe_off + 4),
        Some(b"PE\0\0".as_slice()),
        "expected PE signature"
    );

    let coff_off = pe_off + 4;
    let num_sections = usize::from(pe_u16(&bytes, coff_off + 2));
    let size_of_opt = usize::from(pe_u16(&bytes, coff_off + 16));
    let opt_off = coff_off + 20;
    let magic = pe_u16(&bytes, opt_off);
    let (num_dirs_off, data_dir_off) = match magic {
        0x020B => (opt_off + 108, opt_off + 112), // PE32+
        0x010B => (opt_off + 92, opt_off + 96),   // PE32
        other => panic!("unexpected PE optional header magic {other:#x}"),
    };
    let num_dirs = pe_u32(&bytes, num_dirs_off) as usize;
    assert!(num_dirs > 2, "PE missing resource data directory");
    let rsrc_rva = pe_u32(&bytes, data_dir_off + 16);
    let rsrc_size = pe_u32(&bytes, data_dir_off + 20);
    assert!(
        rsrc_rva != 0 && rsrc_size != 0,
        "PE resource table directory is empty"
    );

    let sec_table_off = opt_off + size_of_opt;
    let mut sections = Vec::with_capacity(num_sections);
    for idx in 0..num_sections {
        let base = sec_table_off + idx * 40;
        sections.push(PeSection {
            virtual_size: pe_u32(&bytes, base + 8),
            virtual_address: pe_u32(&bytes, base + 12),
            size_of_raw_data: pe_u32(&bytes, base + 16),
            pointer_to_raw_data: pe_u32(&bytes, base + 20),
        });
    }
    let rsrc_base = rva_to_file_offset(&sections, rsrc_rva);

    let pkg_ver = env!("CARGO_PKG_VERSION");
    let ver_core = pkg_ver.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = ver_core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    // Verify embedded RT_MANIFEST (type 24, id 1)
    let manifest_raw = extract_pe_resource(&bytes, &sections, rsrc_base, 24, 1);
    let manifest_xml = std::str::from_utf8(&manifest_raw).expect("RT_MANIFEST must be UTF-8");
    assert!(manifest_xml.contains("<longPathAware"), "{manifest_xml}");
    assert!(manifest_xml.contains("asInvoker"), "{manifest_xml}");
    assert!(manifest_xml.contains("sbtxdy.agyrs"), "{manifest_xml}");
    let expected_asm_ver = format!("version=\"{major}.{minor}.{patch}.0\"");
    assert!(
        manifest_xml.contains(&expected_asm_ver),
        "manifest missing {expected_asm_ver}: {manifest_xml}"
    );
    if !pkg_ver.contains(['-', '+']) {
        assert!(manifest_xml.contains(pkg_ver), "{manifest_xml}");
    }

    // Verify embedded RT_VERSION (type 16, id 1)
    let version_raw = extract_pe_resource(&bytes, &sections, rsrc_base, 16, 1);
    assert!(
        version_raw.len() >= 92,
        "RT_VERSION too short: {} bytes",
        version_raw.len()
    );
    assert_eq!(
        usize::from(pe_u16(&version_raw, 0)),
        version_raw.len(),
        "VS_VERSIONINFO root wLength mismatch"
    );
    assert_eq!(pe_u16(&version_raw, 2), 52, "VS_FIXEDFILEINFO size");
    assert_eq!(pe_u16(&version_raw, 4), 0, "root wType must be binary");
    assert_eq!(
        pe_u32(&version_raw, 40),
        0xFEEF_04BD,
        "VS_FIXEDFILEINFO dwSignature"
    );
    let expected_ms = (u32::from(major) << 16) | u32::from(minor);
    let expected_ls = u32::from(patch) << 16;
    assert_eq!(pe_u32(&version_raw, 48), expected_ms, "dwFileVersionMS");
    assert_eq!(pe_u32(&version_raw, 52), expected_ls, "dwFileVersionLS");
    assert_eq!(pe_u32(&version_raw, 56), expected_ms, "dwProductVersionMS");
    assert_eq!(pe_u32(&version_raw, 60), expected_ls, "dwProductVersionLS");

    for expected in [
        "ProductName",
        "OriginalFilename",
        "agyrs.exe",
        "FileDescription",
        "StringFileInfo",
        "040904B0",
        "VarFileInfo",
        "Translation",
        pkg_ver,
    ] {
        assert!(
            contains_utf16le(&version_raw, expected),
            "RT_VERSION missing UTF-16LE string {expected:?}"
        );
    }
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
            .env("AGYRS_HOT_RELOAD", "0")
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
fn analyze_cli_json_stdin_and_profile_gating_end_to_end() {
    let ws = TempDirGuard::new("analyze-cli-it");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        ws.path().join("src/lib.rs"),
        "pub fn target_fn() -> usize { 1 }\npub fn caller_fn() -> usize { target_fn() }\n",
    )
    .expect("write lib.rs");
    let cwd = ws.path().to_string_lossy().into_owned();

    let ok_out = run_bin(
        &["analyze", "--cwd", &cwd, "--no-ipc", "--json-stdin"],
        None,
        Some(br#"{"action":"symbol_refs","symbol":"target_fn"}"#),
    );
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&ok_out)
    );
    let stdout = stdout_str(&ok_out);
    assert!(
        stdout.contains("src/lib.rs") && stdout.contains("caller_fn"),
        "unexpected analyze output: {stdout}"
    );

    let shell_gated = run_bin(
        &[
            "--profile",
            "shell",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(shell_gated.status.code(), Some(1));
    assert!(
        stderr_str(&shell_gated).contains("analyze is disabled on this tool surface"),
        "stderr: {}",
        stderr_str(&shell_gated)
    );

    let subset_gated = run_bin(
        &[
            "--tools",
            "quick_outline",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(subset_gated.status.code(), Some(1));
    assert!(
        stderr_str(&subset_gated).contains("analyze is disabled on this tool surface"),
        "stderr: {}",
        stderr_str(&subset_gated)
    );

    let explicit_ok = run_bin(
        &[
            "--tools",
            "analyze",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(
        explicit_ok.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&explicit_ok)
    );
    assert!(
        stdout_str(&explicit_ok).contains("src/lib.rs"),
        "{}",
        stdout_str(&explicit_ok)
    );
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
