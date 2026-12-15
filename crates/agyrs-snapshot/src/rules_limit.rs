//! Host-specific rule limits, using only file metadata.

use crate::sanitize::sanitize_snapshot_text;
use crate::tree::WorkspaceDirScan;
use agyrs_core::limits::HostKind;
use std::path::Path;
use std::time::Instant;

pub(crate) const ANTIGRAVITY_RULE_FILE_MAX_BYTES: u64 = 24_000;

const WORKSPACE_RULE_FILES: &[&str] = &["agents.md", "gemini.md"];
const WORKSPACE_RULE_DIR_ROOTS: &[&str] = &[".agent", ".agents", ".gemini"];
const MAX_RULE_FILES_PER_DIR: usize = 16;
const MAX_DISPLAYED_OVERSIZED: usize = 3;
const CODEX_DEFAULT_PROJECT_DOC_BYTES: u64 = 32 * 1024;

pub(crate) fn workspace_rule_notice(
    host: HostKind,
    dir: &Path,
    scan: &WorkspaceDirScan,
    deadline: Instant,
) -> Option<String> {
    if host == HostKind::Codex {
        // Codex selects the first nonempty instruction file per directory. The
        // configurable project-wide limit can be reached by that file alone.
        for candidate in ["AGENTS.override.md", "AGENTS.md"] {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(name) = scan
                .top_files
                .iter()
                .find(|name| name.eq_ignore_ascii_case(candidate))
            else {
                continue;
            };
            let Some(&bytes) = scan.top_rule_file_sizes.get(name).filter(|&&size| size > 0) else {
                continue;
            };
            return (bytes > CODEX_DEFAULT_PROJECT_DOC_BYTES).then(|| format!(
                "Warning: {name} ({} B) exceeds the default {} B Codex project instruction budget (project_doc_max_bytes)",
                format_u64_commas(bytes), format_u64_commas(CODEX_DEFAULT_PROJECT_DOC_BYTES),
            ));
        }
        return None;
    }
    let oversized =
        detect_oversized_workspace_rule_files(dir, scan, deadline, ANTIGRAVITY_RULE_FILE_MAX_BYTES);
    format_rule_limit_notice(&oversized, ANTIGRAVITY_RULE_FILE_MAX_BYTES)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OversizedRuleFile {
    pub(crate) rel_path: String,
    pub(crate) bytes: u64,
}

fn format_u64_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Checks root rule files and `.agent/rules`, `.agents/rules`, `.gemini/rules` `.md` files
/// via `stat` only (`<1 ms`, zero reads). Returns oversized files sorted descending by size.
pub(crate) fn detect_oversized_workspace_rule_files(
    workspace_dir: &Path,
    scan: &WorkspaceDirScan,
    deadline: Instant,
    limit_bytes: u64,
) -> Vec<OversizedRuleFile> {
    if Instant::now() >= deadline {
        return Vec::new();
    }
    let mut oversized = Vec::new();

    for name in &scan.top_files {
        if Instant::now() >= deadline {
            break;
        }
        let lower = name.to_ascii_lowercase();
        if !WORKSPACE_RULE_FILES.contains(&lower.as_str()) {
            continue;
        }
        let file_len = if let Some(&cached_len) = scan.top_rule_file_sizes.get(name) {
            Some(cached_len)
        } else {
            std::fs::metadata(workspace_dir.join(name))
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len())
        };
        if let Some(bytes) = file_len
            && bytes > limit_bytes
        {
            let clean = sanitize_snapshot_text(name, Some(80));
            if !clean.is_empty() {
                oversized.push(OversizedRuleFile {
                    rel_path: clean,
                    bytes,
                });
            }
        }
    }

    for &dir_root in WORKSPACE_RULE_DIR_ROOTS {
        if Instant::now() >= deadline {
            break;
        }
        let Some(actual_root) = scan
            .top_dirs
            .iter()
            .find(|d| d.eq_ignore_ascii_case(dir_root))
        else {
            continue;
        };
        let rules_dir = workspace_dir.join(actual_root).join("rules");
        let Ok(read_dir) = std::fs::read_dir(&rules_dir) else {
            continue;
        };
        let mut md_files: Vec<(String, Option<u64>)> = read_dir
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.to_ascii_lowercase().ends_with(".md") {
                    return None;
                }
                let Ok(ft) = entry.file_type() else {
                    return Some((name, None));
                };
                if ft.is_dir() {
                    return None;
                }
                if ft.is_file() {
                    return Some((name, entry.metadata().ok().map(|m| m.len())));
                }
                Some((name, None))
            })
            .collect();
        md_files.sort_by(|(a, _), (b, _)| {
            a.to_ascii_lowercase()
                .cmp(&b.to_ascii_lowercase())
                .then_with(|| a.cmp(b))
        });

        let clean_root = sanitize_snapshot_text(actual_root, Some(32));
        for (fname, cached_len) in md_files.into_iter().take(MAX_RULE_FILES_PER_DIR) {
            if Instant::now() >= deadline {
                break;
            }
            let file_len = cached_len.or_else(|| {
                std::fs::metadata(rules_dir.join(&fname))
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| m.len())
            });
            if let Some(bytes) = file_len
                && bytes > limit_bytes
            {
                let clean_name = sanitize_snapshot_text(&fname, Some(80));
                if !clean_root.is_empty() && !clean_name.is_empty() {
                    oversized.push(OversizedRuleFile {
                        rel_path: format!("{clean_root}/rules/{clean_name}"),
                        bytes,
                    });
                }
            }
        }
    }

    oversized.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    oversized
}

/// Formats a compact warning line when one or more workspace rule files exceed `limit_bytes`,
/// or `None` (0 B overhead) when all rule files are within the limit.
pub(crate) fn format_rule_limit_notice(
    oversized: &[OversizedRuleFile],
    limit_bytes: u64,
) -> Option<String> {
    if oversized.is_empty() {
        return None;
    }
    let mut items: Vec<String> = oversized
        .iter()
        .take(MAX_DISPLAYED_OVERSIZED)
        .map(|f| format!("{} ({} B)", f.rel_path, format_u64_commas(f.bytes)))
        .collect();
    if oversized.len() > MAX_DISPLAYED_OVERSIZED {
        items.push(format!(
            "+{} more",
            oversized.len() - MAX_DISPLAYED_OVERSIZED
        ));
    }
    Some(format!(
        "Warning: rule file exceeds {} B Antigravity truncation cap: {} — split or trim to prevent silent truncation",
        format_u64_commas(limit_bytes),
        items.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rule_limit_notice_for_antigravity() {
        let agents_only = vec![OversizedRuleFile {
            rel_path: "AGENTS.md".to_string(),
            bytes: 24_001,
        }];
        let agy_notice = format_rule_limit_notice(&agents_only, ANTIGRAVITY_RULE_FILE_MAX_BYTES)
            .expect("antigravity notice");
        assert!(
            agy_notice.contains("24,000 B Antigravity truncation cap: AGENTS.md (24,001 B)"),
            "notice={agy_notice}"
        );
    }
}
