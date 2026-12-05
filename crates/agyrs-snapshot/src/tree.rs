//! 2-level workspace directory tree scanner with timeout circuit-breaker.

use crate::sanitize::sanitize_snapshot_text;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::ignore_rules::{ANTIGRAVITY_IGNORE_FILENAME, AntigravityIgnore};
use agyrs_core::paths::DEFAULT_IGNORE_DIRS;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

const MAX_TOP_ENTRIES: usize = 32;
const MAX_SUB_ENTRIES: usize = 10;
const MAX_ENTRY_NAME_CHARS: usize = 28;

pub(crate) const SNAPSHOT_COLLAPSE_DIRS: &[&str] = &[
    "tmp",
    "temp",
    "output",
    "outputs",
    "artifacts",
    "ssl",
    "playwright-report",
    "test-results",
    "coverage",
    "logs",
];

const SNAPSHOT_PRIORITY_SUBDIRS: &[&str] = &[
    "src", "app", "lib", "packages", "server", "web", "client", "api", "tests", "test", "scripts",
];

const SNAPSHOT_SKIP_FILES: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini"];

pub(crate) struct TopEntry {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
}

pub(crate) struct WorkspaceDirScan {
    pub(crate) read_ok: bool,
    pub(crate) timed_out_root: bool,
    pub(crate) agy_ignore: Option<AntigravityIgnore>,
    pub(crate) top_files: Vec<String>,
    pub(crate) top_dirs: Vec<String>,
    pub(crate) top_rule_file_sizes: HashMap<String, u64>,
    pub(crate) subdir_files: HashMap<String, HashSet<String>>,
    pub(crate) subdir_entries: HashMap<String, Vec<TopEntry>>,
    pub(crate) unreadable_subdirs: HashSet<String>,
}

struct ScannedTreeEntry {
    name: String,
    is_dir: bool,
    collapsed_count: Option<usize>,
    children: Vec<String>,
    more: usize,
    timed_out: bool,
}

fn is_default_ignore_dir(name: &str) -> bool {
    DEFAULT_IGNORE_DIRS
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name))
}

fn is_collapse_dir(name: &str) -> bool {
    SNAPSHOT_COLLAPSE_DIRS
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name))
}

fn is_skipped_metadata_file(name: &str) -> bool {
    SNAPSHOT_SKIP_FILES
        .iter()
        .any(|f| f.eq_ignore_ascii_case(name))
}

pub(crate) fn should_skip_top_entry(name: &str, is_dir: bool) -> bool {
    is_skipped_metadata_file(name)
        || (is_dir && (name.starts_with('.') || is_default_ignore_dir(name)))
}

fn is_ignored_subdir(name: &str) -> bool {
    if name.starts_with('.') || is_default_ignore_dir(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower == "playwright-report"
        || lower == "test-results"
        || lower.starts_with("dist-")
        || lower.starts_with("build-")
}

fn short_entry_name(name: &str) -> String {
    let clean = sanitize_snapshot_text(name, None);
    if clean.chars().count() > MAX_ENTRY_NAME_CHARS {
        format!("{}...", slice_safe_chars(&clean, MAX_ENTRY_NAME_CHARS - 3))
    } else {
        clean
    }
}

fn cmp_names_lex(a: &str, b: &str) -> Ordering {
    a.to_ascii_lowercase()
        .cmp(&b.to_ascii_lowercase())
        .then_with(|| a.cmp(b))
}

fn build_child_tree_entry(
    dir_name: &str,
    raw_entries: Option<&[TopEntry]>,
    agy_ignore: Option<&AntigravityIgnore>,
    max_sub_entries: usize,
    timed_out: bool,
) -> ScannedTreeEntry {
    let display_dir_name = format!("{}/", sanitize_snapshot_text(dir_name, None));
    if timed_out {
        return ScannedTreeEntry {
            name: display_dir_name,
            is_dir: true,
            collapsed_count: None,
            children: Vec::new(),
            more: 0,
            timed_out: true,
        };
    }

    let Some(entries) = raw_entries else {
        return ScannedTreeEntry {
            name: display_dir_name,
            is_dir: true,
            collapsed_count: None,
            children: Vec::new(),
            more: 0,
            timed_out: false,
        };
    };

    let mut valid: Vec<&TopEntry> = entries
        .iter()
        .filter(|e| {
            if is_skipped_metadata_file(&e.name) || (e.is_dir && is_ignored_subdir(&e.name)) {
                return false;
            }
            if let Some(ig) = agy_ignore {
                let rel = format!("{dir_name}/{}", e.name);
                if ig.is_ignored(Path::new(&rel), e.is_dir) {
                    return false;
                }
            }
            true
        })
        .collect();

    valid.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                if a.is_dir && b.is_dir {
                    let a_prio = SNAPSHOT_PRIORITY_SUBDIRS.contains(&a.name.as_str());
                    let b_prio = SNAPSHOT_PRIORITY_SUBDIRS.contains(&b.name.as_str());
                    b_prio.cmp(&a_prio)
                } else {
                    Ordering::Equal
                }
            })
            .then_with(|| cmp_names_lex(&a.name, &b.name))
    });

    if is_collapse_dir(dir_name) {
        return ScannedTreeEntry {
            name: display_dir_name,
            is_dir: true,
            collapsed_count: Some(valid.len()),
            children: Vec::new(),
            more: 0,
            timed_out: false,
        };
    }

    let children: Vec<String> = valid
        .iter()
        .take(max_sub_entries)
        .filter_map(|child| {
            let base = short_entry_name(&child.name);
            if base.is_empty() {
                return None;
            }
            if child.is_dir {
                Some(format!("{base}/"))
            } else {
                Some(base)
            }
        })
        .collect();

    ScannedTreeEntry {
        name: display_dir_name,
        is_dir: true,
        collapsed_count: None,
        children,
        more: valid.len().saturating_sub(max_sub_entries),
        timed_out: false,
    }
}

pub(crate) fn scan_workspace_entries(workspace_dir: &Path, deadline: Instant) -> WorkspaceDirScan {
    if Instant::now() >= deadline {
        return WorkspaceDirScan {
            read_ok: false,
            timed_out_root: true,
            agy_ignore: None,
            top_files: Vec::new(),
            top_dirs: Vec::new(),
            top_rule_file_sizes: HashMap::new(),
            subdir_files: HashMap::new(),
            subdir_entries: HashMap::new(),
            unreadable_subdirs: HashSet::new(),
        };
    }

    let Ok(read_dir) = std::fs::read_dir(workspace_dir) else {
        return WorkspaceDirScan {
            read_ok: false,
            timed_out_root: false,
            agy_ignore: None,
            top_files: Vec::new(),
            top_dirs: Vec::new(),
            top_rule_file_sizes: HashMap::new(),
            subdir_files: HashMap::new(),
            subdir_entries: HashMap::new(),
            unreadable_subdirs: HashSet::new(),
        };
    };

    let mut top_files = Vec::new();
    let mut top_dirs = Vec::new();
    let mut top_rule_file_sizes = HashMap::new();
    let mut has_agy_ignore_file = false;
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        if !is_dir && !is_file {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_file {
            if name == ANTIGRAVITY_IGNORE_FILENAME {
                has_agy_ignore_file = true;
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "agents.md" | "gemini.md"
            ) && let Ok(meta) = entry.metadata()
            {
                top_rule_file_sizes.insert(name.clone(), meta.len());
            }
            top_files.push(name);
        } else {
            top_dirs.push(name);
        }
    }

    let agy_ignore = if has_agy_ignore_file {
        let loaded = AntigravityIgnore::from_root(workspace_dir);
        loaded.has_rules().then_some(loaded)
    } else {
        None
    };

    if let Some(ref ig) = agy_ignore {
        top_files.retain(|name| !ig.is_ignored(Path::new(name), false));
        top_dirs.retain(|name| !ig.is_ignored(Path::new(name), true));
    }

    WorkspaceDirScan {
        read_ok: true,
        timed_out_root: false,
        agy_ignore,
        top_files,
        top_dirs,
        top_rule_file_sizes,
        subdir_files: HashMap::new(),
        subdir_entries: HashMap::new(),
        unreadable_subdirs: HashSet::new(),
    }
}

pub(crate) fn collect_tree_subdir_names(scan: &WorkspaceDirScan) -> Vec<String> {
    if !scan.read_ok || scan.timed_out_root {
        return Vec::new();
    }
    let mut filtered_top: Vec<TopEntry> = Vec::new();
    for name in &scan.top_dirs {
        if !should_skip_top_entry(name, true) {
            filtered_top.push(TopEntry {
                name: name.clone(),
                is_dir: true,
            });
        }
    }
    for name in &scan.top_files {
        if !should_skip_top_entry(name, false) {
            filtered_top.push(TopEntry {
                name: name.clone(),
                is_dir: false,
            });
        }
    }
    filtered_top.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                let a_col = a.is_dir && is_collapse_dir(&a.name);
                let b_col = b.is_dir && is_collapse_dir(&b.name);
                a_col.cmp(&b_col)
            })
            .then_with(|| cmp_names_lex(&a.name, &b.name))
    });
    filtered_top
        .into_iter()
        .take(MAX_TOP_ENTRIES)
        .filter(|e| e.is_dir)
        .map(|e| e.name)
        .collect()
}

pub(crate) fn prefetch_subdirs_parallel(
    workspace_dir: &Path,
    scan: &mut WorkspaceDirScan,
    subdirs: Vec<String>,
    deadline: Instant,
) {
    if Instant::now() >= deadline {
        return;
    }
    let mut seen = HashSet::new();
    let unique: Vec<String> = subdirs
        .into_iter()
        .filter(|name| {
            !scan.subdir_entries.contains_key(name)
                && !scan.unreadable_subdirs.contains(name)
                && seen.insert(name.clone())
        })
        .collect();
    if unique.is_empty() {
        return;
    }
    if unique.len() <= 2 {
        for name in unique {
            if Instant::now() >= deadline {
                break;
            }
            match read_subdir_once(workspace_dir, &name) {
                Some((entries, files)) => {
                    scan.subdir_entries.insert(name.clone(), entries);
                    scan.subdir_files.insert(name, files);
                }
                None => {
                    scan.unreadable_subdirs.insert(name);
                }
            }
        }
        return;
    }

    type SubdirEntries = (Vec<TopEntry>, HashSet<String>);

    let workers = unique.len().min(4);
    let next_idx = AtomicUsize::new(0);
    let results: Vec<(String, Option<SubdirEntries>)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next_ref = &next_idx;
            let unique_ref = &unique;
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    if Instant::now() >= deadline {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, AtomicOrdering::Relaxed);
                    let Some(name) = unique_ref.get(idx) else {
                        break;
                    };
                    local.push((name.clone(), read_subdir_once(workspace_dir, name)));
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(unique.len());
        for handle in handles {
            if let Ok(local) = handle.join() {
                merged.extend(local);
            }
        }
        merged
    });

    for (name, outcome) in results {
        match outcome {
            Some((entries, files)) => {
                scan.subdir_entries.insert(name.clone(), entries);
                scan.subdir_files.insert(name, files);
            }
            None => {
                scan.unreadable_subdirs.insert(name);
            }
        }
    }
}

pub(crate) fn read_subdir_once(
    workspace_dir: &Path,
    dir_name: &str,
) -> Option<(Vec<TopEntry>, HashSet<String>)> {
    let read_dir = std::fs::read_dir(workspace_dir.join(dir_name)).ok()?;
    let mut entries = Vec::new();
    let mut files = HashSet::new();
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        if !is_dir && !is_file {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_file {
            files.insert(name.clone());
        }
        entries.push(TopEntry { name, is_dir });
    }
    Some((entries, files))
}

pub(crate) fn format_two_level_tree_from_scan(
    workspace_dir: &Path,
    scan: &WorkspaceDirScan,
    deadline: Instant,
) -> Option<String> {
    if scan.timed_out_root {
        return Some("Layout (2 levels):\n  ... (scan timed out)".to_string());
    }
    if !scan.read_ok {
        return None;
    }

    let mut filtered_top: Vec<TopEntry> = Vec::new();
    for name in &scan.top_dirs {
        if !should_skip_top_entry(name, true) {
            filtered_top.push(TopEntry {
                name: name.clone(),
                is_dir: true,
            });
        }
    }
    for name in &scan.top_files {
        if !should_skip_top_entry(name, false) {
            filtered_top.push(TopEntry {
                name: name.clone(),
                is_dir: false,
            });
        }
    }

    if filtered_top.is_empty() {
        return None;
    }

    filtered_top.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                let a_col = a.is_dir && is_collapse_dir(&a.name);
                let b_col = b.is_dir && is_collapse_dir(&b.name);
                a_col.cmp(&b_col)
            })
            .then_with(|| cmp_names_lex(&a.name, &b.name))
    });

    let total_top = filtered_top.len();
    let shown_top = &filtered_top[..total_top.min(MAX_TOP_ENTRIES)];
    let expanded_dir_count = shown_top
        .iter()
        .filter(|e| e.is_dir && !is_collapse_dir(&e.name))
        .count();
    let max_sub_entries = if expanded_dir_count > 16 {
        4
    } else if expanded_dir_count > 8 {
        6
    } else {
        MAX_SUB_ENTRIES
    };
    let agy_ignore = scan.agy_ignore.as_ref();

    let mut lines = Vec::new();
    let mut timed_out_dirs = 0usize;

    for entry in shown_top {
        let item = if entry.is_dir {
            if let Some(cached) = scan.subdir_entries.get(&entry.name) {
                build_child_tree_entry(
                    &entry.name,
                    Some(cached.as_slice()),
                    agy_ignore,
                    max_sub_entries,
                    false,
                )
            } else if scan.unreadable_subdirs.contains(&entry.name) {
                build_child_tree_entry(&entry.name, None, agy_ignore, max_sub_entries, false)
            } else if Instant::now() >= deadline {
                build_child_tree_entry(&entry.name, None, agy_ignore, max_sub_entries, true)
            } else {
                let fresh = read_subdir_once(workspace_dir, &entry.name).map(|(e, _)| e);
                build_child_tree_entry(
                    &entry.name,
                    fresh.as_deref(),
                    agy_ignore,
                    max_sub_entries,
                    false,
                )
            }
        } else {
            ScannedTreeEntry {
                name: short_entry_name(&entry.name),
                is_dir: false,
                collapsed_count: None,
                children: Vec::new(),
                more: 0,
                timed_out: false,
            }
        };

        if item.timed_out {
            timed_out_dirs += 1;
        }
        if item.name.is_empty() || item.name == "/" {
            continue;
        }

        if !item.is_dir {
            lines.push(format!("  {}", item.name));
        } else if let Some(count) = item.collapsed_count {
            lines.push(format!("  {} ({count} entries)", item.name));
        } else if item.children.is_empty() {
            lines.push(format!("  {}", item.name));
        } else if item.more > 0 {
            lines.push(format!(
                "  {} ({}, +{})",
                item.name,
                item.children.join(", "),
                item.more
            ));
        } else {
            lines.push(format!("  {} ({})", item.name, item.children.join(", ")));
        }
    }

    if total_top > MAX_TOP_ENTRIES {
        lines.push(format!(
            "  ... (+{} more top-level entries)",
            total_top - MAX_TOP_ENTRIES
        ));
    }
    if timed_out_dirs > 0 {
        let plural = if timed_out_dirs == 1 { "" } else { "s" };
        lines.push(format!(
            "  ... ({timed_out_dirs} dir{plural} skipped; scan timed out)"
        ));
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!("Layout (2 levels):\n{}", lines.join("\n")))
    }
}
