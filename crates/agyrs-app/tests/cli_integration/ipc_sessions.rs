use super::{TempDirGuard, configure_sandbox_env, stderr_str, stdout_str};
use agyrs_core::paths::{canonicalize_best_effort, short_str_hash};
use agyrs_mcp::ipc::{MAX_IPC_FRAME_BYTES, read_bounded_ndjson_line_buf, write_ndjson_value};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::{Duration, timeout};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(45);

fn command(state: &Path, cwd: &Path) -> Command {
    package_command(Path::new(super::BIN), state, cwd)
}

fn package_command(executable: &Path, state: &Path, cwd: &Path) -> Command {
    let mut process = std::process::Command::new(executable);
    configure_sandbox_env(&mut process, state);
    let mut cmd = Command::from(process);
    // Only the resident's SessionStart registrations should supply a session ID.
    cmd.current_dir(cwd)
        .env_remove("CODEX_THREAD_ID")
        .env_remove("AGYRS_SESSION_ID")
        .env_remove("AGYRS_WORKSPACE")
        .env_remove("AGYRS_SESSION_IPC")
        .env_remove("AGYRS_NO_IPC")
        .env_remove("AGYRS_READ_ONLY_DIRS")
        .env_remove("AGYRS_WRITABLE_DIRS")
        .env_remove("AGYRS_ALLOW_OUTSIDE_CWD")
        .env_remove("AGYRS_HOST_PROFILE")
        .env_remove("AGYRS_OUTPUT_PROFILE")
        .env_remove("AGYRS_MAX_INLINE_BYTES")
        .env_remove("AGYRS_CHECKPOINT_MAX_BYTES")
        .env("AGYRS_LSP_DISABLE", "1")
        .kill_on_drop(true);
    cmd
}

fn assert_scope(text: &str, root: &Path, session: &str) {
    let receipt = format!(
        "[session: {}] [Checkpoint root: {}]",
        short_str_hash(session),
        canonicalize_best_effort(root).display()
    );
    assert!(text.contains(&receipt), "missing {receipt} in {text}");
}

struct IpcHost {
    child: Child,
    replies: BufReader<ChildStdout>,
    state: TempDirGuard,
}

impl IpcHost {
    async fn start(root: &Path, extra: &[&str]) -> Self {
        let state = TempDirGuard::new("ipc-sessions");
        Self::spawn(command(state.path(), root), state, root, extra).await
    }

    async fn spawn(mut cmd: Command, state: TempDirGuard, root: &Path, extra: &[&str]) -> Self {
        let mut child = cmd
            .args(["mcp", "--ipc", "--profile", "code", "--workspace"])
            .arg(root)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn MCP host");
        let replies = BufReader::new(child.stdout.take().expect("MCP stdout"));
        let mut host = Self {
            child,
            replies,
            state,
        };
        host.rpc(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "ipc-sessions", "version": "1"}
            }
        }))
        .await;
        host.rpc(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        host
    }

    async fn rpc(&mut self, request: Value) -> Value {
        timeout(CALL_TIMEOUT, async {
            let input = self.child.stdin.as_mut().expect("MCP stdin");
            write_ndjson_value(input, &request).await.expect("send MCP");
            let Some(id) = request.get("id") else {
                return Value::Null;
            };
            loop {
                let line = read_bounded_ndjson_line_buf(&mut self.replies, MAX_IPC_FRAME_BYTES)
                    .await
                    .expect("read MCP reply")
                    .expect("unexpected MCP EOF");
                let mut reply: Value = serde_json::from_str(&line).expect("MCP JSON");
                if reply.get("id").is_none() {
                    continue;
                }
                assert_eq!(&reply["id"], id, "{reply}");
                assert!(reply.get("result").is_some(), "{reply}");
                return reply["result"].take();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("MCP request timed out: {request}"))
    }

    async fn tool(&mut self, id: u64, name: &str, arguments: Value) -> String {
        let result = self
            .rpc(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }))
            .await;
        assert_ne!(result["isError"], true, "{result}");
        result["content"][0]["text"]
            .as_str()
            .expect("tool text")
            .to_owned()
    }

    async fn run(&self, cwd: &Path, args: &[&str], input: Option<&Value>) -> String {
        let output = timeout(CALL_TIMEOUT, async {
            let stdin = if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            };
            let mut child = command(self.state.path(), cwd)
                .args(args)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn CLI");
            if let Some(value) = input {
                let mut stdin = child.stdin.take().expect("CLI stdin");
                write_ndjson_value(&mut stdin, value)
                    .await
                    .expect("send hook");
            }
            child.wait_with_output().await.expect("wait for CLI")
        })
        .await
        .unwrap_or_else(|_| panic!("CLI timed out: {args:?} in {cwd:?}"));
        assert!(
            output.status.success(),
            "{args:?} in {cwd:?}: {}{}",
            stdout_str(&output),
            stderr_str(&output)
        );
        stdout_str(&output)
    }

    async fn cli(&self, cwd: &Path, args: &[&str]) -> String {
        self.run(cwd, args, None).await
    }

    async fn register(&self, root: &Path, session: &str) {
        let event = json!({"workspacePaths": [root], "conversationId": session});
        self.run(root, &["session-start"], Some(&event)).await;
        // SessionStart is fail-open. Check the binding through a fresh IPC client.
        let list = self.cli(root, &["checkpoint", "list"]).await;
        assert_scope(&list, root, session);
    }

    async fn apply(&self, cwd: &Path, path: &str, before: &str, after: &str) -> String {
        self.cli(
            cwd,
            &[
                "apply",
                "--path",
                path,
                "--target",
                before,
                "--replacement",
                after,
            ],
        )
        .await
    }

    async fn rollback(&self, root: &Path, session: &str) {
        let preview = self
            .cli(root, &["checkpoint", "rollback", "before", "--dry-run"])
            .await;
        assert_scope(&preview, root, session);
        let rev = preview
            .lines()
            .find_map(|line| line.strip_prefix("plan_rev: "))
            .unwrap_or_else(|| panic!("missing rollback plan: {preview}"));
        let result = self
            .cli(
                root,
                &["checkpoint", "rollback", "before", "--plan-rev", rev],
            )
            .await;
        assert_scope(&result, root, session);
    }

    async fn shutdown(mut self) {
        drop(self.child.stdin.take());
        let status = timeout(SHUTDOWN_TIMEOUT, self.child.wait())
            .await
            .expect("MCP shutdown timed out")
            .expect("wait for MCP exit");
        assert!(status.success(), "MCP exited with {status}");
        for entry in fs::read_dir(self.state.path().join("ipc")).expect("read IPC directory") {
            let name = entry.expect("read IPC entry").file_name();
            let name = name.to_string_lossy();
            assert!(!name.starts_with("session-"), "leaked {name}");
        }
    }
}

#[tokio::test]
async fn blank_read_session_forwards_the_callers_history_over_ipc() {
    let ws = TempDirGuard::new("read-history");
    let root = ws.path();
    fs::write(root.join("file.txt"), "caller text\n").unwrap();
    let host = IpcHost::start(root, &[]).await;
    host.register(root, "resident").await;

    let first = timeout(
        CALL_TIMEOUT,
        command(host.state.path(), root)
            .env("AGYRS_SESSION_ID", "caller")
            .args(["read", "--session-id", "  ", "file.txt"])
            .output(),
    )
    .await
    .expect("caller read timed out")
    .expect("caller read");
    assert!(first.status.success(), "{}", stderr_str(&first));
    assert!(stdout_str(&first).contains("caller text"));
    let caller = host
        .cli(
            root,
            &["read", "--session-id", "caller", "--dedup", "file.txt"],
        )
        .await;
    assert!(caller.contains("Unchanged"), "{caller}");
    let resident = host.cli(root, &["read", "--dedup", "file.txt"]).await;
    assert!(resident.contains("caller text"), "{resident}");
    host.shutdown().await;
}

#[tokio::test]
async fn ipc_source_coverage_follows_the_caller_and_skips_ambiguous_reads() {
    let ws = TempDirGuard::new("source-coverage");
    let root = ws.path();
    for name in ["inspected", "packed", "analyzed", "anonymous"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}() {{}}\n"),
        )
        .unwrap();
    }
    let mut host = IpcHost::start(root, &[]).await;
    host.register(root, "resident").await;
    for (index, session) in ["resident", "caller", "inherited", "default"]
        .iter()
        .enumerate()
    {
        host.tool(
            index as u64 + 10,
            "checkpoint",
            json!({"action":"mark", "label":"before", "session_id":session}),
        )
        .await;
    }
    let inspect = [
        "inspect",
        "--mode",
        "static",
        "--path",
        "inspected.rs",
        "--symbol",
        "inspected",
    ];
    for (args, marker, codex) in [
        (&inspect[..], "fn inspected", true),
        (&["pack", "packed.rs"][..], "fn packed", false),
        (
            &["analyze", "pack_context", "analyzed.rs"][..],
            "fn analyzed",
            true,
        ),
    ] {
        let mut caller = command(host.state.path(), root);
        if codex {
            caller
                .env("AGYRS_SESSION_ID", "inherited")
                .env("CODEX_THREAD_ID", "caller");
        } else {
            caller.env("AGYRS_SESSION_ID", "caller");
        }
        let output = timeout(CALL_TIMEOUT, caller.args(args).output())
            .await
            .expect("source read timed out")
            .expect("source read");
        assert!(output.status.success(), "{args:?}: {}", stderr_str(&output));
        assert!(
            stdout_str(&output).contains(marker),
            "{args:?}: {}",
            stdout_str(&output)
        );
    }

    // Both conversations now own this root. A plain read must still work without an ID.
    let event = json!({"workspacePaths": [root], "conversationId": "caller"});
    host.run(root, &["session-start"], Some(&event)).await;
    let anonymous = host.cli(root, &["pack", "anonymous.rs"]).await;
    assert!(anonymous.contains("fn anonymous"), "{anonymous}");

    for (id, session, expected) in [
        (2, "resident", json!([])),
        (
            3,
            "caller",
            json!(["analyzed.rs", "inspected.rs", "packed.rs"]),
        ),
        (4, "inherited", json!([])),
        (5, "default", json!([])),
    ] {
        let result = host
            .rpc(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name":"changes", "arguments": {
                    "cwd":root, "session_id":session, "read_coverage":true, "target":"before"
                }}
            }))
            .await;
        assert_ne!(result["isError"], true, "session={session}: {result}");
        let rows = &result["structuredContent"]["read_coverage"];
        let mut files: Vec<_> = rows
            .as_array()
            .expect("read coverage")
            .iter()
            .map(|row| row["path"].as_str().expect("covered file"))
            .collect();
        files.sort_unstable();
        assert_eq!(json!(files), expected, "session={session}: {rows}");
    }
    host.shutdown().await;
}

#[tokio::test]
async fn anonymous_source_reads_do_not_join_either_of_two_same_root_residents() {
    let ws = TempDirGuard::new("two-readers");
    let root = ws.path();
    for name in [
        "inspected",
        "packed",
        "analyzed",
        "named",
        "left_inspected",
        "left_packed",
        "left_analyzed",
        "left_read",
        "right_packed",
    ] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}() {{}}\n"),
        )
        .unwrap();
    }
    let mut left = IpcHost::start(root, &[]).await;
    let mut right = IpcHost::start(root, &[]).await;
    left.register(root, "left").await;
    right.register(root, "right").await;

    // Register in separate windows, then let a third CLI discover both live workers.
    let client = TempDirGuard::new("anonymous-reader");
    let ipc = client.path().join("ipc");
    fs::create_dir_all(&ipc).unwrap();
    for host in [&left, &right] {
        let record = format!("session-{}.json", host.child.id().unwrap());
        fs::copy(
            host.state.path().join("ipc").join(&record),
            ipc.join(record),
        )
        .unwrap();
    }
    let inspect = ["inspect", "--mode", "static", "--symbol", "inspected"];
    let left_inspect = ["inspect", "--mode", "static", "--symbol", "left_inspected"];
    for (args, name, env_var) in [
        (&inspect[..], "inspected", None),
        (&["pack", "packed.rs"][..], "packed", None),
        (
            &["analyze", "pack_context", "analyzed.rs"][..],
            "analyzed",
            None,
        ),
        (
            &["pack", "named.rs"][..],
            "named",
            Some(("CODEX_THREAD_ID", "caller")),
        ),
        (
            &left_inspect[..],
            "left_inspected",
            Some(("CODEX_THREAD_ID", "left")),
        ),
        (
            &["pack", "left_packed.rs"][..],
            "left_packed",
            Some(("AGYRS_SESSION_ID", "left")),
        ),
        (
            &["analyze", "pack_context", "left_analyzed.rs"][..],
            "left_analyzed",
            Some(("CODEX_THREAD_ID", "left")),
        ),
        (
            &["read", "--session-id", "left", "left_read.rs"][..],
            "left_read",
            None,
        ),
        (
            &["pack", "right_packed.rs"][..],
            "right_packed",
            Some(("CODEX_THREAD_ID", "right")),
        ),
    ] {
        let mut cmd = command(client.path(), root);
        if let Some((key, value)) = env_var {
            cmd.env(key, value);
        }
        let output = timeout(CALL_TIMEOUT, cmd.args(args).output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr_str(&output));
        assert!(
            stdout_str(&output).contains(&format!("fn {name}")),
            "{output:?}"
        );
    }

    let mut named_hits = 0;
    for host in [&mut left, &mut right] {
        let reads = host.tool(2, "read_slices", json!({
            "dedup":true,"slices":[{"path":"inspected.rs"},{"path":"packed.rs"},{"path":"analyzed.rs"}]
        })).await;
        for name in ["inspected", "packed", "analyzed"] {
            assert!(reads.contains(&format!("fn {name}")), "{reads}");
        }
        let named = host
            .tool(
                3,
                "read_slices",
                json!({
                    "session_id":"caller", "dedup":true, "slices":[{"path":"named.rs"}]
                }),
            )
            .await;
        named_hits += usize::from(named.contains("Unchanged"));
    }
    assert_eq!(named_hits, 1);

    // Older resident `left` and newer resident `right` each receive their own session's reads.
    let left_slices = json!([
        {"path":"left_inspected.rs"},
        {"path":"left_packed.rs"},
        {"path":"left_analyzed.rs"},
        {"path":"left_read.rs"}
    ]);
    let left_on_left = left
        .tool(
            4,
            "read_slices",
            json!({"session_id":"left", "dedup":true, "slices": left_slices}),
        )
        .await;
    let left_on_right = right
        .tool(
            4,
            "read_slices",
            json!({"session_id":"left", "dedup":true, "slices": left_slices}),
        )
        .await;
    for name in [
        "left_inspected",
        "left_packed",
        "left_analyzed",
        "left_read",
    ] {
        assert!(
            !left_on_left.contains(&format!("fn {name}")),
            "{left_on_left}"
        );
        assert!(
            left_on_right.contains(&format!("fn {name}")),
            "{left_on_right}"
        );
    }
    assert!(left_on_left.contains("Unchanged"), "{left_on_left}");

    let right_on_right = right
        .tool(
            5,
            "read_slices",
            json!({"session_id":"right", "dedup":true, "slices":[{"path":"right_packed.rs"}]}),
        )
        .await;
    let right_on_left = left
        .tool(
            5,
            "read_slices",
            json!({"session_id":"right", "dedup":true, "slices":[{"path":"right_packed.rs"}]}),
        )
        .await;
    assert!(right_on_right.contains("Unchanged"), "{right_on_right}");
    assert!(right_on_left.contains("fn right_packed"), "{right_on_left}");

    left.shutdown().await;
    right.shutdown().await;
}

#[tokio::test]
async fn nested_workspaces_isolate_interleaved_ipc_cli_edits_and_rollbacks() {
    let ws = TempDirGuard::new("nested");
    let root = ws.path();
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    let parent_file = root.join("parent.txt");
    let child_file = nested.join("child.txt");
    fs::write(&parent_file, "p0").unwrap();
    fs::write(&child_file, "c0").unwrap();
    let mut host = IpcHost::start(root, &[]).await;
    host.register(root, "parent-session").await;
    host.register(&nested, "child-session").await;
    for cwd in [root, nested.as_path()] {
        host.cli(cwd, &["checkpoint", "mark", "before"]).await;
    }

    let parent = host.apply(root, "parent.txt", "p0", "p1").await;
    assert_scope(&parent, root, "parent-session");
    // The deepest declared target owns the edit even when the caller is in the parent.
    let child = host.apply(root, "nested/child.txt", "c0", "c1").await;
    assert_scope(&child, &nested, "child-session");
    let parent = host
        .tool(
            2,
            "apply_edits",
            json!({
                "cwd": root, "edits": [{"path":"parent.txt", "target":"p1", "replacement":"p2"}]
            }),
        )
        .await;
    assert_scope(&parent, root, "parent-session");
    let child = host.apply(&nested, "child.txt", "c1", "c2").await;
    assert_scope(&child, &nested, "child-session");

    let parent = host.cli(root, &["checkpoint", "list"]).await;
    let child = host.cli(&nested, &["checkpoint", "list"]).await;
    assert!(
        parent.contains("parent.txt") && !parent.contains("child.txt"),
        "{parent}"
    );
    assert!(
        child.contains("child.txt") && !child.contains("parent.txt"),
        "{child}"
    );
    assert_eq!(fs::read_to_string(&parent_file).unwrap(), "p2");
    assert_eq!(fs::read_to_string(&child_file).unwrap(), "c2");
    host.rollback(root, "parent-session").await;
    assert_eq!(fs::read_to_string(&parent_file).unwrap(), "p0");
    assert_eq!(fs::read_to_string(&child_file).unwrap(), "c2");
    host.rollback(&nested, "child-session").await;
    assert_eq!(fs::read_to_string(&parent_file).unwrap(), "p0");
    assert_eq!(fs::read_to_string(&child_file).unwrap(), "c0");
    host.shutdown().await;
}
