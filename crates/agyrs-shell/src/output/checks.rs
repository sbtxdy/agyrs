//! Host-owned verification history. Shell owns admission, process lifetime and raw capture.

use super::compact::{capture_stream, coverage_note};
use super::{OutputChannel, StreamEncoding};
use agyrs_core::process::ExecOutput;
use serde_json::{Value, json};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

pub type CheckFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub struct CheckRequest<'a> {
    pub cwd: &'a Path,
    pub audit_id: &'a str,
    pub runtime: &'a str,
    pub command: &'a str,
    pub args: Option<&'a [String]>,
    pub stdin: Option<&'a str>,
    pub login: bool,
    pub record: Option<bool>,
}

pub struct CheckCapture {
    pub output: ExecOutput,
    pub truncated: bool,
}

impl CheckCapture {
    pub(crate) fn read(
        stdout: &OutputChannel,
        stderr: &OutputChannel,
        exit_code: Option<i32>,
        timed_out: bool,
    ) -> Self {
        Self::read_with_encoding(stdout, stderr, exit_code, timed_out, None)
    }

    pub(crate) fn read_with_encoding(
        stdout: &OutputChannel,
        stderr: &OutputChannel,
        exit_code: Option<i32>,
        timed_out: bool,
        encoding: Option<StreamEncoding>,
    ) -> Self {
        let out = capture_stream(stdout, encoding);
        let err = capture_stream(stderr, encoding);
        let truncated = !coverage_note(&out, &err).is_empty()
            || !stdout.reached_eof()
            || !stderr.reached_eof()
            || stdout.spill_error().is_some()
            || stderr.spill_error().is_some();
        Self {
            output: ExecOutput {
                stdout: out.text,
                stderr: err.text,
                exit_code,
                timed_out,
                error: None,
            },
            truncated,
        }
    }
}

pub trait CheckBackend: Send + Sync {
    fn start<'a>(&'a self, request: CheckRequest<'a>) -> CheckFuture<'a, Option<PendingCheck>>;

    fn failure_context<'a>(
        &'a self,
        cwd: &'a Path,
        audit_id: Option<&'a str>,
        capture: CheckCapture,
        budget: usize,
    ) -> CheckFuture<'a, Value>;
}

/// The unique owner moves to the job observer on handoff. Readers never finish a run.
pub struct PendingCheck {
    pub id: String,
    pub finish: Box<dyn FnOnce(CheckCapture) -> CheckFuture<'static, String> + Send + Sync>,
}

impl PendingCheck {
    pub(crate) fn receipt(&self, status: &str) -> Value {
        if self.id.is_empty() {
            return json!({"status":"unavailable"});
        }
        json!({"current_id":self.id,"status":status})
    }

    pub(crate) async fn complete(
        self,
        stdout: &OutputChannel,
        stderr: &OutputChannel,
        exit_code: Option<i32>,
        timed_out: bool,
    ) -> Value {
        self.record(|| CheckCapture::read(stdout, stderr, exit_code, timed_out))
            .await
    }

    pub(crate) async fn failed_to_start(self) -> Value {
        self.record(|| CheckCapture {
            output: ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: None,
                timed_out: false,
                error: Some("launch failed".into()),
            },
            truncated: false,
        })
        .await
    }

    async fn record(self, capture: impl FnOnce() -> CheckCapture) -> Value {
        if self.id.is_empty() {
            return self.receipt("unavailable");
        }
        let status = (self.finish)(capture()).await;
        json!({"current_id":self.id,"status":status})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unavailable_check_has_no_current_id_on_handoff_or_launch_failure() {
        let check = PendingCheck {
            id: String::new(),
            finish: Box::new(|_| panic!("unavailable recording cannot be finished")),
        };
        let unavailable = json!({"status":"unavailable"});
        assert_eq!(check.receipt("pending"), unavailable);
        assert_eq!(check.receipt("unknown"), unavailable);
        assert_eq!(check.failed_to_start().await, unavailable);
    }

    #[test]
    fn auto_big_endian_capture_preserves_the_gap_and_skips_split_surrogates() {
        let stdout = OutputChannel::with_config(crate::output::ChannelConfig {
            memory_cap: 7,
            spill_cap: 0,
            tail_capacity: 7,
            ..Default::default()
        });
        let raw: Vec<_> = "\u{feff}A🚀truncated🚀Z\n"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        stdout.push(&raw);
        stdout.finish();
        let stderr = OutputChannel::new(StreamEncoding::Auto, true);
        stderr.finish();
        let result = CheckCapture::read(&stdout, &stderr, Some(1), false);
        assert!(result.truncated);
        assert_eq!(
            result.output.stdout,
            format!("A\n...[truncated {} bytes]...\nZ\n", raw.len() - 8)
        );
    }

    #[test]
    fn interrupted_drain_never_counts_as_complete_evidence() {
        let stdout = OutputChannel::new(StreamEncoding::Auto, true);
        let stderr = OutputChannel::new(StreamEncoding::Auto, true);
        stdout.push(b"test result: ok. 4 passed; 0 failed");
        stdout.finish();
        stderr.finish_interrupted();
        assert!(CheckCapture::read(&stdout, &stderr, Some(0), false).truncated);
    }
}
