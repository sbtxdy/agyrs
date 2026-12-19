//! 2-level workspace directory tree scanner with timeout circuit-breaker.

use crate::sanitize::sanitize_snapshot_text;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::ignore_rules::{RootIgnore, STANDARD_IGNORE_FILENAMES};
use agyrs_core::paths::DEFAULT_IGNORE_DIRS;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

pub(crate) const MAX_TOP_ENTRIES: usize = 32;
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

#[derive(Default)]
enum RootScanStatus {
    Ready,
    #[default]
    Unreadable,
    TimedOut,
}

#[derive(Default)]
pub(crate) struct WorkspaceDirScan {
    status: RootScanStatus,
    pub(crate) root_ignore: RootIgnore,
    pub(crate) top_files: Vec<String>,
    pub(crate) top_dirs: Vec<String>,
    pub(crate) top_rule_file_sizes: HashMap<String, u64>,
    pub(crate) subdirs: HashMap<String, SubdirScan>,
    pub(crate) unreadable_subdirs: HashSet<String>,
    pub(crate) timed_out_subdirs: HashSet<String>,
    pub(crate) entry_errors: bool,
}

pub(crate) enum SubdirRead {
    Ready(Box<SubdirScan>),
    TimedOut,
    Unreadable,
}

#[derive(Default)]
pub(crate) struct SubdirScan {
    pub(crate) entries: Vec<TopEntry>,
    pub(crate) files: HashSet<String>,
    pub(crate) ignore: RootIgnore,
    pub(crate) incomplete: bool,
}

impl WorkspaceDirScan {
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.status, RootScanStatus::Ready)
    }

    pub(crate) fn has_subdir_result(&self, name: &str) -> bool {
        self.subdirs.contains_key(name)
            || self.unreadable_subdirs.contains(name)
            || self.timed_out_subdirs.contains(name)
    }

    pub(crate) fn record_subdir(&mut self, name: String, result: SubdirRead) {
        match result {
            SubdirRead::Ready(subdir) => {
                self.entry_errors |= subdir.incomplete;
                self.subdirs.insert(name, *subdir);
            }
            SubdirRead::TimedOut => {
                self.entry_errors = true;
                self.timed_out_subdirs.insert(name);
            }
            SubdirRead::Unreadable => {
                self.unreadable_subdirs.insert(name);
            }
        }
    }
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

pub(crate) fn is_collapse_dir(name: &str) -> bool {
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

pub(crate) fn is_ignored_subdir(name: &str) -> bool {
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
        .filter(|e| !is_skipped_metadata_file(&e.name) && !(e.is_dir && is_ignored_subdir(&e.name)))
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
            status: RootScanStatus::TimedOut,
            ..Default::default()
        };
    }

    let Ok(read_dir) = std::fs::read_dir(workspace_dir) else {
        return WorkspaceDirScan::default();
    };

    let mut top_files = Vec::new();
    let mut top_dirs = Vec::new();
    let mut top_rule_file_sizes = HashMap::new();
    let mut entry_errors = false;
    for entry in read_dir {
        if Instant::now() >= deadline {
            return WorkspaceDirScan {
                status: RootScanStatus::TimedOut,
                ..Default::default()
            };
        }
        let Ok(entry) = entry else {
            entry_errors = true;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            entry_errors = true;
            continue;
        };
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        if !is_dir && !is_file {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_file {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "agents.md" | "agents.override.md" | "gemini.md"
            ) && let Ok(meta) = entry.metadata()
            {
                top_rule_file_sizes.insert(name.clone(), meta.len());
            }
            top_files.push(name);
        } else {
            top_dirs.push(name);
        }
    }

    let root_ignore = RootIgnore::from_workspace_files(workspace_dir, &top_files);
    if root_ignore.has_rules() {
        top_files.retain(|name| !root_ignore.is_ignored(Path::new(name), false));
        top_dirs.retain(|name| !root_ignore.is_ignored(Path::new(name), true));
    }

    WorkspaceDirScan {
        status: RootScanStatus::Ready,
        root_ignore,
        top_files,
        top_dirs,
        top_rule_file_sizes,
        entry_errors,
        ..Default::default()
    }
}

pub(crate) fn sorted_top_entries(scan: &WorkspaceDirScan) -> Vec<TopEntry> {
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
}

pub(crate) fn tree_subdir_names(entries: &[TopEntry]) -> impl Iterator<Item = String> {
    entries
        .iter()
        .take(MAX_TOP_ENTRIES)
        .filter(|e| e.is_dir)
        .map(|e| e.name.clone())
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
        .filter(|name| !scan.has_subdir_result(name) && seen.insert(name.clone()))
        .collect();
    if unique.is_empty() {
        return;
    }
    if unique.len() <= 2 {
        for name in unique {
            if Instant::now() >= deadline {
                break;
            }
            let result =
                read_subdir_once(&workspace_dir.join(&name), deadline, &[&scan.root_ignore]);
            scan.record_subdir(name, result);
        }
        return;
    }

    let root_ignore = &scan.root_ignore;
    let workers = unique.len().min(4);
    let next_idx = AtomicUsize::new(0);
    let results: Vec<(String, SubdirRead)> = std::thread::scope(|s| {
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
                    let result =
                        read_subdir_once(&workspace_dir.join(name), deadline, &[root_ignore]);
                    local.push((name.clone(), result));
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

    for (name, result) in results {
        scan.record_subdir(name, result);
    }
}

pub(crate) fn read_subdir_once(
    path: &Path,
    deadline: Instant,
    ancestors: &[&RootIgnore],
) -> SubdirRead {
    if Instant::now() >= deadline {
        return SubdirRead::TimedOut;
    }
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return SubdirRead::Unreadable;
    };
    let mut scan = SubdirScan::default();
    let mut ignore_files = Vec::new();
    for entry in read_dir {
        if Instant::now() >= deadline {
            return SubdirRead::TimedOut;
        }
        let Ok(entry) = entry else {
            scan.incomplete = true;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            scan.incomplete = true;
            continue;
        };
        let is_dir = ft.is_dir();
        if !is_dir && !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_dir && STANDARD_IGNORE_FILENAMES.contains(&name.as_str()) {
            ignore_files.push(name.clone());
        }
        scan.entries.push(TopEntry { name, is_dir });
    }
    // A rule file can appear last in read_dir. Filter once before sharing
    // the entries with layout, manifest detection and nested language probes.
    scan.ignore = RootIgnore::from_workspace_files(path, &ignore_files);
    if scan.ignore.has_rules() || ancestors.iter().any(|rules| rules.has_rules()) {
        scan.entries.retain(|entry| {
            !scan
                .ignore
                .is_ignored_entry(&path.join(&entry.name), entry.is_dir, ancestors)
        });
    }
    scan.files.extend(
        scan.entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.name.clone()),
    );
    SubdirRead::Ready(Box::new(scan))
}

pub(crate) fn format_two_level_tree_from_scan(
    workspace_dir: &Path,
    scan: &WorkspaceDirScan,
    filtered_top: &[TopEntry],
    deadline: Instant,
) -> Option<String> {
    match scan.status {
        RootScanStatus::TimedOut => {
            return Some("Layout (2 levels):\n  ... (scan timed out)".to_string());
        }
        RootScanStatus::Unreadable => return None,
        RootScanStatus::Ready => {}
    }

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
    let mut lines = Vec::new();
    let mut timed_out_dirs = 0usize;

    for entry in shown_top {
        let item = if entry.is_dir {
            if let Some(cached) = scan.subdirs.get(&entry.name) {
                build_child_tree_entry(&entry.name, Some(&cached.entries), max_sub_entries, false)
            } else if scan.timed_out_subdirs.contains(&entry.name) {
                build_child_tree_entry(&entry.name, None, max_sub_entries, true)
            } else if scan.unreadable_subdirs.contains(&entry.name) {
                build_child_tree_entry(&entry.name, None, max_sub_entries, false)
            } else if Instant::now() >= deadline {
                build_child_tree_entry(&entry.name, None, max_sub_entries, true)
            } else {
                match read_subdir_once(
                    &workspace_dir.join(&entry.name),
                    deadline,
                    &[&scan.root_ignore],
                ) {
                    SubdirRead::Ready(subdir) => build_child_tree_entry(
                        &entry.name,
                        Some(&subdir.entries),
                        max_sub_entries,
                        false,
                    ),
                    SubdirRead::TimedOut => {
                        build_child_tree_entry(&entry.name, None, max_sub_entries, true)
                    }
                    SubdirRead::Unreadable => {
                        build_child_tree_entry(&entry.name, None, max_sub_entries, false)
                    }
                }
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

#[test]
fn unreadable_root_omits_layout_but_expired_scan_reports_timeout() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let unreadable = scan_workspace_entries(&file, deadline);
    assert!(!unreadable.is_ready());
    assert_eq!(
        format_two_level_tree_from_scan(&file, &unreadable, &[], deadline),
        None
    );

    let expired = Instant::now();
    let timed_out = scan_workspace_entries(&file, expired);
    assert!(!timed_out.is_ready());
    assert_eq!(
        format_two_level_tree_from_scan(&file, &timed_out, &[], expired).as_deref(),
        Some("Layout (2 levels):\n  ... (scan timed out)")
    );
}
