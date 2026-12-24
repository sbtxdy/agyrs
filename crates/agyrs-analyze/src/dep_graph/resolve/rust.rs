//! Rust module/use path resolution and `Cargo.toml` workspace discovery.

use super::{ImportResolver, ManifestReader, ResolvedImport, clean_specifier};
use crate::workspace_io::{is_posix_path_in_dir, rust_child_module_dir, rust_file_name_and_stem};
use agyrs_core::ImportedModule;
use agyrs_core::paths::{join_posix, normalize_rel_posix, parent_posix};
use agyrs_core::toml::parse_cargo_toml_str;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
pub(super) struct RustCrateInfo {
    crate_dir: String,
    default_src_dir: String,
    lib_cand: String,
    src_dir: String,
    lib_root: Option<String>,
    bin_root: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct RustWorkspaceInfo {
    /// Sorted by `crate_dir.len()` descending so nested crates match before parent crates.
    crates_by_dir: Vec<RustCrateInfo>,
    crates_by_ident: HashMap<String, RustCrateInfo>,
}

impl RustWorkspaceInfo {
    pub(super) fn with_updated_known_files(&self, known_files: &HashSet<String>) -> Self {
        let refresh = |info: &RustCrateInfo| {
            let lib_root = known_files
                .contains(&info.lib_cand)
                .then(|| info.lib_cand.clone());
            let src_dir = if lib_root.is_some() {
                parent_posix(&info.lib_cand).to_string()
            } else {
                info.default_src_dir.clone()
            };
            let bin_cand = join_posix(&src_dir, "main.rs");
            let bin_root = known_files.contains(&bin_cand).then_some(bin_cand);
            RustCrateInfo {
                crate_dir: info.crate_dir.clone(),
                default_src_dir: info.default_src_dir.clone(),
                lib_cand: info.lib_cand.clone(),
                src_dir,
                lib_root,
                bin_root,
            }
        };
        Self {
            crates_by_dir: self.crates_by_dir.iter().map(refresh).collect(),
            crates_by_ident: self
                .crates_by_ident
                .iter()
                .map(|(k, v)| (k.clone(), refresh(v)))
                .collect(),
        }
    }
}

impl ImportResolver {
    pub(crate) fn rust_lib_roots(&self) -> impl Iterator<Item = (&str, &str)> {
        self.rust_workspace
            .crates_by_ident
            .iter()
            .filter_map(|(ident, info)| Some((ident.as_str(), info.lib_root.as_deref()?)))
    }

    fn enclosing_rust_crate(&self, source_rel: &str) -> Option<&RustCrateInfo> {
        self.rust_workspace
            .crates_by_dir
            .iter()
            .find(|info| is_posix_path_in_dir(source_rel, &info.crate_dir))
    }

    fn resolve_crate_subpath(
        &self,
        source_rel: &str,
        src_dir: &str,
        crate_info: Option<&RustCrateInfo>,
        sub_segs: &[&str],
        probe_root_files: bool,
    ) -> Option<String> {
        if !sub_segs.is_empty()
            && let Some(hit) = self.probe_rust_module_from_dir(src_dir, sub_segs)
            && hit != source_rel
        {
            return Some(hit);
        }
        let known_root = crate_info
            .and_then(|c| c.lib_root.as_deref().or(c.bin_root.as_deref()))
            .map(str::to_string);
        let target = if probe_root_files {
            known_root
                .or_else(|| self.lookup_known(&join_posix(src_dir, "lib.rs")))
                .or_else(|| self.lookup_known(&join_posix(src_dir, "main.rs")))
        } else {
            known_root
        };
        target.filter(|f| f != source_rel)
    }

    fn probe_rust_module_from_dir(&self, base_dir: &str, segs: &[&str]) -> Option<String> {
        for len in (1..=segs.len()).rev() {
            let sub = segs[..len].join("/");
            for cand in [
                join_posix(base_dir, &format!("{sub}.rs")),
                join_posix(base_dir, &format!("{sub}/mod.rs")),
            ] {
                if let Some(hit) = self.lookup_known(&cand) {
                    return Some(hit);
                }
            }
        }
        None
    }

    fn probe_rust_mod_target(&self, base_dir: &str, mod_path: &str) -> Option<String> {
        let normalized_mod = mod_path.trim().replace('\\', "/");
        let trimmed = normalized_mod.trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let primary = if trimmed.ends_with(".rs") {
            join_posix(base_dir, trimmed)
        } else {
            join_posix(base_dir, &format!("{trimmed}.rs"))
        };
        let fallback =
            (!trimmed.ends_with(".rs")).then(|| join_posix(base_dir, &format!("{trimmed}/mod.rs")));
        for raw_cand in std::iter::once(primary).chain(fallback) {
            let Some(cand) = normalize_rel_posix(&raw_cand) else {
                continue;
            };
            if let Some(hit) = self.lookup_known(&cand) {
                return Some(hit);
            }
        }
        None
    }

    fn resolve_rust_mod(&self, source_rel: &str, raw_spec: &str) -> ResolvedImport {
        let cleaned = clean_specifier(raw_spec);
        let mod_name = cleaned
            .strip_prefix("mod ")
            .unwrap_or(&cleaned)
            .trim()
            .trim_end_matches(';')
            .trim();
        if mod_name.is_empty() {
            return ResolvedImport::External(cleaned);
        }

        let mod_path = mod_name.replace("::", "/");
        let is_top_level_rs_path_attr = mod_path.ends_with(".rs")
            && (!mod_path.contains('/')
                || mod_path.starts_with("../")
                || mod_path.starts_with("./"));
        if is_top_level_rs_path_attr {
            if let Some(hit) = self.probe_rust_mod_target(parent_posix(source_rel), &mod_path) {
                return ResolvedImport::Local(vec![hit]);
            }
            if let Some(child_dir) = rust_child_module_dir(source_rel)
                && let Some(hit) = self.probe_rust_mod_target(&child_dir, &mod_path)
            {
                return ResolvedImport::Local(vec![hit]);
            }
        } else {
            if let Some(child_dir) = rust_child_module_dir(source_rel)
                && let Some(hit) = self.probe_rust_mod_target(&child_dir, &mod_path)
            {
                return ResolvedImport::Local(vec![hit]);
            }
            if let Some(hit) = self.probe_rust_mod_target(parent_posix(source_rel), &mod_path) {
                return ResolvedImport::Local(vec![hit]);
            }
        }
        ResolvedImport::External(mod_name.to_string())
    }

    fn resolve_rust_single_path(&self, source_rel: &str, path_str: &str) -> Option<String> {
        let raw_trimmed = path_str.trim();
        let has_leading_root_sep = raw_trimmed.starts_with("::");
        let trimmed = raw_trimmed.trim_start_matches("::").trim_end_matches(';');
        let no_alias = trimmed
            .split_once(" as ")
            .map_or(trimmed, |(l, _)| l.trim());
        let segs: Vec<&str> = no_alias
            .split("::")
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "*")
            .collect();
        if segs.is_empty() {
            return None;
        }

        let enclosing = self.enclosing_rust_crate(source_rel);
        let crate_src_dir = enclosing
            .map(|c| c.src_dir.as_str())
            .unwrap_or_else(|| infer_rust_src_dir(source_rel));

        match segs[0] {
            "crate" => {
                self.resolve_crate_subpath(source_rel, crate_src_dir, enclosing, &segs[1..], true)
            }
            "self" => {
                let base = rust_child_module_dir(source_rel)
                    .unwrap_or_else(|| parent_posix(source_rel).to_string());
                self.probe_rust_module_from_dir(&base, &segs[1..])
                    .filter(|f| f != source_rel)
            }
            "super" => {
                let super_count = segs.iter().take_while(|&&s| s == "super").count();
                let rest = &segs[super_count..];
                let (file_name, _) = rust_file_name_and_stem(source_rel);
                let pops = if file_name == "mod.rs" {
                    super_count
                } else {
                    super_count.saturating_sub(1)
                };

                let mut dir = parent_posix(source_rel).to_string();
                for _ in 0..pops {
                    if dir == crate_src_dir || dir.is_empty() {
                        break;
                    }
                    dir = parent_posix(&dir).to_string();
                }

                if !rest.is_empty()
                    && let Some(hit) = self.probe_rust_module_from_dir(&dir, rest)
                    && hit != source_rel
                {
                    return Some(hit);
                }
                [
                    format!("{dir}.rs"),
                    join_posix(&dir, "mod.rs"),
                    join_posix(&dir, "lib.rs"),
                    join_posix(&dir, "main.rs"),
                ]
                .into_iter()
                .filter(|c| !c.is_empty())
                .find_map(|c| self.lookup_known(&c).filter(|hit| hit != source_rel))
            }
            first => {
                if let Some(ws_crate) = self.rust_workspace.crates_by_ident.get(first) {
                    return self.resolve_crate_subpath(
                        source_rel,
                        &ws_crate.src_dir,
                        Some(ws_crate),
                        &segs[1..],
                        false,
                    );
                }

                // In Rust 2018+, bare `use child::Item;` can only resolve a direct child
                // submodule of the current file—never an arbitrary sibling `.rs` file.
                if !has_leading_root_sep
                    && !matches!(first, "std" | "core" | "alloc" | "proc_macro" | "test")
                    && let Some(child_dir) = rust_child_module_dir(source_rel)
                    && let Some(hit) = self.probe_rust_module_from_dir(&child_dir, &segs)
                    && hit != source_rel
                {
                    return Some(hit);
                }
                None
            }
        }
    }

    pub(super) fn resolve_rust(&self, source_rel: &str, imp: &ImportedModule) -> ResolvedImport {
        if imp.kind == "mod" {
            return self.resolve_rust_mod(source_rel, &imp.specifier);
        }

        let cleaned = clean_specifier(&imp.specifier);
        if imp.kind == "path" {
            let first_seg = cleaned
                .trim()
                .trim_start_matches("::")
                .split("::")
                .next()
                .map(str::trim)
                .unwrap_or("");
            // Skip PascalCase type/enum/trait prefixes unless matching a workspace crate ident.
            if first_seg.is_empty()
                || (!matches!(first_seg, "crate" | "self" | "super")
                    && !self.rust_workspace.crates_by_ident.contains_key(first_seg)
                    && first_seg
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase()))
            {
                return ResolvedImport::Local(Vec::new());
            }
            return ResolvedImport::Local(
                self.resolve_rust_single_path(source_rel, &cleaned)
                    .into_iter()
                    .collect(),
            );
        }

        let expanded = expand_rust_use_paths(&cleaned);
        let locals: BTreeSet<String> = expanded
            .iter()
            .filter_map(|p| self.resolve_rust_single_path(source_rel, p))
            .collect();
        if !locals.is_empty() {
            ResolvedImport::Local(locals.into_iter().collect())
        } else if !expanded.is_empty()
            && expanded.iter().all(|p| {
                matches!(
                    p.trim().trim_start_matches("::").split("::").next(),
                    Some("crate" | "self" | "super")
                )
            })
        {
            ResolvedImport::Local(Vec::new())
        } else {
            ResolvedImport::External(cleaned)
        }
    }
}

fn infer_rust_src_dir(source_rel: &str) -> &str {
    if let Some(idx) = source_rel.find("/src/") {
        &source_rel[..idx + 4]
    } else if source_rel.starts_with("src/") {
        "src"
    } else {
        parent_posix(source_rel)
    }
}

/// Expands simple grouped Rust `use` paths such as `crate::a::{self, b, c::d}` into flat paths.
fn expand_rust_use_paths(raw: &str) -> Vec<String> {
    let trimmed = raw.trim().trim_end_matches(';').trim();
    let (Some(open_idx), Some(close_idx)) = (trimmed.find('{'), trimmed.rfind('}')) else {
        return vec![trimmed.to_string()];
    };
    if close_idx <= open_idx {
        return vec![trimmed.to_string()];
    }

    let prefix = trimmed[..open_idx].trim().trim_end_matches("::");
    let inner = &trimmed[open_idx + 1..close_idx];
    let join_prefix = |sub: String| {
        if prefix.is_empty() {
            sub
        } else {
            format!("{prefix}::{sub}")
        }
    };

    let mut items = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (idx, ch) in inner.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(inner[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= inner.len() {
        items.push(inner[start..].trim());
    }

    let mut out = Vec::new();
    for item in items.into_iter().filter(|s| !s.is_empty()) {
        let item_clean = item.split_once(" as ").map_or(item, |(l, _)| l.trim());
        if item_clean == "self" {
            if !prefix.is_empty() {
                out.push(prefix.to_string());
            }
        } else if item_clean.contains('{') {
            out.extend(
                expand_rust_use_paths(item_clean)
                    .into_iter()
                    .map(&join_prefix),
            );
        } else {
            out.push(join_prefix(item_clean.to_string()));
        }
    }

    if out.is_empty() {
        vec![trimmed.to_string()]
    } else {
        out
    }
}

fn expand_workspace_member(root: &Path, member: &str) -> Vec<String> {
    let cleaned = member.trim().replace('\\', "/");
    let cleaned = cleaned.trim_matches('/');
    if cleaned.is_empty() {
        return Vec::new();
    }
    if let Some(prefix) = cleaned.strip_suffix("/*") {
        let dir_abs = if prefix.is_empty() {
            root.to_path_buf()
        } else {
            root.join(prefix)
        };
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir_abs) {
            for entry in entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            {
                let rel = join_posix(prefix, &entry.file_name().to_string_lossy());
                if root.join(&rel).join("Cargo.toml").is_file() {
                    out.push(rel);
                }
            }
        }
        out.sort();
        out
    } else {
        normalize_rel_posix(cleaned).into_iter().collect()
    }
}

pub(super) fn discover_rust_workspace(
    root: &Path,
    known_files: &HashSet<String>,
    manifests: &mut ManifestReader,
) -> RustWorkspaceInfo {
    let mut candidate_dirs: BTreeSet<String> = BTreeSet::new();
    let mut root_parsed_cache = None;

    // Collect `Cargo.toml` directories straight from `known_files` when manifests are indexed
    // (full repo catalogs include `Cargo.toml`), avoiding O(dirs) disk `is_file()` syscalls.
    let mut known_cargo_manifests = false;
    for rel in known_files {
        if rel == "Cargo.toml" {
            known_cargo_manifests = true;
            candidate_dirs.insert(String::new());
        } else if let Some(dir) = rel.strip_suffix("/Cargo.toml") {
            known_cargo_manifests = true;
            candidate_dirs.insert(dir.to_string());
        }
    }

    let root_manifest_path = root.join("Cargo.toml");
    if (known_cargo_manifests && candidate_dirs.contains(""))
        || (!known_cargo_manifests && root_manifest_path.is_file())
    {
        candidate_dirs.insert(String::new());
        if let Some(raw) = manifests.read(&root_manifest_path) {
            let parsed_root = parse_cargo_toml_str(&raw);
            if !known_cargo_manifests {
                for member in &parsed_root.workspace_members {
                    candidate_dirs.extend(expand_workspace_member(root, member));
                }
            }
            root_parsed_cache = Some(parsed_root);
        }
    }

    // Fallback for minimal test callers that only pass `.rs` paths into `known_files`.
    if !known_cargo_manifests {
        let mut checked_dirs: HashSet<String> = HashSet::new();
        for rel in known_files.iter().filter(|r| r.ends_with(".rs")) {
            let mut cur = parent_posix(rel).to_string();
            while checked_dirs.insert(cur.clone()) {
                if root.join(join_posix(&cur, "Cargo.toml")).is_file() {
                    candidate_dirs.insert(cur.clone());
                }
                if cur.is_empty() {
                    break;
                }
                cur = parent_posix(&cur).to_string();
            }
        }
    }

    let mut info = RustWorkspaceInfo::default();
    for crate_dir in candidate_dirs {
        let parsed = if crate_dir.is_empty()
            && let Some(cached) = root_parsed_cache.take()
        {
            cached
        } else {
            let Some(raw) = manifests.read(&root.join(join_posix(&crate_dir, "Cargo.toml"))) else {
                continue;
            };
            parse_cargo_toml_str(&raw)
        };
        let Some(crate_ident) = parsed
            .lib_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(parsed.package_name.as_deref().filter(|s| !s.is_empty()))
            .map(|name| name.replace('-', "_"))
        else {
            continue;
        };
        let default_src_dir = join_posix(&crate_dir, "src");

        let lib_cand = parsed
            .lib_path
            .as_deref()
            .and_then(|lp| normalize_rel_posix(&join_posix(&crate_dir, lp)))
            .unwrap_or_else(|| join_posix(&default_src_dir, "lib.rs"));
        let lib_root = known_files.contains(&lib_cand).then_some(lib_cand.clone());
        let src_dir = if lib_root.is_some() {
            parent_posix(&lib_cand).to_string()
        } else {
            default_src_dir.clone()
        };
        let bin_cand = join_posix(&src_dir, "main.rs");
        let bin_root = known_files.contains(&bin_cand).then_some(bin_cand);

        let crate_info = RustCrateInfo {
            crate_dir,
            default_src_dir,
            lib_cand,
            src_dir,
            lib_root,
            bin_root,
        };
        info.crates_by_ident.insert(crate_ident, crate_info.clone());
        info.crates_by_dir.push(crate_info);
    }

    info.crates_by_dir.sort_by(|a, b| {
        b.crate_dir
            .len()
            .cmp(&a.crate_dir.len())
            .then_with(|| a.crate_dir.cmp(&b.crate_dir))
    });
    info
}
