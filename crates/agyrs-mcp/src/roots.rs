//! Workspace root authorization, multi-root sibling matching, and absolute target extraction.

use agyrs_core::args::{parse_maybe_json_array, parse_maybe_string_or_json_array};
use agyrs_core::paths::{
    canonicalize_best_effort, normalize_abs_target, rel_posix_under, resolve_checked_path,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) const MAX_ACTIVE_ROOTS: usize = 32;

pub(crate) fn add_active_root(roots: &mut Vec<PathBuf>, candidate: PathBuf) -> bool {
    let changed = insert_dynamic_root(roots, candidate);
    if roots.len() > MAX_ACTIVE_ROOTS {
        roots.remove(0);
    }
    changed
}

/// Merge discovery sources without applying the active-cache eviction policy to tracked
/// workspaces. Declared roots and checkpoint owners keep their own nested boundaries.
pub(crate) fn merge_dynamic_roots(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for path in paths {
        insert_dynamic_root(&mut roots, path);
    }
    roots
}

fn insert_dynamic_root(roots: &mut Vec<PathBuf>, candidate: PathBuf) -> bool {
    if roots
        .iter()
        .any(|root| rel_posix_under(root, &candidate).is_some())
    {
        return false;
    }
    roots.retain(|root| rel_posix_under(&candidate, root).is_none());
    roots.push(candidate);
    true
}

pub(crate) fn canonical_paths_eq(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Authorizes disjoint sibling roots from a multi-root MCP workspace when `cwd` itself lies
/// inside one of those roots. Never widens a single-root workspace, never lifts a sub-directory
/// `cwd` up to its own ancestor root, and never authorizes writes for an unrelated explicit `cwd`.
pub fn sibling_workspace_roots(cwd: &Path, client_roots: &[PathBuf]) -> Vec<PathBuf> {
    if client_roots.len() < 2 {
        return Vec::new();
    }
    let canon_cwd = canonicalize_best_effort(cwd);
    let mut valid = Vec::new();
    for root in client_roots {
        if !root.is_dir() {
            continue;
        }
        let canon = canonicalize_best_effort(root);
        if valid
            .iter()
            .any(|(_, existing): &(PathBuf, PathBuf)| canonical_paths_eq(existing, &canon))
        {
            continue;
        }
        valid.push((root.clone(), canon));
    }
    if valid.len() < 2 {
        return Vec::new();
    }
    let cwd_in_workspace = valid
        .iter()
        .any(|(_, canon)| rel_posix_under(canon, &canon_cwd).is_some());
    if !cwd_in_workspace {
        return Vec::new();
    }
    valid
        .into_iter()
        .filter(|(_, canon)| rel_posix_under(canon, &canon_cwd).is_none())
        .map(|(root, _)| root)
        .collect()
}

fn is_supplied(value: &Value) -> bool {
    !value.is_null() && !matches!(value, Value::String(s) if s.trim().is_empty())
}

// Any invalid or relative target rules out cwd inference for the whole request.
fn extract_path_fields(
    args: &Map<String, Value>,
    single_keys: &[&str],
    list_keys: &[&str],
) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for &key in single_keys {
        if let Some(value) = args.get(key).filter(|v| is_supplied(v)) {
            out.push(normalize_abs_target(Some(value))?);
        }
    }
    for &key in list_keys {
        let Some(raw) = args.get(key) else { continue };
        // A literal [] is optional. A supplied string must decode to at least one target.
        if raw.is_null() || matches!(raw, Value::Array(items) if items.is_empty()) {
            continue;
        }
        let items = parse_maybe_string_or_json_array(Some(raw)).ok()?;
        if items.is_empty() {
            return None;
        }
        for item in &items {
            out.push(normalize_abs_target(Some(item))?);
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) fn extract_abs_targets_for_tool(
    tool_name: &str,
    args: &Map<String, Value>,
) -> Option<Vec<PathBuf>> {
    match tool_name {
        "batch_search" | "read_slices" => {
            let key = if tool_name == "batch_search" {
                "queries"
            } else {
                "slices"
            };
            let items = parse_maybe_json_array(args.get(key)).ok()?;
            (!items.is_empty()).then(|| {
                items
                    .iter()
                    .map(|v| normalize_abs_target(v.as_object()?.get("path")))
                    .collect()
            })?
        }
        "apply_edits" => {
            let mut out = Vec::new();
            let has_edits = args.get("edits").is_some_and(|v| !v.is_null());
            if has_edits {
                let items = parse_maybe_json_array(args.get("edits")).ok()?;
                if items.is_empty() {
                    return None;
                }
                for entry in &items {
                    let obj = entry.as_object()?;
                    out.push(normalize_abs_target(obj.get("path"))?);
                    if let Some(ren) = obj.get("rename_to")
                        && !ren.is_null()
                    {
                        out.push(normalize_abs_target(Some(ren))?);
                    }
                }
            } else {
                let base = if let Some(id) = args.get("candidate_id") {
                    agyrs_edits::cached_candidate_base(id.as_str()?)?
                } else {
                    agyrs_edits::cached_preview_base(args.get("plan_id")?.as_str()?)?
                };
                out.push(base);
            }
            if args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && let Some(verify) = args.get("verify")
            {
                let cwd_val = match verify {
                    Value::String(s) if !s.trim().is_empty() => args.get("verify_cwd"),
                    Value::String(_) | Value::Null => None,
                    Value::Object(obj) => obj
                        .get("cwd")
                        .filter(|v| !v.is_null())
                        .or_else(|| args.get("verify_cwd")),
                    _ => return None,
                };
                if let Some(v) = cwd_val.filter(|v| is_supplied(v)) {
                    out.push(normalize_abs_target(Some(v))?);
                }
            }
            Some(out)
        }
        "quick_outline" | "diff_impact" | "dep_graph" | "affected_tests" | "pack_context"
        | "checkpoint" => extract_path_fields(args, &[], &["paths"]),
        "symbol_refs" => extract_path_fields(args, &["def_file"], &["paths"]),
        "analyze" => extract_path_fields(args, &["def_file", "path"], &["paths"]),
        "trace" => extract_path_fields(args, &["path", "to_path"], &[]),
        "inspect" | "code_actions" | "lsp_status" => extract_path_fields(args, &["path"], &[]),
        "rename_symbol" => {
            let keys: &[&str] = if args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && args.get("verify").is_some_and(is_supplied)
            {
                &["path", "verify_cwd"]
            } else {
                &["path"]
            };
            extract_path_fields(args, keys, &[])
        }
        "diagnostics" => extract_path_fields(args, &["path", "file"], &["paths"]),
        "semantic_refs" => extract_path_fields(args, &["path", "def_file"], &["paths"]),
        _ => None,
    }
}

fn push_unique_candidate(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        out.push(path);
    }
}

pub(crate) fn extract_candidate_roots_for_tool(
    tool_name: &str,
    args: &Map<String, Value>,
    default_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(trimmed) = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(dir) = normalize_abs_target(args.get("cwd"))
            .or_else(|| default_root.and_then(|root| resolve_checked_path(trimmed, root).ok()))
    {
        push_unique_candidate(&mut out, &mut seen, dir);
    }

    if let Some(targets) = extract_abs_targets_for_tool(tool_name, args) {
        for target in targets {
            let candidate = if target.is_dir() {
                target
            } else if let Some(parent) = target.parent().filter(|p| p.is_dir()) {
                parent.to_path_buf()
            } else {
                continue;
            };
            push_unique_candidate(&mut out, &mut seen, candidate);
            if out.len() >= MAX_ACTIVE_ROOTS {
                break;
            }
        }
    }

    if out.is_empty()
        && let Some(root) = default_root
    {
        out.push(root.to_path_buf());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dynamic_root_union_collapses_ancestors_without_evicting_independent_workspaces() {
        let parent = PathBuf::from("D:/Repo");
        let nested = PathBuf::from("d:/repo/src");
        let sibling = PathBuf::from("D:/Repo-other");
        for pair in [[parent.clone(), nested.clone()], [nested, parent.clone()]] {
            assert_eq!(
                merge_dynamic_roots(pair.into_iter().chain([sibling.clone()])),
                [parent.clone(), sibling.clone()]
            );
        }
        let tracked = (0..=MAX_ACTIVE_ROOTS).map(|n| PathBuf::from(format!("D:/ws-{n}")));
        assert_eq!(merge_dynamic_roots(tracked).len(), MAX_ACTIVE_ROOTS + 1);
    }

    #[test]
    fn optional_targets_skip_empty_fields_but_reject_invalid_siblings() {
        let source = std::env::temp_dir().join("source.rs");
        for (tool, alias) in [("diagnostics", "file"), ("semantic_refs", "def_file")] {
            let extract = |value: Value, paths: Value| {
                let args = json!({"path": source, (alias): value, "paths": paths});
                extract_abs_targets_for_tool(tool, args.as_object().unwrap())
            };
            assert_eq!(extract(json!(" "), json!([])), Some(vec![source.clone()]));
            assert_eq!(extract(json!(false), json!([])), None);
            assert_eq!(extract(Value::Null, json!([source, "relative.rs"])), None);
            assert_eq!(extract(Value::Null, json!("[]")), None);
        }
    }

    #[test]
    fn rename_only_considers_verify_cwd_when_verifying() {
        let source = std::env::temp_dir().join("source.rs");
        let extract = |dry_run: bool, verify: &str| {
            let args = json!({
                "path": source, "dry_run": dry_run, "verify": verify, "verify_cwd": "relative"
            });
            extract_abs_targets_for_tool("rename_symbol", args.as_object().unwrap())
        };
        assert_eq!(extract(false, "cargo test"), None);
        assert_eq!(extract(true, "cargo test"), Some(vec![source.clone()]));
        assert_eq!(extract(false, " "), Some(vec![source]));
    }

    #[test]
    fn trace_root_keeps_absolute_source_when_destination_is_unset() {
        let source = std::env::temp_dir().join("source.rs");
        let extract = |destination: Value| {
            let args = json!({"path": source, "to_path": destination});
            extract_abs_targets_for_tool("trace", args.as_object().unwrap())
        };
        for destination in [Value::Null, json!("  ")] {
            assert_eq!(extract(destination), Some(vec![source.clone()]));
        }
        assert_eq!(extract(json!("relative.rs")), None);
        assert_eq!(extract(json!(false)), None);
    }

    #[tokio::test]
    async fn apply_edits_plan_id_without_edits_infers_cached_preview_base() {
        let dir = std::env::temp_dir().join(format!(
            "agyrs-roots-plan-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("subject.txt");
        std::fs::write(&file, "before\n").unwrap();

        let preview = agyrs_edits::run_apply_edits(
            json!({
                "session_id": "plan-root-test",
                "dry_run": true,
                "edits": [{ "path": file, "target": "before", "replacement": "after" }]
            }),
            &dir,
            agyrs_core::ToolRuntimeConfig::default()
                .with_workspace_engine(Some(agyrs_core::workspace::WorkspaceEngine::global())),
        )
        .await;
        assert!(!preview.is_error, "{}", preview.text);
        assert_eq!(
            preview
                .structured_content
                .as_ref()
                .and_then(|v| v.get("edits_cached"))
                .and_then(Value::as_bool),
            Some(true)
        );
        let plan_id = preview
            .structured_content
            .as_ref()
            .and_then(|v| v.get("plan_id"))
            .and_then(Value::as_str)
            .expect("plan_id")
            .to_owned();

        let replay = json!({ "plan_id": plan_id, "session_id": "plan-root-test" });
        let targets = extract_abs_targets_for_tool("apply_edits", replay.as_object().unwrap())
            .expect("cached preview base");
        assert_eq!(targets.len(), 1);
        assert!(
            canonical_paths_eq(
                &agyrs_core::paths::canonicalize_best_effort(&targets[0]),
                &agyrs_core::paths::canonicalize_best_effort(&dir)
            ),
            "targets={targets:?} dir={dir:?}"
        );

        let unknown = json!({ "plan_id": "0".repeat(64) });
        assert_eq!(
            extract_abs_targets_for_tool("apply_edits", unknown.as_object().unwrap()),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
