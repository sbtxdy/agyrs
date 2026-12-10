//! Backend dispatch for MCP App-only (`visibility: ["app"]`) UI tools.

use crate::ui_apps::UiToolSpec;
use agyrs_analyze::{query_dep_graph_structured, query_diff_impact_structured};
use agyrs_core::mcp_proto::RequestContext;
use agyrs_core::paths::{
    canonicalize_best_effort, path_to_file_uri, rel_posix_under, resolve_checked_path,
    resolve_path, to_posix_path,
};
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{CheckpointTimeline, inspect_checkpoint_diff, inspect_checkpoint_timeline};
use agyrs_lsp::{LspLanguage, LspManager};
use agyrs_mcp::protocol::{CodeTools, ToolCallOverrides, tool_result_app};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) struct UiSessionContext<'a> {
    pub code: &'a Arc<CodeTools>,
    pub workspace: Option<&'a Path>,
    pub roots: Vec<PathBuf>,
    pub session_root: Option<PathBuf>,
    pub can_edit: bool,
    pub worker_mode: bool,
}

pub(crate) async fn call_ui_tool(
    ctx_info: UiSessionContext<'_>,
    spec: &'static UiToolSpec,
    args: Map<String, Value>,
    ctx: RequestContext,
) -> Value {
    let out = match spec.name {
        "ui_workbench_overview" => handle_workbench_overview(&ctx_info, &args),
        "ui_checkpoint_timeline" => handle_checkpoint_timeline(&ctx_info, &args),
        "ui_checkpoint_diff" => handle_checkpoint_diff(&ctx_info, &args),
        "ui_checkpoint_rollback" => handle_checkpoint_rollback(&ctx_info, args, ctx).await,
        "ui_dep_graph" => handle_dep_graph(&ctx_info, args).await,
        "ui_diff_impact" => handle_diff_impact(&ctx_info, args).await,
        "ui_runtime_control" => handle_runtime_control(&ctx_info, &args).await,
        other => ToolOutput::err(format!("Unknown UI tool '{other}'.")),
    };
    tool_result_app(out)
}

fn resolve_optional_ui_root(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> Result<Option<PathBuf>, ToolOutput> {
    let base = ctx_info
        .session_root
        .clone()
        .or_else(|| ctx_info.roots.first().cloned());

    let Some(raw_cwd) = args.get("cwd").and_then(Value::as_str).map(str::trim) else {
        return Ok(base);
    };
    if raw_cwd.is_empty() {
        return Ok(base);
    }

    let candidate = match &base {
        Some(anchor) => resolve_path(raw_cwd, anchor),
        None => PathBuf::from(raw_cwd),
    };
    let canon = canonicalize_best_effort(&candidate);
    if !canon.is_dir() {
        return Err(ToolOutput::err(format!(
            "Workspace directory does not exist: {}",
            to_posix_path(&candidate.to_string_lossy())
        )));
    }
    if let Some(locked_ws) = ctx_info.workspace {
        let locked_canon = canonicalize_best_effort(locked_ws);
        if canon != locked_canon && rel_posix_under(&locked_canon, &canon).is_none() {
            return Err(ToolOutput::err(
                "Requested 'cwd' escapes the locked --workspace boundary.",
            ));
        }
    } else if !ctx_info.roots.is_empty() {
        let in_roots = ctx_info.roots.iter().any(|r| {
            let rc = canonicalize_best_effort(r);
            canon == rc || rel_posix_under(&rc, &canon).is_some()
        });
        if !in_roots {
            return Err(ToolOutput::err(
                "Requested 'cwd' is outside active workspace roots.",
            ));
        }
    }
    Ok(Some(canon))
}

fn require_ui_root(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> Result<PathBuf, ToolOutput> {
    resolve_optional_ui_root(ctx_info, args)?.ok_or_else(|| {
        ToolOutput::err(
            "No workspace root is active yet. Pass 'cwd' or open a workspace in the host.",
        )
    })
}

fn collect_workspace_roots(
    ctx_info: &UiSessionContext<'_>,
    resolved: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = ctx_info.roots.clone();
    if let Some(ws) = ctx_info.workspace
        && !roots.iter().any(|r| r.as_path() == ws)
    {
        roots.insert(0, ws.to_path_buf());
    }
    if let Some(r) = resolved
        && !roots.iter().any(|existing| existing.as_path() == r)
    {
        roots.insert(0, r.to_path_buf());
    }
    roots
}

fn format_timeline_entries(timeline: &CheckpointTimeline) -> Vec<Value> {
    timeline
        .transactions
        .iter()
        .map(|tx| {
            let summary = if tx.paths.is_empty() {
                format!("{} file change(s)", tx.path_count)
            } else {
                format!("{} ({} change(s))", tx.paths.join(", "), tx.path_count)
            };
            json!({
                "tx_id": tx.id,
                "rollback_target": tx.rollback_target,
                "time_ms": tx.time_ms,
                "label": tx.labels.first(),
                "labels": tx.labels,
                "file_count": tx.path_count,
                "paths": tx.paths,
                "summary": summary,
            })
        })
        .collect()
}

fn runtime_config_for_ui() -> ToolRuntimeConfig {
    let mut cfg = ToolRuntimeConfig::with_inline_max_bytes(48 * 1024);
    cfg.workspace_engine = Some(WorkspaceEngine::global());
    cfg.spill_enabled = false;
    cfg
}

fn handle_workbench_overview(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> ToolOutput {
    let root = match resolve_optional_ui_root(ctx_info, args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    let session_id = args.get("session_id").and_then(Value::as_str);
    let roots = collect_workspace_roots(ctx_info, root.as_deref());
    let root_strings: Vec<String> = roots
        .iter()
        .map(|p| to_posix_path(&p.to_string_lossy()))
        .collect();

    let (checkpoints, checkpoint_meta, checkpoint_error) = match root.as_deref() {
        Some(dir) => match inspect_checkpoint_timeline(dir, session_id) {
            Ok(tl) => (
                format_timeline_entries(&tl),
                Some(json!({
                    "baseline": tl.baseline,
                    "floor_id": tl.floor_id,
                    "labels": tl.labels,
                })),
                None,
            ),
            Err(err) => (Vec::new(), None, Some(err)),
        },
        None => (Vec::new(), None, None),
    };

    let workspace_status = WorkspaceEngine::global().status_snapshot();
    let lsp_status = LspManager::global().status_snapshot(&roots);
    let read_only = !ctx_info.can_edit;

    let text = format!(
        "agyrs workbench ready: {} root(s), {} repo(s) indexed, {} checkpoint tx(s), {} LSP target(s).",
        root_strings.len(),
        workspace_status.repos.len(),
        checkpoints.len(),
        lsp_status.servers.len(),
    );

    ToolOutput {
        text,
        is_error: false,
        structured_content: Some(json!({
            "read_only": read_only,
            "worker_mode": ctx_info.worker_mode,
            "pid": std::process::id(),
            "build_git_sha": agyrs_mcp::build_git_sha(),
            "workspace_roots": root_strings,
            "workspace_status": workspace_status,
            "lsp": lsp_status,
            "checkpoints": checkpoints,
            "checkpoint_meta": checkpoint_meta,
            "checkpoint_error": checkpoint_error,
        })),
    }
}

fn handle_checkpoint_timeline(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> ToolOutput {
    let root = match require_ui_root(ctx_info, args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    let session_id = args.get("session_id").and_then(Value::as_str);
    match inspect_checkpoint_timeline(&root, session_id) {
        Ok(tl) => {
            let txs = format_timeline_entries(&tl);
            ToolOutput {
                text: format!("{} checkpoint transaction(s).", txs.len()),
                is_error: false,
                structured_content: Some(json!({
                    "baseline": tl.baseline,
                    "floor_id": tl.floor_id,
                    "labels": tl.labels,
                    "checkpoints": txs,
                })),
            }
        }
        Err(err) => ToolOutput::err(err),
    }
}

fn handle_checkpoint_diff(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> ToolOutput {
    let root = match require_ui_root(ctx_info, args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    let Some(target) = args
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolOutput::err("ui_checkpoint_diff requires non-empty string 'target'.");
    };
    let paths: Option<Vec<String>> = args.get("paths").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect()
    });
    let session_id = args.get("session_id").and_then(Value::as_str);

    match inspect_checkpoint_diff(
        &root,
        target,
        paths.as_deref(),
        session_id,
        runtime_config_for_ui(),
    ) {
        Ok(preview) => {
            let files: Vec<Value> = preview
                .files
                .iter()
                .map(|f| {
                    let display = f.rename_to.as_deref().unwrap_or(&f.path);
                    let uri = path_to_file_uri(&root.join(display));
                    json!({
                        "path": f.path,
                        "rename_to": f.rename_to,
                        "uri": uri,
                        "status": f.status,
                        "diff": f.unified_diff,
                        "truncated": f.truncated,
                    })
                })
                .collect();
            ToolOutput {
                text: format!(
                    "Checkpoint diff for '{}': {} file(s){}.",
                    preview.target,
                    files.len(),
                    if preview.truncated {
                        " (truncated)"
                    } else {
                        ""
                    }
                ),
                is_error: false,
                structured_content: Some(json!({
                    "ui_card": {
                        "kind": "checkpoint_diff",
                        "target": preview.target,
                        "truncated": preview.truncated,
                        "files": files,
                    }
                })),
            }
        }
        Err(err) => ToolOutput::err(err),
    }
}

async fn handle_checkpoint_rollback(
    ctx_info: &UiSessionContext<'_>,
    args: Map<String, Value>,
    ctx: RequestContext,
) -> ToolOutput {
    if !ctx_info.can_edit {
        return ToolOutput::err(
            "Checkpoint rollback is disabled in read-only mode (--read-only). [effects: none]",
        );
    }
    let mut forwarded = args;
    forwarded.insert("action".to_string(), json!("rollback"));
    let call = ToolCallOverrides {
        entered_at: Some(ctx.entered_at),
        client_workspace_roots: ctx_info.roots.clone(),
        cancel: Some(ctx.cancel),
        inline_max_bytes: Some(48 * 1024),
        ..Default::default()
    };
    match ctx_info
        .code
        .call("checkpoint", forwarded, ctx_info.session_root.clone(), call)
        .await
    {
        Ok(out) => out,
        Err(_) => ToolOutput::err("checkpoint tool is not enabled on this host."),
    }
}

async fn handle_dep_graph(ctx_info: &UiSessionContext<'_>, args: Map<String, Value>) -> ToolOutput {
    let root = match require_ui_root(ctx_info, &args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    query_dep_graph_structured(
        Value::Object(args),
        &root,
        runtime_config_for_ui(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

async fn handle_diff_impact(
    ctx_info: &UiSessionContext<'_>,
    args: Map<String, Value>,
) -> ToolOutput {
    let root = match require_ui_root(ctx_info, &args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    query_diff_impact_structured(
        Value::Object(args),
        &root,
        runtime_config_for_ui(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

async fn handle_runtime_control(
    ctx_info: &UiSessionContext<'_>,
    args: &Map<String, Value>,
) -> ToolOutput {
    let Some(action) = args.get("action").and_then(Value::as_str).map(str::trim) else {
        return ToolOutput::err("ui_runtime_control requires string 'action'.");
    };
    if action != "lsp_status" && !ctx_info.can_edit {
        return ToolOutput::err(
            "Runtime control mutations are disabled in read-only mode (--read-only). [effects: none]",
        );
    }
    let root = match resolve_optional_ui_root(ctx_info, args) {
        Ok(r) => r,
        Err(err) => return err,
    };
    let roots = collect_workspace_roots(ctx_info, root.as_deref());

    match action {
        "refresh_index" => {
            let mut refreshed = Vec::new();
            let snap = WorkspaceEngine::global().status_snapshot();
            for repo in &snap.repos {
                let p = PathBuf::from(&repo.root);
                if WorkspaceEngine::global().refresh_tracked_repo(&p) {
                    refreshed.push(repo.root.clone());
                }
            }
            if refreshed.is_empty()
                && let Some(r) = root.as_deref()
                && WorkspaceEngine::global().refresh_tracked_repo(r)
            {
                refreshed.push(to_posix_path(&r.to_string_lossy()));
            }
            let updated = WorkspaceEngine::global().status_snapshot();
            ToolOutput {
                text: format!("Refreshed {} tracked workspace repo(s).", refreshed.len()),
                is_error: false,
                structured_content: Some(json!({
                    "refreshed_roots": refreshed,
                    "workspace_status": updated,
                })),
            }
        }
        "clear_diff_cache" => {
            let cleared = WorkspaceEngine::global().clear_diff_cache();
            ToolOutput {
                text: format!("Cleared {cleared} diff_impact cache entry(s)."),
                is_error: false,
                structured_content: Some(json!({
                    "cleared_entries": cleared,
                    "workspace_status": WorkspaceEngine::global().status_snapshot(),
                })),
            }
        }
        "lsp_status" => {
            let status = LspManager::global().status_snapshot(&roots);
            ToolOutput {
                text: format!("LSP status: {} target(s).", status.servers.len()),
                is_error: false,
                structured_content: Some(json!({ "lsp": status })),
            }
        }
        "lsp_warmup" | "lsp_restart" | "lsp_stop" => {
            let Some(ws_root) = root else {
                return ToolOutput::err("No workspace root available for LSP action. Pass 'cwd'.");
            };
            let target_path = match args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match resolve_checked_path(raw, &ws_root) {
                    Ok(checked) => {
                        let canon_checked = canonicalize_best_effort(&checked);
                        if canon_checked != ws_root
                            && rel_posix_under(&ws_root, &canon_checked).is_none()
                        {
                            return ToolOutput::err(format!(
                                "Requested 'path' ({raw}) escapes workspace root {}. [effects: none]",
                                ws_root.display()
                            ));
                        }
                        Some(canon_checked)
                    }
                    Err(err) => return ToolOutput::err(err),
                },
                None => None,
            };
            let Some(lang) = args
                .get("language")
                .and_then(Value::as_str)
                .and_then(LspLanguage::from_str_name)
                .or_else(|| target_path.as_deref().and_then(LspLanguage::from_path))
            else {
                return ToolOutput::err(
                    "Specify 'language' (rust/typescript/python/go) or a source file 'path'.",
                );
            };
            let target_ref = target_path.as_deref().unwrap_or(&ws_root);
            match action {
                "lsp_warmup" => match LspManager::global()
                    .warmup_at(target_ref, &ws_root, lang)
                    .await
                {
                    Ok(srv) => ToolOutput {
                        text: format!("Warmed up {} ({})", srv.language.as_str(), srv.server_name),
                        is_error: false,
                        structured_content: Some(json!({ "server": srv })),
                    },
                    Err(err) => ToolOutput::err(err.to_string()),
                },
                "lsp_restart" => match LspManager::global()
                    .restart_at(target_ref, &ws_root, lang)
                    .await
                {
                    Ok(srv) => ToolOutput {
                        text: format!("Restarted {} ({})", srv.language.as_str(), srv.server_name),
                        is_error: false,
                        structured_content: Some(json!({ "server": srv })),
                    },
                    Err(err) => ToolOutput::err(err.to_string()),
                },
                _ => {
                    let stopped = LspManager::global().stop(&ws_root, lang).await;
                    ToolOutput {
                        text: if stopped {
                            format!("Stopped {} LSP server.", lang.as_str())
                        } else {
                            format!("{} LSP server was already stopped.", lang.as_str())
                        },
                        is_error: false,
                        structured_content: Some(json!({
                            "stopped": stopped,
                            "language": lang.as_str(),
                        })),
                    }
                }
            }
        }
        other => ToolOutput::err(format!("Unknown ui_runtime_control action '{other}'.")),
    }
}
