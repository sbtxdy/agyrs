//! JS/TS monorepo workspace discovery (`package.json` `workspaces` and `pnpm-workspace.yaml`)
//! and bare/subpath workspace package import resolution.

use super::{ImportResolver, ManifestReader, WildcardPattern};
use crate::workspace_io::push_unique_str;
use agyrs_core::paths::{default_ignored_dir, join_posix, normalize_rel_posix};
use agyrs_core::toml::strip_toml_comment;
use globset::{GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const MAX_WORKSPACE_PACKAGES: usize = 512;
const MAX_WORKSPACE_GLOB_DEPTH: usize = 6;
const MAX_EXPORT_RECURSION_DEPTH: usize = 8;

#[derive(Debug, Clone)]
struct JsExportRule {
    pattern: WildcardPattern,
    targets: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct JsWorkspacePackage {
    pub name: String,
    pub dir: String,
    exports: Vec<JsExportRule>,
    root_entries: Vec<String>,
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .map_or_else(|| trimmed.to_string(), |s| s.trim().to_string())
}

fn parse_pnpm_workspace_yaml(content: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    let mut in_packages = false;
    let mut packages_indent = 0usize;

    for raw_line in content.lines() {
        let stripped = strip_toml_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = stripped
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();

        if !in_packages {
            if let Some(rest) = trimmed.strip_prefix("packages:") {
                let rest_trimmed = rest.trim();
                if let Some(inner) = rest_trimmed
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                {
                    for part in inner.split(',') {
                        push_unique_str(&mut patterns, unquote_yaml_scalar(part));
                    }
                } else {
                    in_packages = true;
                    packages_indent = indent;
                }
            }
            continue;
        }

        if indent <= packages_indent && !trimmed.starts_with('-') {
            break;
        }
        if let Some(after_dash) = trimmed.strip_prefix('-')
            && (after_dash.is_empty() || after_dash.starts_with([' ', '\t']))
        {
            push_unique_str(&mut patterns, unquote_yaml_scalar(after_dash));
        }
    }

    patterns
}

fn load_package_json_workspaces(root: &Path, manifests: &mut ManifestReader) -> Vec<String> {
    let Some(content) = manifests.read(&root.join("package.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&content) else {
        return Vec::new();
    };
    let arr = match val.get("workspaces") {
        Some(Value::Array(a)) => Some(a),
        Some(Value::Object(obj)) => obj.get("packages").and_then(Value::as_array),
        _ => None,
    };
    let mut out = Vec::new();
    for item in arr.into_iter().flatten() {
        if let Some(s) = item.as_str() {
            push_unique_str(&mut out, s.trim().to_string());
        }
    }
    out
}

fn normalize_glob_pattern(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

fn compile_glob(pattern: &str) -> Option<GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .ok()
        .map(|g| g.compile_matcher())
}

fn compile_exclude_set(excludes: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for ex in excludes {
        for pat in [ex.clone(), format!("{ex}/**")] {
            if let Ok(g) = GlobBuilder::new(&pat).literal_separator(true).build() {
                builder.add(g);
            }
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

fn expand_workspace_patterns(
    root: &Path,
    raw_patterns: &[String],
    manifests: &mut ManifestReader,
) -> BTreeSet<String> {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for raw in raw_patterns {
        let trimmed = raw.trim();
        let (target, pat) = match trimmed.strip_prefix('!') {
            Some(neg) => (&mut excludes, neg),
            None => (&mut includes, trimmed),
        };
        let norm = normalize_glob_pattern(pat);
        if !norm.is_empty() {
            target.push(norm);
        }
    }
    let exclude_set = compile_exclude_set(&excludes);
    let mut matched_dirs = BTreeSet::new();
    // A removed ignored manifest can reappear without a catalog event. Bound
    // negative probes separately so empty glob matches never displace packages.
    let probe_limit = manifests.extra_configs.len() + MAX_WORKSPACE_PACKAGES;
    let mut has_manifest = |dir: &Path| {
        let path = dir.join("package.json");
        if path.is_file() {
            return true;
        }
        manifests.watch_missing(path, probe_limit);
        false
    };

    for inc in &includes {
        if matched_dirs.len() >= MAX_WORKSPACE_PACKAGES {
            break;
        }
        let segs: Vec<&str> = inc.split('/').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            continue;
        }
        let first_wild = segs
            .iter()
            .position(|s| s.contains('*') || s.contains('?'))
            .unwrap_or(segs.len());
        let static_prefix = segs[..first_wild].join("/");

        if first_wild == segs.len() {
            if let Some(norm_dir) = normalize_rel_posix(&static_prefix)
                && !norm_dir.is_empty()
                && !exclude_set.is_match(&norm_dir)
                && has_manifest(&root.join(&norm_dir))
            {
                matched_dirs.insert(norm_dir);
            }
            continue;
        }

        let Some(inc_matcher) = compile_glob(inc) else {
            continue;
        };
        let max_depth = if segs[first_wild..].contains(&"**") {
            MAX_WORKSPACE_GLOB_DEPTH
        } else {
            segs.len() - first_wild
        };

        let start_abs = if static_prefix.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&static_prefix)
        };
        if !start_abs.is_dir() {
            continue;
        }

        let mut stack: Vec<(PathBuf, String, usize)> = vec![(start_abs, static_prefix, 0)];
        let mut visited: HashSet<String> = HashSet::new();
        while let Some((dir_abs, dir_rel, depth)) = stack.pop() {
            if matched_dirs.len() >= MAX_WORKSPACE_PACKAGES {
                break;
            }
            if !visited.insert(dir_rel.clone()) {
                continue;
            }
            if !dir_rel.is_empty()
                && inc_matcher.is_match(&dir_rel)
                && !exclude_set.is_match(&dir_rel)
                && has_manifest(&dir_abs)
            {
                matched_dirs.insert(dir_rel.clone());
            }
            if depth >= max_depth {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir_abs) else {
                continue;
            };
            let mut subdirs: Vec<(PathBuf, String)> = entries
                .flatten()
                .filter_map(|e| {
                    if !e.file_type().is_ok_and(|ft| ft.is_dir()) {
                        return None;
                    }
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || default_ignored_dir(&name) {
                        return None;
                    }
                    let child_rel = join_posix(&dir_rel, &name);
                    (!exclude_set.is_match(&child_rel)).then(|| (e.path(), child_rel))
                })
                .collect();
            subdirs.sort_by(|a, b| b.1.cmp(&a.1));
            for (child_abs, child_rel) in subdirs {
                stack.push((child_abs, child_rel, depth + 1));
            }
        }
    }

    matched_dirs
}

fn collect_export_targets(val: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_EXPORT_RECURSION_DEPTH {
        return;
    }
    match val {
        Value::String(s) => push_unique_str(out, s.trim().to_string()),
        Value::Array(arr) => {
            for item in arr {
                collect_export_targets(item, depth + 1, out);
            }
        }
        Value::Object(map) => {
            const PRIORITY_CONDITIONS: &[&str] = &[
                "source",
                "development",
                "import",
                "types",
                "module",
                "default",
                "require",
                "browser",
                "node",
            ];
            for &key in PRIORITY_CONDITIONS {
                if let Some(v) = map.get(key) {
                    collect_export_targets(v, depth + 1, out);
                }
            }
            let mut remaining: Vec<(&String, &Value)> = map
                .iter()
                .filter(|(k, _)| !PRIORITY_CONDITIONS.contains(&k.as_str()))
                .collect();
            remaining.sort_by_key(|(k, _)| *k);
            for (_, v) in remaining {
                collect_export_targets(v, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn parse_package_exports(exports_val: &Value) -> Vec<JsExportRule> {
    let mut rules = Vec::new();
    let mut push_rule = |key: &str, val: &Value| {
        let mut targets = Vec::new();
        collect_export_targets(val, 0, &mut targets);
        if !targets.is_empty() {
            rules.push(JsExportRule {
                pattern: WildcardPattern::from_pattern(key),
                targets,
            });
        }
    };

    match exports_val {
        Value::String(_) | Value::Array(_) => push_rule("", exports_val),
        Value::Object(map) if map.keys().any(|k| k == "." || k.starts_with("./")) => {
            for (raw_key, sub_val) in map {
                let key = if raw_key == "." {
                    ""
                } else if let Some(stripped) = raw_key.strip_prefix("./") {
                    stripped
                } else {
                    continue;
                };
                push_rule(key, sub_val);
            }
        }
        Value::Object(_) => push_rule("", exports_val),
        _ => {}
    }

    rules.sort_by(|a, b| {
        a.pattern
            .prefix_specificity_key()
            .cmp(&b.pattern.prefix_specificity_key())
            .then_with(|| a.pattern.suffix.cmp(&b.pattern.suffix))
    });
    rules
}

fn parse_workspace_package(
    root: &Path,
    dir_rel: &str,
    known_files: &HashSet<String>,
    manifests: &mut ManifestReader,
) -> Option<JsWorkspacePackage> {
    let rel = join_posix(dir_rel, "package.json");
    let path = root.join(&rel);
    let content = if known_files.contains(&rel) {
        manifests.read(&path)
    } else {
        manifests.read_config(&path)
    }?;
    let val: Value = serde_json::from_str(&content).ok()?;
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let exports = val
        .get("exports")
        .map(parse_package_exports)
        .unwrap_or_default();
    let mut root_entries = Vec::new();
    for field in ["source", "module", "main", "types", "typings"] {
        if let Some(s) = val.get(field).and_then(Value::as_str) {
            push_unique_str(&mut root_entries, s.trim().to_string());
        }
    }

    Some(JsWorkspacePackage {
        name,
        dir: dir_rel.to_string(),
        exports,
        root_entries,
    })
}

pub(super) fn discover_js_workspaces(
    root: &Path,
    known_files: &HashSet<String>,
    manifests: &mut ManifestReader,
) -> Option<HashMap<String, JsWorkspacePackage>> {
    let mut patterns = load_package_json_workspaces(root, manifests);
    if let Some(yaml) = manifests.read(&root.join("pnpm-workspace.yaml")) {
        for p in parse_pnpm_workspace_yaml(&yaml) {
            push_unique_str(&mut patterns, p);
        }
    }
    if patterns.is_empty() {
        return None;
    }

    let mut packages = HashMap::new();
    for dir_rel in expand_workspace_patterns(root, &patterns, manifests) {
        if let Some(pkg) = parse_workspace_package(root, &dir_rel, known_files, manifests) {
            packages.entry(pkg.name.clone()).or_insert(pkg);
        }
    }
    Some(packages)
}

fn split_npm_package_specifier(spec: &str) -> Option<(&str, Option<&str>)> {
    if spec.is_empty() {
        return None;
    }
    let (pkg, sub) = if spec.starts_with('@') {
        let (scope, rest) = spec.split_once('/')?;
        if scope.len() <= 1 || rest.is_empty() {
            return None;
        }
        match rest.split_once('/') {
            Some((name, s)) if !name.is_empty() => (&spec[..scope.len() + 1 + name.len()], Some(s)),
            Some(_) => return None,
            None => (spec, None),
        }
    } else {
        match spec.split_once('/') {
            Some((name, s)) if !name.is_empty() => (name, Some(s)),
            Some(_) => return None,
            None => (spec, None),
        }
    };
    let clean_sub = sub.map(|s| s.trim_matches('/')).filter(|s| !s.is_empty());
    Some((pkg, clean_sub))
}

impl ImportResolver {
    fn probe_workspace_target(&self, pkg_dir: &str, raw_target: &str) -> Option<String> {
        let cleaned = raw_target
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        if cleaned.is_empty() {
            return None;
        }
        if let Some(hit) = self.probe_js_ts_target(&join_posix(pkg_dir, &cleaned)) {
            return Some(hit);
        }
        // Remap build output prefixes (`dist/`, `build/`, ...) back to `src/` or package root.
        for build_prefix in ["dist/", "build/", "lib/", "out/", "esm/", "cjs/"] {
            if let Some(rest) = cleaned.strip_prefix(build_prefix)
                && let Some(hit) = self
                    .probe_js_ts_target(&join_posix(pkg_dir, &format!("src/{rest}")))
                    .or_else(|| self.probe_js_ts_target(&join_posix(pkg_dir, rest)))
            {
                return Some(hit);
            }
        }
        None
    }

    pub(super) fn resolve_js_workspace_import(
        &self,
        source_rel: &str,
        cleaned: &str,
    ) -> Option<String> {
        let packages = self.js_workspaces.as_ref()?;
        let (pkg_name, subpath) = split_npm_package_specifier(cleaned)?;
        let pkg = packages.get(pkg_name)?;

        let resolved = match subpath {
            None => pkg
                .exports
                .iter()
                .filter(|r| !r.pattern.has_wildcard && r.pattern.prefix.is_empty())
                .flat_map(|r| r.targets.iter())
                .find_map(|t| self.probe_workspace_target(&pkg.dir, t))
                .or_else(|| {
                    pkg.root_entries
                        .iter()
                        .find_map(|entry| self.probe_workspace_target(&pkg.dir, entry))
                })
                .or_else(|| self.probe_js_ts_target(&join_posix(&pkg.dir, "src/index")))
                .or_else(|| self.probe_js_ts_target(&join_posix(&pkg.dir, "index")))
                .or_else(|| self.probe_js_ts_target(&join_posix(&pkg.dir, "src/main"))),
            Some(sub) => pkg
                .exports
                .iter()
                .filter(|r| r.pattern.has_wildcard || !r.pattern.prefix.is_empty())
                .find_map(|rule| {
                    let val = rule.pattern.capture(sub)?;
                    rule.targets.iter().find_map(|tpl| {
                        self.probe_workspace_target(&pkg.dir, &rule.pattern.expand(tpl, val))
                    })
                })
                .or_else(|| self.probe_js_ts_target(&join_posix(&pkg.dir, &format!("src/{sub}"))))
                .or_else(|| self.probe_js_ts_target(&join_posix(&pkg.dir, sub))),
        };

        resolved.filter(|hit| hit != source_rel)
    }
}
