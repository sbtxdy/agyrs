//! Host Bash environment diagnostics, structured report formatting, and compact report projection.

mod format;

pub use super::doctor_probes::available_tool_names;

use super::ServerIdentity;
use super::doctor_probes::{
    BashDetectOutcome, BashProbeOutcome, BashProbeRunRequest, PostProbeChecks,
    PreparedChildEnvInfo, detect_bash_outcome, finalize_post_probe_checks, prepare_child_env,
    run_bash_probe, run_independent_host_checks,
};
use super::pwsh_which::diagnose_pwsh_command;
use super::system_checks::host_error_hint;
use crate::audit::{AuditDirCheck, audit_file_path};
use crate::env::{BashCandidate, missing_registry_path_entries_for_process};
use crate::exec::{PreflightError, check_windows_cwd, normalize_windows_cwd};
use crate::output::legacy_fallback_encoding_name;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::CWD_PROBE_TIMEOUT_MS;
use crate::shared::settings::active_setting_names;
use format::{HostReportMeta, format_host_doctor_report};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Canonical fixed order of tools inspected by host `doctor`.
pub const DOCTOR_TOOLS: [&str; 15] = [
    "git",
    "node",
    "npm",
    "pwsh.exe",
    "powershell.exe",
    "python",
    "python3",
    "find",
    "sort",
    "rg",
    "fd",
    "jq",
    "make",
    "curl",
    "ssh",
];

/// Shell selector for `doctor.which`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhichShell {
    Bash,
    Pwsh,
}

impl WhichShell {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Some(Self::Bash),
            "pwsh" => Some(Self::Pwsh),
            _ => None,
        }
    }
}

impl fmt::Display for WhichShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parameters for [`diagnose_host`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorQuery {
    pub cwd: Option<String>,
    pub which: Option<String>,
    pub which_shell: Option<WhichShell>,
}

/// Result of resolving a single program via `doctor.which`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhichLookup {
    pub name: String,
    pub shell: WhichShell,
    pub kind: Option<String>,
    pub selected_path: Option<String>,
    pub paths: Vec<String>,
}

/// Verification of Bash `$HOME` vs Windows `USERPROFILE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeEncodingCheck {
    pub shell_home: Option<String>,
    pub windows_path: Option<String>,
    pub directory_exists: Option<bool>,
    pub matches_userprofile: Option<bool>,
}

/// MSYS path conversion configuration seen by child shells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathConversionInfo {
    pub enabled: bool,
    #[serde(rename = "MSYS_NO_PATHCONV")]
    pub msys_no_pathconv: Option<String>,
    #[serde(rename = "MSYS2_ARG_CONV_EXCL")]
    pub msys2_arg_conv_excl: Option<String>,
}

/// Native Windows Job Object availability check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobObjectCheck {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Native Windows host diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsHostChecks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_object: Option<JobObjectCheck>,
    pub long_paths_enabled: Option<bool>,
}

/// Host vs Bash `PATH` snapshot included in non-compact `doctor` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPathInfo {
    pub host: String,
    pub bash: Option<String>,
}

/// Structured result of [`diagnose_host`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_stderr: Option<String>,
    pub server: ServerIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub which: Option<WhichLookup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<WindowsHostChecks>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<BashCandidate>>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_fallback_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_encoding: Option<HomeEncodingCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_settings: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_conversion: Option<PathConversionInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrubbed_credentials: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_tools: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_config: Option<BTreeMap<String, Option<String>>>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_git_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_directory: Option<AuditDirCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_path: Option<SearchPathInfo>,
    #[serde(skip)]
    pub cwd_timed_out: bool,
    #[serde(skip)]
    pub report: String,
}

impl DoctorReport {
    pub(super) fn minimal_error(
        code: Option<ErrorCode>,
        hint: Option<String>,
        cwd: String,
        warnings: Vec<String>,
        report: String,
    ) -> Self {
        Self {
            error_code: code,
            hint,
            cwd,
            warnings,
            report,
            ..Self::default()
        }
    }

    pub(super) fn cancelled(cwd: String, warnings: Vec<String>, message: &str) -> Self {
        Self::minimal_error(
            Some(ErrorCode::Cancelled),
            None,
            cwd,
            warnings,
            message.to_string(),
        )
    }

    pub(super) fn cwd_timeout(cwd: String, warnings: Vec<String>) -> Self {
        let hint =
            "Working directory lookup timed out. Pass an absolute Windows drive path or check the mapped drive."
                .to_string();
        let mut report = Self::minimal_error(
            Some(ErrorCode::CwdProbeTimeout),
            Some(hint.clone()),
            cwd,
            warnings,
            hint,
        );
        report.cwd_timed_out = true;
        report
    }
}

/// Diagnose the Windows host execution environment (Bash, PATH tools, Git config, WindowsApps
/// Python aliases, output fallback encoding, audit writability, and Windows Job Object support)
/// or perform a standalone PowerShell 7 `which` lookup.
pub async fn diagnose_host(
    query: DoctorQuery,
    default_cwd: Option<PathBuf>,
    cancel: CancellationToken,
) -> DoctorReport {
    match diagnose_host_pipeline(query, default_cwd, cancel).await {
        Ok(report) => report,
        Err(early) => *early,
    }
}

async fn resolve_host_cwd(
    query: &DoctorQuery,
    default_cwd: Option<&Path>,
    fallback_cwd: PathBuf,
    fallback_display: &str,
    cancel: &CancellationToken,
) -> Result<PathBuf, Box<DoctorReport>> {
    if cancel.is_cancelled() {
        return Err(Box::new(DoctorReport::cancelled(
            fallback_display.to_string(),
            Vec::new(),
            "Bash diagnosis cancelled.",
        )));
    }
    let map_preflight = |err: PreflightError, fallback: String| -> Box<DoctorReport> {
        Box::new(match err {
            PreflightError::Timeout => DoctorReport::cwd_timeout(fallback, Vec::new()),
            PreflightError::Cancelled => {
                DoctorReport::cancelled(fallback, Vec::new(), "Bash diagnosis cancelled.")
            }
            PreflightError::InvalidCwd { cwd, message, hint } => DoctorReport::minimal_error(
                Some(ErrorCode::InvalidCwd),
                Some(hint),
                cwd,
                Vec::new(),
                message,
            ),
        })
    };
    let candidate = match query.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        None => fallback_cwd,
        Some(raw) => normalize_windows_cwd(raw, default_cwd)
            .map_err(|e| map_preflight(e, raw.to_string()))?,
    };
    let candidate_display = candidate.to_string_lossy().into_owned();
    check_windows_cwd(
        &candidate,
        Duration::from_millis(CWD_PROBE_TIMEOUT_MS),
        cancel.clone(),
    )
    .await
    .map_err(|e| map_preflight(e, candidate_display))
}

fn assemble_host_report(
    detect: BashDetectOutcome,
    cwd_display: String,
    env_info: PreparedChildEnvInfo,
    probe: BashProbeOutcome,
    post: PostProbeChecks,
    warnings: Vec<String>,
) -> DoctorReport {
    let fallback_encoding = legacy_fallback_encoding_name();
    let active_settings: Vec<String> = active_setting_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let audit_log_path = audit_file_path().to_string_lossy().into_owned();
    let verified = probe.bash_version.is_some();
    let has_bash = detect.bash_path().is_some();

    let error_code = if !verified {
        Some(if has_bash {
            ErrorCode::BashProbeFailed
        } else {
            ErrorCode::BashNotFound
        })
    } else if probe.lookup.as_ref().is_some_and(|w| w.kind.is_none()) {
        Some(ErrorCode::ProgramNotFound)
    } else {
        None
    };
    let hint = error_code.and_then(host_error_hint).map(str::to_string);
    let git_path = probe.native_tools.get("git").cloned();

    let mut doc = DoctorReport {
        ok: error_code.is_none(),
        error_code,
        hint,
        probe_exit_code: probe.probe_exit_code,
        probe_timed_out: probe.probe_timed_out.then_some(true),
        which: probe.lookup,
        windows: post.windows,
        cwd: cwd_display,
        bash_version: probe.bash_version,
        legacy_fallback_encoding: Some(fallback_encoding),
        shell_cwd: probe.shell_cwd,
        home_encoding: probe.home_encoding,
        active_settings: Some(active_settings),
        path_conversion: Some(env_info.path_conversion),
        scrubbed_credentials: Some(env_info.scrubbed_credentials),
        git_path,
        native_tools: Some(probe.native_tools),
        available_tools: Some(post.available_tools),
        git_config: Some(probe.git_config),
        warnings,
        audit_directory: Some(post.audit_directory),
        audit_path: Some(audit_log_path),
        search_path: Some(SearchPathInfo {
            host: env_info.host_path_env,
            bash: probe.bash_search_path,
        }),
        ..DoctorReport::default()
    };

    let (env_value, env_valid, env_directory) = match detect {
        BashDetectOutcome::Found(det) => {
            doc.bash_path = Some(det.path.to_string_lossy().into_owned());
            doc.candidates = Some(det.candidates);
            doc.incomplete = Some(det.incomplete);
            doc.source = det.source;
            doc.host_git_path = det.git_path.map(|p| p.to_string_lossy().into_owned());
            (det.env_value, det.env_valid, det.env_directory)
        }
        BashDetectOutcome::NotFound {
            candidates,
            env_value,
            env_directory,
            git_path,
        } => {
            doc.candidates = Some(candidates);
            doc.incomplete = Some(false);
            doc.host_git_path = git_path.map(|p| p.to_string_lossy().into_owned());
            (env_value, false, env_directory)
        }
    };

    doc.report = format_host_doctor_report(
        &doc,
        &HostReportMeta {
            env_value: env_value.as_deref(),
            env_valid,
            env_directory,
            probe_output: probe.probe_ran.then_some((
                probe.probe_remaining_stdout.as_str(),
                probe.probe_stderr.as_str(),
            )),
        },
    );
    doc
}

const REGISTRY_PATH_WARNING_PREVIEW_LIMIT: usize = 3;

fn format_registry_path_warning(missing: &[String]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let preview = if missing.len() <= REGISTRY_PATH_WARNING_PREVIEW_LIMIT {
        missing.join(", ")
    } else {
        let head = missing[..REGISTRY_PATH_WARNING_PREVIEW_LIMIT].join(", ");
        let extra = missing.len() - REGISTRY_PATH_WARNING_PREVIEW_LIMIT;
        format!("{head}, ... (+{extra} more)")
    };
    let count = missing.len();
    let noun = if count == 1 { "entry" } else { "entries" };
    Some(format!(
        "Host process PATH is missing {count} Windows registry Path {noun} ({preview}); child processes append them automatically, and restarting the host client syncs the process environment."
    ))
}

async fn diagnose_host_pipeline(
    query: DoctorQuery,
    default_cwd: Option<PathBuf>,
    cancel: CancellationToken,
) -> Result<DoctorReport, Box<DoctorReport>> {
    let fallback_cwd = default_cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\")));
    let fallback_display = fallback_cwd.to_string_lossy().into_owned();
    let mut warnings: Vec<String> = Vec::new();

    let cwd_path = resolve_host_cwd(
        &query,
        default_cwd.as_deref(),
        fallback_cwd,
        &fallback_display,
        &cancel,
    )
    .await?;
    let cwd_display = cwd_path.to_string_lossy().into_owned();
    let missing_registry_paths = missing_registry_path_entries_for_process(true);
    if let Some(warning) = format_registry_path_warning(&missing_registry_paths) {
        warnings.push(warning);
    }

    if query.which_shell == Some(WhichShell::Pwsh) {
        let which_name = query.which.as_deref().unwrap_or("");
        return Ok(diagnose_pwsh_command(which_name, &cwd_path, warnings, &cancel).await);
    }

    let detect = detect_bash_outcome(&cwd_display, &cancel).await?;
    let child_env =
        prepare_child_env(&detect, &missing_registry_paths, &cwd_display, &cancel).await?;
    let git_path = detect.detection().and_then(|d| d.git_path.as_deref());
    let version_probe_env = child_env.vars.clone();
    let (probe_res, independent_res, acp_warning) = tokio::join!(
        run_bash_probe(
            BashProbeRunRequest {
                bash_path: detect.bash_path(),
                git_path,
                cwd_path: &cwd_path,
                cwd_display: &cwd_display,
                which: query.which.as_deref(),
                env_vars: child_env.vars,
            },
            &mut warnings,
            &cancel,
        ),
        run_independent_host_checks(&cwd_display, &cancel),
        super::doctor_probes::eager_loading_warning(&version_probe_env, &cancel),
    );
    let probe = probe_res?;
    let independent = independent_res?;
    warnings.extend(acp_warning);
    let post = finalize_post_probe_checks(
        &probe.native_tools,
        &child_env.info.host_path_env,
        independent,
        &cwd_display,
        &mut warnings,
        &cancel,
    )
    .await?;

    Ok(assemble_host_report(
        detect,
        cwd_display,
        child_env.info,
        probe,
        post,
        warnings,
    ))
}

/// Project a healthy `doctor` JSON payload to its compact wire form while leaving failed reports intact.
pub fn compact_doctor_value(val: Value) -> Value {
    crate::shared::present::compact_doctor_json(val)
}

#[cfg(test)]
mod cwd_timeout_tests {
    use super::{DoctorReport, ErrorCode};

    #[test]
    fn cwd_timeout_report_sets_error_code_and_serializes_for_json() {
        let report = DoctorReport::cwd_timeout(r"Z:\offline".to_string(), Vec::new());
        assert!(!report.ok);
        assert!(report.cwd_timed_out);
        assert_eq!(report.error_code, Some(ErrorCode::CwdProbeTimeout));
        assert!(
            report
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("timed out"))
        );

        let val = serde_json::to_value(&report).unwrap();
        assert_eq!(val["ok"], serde_json::json!(false));
        assert_eq!(val["error_code"], serde_json::json!("CWD_PROBE_TIMEOUT"));
    }
}

#[cfg(test)]
#[path = "doctor_tests.rs"]
mod tests;
