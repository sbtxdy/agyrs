//! Session configuration, hook policy sync, and hot-reload state validation.

pub(crate) use agyrs_core::mcp_proto::CheckpointSessions;
use agyrs_shell::jobs::{AuditTarget, JobRegistry, RegistryLimits};
use agyrs_shell::session::ExecutionServiceConfig;
use agyrs_shell::shared::tools::ReachableExits;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn default_audit_target() -> AuditTarget {
    if cfg!(test) {
        AuditTarget::Disabled
    } else {
        AuditTarget::Default
    }
}

fn execution_config_with_options(
    reachable_exits: Option<ReachableExits>,
    read_only_dirs: Vec<PathBuf>,
    one_shot: bool,
    audit_target: AuditTarget,
) -> ExecutionServiceConfig {
    let mut limits = RegistryLimits {
        audit_target: audit_target.clone(),
        ..RegistryLimits::default()
    };
    if let Some(exits) = reachable_exits {
        limits.reachable_exits = exits;
    }
    let jobs = Arc::new(JobRegistry::with_limits(limits));
    ExecutionServiceConfig {
        jobs,
        audit_target,
        one_shot,
        reachable_exits,
        read_only_dirs,
        ..ExecutionServiceConfig::default()
    }
}

pub(crate) fn one_shot_execution_config() -> ExecutionServiceConfig {
    execution_config_with_options(None, Vec::new(), true, default_audit_target())
}

pub(crate) fn build_execution_config(
    reachable_exits: ReachableExits,
    read_only_dirs: &[PathBuf],
) -> Option<ExecutionServiceConfig> {
    #[cfg(not(test))]
    if read_only_dirs.is_empty() {
        return None;
    }
    Some(execution_config_with_options(
        Some(reachable_exits),
        read_only_dirs.to_vec(),
        false,
        default_audit_target(),
    ))
}

pub(crate) fn sync_hook_policy_for_roots(
    roots: &[PathBuf],
    read_only_dirs: &[PathBuf],
    written_policy_hashes: &Mutex<HashSet<(PathBuf, String)>>,
) {
    if roots.is_empty() {
        return;
    }
    let Some(data_dir) = agyrs_core::paths::resolve_plugin_data_dir() else {
        return;
    };
    let state_dir = data_dir.join("hook-state");
    for root in roots {
        if !root.is_dir() || !agyrs_core::paths::is_safe_private_storage_dir(&state_dir, root) {
            continue;
        }
        let ws_hash = agyrs_core::paths::short_path_hash(root);
        let cache_key = (state_dir.clone(), ws_hash.clone());
        if written_policy_hashes.lock().contains(&cache_key) {
            continue;
        }
        let mut dirs = Vec::new();
        for (lexical, canonical) in
            agyrs_edits::collect_read_only_dir_boundaries(root, read_only_dirs)
        {
            dirs.extend([lexical, canonical]);
        }
        dirs.sort_unstable();
        dirs.dedup();
        let created = agyrs_win32::win32::process_creation_time_100ns(std::process::id());
        if agyrs_mcp::publish_hook_policy(&state_dir, &ws_hash, dirs, created).is_ok() {
            written_policy_hashes.lock().insert(cache_key);
        }
    }
}

pub(crate) fn dedup_root_strings<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in paths {
        let s = path.to_string_lossy();
        if s.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&s)) {
            out.push(s.into_owned());
        }
    }
    out
}

pub(crate) fn build_unified_capabilities(
    has_guides: bool,
    worker_mode: bool,
    shell_caps: Option<Value>,
) -> Value {
    let mut caps = if has_guides {
        json!({
            "tools": { "listChanged": worker_mode },
            "prompts": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        })
    } else {
        json!({ "tools": { "listChanged": worker_mode } })
    };
    if let Some(shell_map) = shell_caps.as_ref().and_then(Value::as_object)
        && let Some(obj) = caps.as_object_mut()
    {
        for (k, v) in shell_map {
            // Unified discovery owns the tool list and guides, including host opt-outs.
            if !matches!(k.as_str(), "tools" | "prompts" | "resources") {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    caps
}

pub(crate) fn observe_host_exit(
    skip_forwarder: bool,
) -> (
    Option<agyrs_win32::win32::ParentExitWatch>,
    CancellationToken,
) {
    let exit = CancellationToken::new();
    let signal = exit.clone();
    let watch = agyrs_win32::win32::watch_parent_exit(skip_forwarder, move || signal.cancel())
        .unwrap_or_else(|err| {
            eprintln!("Warning: unable to observe the MCP host process: {err}");
            None
        });
    (watch, exit)
}

pub(crate) fn format_unknown_tool_error(name: &str) -> String {
    let bare = crate::registry::strip_tool_prefix(name);
    let normalized = bare.replace('-', "_");
    crate::registry::moved_tool_hint(&normalized, false)
        .unwrap_or_else(|| format!("MCP error -32602: Tool {name} not found"))
}

pub(crate) fn resolve_ambiguous_roots_guard(
    tool_name: &str,
    args: &Map<String, Value>,
    ambiguous_roots: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if ambiguous_roots.is_empty() {
        return Ok(None);
    }
    let cwd_missing_or_blank = match args.get("cwd") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                true
            } else {
                let is_home =
                    trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\");
                if agyrs_core::paths::is_full_abs_path(trimmed) || is_home {
                    return Ok(None);
                }
                false
            }
        }
        Some(_) => false,
    };
    let err_msg = || {
        let roots_display = ambiguous_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Error: multiple workspaces are active on this shared MCP server ({roots_display}); pass an explicit absolute 'cwd'."
        )
    };
    if !cwd_missing_or_blank {
        return Err(err_msg());
    }
    let Some(inferred) = agyrs_mcp::infer_tool_cwd_from_abs_targets(tool_name, args, plugin_root)
    else {
        return Err(err_msg());
    };
    let canon_inferred = agyrs_core::paths::canonicalize_best_effort(&inferred);
    let canon_roots: Vec<(&Path, PathBuf)> = ambiguous_roots
        .iter()
        .map(|r| (r.as_path(), agyrs_core::paths::canonicalize_best_effort(r)))
        .collect();
    if let Some((matched, _)) = canon_roots
        .iter()
        .filter(|(_, canon_root)| {
            agyrs_core::paths::rel_posix_under(canon_root, &canon_inferred).is_some()
        })
        .max_by_key(|(_, canon_root)| canon_root.components().count())
    {
        return Ok(Some(matched.to_path_buf()));
    }
    let spanned_roots = canon_roots
        .iter()
        .filter(|(_, canon_root)| {
            agyrs_core::paths::rel_posix_under(&canon_inferred, canon_root).is_some()
        })
        .count();
    if spanned_roots >= 2 {
        return Err(err_msg());
    }
    Ok(Some(inferred))
}

pub(crate) fn validate_session_fallback(
    roots: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Result<(), &'static str> {
    if roots.iter().any(|root| {
        !root.is_absolute()
            || !root.is_dir()
            || agyrs_core::paths::detect_unsafe_fallback_cwd(root, plugin_root).is_some()
    }) {
        return Err("Cannot restore session fallback roots");
    }
    Ok(())
}

/// Validate the whole snapshot before registering any ownership. Alias paths can refer to
/// the same workspace, so collect their candidates under the registry's canonical key.
pub(crate) fn restore_checkpoint_sessions(
    sessions: &agyrs_edits::WorkspaceSessions,
    snapshot: CheckpointSessions,
) -> Result<(), &'static str> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let mut validated = CheckpointSessions::new();
    for (root, ids) in snapshot {
        if !root.is_absolute() || !root.is_dir() {
            return Err("checkpoint_sessions requires existing absolute workspace directories");
        }
        if ids
            .iter()
            .any(|id| id.is_empty() || id.trim() != id || id.chars().any(char::is_control))
        {
            return Err("checkpoint_sessions contains an invalid session ID");
        }
        let root = agyrs_core::paths::canonicalize_best_effort(&root);
        validated.entry(root).or_default().extend(ids);
    }
    for (root, ids) in &validated {
        if ids.is_empty() {
            sessions.mark_ambiguous(root);
        }
        for id in ids {
            sessions.register_workspace_session(root, id);
        }
    }
    if !checkpoint_sessions_cover(&sessions.snapshot(), &validated) {
        return Err("Incomplete checkpoint_sessions restore");
    }
    Ok(())
}

/// A live binding supersedes an empty marker, but a missing root never does.
pub(crate) fn checkpoint_sessions_cover(
    actual: &CheckpointSessions,
    expected: &CheckpointSessions,
) -> bool {
    expected
        .iter()
        .all(|(root, ids)| actual.get(root).is_some_and(|bound| ids.is_subset(bound)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_unknown_tool_error_covers_analyze_aliases_and_cli_only_tools() {
        for (raw, expected_cli, expected_action) in [
            ("diff_impact", "agyrs diff-impact", "diff_impact"),
            (
                "agyrs_agyrs_diff-impact",
                "agyrs diff-impact",
                "diff_impact",
            ),
            (
                "patch_impact",
                "agyrs analyze patch_impact --patch <TEXT>",
                "patch_impact",
            ),
            ("dep_graph", "agyrs dep-graph", "dep_graph"),
            ("affected_tests", "agyrs affected-tests", "affected_tests"),
            ("symbol_refs", "agyrs refs", "symbol_refs"),
            ("refs", "agyrs refs", "symbol_refs"),
            ("repo_map", "agyrs repo-map", "repo_map"),
            ("pack_context", "agyrs pack", "pack_context"),
            ("pack", "agyrs pack", "pack_context"),
            ("lsp", "agyrs lsp status", "lsp_status"),
            ("lsp_status", "agyrs lsp status", "lsp_status"),
            ("agyrs_agyrs_lsp-status", "agyrs lsp status", "lsp_status"),
            ("diagnostics", "agyrs diagnostics <PATHS...>", "diagnostics"),
            (
                "agyrs_agyrs_diagnostics",
                "agyrs diagnostics <PATHS...>",
                "diagnostics",
            ),
            (
                "semantic_refs",
                "agyrs semantic-refs --symbol <NAME> [--scope <PATH>]",
                "semantic_refs",
            ),
            (
                "semantic-refs",
                "agyrs semantic-refs --symbol <NAME> [--scope <PATH>]",
                "semantic_refs",
            ),
        ] {
            let msg = format_unknown_tool_error(raw);
            assert!(msg.contains("moved to CLI"), "{raw}: {msg}");
            assert!(msg.contains(expected_cli), "{raw}: {msg}");
            assert!(
                msg.contains(&format!(
                    "(or MCP `analyze` with action '{expected_action}')"
                )),
                "{raw}: {msg}"
            );
        }

        for (raw, expected_cli) in [
            ("doctor", "agyrs doctor --json"),
            ("port_listeners", "agyrs port-listeners <PORT> --json"),
            ("file_locks", "agyrs file-locks <PATH> --json"),
        ] {
            let msg = format_unknown_tool_error(raw);
            assert!(msg.contains("moved to CLI"), "{raw}: {msg}");
            assert!(msg.contains(expected_cli), "{raw}: {msg}");
            assert!(!msg.contains("MCP `analyze`"), "{raw}: {msg}");
        }

        let fallback = format_unknown_tool_error("totally_unknown_tool");
        assert_eq!(
            fallback,
            "MCP error -32602: Tool totally_unknown_tool not found"
        );
    }
}
