use crate::schema::{s_str, tool_annotations};
use agyrs_core::ToolOutput;
use agyrs_core::args::{
    HOST_TOP_LEVEL_EXTRA_KEYS, collect_unknown_key_errors, format_unknown_keys_error,
};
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

const VERIFY_DELTA_KEYS: &[&str] = &["cwd", "session_id", "checkpoint", "baseline", "current_id"];
const REQUEST_HELP: &str = "verify_delta accepts only cwd, session_id, checkpoint, baseline and current_id. It cannot run commands or import results.";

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

fn parse_request(mut args: Value) -> Result<Request, String> {
    let object = args.as_object_mut().ok_or(REQUEST_HELP)?;
    for key in HOST_TOP_LEVEL_EXTRA_KEYS {
        object.remove(*key);
    }
    let unknown = collect_unknown_key_errors(object, VERIFY_DELTA_KEYS, &[], &[], "");
    if !unknown.is_empty() {
        let errors = format_unknown_keys_error("verify_delta", &unknown);
        return Err(format!("{errors}\n{REQUEST_HELP}"));
    }
    let request: Request = serde_json::from_value(args).map_err(|_| REQUEST_HELP)?;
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
        return Err("Expected nonempty verification selectors without control characters.".into());
    }
    Ok(request)
}

pub(crate) async fn run(args: Value, cwd: &Path, session: Option<&str>) -> ToolOutput {
    let request = match parse_request(args) {
        Ok(request) => request,
        Err(error) => return ToolOutput::err(error),
    };
    crate::edit_services::ensure_verify_delta_snapshot_provider();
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
    if let Some(error) = report.selector_error {
        text.push_str(&format!(" selector_error:{error}"));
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

    #[test]
    fn host_metadata_is_ignored_only_at_the_top_level() {
        let request = parse_request(json!({
            "toolSummary": {"baseline": "ignored"},
            "cwd": ".", "session_id": "session", "checkpoint": "start",
            "baseline": "before", "current_id": "after"
        }))
        .expect("valid selectors with host metadata");
        assert_eq!(request.session_id.as_deref(), Some("session"));
        assert_eq!(request.checkpoint.as_deref(), Some("start"));
        assert_eq!(request.baseline.as_deref(), Some("before"));
        assert_eq!(request.current_id.as_deref(), Some("after"));
        assert!(parse_request(json!({"toolSummary": "host", "current_id": null})).is_ok());
        for invalid in [
            json!({"baseline": {"toolSummary": "host"}}),
            json!({"checkpoint": " "}),
            json!({"current_id": "bad\nvalue"}),
            json!({"session_id": 42}),
            json!([null, null, null, null, null]),
        ] {
            assert!(parse_request(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn misspelled_selectors_are_suggested_without_accepting_them() {
        let output = run(
            json!({"toolSummary": "host", "currentId": "a", "baselien": "b", "checkpont": "c"}),
            Path::new("."),
            None,
        )
        .await;
        assert!(output.is_error);
        assert!(!output.text.contains("toolSummary"));
        for key in ["current_id", "baseline", "checkpoint"] {
            assert!(
                output.text.contains(&format!("did you mean '{key}'")),
                "{}",
                output.text
            );
        }
    }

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
            "_recording_scope",
        ] {
            let output = run(
                json!({"toolSummary": "host", key: "untrusted"}),
                Path::new("."),
                None,
            )
            .await;
            assert!(output.is_error, "{key}");
            assert!(output.text.contains(&format!("Unknown parameter '{key}'")));
            assert!(!output.text.contains("untrusted"));
        }
    }
}
