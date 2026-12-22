//! JS/TS/Vue/Svelte import path resolution and JSONC `tsconfig.json` / `jsconfig.json` loading.

use super::{ImportResolver, ManifestReader, ResolvedImport, WildcardPattern, clean_specifier};
use agyrs_core::ImportedModule;
use agyrs_core::lang::{DepLangFamily, FileLang, detect_file_lang};
use agyrs_core::paths::{
    canonicalize_best_effort, join_posix, normalize_lexical, normalize_rel_posix, parent_posix,
    rel_posix_under,
};

use globset::GlobBuilder;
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

#[derive(Debug)]
struct TsPathRule {
    pattern: WildcardPattern,
    targets: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct TsProject {
    pub(crate) order: usize,
    dir: String,
    files: Option<TsGlobSet>,
    include: Option<TsGlobSet>,
    exclude: Option<TsGlobSet>,
    out_dir: Option<String>,
    declaration_dir: Option<String>,
    allow_js: Option<bool>,
    check_js: bool,
    base_url: Option<String>,
    paths_dir: String,
    rules: Vec<TsPathRule>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceMatch {
    Default,
    Include,
    File,
}

impl TsProject {
    pub(crate) fn mask(&self) -> u128 {
        // Every concrete project consumes at least one config visit.
        const { assert!(MAX_TSCONFIG_VISITS <= u128::BITS as usize) };
        1u128 << self.order
    }

    pub(crate) fn accepts_dependency(&self, source: &str) -> bool {
        self.allow_js.unwrap_or(self.check_js)
            || detect_file_lang(Path::new(source)) != Some(FileLang::JavaScript)
    }

    fn source_match(&self, source: &str, is_js: bool) -> Option<SourceMatch> {
        // The files list is additive. Only include (including its implicit
        // default) is filtered by exclude, and files: [] disables that default.
        if self
            .files
            .as_ref()
            .is_some_and(|files| files.is_match(source))
        {
            return Some(SourceMatch::File);
        }
        if is_js && !self.allow_js.unwrap_or(self.check_js) {
            return None;
        }
        // An explicit exclude (even []) replaces both default exclusions.
        let excluded = match &self.exclude {
            Some(exclude) => exclude.is_match(source),
            None => [&self.out_dir, &self.declaration_dir]
                .into_iter()
                .flatten()
                .any(|dir| is_project_path_in_dir(source, dir)),
        };
        if excluded {
            return None;
        }
        if let Some(include) = &self.include {
            return include.is_match(source).then_some(SourceMatch::Include);
        }
        (self.files.is_none()
            && is_project_path_in_dir(source, &self.dir)
            && !has_hidden_path_segment(source))
        .then_some(SourceMatch::Default)
    }

    fn resolve_paths(&self, resolver: &ImportResolver, spec: &str) -> Option<String> {
        // TypeScript tries only the best matching key, then its substitutions in order.
        let (rule, captured) = self
            .rules
            .iter()
            .find_map(|rule| Some((rule, rule.pattern.capture(spec)?)))?;
        let base = self.base_url.as_deref().unwrap_or(&self.paths_dir);
        rule.targets.iter().find_map(|target| {
            let (dir, template) = match strip_config_dir_var(target) {
                Some(rest) => (self.dir.as_str(), rest),
                None => (base, target.as_str()),
            };
            let path = rule.pattern.expand(template, captured);
            resolver.probe_js_ts_target(&join_posix(dir, &path))
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct TsConfigPaths {
    projects: Arc<[TsProject]>,
    has_scoped_paths: bool,
}

impl TsConfigPaths {
    fn projects_for(&self, source: &str) -> Option<(&TsProject, u128)> {
        // Nearest project first, then explicit files, includes and implicit roots.
        // Keep tied projects for callers with an entry point. A standalone query
        // uses the first matching reference as its default project.
        let is_js = detect_file_lang(Path::new(source)) == Some(FileLang::JavaScript);
        let mut best = None;
        let mut owners = 0;
        for project in self.projects.iter() {
            let Some(kind) = project.source_match(source, is_js) else {
                continue;
            };
            let priority = (
                std::cmp::Reverse(project.dir.len()),
                std::cmp::Reverse(kind),
            );
            match best {
                Some((current, _)) if current < priority => continue,
                Some((current, _)) if current == priority => owners |= project.mask(),
                _ => {
                    best = Some((priority, project));
                    owners = project.mask();
                }
            }
        }
        best.map(|(_, project)| (project, owners))
    }
}

pub(crate) fn is_ts_source(source: &str) -> bool {
    detect_file_lang(Path::new(source)).and_then(FileLang::dep_family) == Some(DepLangFamily::JsTs)
}

fn is_relative_import(spec: &str) -> bool {
    spec.starts_with("./") || spec.starts_with("../") || matches!(spec, "." | "..")
}

fn is_project_path_in_dir(path: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let mut path_parts = path.split('/');
    for dir_part in dir.split('/') {
        if !path_parts
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case(dir_part))
        {
            return false;
        }
    }
    true
}

fn has_hidden_path_segment(path: &str) -> bool {
    path.split('/').any(|segment| segment.starts_with('.'))
}

fn strip_url_query_fragment(spec: &str) -> &str {
    let without_query = spec.split('?').next().unwrap_or(spec);
    if spec.starts_with('#') {
        without_query
    } else {
        without_query.split('#').next().unwrap_or(without_query)
    }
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

    pub(crate) fn has_scoped_ts_paths(&self) -> bool {
        self.ts_config
            .as_ref()
            .is_some_and(|ts| ts.has_scoped_paths)
    }

    pub(crate) fn ts_projects(&self, source: &str) -> Option<(&TsProject, u128)> {
        self.ts_config.as_ref()?.projects_for(source)
    }

    pub(crate) fn ts_project(&self, source: &str) -> Option<&TsProject> {
        self.ts_projects(source).map(|(project, _)| project)
    }

    // files/include identify roots. A possible alias in a shared or indirect
    // source also needs the project of the importing entry point.
    pub(crate) fn needs_ts_project(&self, source: &str, imports: &[ImportedModule]) -> bool {
        self.has_scoped_ts_paths()
            && !imports.is_empty()
            && is_ts_source(source)
            && self.has_ts_alias(imports)
            && self
                .ts_projects(source)
                .is_none_or(|(_, owners)| owners.count_ones() > 1)
    }

    pub(in crate::dep_graph) fn has_ts_alias(&self, imports: &[ImportedModule]) -> bool {
        let Some(config) = &self.ts_config else {
            return false;
        };
        imports.iter().any(|imp| {
            let raw = clean_specifier(&imp.specifier);
            let spec = strip_url_query_fragment(&raw);
            !is_relative_import(spec)
                && config.projects.iter().any(|p| {
                    p.base_url.is_some()
                        || p.rules
                            .iter()
                            .any(|rule| rule.pattern.capture(spec).is_some())
                })
        })
    }

    pub(crate) fn resolve_js_ts(
        &self,
        source_rel: &str,
        raw_spec: &str,
        inherited: Option<&TsProject>,
    ) -> ResolvedImport {
        let cleaned_owned = clean_specifier(raw_spec);
        let cleaned = strip_url_query_fragment(&cleaned_owned);
        if cleaned.is_empty() {
            return ResolvedImport::External(String::new());
        }

        if is_relative_import(cleaned) {
            let joined = join_posix(parent_posix(source_rel), cleaned);
            return match self.probe_js_ts_target(&joined) {
                Some(target) => ResolvedImport::Local(vec![target]),
                None => ResolvedImport::External(cleaned.to_string()),
            };
        }

        let project = inherited.or_else(|| self.ts_project(source_rel));
        if let Some(hit) = project.and_then(|project| project.resolve_paths(self, cleaned)) {
            return ResolvedImport::Local(vec![hit]);
        }

        if let Some(hit) = self.resolve_js_workspace_import(source_rel, cleaned) {
            return ResolvedImport::Local(vec![hit]);
        }

        if let Some(base) = project.and_then(|project| project.base_url.as_deref())
            && let Some(hit) = self.probe_js_ts_target(&join_posix(base, cleaned))
        {
            return ResolvedImport::Local(vec![hit]);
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
            state.record_missing(cand_canon.clone());
            let nested_canon =
                canonicalize_best_effort(&normalize_lexical(&cand_canon.join("tsconfig.json")));
            state.record_missing(nested_canon);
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
    projects: Vec<TsProject>,
    active_stack: HashSet<PathBuf>,
    parsed_cache: HashMap<PathBuf, Option<Arc<Value>>>,
    remaining_visits: usize,
}

impl TsConfigLoadState<'_> {
    fn record_missing(&mut self, path: PathBuf) {
        self.manifests.watch_missing(path, MAX_TSCONFIG_VISITS * 4);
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
    state.record_missing(cand.clone());
    let nested = canonicalize_best_effort(&normalize_lexical(&cand.join("tsconfig.json")));
    state.record_missing(nested);
    if !trimmed.ends_with(".json") {
        let with_ext = canonicalize_best_effort(&normalize_lexical(
            &base_dir.join(format!("{trimmed}.json")),
        ));
        state.record_missing(with_ext);
    }
}

fn strip_config_dir_var(s: &str) -> Option<&str> {
    s.strip_prefix("${configDir}")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn expand_config_path(raw: &str, own_config_dir: &str, target_config_dir: &str) -> Option<String> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let joined = match strip_config_dir_var(&normalized) {
        Some(rest) => join_posix(target_config_dir, rest),
        None => join_posix(own_config_dir, &normalized),
    };
    normalize_rel_posix(&joined)
}

#[derive(Debug, Default)]
struct TsGlobSet {
    patterns: Vec<TsGlobPattern>,
}

#[derive(Debug)]
struct TsGlobPattern {
    segments: Vec<TsGlobSegment>,
}

#[derive(Debug)]
enum TsGlobSegment {
    Recursive,
    Pattern {
        matcher: globset::GlobMatcher,
        matches_hidden: bool,
    },
}

impl TsGlobSet {
    fn add(&mut self, pattern: &str) {
        let mut segments = Vec::new();
        for segment in pattern.split('/') {
            if segment == "**" {
                segments.push(TsGlobSegment::Recursive);
                continue;
            }
            let Ok(glob) = GlobBuilder::new(segment).case_insensitive(true).build() else {
                return;
            };
            segments.push(TsGlobSegment::Pattern {
                matcher: glob.compile_matcher(),
                matches_hidden: segment.starts_with('.'),
            });
        }
        self.patterns.push(TsGlobPattern { segments });
    }

    fn is_match(&self, path: &str) -> bool {
        self.patterns.iter().any(|pattern| pattern.is_match(path))
    }
}

impl TsGlobPattern {
    fn is_match(&self, path: &str) -> bool {
        let path_segments: Vec<_> = path.split('/').collect();
        let mut previous = vec![false; path_segments.len() + 1];
        let mut current = vec![false; path_segments.len() + 1];
        previous[0] = true;
        for pattern in &self.segments {
            current.fill(false);
            match pattern {
                TsGlobSegment::Recursive => {
                    for path_index in 0..=path_segments.len() {
                        current[path_index] = previous[path_index]
                            || (path_index > 0
                                && current[path_index - 1]
                                && !path_segments[path_index - 1].starts_with('.'));
                    }
                }
                TsGlobSegment::Pattern {
                    matcher,
                    matches_hidden,
                } => {
                    for (path_index, path_segment) in path_segments.iter().enumerate() {
                        if previous[path_index]
                            && (*matches_hidden || !path_segment.starts_with('.'))
                            && matcher.is_match(path_segment)
                        {
                            current[path_index + 1] = true;
                        }
                    }
                }
            }
            std::mem::swap(&mut previous, &mut current);
        }
        previous[path_segments.len()]
    }
}

fn project_globs(specs: &[Value], kind: &str, own_dir: &str, project_dir: &str) -> TsGlobSet {
    let mut globs = TsGlobSet::default();
    for raw in specs.iter().filter_map(Value::as_str) {
        let Some(path) = expand_config_path(raw, own_dir, project_dir) else {
            continue;
        };
        // TS only treats * and ? as wildcards. Keep brackets in paths such
        // as Next.js routes literal, and treat files entries as exact names.
        let mut pattern = globset::escape(&path);
        if kind != "files" {
            pattern = pattern.replace("[*]", "*").replace("[?]", "?");
        }
        let mut add = |pattern: &str| {
            globs.add(pattern);
        };
        let leaf = path.rsplit('/').next().unwrap_or_default();
        let directory = kind == "include" && !leaf.contains(['.', '*', '?']);
        if !directory {
            add(&pattern);
        }
        if directory || kind == "exclude" {
            add(&join_posix(&pattern, "**"));
        }
    }
    globs
}

impl TsProject {
    fn apply_config(&mut self, config: &Value, own_dir: &str) {
        // An absent key inherits. A null key clears the inherited value, so
        // e.g. exclude: null restores implicit output-directory filtering.
        for (name, field) in [
            ("files", &mut self.files),
            ("include", &mut self.include),
            ("exclude", &mut self.exclude),
        ] {
            if let Some(specs) = config.get(name) {
                *field = specs
                    .as_array()
                    .map(|values| project_globs(values, name, own_dir, &self.dir));
            }
        }

        let Some(options) = config.get("compilerOptions") else {
            return;
        };
        for (name, field) in [
            ("baseUrl", &mut self.base_url),
            ("outDir", &mut self.out_dir),
            ("declarationDir", &mut self.declaration_dir),
        ] {
            if let Some(path) = options.get(name) {
                *field = path
                    .as_str()
                    .and_then(|raw| expand_config_path(raw, own_dir, &self.dir));
            }
        }
        if let Some(value) = options.get("allowJs") {
            self.allow_js = value.as_bool();
        }
        if let Some(value) = options.get("checkJs") {
            self.check_js = value.as_bool().unwrap_or_default();
        }
        let Some(paths) = options.get("paths") else {
            return;
        };
        // Like baseUrl, paths is one compiler option. Both null and an empty
        // object clear the inherited table. Keep its origin until baseUrl is final.
        self.paths_dir = own_dir.to_string();
        self.rules = paths
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(pattern, targets)| {
                let targets = targets
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|target| target.trim().replace('\\', "/"))
                    .filter(|target| !target.is_empty())
                    .collect();
                Some(TsPathRule {
                    pattern: WildcardPattern::from_pattern(pattern),
                    targets,
                })
            })
            .collect();
        self.rules.sort_by(|a, b| {
            a.pattern
                .prefix_specificity_key()
                .cmp(&b.pattern.prefix_specificity_key())
        });
    }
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

fn config_dir(root: &Path, config: &Path) -> String {
    let parent = config.parent().unwrap_or(root);
    rel_posix_under(root, parent)
        .or_else(|| rel_posix_under(root, &canonicalize_best_effort(parent)))
        .unwrap_or_default()
}

fn load_concrete_tsconfig(state: &mut TsConfigLoadState<'_>, config_path: &Path, depth: usize) {
    if depth > MAX_TSCONFIG_DEPTH || state.remaining_visits == 0 {
        return;
    }
    let canon_cfg = canonicalize_best_effort(config_path);
    if !state.visited_concrete.insert(canon_cfg.clone()) {
        return;
    }
    let mut project = TsProject {
        dir: config_dir(state.canon_root, &canon_cfg),
        ..Default::default()
    };
    let Some(val) = load_tsconfig_recursive(state, &canon_cfg, &mut project, depth) else {
        return;
    };

    // A referenced project may extend this config. Finish the extends chain
    // first so that this valid relationship is not mistaken for a cycle.
    let cfg_parent = canon_cfg.parent().unwrap_or(state.canon_root);
    if let Some(refs_arr) = val.get("references").and_then(Value::as_array) {
        for ref_item in refs_arr {
            if let Some(ref_path_str) = ref_item.get("path").and_then(Value::as_str)
                && let Some(ref_path) =
                    resolve_local_tsconfig_path(state, cfg_parent, ref_path_str, true)
            {
                load_concrete_tsconfig(state, &ref_path, depth + 1);
            }
        }
    }
    // Tie-break equally scoped projects in reference order, before their parent.
    project.order = state.projects.len();
    state.projects.push(project);
}

fn load_tsconfig_recursive(
    state: &mut TsConfigLoadState<'_>,
    config_path: &Path,
    project: &mut TsProject,
    depth: usize,
) -> Option<Arc<Value>> {
    if depth > MAX_TSCONFIG_DEPTH || state.remaining_visits == 0 {
        return None;
    }
    let canon_cfg = canonicalize_best_effort(config_path);
    if !state.active_stack.insert(canon_cfg.clone()) {
        return None;
    }
    state.remaining_visits -= 1;
    let res = load_tsconfig_body(state, &canon_cfg, project, depth);
    state.active_stack.remove(&canon_cfg);
    res
}

fn load_tsconfig_body(
    state: &mut TsConfigLoadState<'_>,
    canon_cfg: &Path,
    project: &mut TsProject,
    depth: usize,
) -> Option<Arc<Value>> {
    let val = if let Some(cached) = state.parsed_cache.get(canon_cfg) {
        cached.clone()?
    } else {
        let parsed = state
            .manifests
            .read_config(canon_cfg)
            .and_then(|raw| serde_json::from_str::<Value>(&strip_jsonc(&raw)).ok())
            .map(Arc::new);
        state
            .parsed_cache
            .insert(canon_cfg.to_path_buf(), parsed.clone());
        parsed?
    };

    let cfg_parent = canon_cfg.parent().unwrap_or(state.canon_root);
    // Visit parents left to right, applying each option at its declaration.
    // References belong to a concrete project and are never inherited.
    if let Some(extends_val) = val.get("extends") {
        let extends_specs: Vec<&str> = match extends_val {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for spec in extends_specs {
            if let Some(ext_path) = resolve_local_tsconfig_path(state, cfg_parent, spec, false) {
                load_tsconfig_recursive(state, &ext_path, project, depth + 1);
            }
        }
    }
    if canon_cfg
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("jsconfig.json"))
    {
        project.allow_js = Some(true);
    }
    project.apply_config(&val, &config_dir(state.canon_root, canon_cfg));
    Some(val)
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
        active_stack: HashSet::new(),
        parsed_cache: HashMap::new(),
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

    (!state.projects.is_empty()).then(|| TsConfigPaths {
        has_scoped_paths: state.projects.iter().any(|project| {
            (!project.rules.is_empty() || project.base_url.is_some())
                && (project.files.is_some()
                    || project.include.is_some()
                    || project.exclude.is_some()
                    || project.declaration_dir.is_some()
                    || project.out_dir.is_some()
                    || !project.dir.is_empty())
        }),
        projects: state.projects.into(),
    })
}
