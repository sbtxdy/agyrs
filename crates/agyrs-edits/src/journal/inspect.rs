//! Structured checkpoint timeline and diff inspection helpers for MCP Apps workbench.

use super::{Change, Image, registry, restore, snapshot};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::paths::{rel_posix_under, to_posix_path};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

const MAX_TIMELINE_TXS: usize = 50;
const MAX_DIFF_FILES: usize = 40;
const MAX_DIFF_PER_FILE_BYTES: usize = 8 * 1024;
const MAX_TOTAL_DIFF_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointLabelInfo {
    pub label: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTxInfo {
    pub id: String,
    pub rollback_target: String,
    pub time_ms: u128,
    pub path_count: usize,
    pub paths: Vec<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTimeline {
    pub baseline: String,
    pub floor_id: u64,
    pub labels: Vec<CheckpointLabelInfo>,
    pub transactions: Vec<CheckpointTxInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFileDiff {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename_to: Option<String>,
    pub status: String,
    pub unified_diff: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDiffPreview {
    pub target: String,
    pub files: Vec<CheckpointFileDiff>,
    pub truncated: bool,
}

/// Inspects the checkpoint baseline, labels, and recent transactions for `cwd`.
pub fn inspect_checkpoint_timeline(
    cwd: &Path,
    session_id: Option<&str>,
) -> Result<CheckpointTimeline, String> {
    let (_, canon_cwd) = crate::commit::fs_ops::anchor_workspace_boundary(cwd);
    let explicit_sid = session_id.map(str::trim).filter(|s| !s.is_empty());

    registry::with_session_for_scope(&canon_cwd, explicit_sid, |s| {
        let mut by_tx_labels: HashMap<u64, Vec<String>> = HashMap::new();
        let mut labels = Vec::new();
        for ((dir, label), &anchor) in &s.labels {
            if dir.as_path() == canon_cwd.as_path() && anchor >= s.floor {
                let target = format!("t{anchor:03}");
                labels.push(CheckpointLabelInfo {
                    label: label.clone(),
                    target,
                });
                by_tx_labels.entry(anchor).or_default().push(label.clone());
            }
        }

        let mut transactions = Vec::new();
        let mut recent = s
            .records
            .iter()
            .rev()
            .filter(|r| r.root == canon_cwd && r.id > s.floor)
            .peekable();
        while transactions.len() < MAX_TIMELINE_TXS {
            let Some(tx) = recent.next() else { break };
            let previous = recent.peek().map_or(s.floor, |tx| tx.id);
            let mut paths = Vec::new();
            for change in &tx.changes {
                let rel = rel_posix_under(&canon_cwd, &change.after_path)
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| to_posix_path(&change.after_path.to_string_lossy()));
                if !paths.contains(&rel) {
                    paths.push(rel);
                }
            }
            let tx_labels = by_tx_labels.remove(&tx.id).unwrap_or_default();
            transactions.push(CheckpointTxInfo {
                id: format!("t{:03}", tx.id),
                rollback_target: format!("t{previous:03}"),
                time_ms: tx.time_ms,
                path_count: tx.changes.len(),
                paths,
                labels: tx_labels,
            });
        }

        Ok(CheckpointTimeline {
            baseline: format!("t{:03}", s.floor),
            floor_id: s.floor,
            labels,
            transactions,
        })
    })
}

/// Computes per-file unified diffs from `target` to current workspace state for UI inspection.
pub fn inspect_checkpoint_diff(
    cwd: &Path,
    target: &str,
    paths: Option<&[String]>,
    session_id: Option<&str>,
    _config: ToolRuntimeConfig,
) -> Result<CheckpointDiffPreview, String> {
    let (norm_cwd, canon_cwd) = crate::commit::fs_ops::anchor_workspace_boundary(cwd);
    let explicit_sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let scope = restore::RestoreScope {
        norm_root: &norm_cwd,
        canon_root: &canon_cwd,
        allow_outside_cwd: crate::commit::fs_ops::is_outside_cwd_write_allowed(),
        extra_writable_dirs: &[],
    };
    let selected = restore::resolve_selected_keys(scope, paths)?;

    let snapshot = registry::with_session_for_scope(&canon_cwd, explicit_sid, |s| {
        let id = s.resolve(&canon_cwd, target)?;
        let (changes, range) = restore::since_selected(s, &canon_cwd, id, selected, false, false)?;
        Ok(restore::snapshot_from_session(s, changes, range))
    })?;

    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut preview_truncated = false;

    for change in &snapshot.changes {
        if change.before.same_content(&change.after) && change.before_path == change.after_path {
            continue;
        }
        if files.len() >= MAX_DIFF_FILES || total_bytes >= MAX_TOTAL_DIFF_BYTES {
            preview_truncated = true;
            break;
        }
        let before_bytes = snapshot::bytes_for_dir(&snapshot.dir, snapshot.limit, &change.before)?;
        let after_bytes = snapshot::bytes_for_dir(&snapshot.dir, snapshot.limit, &change.after)?;
        let rem = MAX_TOTAL_DIFF_BYTES
            .saturating_sub(total_bytes)
            .min(MAX_DIFF_PER_FILE_BYTES);
        let diff_text = snapshot::preview(&before_bytes, &after_bytes, &change.after_path, rem);
        let file_truncated =
            diff_text.len() >= rem.saturating_sub(16) || diff_text.contains("[truncated");
        total_bytes = total_bytes.saturating_add(diff_text.len());

        let (path_str, rename_to, status) = format_change_entry(&canon_cwd, change);
        files.push(CheckpointFileDiff {
            path: path_str,
            rename_to,
            status,
            unified_diff: diff_text,
            truncated: file_truncated,
        });
    }

    Ok(CheckpointDiffPreview {
        target: target.to_string(),
        files,
        truncated: preview_truncated,
    })
}

fn format_change_entry(canon_cwd: &Path, change: &Change) -> (String, Option<String>, String) {
    let before_rel = rel_posix_under(canon_cwd, &change.before_path)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| to_posix_path(&change.before_path.to_string_lossy()));
    let after_rel = rel_posix_under(canon_cwd, &change.after_path)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| to_posix_path(&change.after_path.to_string_lossy()));

    if change.before_path != change.after_path {
        return (before_rel, Some(after_rel), "renamed".to_string());
    }
    let status = match (&change.before, &change.after) {
        (Image::Absent, _) => "created",
        (_, Image::Absent) => "deleted",
        _ => "modified",
    };
    (after_rel, None, status.to_string())
}
