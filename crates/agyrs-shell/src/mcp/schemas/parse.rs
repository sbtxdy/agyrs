//! Strict `#[serde(deny_unknown_fields)]` argument parsers and cross-field validators for shell MCP tools.

use crate::exec::{ExecOptions, Runtime};
use crate::jobs::{
    JobListRequest, JobListStatus, ReadJobRequest, ReadOptions, ReadySpec, StopJobRequest,
    StopJobsRequest, StreamSelection, WriteJobRequest,
};
use crate::output::StreamEncoding;
use crate::session::{BatchRequest, ExecuteRequest, JobStartReady, OneShotExecInput};
use crate::shared::limits::{
    DEFAULT_JOB_WAIT_MS, MAX_BATCH_COMMANDS, MAX_GRACEFUL_MS, MAX_JOB_WAIT_MS,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;

/// Host-injected top-level metadata keys tolerated by strict MCP argument parsers
/// (e.g. Antigravity's `toolSummary` UI label).
const HOST_TOP_LEVEL_EXTRA_KEYS: &[&str] = &["toolSummary"];

fn parse_strict<T: for<'de> Deserialize<'de>>(mut args: Value) -> Result<T, String> {
    if let Some(obj) = args.as_object_mut() {
        for key in HOST_TOP_LEVEL_EXTRA_KEYS {
            obj.remove(*key);
        }
    }
    crate::shared::schemas::reject_v3_legacy_keys(&args)?;
    serde_json::from_value::<T>(args).map_err(|err| err.to_string())
}

fn require_non_empty_opt(val: Option<&str>, field: &str) -> Result<(), String> {
    if val.is_some_and(str::is_empty) {
        return Err(format!("{field} must be a non-empty string."));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobStartOptionsInput {
    merge_stderr: Option<bool>,
    strip_ansi: Option<bool>,
    encoding: Option<StreamEncoding>,
}

// Flat explicit fields instead of #[serde(flatten)] because Serde forbids combining flatten with deny_unknown_fields.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobStartReadyInput {
    text: Option<String>,
    port: Option<u16>,
    abort_on_text: Option<Vec<String>>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    abort_on_error: bool,
    line_end: Option<bool>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    regex: bool,
    stream: Option<StreamSelection>,
    #[serde(
        default = "crate::shared::default_true",
        deserialize_with = "crate::shared::deserialize_null_default_true"
    )]
    case_sensitive: bool,
    wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobStartArgs {
    command: String,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    shell: Runtime,
    cwd: Option<String>,
    stdin: Option<String>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    interactive: bool,
    timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    login: bool,
    options: Option<JobStartOptionsInput>,
    ready: Option<JobStartReadyInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogReadArgs {
    failure_context: Option<bool>,
    job_id: Option<String>,
    log_id: Option<String>,
    stream: Option<StreamSelection>,
    offset_bytes: Option<u64>,
    stderr_offset_bytes: Option<u64>,
    options: Option<ReadOptions>,
    include_command: Option<bool>,
    include_output: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobWaitArgs {
    job_id: Option<String>,
    job_ids: Option<Vec<String>>,
    mode: Option<String>,
    wait_ms: Option<u64>,
    offset_bytes: Option<u64>,
    stderr_offset_bytes: Option<u64>,
    ready: Option<ReadySpec>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    wait_for_output: bool,
    include_output: Option<bool>,
    #[serde(default)]
    verify_compact: Option<crate::exec::VerifyCompact>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobListArgs {
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    status: JobListStatus,
    cwd: Option<String>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    include_logs: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobKillArgs {
    job_id: Option<String>,
    job_ids: Option<Vec<String>>,
    graceful_ms: Option<u64>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    discard: bool,
}

/// Parsed target for `job_kill`.
pub enum ParsedJobKill {
    Single(StopJobRequest),
    Batch(StopJobsRequest),
}

pub fn parse_exec_args(mut args: Value) -> Result<ExecuteRequest, String> {
    let foreground_wait = args
        .as_object_mut()
        .and_then(|obj| obj.remove("foreground_wait_ms"));
    let mut req = parse_strict::<OneShotExecInput>(args)?.into_execute_request()?;
    req.foreground_wait_ms = serde_json::from_value(foreground_wait.unwrap_or_default())
        .map_err(|err| format!("foreground_wait_ms: {err}"))?;
    req.one_shot = false;
    Ok(req)
}

pub fn parse_job_start_args(args: Value) -> Result<ExecuteRequest, String> {
    let parsed: JobStartArgs = parse_strict(args)?;
    let options = match parsed.options {
        Some(o) => ExecOptions {
            merge_stderr: o.merge_stderr,
            strip_ansi: o.strip_ansi,
            encoding: o.encoding,
            ..ExecOptions::default()
        },
        None => ExecOptions::default(),
    };
    let ready = parsed.ready.map(|r| JobStartReady {
        spec: ReadySpec {
            text: r.text,
            regex: r.regex,
            case_sensitive: r.case_sensitive,
            line_end: r.line_end,
            port: r.port,
            stream: r.stream,
            abort_on_text: r.abort_on_text,
            abort_on_error: r.abort_on_error,
        },
        wait_ms: r.wait_ms,
    });
    let req = ExecuteRequest {
        command: parsed.command,
        native_args: None,
        shell: parsed.shell,
        cwd: parsed.cwd,
        stdin: parsed.stdin,
        interactive: parsed.interactive,
        login: parsed.login,
        timeout_ms: parsed.timeout_ms,
        foreground_wait_ms: None,
        verify_record: None,
        options,
        run_in_background: true,
        ready,
        compact: None,
        one_shot: false,
    };
    Ok(req)
}

pub(crate) fn parse_job_write_args(args: Value) -> Result<WriteJobRequest, String> {
    let req: WriteJobRequest = parse_strict(args)?;
    req.validate()?;
    Ok(req)
}

pub(crate) fn parse_batch_page_args(mut args: Value) -> Result<String, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Page {
        result_cursor: String,
        options: Option<ExecOptions>,
        #[serde(rename = "cwd")]
        _cwd: Option<String>,
    }

    // Tolerate optional nulls from hosts. A cursor can never launch commands.
    if let Some(map) = args.as_object_mut() {
        map.retain(|key, value| match key.as_str() {
            "commands"
            | "resume_id"
            | "concurrency"
            | "foreground_wait_ms"
            | "fail_fast"
            | "omit_passing_output"
            | "shell"
            | "timeout_ms"
            | "login" => !value.is_null(),
            _ => true,
        });
    }
    let page: Page = parse_strict(args)
        .map_err(|err| format!("Pass result_cursor alone to read a batch page. {err}"))?;
    if page
        .options
        .is_some_and(|options| options != ExecOptions::default())
    {
        return Err("Pass result_cursor without execution options.".into());
    }
    if page.result_cursor.len() != 32 || !page.result_cursor.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Expected the result_cursor from the preceding batch page.".into());
    }
    Ok(page.result_cursor)
}

pub fn parse_exec_batch_args(mut args: Value) -> Result<BatchRequest, String> {
    if let Some(map) = args.as_object_mut()
        && map.get("result_cursor") == Some(&Value::Null)
    {
        map.remove("result_cursor");
    }
    if let Some(items) = args.get("commands").and_then(Value::as_array)
        && let Some(index) = items.iter().position(Value::is_string)
    {
        return Err(format!(
            "commands[{index}] must be an object. Pass the command object directly without serializing it to a JSON string."
        ));
    }
    parse_strict(args)
}

pub fn parse_log_read_args(args: Value) -> Result<ReadJobRequest, String> {
    let parsed: LogReadArgs = parse_strict(args)?;
    if parsed.job_id.is_some() == parsed.log_id.is_some() {
        return Err("Supply one job_id or log_id.".to_string());
    }
    require_non_empty_opt(parsed.job_id.as_deref(), "job_id")?;
    require_non_empty_opt(parsed.log_id.as_deref(), "log_id")?;
    let req = ReadJobRequest {
        failure_context: parsed.failure_context.unwrap_or_default(),
        job_id: parsed.job_id,
        log_id: parsed.log_id,
        stream: parsed.stream,
        offset_bytes: parsed.offset_bytes,
        stderr_offset_bytes: parsed.stderr_offset_bytes,
        wait_ms: None,
        wait_for_output: false,
        ready: None,
        include_output: parsed.include_output,
        include_command: parsed.include_command,
        compact: None,
        options: parsed.options.unwrap_or_default(),
    };
    req.validate_failure_context()?;
    Ok(req)
}

#[derive(serde::Serialize)]
pub struct MultiWait {
    pub job_ids: Vec<String>,
    pub mode: Option<String>,
    pub wait_ms: Option<u64>,
}

pub fn parse_multi_wait(args: Value) -> Result<MultiWait, String> {
    let parsed: JobWaitArgs = parse_strict(args)?;
    if parsed.job_id.is_some()
        || parsed.offset_bytes.is_some()
        || parsed.stderr_offset_bytes.is_some()
        || parsed.wait_for_output
        || parsed.include_output.is_some()
        || parsed.verify_compact.is_some()
        || parsed
            .ready
            .is_some_and(|ready| ready != ReadySpec::default())
    {
        return Err(
            "job_ids accepts only mode and wait_ms. Use job_id for output or readiness.".into(),
        );
    }
    let req = MultiWait {
        job_ids: parsed.job_ids.unwrap_or_default(),
        mode: parsed.mode,
        wait_ms: parsed.wait_ms,
    };
    if !(1..=MAX_BATCH_COMMANDS).contains(&req.job_ids.len())
        || req
            .job_ids
            .iter()
            .any(|id| id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control))
        || req.job_ids.iter().collect::<HashSet<_>>().len() != req.job_ids.len()
    {
        return Err(format!(
            "job_ids requires 1-{MAX_BATCH_COMMANDS} distinct job IDs"
        ));
    }
    if !matches!(req.mode.as_deref(), None | Some("any" | "all")) {
        return Err("mode must be any or all".into());
    }
    if req
        .wait_ms
        .is_some_and(|ms| !(1..=MAX_JOB_WAIT_MS).contains(&ms))
    {
        return Err(format!("wait_ms must be between 1 and {MAX_JOB_WAIT_MS}"));
    }
    Ok(req)
}

pub fn parse_job_wait_args(args: Value) -> Result<ReadJobRequest, String> {
    let parsed: JobWaitArgs = parse_strict(args)?;
    if parsed.job_ids.is_some() || parsed.mode.is_some() {
        return Err("Use job_ids with mode, or job_id on its own.".into());
    }
    if parsed.job_id.as_deref().is_none_or(str::is_empty) {
        return Err("job_id must be a non-empty string.".to_string());
    }
    if let Some(wms) = parsed.wait_ms
        && (wms == 0 || wms > MAX_JOB_WAIT_MS)
    {
        return Err(format!(
            "wait_ms must be between 1 and {MAX_JOB_WAIT_MS}; repeat call to keep waiting."
        ));
    }
    let req = ReadJobRequest {
        job_id: parsed.job_id,
        failure_context: false,
        log_id: None,
        stream: None,
        offset_bytes: parsed.offset_bytes,
        stderr_offset_bytes: parsed.stderr_offset_bytes,
        wait_ms: Some(parsed.wait_ms.unwrap_or(DEFAULT_JOB_WAIT_MS)),
        wait_for_output: parsed.wait_for_output,
        ready: parsed.ready,
        include_output: parsed.include_output,
        include_command: None,
        compact: None,
        options: ReadOptions {
            verify_compact: parsed.verify_compact,
            ..ReadOptions::default()
        },
    };
    Ok(req)
}

pub fn parse_job_list_args(args: Value) -> Result<JobListRequest, String> {
    let parsed: JobListArgs = parse_strict(args)?;
    let req = JobListRequest {
        status: parsed.status,
        cwd: parsed.cwd,
        include_logs: parsed.include_logs,
    };
    Ok(req)
}

fn job_kill_target_err() -> String {
    format!("Supply one job_id or up to {MAX_BATCH_COMMANDS} distinct job_ids.")
}

pub fn parse_job_kill_args(args: Value, include_command: bool) -> Result<ParsedJobKill, String> {
    let parsed: JobKillArgs = parse_strict(args)?;
    if parsed.job_id.is_some() == parsed.job_ids.is_some() {
        return Err(job_kill_target_err());
    }
    let graceful_ms = parsed.graceful_ms.unwrap_or(0);
    if graceful_ms > MAX_GRACEFUL_MS {
        return Err(format!(
            "graceful_ms must be between 0 and {MAX_GRACEFUL_MS}."
        ));
    }
    let include_command = Some(include_command);

    if let Some(job_id) = parsed.job_id {
        if job_id.is_empty() {
            return Err("job_id must be a non-empty string.".to_string());
        }
        return Ok(ParsedJobKill::Single(StopJobRequest {
            job_id,
            graceful_ms,
            discard: parsed.discard,
            include_command,
        }));
    }

    let job_ids = parsed.job_ids.unwrap_or_default();
    let mut seen = HashSet::with_capacity(job_ids.len());
    if job_ids.is_empty()
        || job_ids.len() > MAX_BATCH_COMMANDS
        || job_ids
            .iter()
            .any(|id| id.is_empty() || !seen.insert(id.as_str()))
    {
        return Err(job_kill_target_err());
    }
    Ok(ParsedJobKill::Batch(StopJobsRequest {
        job_ids,
        graceful_ms,
        discard: parsed.discard,
        include_command,
    }))
}
