use super::{
    DocumentRevision, LspClient, WorkspaceEdit, indexing_timeout, to_lsp_col,
    workspace_edit_to_plan,
};
use crate::client_ready::{PublishedDiagWait, wait_for_published_diagnostics};
use crate::diag_parse::parse_pos;
use crate::types::{LspError, LspRenamePlan, LspWorkspaceFileOp};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rev::content_rev;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

const METHOD: &str = "textDocument/codeAction";
const MAX_ACTIONS: usize = 32;
const MAX_DOCUMENTS: usize = 32;

#[derive(Debug)]
pub struct LspCodeAction {
    pub title: String,
    pub plan: LspRenamePlan,
}

fn rejected(message: &str) -> LspError {
    LspError::Protocol {
        method: METHOD.into(),
        message: message.into(),
    }
}

fn parse_actions(
    value: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Vec<(String, WorkspaceEdit)>, LspError> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value
        .as_array()
        .ok_or_else(|| rejected("expected an action array"))?;
    let mut actions = Vec::new();
    let mut refused = false;
    for item in items {
        if item.get("command").is_some_and(|value| !value.is_null())
            || !item["disabled"].is_null()
            || !item["edit"].is_object()
        {
            refused = true;
            continue;
        }
        let Some(kind) = item["kind"].as_str() else {
            refused = true;
            continue;
        };
        if !["quickfix", "source.addMissingImports"].iter().any(|base| {
            kind == *base
                || kind
                    .strip_prefix(base)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        }) {
            continue;
        }
        let title = item["title"]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| rejected("missing title"))?;
        let edit = &item["edit"];
        let only_text = match (edit.get("changes"), edit.get("documentChanges")) {
            (Some(Value::Object(_)), None) => true,
            (None, Some(Value::Array(changes))) => changes.iter().all(|change| {
                let version = &change["textDocument"]["version"];
                change.get("kind").is_none() && (version.is_null() || version.is_i64())
            }),
            _ => false,
        };
        if !only_text || !edit["changeAnnotations"].is_null() {
            refused = true;
            continue;
        }
        let parsed = WorkspaceEdit::parse(edit, allowed_roots)?;
        let paths = parsed.existing_inputs();
        let mut seen = HashSet::new();
        if paths.iter().any(|path| !seen.insert(*path)) {
            return Err(rejected(
                "duplicate document; chained edits are not allowed",
            ));
        }
        if !paths.is_empty() {
            actions.push((title.to_owned(), parsed));
        }
        if actions.len() > MAX_ACTIONS {
            return Err(rejected("too many code actions; narrow the target"));
        }
    }
    if refused && actions.is_empty() {
        return Err(rejected(
            "refused command, disabled, unresolved, annotated or non-text action",
        ));
    }
    Ok(actions)
}

impl LspClient {
    async fn action_diagnostics(
        &self,
        uri: &str,
        version: i64,
        before_seq: u64,
        deadline: Instant,
    ) -> Result<Vec<Value>, LspError> {
        let timeout = Duration::from_millis(1500);
        let deadline = deadline.min(Instant::now() + timeout);
        if self.caps.supports_pull_diagnostics {
            match self
                .request_with_retry(
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": uri } }),
                    deadline,
                    timeout,
                )
                .await
            {
                Ok(mut result) => {
                    if let Some(Value::Array(items)) = result.get_mut("items").map(Value::take) {
                        return Ok(items);
                    }
                }
                Err(LspError::Rpc { code: -32601, .. } | LspError::Timeout { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        let wait = PublishedDiagWait {
            uri,
            version,
            before_seq,
            recent_ws_change_seq: None,
            deadline,
            timeout,
        };
        match wait_for_published_diagnostics(&self.transport, &self.detected.server_name, wait)
            .await
        {
            Ok(published) if published.version.is_none_or(|actual| actual == version) => {
                Ok(published.raw_items)
            }
            Ok(_) | Err(LspError::Timeout { .. }) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn code_actions(
        &self,
        path: &Path,
        ((line, byte_col), cursor_rev): ((u32, u32), &str),
        allowed_roots: &[PathBuf],
        timeout: Duration,
    ) -> Result<Vec<LspCodeAction>, LspError> {
        let deadline = Instant::now() + timeout;
        let _guard = self.doc_sync_lock.lock().await;
        let source = canonicalize_best_effort(path);
        let (uri, version, text, before_seq) = self.sync_document_inner(&source).await?;
        if content_rev(&text) != cursor_rev {
            return Err(rejected(
                "source changed after resolving position; preview again",
            ));
        }
        self.resync_other_open_docs_inner(&source).await;
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout(METHOD, timeout));
        }
        let character = to_lsp_col(&text, line, byte_col, self.caps.position_encoding);
        let position = json!({ "line": line, "character": character });
        let mut diagnostics = self
            .action_diagnostics(&uri, version, before_seq, deadline)
            .await?;
        diagnostics.retain(|diagnostic| {
            let range = &diagnostic["range"];
            parse_pos(range.get("start")).is_some_and(|start| start <= (line, character))
                && parse_pos(range.get("end")).is_some_and(|end| end >= (line, character))
        });
        let params = json!({
            "textDocument": {"uri":uri}, "range": {"start":position, "end":position},
            "context":{"diagnostics":diagnostics,"only":["quickfix","source.addMissingImports"]}
        });
        let mut revisions = HashMap::from([(
            source.clone(),
            DocumentRevision {
                version,
                raw_rev: cursor_rev.to_owned(),
            },
        )]);
        let mut actions = parse_actions(
            &self
                .request_with_retry(METHOD, params.clone(), deadline, timeout)
                .await?,
            allowed_roots,
        )?;
        for (_, edit) in &actions {
            for input in edit.existing_inputs() {
                if revisions.contains_key(input) {
                    continue;
                }
                if revisions.len() >= MAX_DOCUMENTS {
                    return Err(rejected("too many target documents"));
                }
                let (_, version, text, _) = self.sync_document_inner(input).await?;
                revisions.insert(
                    input.clone(),
                    DocumentRevision {
                        version,
                        raw_rev: content_rev(&text),
                    },
                );
            }
        }
        if revisions.len() > 1 {
            actions = parse_actions(
                &self
                    .request_with_retry(METHOD, params, deadline, timeout)
                    .await?,
                allowed_roots,
            )?;
        }
        let mut plans = Vec::new();
        for (title, edit) in actions {
            let plan = workspace_edit_to_plan(
                edit,
                self.caps.position_encoding,
                allowed_roots,
                &revisions,
                &self.detected.server_name,
                self.detected.language,
            )?;
            if plan.ops.is_empty() {
                continue;
            }
            if !plan
                .ops
                .iter()
                .any(|op| matches!(op, LspWorkspaceFileOp::Modify {path,..} if path == &source))
                || plan
                    .ops
                    .iter()
                    .any(|op| !matches!(op, LspWorkspaceFileOp::Modify { .. }))
            {
                return Err(rejected(
                    "only text fixes including the source document are allowed",
                ));
            }
            plans.push(LspCodeAction { title, plan });
        }
        Ok(plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_commands_resource_edits_and_unauthorized_documents() {
        let path = std::env::current_dir().unwrap();
        let roots = std::slice::from_ref(&path);
        for action in [
            json!({"command":"server-command"}),
            json!({"command":{"command":"server-command"}, "edit":{"changes":{}}}),
            json!({"edit":{"documentChanges":[{"kind":"create","uri":"file:///outside"}]}}),
            json!({"edit":{"documentChanges":[{"kind":"delete","uri":"file:///outside"}]}}),
            json!({"edit":{"documentChanges":[{"kind":"rename"}]}}),
            json!({"edit":{"changes":{},"documentChanges":[]}}),
            json!({"disabled":{"reason":"invalid"},"edit":{"changes":{}}}),
            json!({"edit":{"changes":{"file:///C:/outside":[]}}}),
            json!({"edit":{"changes":{"file://not-a-workspace/share/target.ts":[]}}}),
            json!({"edit":{"changes":{"file:///C:/NUL.ts":[]}}}),
            json!({"edit":{"changes":{"file:///C:/app.ts:stream":[]}}}),
            json!({"edit":{"changes":{"https://example.invalid":[]}}}),
        ] {
            let mut item = action;
            item["title"] = json!("Bad action");
            item["kind"] = json!("quickfix");
            assert!(parse_actions(&json!([item]), roots).is_err(), "{item}");
        }
    }
}
