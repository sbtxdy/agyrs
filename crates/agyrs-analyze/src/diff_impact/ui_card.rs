//! Structured `ui_card` payload builder for `diff_impact` inline and workbench views.

use super::callers::CallerReport;
use super::symbols::{FileImpactSummary, SymbolChangeKind};
use agyrs_core::paths::to_posix_path;
use serde_json::{Value, json};
use std::path::Path;

const MAX_CARD_FILES: usize = 60;
const MAX_SYMBOLS_PER_FILE: usize = 30;
const MAX_CALLER_REPORTS: usize = 25;
const MAX_HITS_PER_CALLER: usize = 12;

pub(crate) fn build_empty_diff_impact_ui_card(repo_root: &Path, scope_label: &str) -> Value {
    json!({
        "kind": "diff_impact",
        "repo_root": to_posix_path(&repo_root.to_string_lossy()),
        "scope": scope_label,
        "truncated": false,
        "files": [],
        "callers": [],
    })
}

pub(crate) fn build_diff_impact_ui_card(
    repo_root: &Path,
    scope_label: &str,
    summaries: &[FileImpactSummary],
    caller_reports: &[CallerReport],
    truncated: bool,
) -> Value {
    let mut card_truncated = truncated;
    let mut files_json = Vec::with_capacity(summaries.len().min(MAX_CARD_FILES));

    for (idx, summary) in summaries.iter().enumerate() {
        if idx >= MAX_CARD_FILES {
            card_truncated = true;
            break;
        }
        let mut syms_json = Vec::with_capacity(summary.changes.len().min(MAX_SYMBOLS_PER_FILE));
        for (s_idx, sym) in summary.changes.iter().enumerate() {
            if s_idx >= MAX_SYMBOLS_PER_FILE {
                card_truncated = true;
                break;
            }
            let change_kind = match &sym.change {
                SymbolChangeKind::Added => "added",
                SymbolChangeKind::Removed => "removed",
                SymbolChangeKind::SignatureChanged { .. } => "signature_changed",
                SymbolChangeKind::BodyChanged => "body_changed",
            };
            syms_json.push(json!({
                "name": sym.qualified_name,
                "bare_name": sym.bare_name,
                "kind": sym.kind,
                "line": sym.start_line,
                "end_line": sym.end_line,
                "exported": sym.exported,
                "change_kind": change_kind,
            }));
        }

        let path_for_open = if summary.new_path.is_empty() {
            &summary.display_path
        } else {
            &summary.new_path
        };
        files_json.push(json!({
            "path": path_for_open,
            "display_path": summary.display_path,
            "status": summary.status.label().to_ascii_lowercase(),
            "added_lines": summary.added_lines,
            "removed_lines": summary.removed_lines,
            "is_untracked": summary.is_untracked,
            "symbols": syms_json,
        }));
    }

    let mut callers_json = Vec::with_capacity(caller_reports.len().min(MAX_CALLER_REPORTS));
    for (idx, report) in caller_reports.iter().enumerate() {
        if idx >= MAX_CALLER_REPORTS {
            card_truncated = true;
            break;
        }
        let hits: Vec<Value> = report
            .hits
            .iter()
            .take(MAX_HITS_PER_CALLER)
            .map(|h| {
                json!({
                    "path": h.rel_path,
                    "line": h.line,
                    "snippet": agyrs_core::budget::slice_utf8_bytes(&h.snippet, 160),
                })
            })
            .collect();
        if report.hits.len() > MAX_HITS_PER_CALLER {
            card_truncated = true;
        }
        callers_json.push(json!({
            "symbol": report.display_name,
            "total_hits": report.total_hits,
            "hits": hits,
        }));
    }

    json!({
        "kind": "diff_impact",
        "repo_root": to_posix_path(&repo_root.to_string_lossy()),
        "scope": scope_label,
        "truncated": card_truncated,
        "files": files_json,
        "callers": callers_json,
    })
}
