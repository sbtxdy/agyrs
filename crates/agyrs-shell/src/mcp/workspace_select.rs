//! Workspace selection priority chain and unsafe fallback CWD guard.

use crate::session::WorkspaceDefault;
use crate::shared::win_path::{has_drive_root_prefix, is_bare_drive, is_network_path};
use agyrs_core::paths::{
    canonicalize_best_effort, detect_unsafe_fallback_cwd, strip_windows_verbatim,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_AMBIGUOUS_SESSION_ROOTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum SessionDefaultRootState {
    #[default]
    Unset,
    Single(PathBuf),
    Ambiguous(Vec<PathBuf>),
}

impl SessionDefaultRootState {
    pub(super) fn set_single_or_unset(&mut self, root: Option<PathBuf>) -> bool {
        let next = match root {
            Some(path) => Self::Single(path),
            None => Self::Unset,
        };
        if *self == next {
            return false;
        }
        *self = next;
        true
    }

    pub(super) fn single(&self) -> Option<PathBuf> {
        match self {
            Self::Single(path) => Some(path.clone()),
            Self::Unset | Self::Ambiguous(_) => None,
        }
    }

    pub(super) fn ambiguous(&self) -> Vec<PathBuf> {
        match self {
            Self::Ambiguous(roots) => roots.clone(),
            Self::Unset | Self::Single(_) => Vec::new(),
        }
    }

    pub(super) fn register_roots(&mut self, roots: &[PathBuf], plugin_root: Option<&Path>) -> bool {
        let valid = filter_valid_session_roots(roots, plugin_root);
        if valid.is_empty() {
            return false;
        }
        if valid.len() > 1 {
            let mut merged = Vec::new();
            let mut seen = HashSet::new();
            match &*self {
                Self::Unset => {}
                Self::Single(existing) => {
                    if seen.insert(canonical_root_key(existing)) {
                        merged.push(existing.clone());
                    }
                }
                Self::Ambiguous(list) => {
                    for existing in list {
                        if merged.len() >= MAX_AMBIGUOUS_SESSION_ROOTS {
                            break;
                        }
                        if seen.insert(canonical_root_key(existing)) {
                            merged.push(existing.clone());
                        }
                    }
                }
            }
            for (root, key) in valid {
                if merged.len() >= MAX_AMBIGUOUS_SESSION_ROOTS {
                    break;
                }
                if seen.insert(key) {
                    merged.push(root);
                }
            }
            let next = Self::Ambiguous(merged);
            if *self == next {
                return false;
            }
            *self = next;
            return true;
        }
        let Some((root, key)) = valid.into_iter().next() else {
            return false;
        };
        match self {
            Self::Unset => {
                *self = Self::Single(root);
                true
            }
            Self::Single(existing) => {
                if canonical_root_key(existing) == key {
                    false
                } else {
                    *self = Self::Ambiguous(vec![existing.clone(), root]);
                    true
                }
            }
            Self::Ambiguous(list) => {
                if list.len() >= MAX_AMBIGUOUS_SESSION_ROOTS
                    || list
                        .iter()
                        .any(|existing| canonical_root_key(existing) == key)
                {
                    false
                } else {
                    list.push(root);
                    true
                }
            }
        }
    }

    pub(super) fn mark_ambiguous(
        &mut self,
        roots: Vec<PathBuf>,
        plugin_root: Option<&Path>,
    ) -> bool {
        let valid: Vec<PathBuf> = filter_valid_session_roots(&roots, plugin_root)
            .into_iter()
            .map(|(p, _)| p)
            .take(MAX_AMBIGUOUS_SESSION_ROOTS)
            .collect();
        if valid.is_empty() {
            return false;
        }
        let next = Self::Ambiguous(valid);
        if *self == next {
            return false;
        }
        *self = next;
        true
    }
}

fn filter_valid_session_roots(
    roots: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Vec<(PathBuf, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in roots {
        if !p.is_dir() || detect_unsafe_fallback_cwd(p, plugin_root).is_some() {
            continue;
        }
        let key = canonical_root_key(p);
        if seen.insert(key.clone()) {
            out.push((p.clone(), key));
        }
    }
    out
}

fn canonical_root_key(path: &Path) -> String {
    let canon = strip_windows_verbatim(canonicalize_best_effort(path));
    root_dedup_key(&canon)
}

pub(super) fn root_dedup_key(path: &Path) -> String {
    let mut normalized = path.to_string_lossy().replace('/', "\\");
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized.to_ascii_lowercase()
}

#[derive(Debug, Clone)]
pub(super) struct WorkspaceOutcome {
    pub(super) path: PathBuf,
    pub(super) fallback_reason: Option<String>,
    pub(super) configured: bool,
    pub(super) cwd_required: bool,
}

impl WorkspaceOutcome {
    pub(super) fn into_default(
        self,
        warn_fallback: bool,
        freshly_verified: bool,
    ) -> WorkspaceDefault {
        WorkspaceDefault {
            path: self.path,
            fallback_reason: self.fallback_reason,
            configured: self.configured,
            cwd_required: self.cwd_required,
            warn_fallback,
            freshly_verified,
        }
    }
}

pub(super) struct WorkspaceSelectInput<'a> {
    pub(super) available: Option<PathBuf>,
    pub(super) explicit_workspace: Option<&'a Path>,
    pub(super) session_default_root: Option<&'a Path>,
    pub(super) ambiguous_session_roots: &'a [PathBuf],
    pub(super) plugin_root: Option<&'a Path>,
    pub(super) fallback_reason: &'a str,
    pub(super) configured_default: &'a str,
    pub(super) require_cwd: bool,
}

pub(super) fn select_workspace_with(input: WorkspaceSelectInput<'_>) -> WorkspaceOutcome {
    let proc_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\"));
    select_workspace_with_proc_cwd(input, &proc_cwd)
}

pub(super) fn select_workspace_with_proc_cwd(
    input: WorkspaceSelectInput<'_>,
    proc_cwd: &Path,
) -> WorkspaceOutcome {
    if let Some(path) = input.available {
        return WorkspaceOutcome {
            path,
            fallback_reason: None,
            configured: false,
            cwd_required: false,
        };
    }

    if let Some(explicit) = input.explicit_workspace {
        return WorkspaceOutcome {
            path: explicit.to_path_buf(),
            fallback_reason: None,
            configured: true,
            cwd_required: false,
        };
    }

    if !input.ambiguous_session_roots.is_empty() {
        let roots_display = input
            .ambiguous_session_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return WorkspaceOutcome {
            path: proc_cwd.to_path_buf(),
            fallback_reason: Some(format!(
                "Multiple workspaces are active on this shared MCP server ({roots_display}); pass an explicit absolute 'cwd'."
            )),
            configured: false,
            cwd_required: true,
        };
    }

    if let Some(session_root) = input.session_default_root
        && session_root.is_dir()
    {
        return WorkspaceOutcome {
            path: session_root.to_path_buf(),
            fallback_reason: None,
            configured: true,
            cwd_required: false,
        };
    }

    let configured = input.configured_default.trim();
    if !configured.is_empty()
        && (has_drive_root_prefix(configured)
            || is_bare_drive(configured)
            || is_network_path(configured)
            || configured.starts_with(r"\\?\"))
    {
        let path = if is_bare_drive(configured) {
            PathBuf::from(format!("{configured}\\"))
        } else {
            PathBuf::from(configured.replace('/', "\\"))
        };
        return WorkspaceOutcome {
            path,
            fallback_reason: Some(input.fallback_reason.to_string()),
            configured: true,
            cwd_required: false,
        };
    }

    if input.require_cwd {
        return WorkspaceOutcome {
            path: proc_cwd.to_path_buf(),
            fallback_reason: Some(input.fallback_reason.to_string()),
            configured: false,
            cwd_required: true,
        };
    }

    if let Some(unsafe_reason) = detect_unsafe_fallback_cwd(proc_cwd, input.plugin_root) {
        return WorkspaceOutcome {
            path: proc_cwd.to_path_buf(),
            fallback_reason: Some(unsafe_reason),
            configured: false,
            cwd_required: true,
        };
    }

    WorkspaceOutcome {
        path: proc_cwd.to_path_buf(),
        fallback_reason: Some(input.fallback_reason.to_string()),
        configured: false,
        cwd_required: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn workspace_selection_respects_priority_and_unsafe_proc_cwd_guard() {
        let base = std::env::temp_dir().join(format!("agyrs-ws-sel-{}", Uuid::new_v4()));
        let avail = base.join("avail");
        let explicit = base.join("explicit");
        let session_def = base.join("session_def");
        let plugin_dir = base.join("my_plugin");
        let safe_proc = base.join("safe_project");
        let missing_dir = base.join("deleted_session_def");
        for d in [&avail, &explicit, &session_def, &plugin_dir, &safe_proc] {
            std::fs::create_dir_all(d).expect("mkdir");
        }

        let make_input = |av, ex, sd, pr, cfg_def, req_cwd| WorkspaceSelectInput {
            available: av,
            explicit_workspace: ex,
            session_default_root: sd,
            ambiguous_session_roots: &[],
            plugin_root: pr,
            fallback_reason: "no roots",
            configured_default: cfg_def,
            require_cwd: req_cwd,
        };

        // 1. available wins over everything.
        let r1 = select_workspace_with_proc_cwd(
            make_input(
                Some(avail.clone()),
                Some(&explicit),
                Some(&session_def),
                None,
                r"D:\cfg_def",
                true,
            ),
            &safe_proc,
        );
        assert_eq!(r1.path, avail);
        assert!(!r1.cwd_required);

        // 2. explicit_workspace wins over session_default_root and env default.
        let r2 = select_workspace_with_proc_cwd(
            make_input(
                None,
                Some(&explicit),
                Some(&session_def),
                None,
                r"D:\cfg_def",
                true,
            ),
            &safe_proc,
        );
        assert_eq!(r2.path, explicit);
        assert!(r2.configured && !r2.cwd_required);

        // 3. existing session_default_root wins over AGYRS_SHELL_DEFAULT_CWD and require_cwd=true.
        let r3 = select_workspace_with_proc_cwd(
            make_input(None, None, Some(&session_def), None, r"D:\cfg_def", true),
            &safe_proc,
        );
        assert_eq!(r3.path, session_def);
        assert!(r3.configured && !r3.cwd_required && r3.fallback_reason.is_none());

        // Non-existent session_default_root falls through to AGYRS_SHELL_DEFAULT_CWD.
        let r4 = select_workspace_with_proc_cwd(
            make_input(None, None, Some(&missing_dir), None, r"D:\cfg_def", true),
            &safe_proc,
        );
        assert_eq!(r4.path, PathBuf::from(r"D:\cfg_def"));
        assert!(r4.configured && !r4.cwd_required);

        // 5a. proc_cwd with require_cwd=true -> cwd_required = true.
        let r5a = select_workspace_with_proc_cwd(
            make_input(None, None, None, None, "", true),
            &safe_proc,
        );
        assert_eq!(r5a.path, safe_proc);
        assert!(r5a.cwd_required);

        // 5b. proc_cwd with require_cwd=false and safe dir -> cwd_required = false.
        let r5b = select_workspace_with_proc_cwd(
            make_input(None, None, None, Some(&plugin_dir), "", false),
            &safe_proc,
        );
        assert_eq!(r5b.path, safe_proc);
        assert!(!r5b.cwd_required);

        // 5c. proc_cwd in plugin_root, filesystem root, or home dir -> cwd_required = true.
        let r5c_plugin = select_workspace_with_proc_cwd(
            make_input(None, None, None, Some(&plugin_dir), "", false),
            &plugin_dir,
        );
        assert!(r5c_plugin.cwd_required);

        let r5c_root = select_workspace_with_proc_cwd(
            make_input(None, None, None, None, "", false),
            Path::new(r"C:\"),
        );
        assert!(r5c_root.cwd_required);

        if let Some(home) = agyrs_core::paths::get_home_dir() {
            let r5c_home = select_workspace_with_proc_cwd(
                make_input(None, None, None, None, "", false),
                &home,
            );
            assert!(r5c_home.cwd_required);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ambiguous_session_roots_overrides_fallbacks_but_yields_to_available_and_explicit() {
        let base = std::env::temp_dir().join(format!("agyrs-ws-amb-{}", Uuid::new_v4()));
        let avail = base.join("avail");
        let explicit = base.join("explicit");
        let session_def = base.join("session_def");
        let safe_proc = base.join("safe_project");
        for d in [&avail, &explicit, &session_def, &safe_proc] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let amb = vec![avail.clone(), session_def.clone()];

        let r_avail = select_workspace_with_proc_cwd(
            WorkspaceSelectInput {
                available: Some(avail.clone()),
                explicit_workspace: Some(&explicit),
                session_default_root: Some(&session_def),
                ambiguous_session_roots: &amb,
                plugin_root: None,
                fallback_reason: "no roots",
                configured_default: r"D:\cfg_def",
                require_cwd: false,
            },
            &safe_proc,
        );
        assert_eq!(r_avail.path, avail);
        assert!(!r_avail.cwd_required);

        let r_exp = select_workspace_with_proc_cwd(
            WorkspaceSelectInput {
                available: None,
                explicit_workspace: Some(&explicit),
                session_default_root: Some(&session_def),
                ambiguous_session_roots: &amb,
                plugin_root: None,
                fallback_reason: "no roots",
                configured_default: r"D:\cfg_def",
                require_cwd: false,
            },
            &safe_proc,
        );
        assert_eq!(r_exp.path, explicit);
        assert!(!r_exp.cwd_required);

        let r_amb = select_workspace_with_proc_cwd(
            WorkspaceSelectInput {
                available: None,
                explicit_workspace: None,
                session_default_root: Some(&session_def),
                ambiguous_session_roots: &amb,
                plugin_root: None,
                fallback_reason: "no roots",
                configured_default: r"D:\cfg_def",
                require_cwd: false,
            },
            &safe_proc,
        );
        assert!(r_amb.cwd_required);
        assert!(!r_amb.configured);
        let reason = r_amb.fallback_reason.as_deref().unwrap_or("");
        assert!(reason.starts_with("Multiple workspaces are active on this shared MCP server ("));
        assert!(reason.contains(&avail.display().to_string()));
        assert!(reason.contains(&session_def.display().to_string()));

        let _ = std::fs::remove_dir_all(&base);
    }
}
