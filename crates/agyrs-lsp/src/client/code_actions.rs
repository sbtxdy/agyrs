use super::{
    DocumentRevision, LspClient, SyncedDoc, WorkspaceEdit, indexing_timeout, to_lsp_col,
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

fn requested_kind(kind: &str) -> bool {
    ["quickfix", "source.addMissingImports"].iter().any(|base| {
        kind == *base
            || kind
                .strip_prefix(base)
                .is_some_and(|suffix| suffix.starts_with('.'))
    })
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
    let mut refusal = None;
    for item in items {
        let Some(kind) = item["kind"].as_str() else {
            refusal = Some(rejected("refused action without kind"));
            continue;
        };
        if !requested_kind(kind) {
            continue;
        }
        match parse_text_action(item, allowed_roots) {
            Ok(action) => actions.push(action),
            Err(err) => refusal = Some(err),
        }
        if actions.len() > MAX_ACTIONS {
            return Err(rejected("too many code actions; narrow the target"));
        }
    }
    if actions.is_empty()
        && let Some(err) = refusal
    {
        return Err(err);
    }
    Ok(actions)
}

fn parse_text_action(
    item: &Value,
    allowed_roots: &[PathBuf],
) -> Result<(String, WorkspaceEdit), LspError> {
    let title = item["title"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| rejected("missing title"))?;
    let edit = &item["edit"];
    let only_text = match (
        edit.get("changes").filter(|value| !value.is_null()),
        edit.get("documentChanges").filter(|value| !value.is_null()),
    ) {
        (Some(Value::Object(_)), None) => true,
        (None, Some(Value::Array(changes))) => changes.iter().all(|change| {
            let version = &change["textDocument"]["version"];
            change.get("kind").is_none() && (version.is_null() || version.is_i64())
        }),
        _ => false,
    };
    if !item["command"].is_null()
        || !item["disabled"].is_null()
        || !only_text
        || !edit["changeAnnotations"].is_null()
    {
        return Err(rejected(
            "refused command, disabled, unresolved, annotated or non-text action",
        ));
    }
    let parsed = WorkspaceEdit::parse(edit, allowed_roots)?;
    let paths = parsed.existing_inputs();
    if !parsed.is_text_only() || paths.is_empty() {
        return Err(rejected("refused action without an existing text target"));
    }
    let mut seen = HashSet::new();
    if paths.iter().any(|path| !seen.insert(*path)) {
        return Err(rejected(
            "duplicate document; chained edits are not allowed",
        ));
    }
    Ok((title.to_owned(), parsed))
}

fn text_fix_target_path(op: &LspWorkspaceFileOp) -> Option<&Path> {
    match op {
        LspWorkspaceFileOp::Modify { path, .. } => Some(path.as_path()),
        // Existing 0-byte files cannot emit a unified diff, so workspace_edit_to_plan
        // lowers pure TextEdits to a CAS-guarded overwrite Create with expected_rev.
        LspWorkspaceFileOp::Create {
            path,
            overwrite: true,
            expected_rev: Some(expected_rev),
            ..
        } if !expected_rev.is_empty() => Some(path.as_path()),
        LspWorkspaceFileOp::Create { .. }
        | LspWorkspaceFileOp::Rename { .. }
        | LspWorkspaceFileOp::Delete { .. } => None,
    }
}

fn validate_text_fix_ops(ops: &[LspWorkspaceFileOp], source: &Path) -> Result<(), LspError> {
    let mut includes_source = false;
    for op in ops {
        let Some(path) = text_fix_target_path(op) else {
            return Err(rejected(
                "only text fixes including the source document are allowed",
            ));
        };
        if path == source {
            includes_source = true;
        }
    }
    if !includes_source {
        return Err(rejected(
            "only text fixes including the source document are allowed",
        ));
    }
    Ok(())
}

impl LspClient {
    async fn request_text_actions(
        &self,
        synced: &SyncedDoc,
        params: Value,
        allowed_roots: &[PathBuf],
        deadline: Instant,
        timeout: Duration,
    ) -> Result<Vec<(String, WorkspaceEdit)>, LspError> {
        let mut result = self
            .request_for_document(synced, METHOD, params, deadline, timeout)
            .await?;
        if self.caps.supports_code_action_resolve
            && let Some(items) = result.as_array_mut()
        {
            let mut requests = 0;
            for action in items {
                if !action["edit"].is_null()
                    || !action["command"].is_null()
                    || !action["disabled"].is_null()
                    || !action["kind"].as_str().is_some_and(requested_kind)
                    || action["title"]
                        .as_str()
                        .is_none_or(|title| title.trim().is_empty())
                {
                    continue;
                }
                requests += 1;
                if requests > MAX_ACTIONS {
                    return Err(rejected(
                        "too many unresolved code actions; narrow the target",
                    ));
                }
                let resolved = match self
                    .request_for_document(
                        synced,
                        "codeAction/resolve",
                        action.clone(),
                        deadline,
                        timeout,
                    )
                    .await
                {
                    Ok(item) => item,
                    Err(LspError::Rpc { .. }) => continue,
                    Err(error) => return Err(error),
                };
                // Only the edit was advertised as resolvable. Reapply the same
                // command, resource, root and CAS checks to the full response.
                if resolved["title"] == action["title"] && resolved["kind"] == action["kind"] {
                    *action = resolved;
                }
            }
        }
        parse_actions(&result, allowed_roots)
    }

    async fn action_diagnostics(
        &self,
        synced: &SyncedDoc,
        deadline: Instant,
    ) -> Result<Vec<Value>, LspError> {
        let timeout = Duration::from_millis(1500);
        let deadline = deadline.min(Instant::now() + timeout);
        if self.caps.supports_pull_diagnostics {
            match self
                .request_for_document(
                    synced,
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": synced.uri } }),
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
        self.check_current(synced, METHOD)?;
        let wait = PublishedDiagWait {
            uri: &synced.uri,
            version: synced.version,
            before_seq: synced
                .before_seq
                .max(self.workspace_change.lock().diagnostics_floor),
            deadline,
            timeout,
        };
        match wait_for_published_diagnostics(&self.transport, &self.detected.server_name, wait)
            .await
        {
            Ok(published)
                if published
                    .version
                    .is_none_or(|actual| actual == synced.version) =>
            {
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
        let mut synced = self.sync_for_query(&source, true).await?;
        if synced.rev != cursor_rev {
            return Err(rejected(
                "source changed after resolving position; preview again",
            ));
        }
        self.resync_other_open_docs_fresh(&source).await;
        self.refresh_clangd_diagnostics(&mut synced).await?;
        drop(_guard);
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout(METHOD, timeout));
        }
        let character = to_lsp_col(
            &synced.raw_content,
            line,
            byte_col,
            self.caps.position_encoding,
        );
        let position = json!({ "line": line, "character": character });
        let mut diagnostics = self.action_diagnostics(&synced, deadline).await?;
        diagnostics.retain(|diagnostic| {
            let range = &diagnostic["range"];
            parse_pos(range.get("start")).is_some_and(|start| start <= (line, character))
                && parse_pos(range.get("end")).is_some_and(|end| end >= (line, character))
        });
        let params = json!({
            "textDocument": {"uri":synced.uri}, "range": {"start":position, "end":position},
            "context":{"diagnostics":diagnostics,"only":["quickfix","source.addMissingImports"]}
        });
        let mut revisions = HashMap::from([(
            source.clone(),
            DocumentRevision {
                version: synced.version,
                raw_rev: synced.rev.clone(),
            },
        )]);
        let mut actions = self
            .request_text_actions(&synced, params.clone(), allowed_roots, deadline, timeout)
            .await?;
        let mut refusal = None;
        for (_, edit) in &actions {
            let inputs = edit.existing_inputs();
            if !inputs.contains(&&source) {
                continue;
            }
            for input in inputs {
                if revisions.contains_key(input) {
                    continue;
                }
                if revisions.len() >= MAX_DOCUMENTS {
                    refusal = Some(rejected("too many target documents"));
                    break;
                }
                let _guard = self.doc_sync_lock.lock().await;
                let (_, version, text, _) = match self.sync_document_fresh(input).await {
                    Ok(doc) => doc,
                    Err(err) => {
                        refusal = Some(err);
                        break;
                    }
                };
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
            actions = self
                .request_text_actions(&synced, params, allowed_roots, deadline, timeout)
                .await?;
        }
        self.check_source(&synced, METHOD).await?;
        let mut plans = Vec::new();
        for (title, edit) in actions {
            let plan = workspace_edit_to_plan(
                edit,
                self.caps.position_encoding,
                allowed_roots,
                &revisions,
                &self.detected.server_name,
                self.detected.language,
            )
            .map_err(|err| {
                err.into_lsp(|path| {
                    rejected(&format!(
                        "{} changed or has no matching document version; preview again",
                        path.display()
                    ))
                })
            })
            .and_then(|plan| {
                if !plan.ops.is_empty() {
                    validate_text_fix_ops(&plan.ops, &source)?;
                }
                Ok(plan)
            });
            match plan {
                Ok(plan) if plan.ops.is_empty() => {}
                Ok(plan) => plans.push(LspCodeAction { title, plan }),
                Err(err) => refusal = Some(err),
            }
        }
        if plans.is_empty()
            && let Some(err) = refusal
        {
            return Err(err);
        }
        Ok(plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_unrequested_refactors_before_examining_commands() {
        let actions = json!([
            {"kind":"refactor.extract", "command":{"command":"unrequested"}},
            {"kind":"source.organizeImports", "disabled":{"reason":"irrelevant"}}
        ]);
        assert!(parse_actions(&actions, &[]).unwrap().is_empty());
    }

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

    #[test]
    fn parse_actions_accepts_explicit_null_edit_sibling_and_rejects_resource_ops() {
        use agyrs_core::paths::path_to_file_uri;

        let dir =
            std::env::temp_dir().join(format!("agyrs-code-actions-null-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("app.ts");
        std::fs::write(&file, "export const x = 1;\n").unwrap();

        let canon_root = canonicalize_best_effort(&dir);
        let canon_file = canonicalize_best_effort(&file);
        let uri = path_to_file_uri(&canon_file).unwrap();
        let uri_key = uri.as_str();
        let roots = std::slice::from_ref(&canon_root);
        let text_edit = json!({
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
            "newText": "// ok\n"
        });

        let via_changes = parse_actions(
            &json!([{
                "title": "Fix via changes",
                "kind": "quickfix",
                "edit": {
                    "changes": { uri_key: [text_edit] },
                    "documentChanges": null
                }
            }]),
            roots,
        )
        .unwrap();
        assert_eq!(via_changes.len(), 1);
        assert!(via_changes[0].1.is_text_only());

        let via_doc_changes = parse_actions(
            &json!([{
                "title": "Fix via documentChanges",
                "kind": "source.addMissingImports",
                "edit": {
                    "changes": null,
                    "documentChanges": [{
                        "textDocument": { "uri": uri_key, "version": 1 },
                        "edits": [text_edit]
                    }]
                }
            }]),
            roots,
        )
        .unwrap();
        assert_eq!(via_doc_changes.len(), 1);
        assert!(via_doc_changes[0].1.is_text_only());

        for bad_edit in [
            json!({"changes": null, "documentChanges": null}),
            json!({"changes": null, "documentChanges": [{"kind": "create", "uri": uri_key}]}),
            json!({"changes": null, "documentChanges": [{"kind": "delete", "uri": uri_key}]}),
            json!({"changes": null, "documentChanges": [{"kind": "rename", "oldUri": uri_key, "newUri": uri_key}]}),
        ] {
            let item = json!({
                "title": "Bad",
                "kind": "quickfix",
                "edit": bad_edit
            });
            assert!(parse_actions(&json!([item]), roots).is_err(), "{item}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_text_fix_ops_allows_cas_empty_file_overwrite_and_rejects_resource_ops() {
        use crate::position::PositionEncoding;
        use crate::types::LspLanguage;
        use agyrs_core::paths::path_to_file_uri;

        let dir =
            std::env::temp_dir().join(format!("agyrs-code-actions-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty_file = dir.join("empty.ts");
        let other_file = dir.join("other.ts");
        std::fs::write(&empty_file, "").unwrap();
        std::fs::write(&other_file, "export const y = 2;\n").unwrap();

        let canon_root = canonicalize_best_effort(&dir);
        let source = canonicalize_best_effort(&empty_file);
        let other = canonicalize_best_effort(&other_file);
        let source_uri = path_to_file_uri(&source).unwrap();
        let empty_rev = content_rev("");

        let actions = parse_actions(
            &json!([{
                "title": "Add import to empty file",
                "kind": "source.addMissingImports",
                "edit": {
                    "changes": {
                        source_uri: [{
                            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                            "newText": "import { y } from './other';\n"
                        }]
                    }
                }
            }]),
            std::slice::from_ref(&canon_root),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        let (_, edit) = actions.into_iter().next().unwrap();
        let revisions = HashMap::from([(
            source.clone(),
            DocumentRevision {
                version: 1,
                raw_rev: empty_rev.clone(),
            },
        )]);
        let plan = workspace_edit_to_plan(
            edit,
            PositionEncoding::Utf16,
            std::slice::from_ref(&canon_root),
            &revisions,
            "mock",
            LspLanguage::TypeScript,
        )
        .unwrap();
        assert!(matches!(
            &plan.ops[..],
            [LspWorkspaceFileOp::Create {
                path,
                content,
                overwrite: true,
                expected_rev: Some(rev),
            }] if path == &source && content == "import { y } from './other';\n" && rev == &empty_rev
        ));
        assert!(validate_text_fix_ops(&plan.ops, &source).is_ok());

        let mixed = vec![
            LspWorkspaceFileOp::Modify {
                path: other.clone(),
                expected_rev: content_rev("export const y = 2;\n"),
                patch: "--- a/other.ts\n+++ b/other.ts\n".into(),
                edit_count: 1,
            },
            LspWorkspaceFileOp::Create {
                path: source.clone(),
                content: "import { y } from './other';\n".into(),
                overwrite: true,
                expected_rev: Some(empty_rev.clone()),
            },
        ];
        assert!(validate_text_fix_ops(&mixed, &source).is_ok());

        for bad_ops in [
            vec![LspWorkspaceFileOp::Create {
                path: source.clone(),
                content: "x".into(),
                overwrite: false,
                expected_rev: None,
            }],
            vec![LspWorkspaceFileOp::Create {
                path: source.clone(),
                content: "x".into(),
                overwrite: true,
                expected_rev: None,
            }],
            vec![LspWorkspaceFileOp::Create {
                path: source.clone(),
                content: "x".into(),
                overwrite: false,
                expected_rev: Some(empty_rev.clone()),
            }],
            vec![LspWorkspaceFileOp::Create {
                path: source.clone(),
                content: "x".into(),
                overwrite: true,
                expected_rev: Some(String::new()),
            }],
            vec![LspWorkspaceFileOp::Create {
                path: other.clone(),
                content: "x".into(),
                overwrite: true,
                expected_rev: Some(empty_rev.clone()),
            }],
            vec![LspWorkspaceFileOp::Delete {
                path: source.clone(),
                expected_rev: Some(empty_rev.clone()),
            }],
            vec![LspWorkspaceFileOp::Rename {
                path: source.clone(),
                rename_to: other,
                overwrite: false,
                expected_rev: Some(empty_rev),
                patch: None,
            }],
        ] {
            assert!(
                validate_text_fix_ops(&bad_ops, &source).is_err(),
                "{bad_ops:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
