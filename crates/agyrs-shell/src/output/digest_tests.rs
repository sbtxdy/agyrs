use super::*;
use crate::output::ChannelConfig;
use serde_json::{Value, json};

#[test]
fn digests_nested_json_respecting_depth_key_cap_and_string_clip() {
    let mut obj = serde_json::Map::new();
    let long_s = "中文Preview字符串".repeat(12);
    obj.insert("a_long_text".to_string(), json!(long_s));
    obj.insert(
        "b_nested".to_string(),
        json!({
            "l1": { "l2": { "l3": { "l4": { "hidden": 1 } } } },
            "rows": [
                { "id": 1, "name": "alpha" },
                { "id": 2, "name": "beta" },
                { "id": 3, "name": "gamma" },
                { "id": 4, "name": "delta" }
            ]
        }),
    );
    for i in 0..16 {
        obj.insert(format!("k_{i:02}"), json!(i));
    }
    let raw = serde_json::to_string_pretty(&Value::Object(obj)).unwrap();
    let (kind, out) = classify_and_digest(&raw, 4_000);
    assert_eq!(kind, DigestKind::Json);
    assert!(out.starts_with("[digest: json |"));
    assert!(out.contains("... (+6 more keys)"), "out={out}");
    assert!(out.contains("l3: {1 keys}"), "out={out}");
    assert!(out.contains("...(len="), "long string must clip: {out}");
    assert!(out.contains("// 4 items"), "array count must show: {out}");
    assert!(
        out.contains("more items)"),
        "homogeneous middle items folded: {out}"
    );
}

#[test]
fn digests_ndjson_with_key_frequencies_and_head_tail_records() {
    let mut lines = Vec::new();
    for i in 0..15 {
        lines.push(format!(r#"{{"seq":{i},"level":"info","msg":"event-{i}"}}"#));
    }
    let raw = lines.join("\n");
    let (kind, out) = classify_and_digest(&raw, 4_000);
    assert_eq!(kind, DigestKind::Ndjson);
    assert!(out.contains("15 records"), "out={out}");
    assert!(out.contains("Keys:"), "out={out}");
    assert!(out.contains("L1:"), "out={out}");
    assert!(out.contains("L15:"), "out={out}");
    assert!(out.contains("records omitted"), "out={out}");
}

#[test]
fn json_preserves_key_order_duplicate_values_and_array_shapes() {
    let raw = r#"[{"z":0,"a":false,"z":1.0},{"a":null,"z":2},[],[true,"界\n"]]"#;
    let (kind, out) = classify_and_digest(raw, 4_000);
    assert_eq!(kind, DigestKind::Json);
    assert_eq!(
        out,
        format!(
            r#"[digest: json | {} B | array (4 items)]
[ // 4 items
  [0]: {{
    z: 1.0,
    a: false
  }}
  ... (2 more items)
  [3]: [ // 2 items
    [0]: true,
    [1]: "界\n"
  ]
]"#,
            raw.len()
        )
    );

    let keys = (0..12).map(|i| format!(r#""k{i}":0,"#)).collect::<String>();
    let raw = format!(r#"[{{{keys}"x":1,"k0":9}},{{{keys}"y":2}},null]"#);
    let out = digest_text(&raw, 4_000);
    assert!(out.contains("k0: 9"), "{out}");
    assert!(out.contains("[1]: {"), "shape includes hidden keys: {out}");
    assert_eq!(out.matches("... (+1 more keys)").count(), 2);
}

#[test]
fn json_validates_skipped_subtrees_and_trailing_input() {
    for invalid in ["1e999", r#""\uD800""#, "[1,]", "{\"x\":}"] {
        let raw = format!("[[[[[{invalid}]]]]]");
        assert_ne!(classify_and_digest(&raw, 512).0, DigestKind::Json, "{raw}");
        let records = format!("{{}}\n[]\n{{\"k\":[{invalid}]}}\n{{}}");
        assert_ne!(classify_and_digest(&records, 512).0, DigestKind::Ndjson);
    }
    let too_deep = format!("{}0{}", "[".repeat(128), "]".repeat(128));
    assert_ne!(classify_and_digest(&too_deep, 512).0, DigestKind::Json);
    assert_ne!(classify_and_digest("{} trailing", 512).0, DigestKind::Json);
    assert_ne!(classify_and_digest("{}\n[]", 512).0, DigestKind::Ndjson);
    assert_ne!(
        classify_and_digest("{}\n[]\n{}\n{}\n[]x", 512).0,
        DigestKind::Ndjson
    );
}

#[test]
fn ndjson_counts_distinct_object_keys_and_clips_invalid_tail() {
    let tail = "坏".repeat(210);
    let raw = [
        "",
        r#"{"b":0,"b":2}"#,
        "",
        "[]",
        r#"{"a":1}"#,
        "{}",
        r#"{"a":{"nested":true}}"#,
        r#"{"ignored":1}x"#,
        &tail,
        "",
    ]
    .join("\r\n");
    let (kind, out) = classify_and_digest(&raw, 4_000);
    assert_eq!(kind, DigestKind::Ndjson);
    assert_eq!(
        out,
        format!(
            "[digest: ndjson | 7 records | {} B]
Keys: a(2/4), b(1/4)
L2: {{
  b: 2
}}
L4: []
... (4 records omitted) ...
L9: {}",
            raw.len(),
            "坏".repeat(200)
        )
    );
}

#[test]
fn ndjson_scans_at_most_2000_records_and_still_previews_the_tail() {
    let mut raw = "{\"id\":1}\n".repeat(2_000);
    raw.push_str("{\"extra\":0}\n{\"tail\":true}\n");
    super::json::PARSE_COUNT.set(0);
    let out = digest_text(&raw, 4_000);
    assert_eq!(super::json::PARSE_COUNT.get(), 2_001);
    assert!(out.contains("Keys: id(2000/2000)\n"), "{out}");
    assert!(out.ends_with("L2002: {\n  tail: true\n}"), "{out}");
}

#[test]
fn ndjson_previews_start_one_level_deeper_and_allow_a_scalar_after_sampling() {
    let raw = "{\"a\":{\"b\":{\"c\":[1,2,3]}}}\n[]\n{}\n{}\n[]\n\"last\\r\\nline\"";
    let (kind, out) = classify_and_digest(raw, 4_000);
    assert_eq!(kind, DigestKind::Ndjson);
    assert!(out.contains("c: [3 items]"), "{out}");
    assert!(out.ends_with(r#"L6: "last\r\nline""#), "{out}");
    for budget in [0, 1, 14, 60, 110] {
        assert_eq!(
            digest_text(raw, budget),
            truncate_fence_safe_bytes(&out, budget)
        );
    }
}

#[test]
fn digest_budget_retries_reuse_both_json_and_ndjson_previews() {
    let stdout = OutputChannel::with_config(ChannelConfig::default());
    let stderr = OutputChannel::with_config(ChannelConfig::default());
    let row = json!({"message": "界".repeat(80), "detail": "行".repeat(80)}).to_string();
    // The first line closes an inner object, while the outer array continues.
    stdout.push(format!("[{row}\n,{row}]").as_bytes());
    stderr.push(format!("{row}\n").repeat(5).as_bytes());
    stdout.finish();
    stderr.finish();
    let mut probes = 0;
    super::json::PARSE_COUNT.set(0);
    let digest = digest_channels_to_budget(
        &DigestChannelsArgs {
            stdout: &stdout,
            stderr: &stderr,
            merge_stderr: false,
            include_stdout: true,
            include_stderr: true,
            strip_ansi: true,
            screen_budget: Some(1_600),
            encoding: None,
        },
        |_| {
            probes += 1;
            1_750
        },
    )
    .expect("both channels have JSON data");
    assert_eq!(probes, 3);
    assert_eq!(super::json::PARSE_COUNT.get(), 6);
    assert!(digest.len() <= 320, "{digest}");
    assert!(digest.contains("[stdout]\n[digest: json |"), "{digest}");
    assert!(digest.contains("[stderr]\n[digest: ndjson |"), "{digest}");
}

#[test]
fn digests_csv_tsv_markdown_pipe_and_aligned_tables() {
    // 1. Quote-aware CSV
    let mut csv = String::from("id,name,notes\n");
    for i in 0..12 {
        csv.push_str(&format!("{i},\"item, {i}\",ok\n"));
    }
    let (csv_kind, csv_out) = classify_and_digest(&csv, 4_000);
    assert_eq!(csv_kind, DigestKind::Table);
    assert!(
        csv_out.contains("table (csv) | 12 rows x 3 cols"),
        "{csv_out}"
    );
    assert!(csv_out.contains("rows omitted"), "{csv_out}");

    // 2. Markdown pipe table
    let mut md_tbl = String::from("| Name | Status | Time |\n| --- | --- | --- |\n");
    for i in 0..6 {
        md_tbl.push_str(&format!("| job_{i} | pass | {i}ms |\n"));
    }
    let (pipe_kind, pipe_out) = classify_and_digest(&md_tbl, 4_000);
    assert_eq!(pipe_kind, DigestKind::Table);
    assert!(
        pipe_out.contains("table (pipe) | 6 rows x 3 cols"),
        "{pipe_out}"
    );

    // 3. Whitespace-aligned CLI table
    let mut aligned = String::from("NAME            READY   STATUS    AGE\n");
    for i in 0..10 {
        aligned.push_str(&format!("pod-{i:<11} 1/1     Running   {i}m\n"));
    }
    let (aligned_kind, aligned_out) = classify_and_digest(&aligned, 4_000);
    assert_eq!(aligned_kind, DigestKind::Table);
    assert!(
        aligned_out.contains("table (aligned) | 10 rows x 4 cols"),
        "{aligned_out}"
    );

    // 4. Plain single-column log with 2 spaces on first line must NOT classify as 2-col table
    let mut plain_log = vec![
        "2026-12-08  INFO starting worker",
        "step 1 ready",
        "step 2 processing",
        "step 3 waiting",
        "ERROR: hidden panic detail",
        "step 4 finished",
    ];
    plain_log.extend(std::iter::repeat_n("heartbeat ok", 30));
    let (plain_kind, plain_out) = classify_and_digest(&plain_log.join("\n"), 4_000);
    assert_eq!(plain_kind, DigestKind::Text, "{plain_out}");
    assert!(
        plain_out.contains("ERROR: hidden panic detail"),
        "{plain_out}"
    );

    // 5. Pipe row without trailing `|` must not gain spurious leading empty column
    assert_eq!(split_pipe_row("| alpha | beta"), vec!["alpha", "beta"]);
}

#[test]
fn digests_markdown_outline_ignoring_fenced_code_and_folding_duplicate_siblings() {
    let md = "\
# Overview
Intro text here.

```bash
# not a heading inside code fence
echo ok
```

## Step
First step body
## Step
Second step body
# Appendix
Final notes
";
    let (kind, out) = classify_and_digest(md, 4_000);
    assert_eq!(kind, DigestKind::Outline);
    assert!(out.contains("outline (markdown)"), "{out}");
    assert!(!out.contains("not a heading"), "{out}");
    assert!(out.contains("Step (x2, L9-L12)"), "{out}");
    assert!(out.contains("Overview (L1-L8)"), "{out}");
    assert!(out.contains("Appendix (L13-L14)"), "{out}");
}

#[test]
fn markdown_budget_removes_previews_before_folding_sections() {
    let preview = "界".repeat(80);
    let mut doc = format!("# Setup\n{preview}\n");
    for i in 0..160 {
        writeln!(doc, "## Detail {i}\n{preview}").unwrap();
    }
    doc.push_str("# Recovery\nlast section\n");

    let headings_only = digest_text(&doc, 6_000);
    assert!(headings_only.contains("Detail 159 (L321-L322)"));
    assert!(headings_only.contains("Recovery (L323-L324)"));
    assert!(!headings_only.contains(" :: "));

    let folded = digest_text(&doc, 256);
    assert!(folded.len() <= 256, "{folded}");
    assert!(folded.contains("Setup (L1-L322)"), "{folded}");
    assert!(folded.contains("Recovery (L323-L324)"), "{folded}");
    assert!(!folded.contains("Detail"));
}

#[test]
fn markdown_overflow_keeps_last_root_and_respects_tiny_utf8_caps() {
    let mut doc = String::new();
    for i in 0..80 {
        writeln!(doc, "## 章 {i}").unwrap();
    }
    doc.push_str("## Recovery");
    let out = digest_text(&doc, 220);
    assert!(out.contains("章 0 (L1-L1)"), "{out}");
    assert!(out.contains("Recovery (L81-L81)"), "{out}");
    for budget in [1, 2, 3, 8, 32, 63, 128, 220] {
        assert!(digest_text(&doc, budget).len() <= budget);
    }
}

#[test]
fn digests_long_text_folding_repeated_lines_and_honoring_utf8_byte_cap() {
    let mut lines = vec!["boot sequence started"];
    lines.extend(std::iter::repeat_n("heartbeat tick 100ms ok", 50));
    lines.push("ERROR: database connection refused on port 5432");
    lines.extend(std::iter::repeat_n("retrying connection...", 40));
    lines.push("process exited with status 1");
    let raw = lines.join("\n");

    let (kind, out) = classify_and_digest(&raw, 4_000);
    assert_eq!(kind, DigestKind::Text);
    assert!(out.contains("[x50 similar lines]"), "{out}");
    assert!(out.contains("ERROR: database connection refused"), "{out}");

    // Lines sharing a >120-char prefix where a signal keyword appears after char 120 must NOT fold
    let prefix = "prefix_segment_".repeat(9); // 135 chars
    let long_prefix_log = [
        format!("{prefix} ok 1"),
        format!("{prefix} ok 2"),
        format!("{prefix} ERROR late failure"),
        format!("{prefix} ok 3"),
    ];
    let (lp_kind, lp_out) = classify_and_digest(&long_prefix_log.join("\n"), 4_000);
    assert_eq!(lp_kind, DigestKind::Text);
    assert!(lp_out.contains("ERROR late failure"), "{lp_out}");

    // Strict UTF-8 byte boundary with CJK text
    let cjk = (0..60)
        .map(|i| format!("第{i}行：中文结构摘要边界测试数据"))
        .collect::<Vec<_>>()
        .join("\n");
    let capped = digest_text(&cjk, 180);
    assert!(
        capped.len() <= 180,
        "capped output {} exceeded 180 bytes",
        capped.len()
    );
}

#[test]
fn digests_dual_channels_stripping_ansi_and_respecting_screen_budget() {
    let out_ch = OutputChannel::with_config(ChannelConfig::default());
    let err_ch = OutputChannel::with_config(ChannelConfig::default());
    let mut payload = String::new();
    for i in 0..120 {
        payload.push_str(&format!(
            "\x1b[32m{{\"idx\":{i},\"msg\":\"line-{i}\"}}\x1b[0m\n"
        ));
    }
    out_ch.push(payload.as_bytes());
    out_ch.finish();
    err_ch.push(b"\x1b[31mwarning: minor note\x1b[0m\n");
    err_ch.finish();

    let digested = digest_channels_to_budget(
        &DigestChannelsArgs {
            stdout: &out_ch,
            stderr: &err_ch,
            merge_stderr: false,
            include_stdout: true,
            include_stderr: true,
            strip_ansi: true,
            screen_budget: Some(1_600),
            encoding: None,
        },
        |cand| cand.len() + 256,
    )
    .expect("non-empty channels must digest");

    assert!(digested.contains("[stdout]"), "{digested}");
    assert!(digested.contains("[stderr]"), "{digested}");
    assert!(
        !digested.contains("\x1b["),
        "ANSI must be stripped: {digested}"
    );
    assert!(digested.len() <= 1_600, "len={}", digested.len());
}

fn has_unclosed_fence(text: &str) -> bool {
    let mut open: Option<(char, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(fc) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') else {
            continue;
        };
        let count = trimmed.chars().take_while(|&c| c == fc).count();
        if count < 3 {
            continue;
        }
        let tail = trimmed.trim_start_matches(fc);
        match open {
            Some((open_ch, open_len))
                if open_ch == fc && count >= open_len && tail.trim().is_empty() =>
            {
                open = None;
            }
            None if fc != '`' || !tail.contains('`') => {
                open = Some((fc, count));
            }
            _ => {}
        }
    }
    open.is_some()
}

#[test]
fn digest_text_truncating_fenced_code_block_stays_within_budget_and_closes_fences() {
    let mut fenced_doc = String::from("# Snippet\n```rust\n");
    for label in [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
    ] {
        writeln!(
            fenced_doc,
            "fn {label}_handler() -> &'static str {{ \"{label}_payload\" }}"
        )
        .unwrap();
    }
    fenced_doc.push_str("```\n");

    for budget in [1, 16, 48, 96, 140, 220] {
        let out = digest_text(&fenced_doc, budget);
        assert!(
            out.len() <= budget,
            "digest_text exceeded budget {budget}: len={}",
            out.len()
        );
        assert!(
            !has_unclosed_fence(&out),
            "digest_text left unclosed fence under budget {budget}:\n{out}"
        );
    }

    let raw_fenced = &fenced_doc["# Snippet\n".len()..];
    for budget in [96, 140, 220] {
        let truncated = agyrs_core::budget::truncate_fence_safe_bytes(raw_fenced, budget);
        assert!(
            truncated.len() <= budget,
            "truncate_fence_safe_bytes exceeded budget {budget}: len={}",
            truncated.len()
        );
        assert!(
            !has_unclosed_fence(&truncated),
            "truncate_fence_safe_bytes left unclosed fence under budget {budget}:\n{truncated}"
        );
    }
}
