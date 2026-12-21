//! JS/TS/Vue/Svelte import path resolution and JSONC `tsconfig.json` / `jsconfig.json` loading.

use super::{
    ImportResolver, MAX_CONFIG_BYTES, ManifestReader, ResolvedImport, WildcardPattern,
    clean_specifier,
};
use crate::workspace_io::{is_posix_path_in_dir, read_bounded_text};
use agyrs_core::paths::{
    canonicalize_best_effort, join_posix, normalize_lexical, normalize_rel_posix, parent_posix,
    rel_posix_under,
};
use agyrs_core::rev::sha256_bytes;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_TSCONFIG_DEPTH: usize = 12;

const MAX_TSCONFIG_VISITS: usize = 128;

const JS_TS_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".d.mts", ".d.cts", ".js", ".jsx", ".mjs", ".cjs",
    ".vue", ".svelte",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct TsPathTarget {
    base_dir: String,
    template: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TsPathRule {
    pattern: WildcardPattern,
    targets: Vec<TsPathTarget>,
}

#[derive(Debug, Clone)]
struct TsProjectScope {
    dir: String,
    inherited_by: Vec<String>,
}

impl TsProjectScope {
    fn applies_to(&self, source: &str) -> bool {
        is_posix_path_in_dir(source, &self.dir)
            && !self
                .inherited_by
                .iter()
                .any(|dir| is_posix_path_in_dir(source, dir))
    }
}

#[derive(Debug, Clone)]
pub(super) struct TsConfigPaths {
    explicit_base_urls: Vec<(Arc<TsProjectScope>, String)>,
    rules: Vec<(Arc<TsProjectScope>, TsPathRule)>,
    watched_configs: Vec<(PathBuf, ConfigVersion)>,
}

#[derive(Debug, Clone)]
enum ConfigVersion {
    Missing,
    Unreadable,
    Stamped(FileFingerprint, FileChangeStamp),
    Content([u8; 32]),
}

impl TsConfigPaths {
    pub(super) fn is_stale(&self) -> bool {
        self.watched_configs
            .iter()
            .any(|(path, version)| match version {
                ConfigVersion::Missing => path.is_file(),
                // An unreadable file still takes precedence over fallback candidates.
                ConfigVersion::Unreadable => {
                    !path.is_file() || read_bounded_text(path, MAX_CONFIG_BYTES).is_some()
                }
                ConfigVersion::Stamped(fp, stamp) => {
                    FileChangeStamp::for_path(path, *fp) != Some(*stamp)
                }
                ConfigVersion::Content(digest) => read_bounded_text(path, MAX_CONFIG_BYTES)
                    .is_none_or(|text| sha256_bytes(text.as_bytes()) != *digest),
            })
    }
}

fn strip_url_query_fragment(spec: &str) -> &str {
    let without_query = spec.split('?').next().unwrap_or(spec);
    without_query.split('#').next().unwrap_or(without_query)
}

impl ImportResolver {
    pub(super) fn probe_js_ts_target(&self, raw_rel: &str) -> Option<String> {
        let normalized = normalize_rel_posix(raw_rel)?;
        if normalized.is_empty() {
            return None;
        }
        if let Some(hit) = self.lookup_known(&normalized) {
            return Some(hit);
        }

        // Reuse a single scratch buffer across all extension probes (~30 candidates) to avoid
        // repeated `format!` heap allocations per import edge.
        let mut buf = String::with_capacity(normalized.len() + 16);

        // ESM TypeScript imports often write `./foo.js` for on-disk `./foo.ts`, `./foo.tsx`, or `.d.ts`.
        const REMAPS: &[(&str, &[&str])] = &[
            (".js", &[".ts", ".tsx", ".mts", ".cts", ".d.ts", ".jsx"]),
            (".mjs", &[".mts", ".d.mts", ".ts", ".d.ts"]),
            (".cjs", &[".cts", ".d.cts", ".ts", ".d.ts"]),
            (".jsx", &[".tsx", ".ts", ".d.ts"]),
        ];
        for (src_ext, replacements) in REMAPS {
            if let Some(stem) = normalized.strip_suffix(src_ext) {
                for rep in *replacements {
                    buf.clear();
                    buf.push_str(stem);
                    buf.push_str(rep);
                    if let Some(hit) = self.lookup_known(&buf) {
                        return Some(hit);
                    }
                }
            }
        }

        for ext in JS_TS_EXTS {
            buf.clear();
            buf.push_str(&normalized);
            buf.push_str(ext);
            if let Some(hit) = self.lookup_known(&buf) {
                return Some(hit);
            }
        }
        for ext in JS_TS_EXTS {
            buf.clear();
            buf.push_str(&normalized);
            buf.push_str("/index");
            buf.push_str(ext);
            if let Some(hit) = self.lookup_known(&buf) {
                return Some(hit);
            }
        }
        None
    }

    pub(super) fn resolve_js_ts(&self, source_rel: &str, raw_spec: &str) -> ResolvedImport {
        let cleaned_owned = clean_specifier(raw_spec);
        let cleaned = strip_url_query_fragment(&cleaned_owned);
        if cleaned.is_empty() {
            return ResolvedImport::External(String::new());
        }

        if cleaned.starts_with("./")
            || cleaned.starts_with("../")
            || cleaned == "."
            || cleaned == ".."
        {
            let joined = join_posix(parent_posix(source_rel), cleaned);
            return match self.probe_js_ts_target(&joined) {
                Some(target) => ResolvedImport::Local(vec![target]),
                None => ResolvedImport::External(cleaned.to_string()),
            };
        }

        if let Some(ref ts) = self.ts_config {
            // `ts.rules` is pre-sorted by `(Reverse(config_dir.len()), prefix_specificity_key)`
            // during construction, so filtering preserves exact priority with zero allocations.
            let try_rule = |rule: &TsPathRule| -> Option<String> {
                let captured = rule.pattern.capture(cleaned)?;
                rule.targets.iter().find_map(|target| {
                    let replaced = rule.pattern.expand(&target.template, captured);
                    self.probe_js_ts_target(&join_posix(&target.base_dir, &replaced))
                })
            };
            if let Some(hit) = ts
                .rules
                .iter()
                .filter(|(scope, _)| scope.applies_to(source_rel))
                .find_map(|(_, rule)| try_rule(rule))
            {
                return ResolvedImport::Local(vec![hit]);
            }
        }

        if let Some(hit) = self.resolve_js_workspace_import(source_rel, cleaned) {
            return ResolvedImport::Local(vec![hit]);
        }

        if let Some(ref ts) = self.ts_config {
            for (_, base_url) in ts
                .explicit_base_urls
                .iter()
                .filter(|(scope, _)| scope.applies_to(source_rel))
            {
                if let Some(hit) = self.probe_js_ts_target(&join_posix(base_url, cleaned)) {
                    return ResolvedImport::Local(vec![hit]);
                }
            }
        }

        if let Some(root_rel) = cleaned.strip_prefix('/')
            && let Some(hit) = self.probe_js_ts_target(root_rel)
        {
            return ResolvedImport::Local(vec![hit]);
        }

        ResolvedImport::External(cleaned.to_string())
    }
}

fn skip_jsonc_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if bytes.get(i) != Some(&b'/') {
        return None;
    }
    match bytes.get(i + 1) {
        Some(&b'/') => {
            let mut j = i + 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        Some(&b'*') => {
            let mut j = i + 2;
            while j + 1 < len && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            Some((j + 2).min(len))
        }
        _ => None,
    }
}

fn skip_jsonc_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if let Some(next) = skip_jsonc_comment(bytes, i) {
            i = next;
        } else {
            break;
        }
    }
    i
}

/// Single-pass JSONC stripper removing `//` comments, `/* ... */` comments, and trailing commas
/// outside double-quoted strings.
pub(crate) fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        if let Some(next) = skip_jsonc_comment(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&input[start..i]);
            }
            b',' => {
                let next = skip_jsonc_ws_and_comments(bytes, i + 1);
                if !matches!(bytes.get(next), Some(b'}' | b']')) {
                    out.push(',');
                }
                i += 1;
            }
            _ => {
                let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&input[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

#[derive(Default)]
struct LoadedTsConfig {
    dir: String,
    effective_base_url: Option<String>,
    rules: Vec<TsPathRule>,
}

impl LoadedTsConfig {
    // Within one extends chain, later parents and then local declarations
    // replace a matching alias, even if none of its new targets exist.
    fn set_rule(&mut self, rule: TsPathRule) {
        if let Some(old) = self
            .rules
            .iter_mut()
            .find(|old| old.pattern == rule.pattern)
        {
            *old = rule;
        } else {
            self.rules.push(rule);
        }
    }
}

fn resolve_local_tsconfig_path(
    state: &mut TsConfigLoadState<'_>,
    base_dir: &Path,
    raw_ref: &str,
    allow_bare_relative: bool,
) -> Option<PathBuf> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cand = base_dir.join(trimmed);
    if cand.is_file() {
        return Some(cand);
    }
    if cand.is_dir() {
        let nested = cand.join("tsconfig.json");
        if nested.is_file() {
            return Some(nested);
        }
    }
    if !trimmed.ends_with(".json") {
        let with_ext = base_dir.join(format!("{trimmed}.json"));
        if with_ext.is_file() {
            // Watch higher-priority candidates that would shadow `with_ext` if created later.
            let cand_canon = canonicalize_best_effort(&normalize_lexical(&cand));
            state.record_watched_config(cand_canon.clone(), ConfigVersion::Missing);
            let nested_canon =
                canonicalize_best_effort(&normalize_lexical(&cand_canon.join("tsconfig.json")));
            state.record_watched_config(nested_canon, ConfigVersion::Missing);
            return Some(with_ext);
        }
    }
    record_missing_local_tsconfig_candidates(state, base_dir, trimmed, allow_bare_relative);
    None
}

struct TsConfigLoadState<'a> {
    canon_root: &'a Path,
    manifests: &'a mut ManifestReader,
    visited_concrete: HashSet<PathBuf>,
    projects: Vec<(PathBuf, LoadedTsConfig)>,
    inherited_by: HashMap<PathBuf, Vec<String>>,
    active_stack: HashSet<PathBuf>,
    parsed_cache: HashMap<PathBuf, Option<Arc<Value>>>,
    watched_configs: Vec<(PathBuf, ConfigVersion)>,
    watched_seen: HashSet<PathBuf>,
    remaining_visits: usize,
}

impl TsConfigLoadState<'_> {
    fn record_watched_config(&mut self, path: PathBuf, version: ConfigVersion) {
        if self.watched_configs.len() >= MAX_TSCONFIG_VISITS * 4 {
            return;
        }
        if self.watched_seen.insert(path.clone()) {
            self.watched_configs.push((path, version));
        }
    }
}

fn is_local_tsconfig_spec(raw_ref: &str) -> bool {
    let trimmed = raw_ref.trim();
    trimmed.starts_with('.')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':')
}

fn record_missing_local_tsconfig_candidates(
    state: &mut TsConfigLoadState<'_>,
    base_dir: &Path,
    raw_ref: &str,
    allow_bare_relative: bool,
) {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() || (!allow_bare_relative && !is_local_tsconfig_spec(trimmed)) {
        return;
    }
    let cand = canonicalize_best_effort(&normalize_lexical(&base_dir.join(trimmed)));
    // `ConfigVersion::Missing` checks `path.is_file()`, so an existing directory stays clean
    // until replaced by a regular file, while `nested` tracks its future `tsconfig.json`.
    state.record_watched_config(cand.clone(), ConfigVersion::Missing);
    let nested = canonicalize_best_effort(&normalize_lexical(&cand.join("tsconfig.json")));
    state.record_watched_config(nested, ConfigVersion::Missing);
    if !trimmed.ends_with(".json") {
        let with_ext = canonicalize_best_effort(&normalize_lexical(
            &base_dir.join(format!("{trimmed}.json")),
        ));
        state.record_watched_config(with_ext, ConfigVersion::Missing);
    }
}

fn strip_config_dir_var(s: &str) -> Option<&str> {
    s.strip_prefix("${configDir}")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn expand_ts_base_url(
    raw_base: &str,
    own_config_dir: &str,
    target_config_dir: &str,
) -> Option<String> {
    let normalized = raw_base.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let joined = match strip_config_dir_var(&normalized) {
        Some(rest) => join_posix(target_config_dir, rest),
        None => join_posix(own_config_dir, &normalized),
    };
    normalize_rel_posix(&joined)
}

fn expand_ts_path_target(
    raw_target: &str,
    effective_base: &str,
    target_config_dir: &str,
) -> Option<TsPathTarget> {
    let normalized = raw_target.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    if let Some(rest) = strip_config_dir_var(&normalized) {
        let combined = join_posix(target_config_dir, rest);
        let template = if let Some((pre, suf)) = combined.split_once('*') {
            let norm_pre = normalize_rel_posix(pre)?;
            if pre.ends_with('/') && !norm_pre.is_empty() {
                format!("{norm_pre}/*{suf}")
            } else {
                format!("{norm_pre}*{suf}")
            }
        } else {
            normalize_rel_posix(&combined)?
        };
        if template.is_empty() {
            return None;
        }
        return Some(TsPathTarget {
            base_dir: String::new(),
            template,
        });
    }
    Some(TsPathTarget {
        base_dir: effective_base.to_string(),
        template: normalized,
    })
}

fn tsconfig_kind_rank(rel: &str) -> Option<u8> {
    let file_name = rel.rsplit('/').next().unwrap_or(rel);
    if file_name.eq_ignore_ascii_case("tsconfig.json") {
        Some(0)
    } else if file_name.eq_ignore_ascii_case("jsconfig.json") {
        Some(1)
    } else {
        None
    }
}

fn load_concrete_tsconfig(state: &mut TsConfigLoadState<'_>, config_path: &Path, depth: usize) {
    if depth > MAX_TSCONFIG_DEPTH || state.remaining_visits == 0 {
        return;
    }
    let canon_cfg = canonicalize_best_effort(config_path);
    if !state.visited_concrete.insert(canon_cfg.clone()) {
        return;
    }
    let Some(project) = load_tsconfig_recursive(state, &canon_cfg, None, depth) else {
        return;
    };
    state.projects.push((canon_cfg.clone(), project));

    // A referenced project may extend this config. Finish the extends chain
    // first so that this valid relationship is not mistaken for a cycle.
    let cfg_parent = canon_cfg.parent().unwrap_or(state.canon_root);
    if let Some(Some(val)) = state.parsed_cache.get(&canon_cfg).cloned()
        && let Some(refs_arr) = val.get("references").and_then(Value::as_array)
    {
        for ref_item in refs_arr {
            if let Some(ref_path_str) = ref_item.get("path").and_then(Value::as_str)
                && let Some(ref_path) =
                    resolve_local_tsconfig_path(state, cfg_parent, ref_path_str, true)
            {
                load_concrete_tsconfig(state, &ref_path, depth + 1);
            }
        }
    }
}

fn load_tsconfig_recursive(
    state: &mut TsConfigLoadState<'_>,
    config_path: &Path,
    concrete_config: Option<(&Path, &str)>,
    depth: usize,
) -> Option<LoadedTsConfig> {
    if depth > MAX_TSCONFIG_DEPTH || state.remaining_visits == 0 {
        return None;
    }
    let canon_cfg = canonicalize_best_effort(config_path);
    if !state.active_stack.insert(canon_cfg.clone()) {
        return None;
    }
    state.remaining_visits -= 1;
    let res = load_tsconfig_body(state, &canon_cfg, concrete_config, depth);
    state.active_stack.remove(&canon_cfg);
    res
}

fn load_tsconfig_body(
    state: &mut TsConfigLoadState<'_>,
    canon_cfg: &Path,
    concrete_config: Option<(&Path, &str)>,
    depth: usize,
) -> Option<LoadedTsConfig> {
    let val = if let Some(cached) = state.parsed_cache.get(canon_cfg) {
        cached.clone()?
    } else {
        let read = state.manifests.read_stamped(canon_cfg);
        let version = match &read {
            Some((_, fp, stamp)) if *stamp != FileChangeStamp::default() => {
                ConfigVersion::Stamped(*fp, *stamp)
            }
            Some((raw, _, _)) => ConfigVersion::Content(sha256_bytes(raw.as_bytes())),
            None => ConfigVersion::Unreadable,
        };
        state.record_watched_config(canon_cfg.to_owned(), version);
        let parsed = read
            .and_then(|(raw, _, _)| serde_json::from_str::<Value>(&strip_jsonc(&raw)).ok())
            .map(Arc::new);
        state
            .parsed_cache
            .insert(canon_cfg.to_path_buf(), parsed.clone());
        parsed?
    };

    let cfg_parent = canon_cfg.parent().unwrap_or(state.canon_root);
    let own_config_dir = rel_posix_under(state.canon_root, cfg_parent)
        .or_else(|| rel_posix_under(state.canon_root, &canonicalize_best_effort(cfg_parent)))
        .unwrap_or_default();
    let target_config = concrete_config.unwrap_or((canon_cfg, &own_config_dir));
    let target_config_dir = target_config.1;

    let compiler_opts = val.get("compilerOptions").and_then(Value::as_object);
    let own_base_url = compiler_opts
        .and_then(|o| o.get("baseUrl"))
        .and_then(Value::as_str)
        .and_then(|raw_base| expand_ts_base_url(raw_base, &own_config_dir, target_config_dir));

    let mut out = LoadedTsConfig::default();
    let mut inherited_base_url = None;

    if let Some(extends_val) = val.get("extends") {
        let extends_specs: Vec<&str> = match extends_val {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for spec in extends_specs {
            if let Some(ext_path) = resolve_local_tsconfig_path(state, cfg_parent, spec, false)
                && let Some(loaded) =
                    load_tsconfig_recursive(state, &ext_path, Some(target_config), depth + 1)
            {
                if loaded.effective_base_url.is_some() {
                    inherited_base_url = loaded.effective_base_url;
                }
                for rule in loaded.rules {
                    out.set_rule(rule);
                }
            }
        }
    }

    let base_url = own_base_url.or(inherited_base_url);
    let effective_base_for_paths = base_url.as_deref().unwrap_or(&own_config_dir);
    if let Some(paths_obj) = compiler_opts
        .and_then(|o| o.get("paths"))
        .and_then(Value::as_object)
    {
        for (pattern, raw_targets) in paths_obj {
            let Some(arr) = raw_targets.as_array() else {
                continue;
            };
            let targets: Vec<TsPathTarget> = arr
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|raw_target| {
                    expand_ts_path_target(raw_target, effective_base_for_paths, target_config_dir)
                })
                .collect();
            out.set_rule(TsPathRule {
                pattern: WildcardPattern::from_pattern(pattern),
                targets,
            });
        }
    }
    if let Some((concrete_path, child_dir)) = concrete_config
        && concrete_path != canon_cfg
        && is_posix_path_in_dir(child_dir, &own_config_dir)
        && !state
            .inherited_by
            .get(concrete_path)
            .is_some_and(|dirs| dirs.iter().any(|dir| is_posix_path_in_dir(child_dir, dir)))
    {
        // The child already carries this project's effective rules. Do not
        // retry the original project if an overriding alias has no target.
        let dirs = state.inherited_by.entry(canon_cfg.to_owned()).or_default();
        if !dirs.iter().any(|dir| dir == child_dir) {
            dirs.push(child_dir.to_string());
        }
    }
    out.dir = own_config_dir;
    out.effective_base_url = base_url;
    Some(out)
}

pub(super) fn load_tsconfig_paths(
    root: &Path,
    known_files: &HashSet<String>,
    manifests: &mut ManifestReader,
) -> Option<TsConfigPaths> {
    let canon_root = canonicalize_best_effort(root);
    let mut state = TsConfigLoadState {
        canon_root: &canon_root,
        manifests,
        visited_concrete: HashSet::new(),
        projects: Vec::new(),
        inherited_by: HashMap::new(),
        active_stack: HashSet::new(),
        parsed_cache: HashMap::new(),
        watched_configs: Vec::new(),
        watched_seen: HashSet::new(),
        remaining_visits: MAX_TSCONFIG_VISITS,
    };

    let mut seen_tsconfig_dirs: HashSet<String> = HashSet::new();

    // Probe root `tsconfig.json` / `jsconfig.json` first so callers passing minimal
    // `known_files` (omitting config files) stay fully compatible.
    for (rank, name) in [(0u8, "tsconfig.json"), (1u8, "jsconfig.json")] {
        let candidate = root.join(name);
        if candidate.is_file() {
            if rank == 0 {
                seen_tsconfig_dirs.insert(String::new());
            }
            load_concrete_tsconfig(&mut state, &candidate, 0);
            break;
        }
    }

    // Discover subpackage `tsconfig.json` / `jsconfig.json` directly from `known_files`
    // (shallowest first, `tsconfig.json` before `jsconfig.json`) without extra directory walks.
    let mut discovered: Vec<(usize, u8, &str)> = known_files
        .iter()
        .filter_map(|rel| {
            let rank = tsconfig_kind_rank(rel)?;
            let depth = rel.bytes().filter(|&b| b == b'/').count();
            Some((depth, rank, rel.as_str()))
        })
        .collect();
    discovered.sort_unstable();

    for (_, rank, rel) in discovered {
        if state.remaining_visits == 0 {
            break;
        }
        let dir = parent_posix(rel);
        let dir_key = dir.to_lowercase();
        if rank == 1 && seen_tsconfig_dirs.contains(&dir_key) {
            continue;
        }
        let candidate = root.join(rel);
        if candidate.is_file() {
            if rank == 0 {
                seen_tsconfig_dirs.insert(dir_key);
            }
            load_concrete_tsconfig(&mut state, &candidate, 0);
        }
    }

    let mut rules = Vec::new();
    let mut explicit_base_urls = Vec::new();
    for (path, project) in state.projects {
        let scope = Arc::new(TsProjectScope {
            dir: project.dir,
            inherited_by: state.inherited_by.remove(&path).unwrap_or_default(),
        });
        rules.extend(
            project
                .rules
                .into_iter()
                .map(|rule| (Arc::clone(&scope), rule)),
        );
        if let Some(base) = project.effective_base_url {
            explicit_base_urls.push((scope, base));
        }
    }
    rules.sort_by(|(scope_a, a), (scope_b, b)| {
        scope_b
            .dir
            .len()
            .cmp(&scope_a.dir.len())
            .then_with(|| {
                a.pattern
                    .prefix_specificity_key()
                    .cmp(&b.pattern.prefix_specificity_key())
            })
            .then_with(|| scope_a.dir.cmp(&scope_b.dir))
    });
    explicit_base_urls.sort_by_key(|(scope, _)| std::cmp::Reverse(scope.dir.len()));

    if explicit_base_urls.is_empty() && rules.is_empty() && state.watched_configs.is_empty() {
        return None;
    }

    Some(TsConfigPaths {
        explicit_base_urls,
        rules,
        watched_configs: state.watched_configs,
    })
}
