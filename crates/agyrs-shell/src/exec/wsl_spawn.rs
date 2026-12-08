//! WSL 2 guest command launcher (`spawn_wsl_process`) dispatching either through a warm
//! persistent per-session systemd guard daemon (single console-less `wsl.exe`) or the standalone
//! per-job guard service fallback.

use crate::env::{
    WslContext, build_wsl_launcher_env, invalidate_wsl_probe_cache, merge_wsl_extra_env,
    windows_root,
};
use crate::exec::bash_process::reject_nul_byte;
use crate::exec::wsl_process::{
    ControlInit, GUARD_SCRIPT, LAUNCH_GATE, WslScopeControl, WslSpawnOptions, WslSpawnedProcess,
    register_session_guard, run_wsl_guard_monitor, unregister_session_guard, wsl_exec_prefix,
};
use crate::exec::wsl_session_guard::acquire_session_guard;
use crate::shared::WSL_COMMAND_PY;
use crate::shared::limits::MAX_GRACEFUL_MS;
use crate::win32::{SpawnSpec, spawn_process_no_console};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

fn push_args(out: &mut Vec<String>, items: &[&str]) {
    out.extend(items.iter().map(|s| (*s).to_string()));
}

struct ScopeArgs<'a> {
    distro: &'a str,
    scope_unit: &'a str,
    service_unit: &'a str,
    linux_cwd: &'a str,
    command_len: usize,
    login: bool,
    merge_stderr: bool,
    unit_name: &'a str,
    with_launch_gate: bool,
}

fn build_scope_cmd_args(p: ScopeArgs<'_>) -> Vec<String> {
    let mut args = wsl_exec_prefix(p.distro);
    if p.with_launch_gate {
        push_args(&mut args, &["/bin/bash", "-p", "-c", LAUNCH_GATE, "wsl"]);
    }
    push_args(
        &mut args,
        &[
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
        ],
    );
    args.push(format!("--unit={}", p.scope_unit));
    args.push(format!("--property=BindsTo={}", p.service_unit));
    args.push(format!("--property=After={}", p.service_unit));
    push_args(
        &mut args,
        &[
            "--property=KillSignal=SIGKILL",
            "--",
            "/usr/bin/python3",
            "-I",
            "-S",
            "-c",
            WSL_COMMAND_PY,
            p.linux_cwd,
        ],
    );
    args.push(p.command_len.to_string());
    push_args(
        &mut args,
        &[
            if p.login { "1" } else { "0" },
            if p.merge_stderr { "1" } else { "0" },
            p.unit_name,
        ],
    );
    args.push(MAX_GRACEFUL_MS.to_string());
    args
}

/// Spawn a WSL 2 Bash command inside a dedicated systemd user scope bound to a guard service.
pub fn spawn_wsl_process(
    executable: &Path,
    context: &WslContext,
    command: &str,
    stdin: Option<&str>,
    opts: WslSpawnOptions,
) -> io::Result<WslSpawnedProcess> {
    reject_nul_byte(command)?;

    let unit_name = format!("agyrs-shell-{}", Uuid::new_v4().simple());
    let scope_unit = format!("{unit_name}.scope");
    let launcher_env = build_wsl_launcher_env().vars;
    let mut cmd_launcher_env = launcher_env.clone();
    merge_wsl_extra_env(&mut cmd_launcher_env, &opts.extra_env);
    let host_cwd = windows_root();
    let command_bytes = command.as_bytes().to_vec();
    let user_stdin_bytes = stdin.map(|s| s.as_bytes().to_vec());

    // Fast path for active MCP sessions: reuse the persistent per-session WSL guard daemon
    // (`BindsTo=<session-guard>.service`) so each command spawns only ONE console-less `wsl.exe`.
    if let Some(sid) = opts.session_id
        && let Some(session_guard) = acquire_session_guard(
            sid,
            executable,
            &context.distro,
            &launcher_env,
            opts.session_close.as_ref(),
        )
    {
        let cmd_args = build_scope_cmd_args(ScopeArgs {
            distro: &context.distro,
            scope_unit: &scope_unit,
            service_unit: session_guard.service_unit(),
            linux_cwd: &context.linux_cwd,
            command_len: command_bytes.len(),
            login: opts.login,
            merge_stderr: opts.merge_stderr,
            unit_name: &unit_name,
            with_launch_gate: false,
        });
        let cmd_spec = SpawnSpec {
            executable: executable.to_path_buf(),
            args: cmd_args,
            cwd: host_cwd,
            env: cmd_launcher_env,
            has_stdin: true,
            merge_stderr: opts.merge_stderr,
            use_job: true,
        };
        let spawned =
            spawn_process_no_console(&cmd_spec).inspect_err(|_| invalidate_wsl_probe_cache())?;
        let mut framed_stdin = command_bytes;
        if let Some(extra) = user_stdin_bytes {
            framed_stdin.extend_from_slice(&extra);
        }
        let guard_ended_rx = session_guard.ended_rx();
        let control = WslScopeControl::from_init(ControlInit {
            executable: executable.to_path_buf(),
            distro: context.distro.clone(),
            unit_name: unit_name.clone(),
            scope_unit,
            launcher_env,
            session_id: Some(sid),
            session_close: opts.session_close,
            opened: true,
            guard_stdin: None,
            guard_proc: None,
            session_guard: Some(Arc::clone(&session_guard)),
            pending_child_stdin: None,
            guard_ended_rx,
        });
        session_guard.register_scope(&unit_name, &control);
        return Ok(WslSpawnedProcess {
            spawned,
            control,
            stdin_bytes: Some(framed_stdin),
        });
    }

    let service_unit = format!("{unit_name}.service");
    let mut guard_args = wsl_exec_prefix(&context.distro);
    push_args(
        &mut guard_args,
        &[
            "/usr/bin/systemd-run",
            "--user",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--wait",
        ],
    );
    guard_args.push(format!("--property=RuntimeDirectory={unit_name}"));
    push_args(
        &mut guard_args,
        &["--property=RuntimeDirectoryMode=0700", "--pipe"],
    );
    guard_args.push(format!("--unit={service_unit}"));
    push_args(
        &mut guard_args,
        &[
            "--",
            "/bin/bash",
            "-p",
            "-c",
            GUARD_SCRIPT,
            "guard",
            &scope_unit,
        ],
    );

    let guard_spec = SpawnSpec {
        executable: executable.to_path_buf(),
        args: guard_args,
        cwd: host_cwd.clone(),
        env: launcher_env.clone(),
        has_stdin: true,
        merge_stderr: false,
        use_job: false,
    };
    let mut guard =
        spawn_process_no_console(&guard_spec).inspect_err(|_| invalidate_wsl_probe_cache())?;

    let cmd_args = build_scope_cmd_args(ScopeArgs {
        distro: &context.distro,
        scope_unit: &scope_unit,
        service_unit: &service_unit,
        linux_cwd: &context.linux_cwd,
        command_len: command_bytes.len(),
        login: opts.login,
        merge_stderr: opts.merge_stderr,
        unit_name: &unit_name,
        with_launch_gate: true,
    });
    let cmd_spec = SpawnSpec {
        executable: executable.to_path_buf(),
        args: cmd_args,
        cwd: host_cwd,
        env: cmd_launcher_env,
        has_stdin: true,
        merge_stderr: opts.merge_stderr,
        use_job: true,
    };
    let mut spawned = match spawn_process_no_console(&cmd_spec) {
        Ok(proc) => proc,
        Err(err) => {
            invalidate_wsl_probe_cache();
            drop(guard.stdin.take());
            let _ = crate::win32::terminate_process_handle(&guard.process_handle, 1);
            return Err(err);
        }
    };

    let child_stdin = spawned.stdin.take();
    let (guard_ended_tx, guard_ended_rx) = watch::channel(false);
    let guard_proc = Arc::new(guard.process_handle);
    let session_id = opts.session_id;
    let control = WslScopeControl::from_init(ControlInit {
        executable: executable.to_path_buf(),
        distro: context.distro.clone(),
        unit_name: unit_name.clone(),
        scope_unit,
        launcher_env,
        session_id,
        session_close: opts.session_close,
        opened: false,
        guard_stdin: guard.stdin.take(),
        guard_proc: Some(Arc::clone(&guard_proc)),
        session_guard: None,
        pending_child_stdin: child_stdin,
        guard_ended_rx,
    });

    if let Some(sid) = session_id {
        register_session_guard(sid, &control);
    }

    let cleanup_spawn_failure = |err: io::Error| -> io::Error {
        control.close_guard();
        if let Some(sid) = session_id {
            unregister_session_guard(sid, control.unit_name());
        }
        let _ = crate::win32::terminate_process_handle(&guard_proc, 1);
        if let Some(ref job) = spawned.job {
            let _ = job.terminate(1);
        } else {
            let _ = crate::win32::terminate_process_handle(&spawned.process_handle, 1);
        }
        err
    };

    // Drain guard stderr in a tiny background thread so the guard can never block writing diagnostics.
    if let Some(mut guard_stderr) = guard.stderr.take() {
        std::thread::Builder::new()
            .name("gitbash-wsl-guard-err".to_string())
            .spawn(move || {
                let mut sink = [0u8; 1024];
                while let Ok(n) = guard_stderr.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            })
            .map_err(&cleanup_spawn_failure)?;
    }

    // Monitor guard stdout (`ready\n`, `retained\n`), release the command launch gate and track exit.
    let guard_stdout = guard.stdout;
    let monitor_ctrl = Arc::clone(&control);
    let monitor_proc = Arc::clone(&guard_proc);
    std::thread::Builder::new()
        .name("gitbash-wsl-guard".to_string())
        .spawn(move || {
            run_wsl_guard_monitor(
                monitor_ctrl,
                guard_stdout,
                monitor_proc,
                command_bytes,
                user_stdin_bytes,
                guard_ended_tx,
            );
        })
        .map_err(&cleanup_spawn_failure)?;

    Ok(WslSpawnedProcess {
        spawned,
        control,
        stdin_bytes: None,
    })
}
