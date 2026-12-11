//! Final output-boundary secret redaction for `log_read` / `job_wait` JSON payloads.

use crate::audit::redact_output_text;
use crate::jobs::service::ReadTarget;
use crate::shared::settings::is_redact_output_enabled;
use serde_json::Value;

const REDACT_TEXT_FIELDS: [&str; 7] = [
    "stdout",
    "stderr",
    "stdout_tail",
    "stderr_tail",
    "verify_summary",
    "digest",
    "hint",
];

pub(super) fn target_runtime_secrets(target: &ReadTarget) -> &[String] {
    match target {
        ReadTarget::Job(job) => job.runtime_secret_values.as_ref(),
        ReadTarget::Log(log) => log.runtime_secret_values.as_ref(),
        ReadTarget::Missing => &[],
    }
}

pub(super) fn redact_job_payload(payload: &mut Value, target: &ReadTarget) {
    if !is_redact_output_enabled() {
        return;
    }
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let extra = target_runtime_secrets(target);
    if let Some(Value::String(filter)) = obj
        .get("cursor")
        .and_then(|value| value.pointer("/arguments/options/filter_regex"))
        && redact_output_text(filter, extra) != *filter
    {
        obj.insert("cursor".into(), Value::Null);
        obj.shift_remove("read_hint");
    }
    for key in REDACT_TEXT_FIELDS {
        if let Some(Value::String(text)) = obj.get_mut(key)
            && !text.is_empty()
        {
            *text = redact_output_text(text, extra);
        }
    }
}
