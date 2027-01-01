//! Read the installed plugin configuration before probing for the ACP eager-loading issue.

use super::run_native_probe_cmd;
use crate::diag::{BlockingOutcome, run_blocking_cancellable};
use agyrs_core::{git::read_bounded_utf8_file, paths::is_same_dir};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn has_eager_tools(config: &str) -> bool {
    serde_json::from_str::<Value>(config.trim_start_matches('\u{feff}'))
        .ok()
        .is_some_and(|doc| {
            doc.pointer("/mcpServers/agyrs/tools")
                .and_then(Value::as_object)
                .is_some_and(|tools| tools.values().any(|tool| tool["eager"] == true))
        })
}

enum ConfigOrigin {
    Desktop,
    Installed,
    Unconfirmed,
}

struct CheckedConfig {
    path: PathBuf,
    origin: ConfigOrigin,
}

fn config_path(exe: &Path, home: Option<&Path>) -> Option<CheckedConfig> {
    let desktop = home.filter(|p| p.is_absolute()).map(|p| {
        p.join(".gemini")
            .join("config")
            .join("plugins")
            .join("agyrs")
    });
    let dir = exe
        .ancestors()
        .skip(1)
        .take(2)
        .find(|dir| dir.join("plugin.json").is_file())
        .or(desktop.as_deref())?;
    let path = dir.join("mcp_config.json");
    let manifest = dir.join("plugin.json");
    // A neighboring plugin.json can belong to a different package. Never
    // construct a sync command from an unconfirmed path or from MCP JSON.
    let origin = if desktop.as_deref().is_some_and(|d| is_same_dir(dir, d)) {
        ConfigOrigin::Desktop
    } else if desktop.is_some()
        && dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && manifest.symlink_metadata().is_ok_and(|m| m.is_file())
        && path.symlink_metadata().is_ok_and(|m| m.is_file())
        && read_bounded_utf8_file(&manifest, 64 * 1024)
            .and_then(|text| {
                serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
            })
            .is_some_and(|doc| doc["name"] == "agyrs")
    {
        ConfigOrigin::Installed
    } else {
        ConfigOrigin::Unconfirmed
    };
    Some(CheckedConfig { path, origin })
}

fn agy_for_eager_install() -> Option<(PathBuf, CheckedConfig)> {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let checked = config_path(&std::env::current_exe().ok()?, home.as_deref())?;
    let config = read_bounded_utf8_file(&checked.path, 256 * 1024)?;
    if !has_eager_tools(&config) {
        return None;
    }
    let agy = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("agy.exe"))
        .find(|exe| exe.is_file())?;
    Some((agy, checked))
}

fn plugin_dir_arg(dir: &Path) -> Option<String> {
    let mut arg = String::from(" -PluginDir '");
    for ch in dir.to_str()?.chars() {
        if ch.is_control() {
            return None;
        }
        // PowerShell also recognizes typographic single quotes as delimiters.
        if matches!(ch, '\'' | '\u{2018}'..='\u{201b}') {
            arg.push(ch);
        }
        arg.push(ch);
    }
    arg.push('\'');
    Some(arg)
}

fn version_warning(output: &str, checked: &CheckedConfig) -> Option<String> {
    let version = output.trim().strip_prefix('v').unwrap_or(output.trim());
    let mut parts = version.split('.');
    let tuple = (
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
    );
    if parts.next().is_some() || tuple < (1, 5, 25) {
        return None;
    }
    let mut warning = format!(
        "Antigravity CLI {version} detected eager tools in {}.",
        checked.path.display()
    );
    let arg = match checked.origin {
        ConfigOrigin::Desktop => {
            warning.push_str(" Only the default desktop configuration was checked. A separate ACP installation may differ.");
            Some(String::new())
        }
        ConfigOrigin::Installed => checked.path.parent().and_then(plugin_dir_arg),
        ConfigOrigin::Unconfirmed => None,
    };
    if let Some(arg) = arg {
        warning.push_str(&format!(
            " If ACP uses this file and reports a tool is not enabled, run the following command and start a new host session. From a release ZIP without Node.js, append -HostTarget Antigravity for basic checks.\npwsh -File scripts/sync-plugin.ps1 -ToolLoading lazy{arg}"
        ));
    } else {
        warning.push_str(" Only this file was checked. Confirm the ACP plugin directory before changing tool loading.");
    }
    Some(warning)
}

pub(in crate::diag) async fn eager_loading_warning(
    env: &[(String, String)],
    cancel: &CancellationToken,
) -> Option<String> {
    let budget = Duration::from_millis(1000);
    let BlockingOutcome::Done(Ok(Some((agy, checked)))) =
        run_blocking_cancellable(cancel, Some(budget), agy_for_eager_install).await
    else {
        return None;
    };
    let cwd: &Path = agy.parent()?;
    let (output, _) = run_native_probe_cmd(&agy, &["--version"], cwd, env, budget, cancel)
        .await
        .ok()?;
    version_warning(output.as_deref()?, &checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_warning_distinguishes_the_checked_file_from_independent_acp() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let exe = home.join("build").join("bin").join("agyrs.exe");
        let config = config_path(&exe, Some(&home)).unwrap();
        let warning = version_warning("1.6.4", &config).unwrap();
        assert_eq!(
            config.path,
            home.join(".gemini/config/plugins/agyrs/mcp_config.json")
        );
        assert!(
            warning.contains(&config.path.display().to_string()),
            "{warning}"
        );
        assert!(
            warning.contains("desktop") && warning.contains("separate ACP"),
            "{warning}"
        );
        assert!(!warning.contains("-PluginDir"));
        assert!(warning.contains("-HostTarget Antigravity"));
    }

    #[test]
    fn uses_the_confirmed_installation_and_escapes_powershell_quotes() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let root = home.join("单独 ACP 'O’Neil $env");
        let exe = root.join("bin").join("agyrs.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let config = root.join("mcp_config.json");
        std::fs::write(&config, "{}").unwrap();
        let manifest = root.join("plugin.json");
        for name in ["other", "agyrs"] {
            std::fs::write(&manifest, serde_json::json!({"name":name}).to_string()).unwrap();
            let checked = config_path(&exe, Some(&home)).unwrap();
            assert_eq!(checked.path, config);
            let warning = version_warning("v1.6.4", &checked).unwrap();
            if name == "agyrs" {
                assert!(
                    warning.contains("-PluginDir '")
                        && warning.ends_with("单独 ACP ''O’’Neil $env'"),
                    "{warning}"
                );
            } else {
                assert!(
                    warning.contains("Only this file") && !warning.contains("sync-plugin.ps1"),
                    "{warning}"
                );
            }
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn warns_only_for_explicit_eager_tools_and_supported_versions() {
        assert!(has_eager_tools(
            r#"{"mcpServers":{"agyrs":{"tools":{"exec":{"eager":true}}}}}"#
        ));
        assert!(!has_eager_tools(
            r#"{"mcpServers":{"agyrs":{"args":["--eager-tools","none"]}}}"#
        ));
        assert!(!has_eager_tools(
            r#"{"mcpServers":{"other":{"tools":{"exec":{"eager":true}}}}}"#
        ));
        assert!(has_eager_tools(concat!(
            "\u{feff}",
            r#"{"mcpServers":{"agyrs":{"tools":{"exec":{"eager":true}}}}}"#
        )));
        let checked = CheckedConfig {
            path: "mcp_config.json".into(),
            origin: ConfigOrigin::Desktop,
        };
        assert!(version_warning("1.5.24", &checked).is_none());
        assert!(version_warning("unavailable", &checked).is_none());
        assert!(
            version_warning("v1.5.25\r\n", &checked)
                .unwrap()
                .ends_with("pwsh -File scripts/sync-plugin.ps1 -ToolLoading lazy")
        );
        assert!(version_warning("1.10.0", &checked).is_some());
    }
}
