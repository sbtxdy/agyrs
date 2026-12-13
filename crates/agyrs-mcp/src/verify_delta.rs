use crate::schema::{s_str, tool_annotations};
use agyrs_core::ToolOutput;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

pub(crate) fn build_definition(inline_max_bytes: usize) -> Value {
    serde_json::json!({
        "name":"verify_delta", "title":"Compare verification results",
        "description":format!("Compare recorded verification fingerprints; never runs commands. Defaults to previous matching run ({inline_max_bytes}B max)."),
        "annotations": tool_annotations(true),
        "inputSchema": {"type":"object", "additionalProperties":false, "properties":{
            "cwd": s_str("Workspace root."),
            "session_id": s_str("Checkpoint session scope."),
            "checkpoint": s_str("Baseline checkpoint label or transaction."),
            "baseline": s_str("Prior verification ID."),
            "current_id": s_str("Compare this run instead of the latest.")
        }}
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    session_id: Option<String>,
    checkpoint: Option<String>,
    baseline: Option<String>,
    current_id: Option<String>,
}

pub(crate) async fn run(args: Value, cwd: &Path, session: Option<&str>) -> ToolOutput {
    crate::edit_services::ensure_verify_delta_snapshot_provider();
    let Ok(request) = serde_json::from_value::<Request>(args) else {
        return ToolOutput::err(
            "verify_delta accepts only cwd, session_id, checkpoint, baseline and current_id. It cannot run commands or import results.",
        );
    };
    if [
        &request.session_id,
        &request.checkpoint,
        &request.baseline,
        &request.current_id,
    ]
    .into_iter()
    .flatten()
    .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
    {
        return ToolOutput::err(
            "Expected nonempty verification selectors without control characters.",
        );
    }
    let report = match agyrs_edits::verify_delta::report_selected(
        cwd,
        request.session_id.as_deref().or(session),
        request.checkpoint,
        request.baseline,
        request.current_id,
    )
    .await
    {
        Ok(report) => report,
        Err(err) => return ToolOutput::err(format!("verify_delta unavailable: {err}")),
    };
    let counts = match &report.summary {
        Some(summary) => format!(
            "NEW {} RESOLVED {} EXISTING {}",
            summary.new, summary.resolved, summary.existing
        ),
        None => "comparison unavailable".into(),
    };
    let mut text = format!(
        "verify_delta [{}] {counts} verify:{} tests:{}{} current:{} baseline:{}",
        report.state,
        report.verify,
        report.tests,
        if report.tests == "zero" {
            " (0-test; compilation only)"
        } else {
            ""
        },
        report.current.as_deref().unwrap_or("-"),
        report.baseline.as_deref().unwrap_or("-")
    );
    if let Some(count) = report.test_count {
        text.push_str(&format!(" test_count:{count}"));
    }
    if let Some(drop) = report.test_count_drop {
        text.push_str(&format!(" test_count_drop:{drop}"));
    }
    ToolOutput {
        text,
        is_error: false,
        structured_content: Some(serde_json::json!(report)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn comparison_rejects_execution_and_fabricated_evidence() {
        for key in [
            "command",
            "args",
            "program",
            "verify",
            "summary",
            "results",
            "log_id",
            "clientInfo",
        ] {
            let output = run(json!({key: "untrusted"}), Path::new("."), None).await;
            assert!(output.is_error, "{key}");
        }
    }
}
