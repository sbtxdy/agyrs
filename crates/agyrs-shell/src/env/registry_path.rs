//! Short-TTL cache and pure diff helpers for merging Windows registry `Path` entries that are
//! missing from the current host process `PATH`.

use super::detect::clean_configured_path;
use crate::win32::{RegistryPathSnapshot, read_registry_paths};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const REGISTRY_PATH_TTL: Duration = Duration::from_secs(5);

static REGISTRY_PATH_CACHE: LazyLock<Mutex<Option<(Instant, RegistryPathSnapshot)>>> =
    LazyLock::new(|| Mutex::new(None));

/// Normalize a Windows `PATH` directory entry into a canonical comparison key (unquoted, lowercase,
/// backslash-separated, without trailing slashes except for drive roots like `c:\`).
pub(super) fn normalize_path_dir_key(dir: &str) -> String {
    let cleaned = clean_configured_path(dir);
    let slashed = cleaned.replace('/', "\\").to_ascii_lowercase();
    let trimmed = slashed.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!(r"{trimmed}\")
    } else {
        trimmed.to_string()
    }
}

/// Returns the cached Windows registry `Path` snapshot (5-second TTL), or refreshes immediately
/// when `force_refresh` is `true`.
pub fn cached_registry_paths(force_refresh: bool) -> RegistryPathSnapshot {
    if !force_refresh {
        let guard = REGISTRY_PATH_CACHE.lock();
        if let Some((fetched_at, ref snap)) = *guard
            && fetched_at.elapsed() < REGISTRY_PATH_TTL
        {
            return snap.clone();
        }
    }
    let fresh = read_registry_paths();
    let mut guard = REGISTRY_PATH_CACHE.lock();
    *guard = Some((Instant::now(), fresh.clone()));
    fresh
}

/// Returns registry `Path` directory entries (system first, then user) whose normalized keys are
/// absent from `process_path_values`.
///
/// Preserves original spelling and order, deduplicates across system and user entries, and never
/// reorders entries already present in `process_path_values`.
pub fn missing_registry_path_entries(
    process_path_values: &[String],
    snapshot: &RegistryPathSnapshot,
) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    for value in process_path_values {
        for raw_dir in value.split(';') {
            let key = normalize_path_dir_key(raw_dir);
            if !key.is_empty() {
                seen.insert(key);
            }
        }
    }

    let mut missing = Vec::new();
    for reg_value in [
        snapshot.system_path.as_deref(),
        snapshot.user_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for raw_dir in reg_value.split(';') {
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = normalize_path_dir_key(trimmed);
            if !key.is_empty() && seen.insert(key) {
                missing.push(trimmed.to_string());
            }
        }
    }
    missing
}

/// Collect all non-empty case-insensitive `PATH` values from the current process environment.
pub fn collect_process_path_entries() -> Vec<String> {
    std::env::vars()
        .filter(|(k, v)| k.eq_ignore_ascii_case("PATH") && !v.is_empty())
        .map(|(_, v)| v)
        .collect()
}

/// Append semicolon-delimited `extra` entries onto `path` without adding redundant separators.
pub fn append_path_entries(path: &mut String, extra: &[String]) {
    if extra.is_empty() {
        return;
    }
    let suffix = extra.join(";");
    if path.is_empty() {
        *path = suffix;
    } else {
        path.push(';');
        path.push_str(&suffix);
    }
}

/// Append any Windows registry `Path` entries missing from `path` (preserving existing order).
pub(super) fn append_missing_registry_paths(path: &mut String, snapshot: &RegistryPathSnapshot) {
    let existing = if path.is_empty() {
        Vec::new()
    } else {
        vec![path.clone()]
    };
    let missing = missing_registry_path_entries(&existing, snapshot);
    append_path_entries(path, &missing);
}

/// Collects all case-insensitive `PATH` variants from the current process environment and returns
/// directory entries present in the Windows registry `Path` (system, then user) but missing from
/// the process `PATH`.
pub fn missing_registry_path_entries_for_process(force_refresh: bool) -> Vec<String> {
    let process_paths = collect_process_path_entries();
    missing_registry_path_entries(&process_paths, &cached_registry_paths(force_refresh))
}

/// Returns the process `PATH` (merging all case-insensitive `PATH` variants) with any missing
/// Windows registry `Path` entries appended, suitable for `has_windowsapps_on_path` checks.
pub fn effective_process_path(force_refresh: bool) -> String {
    let mut path = collect_process_path_entries().join(";");
    append_missing_registry_paths(&mut path, &cached_registry_paths(force_refresh));
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_path_dir_keys_across_quotes_slashes_casing_and_drive_roots() {
        assert_eq!(
            normalize_path_dir_key(r#" "C:/Program Files/LLVM/bin/" "#),
            r"c:\program files\llvm\bin"
        );
        assert_eq!(normalize_path_dir_key(r"C:\"), r"c:\");
        assert_eq!(normalize_path_dir_key("c:/"), r"c:\");
        assert_eq!(normalize_path_dir_key("C:"), r"c:\");
        assert_eq!(normalize_path_dir_key("   "), "");
        assert_eq!(normalize_path_dir_key(r#""""#), "");
    }

    #[test]
    fn missing_registry_path_entries_appends_system_then_user_and_deduplicates() {
        let process_paths = vec![
            r"C:\Windows\System32;c:/tools/bin/".to_string(),
            r#""D:\Custom\Bin""#.to_string(),
        ];
        let snap = RegistryPathSnapshot {
            system_path: Some(
                r"C:\WINDOWS\system32\;C:\Program Files\LLVM\bin; ;C:\Shared\Bin".to_string(),
            ),
            user_path: Some(
                r"c:\shared\bin\;D:\Custom\Bin;C:\Users\dev\.cargo\bin;C:\Tools\Bin".to_string(),
            ),
        };
        let missing = missing_registry_path_entries(&process_paths, &snap);
        assert_eq!(
            missing,
            vec![
                r"C:\Program Files\LLVM\bin",
                r"C:\Shared\Bin",
                r"C:\Users\dev\.cargo\bin",
            ]
        );
    }

    #[test]
    fn missing_registry_path_entries_handles_empty_process_and_empty_registry() {
        let snap = RegistryPathSnapshot {
            system_path: Some(r"C:\Windows\System32;".to_string()),
            user_path: Some(r";C:\Users\dev\bin".to_string()),
        };
        assert_eq!(
            missing_registry_path_entries(&[], &snap),
            vec![r"C:\Windows\System32", r"C:\Users\dev\bin"]
        );

        let empty_snap = RegistryPathSnapshot::default();
        assert!(
            missing_registry_path_entries(&[r"C:\Windows\System32".to_string()], &empty_snap)
                .is_empty()
        );
    }

    #[test]
    fn cached_registry_paths_reads_and_refreshes_real_snapshot() {
        let cached = cached_registry_paths(false);
        let refreshed = cached_registry_paths(true);
        assert!(
            cached
                .system_path
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "expected non-empty cached HKLM system Path"
        );
        assert!(
            refreshed
                .system_path
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "expected non-empty refreshed HKLM system Path"
        );
    }
}
