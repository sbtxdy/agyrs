//! File discovery, glob/exclude/test filtering, and dependency expansion for `pack_context`.

use crate::dep_graph::{DepDirection, expand_dep_closure, load_full_dep_graph};
use crate::workspace_io::{is_posix_path_in_dir, read_current_text, walk_repo_files};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang, is_lockfile_path, is_test_path};
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol, SkeletonMode};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub(crate) const MAX_PACK_FILE_BYTES: u64 = 512 * 1024;
const MAX_PACK_WALK_FILES: usize = 20_000;
const MIN_FALLBACK_SKELETON_BODY_BYTES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackCompressMode {
    #[default]
    None,
    Deps,
    Skeleton,
}

impl PackCompressMode {
    fn wants_skeleton(self, origin: PackOrigin) -> bool {
        match self {
            Self::None => false,
            Self::Deps => matches!(origin, PackOrigin::Dep(_)),
            Self::Skeleton => true,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Deps => "deps",
            Self::Skeleton => "skeleton",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackOrigin {
    Seed,
    Dep(usize),
}

#[derive(Debug, Clone)]
pub(crate) struct PackedFile {
    pub rel_path: String,
    pub origin: PackOrigin,
    pub lang_fence: &'static str,
    pub skeletonized: bool,
    pub body: String,
    pub fallback_skeleton: Option<String>,
    pub lines: usize,
    pub bytes: usize,
    pub tokens_est: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct SkippedFile {
    pub rel_path: String,
    pub reason: &'static str,
}

pub(crate) struct CollectResult {
    pub files: Vec<PackedFile>,
    pub skipped: Vec<SkippedFile>,
    pub total_candidates: usize,
    pub graph_scanned_files: Option<usize>,
    pub missing_grammars: BTreeSet<&'static str>,
    pub scan_truncated: bool,
    pub files_capped: bool,
}

pub(crate) fn compile_glob_set(
    patterns: &[String],
    label: &str,
) -> Result<Option<GlobSet>, String> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        let mut pat = raw.trim().replace('\\', "/");
        while let Some(rest) = pat.strip_prefix("./") {
            pat = rest.to_string();
        }
        let pat = pat.trim_matches('/');
        if pat.is_empty() {
            return Err(format!("Error: {label} glob pattern must not be empty."));
        }
        let literal_sep = pat.contains('/');
        let glob = GlobBuilder::new(pat)
            .literal_separator(literal_sep)
            .build()
            .map_err(|e| format!("Error: invalid {label} glob '{raw}': {e}"))?;
        builder.add(glob);
    }
    let set = builder
        .build()
        .map_err(|e| format!("Error: failed to build {label} glob set: {e}"))?;
    Ok(Some(set))
}

fn lang_fence_for(path: &Path) -> &'static str {
    match detect_file_lang(path) {
        Some(FileLang::Rust) => "rust",
        Some(FileLang::TypeScript) => "ts",
        Some(FileLang::Tsx) => "tsx",
        Some(FileLang::JavaScript) => "js",
        Some(FileLang::Python) => "python",
        Some(FileLang::Go) => "go",
        Some(FileLang::Java) => "java",
        Some(FileLang::C) => "c",
        Some(FileLang::Cpp) => "cpp",
        Some(FileLang::CSharp) => "csharp",
        Some(FileLang::Ruby) => "ruby",
        Some(FileLang::Php) => "php",
        Some(FileLang::Swift) => "swift",
        Some(FileLang::Kotlin) => "kotlin",
        Some(FileLang::Dart) => "dart",
        Some(FileLang::Bash) => "bash",
        Some(FileLang::PowerShell) => "powershell",
        Some(FileLang::Json) => "json",
        Some(FileLang::Toml) => "toml",
        Some(FileLang::Yaml) => "yaml",
        Some(FileLang::Html) => "html",
        Some(FileLang::Xml) => "xml",
        Some(FileLang::Batch) => "bat",
        Some(FileLang::Css) => "css",
        Some(FileLang::Sql) => "sql",
        Some(FileLang::Markdown) => "markdown",
        Some(FileLang::Vue) => "vue",
        Some(FileLang::Svelte) => "svelte",
        Some(FileLang::Astro) => "astro",
        Some(FileLang::GdScript) => "gdscript",
        Some(FileLang::Diff) => "diff",
        Some(FileLang::Makefile) => "makefile",
        Some(FileLang::Dockerfile) => "dockerfile",
        Some(FileLang::Csv) | Some(FileLang::Tsv) | None => "",
    }
}

fn format_with_line_numbers(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let width = lines.len().max(1).to_string().len();
    let mut out = String::with_capacity(text.len() + lines.len() * (width + 4));
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        use std::fmt::Write as _;
        let _ = write!(out, "{:>width$} | {line}", idx + 1);
    }
    out
}

pub(crate) fn estimate_tokens(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        // ceil(bytes / 3.8) = ceil(bytes * 5 / 19)
        (bytes.saturating_mul(5)).div_ceil(19)
    }
}

pub(crate) struct CollectPackArgs<'a> {
    pub root: &'a Path,
    pub target_dirs: &'a [String],
    pub target_files: &'a [String],
    pub git_diff_files: &'a [String],
    pub want_diff: bool,
    pub git_incomplete: bool,
    pub include_globs: Option<&'a GlobSet>,
    pub exclude_globs: Option<&'a GlobSet>,
    pub from_deps: Option<usize>,
    pub include_rdeps: bool,
    pub compress: PackCompressMode,
    pub line_numbers: bool,
    pub exclude_tests: bool,
    pub max_files: usize,
    pub ast_analyzer: &'a dyn AstAnalyzer,
    pub workspace_engine: Option<&'a WorkspaceEngine>,
    pub deadline: Instant,
}

fn build_ram_map(
    root: &Path,
    engine: Option<&WorkspaceEngine>,
) -> HashMap<String, (Arc<str>, FileFingerprint)> {
    let mut ram_map = HashMap::new();
    let Some(eng) = engine else {
        return ram_map;
    };
    let repo = eng.get_or_create_repo(root);
    if repo.root() != root {
        return ram_map;
    }
    repo.sync_if_needed(false);
    let state = repo.read_state();
    if state.initialized && state.content_loaded {
        for f in &state.files {
            if let Some(ref arc) = f.text
                && !state.has_symlinks_in_scope(&f.rel_posix)
            {
                ram_map.insert(f.rel_posix.clone(), (Arc::clone(arc), f.fingerprint));
            }
        }
    }
    ram_map
}

fn should_keep_discovered(
    rel: &str,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
    exclude_tests: bool,
) -> bool {
    if exclude_tests && is_test_path(Path::new(rel)) {
        return false;
    }
    if let Some(exc) = exclude_globs
        && exc.is_match(rel)
    {
        return false;
    }
    if let Some(inc) = include_globs
        && !inc.is_match(rel)
    {
        return false;
    }
    true
}

pub(crate) fn collect_and_pack_files(args: CollectPackArgs<'_>) -> CollectResult {
    let mut candidates: BTreeMap<String, PackOrigin> = BTreeMap::new();
    let mut scan_truncated = args.git_incomplete;

    if !args.want_diff {
        for rel in args.target_files {
            if should_keep_discovered(
                rel,
                args.include_globs,
                args.exclude_globs,
                args.exclude_tests,
            ) {
                candidates.insert(rel.clone(), PackOrigin::Seed);
            }
        }
    }

    for rel in args.git_diff_files {
        let in_scope = args.target_dirs.is_empty() && args.target_files.is_empty()
            || args.target_files.contains(rel)
            || args
                .target_dirs
                .iter()
                .any(|d| is_posix_path_in_dir(rel, d));
        if in_scope
            && should_keep_discovered(
                rel,
                args.include_globs,
                args.exclude_globs,
                args.exclude_tests,
            )
        {
            candidates.insert(rel.clone(), PackOrigin::Seed);
        }
    }

    let walk_roots: Vec<PathBuf> = if !args.want_diff && !args.target_dirs.is_empty() {
        args.target_dirs.iter().map(|d| args.root.join(d)).collect()
    } else if !args.want_diff
        && args.include_globs.is_some()
        && args.target_files.is_empty()
        && args.git_diff_files.is_empty()
    {
        vec![args.root.to_path_buf()]
    } else {
        Vec::new()
    };

    for walk_root in walk_roots {
        let walked = walk_repo_files(
            &walk_root,
            args.root,
            MAX_PACK_WALK_FILES,
            args.deadline,
            |abs, rel| {
                let _ = abs;
                should_keep_discovered(
                    rel,
                    args.include_globs,
                    args.exclude_globs,
                    args.exclude_tests,
                )
            },
        );
        scan_truncated |= walked.truncated;
        for wf in walked.files {
            candidates.entry(wf.rel_path).or_insert(PackOrigin::Seed);
        }
    }

    let mut graph_scanned_files = None;
    if let Some(depth) = args.from_deps
        && !candidates.is_empty()
    {
        let snapshot = load_full_dep_graph(
            args.root,
            args.ast_analyzer,
            args.workspace_engine,
            args.deadline,
        );
        graph_scanned_files = Some(snapshot.scanned_files);
        scan_truncated |= snapshot.scan_truncated;
        let seeds: Vec<String> = candidates.keys().cloned().collect();
        let direction = if args.include_rdeps {
            DepDirection::Both
        } else {
            DepDirection::Deps
        };
        let closure = expand_dep_closure(&seeds, direction, depth, &snapshot);
        for (dep_rel, hop) in closure {
            if args.exclude_tests && is_test_path(Path::new(&dep_rel)) {
                continue;
            }
            if let Some(exc) = args.exclude_globs
                && exc.is_match(&dep_rel)
            {
                continue;
            }
            candidates.entry(dep_rel).or_insert(PackOrigin::Dep(hop));
        }
    }

    let mut ordered: Vec<(String, PackOrigin)> = candidates.into_iter().collect();
    // Stable sort retains lexical order among discovered seeds and same-hop
    // dependencies. Explicit file arguments have priority in caller order.
    ordered.sort_by_key(|(path, origin)| match origin {
        PackOrigin::Seed => (
            0,
            args.target_files
                .iter()
                .position(|file| file == path)
                .unwrap_or(usize::MAX),
        ),
        PackOrigin::Dep(hop) => (1, *hop),
    });

    let total_candidates = ordered.len();
    let ram_map = build_ram_map(args.root, args.workspace_engine);
    let mut skipped: Vec<SkippedFile> = Vec::new();
    let mut missing_grammars = BTreeSet::new();
    let mut eligible: Vec<(String, PackOrigin)> = Vec::with_capacity(ordered.len());

    for (rel, origin) in ordered {
        let abs = args.root.join(&rel);
        if is_lockfile_path(&abs) {
            skipped.push(SkippedFile {
                rel_path: rel,
                reason: "lockfile",
            });
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&abs) {
            if !meta.is_file() {
                skipped.push(SkippedFile {
                    rel_path: rel,
                    reason: "not a regular file",
                });
                continue;
            }
            if meta.len() > MAX_PACK_FILE_BYTES {
                skipped.push(SkippedFile {
                    rel_path: rel,
                    reason: "exceeds 512 KiB limit",
                });
                continue;
            }
        }
        if args.compress.wants_skeleton(origin)
            && let Some(name) = agyrs_core::lang::missing_grammar(args.ast_analyzer, &abs)
        {
            missing_grammars.insert(name);
            skipped.push(SkippedFile {
                rel_path: rel,
                reason: "grammar unavailable in the active analyzer",
            });
            continue;
        }
        eligible.push((rel, origin));
    }

    enum PackEntryResult {
        Ok(PackedFile),
        Skip(SkippedFile),
    }

    let mut files = Vec::with_capacity(args.max_files.min(eligible.len()));
    let mut files_capped = false;
    let batch_size = args.max_files.clamp(16, 64);
    let mut iter = eligible.into_iter();

    loop {
        let batch: Vec<(String, PackOrigin)> = iter.by_ref().take(batch_size).collect();
        if batch.is_empty() {
            break;
        }
        let processed: Vec<PackEntryResult> = batch
            .into_par_iter()
            .map(|(rel, origin)| {
                let abs = args.root.join(&rel);
                let cached = ram_map.get(&rel).map(|(text, fp)| (text.as_ref(), *fp));
                let Some((raw, fp)) = read_current_text(&abs, MAX_PACK_FILE_BYTES, cached) else {
                    return PackEntryResult::Skip(SkippedFile {
                        rel_path: rel,
                        reason: "binary or unreadable",
                    });
                };
                let normalized = normalize_crlf_cow(&raw);
                let raw_lines = normalized.split('\n').count();

                let extract_pack_symbols = || -> Arc<[OutlineSymbol]> {
                    if let Some(eng) = args.workspace_engine {
                        eng.ast_cache()
                            .get_or_compute_bundle_canonical(
                                &abs,
                                fp,
                                &normalized,
                                args.ast_analyzer,
                                AstBundleRequest {
                                    symbols: true,
                                    noise_spans: false,
                                    imports: false,
                                },
                            )
                            .symbols
                            .unwrap_or_else(|| Arc::from([]))
                    } else {
                        let line_vec: Vec<&str> = normalized.split('\n').collect();
                        Arc::from(args.ast_analyzer.extract_symbols_with_lines(
                            &abs,
                            &normalized,
                            &line_vec,
                        ))
                    }
                };

                let want_skeleton = args.compress.wants_skeleton(origin);
                let (body, skeletonized, fallback_skeleton) = if want_skeleton {
                    if args.ast_analyzer.is_supported_path(&abs) {
                        let symbols_arc = extract_pack_symbols();
                        if let Some(skel) = args.ast_analyzer.render_file_skeleton(
                            &abs,
                            &normalized,
                            &symbols_arc,
                            true,
                            SkeletonMode::Signatures,
                        ) {
                            (skel, true, None)
                        } else {
                            (
                                format!("[no AST symbols extracted; {raw_lines} lines]"),
                                true,
                                None,
                            )
                        }
                    } else {
                        (format!("[non-AST file; {raw_lines} lines]"), true, None)
                    }
                } else {
                    let body = if args.line_numbers {
                        format_with_line_numbers(&normalized)
                    } else {
                        normalized.clone().into_owned()
                    };
                    let fallback_skeleton = if body.len() > MIN_FALLBACK_SKELETON_BODY_BYTES
                        && args.ast_analyzer.is_supported_path(&abs)
                    {
                        let symbols_arc = extract_pack_symbols();
                        args.ast_analyzer
                            .render_file_skeleton(
                                &abs,
                                &normalized,
                                &symbols_arc,
                                true,
                                SkeletonMode::Signatures,
                            )
                            .filter(|skel| !skel.is_empty() && skel.len() + 32 < body.len())
                    } else {
                        None
                    };
                    (body, false, fallback_skeleton)
                };

                let bytes = body.len();
                let lines = if body.is_empty() {
                    0
                } else {
                    body.split('\n').count()
                };
                PackEntryResult::Ok(PackedFile {
                    lang_fence: lang_fence_for(&abs),
                    rel_path: rel,
                    origin,
                    skeletonized,
                    body,
                    fallback_skeleton,
                    lines,
                    bytes,
                    tokens_est: estimate_tokens(bytes),
                })
            })
            .collect();

        for item in processed {
            match item {
                PackEntryResult::Ok(pf) => {
                    if files.len() < args.max_files {
                        files.push(pf);
                    } else {
                        files_capped = true;
                    }
                }
                PackEntryResult::Skip(sf) => skipped.push(sf),
            }
        }
        if files.len() >= args.max_files {
            if !files_capped && iter.next().is_some() {
                files_capped = true;
            }
            break;
        }
    }

    CollectResult {
        files,
        skipped,
        total_candidates,
        graph_scanned_files,
        missing_grammars,
        scan_truncated,
        files_capped,
    }
}
