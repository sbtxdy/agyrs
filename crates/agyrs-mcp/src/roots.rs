//! Workspace root authorization, multi-root sibling matching, and absolute target extraction.

use agyrs_core::args::{parse_maybe_json_array, parse_maybe_string_or_json_array};
use agyrs_core::paths::{
    canonicalize_best_effort, normalize_abs_target, rel_posix_under, resolve_checked_path,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) const MAX_ACTIVE_ROOTS: usize = 32;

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

fn extract_abs_targets_from_raw(raw: Option<&Value>) -> Option<Vec<PathBuf>> {
    let items = parse_maybe_string_or_json_array(Some(raw?)).ok()?;
    (!items.is_empty()).then(|| {
        items
            .iter()
            .map(|v| normalize_abs_target(Some(v)))
            .collect()
    })?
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
            let items = parse_maybe_json_array(args.get("edits")).ok()?;
            if items.is_empty() {
                return None;
            }
            let mut out = Vec::new();
            for entry in &items {
                let obj = entry.as_object()?;
                out.push(normalize_abs_target(obj.get("path"))?);
                if let Some(ren) = obj.get("rename_to")
                    && !ren.is_null()
                {
                    out.push(normalize_abs_target(Some(ren))?);
                }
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
                if let Some(v) = cwd_val.filter(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                }) {
                    out.push(normalize_abs_target(Some(v))?);
                }
            }
            Some(out)
        }
        "quick_outline" => extract_abs_targets_from_raw(args.get("paths")),
        "diff_impact" | "dep_graph" | "affected_tests" | "pack_context" | "checkpoint" => {
            extract_abs_targets_from_raw(args.get("paths"))
        }
        "symbol_refs" => {
            let mut out = Vec::new();
            let has_def = args.get("def_file").is_some_and(|v| {
                !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
            });
            if has_def {
                out.push(normalize_abs_target(args.get("def_file"))?);
            }
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "repo_map" => {
            let mut out = Vec::new();
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            if let Some(focus_val) = args.get("focus")
                && !focus_val.is_null()
                && !matches!(focus_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(focus_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "analyze" => {
            let mut out = Vec::new();
            for key in ["def_file", "path"] {
                if args.get(key).is_some_and(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                }) {
                    out.push(normalize_abs_target(args.get(key))?);
                }
            }
            for key in ["paths", "focus"] {
                if let Some(val) = args.get(key)
                    && !val.is_null()
                    && !matches!(val, Value::Array(a) if a.is_empty())
                {
                    out.extend(extract_abs_targets_from_raw(Some(val))?);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        "trace" => ["path", "to_path"]
            .into_iter()
            .filter_map(|key| args.get(key))
            .filter(|value| {
                !value.is_null() && !matches!(value, Value::String(raw) if raw.trim().is_empty())
            })
            .map(|value| normalize_abs_target(Some(value)))
            .collect::<Option<Vec<_>>>()
            .filter(|paths| !paths.is_empty()),
        "inspect" | "code_actions" => Some(vec![normalize_abs_target(args.get("path"))?]),
        "rename_symbol" => {
            let mut out = Vec::new();
            if args.get("path").is_some_and(|v| {
                !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
            }) {
                out.push(normalize_abs_target(args.get("path"))?);
            }
            if args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && args.get("verify").is_some_and(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                })
                && let Some(v) = args.get("verify_cwd").filter(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                })
            {
                out.push(normalize_abs_target(Some(v))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "diagnostics" => {
            let mut out = Vec::new();
            for key in ["path", "file"] {
                if args.get(key).is_some_and(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                }) {
                    out.push(normalize_abs_target(args.get(key))?);
                }
            }
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "semantic_refs" => {
            let mut out = Vec::new();
            for key in ["path", "def_file"] {
                if args.get(key).is_some_and(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                }) {
                    out.push(normalize_abs_target(args.get(key))?);
                }
            }
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "lsp_status" => {
            if args.get("path").is_some_and(|v| {
                !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
            }) {
                Some(vec![normalize_abs_target(args.get("path"))?])
            } else {
                None
            }
        }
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
}
