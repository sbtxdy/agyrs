use super::{
    AdmissionAuditCtx, AdmissionOutcome, ResolvedRuntime, policy, probe_real_python_dir_for_env,
};
use crate::env::{
    BuiltEnv, DirectResolveMode, DirectTarget, build_child_env, is_bare_versioned_name,
    is_network_path, is_windowsapps_dir, resolve_direct_target,
};
use crate::exec::DirectGit;
use crate::session::outcomes::ExecOutcome;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::CWD_PROBE_TIMEOUT_MS;
use crate::shared::settings::{DEFAULT_PATHEXT, is_direct_spawn_enabled};
use crate::shared::win_path::{has_drive_root_prefix, is_batch_path};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn is_python_program(program: &str) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(stem, "python" | "pythonw" | "py")
        || stem.strip_prefix("python").is_some_and(|version| {
            version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit()))
        })
}

#[derive(Debug, PartialEq, Eq)]
struct NativeProgram {
    executable: PathBuf,
    target: PathBuf,
}

fn checked_target(candidate: PathBuf, target: PathBuf) -> Option<NativeProgram> {
    if is_network_path(target.to_str()?) || is_windowsapps_dir(target.parent()?) {
        return None;
    }
    let same_mode = (is_batch_path(&candidate) && is_batch_path(&target))
        || (candidate.extension()?.eq_ignore_ascii_case("exe")
            && target.extension()?.eq_ignore_ascii_case("exe"));
    // CreateProcessW uses the executable path as argv[0]. A rustup proxy such as
    // rustfmt.exe needs the link name, even when the target is rustup.exe.
    same_mode.then_some(NativeProgram {
        executable: candidate,
        target,
    })
}

impl NativeProgram {
    fn check_target_policy(
        &self,
        args: &[String],
        cwd: &Path,
        read_only_dirs: &[PathBuf],
    ) -> Result<(), String> {
        policy::check_native_policy(&self.target.to_string_lossy(), args, cwd, read_only_dirs)
    }
}

fn resolve_program(
    program: &str,
    env: &mut BuiltEnv,
    git_args: Option<&[String]>,
) -> Option<NativeProgram> {
    let candidate = if has_drive_root_prefix(program) {
        if program[2..].contains(':') {
            return None;
        }
        PathBuf::from(program)
    } else {
        match resolve_direct_target(
            program,
            env.get("PATH")?,
            env.get("PATHEXT").unwrap_or(DEFAULT_PATHEXT),
            DirectResolveMode::Pwsh,
        )? {
            DirectTarget::NativeExe(path) | DirectTarget::BatchShim(path) => path,
        }
    };
    if is_network_path(candidate.to_str()?) || is_windowsapps_dir(candidate.parent()?) {
        return None;
    }
    // Bind the optimized executable before target policy and FIFO queuing. Launch
    // will revalidate this exact target, just as it does for the PATH candidate.
    if let Some(args) = git_args
        && let Some(git) = DirectGit::resolve(&candidate, &mut env.vars, args)
    {
        return checked_target(git.executable, git.target);
    }
    let target = std::fs::canonicalize(&candidate).ok()?;
    let resolved = checked_target(candidate, target)?;
    resolved.target.is_file().then_some(resolved)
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
    let path = Path::new(program);
    if program.trim() != program
        || program.contains(['"', '\r', '\n'])
        || program.ends_with(['\\', '/'])
        || is_network_path(program)
        || (path
            .extension()
            .is_some_and(|ext| !ext.eq_ignore_ascii_case("exe"))
            && !is_batch_path(path)
            && !is_bare_versioned_name(program))
    {
        return Err(reject(
            ErrorCode::ExecFailed,
            "Expected a local .exe, .cmd or .bat program or a PATH name.",
        ));
    }
    let budget = ctx
        .remaining_budget()
        .min(Duration::from_millis(CWD_PROBE_TIMEOUT_MS));
    let started = Instant::now();
    let resolve = async {
        let known_python_dir = if is_python_program(program) {
            probe_real_python_dir_for_env(budget.min(Duration::from_millis(500)), cancel, shutdown)
                .await
        } else {
            None
        };
        let name = program.clone();
        let git_args = DirectGit::eligible_args(program, args).map(<[String]>::to_vec);
        tokio::task::spawn_blocking(move || {
            let mut env = build_child_env(None, known_python_dir.as_deref(), false);
            resolve_program(&name, &mut env, git_args.as_deref())
                .map(|program| (program, env, known_python_dir))
        })
        .await
    };
    let resolved = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Err(ctx.reject_closed("Server closed during native lookup.")),
        () = cancel.cancelled() => return Err(ctx.reject_cancelled()),
        () = tokio::time::sleep(budget) => return Err(ctx.reject_host_detect_timeout(started, super::duration_ms(budget))),
        result = resolve => result.ok().flatten(),
    };
    let (program, env, known_python_dir) = resolved.ok_or_else(|| {
        reject(
            ErrorCode::ProgramNotFound,
            "Unable to resolve a local program. Pass an absolute .exe, .cmd or .bat path.",
        )
    })?;
    program
        .check_target_policy(args, cwd, read_only_dirs)
        .map_err(|reason| ctx.reject_host_approval_required(&reason))?;
    Ok(ResolvedRuntime {
        executable: program.executable,
        native_target: Some(program.target),
        env,
        known_python_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::build_child_env_from;
    use std::fs;

    #[test]
    fn winget_and_rustup_links_preserve_argv0_and_check_the_resolved_target() {
        for (name, filename) in [
            ("jq", "jq-windows-amd64.exe"),
            ("rg", "rg-x64.exe"),
            ("fd", "fd-10.exe"),
            ("rustfmt", "rustup.exe"),
        ] {
            let candidate = PathBuf::from(format!(r"C:\WinGet\Links\{name}.exe"));
            let target = PathBuf::from(format!(r"\\?\C:\WinGet\Packages\{filename}"));
            let resolved = checked_target(candidate.clone(), target.clone()).unwrap();
            assert_eq!(resolved.executable, candidate);
            assert_eq!(resolved.target, target);
        }
        let candidate = Path::new(r"C:\WinGet\Links\tool.exe");
        let wrapper = checked_target(candidate.into(), r"C:\bin\cmd.exe".into()).unwrap();
        assert!(
            wrapper
                .check_target_policy(&[], Path::new(r"C:\work"), &[])
                .is_err()
        );
        for target in [
            r"\\server\share\tool.exe",
            r"\\?\UNC\server\share\tool.exe",
            r"C:\Microsoft\WindowsApps\python.exe",
            r"C:\bin\tool.cmd",
            r"C:\bin\tool.ps1",
            r"C:\bin\tool.com",
        ] {
            assert!(
                checked_target(candidate.into(), target.into()).is_none(),
                "{target}"
            );
        }
        assert!(checked_target(r"C:\bin\tool.bat".into(), candidate.into()).is_none());
    }

    #[test]
    fn native_git_binds_the_preferred_target_before_policy_and_preserves_absolute_paths() {
        let root = DirectGit::test_install();
        let wrapper = root.join(r"cmd\git.exe");
        let exe = root.join(r"ucrt64\bin\git.exe");
        let host = [
            ("PATH".into(), root.join("cmd").display().to_string()),
            ("HOME".into(), r"C:\Users\Person".into()),
        ];
        let original = build_child_env_from(&host, None, None, false);
        let mut env = original.clone();
        let name = "git.exe";
        let git =
            resolve_program(name, &mut env, DirectGit::eligible_args(name, &[])).expect("Git");
        assert_eq!(git.executable, exe);
        assert_eq!(
            git.target,
            fs::canonicalize(&exe).expect("preferred target")
        );
        assert_eq!(env.get("MSYSTEM"), Some("UCRT64"));
        assert!(
            git.check_target_policy(&["push".into()], &root, &[])
                .is_err()
        );
        let absolute = wrapper.to_str().expect("wrapper");
        let mut env = original.clone();
        let explicit = resolve_program(absolute, &mut env, DirectGit::eligible_args(absolute, &[]))
            .expect("absolute wrapper");
        assert_eq!(explicit.executable, wrapper);
        assert_eq!(env, original);
        // Leave one unit of headroom for the original wrapper. The longer
        // preferred path would exceed the limit with the same literal argv.
        let prefix = format!(r#""{}" rev-parse --sq-quote "#, wrapper.display());
        let count = crate::win32::MAX_WIN32_CMDLINE_UTF16 - prefix.encode_utf16().count() - 1;
        let args = ["rev-parse".into(), "--sq-quote".into(), "x".repeat(count)];
        let fallback = resolve_program(name, &mut env, DirectGit::eligible_args(name, &args))
            .expect("original Git launcher");
        assert_eq!(fallback.executable, wrapper);
        assert_eq!(
            fallback.target,
            fs::canonicalize(&wrapper).expect("launcher target")
        );
        assert_eq!(env, original);
        fs::write(root.join(r"cmd\git.ps1"), b"# script").expect("shadow");
        assert!(resolve_program("git", &mut env, Some(&[])).is_none());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn native_path_lookup_respects_script_shadowing_and_python_alias_order() {
        for name in ["python", "PYTHON3.EXE", "python3.12", r"C:\bin\python.exe"] {
            assert!(is_python_program(name), "{name}");
        }
        for name in ["python-config", "python.cmd", "node.exe"] {
            assert!(!is_python_program(name), "{name}");
        }

        let root = std::env::temp_dir().join(format!("agyrs-native-{}", uuid::Uuid::new_v4()));
        let aliases = root.join(r"Microsoft\WindowsApps");
        let bin = root.join("bin");
        fs::create_dir_all(&aliases).unwrap();
        fs::create_dir(&bin).unwrap();
        fs::write(aliases.join("python.exe"), b"placeholder").unwrap();
        for name in [
            "python.exe",
            "first.cmd",
            "second.bat",
            "hidden.cmd",
            "hidden.ps1",
        ] {
            fs::write(bin.join(name), b"synthetic").unwrap();
        }
        let host = [(
            "PATH".to_owned(),
            format!("{};{}", aliases.display(), bin.display()),
        )];
        let mut original = build_child_env_from(&host, None, None, false);
        assert!(resolve_program("python", &mut original, None).is_none());
        let mut env = build_child_env_from(&host, None, Some(&bin), false);
        assert_eq!(
            resolve_program("python", &mut env, None)
                .unwrap()
                .executable,
            bin.join("python.exe")
        );
        assert!(resolve_program("hidden", &mut env, None).is_none());
        for (name, file) in [("first", "first.cmd"), ("second.bat", "second.bat")] {
            let path = bin.join(file);
            let resolved = resolve_program(name, &mut env, None).unwrap();
            assert_eq!(resolved.target, fs::canonicalize(&path).unwrap());
            assert_eq!(
                resolve_program(path.to_str().unwrap(), &mut env, None),
                Some(resolved)
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}
