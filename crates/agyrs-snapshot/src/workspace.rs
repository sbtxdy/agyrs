//! SessionStart workspace resolution with strict safety guards.

use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, get_home_dir, is_full_abs_path,
    is_installed_plugin_path, is_windows_drive_relative_path, is_windows_system_dir,
    normalize_lexical, normalize_msys_path, rel_posix_under, to_posix_path,
};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

fn expand_tilde_with_home(raw: &str, home_dir: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home_dir.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir.map(|h| h.join(rest));
    }
    None
}

fn normalize_existing_workspace_dir(raw: &str, home_dir: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let candidate =
        if trimmed.len() >= 7 && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
            file_uri_to_path(trimmed)?
        } else if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
            expand_tilde_with_home(trimmed, home_dir)?
        } else {
            PathBuf::from(normalize_msys_path(trimmed).into_owned())
        };

    let candidate_str = candidate.to_string_lossy();
    if is_windows_drive_relative_path(&candidate_str) || !is_full_abs_path(&candidate_str) {
        return None;
    }

    let normalized = normalize_lexical(&candidate);
    if std::fs::metadata(&normalized).is_ok_and(|meta| meta.is_dir()) {
        Some(normalized)
    } else {
        None
    }
}

fn normalize_env_plugin_root(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let normalized = normalize_msys_path(trimmed);
    if is_full_abs_path(&normalized) {
        Some(normalize_lexical(Path::new(normalized.as_ref())))
    } else {
        None
    }
}

fn collect_env_plugin_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in ["PLUGIN_ROOT", "AGY_PLUGIN_ROOT"] {
        if let Ok(val) = std::env::var(key)
            && let Some(root) = normalize_env_plugin_root(&val)
        {
            roots.push(root);
        }
    }
    roots
}

struct ValidatedDir {
    path: PathBuf,
    canon: PathBuf,
}

fn canon_paths_same_dir(canon_a: &Path, canon_b: &Path) -> bool {
    let sa = to_posix_path(&canon_a.to_string_lossy());
    let sb = to_posix_path(&canon_b.to_string_lossy());
    let sa = sa.trim_end_matches('/');
    let sb = sb.trim_end_matches('/');
    if cfg!(any(windows, target_os = "macos")) {
        sa.eq_ignore_ascii_case(sb)
    } else {
        sa == sb
    }
}

fn is_plugin_install_dir(
    candidate: &Path,
    canon_candidate: &Path,
    env_plugin_roots: &[(&Path, PathBuf)],
) -> bool {
    if is_installed_plugin_path(candidate) || is_installed_plugin_path(canon_candidate) {
        return true;
    }

    for (env_root, canon_env_root) in env_plugin_roots {
        let matches_canon = rel_posix_under(canon_env_root, canon_candidate).is_some();
        let matches_resolved = rel_posix_under(env_root, candidate).is_some();
        if !matches_canon && !matches_resolved {
            continue;
        }
        // Allow working inside a linked dev checkout when opened directly via its real path,
        // while still blocking runtime plugin installs and direct plugin-root launches.
        let is_dev_checkout = canon_env_root.join("Cargo.toml").is_file();
        if !is_dev_checkout || matches_resolved {
            return true;
        }
    }

    false
}

/// Validates `dir` and rejects filesystem roots, Windows system directories, the user home
/// directory, and installed plugin directories.
fn validate_safe_workspace_dir(
    dir: PathBuf,
    canon_home: Option<&Path>,
    env_plugin_roots: &[(&Path, PathBuf)],
) -> Option<ValidatedDir> {
    let canon = canonicalize_best_effort(&dir);
    canon.parent()?;
    if is_windows_system_dir(&canon) {
        return None;
    }
    if let Some(home) = canon_home
        && canon_paths_same_dir(&canon, home)
    {
        return None;
    }
    if is_plugin_install_dir(&dir, &canon, env_plugin_roots) {
        return None;
    }
    Some(ValidatedDir { path: dir, canon })
}

fn collect_explicit_roots(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    canon_home: Option<&Path>,
    env_plugin_roots: &[(&Path, PathBuf)],
) -> Vec<ValidatedDir> {
    const ROOT_KEYS: &[&str] = &[
        "workspacePaths",
        "workspace_paths",
        "workspaceRoots",
        "workspace_roots",
    ];

    let mut roots = Vec::new();
    for key in ROOT_KEYS {
        let Some(Value::Array(items)) = payload.get(*key) else {
            continue;
        };
        for item in items {
            let Some(raw) = item.as_str() else {
                continue;
            };
            if let Some(dir) = normalize_existing_workspace_dir(raw, home_dir)
                && let Some(validated) =
                    validate_safe_workspace_dir(dir, canon_home, env_plugin_roots)
            {
                roots.push(validated);
            }
        }
    }
    roots
}

pub(crate) struct ResolvedSessionWorkspaces {
    pub(crate) primary: PathBuf,
    pub(crate) additional: Vec<PathBuf>,
}

fn resolve_session_workspaces_with(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    env_plugin_roots: &[PathBuf],
) -> Option<ResolvedSessionWorkspaces> {
    let canon_home = home_dir.map(canonicalize_best_effort);
    let canon_env_roots: Vec<(&Path, PathBuf)> = env_plugin_roots
        .iter()
        .map(|root| (root.as_path(), canonicalize_best_effort(root)))
        .collect();

    let safe_explicit_roots =
        collect_explicit_roots(payload, home_dir, canon_home.as_deref(), &canon_env_roots);

    let valid_cwd = ["cwd", "projectDir", "project_dir"].iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .and_then(|raw| normalize_existing_workspace_dir(raw, home_dir))
            .and_then(|dir| {
                validate_safe_workspace_dir(dir, canon_home.as_deref(), &canon_env_roots)
            })
    });

    if let Some(primary_explicit) = safe_explicit_roots.first() {
        let primary = if let Some(cwd_dir) = valid_cwd {
            let cwd_in_explicit = safe_explicit_roots
                .iter()
                .any(|root| rel_posix_under(&root.canon, &cwd_dir.canon).is_some());
            if cwd_in_explicit {
                cwd_dir
            } else {
                ValidatedDir {
                    path: primary_explicit.path.clone(),
                    canon: primary_explicit.canon.clone(),
                }
            }
        } else {
            ValidatedDir {
                path: primary_explicit.path.clone(),
                canon: primary_explicit.canon.clone(),
            }
        };
        let mut seen_canons = vec![primary.canon.clone()];
        let mut additional = Vec::new();
        for root in &safe_explicit_roots {
            if rel_posix_under(&root.canon, &primary.canon).is_some()
                || seen_canons
                    .iter()
                    .any(|seen| canon_paths_same_dir(seen, &root.canon))
            {
                continue;
            }
            seen_canons.push(root.canon.clone());
            additional.push(root.path.clone());
        }
        return Some(ResolvedSessionWorkspaces {
            primary: primary.path,
            additional,
        });
    }

    valid_cwd.map(|v| ResolvedSessionWorkspaces {
        primary: v.path,
        additional: Vec::new(),
    })
}

#[cfg(test)]
fn resolve_session_workspace_with(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    env_plugin_roots: &[PathBuf],
) -> Option<PathBuf> {
    resolve_session_workspaces_with(payload, home_dir, env_plugin_roots).map(|r| r.primary)
}

/// Resolves the primary and any additional explicit workspace directories from a parsed
/// SessionStart hook payload.
/// Priority: `workspacePaths` / `workspace_paths` / `workspaceRoots` / `workspace_roots` -> `cwd`.
/// Skips/rejects non-existent paths, filesystem roots, Windows system directories, home directory,
/// and installed plugin dirs.
pub(crate) fn resolve_session_workspaces(
    payload: &Map<String, Value>,
) -> Option<ResolvedSessionWorkspaces> {
    let home_dir = get_home_dir();
    let env_plugin_roots = collect_env_plugin_roots();
    resolve_session_workspaces_with(payload, home_dir.as_deref(), &env_plugin_roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct SandboxGuard(PathBuf);

    impl SandboxGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "agyrs-snapshot-ws-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create sandbox");
            Self(dir)
        }
    }

    impl Drop for SandboxGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prefers_explicit_roots_preserves_subpackage_cwd_and_rejects_home_or_plugin() {
        let sandbox = SandboxGuard::new("prec");
        let fake_home = sandbox.0.join("fake-home");
        let plugin_dir = fake_home
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agyrs");
        let mono_root = fake_home.join("monorepo");
        let sub_pkg = mono_root.join("packages").join("web");
        let other_repo = sandbox.0.join("other-repo");

        for d in [&plugin_dir, &sub_pkg, &other_repo] {
            std::fs::create_dir_all(d).expect("mkdir");
        }

        let env_roots = vec![plugin_dir.clone()];

        // 1. Home cwd + tilde workspacePaths -> skips home, expands ~ to monorepo
        let p1 = json!({ "cwd": fake_home, "workspacePaths": ["~/monorepo"] });
        let r1 = resolve_session_workspace_with(
            p1.as_object().expect("obj"),
            Some(&fake_home),
            &env_roots,
        );
        assert_eq!(r1.as_deref(), Some(mono_root.as_path()));

        // 2. Subpackage cwd inside explicit workspacePaths -> keeps subpackage cwd
        let p2 = json!({ "cwd": sub_pkg, "workspacePaths": [mono_root] });
        let r2 = resolve_session_workspace_with(
            p2.as_object().expect("obj"),
            Some(&fake_home),
            &env_roots,
        );
        assert_eq!(r2.as_deref(), Some(sub_pkg.as_path()));

        // 3. Unrelated cwd outside workspacePaths -> prefers workspacePaths
        let p3 = json!({ "cwd": other_repo, "workspace_roots": [mono_root] });
        let r3 = resolve_session_workspace_with(
            p3.as_object().expect("obj"),
            Some(&fake_home),
            &env_roots,
        );
        assert_eq!(r3.as_deref(), Some(mono_root.as_path()));

        // 4. Only home / plugin dir provided -> rejected (None)
        let p4 = json!({ "cwd": fake_home, "workspacePaths": [plugin_dir, fake_home] });
        let r4 = resolve_session_workspace_with(
            p4.as_object().expect("obj"),
            Some(&fake_home),
            &env_roots,
        );
        assert!(r4.is_none());

        // 5. Multiple explicit roots preserve primary + deduplicated additional roots
        let p5 = json!({ "cwd": sub_pkg, "workspacePaths": [mono_root, other_repo, other_repo] });
        let r5 = resolve_session_workspaces_with(
            p5.as_object().expect("obj"),
            Some(&fake_home),
            &env_roots,
        )
        .expect("multi-root workspaces");
        assert_eq!(r5.primary, sub_pkg);
        assert_eq!(r5.additional, vec![other_repo]);
    }

    #[test]
    fn utf8_non_ascii_paths_never_panic_on_prefix_checks() {
        let p = json!({ "cwd": "中文相对路径不是绝对路径" });
        let r = resolve_session_workspace_with(p.as_object().expect("obj"), None, &[]);
        assert!(r.is_none());
        assert!(rel_posix_under(Path::new("/a/b"), Path::new("/a/中文")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn resolves_msys_git_bash_drive_paths_for_workspace_and_plugin_roots() {
        let sandbox = SandboxGuard::new("msys");
        let proj = sandbox.0.join("my-project");
        std::fs::create_dir_all(&proj).expect("mkdir proj");

        let to_msys_and_expected = |dir: &Path| -> (String, PathBuf) {
            let lex = normalize_lexical(dir);
            let win_str = lex.to_string_lossy();
            let bytes = win_str.as_bytes();
            assert!(
                bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
                "expected Windows drive path, got: {win_str}"
            );
            let drive_upper = (bytes[0] as char).to_ascii_uppercase();
            let drive_lower = drive_upper.to_ascii_lowercase();
            let rest_win = &win_str[2..];
            let expected_raw = format!("{drive_upper}:{rest_win}");
            let expected = normalize_lexical(Path::new(&expected_raw));
            let msys = format!("/{drive_lower}{}", rest_win.replace('\\', "/"));
            (msys, expected)
        };

        let (msys_proj, expected_proj) = to_msys_and_expected(&proj);

        // 1. Direct workspace dir normalization accepts Git Bash /x/... path
        let resolved = normalize_existing_workspace_dir(&msys_proj, None);
        assert_eq!(resolved.as_deref(), Some(expected_proj.as_path()));

        // 2. SessionStart payload with MSYS cwd resolves cleanly
        let payload = json!({ "cwd": msys_proj });
        let ws = resolve_session_workspace_with(payload.as_object().expect("obj"), None, &[]);
        assert_eq!(ws.as_deref(), Some(expected_proj.as_path()));

        // 3. Drive root in MSYS syntax (/c) is converted and rejected as filesystem root
        let root_payload = json!({ "cwd": &msys_proj[..2] });
        assert!(
            resolve_session_workspace_with(root_payload.as_object().expect("obj"), None, &[])
                .is_none()
        );

        // 4. Env plugin root in MSYS syntax is normalized and still blocks plugin dir
        let plugin_dir = sandbox.0.join("fake-plugin");
        std::fs::create_dir_all(&plugin_dir).expect("mkdir plugin");
        let (msys_plugin, expected_plugin) = to_msys_and_expected(&plugin_dir);

        let norm_plugin = normalize_env_plugin_root(&msys_plugin).expect("normalized plugin root");
        assert_eq!(norm_plugin, expected_plugin);

        let blocked_payload = json!({ "cwd": msys_plugin });
        assert!(
            resolve_session_workspace_with(
                blocked_payload.as_object().expect("obj"),
                None,
                &[norm_plugin],
            )
            .is_none()
        );
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_system_directories_as_workspace() {
        let sandbox = SandboxGuard::new("win-sys");
        let valid_proj = sandbox.0.join("valid-proj");
        std::fs::create_dir_all(&valid_proj).expect("mkdir valid-proj");

        let sys_root = PathBuf::from(
            std::env::var("SystemRoot")
                .or_else(|_| std::env::var("WINDIR"))
                .unwrap_or_else(|_| r"C:\Windows".to_string()),
        );
        let sys32 = sys_root.join("System32");

        for blocked in [&sys_root, &sys32] {
            if !blocked.is_dir() {
                continue;
            }
            let cwd_payload = json!({ "cwd": blocked });
            assert!(
                resolve_session_workspace_with(cwd_payload.as_object().expect("obj"), None, &[])
                    .is_none(),
                "expected Windows system dir to be rejected: {}",
                blocked.display()
            );

            let lower_posix = to_posix_path(&blocked.to_string_lossy()).to_ascii_lowercase();
            let lower_payload = json!({ "cwd": lower_posix });
            assert!(
                resolve_session_workspace_with(lower_payload.as_object().expect("obj"), None, &[])
                    .is_none(),
                "expected lowercase POSIX Windows system dir to be rejected: {lower_posix}"
            );

            let mixed_payload = json!({
                "cwd": blocked,
                "workspacePaths": [blocked, valid_proj],
            });
            assert_eq!(
                resolve_session_workspace_with(mixed_payload.as_object().expect("obj"), None, &[])
                    .as_deref(),
                Some(valid_proj.as_path())
            );
        }
    }
}
