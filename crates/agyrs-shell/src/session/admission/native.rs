use super::{AdmissionAuditCtx, AdmissionOutcome, ResolvedRuntime, policy};
use crate::env::{
    DirectResolveMode, DirectTarget, build_child_env, is_bare_versioned_name, is_network_path,
    is_windowsapps_dir, resolve_direct_target,
};
use crate::session::outcomes::ExecOutcome;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::CWD_PROBE_TIMEOUT_MS;
use crate::shared::settings::{DEFAULT_PATHEXT, is_direct_spawn_enabled};
use crate::shared::win_path::has_drive_root_prefix;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn resolve_exe(program: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let candidate = if has_drive_root_prefix(program) {
        if program[2..].contains(':') {
            return None;
        }
        PathBuf::from(program)
    } else {
        let get = |key: &str| {
            env.iter()
                .rev()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.as_str())
        };
        match resolve_direct_target(
            program,
            get("PATH")?,
            get("PATHEXT").unwrap_or(DEFAULT_PATHEXT),
            DirectResolveMode::Pwsh,
        )? {
            DirectTarget::NativeExe(path) => path,
            DirectTarget::BatchShim(_) => return None,
        }
    };
    let exe = std::fs::canonicalize(&candidate).ok()?;
    if !exe.is_file()
        || is_network_path(exe.to_str()?)
        || is_windowsapps_dir(exe.parent()?)
        || !exe.extension()?.eq_ignore_ascii_case("exe")
        || !exe
            .file_name()?
            .eq_ignore_ascii_case(candidate.file_name()?)
    {
        return None;
    }
    Some(exe)
}

pub(super) async fn resolve_native_stage(
    ctx: &AdmissionAuditCtx<'_>,
    cwd: &Path,
    read_only_dirs: &[PathBuf],
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<ResolvedRuntime, AdmissionOutcome> {
    let reject = |code, hint| {
        ctx.record_failure(
            ExecOutcome::failure(code, hint).with_audit_id(&ctx.req.audit_id),
            "preflight-native",
        )
    };
    let Some(args) = ctx.req.native_args.as_deref() else {
        return Err(reject(ErrorCode::ExecFailed, "Missing native argv."));
    };
    let program = &ctx.req.command;
    policy::check_native_policy(program, args, cwd, read_only_dirs)
        .map_err(|reason| ctx.reject_host_approval_required(&reason))?;
    if !is_direct_spawn_enabled() {
        return Err(reject(
            ErrorCode::ExecFailed,
            "Direct spawn is disabled; use command instead.",
        ));
    }
    if program.trim() != program
        || program.contains(['"', '\r', '\n'])
        || is_network_path(program)
        || Path::new(program)
            .extension()
            .is_some_and(|ext| !ext.eq_ignore_ascii_case("exe") && !is_bare_versioned_name(program))
    {
        return Err(reject(
            ErrorCode::ExecFailed,
            "Expected a local .exe, not a script, batch file or shell command.",
        ));
    }
    let budget = ctx
        .remaining_budget()
        .min(Duration::from_millis(CWD_PROBE_TIMEOUT_MS));
    let started = Instant::now();
    let name = program.clone();
    let resolve = tokio::task::spawn_blocking(move || {
        let built = build_child_env(None, None, false);
        resolve_exe(&name, &built.vars).map(|executable| ResolvedRuntime {
            executable,
            env: built.vars,
            known_python_dir: None,
            runtime_secret_values: built.runtime_secret_values,
        })
    });
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err(ctx.reject_closed("Server closed during native lookup.")),
        () = cancel.cancelled() => Err(ctx.reject_cancelled()),
        () = tokio::time::sleep(budget) => Err(ctx.reject_host_detect_timeout(started, super::duration_ms(budget))),
        result = resolve => result.ok().flatten().ok_or_else(|| reject(
            ErrorCode::ProgramNotFound,
            "Unable to resolve a local native executable. Pass an absolute .exe path or use command for scripts.",
        )),
    }
}
