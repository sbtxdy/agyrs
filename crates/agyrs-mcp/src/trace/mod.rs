#[cfg(test)]
mod tests;
mod walk;

use crate::lsp_tools::{
    MAX_RESULTS_CEILING, await_with_cancel, build_allowed_roots, check_range, deserialize_lsp_args,
    inline_char_bounds, resolve_path_in_allowed_roots,
};
use agyrs_analyze::trace::{Forward, Graph, Scan, ScanOptions};
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::lang::symbol_name_eq;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::spill::report_output;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::LspManager;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MAX_DEPTH: usize = 8;
const DEFAULT_DEPTH: usize = 3;
const DEFAULT_RESULTS: usize = 40;
const CANCELLED: &str = "Cancelled while tracing calls.";

pub(crate) fn build_trace_definition(inline_max_bytes: usize) -> Value {
    let (min_chars, max_chars) = inline_char_bounds(inline_max_bytes);
    json!({
        "name": "trace",
        "title": "Trace function calls",
        "description": format!("Trace callers (reverse), callees (forward), or a path to another function (to). Static AST by default; semantic opts into lazy LSP Call Hierarchy ({inline_max_bytes}B max)."),
        "annotations": {"readOnlyHint":true, "destructiveHint":false, "idempotentHint":true, "openWorldHint":false},
        "inputSchema": {
            "type":"object", "additionalProperties":false, "required":["symbol"],
            "properties": {
                "cwd":{"type":"string","description":"Workspace root."},
                "symbol":{"type":"string","minLength":1,"description":"Function name or Type::method."},
                "path":{"type":"string","description":"Narrow symbol to this file."},
                "line":{"type":"integer","minimum":1,"description":"1-based declaration line in path."},
                "direction":{"type":"string","enum":["forward","reverse","path"],"description":"Defaults to path with to, otherwise forward."},
                "to":{"type":"string","minLength":1,"description":"Target function for path mode."},
                "to_path":{"type":"string","description":"Narrow the target to this file."},
                "to_line":{"type":"integer","minimum":1,"description":"1-based declaration line in to_path."},
                "semantic":{"type":"boolean","default":false,"description":"Augment static results with LSP Call Hierarchy."},
                "exclude_tests":{"type":"boolean","default":false,"description":"Skip test files and Rust test items."},
                "max_depth":{"type":"integer","minimum":1,"maximum":MAX_DEPTH,"default":DEFAULT_DEPTH},
                "max_results":{"type":"integer","minimum":1,"maximum":MAX_RESULTS_CEILING,"default":DEFAULT_RESULTS},
                "max_chars":{"type":"integer","minimum":min_chars,"maximum":max_chars}
            }
        }
    })
}

#[derive(Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Forward,
    Reverse,
    Path,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceArgs {
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    symbol: String,
    path: Option<String>,
    line: Option<usize>,
    direction: Option<Direction>,
    to: Option<String>,
    to_path: Option<String>,
    to_line: Option<usize>,
    max_depth: Option<usize>,
    max_results: Option<usize>,
    max_chars: Option<usize>,
    #[serde(default)]
    semantic: bool,
    #[serde(default)]
    exclude_tests: bool,
}

struct Selector {
    name: String,
    file: Option<PathBuf>,
    line: Option<usize>,
}

impl Selector {
    fn parse(
        symbol: &str,
        path: Option<&str>,
        line: Option<usize>,
        roots: &[PathBuf],
    ) -> Result<Self, String> {
        let name = symbol.trim();
        if name.is_empty() || name.len() > 1024 || name.chars().any(char::is_control) {
            return Err("Error: expected a non-empty function name.".into());
        }
        if line == Some(0) || (line.is_some() && path.is_none()) {
            return Err(
                "Error: line/to_line requires the corresponding path and is 1-based.".into(),
            );
        }
        let file = path
            .map(|raw| resolve_path_in_allowed_roots(raw, &roots[0], roots))
            .transpose()?
            .map(|(file, _)| canonicalize_best_effort(&file));
        Ok(Self {
            name: name.to_owned(),
            file,
            line,
        })
    }

    fn resolve(&self, graph: &Graph, location: &str) -> Result<usize, String> {
        let (owner, name) = self
            .name
            .rsplit_once("::")
            .or_else(|| self.name.rsplit_once('.'))
            .map_or((None, self.name.as_str()), |(owner, name)| {
                (Some(owner), name)
            });
        let choices: Vec<_> = graph
            .functions
            .iter()
            .enumerate()
            .filter_map(|(index, function)| {
                let def = &function.definition;
                (symbol_name_eq(Some(graph.sources[function.file].family), &def.name, name)
                    && owner.is_none_or(|owner| def.owner.as_deref() == Some(owner))
                    && self.line.is_none_or(|line| line == def.line)
                    && self
                        .file
                        .as_ref()
                        .is_none_or(|file| *file == graph.sources[function.file].path))
                .then_some(index)
            })
            .take(8)
            .collect();
        match choices.as_slice() {
            [only] => Ok(*only),
            [] => Err(format!(
                "[static] [partial] Function '{}' not found in scanned sources.",
                self.name
            )),
            _ => {
                let choices = choices
                    .iter()
                    .map(|index| label(graph, *index))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "[static] Ambiguous function '{}': {choices}. Specify {location}, or Type::method.",
                    self.name
                ))
            }
        }
    }
}

fn label(graph: &Graph, index: usize) -> String {
    let function = &graph.functions[index];
    let def = &function.definition;
    let name = match &def.owner {
        Some(owner) => format!("{owner}::{}", def.name),
        None => def.name.clone(),
    };
    format!(
        "{name} ({}:{})",
        graph.sources[function.file].display, def.line
    )
}

fn report_grammar_gaps(mut output: ToolOutput, graph: &Graph) -> ToolOutput {
    if graph.missing_grammars.is_empty() {
        return output;
    }
    for name in &graph.missing_grammars {
        output.text.push_str("\n[partial] ");
        output
            .text
            .push_str(&agyrs_core::lang::grammar_unavailable(name));
    }
    let mut coverage = agyrs_core::continuation::Coverage::default();
    coverage.scan_gap("missing_grammar");
    let metadata = output.structured_content.get_or_insert_with(|| json!({}));
    coverage.attach(metadata);
    metadata["complete"] = json!(false);
    metadata["missing_grammars"] = json!(graph.missing_grammars);
    output
}

struct Request {
    start: Selector,
    target: Option<Selector>,
    reverse: bool,
    semantic: bool,
    exclude_tests: bool,
    depth: usize,
    limit: usize,
    deadline: Instant,
}

impl Request {
    fn parse(args: TraceArgs, roots: &[PathBuf], deadline: Instant) -> Result<Self, String> {
        let direction = args.direction.unwrap_or(if args.to.is_some() {
            Direction::Path
        } else {
            Direction::Forward
        });
        if (direction == Direction::Path) != args.to.is_some()
            || (args.to.is_none() && (args.to_path.is_some() || args.to_line.is_some()))
        {
            return Err(
                "Error: path mode requires 'to'; omit target arguments for forward/reverse.".into(),
            );
        }
        Ok(Self {
            start: Selector::parse(&args.symbol, args.path.as_deref(), args.line, roots)?,
            target: args
                .to
                .map(|name| Selector::parse(&name, args.to_path.as_deref(), args.to_line, roots))
                .transpose()?,
            reverse: direction == Direction::Reverse,
            semantic: args.semantic,
            exclude_tests: args.exclude_tests,
            depth: check_range(args.max_depth, "max_depth", 1, MAX_DEPTH)?.unwrap_or(DEFAULT_DEPTH),
            limit: check_range(args.max_results, "max_results", 1, MAX_RESULTS_CEILING)?
                .unwrap_or(DEFAULT_RESULTS),
            deadline,
        })
    }

    async fn run(
        self,
        roots: Vec<PathBuf>,
        analyzer: Arc<dyn AstAnalyzer>,
        cancel: Option<CancellationToken>,
        manager: &LspManager,
        engine: Option<&'static agyrs_core::workspace::WorkspaceEngine>,
    ) -> Result<ToolOutput, ToolOutput> {
        let (request, graph, start, target) = spawn_rayon(move || {
            let cancelled = || cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
            let forward = !self.semantic && !self.reverse && self.target.is_none();
            let options = ScanOptions {
                forward,
                start_path: self.start.file.as_deref(),
                target_path: self
                    .target
                    .as_ref()
                    .and_then(|target| target.file.as_deref()),
                all_languages: self.semantic || self.target.is_some(),
                exclude_tests: self.exclude_tests,
            };
            let scan = Scan::prepare(
                &roots,
                analyzer.as_ref(),
                engine,
                options,
                self.deadline,
                &cancelled,
            )
            .map_err(ToolOutput::err)?;
            let resolve = |selector: &Selector, location: &str| {
                selector
                    .resolve(scan.graph(), location)
                    .map_err(|error| report_grammar_gaps(ToolOutput::err(error), scan.graph()))
            };
            let start = resolve(&self.start, "path and line")?;
            let target = self
                .target
                .as_ref()
                .map(|target| resolve(target, "to_path and to_line (--to-path and --to-line)"))
                .transpose()?;
            let forward_query = forward.then_some(Forward {
                start,
                depth: self.depth,
                limit: self.limit,
            });
            let graph = scan
                .finish_with_start(forward_query, Some(start))
                .map_err(ToolOutput::err)?;
            Ok::<_, ToolOutput>((self, graph, start, target))
        })
        .await
        .ok_or_else(|| ToolOutput::err("Trace worker failed."))??;
        walk::trace(&graph, &request, start, target, manager)
            .await
            .map(|out| report_grammar_gaps(out, &graph))
            .map_err(ToolOutput::err)
    }
}

pub(crate) async fn run_trace_tool(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
    client_workspace_roots: &[PathBuf],
) -> ToolOutput {
    let parsed: TraceArgs = match deserialize_lsp_args(args, "trace") {
        Ok(args) => args,
        Err(out) => return out,
    };
    let (min_chars, max_chars) = inline_char_bounds(cfg.inline_max_bytes);
    let chars = match check_range(parsed.max_chars, "max_chars", min_chars, max_chars) {
        Ok(limit) => limit.unwrap_or(cfg.inline_max_bytes),
        Err(err) => return ToolOutput::err(err),
    };
    let roots = build_allowed_roots(cwd, client_workspace_roots)
        .into_iter()
        .map(|path| canonicalize_best_effort(&path))
        .collect::<Vec<_>>();
    let deadline = Instant::now() + Duration::from_secs(cfg.call_timeout_secs.clamp(1, 300));
    let task = async {
        Request::parse(parsed, &roots, deadline)
            .map_err(ToolOutput::err)?
            .run(
                roots,
                analyzer,
                cancel.clone(),
                LspManager::global(),
                cfg.workspace_engine,
            )
            .await
    };
    let out = match await_with_cancel(task, cancel.as_ref(), CANCELLED).await {
        Ok(Ok(out)) => out,
        Ok(Err(out)) | Err(out) => out,
    };
    report_output("trace", cwd, cfg, chars, out, enforce_char_and_byte_budget)
}
