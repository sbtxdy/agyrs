//! Test evidence comes from the Node TAP report on stderr, checked against the exit code.
use super::{Spec, runner, tap};
use agyrs_core::ToolOutput;
use agyrs_core::budget::{clamp_output_to_bytes, slice_utf8_bytes};
use serde::Serialize;
use serde_json::json;
use std::path::Path;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize)]
pub(super) struct CheckedFile {
    pub path: String,
    pub size: usize,
    pub before: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(skip)]
    pub target: bool,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Check {
    pub status: &'static str,
    tests: usize,
    failed: usize,
    skipped: usize,
    exit_code: Option<i32>,
    duration_ms: u128,
    pub tool: String,
    tests_sha256: String,
    output_sha256: String,
    summary: String,
}

impl Default for Check {
    fn default() -> Self {
        Self {
            status: "unavailable",
            tests: 0,
            failed: 0,
            skipped: 0,
            exit_code: None,
            duration_ms: 0,
            tool: String::new(),
            tests_sha256: String::new(),
            output_sha256: String::new(),
            summary: String::new(),
        }
    }
}

impl Check {
    pub(super) async fn run(
        &mut self,
        workspace: &Path,
        copy: &Path,
        spec: &Spec,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), String> {
        let started = Instant::now();
        let output = runner::run(workspace, copy, &spec.test, spec.timeout_ms, cancel).await;
        self.duration_ms = started.elapsed().as_millis();
        let output = output.inspect_err(|err| {
            self.status = match err.as_str() {
                "timed_out" => "timed_out",
                "cancelled" => "cancelled",
                "output_limit" => "output_limit",
                _ => "unavailable",
            };
            self.summary = slice_utf8_bytes(err, 500).to_owned();
        })?;
        self.tool = output.tool;
        self.exit_code = Some(output.exit_code);
        self.output_sha256 = tap::output_sha256(&output.stdout, &output.stderr);
        let report = tap::parse(
            &output.stderr,
            output.exit_code,
            &spec.test,
            copy,
            &mut self.skipped,
        )
        .map_err(|reason| {
            self.status = if reason == tap::ZERO_TESTS {
                "zero_tests"
            } else {
                "incomplete"
            };
            self.summary = reason.to_owned();
            reason.to_owned()
        })?;
        self.tests = report.tests;
        self.failed = report.failed;
        self.skipped = report.skipped;
        self.tests_sha256 = report.tests_sha256;
        self.summary = report.summary;
        self.status = if self.failed == 0 { "passed" } else { "failed" };
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Proof {
    pub status: &'static str,
    cwd: &'static str,
    args: Vec<String>,
    timeout_ms: u64,
    pub files: Vec<CheckedFile>,
    pub baseline: Check,
    pub candidate: Check,
    comparison: &'static str,
    pub changed: Vec<String>,
}

impl Proof {
    pub(super) fn new(spec: &Spec) -> Self {
        Self {
            status: "unavailable",
            cwd: "private copy/.",
            args: runner::argv(&spec.test)
                .into_iter()
                .map(str::to_owned)
                .collect(),
            timeout_ms: spec.timeout_ms,
            files: vec![],
            baseline: Check::default(),
            candidate: Check::default(),
            comparison: "unknown",
            changed: vec![],
        }
    }

    pub(super) fn compare(&mut self) -> Result<(), String> {
        let a = &self.baseline;
        let b = &self.candidate;
        if a.tool != b.tool
            || a.tests_sha256 != b.tests_sha256
            || a.tests != b.tests
            || a.skipped != b.skipped
        {
            self.status = "incomplete";
            return Err("Node identity or executed test set changed between copies.".into());
        }
        self.comparison = match (a.failed != 0, b.failed != 0) {
            (true, true) => "both_failed",
            (false, true) => "new_failure",
            (true, false) => "fixed",
            (false, false) => "both_passed",
        };
        if b.failed != 0 {
            self.status = "failed";
            return Err("Candidate tests failed. Fix the edits and preverify again.".into());
        }
        Ok(())
    }

    pub(super) fn attach(
        mut self,
        mut out: ToolOutput,
        id: Option<String>,
        dry_run: bool,
        max_bytes: usize,
    ) -> ToolOutput {
        let data = out.structured_content.get_or_insert_default();
        let mut heading = String::new();
        if out.is_error {
            if !dry_run && matches!(data["effects"].as_str(), Some("partial" | "unknown")) {
                self.status = "recovery_required";
            }
            heading = format!("Preverify {} ({}). ", self.status, self.comparison);
            if self.status != "passed" {
                for (name, check) in [("Baseline", &self.baseline), ("Candidate", &self.candidate)]
                {
                    if !check.summary.is_empty() {
                        heading.push_str(&format!("{name} {}: {}\n", check.status, check.summary));
                    }
                }
            }
        } else if let Some(id) = id {
            if dry_run {
                heading = format!(
                    "Checked private copies ({}, {} tests). [candidate_id: {id}]\n",
                    self.comparison, self.candidate.tests
                );
                if self.baseline.failed != 0 {
                    heading.push_str(&format!(
                        "Baseline failed: {}\nCandidate passed: {}\n",
                        self.baseline.summary, self.candidate.summary
                    ));
                }
            } else {
                self.status = "committed";
                data["write"] = "applied".into();
                heading = format!("Committed verified candidate {id}.\n");
            }
            data["candidate_id"] = id.into();
        }
        data["preverify"] = json!(&self);
        if data.to_string().len().saturating_add(512) > max_bytes {
            data["details_truncated"] = true.into();
            self.files.clear();
            data["preverify"] = json!(&self);
            if data.to_string().len().saturating_add(512) > max_bytes {
                data["preverify"] = json!({"status":self.status, "comparison":self.comparison, "changed":self.changed});
                if data.to_string().len().saturating_add(512) > max_bytes {
                    data["preverify"] = json!({"status":self.status,"comparison":self.comparison});
                }
            }
        }
        out.text.insert_str(0, &heading);
        clamp_output_to_bytes(out, max_bytes)
    }
}
