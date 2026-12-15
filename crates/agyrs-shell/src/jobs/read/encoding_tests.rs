//! End-to-end decoding of the raw channels retained by the job registry.

use super::tests::finished_log;
use super::*;
use crate::exec::Runtime;
use crate::jobs::registry::RetainedLogRegistration;
use crate::jobs::service::test_support::test_registry;
use crate::output::{
    CheckBackend, CheckCapture, CheckFuture, CheckRequest, CompactCommandInput, OutputChannel,
    PendingCheck, StreamEncoding,
};
use crate::shared::present::compact_wire_len;
use std::path::Path;

fn finished_channel(bytes: &[u8], encoding: StreamEncoding) -> OutputChannel {
    let channel = OutputChannel::new(encoding, true);
    for chunk in bytes.chunks(1) {
        channel.push(chunk);
    }
    channel.finish();
    channel
}

#[tokio::test]
async fn mixed_bom_streams_replay_small_cursors_and_select_aligned_lines() {
    let reg = test_registry();
    let out_text = "head\nERR \u{0a00}🚀\r\nlast\n";
    let err_text = "ok\nERR 中文\u{010a}\n";
    let out_raw: Vec<_> = format!("\u{feff}{out_text}")
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let err_raw: Vec<_> = format!("\u{feff}{err_text}")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let log = reg.register_log(finished_log(
        "mixed-endian",
        finished_channel(&out_raw, StreamEncoding::Gb18030),
        finished_channel(&err_raw, StreamEncoding::Auto),
        1,
    ));
    for cap in [1, 3, 7, 12] {
        for filtered in [false, true] {
            let mut req = ReadJobRequest {
                log_id: Some(log.log_id.clone()),
                offset_bytes: Some(0),
                stderr_offset_bytes: Some(0),
                options: ReadOptions {
                    tail_bytes: Some(cap),
                    filter_regex: filtered.then(|| "^ERR".into()),
                    strip_ansi: Some(true),
                    encoding: Some(StreamEncoding::Auto),
                    ..Default::default()
                },
                ..Default::default()
            };
            let (mut out, mut err) = (String::new(), String::new());
            let mut previous_remaining = out_raw.len() + err_raw.len();
            loop {
                let page = read_job(
                    &req,
                    &reg,
                    CancellationToken::new(),
                    None,
                    Some(COMPACT_SCREEN_BYTES),
                )
                .await
                .unwrap();
                assert!(compact_wire_len(&page, false) <= COMPACT_SCREEN_BYTES);
                out.push_str(page["stdout"].as_str().unwrap_or_default());
                err.push_str(page["stderr"].as_str().unwrap_or_default());
                for key in ["next_offset", "next_stderr_offset"] {
                    if let Some(pos) = page[key].as_u64() {
                        assert_eq!(pos % 2, 0, "{page}");
                    }
                }
                if page["complete"] == true {
                    assert!(page["cursor"].is_null());
                    break;
                }
                let args = &page["cursor"]["arguments"];
                assert_eq!(args["options"]["encoding"], "auto", "{page}");
                let remaining = page["remaining"].as_u64().unwrap() as usize;
                assert!(remaining < previous_remaining, "{page}");
                previous_remaining = remaining;
                req = serde_json::from_value(args.clone()).unwrap();
            }
            assert_eq!(
                out,
                if filtered {
                    "ERR \u{0a00}🚀\r\n"
                } else {
                    out_text
                }
            );
            assert_eq!(
                err,
                if filtered {
                    "ERR 中文\u{010a}\n"
                } else {
                    err_text
                }
            );
        }
    }
    let tail = read_job(
        &ReadJobRequest {
            log_id: Some(log.log_id.clone()),
            options: ReadOptions {
                tail_lines: Some(2),
                encoding: Some(StreamEncoding::Auto),
                ..Default::default()
            },
            ..Default::default()
        },
        &reg,
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(tail["stdout"], "ERR \u{0a00}🚀\r\nlast\n");
    assert_eq!(tail["stderr"], err_text);
    assert_eq!(log.stdout.encoding(), StreamEncoding::Gb18030);
    assert_eq!(log.stdout.memory_head(), out_raw);
    assert_eq!(log.stderr.memory_head(), err_raw);
}

struct EchoChecks;

impl BuildOutputCompactor for EchoChecks {
    fn compact(&self, _: &CompactCommandInput<'_>) -> Option<String> {
        panic!("failure_context should use checks")
    }

    fn checks(&self) -> Option<&dyn CheckBackend> {
        Some(self)
    }
}

impl CheckBackend for EchoChecks {
    fn start<'a>(&'a self, _: CheckRequest<'a>) -> CheckFuture<'a, Option<PendingCheck>> {
        panic!("a log read must not create a verification record")
    }

    fn failure_context<'a>(
        &'a self,
        _: &'a Path,
        audit_id: Option<&'a str>,
        capture: CheckCapture,
        budget: usize,
    ) -> CheckFuture<'a, Value> {
        Box::pin(async move {
            json!({
                "audit_id": audit_id, "truncated": capture.truncated, "budget": budget,
                "stdout": capture.output.stdout, "stderr": capture.output.stderr,
                "exit": capture.output.exit_code,
            })
        })
    }
}

#[tokio::test]
async fn failure_context_redecodes_both_streams_without_mutating_retained_bytes() {
    let reg = test_registry();
    let stdout = "stdout 中文";
    let stderr = "rg: /d/private: 系统找不到指定的路径。";
    let out_raw = encoding_rs::GB18030.encode(stdout).0;
    let err_raw = encoding_rs::GB18030.encode(stderr).0;
    let log = reg.register_log(finished_log(
        "path-failure",
        finished_channel(&out_raw, StreamEncoding::Utf16Le),
        finished_channel(&err_raw, StreamEncoding::Utf16Le),
        2,
    ));
    let mut req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        failure_context: true,
        options: ReadOptions {
            encoding: Some(StreamEncoding::Gb18030),
            ..Default::default()
        },
        ..Default::default()
    };
    let page = read_job_with_compactor(
        &req,
        &reg,
        CancellationToken::new(),
        None,
        Some(1024),
        Some(&EchoChecks),
    )
    .await
    .unwrap();
    let context = &page["failure_context"];
    assert_eq!(context["audit_id"], "path-failure");
    assert_eq!(context["exit"], 2);
    assert_eq!(context["stdout"], stdout);
    assert_eq!(context["stderr"], stderr);
    assert_eq!(context["truncated"], false);
    let hint = page["hint"].as_str().unwrap();
    assert!(hint.contains("D:/...") && hint.contains("cygpath -m"));
    assert!(!hint.contains("private"));
    assert!(page.to_string().len() <= 1024);
    let tight = read_job_with_compactor(
        &req,
        &reg,
        CancellationToken::new(),
        None,
        Some(480),
        Some(&EchoChecks),
    )
    .await
    .unwrap();
    assert!(tight["hint"].is_null());
    assert_eq!(tight["failure_context"]["stderr"], stderr);
    assert_eq!(
        context["budget"].as_u64().unwrap() - tight["failure_context"]["budget"].as_u64().unwrap(),
        1024 - 480
    );
    assert_eq!(log.stderr.encoding(), StreamEncoding::Utf16Le);
    assert_eq!(log.stderr.memory_head(), err_raw.as_ref());
    req.options.tail_bytes = Some(1);
    assert!(prepare_read(&req, &reg).is_err());
}

#[tokio::test]
async fn failure_context_job_override_decodes_bomless_output_without_hinting_on_success() {
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::{spawn_test_handle, system_exe};

    let reg = test_registry();
    // cmd /u writes UTF-16LE without a BOM when its builtins are redirected.
    let message = "/d/work: No such file or directory";
    let command = format!("echo {message}");
    let handle = spawn_test_handle(
        system_exe("cmd.exe"),
        vec!["/d".into(), "/u".into(), "/c".into(), command.clone()],
        false,
        None,
    );
    let job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("wide-job".into()),
            runtime: Runtime::Bash,
            command,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), job.wait_finished())
        .await
        .unwrap();
    let req = ReadJobRequest {
        job_id: Some(job.job_id.clone()),
        failure_context: true,
        options: ReadOptions {
            encoding: Some(StreamEncoding::Utf16Le),
            ..Default::default()
        },
        ..Default::default()
    };
    let page = read_job_with_compactor(
        &req,
        &reg,
        CancellationToken::new(),
        None,
        None,
        Some(&EchoChecks),
    )
    .await
    .unwrap();
    assert_eq!(page["failure_context"]["exit"], 0);
    assert_eq!(
        page["failure_context"]["stdout"]
            .as_str()
            .unwrap()
            .trim_end(),
        message
    );
    assert!(page["hint"].is_null());
    assert_eq!(job.handle.stdout().encoding(), StreamEncoding::Auto);
}

#[tokio::test]
async fn failure_context_auto_keeps_independent_streams_and_interrupted_evidence() {
    let reg = test_registry();
    let out = "ready 中文\n";
    let err = "error: /d/missing: No such file or directory\n";
    let stderr = OutputChannel::new(StreamEncoding::Auto, true);
    stderr.push(
        &format!("\u{feff}{err}")
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>(),
    );
    stderr.finish_interrupted();
    let log = reg.register_log(RetainedLogRegistration {
        runtime: Runtime::Pwsh,
        ..finished_log(
            "mixed",
            finished_channel(out.as_bytes(), StreamEncoding::Auto),
            stderr,
            1,
        )
    });
    let req = ReadJobRequest {
        log_id: Some(log.log_id.clone()),
        failure_context: true,
        ..Default::default()
    };
    let result = read_job_with_compactor(
        &req,
        &reg,
        CancellationToken::new(),
        None,
        None,
        Some(&EchoChecks),
    )
    .await
    .unwrap();
    assert_eq!(result["failure_context"]["stdout"], out);
    assert_eq!(result["failure_context"]["stderr"], err);
    assert_eq!(result["failure_context"]["truncated"], true);
    assert!(result["hint"].is_null());
}
