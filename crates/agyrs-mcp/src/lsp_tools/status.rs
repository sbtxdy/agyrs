//! Local server lifecycle and read-only workspace status, including shared broker warnings.

use super::{LspStatusArgs, build_allowed_roots, hook, resolve_path_in_allowed_roots};
use crate::ipc::broker;
use crate::roots::canonical_paths_eq;
use agyrs_core::ToolOutput;
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::paths::{canonicalize_best_effort, to_windows_io_path};
use agyrs_lsp::{LspLanguage, LspManager};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) async fn run_lsp_status_inner(
    args: Value,
    cwd: &Path,
    inline_max_bytes: usize,
    client_workspace_roots: &[PathBuf],
    mgr: &LspManager,
    sessions: Option<&agyrs_edits::WorkspaceSessions>,
) -> Result<ToolOutput, ToolOutput> {
    let parsed = LspStatusArgs::parse(args)?;
    let action = parsed.action.as_deref().unwrap_or("status");
    let allowed_roots = build_allowed_roots(cwd, client_workspace_roots);
    let resolved_target = parsed
        .path
        .as_deref()
        .map(|raw| resolve_path_in_allowed_roots(raw, cwd, &allowed_roots))
        .transpose()
        .map_err(ToolOutput::err)?;
    let abs_target = resolved_target.as_ref().map(|(p, _)| p.as_path());
    let boundary_root = resolved_target.as_ref().map_or(cwd, |(_, r)| *r);
    let lang = match parsed.language.as_deref() {
        Some(raw) => Some(
            LspLanguage::from_str_name(raw)
                .ok_or_else(|| ToolOutput::err(format!("Error: unknown LSP language '{raw}'.")))?,
        ),
        None => abs_target.and_then(LspLanguage::from_path),
    };

    match action {
        "status" => {}
        "hook_diagnostics" => {
            return hook::diagnostics(mgr, boundary_root, abs_target, &parsed, sessions).await;
        }
        "warmup" | "restart" => {
            let l = lang.ok_or_else(|| {
                let reason = if abs_target.is_some() {
                    "cannot infer the language from --path"
                } else {
                    "requires a language or path"
                };
                ToolOutput::err(format!(
                    "Error: LSP {action} {reason}. Specify --language or use --path with a supported source file."
                ))
            })?;
            let res = match (action, abs_target) {
                ("warmup", Some(t)) => mgr.warmup_at(t, boundary_root, l).await,
                ("warmup", None) => mgr.warmup(cwd, l).await,
                (_, Some(t)) => mgr.restart_at(t, boundary_root, l).await,
                (_, None) => mgr.restart(cwd, l).await,
            };
            res.map_err(|e| ToolOutput::err(format!("Error: LSP {action} failed: {e}")))?;
        }
        "stop" => match (lang, abs_target) {
            (Some(l), Some(t)) => {
                let metadata = to_windows_io_path(t).metadata().map_err(|err| {
                    ToolOutput::err(format!(
                        "Error: cannot inspect LSP stop path '{}': {err}",
                        t.display()
                    ))
                })?;
                if !(metadata.is_file() || metadata.is_dir() && parsed.language.is_some()) {
                    return Err(ToolOutput::err(
                        "Error: LSP stop requires a file path or a directory with an explicit language.",
                    ));
                }
                mgr.stop_at(t, boundary_root, l).await;
            }
            (Some(l), None) => {
                mgr.stop(cwd, l).await;
            }
            (None, Some(_)) => {
                return Err(ToolOutput::err(
                    "Error: cannot infer LSP language from 'path' for stop. Specify 'language' or a supported source file.",
                ));
            }
            (None, None) => mgr.shutdown_all().await,
        },
        other => {
            return Err(ToolOutput::err(format!(
                "Error: unknown lsp_status action '{other}' (expected status, warmup, restart, or stop)."
            )));
        }
    }

    let extra_project_root = match (abs_target, lang) {
        (Some(target), Some(l)) => Some(agyrs_lsp::find_project_root(target, l, boundary_root)),
        _ => None,
    };
    let mut roots = allowed_roots;
    if let Some(project_root) = extra_project_root {
        let canon_proj = canonicalize_best_effort(&project_root);
        if !roots
            .iter()
            .any(|r| canonical_paths_eq(&canonicalize_best_effort(r), &canon_proj))
        {
            roots.push(project_root);
        }
    }
    let mut snap = mgr.status_snapshot(&roots);
    let broker_warning = if action == "status" {
        broker::append_status(mgr, &roots, &mut snap).await
    } else {
        None
    };
    if action == "status"
        && parsed.language.is_some()
        && let Some(filter_lang) = lang
    {
        snap.servers.retain(|srv| srv.language == filter_lang);
    }
    let mut lines = vec![format!(
        "LSP proxy: disabled={} max_servers={} idle_timeout={}s servers={}",
        snap.disabled,
        snap.max_servers,
        snap.idle_timeout_secs,
        snap.servers.len()
    )];
    let mut structured_content = serde_json::to_value(&snap).ok();
    if let Some(reason) = broker_warning {
        lines.push(format!("[partial] Shared LSP status incomplete ({reason})"));
        if let Some(content) = &mut structured_content {
            content["broker_warning"] = Value::String(reason.into());
        }
    }
    for srv in &snap.servers {
        lines.push(format!(
            "  - {} ({}) [{}] installed={} open_docs={} pid={:?}{}",
            srv.language.as_str(),
            srv.server_name,
            serde_json::to_string(&srv.state)
                .unwrap_or_default()
                .trim_matches('"'),
            srv.installed,
            srv.open_documents,
            srv.pid,
            srv.last_error
                .as_deref()
                .map_or_else(String::new, |e| format!(" err={e}"))
        ));
    }
    let text = lines.join("\n");
    let text = enforce_char_and_byte_budget(&text, inline_max_bytes, inline_max_bytes);
    Ok(ToolOutput {
        text,
        is_error: false,
        structured_content,
    })
}
