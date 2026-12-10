//! Lazy LSP-backed semantic tools (`rename_symbol`, `diagnostics`, `semantic_refs`, `lsp_status`)
//! with Tree-sitter fallbacks and CAS-atomic write execution via `EditServices`.

use crate::roots::sibling_workspace_roots;
use agyrs_analyze::run_symbol_refs;
use agyrs_core::args::parse_maybe_json_array;
use agyrs_core::budget::truncate_with_char_notice;
use agyrs_core::encoding::{BoundedTextRead, RequestedEncoding, read_text_file_bounded};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, resolve_checked_path};
use agyrs_core::{AstAnalyzer, OutlineSymbol, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::{LspDiagnostic, LspDiagnosticSeverity, LspLanguage, LspManager};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_READ_BYTES_FOR_LSP: u64 = 4 * 1024 * 1024;
const MAX_DIAG_PATHS: usize = 20;
const DEFAULT_DIAG_RESULTS: usize = 60;
const DEFAULT_REFS_RESULTS: usize = 60;
const MAX_RESULTS_CEILING: usize = 200;

pub(crate) fn reject_unknown(
    obj: &Map<String, Value>,
    allowed: &[&str],
    tool: &str,
) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("Error: unknown field '{key}' for {tool}."));
        }
    }
    Ok(())
}

pub(crate) fn opt_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
        Some(_) => Err(format!("Error: '{key}' must be a string.")),
    }
}

pub(crate) fn req_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    opt_str(obj, key)?.ok_or_else(|| format!("Error: '{key}' must be a non-empty string."))
}

pub(crate) fn opt_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("Error: '{key}' must be a boolean.")),
    }
}

pub(crate) fn opt_usize(
    obj: &Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<usize>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_u64().is_some() => {
            let v = usize::try_from(n.as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
            if v < min || v > max {
                return Err(format!("Error: '{key}' must be between {min} and {max}."));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("Error: '{key}' must be an integer.")),
    }
}

pub(crate) fn opt_u64(
    obj: &Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_u64().is_some() => {
            let v = n.as_u64().unwrap_or(0);
            if v < min || v > max {
                return Err(format!("Error: '{key}' must be between {min} and {max}."));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("Error: '{key}' must be an integer.")),
    }
}

pub(crate) fn read_text_for_lsp(path: &Path) -> Result<String, String> {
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

fn is_path_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let canon = canonicalize_best_effort(path);
    roots.iter().any(|root| {
        let canon_root = canonicalize_best_effort(root);
        canon == canon_root || rel_posix_under(&canon_root, &canon).is_some()
    })
}

fn owning_root<'a>(abs_file: &Path, roots: &'a [PathBuf], fallback: &'a Path) -> &'a Path {
    let canon = canonicalize_best_effort(abs_file);
    for root in roots {
        let canon_root = canonicalize_best_effort(root);
        if canon == canon_root || rel_posix_under(&canon_root, &canon).is_some() {
            return root.as_path();
        }
    }
    fallback
}

fn clamp_max_chars(text: String, max_chars: Option<usize>) -> String {
    match max_chars {
        Some(limit) if text.chars().count() > limit => truncate_with_char_notice(&text, limit),
        _ => text,
    }
}

fn utf16_col_to_byte_col(line_text: &str, utf16_col: usize) -> usize {
    let mut acc = 0usize;
    for (idx, ch) in line_text.char_indices() {
        if acc >= utf16_col {
            return idx;
        }
        let units = ch.len_utf16();
        if acc.saturating_add(units) > utf16_col {
            return idx;
        }
        acc += units;
    }
    line_text.len()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn find_symbol_word_in_line(line: &str, sym: &str) -> Option<usize> {
    if sym.is_empty() {
        return None;
    }
    let bytes = line.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(sym) {
        let idx = start + rel;
        let end = idx + sym.len();
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return Some(idx);
        }
        start = idx + 1;
    }
    None
}

fn find_outline_decl_line(symbols: &[OutlineSymbol], target: &str) -> Option<usize> {
    let short = target.rsplit("::").next().unwrap_or(target);
    let short = short.rsplit('.').next().unwrap_or(short);
    for sym in symbols {
        if sym.name == target || sym.name == short {
            return Some(sym.decl_line_or_start());
        }
        if let Some(nested) = find_outline_decl_line(&sym.children, target) {
            return Some(nested);
        }
    }
    None
}

fn identifier_at(line: &str, byte_col: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut idx = byte_col.min(bytes.len().saturating_sub(1));
    if !is_ident_byte(bytes[idx]) && idx > 0 && is_ident_byte(bytes[idx - 1]) {
        idx -= 1;
    }
    if !is_ident_byte(bytes[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some(line[start..end].to_string())
}

pub(crate) fn resolve_pos0(
    file: &Path,
    content: &str,
    line_1based: Option<usize>,
    char_0based_utf16: Option<usize>,
    symbol: Option<&str>,
    analyzer: &dyn AstAnalyzer,
) -> Result<((u32, u32), Option<String>), String> {
    let lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.is_empty() {
        return Err(format!("Error: '{}' is empty.", file.display()));
    }

    if let Some(line1) = line_1based {
        if line1 == 0 || line1 > lines.len() {
            return Err(format!(
                "Error: line {line1} out of range (1..={}) in '{}'.",
                lines.len(),
                file.display()
            ));
        }
        let line_text = lines[line1 - 1];
        let byte_col = if let Some(ch) = char_0based_utf16 {
            utf16_col_to_byte_col(line_text, ch)
        } else if let Some(sym) = symbol {
            find_symbol_word_in_line(line_text, sym).ok_or_else(|| {
                format!(
                    "Error: symbol '{sym}' not found on line {line1} of '{}'.",
                    file.display()
                )
            })?
        } else {
            line_text
                .char_indices()
                .find(|(_, c)| !c.is_whitespace())
                .map_or(0, |(idx, _)| idx)
        };
        let detected = symbol
            .map(str::to_string)
            .or_else(|| identifier_at(line_text, byte_col));
        return Ok((
            (
                u32::try_from(line1 - 1).unwrap_or(u32::MAX),
                u32::try_from(byte_col).unwrap_or(u32::MAX),
            ),
            detected,
        ));
    }

    let sym = symbol.ok_or_else(|| {
        "Error: provide either 1-based 'line' (with optional 0-based 'character') or 'symbol'."
            .to_string()
    })?;
    let ast_symbols = analyzer.extract_symbols_from_str(file, content);
    if let Some(decl_line) = find_outline_decl_line(&ast_symbols, sym)
        && decl_line >= 1
        && decl_line <= lines.len()
        && let Some(col) = find_symbol_word_in_line(lines[decl_line - 1], sym)
    {
        return Ok((
            (
                u32::try_from(decl_line - 1).unwrap_or(u32::MAX),
                u32::try_from(col).unwrap_or(u32::MAX),
            ),
            Some(sym.to_string()),
        ));
    }

    for (idx, line_text) in lines.iter().enumerate() {
        if let Some(col) = find_symbol_word_in_line(line_text, sym) {
            return Ok((
                (
                    u32::try_from(idx).unwrap_or(u32::MAX),
                    u32::try_from(col).unwrap_or(u32::MAX),
                ),
                Some(sym.to_string()),
            ));
        }
    }

    Err(format!(
        "Error: symbol '{sym}' not found in '{}'; pass explicit 1-based 'line' and 0-based 'character'.",
        file.display()
    ))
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

fn collect_diag_paths(obj: &Map<String, Value>) -> Result<Vec<String>, String> {
    let mut raw_list = Vec::new();
    if let Some(p) = opt_str(obj, "path")? {
        raw_list.push(p.to_string());
    }
    if let Some(p) = opt_str(obj, "file")? {
        raw_list.push(p.to_string());
    }
    if let Some(arr_val) = obj.get("paths").filter(|v| !v.is_null()) {
        let items = parse_maybe_json_array(Some(arr_val))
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
    _cancel: Option<CancellationToken>,
) -> ToolOutput {
    let Some(obj) = args.as_object() else {
        return ToolOutput::err("Error: diagnostics arguments must be a JSON object.");
    };
    const ALLOWED: &[&str] = &[
        "cwd",
        "path",
        "file",
        "paths",
        "severity",
        "max_results",
        "max_chars",
        "action",
    ];
    if let Err(err) = reject_unknown(obj, ALLOWED, "diagnostics") {
        return ToolOutput::err(err);
    }
    let paths = match collect_diag_paths(obj) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let min_sev = match opt_str(obj, "severity").and_then(parse_severity_filter) {
        Ok(s) => s,
        Err(e) => return ToolOutput::err(e),
    };
    let max_results = match opt_usize(obj, "max_results", 1, MAX_RESULTS_CEILING) {
        Ok(v) => v.unwrap_or(DEFAULT_DIAG_RESULTS),
        Err(e) => return ToolOutput::err(e),
    };
    let max_chars = match opt_usize(obj, "max_chars", 64, 200_000) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };

    let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 30));
    let mut lines_out = Vec::new();
    let mut json_items = Vec::new();
    let mut total_hits = 0usize;

    for raw in &paths {
        let abs = match resolve_checked_path(raw, cwd) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let rel = display_rel_path(cwd, &abs);
        match LspManager::global()
            .diagnostics_for_file(&abs, cwd, Some(timeout_budget))
            .await
        {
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
                            "path": rel,
                            "line": d.line,
                            "column": d.column,
                            "end_line": d.end_line,
                            "end_column": d.end_column,
                            "severity": d.severity.as_str(),
                            "source": d.source,
                            "code": d.code,
                            "message": d.message,
                            "mode": "lsp",
                            "server": server_name,
                        }));
                    }
                    total_hits += 1;
                }
            }
            Err(err) => {
                let source = match read_text_for_lsp(&abs) {
                    Ok(s) => s,
                    Err(e) => return ToolOutput::err(e),
                };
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
                            "path": rel,
                            "line": issue.line,
                            "column": issue.column,
                            "severity": "error",
                            "source": "tree-sitter",
                            "code": issue.kind,
                            "message": issue.snippet,
                            "mode": "tree-sitter",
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

    ToolOutput {
        text: clamp_max_chars(lines_out.join("\n"), max_chars),
        is_error: false,
        structured_content: Some(json!({
            "total": total_hits,
            "diagnostics": json_items
        })),
    }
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
    _cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    let Some(obj) = args.as_object() else {
        return ToolOutput::err("Error: semantic_refs arguments must be a JSON object.");
    };
    const ALLOWED: &[&str] = &[
        "cwd",
        "path",
        "line",
        "character",
        "symbol",
        "include_declaration",
        "max_results",
        "max_chars",
        "paths",
        "def_file",
        "exclude_tests",
        "action",
    ];
    if let Err(err) = reject_unknown(obj, ALLOWED, "semantic_refs") {
        return ToolOutput::err(err);
    }

    let raw_path = match opt_str(obj, "path") {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let line = match opt_usize(obj, "line", 1, usize::MAX) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let character = match opt_usize(obj, "character", 0, usize::MAX) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let symbol = match opt_str(obj, "symbol") {
        Ok(v) => v.map(str::to_string),
        Err(e) => return ToolOutput::err(e),
    };
    let include_decl = match opt_bool(obj, "include_declaration") {
        Ok(v) => v.unwrap_or(true),
        Err(e) => return ToolOutput::err(e),
    };
    let max_results = match opt_usize(obj, "max_results", 1, MAX_RESULTS_CEILING) {
        Ok(v) => v.unwrap_or(DEFAULT_REFS_RESULTS),
        Err(e) => return ToolOutput::err(e),
    };
    let max_chars = match opt_usize(obj, "max_chars", 64, 200_000) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };

    let sibling_roots = sibling_workspace_roots(cwd, client_workspace_roots);
    let mut allowed_roots = Vec::with_capacity(1 + sibling_roots.len());
    allowed_roots.push(cwd.to_path_buf());
    allowed_roots.extend(sibling_roots);

    let single_paths_target: Option<String> = if raw_path.is_none() {
        obj.get("paths")
            .and_then(|v| parse_maybe_json_array(Some(v)).ok())
            .filter(|arr| arr.len() == 1)
            .and_then(|arr| {
                arr[0]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    } else {
        None
    };
    let effective_path = raw_path.or(single_paths_target.as_deref());

    let mut fallback_reason = "provide 'path' for LSP semantic references".to_string();
    let mut resolved_symbol = symbol.clone();

    if let Some(path_str) = effective_path {
        let abs = match resolve_checked_path(path_str, cwd) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let boundary_root = owning_root(&abs, &allowed_roots, cwd);
        let (pos0, detected_sym) = match read_text_for_lsp(&abs).and_then(|text| {
            resolve_pos0(
                &abs,
                &text,
                line,
                character,
                symbol.as_deref(),
                analyzer.as_ref(),
            )
        }) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        if resolved_symbol.is_none() {
            resolved_symbol = detected_sym;
        }
        let timeout_budget = Duration::from_secs(cfg.call_timeout_secs.clamp(5, 30));
        match LspManager::global()
            .references_at(
                &abs,
                pos0,
                include_decl,
                boundary_root,
                Some(timeout_budget),
            )
            .await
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
                        let text_opt = file_cache
                            .entry(loc.path.clone())
                            .or_insert_with(|| read_text_for_lsp(&loc.path).ok());
                        text_opt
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
                        "path": rel,
                        "line": loc.line,
                        "column": loc.column,
                        "end_line": loc.end_line,
                        "end_column": loc.end_column,
                        "snippet": snippet,
                    }));
                }
                if total > max_results {
                    lines_out.push(format!(
                        "... truncated to {max_results} of {total} references."
                    ));
                }
                return ToolOutput {
                    text: clamp_max_chars(lines_out.join("\n"), max_chars),
                    is_error: false,
                    structured_content: Some(json!({
                        "mode": "lsp",
                        "server": server_name,
                        "total": total,
                        "locations": loc_items,
                    })),
                };
            }
            Err(err) => {
                fallback_reason = err.to_string();
            }
        }
    }

    let Some(sym) = resolved_symbol else {
        return ToolOutput::err(format!(
            "Error: LSP semantic_refs unavailable ({fallback_reason}) and no 'symbol' was provided for AST fallback."
        ));
    };

    let mut fallback_args = Map::new();
    fallback_args.insert("symbol".to_string(), Value::String(sym));
    if let Some(v) = obj.get("paths").filter(|v| !v.is_null()) {
        fallback_args.insert("paths".to_string(), v.clone());
    }
    if let Some(df) = obj
        .get("def_file")
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("path").filter(|v| !v.is_null()))
    {
        fallback_args.insert("def_file".to_string(), df.clone());
    }
    if let Some(ex) = obj.get("exclude_tests").filter(|v| !v.is_null()) {
        fallback_args.insert("exclude_tests".to_string(), ex.clone());
    }
    if let Some(mc) = max_chars {
        fallback_args.insert("max_chars".to_string(), json!(mc));
    }
    fallback_args.insert("max_results".to_string(), json!(max_results));

    let mut out = run_symbol_refs(Value::Object(fallback_args), cwd, cfg, analyzer).await;
    out.text = format!(
        "[fallback: tree-sitter symbol_refs; {fallback_reason}]\n{}",
        out.text
    );
    out
}

pub async fn run_lsp_status_tool(args: Value, cwd: &Path) -> ToolOutput {
    let Some(obj) = args.as_object() else {
        return ToolOutput::err("Error: lsp_status arguments must be a JSON object.");
    };
    const ALLOWED: &[&str] = &["cwd", "action", "language", "path"];
    if let Err(err) = reject_unknown(obj, ALLOWED, "lsp_status") {
        return ToolOutput::err(err);
    }
    let action = match opt_str(obj, "action") {
        Ok(Some(a)) => a,
        Ok(None) => "status",
        Err(e) => return ToolOutput::err(e),
    };
    let lang = match (opt_str(obj, "language"), opt_str(obj, "path")) {
        (Ok(Some(raw)), _) => match LspLanguage::from_str_name(raw) {
            Some(l) => Some(l),
            None => return ToolOutput::err(format!("Error: unknown LSP language '{raw}'.")),
        },
        (Ok(None), Ok(Some(raw_path))) => LspLanguage::from_path(Path::new(raw_path)),
        (Ok(None), Ok(None)) => None,
        (Err(e), _) | (_, Err(e)) => return ToolOutput::err(e),
    };

    let mgr = LspManager::global();
    match action {
        "status" => {}
        "warmup" => {
            let Some(l) = lang else {
                return ToolOutput::err(
                    "Error: lsp_status action 'warmup' requires 'language' or 'path'.",
                );
            };
            if let Err(e) = mgr.warmup(cwd, l).await {
                return ToolOutput::err(format!("Error: LSP warmup failed: {e}"));
            }
        }
        "restart" => {
            let Some(l) = lang else {
                return ToolOutput::err(
                    "Error: lsp_status action 'restart' requires 'language' or 'path'.",
                );
            };
            if let Err(e) = mgr.restart(cwd, l).await {
                return ToolOutput::err(format!("Error: LSP restart failed: {e}"));
            }
        }
        "stop" => {
            if let Some(l) = lang {
                mgr.stop(cwd, l).await;
            } else {
                mgr.shutdown_all().await;
            }
        }
        other => {
            return ToolOutput::err(format!(
                "Error: unknown lsp_status action '{other}' (expected status, warmup, restart, or stop)."
            ));
        }
    }

    let snap = mgr.status_snapshot(&[cwd.to_path_buf()]);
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
    ToolOutput {
        text: lines.join("\n"),
        is_error: false,
        structured_content: serde_json::to_value(&snap).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_outline::TreeSitterAstAnalyzer;

    #[tokio::test]
    async fn diagnostics_falls_back_to_tree_sitter_and_lsp_status_reports_snapshot() {
        let dir = std::env::temp_dir().join(format!("agyrs-lsp-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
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
}
