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

#[path = "cli_integration/analyze.rs"]
mod analyze;
#[path = "cli_integration/binary_resources.rs"]
mod binary_resources;
#[path = "cli_integration/cli_usage.rs"]
mod cli_usage;
#[path = "cli_integration/edits_and_verify.rs"]
mod edits_and_verify;
#[path = "cli_integration/hooks.rs"]
mod hooks;
#[path = "cli_integration/ipc.rs"]
mod ipc;
#[path = "cli_integration/ipc_sessions.rs"]
mod ipc_sessions;
#[path = "cli_integration/mcp_and_schema.rs"]
mod mcp_and_schema;
#[path = "cli_integration/outline_and_search.rs"]
mod outline_and_search;
