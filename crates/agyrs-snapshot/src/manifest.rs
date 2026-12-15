//! Project manifest and key documentation detector for SessionStart snapshots.

use crate::manifest_parsers::{
    parse_cargo_toml, parse_go_mod, parse_package_json, parse_pyproject_toml,
};
use crate::sanitize::sanitize_snapshot_text;
use crate::tree::{
    SNAPSHOT_COLLAPSE_DIRS, WorkspaceDirScan, read_subdir_once, should_skip_top_entry,
};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Instant;

const DEFAULT_MAX_MANIFEST_BYTES: usize = 65_536;
pub(crate) const MAX_MANIFEST_SUBDIRS: usize = 12;

const KEY_DOC_PRIORITY: &[&str] = &[
    "agents.md",
    "claude.md",
    "gemini.md",
    ".cursorrules",
    "readme.md",
    "contributing.md",
    "architecture.md",
];

const MANIFEST_SKIP_SUBDIRS: &[&str] = &[
    "docs", "doc", "assets", "scripts", "test", "tests", "fixtures", "examples",
];

pub(crate) const PROJECT_CONTAINERS: &[&str] = &[
    "apps", "packages", "crates", "services", "libs", "modules", "projects",
];
const PRIORITY_MANIFEST_SUBDIRS: &[&str] = &[
    "src", "app", "lib", "server", "web", "client", "api", "frontend", "backend", "mobile", "cli",
];

/// Reads a bounded UTF-8 file, rejecting oversized files and stripping any leading UTF-8 BOM.
fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    Some(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string())
}

fn sanitize_manifest_prefix(prefix: &str) -> String {
    if prefix.is_empty() {
        return String::new();
    }
    if let Some(stripped) = prefix.strip_suffix('/') {
        let clean = sanitize_snapshot_text(stripped, Some(64));
        if clean.is_empty() {
            String::new()
        } else {
            format!("{clean}/")
        }
    } else {
        sanitize_snapshot_text(prefix, Some(64))
    }
}

fn detect_manifests_in_dir(
    dir_path: &Path,
    raw_prefix: &str,
    known_files: Option<&HashSet<String>>,
) -> Vec<String> {
    let prefix = sanitize_manifest_prefix(raw_prefix);
    let is_root = prefix.is_empty();
    let has_file = |name: &str| -> bool {
        known_files.map_or_else(|| dir_path.join(name).is_file(), |set| set.contains(name))
    };
    let read_if_present = |name: &str| -> Option<String> {
        if known_files.is_some_and(|set| !set.contains(name)) {
            return None;
        }
        read_bounded_regular_file(&dir_path.join(name), DEFAULT_MAX_MANIFEST_BYTES)
    };
    let mut hints = Vec::new();
    let mut tests = Vec::new();

    if let Some(raw) = read_if_present("package.json")
        && let Some(hint) = parse_package_json(&raw, &prefix)
    {
        if is_root
            && serde_json::from_str::<serde_json::Value>(&raw)
                .is_ok_and(|package| package["scripts"]["test"].is_string())
        {
            tests.push(if has_file("pnpm-lock.yaml") {
                "pnpm test"
            } else if has_file("yarn.lock") {
                "yarn test"
            } else {
                "npm test"
            });
        }
        hints.push(hint);
    }
    if let Some(raw) = read_if_present("Cargo.toml") {
        tests.push("cargo test");
        hints.push(parse_cargo_toml(&raw, &prefix));
    }
    if let Some(raw) = read_if_present("pyproject.toml") {
        if raw.contains("pytest") {
            tests.push("python -m pytest");
        }
        hints.push(parse_pyproject_toml(&raw, &prefix));
    }
    if let Some(raw) = read_if_present("go.mod") {
        tests.push("go test ./...");
        hints.push(parse_go_mod(&raw, &prefix));
    }
    if is_root && !tests.is_empty() {
        hints.push(format!("Test candidates (not run): {}", tests.join(", ")));
    }

    // Presence-only ecosystem markers: (root_only, candidate_filenames, optional_tag).
    const PRESENCE_GROUPS: &[(bool, &[&str], &str)] = &[
        (true, &["pnpm-workspace.yaml"], ""),
        (true, &["turbo.json"], " (turborepo)"),
        (false, &["deno.json", "deno.jsonc"], " (deno)"),
        (true, &["Makefile", "makefile"], ""),
        (false, &["pom.xml"], " (maven)"),
        (false, &["build.gradle.kts", "build.gradle"], " (gradle)"),
        (false, &["composer.json"], " (composer)"),
        (false, &["CMakeLists.txt"], " (cmake)"),
        (false, &["pubspec.yaml"], " (dart)"),
        (false, &["Package.swift"], ""),
        (false, &["Gemfile"], ""),
        (false, &["mix.exs"], ""),
        (true, &["Dockerfile"], ""),
        (
            true,
            &[
                "docker-compose.yml",
                "docker-compose.yaml",
                "compose.yml",
                "compose.yaml",
            ],
            "",
        ),
    ];

    for &(root_only, candidates, tag) in PRESENCE_GROUPS {
        if root_only && !is_root {
            continue;
        }
        if let Some(&name) = candidates.iter().find(|&&name| has_file(name)) {
            hints.push(format!("{prefix}{name}{tag}"));
        }
    }

    if is_root && let Some(known) = known_files {
        let mut dotnet: Vec<&String> = known
            .iter()
            .filter(|f| {
                let lower = f.to_ascii_lowercase();
                lower.ends_with(".sln") || lower.ends_with(".csproj")
            })
            .collect();
        dotnet.sort();
        for f in dotnet.into_iter().take(2) {
            let safe = sanitize_snapshot_text(f, Some(80));
            if !safe.is_empty() {
                hints.push(format!("{safe} (dotnet)"));
            }
        }
    }

    hints
}

fn is_skipped_manifest_subdir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    MANIFEST_SKIP_SUBDIRS.contains(&lower.as_str())
        || SNAPSHOT_COLLAPSE_DIRS
            .iter()
            .any(|d| d.eq_ignore_ascii_case(&lower))
}

fn collect_key_docs_summary(top_files: &[String]) -> Option<String> {
    let mut by_lower: HashMap<String, &str> = HashMap::new();
    for name in top_files {
        by_lower
            .entry(name.to_ascii_lowercase())
            .or_insert(name.as_str());
    }

    let mut found = Vec::new();
    for key in KEY_DOC_PRIORITY {
        if let Some(&actual) = by_lower.get(*key) {
            found.push(actual);
            if found.len() >= 6 {
                break;
            }
        }
    }

    if found.is_empty() {
        None
    } else {
        Some(format!("Docs: {}", found.join(", ")))
    }
}

pub(crate) fn collect_manifest_subdir_names(scan: &WorkspaceDirScan) -> Vec<String> {
    if !scan.is_ready() || scan.top_dirs.is_empty() {
        return Vec::new();
    }
    let mut subdirs: Vec<String> = scan
        .top_dirs
        .iter()
        .filter(|name| !should_skip_top_entry(name, true) && !is_skipped_manifest_subdir(name))
        .cloned()
        .collect();
    subdirs.sort_by(|a, b| {
        let a_prio = PROJECT_CONTAINERS
            .iter()
            .chain(PRIORITY_MANIFEST_SUBDIRS)
            .any(|p| p.eq_ignore_ascii_case(a));
        let b_prio = PROJECT_CONTAINERS
            .iter()
            .chain(PRIORITY_MANIFEST_SUBDIRS)
            .any(|p| p.eq_ignore_ascii_case(b));
        b_prio
            .cmp(&a_prio)
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
            .then_with(|| a.cmp(b))
    });
    subdirs.truncate(MAX_MANIFEST_SUBDIRS);
    subdirs
}

pub(crate) fn build_manifest_summary_from_scan(
    workspace_dir: &Path,
    scan: &mut WorkspaceDirScan,
    deadline: Instant,
) -> Option<String> {
    if Instant::now() >= deadline {
        return None;
    }

    let known_files: HashSet<String> = scan.top_files.iter().cloned().collect();
    let mut root_hints = detect_manifests_in_dir(
        workspace_dir,
        "",
        if scan.is_ready() {
            Some(&known_files)
        } else {
            None
        },
    );
    root_hints.sort();

    let mut per_sub_hints: Vec<Vec<String>> = Vec::new();
    if Instant::now() < deadline && !scan.top_dirs.is_empty() {
        for sub in collect_manifest_subdir_names(scan) {
            if Instant::now() >= deadline {
                break;
            }
            if !scan.subdir_entries.contains_key(&sub) && !scan.unreadable_subdirs.contains(&sub) {
                let result = read_subdir_once(&workspace_dir.join(&sub), deadline, None);
                scan.record_subdir(sub.clone(), result);
            }
            if scan.unreadable_subdirs.contains(&sub) {
                continue;
            }
            let prefix = format!("{sub}/");
            let filtered_sub: Option<HashSet<String>> = scan.subdir_files.get(&sub).map(|files| {
                if let Some(ref ig) = scan.root_ignore {
                    files
                        .iter()
                        .filter(|name| {
                            let rel = format!("{sub}/{name}");
                            !ig.is_ignored(Path::new(&rel), false)
                        })
                        .cloned()
                        .collect()
                } else {
                    files.clone()
                }
            });
            let mut found =
                detect_manifests_in_dir(&workspace_dir.join(&sub), &prefix, filtered_sub.as_ref());
            if !found.is_empty() {
                found.sort();
                per_sub_hints.push(found);
            }
        }
    }

    let sub_hints: Vec<String> = if root_hints.is_empty() && per_sub_hints.len() >= 2 {
        // Round-robin across sub-repos so one polyglot sub-dir cannot crowd out sibling repos.
        let mut balanced = Vec::new();
        let max_len = per_sub_hints.iter().map(Vec::len).max().unwrap_or(0);
        for round in 0..max_len {
            for bucket in &per_sub_hints {
                if let Some(item) = bucket.get(round) {
                    balanced.push(item.clone());
                }
            }
        }
        balanced
    } else {
        let mut flat: Vec<String> = per_sub_hints.into_iter().flatten().collect();
        flat.sort();
        flat
    };

    let mut all_hints = root_hints;
    all_hints.extend(sub_hints);
    let docs_line = collect_key_docs_summary(&scan.top_files);

    if all_hints.is_empty() && docs_line.is_none() {
        return None;
    }

    let mut parts = Vec::new();
    if !all_hints.is_empty() {
        let lines: Vec<String> = all_hints
            .into_iter()
            .take(8)
            .map(|h| format!("  - {h}"))
            .collect();
        parts.push(format!("Project:\n{}", lines.join("\n")));
    }
    if let Some(docs) = docs_line {
        parts.push(docs);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}
