//! Bounded failure evidence under the existing prepared log read leases.
use super::ReadTarget;
use crate::output::{BuildOutputCompactor, CheckCapture};
use serde_json::{Value, json};
use std::path::Path;

pub(super) async fn read(
    target: &ReadTarget,
    compactor: Option<&dyn BuildOutputCompactor>,
    screen_budget: Option<usize>,
) -> Option<Value> {
    let (mut metadata, cwd, audit_id, capture) = match target {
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
            let capture = CheckCapture::read(
                job.handle.stdout(),
                job.handle.stderr(),
                code,
                state.timed_out,
            );
            (
                Value::Object(metadata),
                &job.cwd,
                job.audit_id.as_deref(),
                capture,
            )
        }
        ReadTarget::Log(log) => {
            let code = log.killed_by.is_none().then_some(log.exit_code);
            let capture = CheckCapture::read(&log.stdout, &log.stderr, code, log.timed_out);
            (
                json!({"log_id":log.log_id, "exit_code":log.exit_code,"audit_id":log.audit_id}),
                &log.cwd,
                log.audit_id.as_deref(),
                capture,
            )
        }
        ReadTarget::Missing => return None,
    };
    let budget = screen_budget
        .unwrap_or(9800)
        .saturating_sub(metadata.to_string().len() + 180);
    metadata["failure_context"] = match compactor.and_then(|c| c.checks()) {
        Some(backend) => {
            backend
                .failure_context(Path::new(cwd), audit_id, capture, budget)
                .await
        }
        None => json!({"state":"unavailable"}),
    };
    Some(metadata)
}
