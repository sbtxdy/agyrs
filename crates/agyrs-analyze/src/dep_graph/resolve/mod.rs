//! Multi-language static local module path resolver for `dep_graph`.

mod c_cpp;
mod go;
pub(crate) mod js_ts;
mod js_workspace;
mod python;
mod rust;

use agyrs_core::ImportedModule;
use agyrs_core::encoding::{
    BoundedTextRead, RequestedEncoding, TextEncodingError, read_text_file_bounded,
};
use agyrs_core::lang::{DepLangFamily, FileLang, detect_file_lang};
use agyrs_core::paths::{join_posix, normalize_rel_posix, parent_posix};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, read_stamped_text_checked};
use go::{GoModuleEntry, index_go_files, load_go_modules};
use js_ts::{TsConfigPaths, load_tsconfig_paths};
use js_workspace::{JsWorkspacePackage, discover_js_workspaces};
use python::discover_python_roots;
use rust::{RustWorkspaceInfo, discover_rust_workspace};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[cfg(test)]
pub(crate) use js_ts::strip_jsonc;

const MAX_CONFIG_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedImport {
    Local(Vec<String>),
    External(String),
}

/// On Windows an exclusive lock can deny a content read while the attributes
/// used for freshness checks are still readable and unchanged across unlock.
#[derive(Default)]
struct ManifestReader {
    io_error: bool,
}

impl ManifestReader {
    fn read(&mut self, path: &Path) -> Option<String> {
        match read_text_file_bounded(path, MAX_CONFIG_BYTES, RequestedEncoding::Auto, false) {
            Ok(BoundedTextRead::Ok(text)) => Some(text.raw_content),
            // Root probes also include optional files such as pnpm-workspace.yaml.
            Err(TextEncodingError::Io { source, .. })
                if source.kind() != std::io::ErrorKind::NotFound =>
            {
                self.io_error = true;
                None
            }
            _ => None,
        }
    }

    pub(super) fn read_stamped(
        &mut self,
        path: &Path,
    ) -> Option<(String, FileFingerprint, FileChangeStamp)> {
        match read_stamped_text_checked(path, MAX_CONFIG_BYTES) {
            Ok(opt) => opt,
            Err(TextEncodingError::Io { source, .. })
                if source.kind() != std::io::ErrorKind::NotFound =>
            {
                self.io_error = true;
                None
            }
            Err(_) => None,
        }
    }
}

pub(crate) struct ImportResolver {
    pub(super) manifest_io_error: bool,
    known_files: HashSet<String>,
    known_files_lower: HashMap<String, String>,
    dir_go_files: HashMap<String, Vec<String>>,
    ts_config: Option<TsConfigPaths>,
    js_workspaces: HashMap<String, JsWorkspacePackage>,
    rust_workspace: RustWorkspaceInfo,
    go_modules: Vec<GoModuleEntry>,
    python_roots: Vec<String>,
}

impl ImportResolver {
    pub(crate) fn build(root: &Path, known_files: HashSet<String>) -> Self {
        let known_files_lower = build_known_files_lower(&known_files);
        let dir_go_files = index_go_files(&known_files);
        let mut manifests = ManifestReader::default();
        let ts_config = load_tsconfig_paths(root, &known_files, &mut manifests);
        let js_workspaces = discover_js_workspaces(root, &mut manifests);
        let rust_workspace = discover_rust_workspace(root, &known_files, &mut manifests);
        let go_modules = load_go_modules(root, &known_files, &mut manifests);
        let python_roots = discover_python_roots(&known_files);

        Self {
            known_files,
            known_files_lower,
            dir_go_files,
            manifest_io_error: manifests.io_error,
            ts_config,
            js_workspaces,
            rust_workspace,
            go_modules,
            python_roots,
        }
    }

    /// Reuses parsed manifest metadata (`tsconfig.json`, `package.json`, `Cargo.toml`, `go.mod`)
    /// and refreshes Python subpackage roots from `known_files` when only file membership changed,
    /// avoiding all manifest disk IO.
    pub(crate) fn with_updated_known_files(&self, known_files: HashSet<String>) -> Self {
        let known_files_lower = build_known_files_lower(&known_files);
        let dir_go_files = index_go_files(&known_files);
        let rust_workspace = self.rust_workspace.with_updated_known_files(&known_files);
        let python_roots = discover_python_roots(&known_files);
        Self {
            known_files,
            known_files_lower,
            dir_go_files,
            manifest_io_error: self.manifest_io_error,
            ts_config: self.ts_config.clone(),
            js_workspaces: self.js_workspaces.clone(),
            rust_workspace,
            go_modules: self.go_modules.clone(),
            python_roots,
        }
    }

    pub(crate) fn contains_known_file(&self, rel: &str) -> bool {
        self.known_files.contains(rel)
    }

    pub(crate) fn known_files(&self) -> &HashSet<String> {
        &self.known_files
    }

    pub(crate) fn extra_config_files_stale(&self) -> bool {
        self.manifest_io_error || self.ts_config.as_ref().is_some_and(TsConfigPaths::is_stale)
    }

    fn lookup_known(&self, candidate: &str) -> Option<String> {
        let cleaned = candidate.trim_start_matches('/');
        if self.known_files.contains(cleaned) {
            return Some(cleaned.to_string());
        }
        self.known_files_lower
            .get(&cleaned.to_ascii_lowercase())
            .cloned()
    }

    pub(crate) fn resolve(&self, source_rel: &str, imp: &ImportedModule) -> ResolvedImport {
        match detect_file_lang(Path::new(source_rel)).and_then(FileLang::dep_family) {
            Some(DepLangFamily::JsTs) => self.resolve_js_ts(source_rel, &imp.specifier),
            Some(DepLangFamily::Rust) => self.resolve_rust(source_rel, imp),
            Some(DepLangFamily::Python) => self.resolve_python(source_rel, &imp.specifier),
            Some(DepLangFamily::Go) => self.resolve_go(source_rel, &imp.specifier),
            Some(DepLangFamily::CCpp) => self.resolve_c_cpp(source_rel, imp),
            Some(DepLangFamily::PowerShell) => {
                let candidate = join_posix(parent_posix(source_rel), &imp.specifier);
                normalize_rel_posix(&candidate)
                    .and_then(|path| self.lookup_known(&path))
                    .map(|path| ResolvedImport::Local(vec![path]))
                    .unwrap_or_else(|| ResolvedImport::External(imp.specifier.clone()))
            }
            None => ResolvedImport::External(clean_specifier(&imp.specifier)),
        }
    }
}

fn build_known_files_lower(known_files: &HashSet<String>) -> HashMap<String, String> {
    let mut out = HashMap::with_capacity(known_files.len());
    for rel in known_files {
        out.entry(rel.to_ascii_lowercase())
            .or_insert_with(|| rel.clone());
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WildcardPattern {
    pub prefix: String,
    pub suffix: String,
    pub has_wildcard: bool,
}

impl WildcardPattern {
    pub(super) fn from_pattern(pattern: &str) -> Self {
        if let Some((prefix, suffix)) = pattern.split_once('*') {
            Self {
                prefix: prefix.to_string(),
                suffix: suffix.to_string(),
                has_wildcard: true,
            }
        } else {
            Self {
                prefix: pattern.to_string(),
                suffix: String::new(),
                has_wildcard: false,
            }
        }
    }

    pub(super) fn capture<'a>(&self, text: &'a str) -> Option<&'a str> {
        if self.has_wildcard {
            if text.starts_with(&self.prefix)
                && text.ends_with(&self.suffix)
                && text.len() >= self.prefix.len() + self.suffix.len()
            {
                Some(&text[self.prefix.len()..text.len() - self.suffix.len()])
            } else {
                None
            }
        } else if text == self.prefix {
            Some("")
        } else {
            None
        }
    }

    pub(super) fn expand(&self, template: &str, captured: &str) -> String {
        if self.has_wildcard {
            template.replacen('*', captured, 1)
        } else {
            template.to_string()
        }
    }

    pub(super) fn prefix_specificity_key(&self) -> (bool, std::cmp::Reverse<usize>, &str) {
        (
            self.has_wildcard,
            std::cmp::Reverse(self.prefix.len()),
            self.prefix.as_str(),
        )
    }
}

fn clean_specifier(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}
