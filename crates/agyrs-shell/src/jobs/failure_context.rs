//! Bounded failure evidence under the existing prepared log read leases.
use super::ReadTarget;
use crate::exec::Runtime;
use crate::output::{
    BuildOutputCompactor, CheckCapture, StreamEncoding, failure_detail, git_bash_path_hint,
};
use crate::shared::limits::{FAILURE_TAIL_BYTES, OUTPUT_CAP_BYTES};
use serde_json::{Value, json};
use std::path::Path;

pub(super) async fn read(
    target: &ReadTarget,
    compactor: Option<&dyn BuildOutputCompactor>,
    screen_budget: Option<usize>,
    encoding: Option<StreamEncoding>,
) -> Option<Value> {
    let (mut metadata, cwd, audit_id, runtime, capture) = match target {
        ReadTarget::Job(job) => {
            let (metadata, state) = super::service::job_metadata(job, false);
            if state.exit_code.is_none() {
                let mut result = Value::Object(metadata);
                result["failure_context"] = json!({"state":"awaiting_exit"});
                return Some(result);
            }
            let code = state
                .exit_code
                .filter(|_| state.killed_by.is_none() && !state.kill_failed);
            let capture = CheckCapture::read_with_encoding(
                job.handle.stdout(),
                job.handle.stderr(),
                code,
                state.timed_out,
                encoding,
            );
            (
                Value::Object(metadata),
                &job.cwd,
                job.audit_id.as_deref(),
                job.runtime,
                capture,
            )
        }
        ReadTarget::Log(log) => {
            let code = log.killed_by.is_none().then_some(log.exit_code);
            let capture = CheckCapture::read_with_encoding(
                &log.stdout,
                &log.stderr,
                code,
                log.timed_out,
                encoding,
            );
            (
                json!({"log_id":log.log_id, "exit_code":log.exit_code,"audit_id":log.audit_id}),
                &log.cwd,
                log.audit_id.as_deref(),
                log.runtime,
                capture,
            )
        }
        ReadTarget::Missing => return None,
    };
    let screen_budget = screen_budget.unwrap_or(9800);
    let hint = (runtime == Runtime::Bash
        && capture
            .output
            .exit_code
            .is_some_and(|code| code != 0 && code != -1)
        && !capture.output.timed_out
        && metadata["hint"].is_null())
    .then(|| path_hint(&capture))
    .flatten();
    let budget = screen_budget.saturating_sub(metadata.to_string().len() + 180);
    metadata["failure_context"] = match compactor.and_then(|c| c.checks()) {
        Some(backend) => {
            backend
                .failure_context(Path::new(cwd), audit_id, capture, budget)
                .await
        }
        None => json!({"state":"unavailable"}),
    };
    // Preserve the backend's evidence budget. Only add a hint in space left after
    // serializing the context, including the JSON field and the envelope reserve.
    if let Some(hint) = hint
        && metadata["failure_context"].to_string().len() + json!({"hint": hint}).to_string().len()
            <= budget
    {
        metadata["hint"] = json!(hint);
    }
    Some(metadata)
}

fn path_hint(capture: &CheckCapture) -> Option<String> {
    let output = &capture.output;
    let detail = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    let (head, tail) = if detail.len() > OUTPUT_CAP_BYTES + FAILURE_TAIL_BYTES {
        let end = detail.floor_char_boundary(OUTPUT_CAP_BYTES);
        let start = detail.ceil_char_boundary(detail.len() - FAILURE_TAIL_BYTES);
        (&detail[..end], Some(&detail[start..]))
    } else {
        (detail.as_str(), None)
    };
    git_bash_path_hint(&failure_detail(head, tail))
}
