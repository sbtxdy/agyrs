//! Comma-separated glob filter parsing with `!` negation and hidden/ignored dir detection.

use crate::parse::types::{GlobKind, SearchQuery, SearchQueryType};
use agyrs_core::lang::{is_lockfile_path, is_minified_asset_path, is_sourcemap_path};
use agyrs_core::paths::{DEFAULT_IGNORE_DIRS, is_output_dir, to_posix_path};
use globset::{GlobBuilder, GlobMatcher};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct GlobRule {
    pub pattern: String,
    matcher: GlobMatcher,
    match_basename: bool,
    dir_only: bool,
    dir_subtree_matcher: Option<GlobMatcher>,
    dir_prune_matcher: Option<GlobMatcher>,
}

impl GlobRule {
    fn matches(&self, rel_posix: &str, base: &str, is_dir: bool) -> bool {
        let self_match = (!self.dir_only || is_dir)
            && (self.matcher.is_match(rel_posix)
                || (self.match_basename && self.matcher.is_match(base)));
        self_match
            || self
                .dir_subtree_matcher
                .as_ref()
                .is_some_and(|m| m.is_match(rel_posix))
    }

    fn matches_any(&self, candidates: [Option<&str>; 2], is_dir: bool) -> bool {
        candidates.into_iter().flatten().any(|cand| {
            let base = cand.rsplit('/').next().unwrap_or(cand);
            self.matches(cand, base, is_dir)
        })
    }
}

fn subtree_pattern(body: &str, rooted: bool) -> String {
    if rooted {
        format!("{body}/**")
    } else {
        format!("**/{body}/**")
    }
}

#[derive(Debug, Clone)]
pub struct ParsedGlobFilter {
    pub positives: Vec<GlobRule>,
    pub negatives: Vec<GlobRule>,
    pub targets_hidden: bool,
    case_sensitive: bool,
}

impl ParsedGlobFilter {
    pub fn matches(&self, rel_posix: &str) -> bool {
        self.matches_paths(rel_posix, None, false)
    }

    pub fn matches_paths(
        &self,
        rel_to_root: &str,
        display_rel: Option<&str>,
        is_dir: bool,
    ) -> bool {
        let candidates = [Some(rel_to_root), display_rel];
        if !self.positives.is_empty()
            && !self
                .positives
                .iter()
                .any(|r| r.matches_any(candidates, is_dir))
        {
            return false;
        }
        !self
            .negatives
            .iter()
            .any(|r| r.matches_any(candidates, is_dir))
    }

    pub fn has_negatives(&self) -> bool {
        !self.negatives.is_empty()
    }

    pub fn excludes_dir(
        &self,
        rel_to_root: &str,
        display_rel: Option<&str>,
        files_only: bool,
    ) -> bool {
        if self.negatives.is_empty() {
            return false;
        }
        let candidates = [Some(rel_to_root), display_rel];
        self.negatives.iter().any(|rule| {
            let matches_dir_subtree = rule.dir_subtree_matcher.is_some()
                || rule.pattern == "**"
                || rule.pattern.ends_with("/**");
            if matches_dir_subtree && rule.matches_any(candidates, true) {
                return true;
            }
            files_only
                && rule.dir_prune_matcher.as_ref().is_some_and(|prune| {
                    candidates
                        .into_iter()
                        .flatten()
                        .any(|cand| prune.is_match(cand))
                })
        })
    }

    pub fn targets_dir(&self, dir: &str) -> bool {
        self.positives.iter().any(|rule| {
            if self.case_sensitive && !is_output_dir(dir) {
                glob_targets_dir(&rule.pattern, dir)
            } else {
                to_posix_path(&rule.pattern)
                    .split(['/', ',', '{', '}'])
                    .any(|seg| seg.eq_ignore_ascii_case(dir))
            }
        })
    }
}

pub fn compile_glob_matcher(
    pattern: &str,
    raw_input: &str,
    case_sensitive: bool,
) -> Result<GlobMatcher, String> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .empty_alternates(true)
        .case_insensitive(!case_sensitive)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("Invalid glob pattern '{raw_input}': {e}"))
}

fn find_closing_bracket(bytes: &[u8], open_idx: usize) -> Option<usize> {
    let mut i = open_idx + 1;
    if i < bytes.len() && (bytes[i] == b'!' || bytes[i] == b'^') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b']' {
        i += 1;
    }
    while i < bytes.len() {
        if bytes[i] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn split_top_level_glob_list(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = raw.as_bytes();
    let mut brace_depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                if let Some(close) = find_closing_bracket(bytes, i) {
                    i = close + 1;
                    continue;
                }
            }
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b',' if brace_depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&raw[start..]);
    parts
}

pub fn pattern_targets_hidden(pattern: &str) -> bool {
    let normalized = to_posix_path(pattern);
    let mut s = normalized.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'.' {
            continue;
        }
        let prev_ok = idx == 0 || matches!(bytes[idx - 1], b'/' | b',' | b'{');
        let next_ok = bytes
            .get(idx + 1)
            .is_some_and(|&nb| nb != b'.' && nb != b'/');
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

pub fn glob_targets_dir(glob: &str, dir: &str) -> bool {
    to_posix_path(glob)
        .split(['/', ',', '{', '}'])
        .any(|seg| seg == dir)
}

const LOCKFILE_GLOB_MARKERS: &[&str] = &[
    ".lock",
    "*lock",
    "lockfile",
    "-lock.",
    "-lock*",
    "lock.json",
    "lock.yaml",
    "lock.yml",
    "lock.toml",
    "lock.hcl",
    "locks",
    "shrinkwrap",
    "go.sum",
    ".sum",
];

const MAX_BRACE_EXPANSIONS: usize = 128;

fn expand_one_brace_level(pattern: &str, max_out: usize) -> Option<Vec<String>> {
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut open = None;
    let mut depth = 0usize;
    let mut alts_ranges: Vec<(usize, usize)> = Vec::new();
    let mut alt_start = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                if let Some(close) = find_closing_bracket(bytes, i) {
                    i = close + 1;
                    continue;
                }
            }
            b'{' => {
                if depth == 0 {
                    open = Some(i);
                    alt_start = i + 1;
                }
                depth += 1;
            }
            b',' if depth == 1 => {
                alts_ranges.push((alt_start, i));
                alt_start = i + 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let open_idx = open?;
                    alts_ranges.push((alt_start, i));
                    if alts_ranges.len() > max_out {
                        return None;
                    }
                    let prefix = &pattern[..open_idx];
                    let suffix = &pattern[i + 1..];
                    let out = alts_ranges
                        .into_iter()
                        .map(|(s, e)| format!("{prefix}{}{suffix}", &pattern[s..e]))
                        .collect();
                    return Some(out);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn expand_glob_braces(pattern: &str) -> Vec<String> {
    let mut pending = vec![pattern.to_string()];
    let mut expanded = Vec::new();
    while let Some(item) = pending.pop() {
        let remaining_budget = MAX_BRACE_EXPANSIONS.saturating_sub(expanded.len() + pending.len());
        if let Some(parts) = expand_one_brace_level(&item, remaining_budget + 1) {
            pending.extend(parts.into_iter().rev());
        } else {
            expanded.push(item);
        }
    }
    expanded
}

fn positive_glob_variants_match(
    raw_glob: Option<&str>,
    mut pred: impl FnMut(&str) -> bool,
) -> bool {
    let Some(raw) = raw_glob else {
        return false;
    };
    split_top_level_glob_list(raw).into_iter().any(|part| {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') {
            return false;
        }
        expand_glob_braces(trimmed).into_iter().any(|variant| {
            let lower = to_posix_path(variant.trim()).to_ascii_lowercase();
            pred(&lower)
        })
    })
}

/// Returns `true` when any positive (non-`!`) segment in `raw_glob` explicitly targets lockfiles
/// (e.g. `*.lock`, `Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `go.sum`, `*.{toml,lock}`),
/// rather than generic wildcards like `*`, `**/*`, `*.json`, or `*.yaml`.
pub(crate) fn glob_explicitly_targets_lockfile(raw_glob: Option<&str>) -> bool {
    positive_glob_variants_match(raw_glob, |lower| {
        LOCKFILE_GLOB_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
    })
}

fn file_type_explicitly_targets_lockfile(file_type: Option<&str>) -> bool {
    let Some(raw) = file_type else {
        return false;
    };
    let key = raw.trim().trim_start_matches('.');
    key.eq_ignore_ascii_case("lock")
        || key.eq_ignore_ascii_case("lockb")
        || key.eq_ignore_ascii_case("sum")
}

fn contains_non_alpha_prefixed_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack
        .match_indices(token)
        .any(|(idx, _)| idx == 0 || !bytes[idx - 1].is_ascii_alphabetic())
}

pub(crate) fn glob_explicitly_targets_minified(raw_glob: Option<&str>) -> bool {
    positive_glob_variants_match(raw_glob, |lower| {
        lower.contains(".min.")
            || lower.contains(".min*")
            || lower.ends_with(".min")
            || ["min.js", "min.css", "min.mjs", "min.cjs"]
                .iter()
                .any(|tok| contains_non_alpha_prefixed_token(lower, tok))
    })
}

pub(crate) fn glob_explicitly_targets_sourcemap(raw_glob: Option<&str>) -> bool {
    positive_glob_variants_match(raw_glob, |lower| lower.contains(".map"))
}

fn file_type_explicitly_targets_sourcemap(file_type: Option<&str>) -> bool {
    file_type.is_some_and(|raw| {
        raw.trim()
            .trim_start_matches('.')
            .eq_ignore_ascii_case("map")
    })
}

/// Returns `true` when `rel_posix` is a default-excluded noise artifact (lockfile, minified
/// JS/CSS bundle, or `.map` sourcemap) during `text`/`regex` directory searches unless opted in
/// explicitly via `include_ignored`, `glob`, or `file_type`.
pub(crate) fn should_skip_default_noise_file(query: &SearchQuery, rel_posix: &str) -> bool {
    if query.include_ignored
        || !matches!(
            query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex
        )
    {
        return false;
    }
    let path = Path::new(rel_posix);
    if is_lockfile_path(path) {
        return !glob_explicitly_targets_lockfile(query.glob.as_deref())
            && !file_type_explicitly_targets_lockfile(query.file_type.as_deref());
    }
    if is_sourcemap_path(path) {
        return !glob_explicitly_targets_sourcemap(query.glob.as_deref())
            && !file_type_explicitly_targets_sourcemap(query.file_type.as_deref());
    }
    if is_minified_asset_path(path) {
        return !glob_explicitly_targets_minified(query.glob.as_deref());
    }
    false
}

pub fn parse_glob_filter(
    raw: Option<&str>,
    case_sensitive: bool,
) -> Result<Option<ParsedGlobFilter>, String> {
    parse_glob_filter_for_kind(raw, case_sensitive, GlobKind::File)
}

pub fn parse_glob_filter_for_kind(
    raw: Option<&str>,
    case_sensitive: bool,
    kind: GlobKind,
) -> Result<Option<ParsedGlobFilter>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let items: Vec<&str> = split_top_level_glob_list(raw)
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if items.is_empty() {
        return Err(format!("Invalid glob pattern '{raw}': pattern is empty"));
    }

    let mut positives = Vec::new();
    let mut negatives = Vec::new();

    for item in items {
        let (negated, rest) = match item.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, item),
        };
        let body = to_posix_path(rest.trim());
        if body.is_empty() {
            return Err(format!("Invalid glob pattern '{raw}': empty rule '{item}'"));
        }
        let anchored = body.starts_with('/') || body.starts_with("./");
        let mut stripped = body.as_str();
        loop {
            if let Some(next) = stripped.strip_prefix('/') {
                stripped = next;
            } else if let Some(next) = stripped.strip_prefix("./") {
                stripped = next;
            } else {
                break;
            }
        }
        if stripped.is_empty() {
            return Err(format!(
                "Invalid glob pattern '{raw}': empty path in '{item}'"
            ));
        }

        let dir_only = stripped.ends_with('/');
        let clean_body = if dir_only {
            stripped.trim_end_matches('/')
        } else {
            stripped
        };
        if clean_body.is_empty() {
            return Err(format!(
                "Invalid glob pattern '{raw}': empty path in '{item}'"
            ));
        }
        let rooted = anchored || clean_body.contains('/');
        let rule = if dir_only && !negated {
            match kind {
                GlobKind::File => {
                    let pattern = subtree_pattern(clean_body, rooted);
                    let matcher = compile_glob_matcher(&pattern, raw, case_sensitive)?;
                    GlobRule {
                        pattern,
                        matcher,
                        match_basename: false,
                        dir_only: false,
                        dir_subtree_matcher: None,
                        dir_prune_matcher: None,
                    }
                }
                GlobKind::Directory | GlobKind::All => {
                    let pattern = clean_body.to_string();
                    let matcher = compile_glob_matcher(&pattern, raw, case_sensitive)?;
                    let dir_subtree_matcher = if kind == GlobKind::All {
                        let sub_pat = subtree_pattern(clean_body, rooted);
                        Some(compile_glob_matcher(&sub_pat, raw, case_sensitive)?)
                    } else {
                        None
                    };
                    GlobRule {
                        pattern,
                        matcher,
                        match_basename: !rooted,
                        dir_only: true,
                        dir_subtree_matcher,
                        dir_prune_matcher: None,
                    }
                }
            }
        } else {
            let pattern = clean_body.to_string();
            let dir_subtree_matcher = if negated && !pattern.ends_with("/**") && pattern != "**" {
                let sub_pat = subtree_pattern(&pattern, rooted);
                Some(compile_glob_matcher(&sub_pat, raw, case_sensitive)?)
            } else {
                None
            };
            let dir_prune_matcher = if negated && let Some(dir_prefix) = pattern.strip_suffix("/**")
            {
                let dir_prefix = dir_prefix.trim_end_matches('/');
                (!dir_prefix.is_empty())
                    .then(|| compile_glob_matcher(dir_prefix, raw, case_sensitive))
                    .transpose()?
            } else {
                None
            };
            let matcher = compile_glob_matcher(&pattern, raw, case_sensitive)?;
            GlobRule {
                pattern,
                matcher,
                match_basename: !rooted,
                dir_only,
                dir_subtree_matcher,
                dir_prune_matcher,
            }
        };
        if negated {
            negatives.push(rule);
        } else {
            positives.push(rule);
        }
    }

    let targets_hidden = positives
        .iter()
        .any(|rule| pattern_targets_hidden(&rule.pattern));

    Ok(Some(ParsedGlobFilter {
        positives,
        negatives,
        targets_hidden,
        case_sensitive,
    }))
}

pub fn resolve_unignored_dirs(
    include_ignored: bool,
    filters: &[Option<&ParsedGlobFilter>],
) -> HashSet<String> {
    let mut unignored = HashSet::new();
    let targets = |dir: &str| {
        filters
            .iter()
            .any(|f| f.is_some_and(|filter| filter.targets_dir(dir)))
    };
    if include_ignored {
        if targets(".git") {
            unignored.insert(".git".to_string());
        }
        return unignored;
    }
    for &dir in DEFAULT_IGNORE_DIRS {
        if targets(dir) {
            unignored.insert(dir.to_string());
        }
    }
    unignored
}

fn literal_leading_dir_prefix(pattern: &str, include_last_seg: bool) -> Option<String> {
    let segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let dir_seg_count = if include_last_seg {
        segs.len()
    } else if segs.len() < 2 {
        return None;
    } else {
        segs.len() - 1
    };
    let mut literal_segs = Vec::new();
    for &seg in &segs[..dir_seg_count] {
        if seg
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
        {
            break;
        }
        literal_segs.push(seg);
    }
    if literal_segs.is_empty() {
        None
    } else {
        Some(literal_segs.join("/"))
    }
}

fn path_prefixes_overlap(a: &str, b: &str) -> bool {
    let a_segs: Vec<&str> = a.split('/').filter(|s| !s.is_empty()).collect();
    let b_segs: Vec<&str> = b.split('/').filter(|s| !s.is_empty()).collect();
    !a_segs.is_empty()
        && !b_segs.is_empty()
        && a_segs
            .iter()
            .zip(b_segs.iter())
            .all(|(sa, sb)| sa.eq_ignore_ascii_case(sb))
}

pub fn build_glob_path_mismatch_hint(
    base_cwd: &Path,
    search_root: &Path,
    root_rel_prefix: Option<&str>,
    raw_glob: Option<&str>,
    filter: Option<&ParsedGlobFilter>,
) -> Option<String> {
    let prefix = root_rel_prefix.filter(|p| !p.is_empty())?;
    let raw = raw_glob.map(str::trim).filter(|s| !s.is_empty())?;
    let gf = filter?;
    if gf.positives.is_empty() {
        return None;
    }
    let mut any_exists_at_cwd = false;
    for rule in &gf.positives {
        let lead =
            literal_leading_dir_prefix(&rule.pattern, rule.dir_only && !rule.match_basename)?;
        if path_prefixes_overlap(prefix, &lead) || search_root.join(&lead).exists() {
            return None;
        }
        if base_cwd.join(lead).exists() {
            any_exists_at_cwd = true;
        }
    }
    if any_exists_at_cwd {
        Some(format!(
            "[hint: glob \"{raw}\" targets paths outside path \"{prefix}\" — omit 'path' or adjust 'glob']"
        ))
    } else {
        None
    }
}

fn is_literal_bare_dir_glob(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
        && !pattern.split('/').any(|seg| seg == "..")
}

/// Detects a bare directory path passed to `glob` without `/**` (e.g. `glob: "src"` or
/// `glob: "crates/foo"`) when that directory exists under `search_root` or `base_cwd`.
pub fn build_bare_dir_glob_hint(
    base_cwd: &Path,
    search_root: &Path,
    root_rel_prefix: Option<&str>,
    filter: Option<&ParsedGlobFilter>,
) -> Option<String> {
    let gf = filter?;
    let prefix = root_rel_prefix.filter(|p| !p.is_empty());
    for rule in &gf.positives {
        if rule.dir_only || !is_literal_bare_dir_glob(&rule.pattern) {
            continue;
        }
        let dir = rule.pattern.as_str();
        if search_root.join(dir).is_dir() {
            let suggested_path = match prefix {
                Some(p) => format!("{p}/{dir}"),
                None => dir.to_string(),
            };
            return Some(format!(
                "Hint: glob \"{dir}\" is a bare directory path — use path: \"{suggested_path}\" or glob: \"{dir}/**\"."
            ));
        }
        if let Some(p) = prefix
            && base_cwd.join(dir).is_dir()
        {
            if path_prefixes_overlap(p, dir) {
                return Some(format!(
                    "Hint: glob \"{dir}\" is a bare directory path — use path: \"{dir}\" or glob: \"{dir}/**\"."
                ));
            }
            return Some(format!(
                "Hint: glob \"{dir}\" targets directory outside path \"{p}\" — use path: \"{dir}\" or omit 'path' with glob: \"{dir}/**\"."
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        glob_explicitly_targets_lockfile, glob_explicitly_targets_minified,
        glob_explicitly_targets_sourcemap,
    };

    #[test]
    fn brace_expanded_lockfile_globs_recognized() {
        for pattern in [
            "*.{toml,lock}",
            "{Cargo.lock,package-lock.json}",
            "Cargo.{toml,lock}",
            "go.{mod,sum}",
            "pnpm-lock.{yaml,yml}",
            "package{-lock,}.json",
            "{src/*.rs,{Cargo,poetry}.lock}",
            "*.rs,*.{toml,lock}",
        ] {
            assert!(
                glob_explicitly_targets_lockfile(Some(pattern)),
                "expected lockfile opt-in for {pattern}"
            );
        }

        for pattern in [
            "*.{json,yaml}",
            "{*.toml,*.yaml}",
            "src/{a,b}.{ts,tsx}",
            "!*.{toml,lock}",
            "[a{b,c}].txt",
            "*",
        ] {
            assert!(
                !glob_explicitly_targets_lockfile(Some(pattern)),
                "unexpected lockfile opt-in for {pattern}"
            );
        }
    }

    #[test]
    fn minified_and_sourcemap_glob_opt_ins_reject_generic_wildcards() {
        for pat in [
            "*.min.js",
            "*.min.*",
            "*.{ts,min.css}",
            "*min.mjs",
            "dist/*.min",
            "*.min.js.map",
        ] {
            assert!(
                glob_explicitly_targets_minified(Some(pat)),
                "expected minified opt-in for {pat}"
            );
        }
        for pat in ["*.js", "*.css", "**/*", "admin.js", "!*.min.js"] {
            assert!(
                !glob_explicitly_targets_minified(Some(pat)),
                "unexpected minified opt-in for {pat}"
            );
        }

        for pat in ["*.map", "*.js.map", "*.min.js.map", "*.{ts,map}"] {
            assert!(
                glob_explicitly_targets_sourcemap(Some(pat)),
                "expected sourcemap opt-in for {pat}"
            );
        }
        for pat in ["*.json", "src/map/**", "**/*", "!*.map"] {
            assert!(
                !glob_explicitly_targets_sourcemap(Some(pat)),
                "unexpected sourcemap opt-in for {pat}"
            );
        }
    }
}
