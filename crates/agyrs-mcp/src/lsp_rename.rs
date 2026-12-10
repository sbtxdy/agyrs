//! Atomic cross-file `rename_symbol` backed by lazy LSP workspace edits and CAS `EditServices`.

use crate::edit_services::EditServices;
use crate::lsp_tools::{
    opt_bool, opt_str, opt_u64, opt_usize, read_text_for_lsp, reject_unknown, req_str, resolve_pos0,
};
use crate::protocol::ToolCallOverrides;
use crate::roots::sibling_workspace_roots;
use agyrs_core::args::parse_maybe_json_array;
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_max_verify_chars_upper,
};
use agyrs_core::paths::{
    canonicalize_best_effort, is_full_abs_path, normalize_abs_target, rel_posix_under,
    resolve_checked_path,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{
    ApplyEditsRequest, FileEditInput, SyntaxCheckMode, VerifyShell, VerifySpec,
    check_execution_permission,
};
use agyrs_lsp::{LspManager, LspWorkspaceFileOp};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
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

fn find_owning_boundary_root<'a>(
    abs_file: &Path,
    allowed_roots: &'a [PathBuf],
    fallback: &'a Path,
) -> &'a Path {
    let canon_file = canonicalize_best_effort(abs_file);
    for root in allowed_roots {
        let canon_root = canonicalize_best_effort(root);
        if canon_file == canon_root || rel_posix_under(&canon_root, &canon_file).is_some() {
            return root.as_path();
        }
    }
    fallback
}

fn collect_plan_changed_paths(ops: &[LspWorkspaceFileOp]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for op in ops {
        match op {
            LspWorkspaceFileOp::Modify { path, .. }
            | LspWorkspaceFileOp::Create { path, .. }
            | LspWorkspaceFileOp::Delete { path, .. } => paths.push(path.clone()),
            LspWorkspaceFileOp::Rename {
                path, rename_to, ..
            } => {
                paths.push(path.clone());
                paths.push(rename_to.clone());
            }
        }
    }
    paths
}

fn ops_to_edit_inputs(cwd: &Path, ops: Vec<LspWorkspaceFileOp>) -> Vec<FileEditInput> {
    ops.into_iter()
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
                expected_rev,
            } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                create: Some(content),
                overwrite,
                expected_rev,
                ..Default::default()
            },
            LspWorkspaceFileOp::Rename {
                path,
                rename_to,
                overwrite,
                expected_rev,
                patch,
            } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                rename_to: Some(format_lsp_path_for_edit(cwd, &rename_to)),
                overwrite,
                expected_rev,
                patch,
                ..Default::default()
            },
            LspWorkspaceFileOp::Delete { path, expected_rev } => FileEditInput {
                path: format_lsp_path_for_edit(cwd, &path),
                delete: true,
                expected_rev,
                ..Default::default()
            },
        })
        .collect()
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
    let source_text = match read_text_for_lsp(&abs_file) {
        Ok(text) => text,
        Err(e) => return ToolOutput::err(e),
    };
    let (pos0, _) = match resolve_pos0(
        &abs_file,
        &source_text,
        line,
        character,
        symbol,
        analyzer.as_ref(),
    ) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };

    let boundary_root = find_owning_boundary_root(&abs_file, &allowed_roots, cwd);
    let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 60));
    let source_rev = agyrs_core::rev::content_rev(&source_text);
    let rename_fut = LspManager::global().prepare_and_rename_checked(
        &abs_file,
        (pos0, Some(&source_rev)),
        &new_name,
        &allowed_roots,
        boundary_root,
        Some(timeout_budget),
    );
    let plan_res = if let Some(ref cancel) = call.cancel {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return ToolOutput::err(
                    "Cancelled while waiting for LSP rename_symbol. [effects: none]",
                );
            }
            res = rename_fut => res,
        }
    } else {
        rename_fut.await
    };
    let plan = match plan_res {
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
    let edit_inputs = ops_to_edit_inputs(cwd, plan.ops);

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

pub(crate) async fn notify_lsp_after_apply(cwd: &Path, args: &Value, out: &ToolOutput) {
    if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let mutated = out
        .structured_content
        .as_ref()
        .and_then(|v| v.get("effects"))
        .and_then(Value::as_str)
        .is_some_and(|e| e == "applied" || e == "partial");
    if !mutated {
        return;
    }
    let Ok(items) = parse_maybe_json_array(args.get("edits")) else {
        return;
    };
    let mut changed = Vec::new();
    for entry in items {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        for key in ["path", "rename_to"] {
            if let Some(p) = normalize_abs_target(obj.get(key)) {
                changed.push(p);
            } else if let Some(raw) = obj.get(key).and_then(Value::as_str)
                && let Ok(p) = resolve_checked_path(raw, cwd)
            {
                changed.push(p);
            }
        }
    }
    if !changed.is_empty() {
        LspManager::global().notify_paths_changed(&changed).await;
    }
}

fn extract_rollback_paths_from_text(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let Some(rest) = header.strip_prefix("Restored ") else {
        return Vec::new();
    };
    let count = rest
        .split_whitespace()
        .next()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    let mut paths = Vec::new();
    for line in lines.take(count) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Warning:") {
            continue;
        }
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            paths.push(p);
        } else {
            paths.push(cwd.join(p));
        }
    }
    paths
}

pub(crate) async fn notify_lsp_after_checkpoint(cwd: &Path, args: &Value, out: &ToolOutput) {
    if out.is_error || args.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return;
    }
    if args.get("action").and_then(Value::as_str) != Some("rollback") {
        return;
    }
    let mut seen = BTreeSet::new();
    let mut changed = Vec::new();
    for p in extract_rollback_paths_from_text(&out.text, cwd) {
        let canon = canonicalize_best_effort(&p);
        if seen.insert(canon.clone()) {
            changed.push(canon);
        }
    }
    if let Ok(items) = parse_maybe_json_array(args.get("paths")) {
        for val in items {
            let resolved = if let Some(p) = normalize_abs_target(Some(&val)) {
                Some(p)
            } else if let Some(raw) = val.as_str() {
                resolve_checked_path(raw, cwd).ok()
            } else {
                None
            };
            if let Some(p) = resolved {
                let canon = canonicalize_best_effort(&p);
                if seen.insert(canon.clone()) {
                    changed.push(canon);
                }
            }
        }
    }
    if changed.is_empty() {
        changed.push(cwd.to_path_buf());
    }
    LspManager::global().notify_paths_changed(&changed).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::rev::content_rev;

    #[test]
    fn owning_boundary_root_selects_matching_sibling_root() {
        let dir = std::env::temp_dir().join(format!("agyrs-rename-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root_a = dir.join("repo_a");
        let root_b = dir.join("repo_b");
        std::fs::create_dir_all(root_a.join("src")).expect("mkdir a");
        std::fs::create_dir_all(root_b.join("src")).expect("mkdir b");
        let file_b = root_b.join("src/mod.ts");
        std::fs::write(&file_b, "export const x = 1;\n").expect("seed b");
        let roots = vec![root_a.clone(), root_b.clone()];
        let picked = find_owning_boundary_root(&file_b, &roots, &root_a);
        assert_eq!(picked, root_b.as_path());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ops_to_edit_inputs_commits_merged_rename_and_edit_atomically() {
        let dir = std::env::temp_dir().join(format!("agyrs-rename-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let old_p = canonicalize_best_effort(&dir.join("old_mod.rs"));
        let new_p = dir.join("new_mod.rs");
        let orig = "pub fn old_name() {}\n";
        std::fs::write(&old_p, orig).expect("seed old");

        let ops = vec![LspWorkspaceFileOp::Rename {
            path: old_p.clone(),
            rename_to: new_p.clone(),
            overwrite: false,
            expected_rev: Some(content_rev(orig)),
            patch: Some(
                "--- old_mod.rs\n+++ new_mod.rs\n@@ -1,1 +1,1 @@\n-pub fn old_name() {}\n+pub fn new_name() {}\n"
                    .to_string(),
            ),
        }];

        let inputs = ops_to_edit_inputs(&dir, ops);
        assert_eq!(inputs.len(), 1);
        let services = EditServices::default();
        let req = ApplyEditsRequest {
            edits: inputs,
            dry_run: false,
            best_effort: false,
            show_diff: false,
            format: false,
            syntax_check: SyntaxCheckMode::Off,
            rollback_on_verify_fail: false,
            strict_rev: true,
            verify: None,
            verify_timeout_ms: None,
            max_verify_chars: None,
            session_id: None,
        };
        let out = services
            .apply_request_with_cancel(
                req,
                &dir,
                ToolRuntimeConfig::default(),
                Arc::new(agyrs_outline::TreeSitterAstAnalyzer),
                &ToolCallOverrides::default(),
            )
            .await;
        assert!(!out.is_error, "merged rename+edit failed: {}", out.text);
        assert!(!old_p.exists());
        assert_eq!(
            std::fs::read_to_string(&new_p).expect("read new"),
            "pub fn new_name() {}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
