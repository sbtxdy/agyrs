//! Shared job/log service types, payload rendering helpers, working-directory
//! normalization, and re-exports for the read, wait, list, and kill services.

use crate::exec::ProcessHandle;
use crate::jobs::outcomes::{JobMetadataPayload, to_json_map};
use crate::jobs::registry::{JobRecord, JobStateSnapshot, JobStatus, RetainedLogRecord};
use crate::output::{
    OutputChannel, ReadHintHandle, StreamEncoding, probe_silence_with_elapsed,
    read_retained_tail_text_with_encoding, read_window_with_encoding,
    screen_page_bytes_for_budget_with_encoding,
};
use crate::shared::limits::FAILURE_TAIL_BYTES;
use crate::shared::settings::{configured_preview_bytes, is_strip_ansi_default};
use crate::shared::win_path::collapse_windows_path;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::sync::Arc;

pub(crate) fn unknown_job_hint(registry: &crate::jobs::registry::JobRegistry) -> &'static str {
    if registry.limits().reachable_exits.job_list {
        "Unknown job status. Use job_list on the original MCP connection to find session jobs."
    } else {
        "Unknown job status. Check the job_id and use the original MCP connection."
    }
}

/// Output stream filter used across `log_read`, `job_wait`, and readiness specs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamSelection {
    Stdout,
    Stderr,
    #[default]
    Both,
}

impl StreamSelection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Both => "both",
        }
    }

    pub const fn includes_stdout(self) -> bool {
        matches!(self, Self::Stdout | Self::Both)
    }

    pub const fn includes_stderr(self) -> bool {
        matches!(self, Self::Stderr | Self::Both)
    }

    pub fn includes_name(self, stream: &str) -> bool {
        match stream {
            "stdout" => self.includes_stdout(),
            "stderr" => self.includes_stderr(),
            _ => false,
        }
    }
}

/// Readiness specification supplied to `job_wait` or `job_start`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadySpec {
    /// TCP port whose listener must be owned by this job's process tree.
    #[serde(default)]
    pub port: Option<u16>,
}

/// Output paging, line selection, and ANSI options for `log_read` / `job_wait`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadOptions {
    #[serde(default)]
    pub tail_bytes: Option<usize>,
    /// Visible UTF-8 bytes already delivered from the rendered line at `offset_bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_offset_bytes: Option<usize>,
    /// As above, relative to `stderr_offset_bytes` for the independent stderr stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_visible_offset_bytes: Option<usize>,
    #[serde(default)]
    pub tail_lines: Option<usize>,
    #[serde(default)]
    pub filter_regex: Option<String>,
    #[serde(default)]
    pub context_lines: Option<usize>,
    #[serde(default)]
    pub max_matches: Option<usize>,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub strip_ansi: Option<bool>,
    #[serde(default)]
    pub encoding: Option<StreamEncoding>,
    #[serde(default)]
    pub verify_compact: Option<crate::exec::VerifyCompact>,
    #[serde(default)]
    pub digest: Option<bool>,
}

impl ReadOptions {
    pub fn effective_strip_ansi(&self) -> bool {
        self.strip_ansi.unwrap_or_else(is_strip_ansi_default)
    }
}

/// Target resolved by [`prepare_read`].
#[derive(Debug, Clone)]
pub enum ReadTarget {
    Job(Arc<JobRecord>),
    Log(Arc<RetainedLogRecord>),
    Missing,
}

impl ReadTarget {
    pub(super) fn read_hint_handle(&self) -> Option<ReadHintHandle> {
        match self {
            Self::Job(job) => Some(ReadHintHandle::JobId(job.job_id.clone())),
            Self::Log(log) => Some(ReadHintHandle::LogId(log.log_id.clone())),
            Self::Missing => None,
        }
    }

    pub(crate) fn merge_stderr(&self) -> bool {
        match self {
            Self::Job(job) => job.handle.merge_stderr(),
            Self::Log(log) => log.merge_stderr,
            Self::Missing => false,
        }
    }

    // Capture before selecting either stream. A later exit must not close an older page's cursor.
    pub(super) fn begin_selection(&self, streams: StreamSelection) -> SelectedPages {
        let job_state = match self {
            Self::Job(job) => Some(job.state_snapshot()),
            Self::Log(_) | Self::Missing => None,
        };
        SelectedPages {
            job_state,
            unselected: self
                .channels()
                .and_then(|(stdout, stderr)| UnselectedStream::capture(streams, stdout, stderr)),
            stdout: None,
            stderr: None,
        }
    }

    pub(crate) fn channels(&self) -> Option<(&OutputChannel, &OutputChannel)> {
        match self {
            Self::Job(job) => Some((job.handle.stdout(), job.handle.stderr())),
            Self::Log(log) => Some((&log.stdout, &log.stderr)),
            Self::Missing => None,
        }
    }
}

/// Options controlling [`job_payload`] rendering.
#[derive(Debug, Clone)]
pub struct PayloadRenderOptions {
    pub offset_bytes: Option<u64>,
    pub stderr_offset_bytes: Option<u64>,
    pub tail_bytes: Option<usize>,
    pub stream: Option<StreamSelection>,
    pub include_command: bool,
    pub summary: bool,
    pub strip_ansi: bool,
    pub encoding: Option<StreamEncoding>,
    pub skip_spill_stat: bool,
    pub skip_silence_probe: bool,
}

impl Default for PayloadRenderOptions {
    fn default() -> Self {
        Self {
            offset_bytes: None,
            stderr_offset_bytes: None,
            tail_bytes: None,
            stream: None,
            include_command: true,
            summary: false,
            strip_ansi: true,
            encoding: None,
            skip_spill_stat: false,
            skip_silence_probe: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedStreamPage {
    pub(crate) text: String,
    pub(crate) offset: u64,
    pub(crate) next_offset: u64,
    pub(crate) next_visible_offset: Option<usize>,
    pub(crate) bytes_total: u64,
    pub(crate) readable_bytes: u64,
    pub(crate) error: Option<String>,
    pub(crate) log_truncated: bool,
    pub(crate) match_count: Option<usize>,
    pub(crate) selection_truncated: bool,
    pub(crate) long_lines_skipped: usize,
    pub(crate) clipped_line_start: Option<u64>,
}

#[derive(Debug, Clone)]
pub(super) struct UnselectedStream {
    name: &'static str,
    stats: (u64, u64, Option<String>, bool),
}

impl UnselectedStream {
    fn capture(
        streams: StreamSelection,
        stdout: &OutputChannel,
        stderr: &OutputChannel,
    ) -> Option<Self> {
        let (name, channel) = match streams {
            StreamSelection::Stdout => ("stderr", stderr),
            StreamSelection::Stderr => ("stdout", stdout),
            StreamSelection::Both => return None,
        };
        Some(Self {
            name,
            stats: channel.read_stats(false),
        })
    }
}

#[derive(Debug)]
pub(crate) struct SelectedPages {
    pub(super) job_state: Option<JobStateSnapshot>,
    pub(super) unselected: Option<UnselectedStream>,
    pub(crate) stdout: Option<SelectedStreamPage>,
    pub(crate) stderr: Option<SelectedStreamPage>,
}

/// Build the full JSON map for a job (metadata + channel statistics/pages).
pub fn job_payload(job: &JobRecord, opts: &PayloadRenderOptions) -> Map<String, Value> {
    job_payload_with_snapshot(job, opts, None).0
}

pub(crate) fn job_payload_with_snapshot(
    job: &JobRecord,
    opts: &PayloadRenderOptions,
    pages: Option<&SelectedPages>,
) -> (Map<String, Value>, JobStateSnapshot) {
    let pages = pages.filter(|_| !opts.summary);
    let snap = pages
        .and_then(|pages| pages.job_state.clone())
        .unwrap_or_else(|| job.state_snapshot());
    let mut map = job_metadata_at(job, opts.include_command, &snap);
    let channel_map = channel_payload_inner(
        job.handle.stdout(),
        job.handle.stderr(),
        snap.status == JobStatus::Running,
        snap.exit_code.unwrap_or(0) != 0 || snap.kill_failed,
        opts,
        pages,
    );
    map.extend(channel_map);
    (map, snap)
}

pub(super) fn job_metadata(
    job: &JobRecord,
    include_command: bool,
) -> (Map<String, Value>, JobStateSnapshot) {
    let snap = job.state_snapshot();
    (job_metadata_at(job, include_command, &snap), snap)
}

fn job_metadata_at(
    job: &JobRecord,
    include_command: bool,
    snap: &JobStateSnapshot,
) -> Map<String, Value> {
    let running = snap.status == JobStatus::Running;

    let redacted_command =
        include_command.then(|| crate::audit::redact_command(&job.command, job.runtime.as_str()));
    let mut map = to_json_map(&JobMetadataPayload {
        job_id: &job.job_id,
        status: snap.status.as_str(),
        still_running: running,
        mode: job.mode.as_str(),
        shell: job.runtime.as_str(),
        command: redacted_command.as_deref(),
        cwd: &job.cwd,
        pid: job.pid(),
        started_at: format!("{:.3}", job.started_at()),
        ended_at: snap.ended_at.map(|dt| format!("{dt:.3}")),
        duration_ms: snap.duration_ms,
        exit_code: if running { None } else { snap.exit_code },
        error_code: snap.error_code,
        hint: (snap.error_code.is_some() || snap.kill_failed)
            .then_some(snap.hint.as_deref())
            .flatten(),
        timed_out: snap.timed_out,
        killed_by: snap.killed_by,
        kill_failed: snap.kill_failed,
        timeout_ms: job.timeout_ms(),
        audit_id: job.audit_id.as_deref(),
        warnings: &job.warnings,
    });
    if !running && let Some(receipt) = job.verification.get() {
        map.insert("verify_record".into(), receipt.clone());
    }

    map
}

fn channel_payload_inner(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    running: bool,
    failed: bool,
    opts: &PayloadRenderOptions,
    pages: Option<&SelectedPages>,
) -> Map<String, Value> {
    let stdout_log = stdout
        .spill_path()
        .map(|p| p.to_string_lossy().into_owned());
    let stderr_log = stderr
        .spill_path()
        .map(|p| p.to_string_lossy().into_owned());

    let mut result = Map::new();
    result.insert("log_truncated".to_string(), json!(false));
    result.insert(
        "log_path".to_string(),
        json!(stdout_log.clone().or_else(|| stderr_log.clone())),
    );
    result.insert("stdout_log_path".to_string(), json!(stdout_log));
    result.insert("stderr_log_path".to_string(), json!(stderr_log));

    let sel = opts.stream.unwrap_or(StreamSelection::Both);
    let mut unselected = if opts.summary {
        None
    } else if let Some(pages) = pages {
        pages.unselected.clone()
    } else {
        UnselectedStream::capture(sel, stdout, stderr)
    };
    let tail_budget = opts.tail_bytes.unwrap_or_else(configured_preview_bytes);
    let failure_tail =
        !running && failed && opts.offset_bytes.is_none() && opts.stderr_offset_bytes.is_none();

    let mut match_counts = Map::new();
    let mut selection_truncated = Map::new();
    let mut long_lines_skipped = Map::new();
    let mut spill_errors = Map::new();
    let mut any_log_truncated = false;

    for (stream_name, channel, preselected, req_offset) in [
        (
            "stdout",
            stdout,
            pages.and_then(|p| p.stdout.as_ref()),
            opts.offset_bytes,
        ),
        (
            "stderr",
            stderr,
            pages.and_then(|p| p.stderr.as_ref()),
            opts.stderr_offset_bytes,
        ),
    ] {
        // Raw windows and preselected pages both own their capture statistics.
        let stats = if !opts.summary && sel.includes_name(stream_name) {
            let (text, offset, next_offset, bytes_total, readable, error, log_truncated) =
                if let Some(pre) = preselected {
                    if let Some(visible) = pre.next_visible_offset {
                        let key = if stream_name == "stdout" {
                            "next_visible_offset"
                        } else {
                            "next_stderr_visible_offset"
                        };
                        result.insert(key.to_string(), json!(visible));
                    }
                    if let Some(mc) = pre.match_count {
                        match_counts.insert(stream_name.to_string(), json!(mc));
                    }
                    if pre.selection_truncated {
                        selection_truncated.insert(stream_name.to_string(), json!(true));
                    }
                    if pre.long_lines_skipped > 0 {
                        long_lines_skipped
                            .insert(stream_name.to_string(), json!(pre.long_lines_skipped));
                    }
                    (
                        Cow::Borrowed(pre.text.as_str()),
                        pre.offset,
                        pre.next_offset,
                        pre.bytes_total,
                        pre.readable_bytes,
                        pre.error.clone(),
                        pre.log_truncated,
                    )
                } else {
                    let win = read_window_with_encoding(
                        channel,
                        req_offset,
                        tail_budget,
                        req_offset.is_none(),
                        opts.strip_ansi,
                        opts.encoding,
                    );
                    (
                        Cow::Owned(win.text),
                        win.offset,
                        win.next_offset,
                        win.total_bytes,
                        win.readable_bytes,
                        win.spill_error,
                        win.log_truncated,
                    )
                };
            let next_key = if stream_name == "stdout" {
                "next_offset"
            } else {
                "next_stderr_offset"
            };
            result.insert(stream_name.to_string(), json!(text));
            result.insert(format!("{stream_name}_offset"), json!(offset));
            result.insert(next_key.to_string(), json!(next_offset));
            if failure_tail && readable < bytes_total {
                let limit = tail_budget.min(FAILURE_TAIL_BYTES);
                if let Some(tail) = read_retained_tail_text_with_encoding(
                    channel,
                    limit,
                    opts.strip_ansi,
                    opts.encoding,
                ) {
                    result.insert(format!("{stream_name}_tail"), json!(tail));
                }
            }
            (bytes_total, readable, error, log_truncated)
        } else if let Some(other) = unselected.take_if(|s| s.name == stream_name) {
            other.stats
        } else {
            channel.read_stats(opts.summary && !opts.skip_spill_stat && !running)
        };
        let (bytes_total, readable_bytes, stream_error, log_truncated) = stats;
        let missing_bytes = !running && readable_bytes < bytes_total;
        let stream_truncated = missing_bytes || log_truncated || stream_error.is_some();

        result.insert(format!("{stream_name}_bytes"), json!(bytes_total));
        result.insert(
            format!("{stream_name}_readable_bytes"),
            json!(readable_bytes),
        );
        result.insert(
            format!("{stream_name}_log_truncated"),
            json!(stream_truncated),
        );
        any_log_truncated |= stream_truncated;

        if let Some(err) = stream_error {
            spill_errors.insert(stream_name.to_string(), json!(err));
        }
    }

    if !match_counts.is_empty() {
        result.insert("match_count".to_string(), Value::Object(match_counts));
    }
    if !selection_truncated.is_empty() {
        result.insert(
            "selection_truncated".to_string(),
            Value::Object(selection_truncated),
        );
    }
    if !long_lines_skipped.is_empty() {
        result.insert(
            "long_lines_skipped".to_string(),
            Value::Object(long_lines_skipped),
        );
    }
    result.insert("log_truncated".to_string(), json!(any_log_truncated));
    if !spill_errors.is_empty() {
        result.insert("spill_error".to_string(), Value::Object(spill_errors));
    }

    result
}

pub(crate) fn build_target_payload(
    target: &ReadTarget,
    opts: &PayloadRenderOptions,
    pages: Option<&SelectedPages>,
) -> Map<String, Value> {
    match target {
        ReadTarget::Log(log) => {
            let mut map = Map::new();
            map.insert("log_id".to_string(), json!(log.log_id));
            map.insert("audit_id".to_string(), json!(log.audit_id));
            map.insert("exit_code".to_string(), json!(log.exit_code));
            let failed = log.failed || log.timed_out || log.exit_code != 0;
            map.extend(channel_payload_inner(
                &log.stdout,
                &log.stderr,
                false,
                failed,
                opts,
                pages,
            ));
            map
        }
        ReadTarget::Job(job) => {
            let (mut map, snap) = job_payload_with_snapshot(job, opts, pages);
            if snap.status == JobStatus::Running && !opts.skip_silence_probe {
                attach_silence_report(&mut map, &job.handle);
            }
            if let Some(hint) = snap.hint {
                map.insert("hint".to_string(), json!(hint));
            }
            map
        }
        ReadTarget::Missing => Map::new(),
    }
}

pub(crate) fn attach_silence_report(map: &mut Map<String, Value>, handle: &ProcessHandle) {
    let (age_ms, diag) = probe_silence_with_elapsed(
        handle.stdout(),
        Some(handle.stderr()),
        handle.merge_stderr(),
        Some(handle.elapsed_ms()),
    );
    if let Some(age) = age_ms {
        map.insert("last_output_age_ms".to_string(), json!(age));
    }
    if let Some(diag) = diag {
        if diag.is_interactive_prompt() {
            map.insert("interactive_prompt".to_string(), json!(diag.kind));
        }
        if !map.contains_key("hint") {
            let hint = match handle.active_process_tree_summary() {
                Some(tree) => format!("{} {tree}.", diag.hint),
                None => diag.hint,
            };
            map.insert("hint".to_string(), json!(hint));
        }
    }
}

/// Estimate safe raw-byte page size for follow-up `log_read` calls within `screen_budget`.
pub fn suggested_log_page_bytes(
    target: &ReadTarget,
    streams: &[&str],
    screen_budget: usize,
) -> usize {
    suggested_log_page_bytes_with_encoding(target, streams, screen_budget, None)
}

/// Same as [`suggested_log_page_bytes`], honoring an explicit `encoding` override.
pub fn suggested_log_page_bytes_with_encoding(
    target: &ReadTarget,
    streams: &[&str],
    screen_budget: usize,
    encoding: Option<StreamEncoding>,
) -> usize {
    let opts = PayloadRenderOptions {
        include_command: false,
        summary: true,
        skip_spill_stat: true,
        skip_silence_probe: true,
        ..PayloadRenderOptions::default()
    };
    let mut meta = build_target_payload(target, &opts, None);
    let settled = match target {
        ReadTarget::Job(job) => !job.is_running(),
        ReadTarget::Log(_) | ReadTarget::Missing => true,
    };
    let Some((stdout, stderr)) = target.channels() else {
        return screen_budget;
    };

    let mut ch_refs = Vec::with_capacity(streams.len());
    for &stream in streams {
        let ch = if stream == "stdout" { stdout } else { stderr };
        ch_refs.push(ch);
        let end = if !settled {
            9_007_199_254_740_991u64
        } else {
            ch.total_bytes()
        };
        meta.insert(stream.to_string(), json!(""));
        meta.insert(format!("{stream}_offset"), json!(end));
        let next_key = if stream == "stdout" {
            "next_offset"
        } else {
            "next_stderr_offset"
        };
        meta.insert(next_key.to_string(), json!(end));
    }
    let metadata_bytes = serde_json::to_string(&Value::Object(meta)).map_or(0, |s| s.len());
    screen_page_bytes_for_budget_with_encoding(
        &ch_refs,
        settled,
        metadata_bytes,
        screen_budget,
        encoding,
    )
}

/// Normalize a working directory path for `job_list.cwd` matching.
///
/// Normalizes `/` and `\`, resolves `.` / `..`, lowercases, and trims a trailing `\`
/// unless the path is a drive/UNC root.
pub(crate) fn directory_key(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let (root, collapsed) = collapse_windows_path(path);
    let lower = format!("{root}{collapsed}").to_lowercase();
    let root_len = root.to_lowercase().len();
    if lower.len() > root_len && lower.ends_with('\\') {
        lower[..lower.len() - 1].to_string()
    } else {
        lower
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::jobs::registry::{AuditTarget, JobRegistry, RegistryLimits};

    use std::path::PathBuf;

    pub(crate) fn test_registry() -> JobRegistry {
        JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        })
    }

    pub(crate) fn system_exe(name: &str) -> PathBuf {
        crate::env::system_tool(&[name])
    }

    pub(crate) fn spawn_test_handle(
        executable: PathBuf,
        args: Vec<String>,
        merge_stderr: bool,
        spill_dir: Option<PathBuf>,
    ) -> std::sync::Arc<crate::exec::ProcessHandle> {
        let spec = crate::win32::SpawnSpec {
            executable,
            args,
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr,
            use_job: true,
        };
        let spawned = crate::win32::spawn_process(&spec).expect("spawn test process");
        wrap_test_handle(spawned, merge_stderr, spill_dir)
    }

    pub(crate) fn wrap_test_handle(
        spawned: crate::win32::SpawnedProcess,
        merge_stderr: bool,
        spill_dir: Option<PathBuf>,
    ) -> std::sync::Arc<crate::exec::ProcessHandle> {
        crate::exec::ProcessHandle::from_spawned(crate::exec::ProcessHandleArgs {
            spawned,
            runtime: crate::exec::Runtime::Bash,
            cwd: std::env::temp_dir(),
            merge_stderr,
            stdout_encoding: crate::output::StreamEncoding::Auto,
            stderr_encoding: crate::output::StreamEncoding::Auto,
            strip_ansi: true,
            spill_dir,
            stdout_tap: None,
            stderr_tap: None,
            stdin_bytes: None,
            temp_script: None,
        })
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_spec_accepts_null_port_and_rejects_retired_fields() {
        let spec: ReadySpec = serde_json::from_str(r#"{"port":null}"#)
            .expect("null port must deserialize to default");
        assert_eq!(spec.port, None);
        assert!(
            serde_json::from_str::<ReadySpec>(r#"{"text":"ready"}"#).is_err(),
            "retired ready.text must be rejected"
        );
        assert!(
            serde_json::from_str::<ReadySpec>(r#"{"abort_on_error":true}"#).is_err(),
            "retired abort_on_error must be rejected"
        );
        assert!(
            serde_json::from_str::<ReadySpec>(r#"{"unknown_field":true}"#).is_err(),
            "deny_unknown_fields must still reject unknown fields"
        );
    }
}
