//! WSL 2 distribution, working directory, mount, interop, systemd, and tool diagnostics.

use super::ServerIdentity;
use crate::env::{WslError, WslProbeResult, probe_wsl};
use crate::exec::{PreflightError, check_windows_cwd, normalize_windows_cwd, normalize_wsl_cwd};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{CWD_PROBE_TIMEOUT_MS, DEFAULT_PROBE_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Detailed WSL 2 runtime environment block returned inside [`WslDoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDoctorDetails {
    pub executable: String,
    pub distro: String,
    pub cwd: String,
    pub home: Option<String>,
    pub mount_root: Option<String>,
    pub version: Option<String>,
    pub generation: u8,
    pub kernel: String,
    pub drives: BTreeMap<String, String>,
    pub interop: bool,
    pub systemd_user: String,
    pub cgroup_version: u8,
    pub tools: BTreeMap<String, Option<String>>,
}

/// Structured result of [`diagnose_wsl`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDoctorReport {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wsl: Option<WslDoctorDetails>,
    pub server: ServerIdentity,
    #[serde(skip)]
    pub cwd_timed_out: bool,
    #[serde(skip)]
    pub report: String,
}

impl WslDoctorReport {
    fn cancelled() -> Self {
        Self {
            error_code: Some(ErrorCode::Cancelled),
            report: "WSL diagnosis cancelled.".to_string(),
            ..Self::default()
        }
    }

    fn cwd_timeout() -> Self {
        let hint =
            "Working directory lookup timed out. Pass an absolute Windows drive path or check the mapped drive."
                .to_string();
        Self {
            error_code: Some(ErrorCode::CwdProbeTimeout),
            hint: Some(hint.clone()),
            cwd_timed_out: true,
            report: hint,
            ..Self::default()
        }
    }

    fn preflight_failure(err: PreflightError) -> Self {
        let code = err.error_code();
        let hint = err.hint().to_string();
        let detail = err.to_string();
        let report = format!("WSL diagnosis failed ({code})\n{detail}\n{hint}");
        Self {
            error_code: Some(code),
            hint: Some(hint),
            stderr: Some(detail),
            report,
            ..Self::default()
        }
    }
}

fn build_wsl_success_report(res: WslProbeResult) -> WslDoctorReport {
    let Some(doc) = res.doctor else {
        let msg = "WSL probe completed without diagnostic metadata.".to_string();
        return WslDoctorReport {
            error_code: Some(ErrorCode::WslUnavailable),
            hint: Some(msg.clone()),
            stderr: Some(msg.clone()),
            report: msg,
            ..WslDoctorReport::default()
        };
    };
    let details = WslDoctorDetails {
        executable: res.executable.to_string_lossy().into_owned(),
        distro: res.context.distro,
        cwd: res.context.linux_cwd,
        home: res.context.home,
        mount_root: res.context.mount_root,
        version: doc.wsl_version,
        generation: 2,
        kernel: doc.kernel,
        drives: doc.drives,
        interop: doc.interop,
        systemd_user: doc.systemd_user,
        cgroup_version: doc.cgroup_version,
        tools: doc.tools,
    };
    let drives_json = serde_json::to_string(&details.drives).unwrap_or_else(|_| "{}".to_string());
    let mut report_lines = vec![
        format!(
            "WSL {} / {} (WSL {})",
            details.version.as_deref().unwrap_or(""),
            details.distro,
            details.generation
        ),
        format!("cwd: {}", details.cwd),
        format!("Windows drive mounts: {drives_json}"),
        format!("Interop: {}", details.interop),
        format!(
            "systemd user manager: {}, cgroup v{}",
            details.systemd_user, details.cgroup_version
        ),
    ];
    for (name, path) in &details.tools {
        report_lines.push(format!(
            "{name}: {}",
            path.as_deref().unwrap_or("not found")
        ));
    }
    WslDoctorReport {
        ok: true,
        wsl: Some(details),
        report: report_lines.join("\n"),
        ..WslDoctorReport::default()
    }
}

fn build_wsl_error_report(err: WslError) -> WslDoctorReport {
    if err.error_code == ErrorCode::Cancelled {
        return WslDoctorReport::cancelled();
    }
    let mut report_lines = vec![format!("WSL diagnosis failed ({})", err.error_code)];
    if let Some(ref detail) = err.detail
        && !detail.is_empty()
    {
        report_lines.push(detail.clone());
    }
    if err.detail.as_deref() != Some(err.hint.as_str()) && !err.hint.is_empty() {
        report_lines.push(err.hint.clone());
    }
    WslDoctorReport {
        error_code: Some(err.error_code),
        hint: (!err.hint.is_empty()).then_some(err.hint),
        stderr: err.detail,
        report: report_lines.join("\n"),
        ..WslDoctorReport::default()
    }
}

/// Diagnose the configured or default WSL 2 distribution, Linux working directory, Windows drive
/// mounts, interop, systemd user manager, cgroup version, and Linux CLI tools.
pub async fn diagnose_wsl(
    cwd: Option<&str>,
    default_cwd: Option<&Path>,
    cancel: CancellationToken,
) -> WslDoctorReport {
    if cancel.is_cancelled() {
        return WslDoctorReport::cancelled();
    }

    let raw_cwd = match cwd {
        Some(explicit) => explicit.to_string(),
        None => default_cwd
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from(r"C:\"))
                    .to_string_lossy()
                    .into_owned()
            }),
    };

    let trimmed_start = raw_cwd.trim_start();
    let is_linux_or_tilde = trimmed_start.starts_with('/')
        || trimmed_start == "~"
        || trimmed_start.starts_with("~/")
        || trimmed_start.starts_with("~\\");

    let candidate_cwd = if is_linux_or_tilde {
        raw_cwd.clone()
    } else {
        match normalize_windows_cwd(&raw_cwd, default_cwd) {
            Ok(resolved) => resolved.to_string_lossy().into_owned(),
            Err(err) => return WslDoctorReport::preflight_failure(err),
        }
    };

    let normalized_cwd = match normalize_wsl_cwd(&candidate_cwd) {
        Ok(valid) => valid,
        Err(err) => return WslDoctorReport::preflight_failure(err),
    };

    if !is_linux_or_tilde {
        match check_windows_cwd(
            Path::new(&normalized_cwd),
            Duration::from_millis(CWD_PROBE_TIMEOUT_MS),
            cancel.clone(),
        )
        .await
        {
            Ok(_) => {}
            Err(PreflightError::Timeout) => return WslDoctorReport::cwd_timeout(),
            Err(PreflightError::Cancelled) => return WslDoctorReport::cancelled(),
            Err(err) => return WslDoctorReport::preflight_failure(err),
        }
    }

    match probe_wsl(
        &normalized_cwd,
        true,
        Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
        cancel,
    )
    .await
    {
        Ok(res) => build_wsl_success_report(res),
        Err(err) => build_wsl_error_report(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_doctor_cwd_timeout_sets_error_code_and_serializes_for_json() {
        let report = WslDoctorReport::cwd_timeout();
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

    #[tokio::test]
    async fn diagnose_wsl_rejects_invalid_cwd_without_launching_wsl() {
        let report = diagnose_wsl(Some("~/project"), None, CancellationToken::new()).await;
        assert!(!report.ok);
        assert_eq!(report.error_code, Some(ErrorCode::InvalidCwd));
        assert!(report.hint.is_some());
        assert!(report.wsl.is_none());

        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let cancelled = diagnose_wsl(None, None, pre_cancel).await;
        assert!(!cancelled.ok);
        assert_eq!(cancelled.error_code, Some(ErrorCode::Cancelled));
    }

    #[test]
    fn wsl_doctor_reports_structured_failures_and_probe_ignores_custom_drvfs_bind_mounts() {
        use crate::env::{WslContext, WslDistroRow, select_wsl_distro};

        // 1. No WSL 2 distro registered.
        let no_distro_err = select_wsl_distro(&[], None).unwrap_err();
        let no_distro = build_wsl_error_report(no_distro_err);
        assert!(!no_distro.ok);
        assert_eq!(no_distro.error_code, Some(ErrorCode::WslDistroNotFound));
        assert!(
            no_distro
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("WSL 2"))
        );
        assert!(no_distro.wsl.is_none());

        // 2. WSL 1 distro rejected with actionable error.
        let wsl1_rows = vec![WslDistroRow {
            name: "LegacyUbuntu".to_string(),
            state: "Stopped".to_string(),
            version: 1,
            is_default: true,
        }];
        let wsl1_err = select_wsl_distro(&wsl1_rows, None).unwrap_err();
        let wsl1 = build_wsl_error_report(wsl1_err);
        assert!(!wsl1.ok);
        assert_eq!(wsl1.error_code, Some(ErrorCode::WslVersionUnsupported));
        assert!(
            wsl1.hint
                .as_deref()
                .is_some_and(|h| h.contains("LegacyUbuntu"))
        );

        // 3. systemd user manager disabled, probe timeout, cancelled, and missing doctor metadata.
        for (code, hint) in [
            (
                ErrorCode::WslJobControlUnavailable,
                "Enable systemd with cgroup v2 in the selected WSL distribution.",
            ),
            (
                ErrorCode::WslDetectionTimeout,
                "The WSL environment probe timed out. Check the selected distribution.",
            ),
        ] {
            let rep = build_wsl_error_report(WslError::new(code, hint));
            assert!(!rep.ok);
            assert_eq!(rep.error_code, Some(code));
            assert_eq!(rep.hint.as_deref(), Some(hint));
            assert!(rep.report.contains(code.as_str()));
        }

        let cancelled = build_wsl_error_report(WslError::new(ErrorCode::Cancelled, "cancelled"));
        assert_eq!(cancelled.error_code, Some(ErrorCode::Cancelled));

        let no_meta = build_wsl_success_report(WslProbeResult {
            executable: PathBuf::from("wsl.exe"),
            context: WslContext {
                distro: "Ubuntu".to_string(),
                linux_cwd: "/tmp".to_string(),
                home: Some("/home/u".to_string()),
                mount_root: Some("/mnt".to_string()),
            },
            doctor: None,
        });
        assert!(!no_meta.ok);
        assert_eq!(no_meta.error_code, Some(ErrorCode::WslUnavailable));

        // 4. Verify real embedded `assets/wsl-probe.py` `read_drive_mounts()` skips custom
        //    drvfs bind/subdirectory/mismatched mounts (e.g. Docker / DevContainer).
        let probe_src = include_str!("../../assets/wsl-probe.py");
        let py_runner = r#"
import ast, json, os, re, sys
from unittest.mock import mock_open, patch

src = sys.stdin.read()
tree = ast.parse(src)
fn_node = next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "read_drive_mounts")
mod = ast.Module(body=[fn_node], type_ignores=[])
ns = {"os": os, "re": re}
exec(compile(mod, "wsl-probe.py", "exec"), ns)

mountinfo = "\n".join([
    "10 1 0:10 / /mnt/c rw,noatime - drvfs C:\\ rw,case=off",
    "11 1 0:11 / /mnt/d rw,noatime - 9p D:\\ rw,aname=drvfs;path=D:\\",
    "12 1 0:10 /Users/dev/app /workspaces/app rw - drvfs C:\\ rw",
    "13 1 0:12 / /mnt/e rw - drvfs E:\\subdir rw",
    "14 1 0:13 / /mnt/custom_f rw - drvfs F:\\ rw",
    "15 1 0:14 / /mnt/other/c rw - drvfs C:\\ rw",
    "16 1 0:15 / /tmp rw - tmpfs tmpfs rw",
]) + "\n"

with patch("builtins.open", mock_open(read_data=mountinfo)):
    drives, mount_root = ns["read_drive_mounts"]()
print(json.dumps({"drives": drives, "mount_root": mount_root}))
"#;

        if let Some(py_exe) = std::env::var_os("PATH").and_then(|_| {
            std::process::Command::new("python")
                .arg("--version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|_| "python")
        }) {
            use std::io::Write;
            let mut child = std::process::Command::new(py_exe)
                .args(["-c", py_runner])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn python for wsl-probe.py mountinfo test");
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(probe_src.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "python mountinfo probe check failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                parsed,
                serde_json::json!({
                    "drives": { "c": "/mnt/c", "d": "/mnt/d" },
                    "mount_root": "/mnt"
                })
            );
        }
    }
}
