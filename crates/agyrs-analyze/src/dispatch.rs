//! Unified `analyze` action router and large-result spill wrapper.

use crate::output::{PARTIAL_PREFIX, STATIC_PREFIX, spill_preview};
use agyrs_core::args::{parse_strict_optional_bool, parse_strict_optional_usize};
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::continuation::{self, Coverage, omit_for_budget};
use agyrs_core::spill::exceeds_wire_budget;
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
    PatchImpact: "patch_impact" => crate::diff_impact::patch::run,
    DepGraph: "dep_graph" => crate::run_dep_graph,
    AffectedTests: "affected_tests" => crate::run_affected_tests_json,
    SymbolRefs: "symbol_refs" => crate::run_symbol_refs,
    RepoMap: "repo_map" => crate::run_repo_map,
    PackContext: "pack_context" => crate::pack::run_analyze_pack,
    TaskContext: "task_context" => crate::task_context::run,
}

fn parse_action_and_strip(args: Value) -> Result<(AnalyzeAction, Map<String, Value>), ToolOutput> {
    let allowed = crate::arguments::action_names()
        .collect::<Vec<_>>()
        .join(", ");
    let Value::Object(mut map) = args else {
        return Err(ToolOutput::err(format!(
            "Error: 'analyze' arguments must be a JSON object with 'action' ({allowed})."
        )));
    };
    let action = match map.remove("action") {
        None | Some(Value::Null) => {
            return Err(ToolOutput::err(format!(
                "Error: missing required 'action' string (allowed: [{allowed}])."
            )));
        }
        Some(Value::String(raw)) => {
            crate::arguments::validate(&raw, &map)?;
            AnalyzeAction::parse(&raw).ok_or_else(|| {
                ToolOutput::err(format!(
                    "Error: unsupported static 'action' {raw:?} (allowed: [{}]).",
                    STATIC_ANALYZE_ACTIONS.join(", ")
                ))
            })?
        }
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: 'action' must be a string (allowed: [{allowed}]; got {other})."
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

    // Pack owns its wire limits. Patch previews must stay in memory even on overflow.
    if matches!(
        action,
        AnalyzeAction::PackContext | AnalyzeAction::PatchImpact
    ) {
        return action
            .run(Value::Object(forwarded_map), cwd, cfg, analyzer)
            .await;
    }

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
    if bounded && output.text.chars().count() + STATIC_PREFIX.len() > max_chars {
        omit_for_budget(&mut metadata);
    }
    let prefix = if metadata["complete"] == true {
        STATIC_PREFIX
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
        && let Some(preview) = spill_preview(
            &output.text,
            &mut metadata,
            cwd,
            max_chars,
            wire_limit,
            continuation::preview,
        )
    {
        output.text = preview;
    } else if wire_overflow
        || output.text.len() > cfg.inline_max_bytes
        || output.text.chars().count() > max_chars
    {
        if metadata["complete"] == true {
            output.text.insert_str(STATIC_PREFIX.len(), "[partial] ");
        }
        omit_for_budget(&mut metadata);
        output.text = enforce_char_and_byte_budget(&output.text, max_chars, cfg.inline_max_bytes);
    }
    output.structured_content = Some(metadata);
    output
}
