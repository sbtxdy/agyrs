//! Lazy LSP-backed semantic tools (`rename_symbol`, `diagnostics`, `semantic_refs`, `lsp_status`)
//! with Tree-sitter fallbacks and CAS-atomic write execution via `EditServices`.

use crate::lsp_pos::resolve_pos0;
use crate::roots::{canonical_paths_eq, sibling_workspace_roots};
use agyrs_analyze::run_symbol_refs;
use agyrs_core::args::{HOST_TOP_LEVEL_EXTRA_KEYS, parse_maybe_json_array};
use agyrs_core::budget::truncate_with_char_notice;
use agyrs_core::encoding::{BoundedTextRead, RequestedEncoding, read_text_file_bounded};
use agyrs_core::paths::{
    canonicalize_best_effort, is_full_abs_path, rel_posix_under, resolve_checked_path,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::{LspDiagnostic, LspDiagnosticSeverity, LspLanguage, LspManager};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_READ_BYTES_FOR_LSP: u64 = 4 * 1024 * 1024;
const MAX_DIAG_PATHS: usize = 20;
const DEFAULT_DIAG_RESULTS: usize = 60;
const DEFAULT_REFS_RESULTS: usize = 60;
const MAX_RESULTS_CEILING: usize = 200;

pub(crate) fn trim_opt_str(val: Option<&str>) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

pub(crate) fn deserialize_trimmed_opt_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(trim_opt_str(opt.as_deref()))
}

pub(crate) fn deserialize_null_default_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

fn default_true() -> bool {
    true
}

fn deserialize_null_default_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

pub(crate) fn check_range<T: Copy + Ord + Display>(
    val: Option<T>,
    key: &str,
    min: T,
    max: T,
) -> Result<Option<T>, String> {
    if let Some(v) = val
        && !(min..=max).contains(&v)
    {
        return Err(format!("Error: '{key}' must be between {min} and {max}."));
    }
    Ok(val)
}

pub(crate) fn deserialize_lsp_args<T: DeserializeOwned>(
    mut args: Value,
    tool: &str,
) -> Result<T, ToolOutput> {
    let Some(obj) = args.as_object_mut() else {
        return Err(ToolOutput::err(format!(
            "Error: {tool} arguments must be a JSON object."
        )));
    };
    for key in HOST_TOP_LEVEL_EXTRA_KEYS {
        obj.remove(*key);
    }
    serde_json::from_value::<T>(args)
        .map_err(|err| ToolOutput::err(format!("Error: invalid {tool} arguments: {err}")))
}

fn read_text_for_lsp(path: &Path) -> Result<String, String> {
    match read_text_file_bounded(path, MAX_READ_BYTES_FOR_LSP, RequestedEncoding::Auto, false) {
        Ok(BoundedTextRead::Ok(decoded)) => Ok(decoded.raw_content),
        Ok(BoundedTextRead::TooLarge(_)) => Err(format!(
            "Error: '{}' exceeds {} byte LSP file limit.",
            path.display(),
            MAX_READ_BYTES_FOR_LSP
        )),
        Ok(BoundedTextRead::NotRegularFile) => Err(format!(
            "Error: '{}' is not a regular file.",
            path.display()
        )),
        Err(e) => Err(format!("Error: failed to read '{}': {e}", path.display())),
    }
}

fn find_owning_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    let canon = canonicalize_best_effort(path);
    roots.iter().find_map(|root| {
        let canon_root = canonicalize_best_effort(root);
        (canon == canon_root || rel_posix_under(&canon_root, &canon).is_some())
            .then_some(root.as_path())
    })
}

pub(crate) fn find_owning_boundary_root<'a>(
    abs_file: &Path,
    allowed_roots: &'a [PathBuf],
    fallback: &'a Path,
) -> &'a Path {
    find_owning_root(abs_file, allowed_roots).unwrap_or(fallback)
}

fn is_path_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    find_owning_root(path, roots).is_some()
}

pub(crate) fn build_allowed_roots(cwd: &Path, client_workspace_roots: &[PathBuf]) -> Vec<PathBuf> {
    let sibling_roots = sibling_workspace_roots(cwd, client_workspace_roots);
    let mut allowed_roots = Vec::with_capacity(1 + sibling_roots.len());
    allowed_roots.push(cwd.to_path_buf());
    allowed_roots.extend(sibling_roots);
    allowed_roots
}

fn resolve_path_in_allowed_roots<'a>(
    raw: &str,
    cwd: &'a Path,
    allowed_roots: &'a [PathBuf],
) -> Result<(PathBuf, &'a Path), String> {
    let abs = match resolve_checked_path(raw, cwd) {
        Ok(p) => p,
        Err(err) => {
            if is_full_abs_path(raw)
                && let Some(found) = allowed_roots
                    .iter()
                    .filter(|root| root.as_path() != cwd)
                    .find_map(|root| resolve_checked_path(raw, root).ok())
            {
                found
            } else {
                return Err(err);
            }
        }
    };
    let boundary = find_owning_boundary_root(&abs, allowed_roots, cwd);
    Ok((abs, boundary))
}

pub(crate) struct LspTargetPos<'a> {
    pub(crate) line: Option<usize>,
    pub(crate) character: Option<usize>,
    pub(crate) symbol: Option<&'a str>,
}

pub(crate) struct ResolvedLspTarget<'a> {
    pub(crate) abs_path: PathBuf,
    pub(crate) boundary_root: &'a Path,
    pub(crate) source_text: String,
    pub(crate) pos0: (u32, u32),
    pub(crate) detected_symbol: Option<String>,
}

pub(crate) fn resolve_lsp_target<'a>(
    raw_path: &str,
    cwd: &'a Path,
    allowed_roots: &'a [PathBuf],
    pos: LspTargetPos<'_>,
    analyzer: &dyn AstAnalyzer,
) -> Result<ResolvedLspTarget<'a>, String> {
    let (abs_path, boundary_root) = resolve_path_in_allowed_roots(raw_path, cwd, allowed_roots)?;
    let source_text = read_text_for_lsp(&abs_path)?;
    let (pos0, detected_symbol) = resolve_pos0(
        &abs_path,
        &source_text,
        pos.line,
        pos.character,
        pos.symbol,
        analyzer,
    )?;
    Ok(ResolvedLspTarget {
        abs_path,
        boundary_root,
        source_text,
        pos0,
        detected_symbol,
    })
}

pub(crate) async fn await_with_cancel<T>(
    fut: impl Future<Output = T>,
    cancel: Option<&CancellationToken>,
    cancel_message: &str,
) -> Result<T, ToolOutput> {
    if let Some(token) = cancel {
        tokio::select! {
            biased;
            () = token.cancelled() => Err(ToolOutput::err(cancel_message)),
            res = fut => Ok(res),
        }
    } else {
        Ok(fut.await)
    }
}

fn clamp_max_chars(text: String, max_chars: Option<usize>) -> String {
    match max_chars {
        Some(limit) if text.chars().count() > limit => truncate_with_char_notice(&text, limit),
        _ => text,
    }
}

fn display_rel_path(cwd: &Path, abs_path: &Path) -> String {
    let canon_cwd = canonicalize_best_effort(cwd);
    let canon_file = canonicalize_best_effort(abs_path);
    rel_posix_under(&canon_cwd, &canon_file)
        .unwrap_or_else(|| abs_path.to_string_lossy().replace('\\', "/"))
}

fn parse_severity_filter(raw: Option<&str>) -> Result<Option<LspDiagnosticSeverity>, String> {
    let Some(s) = raw else {
        return Ok(None);
    };
    match s.to_ascii_lowercase().as_str() {
        "error" | "err" => Ok(Some(LspDiagnosticSeverity::Error)),
        "warning" | "warn" => Ok(Some(LspDiagnosticSeverity::Warning)),
        "info" | "information" => Ok(Some(LspDiagnosticSeverity::Information)),
        "hint" => Ok(Some(LspDiagnosticSeverity::Hint)),
        _ => Err(format!(
            "Error: invalid severity '{s}'. Expected error, warning, info, or hint."
        )),
    }
}

fn severity_passes(actual: LspDiagnosticSeverity, min_sev: Option<LspDiagnosticSeverity>) -> bool {
    match min_sev {
        None => true,
        Some(limit) => actual <= limit,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticsArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default, rename = "action")]
    _action: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    file: Option<String>,
    #[serde(default)]
    paths: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    severity: Option<String>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
}

struct ParsedDiagnosticsArgs {
    paths: Vec<String>,
    min_sev: Option<LspDiagnosticSeverity>,
    max_results: usize,
    max_chars: Option<usize>,
}

fn collect_diag_paths(
    path: Option<String>,
    file: Option<String>,
    paths: Option<Value>,
) -> Result<Vec<String>, String> {
    let mut raw_list = Vec::new();
    if let Some(p) = path {
        raw_list.push(p);
    }
    if let Some(p) = file {
        raw_list.push(p);
    }
    if let Some(arr_val) = paths.filter(|v| !v.is_null()) {
        let items = parse_maybe_json_array(Some(&arr_val))
            .map_err(|_| "Error: 'paths' must be an array of file path strings.".to_string())?;
        for item in items {
            let s = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Error: 'paths' entries must be non-empty strings.".to_string())?;
            raw_list.push(s.to_string());
        }
    }
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for item in raw_list {
        if seen.insert(item.clone()) {
            unique.push(item);
        }
    }
    if unique.is_empty() {
        return Err("Error: diagnostics requires 'path' or 'paths'.".to_string());
    }
    if unique.len() > MAX_DIAG_PATHS {
        return Err(format!(
            "Error: diagnostics accepts at most {MAX_DIAG_PATHS} paths."
        ));
    }
    Ok(unique)
}

fn parse_diagnostics_args(args: Value) -> Result<ParsedDiagnosticsArgs, ToolOutput> {
    let raw: DiagnosticsArgs = deserialize_lsp_args(args, "diagnostics")?;
    let paths = collect_diag_paths(raw.path, raw.file, raw.paths).map_err(ToolOutput::err)?;
    let min_sev = parse_severity_filter(raw.severity.as_deref()).map_err(ToolOutput::err)?;
    let max_results = check_range(raw.max_results, "max_results", 1, MAX_RESULTS_CEILING)
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_DIAG_RESULTS);
    let max_chars =
        check_range(raw.max_chars, "max_chars", 64, 200_000).map_err(ToolOutput::err)?;
    Ok(ParsedDiagnosticsArgs {
        paths,
        min_sev,
        max_results,
        max_chars,
    })
}

fn format_lsp_diag(rel: &str, d: &LspDiagnostic) -> String {
    let mut tags = vec![d.severity.as_str().to_string()];
    if let Some(src) = d.source.as_deref().filter(|s| !s.is_empty()) {
        tags.push(src.to_string());
    }
    if let Some(code) = d.code.as_deref().filter(|s| !s.is_empty()) {
        tags.push(code.to_string());
    }
    format!(
        "{rel}:{}:{} [{}] {}",
        d.line,
        d.column,
        tags.join(" "),
        d.message.lines().next().unwrap_or("")
    )
}

pub async fn run_diagnostics_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
) -> ToolOutput {
    run_diagnostics_tool_with_roots(args, cwd, cfg, analyzer, cancel, &[]).await
}

pub(crate) async fn run_diagnostics_tool_with_roots(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    match run_diagnostics_inner(args, cwd, cfg, analyzer, cancel, client_workspace_roots).await {
        Ok(out) | Err(out) => out,
    }
}

async fn run_diagnostics_inner(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> Result<ToolOutput, ToolOutput> {
    let ParsedDiagnosticsArgs {
        paths,
        min_sev,
        max_results,
        max_chars,
    } = parse_diagnostics_args(args)?;

    let allowed_roots = build_allowed_roots(cwd, client_workspace_roots);
    let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 30));
    let mut lines_out = Vec::new();
    let mut json_items = Vec::new();
    let mut total_hits = 0usize;

    for raw in &paths {
        let (abs, boundary_root) =
            resolve_path_in_allowed_roots(raw, cwd, &allowed_roots).map_err(ToolOutput::err)?;
        let rel = display_rel_path(cwd, &abs);
        let diag_res = await_with_cancel(
            LspManager::global().diagnostics_for_file(&abs, boundary_root, Some(timeout_budget)),
            cancel.as_ref(),
            "Cancelled while waiting for LSP diagnostics.",
        )
        .await?;
        match diag_res {
            Ok((server_name, diags)) => {
                let filtered: Vec<&LspDiagnostic> = diags
                    .iter()
                    .filter(|d| severity_passes(d.severity, min_sev))
                    .collect();
                lines_out.push(format!(
                    "[{rel}] lsp ({server_name}): {} diagnostic(s)",
                    filtered.len()
                ));
                for d in filtered {
                    if total_hits < max_results {
                        lines_out.push(format!("  {}", format_lsp_diag(&rel, d)));
                        json_items.push(json!({
                            "path": rel, "line": d.line, "column": d.column,
                            "end_line": d.end_line, "end_column": d.end_column,
                            "severity": d.severity.as_str(), "source": d.source,
                            "code": d.code, "message": d.message,
                            "mode": "lsp", "server": server_name,
                        }));
                    }
                    total_hits += 1;
                }
            }
            Err(err) => {
                let source = read_text_for_lsp(&abs).map_err(ToolOutput::err)?;
                let report = analyzer.check_syntax(&abs, &source);
                lines_out.push(format!(
                    "[{rel}] [fallback: tree-sitter syntax only; {err}] supported={} issues={}",
                    report.supported,
                    report.issues.len()
                ));
                for issue in report.issues {
                    if total_hits < max_results {
                        lines_out.push(format!(
                            "  {rel}:{}:{} [error syntax] {} ({})",
                            issue.line, issue.column, issue.kind, issue.snippet
                        ));
                        json_items.push(json!({
                            "path": rel, "line": issue.line, "column": issue.column,
                            "severity": "error", "source": "tree-sitter",
                            "code": issue.kind, "message": issue.snippet, "mode": "tree-sitter",
                        }));
                    }
                    total_hits += 1;
                }
            }
        }
    }

    if total_hits > max_results {
        lines_out.push(format!(
            "... truncated to {max_results} of {total_hits} diagnostics."
        ));
    }
    Ok(ToolOutput {
        text: clamp_max_chars(lines_out.join("\n"), max_chars),
        is_error: false,
        structured_content: Some(json!({ "total": total_hits, "diagnostics": json_items })),
    })
}

pub async fn run_semantic_refs_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
) -> ToolOutput {
    run_semantic_refs_tool_with_roots(args, cwd, cfg, analyzer, cancel, &[]).await
}

pub(crate) async fn run_semantic_refs_tool_with_roots(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    match run_semantic_refs_inner(args, cwd, cfg, analyzer, cancel, client_workspace_roots).await {
        Ok(out) | Err(out) => out,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SemanticRefsArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default, rename = "action")]
    _action: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    path: Option<String>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    character: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    symbol: Option<String>,
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_null_default_true"
    )]
    include_declaration: bool,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    paths: Option<Value>,
    #[serde(default)]
    def_file: Option<Value>,
    #[serde(default)]
    exclude_tests: Option<Value>,
}

fn parse_semantic_refs_args(args: Value) -> Result<SemanticRefsArgs, ToolOutput> {
    let raw: SemanticRefsArgs = deserialize_lsp_args(args, "semantic_refs")?;
    check_range(raw.line, "line", 1, usize::MAX).map_err(ToolOutput::err)?;
    check_range(raw.max_results, "max_results", 1, MAX_RESULTS_CEILING).map_err(ToolOutput::err)?;
    check_range(raw.max_chars, "max_chars", 64, 200_000).map_err(ToolOutput::err)?;
    Ok(raw)
}

async fn run_semantic_refs_inner(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> Result<ToolOutput, ToolOutput> {
    let parsed = parse_semantic_refs_args(args)?;
    let max_results = parsed.max_results.unwrap_or(DEFAULT_REFS_RESULTS);
    let allowed_roots = build_allowed_roots(cwd, client_workspace_roots);
    let single_paths_target: Option<String> = parsed
        .path
        .is_none()
        .then(|| {
            parsed
                .paths
                .as_ref()
                .and_then(|v| parse_maybe_json_array(Some(v)).ok())
                .filter(|arr| arr.len() == 1)
                .and_then(|arr| {
                    arr[0]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        })
        .flatten();
    let effective_path = parsed.path.as_deref().or(single_paths_target.as_deref());

    let mut fallback_reason = "provide 'path' for LSP semantic references".to_string();
    let mut resolved_symbol = parsed.symbol;

    if let Some(path_str) = effective_path {
        let target = resolve_lsp_target(
            path_str,
            cwd,
            &allowed_roots,
            LspTargetPos {
                line: parsed.line,
                character: parsed.character,
                symbol: resolved_symbol.as_deref(),
            },
            analyzer.as_ref(),
        )
        .map_err(ToolOutput::err)?;
        if resolved_symbol.is_none() {
            resolved_symbol = target.detected_symbol;
        }
        let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 30));
        match await_with_cancel(
            LspManager::global().references_at(
                &target.abs_path,
                target.pos0,
                parsed.include_declaration,
                target.boundary_root,
                Some(timeout_budget),
            ),
            cancel.as_ref(),
            "Cancelled while waiting for LSP semantic_refs.",
        )
        .await?
        {
            Ok((server_name, locs)) => {
                let total = locs.len();
                let mut lines_out = vec![format!(
                    "[lsp ({server_name}): {total} reference(s) for '{}']",
                    resolved_symbol.as_deref().unwrap_or("<target>")
                )];
                let mut loc_items = Vec::new();
                let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
                for loc in locs.iter().take(max_results) {
                    let rel = display_rel_path(cwd, &loc.path);
                    let snippet = if is_path_within_roots(&loc.path, &allowed_roots) {
                        file_cache
                            .entry(loc.path.clone())
                            .or_insert_with(|| read_text_for_lsp(&loc.path).ok())
                            .as_deref()
                            .and_then(|s| {
                                s.lines()
                                    .nth(loc.line.saturating_sub(1) as usize)
                                    .map(|l| l.trim().to_string())
                            })
                            .unwrap_or_default()
                    } else {
                        "[external]".to_string()
                    };
                    lines_out.push(format!("  {rel}:{}:{}: {snippet}", loc.line, loc.column));
                    loc_items.push(json!({
                        "path": rel, "line": loc.line, "column": loc.column,
                        "end_line": loc.end_line, "end_column": loc.end_column, "snippet": snippet,
                    }));
                }
                if total > max_results {
                    lines_out.push(format!(
                        "... truncated to {max_results} of {total} references."
                    ));
                }
                return Ok(ToolOutput {
                    text: clamp_max_chars(lines_out.join("\n"), parsed.max_chars),
                    is_error: false,
                    structured_content: Some(json!({
                        "mode": "lsp", "server": server_name, "total": total, "locations": loc_items,
                    })),
                });
            }
            Err(err) => fallback_reason = err.to_string(),
        }
    }

    let sym = resolved_symbol.ok_or_else(|| {
        ToolOutput::err(format!(
            "Error: LSP semantic_refs unavailable ({fallback_reason}) and no 'symbol' was provided for AST fallback."
        ))
    })?;
    let mut fallback_args = Map::new();
    fallback_args.insert("symbol".to_string(), Value::String(sym));
    if let Some(v) = parsed.paths.filter(|v| !v.is_null()) {
        fallback_args.insert("paths".to_string(), v);
    }
    if let Some(v) = parsed.exclude_tests.filter(|v| !v.is_null()) {
        fallback_args.insert("exclude_tests".to_string(), v);
    }
    if let Some(df) = parsed
        .def_file
        .filter(|v| !v.is_null())
        .or_else(|| parsed.path.map(Value::String))
    {
        fallback_args.insert("def_file".to_string(), df);
    }
    if let Some(mc) = parsed.max_chars {
        fallback_args.insert("max_chars".to_string(), json!(mc));
    }
    fallback_args.insert("max_results".to_string(), json!(max_results));

    let mut out = run_symbol_refs(Value::Object(fallback_args), cwd, cfg, analyzer).await;
    out.text = format!(
        "[fallback: tree-sitter symbol_refs; {fallback_reason}]\n{}",
        out.text
    );
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspStatusArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    action: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    language: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    path: Option<String>,
}

pub async fn run_lsp_status_tool(args: Value, cwd: &Path) -> ToolOutput {
    match run_lsp_status_inner(args, cwd).await {
        Ok(out) | Err(out) => out,
    }
}

async fn run_lsp_status_inner(args: Value, cwd: &Path) -> Result<ToolOutput, ToolOutput> {
    let parsed: LspStatusArgs = deserialize_lsp_args(args, "lsp_status")?;
    let action = parsed.action.as_deref().unwrap_or("status");
    let abs_target = parsed
        .path
        .as_deref()
        .map(|raw| resolve_checked_path(raw, cwd))
        .transpose()
        .map_err(ToolOutput::err)?;
    if let Some(target) = abs_target.as_deref()
        && rel_posix_under(
            &canonicalize_best_effort(cwd),
            &canonicalize_best_effort(target),
        )
        .is_none()
    {
        return Err(ToolOutput::err(format!(
            "Error: path '{}' is outside workspace '{}'; pass matching 'cwd'.",
            target.display(),
            cwd.display()
        )));
    }
    let lang = match parsed.language.as_deref() {
        Some(raw) => Some(
            LspLanguage::from_str_name(raw)
                .ok_or_else(|| ToolOutput::err(format!("Error: unknown LSP language '{raw}'.")))?,
        ),
        None => abs_target.as_deref().and_then(LspLanguage::from_path),
    };

    let mgr = LspManager::global();
    match action {
        "status" => {}
        "warmup" | "restart" => {
            let l = lang.ok_or_else(|| {
                ToolOutput::err(format!(
                    "Error: lsp_status action '{action}' requires 'language' or 'path'."
                ))
            })?;
            let res = match (action, abs_target.as_deref()) {
                ("warmup", Some(t)) => mgr.warmup_at(t, cwd, l).await,
                ("warmup", None) => mgr.warmup(cwd, l).await,
                (_, Some(t)) => mgr.restart_at(t, cwd, l).await,
                (_, None) => mgr.restart(cwd, l).await,
            };
            res.map_err(|e| ToolOutput::err(format!("Error: LSP {action} failed: {e}")))?;
        }
        "stop" => match (lang, abs_target.as_deref()) {
            (Some(l), Some(t)) => {
                mgr.stop_at(t, cwd, l).await;
            }
            (Some(l), None) => {
                mgr.stop(cwd, l).await;
            }
            (None, _) => mgr.shutdown_all().await,
        },
        other => {
            return Err(ToolOutput::err(format!(
                "Error: unknown lsp_status action '{other}' (expected status, warmup, restart, or stop)."
            )));
        }
    }

    let mut roots = vec![cwd.to_path_buf()];
    if let (Some(target), Some(l)) = (abs_target.as_deref(), lang) {
        let project_root = agyrs_lsp::find_project_root(target, l, cwd);
        if !canonical_paths_eq(
            &canonicalize_best_effort(&project_root),
            &canonicalize_best_effort(cwd),
        ) {
            roots.push(project_root);
        }
    }
    let snap = mgr.status_snapshot(&roots);
    let mut lines = vec![format!(
        "LSP proxy: disabled={} max_servers={} idle_timeout={}s servers={}",
        snap.disabled,
        snap.max_servers,
        snap.idle_timeout_secs,
        snap.servers.len()
    )];
    for srv in &snap.servers {
        lines.push(format!(
            "  - {} ({}) [{}] installed={} open_docs={} pid={:?}{}",
            srv.language.as_str(),
            srv.server_name,
            serde_json::to_string(&srv.state)
                .unwrap_or_default()
                .trim_matches('"'),
            srv.installed,
            srv.open_documents,
            srv.pid,
            srv.last_error
                .as_deref()
                .map_or_else(String::new, |e| format!(" err={e}"))
        ));
    }
    Ok(ToolOutput {
        text: lines.join("\n"),
        is_error: false,
        structured_content: serde_json::to_value(&snap).ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LSP_TOOLS_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let seq = LSP_TOOLS_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-lsp-tools-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[tokio::test]
    async fn diagnostics_falls_back_to_tree_sitter_and_lsp_status_reports_snapshot() {
        let dir = temp_test_dir("diag-status");
        let bad_rs = dir.join("broken.rs");
        std::fs::write(&bad_rs, "pub fn broken( {\n").expect("write broken");
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

        let diag_out = run_diagnostics_tool(
            json!({ "path": "broken.rs" }),
            &dir,
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
            None,
        )
        .await;
        assert!(!diag_out.is_error, "{}", diag_out.text);
        assert!(diag_out.text.contains("broken.rs"), "{}", diag_out.text);

        let status_out = run_lsp_status_tool(json!({ "action": "status" }), &dir).await;
        assert!(!status_out.is_error, "{}", status_out.text);
        assert!(
            status_out.text.contains("LSP proxy:"),
            "{}",
            status_out.text
        );

        LspManager::global().shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn diagnostics_supports_sibling_roots_and_cancellation() {
        let base = temp_test_dir("multi-root-diag");
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        std::fs::create_dir_all(&root_a).expect("mkdir a");
        std::fs::create_dir_all(&root_b).expect("mkdir b");
        let file_a = root_a.join("a.rs");
        let file_b = root_b.join("b.rs");
        std::fs::write(&file_a, "pub fn a( {\n").expect("write a");
        std::fs::write(&file_b, "pub fn b( {\n").expect("write b");

        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        let roots = vec![root_a.clone(), root_b.clone()];

        let out = run_diagnostics_tool_with_roots(
            json!({ "paths": ["a.rs", file_b] }),
            &root_a,
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
            None,
            &roots,
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("a.rs"), "{}", out.text);
        assert!(out.text.contains("b.rs"), "{}", out.text);

        let token = CancellationToken::new();
        token.cancel();
        let cancelled = run_diagnostics_tool_with_roots(
            json!({ "path": "a.rs" }),
            &root_a,
            ToolRuntimeConfig::default(),
            analyzer,
            Some(token),
            &roots,
        )
        .await;
        assert!(cancelled.is_error);
        assert!(cancelled.text.contains("Cancelled"), "{}", cancelled.text);

        LspManager::global().shutdown_all().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn lsp_status_with_nested_path_discovers_subproject_root() {
        let dir = temp_test_dir("subproj-status");
        let sub = dir.join("subcrate");
        std::fs::create_dir_all(sub.join("src")).expect("mkdir subcrate/src");
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"subcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(sub.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");

        let out = run_lsp_status_tool(
            json!({ "action": "status", "path": "subcrate/src/lib.rs" }),
            &dir,
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let structured = out.structured_content.expect("structured snapshot");
        let servers = structured["servers"].as_array().expect("servers array");
        assert!(
            servers.iter().any(|s| {
                s["project_root"]
                    .as_str()
                    .is_some_and(|p| p.ends_with("/subcrate"))
            }),
            "expected nested subcrate project_root in snapshot: {structured}"
        );

        LspManager::global().shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lsp_status_rejects_external_path_outside_cwd() {
        let base = temp_test_dir("ext-status");
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo-a");
        std::fs::create_dir_all(repo_b.join("src")).expect("mkdir repo-b/src");
        let ext_file = repo_b.join("src/lib.rs");
        std::fs::write(&ext_file, "pub fn ext() {}\n").expect("write ext lib.rs");

        let out = run_lsp_status_tool(
            json!({ "action": "warmup", "path": ext_file.to_string_lossy() }),
            &repo_a,
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("is outside workspace"), "{}", out.text);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lsp_tool_dtos_reject_unknown_fields_and_preserve_null_defaults() {
        let diag = parse_diagnostics_args(json!({
            "path": " src/lib.rs ",
            "file": "   ",
            "paths": null,
            "severity": null,
            "max_results": null,
            "max_chars": null,
            "toolSummary": "Check file"
        }))
        .expect("diagnostics null defaults + toolSummary");
        assert_eq!(diag.paths, vec!["src/lib.rs"]);
        assert_eq!(diag.max_results, DEFAULT_DIAG_RESULTS);
        assert!(diag.min_sev.is_none());
        assert!(diag.max_chars.is_none());

        let unknown_diag = parse_diagnostics_args(json!({ "path": "a.rs", "bogus": 1 }))
            .err()
            .expect("unknown field rejected");
        assert!(unknown_diag.is_error);
        assert!(
            unknown_diag.text.contains("unknown field"),
            "{}",
            unknown_diag.text
        );

        let bad_range = parse_diagnostics_args(json!({ "path": "a.rs", "max_results": 0 }))
            .err()
            .expect("range rejected");
        assert!(
            bad_range.text.contains("must be between 1 and 200"),
            "{}",
            bad_range.text
        );

        let refs = parse_semantic_refs_args(json!({
            "symbol": " foo ",
            "include_declaration": null,
            "max_results": null,
            "toolSummary": "Find refs"
        }))
        .expect("semantic_refs null defaults");
        assert!(refs.include_declaration);
        assert_eq!(refs.symbol.as_deref(), Some("foo"));
        assert!(refs.max_results.is_none());

        let bad_line = parse_semantic_refs_args(json!({ "path": "a.rs", "line": 0 }))
            .err()
            .expect("line 0 rejected");
        assert!(
            bad_line.text.contains("must be between 1"),
            "{}",
            bad_line.text
        );

        let status_unknown = deserialize_lsp_args::<LspStatusArgs>(
            json!({ "action": "status", "extra": true }),
            "lsp_status",
        )
        .err()
        .expect("lsp_status unknown field rejected");
        assert!(
            status_unknown.text.contains("unknown field"),
            "{}",
            status_unknown.text
        );
    }
}
