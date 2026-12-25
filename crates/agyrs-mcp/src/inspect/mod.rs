mod report;
#[cfg(test)]
mod tests;

use crate::ipc::broker::index::{Definitions, IndexClient, Lookup};
use crate::ipc::broker::{self, Semantic};
use crate::lsp_pos::inspect_position;
use crate::lsp_tools::{
    MAX_RESULTS_CEILING, await_with_cancel, build_allowed_roots, check_range, deserialize_lsp_args,
    deserialize_null_default_bool, deserialize_trimmed_opt_string, display_rel_path,
    find_owning_root, inline_char_bounds, read_text_for_lsp, resolve_path_in_allowed_roots,
};
use agyrs_analyze::inspection;
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::paths::{
    canonicalize_best_effort, join_posix, normalize_rel_posix, parent_posix, rel_posix_under,
};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::rev::content_rev;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::{LspError, LspLanguage, LspManager};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const DEFAULT_RESULTS: usize = 12;
const MAX_TIMEOUT_MS: usize = 120_000;
const CANCELLED: &str = "Cancelled while inspecting symbol.";

pub(crate) fn build_inspect_definition(inline_max_bytes: usize) -> Value {
    let (min_chars, max_chars) = inline_char_bounds(inline_max_bytes);
    json!({
        "name": "inspect",
        "title": "Inspect symbol or call site",
        "description": format!("Definition body, hover, implementations, grouped callers and Tier-1 tests via lazy LSP or labeled static fallback. Pass symbol or path + line ({inline_max_bytes}B max)."),
        "annotations": {"readOnlyHint":true, "destructiveHint":false, "idempotentHint":true, "openWorldHint":false},
        "inputSchema": {
            "type":"object", "additionalProperties":false,
            "properties": {
                "cwd":{"type":"string","description":"Workspace root."},
                "symbol":{"type":"string","description":"Exact name or Type::member; path narrows ambiguous definitions."},
                "path":{"type":"string","description":"Source file."},
                "line":{"type":"integer","minimum":1,"description":"1-based call site."},
                "character":{"type":"integer","minimum":0,"description":"0-based UTF-16 column on line."},
                "warmup":{"type":"boolean","description":"Only prewarm LSP for path; omit symbol and position."},
                "mode":{"type":"string","enum":["static","warm","auto","required"],"default":"auto","description":"static skips LSP, warm uses a ready server, required fails without semantic evidence."},
                "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS,"description":"Combined LSP startup and query budget."},
                "type_hints":{"type":"boolean","description":"Separate LSP type hints for the target scope."},
                "max_results":{"type":"integer","minimum":1,"maximum":MAX_RESULTS_CEILING,"default":DEFAULT_RESULTS},
                "max_chars":{"type":"integer","minimum":min_chars,"maximum":max_chars}
            }
        }
    })
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Static,
    Warm,
    #[default]
    Auto,
    Required,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    #[serde(default, rename = "cwd")]
    _cwd: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    symbol: Option<String>,
    #[serde(default, deserialize_with = "deserialize_trimmed_opt_string")]
    path: Option<String>,
    line: Option<usize>,
    character: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    warmup: bool,
    #[serde(default)]
    mode: Mode,
    timeout_ms: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    type_hints: bool,
    max_results: Option<usize>,
    max_chars: Option<usize>,
}

struct Target {
    path: PathBuf,
    symbol: String,
    pos: (u32, u32),
    source: String,
    mode: Mode,
    hint_lines: Option<(usize, usize)>,
    missing_grammars: Vec<String>,
}

pub(super) fn format_missing_grammars(missing: &[String]) -> String {
    missing
        .iter()
        .map(|name| agyrs_core::lang::grammar_unavailable(name))
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Clone)]
struct Context {
    index: Option<IndexClient>,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    config: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    limit: usize,
    chars: usize,
    deadline: Instant,
    cancel: Option<CancellationToken>,
}

impl Context {
    fn check(&self) -> Result<(), String> {
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CANCELLED.to_owned());
        }
        if Instant::now() >= self.deadline {
            return Err("[partial] inspect timed out; narrow the target with path.".into());
        }
        Ok(())
    }

    fn root(&self, path: &Path) -> Result<&Path, String> {
        find_owning_root(path, &self.roots).ok_or_else(|| "[partial] outside workspace".to_string())
    }

    fn unique_definition(
        &self,
        symbol: &str,
        caller: Option<&Target>,
    ) -> Result<(PathBuf, usize, Vec<String>), String> {
        let caller_lang = caller.and_then(|site| detect_file_lang(&site.path));
        let mut found = Vec::new();
        let mut incomplete = false;
        let mut missing_grammars = std::collections::BTreeSet::<String>::new();
        for root in &self.roots {
            self.check()?;
            let shared = self.index.as_ref().and_then(|index| {
                let caller_name = caller.map(|target| target.path.to_string_lossy().into_owned());
                index.lookup::<Definitions>(
                    root,
                    Lookup::Definitions {
                        symbol: symbol.into(),
                        caller_name,
                    },
                    self.deadline,
                )
            });
            if let Some(Definitions {
                rows,
                partial,
                missing_grammars: skipped,
            }) = shared
            {
                incomplete |= partial;
                missing_grammars.extend(skipped);
                for (relative, line, kind) in rows {
                    let path = canonicalize_best_effort(&root.join(relative));
                    if rel_posix_under(root, &path).is_some() {
                        found.push((path, line, kind));
                    }
                }
                continue;
            }
            let scan = inspection::definitions_with_filter(
                root,
                symbol,
                self.analyzer.as_ref(),
                self.config.workspace_engine,
                self.deadline,
                Some(&|path| caller.is_none() || inspection::compatible_source(caller_lang, path)),
            )?;
            incomplete |= scan.partial;
            missing_grammars.extend(scan.missing_grammars.into_iter().map(str::to_owned));
            for def in scan.defs {
                let path = canonicalize_best_effort(&root.join(def.rel_path));
                if self.root(&path).is_ok() {
                    found.push((path, def.start_line, def.kind));
                }
            }
        }
        let missing: Vec<String> = missing_grammars.into_iter().collect();
        if found
            .iter()
            .any(|(_, _, kind)| !matches!(kind.as_str(), "impl" | "reexport"))
        {
            found.retain(|(_, _, kind)| !matches!(kind.as_str(), "impl" | "reexport"));
        }
        found.sort();
        found.dedup();
        if incomplete {
            let suffix = if missing.is_empty() {
                String::new()
            } else {
                format!(" {}", format_missing_grammars(&missing))
            };
            return Err(format!(
                "[partial] Definition scan incomplete; specify a path to avoid ambiguity.{suffix}"
            ));
        }
        if let Some(caller) = caller.filter(|_| caller_lang == Some(FileLang::PowerShell)) {
            let root = canonicalize_best_effort(self.root(&caller.path)?);
            let caller_path = canonicalize_best_effort(&caller.path);
            if found.len() > 1
                && let Some(source) = rel_posix_under(&root, &caller_path)
            {
                let imports: std::collections::HashSet<_> = self
                    .analyzer
                    .extract_imports(&caller.path, &caller.source)
                    .into_iter()
                    .filter_map(|import| {
                        normalize_rel_posix(&join_posix(parent_posix(&source), &import.specifier))
                    })
                    .map(|path| path.to_ascii_lowercase())
                    .collect();
                let bound = |(path, _, _): &(PathBuf, usize, String)| {
                    let canon = canonicalize_best_effort(path);
                    canon == caller_path
                        || rel_posix_under(&root, &canon)
                            .is_some_and(|rel| imports.contains(&rel.to_ascii_lowercase()))
                };
                if found.iter().any(bound) {
                    found.retain(bound);
                }
            }
        }
        match found.as_slice() {
            [] if !missing.is_empty() => Err(format!(
                "[partial] No definition for '{symbol}' in scanned sources. {}",
                format_missing_grammars(&missing)
            )),
            [] => Err(format!(
                "[static] Definition of '{symbol}' not found; specify path and line."
            )),
            [(path, line, _)] => Ok((path.clone(), *line, missing)),
            _ => {
                let choices = found
                    .iter()
                    .take(8)
                    .map(|(path, line, _)| format!("{}:{line}", display_rel_path(&self.cwd, path)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let suffix = if missing.is_empty() {
                    String::new()
                } else {
                    format!(" {}", format_missing_grammars(&missing))
                };
                Err(format!(
                    "[static] Ambiguous symbol '{symbol}': {choices}. Specify path and line.{suffix}"
                ))
            }
        }
    }

    fn resolve(&self, args: InspectArgs) -> Result<Target, String> {
        let (path, missing_grammars) = match args.path.as_deref() {
            Some(raw) => (
                resolve_path_in_allowed_roots(raw, &self.cwd, &self.roots)?.0,
                Vec::new(),
            ),
            None if args.line.is_some() => return Err("Error: 'line' requires 'path'.".to_string()),
            None => {
                let (path, _, missing) = self.unique_definition(
                    args.symbol
                        .as_deref()
                        .ok_or("Error: provide 'symbol' or 'path' + 'line'.")?,
                    None,
                )?;
                (path, missing)
            }
        };
        let path = canonicalize_best_effort(&path);
        self.root(&path)?;
        if (args.mode == Mode::Static
            || args.line.is_none()
            || LspLanguage::from_path(&path).is_none())
            && let Some(name) = agyrs_core::lang::missing_grammar(self.analyzer.as_ref(), &path)
        {
            return Err(agyrs_core::lang::grammar_unavailable(name));
        }
        let source = read_text_for_lsp(&path)?;
        let (pos, symbol) = inspect_position(
            &path,
            &source,
            args.line,
            args.character,
            args.symbol.as_deref(),
            self.analyzer.as_ref(),
        )?;
        let hint_lines = args.type_hints.then(|| {
            let line = pos.0 as usize + 1;
            let symbols = self.analyzer.extract_symbols_from_str(&path, &source);
            report::hint_range(&symbols, line)
        });
        Ok(Target {
            path,
            symbol,
            pos,
            source,
            mode: args.mode,
            hint_lines,
            missing_grammars,
        })
    }

    async fn run(self, args: InspectArgs, manager: &LspManager) -> Result<report::Report, String> {
        self.check()?;
        let timeout = check_range(args.timeout_ms, "timeout_ms", 1, MAX_TIMEOUT_MS)?;
        if args.warmup {
            if matches!(args.mode, Mode::Static | Mode::Warm) || args.type_hints {
                return Err(
                    "Error: warmup requires auto or required mode and no type_hints.".into(),
                );
            }
            if args.symbol.is_some() || args.line.is_some() || args.character.is_some() {
                return Err("Error: 'warmup' accepts 'path' without a symbol or position.".into());
            }
            let file = args
                .path
                .as_deref()
                .ok_or("Error: 'warmup' requires 'path'.")?;
            let (path, root) = resolve_path_in_allowed_roots(file, &self.cwd, &self.roots)?;
            let lang = LspLanguage::from_path(&path).ok_or("Error: unsupported LSP language.")?;
            let mut budget = self.deadline.saturating_duration_since(Instant::now());
            if let Some(ms) = timeout {
                budget = budget.min(Duration::from_millis(ms as u64));
            }
            let state = tokio::time::timeout(budget, async {
                match broker::semantic(manager, root, &path, Semantic::Warmup).await {
                    Some(reply) => reply,
                    None => manager.warmup_at(&path, root, lang).await,
                }
            })
            .await
            .map_err(|_| format!("LSP warmup timed out after {}ms", budget.as_millis()))?
            .map_err(|err| format!("LSP warmup failed: {err}"))?;
            let text = format!(
                "LSP warmup: {} {:?} ({})",
                state.server_name, state.state, state.project_root
            );
            return Ok(report::Report::plain(enforce_char_and_byte_budget(
                &text,
                self.chars,
                self.config.inline_max_bytes,
            )));
        }
        if args.line == Some(0)
            || args.character.is_some() && (args.line.is_none() || args.symbol.is_some())
        {
            return Err(
                "Error: use 1-based 'line' with at most one of 'character' and 'symbol'."
                    .to_string(),
            );
        }
        let context = self.clone();
        let target = spawn_rayon(move || context.resolve(args))
            .await
            .ok_or("Target resolution failed.")??;
        self.check()?;
        let result = if target.mode == Mode::Static {
            None
        } else {
            // Leave room for the static report even when startup exhausts its budget.
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            // The manager budgets server startup and the query separately. Only
            // an explicit caller limit or the tool deadline should shorten startup.
            let budget = Duration::from_millis(timeout.unwrap_or(MAX_TIMEOUT_MS) as u64)
                .min(remaining.saturating_sub(remaining.min(Duration::from_secs(2)) / 2));
            let rev = content_rev(&target.source);
            let root = self.root(&target.path)?;
            let request = async {
                let query = Semantic::Inspect {
                    position: target.pos,
                    revision: rev.clone(),
                    budget,
                    warm_only: target.mode == Mode::Warm,
                    hint_lines: target.hint_lines,
                };
                let local = || {
                    manager.inspect_with_options(
                        &target.path,
                        (target.pos, &rev),
                        root,
                        Some(budget),
                        target.mode == Mode::Warm,
                        target.hint_lines,
                    )
                };
                match broker::semantic(manager, root, &target.path, query).await {
                    // A local write tool may have warmed this project independently.
                    Some(Err(err)) if target.mode == Mode::Warm => local().await.or(Err(err)),
                    Some(reply) => reply,
                    None => local().await,
                }
            };
            Some(
                tokio::time::timeout(budget, Box::pin(request))
                    .await
                    .unwrap_or_else(|_| {
                        Err(LspError::Timeout {
                            method: "inspect".to_owned(),
                            timeout_ms: budget.as_millis() as u64,
                        })
                    }),
            )
        };
        self.check()?;
        spawn_rayon(move || self.render_report(target, result))
            .await
            .ok_or("Inspection worker failed.")?
    }
}

pub(crate) async fn run_inspect_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    run_inspect_tool_scoped(
        args,
        cwd,
        cfg,
        analyzer,
        cancel,
        client_workspace_roots,
        "default",
    )
    .await
}

pub(crate) async fn run_inspect_tool_scoped(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
    session: &str,
) -> ToolOutput {
    let parsed: InspectArgs = match deserialize_lsp_args(args, "inspect") {
        Ok(args) => args,
        Err(err) => return err,
    };
    let limit = check_range(parsed.max_results, "max_results", 1, MAX_RESULTS_CEILING);
    let (min_chars, max_chars) = inline_char_bounds(cfg.inline_max_bytes);
    let chars = check_range(parsed.max_chars, "max_chars", min_chars, max_chars);
    let (limit, chars) = match (limit, chars) {
        (Ok(limit), Ok(chars)) => (
            limit.unwrap_or(DEFAULT_RESULTS),
            chars.unwrap_or(cfg.inline_max_bytes),
        ),
        (Err(err), _) | (_, Err(err)) => return ToolOutput::err(err),
    };
    let ctx = Context {
        index: (parsed.mode != Mode::Warm)
            .then(IndexClient::current)
            .flatten(),
        cwd: cwd.to_path_buf(),
        roots: build_allowed_roots(cwd, client_workspace_roots),
        config: cfg,
        analyzer,
        limit,
        chars,
        deadline: Instant::now() + Duration::from_secs(cfg.call_timeout_secs.clamp(1, 300)),
        cancel: cancel.clone(),
    };
    let result = await_with_cancel(
        ctx.run(parsed, LspManager::global()),
        cancel.as_ref(),
        CANCELLED,
    )
    .await;
    let mut output = match result {
        Ok(Ok(report)) => return report.into_output(session),
        Ok(Err(err)) => ToolOutput::err(err),
        Err(out) => out,
    };
    output.text = enforce_char_and_byte_budget(&output.text, chars, cfg.inline_max_bytes);
    output
}
