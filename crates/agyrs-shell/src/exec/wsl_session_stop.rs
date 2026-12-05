//! Stop orchestration for session-bound WSL 2 scopes using the warm guard pipe
//! with direct `wsl.exe` fallback when RPC fails or times out.

use crate::exec::wsl_process::{
    GRACEFUL_SIGNAL_SCRIPT, WSL_CONTROL_TIMEOUT, WSL_POLL_INTERVAL, WslScopeControl, WslStopResult,
};
use crate::exec::wsl_session_guard::SessionWslGuard;
use crate::shared::limits::MAX_GRACEFUL_MS;
use std::time::{Duration, Instant};

const WSL_MIN_GRACE_RPC_BUDGET: Duration = Duration::from_millis(250);

async fn query_or_fallback(
    sg: &SessionWslGuard,
    ctrl: &WslScopeControl,
    timeout: Duration,
) -> Option<String> {
    match sg.query_active_state(ctrl.unit_name(), timeout).await {
        Some(state) => Some(state),
        None => ctrl.query_active_state(timeout).await,
    }
}

async fn query_grace_state_or_fallback(
    sg: &SessionWslGuard,
    ctrl: &WslScopeControl,
    timeout: Duration,
) -> Option<String> {
    match sg.query_active_state_soft(ctrl.unit_name(), timeout).await {
        Some(state) => Some(state),
        // Only fall back to a cold `wsl.exe` query if the shared guard actually died;
        // a short grace-budget timeout leaves the guard healthy for sibling scopes.
        None if !sg.is_alive() => ctrl.query_active_state(timeout).await,
        None => None,
    }
}

async fn stop_or_fallback(sg: &SessionWslGuard, ctrl: &WslScopeControl) -> Option<String> {
    match sg.stop_scope(ctrl.unit_name(), WSL_CONTROL_TIMEOUT).await {
        Some(st) => Some(st),
        None => {
            let stop_args = ["/usr/bin/systemctl", "--user", "stop", ctrl.scope_unit()];
            let _ = ctrl
                .run_guest_capture(&stop_args, WSL_CONTROL_TIMEOUT)
                .await;
            ctrl.query_active_state(WSL_CONTROL_TIMEOUT).await
        }
    }
}

/// Stop one session-bound WSL scope using the warm guard pipe (with direct `wsl.exe` fallback).
pub(super) async fn stop_session_bound_scope(
    ctrl: &WslScopeControl,
    sg: &SessionWslGuard,
    grace_ms: u64,
    shell_exited: bool,
) -> WslStopResult {
    let unit_name = ctrl.unit_name();
    let session_aborted = ctrl.is_session_aborted();
    let initial = query_or_fallback(sg, ctrl, WSL_CONTROL_TIMEOUT).await;

    let mut stopped_gracefully = false;
    if initial.as_deref() == Some("active") && grace_ms > 0 && !session_aborted {
        let grace = Duration::from_millis(grace_ms.min(MAX_GRACEFUL_MS));
        let deadline = Instant::now() + grace;
        let signaled = match sg
            .send_grace(unit_name, grace.min(WSL_CONTROL_TIMEOUT))
            .await
        {
            Some(ok) => ok,
            None if !sg.is_alive() => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem >= WSL_MIN_GRACE_RPC_BUDGET {
                    ctrl.run_guest_capture(
                        &[
                            "/bin/bash",
                            "-p",
                            "-c",
                            GRACEFUL_SIGNAL_SCRIPT,
                            "stop",
                            unit_name,
                        ],
                        rem.min(WSL_CONTROL_TIMEOUT),
                    )
                    .await
                    .is_ok_and(|(code, _)| code == Some(0))
                } else {
                    false
                }
            }
            None => false,
        };
        if signaled {
            loop {
                if ctrl.is_session_aborted() {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < WSL_MIN_GRACE_RPC_BUDGET {
                    if !remaining.is_zero() {
                        tokio::time::sleep(remaining).await;
                    }
                    break;
                }
                let observed =
                    query_grace_state_or_fallback(sg, ctrl, remaining.min(WSL_CONTROL_TIMEOUT))
                        .await;
                if observed
                    .as_deref()
                    .is_some_and(|s| matches!(s, "inactive" | "failed"))
                {
                    stopped_gracefully = true;
                    break;
                }
                let sleep_for = deadline
                    .saturating_duration_since(Instant::now())
                    .min(WSL_POLL_INTERVAL);
                if sleep_for.is_zero() {
                    break;
                }
                tokio::time::sleep(sleep_for).await;
            }
            if !stopped_gracefully
                && !ctrl.is_session_aborted()
                && query_or_fallback(sg, ctrl, WSL_CONTROL_TIMEOUT)
                    .await
                    .as_deref()
                    .is_some_and(|s| matches!(s, "inactive" | "failed"))
            {
                stopped_gracefully = true;
            }
        }
    }

    let mut did_stop = initial.as_deref() != Some("inactive");
    let mut final_state = if did_stop && !stopped_gracefully {
        stop_or_fallback(sg, ctrl).await
    } else {
        query_or_fallback(sg, ctrl, WSL_CONTROL_TIMEOUT).await
    };

    // If `systemd-run --scope` finished registering right after `initial` saw `inactive`, stop it now.
    if final_state.as_deref() == Some("active") {
        did_stop = true;
        final_state = stop_or_fallback(sg, ctrl).await;
    }

    if !matches!(final_state.as_deref(), Some("inactive" | "failed")) {
        return WslStopResult {
            confirmed: None,
            method: None,
        };
    }

    // While `wsl.exe` is still alive during startup without `LAUNCH_GATE`, do not seal
    // `confirmed_stopped` yet — caller kills `wsl.exe` first and re-verifies no late scope started.
    if !did_stop && !shell_exited {
        return WslStopResult {
            confirmed: Some(false),
            method: None,
        };
    }

    ctrl.finish_session_stop(did_stop, stopped_gracefully)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::wsl_session_guard::{
        drain_session_daemons, get_registered_session_guard_for_test,
        is_session_guard_registered_for_test, probe_wsl_cwd_via_session_guard,
        spawn_mock_session_guard_for_test,
    };
    use std::path::PathBuf;

    #[tokio::test]
    async fn wsl_short_grace_window_timeout_does_not_mark_shared_guard_unhealthy() {
        let ps_exe = crate::env::system_tool(&[r"WindowsPowerShell\v1.0\powershell.exe"]);
        if !ps_exe.is_file() {
            let _ = crate::shared::require_env_test(
                "wsl_short_grace_window_timeout_does_not_mark_shared_guard_unhealthy: Windows PowerShell unavailable",
            );
            return;
        }

        let script = r#"
$pollCount = 0
[Console]::Out.Write("ready`n"); [Console]::Out.Flush()
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $parts = $line.Split(' ', 3)
  switch ($parts[0]) {
    'STATE' {
      $seq = $parts[1]; $unit = $parts[2]
      if ($unit -eq 'agyrs-shell-poll-timeout') {
        $pollCount++
        if ($pollCount -eq 2) { Start-Sleep -Milliseconds 450 }
      }
      [Console]::Out.Write("REPLY $seq 0 active`n"); [Console]::Out.Flush()
    }
    'GRACE' {
      $seq = $parts[1]; $unit = $parts[2]
      if ($unit -eq 'agyrs-shell-short-grace') { Start-Sleep -Milliseconds 250 }
      [Console]::Out.Write("REPLY $seq 0`n"); [Console]::Out.Flush()
    }
    'STOP' {
      $seq = $parts[1]
      [Console]::Out.Write("REPLY $seq 0 inactive`n"); [Console]::Out.Flush()
    }
    'CWD' {
      $seq = $parts[1]
      $out = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('/still/healthy'))
      [Console]::Out.Write("REPLY $seq 0 $out`n"); [Console]::Out.Flush()
    }
  }
}
"#;
        let session_id = 910_000_077;
        let distro = "MockShortGraceDistro";
        let mock = spawn_mock_session_guard_for_test(
            session_id,
            distro,
            ps_exe,
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script.to_string(),
            ],
        );
        assert!(
            mock.wait_ready_blocking(Duration::from_secs(5)),
            "mock session guard must become ready"
        );
        let guard = get_registered_session_guard_for_test(session_id, distro)
            .expect("registered mock session guard");
        let fake_wsl = PathBuf::from(r"C:\__agyrs_nonexistent_fake_wsl__.exe");
        let sibling = mock.bind_control(fake_wsl.clone(), distro, "agyrs-shell-healthy-sibling");

        // 1. Short caller grace budget expiring during `send_grace` must NOT poison the shared guard.
        let ctrl_short = mock.bind_control(fake_wsl.clone(), distro, "agyrs-shell-short-grace");
        let res_short = stop_session_bound_scope(&ctrl_short, &guard, 40, false).await;
        assert_eq!(
            res_short,
            WslStopResult {
                confirmed: Some(true),
                method: Some("forced"),
            }
        );
        assert!(
            mock.is_alive(),
            "short grace timeout must keep shared guard alive"
        );
        assert!(is_session_guard_registered_for_test(session_id, distro));
        assert!(
            !sibling.is_session_aborted(),
            "healthy sibling scope must not be aborted by another scope's short grace window"
        );

        // 2. Decayed remaining grace budget expiring during `STATE` poll must NOT poison the guard.
        let ctrl_poll = mock.bind_control(fake_wsl, distro, "agyrs-shell-poll-timeout");
        let res_poll = stop_session_bound_scope(&ctrl_poll, &guard, 320, false).await;
        assert_eq!(
            res_poll,
            WslStopResult {
                confirmed: Some(true),
                method: Some("forced"),
            }
        );
        assert!(
            mock.is_alive(),
            "grace polling timeout must keep shared guard alive"
        );
        assert!(is_session_guard_registered_for_test(session_id, distro));
        assert!(!sibling.is_session_aborted());

        // 3. Shared guard still serves healthy RPCs (CWD probe) without desynchronizing.
        assert_eq!(
            probe_wsl_cwd_via_session_guard(session_id, distro, "/ok", Duration::from_secs(3))
                .await,
            Some(Ok("/still/healthy".to_string()))
        );

        drain_session_daemons(session_id).await;
        mock.monitor.join().expect("mock guard monitor must exit");
    }
}
