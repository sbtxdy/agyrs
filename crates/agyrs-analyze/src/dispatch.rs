//! Unified `analyze` action router and large-result spill wrapper.

use agyrs_core::args::{parse_strict_optional_bool, parse_strict_optional_usize};
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::continuation::{self, Coverage};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::spill::{exceeds_wire_budget, pack_spilled_output, spill_large_output};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;

macro_rules! static_actions {
    ($($variant:ident: $name:literal => $handler:path),+ $(,)?) => {
        pub const STATIC_ANALYZE_ACTIONS: &[&str] = &[$($name),+];

        #[derive(Clone, Copy)]
        enum AnalyzeAction { $($variant),+ }

        impl AnalyzeAction {
            fn parse(raw: &str) -> Option<Self> {
                match raw {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }

            async fn run(self, args: Value, cwd: &Path, cfg: ToolRuntimeConfig, analyzer: Arc<dyn AstAnalyzer>) -> ToolOutput {
                match self {
                    $(Self::$variant => $handler(args, cwd, cfg, analyzer).await,)+
                }
            }
        }
    };
}

static_actions! {
    DiffImpact: "diff_impact" => crate::run_diff_impact,
    DepGraph: "dep_graph" => crate::run_dep_graph,
    AffectedTests: "affected_tests" => crate::run_affected_tests_json,
    SymbolRefs: "symbol_refs" => crate::run_symbol_refs,
    RepoMap: "repo_map" => crate::run_repo_map,
    PackContext: "pack_context" => crate::run_pack_context,
    TaskContext: "task_context" => crate::task_context::run,
}

fn omit_for_budget(metadata: &mut Value) {
    metadata["complete"] = Value::Bool(false);
    metadata["remaining"] = Value::Null;
    metadata["results_omitted"] = Value::Bool(true);
    if let Some(reasons) = metadata["reasons"].as_array_mut()
        && !reasons.iter().any(|reason| reason == "output_budget")
    {
        reasons.push(Value::from("output_budget"));
    }
}

fn parse_action_and_strip(args: Value) -> Result<(AnalyzeAction, Map<String, Value>), ToolOutput> {
    let allowed = STATIC_ANALYZE_ACTIONS.join(", ");
    let Value::Object(mut map) = args else {
        return Err(ToolOutput::err(format!(
            "Error: 'analyze' arguments must be a JSON object with 'action' ({allowed})."
        )));
    };
    let action = match map.remove("action") {
        None | Some(Value::Null) => {
            return Err(ToolOutput::err(format!(
                "Error: missing required 'action' string (allowed: {allowed})."
            )));
        }
        Some(Value::String(raw)) => AnalyzeAction::parse(&raw).ok_or_else(|| {
            ToolOutput::err(format!(
                "Error: unsupported 'action' {raw:?} (allowed: {allowed})."
            ))
        })?,
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: 'action' must be a string (allowed: {allowed}; got {other})."
            )));
        }
    };
    Ok((action, map))
}

pub(crate) async fn execute_analyze(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let (action, mut forwarded_map) = match parse_action_and_strip(args) {
        Ok(pair) => pair,
        Err(err) => return err,
    };

    const PARTIAL_PREFIX: &str = "[static] [partial] ";
    let includes_checks = matches!(action, AnalyzeAction::AffectedTests)
        || (matches!(action, AnalyzeAction::DiffImpact)
            && matches!(
                parse_strict_optional_bool(forwarded_map.get("with_tests"), "with_tests"),
                Ok(Some(true))
            ));
    let requested = forwarded_map.get("max_chars");
    let user_max_chars = if includes_checks {
        parse_strict_optional_usize(requested, "max_chars")
            .ok()
            .flatten()
    } else {
        requested
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
    };

    // Collect once at the largest usable budget. Never widen an explicitly
    // smaller request or overwrite a malformed argument before validation.
    let mut collect_cfg = cfg;
    let mut collect_limit = None;
    if cfg.spill_enabled
        && cfg.spill_max_chars > cfg.inline_max_bytes
        && (forwarded_map.get("max_chars").is_none_or(Value::is_null)
            || user_max_chars.is_some_and(|limit| limit >= cfg.inline_max_bytes))
    {
        collect_cfg.inline_max_bytes = cfg.spill_max_chars;
        collect_limit = Some(cfg.spill_max_chars);
    }
    if includes_checks {
        // Pack complete commands and the omission count inside the final envelope.
        // Coverage (and thus the actual prefix) is known only after rendering.
        collect_cfg.inline_max_bytes = collect_cfg
            .inline_max_bytes
            .saturating_sub(PARTIAL_PREFIX.len());
        collect_limit = collect_limit
            .or(user_max_chars)
            .map(|n| n.saturating_sub(PARTIAL_PREFIX.len()));
    }
    if let Some(limit) = collect_limit {
        forwarded_map.insert("max_chars".to_string(), Value::from(limit));
    }
    let mut output = action
        .run(Value::Object(forwarded_map), cwd, collect_cfg, analyzer)
        .await;
    if output.is_error {
        return output;
    }
    let mut metadata = output
        .structured_content
        .take()
        .unwrap_or_else(|| Coverage::default().metadata());
    let max_chars = user_max_chars.unwrap_or(cfg.inline_max_bytes);
    // Individual CLI renderers have a minimum working budget. The public
    // analyze request may be smaller, including on a 1 KiB transport.
    let bounded = max_chars < cfg.inline_max_bytes;
    if bounded && output.text.chars().count() + "[static] ".len() > max_chars {
        omit_for_budget(&mut metadata);
    }
    let prefix = if metadata["complete"] == true {
        "[static] "
    } else {
        PARTIAL_PREFIX
    };
    output.text.insert_str(0, prefix);
    if bounded && output.text.chars().count() > max_chars {
        output.text = agyrs_core::budget::truncate_with_char_notice(&output.text, max_chars);
    }
    let wire_limit = cfg
        .inline_max_bytes
        .saturating_sub(continuation::overhead(&metadata));
    let wire_overflow = cfg.spill_enabled && exceeds_wire_budget(&output.text, wire_limit);
    if wire_overflow
        && let Some(spilled) =
            spill_large_output("analyze", &canonicalize_best_effort(cwd), &output.text)
    {
        let mut page = spilled.paged_output(&output.text, wire_limit, |limit| {
            pack_spilled_output(max_chars, limit, &spilled, |chars, bytes| {
                continuation::preview(&output.text, chars, bytes)
            })
        });
        if let Some(Value::Object(cursor)) = page.structured_content.take() {
            metadata
                .as_object_mut()
                .expect("continuation metadata")
                .extend(cursor);
        }
        page.structured_content = Some(metadata);
        return page;
    }
    if wire_overflow
        || output.text.len() > cfg.inline_max_bytes
        || output.text.chars().count() > max_chars
    {
        if metadata["complete"] == true {
            output.text.insert_str("[static] ".len(), "[partial] ");
        }
        omit_for_budget(&mut metadata);
        output.text = enforce_char_and_byte_budget(&output.text, max_chars, cfg.inline_max_bytes);
    }
    output.structured_content = Some(metadata);
    output
}
