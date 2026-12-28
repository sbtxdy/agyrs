use super::*;
use crate::registry::Profile;
use agyrs_core::mcp_proto::DEFAULT_CACHE_TTL_MS;
use agyrs_shell::mcp::JSONRPC_RESOURCE_NOT_FOUND;
use std::time::Instant;

#[tokio::test]
async fn host_exit_stops_session_with_open_stdio() {
    let (mut host, server) = tokio::io::duplex(32);
    let (reader, writer) = tokio::io::split(server);
    let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
    let exit = CancellationToken::new();
    let task = tokio::spawn(serve_io(
        BufReader::new(reader),
        writer,
        registry,
        None,
        None,
        exit.clone(),
    ));
    tokio::io::AsyncWriteExt::write_all(&mut host, b"Content-Length: x\n\n")
        .await
        .expect("send invalid frame");
    let mut first = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::io::AsyncReadExt::read_exact(&mut host, &mut first),
    )
    .await
    .expect("reply started")
    .expect("first reply byte");
    exit.cancel();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("session stopped")
        .expect("join")
        .expect("shutdown");
}

fn test_session_with_options(
    profile: Profile,
    read_only: bool,
) -> (UnifiedSession, RequestContext) {
    let (peer, _driver) = create_peer();
    let registry = Registry::select(profile, None, None, read_only).expect("valid profile");
    let session = UnifiedSession::new(peer.clone(), registry, Some(std::env::temp_dir()));
    let ctx = RequestContext {
        cancel: CancellationToken::new(),
        progress_token: None,
        peer,
        modern_2026: true,
        entered_at: Instant::now(),
        turn: None,
    };
    (session, ctx)
}

fn test_session(profile: Profile) -> (UnifiedSession, RequestContext) {
    test_session_with_options(profile, false)
}

#[tokio::test]
async fn session_edit_call_rejects_configured_read_only_path() {
    let root = std::env::temp_dir().join(format!(
        "agyrs-session-read-only-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    let protected = root.join("protected");
    std::fs::create_dir_all(&protected).expect("create protected directory");
    let target = protected.join("created.txt");
    let (peer, _driver) = create_peer();
    let registry = Registry::select(Profile::All, None, None, false).expect("registry");
    let session = UnifiedSession::with_read_only_dirs(
        peer.clone(),
        registry,
        Some(root.clone()),
        vec![protected.clone()],
    );
    let call = RequestContext {
        cancel: CancellationToken::new(),
        progress_token: None,
        peer,
        modern_2026: true,
        entered_at: Instant::now(),
        turn: None,
    };

    let result = session
        .call_tool(
            "apply_edits".to_owned(),
            json!({
                "cwd": root.to_string_lossy(),
                "edits": [{"path":"protected/created.txt", "create":"blocked"}]
            }),
            call,
        )
        .await;
    let message = result["content"][0]["text"].as_str().unwrap_or("");
    assert_eq!(result["isError"], true, "{result}");
    assert!(message.contains("read-only"), "{message}");
    assert!(!target.exists(), "read-only target was created");

    session.shell.close().await;
    std::fs::remove_dir(&protected).expect("remove protected directory");
    std::fs::remove_dir(&root).expect("remove workspace");
}

fn resource_uris(val: &Value) -> Vec<&str> {
    val["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|item| item["uri"].as_str())
        .collect()
}

fn prompt_names(val: &Value) -> Vec<&str> {
    val["prompts"]
        .as_array()
        .expect("prompts array")
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect()
}

fn template_uris(val: &Value) -> Vec<&str> {
    val["resourceTemplates"]
        .as_array()
        .expect("resourceTemplates array")
        .iter()
        .filter_map(|item| item["uriTemplate"].as_str())
        .collect()
}

#[tokio::test]
async fn unified_session_scopes_prompts_and_resources_by_profile() {
    // 1. Profile::All exposes both consolidated skill guides, resources, and capabilities.
    let (all, all_ctx) = test_session(Profile::All);
    let instructions = all.instructions().expect("unified instructions");
    assert!(
        instructions.contains("exec_batch for 1-16 independent commands with optional fail_fast")
    );
    for hint in [
        "agyrs-code-intel-guide",
        "agyrs-edit-shell-guide",
        "absolute cwd",
    ] {
        assert_eq!(instructions.matches(hint).count(), 1, "{instructions}");
    }
    assert_eq!(
        prompt_names(&all.list_prompts()),
        vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
    );
    for pname in ["agyrs-code-intel-guide", "agyrs-edit-shell-guide"] {
        assert!(all.get_prompt(pname).is_ok(), "missing prompt {pname}");
    }
    let all_caps = all.initialize_capabilities();
    assert!(all_caps.get("prompts").is_some());
    assert!(all_caps.get("resources").is_some());
    let all_res = all.list_resources();
    let all_uris = resource_uris(&all_res);
    assert_eq!(
        all_uris,
        vec![
            "skill://agyrs-code-intel/SKILL.md",
            "skill://agyrs-edit-shell/SKILL.md",
        ]
    );
    assert!(template_uris(&all.list_resource_templates()).is_empty());
    let all_log_err = all
        .read_resource_async("agyrs-shell://logs/log-1", all_ctx.clone())
        .await
        .expect_err("removed agyrs-shell://logs resource must return not found");
    assert_eq!(all_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    for uri in &all_uris {
        let read = all
            .read_resource_async(uri, all_ctx.clone())
            .await
            .unwrap_or_else(|e| panic!("failed to read {uri}: {e:?}"));
        assert!(
            read["contents"][0]["text"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }
    let unknown_err = all
        .read_resource_async("skill://unknown/SKILL.md", all_ctx)
        .await
        .expect_err("unknown skill URI must fail");
    assert_eq!(unknown_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    all.shell.close().await;

    // 2. Profile::Code exposes code-intel + edit-shell guides (apply_edits/checkpoint enabled).
    let (code, code_ctx) = test_session(Profile::Code);
    assert_eq!(
        prompt_names(&code.list_prompts()),
        vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
    );
    let code_caps = code.initialize_capabilities();
    assert!(code_caps.get("prompts").is_some());
    assert!(code_caps.get("resources").is_some());
    assert!(code.get_prompt("agyrs-code-intel-guide").is_ok());
    assert!(code.get_prompt("agyrs-edit-shell-guide").is_ok());
    assert!(code.instructions().unwrap().contains("absolute cwd"));
    assert!(code.get_prompt("agyrs-recon-guide").is_err());
    let code_res = code.list_resources();
    let code_uris = resource_uris(&code_res);
    assert_eq!(
        code_uris,
        vec![
            "skill://agyrs-code-intel/SKILL.md",
            "skill://agyrs-edit-shell/SKILL.md",
        ]
    );
    assert!(template_uris(&code.list_resource_templates()).is_empty());
    let old_shell_skill_err = code
        .read_resource_async("skill://agyrs-shell/SKILL.md", code_ctx.clone())
        .await
        .expect_err("legacy skill://agyrs-shell URI must return not found");
    assert_eq!(old_shell_skill_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    let shell_log_err = code
        .read_resource_async("agyrs-shell://logs/log-1", code_ctx.clone())
        .await
        .expect_err("Profile::Code must reject shell log resource");
    assert_eq!(shell_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    assert!(
        code.read_resource_async("skill://agyrs-code-intel/SKILL.md", code_ctx)
            .await
            .is_ok()
    );
    code.shell.close().await;

    // 3. Profile::Shell exposes only agyrs-edit-shell-guide + skill://agyrs-edit-shell/SKILL.md.
    let (shell, shell_ctx) = test_session(Profile::Shell);
    let shell_instr = shell.instructions().expect("shell instructions");
    assert_eq!(shell_instr.matches("agyrs-edit-shell-guide").count(), 1);
    assert!(
        shell_instr.contains("exec_batch for 1-16 independent commands with optional fail_fast")
    );
    assert!(
        shell_instr.contains("Always pass absolute cwd when the tool accepts it"),
        "{shell_instr}"
    );
    assert!(
        !shell_instr.contains("Pass cwd for project commands."),
        "{shell_instr}"
    );
    assert_eq!(
        prompt_names(&shell.list_prompts()),
        vec!["agyrs-edit-shell-guide"]
    );
    assert!(shell.get_prompt("agyrs-edit-shell-guide").is_ok());
    assert!(shell.get_prompt("agyrs-code-intel-guide").is_err());
    let shell_res = shell.list_resources();
    let shell_uris = resource_uris(&shell_res);
    assert_eq!(shell_uris, vec!["skill://agyrs-edit-shell/SKILL.md"]);
    assert!(template_uris(&shell.list_resource_templates()).is_empty());
    let shell_log_err = shell
        .read_resource_async("agyrs-shell://logs/log-1", shell_ctx.clone())
        .await
        .expect_err("Profile::Shell must reject removed shell log resource");
    assert_eq!(shell_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    let snap_err = shell
        .read_resource_async("agyrs://snapshot", shell_ctx.clone())
        .await
        .expect_err("Profile::Shell must reject snapshot resource");
    assert_eq!(snap_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    let code_skill_err = shell
        .read_resource_async("skill://agyrs-code-intel/SKILL.md", shell_ctx.clone())
        .await
        .expect_err("Profile::Shell must reject code-intel skill resource");
    assert_eq!(code_skill_err.code, JSONRPC_RESOURCE_NOT_FOUND);
    assert!(
        shell
            .read_resource_async("skill://agyrs-edit-shell/SKILL.md", shell_ctx)
            .await
            .is_ok()
    );
    shell.shell.close().await;

    // 4. Profile::All --read-only keeps code-intel + read-only edit-shell guide; omits write/bash prose.
    let (all_ro, all_ro_ctx) = test_session_with_options(Profile::All, true);
    assert_eq!(
        prompt_names(&all_ro.list_prompts()),
        vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
    );
    let ro_instr = all_ro.instructions().expect("all ro instructions");
    assert!(
        ro_instr.starts_with("Inspect workspace source (read-only;"),
        "{ro_instr}"
    );
    assert!(!ro_instr.contains("apply_edits"), "{ro_instr}");
    assert!(!ro_instr.contains("bash, pwsh"), "{ro_instr}");
    let ro_shell_guide = all_ro
        .get_prompt("agyrs-edit-shell-guide")
        .expect("read-only edit-shell guide");
    let ro_shell_body = ro_shell_guide["messages"][0]["content"]["text"]
        .as_str()
        .expect("guide body");
    assert!(!ro_shell_body.contains("exec_batch"), "{ro_shell_body}");
    assert!(!ro_shell_body.contains("job_start"), "{ro_shell_body}");
    assert!(ro_shell_body.contains("log_read"), "{ro_shell_body}");
    assert!(ro_shell_body.contains("utf-16le"), "{ro_shell_body}");
    assert!(!ro_shell_body.contains("utf-16be"), "{ro_shell_body}");
    assert!(!ro_shell_body.contains("gbk"), "{ro_shell_body}");
    let ro_resources = all_ro.list_resources();
    let ro_shell_meta = ro_resources["resources"]
        .as_array()
        .expect("ro resources array")
        .iter()
        .find(|r| r["uri"] == "skill://agyrs-edit-shell/SKILL.md")
        .expect("edit-shell resource in all --read-only");
    let expected_ro_guide =
        agyrs_shell::shared::tools::inspection_guide_body(&all_ro.registry.shell_filter());
    assert_eq!(ro_shell_body, expected_ro_guide.trim());
    let ro_shell_res = all_ro
        .read_resource_async("skill://agyrs-edit-shell/SKILL.md", all_ro_ctx.clone())
        .await
        .expect("read-only edit-shell resource");
    let markdown = ro_shell_res["contents"][0]["text"].as_str().unwrap();
    assert!(markdown.starts_with("---\nname: agyrs-edit-shell\n"));
    assert_eq!(ro_shell_meta["size"], json!(markdown.len()));
    assert_eq!(
        agyrs_shell::shared::tools::strip_frontmatter(markdown),
        ro_shell_body
    );
    assert!(
        all_ro
            .read_resource_async("skill://agyrs-recon/SKILL.md", all_ro_ctx)
            .await
            .is_err()
    );
    all_ro.shell.close().await;

    // 5. Profile::Code --read-only keeps code-intel guide only and omits edit-shell guide & edit prose.
    let (code_ro, code_ro_ctx) = test_session_with_options(Profile::Code, true);
    assert_eq!(
        prompt_names(&code_ro.list_prompts()),
        vec!["agyrs-code-intel-guide"]
    );
    assert!(code_ro.get_prompt("agyrs-edit-shell-guide").is_err());
    assert!(
        code_ro
            .read_resource_async("skill://agyrs-edit-shell/SKILL.md", code_ro_ctx)
            .await
            .is_err()
    );
    let code_ro_instr = code_ro.instructions().expect("code ro instructions");
    assert!(
        !code_ro_instr.to_ascii_lowercase().contains("edit"),
        "{code_ro_instr}"
    );
    code_ro.shell.close().await;
}

#[tokio::test]
async fn rename_symbol_only_session_omits_read_only_and_exposes_edit_shell_guide() {
    let (peer, _driver) = create_peer();
    let registry = Registry::select(Profile::All, Some("rename_symbol"), None, false)
        .expect("rename_symbol selection");
    let session = UnifiedSession::new(peer.clone(), registry, Some(std::env::temp_dir()));
    let ctx = RequestContext {
        cancel: CancellationToken::new(),
        progress_token: None,
        peer,
        modern_2026: true,
        entered_at: Instant::now(),
        turn: None,
    };
    let instr = session.instructions().expect("rename_symbol instructions");
    assert!(
        !instr.to_ascii_lowercase().contains("read-only"),
        "rename_symbol session must not advertise read-only: {instr}"
    );
    assert!(
        instr.contains("rename_symbol") && instr.contains("agyrs-edit-shell-guide"),
        "instructions should list rename_symbol and edit-shell guide: {instr}"
    );
    assert_eq!(
        prompt_names(&session.list_prompts()),
        vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
    );
    assert!(session.get_prompt("agyrs-edit-shell-guide").is_ok());
    assert!(
        session
            .read_resource_async("skill://agyrs-edit-shell/SKILL.md", ctx)
            .await
            .is_ok()
    );
    session.shell.close().await;
}

#[tokio::test]
async fn unified_session_caches_both_legacy_and_modern_2026_tools_list() {
    let (session, _ctx) = test_session(Profile::All);
    let legacy_raw = session
        .list_tools_raw_json()
        .expect("legacy cached tools json");
    let modern_raw = session
        .list_tools_raw_json_2026()
        .expect("modern 2026 cached tools json");
    let legacy: Value = serde_json::from_str(legacy_raw).expect("valid legacy json");
    let modern: Value = serde_json::from_str(modern_raw).expect("valid modern json");
    assert_eq!(legacy["tools"], modern["tools"]);
    assert_eq!(modern["resultType"], "complete");
    assert_eq!(modern["ttlMs"], DEFAULT_CACHE_TTL_MS);
    assert_eq!(modern["cacheScope"], "public");
    assert_eq!(
        legacy["tools"].as_array().map(Vec::len),
        Some(session.registry.tool_names().len())
    );
    session.shell.close().await;
}

#[tokio::test]
async fn modern_2026_delayed_client_info_refreshes_host_profile_and_tools_json_cache() {
    use agyrs_core::limits::{ANTIGRAVITY_INLINE_MAX_BYTES, CODEX_INLINE_MAX_BYTES, HostProfile};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    if std::env::var_os("AGYRS_HOST_PROFILE").is_some()
        || std::env::var_os("AGYRS_MAX_INLINE_BYTES").is_some()
        || std::env::var_os("AGYRS_OUTPUT_PROFILE").is_some()
        || std::env::var_os("AGYRS_READ_EXPAND").is_some()
    {
        // Isolate ambient overrides without mutating other parallel tests' environment.
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!(
            "{module}::modern_2026_delayed_client_info_refreshes_host_profile_and_tools_json_cache"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env_remove("AGYRS_HOST_PROFILE")
            .env_remove("AGYRS_MAX_INLINE_BYTES")
            .env_remove("AGYRS_OUTPUT_PROFILE")
            .env_remove("AGYRS_READ_EXPAND")
            .output()
            .unwrap();
        let summary = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && summary.contains("1 passed"),
            "{summary} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    // 1. Direct session API: querying host_profile/tools_json_pair before clientInfo must not lock Generic.
    let (session, _ctx) = test_session(Profile::All);
    let initial_host = session.shell.host_profile();
    let initial_modern: Value = serde_json::from_str(
        session
            .list_tools_raw_json_2026()
            .expect("initial 2026 tools json"),
    )
    .expect("valid initial 2026 json");
    {
        assert_eq!(initial_host.kind, HostKind::Generic);
    }

    // Blank/whitespace clientInfo must remain unlocked.
    session.on_client_info("");
    session.on_client_info("   ");
    {
        assert_eq!(session.shell.host_profile().kind, HostKind::Generic);
    }

    // Delayed clientInfo="codex" must lock Codex and refresh cached tools JSON (budget, eager, _meta).
    session.on_client_info("codex");
    let expected_codex = HostProfile::resolve("codex");
    assert_eq!(session.shell.host_profile().kind, expected_codex.kind);
    assert_eq!(
        session.shell.host_profile().inline_max_bytes,
        expected_codex.inline_max_bytes
    );
    let codex_modern: Value = serde_json::from_str(
        session
            .list_tools_raw_json_2026()
            .expect("refreshed codex 2026 tools json"),
    )
    .expect("valid codex 2026 json");
    let codex_legacy: Value = serde_json::from_str(
        session
            .list_tools_raw_json()
            .expect("refreshed codex legacy tools json"),
    )
    .expect("valid codex legacy json");
    assert_eq!(codex_modern["tools"], codex_legacy["tools"]);

    {
        assert_ne!(initial_modern["tools"], codex_modern["tools"]);
        let instructions = session.instructions().expect("Codex instructions");
        let preview: String = instructions.chars().take(247).collect();
        assert!(preview.starts_with("Deps: analyze(action=pack_context,"));
        assert!(preview.contains("One small file: one read."));
        assert!(preview.contains("Batch reads"));
        assert!(instructions.contains("Promise.all for independent reads"));
        assert!(instructions.contains("analyze(action=symbol_refs,symbol,def_file) for aliases"));
        assert!(preview.contains("analyze(cwd,action=task_context,symbol[,def_file])"));
        assert!(preview.contains("action=pack_context,paths,from_deps"));
        assert!(preview.contains("absolute cwd"));
        assert!(preview.contains("text(r.structuredContent?.text ?? r.content)"));
        assert!(preview.contains("apply_edits"));
        assert_eq!(instructions.matches("absolute cwd").count(), 1);
        let tools = codex_modern["tools"].as_array().expect("tools array");
        let mut eager: Vec<&str> = tools
            .iter()
            .filter(|t| t["_meta"]["anthropic/alwaysLoad"] == json!(true))
            .filter_map(|t| t["name"].as_str())
            .collect();
        eager.sort_unstable();
        assert_eq!(
            eager,
            vec!["apply_edits", "batch_search", "exec", "read_slices"]
        );
        {
            assert_eq!(
                session.shell.host_profile().inline_max_bytes,
                CODEX_INLINE_MAX_BYTES
            );
            assert!(
                tools.iter().all(|t| {
                    t["_meta"]["anthropic/maxResultSizeChars"] == json!(CODEX_INLINE_MAX_BYTES)
                }),
                "expected Codex maxResultSizeChars on every tool"
            );
        }
        // Once locked by the first non-empty clientInfo, subsequent clientInfo must not override it.
        session.on_client_info("antigravity");
        assert_eq!(session.shell.host_profile().kind, HostKind::Codex);
    }
    session.shell.close().await;

    // 2. Delayed Antigravity clientInfo on a fresh session refreshes to Antigravity budget.
    let (agy_session, _ctx2) = test_session(Profile::All);
    let _ = agy_session.list_tools_raw_json_2026();
    agy_session.on_client_info("Antigravity CLI");
    {
        assert_eq!(agy_session.shell.host_profile().kind, HostKind::Antigravity);
        {
            let agy_modern: Value = serde_json::from_str(
                agy_session
                    .list_tools_raw_json_2026()
                    .expect("antigravity 2026 tools json"),
            )
            .expect("valid antigravity json");
            let tools = agy_modern["tools"].as_array().expect("tools array");
            assert_eq!(tools.len(), 15);
            assert!(tools.iter().all(|tool| tool.get("_meta").is_none()));
            let read = tools
                .iter()
                .find(|tool| tool["name"] == "read_slices")
                .expect("read_slices");
            assert_eq!(
                read["inputSchema"]["properties"]["max_chars"]["maximum"],
                ANTIGRAVITY_INLINE_MAX_BYTES
            );
            assert_eq!(
                agy_session.initialize_capabilities(),
                json!({"tools":{"listChanged":false}})
            );
            assert_eq!(
                agy_session.discover_capabilities(),
                agy_session.initialize_capabilities()
            );
            assert!(prompt_names(&agy_session.list_prompts()).is_empty());
            assert!(resource_uris(&agy_session.list_resources()).is_empty());
            assert!(agy_session.get_prompt("agyrs-code-intel-guide").is_err());
            assert_eq!(
                agy_session
                    .read_resource("skill://agyrs-code-intel/SKILL.md")
                    .expect_err("disabled")
                    .code,
                JSONRPC_RESOURCE_NOT_FOUND
            );
            let instructions = agy_session.instructions().expect("instructions");
            assert!(
                instructions.contains("absolute cwd")
                    && instructions.contains("analyze(action=task_context,symbol[,def_file])")
                    && instructions.contains("Fixes: query")
                    && instructions.contains("Deps: pack_context")
                    && instructions.contains("full user permissions")
            );
            assert!(!instructions.contains("symbol_refs"));
            assert!(!instructions.contains("guide") && instructions.len() < 160);
        }
    }
    agy_session.shell.close().await;

    // 3. Wire-level Modern2026: server/discover + tools/list without clientInfo, then tools/list with codex clientInfo.
    {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);
        let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let exit = CancellationToken::new();
        let serve_task = tokio::spawn(serve_io(
            BufReader::new(server_read),
            server_write,
            registry,
            Some(std::env::temp_dir()),
            None,
            exit.clone(),
        ));

        let reqs = [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": {
                    "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {
                    "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": { "name": "codex", "version": "1.0" }
                    }
                }
            }),
        ];
        for req in reqs {
            client_write
                .write_all(format!("{req}\n").as_bytes())
                .await
                .expect("write rpc");
        }
        client_write.flush().await.expect("flush");

        let mut replies = Vec::new();
        let mut line = String::new();
        for _ in 0..3 {
            line.clear();
            let n =
                tokio::time::timeout(Duration::from_secs(5), client_reader.read_line(&mut line))
                    .await
                    .expect("reply timeout")
                    .expect("read line");
            assert!(n > 0, "unexpected EOF");
            replies.push(serde_json::from_str::<Value>(line.trim()).expect("valid json"));
        }

        let list_before = replies
            .iter()
            .find(|m| m["id"] == 2)
            .expect("first tools/list reply");
        let list_after = replies
            .iter()
            .find(|m| m["id"] == 3)
            .expect("second tools/list reply");
        let before_tools = list_before["result"]["tools"]
            .as_array()
            .expect("before tools");
        let after_tools = list_after["result"]["tools"]
            .as_array()
            .expect("after tools");
        assert!(
            before_tools
                .iter()
                .all(|t| t["_meta"].get("anthropic/maxResultSizeChars").is_none()),
            "initial Generic tools/list must omit maxResultSizeChars"
        );
        assert!(
            after_tools.iter().all(|t| {
                t["_meta"]["anthropic/maxResultSizeChars"] == json!(CODEX_INLINE_MAX_BYTES)
            }),
            "delayed Codex clientInfo must refresh tools/list maxResultSizeChars"
        );

        drop(client_write);
        drop(client_reader);
        exit.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), serve_task)
            .await
            .expect("serve_io finish")
            .expect("join");
        assert!(res.is_ok(), "serve_io failed: {res:?}");
    }
}

#[tokio::test]
async fn unified_session_demotes_analyze_tools_from_mcp_while_keeping_ipc_only_code_dispatch() {
    let (all, all_ctx) = test_session(Profile::All);
    let listed: Vec<String> = all
        .list_tools()
        .into_iter()
        .filter_map(|v| v["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(listed.len(), 15);
    assert!(listed.contains(&"rename_symbol".to_string()));
    assert!(!listed.iter().any(|n| matches!(
        n.as_str(),
        "diff_impact" | "dep_graph" | "affected_tests" | "symbol_refs" | "pack_context"
    )));
    assert!(all.code.has_ipc_tool("diff_impact"));
    assert!(all.code.has_ipc_tool("dep_graph"));
    assert!(all.code.has_ipc_tool("affected_tests"));
    assert!(all.code.has_ipc_tool("symbol_refs"));
    assert!(all.code.has_ipc_tool("pack_context"));
    assert!(!all.code.has_tool("diff_impact"));
    assert!(!all.code.has_tool("dep_graph"));
    assert!(!all.code.has_tool("affected_tests"));
    assert!(!all.code.has_tool("symbol_refs"));
    assert!(!all.code.has_tool("pack_context"));

    for (call_name, expected) in [
        ("diff_impact", "agyrs diff-impact"),
        ("agyrs_agyrs_diff_impact", "agyrs diff-impact"),
        ("dep_graph", "agyrs dep-graph"),
        ("agyrs_agyrs_dep_graph", "agyrs dep-graph"),
        ("affected_tests", "agyrs affected-tests"),
        ("agyrs_agyrs_affected_tests", "agyrs affected-tests"),
        ("symbol_refs", "agyrs refs"),
        ("agyrs_agyrs_symbol_refs", "agyrs refs"),
        ("pack_context", "agyrs pack"),
        ("agyrs_agyrs_pack_context", "agyrs pack"),
    ] {
        let res = all
            .call_tool(call_name.to_string(), json!({}), all_ctx.clone())
            .await;
        assert_eq!(res["isError"], json!(true), "{call_name}: {res}");
        let msg = res["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("moved to CLI") && msg.contains(expected),
            "{call_name}: {msg}"
        );
    }
    all.shell.close().await;

    let (code_ro, _) = test_session_with_options(Profile::Code, true);
    assert_eq!(code_ro.list_tools().len(), 7);
    assert!(code_ro.code.has_tool("changes"));
    assert!(code_ro.code.has_tool("inspect"));
    assert!(code_ro.code.has_tool("trace"));
    assert!(!code_ro.code.has_tool("verify_delta"));
    assert!(!code_ro.code.has_tool("code_actions"));
    assert!(code_ro.code.has_ipc_tool("diff_impact"));
    assert!(code_ro.code.has_ipc_tool("dep_graph"));
    assert!(code_ro.code.has_ipc_tool("affected_tests"));
    assert!(code_ro.code.has_ipc_tool("symbol_refs"));
    assert!(code_ro.code.has_ipc_tool("pack_context"));
    code_ro.shell.close().await;

    let (shell, _) = test_session(Profile::Shell);
    assert!(!shell.code.has_ipc_tool("diff_impact"));
    assert!(!shell.code.has_ipc_tool("dep_graph"));
    shell.shell.close().await;
}

#[tokio::test]
async fn migrated_cli_tool_hints_accept_both_hyphenated_and_underscored_names() {
    let (all, ctx) = test_session(Profile::All);
    for (call_name, expected) in [
        ("doctor", "agyrs doctor --json"),
        ("agyrs_agyrs_doctor", "agyrs doctor --json"),
        ("port-listeners", "agyrs port-listeners <PORT> --json"),
        ("port_listeners", "agyrs port-listeners <PORT> --json"),
        (
            "agyrs_agyrs_port-listeners",
            "agyrs port-listeners <PORT> --json",
        ),
        ("file-locks", "agyrs file-locks <PATH> --json"),
        ("file_locks", "agyrs file-locks <PATH> --json"),
        ("agyrs_agyrs_file-locks", "agyrs file-locks <PATH> --json"),
        ("diff-impact", "agyrs diff-impact"),
        ("diff_impact", "agyrs diff-impact"),
        ("agyrs_agyrs_diff-impact", "agyrs diff-impact"),
        ("dep-graph", "agyrs dep-graph"),
        ("dep_graph", "agyrs dep-graph"),
        ("agyrs_agyrs_dep-graph", "agyrs dep-graph"),
        ("affected-tests", "agyrs affected-tests"),
        ("affected_tests", "agyrs affected-tests"),
        ("agyrs_agyrs_affected-tests", "agyrs affected-tests"),
        ("symbol-refs", "agyrs refs"),
        ("symbol_refs", "agyrs refs"),
        ("refs", "agyrs refs"),
        ("agyrs_agyrs_symbol-refs", "agyrs refs"),
        ("pack-context", "agyrs pack"),
        ("pack_context", "agyrs pack"),
        ("pack", "agyrs pack"),
        ("agyrs_agyrs_pack-context", "agyrs pack"),
    ] {
        let res = all
            .call_tool(call_name.to_string(), json!({}), ctx.clone())
            .await;
        assert_eq!(res["isError"], json!(true), "{call_name}: {res}");
        let msg = res["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("moved to CLI") && msg.contains(expected),
            "{call_name}: {msg}"
        );
    }

    let unknown = all
        .call_tool("nonexistent_tool".to_string(), json!({}), ctx)
        .await;
    assert_eq!(unknown["isError"], json!(true));
    let unknown_msg = unknown["content"][0]["text"].as_str().unwrap_or("");
    assert!(!unknown_msg.contains("moved to CLI"), "{unknown_msg}");
    assert!(
        unknown_msg.contains("Tool nonexistent_tool not found"),
        "{unknown_msg}"
    );
    all.shell.close().await;
}
