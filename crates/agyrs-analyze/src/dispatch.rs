//! Unified `analyze` action router and large-result spill wrapper.

use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::spill::{attach_spill_within_wire_budget, exceeds_wire_budget, spill_large_output};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum AnalyzeAction {
    DiffImpact,
    DepGraph,
    AffectedTests,
    SymbolRefs,
    RepoMap,
    PackContext,
}

impl AnalyzeAction {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "diff_impact" => Some(Self::DiffImpact),
            "dep_graph" => Some(Self::DepGraph),
            "affected_tests" => Some(Self::AffectedTests),
            "symbol_refs" => Some(Self::SymbolRefs),
            "repo_map" => Some(Self::RepoMap),
            "pack_context" => Some(Self::PackContext),
            _ => None,
        }
    }
}

const ALLOWED_ACTIONS: &str =
    "diff_impact, dep_graph, affected_tests, symbol_refs, repo_map, pack_context";

async fn dispatch_action(
    action: AnalyzeAction,
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let mut output = match action {
        AnalyzeAction::DiffImpact => crate::run_diff_impact(args, cwd, cfg, analyzer).await,
        AnalyzeAction::DepGraph => crate::run_dep_graph(args, cwd, cfg, analyzer).await,
        AnalyzeAction::AffectedTests => {
            crate::run_affected_tests_json(args, cwd, cfg, analyzer).await
        }
        AnalyzeAction::SymbolRefs => crate::run_symbol_refs(args, cwd, cfg, analyzer).await,
        AnalyzeAction::RepoMap => crate::run_repo_map(args, cwd, cfg, analyzer).await,
        AnalyzeAction::PackContext => crate::run_pack_context(args, cwd, cfg, analyzer).await,
    };
    if !output.is_error {
        let header = output.text.lines().next().unwrap_or_default();
        let partial = header.contains("capped at ")
            || header.contains("incomplete scan")
            || output.text.contains("more checks omitted")
            || output.text.contains("more check omitted")
            || output.text.contains("caller scan incomplete")
            || output.text.contains("[warning: git diff output truncated")
            || has_analyze_budget_truncation(&output.text, cfg.inline_max_bytes)
            || output.text.len() + "[static] ".len() > cfg.inline_max_bytes;
        output.text.insert_str(
            0,
            if partial {
                "[static] [partial] "
            } else {
                "[static] "
            },
        );
        if output.text.len() > cfg.inline_max_bytes {
            output.text =
                agyrs_core::budget::truncate_with_byte_notice(&output.text, cfg.inline_max_bytes);
        }
    }
    output
}

fn has_analyze_budget_truncation(text: &str, inline_max_bytes: usize) -> bool {
    const MARKERS: &[&str] = &[
        "... [truncated",
        "omitted by budget",
        "to fit budget",
        "skeleton (budget fallback",
        "omitted under tight budget",
        "more changed files omitted",
        "more impacted symbols omitted",
        "more symbols omitted",
        "more hits omitted",
        "more ranked files omitted",
        "more focus files omitted",
        "more cycles)",
        " more)",
        "more callers)",
        "more at d1",
        "mode: auto/adaptive",
        "mode: auto/names",
    ];
    if MARKERS.iter().any(|marker| text.contains(marker)) {
        return true;
    }
    let near_limit = text.len() >= inline_max_bytes.saturating_mul(80) / 100;
    near_limit && (text.contains("...") || text.contains("[truncated"))
}

fn parse_action_and_strip(args: Value) -> Result<(AnalyzeAction, Map<String, Value>), ToolOutput> {
    let Value::Object(mut map) = args else {
        return Err(ToolOutput::err(format!(
            "Error: 'analyze' arguments must be a JSON object with 'action' ({ALLOWED_ACTIONS})."
        )));
    };
    let action = match map.remove("action") {
        None | Some(Value::Null) => {
            return Err(ToolOutput::err(format!(
                "Error: missing required 'action' string (allowed: {ALLOWED_ACTIONS})."
            )));
        }
        Some(Value::String(raw)) => AnalyzeAction::parse(&raw).ok_or_else(|| {
            ToolOutput::err(format!(
                "Error: unsupported 'action' {raw:?} (allowed: {ALLOWED_ACTIONS})."
            ))
        })?,
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: 'action' must be a string (allowed: {ALLOWED_ACTIONS}; got {other})."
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
    let (action, forwarded_map) = match parse_action_and_strip(args) {
        Ok(pair) => pair,
        Err(err) => return err,
    };

    let user_max_chars = forwarded_map
        .get("max_chars")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());

    let mut inline_out = dispatch_action(
        action,
        Value::Object(forwarded_map.clone()),
        cwd,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;

    if let Some(limit) = user_max_chars
        && inline_out.text.chars().count() > limit
    {
        inline_out.text = agyrs_core::budget::truncate_with_char_notice(&inline_out.text, limit);
    }
    let wire_overflow =
        cfg.spill_enabled && exceeds_wire_budget(&inline_out.text, cfg.inline_max_bytes);
    if inline_out.is_error
        || !cfg.spill_enabled
        || (!wire_overflow && user_max_chars.is_some_and(|limit| limit < cfg.inline_max_bytes))
        || (!wire_overflow
            && !has_analyze_budget_truncation(&inline_out.text, cfg.inline_max_bytes))
    {
        return inline_out;
    }

    let spill_chars = cfg.spill_max_chars.max(1);
    let spill_cfg = ToolRuntimeConfig {
        inline_max_bytes: spill_chars,
        spill_enabled: false,
        ..cfg
    };
    let mut spill_map = forwarded_map;
    if user_max_chars.is_none_or(|limit| limit >= cfg.inline_max_bytes) {
        spill_map.insert("max_chars".to_string(), Value::from(spill_chars));
    }

    let full_out =
        dispatch_action(action, Value::Object(spill_map), cwd, spill_cfg, analyzer).await;
    if full_out.is_error || (!wire_overflow && full_out.text == inline_out.text) {
        return inline_out;
    }

    let ws_root = canonicalize_best_effort(cwd);
    if let Some(spilled) = spill_large_output("analyze", &ws_root, &full_out.text) {
        return spilled.paged_output(&full_out.text, cfg.inline_max_bytes, |budget| {
            attach_spill_within_wire_budget(
                &inline_out.text,
                user_max_chars.unwrap_or(cfg.inline_max_bytes),
                budget,
                &spilled,
            )
        });
    }
    inline_out
}
