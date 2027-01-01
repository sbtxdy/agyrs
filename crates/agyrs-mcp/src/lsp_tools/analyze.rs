//! Read-only adapters for the LSP actions of the unified analyze tool.

use super::{check_inline_chars, run_lsp_status_tool_with_roots};
use agyrs_analyze::arguments;
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) fn validate_if_analyze(args: &Value, action: &str) -> Result<(), ToolOutput> {
    if args.get("action").and_then(Value::as_str) == Some(action)
        && let Some(map) = args.as_object()
    {
        arguments::validate(action, map)?;
    }
    Ok(())
}

pub(crate) async fn run_analyze_lsp_status(
    mut args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    let Some(map) = args.as_object_mut() else {
        return ToolOutput::err("Error: lsp_status expects a JSON object.");
    };
    if let Err(error) = arguments::validate("lsp_status", map) {
        return error;
    }
    let chars = match map.remove("max_chars") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => Some(n),
            None => return ToolOutput::err("Error: 'max_chars' must be an unsigned integer."),
        },
    };
    let chars = match check_inline_chars(chars, cfg.inline_max_bytes) {
        Ok(value) => value.unwrap_or(cfg.inline_max_bytes),
        Err(error) => return ToolOutput::err(error),
    };
    // The IPC-only tool also handles lifecycle commands and hook diagnostics.
    // Never forward an action supplied by the caller to that interface.
    map.remove("action");
    let mut output = run_lsp_status_tool_with_roots(
        args,
        cwd,
        cfg.inline_max_bytes,
        client_workspace_roots,
        None,
    )
    .await;
    output.text = enforce_char_and_byte_budget(&output.text, chars, cfg.inline_max_bytes);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn misplaced_lsp_fields_explain_their_owners() {
        for (action, field, owner) in [
            ("diagnostics", "query", "task_context"),
            ("semantic_refs", "severity", "diagnostics"),
        ] {
            let mut args = json!({"action": action, "toolSummary":"read"});
            args[field] = Value::Null;
            let error = if action == "diagnostics" {
                super::super::parse_diagnostics_args(
                    args,
                    ToolRuntimeConfig {
                        inline_max_bytes: 1024,
                        ..ToolRuntimeConfig::default()
                    },
                )
                .err()
            } else {
                super::super::parse_semantic_refs_args(args, 1024).err()
            }
            .unwrap();
            assert!(
                error.text.contains(owner) && error.text.contains("allowed: ["),
                "{}",
                error.text
            );
        }
    }

    #[tokio::test]
    async fn analyze_status_is_read_only_and_limits_the_snapshot() {
        let root = std::env::temp_dir();
        let cfg = ToolRuntimeConfig::default();
        let result = run_analyze_lsp_status(
            json!({"action":"lsp_status","max_chars":64,"toolSummary":"status"}),
            &root,
            cfg,
            &[],
        )
        .await;
        assert!(
            !result.is_error && result.text.starts_with("LSP proxy:"),
            "{}",
            result.text
        );
        assert!(result.text.chars().count() <= 64);
        assert!(result.structured_content.unwrap()["servers"].is_array());
        for field in [
            "hook_session",
            "hook_rev",
            "hook_before_rev",
            "lsp_action",
            "severity",
        ] {
            let mut args = json!({"action":"lsp_status"});
            args[field] = json!("restart");
            let result = run_analyze_lsp_status(args, &root, cfg, &[]).await;
            assert!(
                result.is_error && result.text.contains("allowed: ["),
                "{}",
                result.text
            );
        }
        for limit in [
            json!(0),
            json!(-1),
            json!("64"),
            json!(cfg.inline_max_bytes + 1),
        ] {
            let result = run_analyze_lsp_status(
                json!({"action":"lsp_status", "max_chars":limit}),
                &root,
                cfg,
                &[],
            )
            .await;
            assert!(
                result.is_error && result.text.contains("max_chars"),
                "{}",
                result.text
            );
        }
    }
}
