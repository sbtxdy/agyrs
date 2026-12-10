//! Workspace selection priority chain and unsafe fallback CWD guard.

use crate::session::WorkspaceDefault;
use crate::shared::win_path::{has_drive_root_prefix, is_bare_drive, is_network_path};
use agyrs_core::paths::detect_unsafe_fallback_cwd;
use std::path::{Path, PathBuf};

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
}
