//! Atomic cross-file `rename_symbol` backed by lazy LSP workspace edits and CAS `EditServices`.

use crate::edit_services::EditServices;
use crate::lsp_tools::{
    LspTargetPos, await_with_cancel, build_allowed_roots, check_range, deserialize_lsp_args,
    deserialize_null_default_bool, deserialize_trimmed_opt_string, resolve_lsp_target,
    trim_opt_str, within_lsp_budget,
};
use crate::protocol::ToolCallOverrides;
use agyrs_core::args::parse_maybe_json_array;
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_max_verify_chars_upper,
};
use agyrs_core::paths::{
    canonicalize_best_effort, normalize_abs_target, rel_posix_under, resolve_checked_path,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{
    ApplyEditsRequest, FileEditInput, SyntaxCheckMode, VerifyShell, VerifySpec,
    check_execution_permission, check_verify_handoff, without_edits,
};
use agyrs_lsp::{LspManager, LspWorkspaceFileOp};
use serde::Deserialize;
use serde_json::{Value, json};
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameSymbolArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    path: Option<String>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    character: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    symbol: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    new_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    dry_run: bool,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    show_diff: bool,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    strict_rev: bool,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    syntax_check: Option<String>,
    #[serde(default)]
    verify: Option<String>,
    #[serde(default)]
    verify_cwd: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    verify_shell: Option<String>,
    #[serde(default)]
    verify_foreground_wait_ms: Option<u64>,
    #[serde(default)]
    verify_timeout_ms: Option<u64>,
    #[serde(default)]
    max_verify_chars: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    session_id: Option<String>,
}

struct ParsedRenameSymbolArgs {
    raw_path: String,
    new_name: String,
    line: Option<usize>,
    character: Option<usize>,
    symbol: Option<String>,
    dry_run: bool,
    show_diff: bool,
    strict_rev: bool,
    syntax_check: SyntaxCheckMode,
    verify: Option<VerifySpec>,
    verify_present: bool,
    max_verify_chars: Option<usize>,
    session_id: Option<String>,
}

fn parse_verify_fields(
    verify: Option<&str>,
    verify_cwd: Option<&str>,
    verify_shell: Option<&str>,
    verify_foreground_wait_ms: Option<u64>,
    verify_timeout_ms: Option<u64>,
) -> Result<Option<VerifySpec>, String> {
    let cmd = trim_opt_str(verify);
    let v_cwd = trim_opt_str(verify_cwd);
    let v_shell = match verify_shell {
        None => None,
        Some(s) => Some(match s.to_ascii_lowercase().as_str() {
            "bash" => VerifyShell::Bash,
            "pwsh" => VerifyShell::Pwsh,
            "python" => VerifyShell::Python,
            _ => return Err(format!("Error: invalid verify_shell '{s}'.")),
        }),
    };
    let wait_ms = check_range(
        verify_foreground_wait_ms,
        "verify_foreground_wait_ms",
        1,
        MAX_VERIFY_TIMEOUT_MS,
    )?;
    let timeout_ms = check_range(
        verify_timeout_ms,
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
        record: false,
        shell: v_shell,
        foreground_wait_ms: wait_ms,
        command,
        cwd: v_cwd,
        timeout_ms,
    }))
}

fn parse_rename_symbol_args(args: Value) -> Result<ParsedRenameSymbolArgs, ToolOutput> {
    let raw: RenameSymbolArgs = deserialize_lsp_args(args, "rename_symbol")?;
    let raw_path = raw
        .path
        .ok_or_else(|| ToolOutput::err("Error: 'path' must be a non-empty string."))?;
    let new_name = raw
        .new_name
        .ok_or_else(|| ToolOutput::err("Error: 'new_name' must be a non-empty string."))?;
    let line = check_range(raw.line, "line", 1, usize::MAX).map_err(ToolOutput::err)?;
    let syntax_check = match raw.syntax_check.as_deref() {
        None => SyntaxCheckMode::Warn,
        Some(s) => SyntaxCheckMode::from_str(s)
            .map_err(|()| ToolOutput::err(format!("Error: invalid syntax_check '{s}'.")))?,
    };
    let verify_present = raw.verify.is_some() || raw.verify_cwd.is_some();
    let verify = parse_verify_fields(
        raw.verify.as_deref(),
        raw.verify_cwd.as_deref(),
        raw.verify_shell.as_deref(),
        raw.verify_foreground_wait_ms,
        raw.verify_timeout_ms,
    )
    .map_err(ToolOutput::err)?;
    let max_verify_chars = check_range(raw.max_verify_chars, "max_verify_chars", 1, 1_048_576)
        .map_err(ToolOutput::err)?;

    Ok(ParsedRenameSymbolArgs {
        raw_path,
        new_name,
        line,
        character: raw.character,
        symbol: raw.symbol,
        dry_run: raw.dry_run,
        show_diff: raw.show_diff,
        strict_rev: raw.strict_rev,
        syntax_check,
        verify,
        verify_present,
        max_verify_chars,
        session_id: raw.session_id,
    })
}

fn format_lsp_path_for_edit(cwd: &Path, target: &Path) -> String {
    let canon_cwd = canonicalize_best_effort(cwd);
    if let Some(rel) = rel_posix_under(&canon_cwd, target).filter(|s| !s.is_empty()) {
        return rel;
    }
    let canon_target = canonicalize_best_effort(target);
    if let Some(rel) = rel_posix_under(&canon_cwd, &canon_target).filter(|s| !s.is_empty()) {
        if let Some(leaf) = target.file_name().and_then(|n| n.to_str()) {
            if let Some((parent, _)) = rel.rsplit_once('/') {
                return format!("{parent}/{leaf}");
            }
            return leaf.to_string();
        }
        return rel;
    }
    if let (Some(parent), Some(leaf)) = (target.parent(), target.file_name()) {
        let canon_parent = canonicalize_best_effort(parent);
        return canon_parent.join(leaf).to_string_lossy().into_owned();
    }
    target.to_string_lossy().into_owned()
}

pub(crate) fn output_mutated_disk(out: &ToolOutput) -> bool {
    out.structured_content
        .as_ref()
        .and_then(|v| v.get("effects"))
        .and_then(Value::as_str)
        .is_some_and(|e| matches!(e, "applied" | "partial" | "unknown"))
}

fn resolve_changed_value_path(val: Option<&Value>, cwd: &Path) -> Option<PathBuf> {
    if let Some(p) = normalize_abs_target(val) {
        Some(p)
    } else if let Some(raw) = val.and_then(Value::as_str) {
        resolve_checked_path(raw, cwd).ok()
    } else {
        None
    }
}

pub(crate) fn collect_plan_changed_paths(ops: &[LspWorkspaceFileOp]) -> Vec<PathBuf> {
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

pub(crate) fn ops_to_edit_inputs(cwd: &Path, ops: Vec<LspWorkspaceFileOp>) -> Vec<FileEditInput> {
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
    notify_external: bool,
) -> ToolOutput {
    let requested_verify = args.get("verify").is_some_and(|value| !value.is_null())
        || args.get("verify_cwd").is_some_and(|value| !value.is_null());
    match run_rename_symbol_inner(args, cwd, cfg, analyzer, edits, call, notify_external).await {
        Ok(out) => out,
        Err(out) => without_edits(out, requested_verify),
    }
}

async fn run_rename_symbol_inner(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    call: ToolCallOverrides,
    notify_external: bool,
) -> Result<ToolOutput, ToolOutput> {
    let parsed = parse_rename_symbol_args(args)?;

    if let Some(perm_err) = check_execution_permission(
        edits.command_execution_allowed(),
        parsed.dry_run,
        parsed.verify_present,
        false,
    ) {
        return Err(perm_err);
    }
    if let Some(error) =
        check_verify_handoff(parsed.verify.as_ref(), parsed.dry_run, edits.can_handoff())
    {
        return Err(error);
    }

    let allowed_roots = build_allowed_roots(cwd, &call.client_workspace_roots);
    let target = resolve_lsp_target(
        &parsed.raw_path,
        cwd,
        &allowed_roots,
        LspTargetPos {
            line: parsed.line,
            character: parsed.character,
            symbol: parsed.symbol.as_deref(),
        },
        analyzer.as_ref(),
    )
    .map_err(ToolOutput::err)?;

    let total = Duration::from_secs(
        cfg.call_timeout_secs
            .min(agyrs_core::limits::MCP_CALL_BUDGET_SEC),
    );
    let source_rev = agyrs_core::rev::content_rev(&target.source_text);
    let query = LspManager::global().prepare_and_rename_checked(
        &target.abs_path,
        (target.pos0, Some(&source_rev)),
        &parsed.new_name,
        &allowed_roots,
        target.boundary_root,
        Some(total.min(Duration::from_secs(120))),
    );
    let plan_res = await_with_cancel(
        within_lsp_budget("rename_symbol", total, query),
        call.cancel.as_ref(),
        "Cancelled while waiting for LSP rename_symbol. [effects: none]",
    )
    .await?;
    let plan = plan_res.map_err(|err| {
        ToolOutput::err(format!(
            "Error: LSP rename failed: {err}\n[effects: none] (Use `batch_search` + `apply_edits` for manual fallback if needed.)"
        ))
    })?;

    if plan.ops.is_empty() {
        return Ok(without_edits(
            ToolOutput::ok(format!(
                "[effects: none] LSP ({}) returned 0 workspace edits for rename to '{}'.",
                plan.server_name, parsed.new_name
            )),
            parsed.verify_present,
        ));
    }

    let changed_paths = collect_plan_changed_paths(&plan.ops);
    let created = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            LspWorkspaceFileOp::Create {
                path,
                overwrite: false,
                ..
            } => Some(path.clone()),
            LspWorkspaceFileOp::Rename {
                rename_to,
                overwrite: false,
                ..
            } => Some(rename_to.clone()),
            _ => None,
        })
        .collect();
    let edit_inputs = ops_to_edit_inputs(cwd, plan.ops);

    let verify_timeout_ms = parsed.verify.as_ref().and_then(|v| v.timeout_ms);
    let req = ApplyEditsRequest {
        edits: edit_inputs,
        dry_run: parsed.dry_run,
        best_effort: false,
        show_diff: parsed.show_diff,
        format: false,
        syntax_check: parsed.syntax_check,
        rollback_on_verify_fail: false,
        strict_rev: parsed.strict_rev,
        verify: parsed.verify,
        verify_timeout_ms,
        max_verify_chars: parsed.max_verify_chars,
        session_id: parsed.session_id,
        ..Default::default()
    };

    let mut out = edits
        .apply_request_with_cancel(req, cwd, cfg, analyzer, &call)
        .await;
    if !parsed.dry_run && output_mutated_disk(&out) {
        notify_after_write(
            &changed_paths,
            created,
            call.notify_peer.then_some(cwd),
            call.cancel.as_ref(),
        )
        .await;
        if notify_external {
            crate::ipc::client::notify_external_writes(cwd, &changed_paths).await;
        }
    }
    let prefix = format!(
        "[lsp: {} ({}) | planned {} edit(s) across {} file(s)]\n",
        plan.server_name,
        plan.language.as_str(),
        plan.total_edits,
        plan.file_count
    );
    out.text = format!("{prefix}{}", out.text);
    Ok(out)
}

/// A slow language server must not consume the cancellation grace period for
/// an already committed write. The task finishes delivering the change even
/// if the request times out or its caller goes away.
pub(crate) async fn notify_after_write(
    paths: &[PathBuf],
    created: Vec<PathBuf>,
    peer_root: Option<&Path>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) {
    if paths.is_empty() {
        return;
    }
    let paths = paths.to_vec();
    let peer_root = peer_root.map(Path::to_owned);
    let delivery = tokio::spawn(async move {
        let peer = async {
            if let Some(root) = peer_root {
                crate::ipc::client::notify_peer_writes(&root, &paths).await;
            }
        };
        let lsp = LspManager::global();
        tokio::join!(
            peer,
            lsp.notify_paths_changed_with_creations(&paths, &created)
        );
    });
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return;
    }
    let wait = tokio::time::timeout(std::time::Duration::from_secs(1), delivery);
    if let Some(token) = cancel {
        tokio::select! {
            biased;
            () = token.cancelled() => {}
            _ = wait => {}
        }
    } else {
        let _ = wait.await;
    }
}

pub(crate) async fn notify_after_apply(
    cwd: &Path,
    args: &Value,
    out: &ToolOutput,
    notify_peer: bool,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) {
    if args.get("dry_run").and_then(Value::as_bool) == Some(true) || !output_mutated_disk(out) {
        return;
    }
    let Ok(items) = parse_maybe_json_array(args.get("edits")) else {
        return;
    };
    let mut changed = Vec::new();
    let mut created = Vec::new();
    for entry in items {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        for key in ["path", "rename_to"] {
            if let Some(p) = resolve_changed_value_path(obj.get(key), cwd) {
                if !out.is_error
                    && args["best_effort"] != true
                    && obj.get("overwrite").and_then(Value::as_bool) != Some(true)
                    && (key == "rename_to" || obj.get("create").is_some_and(Value::is_string))
                {
                    created.push(p.clone());
                }
                changed.push(p);
            }
        }
    }
    notify_after_write(&changed, created, notify_peer.then_some(cwd), cancel).await;
}

pub(crate) async fn notify_after_checkpoint(
    out: &mut ToolOutput,
    peer_root: Option<&Path>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) {
    let Some(data) = out
        .structured_content
        .as_mut()
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    // Keep the full internal path list available through text truncation, then remove it
    // from the wire response. Lock diagnostics remain available to the caller.
    let Some(Value::Array(paths)) = data.remove("changed_paths") else {
        return;
    };
    if data.is_empty() {
        out.structured_content = None;
    }
    let paths: Vec<PathBuf> = paths
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .collect();
    notify_after_write(&paths, Vec::new(), peer_root, cancel).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp_tools::find_owning_root;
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
        let roots = vec![root_a, root_b.clone()];
        let picked = find_owning_root(&file_b, &roots);
        assert_eq!(picked, Some(root_b.as_path()));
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
            ..Default::default()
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
        let state = out.structured_content.expect("rename receipt");
        assert_eq!(state["write"], "applied");
        assert_eq!(
            state["revisions"]["new_mod.rs"],
            content_rev("pub fn new_name() {}\n")
        );
        assert!(state["revisions"].get("old_mod.rs").is_none());
        assert!(!old_p.exists());
        assert_eq!(
            std::fs::read_to_string(&new_p).expect("read new"),
            "pub fn new_name() {}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_rename_has_no_write_receipt_without_starting_lsp() {
        let out = run_rename_symbol_tool(
            json!({"verify":"echo skip"}),
            &std::env::temp_dir(),
            ToolRuntimeConfig::default(),
            Arc::new(agyrs_outline::TreeSitterAstAnalyzer),
            EditServices::default(),
            ToolCallOverrides::default(),
            false,
        )
        .await;
        assert!(out.is_error);
        let state = out.structured_content.expect("rename error receipt");
        assert_eq!(state["write"], "none");
        assert_eq!(state["verify"], "skipped");
        assert!(state.get("revisions").is_none());
    }

    #[test]
    fn rename_symbol_dto_validates_unknown_fields_null_defaults_and_verify_rules() {
        let parsed = parse_rename_symbol_args(json!({
            "path": " src/lib.rs ",
            "new_name": " renamed_fn ",
            "dry_run": null,
            "show_diff": null,
            "strict_rev": null,
            "syntax_check": null,
            "verify": null,
            "session_id": "   ",
            "toolSummary": "Rename symbol"
        }))
        .expect("valid defaults + toolSummary");
        assert_eq!(parsed.raw_path, "src/lib.rs");
        assert_eq!(parsed.new_name, "renamed_fn");
        assert!(!parsed.dry_run);
        assert!(!parsed.show_diff);
        assert!(!parsed.strict_rev);
        assert_eq!(parsed.syntax_check, SyntaxCheckMode::Warn);
        assert!(!parsed.verify_present);
        assert!(parsed.session_id.is_none());

        let unknown = parse_rename_symbol_args(json!({
            "path": "src/lib.rs",
            "new_name": "b",
            "unknown_key": true
        }))
        .err()
        .expect("unknown field rejected");
        assert!(unknown.text.contains("unknown field"), "{}", unknown.text);

        let verify_dep = parse_rename_symbol_args(json!({
            "path": "src/lib.rs",
            "new_name": "b",
            "verify_shell": "pwsh"
        }))
        .err()
        .expect("verify_shell requires verify");
        assert!(
            verify_dep.text.contains("require 'verify'"),
            "{}",
            verify_dep.text
        );

        let empty_verify = parse_rename_symbol_args(json!({
            "path": "src/lib.rs",
            "new_name": "b",
            "verify": ""
        }))
        .expect("empty verify preserves verify_present");
        assert!(empty_verify.verify_present);
        assert!(empty_verify.verify.is_none());
    }

    #[test]
    fn format_lsp_path_for_edit_preserves_windows_case_only_rename_target() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-rename-case-fmt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let canon_dir = canonicalize_best_effort(&dir);
        let old_p = canon_dir.join("Foo.ts");
        let new_p = canon_dir.join("foo.ts");
        std::fs::write(&old_p, "export const x = 1;\n").expect("seed Foo.ts");

        assert_eq!(format_lsp_path_for_edit(&dir, &old_p), "Foo.ts");
        assert_eq!(format_lsp_path_for_edit(&dir, &new_p), "foo.ts");

        let sibling = dir.join("sibling");
        let main_ws = dir.join("main_ws");
        std::fs::create_dir_all(&sibling).expect("mkdir sibling");
        std::fs::create_dir_all(&main_ws).expect("mkdir main_ws");
        let sib_old = canonicalize_best_effort(&sibling).join("Bar.ts");
        let sib_new = canonicalize_best_effort(&sibling).join("bar.ts");
        std::fs::write(&sib_old, "export const y = 2;\n").expect("seed Bar.ts");
        let fmt_old = format_lsp_path_for_edit(&main_ws, &sib_old);
        let fmt_new = format_lsp_path_for_edit(&main_ws, &sib_new);
        assert!(
            fmt_old.ends_with("Bar.ts"),
            "old sibling path lost case: {fmt_old}"
        );
        assert!(
            fmt_new.ends_with("bar.ts"),
            "new sibling path folded back to old case: {fmt_new}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
