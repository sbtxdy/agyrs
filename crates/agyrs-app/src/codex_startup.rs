//! Establish the shared Codex hook and MCP environment before runtime and child startup.

use agyrs_core::limits::{HostKind, HostProfile};
use agyrs_win32::win32::set_startup_env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub(super) fn configure(command: Option<&str>) {
    let codex_mcp = matches!(command, None | Some("mcp"))
        && HostProfile::environment_override()
            .is_some_and(|profile| profile.kind == HostKind::Codex);
    if command != Some("hook-codex") && !codex_mcp {
        return;
    }

    set_startup_env("AGYRS_HOST_PROFILE", OsStr::new("codex"));
    configure_directories(|name| std::env::var_os(name), set_startup_env);
    if let Some(session) = agyrs_edits::environment_session_id() {
        set_startup_env("AGYRS_SESSION_ID", OsStr::new(&session));
    }
}

fn default_directory(
    get: &impl Fn(&str) -> Option<OsString>,
    name: &str,
    leaf: &str,
) -> Option<PathBuf> {
    if get(name).is_some_and(|path| Path::new(&path).is_absolute()) {
        return None;
    }
    let local = PathBuf::from(get("LOCALAPPDATA")?);
    local
        .is_absolute()
        .then(|| local.join("agyrs-codex").join(leaf))
}

pub(super) fn ipc_directory() -> Option<PathBuf> {
    default_directory(
        &|name| std::env::var_os(name),
        agyrs_mcp::ipc::ENV_IPC_DIR,
        "ipc",
    )
    .or_else(agyrs_mcp::ipc::resolve_ipc_runtime_dir)
}

fn configure_directories(
    get: impl Fn(&str) -> Option<OsString>,
    mut set: impl FnMut(&str, &OsStr),
) {
    // Both processes must agree even when the host also supplies its own PLUGIN_DATA.
    for (name, leaf) in [("AGYRS_IPC_DIR", "ipc"), ("AGYRS_PLUGIN_DATA", "data")] {
        if let Some(path) = default_directory(&get, name, leaf) {
            set(name, path.as_os_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn codex_defaults_ignore_relative_paths_and_host_plugin_data() {
        let mut overrides = BTreeMap::new();
        let get = |name: &str| match name {
            "LOCALAPPDATA" => Some(OsString::from(r"C:\用户 甲\Local")),
            "PLUGIN_DATA" => Some(OsString::from(r"D:\host")),
            "AGYRS_IPC_DIR" => Some(OsString::from("relative")),
            _ => None,
        };
        configure_directories(get, |key, value| {
            overrides.insert(key.to_owned(), PathBuf::from(value));
        });
        let base = Path::new(r"C:\用户 甲\Local\agyrs-codex");
        assert_eq!(overrides["AGYRS_IPC_DIR"], base.join("ipc"));
        assert_eq!(overrides["AGYRS_PLUGIN_DATA"], base.join("data"));

        configure_directories(
            |_| Some(OsString::from("relative")),
            |key, _| panic!("derived {key} from a relative LOCALAPPDATA"),
        );
    }

    #[test]
    fn hook_sandbox_preserves_each_explicit_directory_independently() {
        let sandbox = std::env::temp_dir().join("agyrs-hook 临时目录");
        let local = sandbox.join("localappdata");
        let ipc = sandbox.join("ipc");
        let data = sandbox.join("plugin-data");
        for (has_ipc, has_data) in [(true, true), (true, false), (false, true)] {
            let get = |name: &str| match name {
                "LOCALAPPDATA" => Some(local.clone().into_os_string()),
                "AGYRS_IPC_DIR" if has_ipc => Some(ipc.clone().into_os_string()),
                "AGYRS_PLUGIN_DATA" if has_data => Some(data.clone().into_os_string()),
                "PLUGIN_DATA" => Some(data.clone().into_os_string()),
                _ => None,
            };
            let mut defaults = BTreeMap::new();
            configure_directories(get, |key, value| {
                defaults.insert(key.to_owned(), PathBuf::from(value));
            });
            let root = local.join("agyrs-codex");
            assert_eq!(
                defaults.get("AGYRS_IPC_DIR"),
                (!has_ipc).then(|| root.join("ipc")).as_ref()
            );
            assert_eq!(
                defaults.get("AGYRS_PLUGIN_DATA"),
                (!has_data).then(|| root.join("data")).as_ref()
            );
        }
    }
}
