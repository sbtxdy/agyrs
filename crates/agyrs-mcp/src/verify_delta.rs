use agyrs_core::ToolOutput;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    session_id: Option<String>,
    checkpoint: Option<String>,
    baseline: Option<String>,
}

pub(crate) async fn run(args: Value, cwd: &Path, session: Option<&str>) -> ToolOutput {
    let Ok(request) = serde_json::from_value::<Request>(args) else {
        return ToolOutput::err(
            "verify_delta accepts only cwd, session_id, checkpoint and baseline. It cannot run commands or import results.",
        );
    };
    if [&request.session_id, &request.checkpoint, &request.baseline]
        .into_iter()
        .flatten()
        .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
    {
        return ToolOutput::err(
            "Expected nonempty verification selectors without control characters.",
        );
    }
    let report = match agyrs_edits::verify_delta::report(
        cwd,
        request.session_id.as_deref().or(session),
        request.checkpoint,
        request.baseline,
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
    let text = format!(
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
