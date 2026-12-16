//! Read the installed plugin configuration before probing for the ACP eager-loading issue.

use super::run_native_probe_cmd;
use crate::diag::{BlockingOutcome, run_blocking_cancellable};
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

fn config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().skip(1).take(2) {
        if dir.join("plugin.json").is_file() {
            return Some(dir.join("mcp_config.json"));
        }
    }
    Some(
        PathBuf::from(std::env::var_os("USERPROFILE")?)
            .join(".gemini/config/plugins/agyrs/mcp_config.json"),
    )
}

fn agy_for_eager_install() -> Option<PathBuf> {
    let config = agyrs_core::git::read_bounded_utf8_file(&config_path()?, 256 * 1024)?;
    if !has_eager_tools(&config) {
        return None;
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("agy.exe"))
        .find(|exe| exe.is_file())
}

fn version_warning(output: &str) -> Option<String> {
    let version = output.trim().strip_prefix('v').unwrap_or(output.trim());
    let mut parts = version.split('.');
    let tuple = (
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
    );
    (parts.next().is_none() && tuple >= (1, 5, 25)).then(|| format!(
        "Antigravity CLI {version} and eager tools detected. If ACP reports a tool is not enabled, run pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ToolLoading lazy and start a new host session."
    ))
}

pub(in crate::diag) async fn eager_loading_warning(
    env: &[(String, String)],
    cancel: &CancellationToken,
) -> Option<String> {
    let budget = Duration::from_millis(1000);
    let BlockingOutcome::Done(Ok(Some(agy))) =
        run_blocking_cancellable(cancel, Some(budget), agy_for_eager_install).await
    else {
        return None;
    };
    let cwd: &Path = agy.parent()?;
    let (output, _) = run_native_probe_cmd(&agy, &["--version"], cwd, env, budget, cancel)
        .await
        .ok()?;
    version_warning(output.as_deref()?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(version_warning("1.5.24").is_none());
        assert!(version_warning("unavailable").is_none());
        assert!(
            version_warning("v1.5.25\r\n")
                .unwrap()
                .contains("-HostTarget Antigravity -ToolLoading lazy")
        );
        assert!(version_warning("1.10.0").is_some());
    }
}
