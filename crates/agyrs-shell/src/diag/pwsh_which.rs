//! Standalone PowerShell 7 `which` probe diagnostics and structured failure reporting.

use super::doctor::{DoctorReport, WhichLookup, WhichShell};
use super::doctor_probes::{
    ProbeRunError, ProbeRunOutput, check_post_probe_cwd_error, probe_windowsapps_python_dir,
    run_probe_process,
};
use super::system_checks::host_error_hint;
use crate::audit::redact_text;
use crate::env::{DetectError, build_child_env, detect_pwsh, effective_process_path};
use crate::exec::{ExecOptions, LaunchRequest, Runtime};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::DEFAULT_PROBE_TIMEOUT_MS;
use crate::shared::preview::clip_utf16;
use crate::shared::tools::ReachableExits;
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PWSH_PROBE_TIMEOUT: Duration = Duration::from_millis(10_000);
const PWSH_EXCERPT_MAX_CHARS: usize = 512;
const PWSH_CANCEL_MSG: &str = "PowerShell command lookup cancelled.";

fn pwsh_probe_excerpt(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(clip_utf16(&redact_text(trimmed), PWSH_EXCERPT_MAX_CHARS).0)
}

fn build_pwsh_probe_failure(
    probe: &ProbeRunOutput,
    cwd: String,
    warnings: Vec<String>,
) -> DoctorReport {
    let probe_stdout = pwsh_probe_excerpt(&probe.stdout);
    let probe_stderr = pwsh_probe_excerpt(&probe.stderr);
    let output = [probe_stdout.as_deref(), probe_stderr.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");

    let (detail, hint) = if probe.timed_out {
        (
            "timed out".to_string(),
            "PowerShell command lookup timed out after 10s. Check slow module initialization or PATH entries, then retry."
                .to_string(),
        )
    } else if probe.exit_code != 0 {
        (
            format!("exit code {}", probe.exit_code),
            format!(
                "PowerShell failed during command lookup (exit code {}). Inspect probe_stderr and verify pwsh starts cleanly in the selected directory.",
                probe.exit_code
            ),
        )
    } else if probe.stdout_truncated {
        (
            "stdout truncated before valid JSON".to_string(),
            "PowerShell stdout was truncated before lookup JSON could be parsed. Inspect probe_stdout and silence extra startup output."
                .to_string(),
        )
    } else {
        (
            "invalid JSON stdout".to_string(),
            "PowerShell exited 0 without valid lookup JSON on stdout. Inspect probe_stdout and check startup scripts for early exit or extra output."
                .to_string(),
        )
    };

    let report = if output.is_empty() {
        format!("PowerShell command lookup failed ({detail}).")
    } else {
        format!("PowerShell command lookup failed ({detail}).\n{output}")
    };

    DoctorReport {
        error_code: Some(ErrorCode::PwshProbeFailed),
        hint: Some(hint),
        probe_exit_code: Some(probe.exit_code),
        probe_timed_out: probe.timed_out.then_some(true),
        probe_stdout,
        probe_stderr,
        cwd,
        warnings,
        report,
        ..DoctorReport::default()
    }
}

#[derive(Deserialize)]
struct PwshWhichPayload {
    kind: Option<String>,
    selected_path: Option<String>,
    paths: Vec<String>,
}

fn pwsh_detect_error_report(
    err: DetectError,
    cwd_display: String,
    warnings: Vec<String>,
) -> DoctorReport {
    match err {
        DetectError::Cancelled => DoctorReport::cancelled(
            cwd_display,
            warnings,
            "PowerShell runtime lookup cancelled.",
        ),
        DetectError::Timeout { .. } => DoctorReport {
            error_code: Some(ErrorCode::PwshDetectionTimeout),
            hint: host_error_hint(ErrorCode::PwshDetectionTimeout).map(str::to_string),
            probe_timed_out: Some(true),
            incomplete: Some(true),
            cwd: cwd_display,
            warnings,
            report: "PowerShell runtime lookup timed out.".to_string(),
            ..DoctorReport::default()
        },
        DetectError::NotFound { .. } => DoctorReport::minimal_error(
            Some(ErrorCode::PwshNotFound),
            host_error_hint(ErrorCode::PwshNotFound).map(str::to_string),
            cwd_display,
            warnings,
            "PowerShell 7 was not found.".to_string(),
        ),
    }
}

pub(super) async fn diagnose_pwsh_command(
    which: &str,
    cwd_path: &Path,
    mut warnings: Vec<String>,
    cancel: &CancellationToken,
) -> DoctorReport {
    let cwd_display = cwd_path.to_string_lossy().into_owned();

    let pwsh_path = match detect_pwsh(
        true,
        Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
        cancel.clone(),
    )
    .await
    {
        Ok(p) => p,
        Err(err) => return pwsh_detect_error_report(err, cwd_display, warnings),
    };

    let source = [
        "$name = [Management.Automation.WildcardPattern]::Escape([Console]::In.ReadToEnd())",
        "$commands = @(Get-Command -Name $name -All -ErrorAction SilentlyContinue)",
        "$kind = if ($commands.Count) { $commands[0].CommandType.ToString() }",
        "$paths = @($commands | Where-Object Path | Select-Object -First 32 -ExpandProperty Path -Unique)",
        "[ordered]@{ kind = $kind; selected_path = $commands[0].Path; paths = $paths } | ConvertTo-Json -Compress",
    ]
    .join("\n");

    let effective_path_env = effective_process_path(false);
    let real_python_dir = match probe_windowsapps_python_dir(&effective_path_env, cancel).await {
        Ok(dir) => dir,
        Err(DetectError::Cancelled) => {
            return DoctorReport::cancelled(cwd_display, warnings, PWSH_CANCEL_MSG);
        }
        Err(_) => None,
    };
    let child_env = build_child_env(None, real_python_dir.as_deref(), false);
    let req = LaunchRequest {
        runtime: Runtime::Pwsh,
        executable: pwsh_path,
        command: source,
        cwd: cwd_path.to_path_buf(),
        extra_env: Vec::new(),
        env: child_env.vars,
        stdin: Some(which.to_string()),
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::cli_only(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        runtime_secret_values: std::sync::Arc::default(),
    };

    let probe = match run_probe_process(req, PWSH_PROBE_TIMEOUT, cancel).await {
        Ok(out) => out,
        Err(ProbeRunError::Cancelled) => {
            return DoctorReport::cancelled(cwd_display, warnings, PWSH_CANCEL_MSG);
        }
        Err(ProbeRunError::Launch(launch_err)) => {
            if let Err(early) = check_post_probe_cwd_error(
                cwd_path,
                &cwd_display,
                &mut warnings,
                cancel,
                PWSH_CANCEL_MSG,
            )
            .await
            {
                return *early;
            }
            let synth = ProbeRunOutput {
                exit_code: -1,
                timed_out: false,
                stdout: String::new(),
                stderr: launch_err.message,
                stdout_truncated: false,
            };
            return build_pwsh_probe_failure(&synth, cwd_display, warnings);
        }
    };

    if !probe.timed_out
        && probe.exit_code < 0
        && let Err(early) = check_post_probe_cwd_error(
            cwd_path,
            &cwd_display,
            &mut warnings,
            cancel,
            PWSH_CANCEL_MSG,
        )
        .await
    {
        return *early;
    }

    if probe.timed_out || probe.exit_code != 0 || probe.stdout_truncated {
        return build_pwsh_probe_failure(&probe, cwd_display, warnings);
    }

    let Ok(parsed) = serde_json::from_str::<PwshWhichPayload>(probe.stdout.trim()) else {
        return build_pwsh_probe_failure(&probe, cwd_display, warnings);
    };

    let kind = parsed.kind.filter(|k| !k.is_empty());
    let selected_path = parsed.selected_path.filter(|p| !p.is_empty());
    let found = kind.is_some();
    let lookup = WhichLookup {
        name: which.to_string(),
        shell: WhichShell::Pwsh,
        kind,
        selected_path,
        paths: parsed.paths,
    };

    let mut report_lines = vec![format!(
        "which {} (pwsh): {}",
        which,
        lookup.kind.as_deref().unwrap_or("not found")
    )];
    report_lines.extend(lookup.paths.iter().cloned());

    DoctorReport {
        ok: found,
        error_code: (!found).then_some(ErrorCode::ProgramNotFound),
        hint: (!found)
            .then(|| host_error_hint(ErrorCode::ProgramNotFound).map(str::to_string))
            .flatten(),
        which: Some(lookup),
        cwd: cwd_display,
        warnings,
        report: report_lines.join("\n"),
        ..DoctorReport::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwsh_detect_timeout_maps_to_pwsh_detection_timeout_and_incomplete() {
        let report = pwsh_detect_error_report(
            DetectError::Timeout {
                kind: crate::env::RuntimeKind::Pwsh,
                candidates: Vec::new(),
            },
            r"D:\repo".to_string(),
            vec!["warn-1".to_string()],
        );
        assert!(!report.ok);
        assert_eq!(report.error_code, Some(ErrorCode::PwshDetectionTimeout));
        assert_eq!(report.incomplete, Some(true));
        assert_eq!(report.probe_timed_out, Some(true));
        assert_eq!(
            report.hint,
            host_error_hint(ErrorCode::PwshDetectionTimeout).map(str::to_string)
        );
        assert_eq!(report.warnings, vec!["warn-1"]);
    }

    #[tokio::test]
    async fn pwsh_which_precancelled_token_returns_cancelled_immediately() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let report = diagnose_pwsh_command(
            "cmd",
            &std::env::temp_dir(),
            vec!["pre-warn".to_string()],
            &cancel,
        )
        .await;
        assert!(!report.ok);
        assert_eq!(report.error_code, Some(ErrorCode::Cancelled));
        assert!(report.which.is_none());
        assert_eq!(report.warnings, vec!["pre-warn"]);
        assert!(
            report.report.to_ascii_lowercase().contains("cancelled"),
            "unexpected report: {}",
            report.report
        );
    }

    #[tokio::test]
    async fn real_pwsh_which_probe_matrix_covers_application_cmdlet_alias_wildcard_and_missing() {
        let cancel = CancellationToken::new();
        if detect_pwsh(true, Duration::from_secs(5), cancel.clone())
            .await
            .is_err()
        {
            let _ = crate::shared::require_env_test(
                "real_pwsh_which_probe_matrix_covers_application_cmdlet_alias_wildcard_and_missing: PowerShell 7 unavailable",
            );
            return;
        }
        let cwd = std::env::temp_dir();

        // 1. Application (`cmd` -> System32\cmd.exe).
        let app = diagnose_pwsh_command("cmd", &cwd, Vec::new(), &cancel).await;
        assert!(app.ok, "expected cmd application lookup ok: {app:?}");
        assert_eq!(app.error_code, None);
        let app_lookup = app.which.expect("application lookup");
        assert_eq!(app_lookup.name, "cmd");
        assert_eq!(app_lookup.shell, WhichShell::Pwsh);
        assert_eq!(app_lookup.kind.as_deref(), Some("Application"));
        assert!(
            app_lookup
                .selected_path
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with("cmd.exe")),
            "unexpected selected_path: {:?}",
            app_lookup.selected_path
        );
        assert!(!app_lookup.paths.is_empty());

        // 2. Cmdlet (`Get-ChildItem`).
        let cmdlet = diagnose_pwsh_command("Get-ChildItem", &cwd, Vec::new(), &cancel).await;
        assert!(
            cmdlet.ok,
            "expected Get-ChildItem cmdlet lookup ok: {cmdlet:?}"
        );
        let cmdlet_lookup = cmdlet.which.expect("cmdlet lookup");
        assert_eq!(cmdlet_lookup.shell, WhichShell::Pwsh);
        assert_eq!(cmdlet_lookup.kind.as_deref(), Some("Cmdlet"));

        // 3. Alias (`ls`).
        let alias = diagnose_pwsh_command("ls", &cwd, Vec::new(), &cancel).await;
        assert!(alias.ok, "expected ls alias lookup ok: {alias:?}");
        let alias_lookup = alias.which.expect("alias lookup");
        assert_eq!(alias_lookup.shell, WhichShell::Pwsh);
        assert_eq!(alias_lookup.kind.as_deref(), Some("Alias"));

        // 4. Wildcard literals (`[nonexistent]`, `*`) must be escaped as literal names, returning
        //    clean `ProgramNotFound` without wildcard errors or false matches.
        for literal in ["[nonexistent]", "*"] {
            let wild = diagnose_pwsh_command(literal, &cwd, Vec::new(), &cancel).await;
            assert!(
                !wild.ok,
                "wildcard literal {literal:?} must not match: {wild:?}"
            );
            assert_eq!(
                wild.error_code,
                Some(ErrorCode::ProgramNotFound),
                "wildcard literal {literal:?} must not fail probe: {wild:?}"
            );
            let lookup = wild
                .which
                .expect("wildcard literal should return WhichLookup");
            assert_eq!(lookup.name, literal);
            assert_eq!(lookup.kind, None);
            assert_eq!(lookup.selected_path, None);
            assert!(lookup.paths.is_empty());
        }

        // 5. Missing command returns structured `ProgramNotFound` with hint.
        let missing_name = "agyrs_shell_nonexistent_cmd_9f3a";
        let missing = diagnose_pwsh_command(missing_name, &cwd, Vec::new(), &cancel).await;
        assert!(!missing.ok);
        assert_eq!(missing.error_code, Some(ErrorCode::ProgramNotFound));
        assert!(missing.hint.is_some());
        let missing_lookup = missing.which.expect("missing lookup");
        assert_eq!(missing_lookup.name, missing_name);
        assert_eq!(missing_lookup.shell, WhichShell::Pwsh);
        assert_eq!(missing_lookup.kind, None);
        assert_eq!(missing_lookup.selected_path, None);
        assert!(missing_lookup.paths.is_empty());
    }
}
