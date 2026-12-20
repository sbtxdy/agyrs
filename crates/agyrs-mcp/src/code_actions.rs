use crate::edit_services::EditServices;
use crate::lsp_rename::{collect_plan_changed_paths, ops_to_edit_inputs};
use crate::lsp_tools::{
    LspTargetPos, await_with_cancel, build_allowed_roots, check_inline_chars, deserialize_lsp_args,
    deserialize_trimmed_opt_string, inline_char_bounds, resolve_lsp_target, within_lsp_budget,
};
use crate::protocol::ToolCallOverrides;
use agyrs_core::budget::{clamp_tool_output_to_wire_bytes, truncate_with_char_notice};
use agyrs_core::rev::{content_rev, sha256_hex};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{ApplyEditsRequest, without_edits};
use agyrs_lsp::{LspCodeAction, LspManager, LspWorkspaceFileOp};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub fn build_code_actions_definition(inline_max_bytes: usize) -> Value {
    let (min_chars, max_chars) = inline_char_bounds(inline_max_bytes);
    json!({
        "name":"code_actions",
        "title":"LSP quick fixes and auto-imports",
        "description": format!("Preview text-only fixes via lazy LSP. Repeat with action_id for strict CAS apply ({inline_max_bytes}B max). No commands."),
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false},
        "inputSchema":{
            "type":"object","additionalProperties":false,"required":["path"],
            "properties":{
                "cwd":{"type":"string","description":"Workspace root."},
                "path":{"type":"string","description":"Source file."},
                "line":{"type":"integer","minimum":1,"description":"1-based line."},
                "character":{"type":"integer","minimum":0,"description":"0-based UTF-16 column."},
                "symbol":{"type":"string","description":"Symbol if line omitted."},
                "action_id":{"type":"string","description":"Full digest or unique 8+ hex prefix at the same position.","minLength":8,"maxLength":64},
                "dry_run":{"type":"boolean","description":"Never write, even with action_id."},
                "max_chars":{"type":"integer","minimum":min_chars,"maximum":max_chars,"description":"Preview text limit."},
                "session_id":{"type":"string","description":"Checkpoint session ID."}
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeActionsArgs {
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    path: String,
    line: Option<usize>,
    character: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    symbol: Option<String>,
    #[serde(default, deserialize_with = "deserialize_action_id")]
    action_id: Option<String>,
    #[serde(default)]
    dry_run: bool,
    max_chars: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    session_id: Option<String>,
}

fn deserialize_action_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let Some(id) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if !(8..=64).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(serde::de::Error::custom(
            "action_id must contain 8 to 64 hex digits from a preview",
        ));
    }
    Ok(Some(id.to_ascii_lowercase()))
}

impl CodeActionsArgs {
    fn preview_max_chars(&self, inline_max_bytes: usize) -> usize {
        self.max_chars
            .unwrap_or_else(|| inline_char_bounds(inline_max_bytes).1)
    }
}

fn fingerprint(
    action: &LspCodeAction,
    file: &Path,
    pos: (u32, u32),
    rev: &str,
) -> Result<String, ToolOutput> {
    let payload = serde_json::to_vec(&(file, pos, rev, &action.title, &action.plan))
        .map_err(|err| ToolOutput::err(format!("Error serializing code action: {err}")))?;
    Ok(sha256_hex(&payload))
}

fn preview(actions: &[(String, LspCodeAction)], max_chars: usize, max_bytes: usize) -> ToolOutput {
    let mut output = without_edits(
        ToolOutput::ok(format!(
            "[semantic] [effects: none] {} text fix(es). Repeat at the same position with action_id to apply.",
            actions.len()
        )),
        false,
    );
    let mut shown = Vec::new();
    for (action_id, action) in actions {
        let title = action
            .title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut section = format!("\n{title} ({} file(s))\n", action.plan.file_count);
        for op in &action.plan.ops {
            match op {
                LspWorkspaceFileOp::Modify {
                    path,
                    expected_rev,
                    patch,
                    ..
                } => {
                    let _ = writeln!(section, "{} [rev:{expected_rev}]\n{patch}", path.display());
                }
                LspWorkspaceFileOp::Create {
                    path,
                    content,
                    overwrite: true,
                    expected_rev: Some(expected_rev),
                } => {
                    let _ = writeln!(section, "{} [rev:{expected_rev}]", path.display());
                    for line in content.lines() {
                        let _ = writeln!(section, "+{line}");
                    }
                    if !content.is_empty() && !content.ends_with('\n') {
                        let _ = writeln!(section, "\\ No newline at end of file");
                    }
                }
                LspWorkspaceFileOp::Create { .. }
                | LspWorkspaceFileOp::Rename { .. }
                | LspWorkspaceFileOp::Delete { .. } => {}
            }
        }
        let _ = write!(section, "action_id: {action_id}");
        if section.len() > max_bytes || section.chars().count() > max_chars {
            continue;
        }
        let mut candidate = output.clone();
        candidate.text.push_str(&section);
        shown
            .push(json!({"action_id":action_id,"title":title,"file_count":action.plan.file_count}));
        candidate.structured_content.get_or_insert_default()["actions"] = json!(shown);
        if candidate.text.chars().count() + 64 > max_chars
            || clamp_tool_output_to_wire_bytes(candidate.clone(), max_bytes.saturating_sub(64)).text
                != candidate.text
        {
            shown.pop();
            continue;
        }
        output = candidate;
    }
    if shown.len() < actions.len() {
        output
            .text
            .push_str("\n[partial] Some fixes exceed preview budget; raise the limit.");
    }
    output.text = truncate_with_char_notice(&output.text, max_chars);
    output.structured_content.get_or_insert_default()["actions"] = json!(shown);
    clamp_tool_output_to_wire_bytes(output, max_bytes)
}

struct ActionContext<'a> {
    cwd: &'a Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    call: ToolCallOverrides,
    notify_external: bool,
}

impl ActionContext<'_> {
    async fn run(self, args: Value) -> Result<ToolOutput, ToolOutput> {
        let parsed: CodeActionsArgs = deserialize_lsp_args(args, "code_actions")?;
        check_inline_chars(parsed.max_chars, self.cfg.inline_max_bytes).map_err(ToolOutput::err)?;
        if parsed.character.is_some() && parsed.line.is_none() {
            return Err(ToolOutput::err("Error: 'character' requires 'line'."));
        }
        let roots = build_allowed_roots(self.cwd, &self.call.client_workspace_roots);
        let target = resolve_lsp_target(
            &parsed.path,
            self.cwd,
            &roots,
            LspTargetPos {
                line: parsed.line,
                character: parsed.character,
                symbol: parsed.symbol.as_deref(),
            },
            self.analyzer.as_ref(),
        )
        .map_err(ToolOutput::err)?;
        let source_rev = content_rev(&target.source_text);
        let total = Duration::from_secs(
            self.cfg
                .call_timeout_secs
                .clamp(1, agyrs_core::limits::MCP_CALL_BUDGET_SEC),
        );
        let query = LspManager::global().code_actions(
            &target.abs_path,
            (target.pos0, &source_rev),
            &roots,
            target.boundary_root,
            Some(total.min(Duration::from_secs(120))),
        );
        let candidates = await_with_cancel(
            within_lsp_budget("code_actions", total, query),
            self.call.cancel.as_ref(),
            "Cancelled while waiting for LSP code actions.",
        )
        .await?
        .map_err(|err| ToolOutput::err(format!("Error: LSP code actions failed: {err}")))?;
        let mut actions = Vec::with_capacity(candidates.len());
        for action in candidates {
            let id = fingerprint(&action, &target.abs_path, target.pos0, &source_rev)?;
            actions.push((id, action));
        }
        self.select(parsed, actions).await
    }

    async fn select(
        self,
        parsed: CodeActionsArgs,
        actions: Vec<(String, LspCodeAction)>,
    ) -> Result<ToolOutput, ToolOutput> {
        let max_bytes = self.cfg.inline_max_bytes;
        let max_chars = parsed.preview_max_chars(max_bytes);
        let Some(action_id) = parsed.action_id else {
            return Ok(preview(&actions, max_chars, max_bytes));
        };
        let mut matches = actions
            .into_iter()
            .filter(|(id, _)| id.starts_with(&action_id));
        let Some(selected) = matches.next() else {
            return Err(ToolOutput::err(
                "Error: stale or unavailable action_id; preview again.",
            ));
        };
        // Servers can return the same title and edit twice. Only distinct digests compete.
        if matches.any(|(id, _)| id != selected.0) {
            return Err(ToolOutput::err(
                "Error: ambiguous action_id prefix. Use a longer prefix or the full digest.",
            ));
        }
        if parsed.dry_run {
            return Ok(preview(&[selected], max_chars, max_bytes));
        }
        let (_, action) = selected;
        let paths = collect_plan_changed_paths(&action.plan.ops);
        for path in &paths {
            agyrs_edits::check_read_only_path(self.cwd, path, self.edits.read_only_dirs())
                .map_err(ToolOutput::err)?;
        }
        let request = ApplyEditsRequest {
            edits: ops_to_edit_inputs(self.cwd, action.plan.ops),
            strict_rev: true,
            session_id: parsed.session_id,
            ..Default::default()
        };
        let (result, mutation) = self
            .edits
            .apply_request_with_cancel_and_mutation(
                request,
                self.cwd,
                self.cfg,
                self.analyzer,
                &self.call,
            )
            .await;
        let mut mutation_paths = mutation.changed_paths.clone();
        mutation_paths.extend(mutation.possible_dirty_paths.iter().cloned());
        for (from, to) in &mutation.renamed_paths {
            mutation_paths.push(from.clone());
            mutation_paths.push(to.clone());
        }
        mutation_paths.sort();
        mutation_paths.dedup();
        if !mutation_paths.is_empty() {
            crate::lsp_rename::notify_after_mutation(&mutation, self.cwd, self.call.clone()).await;
            if self.notify_external {
                crate::lsp_rename::notify_external_mutation(&mutation, self.cwd, &mutation_paths)
                    .await;
            }
        }
        Ok(result)
    }
}

pub async fn run_code_actions_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    call: ToolCallOverrides,
) -> ToolOutput {
    run_code_actions(args, cwd, cfg, analyzer, edits, call, false).await
}

pub(crate) async fn run_code_actions(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    call: ToolCallOverrides,
    notify_external: bool,
) -> ToolOutput {
    let context = ActionContext {
        cwd,
        cfg,
        analyzer,
        edits,
        call,
        notify_external,
    };
    context
        .run(args)
        .await
        .unwrap_or_else(|err| without_edits(err, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_lsp::{LspLanguage, LspRenamePlan};
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::fs;

    fn action(path: &Path) -> LspCodeAction {
        LspCodeAction {
            title: "Import greetUser".into(),
            plan: LspRenamePlan {
                server_name: "mock".into(),
                language: LspLanguage::TypeScript,
                ops: vec![LspWorkspaceFileOp::Modify {
                    path: path.to_path_buf(),
                    expected_rev: content_rev("greetUser();\n"),
                    patch: "--- a/app.ts\n+++ b/app.ts\n@@ -1 +1,2 @@\n+import { greetUser } from './lib';\n greetUser();\n".into(),
                    edit_count: 1,
                }],
                total_edits: 1,
                file_count: 1,
            },
        }
    }

    #[test]
    fn omitted_preview_limit_uses_the_active_schema_maximum() {
        let args: CodeActionsArgs = serde_json::from_value(json!({"path":"app.ts"})).unwrap();
        for bytes in [4096, 16_384, 1_048_576] {
            let schema = build_code_actions_definition(bytes);
            assert_eq!(
                schema["inputSchema"]["properties"]["max_chars"]["maximum"],
                args.preview_max_chars(bytes)
            );
        }
    }

    #[test]
    fn preview_id_is_bound_to_cursor_snapshot_and_exact_patch() {
        let path = Path::new("app.ts");
        let mut fix = action(path);
        let id = fingerprint(&fix, path, (0, 0), "before").unwrap();
        assert_ne!(id, fingerprint(&fix, path, (0, 1), "before").unwrap());
        assert_ne!(id, fingerprint(&fix, path, (0, 0), "changed").unwrap());
        if let LspWorkspaceFileOp::Modify { patch, .. } = &mut fix.plan.ops[0] {
            patch.push_str("+unexpected\n");
        }
        assert_ne!(id, fingerprint(&fix, path, (0, 0), "before").unwrap());
        let clipped = preview(&[(id, fix)], 64, 9800);
        assert!(clipped.text.chars().count() <= 64);
        assert_eq!(clipped.structured_content.unwrap()["actions"], json!([]));
    }

    #[tokio::test]
    async fn selected_fix_honors_dry_run_and_strict_cas_with_post_write_revision() {
        let root = std::env::temp_dir().join(format!("agyrs-action-cas-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("app.ts");
        let original = b"\xef\xbb\xbfgreetUser();\r\n";
        let changed = "import { greetUser } from './lib';\ngreetUser();\n";
        fs::write(&source, original).unwrap();
        let context = || ActionContext {
            cwd: &root,
            cfg: ToolRuntimeConfig::default(),
            analyzer: Arc::new(TreeSitterAstAnalyzer),
            edits: EditServices::default().with_command_execution(false),
            call: ToolCallOverrides::default(),
            notify_external: false,
        };
        let actions = || {
            vec![(
                fingerprint(&action(&source), &source, (0, 0), "before").unwrap(),
                action(&source),
            )]
        };
        let args = |id: Option<&str>, dry_run: bool| {
            serde_json::from_value(json!({
                "path":"app.ts", "line":1, "action_id":id, "dry_run":dry_run
            }))
            .unwrap()
        };
        let blocked = root.join(".git/config");
        let blocked_id = fingerprint(&action(&blocked), &source, (0, 0), "before").unwrap();
        let mixed = || {
            let mut candidates = actions();
            candidates.push((blocked_id.clone(), action(&blocked)));
            candidates
        };
        let out = context().select(args(None, false), mixed()).await.unwrap();
        assert!(out.text.contains("+import { greetUser }"));
        let receipt = out.structured_content.unwrap();
        assert_eq!(receipt["write"], "none");
        assert_eq!(receipt["actions"].as_array().unwrap().len(), 2);
        let preview_only = context()
            .select(args(Some(&blocked_id), true), mixed())
            .await
            .unwrap();
        assert_eq!(preview_only.structured_content.unwrap()["write"], "none");
        let denied = context()
            .select(args(Some(&blocked_id), false), mixed())
            .await
            .unwrap_err();
        assert!(denied.text.contains(".git"), "{}", denied.text);
        assert!(!blocked.exists());
        let id = receipt["actions"][0]["action_id"].as_str().unwrap();
        let stale = context()
            .select(args(Some(&"0".repeat(64)), false), actions())
            .await
            .unwrap_err();
        assert!(stale.text.contains("stale"));
        let dry = context()
            .select(args(Some(id), true), actions())
            .await
            .unwrap();
        assert!(!dry.is_error, "{}", dry.text);
        assert_eq!(fs::read(&source).unwrap(), original);
        fs::write(&source, "greetUser();\nmanualChange();\n").unwrap();
        let mismatch = context()
            .select(args(Some(id), false), actions())
            .await
            .unwrap();
        assert!(
            mismatch.is_error && mismatch.text.contains("strict_rev"),
            "{}",
            mismatch.text
        );
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            "greetUser();\nmanualChange();\n"
        );
        fs::write(&source, original).unwrap();
        let applied = context()
            .select(args(Some(&id[..8]), false), mixed())
            .await
            .unwrap();
        assert!(!applied.is_error, "{}", applied.text);
        let receipt = applied.structured_content.unwrap();
        assert_eq!(receipt["write"], "applied");
        assert_eq!(receipt["revisions"]["app.ts"], content_rev(changed));
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            format!("\u{feff}{}", changed.replace('\n', "\r\n"))
        );
        fs::remove_file(&source).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn action_prefix_must_be_unique_and_obeys_session_read_only_dirs() {
        let root = std::env::temp_dir().join(format!("agyrs-action-prefix-{}", std::process::id()));
        let protected = root.join("protected");
        fs::create_dir_all(&protected).unwrap();
        let source = protected.join("app.ts");
        fs::write(&source, "greetUser();\n").unwrap();
        let context = || ActionContext {
            cwd: &root,
            cfg: ToolRuntimeConfig::default(),
            analyzer: Arc::new(TreeSitterAstAnalyzer),
            edits: EditServices::default().with_read_only_dirs(vec!["protected".into()]),
            call: ToolCallOverrides::default(),
            notify_external: false,
        };
        let args = |id: &str, dry_run: bool| {
            serde_json::from_value(json!({"path":"protected/app.ts", "line":1,
                "action_id":id, "dry_run":dry_run}))
        };
        for id in ["abcdef0", "abcdef0z", &"a".repeat(65)] {
            assert!(args(id, false).is_err());
        }
        let id = format!("abcdef01{}", "2".repeat(56));
        let actions = || vec![(id.clone(), action(&source))];
        let mut ambiguous = actions();
        ambiguous.push((format!("abcdef01{}", "3".repeat(56)), action(&source)));
        let err = context()
            .select(args("abcdef01", false).unwrap(), ambiguous)
            .await
            .unwrap_err();
        assert!(err.text.contains("ambiguous"), "{}", err.text);
        let dry = context()
            .select(args("ABCDEF01", true).unwrap(), actions())
            .await
            .unwrap();
        assert_eq!(
            dry.structured_content.unwrap()["actions"][0]["action_id"],
            id
        );
        let err = context()
            .select(args("abcdef01", false).unwrap(), actions())
            .await
            .unwrap_err();
        assert!(err.text.contains("read-only"), "{}", err.text);
        assert_eq!(fs::read_to_string(&source).unwrap(), "greetUser();\n");
        fs::remove_file(&source).unwrap();
        fs::remove_dir(&protected).unwrap();
        fs::remove_dir(&root).unwrap();
    }

    #[tokio::test]
    async fn invalid_action_args_never_execute_commands() {
        for args in [
            json!({"path":"app.ts", "line":1,"command":"echo"}),
            json!({"path":"app.ts", "line":1,"action_id":"bad"}),
            json!({"path":"app.ts", "line":1,"strict_rev":false}),
        ] {
            let result = run_code_actions_tool(
                args,
                &std::env::temp_dir(),
                ToolRuntimeConfig::default(),
                Arc::new(TreeSitterAstAnalyzer),
                EditServices::default(),
                ToolCallOverrides::default(),
            )
            .await;
            assert!(result.is_error);
            assert_eq!(result.structured_content.unwrap()["write"], "none");
        }
    }

    #[tokio::test]
    async fn empty_file_text_fix_previews_and_applies_under_strict_cas() {
        let root =
            std::env::temp_dir().join(format!("agyrs-action-empty-cas-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("empty.ts");
        fs::write(&source, "").unwrap();
        let changed = "import { greetUser } from './lib';\nexport const ready = greetUser();\n";
        let empty_rev = content_rev("");
        let make_action = || LspCodeAction {
            title: "Add missing import".into(),
            plan: LspRenamePlan {
                server_name: "mock".into(),
                language: LspLanguage::TypeScript,
                ops: vec![LspWorkspaceFileOp::Create {
                    path: source.clone(),
                    content: changed.into(),
                    overwrite: true,
                    expected_rev: Some(empty_rev.clone()),
                }],
                total_edits: 1,
                file_count: 1,
            },
        };
        let context = || ActionContext {
            cwd: &root,
            cfg: ToolRuntimeConfig::default(),
            analyzer: Arc::new(TreeSitterAstAnalyzer),
            edits: EditServices::default().with_command_execution(false),
            call: ToolCallOverrides::default(),
            notify_external: false,
        };
        let actions = || {
            let fix = make_action();
            vec![(fingerprint(&fix, &source, (0, 0), &empty_rev).unwrap(), fix)]
        };
        let args = |id: Option<&str>, dry_run: bool| {
            serde_json::from_value(json!({
                "path": "empty.ts",
                "line": 1,
                "action_id": id,
                "dry_run": dry_run
            }))
            .unwrap()
        };

        let out = context()
            .select(args(None, false), actions())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains(&format!("[rev:{empty_rev}]")),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("+import { greetUser } from './lib';"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("+export const ready = greetUser();"),
            "{}",
            out.text
        );
        let receipt = out.structured_content.unwrap();
        assert_eq!(receipt["write"], "none");
        let id = receipt["actions"][0]["action_id"].as_str().unwrap();
        assert_eq!(id.len(), 64);

        let dry = context()
            .select(args(Some(id), true), actions())
            .await
            .unwrap();
        assert!(!dry.is_error, "{}", dry.text);
        assert_eq!(fs::read(&source).unwrap(), b"");

        fs::write(&source, "export const external = true;\n").unwrap();
        let mismatch = context()
            .select(args(Some(id), false), actions())
            .await
            .unwrap();
        assert!(
            mismatch.is_error
                && mismatch.text.contains("expected_rev")
                && mismatch.text.contains("mismatch"),
            "{}",
            mismatch.text
        );
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            "export const external = true;\n"
        );

        fs::write(&source, "").unwrap();
        let applied = context()
            .select(args(Some(id), false), actions())
            .await
            .unwrap();
        assert!(!applied.is_error, "{}", applied.text);
        let receipt = applied.structured_content.unwrap();
        assert_eq!(receipt["write"], "applied");
        assert_eq!(receipt["revisions"]["empty.ts"], content_rev(changed));
        assert_eq!(fs::read_to_string(&source).unwrap(), changed);

        let _ = fs::remove_dir_all(&root);
    }
}
