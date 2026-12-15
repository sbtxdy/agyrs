//! Filter the installed LSP list using cached names and bounded project-root probes.

use crate::manifest::{MAX_MANIFEST_SUBDIRS, PROJECT_CONTAINERS};
use crate::tree::{self, TopEntry, WorkspaceDirScan};
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::Instant;

const MAX_PROJECT_ENTRIES: usize = 64;

fn backend(name: &str) -> Option<&'static str> {
    match detect_file_lang(Path::new(name)) {
        Some(FileLang::Rust) => Some("rust"),
        Some(FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx) => Some("typescript"),
        Some(FileLang::Python) => Some("python"),
        Some(FileLang::Go) => Some("go"),
        Some(FileLang::C | FileLang::Cpp) => Some("cpp"),
        _ => match name.to_ascii_lowercase().as_str() {
            "cargo.toml" => Some("rust"),
            "package.json" | "tsconfig.json" | "jsconfig.json" | "deno.json" | "deno.jsonc" => {
                Some("typescript")
            }
            "pyproject.toml" | "requirements.txt" | "pipfile" | "setup.cfg" => Some("python"),
            "go.mod" | "go.work" => Some("go"),
            "cmakelists.txt" | "compile_commands.json" => Some("cpp"),
            _ => None,
        },
    }
}

pub(crate) fn needs_filter(installed: &str) -> bool {
    !matches!(
        installed,
        "disabled" | "detection incomplete" | "none detected"
    )
}

fn visible(scan: &WorkspaceDirScan, parent: &Path, entry: &TopEntry) -> bool {
    if entry.is_dir && (tree::is_ignored_subdir(&entry.name) || tree::is_collapse_dir(&entry.name))
    {
        return false;
    }
    !scan
        .root_ignore
        .as_ref()
        .is_some_and(|ignore| ignore.is_ignored(&parent.join(&entry.name), entry.is_dir))
}

fn plain_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_dir()
}

#[derive(Default)]
pub(crate) struct Languages {
    present: HashSet<&'static str>,
    complete: bool,
}

impl Languages {
    // Only run ignore matching for files that could add a language.
    fn observe_file(&mut self, scan: &WorkspaceDirScan, parent: &Path, entry: &TopEntry) {
        if let Some(language) = backend(&entry.name)
            && !self.present.contains(language)
            && visible(scan, parent, entry)
        {
            self.present.insert(language);
        }
    }

    pub(crate) fn from_scan(root: &Path, scan: &WorkspaceDirScan, deadline: Instant) -> Self {
        let mut languages = Self {
            present: HashSet::new(),
            complete: scan.is_ready() && !scan.entry_errors,
        };
        for name in &scan.top_files {
            if Instant::now() >= deadline {
                languages.complete = false;
                return languages;
            }
            languages.present.extend(backend(name));
        }
        // Spend only unused directory slots, keeping a deterministic subset even
        // when the file system enumerates a large monorepo in a different order.
        let slots = tree::MAX_TOP_ENTRIES
            .saturating_sub(scan.subdir_entries.len() + scan.unreadable_subdirs.len())
            .min(MAX_MANIFEST_SUBDIRS);
        let mut projects = BTreeSet::new();
        for dir in &scan.top_dirs {
            if Instant::now() >= deadline {
                languages.complete = false;
                return languages;
            }
            if tree::should_skip_top_entry(dir, true) || tree::is_collapse_dir(dir) {
                continue;
            }
            let Some(entries) = scan.subdir_entries.get(dir) else {
                languages.complete = false;
                continue;
            };
            let container = PROJECT_CONTAINERS
                .iter()
                .any(|name| name.eq_ignore_ascii_case(dir));
            for entry in entries {
                if Instant::now() >= deadline {
                    languages.complete = false;
                    return languages;
                }
                if !entry.is_dir {
                    languages.observe_file(scan, Path::new(dir), entry);
                    continue;
                }
                if !visible(scan, Path::new(dir), entry) {
                    continue;
                }
                if container {
                    projects.insert((dir.as_str(), entry.name.as_str()));
                    if projects.len() > slots {
                        projects.pop_last();
                        languages.complete = false;
                    }
                } else {
                    languages.complete = false;
                }
            }
        }
        for (container, project) in projects {
            if Instant::now() >= deadline {
                languages.complete = false;
                break;
            }
            let relative = Path::new(container).join(project);
            let path = root.join(&relative);
            if !plain_directory(&root.join(container)) || !plain_directory(&path) {
                languages.complete = false;
                continue;
            }
            let Some(mut child) = tree::read_subdir_once(&path, deadline, None) else {
                languages.complete = false;
                continue;
            };
            // Keep a deterministic lexicographic prefix when a project directory exceeds the cap.
            child.entries.sort_by(|a, b| a.name.cmp(&b.name));
            if child.entries.len() > MAX_PROJECT_ENTRIES {
                child.entries.truncate(MAX_PROJECT_ENTRIES);
                child.incomplete = true;
            }
            languages.complete &= !child.incomplete;
            for entry in &child.entries {
                if Instant::now() >= deadline {
                    languages.complete = false;
                    return languages;
                }
                if !entry.is_dir {
                    languages.observe_file(scan, &relative, entry);
                } else if visible(scan, &relative, entry) {
                    languages.complete = false;
                }
            }
        }
        languages.complete &= Instant::now() < deadline;
        languages
    }

    pub(crate) fn filter(&self, installed: &str) -> String {
        if !needs_filter(installed) {
            return installed.to_owned();
        }
        let matching: Vec<_> = installed
            .split(',')
            .map(str::trim)
            .filter(|name| self.present.contains(*name))
            .collect();
        match (matching.is_empty(), self.complete) {
            (true, true) => "none matched in workspace".into(),
            (true, false) => "detection incomplete".into(),
            (false, true) => matching.join(", "),
            (false, false) => format!("{} (detection incomplete)", matching.join(", ")),
        }
    }
}
