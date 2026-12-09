//! Human-readable text report formatting for host `doctor` diagnostics.

use super::{DOCTOR_TOOLS, DoctorReport};
use crate::env::GIT_FOR_WINDOWS_URL;

pub(super) struct HostReportMeta<'a> {
    pub(super) env_value: Option<&'a str>,
    pub(super) env_valid: bool,
    pub(super) env_directory: bool,
    pub(super) probe_output: Option<(&'a str, &'a str)>,
}

pub(super) fn format_host_doctor_report(doc: &DoctorReport, meta: &HostReportMeta<'_>) -> String {
    let verified = doc.bash_version.is_some();
    let candidates = doc.candidates.as_deref().unwrap_or(&[]);
    let mut lines = vec![
        "agyrs doctor".to_string(),
        format!(
            "platform : {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        format!("version  : {}", doc.server.package_version),
        format!(
            "plugin   : {}",
            doc.server.plugin_version.as_deref().unwrap_or("unknown")
        ),
        format!(
            "build    : {} (dirty={}, profile={})",
            doc.server.git_sha.as_deref().unwrap_or("unknown"),
            doc.server
                .git_dirty
                .map_or("unknown", |d| if d { "true" } else { "false" }),
            doc.server.build_profile.as_deref().unwrap_or("unknown"),
        ),
        format!("execPath : {}", doc.server.entry),
        format!("cwd      : {}", doc.cwd),
        String::new(),
    ];

    let env_unchecked = candidates.iter().any(|c| {
        matches!(c.label.as_str(), "AGYRS_BASH env" | "AGYRS_SHELL_BASH env") && c.incomplete
    });
    let env_line = match meta.env_value {
        Some(val) => {
            let state = if meta.env_valid {
                if verified {
                    " (valid)"
                } else {
                    " (INVALID: Bash probe failed)"
                }
            } else if env_unchecked {
                " (not checked: timed out)"
            } else if meta.env_directory {
                " (INVALID: this is a directory, not bash.exe)"
            } else {
                " (INVALID: file not found)"
            };
            format!("{val}{state}")
        }
        None => "(unset)".to_string(),
    };
    lines.push(format!("AGYRS_BASH : {env_line}"));
    match doc.bash_path.as_deref() {
        Some(p) => {
            let prefix = if verified { "FOUND" } else { "UNVERIFIED" };
            lines.push(format!("bash         : {prefix} {p}"));
            if let Some(src) = doc.source.as_deref() {
                lines.push(format!("bash source  : {src}"));
            }
        }
        None => lines.push("bash         : NOT FOUND".to_string()),
    }
    lines.push(format!(
        "output fallback: {}",
        doc.legacy_fallback_encoding.as_deref().unwrap_or("")
    ));
    if let Some(win) = doc.windows.as_ref() {
        let status = match win.long_paths_enabled {
            Some(true) => "enabled",
            Some(false) => "disabled (260-char MAX_PATH limit)",
            None => "not configured (260-char MAX_PATH limit)",
        };
        lines.push(format!("long paths   : {status}"));
    }
    lines.push(format!(
        "host git     : {}",
        doc.host_git_path.as_deref().unwrap_or("NOT FOUND")
    ));
    lines.push(format!(
        "audit log    : {}",
        doc.audit_path.as_deref().unwrap_or("")
    ));
    let active_settings = doc.active_settings.as_deref().unwrap_or(&[]);
    lines.push(format!(
        "settings     : {}",
        if active_settings.is_empty() {
            "(none)".to_string()
        } else {
            active_settings.join(", ")
        }
    ));
    let pathconv = doc.path_conversion.as_ref();
    lines.push(format!(
        "MSYS_NO_PATHCONV: {}",
        pathconv
            .and_then(|p| p.msys_no_pathconv.as_deref())
            .unwrap_or("(unset)")
    ));
    lines.push(format!(
        "MSYS2_ARG_CONV_EXCL: {}",
        pathconv
            .and_then(|p| p.msys2_arg_conv_excl.as_deref())
            .unwrap_or("(unset)")
    ));
    if let Some(scrubbed) = doc.scrubbed_credentials.as_deref()
        && !scrubbed.is_empty()
    {
        lines.push(format!(
            "scrubbed credential names: {}",
            scrubbed.join(", ")
        ));
    }
    for &name in &DOCTOR_TOOLS {
        let val = doc
            .native_tools
            .as_ref()
            .and_then(|m| m.get(name))
            .map(String::as_str)
            .unwrap_or(if verified { "not found" } else { "not checked" });
        lines.push(format!("{name:<13}: {val}"));
    }
    if let Some(git_cfg) = doc.git_config.as_ref() {
        for (key, value) in git_cfg {
            let shown = value.as_deref().unwrap_or(if verified {
                "(unset or unavailable)"
            } else {
                "not checked"
            });
            lines.push(format!("{key:<13}: {shown}"));
        }
    }
    if let Some(lookup) = doc.which.as_ref() {
        lines.push(format!(
            "which {}: {}",
            lookup.name,
            lookup
                .kind
                .as_deref()
                .unwrap_or(if verified { "not found" } else { "not checked" })
        ));
        for path in &lookup.paths {
            lines.push(format!("  {path}"));
        }
    }
    for warning in &doc.warnings {
        lines.push(format!("warning      : {warning}"));
    }
    if let Some((out_s, err_s)) = meta.probe_output {
        let combined = [out_s.trim(), err_s.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if verified {
            lines.push(format!("probe        : {combined}"));
        } else {
            let detail = if doc.probe_timed_out == Some(true) {
                "timed out".to_string()
            } else {
                format!("exit code {}", doc.probe_exit_code.unwrap_or(-1))
            };
            lines.push(format!(
                "probe        : FAILED ({detail}); the executable did not confirm a Bash version."
            ));
            if !combined.is_empty() {
                lines.push(combined);
            }
        }
    }
    lines.push(String::new());
    lines.push("candidate scan:".to_string());
    if doc.incomplete == Some(true) {
        lines.push("  Some candidate paths did not finish within the probe budget.".to_string());
    }
    for c in candidates {
        let state = if c.resolved.is_some() {
            "ok  "
        } else if c.incomplete {
            "timeout"
        } else {
            "miss"
        };
        let suffix = c
            .resolved
            .as_ref()
            .map(|r| r.to_string_lossy().into_owned())
            .filter(|r| r != &c.label)
            .map(|r| format!("  -> {r}"))
            .unwrap_or_default();
        lines.push(format!("  [{state}] {}{suffix}", c.label));
    }
    if !verified {
        lines.push(String::new());
        lines.push("HOW TO FIX:".to_string());
        lines.push(format!(
            "  1. Install Git for Windows: {GIT_FOR_WINDOWS_URL}"
        ));
        lines.push(
            "  2. Or set AGYRS_BASH to your bash.exe path, then restart the MCP server."
                .to_string(),
        );
    }
    lines.join("\n")
}
