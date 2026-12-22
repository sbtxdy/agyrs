//! Concurrent cross-file caller scan and AST noise filtering for `diff_impact`.

use super::caller_locals::RustLocals;
use super::callers_ctor::{
    SecondaryScanInput, file_may_have_secondary_ctor_caller, is_js_ts_lang,
    is_target_lang_compatible, scan_secondary_ctor_callers, target_regex_pattern,
};
use super::callers_filter::{
    MethodDeclarations, Occurrence, PowerShellTargets, collect_rust_inline_test_ranges,
    expand_one_hop_barrels, is_def_exclusion, is_non_prod_caller_path, line_in_ranges,
};
use crate::dep_graph::resolve::ImportResolver;
use crate::identity::{Bindings, SiteKind};
pub(super) use crate::symbol_query::{is_ident_char, is_valid_ident_chars};
use crate::workspace_io::{read_current_text, walk_repo_files};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{
    FileLang, detect_file_lang, is_code_file_for_callers, powershell_command_name,
};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileFingerprint, SyncedCatalog, TrigramQueryResult, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest};
use rayon::prelude::*;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Instant;

pub(crate) const MAX_CALLER_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) use crate::workspace_io::MAX_CALLER_SCAN_FILES;
pub(crate) const MAX_CALLER_SCAN_SYMBOLS: usize = 24;
pub(super) const MAX_SNIPPET_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallerMatchKind {
    BareIdent,
    Call { free: bool },
    RustNew { type_name: String },
    PythonInit { class_name: String },
    NewConstructor { class_name: String },
}

#[derive(Debug, Clone)]
pub(crate) struct CallerTarget {
    pub display_name: String,
    pub bare_name: String,
    pub match_kind: CallerMatchKind,
    pub exported: bool,
    pub source_paths: Vec<String>,
    pub def_exclusions: Vec<(String, usize, usize)>,
    pub qualified_owner: Option<String>,
}

impl CallerTarget {
    pub(super) fn trigger_literal(&self) -> &str {
        match &self.match_kind {
            CallerMatchKind::BareIdent | CallerMatchKind::Call { .. } => {
                powershell_command_name(&self.bare_name)
            }
            CallerMatchKind::RustNew { type_name } => type_name,
            CallerMatchKind::PythonInit { class_name }
            | CallerMatchKind::NewConstructor { class_name } => class_name,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CallerHit {
    pub rel_path: String,
    pub line: usize,
    pub snippet: String,
    /// 0 = confirmed importer + usage, 1 = other file + usage,
    /// 2 = confirmed importer + import line, 3 = other file + import line.
    pub priority: u8,
    pub kind: SiteKind,
}

pub(crate) struct CallerReport {
    pub display_name: String,
    pub hits: Vec<CallerHit>,
    pub total_hits: usize,
    pub total_use_hits: usize,
}

pub(super) fn has_ident_boundary_before(prefix: &str) -> bool {
    !prefix.chars().next_back().is_some_and(is_ident_char)
}

pub(super) fn call_suffix(rest: &str) -> bool {
    let rest = rest.trim_start();
    if rest.starts_with('(') {
        return true;
    }
    let args = rest.strip_prefix("::").map_or(rest, str::trim_start);
    let (open, close) = match args.as_bytes().first() {
        Some(b'<') => (b'<', b'>'),
        Some(b'[') => (b'[', b']'),
        _ => return false,
    };
    let mut depth = 0;
    for (index, byte) in args.bytes().enumerate() {
        if byte == open {
            depth += 1;
        } else if byte == close
            && !(close == b'>' && matches!(args.as_bytes()[index - 1], b'-' | b'='))
        {
            depth -= 1;
            if depth == 0 {
                return args[index + 1..].trim_start().starts_with('(');
            }
        }
    }
    false
}

pub(crate) fn line_calls_symbol(line: &str, symbol: &str) -> bool {
    line.match_indices(symbol).any(|(pos, _)| {
        has_ident_boundary_before(&line[..pos]) && call_suffix(&line[pos + symbol.len()..])
    })
}

fn is_python_class_def_at(line: &str, match_start: usize) -> bool {
    line[..match_start]
        .trim_end()
        .strip_suffix("class")
        .is_some_and(has_ident_boundary_before)
}

pub(super) fn overlaps_noise(
    line_noise: Option<&Vec<(usize, usize)>>,
    start: usize,
    end: usize,
) -> bool {
    line_noise.is_some_and(|spans| spans.iter().any(|&(s, e)| s < end && start < e))
}

fn is_resolver_manifest_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("tsconfig.json")
                || name.eq_ignore_ascii_case("jsconfig.json")
                || matches!(
                    name,
                    "go.mod" | "Cargo.toml" | "pyproject.toml" | "setup.py" | "setup.cfg"
                )
        })
}

struct CallerScanFile {
    rel_path: String,
    abs_path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    ram_text: Option<Arc<str>>,
}

pub(crate) enum CallerSource<'a> {
    Workspace(Option<&'a WorkspaceEngine>),
    WorkspaceForChecks(Option<&'a WorkspaceEngine>),
    /// All files are from the same Git version or in-memory patch preview.
    Snapshot {
        files: Vec<(String, String)>,
        partial: bool,
    },
}

#[derive(Default)]
pub(crate) struct CallerScanResult {
    pub reports: Vec<CallerReport>,
    pub synced_catalog: Option<SyncedCatalog>,
    pub truncated: bool,
    pub stale_ram_detected: bool,
    pub missing_grammars: BTreeSet<&'static str>,
}

pub(super) fn read_caller_text<'a>(
    path: &Path,
    cached: Option<(&'a str, FileFingerprint)>,
    stale: &AtomicBool,
) -> Option<(Cow<'a, str>, FileFingerprint)> {
    let live = read_current_text(path, MAX_CALLER_FILE_BYTES, cached);
    if cached.is_some() && !matches!(live, Some((Cow::Borrowed(_), _))) {
        stale.store(true, Ordering::Relaxed);
    }
    live
}

pub(crate) fn scan_callers(
    repo_root: &Path,
    targets: &[CallerTarget],
    max_callers_per_symbol: usize,
    ast_analyzer: &dyn AstAnalyzer,
    source: CallerSource<'_>,
    deadline: Instant,
) -> CallerScanResult {
    scan(
        repo_root,
        targets,
        max_callers_per_symbol,
        ast_analyzer,
        source,
        deadline,
        ScanMode::Impact,
    )
}

pub(crate) struct CallerScanScope<'a> {
    pub file_filter: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
    pub max_scan_files: usize,
    pub exclude_inline_tests: bool,
}

pub(crate) fn scan_callers_with_filter(
    repo_root: &Path,
    targets: &[CallerTarget],
    max_callers_per_symbol: usize,
    ast_analyzer: &dyn AstAnalyzer,
    source: CallerSource<'_>,
    deadline: Instant,
    file_filter: Option<&(dyn Fn(&str) -> bool + Sync)>,
) -> CallerScanResult {
    scan(
        repo_root,
        targets,
        max_callers_per_symbol,
        ast_analyzer,
        source,
        deadline,
        ScanMode::Inspection(file_filter),
    )
}

pub(crate) fn scan_callers_with_filter_and_cap(
    repo_root: &Path,
    targets: &[CallerTarget],
    max_callers_per_symbol: usize,
    ast_analyzer: &dyn AstAnalyzer,
    source: CallerSource<'_>,
    deadline: Instant,
    scope: CallerScanScope<'_>,
) -> CallerScanResult {
    scan(
        repo_root,
        targets,
        max_callers_per_symbol,
        ast_analyzer,
        source,
        deadline,
        ScanMode::References(scope),
    )
}

enum ScanMode<'a> {
    Impact,
    Inspection(Option<&'a (dyn Fn(&str) -> bool + Sync)>),
    References(CallerScanScope<'a>),
}

fn scan(
    repo_root: &Path,
    targets: &[CallerTarget],
    max_callers_per_symbol: usize,
    ast_analyzer: &dyn AstAnalyzer,
    source: CallerSource<'_>,
    deadline: Instant,
    mode: ScanMode<'_>,
) -> CallerScanResult {
    let prefer_production = matches!(mode, ScanMode::Inspection(_));
    let (file_filter, max_scan_files, exclude_inline_tests) = match mode {
        ScanMode::References(scope) => (
            scope.file_filter,
            scope.max_scan_files,
            scope.exclude_inline_tests,
        ),
        ScanMode::Inspection(filter) => (filter, MAX_CALLER_SCAN_FILES, false),
        ScanMode::Impact => (None, MAX_CALLER_SCAN_FILES, false),
    };
    if targets.is_empty() {
        return CallerScanResult::default();
    }

    let combined_pattern = targets
        .iter()
        .map(|t| format!("(?:{})", target_regex_pattern(t)))
        .collect::<Vec<_>>()
        .join("|");
    let Ok(combined_re) = Regex::new(&combined_pattern) else {
        return CallerScanResult::default();
    };

    let powershell = PowerShellTargets::new(targets);
    // Keep every candidate until the occurrence's qualifier is known.
    let mut bare_index: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut special_targets: Vec<(usize, Regex)> = Vec::new();
    for (idx, target) in targets.iter().enumerate() {
        if !target.source_paths.is_empty()
            && target
                .source_paths
                .iter()
                .all(|path| detect_file_lang(Path::new(path)) == Some(FileLang::PowerShell))
        {
            continue;
        }
        if matches!(
            target.match_kind,
            CallerMatchKind::BareIdent | CallerMatchKind::Call { .. }
        ) {
            bare_index.entry(&target.bare_name).or_default().push(idx);
        } else if let Ok(re) = Regex::new(&target_regex_pattern(target)) {
            special_targets.push((idx, re));
        }
    }

    let bare_re = (!bare_index.is_empty())
        .then(|| {
            let pat = format!(
                r"\b(?:{})\b",
                bare_index
                    .keys()
                    .copied()
                    .map(regex::escape)
                    .collect::<Vec<_>>()
                    .join("|")
            );
            Regex::new(&pat).ok()
        })
        .flatten();

    let has_source_paths = targets.iter().any(|t| !t.source_paths.is_empty());

    // Prefer WorkspaceEngine's RAM + trigram store when available; fall back seamlessly to disk walk.
    struct WorkspaceCallerScan {
        files: Vec<CallerScanFile>,
        known_files: HashSet<String>,
        truncated: bool,
        reused_resolver: Option<Arc<ImportResolver>>,
    }
    // Both inventories must record unavailable grammars before trigram pruning.
    // Out-of-scope files can still be useful to the import resolver.
    let missing_grammars = parking_lot::Mutex::new(BTreeSet::new());
    let is_caller_code = |path: &Path, rel: &str| {
        if !is_code_file_for_callers(path) {
            return false;
        }
        if ast_analyzer.is_supported_path(path) {
            return true;
        }
        if file_filter.is_none_or(|pred| pred(rel))
            && let Some(name) = agyrs_core::lang::missing_grammar(ast_analyzer, path)
        {
            missing_grammars.lock().insert(name);
        }
        false
    };
    let historical = matches!(&source, CallerSource::Snapshot { .. });
    let for_checks = matches!(&source, CallerSource::WorkspaceForChecks(_));
    let (workspace_engine, mut scan_files) = match source {
        CallerSource::Workspace(engine) | CallerSource::WorkspaceForChecks(engine) => {
            (engine, None)
        }
        CallerSource::Snapshot { files, partial } => {
            let files = files
                .into_iter()
                .map(|(rel_path, text)| CallerScanFile {
                    abs_path: repo_root.join(&rel_path),
                    rel_path,
                    fingerprint: None,
                    ram_text: Some(Arc::from(text)),
                })
                .collect();
            (
                None,
                Some(WorkspaceCallerScan {
                    files,
                    known_files: HashSet::new(),
                    truncated: partial,
                    reused_resolver: None,
                }),
            )
        }
    };
    let mut synced_catalog = None;
    if let Some(engine) = workspace_engine {
        let repo = engine.get_or_create_repo(repo_root);
        if repo.root() == canonicalize_best_effort(repo_root) {
            let (state, catalog) = if for_checks {
                repo.sync_for_catalog_reuse()
            } else {
                repo.sync_if_needed(true);
                (repo.read_state(), None)
            };
            if state.has_full_healthy_content() {
                synced_catalog = catalog;
                let mut known_files = HashSet::new();
                let mut eligible_indices: Vec<usize> = Vec::new();
                let mut truncated = false;
                for (idx, f) in state.files.iter().enumerate() {
                    let is_manifest = has_source_paths && is_resolver_manifest_path(&f.abs_path);
                    if is_caller_code(&f.abs_path, &f.rel_posix) {
                        if has_source_paths {
                            known_files.insert(f.rel_posix.clone());
                        }
                        if file_filter.is_some_and(|pred| !pred(&f.rel_posix)) {
                            continue;
                        }
                        if f.fingerprint.len > MAX_CALLER_FILE_BYTES || f.text.is_none() {
                            truncated = true;
                            continue;
                        }
                        if eligible_indices.len() >= max_scan_files {
                            truncated = true;
                            if !has_source_paths {
                                break;
                            }
                            continue;
                        }
                        eligible_indices.push(idx);
                    } else if is_manifest {
                        known_files.insert(f.rel_posix.clone());
                    }
                }

                // Sound trigram pruning: every BareIdent match requires `bare_name`, and every
                // constructor target (both primary `Type::new`/`new Class` and secondary
                // `Self::new`/`super(...)`) requires its owner type/class name to appear in file text.
                let candidate_indices: Vec<usize> = if let Some(ref tri) = state.trigrams {
                    let mut trigger_literals: Vec<&str> = Vec::with_capacity(targets.len());
                    for target in targets {
                        trigger_literals.push(target.trigger_literal());
                    }
                    match tri.query_any_literals(&trigger_literals, false) {
                        TrigramQueryResult::Candidates(ids) => {
                            let eligible_set: HashSet<usize> =
                                eligible_indices.into_iter().collect();
                            let mut filtered: Vec<usize> = ids
                                .into_iter()
                                .filter_map(|id| state.id_to_idx.get(&id).copied())
                                .filter(|idx| eligible_set.contains(idx))
                                .collect();
                            filtered.sort_unstable();
                            filtered
                        }
                        TrigramQueryResult::All => eligible_indices,
                    }
                } else {
                    eligible_indices
                };

                let files: Vec<CallerScanFile> = candidate_indices
                    .into_iter()
                    .map(|idx| {
                        let f = &state.files[idx];
                        CallerScanFile {
                            rel_path: f.rel_posix.clone(),
                            abs_path: f.abs_path.clone(),
                            fingerprint: Some(f.fingerprint),
                            ram_text: f.text.clone(),
                        }
                    })
                    .collect();
                let (catalog, manifest) = (state.catalog_generation, state.manifest_generation);
                drop(state);
                // Checking extended configs can require a bounded read on hosts without stamps.
                let cached_resolver = if has_source_paths {
                    let dep_ext =
                        repo.dep_graph_extension(crate::dep_graph::cache::CachedRepoDepGraph::new);
                    dep_ext
                        .cached_resolver_if_fresh(catalog, manifest)
                        .filter(|res| {
                            targets
                                .iter()
                                .all(|t| t.source_paths.iter().all(|p| res.contains_known_file(p)))
                        })
                } else {
                    None
                };
                scan_files = Some(WorkspaceCallerScan {
                    files,
                    known_files,
                    truncated,
                    reused_resolver: cached_resolver,
                });
            }
        }
    }

    let (candidate_files, known_for_resolver, walked_truncated, reused_resolver) = match scan_files
    {
        Some(ws) => (ws.files, ws.known_files, ws.truncated, ws.reused_resolver),
        None => {
            let walked = walk_repo_files(
                repo_root,
                repo_root,
                max_scan_files,
                deadline,
                |abs_path, rel_path| {
                    (is_caller_code(abs_path, rel_path)
                        && file_filter.is_none_or(|pred| pred(rel_path)))
                        || (has_source_paths && is_resolver_manifest_path(abs_path))
                },
            );
            let known: HashSet<String> = if has_source_paths {
                walked.files.iter().map(|wf| wf.rel_path.clone()).collect()
            } else {
                HashSet::new()
            };
            let files: Vec<CallerScanFile> = walked
                .files
                .into_iter()
                .filter(|wf| {
                    ast_analyzer.is_supported_path(&wf.abs_path)
                        && is_code_file_for_callers(&wf.abs_path)
                        && file_filter.is_none_or(|pred| pred(&wf.rel_path))
                })
                .map(|wf| CallerScanFile {
                    rel_path: wf.rel_path,
                    abs_path: wf.abs_path,
                    fingerprint: None,
                    ram_text: None,
                })
                .collect();
            (files, known, walked.truncated, None)
        }
    };

    let mut resolver: Option<Arc<ImportResolver>> =
        if historical || !has_source_paths || Instant::now() >= deadline {
            None
        } else if let Some(cached) = reused_resolver {
            Some(cached)
        } else {
            let mut known_files = known_for_resolver;
            for t in targets {
                known_files.extend(t.source_paths.iter().cloned());
            }
            Some(Arc::new(ImportResolver::build(repo_root, known_files)))
        };

    let stale_ram_detected = AtomicBool::new(false);
    let effective_source_paths = expand_one_hop_barrels(
        repo_root,
        targets,
        resolver.as_deref(),
        ast_analyzer,
        workspace_engine,
        deadline,
        &stale_ram_detected,
    );
    if let Some(ref res) = resolver {
        let missing_barrels: Vec<String> = effective_source_paths
            .iter()
            .flat_map(|set| set.iter())
            .filter(|p| !res.contains_known_file(p))
            .cloned()
            .collect();
        if !missing_barrels.is_empty() {
            let mut expanded_known = res.known_files().clone();
            expanded_known.extend(missing_barrels);
            resolver = Some(Arc::new(res.with_updated_known_files(expanded_known)));
        }
    }

    // task_context resolves each call's enclosing function immediately after this scan.
    let collect_owners = targets
        .iter()
        .any(|target| matches!(target.match_kind, CallerMatchKind::Call { .. }));
    let incomplete = AtomicBool::new(false);
    // A Rust `pub use` can appear in any source module, including `api.rs`.
    // Inspect each referenced forwarding module at most once per scan.
    let rust_modules: HashMap<_, _> = candidate_files
        .iter()
        .filter(|file| collect_owners && !historical && file.rel_path.ends_with(".rs"))
        .map(|file| (file.rel_path.as_str(), (file, OnceLock::new())))
        .collect();
    let lookup_exports = |path: &str, name: &str| {
        let indices = bare_index.get(name)?;
        if indices
            .iter()
            .all(|&index| effective_source_paths[index].contains(path))
            || Instant::now() >= deadline
        {
            return None;
        }
        let (module, exports) = rust_modules.get(path)?;
        Some(exports.get_or_init(|| {
            let cached = module.ram_text.as_deref().zip(module.fingerprint);
            let Some((text, _)) = read_caller_text(&module.abs_path, cached, &stale_ram_detected)
            else {
                incomplete.store(true, Ordering::Relaxed);
                return Default::default();
            };
            if !text.contains("pub") || !text.contains("use") {
                return Default::default();
            }
            let imports = ast_analyzer.extract_imports(&module.abs_path, &text);
            Bindings::collect(path, &[], &imports, resolver.as_deref()).exports
        }))
    };
    struct FileHits {
        hits: Vec<(usize, CallerHit)>,
        inline_tests: Vec<(usize, usize)>,
    }
    let per_file_hits: Vec<_> = candidate_files
        .par_iter()
        .filter_map(|wf| {
            if Instant::now() >= deadline {
                incomplete.store(true, Ordering::Relaxed);
                return None;
            }
            let (raw_content, fp) = if historical {
                (Cow::Borrowed(wf.ram_text.as_deref()?), None)
            } else {
                let cached = wf.ram_text.as_deref().zip(wf.fingerprint);
                let Some((raw, fp)) = read_caller_text(&wf.abs_path, cached, &stale_ram_detected)
                else {
                    incomplete.store(true, Ordering::Relaxed);
                    return None;
                };
                (raw, Some(fp))
            };
            let file_lang = detect_file_lang(&wf.abs_path);
            if file_lang == Some(FileLang::PowerShell) {
                return powershell
                    .scan(
                        &wf.rel_path,
                        &raw_content,
                        ast_analyzer,
                        resolver.as_deref(),
                        &incomplete,
                    )
                    .map(|hits| FileHits {
                        hits,
                        inline_tests: Vec::new(),
                    });
            }
            let has_primary = combined_re.is_match(&raw_content);
            let has_secondary = !special_targets.is_empty()
                && file_may_have_secondary_ctor_caller(
                    &raw_content,
                    file_lang,
                    targets,
                    &special_targets,
                );
            if !has_primary && !has_secondary {
                return None;
            }

            // Git blobs can retain a BOM. Compare byte columns against the same
            // BOM-free text used by the outline, including on the first line.
            let text = raw_content.strip_prefix('\u{feff}').unwrap_or(&raw_content);
            let normalized = normalize_crlf_cow(text);
            let need_inline_test_symbols =
                (exclude_inline_tests || prefer_production) && file_lang == Some(FileLang::Rust);
            let want = AstBundleRequest {
                symbols: collect_owners || has_secondary || need_inline_test_symbols,
                noise_spans: true,
                imports: true,
            };
            let cached_bundle = workspace_engine.zip(fp).map(|(engine, fp)| {
                engine.ast_cache().get_or_compute_bundle(
                    &wf.abs_path,
                    fp,
                    &normalized,
                    ast_analyzer,
                    want,
                )
            });
            let (noise_spans_arc, symbols_arc, imports_arc) = if let Some(cb) = cached_bundle {
                (
                    cb.noise_spans.unwrap_or_else(|| Arc::from([])),
                    cb.symbols.unwrap_or_else(|| Arc::from([])),
                    cb.imports.unwrap_or_else(|| Arc::from([])),
                )
            } else {
                let bundle = ast_analyzer.analyze_bundle(&wf.abs_path, &normalized, want);
                (
                    Arc::from(bundle.noise_spans),
                    Arc::from(bundle.symbols),
                    Arc::from(bundle.imports),
                )
            };

            let mut noise_by_line: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
            for span in noise_spans_arc.iter() {
                noise_by_line
                    .entry(span.line)
                    .or_default()
                    .push((span.start_byte, span.end_byte));
            }

            let lines: Vec<&str> = normalized.split('\n').collect();
            let mut bindings =
                Bindings::collect(&wf.rel_path, &lines, &imports_arc, resolver.as_deref());
            if file_lang == Some(FileLang::Rust) && !bindings.expand_reexports(lookup_exports) {
                incomplete.store(true, Ordering::Relaxed);
            }
            let shadowed: HashSet<_> = symbols_arc
                .iter()
                .filter(|symbol| matches!(symbol.kind.as_str(), "fn" | "function" | "func" | "def"))
                .map(|symbol| symbol.name.as_str())
                .collect();
            let js = is_js_ts_lang(file_lang);
            let aliases: Vec<_> = bindings
                .aliases()
                .filter(|(_, name)| bare_index.contains_key(*name))
                .map(|(local, _)| {
                    let escaped = regex::escape(local);
                    if js && local.contains('$') {
                        // A dollar-prefixed or suffixed alias may have no regex
                        // word boundary. The token scan below checks the full name.
                        escaped
                    } else {
                        format!(r"\b{escaped}\b")
                    }
                })
                .collect();
            let alias_re = if aliases.is_empty() {
                None
            } else {
                Regex::new(&aliases.join("|")).ok()
            };
            // Only local closures need an extra call graph. The outline already
            // includes method name positions, even for signatures without bodies.
            let rust = file_lang == Some(FileLang::Rust);
            let possible_binding = (collect_owners || prefer_production)
                && lines.iter().any(|line| {
                    let declaration = if rust {
                        line.contains("let")
                    } else {
                        (line.contains("let ") || line.contains("const ") || line.contains("var "))
                            && line.contains('=')
                    };
                    declaration
                        && (combined_re.is_match(line)
                            || alias_re.as_ref().is_some_and(|re| re.is_match(line)))
                });
            let relevant = |name: &str| bare_index.contains_key(bindings.original(name));
            let mut methods = MethodDeclarations::default();
            methods.index(&symbols_arc, &relevant);
            let mut local = Vec::new();
            if collect_owners
                && possible_binding
                && (!rust || normalized.contains('|'))
                && let Some(graph) = ast_analyzer.extract_call_graph(&wf.abs_path, &normalized)
            {
                local = graph
                    .functions
                    .into_iter()
                    .filter(|function| function.local_scope.is_some())
                    .collect();
            }
            let rust_locals = if rust && possible_binding {
                RustLocals::collect(&lines, &noise_by_line, relevant)
            } else {
                RustLocals::default()
            };
            let inline_test_ranges = if need_inline_test_symbols {
                collect_rust_inline_test_ranges(&symbols_arc, &lines)
            } else {
                Vec::new()
            };
            let mut file_hits: Vec<(usize, CallerHit)> = Vec::new();
            let mut seen_hits: HashMap<(usize, usize), usize> = HashMap::new();
            let mut push_hit = |target_idx: usize, line_num: usize, line: &str, kind: SiteKind| {
                if (!exclude_inline_tests || !line_in_ranges(line_num, &inline_test_ranges))
                    && !is_def_exclusion(&targets[target_idx], &wf.rel_path, line_num)
                {
                    if let Some(&index) = seen_hits.get(&(target_idx, line_num)) {
                        // An earlier import or value on this line cannot hide a later call.
                        let hit = &mut file_hits[index].1;
                        hit.kind = hit.kind.min(kind);
                        return;
                    }
                    seen_hits.insert((target_idx, line_num), file_hits.len());
                    file_hits.push((
                        target_idx,
                        CallerHit {
                            rel_path: wf.rel_path.clone(),
                            line: line_num,
                            snippet: slice_safe_chars(line.trim(), MAX_SNIPPET_CHARS).to_string(),
                            priority: 1,
                            kind,
                        },
                    ));
                }
            };

            if has_primary {
                let expired = |index: usize| {
                    if index.is_multiple_of(256) && Instant::now() >= deadline {
                        incomplete.store(true, Ordering::Relaxed);
                        return true;
                    }
                    false
                };
                'scan_lines: for (idx, &line) in lines.iter().enumerate() {
                    if expired(idx) {
                        break;
                    }
                    let line_num = idx + 1;
                    if (exclude_inline_tests && line_in_ranges(line_num, &inline_test_ranges))
                        || !(combined_re.is_match(line)
                            || alias_re.as_ref().is_some_and(|re| re.is_match(line)))
                    {
                        continue;
                    }
                    let line_noise = noise_by_line.get(&line_num);
                    if let Some(ref re) = bare_re {
                        // Regex word boundaries split JS names such as $link and
                        // #link. Scan complete tokens on these candidate lines only.
                        let (re, aliases) = if js && line.contains(['$', '#']) {
                            static JS_NAMES: LazyLock<Regex> = LazyLock::new(|| {
                                Regex::new(r"#?[\w$]+").expect("JS identifier pattern")
                            });
                            (&*JS_NAMES, None)
                        } else {
                            (re, alias_re.as_ref())
                        };
                        for (index, m) in re
                            .find_iter(line)
                            .chain(aliases.into_iter().flat_map(|re| re.find_iter(line)))
                            .enumerate()
                        {
                            if index != 0 && expired(index) {
                                break 'scan_lines;
                            }
                            if overlaps_noise(line_noise, m.start(), m.end()) {
                                continue;
                            }
                            let prefix = line[..m.start()].trim_end();
                            let name = if prefix.ends_with('.') || prefix.ends_with("::") {
                                m.as_str()
                            } else {
                                bindings.original(m.as_str())
                            };
                            let Some(indices) = bare_index.get(name) else {
                                continue;
                            };
                            for &target_idx in indices {
                                let target = &targets[target_idx];
                                let occurrence = Occurrence {
                                    source: &wf.rel_path,
                                    language: file_lang,
                                    bindings: &bindings,
                                    shadowed: &shadowed,
                                    local: &local,
                                    rust_locals: &rust_locals,
                                    symbols: &symbols_arc,
                                    methods: &methods,
                                    line,
                                    number: line_num,
                                };
                                if let Some(kind) = occurrence.classify(
                                    m,
                                    target,
                                    &effective_source_paths[target_idx],
                                ) {
                                    push_hit(target_idx, line_num, line, kind);
                                }
                            }
                        }
                    }

                    for &(target_idx, ref re) in &special_targets {
                        let target = &targets[target_idx];
                        if !is_target_lang_compatible(&target.match_kind, file_lang) {
                            continue;
                        }
                        for (index, m) in re.find_iter(line).enumerate() {
                            if index != 0 && expired(index) {
                                break 'scan_lines;
                            }
                            if overlaps_noise(line_noise, m.start(), m.end())
                                || (matches!(target.match_kind, CallerMatchKind::PythonInit { .. })
                                    && is_python_class_def_at(line, m.start()))
                            {
                                continue;
                            }
                            push_hit(target_idx, line_num, line, SiteKind::Direct);
                            break;
                        }
                    }
                }
            }

            if has_secondary && Instant::now() >= deadline {
                incomplete.store(true, Ordering::Relaxed);
            } else if has_secondary {
                let scan_input = SecondaryScanInput {
                    raw_content: &raw_content,
                    lines: &lines,
                    file_lang,
                    noise_by_line: &noise_by_line,
                };
                scan_secondary_ctor_callers(
                    &scan_input,
                    targets,
                    &special_targets,
                    &symbols_arc,
                    |index, number, line| push_hit(index, number, line, SiteKind::Direct),
                );
            }

            if file_hits.is_empty() {
                return None;
            }

            for (target_idx, hit) in &mut file_hits {
                let imports_target = effective_source_paths[*target_idx]
                    .iter()
                    .any(|sp| sp == &wf.rel_path || bindings.files.contains(sp));
                let is_import_line =
                    bindings.lines.contains(&hit.line) && hit.kind != SiteKind::Direct;
                hit.priority = u8::from(!imports_target) + if is_import_line { 2 } else { 0 };
            }

            Some(FileHits {
                hits: file_hits,
                inline_tests: inline_test_ranges,
            })
        })
        .collect();

    let mut grouped: BTreeMap<usize, Vec<(bool, CallerHit)>> = BTreeMap::new();
    for file in per_file_hits {
        let sample = prefer_production
            && file
                .hits
                .first()
                .is_some_and(|(_, hit)| is_non_prod_caller_path(Path::new(&hit.rel_path)));
        for (target_idx, hit) in file.hits {
            let non_prod =
                sample || (prefer_production && line_in_ranges(hit.line, &file.inline_tests));
            grouped.entry(target_idx).or_default().push((non_prod, hit));
        }
    }

    let reports = targets
        .iter()
        .enumerate()
        .map(|(idx, target)| {
            let mut hits = grouped.remove(&idx).unwrap_or_default();
            hits.sort_by(|(sample_a, a), (sample_b, b)| {
                (
                    a.priority >= 2,
                    sample_a,
                    a.priority,
                    a.kind,
                    &a.rel_path,
                    a.line,
                )
                    .cmp(&(
                        b.priority >= 2,
                        sample_b,
                        b.priority,
                        b.kind,
                        &b.rel_path,
                        b.line,
                    ))
            });
            let total_hits = hits.len();
            let total_use_hits = hits.iter().filter(|(_, hit)| hit.priority < 2).count();
            let hits = hits
                .into_iter()
                .take(max_callers_per_symbol)
                .map(|(_, hit)| hit)
                .collect();
            CallerReport {
                display_name: target.display_name.clone(),
                hits,
                total_hits,
                total_use_hits,
            }
        })
        .collect();

    let stale_ram_detected = stale_ram_detected.load(Ordering::Relaxed);
    CallerScanResult {
        reports,
        synced_catalog: synced_catalog.filter(|_| !stale_ram_detected),
        truncated: walked_truncated || incomplete.load(Ordering::Relaxed),
        stale_ram_detected,
        missing_grammars: missing_grammars.into_inner(),
    }
}
