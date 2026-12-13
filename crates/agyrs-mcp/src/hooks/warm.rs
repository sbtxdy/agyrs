//! Queue one warm check per edited file and ask the resident server only when
//! the host consumes notices. No stale responses or diagnostic text are stored.

use super::{
    MAX_NOTICE_LINES, PendingHookState, ast_notice, clamp_notice_line, normalized_target_key,
};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, short_str_hash};
use agyrs_core::rev::content_rev;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    path: PathBuf,
    before: Option<String>,
    rev: String,
}

impl Pending {
    pub(super) fn new(edit: &PendingHookState, rev: String) -> Option<Self> {
        agyrs_lsp::LspLanguage::from_path(&edit.target_path)?;
        Some(Self {
            path: edit.target_path.clone(),
            before: edit.before_revision.clone(),
            rev,
        })
    }

    fn matches_disk(&self) -> bool {
        ast_notice::read_capped_source_text(&self.path)
            .is_some_and(|text| content_rev(&text) == self.rev)
    }

    pub(super) fn enqueue(mut self, queue: &mut Vec<Self>) {
        let key = normalized_target_key(&self.path);
        if let Some(index) = queue
            .iter()
            .position(|old| normalized_target_key(&old.path) == key)
        {
            if !self.matches_disk() {
                return;
            }
            let old = queue.remove(index);
            if self.before.as_ref() == Some(&old.rev) || self.rev == old.rev {
                self.before = old.before;
            }
        }
        if queue.len() >= MAX_NOTICE_LINES {
            queue.remove(0);
        }
        if self.before.as_ref() != Some(&self.rev) {
            queue.push(self);
        }
    }

    fn current_in(&self, root: &Path) -> bool {
        rel_posix_under(
            &canonicalize_best_effort(root),
            &canonicalize_best_effort(&self.path),
        )
        .is_some()
            && self.matches_disk()
    }

    async fn query(&self, root: &Path, session: &str, ipc_dir: Option<&Path>) -> Option<String> {
        if !self.current_in(root) {
            return None;
        }
        let args = serde_json::Map::from_iter([
            ("action".into(), json!("hook_diagnostics")),
            ("path".into(), json!(self.path)),
            ("hook_session".into(), json!(short_str_hash(session))),
            ("hook_rev".into(), json!(self.rev)),
            ("hook_before_rev".into(), json!(self.before)),
        ]);
        let out = crate::ipc::client::try_forward_tool_in_dir(
            "lsp_status",
            &args,
            root,
            1024,
            1,
            ipc_dir,
        )
        .await?;
        if out.is_error || !out.text.starts_with("[warm LSP]") || !self.current_in(root) {
            return None;
        }
        Some(clamp_notice_line(
            &out.text.split_whitespace().collect::<Vec<_>>().join(" "),
        ))
    }
}

pub(super) async fn collect(
    checks: Vec<(PathBuf, Pending)>,
    session: &str,
    ipc_dir: Option<&Path>,
    notices: &mut Vec<String>,
) {
    if checks.is_empty() || agyrs_lsp::is_lsp_disabled() || crate::ipc::ipc_disabled_by_env() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    for (root, pending) in checks.iter().rev().take(MAX_NOTICE_LINES) {
        if notices.len() >= MAX_NOTICE_LINES {
            break;
        }
        match tokio::time::timeout_at(deadline, pending.query(root, session, ipc_dir)).await {
            Ok(Some(message)) => notices.push(message),
            Ok(None) => {}
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::ast_notice::{capture_pre_edit_ast, evaluate_post_edit_notice};

    #[test]
    fn body_edits_coalesce_by_revision_and_discard_stale_replies() {
        let dir = std::env::temp_dir().join(format!("agyrs-warm-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        let original = "pub fn parse() -> u8 { 1 }\n";
        std::fs::write(&path, original).unwrap();
        let mut queue = Vec::new();
        for number in [2, 3] {
            let baseline = capture_pre_edit_ast(&path, true, false, false);
            std::fs::write(&path, format!("pub fn parse() -> u8 {{ {number} }}\n")).unwrap();
            let notice = evaluate_post_edit_notice(
                &dir,
                &path,
                baseline.issues.as_deref(),
                baseline.exported_sigs.as_deref(),
                baseline.revision.as_deref(),
            )
            .unwrap();
            assert!(notice.message.is_none());
            Pending {
                path: path.clone(),
                before: baseline.revision,
                rev: notice.changed_rev,
            }
            .enqueue(&mut queue);
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].before, Some(content_rev(original)));
        assert!(queue[0].current_in(&dir));
        std::fs::write(&path, original).unwrap();
        assert!(!queue[0].current_in(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
