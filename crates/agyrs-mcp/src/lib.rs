//! Code-engine library and hook/metadata entrypoints for `agyrs` (`--version`, `--build-info`, `session-start`, `hook-pre-tool`, `hook-post-tool`, and `hook-pre-invocation`).

mod changes;
pub mod cli;
mod code_actions;
#[cfg(test)]
mod contract_tests;
pub mod edit_services;
mod hooks;
mod inspect;
pub use hooks::publish_hook_policy;
pub mod ipc;
#[cfg(test)]
#[path = "../../../tests/isolated_plugin_data.rs"]
mod isolated_plugin_data;
mod lsp_pos;
pub(crate) mod lsp_rename;
pub(crate) mod lsp_tools;
pub mod protocol;
pub(crate) mod roots;
mod schema;
pub mod tools;
mod trace;
mod verify_delta;

use crate::cli::{CliOutcome, subcommand_help_text};
#[cfg(test)]
use crate::hooks::resolve_hook_post_tool_target;
#[cfg(test)]
use crate::protocol::{McpServer, serve_stdio};
#[cfg(test)]
use crate::tools::{TOOL_SPECS, register_tools_with_mode};
#[cfg(test)]
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::time::Duration;

#[cfg(test)]
fn parse_tool_filter(raw: &str) -> Result<HashSet<String>, String> {
    let mut set = HashSet::new();
    for part in raw.split(',') {
        let name = part.trim();
        if name.is_empty() {
            continue;
        }
        if !TOOL_SPECS.iter().any(|spec| spec.name == name) {
            let supported: Vec<&str> = TOOL_SPECS.iter().map(|spec| spec.name).collect();
            return Err(format!(
                "Unknown tool '{name}'. Supported tools: {}",
                supported.join(", ")
            ));
        }
        set.insert(name.to_string());
    }
    if set.is_empty() {
        return Err("Empty --tools list".to_string());
    }
    Ok(set)
}

pub fn detect_plugin_root_from_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?;
    if parent.join("plugin.json").is_file() {
        return Some(parent.to_path_buf());
    }
    let grand = parent.parent()?;
    if grand.join("plugin.json").is_file() {
        return Some(grand.to_path_buf());
    }
    None
}

pub fn build_git_sha() -> &'static str {
    agyrs_build_info::BUILD_GIT_SHA
}

pub fn infer_tool_cwd_from_abs_targets(
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    plugin_root: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let targets = crate::roots::extract_abs_targets_for_tool(tool_name, args)?;
    agyrs_core::paths::infer_common_existing_dir(&targets, plugin_root)
}

pub fn emit_cli_outcome_sync(outcome: CliOutcome) -> ! {
    if !outcome.stdout.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(outcome.stdout.as_bytes());
        if !outcome.stdout.ends_with('\n') {
            let _ = stdout.write_all(b"\n");
        }
        let _ = stdout.flush();
    }
    if !outcome.stderr.is_empty() {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(outcome.stderr.as_bytes());
        if !outcome.stderr.ends_with('\n') {
            let _ = stderr.write_all(b"\n");
        }
        let _ = stderr.flush();
    }
    // Exit immediately after flushing so an unclosed stdin/grandchild pipe cannot stall runtime drop.
    std::process::exit(outcome.exit_code);
}

pub fn build_cli_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .thread_stack_size(MCP_WORKER_STACK_SIZE_BYTES)
        .enable_all()
        .build()
        .expect("build CLI tokio runtime")
}

const MCP_WORKER_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

pub fn build_mcp_runtime() -> tokio::runtime::Runtime {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_stack_size(MCP_WORKER_STACK_SIZE_BYTES)
        .enable_all()
        .build()
        .expect("build MCP tokio runtime")
}

fn try_hook_help(cmd: &str, args: &[String]) -> Option<CliOutcome> {
    if args.get(1).is_some_and(|a| a == "-h" || a == "--help") {
        Some(CliOutcome::ok(subcommand_help_text(cmd).unwrap_or("")))
    } else {
        None
    }
}

pub fn run_code_entry(args: Vec<String>) -> ! {
    match args.first().map(String::as_str) {
        Some("-V" | "--version") => {
            emit_cli_outcome_sync(CliOutcome::ok(format!(
                "agyrs {}",
                env!("CARGO_PKG_VERSION")
            )));
        }
        Some("--build-info") => {
            let payload = serde_json::json!({
                "name": "agyrs",
                "version": env!("CARGO_PKG_VERSION"),
                "git_sha": agyrs_build_info::BUILD_GIT_SHA,
                "git_dirty": agyrs_build_info::build_git_dirty_bool(),
                "profile": agyrs_build_info::BUILD_PROFILE,
                "target": agyrs_build_info::BUILD_TARGET,
            });
            emit_cli_outcome_sync(CliOutcome::ok(payload.to_string()));
        }
        Some("hook-codex") => {
            if let Some(outcome) = try_hook_help("hook-codex", &args) {
                emit_cli_outcome_sync(outcome);
            }
            let rt = build_cli_runtime();
            let event = args.get(1).map(String::as_str).filter(|s| !s.is_empty());
            let out = rt.block_on(hooks::codex::run_cli(event));
            emit_cli_outcome_sync(CliOutcome::ok(out));
        }
        Some("hook-pre-tool") => {
            if let Some(outcome) = try_hook_help("hook-pre-tool", &args) {
                emit_cli_outcome_sync(outcome);
            }
            let rt = build_cli_runtime();
            let out = rt.block_on(hooks::run_hook_pre_tool_cli());
            emit_cli_outcome_sync(CliOutcome::ok(out));
        }
        Some("hook-post-tool") => {
            if let Some(outcome) = try_hook_help("hook-post-tool", &args) {
                emit_cli_outcome_sync(outcome);
            }
            let preview_lines = match &args[1..] {
                [] => None,
                [flag, value] if flag == "--preview-lines" => match value.parse() {
                    Ok(lines) => Some(lines),
                    Err(_) => emit_cli_outcome_sync(CliOutcome::usage_err(
                        "--preview-lines requires a positive integer.",
                    )),
                },
                _ => emit_cli_outcome_sync(CliOutcome::usage_err(
                    "Usage: agyrs hook-post-tool [--preview-lines N]",
                )),
            };
            let rt = build_cli_runtime();
            let out = rt.block_on(hooks::run_hook_post_tool_cli(preview_lines));
            emit_cli_outcome_sync(CliOutcome::ok(out));
        }
        Some("hook-pre-invocation") => {
            if let Some(outcome) = try_hook_help("hook-pre-invocation", &args) {
                emit_cli_outcome_sync(outcome);
            }
            let rt = build_cli_runtime();
            let out = rt.block_on(hooks::run_hook_pre_invocation_cli());
            emit_cli_outcome_sync(CliOutcome::ok(out));
        }
        Some("session-start") => {
            if let Some(outcome) = try_hook_help("session-start", &args) {
                emit_cli_outcome_sync(outcome);
            }
            let rt = build_cli_runtime();
            rt.block_on(async {
                let raw_stdin = hooks::read_hook_stdin(
                    Duration::from_millis(1500),
                    hooks::SESSION_START_STDIN_CAP,
                )
                .await;
                let (ws_roots, conv_id) = hooks::parse_session_start_ipc_context(&raw_stdin);
                let (out, ()) = tokio::join!(
                    hooks::run_session_start(&raw_stdin, &ws_roots),
                    ipc::client::notify_session_start(&ws_roots, conv_id.as_deref()),
                );
                let mut stdout = tokio::io::stdout();
                let _ = stdout.write_all(out.as_bytes()).await;
                let _ = stdout.write_all(b"\n").await;
                let _ = stdout.flush().await;
            });
            // Exit immediately after flushing stdout so an unclosed host stdin pipe cannot stall
            // Tokio's Runtime::drop waiting on its internal blocking stdin reader thread.
            std::process::exit(0);
        }
        other => {
            let label = other.unwrap_or("<empty>");
            emit_cli_outcome_sync(CliOutcome::usage_err(format!(
                "Error: unsupported code-entry invocation '{label}'. Run `agyrs --help` for usage."
            )));
        }
    }
}

#[cfg(test)]
mod contract_snapshot_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Cursor;
    use tokio::io::AsyncReadExt;

    async fn run_wire_exchange(input: &[u8]) -> Vec<u8> {
        let server = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
        let reader = Cursor::new(input.to_vec());
        let (tx, mut rx) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(async move {
            serve_stdio(server, reader, tx).await;
        });
        let mut out = Vec::new();
        rx.read_to_end(&mut out).await.expect("read duplex");
        serve_task.await.expect("serve_stdio finished");
        out
    }

    #[tokio::test]
    async fn public_contract_snapshot_initialize_and_tools_list() {
        let wire = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let out = run_wire_exchange(wire.as_bytes()).await;
        let text = String::from_utf8(out).expect("utf8 output");
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect();
        assert_eq!(lines.len(), 2, "notification must not emit response");

        let init = &lines[0]["result"];
        assert_eq!(init["serverInfo"]["name"], "agyrs");
        assert_eq!(init["protocolVersion"], "2025-03-26");
        assert_eq!(init["capabilities"], json!({"tools": {}}));

        let tools = lines[1]["result"]["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "batch_search",
                "apply_edits",
                "quick_outline",
                "read_slices",
                "checkpoint",
                "analyze",
                "rename_symbol",
                "inspect",
                "code_actions",
                "trace",
                "verify_delta",
                "changes"
            ]
        );

        assert_eq!(tools[0]["inputSchema"]["required"], json!(["queries"]));
        // Host schemas forbid anyOf. The parser enforces edits or a resident plan_id.
        let apply = &tools[1]["inputSchema"];
        assert!(apply.get("required").is_none());
        assert_eq!(apply["properties"]["edits"]["minItems"], 1);
        assert_eq!(apply["properties"]["plan_id"]["type"], "string");
        assert_eq!(tools[2]["inputSchema"]["required"], json!(["paths"]));
        assert_eq!(tools[3]["inputSchema"]["required"], json!(["slices"]));
        assert_eq!(tools[4]["inputSchema"]["required"], json!(["action"]));
        assert_eq!(tools[5]["inputSchema"]["required"], json!(["action"]));
        assert_eq!(
            tools[6]["inputSchema"]["required"],
            json!(["path", "new_name"])
        );
    }

    #[tokio::test]
    async fn supports_content_length_batch_and_malformed_frame_recovery() {
        let batch = r#"[{"jsonrpc":"2.0","id":10,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":11,"method":"resources/list"}]"#;
        let framed = format!("Content-Length: {}\r\n\r\n{}", batch.len(), batch);
        let out = run_wire_exchange(framed.as_bytes()).await;
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.starts_with("Content-Length: "));
        let (_, body) = text.split_once("\r\n\r\n").expect("header sep");
        let parsed: Value = serde_json::from_str(body).expect("batch array");
        assert_eq!(parsed.as_array().expect("arr").len(), 2);

        // Malformed NDJSON line followed by a valid ping must recover cleanly.
        let mixed = "{not valid json\n{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"ping\"}\n";
        let out2 = run_wire_exchange(mixed.as_bytes()).await;
        let text2 = String::from_utf8(out2).expect("utf8");
        let msgs: Vec<Value> = text2
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["error"]["code"], -32700);
        assert_eq!(msgs[1]["id"], 99);
    }

    #[test]
    fn hook_post_tool_multi_root_probing_and_truncated_json_scanner() {
        let base =
            std::env::temp_dir().join(format!("agyrs-hook-post-tool-unit-{}", std::process::id()));
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(root_a.join("src")).expect("mkdir a/src");
        std::fs::create_dir_all(root_b.join("pkg")).expect("mkdir b/pkg");
        std::fs::write(root_b.join("pkg/only_b.rs"), "pub fn b() {}\n").expect("write b");

        // 1. Multi-root: relative file exists in root_b -> resolves to root_b.
        let p1 = json!({
            "workspacePaths": [root_a, root_b],
            "toolCall": { "args": { "Path": "pkg/only_b.rs" } }
        })
        .to_string();
        assert_eq!(
            resolve_hook_post_tool_target(&p1),
            Some((root_b.clone(), PathBuf::from("pkg/only_b.rs")))
        );

        // 2. Multi-root: deleted file missing, parent dir `pkg` exists only in root_b -> resolves to root_b.
        let p2 = json!({
            "workspacePaths": [root_a, root_b],
            "toolCall": { "args": { "file_path": "pkg/deleted.rs" } }
        })
        .to_string();
        assert_eq!(
            resolve_hook_post_tool_target(&p2),
            Some((root_b.clone(), PathBuf::from("pkg/deleted.rs")))
        );

        // 3. Multi-root: neither file nor parent exists anywhere -> falls back to first root (root_a).
        let p3 = json!({
            "workspacePaths": [root_a, root_b],
            "toolCall": { "args": { "TargetFile": "nowhere/ghost.rs" } }
        })
        .to_string();
        assert_eq!(
            resolve_hook_post_tool_target(&p3),
            Some((root_a, PathBuf::from("nowhere/ghost.rs")))
        );

        // 4. Truncated mid-JSON scanner: ignores fake quoted keys, handles escaped quotes/backslashes.
        let truncated = format!(
            "{{\"cwd\":{},\"error\":null,\"toolCall\":{{\"args\":{{\"note\":\"\\\"Path\\\": \\\"fake.rs\\\"\",\"TargetFile\":\"dir\\\\sub\\\"q.rs\",\"CodeContent\":\"unclosed...",
            json!(root_b.to_string_lossy().into_owned()),
        );
        assert_eq!(
            resolve_hook_post_tool_target(&truncated),
            Some((root_b.clone(), PathBuf::from(r#"dir\sub"q.rs"#)))
        );

        // 5. Truncated payload with non-empty error suppresses invalidation.
        let failed = format!(
            "{{\"cwd\":{},\"error\":\"boom\",\"toolCall\":{{\"args\":{{\"path\":\"pkg/only_b.rs\",\"content\":\"trunc...",
            json!(root_b.to_string_lossy().into_owned()),
        );
        assert_eq!(resolve_hook_post_tool_target(&failed), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hook_post_tool_help_returns_usage_without_reading_stdin() {
        for flag in ["--help", "-h"] {
            let out = try_hook_help(
                "hook-post-tool",
                &["hook-post-tool".to_string(), flag.to_string()],
            )
            .expect("hook-post-tool help outcome");
            assert_eq!(out.exit_code, 0);
            assert!(out.stderr.is_empty());
            assert!(out.stdout.contains("Usage: agyrs hook-post-tool"));
        }
        assert!(try_hook_help("hook-post-tool", &["hook-post-tool".to_string()]).is_none());
    }

    #[tokio::test]
    async fn hook_post_tool_invalidates_subrepo_session_from_parent_workspace_cwd() {
        use crate::ipc::client::{notify_external_writes_in_dir, try_forward_tool_in_dir};
        use crate::ipc::server::{IpcServerOptions, start_ipc_server_for_tools};
        use crate::protocol::CodeTools;
        use crate::tools::register_tools_with_mode;
        use serde_json::{Map, json};
        use std::sync::Arc;
        use tokio::sync::watch;

        let base = std::env::temp_dir().join(format!("agy-subrepo-hook80-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ipc_dir = base.join("rt");
        let work = base.join("work");
        let repo_a = work.join("repo-a");
        let src_dir = repo_a.join("src");
        let lib_rs = src_dir.join("lib.rs");
        std::fs::create_dir_all(&ipc_dir).expect("mkdir rt");
        std::fs::create_dir_all(repo_a.join(".git")).expect("mkdir .git");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");
        std::fs::write(&lib_rs, "pub fn cached_v1() -> i32 { 1 }\n").expect("write v1");

        let hook_payload = json!({
            "cwd": work,
            "toolCall": { "args": { "file_path": lib_rs } }
        })
        .to_string();
        let (resolved_ws, resolved_path) =
            resolve_hook_post_tool_target(&hook_payload).expect("resolve hook target");
        assert_eq!(resolved_ws, work);
        assert_eq!(resolved_path, lib_rs);

        // Resident IPC server registers ONLY subrepo `work/repo-a`, NOT parent `work`.
        let tools = Arc::new(CodeTools::new(
            register_tools_with_mode(None, false, None),
            true,
        ));
        let (_tx, roots_rx) = watch::channel(vec![repo_a.clone()]);
        let handle = start_ipc_server_for_tools(
            Arc::clone(&tools),
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![repo_a.clone()]),
                ..Default::default()
            },
        )
        .await
        .expect("start ipc server");

        let read_args: Map<String, Value> = json!({
            "slices": [{ "path": "src/lib.rs" }]
        })
        .as_object()
        .expect("obj")
        .clone();
        let search_args = |pat: &str| -> Map<String, Value> {
            json!({
                "queries": [{ "type": "text", "pattern": pat }]
            })
            .as_object()
            .expect("obj")
            .clone()
        };

        // Warm cache via IPC on subrepo `repo-a`.
        let warm_read = try_forward_tool_in_dir(
            "read_slices",
            &read_args,
            &repo_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("warm read via IPC");
        assert!(!warm_read.is_error, "{}", warm_read.text);
        assert!(warm_read.text.contains("cached_v1"), "{}", warm_read.text);

        let warm_search = try_forward_tool_in_dir(
            "batch_search",
            &search_args("cached_v1"),
            &repo_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("warm search via IPC");
        assert!(!warm_search.is_error, "{}", warm_search.text);
        assert!(
            warm_search.text.contains("cached_v1"),
            "{}",
            warm_search.text
        );

        // Overwrite file on disk, then invalidate via parent `work` cwd.
        std::fs::write(&lib_rs, "pub fn updated_v2() -> i32 { 2 }\n").expect("write v2");
        notify_external_writes_in_dir(&resolved_ws, &[&resolved_path], Some(&ipc_dir)).await;

        let fresh_read = try_forward_tool_in_dir(
            "read_slices",
            &read_args,
            &repo_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("fresh read via IPC");
        assert!(!fresh_read.is_error, "{}", fresh_read.text);
        assert!(
            fresh_read.text.contains("updated_v2"),
            "expected invalidated fresh read, got: {}",
            fresh_read.text
        );

        let fresh_search = try_forward_tool_in_dir(
            "batch_search",
            &search_args("updated_v2"),
            &repo_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("fresh search via IPC");
        assert!(!fresh_search.is_error, "{}", fresh_search.text);
        assert!(
            fresh_search.text.contains("updated_v2"),
            "expected invalidated fresh search, got: {}",
            fresh_search.text
        );

        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn build_mcp_runtime_workers_support_deep_stack_frames() {
        #[inline(never)]
        fn deep_stack_frame(depth: usize, acc: u64) -> u64 {
            let mut buf = [0u8; 2048];
            buf[0] = (depth & 0xff) as u8;
            let touched = std::hint::black_box(buf[0]) as u64;
            if depth == 0 {
                return acc.wrapping_add(touched);
            }
            let next = deep_stack_frame(depth - 1, acc.wrapping_add(touched));
            next.wrapping_add(std::hint::black_box(buf[2047]) as u64)
        }

        let rt = build_mcp_runtime();
        let handle = rt.spawn(async { deep_stack_frame(1400, 0) });
        let actual = rt.block_on(handle).expect("worker task must not overflow");
        let expected: u64 = (0..=1400usize).map(|d| (d & 0xff) as u64).sum();
        assert_eq!(actual, expected);
    }
}
