//! `refs` (`symbol_refs`): zero-LSP AST definition discovery + import-ranked cross-file references.

pub(crate) mod format;

use crate::dep_graph::{detect_dep_graph_root, infer_dep_graph_probe_start};
use crate::diff_impact::callers::{
    CallerHit, CallerMatchKind, CallerScanScope, CallerSource, CallerTarget, MAX_CALLER_FILE_BYTES,
    MAX_CALLER_SCAN_FILES, scan_callers_with_filter_and_cap,
};
use crate::diff_impact::callers_ctor::classify_constructor_target;
use crate::diff_impact::callers_filter::collect_rust_inline_test_ranges;
use crate::diff_impact::signature::extract_signature_fingerprint_with_lang;
use crate::symbol_query::clean_owner_segment;
pub(crate) use crate::symbol_query::{ParsedSymbolQuery, SymbolSep, parse_symbol_query};
use crate::workspace_io::{
    compute_analyze_budget, is_posix_path_in_dir, push_unique_str, read_current_text,
    reject_unknown_keys, resolve_canonical_paths, validate_checked_cwd, validate_request_path,
    validate_request_paths, walk_repo_files,
};
use agyrs_core::args::{
    PathListOptions, parse_path_list, parse_strict_optional_bool, parse_strict_optional_usize,
    with_validation_example,
};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{
    FileLang, detect_file_lang, is_code_file_for_callers, is_test_path, symbol_name_eq,
};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{FileFingerprint, TrigramQueryResult, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol, ToolOutput, ToolRuntimeConfig};
use format::{DiscoveredDef, RefsRenderInput, render_symbol_refs};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const EXAMPLE_SYMBOL_REFS: &str =
    r#"{"cwd":"C:\\path\\to\\repo","symbol":"resolve_tool_cwd","exclude_tests":true}"#;
pub const MAX_REFS_PATHS: usize = 20;
pub const MIN_REFS_RESULTS: usize = 1;
pub const MAX_REFS_RESULTS: usize = 200;
pub const DEFAULT_REFS_RESULTS: usize = 40;
const MAX_SOURCE_PATHS_HINT: usize = 24;

#[derive(Debug, Clone, serde::Serialize)]
pub struct SymbolRefsRequest {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def_file: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exclude_tests: bool,
    pub include_imports: bool,
    pub max_results: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

impl Default for SymbolRefsRequest {
    fn default() -> Self {
        Self {
            symbol: String::new(),
            def_file: None,
            paths: Vec::new(),
            exclude_tests: false,
            include_imports: true,
            max_results: DEFAULT_REFS_RESULTS,
            max_chars: None,
        }
    }
}

impl SymbolRefsRequest {
    /// Use the same path forms and limits for LSP scopes and static searches.
    pub fn parse_paths(raw: Option<&Value>) -> Result<Vec<String>, ToolOutput> {
        Self::parse_paths_for(raw, "symbol_refs", EXAMPLE_SYMBOL_REFS)
    }

    /// Report the calling semantic entry point, including its required action when routed.
    pub fn parse_semantic_paths(
        raw: Option<&Value>,
        analyze: bool,
    ) -> Result<Vec<String>, ToolOutput> {
        let example = if analyze {
            r#"{"action":"semantic_refs","symbol":"resolve_tool_cwd","paths":["src"]}"#
        } else {
            r#"{"symbol":"resolve_tool_cwd","paths":["src"]}"#
        };
        Self::parse_paths_for(raw, "semantic_refs", example)
    }

    fn parse_paths_for(
        raw: Option<&Value>,
        tool_name: &str,
        example: &str,
    ) -> Result<Vec<String>, ToolOutput> {
        let Some(raw) = raw.filter(|value| !value.is_null()) else {
            return Ok(Vec::new());
        };
        parse_path_list(
            raw,
            &PathListOptions {
                tool_name,
                example_json: example,
                fallback_advice: "supply file or directory paths.",
                max_items: MAX_REFS_PATHS,
                item_label: "path string",
            },
        )
        .map_err(ToolOutput::err)
    }

    /// Keep workspace-wide definition discovery for ranking, but only show declarations
    /// requested by the semantic query within its reference scope.
    pub async fn run_semantic_fallback(
        self,
        base_cwd: &Path,
        config: ToolRuntimeConfig,
        ast_analyzer: Arc<dyn AstAnalyzer>,
        include_declaration: bool,
    ) -> ToolOutput {
        let declarations = if include_declaration {
            DeclarationDisplay::InScope
        } else {
            DeclarationDisplay::Hidden
        };
        run_refs(self, base_cwd, config, ast_analyzer, declarations).await
    }
}

pub fn parse_symbol_refs_from_json(args: &Value) -> Result<SymbolRefsRequest, ToolOutput> {
    parse_args(args, EXAMPLE_SYMBOL_REFS)
}

pub(super) fn parse_args(args: &Value, example: &str) -> Result<SymbolRefsRequest, ToolOutput> {
    let Value::Object(obj) = args else {
        return Err(ToolOutput::err(with_validation_example(
            "Error: 'symbol_refs' arguments must be a JSON object.",
            example,
        )));
    };

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "symbol",
        "def_file",
        "paths",
        "exclude_tests",
        "include_imports",
        "max_results",
        "max_chars",
    ];
    reject_unknown_keys(obj, TOP_LEVEL_KEYS, "symbol_refs")?;

    let symbol = match obj.get("symbol") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: 'symbol' must be a non-empty string.",
                example,
            )));
        }
    };
    let def_file = match obj.get("def_file") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Some(_) => {
            return Err(ToolOutput::err(
                "Error: 'def_file' must be a file path string.",
            ));
        }
    };
    let paths = SymbolRefsRequest::parse_paths_for(obj.get("paths"), "symbol_refs", example)?;
    let exclude_tests = parse_strict_optional_bool(obj.get("exclude_tests"), "exclude_tests")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let include_imports = parse_strict_optional_bool(obj.get("include_imports"), "include_imports")
        .map_err(ToolOutput::err)?
        .unwrap_or(true);
    let max_results = parse_strict_optional_usize(obj.get("max_results"), "max_results")
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_REFS_RESULTS);
    let max_chars =
        crate::workspace_io::parse_max_chars(obj.get("max_chars")).map_err(ToolOutput::err)?;

    Ok(SymbolRefsRequest {
        symbol,
        def_file,
        paths,
        exclude_tests,
        include_imports,
        max_results,
        max_chars,
    })
}

fn extract_bare_token(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    let token = trimmed.split_whitespace().next_back().unwrap_or(trimmed);
    let token = token.rsplit("::").next().unwrap_or(token);
    let token = token.rsplit('.').next().unwrap_or(token);
    token
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
        .to_string()
}

fn ancestor_matches_owner(ancestors: &[&str], sym_name: &str, owner: &str) -> bool {
    if ancestors
        .iter()
        .any(|anc| clean_owner_segment(anc).as_deref() == Some(owner))
    {
        return true;
    }
    if let Some((prefix, _)) = sym_name
        .rsplit_once("::")
        .or_else(|| sym_name.rsplit_once('.'))
    {
        return clean_owner_segment(prefix).as_deref() == Some(owner);
    }
    if let Some(rest) = sym_name.trim().strip_prefix('(')
        && let Some((recv, _)) = rest.split_once(')')
    {
        let recv_type = recv
            .split_whitespace()
            .next_back()
            .unwrap_or(recv)
            .trim_start_matches('*');
        return clean_owner_segment(recv_type).as_deref() == Some(owner);
    }
    false
}

struct CollectDefsCtx<'a> {
    rel_path: &'a str,
    lines: &'a [&'a str],
    lang: Option<FileLang>,
    query: &'a ParsedSymbolQuery,
    inline_test_ranges: &'a [(usize, usize)],
}

fn collect_defs_recursive<'a>(
    symbols: &'a [OutlineSymbol],
    ctx: &CollectDefsCtx<'_>,
    ancestors: &mut Vec<&'a str>,
    out: &mut Vec<DiscoveredDef>,
) {
    for sym in symbols {
        let start_line = sym.start_line.max(1);
        if ctx
            .inline_test_ranges
            .iter()
            .any(|&(s, e)| start_line >= s && start_line <= e)
        {
            continue;
        }
        let qualified_name = if ancestors.is_empty() {
            sym.name.clone()
        } else {
            format!("{}::{}", ancestors.join("::"), sym.name)
        };
        let bare = extract_bare_token(&sym.name);
        let owner_ok = match ctx.query.owner.as_deref() {
            Some(owner) => ancestor_matches_owner(ancestors, &sym.name, owner),
            None => true,
        };
        if symbol_name_eq(ctx.lang, &bare, &ctx.query.bare) && owner_ok {
            let end_line = sym.end_line.max(start_line);
            let (_, sig_end_line) =
                extract_signature_fingerprint_with_lang(ctx.lines, start_line, end_line, ctx.lang);
            out.push(DiscoveredDef {
                rel_path: ctx.rel_path.to_string(),
                kind: sym.kind.clone(),
                qualified_name,
                start_line,
                end_line,
                sig_end_line: sig_end_line.max(start_line),
                exported: sym.exported,
            });
        }
        if !sym.children.is_empty() {
            ancestors.push(&sym.name);
            collect_defs_recursive(&sym.children, ctx, ancestors, out);
            ancestors.pop();
        }
    }
}

struct DefExtractCtx<'a> {
    ast_analyzer: &'a dyn AstAnalyzer,
    engine: Option<&'a WorkspaceEngine>,
    query: &'a ParsedSymbolQuery,
    exclude_tests: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct DefDiscoverOpts<'a> {
    pub(crate) max_scan_files: usize,
    pub(crate) missing_grammars: Option<&'a Mutex<BTreeSet<&'static str>>>,
    pub(crate) exclude_tests: bool,
    pub(crate) file_filter: Option<&'a (dyn Fn(&Path) -> bool + Sync)>,
}

impl Default for DefDiscoverOpts<'_> {
    fn default() -> Self {
        Self {
            max_scan_files: MAX_CALLER_SCAN_FILES,
            missing_grammars: None,
            exclude_tests: false,
            file_filter: None,
        }
    }
}

fn extract_defs_in_text(
    abs_path: &Path,
    rel_path: &str,
    raw_text: &str,
    fp: Option<FileFingerprint>,
    ctx: &DefExtractCtx<'_>,
) -> Vec<DiscoveredDef> {
    let normalized = normalize_crlf_cow(raw_text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let symbols_arc: Arc<[OutlineSymbol]> = if let Some(eng) = ctx.engine
        && let Some(fp) = fp
    {
        eng.ast_cache()
            .get_or_compute_bundle_canonical(
                abs_path,
                fp,
                &normalized,
                ctx.ast_analyzer,
                AstBundleRequest {
                    symbols: true,
                    noise_spans: false,
                    imports: false,
                },
            )
            .symbols
            .unwrap_or_else(|| Arc::from([]))
    } else {
        Arc::from(
            ctx.ast_analyzer
                .extract_symbols_with_lines(abs_path, &normalized, &lines),
        )
    };

    let lang = detect_file_lang(abs_path);
    let inline_test_ranges = if ctx.exclude_tests && lang == Some(FileLang::Rust) {
        collect_rust_inline_test_ranges(&symbols_arc, &lines)
    } else {
        Vec::new()
    };
    let mut defs = Vec::new();
    let mut ancestors = Vec::new();
    let collect_ctx = CollectDefsCtx {
        rel_path,
        lines: &lines,
        lang,
        query: ctx.query,
        inline_test_ranges: &inline_test_ranges,
    };
    collect_defs_recursive(&symbols_arc, &collect_ctx, &mut ancestors, &mut defs);
    defs
}

struct DefCandidateFile {
    rel_path: String,
    abs_path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    ram_text: Option<Arc<str>>,
}

pub(crate) fn discover_definitions(
    root: &Path,
    explicit_def: Option<(&Path, &str)>,
    query: &ParsedSymbolQuery,
    ast_analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    exclude_tests: bool,
) -> (Vec<DiscoveredDef>, bool, BTreeSet<&'static str>) {
    let missing = Mutex::default();
    let (defs, truncated) = discover_definitions_with_cap(
        root,
        explicit_def,
        query,
        ast_analyzer,
        engine,
        deadline,
        DefDiscoverOpts {
            exclude_tests,
            missing_grammars: Some(&missing),
            ..Default::default()
        },
    );
    (defs, truncated, missing.into_inner())
}

pub(crate) fn discover_definitions_with_cap(
    root: &Path,
    explicit_def: Option<(&Path, &str)>,
    query: &ParsedSymbolQuery,
    ast_analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    opts: DefDiscoverOpts<'_>,
) -> (Vec<DiscoveredDef>, bool) {
    let max_scan_files = opts.max_scan_files;
    let exclude_tests = opts.exclude_tests;
    let extract_ctx = DefExtractCtx {
        ast_analyzer,
        engine,
        query,
        exclude_tests,
    };
    if let Some((def_abs, def_rel)) = explicit_def {
        let cached = engine.and_then(|eng| {
            let repo = eng.get_or_create_repo(root);
            if repo.root() != root {
                return None;
            }
            repo.sync_if_needed(false);
            let state = repo.read_state();
            if state.has_symlinks_in_scope(def_rel) {
                return None;
            }
            let idx = *state.path_to_idx.get(def_rel)?;
            let f = &state.files[idx];
            Some((f.text.clone()?, f.fingerprint))
        });
        let cached = cached.as_ref().map(|(text, fp)| (text.as_ref(), *fp));
        let Some((text, fp)) = read_current_text(def_abs, MAX_CALLER_FILE_BYTES, cached) else {
            return (Vec::new(), true);
        };
        let mut defs = extract_defs_in_text(def_abs, def_rel, &text, Some(fp), &extract_ctx);
        defs.sort_by(|a, b| {
            (!a.exported)
                .cmp(&!b.exported)
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        return (defs, false);
    }

    // Only eligible sources can consume the scan budget or make discovery incomplete.
    let is_candidate = |abs: &Path, rel: &str| {
        if !is_code_file_for_callers(abs)
            || (exclude_tests && is_test_path(Path::new(rel)))
            || opts.file_filter.is_some_and(|accept| !accept(abs))
        {
            return false;
        }
        if ast_analyzer.is_supported_path(abs) {
            return true;
        }
        if let Some(missing) = opts.missing_grammars
            && let Some(name) = agyrs_core::lang::missing_grammar(ast_analyzer, abs)
        {
            missing.lock().insert(name);
        }
        false
    };
    let mut defs_truncated = false;
    let mut candidates: Option<Vec<DefCandidateFile>> = None;
    if let Some(eng) = engine {
        let repo = eng.get_or_create_repo(root);
        if repo.root() == root {
            repo.sync_if_needed(true);
            let state = repo.read_state();
            if state.initialized
                && !state.has_symlinks
                && !state.catalog_truncated
                && state.content_loaded
                && !state.content_partial
            {
                let mut eligible: Vec<usize> = Vec::new();
                for (idx, f) in state.files.iter().enumerate() {
                    if is_candidate(&f.abs_path, &f.rel_posix) {
                        if eligible.len() >= max_scan_files {
                            defs_truncated = true;
                            break;
                        }
                        // The trigram filter cannot account for a missing or oversized source.
                        if f.fingerprint.len > MAX_CALLER_FILE_BYTES || f.text.is_none() {
                            defs_truncated = true;
                            continue;
                        }
                        eligible.push(idx);
                    }
                }
                let picked = if let Some(ref tri) = state.trigrams {
                    match tri.query_any_literals(&[query.bare.as_str()], false) {
                        TrigramQueryResult::Candidates(ids) => {
                            let set: HashSet<usize> = eligible.into_iter().collect();
                            ids.into_iter()
                                .filter_map(|id| state.id_to_idx.get(&id).copied())
                                .filter(|idx| set.contains(idx))
                                .collect()
                        }
                        TrigramQueryResult::All => eligible,
                    }
                } else {
                    eligible
                };
                candidates = Some(
                    picked
                        .into_iter()
                        .map(|idx| {
                            let f = &state.files[idx];
                            DefCandidateFile {
                                rel_path: f.rel_posix.clone(),
                                abs_path: f.abs_path.clone(),
                                fingerprint: Some(f.fingerprint),
                                ram_text: f.text.clone(),
                            }
                        })
                        .collect(),
                );
            }
        }
    }

    let files = candidates.unwrap_or_else(|| {
        let walked = walk_repo_files(root, root, max_scan_files, deadline, is_candidate);
        defs_truncated |= walked.truncated;
        walked
            .files
            .into_iter()
            .map(|wf| DefCandidateFile {
                rel_path: wf.rel_path,
                abs_path: wf.abs_path,
                fingerprint: None,
                ram_text: None,
            })
            .collect()
    });

    let incomplete = AtomicBool::new(false);
    let ps_pattern = regex::RegexBuilder::new(&regex::escape(&query.bare))
        .case_insensitive(true)
        .build()
        .ok();
    let mut defs: Vec<DiscoveredDef> = files
        .par_iter()
        .filter_map(|f| {
            if Instant::now() >= deadline {
                incomplete.store(true, Ordering::Relaxed);
                return None;
            }
            let cached = f.ram_text.as_deref().zip(f.fingerprint);
            let Some((raw, fp)) = read_current_text(&f.abs_path, MAX_CALLER_FILE_BYTES, cached)
            else {
                incomplete.store(true, Ordering::Relaxed);
                return None;
            };
            if !raw.contains(&query.bare)
                && !(detect_file_lang(&f.abs_path) == Some(FileLang::PowerShell)
                    && ps_pattern
                        .as_ref()
                        .is_none_or(|pattern| pattern.is_match(&raw)))
            {
                return None;
            }
            if let Some(ref owner) = query.owner
                && !raw.contains(owner)
            {
                return None;
            }
            let found =
                extract_defs_in_text(&f.abs_path, &f.rel_path, &raw, Some(fp), &extract_ctx);
            (!found.is_empty()).then_some(found)
        })
        .flatten()
        .collect();
    defs_truncated |= incomplete.load(Ordering::Relaxed);

    defs.sort_by(|a, b| {
        (!a.exported)
            .cmp(&!b.exported)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    (defs, defs_truncated)
}

fn infer_ctor_target(
    query: &ParsedSymbolQuery,
    explicit_def_path: Option<&Path>,
    defs: &[DiscoveredDef],
) -> Option<(String, CallerMatchKind)> {
    let owner = query.owner.as_deref()?;
    let lang = explicit_def_path
        .and_then(detect_file_lang)
        .or_else(|| {
            defs.first()
                .and_then(|d| detect_file_lang(Path::new(&d.rel_path)))
        })
        .or(match (query.sep, query.bare.as_str()) {
            (Some(SymbolSep::ColonColon), "new") => Some(FileLang::Rust),
            (Some(SymbolSep::Dot), "constructor") => Some(FileLang::TypeScript),
            (Some(SymbolSep::Dot), "__init__") => Some(FileLang::Python),
            _ => None,
        });
    let (_, display_name, match_kind) =
        classify_constructor_target(&format!("{owner}::{}", query.bare), &query.bare, lang)?;
    Some((display_name, match_kind))
}

fn snippet_owner_rank(snippet: &str, owner: Option<&str>) -> u8 {
    let Some(owner) = owner else {
        return 0;
    };
    if snippet.contains(owner) {
        0
    } else if snippet.contains("self.") || snippet.contains("Self::") || snippet.contains("this.") {
        1
    } else {
        2
    }
}

struct ScopeFilter {
    dirs: Vec<String>,
    files: HashSet<String>,
}

impl ScopeFilter {
    fn matches(&self, rel: &str) -> bool {
        if self.dirs.is_empty() && self.files.is_empty() {
            return true;
        }
        self.files.contains(rel) || self.dirs.iter().any(|d| is_posix_path_in_dir(rel, d))
    }
}

pub async fn run_symbol_refs_request(
    request: SymbolRefsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    run_refs(
        request,
        base_cwd,
        config,
        ast_analyzer,
        DeclarationDisplay::All,
    )
    .await
}

enum DeclarationDisplay {
    All,
    InScope,
    Hidden,
}

async fn run_refs(
    request: SymbolRefsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    declarations: DeclarationDisplay,
) -> ToolOutput {
    let query = match parse_symbol_query(&request.symbol) {
        Ok(q) => q,
        Err(msg) => return ToolOutput::err(msg),
    };
    let raw_paths =
        match validate_request_paths(&request.paths, MAX_REFS_PATHS, EXAMPLE_SYMBOL_REFS, false) {
            Ok(p) => p,
            Err(err) => return err,
        };
    let raw_def_file = match request.def_file.as_deref().map(str::trim) {
        Some(df) if !df.is_empty() => {
            match validate_request_path(df, "def_file", EXAMPLE_SYMBOL_REFS) {
                Ok(path) => Some(path),
                Err(err) => return err,
            }
        }
        _ => None,
    };

    let (budget, deadline) = compute_analyze_budget(&config, request.max_chars);
    let max_results = request
        .max_results
        .clamp(MIN_REFS_RESULTS, MAX_REFS_RESULTS);
    let validated_cwd = match validate_checked_cwd(base_cwd) {
        Ok(dir) => dir,
        Err(err) => return err,
    };

    let mut combined_raw =
        Vec::with_capacity(raw_paths.len() + usize::from(raw_def_file.is_some()));
    if let Some(ref df) = raw_def_file {
        combined_raw.push(df.clone());
    }
    combined_raw.extend(raw_paths.iter().cloned());

    let resolved_all = match resolve_canonical_paths(&combined_raw, &validated_cwd) {
        Ok(paths) => paths,
        Err(err) => return ToolOutput::err(err),
    };
    let probe_start = infer_dep_graph_probe_start(&validated_cwd, &combined_raw, &resolved_all);
    let root = detect_dep_graph_root(&probe_start, &resolved_all);

    let mut iter = resolved_all.into_iter();
    let explicit_def = if let Some(ref raw_df) = raw_def_file {
        let abs = iter.next().unwrap_or_default();
        if !abs.is_file() {
            return ToolOutput::err(format!(
                "Error: 'def_file' does not exist or is not a file: {raw_df}"
            ));
        }
        let Some(rel) = rel_posix_under(&root, &abs) else {
            return ToolOutput::err(format!(
                "Error: 'def_file' ({raw_df}) is outside workspace root ({}).",
                root.display()
            ));
        };
        if let Some(name) = agyrs_core::lang::missing_grammar(ast_analyzer.as_ref(), &abs) {
            return ToolOutput::err(agyrs_core::lang::grammar_unavailable(name));
        }
        Some((abs, rel))
    } else {
        None
    };

    let mut scope = ScopeFilter {
        dirs: Vec::new(),
        files: HashSet::new(),
    };
    for (raw, abs) in raw_paths.iter().zip(iter) {
        let Ok(meta) = std::fs::metadata(&abs) else {
            return ToolOutput::err(format!("Error: path does not exist: {raw}"));
        };
        let Some(rel) = rel_posix_under(&root, &abs) else {
            return ToolOutput::err(format!(
                "Error: path '{raw}' is outside workspace root ({}).",
                root.display()
            ));
        };
        if meta.is_dir() {
            scope.dirs.push(rel);
        } else if meta.is_file() {
            scope.files.insert(rel);
        } else {
            return ToolOutput::err(format!(
                "Error: path is not a regular file or directory: {raw}"
            ));
        }
    }

    let scope_note = if !raw_paths.is_empty() && request.exclude_tests {
        Some("scoped + tests excluded".to_string())
    } else if !raw_paths.is_empty() {
        Some("scoped".to_string())
    } else if request.exclude_tests {
        Some("tests excluded".to_string())
    } else {
        None
    };

    let workspace_engine = config.workspace_engine;
    let display_symbol = request.symbol.trim().to_string();
    let exclude_tests = request.exclude_tests;
    let include_imports = request.include_imports;

    spawn_rayon(move || {
        let def_refs = explicit_def
            .as_ref()
            .map(|(abs, rel)| (abs.as_path(), rel.as_str()));
        let (mut defs, defs_truncated, mut missing) = discover_definitions(
            &root,
            def_refs,
            &query,
            ast_analyzer.as_ref(),
            workspace_engine,
            deadline,
            exclude_tests,
        );

        let mut source_paths: Vec<String> = Vec::new();
        if let Some((_, ref def_rel)) = explicit_def {
            push_unique_str(&mut source_paths, def_rel.clone());
        }
        for def in &defs {
            if source_paths.len() < MAX_SOURCE_PATHS_HINT {
                push_unique_str(&mut source_paths, def.rel_path.clone());
            }
        }
        let def_exclusions: Vec<(String, usize, usize)> = defs
            .iter()
            .map(|d| (d.rel_path.clone(), d.start_line, d.sig_end_line))
            .collect();

        let (display_name, match_kind) = match infer_ctor_target(
            &query,
            explicit_def.as_ref().map(|(p, _)| p.as_path()),
            &defs,
        ) {
            Some((ctor_disp, kind)) => (ctor_disp, kind),
            None if !defs.is_empty()
                && defs.iter().all(|d| {
                    d.kind == "fn" && d.rel_path.ends_with(".rs") && d.qualified_name == query.bare
                }) =>
            {
                (display_symbol, CallerMatchKind::Call { free: true })
            }
            None => (display_symbol, CallerMatchKind::BareIdent),
        };

        let target = CallerTarget {
            display_name: display_name.clone(),
            bare_name: query.bare.clone(),
            match_kind: match_kind.clone(),
            exported: defs.iter().any(|d| d.exported),
            source_paths,
            def_exclusions,
            qualified_owner: query.owner.clone(),
        };

        let file_filter =
            |rel: &str| scope.matches(rel) && (!exclude_tests || !is_test_path(Path::new(rel)));
        let crate::diff_impact::callers::CallerScanResult {
            mut reports,
            truncated: scan_truncated,
            missing_grammars,
            ..
        } = scan_callers_with_filter_and_cap(
            &root,
            &[target],
            usize::MAX,
            ast_analyzer.as_ref(),
            CallerSource::Workspace(workspace_engine),
            deadline,
            CallerScanScope {
                file_filter: Some(&file_filter),
                max_scan_files: MAX_CALLER_SCAN_FILES,
                exclude_inline_tests: exclude_tests,
                evidence_for: def_refs
                    .filter(|_| include_imports && matches!(declarations, DeclarationDisplay::All))
                    .map(|(_, path)| path),
            },
        );
        missing.extend(missing_grammars);
        let scope_note = if missing.is_empty() {
            scope_note
        } else {
            let notes = missing
                .iter()
                .map(|name| agyrs_core::lang::grammar_unavailable(name));
            Some(notes.chain(scope_note).collect::<Vec<_>>().join(", "))
        };
        let report = reports.pop();
        let mut hits: Vec<CallerHit> = report
            .map(|r| r.hits)
            .unwrap_or_default()
            .into_iter()
            .filter(|h| include_imports || h.priority < 2)
            .collect();

        let owner_for_rank = (match_kind == CallerMatchKind::BareIdent)
            .then_some(query.owner.as_deref())
            .flatten();
        hits.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| {
                    snippet_owner_rank(&a.snippet, owner_for_rank)
                        .cmp(&snippet_owner_rank(&b.snippet, owner_for_rank))
                })
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.line.cmp(&b.line))
        });

        let total_hits = hits.len();
        let results_capped = total_hits > max_results;
        hits.truncate(max_results);

        let displayed_defs = match declarations {
            DeclarationDisplay::All => {
                // A pinned test definition can guide ranking even when its path is hidden.
                let hidden =
                    exclude_tests && def_refs.is_some_and(|(_, rel)| is_test_path(Path::new(rel)));
                (!hidden).then_some(defs.as_slice())
            }
            DeclarationDisplay::InScope => {
                defs.retain(|def| file_filter(&def.rel_path));
                (!defs.is_empty() || scope_note.is_none()).then_some(defs.as_slice())
            }
            DeclarationDisplay::Hidden => None,
        };
        let mut rendered = render_symbol_refs(
            &RefsRenderInput {
                display_name: &display_name,
                defs: displayed_defs,
                hits: &hits,
                total_hits,
                include_imports,
                scan_truncated: scan_truncated || defs_truncated,
                results_capped,
                scope_note: scope_note.as_deref(),
            },
            budget,
        );
        if !missing.is_empty() {
            rendered.coverage.scan_gap("missing_grammar");
        }
        rendered.into_output()
    })
    .await
    .unwrap_or_else(|| ToolOutput::err("Internal error: symbol_refs worker panicked."))
}

pub async fn run_symbol_refs(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_symbol_refs_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_symbol_refs_request(request, base_cwd, config, ast_analyzer).await
}
