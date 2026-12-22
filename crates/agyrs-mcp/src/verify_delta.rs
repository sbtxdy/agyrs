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
            " (no tests ran)"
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
    text.push_str(&format!(" flaky:{}", report.flaky));
    if !report.error_labels.is_empty() {
        text.push_str(&format!(
            " error_labels:[{}]",
            report.error_labels.join(",")
        ));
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
    async fn run_preserves_redacted_labels_from_mixed_runners() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        crate::edit_services::ensure_verify_delta_snapshot_provider();
        let workspace = std::env::temp_dir().join("mixed-runners");
        std::fs::create_dir(&workspace).expect("create workspace");
        let session = "mixed-runners";
        let executed = agyrs_verify::prepare_executed_verify(
            "check",
            agyrs_core::process::ExecOutput {
                stdout: concat!(
                    "× /private/app.ts:1:2 lint/suspicious/noDebugger secret_token\n",
                    "8:5 error secret_token no-undef\n",
                    "/private/app.py:1:2: F401 secret_token\n",
                )
                .into(),
                stderr: "[-] secret_token\nFailed /private/app.dll secret_token".into(),
                exit_code: Some(1),
                timed_out: false,
                error: None,
            },
            0,
            4096,
        );
        let observation = agyrs_verify::delta::observe(&executed, false);
        let labels = observation.error_labels.clone();
        let expected = [
            "biome:lint/suspicious/noDebugger",
            "eslint:no-undef",
            "lint:f401",
            "pester:error",
            "dotnet-test:error",
        ];
        assert_eq!(labels.len(), expected.len());
        for (label, rule) in labels.iter().zip(expected) {
            assert_eq!(label.split_once(" #").expect("label digest").0, rule);
        }
        agyrs_edits::verify_delta::Recording::begin(
            &workspace,
            Some(session),
            "check",
            "bash",
            &workspace,
        )
        .await
        .expect("begin verification")
        .finish(observation)
        .await
        .expect("finish verification");
        let output = run(json!({}), &workspace, Some(session)).await;
        assert!(!output.is_error, "{}", output.text);
        let report = output.structured_content.expect("structured report");
        assert_eq!(report["state"], "first_run");
        assert_eq!(report["error_labels"], json!(labels));
        let expected_text = format!("error_labels:[{}]", labels.join(","));
        assert!(output.text.ends_with(&expected_text), "{}", output.text);
        for sensitive in ["private", "secret_token"] {
            assert!(!output.text.contains(sensitive));
            assert!(!report.to_string().contains(sensitive));
        }
    }

    #[tokio::test]
    async fn run_reports_flakiness_and_only_five_sanitized_labels() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        crate::edit_services::ensure_verify_delta_snapshot_provider();
        let workspace = std::env::temp_dir().join(format!(
            "agyrs-verify-delta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let session = "verify-delta-labels";
        let root = workspace.clone();
        let record = |status: &'static str,
                      fingerprints: std::collections::BTreeSet<String>,
                      error_labels: Vec<String>| {
            let root = root.clone();
            async move {
                let run = agyrs_edits::verify_delta::Recording::begin(
                    &root,
                    Some(session),
                    "check",
                    "bash",
                    &root,
                )
                .await
                .expect("begin verification");
                let id = run.id().to_owned();
                run.finish(agyrs_verify::delta::Observation {
                    fingerprints,
                    status,
                    tests: "ran",
                    test_count: (status == "passed").then_some(1),
                    outcomes: Default::default(),
                    error_labels,
                })
                .await
                .expect("finish verification");
                id
            }
        };
        record("passed", std::collections::BTreeSet::new(), Vec::new()).await;
        let labels = (0..7)
            .map(|index| format!("lint:no-undef #{index:012x}"))
            .chain(std::iter::once(
                r"C:\Users\person\private.rs:1: secret".to_owned(),
            ))
            .collect::<Vec<_>>();
        let current = record(
            "failed",
            [agyrs_core::rev::sha256_hex(b"failed")].into(),
            labels,
        )
        .await;
        let output = run(
            serde_json::json!({"session_id": session, "current_id": current}),
            &workspace,
            None,
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert!(output.text.contains("flaky:true"), "{}", output.text);
        assert!(
            output.text.contains(
                "error_labels:[lint:no-undef #000000000000,lint:no-undef #000000000001,lint:no-undef #000000000002,lint:no-undef #000000000003,lint:no-undef #000000000004]"
            ),
            "{}",
            output.text
        );
        assert!(!output.text.contains("#000000000005"), "{}", output.text);
        assert!(!output.text.contains("private.rs"), "{}", output.text);
        let report = output.structured_content.expect("structured report");
        assert_eq!(report["flaky"], true);
        let labels = report["error_labels"].as_array().expect("labels");
        assert_eq!(labels.len(), 5);
        assert_eq!(labels[0], "lint:no-undef #000000000000");
        assert_eq!(labels[4], "lint:no-undef #000000000004");
        assert!(!report.to_string().contains("private.rs"));
        std::fs::remove_dir_all(workspace).expect("remove workspace");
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
