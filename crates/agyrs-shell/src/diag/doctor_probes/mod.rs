//! Host doctor child-process probes, Bash environment probing, tool availability filtering,
//! and bounded Windows audit/Job Object checks.

mod host_checks;
mod parse;

#[cfg(test)]
pub(super) use host_checks::detect_path_shadowing_warnings;
pub(super) use host_checks::{
    PostProbeChecks, check_post_probe_cwd_error, finalize_post_probe_checks,
    run_independent_host_checks,
};

use super::doctor::{
    DOCTOR_TOOLS, DoctorReport, HomeEncodingCheck, PathConversionInfo, WhichLookup, WhichShell,
};
use super::system_checks::host_error_hint;
use crate::env::{
    BashCandidate, BashDetection, DetectError, PythonAliasStatus, append_path_entries,
    build_child_env, collect_process_path_entries, detect_bash, detect_python, direct_git_bash,
    has_windowsapps_on_path, inspect_windowsapps_python_alias, is_git_bin_bash_wrapper,
    is_windowsapps_dir, is_wsl_bash_path,
};
use crate::exec::{
    ExecOptions, ExitSnapshot, KillReason, LaunchError, LaunchRequest, Runtime, launch,
};
use crate::output::{StreamEncoding, decode_bytes, read_window};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{DEFAULT_PROBE_TIMEOUT_MS, OUTPUT_CAP_BYTES};
use crate::shared::settings::is_windowsapps_order_kept;
use crate::shared::tools::ReachableExits;
use crate::win32::CREATE_NO_WINDOW;
use parse::{
    BashProbeParseInput, BashProbeParseTargets, build_bash_probe_command, build_which_probe,
    is_system32_path, parse_bash_probe_output, strip_exe_suffix,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PYTHON_ALIAS_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PYTHON_ORDER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Filter `native_tools` in canonical [`DOCTOR_TOOLS`] order into usable tool names (stripping
/// `.exe`, excluding System32 `find`/`sort`, and verifying `WindowsApps` Python aliases without
/// launching Store placeholders). Returns `None` if `cancel` fires before completion.
pub async fn available_tool_names(
    native_tools: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Option<Vec<String>> {
    let mut available = Vec::new();
    for &name in &DOCTOR_TOOLS {
        if cancel.is_cancelled() {
            return None;
        }
        let Some(path) = native_tools.get(name) else {
            continue;
        };
        if matches!(name, "find" | "sort") && is_system32_path(path) {
            continue;
        }
        if matches!(name, "python" | "python3") && is_windowsapps_dir(Path::new(path)) {
            match inspect_windowsapps_python_alias(
                Path::new(path),
                PYTHON_ALIAS_PROBE_TIMEOUT,
                cancel.clone(),
            )
            .await
            {
                Ok(PythonAliasStatus::Installed(_)) => {}
                Ok(PythonAliasStatus::Placeholder) => {
                    warnings.push(format!(
                        "{name} resolves to the Microsoft Store placeholder. Select an installed Python in Manage app execution aliases."
                    ));
                    continue;
                }
                Ok(PythonAliasStatus::Unknown)
                | Err(DetectError::Timeout { .. })
                | Err(DetectError::NotFound { .. }) => {
                    warnings.push(format!(
                        "{name} resolves to WindowsApps. An installed runtime could not be verified for this alias."
                    ));
                    continue;
                }
                Err(DetectError::Cancelled) => return None,
            }
        }
        available.push(strip_exe_suffix(name).to_string());
    }
    Some(available)
}

pub(super) struct ProbeRunOutput {
    pub(super) exit_code: i32,
    pub(super) timed_out: bool,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) stdout_truncated: bool,
}

pub(super) enum ProbeRunError {
    Cancelled,
    Launch(LaunchError),
}

pub(super) async fn run_probe_process(
    mut req: LaunchRequest,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ProbeRunOutput, ProbeRunError> {
    if cancel.is_cancelled() {
        return Err(ProbeRunError::Cancelled);
    }
    if req.session_close.is_none() {
        req.session_close = Some(cancel.clone());
    }
    let handle = launch(req).await.map_err(ProbeRunError::Launch)?;
    if cancel.is_cancelled() {
        let _ = handle.stop(KillReason::Shutdown, 0).await;
        return Err(ProbeRunError::Cancelled);
    }

    enum ProbeWake {
        Cancelled,
        Done(Option<ExitSnapshot>),
        TimedOut,
    }
    let mut done_rx = handle.subscribe_done();
    let wake = tokio::select! {
        biased;
        () = cancel.cancelled() => ProbeWake::Cancelled,
        res = done_rx.wait_for(Option::is_some) => ProbeWake::Done(res.ok().and_then(|guard| guard.clone())),
        () = tokio::time::sleep(timeout) => ProbeWake::TimedOut,
    };
    let (snap, timed_out) = match wake {
        ProbeWake::Cancelled => {
            let _ = handle.stop(KillReason::Shutdown, 0).await;
            return Err(ProbeRunError::Cancelled);
        }
        ProbeWake::Done(done) => {
            let snap = match done {
                Some(snap) => snap,
                None => handle.wait_settled().await,
            };
            let is_timeout = snap.timed_out;
            (snap, is_timeout)
        }
        ProbeWake::TimedOut => {
            let _ = handle.stop(KillReason::Timeout, 0).await;
            (handle.wait_settled().await, true)
        }
    };

    let stdout_page = read_window(handle.stdout(), Some(0), OUTPUT_CAP_BYTES, false, true);
    let stderr_page = read_window(handle.stderr(), Some(0), OUTPUT_CAP_BYTES, false, true);
    let stdout_truncated = stdout_page.truncated || handle.stdout().is_head_truncated();

    Ok(ProbeRunOutput {
        exit_code: snap.exit_code,
        timed_out,
        stdout: stdout_page.text,
        stderr: stderr_page.text,
        stdout_truncated,
    })
}

pub(super) enum BashDetectOutcome {
    Found(BashDetection),
    NotFound {
        candidates: Vec<BashCandidate>,
        env_value: Option<String>,
        env_directory: bool,
        git_path: Option<PathBuf>,
    },
}

impl BashDetectOutcome {
    pub(super) fn detection(&self) -> Option<&BashDetection> {
        match self {
            Self::Found(det) => Some(det),
            Self::NotFound { .. } => None,
        }
    }

    pub(super) fn bash_path(&self) -> Option<&Path> {
        self.detection().map(|d| d.path.as_path())
    }
}

pub(super) async fn detect_bash_outcome(
    cwd_display: &str,
    cancel: &CancellationToken,
) -> Result<BashDetectOutcome, Box<DoctorReport>> {
    // Force-refresh Bash detection so doctor always reflects current PATH / AGYRS_BASH state.
    match detect_bash(
        true,
        Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
        cancel.clone(),
    )
    .await
    {
        Ok(det) => Ok(BashDetectOutcome::Found(det)),
        Err(DetectError::Cancelled) => Err(Box::new(DoctorReport::cancelled(
            cwd_display.to_string(),
            Vec::new(),
            "Bash diagnosis cancelled.",
        ))),
        Err(DetectError::Timeout { candidates, .. }) => {
            let mut doc = DoctorReport::minimal_error(
                Some(ErrorCode::BashDetectionTimeout),
                host_error_hint(ErrorCode::BashDetectionTimeout).map(str::to_string),
                cwd_display.to_string(),
                Vec::new(),
                "Bash detection timed out. Check that the Git installation and PATH directories are accessible."
                    .to_string(),
            );
            doc.candidates = Some(candidates);
            doc.incomplete = Some(true);
            Err(Box::new(doc))
        }
        Err(DetectError::NotFound {
            candidates,
            env_value,
            env_directory,
            git_path,
            ..
        }) => Ok(BashDetectOutcome::NotFound {
            candidates,
            env_value,
            env_directory,
            git_path,
        }),
    }
}

pub(super) struct PreparedChildEnv {
    pub(super) vars: Vec<(String, String)>,
    pub(super) info: PreparedChildEnvInfo,
}

pub(super) struct PreparedChildEnvInfo {
    pub(super) host_path_env: String,
    pub(super) scrubbed_credentials: Vec<String>,
    pub(super) path_conversion: PathConversionInfo,
}

pub(super) async fn probe_windowsapps_python_dir(
    effective_path_env: &str,
    cancel: &CancellationToken,
) -> Result<Option<PathBuf>, DetectError> {
    if !is_windowsapps_order_kept() && has_windowsapps_on_path(effective_path_env) {
        match detect_python(false, PYTHON_ORDER_PROBE_TIMEOUT, cancel.clone()).await {
            Ok(p) => Ok(p.parent().map(Path::to_path_buf)),
            Err(DetectError::Cancelled) => Err(DetectError::Cancelled),
            Err(_) => Ok(None),
        }
    } else {
        Ok(None)
    }
}

pub(super) async fn prepare_child_env(
    detect: &BashDetectOutcome,
    missing_registry_paths: &[String],
    cwd_display: &str,
    cancel: &CancellationToken,
) -> Result<PreparedChildEnv, Box<DoctorReport>> {
    // Match `exec`'s WindowsApps PATH demotion so doctor observes the exact same child PATH.
    let host_path_env = collect_process_path_entries().join(";");
    let mut effective_path_env = host_path_env.clone();
    append_path_entries(&mut effective_path_env, missing_registry_paths);
    let real_python_dir = probe_windowsapps_python_dir(&effective_path_env, cancel)
        .await
        .map_err(|_| {
            Box::new(DoctorReport::cancelled(
                cwd_display.to_string(),
                Vec::new(),
                "Bash diagnosis cancelled.",
            ))
        })?;

    let built_env = build_child_env(detect.detection(), real_python_dir.as_deref(), true);
    let mut scrubbed_credentials = built_env.scrubbed_credentials.clone();
    scrubbed_credentials.sort();

    let path_conversion = PathConversionInfo {
        enabled: built_env.path_conversion,
        msys_no_pathconv: built_env.get("MSYS_NO_PATHCONV").map(str::to_string),
        msys2_arg_conv_excl: built_env.get("MSYS2_ARG_CONV_EXCL").map(str::to_string),
    };

    Ok(PreparedChildEnv {
        vars: built_env.vars,
        info: PreparedChildEnvInfo {
            host_path_env,
            scrubbed_credentials,
            path_conversion,
        },
    })
}

pub(super) struct BashProbeRunRequest<'a> {
    pub(super) bash_path: Option<&'a Path>,
    pub(super) git_path: Option<&'a Path>,
    pub(super) cwd_path: &'a Path,
    pub(super) cwd_display: &'a str,
    pub(super) which: Option<&'a str>,
    pub(super) one_shot: bool,
    pub(super) env_vars: Vec<(String, String)>,
}

#[derive(Default)]
struct ParallelGitProbe {
    version_line: Option<String>,
    longpaths: Option<String>,
    autocrlf: Option<String>,
    timed_out: bool,
}

async fn run_native_git_cmd(
    git_exe: &Path,
    args: &[&str],
    cwd: &Path,
    env_vars: &[(String, String)],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(Option<String>, bool), ()> {
    if cancel.is_cancelled() {
        return Err(());
    }
    let mut cmd = tokio::process::Command::new(git_exe);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(child) = cmd.spawn() else {
        return Ok((None, false));
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(()),
        res = child.wait_with_output() => match res {
            Ok(output) if output.status.success() => {
                let text = decode_bytes(&output.stdout, StreamEncoding::Auto, true);
                Ok((Some(text), false))
            }
            _ => Ok((None, false)),
        },
        () = tokio::time::sleep(timeout) => Ok((None, true)),
    }
}

async fn run_parallel_git_checks(
    git_exe: &Path,
    cwd: &Path,
    env_vars: &[(String, String)],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ParallelGitProbe, ()> {
    let (ver_res, cfg_res) = tokio::join!(
        run_native_git_cmd(git_exe, &["--version"], cwd, env_vars, timeout, cancel),
        run_native_git_cmd(
            git_exe,
            &["config", "--get-regexp", r"^core\.(longpaths|autocrlf)$"],
            cwd,
            env_vars,
            timeout,
            cancel,
        ),
    );
    let (ver_out, ver_to) = ver_res?;
    let (cfg_out, cfg_to) = cfg_res?;
    let mut probe = ParallelGitProbe {
        timed_out: ver_to || cfg_to,
        ..ParallelGitProbe::default()
    };
    if let Some(text) = ver_out {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            probe.version_line = Some(trimmed.replace("\r\n", "\n"));
        }
    }
    if let Some(text) = cfg_out {
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if let Some((key, val)) = line.split_once(' ') {
                match key {
                    "core.longpaths" => probe.longpaths = Some(val.to_string()),
                    "core.autocrlf" => probe.autocrlf = Some(val.to_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(probe)
}

fn same_git_install(detected: &Path, resolved: &str) -> bool {
    let norm = |p: &str| p.replace('\\', "/").to_ascii_lowercase();
    let a = norm(&detected.to_string_lossy());
    let b = norm(resolved);
    if a == b {
        return true;
    }
    // Git for Windows / MSYS2 maps `.../cmd/git.exe` <-> `.../{ucrt64,mingw64,clang64,clangarm64,mingw32}/bin/git.exe` or `.../bin/git.exe`.
    fn root(p: &str) -> Option<&str> {
        const SUFFIXES: [&str; 7] = [
            "/cmd/git.exe",
            "/ucrt64/bin/git.exe",
            "/mingw64/bin/git.exe",
            "/clang64/bin/git.exe",
            "/clangarm64/bin/git.exe",
            "/mingw32/bin/git.exe",
            "/bin/git.exe",
        ];
        SUFFIXES.iter().find_map(|suffix| p.strip_suffix(suffix))
    }
    root(&a).is_some() && root(&a) == root(&b)
}

#[derive(Default)]
pub(super) struct BashProbeOutcome {
    pub(super) native_tools: BTreeMap<String, String>,
    pub(super) git_config: BTreeMap<String, Option<String>>,
    pub(super) lookup: Option<WhichLookup>,
    pub(super) bash_version: Option<String>,
    pub(super) bash_search_path: Option<String>,
    pub(super) shell_cwd: Option<String>,
    pub(super) home_encoding: Option<HomeEncodingCheck>,
    pub(super) probe_exit_code: Option<i32>,
    pub(super) probe_timed_out: bool,
    pub(super) probe_remaining_stdout: String,
    pub(super) probe_stderr: String,
    pub(super) probe_ran: bool,
}

fn warn_on_bash_path_anomalies(bash_path: &Path, warnings: &mut Vec<String>) {
    if is_wsl_bash_path(bash_path) {
        warnings.push(format!(
            "{} is a Windows WSL bash.exe shim, not MSYS2 git-bash",
            bash_path.display()
        ));
    }
    if is_git_bin_bash_wrapper(bash_path) {
        let direct = direct_git_bash(bash_path);
        let suggested = if direct != *bash_path {
            direct.display().to_string()
        } else {
            bash_path
                .to_string_lossy()
                .replace(r"\bin\bash.exe", r"\usr\bin\bash.exe")
                .replace("/bin/bash.exe", "/usr/bin/bash.exe")
        };
        warnings.push(format!(
            "Git\\bin\\bash.exe starts an extra wrapper process. Set AGYRS_BASH to {suggested} for direct interpreter startup."
        ));
    }
}

pub(super) async fn run_bash_probe(
    req: BashProbeRunRequest<'_>,
    warnings: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<BashProbeOutcome, Box<DoctorReport>> {
    let mut out = BashProbeOutcome {
        git_config: BTreeMap::from([
            ("core.autocrlf".to_string(), None),
            ("core.longpaths".to_string(), None),
        ]),
        lookup: req.which.map(|name| WhichLookup {
            name: name.to_string(),
            shell: WhichShell::Bash,
            kind: None,
            selected_path: None,
            paths: Vec::new(),
        }),
        ..BashProbeOutcome::default()
    };

    if let Some(bash_path) = req.bash_path {
        warn_on_bash_path_anomalies(bash_path, warnings);

        let parallel_git = req.git_path.filter(|p| p.is_file());
        let which_cmd = req.which.map(build_which_probe);
        let probe_timeout = Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS);
        let git_env_clone = parallel_git.map(|_| req.env_vars.clone());
        let launch_req = LaunchRequest {
            runtime: Runtime::Bash,
            executable: bash_path.to_path_buf(),
            command: build_bash_probe_command(which_cmd.as_deref(), parallel_git.is_none()),
            cwd: req.cwd_path.to_path_buf(),
            wsl_context: None,
            extra_env: Vec::new(),
            env: req.env_vars,
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            reachable_exits: ReachableExits::from_one_shot(req.one_shot),
            session_id: None,
            session_close: Some(cancel.clone()),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
        };

        let (bash_res, git_res) = match (parallel_git, git_env_clone.as_deref()) {
            (Some(git_exe), Some(env_slice)) => {
                let (b, g) = tokio::join!(
                    run_probe_process(launch_req, probe_timeout, cancel),
                    run_parallel_git_checks(
                        git_exe,
                        req.cwd_path,
                        env_slice,
                        probe_timeout,
                        cancel
                    ),
                );
                (b, Some(g))
            }
            _ => (
                run_probe_process(launch_req, probe_timeout, cancel).await,
                None,
            ),
        };

        match bash_res {
            Ok(probe) => {
                out.probe_ran = true;
                out.probe_exit_code = Some(probe.exit_code);
                out.probe_timed_out = probe.timed_out;
                out.probe_stderr = probe.stderr;

                if !probe.timed_out && probe.exit_code < 0 {
                    check_post_probe_cwd_error(
                        req.cwd_path,
                        req.cwd_display,
                        warnings,
                        cancel,
                        "Bash diagnosis cancelled.",
                    )
                    .await?;
                }

                let userprofile = std::env::var("USERPROFILE").ok();
                let host_home_set = std::env::var_os("HOME").is_some_and(|v| !v.is_empty());
                let parsed = parse_bash_probe_output(
                    &BashProbeParseInput {
                        stdout: &probe.stdout,
                        exit_code: probe.exit_code,
                        timed_out: probe.timed_out,
                        userprofile: userprofile.as_deref(),
                        host_home_env_set: host_home_set,
                    },
                    &mut BashProbeParseTargets {
                        lookup: &mut out.lookup,
                        native_tools: &mut out.native_tools,
                        git_config: &mut out.git_config,
                        warnings,
                    },
                );
                out.bash_version = parsed.bash_version;
                out.bash_search_path = parsed.bash_search_path;
                out.shell_cwd = parsed.shell_cwd;
                out.home_encoding = Some(parsed.home_encoding);
                out.probe_remaining_stdout = parsed.remaining_stdout;

                if let (Some(detected_git), Some(git_outcome)) = (parallel_git, git_res)
                    && let Some(resolved_git) = out.native_tools.get("git").cloned()
                {
                    let final_git = if same_git_install(detected_git, &resolved_git) {
                        git_outcome
                    } else if let Some(env_slice) = git_env_clone.as_deref() {
                        run_parallel_git_checks(
                            Path::new(&resolved_git),
                            req.cwd_path,
                            env_slice,
                            probe_timeout,
                            cancel,
                        )
                        .await
                    } else {
                        Ok(ParallelGitProbe::default())
                    };
                    match final_git {
                        Ok(g) => {
                            if g.timed_out {
                                warnings.push(
                                    "Git version or configuration lookup timed out after Bash was verified."
                                        .to_string(),
                                );
                            }
                            if let Some(ver) = g.version_line {
                                if !out.probe_remaining_stdout.is_empty() {
                                    out.probe_remaining_stdout.push('\n');
                                }
                                out.probe_remaining_stdout.push_str(&ver);
                            }
                            if let Some(lp) = g.longpaths {
                                out.git_config
                                    .insert("core.longpaths".to_string(), Some(lp));
                            }
                            if let Some(ac) = g.autocrlf {
                                out.git_config.insert("core.autocrlf".to_string(), Some(ac));
                            }
                        }
                        Err(()) => {
                            return Err(Box::new(DoctorReport::cancelled(
                                req.cwd_display.to_string(),
                                std::mem::take(warnings),
                                "Bash diagnosis cancelled.",
                            )));
                        }
                    }
                }
            }
            Err(ProbeRunError::Cancelled) => {
                return Err(Box::new(DoctorReport::cancelled(
                    req.cwd_display.to_string(),
                    std::mem::take(warnings),
                    "Bash diagnosis cancelled.",
                )));
            }
            Err(ProbeRunError::Launch(launch_err)) => {
                check_post_probe_cwd_error(
                    req.cwd_path,
                    req.cwd_display,
                    warnings,
                    cancel,
                    "Bash diagnosis cancelled.",
                )
                .await?;
                out.probe_ran = true;
                out.probe_exit_code = Some(-1);
                out.probe_stderr = launch_err.message;
            }
        }
    }

    if let Some(ref mut which) = out.lookup {
        which.selected_path = (which.kind.as_deref() == Some("file"))
            .then(|| which.paths.first().cloned())
            .flatten();
    }

    Ok(out)
}

#[cfg(test)]
#[path = "doctor_probes_tests.rs"]
mod tests;
