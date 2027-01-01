//! Lazy LSP-backed semantic tools (`rename_symbol`, `diagnostics`, `semantic_refs`, `lsp_status`)
//! with Tree-sitter fallbacks and CAS-atomic write execution via `EditServices`.

mod analyze;
mod args;
mod hook;
mod refs;
mod status;

pub(crate) use analyze::run_analyze_lsp_status;
use args::{LspStatusArgs, default_true, deserialize_null_default_true};
pub(crate) use args::{
    check_range, deserialize_lsp_args, deserialize_null_default_bool,
    deserialize_trimmed_opt_string, trim_opt_str,
};

use crate::ipc::broker;
use crate::lsp_pos::resolve_pos0;
use crate::roots::sibling_workspace_roots;
use agyrs_analyze::SymbolRefsRequest;
use agyrs_core::args::parse_maybe_json_array;
use agyrs_core::budget::{clamp_tool_output_to_wire_bytes, enforce_char_and_byte_budget};
use agyrs_core::continuation::{Coverage, omit_for_budget, overhead};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::limits::MCP_CALL_BUDGET_SEC;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, resolve_checked_path};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::rev::content_rev;
use agyrs_core::spill::exceeds_wire_budget;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::{
    LspDiagnostic, LspDiagnosticRelated, LspDiagnosticSeverity, LspError, LspFileDiagnostics,
    LspLanguage, LspManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use status::run_lsp_status_inner;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_READ_BYTES_FOR_LSP: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_DIAG_PATHS: usize = 20;
pub(crate) const DEFAULT_LSP_RESULTS: usize = 60;
pub(crate) const MAX_RESULTS_CEILING: usize = 200;
pub(crate) const MIN_LSP_CHARS: usize = 64;
pub(crate) const MAX_LSP_CHARS: usize = 200_000;
const MAX_DIAG_INLINE_MSG_CHARS: usize = 240;
const MAX_RELATED_INLINE_MSG_CHARS: usize = 160;

pub(crate) fn inline_char_bounds(inline_max_bytes: usize) -> (usize, usize) {
    (
        MIN_LSP_CHARS.min(inline_max_bytes),
        MAX_LSP_CHARS.min(inline_max_bytes),
    )
}

pub(crate) fn check_inline_chars(
    requested: Option<usize>,
    inline_max_bytes: usize,
) -> Result<Option<usize>, String> {
    let (min, max) = inline_char_bounds(inline_max_bytes);
    check_range(requested, "max_chars", min, max)
}

pub(crate) fn read_text_for_lsp(path: &Path) -> Result<String, String> {
    read_bounded_lsp_text(path, MAX_READ_BYTES_FOR_LSP)
}

fn read_bounded_lsp_text(path: &Path, limit: u64) -> Result<String, String> {
    match read_text_file_bounded_auto_gb_with_meta(path, limit, RequestedEncoding::Auto, false) {
        Ok(BoundedTextReadWithMeta::Ok(decoded, _)) => Ok(decoded.raw_content),
        Ok(BoundedTextReadWithMeta::TooLarge(_)) => Err(format!(
            "Error: '{}' exceeds {limit} byte LSP file limit.",
            path.display()
        )),
        Ok(BoundedTextReadWithMeta::NotRegularFile) => Err(format!(
            "Error: '{}' is not a regular file.",
            path.display()
        )),
        Err(e) => Err(format!("Error: failed to read '{}': {e}", path.display())),
    }
}

// Recheck the workspace boundary after the RPC, before reading a path that
// may have been replaced while the server was working.
async fn read_after_lsp<T: Send + 'static>(
    path: &Path,
    boundary: &Path,
    read: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let path = path.to_path_buf();
    let boundary = boundary.to_path_buf();
    spawn_rayon(move || {
        let path = canonicalize_best_effort(&path);
        if rel_posix_under(&canonicalize_best_effort(&boundary), &path).is_none() {
            return Err("Error: LSP target moved outside workspace; retry.".into());
        }
        read(&path)
    })
    .await
    .ok_or("LSP source verification failed.")?
}

// Earlier files may have changed while another file or broker was pending.
// Only compare the revision at the synchronization limit. If it has changed,
// the syntax fallback must open the file under its own smaller byte limit.
async fn current_diagnostics(
    path: &Path,
    boundary: &Path,
    result: Result<LspFileDiagnostics, LspError>,
) -> Result<LspFileDiagnostics, String> {
    let file = result.map_err(|err| err.to_string())?;
    read_after_lsp(path, boundary, move |path| {
        let text = read_bounded_lsp_text(path, agyrs_lsp::MAX_SYNC_DOC_BYTES)?;
        if content_rev(&text) != file.revision {
            return Err("source changed during diagnostics query; retry".into());
        }
        Ok(file)
    })
    .await
}

pub(crate) fn find_owning_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    let canon = canonicalize_best_effort(path);
    roots.iter().find_map(|root| {
        let canon_root = canonicalize_best_effort(root);
        (canon == canon_root || rel_posix_under(&canon_root, &canon).is_some())
            .then_some(root.as_path())
    })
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

pub(crate) fn resolve_path_in_allowed_roots<'a>(
    raw: &str,
    cwd: &'a Path,
    allowed_roots: &'a [PathBuf],
) -> Result<(PathBuf, &'a Path), String> {
    let abs = resolve_checked_path(raw, cwd)?;
    let Some(boundary) = find_owning_root(&abs, allowed_roots) else {
        return Err(format!(
            "Error: path '{}' is outside workspace '{}'; pass matching 'cwd'.",
            abs.display(),
            cwd.display()
        ));
    };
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

pub(crate) async fn within_lsp_budget<T>(
    method: &str,
    budget: Duration,
    query: impl Future<Output = Result<T, LspError>>,
) -> Result<T, LspError> {
    tokio::time::timeout(budget, query)
        .await
        .map_err(|_| LspError::Timeout {
            method: method.into(),
            timeout_ms: budget.as_millis() as u64,
        })?
}

fn bounded_report(
    text: String,
    mut metadata: Value,
    coverage: Coverage,
    max_chars: Option<usize>,
    cfg: &ToolRuntimeConfig,
) -> ToolOutput {
    coverage.attach(&mut metadata);
    metadata["complete"] = json!(coverage.complete());
    fit_report_budget(
        ToolOutput {
            text,
            is_error: false,
            structured_content: Some(metadata),
        },
        max_chars,
        cfg,
    )
}

fn fit_report_budget(
    mut out: ToolOutput,
    max_chars: Option<usize>,
    cfg: &ToolRuntimeConfig,
) -> ToolOutput {
    let bytes = cfg.inline_max_bytes;
    let chars = max_chars.unwrap_or(bytes);
    // Direct MCP replies share the byte limit with encoded metadata and the
    // envelope. Flag omitted results before either text or metadata is lost.
    let wire_overflow = cfg.spill_enabled
        && exceeds_wire_budget(
            &out.text,
            bytes.saturating_sub(out.structured_content.as_ref().map_or(0, overhead)),
        );
    if out.text.len() > bytes || out.text.chars().count() > chars || wire_overflow {
        if let Some(data) = &mut out.structured_content {
            omit_for_budget(data);
        }
        if !out.text.starts_with("[partial] ") {
            out.text.insert_str(0, "[partial] ");
        }
        if cfg.spill_enabled {
            // The wire notice can replace a few multibyte characters with more ASCII characters.
            out = clamp_tool_output_to_wire_bytes(out, bytes);
        }
        out.text = enforce_char_and_byte_budget(&out.text, chars, bytes);
    }
    out
}

pub(crate) fn display_rel_path(cwd: &Path, abs_path: &Path) -> String {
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
    cfg: ToolRuntimeConfig,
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
    if unique.len() > MAX_DIAG_PATHS {
        return Err(format!(
            "Error: diagnostics accepts at most {MAX_DIAG_PATHS} paths."
        ));
    }
    Ok(unique)
}

fn parse_diagnostics_args(
    args: Value,
    cfg: ToolRuntimeConfig,
) -> Result<ParsedDiagnosticsArgs, ToolOutput> {
    analyze::validate_if_analyze(&args, "diagnostics")?;
    let raw: DiagnosticsArgs = deserialize_lsp_args(args, "diagnostics")?;
    let paths = collect_diag_paths(raw.path, raw.file, raw.paths).map_err(ToolOutput::err)?;
    let min_sev = parse_severity_filter(raw.severity.as_deref()).map_err(ToolOutput::err)?;
    let max_results = check_range(raw.max_results, "max_results", 1, MAX_RESULTS_CEILING)
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_LSP_RESULTS);
    let max_chars =
        check_inline_chars(raw.max_chars, cfg.inline_max_bytes).map_err(ToolOutput::err)?;
    Ok(ParsedDiagnosticsArgs {
        paths,
        min_sev,
        max_results,
        max_chars,
        cfg,
    })
}

fn collapse_inline_message(raw: &str, max_chars: usize) -> String {
    let mut collapsed = String::new();
    for part in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !collapsed.is_empty() {
            collapsed.push_str(" | ");
        }
        collapsed.push_str(part);
    }
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let cut: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(3))
            .collect();
        format!("{cut}...")
    }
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
        collapse_inline_message(&d.message, MAX_DIAG_INLINE_MSG_CHARS)
    )
}

fn format_lsp_related_entry(
    cwd: &Path,
    allowed_roots: &[PathBuf],
    rel_info: &LspDiagnosticRelated,
) -> (String, Value) {
    let loc_display = if is_path_within_roots(&rel_info.path, allowed_roots) {
        display_rel_path(cwd, &rel_info.path)
    } else {
        "[external]".to_string()
    };
    let msg = collapse_inline_message(&rel_info.message, MAX_RELATED_INLINE_MSG_CHARS);
    let line_text = format!(
        "    related: {loc_display}:{}:{}: {msg}",
        rel_info.line, rel_info.column
    );
    let json_val = json!({
        "path": loc_display,
        "line": rel_info.line,
        "column": rel_info.column,
        "message": rel_info.message,
    });
    (line_text, json_val)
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
    let parsed = match parse_diagnostics_args(args, cfg) {
        Ok(parsed) => parsed,
        Err(out) => return out,
    };
    let total_budget = Duration::from_secs(cfg.call_timeout_secs.min(MCP_CALL_BUDGET_SEC));
    let per_file_cap = total_budget.min(Duration::from_secs(120));
    match run_diagnostics_inner(
        parsed,
        cwd,
        (per_file_cap, total_budget),
        analyzer,
        cancel,
        client_workspace_roots,
        LspManager::global(),
    )
    .await
    {
        Ok(out) | Err(out) => out,
    }
}

async fn run_diagnostics_inner(
    args: ParsedDiagnosticsArgs,
    cwd: &Path,
    (per_file_cap, total_budget): (Duration, Duration),
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
    manager: &LspManager,
) -> Result<ToolOutput, ToolOutput> {
    let deadline = std::time::Instant::now() + total_budget;
    let ParsedDiagnosticsArgs {
        mut paths,
        min_sev,
        max_results,
        max_chars,
        cfg,
    } = args;

    let allowed_roots = build_allowed_roots(cwd, client_workspace_roots);
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(ToolOutput::err(
            "Cancelled while waiting for LSP diagnostics.",
        ));
    }

    let mut lines_out = Vec::new();
    let mut coverage = Coverage::default();
    if paths.is_empty() {
        let dirty = await_with_cancel(
            agyrs_analyze::inspection::dirty_paths(cwd, deadline),
            cancel.as_ref(),
            "Cancelled while checking git dirty paths.",
        )
        .await?
        .map_err(ToolOutput::err)?;
        paths = dirty
            .into_iter()
            .filter(|path| {
                LspLanguage::from_path(path).is_some()
                    || analyzer.is_supported_path(path)
                    || agyrs_core::lang::missing_grammar(analyzer.as_ref(), path).is_some()
            })
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        if paths.is_empty() {
            return Ok(bounded_report(
                "[static] No supported git dirty files under cwd; no diagnostics run.".into(),
                json!({"total":0,"diagnostics":[],"checked":0}),
                coverage,
                max_chars,
                &cfg,
            ));
        }
        if paths.len() > MAX_DIAG_PATHS {
            coverage.scan_gap("path_limit");
            lines_out.push(format!(
                "[partial] Checking first {MAX_DIAG_PATHS} of {} supported dirty files; specify paths for remaining files.",
                paths.len()
            ));
            paths.truncate(MAX_DIAG_PATHS);
        }
    }
    let mut resolved = Vec::with_capacity(paths.len());
    for raw in &paths {
        let (abs, boundary_root) =
            resolve_path_in_allowed_roots(raw, cwd, &allowed_roots).map_err(ToolOutput::err)?;
        let rel = display_rel_path(cwd, &abs);
        resolved.push((abs, boundary_root, rel));
    }

    let target_refs: Vec<(&Path, &Path)> = resolved
        .iter()
        .map(|(abs, boundary_root, _)| (abs.as_path(), *boundary_root))
        .collect();
    let batch_results = await_with_cancel(
        broker::diagnostics(manager, &target_refs, per_file_cap, deadline),
        cancel.as_ref(),
        "Cancelled while waiting for LSP diagnostics.",
    )
    .await?;

    let mut json_items = Vec::new();
    let mut total_hits = 0usize;
    let mut succeeded = 0usize;
    let mut unavailable = Vec::new();
    let mut unsupported = Vec::new();
    let mut pending_paths = Vec::new();

    for ((abs, boundary_root, rel), diag_res) in resolved.into_iter().zip(batch_results) {
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(ToolOutput::err(
                "Cancelled while waiting for LSP diagnostics.",
            ));
        }
        match current_diagnostics(&abs, boundary_root, diag_res).await {
            Ok(LspFileDiagnostics {
                server_name,
                diagnostics: diags,
                flycheck_pending,
                ..
            }) => {
                succeeded += 1;
                if flycheck_pending {
                    coverage.scan_gap("flycheck_pending");
                    pending_paths.push(rel.clone());
                    lines_out.push(format!("[partial] [{rel}] Rust flycheck pending; compiler diagnostics may be incomplete."));
                }
                let filtered: Vec<&LspDiagnostic> = diags
                    .iter()
                    .filter(|d| severity_passes(d.severity, min_sev))
                    .collect();
                lines_out.push(format!(
                    "[semantic] [{rel}] lsp ({server_name}): {} diagnostic(s)",
                    filtered.len()
                ));
                for d in filtered {
                    if total_hits < max_results {
                        lines_out.push(format!("  {}", format_lsp_diag(&rel, d)));
                        let mut item_json = json!({
                            "path": rel, "line": d.line, "column": d.column,
                            "end_line": d.end_line, "end_column": d.end_column,
                            "severity": d.severity.as_str(), "source": d.source,
                            "code": d.code, "message": d.message,
                            "mode": "lsp", "server": server_name,
                        });
                        if !d.related.is_empty() {
                            let mut related_json = Vec::with_capacity(d.related.len());
                            for rel_info in &d.related {
                                let (rel_line, rel_val) =
                                    format_lsp_related_entry(cwd, &allowed_roots, rel_info);
                                lines_out.push(rel_line);
                                related_json.push(rel_val);
                            }
                            if let Some(obj) = item_json.as_object_mut() {
                                obj.insert("related".to_string(), Value::Array(related_json));
                            }
                        }
                        json_items.push(item_json);
                    }
                    total_hits += 1;
                }
            }
            Err(err) => match read_after_lsp(&abs, boundary_root, read_text_for_lsp).await {
                Ok(source) => {
                    if let Some(name) = agyrs_core::lang::missing_grammar(analyzer.as_ref(), &abs) {
                        coverage.scan_gap("missing_grammar");
                        unavailable.push(json!({"path": rel, "grammar": name}));
                        lines_out.push(format!(
                            "[partial] [{rel}] {}",
                            agyrs_core::lang::grammar_unavailable(name)
                        ));
                        continue;
                    }
                    let report = analyzer.check_syntax(&abs, &source);
                    if !report.supported {
                        coverage.scan_gap("unsupported_syntax");
                        lines_out.push(format!(
                            "[partial] [{rel}] No diagnostics available ({err}). Syntax fallback unsupported."
                        ));
                        unsupported.push(rel);
                        continue;
                    }
                    succeeded += 1;
                    lines_out.push(format!(
                        "[static] [{rel}] [fallback: tree-sitter syntax only; {err}] supported={} issues={}",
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
                Err(read_err) => {
                    coverage.scan_gap("read_error");
                    lines_out.push(format!("[partial] [{rel}] [fallback error: {read_err}]"));
                    if total_hits < max_results {
                        json_items.push(json!({
                            "path": rel,
                            "severity": "error",
                            "source": "fallback",
                            "code": "read_error",
                            "message": read_err,
                            "mode": "fallback-error",
                        }));
                    }
                    total_hits += 1;
                }
            },
        }
    }

    if total_hits > max_results {
        coverage.omit("max_results");
        lines_out.push(format!(
            "[partial] ... truncated to {max_results} of {total_hits} diagnostics."
        ));
    }
    let mut structured =
        json!({ "total": total_hits, "diagnostics": json_items, "checked": succeeded });
    if !unsupported.is_empty() {
        structured["unsupported_paths"] = json!(unsupported);
    }
    if !unavailable.is_empty() {
        structured["missing_grammars"] = json!(unavailable);
    }
    if !pending_paths.is_empty() {
        structured["flycheck_pending"] = json!(pending_paths);
    }
    let mut report = bounded_report(lines_out.join("\n"), structured, coverage, max_chars, &cfg);
    if succeeded == 0 {
        report.is_error = true;
        return Err(report);
    }
    Ok(report)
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
    match run_semantic_refs_inner(
        args,
        cwd,
        cfg,
        analyzer,
        cancel,
        client_workspace_roots,
        LspManager::global(),
    )
    .await
    {
        Ok(out) | Err(out) => out,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SemanticRefsArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default)]
    action: Option<Value>,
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
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    def_file: Option<String>,
    #[serde(default)]
    exclude_tests: Option<Value>,
}

fn parse_semantic_refs_args(
    args: Value,
    inline_max_bytes: usize,
) -> Result<SemanticRefsArgs, ToolOutput> {
    analyze::validate_if_analyze(&args, "semantic_refs")?;
    let raw: SemanticRefsArgs = deserialize_lsp_args(args, "semantic_refs")?;
    check_range(raw.line, "line", 1, usize::MAX).map_err(ToolOutput::err)?;
    crate::lsp_pos::validate_position(raw.line, raw.character, raw.symbol.as_deref())
        .map_err(ToolOutput::err)?;
    check_range(raw.max_results, "max_results", 1, MAX_RESULTS_CEILING).map_err(ToolOutput::err)?;
    check_inline_chars(raw.max_chars, inline_max_bytes).map_err(ToolOutput::err)?;
    Ok(raw)
}

async fn run_semantic_refs_inner(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
    manager: &LspManager,
) -> Result<ToolOutput, ToolOutput> {
    let started = std::time::Instant::now();
    let mut parsed = parse_semantic_refs_args(args, cfg.inline_max_bytes)?;
    let max_results = parsed.max_results.unwrap_or(DEFAULT_LSP_RESULTS);
    let allowed_roots = build_allowed_roots(cwd, client_workspace_roots);
    let mut scope = refs::ReferenceScope::resolve(&parsed, cwd, &allowed_roots)?;
    let target = scope.resolve_target(&parsed, cwd, &allowed_roots, analyzer.as_ref())?;
    let mut fallback_reason = "no LSP cursor available; provide 'path' for a target".to_string();
    if let Some(mut target) = target {
        let total = Duration::from_secs(cfg.call_timeout_secs.min(MCP_CALL_BUDGET_SEC));
        let remaining = total.saturating_sub(started.elapsed());
        let query = refs::query_references(manager, &target, parsed.include_declaration, remaining);
        let result = await_with_cancel(
            within_lsp_budget("semantic_refs", remaining, query),
            cancel.as_ref(),
            "Cancelled while waiting for LSP semantic_refs.",
        )
        .await?;
        // A save can precede its watcher notification, including on a broker.
        // A named AST fallback can look up the symbol afresh. A cursor must
        // never silently pick up a different identifier at the old position.
        let current = read_after_lsp(&target.abs_path, target.boundary_root, read_text_for_lsp)
            .await
            .map_err(ToolOutput::err)?;
        if current != target.source_text {
            if result.is_ok() || parsed.line.is_some() {
                return Err(ToolOutput::err(
                    "Error: source changed while resolving references; retry.",
                ));
            }
            target.source_text = current;
        }
        if parsed.path.is_none() || result.is_err() {
            scope.infer_definition(&mut parsed, &target, cwd, analyzer.as_ref());
        }
        parsed.symbol = parsed.symbol.or(target.detected_symbol);
        match result {
            Ok((server_name, mut locs)) => {
                scope.filter_locations(&mut locs, &allowed_roots);
                let total = locs.len();
                let mut lines_out = vec![format!(
                    "[semantic] [lsp ({server_name}): {total} reference(s) for '{}']",
                    parsed.symbol.as_deref().unwrap_or("<target>")
                )];
                let mut loc_items = Vec::new();
                let mut file_cache = HashMap::from([(
                    canonicalize_best_effort(&target.abs_path),
                    Some(target.source_text),
                )]);
                for loc in locs.iter().take(max_results) {
                    let (rel, snippet) = if is_path_within_roots(&loc.path, &allowed_roots) {
                        let snippet = file_cache
                            .entry(loc.path.clone())
                            .or_insert_with(|| read_text_for_lsp(&loc.path).ok())
                            .as_deref()
                            .and_then(|s| {
                                s.lines()
                                    .nth(loc.line.saturating_sub(1) as usize)
                                    .map(|l| l.trim().to_string())
                            })
                            .unwrap_or_default();
                        (display_rel_path(cwd, &loc.path), snippet)
                    } else {
                        ("[external]".to_string(), "[external]".to_string())
                    };
                    lines_out.push(format!("  {rel}:{}:{}: {snippet}", loc.line, loc.column));
                    loc_items.push(json!({
                        "path": rel, "line": loc.line, "column": loc.column,
                        "end_line": loc.end_line, "end_column": loc.end_column, "snippet": snippet,
                    }));
                }
                let mut coverage = Coverage::default();
                if total > max_results {
                    coverage.omit("max_results");
                    lines_out.push(format!(
                        "[partial] ... truncated to {max_results} of {total} references."
                    ));
                }
                return Ok(bounded_report(
                    lines_out.join("\n"),
                    json!({
                        "mode": "lsp", "server": server_name, "total": total, "locations": loc_items,
                    }),
                    coverage,
                    parsed.max_chars,
                    &cfg,
                ));
            }
            Err(err) => fallback_reason = err.to_string(),
        }
    }

    let symbol = parsed.symbol.ok_or_else(|| {
        ToolOutput::err(format!(
            "Error: LSP semantic_refs unavailable ({fallback_reason}) and no 'symbol' was provided for AST fallback."
        ))
    })?;
    let request = SymbolRefsRequest {
        symbol,
        def_file: parsed.def_file,
        paths: scope.paths,
        exclude_tests: scope.exclude_tests,
        max_chars: parsed.max_chars,
        max_results,
        ..Default::default()
    };
    let out = request
        .run_semantic_fallback(cwd, cfg, analyzer, parsed.include_declaration)
        .await;
    Ok(refs::render_fallback(
        out,
        &fallback_reason,
        parsed.max_chars,
        &cfg,
    ))
}

pub async fn run_lsp_status_tool(args: Value, cwd: &Path, inline_max_bytes: usize) -> ToolOutput {
    run_lsp_status_tool_with_roots(args, cwd, inline_max_bytes, &[], None).await
}

pub(crate) async fn run_lsp_status_tool_with_roots(
    args: Value,
    cwd: &Path,
    inline_max_bytes: usize,
    client_workspace_roots: &[PathBuf],
    sessions: Option<&agyrs_edits::WorkspaceSessions>,
) -> ToolOutput {
    match run_lsp_status_inner(
        args,
        cwd,
        inline_max_bytes,
        client_workspace_roots,
        LspManager::global(),
        sessions,
    )
    .await
    {
        Ok(out) | Err(out) => out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LSP_TOOLS_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn diagnostic_args(args: Value) -> ParsedDiagnosticsArgs {
        parse_diagnostics_args(args, ToolRuntimeConfig::default()).unwrap()
    }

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

    // Change the target at a protocol boundary, without racing sleeps against startup.
    async fn query_semantic_refs_during(change_on: &str, args: Value) -> ToolOutput {
        let base = temp_test_dir("refs-source");
        let repo = base.join("test/project");
        let sibling = base.join("tests/other");
        for dir in [&repo, &sibling] {
            std::fs::create_dir_all(dir.join("tests")).expect("create test directory in workspace");
            std::fs::write(dir.join("tests/check.ts"), "foo();\n").expect("write test call site");
        }
        std::fs::write(repo.join("tsconfig.json"), "{}")
            .expect("write TypeScript project configuration");
        std::fs::write(sibling.join("caller.ts"), "foo();\n")
            .expect("write sibling workspace call site");
        let file = repo.join("main.ts");
        std::fs::write(&file, "function foo() {}\nfunction bar() {}\n")
            .expect("write initial reference target");
        let script = base.join("refs.mjs");
        let server = r#"
import fs from "node:fs";
let buffer = Buffer.alloc(0);
for await (const chunk of process.stdin) {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep < 0) break;
    const length = Number(/Content-Length:\s*(\d+)/i.exec(buffer.toString("ascii", 0, sep))[1]);
    const end = sep + 4 + length;
    if (buffer.length < end) break;
    const {method, params, id} = JSON.parse(buffer.toString("utf8", sep + 4, end));
    buffer = buffer.subarray(end);
    if (method === "exit") process.exit(0);
    if (id === undefined) continue;
    if (method === CHANGE_ON) {
      fs.writeFileSync("main.ts", "function bar() {}\nfoo();\n");
      fs.writeFileSync("moved.ts", "export function foo() {}\n");
    }
    let result = null;
    if (method === "initialize") result = {capabilities: {textDocumentSync:1}};
    if (method === "textDocument/references") {
      fs.writeFileSync("references.sent", JSON.stringify(params.position));
      const {uri} = params.textDocument;
      const start = params.position;
      result = [{uri, range: {start, end: {...start, character: start.character + 3}}}];
      for (const path of ["tests/check.ts", "../../tests/other/caller.ts", "../../tests/other/tests/check.ts",
                          "../../tests/dependency/lib.ts", "../../tests/dependency/lib.test.ts"]) {
        result.push({uri: new URL(path, uri).href,
          range: {start: {line:0, character:0}, end: {line:0, character:3}}});
      }
    }
    const body = JSON.stringify({jsonrpc: "2.0", id, result});
    process.stdout.write("Content-Length: " + Buffer.byteLength(body) + "\r\n\r\n" + body);
  }
}
"#;
        std::fs::write(
            &script,
            server.replace("CHANGE_ON", &json!(change_on).to_string()),
        )
        .expect("write mock reference server");
        let manager = LspManager::with_overrides(
            1,
            Duration::from_secs(60),
            false,
            HashMap::from([(LspLanguage::TypeScript, script)]),
        );
        let out = run_semantic_refs_inner(
            args,
            &repo,
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[repo.clone(), sibling],
            &manager,
        )
        .await
        .unwrap_or_else(|out| out);
        manager.shutdown_all().await;
        let moved = std::fs::read_to_string(file)
            .expect("read reference target after query")
            .starts_with("function bar");
        let requested = repo.join("references.sent").exists();
        std::fs::remove_dir_all(base).expect("remove reference query fixture");
        assert_eq!(moved, !change_on.is_empty(), "{}", out.text);
        assert_eq!(requested, change_on != "initialize", "{}", out.text);
        out
    }

    #[tokio::test]
    async fn semantic_refs_rejects_position_moved_during_startup() {
        let out =
            query_semantic_refs_during("initialize", json!({"path":"main.ts","line":1})).await;
        assert!(out.is_error, "a stale cursor must be retried: {}", out.text);
        assert!(
            out.text.contains("changed") && !out.text.starts_with("[semantic]"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn semantic_refs_fallback_discovers_the_moved_declaration() {
        let out =
            query_semantic_refs_during("initialize", json!({"path":"main.ts","symbol":"foo"}))
                .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.starts_with("[static]"), "{}", out.text);
        assert!(out.text.contains("changed"), "{}", out.text);
        assert!(out.text.contains("moved.ts:L1"), "{}", out.text);
    }

    #[tokio::test]
    async fn semantic_refs_rejects_position_moved_before_reply() {
        let out = query_semantic_refs_during(
            "textDocument/references",
            json!({"path":"main.ts","symbol":"foo"}),
        )
        .await;
        assert!(
            out.text.contains("changed") && !out.text.starts_with("[semantic]"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn semantic_refs_excludes_tests_relative_to_each_workspace() {
        let out = query_semantic_refs_during(
            "",
            json!({"path":"main.ts","symbol":"foo","exclude_tests":true}),
        )
        .await;
        let data = out.structured_content.as_ref().expect("semantic response");
        assert_eq!(data["mode"], "lsp", "{}", out.text);
        assert_eq!(data["total"], 3, "{}", out.text);
        assert_eq!(data["locations"][2]["path"], "[external]");
        assert_eq!(data["locations"][2]["snippet"], "[external]");
        assert_eq!(data["locations"][0]["path"], "main.ts");
        assert!(
            data["locations"][1]["path"]
                .as_str()
                .unwrap()
                .ends_with("/other/caller.ts")
        );
    }

    #[tokio::test]
    async fn semantic_refs_fallback_only_infers_def_file_for_declarations() {
        let root = temp_test_dir("refs-fallback");
        std::fs::write(root.join("def.ts"), "export function ping() {}\n").unwrap();
        std::fs::write(
            root.join("caller.ts"),
            "import { ping } from './def';\nping();\n",
        )
        .unwrap();
        let manager = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let query = |args| {
            run_semantic_refs_inner(
                args,
                &root,
                ToolRuntimeConfig::default(),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &manager,
            )
        };
        let caller = query(json!({"path":"caller.ts","line":2})).await.unwrap();
        assert!(caller.text.starts_with("[static]"), "{}", caller.text);
        assert!(caller.text.contains("Definitions (1)"), "{}", caller.text);
        let from_paths = query(json!({"paths":["caller.ts"],"line":2}))
            .await
            .unwrap();
        assert_eq!(from_paths.text, caller.text);
        std::fs::write(root.join("outside.ts"), "ping();\n").unwrap();
        std::fs::write(root.join("empty.ts"), "// ping()\n").unwrap();
        for args in [
            json!({"paths":["caller.ts"],"symbol":"ping"}),
            json!({"paths":"[\"caller.ts\"]","symbol":"ping"}),
            json!({"paths":["caller.ts"],"def_file":"def.ts","symbol":"ping"}),
            json!({"path":"def.ts","paths":["caller.ts"],"symbol":"ping"}),
        ] {
            let scoped = query(args).await.unwrap();
            assert!(!scoped.is_error, "{}", scoped.text);
            assert!(scoped.text.contains("[scoped]"), "{}", scoped.text);
            assert!(scoped.text.contains("caller.ts:2"), "{}", scoped.text);
            assert!(!scoped.text.contains("outside.ts"), "{}", scoped.text);
            assert!(!scoped.text.contains("def.ts:L"), "{}", scoped.text);
        }
        let empty = query(json!({"paths":["empty.ts"],"symbol":"ping"}))
            .await
            .unwrap();
        assert!(
            !empty.is_error && empty.text.contains("0/0 hits"),
            "{}",
            empty.text
        );
        assert!(empty.text.contains("[scoped]"), "{}", empty.text);
        for args in [
            json!({"path":"empty.ts","symbol":"ping"}),
            json!({"paths":["empty.ts"],"symbol":"ping","line":99}),
            json!({"paths":["missing.ts"],"symbol":"ping"}),
            json!({"paths":["caller.ts",null],"symbol":"ping"}),
        ] {
            assert!(query(args).await.unwrap_err().is_error);
        }
        std::fs::write(root.join("other.ts"), "export function ping() {}\n").unwrap();
        let definition = query(json!({"path":"def.ts","line":1})).await.unwrap();
        assert!(
            definition.text.contains("Definitions (1)"),
            "{}",
            definition.text
        );
        assert!(
            definition.text.contains("caller.ts:2"),
            "{}",
            definition.text
        );
        for args in [
            json!({"paths":["def.ts"],"line":1}),
            json!({"paths":"[\"def.ts\"]","symbol":"ping"}),
            json!({"paths":["def.ts"],"symbol":"ping","def_file":"./def.ts"}),
        ] {
            let from_paths = query(args).await.unwrap();
            assert_eq!(from_paths.text, definition.text);
        }
        for args in [
            json!({"path":"def.ts","paths":["other.ts"],"symbol":"ping"}),
            json!({"def_file":"def.ts","paths":["other.ts"],"line":1}),
            json!({"paths":["def.ts","other.ts"],"symbol":"ping"}),
        ] {
            let scoped = query(args).await.unwrap();
            assert!(
                !scoped.is_error && scoped.text.contains("[scoped]"),
                "{}",
                scoped.text
            );
            assert!(!scoped.text.contains("caller.ts:2"), "{}", scoped.text);
        }
        let explicit = query(json!({"path":"caller.ts","line":2,"def_file":"caller.ts"}))
            .await
            .unwrap();
        assert!(
            explicit.text.contains("Definitions (0)"),
            "{}",
            explicit.text
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn diagnostics_counts_only_checked_files_and_reports_unsupported_paths() {
        let dir = temp_test_dir("diag-unsupported");
        std::fs::write(dir.join("LICENSE"), "test").unwrap();
        std::fs::write(dir.join("ok.rs"), "pub fn ok() {}").unwrap();
        let manager = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let run = |paths| {
            run_diagnostics_inner(
                diagnostic_args(json!({"paths":paths})),
                &dir,
                (Duration::from_secs(5), Duration::from_secs(5)),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &manager,
            )
        };
        let unsupported = run(json!(["LICENSE"])).await.unwrap_err();
        assert!(unsupported.is_error && unsupported.text.contains("No diagnostics available"));
        assert_eq!(unsupported.structured_content.unwrap()["checked"], 0);
        let mixed = run(json!(["LICENSE", "ok.rs"])).await.unwrap();
        assert!(mixed.text.contains("[partial] [LICENSE]"));
        let data = mixed.structured_content.unwrap();
        assert_eq!(data["checked"], 1);
        assert_eq!(data["unsupported_paths"], json!(["LICENSE"]));
        assert_eq!(data["complete"], false);
        assert_eq!(data["scan_complete"], false);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_reports_fit_utf8_bytes_and_optional_character_limits() {
        let cfg = ToolRuntimeConfig {
            inline_max_bytes: 1024,
            ..Default::default()
        };
        for chars in [None, Some(64), Some(800)] {
            let output = bounded_report(
                "多字节诊断".repeat(160),
                json!({"total":1}),
                Coverage::default(),
                chars,
                &cfg,
            );
            assert!(output.text.starts_with("[partial] "), "{}", output.text);
            assert!(output.text.len() <= 1024);
            assert!(chars.is_none_or(|cap| output.text.chars().count() <= cap));
            let data = output.structured_content.unwrap();
            assert_eq!(data["complete"], false);
            assert_eq!(data["scan_complete"], true);
            assert_eq!(data["results_omitted"], true);
            assert_eq!(data["reasons"], json!(["output_budget"]));
        }
    }

    #[tokio::test]
    async fn diagnostics_wire_budget_marks_omissions_without_narrowing_cli() {
        let dir = temp_test_dir("diag-wire");
        let paths: Vec<_> = (0..6)
            .map(|i| format!("diagnostics_number_{i}.rs"))
            .collect();
        for path in &paths {
            std::fs::write(dir.join(path), "fn ok() {}").unwrap();
        }
        let manager = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let query = |spill_enabled| {
            let cfg = ToolRuntimeConfig {
                inline_max_bytes: 1024,
                spill_enabled,
                ..Default::default()
            };
            run_diagnostics_inner(
                parse_diagnostics_args(json!({"paths":paths}), cfg).unwrap(),
                &dir,
                (Duration::from_secs(5), Duration::from_secs(5)),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &manager,
            )
        };
        let cli = query(false).await.unwrap();
        assert!(
            cli.text.len() < 1024 && paths.iter().all(|p| cli.text.contains(p)),
            "{}",
            cli.text
        );
        assert_eq!(cli.structured_content.unwrap()["complete"], true);
        let wire = crate::protocol::tool_result_bounded(query(true).await.unwrap(), 1024);
        assert!(agyrs_core::budget::mcp_result_wire_len(&wire) <= 1024);
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[partial] "),
            "{wire}"
        );
        let data = &wire["structuredContent"];
        assert_eq!(data["complete"], false);
        assert_eq!(data["scan_complete"], true);
        assert_eq!(data["results_omitted"], true);
        assert_eq!(data["reasons"], json!(["output_budget"]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_reports_account_for_json_escaping_and_dropped_metadata() {
        let cfg = ToolRuntimeConfig {
            inline_max_bytes: 1024,
            spill_enabled: true,
            ..Default::default()
        };
        for (text, data) in [
            ("\"".repeat(480), json!({"total":1})),
            ("short".to_string(), json!({"snippet":"x".repeat(1024)})),
        ] {
            let report = bounded_report(text, data, Coverage::default(), None, &cfg);
            let wire = crate::protocol::tool_result_bounded(report, cfg.inline_max_bytes);
            assert!(agyrs_core::budget::mcp_result_wire_len(&wire) <= cfg.inline_max_bytes);
            assert!(
                wire["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("[partial] "),
                "{wire}"
            );
            if let Some(metadata) = wire.get("structuredContent") {
                assert_eq!(metadata["results_omitted"], true);
            }
        }
    }

    #[tokio::test]
    async fn diagnostics_without_targets_scopes_dirty_files_to_cwd_and_reports_empty() {
        let root = temp_test_dir("diag-dirty");
        let dir = root.join("src");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        git(&["init", "--quiet"]);
        let disabled = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let diagnostics = || {
            run_diagnostics_inner(
                diagnostic_args(json!({})),
                &dir,
                (Duration::from_secs(5), Duration::from_secs(5)),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &disabled,
            )
        };
        let clean = diagnostics().await.expect("clean");
        assert!(clean.text.contains("no diagnostics run"));
        std::fs::write(root.join("outside.rs"), "fn broken( {\n").unwrap();
        std::fs::write(dir.join("a b.rs"), "fn broken( {\n").unwrap();
        git(&["add", "--", "src/a b.rs"]);
        std::fs::write(dir.join("untracked.rs"), "fn broken( {\n").unwrap();
        let result = diagnostics().await.expect("dirty");
        assert!(result.text.contains("a b.rs"), "{}", result.text);
        assert!(result.text.contains("untracked.rs"));
        assert!(!result.text.contains("outside.rs"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn diagnostics_falls_back_to_tree_sitter_and_lsp_status_reports_snapshot() {
        let dir = temp_test_dir("diag-status");
        let bad_rs = dir.join("broken.rs");
        std::fs::write(&bad_rs, "pub fn broken( {\n").expect("write broken");
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        let disabled_mgr =
            LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());

        let diag_out = match run_diagnostics_inner(
            diagnostic_args(json!({ "path": "broken.rs" })),
            &dir,
            (Duration::from_secs(5), Duration::from_secs(5)),
            Arc::clone(&analyzer),
            None,
            &[],
            &disabled_mgr,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(!diag_out.is_error, "{}", diag_out.text);
        let first_line = diag_out.text.lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("[static]")
                && first_line.contains("[fallback: tree-sitter syntax only;")
                && first_line.contains("broken.rs")
                && first_line.contains("supported=true"),
            "expected explicit tree-sitter fallback header on first line, got:\n{}",
            diag_out.text
        );
        let diag_items = diag_out
            .structured_content
            .as_ref()
            .and_then(|v| v["diagnostics"].as_array())
            .expect("diagnostics array");
        assert!(!diag_items.is_empty(), "expected syntax issue in broken.rs");
        assert_eq!(diag_items[0]["mode"].as_str(), Some("tree-sitter"));

        let status_out = match run_lsp_status_inner(
            json!({ "action": "status" }),
            &dir,
            ToolRuntimeConfig::default().inline_max_bytes,
            &[],
            &disabled_mgr,
            None,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(!status_out.is_error, "{}", status_out.text);
        assert!(
            status_out.text.contains("LSP proxy: disabled=true"),
            "{}",
            status_out.text
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn diagnostics_and_semantic_refs_reject_paths_outside_allowed_roots() {
        let base = temp_test_dir("outside-reject");
        let repo = base.join("repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        let secret = outside.join("secret.rs");
        std::fs::write(&secret, "pub fn secret() {}\n").expect("write secret");
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        let disabled_mgr =
            LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());

        for raw in [
            "../outside/secret.rs".to_string(),
            secret.to_string_lossy().into_owned(),
        ] {
            let diag_err = match run_diagnostics_inner(
                diagnostic_args(json!({ "path": raw })),
                &repo,
                (Duration::from_secs(5), Duration::from_secs(5)),
                Arc::clone(&analyzer),
                None,
                &[],
                &disabled_mgr,
            )
            .await
            {
                Ok(out) | Err(out) => out,
            };
            assert!(
                diag_err.is_error,
                "expected out-of-workspace rejection: {}",
                diag_err.text
            );
            assert!(
                diag_err.text.contains("is outside workspace"),
                "{}",
                diag_err.text
            );
        }

        let refs_err = run_semantic_refs_tool_with_roots(
            json!({ "path": secret.to_string_lossy(), "line": 1, "character": 7 }),
            &repo,
            ToolRuntimeConfig::default(),
            analyzer,
            None,
            &[],
        )
        .await;
        assert!(
            refs_err.is_error,
            "expected semantic_refs rejection: {}",
            refs_err.text
        );
        assert!(
            refs_err.text.contains("is outside workspace"),
            "{}",
            refs_err.text
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn lsp_status_supports_sibling_workspace_roots() {
        let base = temp_test_dir("sibling-status");
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root_a).expect("mkdir a");
        std::fs::create_dir_all(root_b.join("src")).expect("mkdir b");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        let file_b = root_b.join("src/lib.rs");
        let ext_file = outside.join("ext.rs");
        std::fs::write(&file_b, "pub fn sibling() {}\n").expect("write b");
        std::fs::write(&ext_file, "pub fn ext() {}\n").expect("write ext");

        let roots = vec![root_a.clone(), root_b.clone()];
        let disabled_mgr =
            LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let ok_out = match run_lsp_status_inner(
            json!({ "action": "status", "path": file_b.to_string_lossy() }),
            &root_a,
            ToolRuntimeConfig::default().inline_max_bytes,
            &roots,
            &disabled_mgr,
            None,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(!ok_out.is_error, "{}", ok_out.text);

        // A valid sibling target reaches the hook's session check without starting a server.
        let hook_error = run_lsp_status_inner(
            json!({"action": "hook_diagnostics", "path": file_b}),
            &root_a,
            ToolRuntimeConfig::default().inline_max_bytes,
            &roots,
            &disabled_mgr,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(hook_error.text, "Hook session unavailable");

        let err_out = match run_lsp_status_inner(
            json!({ "action": "status", "path": ext_file.to_string_lossy() }),
            &root_a,
            ToolRuntimeConfig::default().inline_max_bytes,
            &roots,
            &disabled_mgr,
            None,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(err_out.is_error, "{}", err_out.text);
        assert!(
            err_out.text.contains("is outside workspace"),
            "{}",
            err_out.text
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn silent_lsp_script(dir: &Path) -> PathBuf {
        let script = dir.join("silent_diag.mjs");
        std::fs::write(
            &script,
            r#"
let buffer = Buffer.alloc(0);
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({ jsonrpc: "2.0", id: msg.id, result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1 } } });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
        )
        .expect("write silent_diag.mjs");
        script
    }

    #[tokio::test]
    async fn lsp_warmup_and_restart_distinguish_missing_and_unrecognized_paths() {
        let root = temp_test_dir("lsp-language");
        std::fs::write(root.join("README.md"), "").unwrap();
        let mgr = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let run = |args| run_lsp_status_inner(args, &root, 4096, &[], &mgr, None);
        for action in ["warmup", "restart"] {
            let missing = run(json!({"action": action})).await.unwrap_err();
            assert!(missing.text.contains("requires a language or path"));
            let unknown = run(json!({"action": action, "path": "README.md"}))
                .await
                .unwrap_err();
            assert!(unknown.text.contains("cannot infer"));
            assert!(unknown.text.contains("--path"));
            assert!(unknown.text.contains("--language"));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lsp_stop_rejects_unresolved_path_without_stopping_other_projects() {
        let root = temp_test_dir("scoped-stop");
        let ts = LspLanguage::TypeScript;
        let mgr = LspManager::with_overrides(
            3,
            Duration::from_secs(60),
            false,
            HashMap::from([(ts, silent_lsp_script(&root))]),
        );
        let mut started = Vec::new();
        for name in ["first", "second"] {
            let project = root.join(name);
            std::fs::create_dir(&project).unwrap();
            std::fs::write(project.join("tsconfig.json"), "{}").unwrap();
            std::fs::write(project.join("main.ts"), "const x = 1;").unwrap();
            started.push(mgr.warmup(&project, ts).await.unwrap().pid.unwrap());
        }
        std::fs::write(root.join("first/README.md"), "# Project").unwrap();
        let running = || {
            mgr.status_snapshot(&[])
                .servers
                .into_iter()
                .filter_map(|server| server.pid)
                .collect::<Vec<_>>()
        };
        let stop = |args| run_lsp_status_inner(args, &root, 4096, &[], &mgr, None);
        let invalid = stop(json!({"action":"stop", "path":"first/README.md"})).await;
        let after_invalid = running();
        std::fs::write(root.join("standalone.ts"), "const x = 1;").unwrap();
        let parent = mgr.warmup(&root, ts).await.unwrap().pid.unwrap();
        assert!(running().contains(&parent));
        let standalone = stop(json!({"action":"stop", "path":"standalone.ts"})).await;
        let after_standalone = running();
        let scoped = stop(json!({"action":"stop", "path":"first/main.ts"})).await;
        let after_scoped = running();
        let all = stop(json!({"action":"stop"})).await;
        let after_all = running();
        mgr.shutdown_all().await;
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(
            after_invalid, started,
            "unresolved path stopped live servers"
        );
        let error = invalid.expect_err("unknown file extension requires an explicit language");
        assert!(
            error.is_error && error.text.contains("language"),
            "{}",
            error.text
        );
        standalone.expect("stop the standalone file's own server");
        assert_eq!(
            after_standalone, started,
            "parent file stopped nested projects"
        );
        scoped.expect("stop only the project selected by the TypeScript file");
        assert_eq!(after_scoped, [started[1]]);
        all.expect("bare stop should still stop all servers");
        assert!(after_all.is_empty());
    }

    #[tokio::test]
    async fn lsp_stop_rejects_invalid_selectors_instead_of_broadening_scope() {
        let root = temp_test_dir("blank-stop");
        std::fs::create_dir(root.join("folder.ts")).unwrap();
        let mgr = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
        let stop = |args| run_lsp_status_inner(args, &root, 4096, &[], &mgr, None);
        let mut accepted = Vec::new();
        for args in [
            json!({"action":"stop","path":" "}),
            json!({"action":"stop","language":""}),
            json!({"action":"stop","path":" ", "language":"ts"}),
            json!({"action":"stop","path":null}),
            json!({"action":"stop","language":null}),
            json!({"action":"stop","path":"."}),
            json!({"action":"stop","language":"unknown"}),
            json!({"action":"stop","path":"misspelled/main.ts"}),
            json!({"action":"stop","path":"missing","language":"ts"}),
            json!({"action":"stop","path":"folder.ts"}),
        ] {
            if stop(args.clone()).await.is_ok() {
                accepted.push(args);
            }
        }
        let explicit = stop(json!({"action":"stop","path":".","language":"typescript"})).await;
        let language_only = stop(json!({"action":"stop","language":"ts"})).await;
        std::fs::remove_dir_all(root).unwrap();
        assert!(accepted.is_empty(), "accepted broader stops: {accepted:?}");
        explicit.expect("an explicit language resolves a directory target");
        language_only.expect("language-only stop remains scoped to the workspace");
    }

    #[tokio::test]
    async fn diagnostics_multi_file_shares_overall_deadline_budget() {
        let dir = temp_test_dir("shared-budget");
        std::fs::write(dir.join("tsconfig.json"), "{}").expect("tsconfig");
        let f1 = dir.join("a.ts");
        let f2 = dir.join("b.ts");
        let f3 = dir.join("c.ts");
        std::fs::write(&f1, "const a = 1;\n").expect("write a");
        std::fs::write(&f2, "const b = 2;\n").expect("write b");
        std::fs::write(&f3, "const c = 3;\n").expect("write c");

        let script = silent_lsp_script(&dir);

        let mut ov = HashMap::new();
        ov.insert(LspLanguage::TypeScript, script);
        let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

        let started = std::time::Instant::now();
        let out = match run_diagnostics_inner(
            diagnostic_args(json!({ "paths": ["a.ts", "b.ts", "c.ts"] })),
            &dir,
            (Duration::from_millis(300), Duration::from_millis(450)),
            analyzer,
            None,
            &[],
            &mgr,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        let elapsed = started.elapsed();
        assert!(!out.is_error, "{}", out.text);
        assert!(
            elapsed < Duration::from_secs(3),
            "batch exceeded shared deadline budget: {elapsed:?}"
        );
        assert!(
            out.text.contains("shared batch budget exhausted")
                || out
                    .text
                    .matches("[fallback: tree-sitter syntax only;")
                    .count()
                    == 3,
            "expected shared budget fallback across batch:\n{}",
            out.text
        );

        mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_text_for_lsp_decodes_gb18030_files() {
        let dir = temp_test_dir("gb18030-read");
        let gb_file = dir.join("cn.ts");
        let original = "const msg = \"中文GB18030内容\";\nconst oldFn = 1;\n";
        let bytes = agyrs_core::encoding::encode_text_buffer(
            original,
            agyrs_core::encoding::DetectedEncoding::Gb18030,
            false,
        );
        assert!(std::str::from_utf8(&bytes).is_err());
        std::fs::write(&gb_file, &bytes).expect("write gb18030");

        let decoded = read_text_for_lsp(&gb_file).expect("read gb18030");
        assert_eq!(decoded, original);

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
            ToolRuntimeConfig::default().inline_max_bytes,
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

        let filtered = run_lsp_status_tool(
            json!({ "action": "status", "language": "rust" }),
            &dir,
            ToolRuntimeConfig::default().inline_max_bytes,
        )
        .await;
        assert!(!filtered.is_error, "{}", filtered.text);
        let filtered_servers = filtered
            .structured_content
            .as_ref()
            .and_then(|v| v["servers"].as_array())
            .expect("filtered servers array");
        assert!(!filtered_servers.is_empty());
        assert!(
            filtered_servers
                .iter()
                .all(|s| s["language"].as_str() == Some("rust")),
            "expected only rust servers when language=rust: {filtered_servers:?}"
        );

        let clamped = run_lsp_status_tool(json!({ "action": "status" }), &dir, 128).await;
        assert!(!clamped.is_error, "{}", clamped.text);
        assert!(
            clamped.text.len() <= 128,
            "expected lsp_status output <= 128 bytes, got {}: {}",
            clamped.text.len(),
            clamped.text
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
            ToolRuntimeConfig::default().inline_max_bytes,
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("is outside workspace"), "{}", out.text);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lsp_tool_dtos_reject_unknown_fields_and_preserve_null_defaults() {
        let bytes = ToolRuntimeConfig::default().inline_max_bytes;
        let diag = diagnostic_args(json!({
            "path": " src/lib.rs ",
            "file": "   ",
            "paths": null,
            "severity": null,
            "max_results": null,
            "max_chars": null,
            "toolSummary": "Check file"
        }));
        assert_eq!(diag.paths, vec!["src/lib.rs"]);
        assert_eq!(diag.max_results, DEFAULT_LSP_RESULTS);
        assert!(diag.min_sev.is_none());
        assert!(diag.max_chars.is_none());

        let unknown_diag = parse_diagnostics_args(
            json!({ "path": "a.rs", "bogus": 1 }),
            ToolRuntimeConfig::default(),
        )
        .err()
        .expect("unknown field rejected");
        assert!(unknown_diag.is_error);
        assert!(
            unknown_diag.text.contains("unknown field"),
            "{}",
            unknown_diag.text
        );

        let bad_range = parse_diagnostics_args(
            json!({ "path": "a.rs", "max_results": 0 }),
            ToolRuntimeConfig::default(),
        )
        .err()
        .expect("range rejected");
        assert!(
            bad_range.text.contains("must be between 1 and 200"),
            "{}",
            bad_range.text
        );

        let refs = parse_semantic_refs_args(
            json!({
                "symbol": " foo ",
                "include_declaration": null,
                "max_results": null,
                "toolSummary": "Find refs"
            }),
            bytes,
        )
        .expect("semantic_refs null defaults");
        assert!(refs.include_declaration);
        assert_eq!(refs.symbol.as_deref(), Some("foo"));
        assert!(refs.max_results.is_none());

        let bad_line = parse_semantic_refs_args(json!({ "path": "a.rs", "line": 0 }), bytes)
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

    fn diagnostics_fixture() -> (PathBuf, PathBuf, LspManager) {
        let base = temp_test_dir("related-order");
        let repo = base.join("repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        std::fs::write(repo.join("tsconfig.json"), "{}").expect("tsconfig");

        let z_first = repo.join("z_first.ts");
        let a_second = repo.join("a_second.ts");
        let helper = repo.join("helper.ts");
        let secret = outside.join("secret_outside.ts");
        std::fs::write(&z_first, "const bad = 1;\n").expect("write z_first");
        std::fs::write(&a_second, "const warn = 2;\n").expect("write a_second");
        std::fs::write(&helper, "export function helper() {}\n").expect("write helper");
        std::fs::create_dir_all(repo.join("uses")).unwrap();
        std::fs::write(repo.join("uses/caller.ts"), "helper();\n").unwrap();
        std::fs::write(repo.join("uses/caller.test.ts"), "helper();\n").unwrap();
        std::fs::write(&secret, "export const hidden = 4;\n").expect("write secret");

        let helper_uri = agyrs_core::paths::path_to_file_uri(&canonicalize_best_effort(&helper))
            .expect("helper uri");
        let secret_uri = agyrs_core::paths::path_to_file_uri(&canonicalize_best_effort(&secret))
            .expect("secret uri");
        let long_note = format!("helper detail line 1\n{}", "x".repeat(200));

        let script = base.join("related_order_lsp.mjs");
        let script_body = format!(
            r#"
import fs from "node:fs";
const HELPER_URI = {helper_uri_json};
const SECRET_URI = {secret_uri_json};
const LONG_NOTE = {long_note_json};
let buffer = Buffer.alloc(0);
function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}
process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {{
      send({{
        jsonrpc: "2.0",
        id: msg.id,
        result: {{
          capabilities: {{
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            diagnosticProvider: {{ interFileDependencies: false, workspaceDiagnostics: false }},
          }},
        }},
      }});
    }} else if (msg.method === "textDocument/references") {{
      const range = {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 6 }} }};
      const uris = [SECRET_URI, HELPER_URI, new URL('uses/caller.test.ts', HELPER_URI).href,
                    new URL('uses/caller.ts', HELPER_URI).href];
      send({{ jsonrpc: "2.0", id: msg.id, result: uris.map(uri => ({{uri, range}})) }});
    }} else if (msg.method === "textDocument/diagnostic") {{
      const uri = msg.params.textDocument.uri;
      if (uri === HELPER_URI) {{
        fs.appendFileSync(new URL("z_first.ts", HELPER_URI), "const broken = ;\n");
      }}
      if (uri.endsWith("/z_first.ts")) {{
        send({{
          jsonrpc: "2.0",
          id: msg.id,
          result: {{
            kind: "full",
            items: [{{
              range: {{ start: {{ line: 0, character: 6 }}, end: {{ line: 0, character: 9 }} }},
              severity: 1,
              code: "E0502",
              source: "mock-ts",
              message: "primary line 1\nprimary line 2",
              relatedInformation: [
                {{
                  location: {{ uri: HELPER_URI, range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 6 }} }} }},
                  message: LONG_NOTE
                }},
                {{
                  location: {{ uri: SECRET_URI, range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 6 }} }} }},
                  message: "external origin note"
                }}
              ]
            }}]
          }}
        }});
      }} else {{
        send({{
          jsonrpc: "2.0",
          id: msg.id,
          result: {{
            kind: "full",
            items: [{{
              range: {{ start: {{ line: 0, character: 6 }}, end: {{ line: 0, character: 10 }} }},
              severity: 2,
              code: "W001",
              source: "mock-ts",
              message: "second file warning"
            }}]
          }}
        }});
      }}
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
            helper_uri_json = serde_json::to_string(&helper_uri).expect("json"),
            secret_uri_json = serde_json::to_string(&secret_uri).expect("json"),
            long_note_json = serde_json::to_string(&long_note).expect("json"),
        );
        std::fs::write(&script, script_body).expect("write script");

        let mut ov = HashMap::new();
        ov.insert(LspLanguage::TypeScript, script);
        let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);
        (base, repo, mgr)
    }

    #[tokio::test]
    async fn diagnostics_rechecks_large_documents_without_expanding_syntax_fallback() {
        let (base, repo, mgr) = diagnostics_fixture();
        let padding = " ".repeat(MAX_READ_BYTES_FOR_LSP as usize);
        std::fs::write(
            repo.join("z_first.ts"),
            format!("const bad = 1;\n{padding}\n"),
        )
        .expect("write file larger than the syntax-only limit");
        let query = |paths| {
            run_diagnostics_inner(
                diagnostic_args(json!({"paths": paths})),
                &repo,
                (Duration::from_secs(5), Duration::from_secs(15)),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &mgr,
            )
        };
        let fresh = query(json!(["z_first.ts"])).await;
        // The second RPC appends text to the first file. Its old semantic
        // diagnostics must be discarded, and the static read must stay bounded.
        let stale = query(json!(["z_first.ts", "helper.ts"])).await;
        mgr.shutdown_all().await;
        std::fs::remove_dir_all(base).expect("remove large diagnostics fixture");
        let fresh = fresh.expect("large file should keep its LSP response");
        assert!(
            fresh.text.contains("[semantic] [z_first.ts]"),
            "{}",
            fresh.text
        );
        assert!(fresh.text.contains("primary line 1"), "{}", fresh.text);
        let stale = stale.expect("second file should keep its LSP response");
        assert!(!stale.text.contains("primary line 1"), "{}", stale.text);
        let error = format!("exceeds {MAX_READ_BYTES_FOR_LSP} byte LSP file limit");
        assert!(stale.text.contains(&error), "{}", stale.text);
        assert!(
            stale.text.contains("[semantic] [helper.ts]"),
            "{}",
            stale.text
        );
    }

    #[tokio::test]
    async fn diagnostics_rechecks_earlier_replies_after_the_batch_finishes() {
        let (base, repo, mgr) = diagnostics_fixture();
        // The mock writes invalid syntax to z_first.ts during the second RPC.
        let out = run_diagnostics_inner(
            diagnostic_args(json!({"paths":["z_first.ts", "helper.ts"]})),
            &repo,
            (Duration::from_secs(5), Duration::from_secs(15)),
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
            &mgr,
        )
        .await
        .expect("mixed diagnostic batch");
        mgr.shutdown_all().await;
        std::fs::remove_dir_all(base).expect("remove diagnostics fixture");
        assert!(out.text.contains("[static] [z_first.ts]"), "{}", out.text);
        assert!(out.text.contains("source changed"), "{}", out.text);
        assert!(!out.text.contains("primary line 1"), "{}", out.text);
        let items = &out.structured_content.expect("structured data")["diagnostics"];
        assert_eq!(items[0]["mode"], "tree-sitter");
        assert_eq!(items[0]["path"], "z_first.ts");
        assert!(out.text.contains("[semantic] [helper.ts]"), "{}", out.text);
    }

    #[tokio::test]
    async fn diagnostics_renders_related_information_masks_external_paths_and_preserves_batch_order()
     {
        let (base, repo, mgr) = diagnostics_fixture();
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

        let out = match run_diagnostics_inner(
            diagnostic_args(json!({ "paths": ["z_first.ts", "a_second.ts"] })),
            &repo,
            (Duration::from_secs(5), Duration::from_secs(15)),
            analyzer,
            None,
            &[],
            &mgr,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(!out.is_error, "{}", out.text);

        // Input order must be preserved strictly: z_first.ts before a_second.ts.
        let z_pos = out.text.find("[z_first.ts]").expect("z_first header");
        let a_pos = out.text.find("[a_second.ts]").expect("a_second header");
        assert!(z_pos < a_pos, "batch path order drifted:\n{}", out.text);

        assert!(
            out.text.contains("primary line 1 | primary line 2"),
            "multiline diagnostic must fold cleanly:\n{}",
            out.text
        );
        assert!(
            out.text
                .contains("    related: helper.ts:1:1: helper detail line 1 | ")
                && out.text.contains("..."),
            "related helper entry should fold and truncate long message:\n{}",
            out.text
        );
        assert!(
            out.text
                .contains("    related: [external]:1:1: external origin note"),
            "out-of-workspace related path must be masked as [external]:\n{}",
            out.text
        );
        assert!(
            !out.text.contains("secret_outside.ts"),
            "external filename must not leak in text:\n{}",
            out.text
        );

        let structured = out.structured_content.expect("structured_content");
        let diags = structured["diagnostics"]
            .as_array()
            .expect("diagnostics array");
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0]["path"].as_str(), Some("z_first.ts"));
        assert_eq!(
            diags[0]["message"].as_str(),
            Some("primary line 1\nprimary line 2")
        );
        let rels = diags[0]["related"].as_array().expect("related array");
        assert_eq!(rels.len(), 2);
        assert_eq!(rels[0]["path"].as_str(), Some("helper.ts"));
        assert_eq!(rels[1]["path"].as_str(), Some("[external]"));
        assert!(
            !structured.to_string().contains("secret_outside.ts"),
            "external filename must not leak in JSON: {structured}"
        );

        assert_eq!(diags[1]["path"].as_str(), Some("a_second.ts"));
        assert!(
            diags[1].get("related").is_none(),
            "empty related must be omitted from compact JSON: {}",
            diags[1]
        );

        let query = |args| {
            run_semantic_refs_inner(
                args,
                &repo,
                ToolRuntimeConfig::default(),
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &mgr,
            )
        };
        let refs = query(json!({"path":"helper.ts", "symbol":"helper"}))
            .await
            .unwrap();
        assert!(!refs.text.contains("secret_outside.ts"), "{}", refs.text);
        let locations = &refs.structured_content.unwrap()["locations"];
        assert_eq!(locations[0]["path"], "[external]");
        assert_eq!(locations[0]["snippet"], "[external]");

        let promoted = query(json!({"paths":["helper.ts"], "symbol":"helper"}))
            .await
            .unwrap();
        assert_eq!(
            &promoted.structured_content.unwrap()["locations"],
            locations
        );
        for (mut args, expected) in [
            (json!({"paths":["uses/caller.ts"]}), "uses/caller.ts"),
            (
                json!({"path":"helper.ts", "paths":["uses/caller.ts"]}),
                "uses/caller.ts",
            ),
            (
                json!({"path":"helper.ts", "paths":["helper.ts"]}),
                "helper.ts",
            ),
            (
                json!({"path":"helper.ts", "paths":["uses"], "exclude_tests":true}),
                "uses/caller.ts",
            ),
        ] {
            args["symbol"] = json!("helper");
            args["max_results"] = json!(1);
            let out = query(args).await.unwrap();
            assert!(out.text.contains("1 reference(s)"), "{}", out.text);
            assert!(!out.text.contains("[partial]"), "{}", out.text);
            let data = out.structured_content.unwrap();
            assert_eq!(data["total"], 1);
            assert_eq!(data["locations"][0]["path"], expected);
        }
        let empty = query(json!({"path":"helper.ts", "paths":["a_second.ts"], "symbol":"helper"}))
            .await
            .unwrap();
        let data = empty.structured_content.unwrap();
        assert_eq!(data["total"], 0);
        assert_eq!(data["locations"], json!([]));

        mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn diagnostics_batch_isolates_fallback_read_errors_and_fails_when_all_unreadable() {
        let dir = temp_test_dir("batch-fallback-err");
        let valid_a = dir.join("valid_a.rs");
        let valid_b = dir.join("valid_b.rs");
        let subdir = dir.join("subdir");
        std::fs::create_dir_all(&subdir).expect("mkdir subdir");
        std::fs::write(&valid_a, "pub fn broken_a( {\n").expect("write valid_a");
        std::fs::write(&valid_b, "pub fn broken_b( {\n").expect("write valid_b");

        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        let disabled_mgr =
            LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());

        let batch = match run_diagnostics_inner(
            diagnostic_args(
                json!({ "paths": ["valid_a.rs", "missing.rs", "subdir", "valid_b.rs"] }),
            ),
            &dir,
            (Duration::from_secs(5), Duration::from_secs(5)),
            Arc::clone(&analyzer),
            None,
            &[],
            &disabled_mgr,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(!batch.is_error, "mixed batch must succeed: {}", batch.text);
        let pos_a = batch.text.find("[valid_a.rs]").expect("valid_a header");
        let pos_missing = batch
            .text
            .find("[missing.rs] [fallback error:")
            .expect("missing inline error");
        let pos_dir = batch
            .text
            .find("[subdir] [fallback error:")
            .expect("dir inline error");
        let pos_b = batch.text.find("[valid_b.rs]").expect("valid_b header");
        assert!(
            pos_a < pos_missing && pos_missing < pos_dir && pos_dir < pos_b,
            "batch order drifted:\n{}",
            batch.text
        );
        let items = batch
            .structured_content
            .as_ref()
            .and_then(|v| v["diagnostics"].as_array())
            .expect("diagnostics array");
        assert!(
            items
                .iter()
                .any(|d| d["path"] == "valid_a.rs" && d["mode"] == "tree-sitter"),
            "valid_a syntax diagnostic missing: {items:?}"
        );
        assert!(
            items
                .iter()
                .any(|d| d["path"] == "valid_b.rs" && d["mode"] == "tree-sitter"),
            "valid_b syntax diagnostic missing: {items:?}"
        );
        assert!(
            items
                .iter()
                .any(|d| d["path"] == "missing.rs" && d["mode"] == "fallback-error"),
            "missing fallback error entry missing: {items:?}"
        );
        assert!(
            items
                .iter()
                .any(|d| d["path"] == "subdir" && d["mode"] == "fallback-error"),
            "subdir fallback error entry missing: {items:?}"
        );

        // Single unreadable path (missing or directory) must still return is_error == true.
        for bad in ["missing.rs", "subdir"] {
            let single = match run_diagnostics_inner(
                diagnostic_args(json!({ "path": bad })),
                &dir,
                (Duration::from_secs(5), Duration::from_secs(5)),
                Arc::clone(&analyzer),
                None,
                &[],
                &disabled_mgr,
            )
            .await
            {
                Ok(out) | Err(out) => out,
            };
            assert!(
                single.is_error,
                "single bad path '{bad}' must error: {}",
                single.text
            );
            assert!(
                single.text.contains(&format!("[{bad}] [fallback error:")),
                "bad={bad}, text={}",
                single.text
            );
        }

        // Batch where every target fails fallback read must also return is_error == true.
        let all_bad = match run_diagnostics_inner(
            diagnostic_args(json!({ "paths": ["missing.rs", "subdir"] })),
            &dir,
            (Duration::from_secs(5), Duration::from_secs(5)),
            analyzer,
            None,
            &[],
            &disabled_mgr,
        )
        .await
        {
            Ok(out) | Err(out) => out,
        };
        assert!(
            all_bad.is_error,
            "all-bad batch must error: {}",
            all_bad.text
        );
        assert!(all_bad.text.contains("[missing.rs] [fallback error:"));
        assert!(all_bad.text.contains("[subdir] [fallback error:"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
