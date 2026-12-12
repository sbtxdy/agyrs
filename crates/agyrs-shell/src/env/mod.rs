//! Tier 2 Windows host environment discovery, child environment construction and POSIX quoting.

mod child_env;
mod detect;
mod path_cache;
mod path_stat;
mod registry_path;
mod windows_tools;

pub use child_env::{
    BuiltEnv, COMMAND_SCRIPT_ENV, COMMAND_SOURCE_ENV, build_child_env, build_child_env_from,
    merge_extra_env_case_insensitive,
};
pub use detect::{
    BashCandidate, BashDetection, DetectError, GIT_FOR_WINDOWS_URL, MSYS_SUBDIRS,
    PythonAliasStatus, RuntimeKind, detect_bash, detect_pwsh, detect_python, direct_git_bash,
    find_in_path, has_windowsapps_on_path, inspect_windowsapps_python_alias,
    invalidate_runtime_by_path, is_git_bin_bash_wrapper, is_windowsapps_dir, is_wsl_bash_path,
};
pub(crate) use path_cache::is_bare_versioned_name;
pub use path_cache::{
    DirectResolveMode, DirectTarget, invalidate_direct_exec_path, resolve_direct_target,
};
pub use path_stat::{PathKindInfo, StatError, filesystem_root, is_network_path, shared_stat_info};
pub use registry_path::{
    append_path_entries, cached_registry_paths, collect_process_path_entries,
    effective_process_path, missing_registry_path_entries,
    missing_registry_path_entries_for_process,
};
pub use windows_tools::{cmd_executable_from, system_tool, system32_dir, windows_root};

/// Single-quote a value for safe POSIX `sh` / Bash argv embedding (`'` -> `'\''`).
pub fn bash_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_plain_empty_and_special_bash_strings() {
        assert_eq!(bash_single_quote(""), "''");
        assert_eq!(bash_single_quote("hello"), "'hello'");
        assert_eq!(bash_single_quote("a b\tc"), "'a b\tc'");
        assert_eq!(bash_single_quote("it's"), "'it'\\''s'");
        assert_eq!(bash_single_quote("'''"), "''\\'''\\'''\\'''");
        assert_eq!(
            bash_single_quote("$HOME `id` \"x\" \\n"),
            "'$HOME `id` \"x\" \\n'"
        );
        assert_eq!(bash_single_quote("中文'路径"), "'中文'\\''路径'");
    }
}
