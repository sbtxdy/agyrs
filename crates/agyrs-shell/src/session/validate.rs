//! Upfront execution request types and parameter validation shared by `exec`,
//! `job_start`, `exec_batch`, and one-shot CLI execution.

use crate::exec::{ExecOptions, Runtime, validate_command_and_stdin};
use crate::jobs::{ReadySpec, validate_readiness};
use crate::output::compile_log_pattern;
use crate::shared::limits::{FOREGROUND_MS, MAX_JOB_WAIT_MS, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS};
use crate::shared::win_path::is_batch_path;
use crate::win32::{MAX_WIN32_CMDLINE_UTF16, SpawnSpec};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Startup readiness configuration accepted by `job_start`.
// Intentionally omits deny_unknown_fields because #[serde(flatten)] breaks strict unknown-field checks; MCP parses JobStartReadyInput first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStartReady {
    #[serde(flatten)]
    pub spec: ReadySpec,
    pub wait_ms: Option<u64>,
}

/// Strict one-shot CLI stdin JSON input (`agyrs exec --stdin-json`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneShotExecInput {
    pub command: Option<String>,
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub shell: Option<Runtime>,
    pub cwd: Option<String>,
    pub stdin: Option<String>,
    pub timeout_ms: Option<u64>,
    pub login: Option<bool>,
    pub verify_record: Option<bool>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    pub options: ExecOptions,
}

impl OneShotExecInput {
    /// Convert validated CLI stdin input into a unified [`ExecuteRequest`] with `one_shot: true`.
    pub fn into_execute_request(self) -> Result<ExecuteRequest, String> {
        let (command, shell) = match (self.command, self.program, &self.args) {
            (Some(command), None, None) => (command, self.shell.unwrap_or_default()),
            (None, Some(program), Some(args)) => {
                if self.shell.is_some() || self.login.is_some() {
                    return Err("program/args cannot be combined with shell or login.".into());
                }
                if program.trim().is_empty()
                    || program.contains('\0')
                    || args.iter().any(|arg| arg.contains('\0'))
                {
                    return Err(
                        "program must be nonempty; program/args must not contain NUL.".into(),
                    );
                }
                let raw_units = program.encode_utf16().count()
                    + args
                        .iter()
                        .map(|arg| 1 + arg.encode_utf16().count())
                        .sum::<usize>();
                // Keep the original unquoted request cap independent of CreateProcessW's NUL.
                // Batch shims within this cap use the cmd.exe-specific SPAWN_FAILED path.
                const MAX_RAW_ARGV_UTF16: usize = 32_767;
                if raw_units > MAX_RAW_ARGV_UTF16 {
                    return Err(format!(
                        "program/args exceed the request limit ({MAX_RAW_ARGV_UTF16} UTF-16 code units before quoting, including separators). Shorten arguments or use stdin if supported."
                    ));
                }
                if !is_batch_path(Path::new(&program))
                    && !SpawnSpec::win32_command_line_fits(&program, args)
                {
                    return Err(format!(
                        "program/args exceed the Windows command-line limit ({MAX_WIN32_CMDLINE_UTF16} UTF-16 code units after quoting). Shorten arguments or use stdin if supported."
                    ));
                }
                (program, Runtime::Native)
            }
            _ => {
                return Err(
                    "Specify either command or program with args (use [] for none).".into(),
                );
            }
        };
        Ok(ExecuteRequest {
            command,
            native_args: self.args,
            shell,
            cwd: self.cwd,
            stdin: self.stdin,
            login: self.login.unwrap_or_default(),
            timeout_ms: self.timeout_ms,
            foreground_wait_ms: None,
            verify_record: self.verify_record,
            options: self.options,
            run_in_background: false,
            ready: None,
            compact: None,
            one_shot: true,
        })
    }
}

/// Unified single-command execution request supporting `exec`, `job_start` (with optional
/// `ready`), and one-shot CLI foreground execution (`one_shot: true`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecuteRequest {
    pub command: String,
    #[serde(skip)]
    pub(crate) native_args: Option<Vec<String>>,
    #[serde(default)]
    pub shell: Runtime,
    pub cwd: Option<String>,
    pub stdin: Option<String>,
    #[serde(default)]
    pub login: bool,
    pub timeout_ms: Option<u64>,
    pub foreground_wait_ms: Option<u64>,
    pub verify_record: Option<bool>,
    #[serde(default)]
    pub options: ExecOptions,
    #[serde(default)]
    pub run_in_background: bool,
    pub ready: Option<JobStartReady>,
    pub compact: Option<bool>,
    #[serde(default)]
    pub one_shot: bool,
}

impl ExecuteRequest {
    pub(super) fn effective_background(&self) -> bool {
        self.run_in_background || self.ready.is_some()
    }
}

/// Optional precompiled output filter produced by [`validate_execute_request`].
#[derive(Debug, Clone)]
pub struct ValidatedExec {
    pub filter: Option<Regex>,
}

/// Validate execution request arguments before allocating concurrency slots.
///
/// Errors returned here map to MCP `-32602` invalid-parameter responses.
pub fn validate_execute_request(req: &ExecuteRequest) -> Result<ValidatedExec, String> {
    let mut cache = HashMap::new();
    validate_execute_request_with_cache(req, &mut cache)
}

pub(crate) fn validate_execute_request_with_cache(
    req: &ExecuteRequest,
    filter_cache: &mut HashMap<(String, bool), Regex>,
) -> Result<ValidatedExec, String> {
    validate_command_and_stdin(&req.command, req.stdin.as_deref())?;
    if (req.shell == Runtime::Native) != req.native_args.is_some()
        || (req.native_args.is_some() && req.effective_background())
    {
        return Err("Native argv requires foreground exec with program and args.".into());
    }
    if req.login && !req.shell.supports_login() {
        return Err("login requires Bash.".to_string());
    }
    if let Some(tms) = req.timeout_ms
        && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&tms)
    {
        return Err(format!(
            "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}."
        ));
    }
    if let Some(fms) = req.foreground_wait_ms
        && fms > FOREGROUND_MS
    {
        return Err(format!(
            "foreground_wait_ms must be between 0 and {FOREGROUND_MS}."
        ));
    }

    if req.one_shot && req.ready.is_some() {
        return Err("ready is not supported in one-shot execution.".to_string());
    }
    if req.one_shot && req.run_in_background {
        return Err("run_in_background is not supported in one-shot execution.".to_string());
    }

    // Validate option bounds and encoding compatibility; cache regex compilation across batch items.
    req.options.validate_without_filter()?;

    let filter = match req.options.filter_regex.as_ref() {
        Some(pat) => {
            let ci = !req.options.case_sensitive.unwrap_or(true);
            let key = (pat.clone(), ci);
            if let Some(re) = filter_cache.get(&key) {
                Some(re.clone())
            } else {
                let re = compile_log_pattern(pat, ci)?;
                filter_cache.insert(key, re.clone());
                Some(re)
            }
        }
        None => None,
    };

    if let Some(ready) = &req.ready {
        if let Some(wms) = ready.wait_ms
            && (wms == 0 || wms > MAX_JOB_WAIT_MS)
        {
            return Err(format!(
                "ready.wait_ms must be between 1 and {MAX_JOB_WAIT_MS}."
            ));
        }
        validate_readiness(&ready.spec)?;
    }

    Ok(ValidatedExec { filter })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_execute_request_rejects_invalid_inputs_before_launch() {
        let bad_cmd = ExecuteRequest {
            command: "   ".to_string(),
            ..ExecuteRequest::default()
        };
        assert!(validate_execute_request(&bad_cmd).is_err());

        let bad_login = ExecuteRequest {
            command: "Write-Output 1".to_string(),
            shell: Runtime::Pwsh,
            login: true,
            ..ExecuteRequest::default()
        };
        assert!(validate_execute_request(&bad_login).is_err());

        let bad_timeout = ExecuteRequest {
            command: "echo hi".to_string(),
            timeout_ms: Some(500),
            ..ExecuteRequest::default()
        };
        assert!(validate_execute_request(&bad_timeout).is_err());
    }

    #[test]
    fn startup_port_validation_is_independent_of_stderr_merging() {
        for merge in [false, true] {
            let request = |port| ExecuteRequest {
                command: "echo ok".into(),
                ready: Some(JobStartReady {
                    spec: ReadySpec { port },
                    wait_ms: Some(1),
                }),
                options: ExecOptions {
                    merge_stderr: Some(merge),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(validate_execute_request(&request(None)).is_err());
            assert!(validate_execute_request(&request(Some(0))).is_err());
            assert!(validate_execute_request(&request(Some(8080))).is_ok());
        }
    }

    #[test]
    fn one_shot_exec_input_treats_optional_nulls_as_defaults_and_rejects_unknown_fields() {
        let with_nulls: OneShotExecInput = serde_json::from_str(
            r#"{"command":"echo ok","shell":null,"cwd":null,"stdin":null,"timeout_ms":null,"login":null,"options":null}"#,
        )
        .expect("optional null fields must deserialize to defaults");
        let with_nulls = with_nulls.into_execute_request().unwrap();
        assert_eq!(with_nulls.command, "echo ok");
        assert_eq!(with_nulls.shell, Runtime::Bash);
        assert_eq!(with_nulls.cwd, None);
        assert_eq!(with_nulls.stdin, None);
        assert_eq!(with_nulls.timeout_ms, None);
        assert!(!with_nulls.login);
        assert_eq!(with_nulls.options, ExecOptions::default());

        let unknown =
            serde_json::from_str::<OneShotExecInput>(r#"{"command":"echo ok","extra":true}"#);
        assert!(unknown.is_err(), "unknown fields must still be rejected");
    }
}
