use super::*;
use crate::session::batch::summarize_failure_row;
use crate::session::outcomes::BatchSuccessLogRow;
use crate::shared::limits::{COMPACT_SCREEN_BYTES, MAX_BATCH_COMMANDS, OUTPUT_CAP_BYTES};
use crate::shared::present::{PresentOptions, present_to_json_string};

fn render(mut rows: Vec<Value>, requested: &[usize], budget: usize) -> Value {
    let mut failure_summary = Vec::new();
    let mut success_log_summary = Vec::new();
    let mut commands = Vec::new();
    for (index, item) in rows.iter_mut().enumerate() {
        item["index"] = json!(index);
        let log_id = format!("log-{index:024x}");
        item["log_id"] = json!(log_id);
        if item["exit_code"] == 0 {
            success_log_summary.push(BatchSuccessLogRow { index, log_id });
        } else {
            failure_summary.push(summarize_failure_row(item));
        }
        commands.push(BatchCommandItem {
            reserve_output_bytes: requested.get(index).copied().filter(|&n| n > 0),
            ..Default::default()
        });
    }
    let mut batch = BatchOutcome {
        ok: failure_summary.is_empty(),
        total: rows.len(),
        succeeded: success_log_summary.len(),
        failed: failure_summary.len(),
        handed_off: 0,
        not_started: 0,
        duration_ms: 3,
        handoff_summary: Vec::new(),
        not_started_summary: Vec::new(),
        failure_summary,
        success_log_summary,
        results: rows,
    };
    fit(&mut batch, &commands, budget);
    let (value, wire) = present_to_json_string(
        serialize_outcome(&batch),
        PresentOptions::compact_screen(false),
    );
    assert!(
        wire.len() <= budget,
        "compact batch used {} > {budget} bytes",
        wire.len()
    );
    value
}

#[test]
fn reserves_selected_output_with_errors_and_recoverable_logs() {
    let raw = "key=\"值\\a\"\r\n".repeat(450);
    let result = render(
        vec![
            json!({"exit_code":0, "stdout":"x".repeat(4000)}),
            json!({"exit_code":0, "stdout":raw, "read_hint":"wrong offset", "omitted":"index".repeat(120)}),
            json!({"exit_code":101, "stderr":"error: root cause\r\n", "stderr_tail":"end of error\r\n"}),
        ],
        &[0, 2200],
        COMPACT_SCREEN_BYTES,
    );
    let rows = &result["results"];
    let kept = rows[1]["stdout"].as_str().unwrap();
    assert!(raw.starts_with(kept));
    assert!(json_content_len(kept) >= 2200);
    assert!(json_content_len(kept) > json_content_len(rows[0]["stdout"].as_str().unwrap()));
    assert!(rows[1].get(SHORTFALL).is_none());
    assert_eq!(rows[1]["truncated"], true);
    assert_ne!(rows[1]["read_hint"], "wrong offset");
    assert!(rows[1].get("omitted").is_none());
    assert_eq!(rows[2]["stderr"], "error: root cause\r\n");
    assert_eq!(rows[2]["stderr_tail"], "end of error\r\n");
    assert_eq!(
        result["failure_summary"][0]["diagnostic"],
        "error: root cause"
    );
    for item in rows.as_array().unwrap() {
        assert!(item["log_id"].is_string());
    }
}

#[test]
fn competing_reservations_share_available_bytes_and_report_exact_shortfalls() {
    let rows = vec![
        json!({"exit_code":0, "stdout":"short!"}),
        json!({"exit_code":0, "verify_summary":"x".repeat(6000)}),
        json!({"exit_code":0, "verify_summary":"y".repeat(6000)}),
        json!({"exit_code":101, "stderr":format!("error: important\n{}", "z".repeat(2000))}),
        json!({"exit_code":0, "digest":"noise".repeat(1500)}),
    ];
    let response = render(rows, &[2000, 5000, 5000], COMPACT_SCREEN_BYTES);
    let rows = &response["results"];
    assert_eq!(rows[0]["stdout"], "short!");
    assert!(rows[0].get(SHORTFALL).is_none());
    let sizes = [1, 2].map(|idx| {
        let size = rows[idx]["verify_summary"].as_str().unwrap().len();
        assert_eq!(rows[idx][SHORTFALL].as_u64().unwrap() as usize + size, 5000);
        assert!(rows[idx].get("stdout").is_none());
        size
    });
    assert!(sizes[0].abs_diff(sizes[1]) <= 1);
    assert!(sizes[0] > 1000);
    assert!(
        rows[3]["stderr"]
            .as_str()
            .unwrap()
            .starts_with("error: important")
    );
    assert!(rows[3]["stderr_tail"].as_str().unwrap().ends_with("zzz"));
    assert!(rows[4].get("digest").is_none());
    assert_eq!(rows[4]["truncated"], true);
}

#[test]
fn reserves_compact_visible_bytes_after_overlap_and_never_splits_characters() {
    let text = "head😀".to_owned();
    let output = render(
        vec![
            json!({"exit_code":0, "stdout":text, "stdout_tail":"😀tail", "previewOverlap":{"stdout":[4,8]}}),
            json!({"exit_code":0, "stdout":"x".repeat(8000)}),
        ],
        &[100, 100],
        COMPACT_SCREEN_BYTES,
    );
    assert_eq!(output["results"][0]["stdout"], "head");
    assert_eq!(output["results"][0]["stdout_tail"], "😀tail");
    assert!(output["results"][0].get(SHORTFALL).is_none());
    for cap in 0..100 {
        let sample = "abc\0\r\n😀中文\t\"";
        for tail in [false, true] {
            let view = clip(sample, cap, tail);
            assert!(json_content_len(view) <= cap);
            assert!(if tail {
                sample.ends_with(view)
            } else {
                sample.starts_with(view)
            });
        }
    }
}

#[test]
fn optional_labels_and_duplicate_log_handles_yield_to_reservations() {
    for reserve in [1024, 2850] {
        let rows = vec![
            json!({
                "exit_code":0, "still_running":false, "duration_ms":100, "name":"中".repeat(64),
                "stdout":"a".repeat(3001), "audit_id":"aud-1234567890123456"
            });
            8
        ];
        let out = render(rows, &[reserve], COMPACT_SCREEN_BYTES);
        let items = out["results"].as_array().unwrap();
        assert!(
            items[0]["stdout"].as_str().unwrap().len() >= reserve,
            "{out}"
        );
        assert!(items[0].get(SHORTFALL).is_none());
        for (idx, item) in items.iter().enumerate() {
            assert_eq!(item["index"], idx);
            assert!(item["log_id"].is_string());
        }
    }
}

#[test]
fn spill_errors_cannot_exhaust_the_compact_screen() {
    let rows = vec![
        json!({
            "exit_code":101, "stdout":"x".repeat(3000), "stderr":"error: bad output\n",
            "spill_error":{"stdout":"disk unavailable ".repeat(32), "stderr":"same error".repeat(40)},
            "spill_truncated":true, "long_lines_skipped":{"stdout":12, "stderr":2},
            "warnings":["Batch input OUT_x exceeds 16384 bytes per value. Read FILE_x."]
        });
        MAX_BATCH_COMMANDS
    ];
    let out = render(rows, &[3000; MAX_BATCH_COMMANDS], COMPACT_SCREEN_BYTES);
    for row in out["results"].as_array().unwrap() {
        assert_eq!(row["exit_code"], 101);
        assert_eq!(row["spill_truncated"], true);
        assert!(row["log_id"].is_string());
        assert!(row["warnings"].to_string().contains("inputs"));
        assert!(row["warnings"].to_string().contains("spill"));
        assert!(row[SHORTFALL].is_number());
    }
    for row in out["failure_summary"].as_array().unwrap() {
        assert!(
            row["diagnostic"]
                .as_str()
                .unwrap()
                .starts_with("error: bad")
        );
    }
}

#[test]
fn maximum_batches_keep_handles_and_signal_unmet_requests_within_4k() {
    for exit_code in [0, 101, -1] {
        let rows: Vec<_> = (0..MAX_BATCH_COMMANDS)
            .map(|idx| {
                json!({
                    "exit_code":exit_code, "id":format!("node_{idx:026}"),
                    "still_running":false, "timed_out":exit_code == -1,
                    "killed_by": (exit_code == -1).then_some("timeout"),
                    "name":"中".repeat(64), "audit_id":"aud-1234567890123456", "duration_ms":10000,
                    "warnings":["Batch input OUT_source was not bound. Add source to inputs."],
                    "stdout":"\x07\t".repeat(1500), "stderr":"error: sample error\n",
                    "stderr_spill_path":"C:\\temp\\example\\very-long-spill-path.txt",
                    "read_hint":"stale".repeat(80), "omitted":"nav".repeat(150)
                })
            })
            .collect();
        let result = render(
            rows,
            &[OUTPUT_CAP_BYTES; MAX_BATCH_COMMANDS],
            COMPACT_SCREEN_BYTES,
        );
        let items = result["results"].as_array().unwrap();
        assert_eq!(items.len(), MAX_BATCH_COMMANDS);
        for (idx, row) in items.iter().enumerate() {
            assert_eq!(row["index"], idx);
            assert!(row["log_id"].is_string());
            assert_eq!(row["exit_code"], exit_code);
            if exit_code == -1 {
                assert_eq!(row["timed_out"], true);
            }
            assert!(row[SHORTFALL].as_u64().unwrap() > 0);
            assert!(row["warnings"].is_array());
        }
        if exit_code != 0 {
            assert!(
                result["failure_summary"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["diagnostic"].is_string())
            );
        }
    }
}

#[test]
fn failed_item_prefers_stderr_tail_over_head_under_extreme_budget_starvation() {
    let mut item = json!({
        "exit_code": 1,
        "stderr": "head warning line\n",
        "stderr_tail": "fatal root cause\n",
    });
    let mut preview = Preview::take(&mut item, 0, true);
    // Overhead for "stderr_tail" is 11 + 6 = 17 bytes; 30 bytes fits only one field.
    preview.restore(item.as_object_mut().unwrap(), 30);
    assert!(
        item.get("stderr_tail").is_some(),
        "expected stderr_tail to win under extreme budget starvation: {item}"
    );
    assert!(
        item.get("stderr").is_none(),
        "expected stderr head to yield when only one field fits: {item}"
    );
}
