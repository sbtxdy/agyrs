//! `repo_map` (`agyrs repo-map`): Personalized PageRank over static imports + adaptive AST skeleton map.

pub(crate) mod format;
pub(crate) mod pagerank;

pub use format::RepoMapMode;

use crate::dep_graph::{detect_dep_graph_root, infer_dep_graph_probe_start, load_full_dep_graph};
use crate::diff_impact::git::{
    list_changed_repo_files, resolve_repo_root, validate_base_and_staged_spec,
};
use crate::workspace_io::{
    compute_analyze_budget, is_posix_path_in_dir, read_bounded_text, reject_unknown_keys,
    resolve_canonical_paths, validate_checked_cwd, validate_request_paths,
};
use agyrs_core::args::{
    PathListOptions, parse_path_list, parse_strict_optional_bool, parse_strict_optional_usize,
    with_validation_example,
};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::test_base;
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{
    AstAnalyzer, AstBundleRequest, OutlineSymbol, SkeletonMode, ToolOutput, ToolRuntimeConfig,
};
use format::{RenderedMapEntry, RepoMapRenderInput, render_repo_map};
use pagerank::{RankedNode, rank_files_pagerank};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

pub const EXAMPLE_REPO_MAP: &str =
    r#"{"cwd":"C:\\path\\to\\repo","focus":["src/lib.rs"],"mode":"auto","max_files":30}"#;
pub const MAX_REPO_MAP_PATHS: usize = 20;
pub const MIN_REPO_MAP_FILES: usize = 1;
pub const MAX_REPO_MAP_FILES: usize = 100;
pub const DEFAULT_REPO_MAP_FILES: usize = 30;
const MAX_SKELETON_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize)]
pub struct RepoMapRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub focus: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub diff: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub staged: bool,
    pub mode: RepoMapMode,
    pub max_files: usize,
    pub exported_only: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exclude_tests: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

impl Default for RepoMapRequest {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            focus: Vec::new(),
            diff: false,
            base: None,
            staged: false,
            mode: RepoMapMode::Auto,
            max_files: DEFAULT_REPO_MAP_FILES,
            exported_only: true,
            exclude_tests: false,
            max_chars: None,
        }
    }
}

pub fn parse_repo_map_mode(raw: &str) -> Result<RepoMapMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(RepoMapMode::Auto),
        "signatures" => Ok(RepoMapMode::Signatures),
        "names" => Ok(RepoMapMode::Names),
        other => Err(format!(
            "Error: invalid mode '{other}' for 'repo_map' (expected 'auto', 'signatures', or 'names')."
        )),
    }
}

pub fn parse_repo_map_from_json(args: &Value) -> Result<RepoMapRequest, ToolOutput> {
    let Value::Object(obj) = args else {
        return Err(ToolOutput::err(with_validation_example(
            "Error: 'repo_map' arguments must be a JSON object.",
            EXAMPLE_REPO_MAP,
        )));
    };

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "paths",
        "focus",
        "diff",
        "base",
        "staged",
        "mode",
        "max_files",
        "exported_only",
        "exclude_tests",
        "max_chars",
    ];
    reject_unknown_keys(obj, TOP_LEVEL_KEYS, "repo_map")?;

    let paths = match obj.get("paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_path_list(
            raw,
            &PathListOptions {
                tool_name: "repo_map",
                example_json: EXAMPLE_REPO_MAP,
                fallback_advice: "supply directory or file paths.",
                max_items: MAX_REPO_MAP_PATHS,
                item_label: "path string",
            },
        )
        .map_err(ToolOutput::err)?,
    };
    let focus = match obj.get("focus") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_path_list(
            raw,
            &PathListOptions {
                tool_name: "repo_map",
                example_json: EXAMPLE_REPO_MAP,
                fallback_advice: "supply focus file or directory paths.",
                max_items: MAX_REPO_MAP_PATHS,
                item_label: "focus path string",
            },
        )
        .map_err(ToolOutput::err)?,
    };
    let explicit_diff =
        parse_strict_optional_bool(obj.get("diff"), "diff").map_err(ToolOutput::err)?;
    let base = match obj.get("base") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Some(_) => return Err(ToolOutput::err("Error: 'base' must be a git ref string.")),
    };
    let staged = parse_strict_optional_bool(obj.get("staged"), "staged")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    if explicit_diff == Some(false) && (base.is_some() || staged) {
        return Err(ToolOutput::err(
            "Error: 'base'/'staged' cannot be combined with diff=false.",
        ));
    }
    let diff = explicit_diff.unwrap_or(false) || base.is_some() || staged;
    let mode = match obj.get("mode") {
        None | Some(Value::Null) => RepoMapMode::Auto,
        Some(Value::String(s)) => parse_repo_map_mode(s).map_err(ToolOutput::err)?,
        Some(_) => {
            return Err(ToolOutput::err(
                "Error: 'mode' must be 'auto', 'signatures', or 'names'.",
            ));
        }
    };
    let max_files = parse_strict_optional_usize(obj.get("max_files"), "max_files")
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_REPO_MAP_FILES);
    let exported_only = parse_strict_optional_bool(obj.get("exported_only"), "exported_only")
        .map_err(ToolOutput::err)?
        .unwrap_or(true);
    let exclude_tests = parse_strict_optional_bool(obj.get("exclude_tests"), "exclude_tests")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let max_chars =
        parse_strict_optional_usize(obj.get("max_chars"), "max_chars").map_err(ToolOutput::err)?;

    Ok(RepoMapRequest {
        paths,
        focus,
        diff,
        base,
        staged,
        mode,
        max_files,
        exported_only,
        exclude_tests,
        max_chars,
    })
}

struct TargetFilter {
    dirs: Vec<String>,
    files: HashSet<String>,
}

impl TargetFilter {
    fn matches(&self, rel: &str) -> bool {
        if self.dirs.is_empty() && self.files.is_empty() {
            return true;
        }
        self.files.contains(rel) || self.dirs.iter().any(|d| is_posix_path_in_dir(rel, d))
    }
}

fn classify_targets(
    raw_items: &[String],
    abs_items: &[std::path::PathBuf],
    root: &Path,
    label: &str,
) -> Result<TargetFilter, ToolOutput> {
    let mut out = TargetFilter {
        dirs: Vec::new(),
        files: HashSet::new(),
    };
    for (raw, abs) in raw_items.iter().zip(abs_items) {
        let Ok(meta) = std::fs::metadata(abs) else {
            return Err(ToolOutput::err(format!(
                "Error: {label} path does not exist: {raw}"
            )));
        };
        let Some(rel) = rel_posix_under(root, abs) else {
            return Err(ToolOutput::err(format!(
                "Error: {label} path '{raw}' is outside workspace root ({}).",
                root.display()
            )));
        };
        if meta.is_dir() {
            out.dirs.push(rel);
        } else if meta.is_file() {
            out.files.insert(rel);
        } else {
            return Err(ToolOutput::err(format!(
                "Error: {label} path is not a regular file or directory: {raw}"
            )));
        }
    }
    Ok(out)
}

fn read_source_entry(
    root: &Path,
    rel_path: &str,
    ram_map: &HashMap<String, (std::path::PathBuf, Arc<str>, FileFingerprint)>,
) -> Option<(std::path::PathBuf, String, Option<FileFingerprint>)> {
    if let Some((abs, arc, fp)) = ram_map.get(rel_path) {
        return Some((abs.clone(), arc.to_string(), Some(*fp)));
    }
    let abs = root.join(rel_path);
    let text = read_bounded_text(&abs, MAX_SKELETON_FILE_BYTES)?;
    Some((abs, text, None))
}

fn collect_rendered_entries(
    nodes: &[RankedNode],
    root: &Path,
    ram_map: &HashMap<String, (std::path::PathBuf, Arc<str>, FileFingerprint)>,
    ast_analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    max_files: usize,
    exported_only: bool,
) -> Vec<RenderedMapEntry> {
    // Render in bounded batches so we find up to `max_files` non-empty skeletons without parsing every file.
    let batch_size = (max_files * 2).max(16);
    let mut collected = Vec::with_capacity(max_files);
    for chunk in nodes.chunks(batch_size) {
        let rendered_chunk: Vec<Option<RenderedMapEntry>> = chunk
            .par_iter()
            .map(|node| {
                let (abs, raw, fp) = read_source_entry(root, &node.rel_path, ram_map)?;
                let normalized = normalize_crlf_cow(&raw);
                let symbols_arc: Arc<Vec<OutlineSymbol>> = if let Some(eng) = engine
                    && let Some(fp) = fp
                {
                    eng.ast_cache()
                        .get_or_compute_bundle_canonical(
                            &abs,
                            fp,
                            &normalized,
                            ast_analyzer,
                            AstBundleRequest {
                                symbols: true,
                                noise_spans: false,
                                imports: false,
                            },
                        )
                        .symbols
                        .unwrap_or_else(|| Arc::new(Vec::new()))
                } else {
                    let lines: Vec<&str> = normalized.split('\n').collect();
                    Arc::new(ast_analyzer.extract_symbols_with_lines(&abs, &normalized, &lines))
                };
                if symbols_arc.is_empty() {
                    return None;
                }

                let sigs = ast_analyzer.render_file_skeleton(
                    &abs,
                    &normalized,
                    &symbols_arc,
                    exported_only,
                    SkeletonMode::Signatures,
                );
                let names = ast_analyzer.render_file_skeleton(
                    &abs,
                    &normalized,
                    &symbols_arc,
                    exported_only,
                    SkeletonMode::Names,
                );
                match (sigs, names) {
                    (None, None) => None,
                    (s, n) => {
                        let sigs_str = s.clone().or_else(|| n.clone()).unwrap_or_default();
                        let names_str = n.or(s).unwrap_or_default();
                        Some(RenderedMapEntry {
                            node: node.clone(),
                            signatures: sigs_str,
                            names: names_str,
                        })
                    }
                }
            })
            .collect();

        for item in rendered_chunk.into_iter().flatten() {
            collected.push(item);
            if collected.len() >= max_files {
                return collected;
            }
        }
    }
    collected
}

pub async fn run_repo_map_request(
    request: RepoMapRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let raw_paths =
        match validate_request_paths(&request.paths, MAX_REPO_MAP_PATHS, EXAMPLE_REPO_MAP, false) {
            Ok(p) => p,
            Err(err) => return err,
        };
    let raw_focus =
        match validate_request_paths(&request.focus, MAX_REPO_MAP_PATHS, EXAMPLE_REPO_MAP, false) {
            Ok(p) => p,
            Err(err) => return err,
        };
    let want_diff = request.diff || request.base.is_some() || request.staged;
    if want_diff
        && let Err(msg) = validate_base_and_staged_spec(request.base.as_deref(), request.staged)
    {
        return ToolOutput::err(msg);
    }

    let (budget, deadline) = compute_analyze_budget(&config, request.max_chars);
    let max_files = request
        .max_files
        .clamp(MIN_REPO_MAP_FILES, MAX_REPO_MAP_FILES);
    let validated_cwd = match validate_checked_cwd(base_cwd) {
        Ok(dir) => dir,
        Err(err) => return err,
    };

    let mut combined_raw = Vec::with_capacity(raw_paths.len() + raw_focus.len());
    combined_raw.extend(raw_paths.iter().cloned());
    combined_raw.extend(raw_focus.iter().cloned());
    let resolved_all = match resolve_canonical_paths(&combined_raw, &validated_cwd) {
        Ok(paths) => paths,
        Err(err) => return ToolOutput::err(err),
    };
    let probe_start = infer_dep_graph_probe_start(&validated_cwd, &combined_raw, &resolved_all);
    let root = detect_dep_graph_root(&probe_start, &resolved_all);

    let (abs_paths, abs_focus) = resolved_all.split_at(raw_paths.len());
    let scope = match classify_targets(&raw_paths, abs_paths, &root, "scope") {
        Ok(f) => f,
        Err(err) => return err,
    };
    let focus_filter = match classify_targets(&raw_focus, abs_focus, &root, "focus") {
        Ok(f) => f,
        Err(err) => return err,
    };

    let mut git_seed_rel_paths = Vec::new();
    let mut git_incomplete = false;
    if want_diff {
        let git_root = match resolve_repo_root(&root, deadline).await {
            Ok(gr) => gr,
            Err(err) => return ToolOutput::err(err),
        };
        let changed = match list_changed_repo_files(
            &git_root,
            request.base.as_deref(),
            request.staged,
            deadline,
        )
        .await
        {
            Ok(files) => files,
            Err(err) => return ToolOutput::err(err),
        };
        git_incomplete = changed.incomplete_reason.is_some();
        for rel in changed.files {
            let abs = git_root.join(&rel);
            if let Some(in_root) = rel_posix_under(&root, &abs) {
                git_seed_rel_paths.push(in_root);
            }
        }
    }

    let workspace_engine = config.workspace_engine;
    let mode = request.mode;
    let exported_only = request.exported_only;
    let exclude_tests = request.exclude_tests;

    let rendered = spawn_rayon(move || {
        let snapshot =
            load_full_dep_graph(&root, ast_analyzer.as_ref(), workspace_engine, deadline);
        let graph_files: HashSet<&str> = snapshot.all_files.iter().map(String::as_str).collect();

        let mut seeds = BTreeSet::new();
        for f in &snapshot.all_files {
            if !focus_filter.dirs.is_empty() || !focus_filter.files.is_empty() {
                let matches_focus = focus_filter.files.contains(f)
                    || focus_filter.dirs.iter().any(|d| is_posix_path_in_dir(f, d));
                if matches_focus {
                    seeds.insert(f.clone());
                }
            }
        }
        for s in git_seed_rel_paths {
            if graph_files.contains(s.as_str()) {
                seeds.insert(s);
            }
        }

        let eligible: BTreeSet<String> = snapshot
            .all_files
            .iter()
            .filter(|f| scope.matches(f))
            .filter(|f| !exclude_tests || test_base(Path::new(f.as_str())).is_none())
            .cloned()
            .collect();

        let ranked = rank_files_pagerank(&snapshot, &seeds, &eligible);

        let mut ram_map: HashMap<String, (std::path::PathBuf, Arc<str>, FileFingerprint)> =
            HashMap::new();
        if let Some(eng) = workspace_engine {
            let repo = eng.get_or_create_repo(&root);
            if repo.root() == root {
                repo.sync_if_needed(false);
                let state = repo.read_state();
                if state.initialized && !state.has_symlinks && state.content_loaded {
                    for f in &state.files {
                        if let Some(ref arc) = f.text {
                            ram_map.insert(
                                f.rel_posix.clone(),
                                (f.abs_path.clone(), Arc::clone(arc), f.fingerprint),
                            );
                        }
                    }
                }
            }
        }

        let entries = collect_rendered_entries(
            &ranked,
            &root,
            &ram_map,
            ast_analyzer.as_ref(),
            workspace_engine,
            max_files,
            exported_only,
        );

        render_repo_map(
            &RepoMapRenderInput {
                total_graph_files: snapshot.all_files.len(),
                eligible_files: eligible.len(),
                seed_count: seeds.len(),
                mode,
                exported_only,
                scan_truncated: snapshot.scan_truncated,
                git_incomplete,
                entries: &entries,
            },
            budget,
        )
    })
    .await
    .unwrap_or_else(|| "Internal error: repo_map worker panicked.".to_string());

    if rendered.starts_with("Internal error:") {
        ToolOutput::err(rendered)
    } else {
        ToolOutput::ok(rendered)
    }
}

pub async fn run_repo_map(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_repo_map_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_repo_map_request(request, base_cwd, config, ast_analyzer).await
}
