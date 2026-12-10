//! Atomic cross-file `rename_symbol` backed by lazy LSP workspace edits and CAS `EditServices`.

use crate::edit_services::EditServices;
use crate::lsp_tools::{
    opt_bool, opt_str, opt_u64, opt_usize, reject_unknown, req_str, resolve_pos0,
};
use crate::protocol::ToolCallOverrides;
use crate::roots::sibling_workspace_roots;
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_max_verify_chars_upper,
};
use agyrs_core::paths::{
    canonicalize_best_effort, is_full_abs_path, rel_posix_under, resolve_checked_path,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{
    ApplyEditsRequest, FileEditInput, SyntaxCheckMode, VerifyShell, VerifySpec,
    check_execution_permission,
};
use agyrs_lsp::{LspManager, LspWorkspaceFileOp};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

pub fn build_rename_symbol_definition(inline_max_bytes: usize) -> Value {
    let default_verify_chars = DEFAULT_VERIFY_MAX_CHARS.min(inline_max_bytes / 2);
    let min_verify_chars = MIN_VERIFY_MAX_CHARS.min(default_verify_chars.max(1));
    let max_verify_chars_upper = compute_max_verify_chars_upper(inline_max_bytes);
    json!({
        "name": "rename_symbol",
        "title": "Semantic rename symbol",
        "description": format!(
            "Atomically rename a symbol across files via lazy LSP edits and CAS apply_edits ({inline_max_bytes}B max)."
        ),
        "annotations": {
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": false
        },
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["path", "new_name"],
            "properties": {
                "cwd": { "type": "string", "description": "Workspace root." },
                "path": { "type": "string", "description": "Target file path." },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line." },
                "character": { "type": "integer", "minimum": 0, "description": "0-based UTF-16 col." },
                "symbol": { "type": "string", "description": "Symbol name if line omitted." },
                "new_name": { "type": "string", "description": "Replacement name." },
                "dry_run": { "type": "boolean", "description": "Preview without writing." },
                "show_diff": { "type": "boolean", "description": "Include diff preview." },
                "strict_rev": { "type": "boolean", "description": "Strict CAS revision check." },
                "syntax_check": { "type": "string", "enum": ["off", "warn", "strict"], "description": "Syntax gate (default warn)." },
                "verify": { "type": "string", "description": "Verify command." },
                "verify_cwd": { "type": "string", "description": "Verify working dir." },
                "verify_shell": { "type": "string", "enum": ["bash", "pwsh", "python"], "description": "Verify shell." },
                "verify_foreground_wait_ms": { "type": "integer", "minimum": 1, "maximum": MAX_VERIFY_TIMEOUT_MS, "description": "Wait ms before handoff." },
                "verify_timeout_ms": { "type": "integer", "minimum": MIN_VERIFY_TIMEOUT_MS, "maximum": MAX_VERIFY_TIMEOUT_MS, "description": format!("Verify timeout ms (default {DEFAULT_VERIFY_TIMEOUT_MS}).") },
                "max_verify_chars": { "type": "integer", "minimum": min_verify_chars, "maximum": max_verify_chars_upper, "description": format!("Max verify chars (default {default_verify_chars}).") },
                "session_id": { "type": "string", "description": "Checkpoint session ID." }
            }
        }
    })
}

fn resolve_file_within_roots(
    raw: &str,
    cwd: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    if let Ok(resolved) = resolve_checked_path(raw, cwd) {
        return Ok(resolved);
    }
    if is_full_abs_path(raw) {
        for root in allowed_roots {
            if let Ok(resolved) = resolve_checked_path(raw, root) {
                return Ok(resolved);
            }
        }
    }
    resolve_checked_path(raw, cwd)
}

fn parse_verify_fields(obj: &Map<String, Value>) -> Result<Option<VerifySpec>, String> {
    let cmd = opt_str(obj, "verify")?.map(str::to_string);
    let v_cwd = opt_str(obj, "verify_cwd")?.map(str::to_string);
    let v_shell = match opt_str(obj, "verify_shell")? {
        None => None,
        Some(s) => Some(match s.to_ascii_lowercase().as_str() {
            "bash" => VerifyShell::Bash,
            "pwsh" => VerifyShell::Pwsh,
            "python" => VerifyShell::Python,
            _ => return Err(format!("Error: invalid verify_shell '{s}'.")),
        }),
    };
    let wait_ms = opt_u64(obj, "verify_foreground_wait_ms", 1, MAX_VERIFY_TIMEOUT_MS)?;
    let timeout_ms = opt_u64(
        obj,
        "verify_timeout_ms",
        MIN_VERIFY_TIMEOUT_MS,
        MAX_VERIFY_TIMEOUT_MS,
    )?;

    let Some(command) = cmd else {
        if v_cwd.is_some() || v_shell.is_some() || wait_ms.is_some() {
            return Err(
                "Error: 'verify_cwd'/'verify_shell'/'verify_foreground_wait_ms' require 'verify'."
                    .to_string(),
            );
        }
        return Ok(None);
    };
    Ok(Some(VerifySpec {
        shell: v_shell,
        foreground_wait_ms: wait_ms,
        command,
        cwd: v_cwd,
        timeout_ms,
    }))
}

fn format_lsp_path_for_edit(cwd: &Path, target: &Path) -> String {
    let canon_cwd = canonicalize_best_effort(cwd);
    let canon_target = canonicalize_best_effort(target);
    rel_posix_under(&canon_cwd, &canon_target)
        .unwrap_or_else(|| canon_target.to_string_lossy().into_owned())
}

fn collect_plan_changed_paths(ops: &[LspWorkspaceFileOp]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for op in ops {
        match op {
            LspWorkspaceFileOp::Modify { path, .. }
            | LspWorkspaceFileOp::Create { path, .. }
            | LspWorkspaceFileOp::Delete { path } => paths.push(path.clone()),
            LspWorkspaceFileOp::Rename { path, rename_to } => {
                paths.push(path.clone());
                paths.push(rename_to.clone());
            }
        }
    }
    paths
}

pub async fn run_rename_symbol_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    call: ToolCallOverrides,
) -> ToolOutput {
    let Some(obj) = args.as_object() else {
        return ToolOutput::err("Error: rename_symbol arguments must be a JSON object.");
    };
    const ALLOWED: &[&str] = &[
        "cwd",
        "path",
        "line",
        "character",
        "symbol",
        "new_name",
        "dry_run",
        "show_diff",
        "strict_rev",
        "syntax_check",
        "verify",
        "verify_cwd",
        "verify_shell",
        "verify_foreground_wait_ms",
        "verify_timeout_ms",
        "max_verify_chars",
        "session_id",
    ];
    if let Err(err) = reject_unknown(obj, ALLOWED, "rename_symbol") {
        return ToolOutput::err(err);
    }

    let raw_path = match req_str(obj, "path") {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let new_name = match req_str(obj, "new_name") {
        Ok(n) => n.to_string(),
        Err(e) => return ToolOutput::err(e),
    };
    let line = match opt_usize(obj, "line", 1, usize::MAX) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let character = match opt_usize(obj, "character", 0, usize::MAX) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let symbol = match opt_str(obj, "symbol") {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let dry_run = match opt_bool(obj, "dry_run") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return ToolOutput::err(e),
    };
    let show_diff = match opt_bool(obj, "show_diff") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return ToolOutput::err(e),
    };
    let strict_rev = match opt_bool(obj, "strict_rev") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return ToolOutput::err(e),
    };
    let syntax_check = match opt_str(obj, "syntax_check") {
        Ok(None) => SyntaxCheckMode::Warn,
        Ok(Some(raw)) => match SyntaxCheckMode::from_str(raw) {
            Ok(mode) => mode,
            Err(()) => return ToolOutput::err(format!("Error: invalid syntax_check '{raw}'.")),
        },
        Err(e) => return ToolOutput::err(e),
    };
    let verify = match parse_verify_fields(obj) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let max_verify_chars = match opt_usize(obj, "max_verify_chars", 1, 1_048_576) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let session_id = match opt_str(obj, "session_id") {
        Ok(v) => v.map(str::to_string),
        Err(e) => return ToolOutput::err(e),
    };

    let verify_present = obj.get("verify").is_some_and(|v| !v.is_null())
        || obj.get("verify_cwd").is_some_and(|v| !v.is_null());
    if let Some(perm_err) = check_execution_permission(
        edits.command_execution_allowed(),
        dry_run,
        verify_present,
        false,
    ) {
        return perm_err;
    }

    let sibling_roots = sibling_workspace_roots(cwd, &call.client_workspace_roots);
    let mut allowed_roots = Vec::with_capacity(1 + sibling_roots.len());
    allowed_roots.push(cwd.to_path_buf());
    allowed_roots.extend(sibling_roots);

    let abs_file = match resolve_file_within_roots(raw_path, cwd, &allowed_roots) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let (pos0, _) = match resolve_pos0(&abs_file, line, character, symbol, analyzer.as_ref()) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };

    let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 60));
    let plan = match LspManager::global()
        .prepare_and_rename(
            &abs_file,
            pos0,
            &new_name,
            &allowed_roots,
            cwd,
            Some(timeout_budget),
        )
        .await
    {
        Ok(plan) => plan,
        Err(err) => {
            return ToolOutput::err(format!(
                "Error: LSP rename failed: {err}\n[effects: none] (Use `batch_search` + `apply_edits` for manual fallback if needed.)"
            ));
        }
    };

    if plan.ops.is_empty() {
        return ToolOutput::ok(format!(
            "[effects: none] LSP ({}) returned 0 workspace edits for rename to '{new_name}'.",
            plan.server_name
        ));
    }

    let changed_paths = collect_plan_changed_paths(&plan.ops);
    let edit_inputs: Vec<FileEditInput> = plan
        .ops
        .into_iter()
        .map(|op| match op {
            LspWorkspaceFileOp::Modify {
                path,
                expected_rev,
                patch,
                ..
            } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                expected_rev: Some(expected_rev),
                patch: Some(patch),
                ..Default::default()
            },
            LspWorkspaceFileOp::Create {
                path,
                content,
                overwrite,
            } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                create: Some(content),
                overwrite,
                ..Default::default()
            },
            LspWorkspaceFileOp::Rename { path, rename_to } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                rename_to: Some(format_lsp_path_for_edit(cwd, &rename_to)),
                ..Default::default()
            },
            LspWorkspaceFileOp::Delete { path } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                delete: true,
                ..Default::default()
            },
        })
        .collect();

    let verify_timeout_ms = verify.as_ref().and_then(|v| v.timeout_ms);
    let req = ApplyEditsRequest {
        edits: edit_inputs,
        dry_run,
        best_effort: false,
        show_diff,
        format: false,
        syntax_check,
        rollback_on_verify_fail: false,
        strict_rev,
        verify,
        verify_timeout_ms,
        max_verify_chars,
        session_id,
    };

    let mut out = edits
        .apply_request_with_cancel(req, cwd, cfg, analyzer, &call)
        .await;
    if !dry_run
        && out
            .structured_content
            .as_ref()
            .and_then(|v| v.get("effects"))
            .and_then(Value::as_str)
            .is_some_and(|e| e == "applied" || e == "partial")
    {
        LspManager::global()
            .notify_paths_changed(&changed_paths)
            .await;
    }
    let prefix = format!(
        "[lsp: {} ({}) | planned {} edit(s) across {} file(s)]\n",
        plan.server_name,
        plan.language.as_str(),
        plan.total_edits,
        plan.file_count
    );
    out.text = format!("{prefix}{}", out.text);
    out
}
