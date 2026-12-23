use super::*;
use crate::env::detect_bash;
use crate::jobs::{AuditTarget, JobRegistry, ReadJobRequest, RegistryLimits};
use crate::output::ChannelConfig;
use crate::session::{
    BatchCommandItem, BatchRequest, ExecuteRequest, ExecutionService, ExecutionServiceConfig,
};
use crate::shared::present::compact_wire_len;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn channel(raw: &[u8], encoding: StreamEncoding) -> OutputChannel {
    let channel = OutputChannel::with_config(ChannelConfig {
        encoding,
        memory_cap: raw.len(),
        ..Default::default()
    });
    channel.push(raw);
    channel.finish();
    channel
}

fn landmarks(s: &str, start: usize, end: usize) -> String {
    let ch = channel(s.as_bytes(), StreamEncoding::Auto);
    scan(&ch, &(start as u64..end as u64))
        .and_then(|marks| marks.render("stdout", MAX_NAV_BYTES))
        .unwrap_or_default()
}

#[test]
fn source_jumps_use_raw_offsets_across_crlf_ansi_and_multibyte_text() {
    let head = "fn already_visible() {}\r\n// 中 💡\r\n";
    let function = "\x1b[36mpub(crate) async fn 隐藏<T>(value: T) {}\x1b[0m\r\n";
    let gap = format!("{function}class ParseConfig:\r\n  def __init__(self):\r\n");
    let text = format!("{head}{gap}export function visible() {{}}\r\n");
    let marks = landmarks(&text, head.len(), head.len() + gap.len());
    assert!(
        marks.contains(&format!("L3 @{} fn 隐藏", head.len())),
        "{marks}"
    );
    assert!(marks.contains(&format!(
        "L4 @{} class ParseConfig",
        head.len() + function.len()
    )));
    assert!(marks.contains("def __init__"));
    assert!(!marks.contains("visible") && !marks.contains('\x1b'));
    assert!(marks.contains("partial lexical stdout") && marks.contains("@offset_bytes"));
}

#[test]
fn utf16_and_gb18030_positions_are_byte_offsets() {
    let prefix = "// 嗨\r\n";
    let source = format!("{prefix}export default class 示例 {{}}\r\n");
    let utf16: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(source.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    let gb = encoding_rs::GB18030.encode(&source).0;
    for (encoding, raw, start) in [
        (
            StreamEncoding::Auto,
            utf16.as_slice(),
            2 + 2 * prefix.encode_utf16().count(),
        ),
        (
            StreamEncoding::Gb18030,
            gb.as_ref(),
            encoding_rs::GB18030.encode(prefix).0.len(),
        ),
    ] {
        let ch = channel(raw, encoding);
        let marks = scan(&ch, &(start as u64..raw.len() as u64)).unwrap();
        assert_eq!(marks.locations, [format!("L2 @{start} class 示例")]);
    }
}

#[test]
fn cut_inside_diff_tracks_the_owning_file_and_counts_only_omitted_changes() {
    let visible = concat!(
        "diff --git a/docs b/a file.rs b/docs b/a file.rs\n",
        "--- a/docs b/a file.rs\t\n",
        "+++ b/docs b/a file.rs\t\n",
        "@@ -1,2 +1,2 @@\n",
        "-already visible\n",
    );
    let hidden = concat!(
        "--- removed content\n",
        "+++ added content\n",
        "+added\n",
        "diff --git \"a/\\344\\270\\255.rs\" \"b/\\344\\270\\255.rs\"\n",
        "@@ -1 +1 @@\n",
        "-old\n",
        "+new\n",
        "diff --git a/one b/two\n",
        "rename from one\n",
        "rename to \"my file\\tname\"\n",
    );
    let text = format!("{visible}{hidden}diff --git a/tail b/tail\n");
    let marks = landmarks(&text, visible.len() - 3, visible.len() + hidden.len());
    assert!(
        marks.contains(&format!(
            "L6 @{} diff +2 -1 \"docs b/a file.rs\"",
            visible.len()
        )),
        "{marks}"
    );
    assert!(marks.contains("diff +1 -1 \"中.rs\""), "{marks}");
    assert!(marks.contains(r#"diff +0 -0 "my file\tname""#), "{marks}");
    assert!(!marks.contains("tail"));
}

#[test]
fn hidden_diagnostics_and_runner_summaries_precede_structural_rows() {
    let text = format!(
        "{}error[E0425]: missing name\n{}\ntest result: FAILED. 0 passed; 1 failed; 3 ignored;\n",
        "pub fn first() {}\n".repeat(200),
        "error: another failure\n".repeat(20),
    );
    let ch = channel(text.as_bytes(), StreamEncoding::Auto);
    let marks = scan(&ch, &(1..text.len() as u64)).unwrap();
    let out = marks.render("stderr", 256).unwrap();
    assert!(json_content_len(&out) <= 256);
    assert!(out.contains("@stderr_offset_bytes"));
    assert!(
        out.lines()
            .nth(1)
            .unwrap()
            .contains("error[E0425]: missing name")
    );
    assert!(
        out.lines()
            .nth(2)
            .unwrap()
            .contains("0 passed; 1 failed; 3 ignored")
    );
    assert!(marks.render("stderr", 60).is_none());
    for line in [
        "running 0 tests",
        "=== 13 passed, 2 skipped in 0.40s ===",
        "ok\tmodule/example\t(cached)",
        "?   module/example  [no test files]",
    ] {
        assert!(is_test_result(line), "{line}");
    }
}

#[test]
fn diagnostics_after_patch_hunks_keep_their_own_positions() {
    let text = concat!(
        "diff --git a/file b/file\n@@ -1 +1 @@\n-a\n+b\n",
        "error: compile failed\ntest result: FAILED. 0 passed; 1 failed;\n",
    );
    let marks = landmarks(text, 0, text.len());
    assert!(marks.contains("diff +1 -1 \"file\""), "{marks}");
    assert!(marks.contains("error: compile failed"), "{marks}");
    assert!(marks.contains("test result: FAILED."), "{marks}");
}

#[test]
fn diagnostics_after_hunkless_diff_keep_their_own_positions() {
    let text = concat!(
        "diff --git a/old.bin b/new.bin\n",
        "similarity index 100%\n",
        "rename from old.bin\n",
        "rename to new.bin\n",
        "Binary files a/old.bin and b/new.bin differ\n",
        "error: post-diff compile failed\n",
        "pub fn follow_up() {}\n",
    );
    let marks = landmarks(text, 0, text.len());
    assert!(marks.contains("diff +0 -0 \"new.bin\""), "{marks}");
    assert!(marks.contains("error: post-diff compile failed"), "{marks}");
    assert!(marks.contains("fn follow_up"), "{marks}");
}

#[test]
fn narrow_navigation_clips_the_first_error_instead_of_preferring_a_pass() {
    let text = format!(
        "error: root {}\ntest result: ok. 1 passed;\n",
        "x".repeat(250)
    );
    let ch = channel(text.as_bytes(), StreamEncoding::Auto);
    let marks = scan(&ch, &(0..text.len() as u64)).unwrap();
    let out = marks.render("stderr", 128).unwrap();
    assert!(out.contains("L1 @0 error: root"));
    assert!(out.ends_with("...") && !out.contains("passed"));
    assert!(json_content_len(&out) <= 128);
}

#[test]
fn later_passes_do_not_hide_failures_or_inactive_suites() {
    let text = concat!(
        "test result: FAILED. 2 passed; 1 failed; 0 ignored;\n",
        "test result: ok. 0 passed; 0 failed; 1 ignored;\n",
        "test result: ok. 3 passed; 0 failed; 0 ignored;\n",
    );
    let marks = landmarks(text, 0, text.len());
    assert!(marks.contains("2 passed; 1 failed"));
    assert!(marks.contains("0 passed; 0 failed; 1 ignored"));
    assert!(marks.contains("3 passed; 0 failed"));
}

#[test]
fn unstructured_binary_and_machine_output_add_no_navigation() {
    for text in [
        "{\"message\": \"first\"}\nerror: embedded\n",
        "[\r\n{\"name\":1},\r\nclass Hidden {}\r\n]\r\n",
        "type,message\r\nerror: missing,none\r\n",
        "source,name\nfn hidden() {},sample\n",
        "import {A, B} from 'x';,first\nimport {C, D} from 'y';,second\nfn hidden() {},item\n",
        "use {A, B};\nclass Hidden {},row\n",
        "output\0\0\nfn not_text() {}\n",
        "// fn in_comment() {}\nplain text\n\"class in_string()\"\n",
    ] {
        assert!(landmarks(text, 0, text.len()).is_empty(), "{text}");
    }
    let text = "fn clipped() {}\n";
    assert!(landmarks(text, 0, text.len() - 3).is_empty());
    assert!(landmarks(text, 2, text.len()).is_empty());
}

#[test]
fn scans_are_bounded_and_skip_anchors_past_the_probe() {
    let bytes = format!(
        "fn seen() {{}}\n{}\nfn too_far() {{}}\n",
        "x".repeat(MAX_SCAN_BYTES)
    );
    let marks = landmarks(&bytes, 0, bytes.len());
    assert!(marks.contains("fn seen") && !marks.contains("too_far"));
    let lines = format!("{}fn too_many() {{}}\n", "\n".repeat(MAX_SCAN_LINES));
    assert!(landmarks(&lines, 0, lines.len()).is_empty());
}

#[test]
fn disk_spill_supports_jumps_beyond_the_memory_head() {
    let dir = std::env::temp_dir().join(format!("agyrs-nav-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: 64,
        spill_dir: Some(dir.clone()),
        ..Default::default()
    });
    let text = format!("{}\npub fn spilled() {{}}\n", "a".repeat(4096));
    ch.push(text.as_bytes());
    ch.finish();
    assert!(ch.spill_path().is_some());
    let marks = scan(&ch, &(64..text.len() as u64)).unwrap();
    assert_eq!(marks.locations, ["L2 @4097 fn spilled"]);
    ch.remove_spill_file();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn trimming_never_discards_detected_errors_or_their_context() {
    let new = "first\n".repeat(90);
    let ok = format!("{new}filler");
    assert!(safe_head_trim(&ok, &new));
    let error = format!("{new}error: do not hide");
    assert!(!safe_head_trim(&error, &new));
    let partial = format!("{new}error[E0042]: ");
    let context = format!("{partial}root cause\n  --> main.rs:83");
    assert!(!safe_head_trim(&context, &partial));
    assert!(!safe_head_trim(&format!("{new}running 0 tests"), &new));
}

async fn navigation_service(log_read: bool) -> Option<Arc<ExecutionService>> {
    use crate::shared::tools::ReachableExits;

    if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("spill navigation: Git Bash unavailable");
        return None;
    }
    let reachable_exits = ReachableExits {
        log_read,
        ..ReachableExits::all_mcp()
    };
    Some(ExecutionService::with_config(ExecutionServiceConfig {
        reachable_exits: Some(reachable_exits),
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            reachable_exits,
            audit_target: AuditTarget::Disabled,
            ..Default::default()
        })),
        audit_target: AuditTarget::Disabled,
        ..Default::default()
    }))
}

#[tokio::test]
async fn batch_refit_finds_newly_hidden_errors() {
    let Some(service) = navigation_service(true).await else {
        return;
    };
    // The first command fits by itself. The second initially hides only the later error.
    let batch = service
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        command: r"printf '%01500d\nerror: new gap\n%01500d\n' 0 0 >&2; exit 1".into(),
                        ..Default::default()
                    },
                    BatchCommandItem {
                        command: r"printf '%01500d\nerror: earlier\n%01000d\nerror: later\n%02500d\n' 0 0 0 >&2; exit 1".into(),
                        options: Some(crate::exec::ExecOptions {
                            max_output_bytes: Some(1700),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(4096),
        )
        .await
        .unwrap();
    service.close().await;
    assert!(compact_wire_len(&batch, false) <= 4096);
    for (i, cause) in ["error: new gap", "error: earlier"].into_iter().enumerate() {
        let row = &batch["results"][i];
        assert_eq!(batch["failure_summary"][i]["diagnostic"], cause);
        let omitted = row["omitted"].as_str().unwrap_or_default();
        assert!(omitted.contains(&format!("L2 @1501 {cause}")), "{row}");
        assert!(!omitted.contains("error: later"));
    }
}

#[tokio::test]
async fn batch_summary_without_log_read_keeps_the_hidden_cause() {
    let Some(service) = navigation_service(false).await else {
        return;
    };
    let wire = crate::shared::present::ShellWireBudget::new(9800, true, true);
    let batch = service
        .execute_batch_with_roots_and_wire(
            BatchRequest {
                commands: vec![BatchCommandItem {
                    command:
                        r"printf '%01500d\nerror: root\n%01500d\nerror: later\n' 0 0 >&2; exit 1"
                            .into(),
                    options: Some(crate::exec::ExecOptions {
                        max_output_bytes: Some(512),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
            Some(wire),
            true,
        )
        .await
        .unwrap();
    service.close().await;
    assert!(wire.fits(&batch, false));
    assert_eq!(batch["failure_summary"][0]["diagnostic"], "error: root");
    assert!(batch["results"][0]["read_hint"].is_null());
    assert!(batch["results"][0]["omitted"].is_null());
}

#[tokio::test]
async fn exec_and_batch_keep_replayable_read_hints_and_jumps_on_small_screens() {
    let Some(service) = navigation_service(true).await else {
        return;
    };
    let budget = 4096;
    let command = r"printf '%05000d\npub fn hidden() {}\n%05000d\n' 0 0";
    let outcome = service
        .execute(
            ExecuteRequest {
                command: command.to_owned(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
    let batch = service
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        command: command.to_owned(),
                        ..Default::default()
                    },
                    BatchCommandItem {
                        command: "printf 'ok'".to_owned(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
    assert!(compact_wire_len(&outcome, false) <= budget);
    assert!(compact_wire_len(&batch, false) <= budget);
    for item in [&outcome, &batch["results"][0]] {
        assert_eq!(item["exit_code"], 0, "{item}");
        assert_eq!(item["truncated"], true);
        assert!(
            item["omitted"]
                .as_str()
                .is_some_and(|s| s.contains("L2 @5001 fn hidden")),
            "{item}"
        );
        assert!(!item["stdout"].as_str().unwrap().contains("hidden"));
        assert!(!item["stdout_tail"].as_str().unwrap().contains("hidden"));
        let mut req: ReadJobRequest = serde_json::from_str(
            item["read_hint"]
                .as_str()
                .unwrap()
                .strip_prefix("log_read ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(req.log_id.as_deref(), item["log_id"].as_str());
        assert_eq!(
            req.offset_bytes,
            Some(item["stdout"].as_str().unwrap().len() as u64)
        );
        req.offset_bytes = Some(5001);
        let prepared = service.prepare_read(&req).unwrap();
        let page = service
            .read_prepared(&req, prepared, CancellationToken::new(), None, Some(budget))
            .await;
        assert!(
            page["stdout"]
                .as_str()
                .unwrap()
                .starts_with("pub fn hidden() {}\n")
        );
    }

    for (imports, declaration) in [
        (
            "use std::{fs, io};\nuse anyhow::{Context, Result};\n",
            "fn hidden",
        ),
        ("use {A, B};\nuse {C, D};\n", "fn hidden"),
        (
            "import {A, B} from 'x';\nimport type {C, D} from 'y';\n",
            "function hidden",
        ),
    ] {
        let source = service
            .execute(
                ExecuteRequest {
                    command: format!(
                        r#"printf '%s%01600d\n{declaration}() {{}}\n%01600d\n' "{imports}" 0 0"#
                    ),
                    options: crate::exec::ExecOptions {
                        max_output_bytes: Some(800),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                CancellationToken::new(),
                None,
                Some(budget),
            )
            .await
            .unwrap();
        let jump = format!("L4 @{} {declaration}", imports.len() + 1601);
        assert!(
            source["omitted"]
                .as_str()
                .is_some_and(|s| s.contains(&jump)),
            "{source}"
        );
    }

    let medium = r"printf '%01500d\nclass Middle {}\n%01500d\n' 0 0";
    let shared = service
        .execute_batch(
            BatchRequest {
                commands: (0..2)
                    .map(|_| BatchCommandItem {
                        command: medium.to_owned(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
    assert!(compact_wire_len(&shared, false) <= budget);
    let rows = shared["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for item in rows {
        assert!(
            item["omitted"]
                .as_str()
                .is_some_and(|s| s.contains("L2 @1501 class Middle")),
            "{item}"
        );
        let req: ReadJobRequest = serde_json::from_str(
            item["read_hint"]
                .as_str()
                .unwrap()
                .strip_prefix("log_read ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(req.log_id.as_deref(), item["log_id"].as_str());
        assert_eq!(
            req.offset_bytes,
            Some(item["stdout"].as_str().unwrap().len() as u64)
        );
    }

    let failure = service.execute(
        ExecuteRequest {
            command: r"printf '%05000d\nerror[E0425]: hidden root\n%05000d\nerror: retained tail\n' 0 0 >&2; exit 1".to_owned(),
            ..Default::default()
        },
        CancellationToken::new(),
        None,
        Some(budget),
    ).await.unwrap();
    assert_eq!(failure["exit_code"], 1, "{failure}");
    assert!(
        failure["omitted"]
            .as_str()
            .is_some_and(|s| s.contains("L2 @5001 error[E0425]: hidden root")),
        "{failure}"
    );
    assert!(
        failure["stderr_tail"]
            .as_str()
            .unwrap()
            .ends_with("error: retained tail\n")
    );
    assert!(compact_wire_len(&failure, false) <= budget);
    // Structured hosts may first create an unread gap at the final wire fit.
    let wire = crate::shared::present::ShellWireBudget::new(9800, true, true);
    let structured = service
        .execute_with_roots_and_wire(
            ExecuteRequest {
                command:
                    r"printf '%05000d\nERROR: hidden root\n%05000d\ncleanup\n' 0 0 >&2; exit 7"
                        .to_owned(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
            Some(wire),
            true,
        )
        .await
        .unwrap();
    assert!(wire.fits(&structured, false));
    assert!(
        structured["omitted"]
            .as_str()
            .unwrap_or_default()
            .contains("L2 @5001 ERROR: hidden root")
    );
    assert!(
        structured["stderr_tail"]
            .as_str()
            .unwrap()
            .ends_with("cleanup\n")
    );

    let failures = service
        .execute_batch(
            BatchRequest {
                commands: ["error: first", "Error: second"]
                    .map(|message| BatchCommandItem {
                        command: format!(
                            r"printf '%05000d\n{message}\n%05000d\nERROR: later\n' 0 0 >&2; exit 1"
                        ),
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
    assert!(compact_wire_len(&failures, false) <= budget);
    for (i, message) in ["error: first", "Error: second"].into_iter().enumerate() {
        let row = &failures["results"][i];
        assert_eq!(failures["failure_summary"][i]["diagnostic"], message);
        assert!(
            row["omitted"]
                .as_str()
                .is_some_and(|text| text.contains(&format!("L2 @5001 {message}"))),
            "{row}"
        );
        assert!(
            row["stderr_tail"]
                .as_str()
                .unwrap()
                .ends_with("ERROR: later\n")
        );
        let hint: ReadJobRequest = serde_json::from_str(
            row["read_hint"]
                .as_str()
                .unwrap()
                .strip_prefix("log_read ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(hint.log_id.as_deref(), row["log_id"].as_str());
        assert_eq!(
            hint.stderr_offset_bytes,
            Some(row["stderr"].as_str().unwrap().len() as u64)
        );
    }
    service.close().await;
}
