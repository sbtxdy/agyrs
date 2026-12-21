use super::*;
use crate::line_budget::{gap_sep_len, omitted_marker};

#[test]
fn fatal_exit_code_descriptions_cover_unix_and_windows_crashes() {
    assert_eq!(
        format_exit_failure_label(Some(137)),
        "exit 137 / SIGKILL - possible OOM"
    );
    assert_eq!(
        format_exit_failure_label(Some(139)),
        "exit 139 / SIGSEGV - segmentation fault"
    );
    assert_eq!(
        format_exit_failure_label(Some(-1073741819)),
        "exit 0xC0000005 / STATUS_ACCESS_VIOLATION"
    );
    assert_eq!(format_exit_failure_label(Some(2)), "exit 2");
    assert_eq!(format_exit_failure_label(None), "exit err");
}

#[test]
fn zero_tests_requires_explicit_totals_and_reserves_alert_budget() {
    const NOTICE: &str = "Warning: test summaries report zero tests run.";
    for line in [
        "test result: ok. 0 passed; 0 failed; 3 ignored",
        "collected 0 items",
        "# tests 0",
        "ℹ tests 0",
    ] {
        let short = prepare_compact_command_output(line, "", Some(0), false, None);
        assert!(render_prepared_to_bytes(&short, 100, 200).starts_with(NOTICE));
    }
    let log = format!(
        "{}# tests 0\nwarning: 构建",
        "tests: long summary line\n".repeat(30)
    );
    let long = prepare_compact_command_output(&log, "", Some(0), false, None);
    let capped = render_prepared_to_bytes(&long, 100, 85);
    assert!(
        capped.starts_with(&format!("{NOTICE}\nWarning (1): warning: 构建")),
        "{capped}"
    );
    assert!(capped.len() <= 85);
    for positive in [
        "test result: ok. 1 passed; 0 failed",
        "# tests 10",
        "ℹ tests 1",
        "collected 2 items",
        "=== 2 passed in 0.01s ===",
        "ok 1 - smoke",
        "test module::smoke ... ok",
    ] {
        let mixed = prepare_compact_command_output(&log, positive, Some(0), false, None);
        assert!(!mixed.body_text.contains(NOTICE), "{positive}");
    }
    for (out, code) in [
        ("build ok", 0),
        ("collected 0 items", 5),
        ("# tests 01x", 0),
        ("...[truncated 65536 bytes]...\n# tests 0", 0),
    ] {
        let p = prepare_compact_command_output(out, "", Some(code), false, None);
        assert!(!p.body_text.contains(NOTICE), "{out}");
    }
}
#[test]
fn prepare_compact_command_output_covers_all_prepared_kinds() {
    let spawn_err = prepare_compact_command_output("", "", None, false, Some("binary not found"));
    assert_eq!(spawn_err.kind, PreparedKind::Error);
    assert!(spawn_err.body_text.contains("binary not found"));

    let timed = prepare_compact_command_output("line1\nline2", "", None, true, None);
    assert_eq!(timed.kind, PreparedKind::Timeout);
    assert!(timed.body_text.starts_with("TIMED OUT\n"));

    let timed_empty = prepare_compact_command_output("", "", None, true, None);
    assert_eq!(timed_empty.kind, PreparedKind::Timeout);
    assert_eq!(timed_empty.body_text, "TIMED OUT (no output)");

    let pass_empty = prepare_compact_command_output("", "", Some(0), false, None);
    assert_eq!(pass_empty.kind, PreparedKind::PassEmpty);
    assert_eq!(pass_empty.body_text, "OK");

    let pass_verbatim = prepare_compact_command_output(
        "running 12 tests\ntest a ... ok\ntest result: ok. 12 passed; 0 failed",
        "",
        Some(0),
        false,
        None,
    );
    assert_eq!(pass_verbatim.kind, PreparedKind::PassVerbatim);
    assert!(pass_verbatim.body_text.contains("running 12 tests"));
    assert!(pass_verbatim.body_text.contains("12 passed"));

    let mut long_pass = String::new();
    for i in 0..25 {
        let _ = writeln!(long_pass, "test suite::case_{i} ... ok");
    }
    long_pass.push_str("test result: ok. 25 passed; 0 failed; 0 ignored\n");
    let pass_sum = prepare_compact_command_output(&long_pass, "", Some(0), false, None);
    assert_eq!(pass_sum.kind, PreparedKind::PassSummary);
    assert!(pass_sum.body_text.contains("1 target: 25 passed, 0 failed"));

    let fail_empty = prepare_compact_command_output("", "", Some(137), false, None);
    assert_eq!(fail_empty.kind, PreparedKind::FailEmpty);
    assert!(fail_empty.body_text.contains("SIGKILL"));

    let fail_lines =
        prepare_compact_command_output("", "error: broken build", Some(1), false, None);
    assert_eq!(fail_lines.kind, PreparedKind::FailLines);
    assert!(fail_lines.body_text.contains("broken build"));
}

#[test]
fn compact_long_failure_lines_folds_oversized_single_line_and_keeps_head_and_tail() {
    let huge_error = format!("error: {}END_MARKER", "x".repeat(2_000));
    let single_out = compact_long_failure_lines(&[huge_error], 200);
    assert!(single_out.chars().count() <= 200);
    assert!(single_out.contains("error:"));
    assert!(single_out.contains("END_MARKER"));

    let mut lines = Vec::new();
    for i in 0..30 {
        lines.push(format!("info preamble line {i}"));
    }
    lines.push("Caused by: FIRST_ROOT_CAUSE_TOKEN".to_string());
    for i in 0..120 {
        lines.push(format!("error: intermediate noise #{i} {}", "z".repeat(40)));
    }
    lines.push("error: FINAL_SUMMARY_TOKEN".to_string());

    let compacted = compact_long_failure_lines(&lines, 600);
    assert!(
        compacted.chars().count() <= 600,
        "len={}",
        compacted.chars().count()
    );
    assert!(
        compacted.contains("FIRST_ROOT_CAUSE_TOKEN"),
        "lost first root cause:\n{compacted}"
    );
    assert!(
        compacted.contains("FINAL_SUMMARY_TOKEN"),
        "lost final summary:\n{compacted}"
    );
}

#[test]
fn render_prepared_to_bytes_converges_cleanly_on_multibyte_cjk_logs() {
    let mut cjk = String::new();
    for i in 0..150 {
        cjk.push_str(&format!("错误：第{i}行 找不到符号 `示例变量_{i}`\n"));
    }
    let prepared = prepare_compact_command_output("", &cjk, Some(1), false, None);
    let rendered = render_prepared_to_bytes(&prepared, 1_200, 600);
    assert!(rendered.len() <= 600, "bytes={}", rendered.len());
    assert!(rendered.contains("错误"), "{rendered}");
}

#[test]
fn short_multiline_passing_output_is_preserved_verbatim() {
    let short_out = format!(
        "src/new.md: Unicode text, UTF-8 text\n# Heading {}$\nline 2 {}$\nline 3 {}$\n M crates/agyrs-verify/src/compactor.rs\n?? src/new.md",
        "a".repeat(90),
        "b".repeat(90),
        "c".repeat(90)
    );
    assert!(short_out.chars().count() > 320);

    let prepared = prepare_compact_command_output(&short_out, "", Some(0), false, None);
    assert_eq!(prepared.kind, PreparedKind::PassVerbatim);
    assert_eq!(render_prepared_to_bytes(&prepared, 4_000, 9_600), short_out);

    let tight = render_prepared_to_bytes(&prepared, 160, 160);
    assert!(tight.len() <= 160, "bytes={}", tight.len());
    assert!(
        tight.chars().count() <= 160,
        "chars={}",
        tight.chars().count()
    );
}

#[test]
fn cargo_workspace_test_output_aggregates_targets_and_ignores_doc_test_headers() {
    let mut stdout = String::new();
    let target_counts: [u64; 16] = [17, 15, 22, 31, 28, 19, 14, 24, 22, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(target_counts.iter().sum::<u64>(), 192);

    for (t_idx, &count) in target_counts.iter().enumerate() {
        let _ = writeln!(stdout, "\nrunning {count} tests");
        for i in 0..count.min(3) {
            let _ = writeln!(stdout, "test target_{t_idx}::case_{i} ... ok");
        }
        let _ = writeln!(
            stdout,
            "\ntest result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        );
    }

    let stderr = concat!(
        "   Compiling agyrs-core v0.3.2\n",
        "   Compiling agyrs-verify v0.3.2\n",
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.85s\n",
        "     Running unittests src/lib.rs (target/debug/deps/agyrs_core-111)\n",
        "     Running tests/cli_integration.rs (target/debug/deps/cli_integration-222)\n",
        "   Doc-tests agyrs_core\n",
        "   Doc-tests agyrs_snapshot\n",
        "   Doc-tests agyrs_verify\n"
    );

    let prepared = prepare_compact_command_output(&stdout, stderr, Some(0), false, None);
    assert_eq!(prepared.kind, PreparedKind::PassSummary);
    let rendered = render_prepared_to_bytes(&prepared, 4_000, 9_600);
    assert!(
        rendered.contains("16 targets: 192 passed, 0 failed, 0 ignored"),
        "missing aggregated cargo target count:\n{rendered}"
    );
    assert!(rendered.contains("Finished `test` profile"), "{rendered}");
    assert!(
        !rendered.contains("Doc-tests agyrs_snapshot")
            && !rendered.contains("Doc-tests agyrs_verify"),
        "Doc-tests headers should not pollute summary:\n{rendered}"
    );
}

#[test]
fn non_cargo_long_test_outputs_keep_full_summaries_beyond_320_chars() {
    let mut vitest = String::new();
    for i in 0..25 {
        let _ = writeln!(vitest, " ✓ src/module_{i}.test.ts (6 tests) 10ms");
    }
    let _ = writeln!(vitest, " Test Files  25 passed (25)");
    let _ = writeln!(vitest, "      Tests  150 passed (150)");
    let _ = writeln!(
        vitest,
        "  Duration  1.45s (transform 120ms, setup 0ms, collect 300ms, {})",
        "detail=ok ".repeat(35)
    );

    let prepared = prepare_compact_command_output(&vitest, "", Some(0), false, None);
    assert_eq!(prepared.kind, PreparedKind::PassSummary);
    let rendered = render_prepared_to_bytes(&prepared, 4_000, 9_600);
    assert!(
        rendered.chars().count() > 320,
        "clamped at 320:\n{rendered}"
    );
    assert!(
        rendered.contains("Test Files  25 passed (25)"),
        "{rendered}"
    );
    assert!(rendered.contains("Tests  150 passed (150)"), "{rendered}");
    assert!(rendered.contains("Duration  1.45s"), "{rendered}");
    assert!(!rendered.contains("module_0.test.ts"), "{rendered}");
}

#[test]
fn root_cause_panic_takes_priority_over_earlier_test_failed_progress_tick() {
    let mut lines = Vec::new();
    lines.push("running 80 tests".to_string());
    lines.push("test auth::rejects_expired ... FAILED".to_string());
    for i in 0..75 {
        lines.push(format!("test suite::pass_{i} ... ok"));
    }
    lines.push("failures:".to_string());
    lines.push("---- auth::rejects_expired stdout ----".to_string());
    lines.push("thread 'auth::rejects_expired' panicked at src/auth.rs:88:9:".to_string());
    lines.push("assertion `left == right` failed: EXPIRED_TOKEN_ROOT_CAUSE".to_string());
    lines.push("  left: 200".to_string());
    lines.push(" right: 401".to_string());
    for i in 0..40 {
        lines.push(format!(
            "error: secondary cascading failure #{i} {}",
            "z".repeat(45)
        ));
    }
    lines.push("test result: FAILED. 75 passed; 5 failed; 0 ignored".to_string());

    let compacted = compact_long_failure_lines(&lines, 900);
    assert!(compacted.chars().count() <= 900);
    assert!(
        compacted.contains("EXPIRED_TOKEN_ROOT_CAUSE"),
        "root cause panic must not be dropped behind early FAILED tick:\n{compacted}"
    );
}

#[test]
fn node_summaries_discount_empty_files_and_label_uncertain_spec_results() {
    for actual in [0, 1, 30] {
        for marker in ["#", "ℹ"] {
            let mut log = String::new();
            for n in 0..30 {
                let name = if n < actual {
                    format!("case_{n}")
                } else {
                    if marker == "#" {
                        log.push_str("1..0\n");
                    }
                    format!("file_{n}.test.mjs")
                };
                if marker == "#" {
                    let _ = writeln!(log, "# Subtest: {name}\nok {} - {name}", n + 1);
                } else {
                    let _ = writeln!(log, "✔ {name} (1.2ms)");
                }
            }
            for line in [
                "tests 30",
                "suites 0",
                "pass 30",
                "fail 0",
                "skipped 0",
                "todo 0",
            ] {
                let _ = writeln!(log, "{marker} {line}");
            }
            let prepared = prepare_compact_command_output(&log, "", Some(0), false, None);
            let summary = render_prepared_to_bytes(&prepared, 300, 300);
            if marker == "ℹ" && actual < 30 {
                assert!(
                    summary.contains(&format!("{actual} confirmed passed")),
                    "{summary}"
                );
                assert!(summary.contains("unknown"), "{summary}");
                assert_eq!(prepared.tests.count, None);
            } else {
                assert!(
                    summary.contains(&format!("{marker} pass {actual}")),
                    "{summary}"
                );
                assert_eq!(prepared.tests.count, Some(actual));
            }
            if actual < 30 {
                assert!(!summary.contains("tests 30"), "{summary}");
                assert!(!summary.contains("pass 30"), "{summary}");
            }
        }
    }
}

#[test]
fn pass_verbatim_boundaries_and_node_test_summary_are_accurate() {
    let twenty_lines = (1..=20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let p20 = prepare_compact_command_output(&twenty_lines, "", Some(0), false, None);
    assert_eq!(p20.kind, PreparedKind::PassVerbatim);

    let twenty_one_lines = (1..=21)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let p21 = prepare_compact_command_output(&twenty_one_lines, "", Some(0), false, None);
    assert_eq!(p21.kind, PreparedKind::PassSummary);

    let mut node_test = String::new();
    for i in 0..25 {
        let _ = writeln!(node_test, "✔ case {i} (1.2ms)");
    }
    node_test.push_str("ℹ tests 25\nℹ suites 4\nℹ pass 25\nℹ fail 0\nℹ duration_ms 142.5\n");
    let node_prep = prepare_compact_command_output(&node_test, "", Some(0), false, None);
    assert_eq!(node_prep.kind, PreparedKind::PassSummary);
    assert!(
        node_prep.body_text.contains("ℹ pass 25"),
        "{}",
        node_prep.body_text
    );
    assert!(
        node_prep.body_text.contains("ℹ fail 0"),
        "{}",
        node_prep.body_text
    );
    assert!(
        node_prep.body_text.contains("ℹ duration_ms 142.5"),
        "{}",
        node_prep.body_text
    );
}

#[test]
fn omitted_marker_and_gap_sep_lengths_match_formatted_strings() {
    for n in [0, 1, 9, 10, 99, 100, 999, 1000, 99_999, 1_000_000] {
        assert_eq!(omitted_marker_len(n), omitted_marker(n).len());
    }
    for (a, b) in [(0, 1), (0, 2), (5, 16), (10, 100_000)] {
        assert_eq!(gap_sep_len(a, b), gap_sep(a, b).len());
    }
}

#[test]
fn compact_long_failure_lines_packs_vitest_and_pytest_headers_under_tight_budget() {
    let mut vitest = vec![
        " FAIL  src/a.test.ts > alpha > fails first".to_string(),
        "AssertionError: expected 1 to be 2".to_string(),
        " ❯ src/a.test.ts:12:5".to_string(),
    ];
    for i in 1..=20 {
        vitest.push(format!("     {i}|   const pad_a_{i} = {};", "x".repeat(40)));
    }
    vitest.push(" FAIL  src/b.test.ts > beta > fails second".to_string());
    vitest.push("TypeError: bad input".to_string());
    vitest.push(" ❯ src/b.test.ts:24:9".to_string());
    for i in 1..=20 {
        vitest.push(format!("     {i}|   const pad_b_{i} = {};", "y".repeat(40)));
    }
    vitest.push(" Tests  2 failed (2)".to_string());

    let v_out = compact_long_failure_lines(&vitest, 500);
    assert!(v_out.chars().count() <= 500, "{v_out}");
    for needle in [
        "FAIL  src/a.test.ts > alpha > fails first",
        "AssertionError: expected 1 to be 2",
        "src/a.test.ts:12:5",
        "FAIL  src/b.test.ts > beta > fails second",
        "TypeError: bad input",
        "src/b.test.ts:24:9",
    ] {
        assert!(v_out.contains(needle), "missing {needle}:\n{v_out}");
    }

    let mut pytest = vec!["___ test_first ___".to_string()];
    for i in 1..=20 {
        pytest.push(format!("    step_a_{i}('{}')", "x".repeat(40)));
    }
    pytest.push("E   ValueError: first boom".to_string());
    pytest.push("src/first.py:11: ValueError".to_string());
    pytest.push("___ test_second ___".to_string());
    for i in 1..=20 {
        pytest.push(format!("    step_b_{i}('{}')", "y".repeat(40)));
    }
    pytest.push("E   KeyError: 'missing'".to_string());
    pytest.push("src/second.py:22: KeyError".to_string());
    pytest.push("2 failed in 0.10s".to_string());

    let p_out = compact_long_failure_lines(&pytest, 500);
    assert!(p_out.chars().count() <= 500, "{p_out}");
    for needle in [
        "___ test_first ___",
        "E   ValueError: first boom",
        "src/first.py:11: ValueError",
        "___ test_second ___",
        "E   KeyError: 'missing'",
        "src/second.py:22: KeyError",
    ] {
        assert!(p_out.contains(needle), "missing {needle}:\n{p_out}");
    }
}

#[test]
fn pack_diagnostic_headers_demotes_dependency_frames_and_falls_back_when_dep_only() {
    let mut jest = vec![
        "  ● user › validates schema".to_string(),
        "    TypeError: invalid field".to_string(),
    ];
    for i in 1..=15 {
        jest.push(format!("      {i} | const pad_{i} = {};", "x".repeat(40)));
    }
    jest.push("      at parse (node_modules/zod/lib/types.js:119:22)".to_string());
    jest.push("      at validateUser (src/user.ts:14:7)".to_string());
    jest.push("  ● dep › only third-party frame".to_string());
    jest.push("    Error: internal dep failure".to_string());
    for i in 1..=15 {
        jest.push(format!("      {i} | const dep_{i} = {};", "y".repeat(40)));
    }
    jest.push("      at parse (node_modules/zod/lib/index.js:42:9)".to_string());
    jest.push("Tests: 2 failed, 2 total".to_string());

    let j_out = compact_long_failure_lines(&jest, 600);
    assert!(j_out.chars().count() <= 600, "{j_out}");
    assert!(
        j_out.contains("src/user.ts:14:7")
            && !j_out.contains("node_modules/zod/lib/types.js:119:22"),
        "mixed block must prefer user frame over node_modules:\n{j_out}"
    );
    assert!(
        j_out.contains("node_modules/zod/lib/index.js:42:9"),
        "dep-only block must retain its dependency frame as fallback:\n{j_out}"
    );

    let mut pytest = vec!["___ test_user_validation ___".to_string()];
    for i in 1..=15 {
        pytest.push(format!("    step_a_{i}('{}')", "x".repeat(40)));
    }
    pytest.push("tests/test_user.py:18:".to_string());
    pytest.push("_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _".to_string());
    pytest.push("E       ValidationError: bad age".to_string());
    pytest.push(
        ".venv/lib/python3.12/site-packages/pydantic/main.py:214: ValidationError".to_string(),
    );
    pytest.push("___ test_dep_only ___".to_string());
    for i in 1..=15 {
        pytest.push(format!("    step_b_{i}('{}')", "y".repeat(40)));
    }
    pytest.push("E       RuntimeError: internal".to_string());
    pytest.push(".venv/lib/python3.12/site-packages/pydantic/core.py:88: RuntimeError".to_string());
    pytest.push("2 failed in 0.12s".to_string());

    let p_out = compact_long_failure_lines(&pytest, 600);
    assert!(p_out.chars().count() <= 600, "{p_out}");
    assert!(
        p_out.contains("tests/test_user.py:18:") && !p_out.contains("pydantic/main.py:214"),
        "mixed pytest block must prefer project frame over .venv:\n{p_out}"
    );
    assert!(
        p_out.contains("pydantic/core.py:88"),
        "dep-only pytest block must retain .venv fallback frame:\n{p_out}"
    );
}

#[test]
fn pack_diagnostic_headers_preserves_assertion_diffs_within_budget() {
    // 1. Rust panics preserve `assertion ...`, `left:`, and `right:` under compaction.
    let mut rust_lines = vec![
        "thread 'auth::status' panicked at src/auth.rs:10:5:".to_string(),
        "assertion `left == right` failed: status mismatch".to_string(),
        "  left: 200".to_string(),
        " right: 401".to_string(),
        "note: run with `RUST_BACKTRACE=1`".to_string(),
    ];
    for i in 1..=15 {
        rust_lines.push(format!("   {i}: crate::frame_{i} {}", "x".repeat(45)));
    }
    rust_lines.push("thread 'math::sum' panicked at src/math.rs:22:5:".to_string());
    rust_lines.push("assertion `left == right` failed".to_string());
    rust_lines.push("  left: 4".to_string());
    rust_lines.push(" right: 5".to_string());
    for i in 1..=15 {
        rust_lines.push(format!("   {i}: crate::other_{i} {}", "y".repeat(45)));
    }
    rust_lines.push("test result: FAILED. 0 passed; 2 failed; 0 ignored".to_string());

    let rust_out = compact_long_failure_lines(&rust_lines, 550);
    assert!(rust_out.chars().count() <= 550, "{rust_out}");
    for needle in [
        "thread 'auth::status' panicked at src/auth.rs:10:5:",
        "  left: 200",
        " right: 401",
        "thread 'math::sum' panicked at src/math.rs:22:5:",
        "  left: 4",
        " right: 5",
    ] {
        assert!(rust_out.contains(needle), "missing {needle}:\n{rust_out}");
    }

    // 2. Jest/Vitest preserve `Expected:`/`Received:` and `- `/`+ ` diff lines.
    let mut js_lines = vec![
        "  ● math › adds".to_string(),
        "    expect(received).toBe(expected) // Object.is equality".to_string(),
        "    Expected: 4".to_string(),
        "    Received: 5".to_string(),
    ];
    for i in 1..=15 {
        js_lines.push(format!("      {i} | const pad_a_{i} = {};", "x".repeat(40)));
    }
    js_lines.push("      at Object.<anonymous> (src/math.test.ts:8:17)".to_string());
    js_lines.push("  ● user › matches role".to_string());
    js_lines.push("    expect(received).toEqual(expected)".to_string());
    js_lines.push("    - Expected".to_string());
    js_lines.push("    + Received".to_string());
    js_lines.push("    -   \"role\": \"admin\"".to_string());
    js_lines.push("    +   \"role\": \"guest\"".to_string());
    for i in 1..=15 {
        js_lines.push(format!("      {i} | const pad_b_{i} = {};", "y".repeat(40)));
    }
    js_lines.push("      at Object.<anonymous> (src/user.test.ts:14:22)".to_string());
    js_lines.push("Tests: 2 failed, 2 total".to_string());

    let js_out = compact_long_failure_lines(&js_lines, 700);
    assert!(js_out.chars().count() <= 700, "{js_out}");
    for needle in [
        "Expected: 4",
        "Received: 5",
        "src/math.test.ts:8:17",
        "-   \"role\": \"admin\"",
        "+   \"role\": \"guest\"",
        "src/user.test.ts:14:22",
    ] {
        assert!(js_out.contains(needle), "missing {needle}:\n{js_out}");
    }

    // 3. Pytest preserves extra `E assert` / `E + where` diff lines.
    let mut py_lines = vec!["___ test_total ___".to_string()];
    for i in 1..=15 {
        py_lines.push(format!("    step_a_{i}('{}')", "x".repeat(40)));
    }
    py_lines.push("E       assert 4 == 10".to_string());
    py_lines.push("E        +  where 4 = compute(2)".to_string());
    py_lines.push("tests/test_calc.py:12: AssertionError".to_string());
    py_lines.push("___ test_msg ___".to_string());
    for i in 1..=15 {
        py_lines.push(format!("    step_b_{i}('{}')", "y".repeat(40)));
    }
    py_lines.push("E       AssertionError: wrong value".to_string());
    py_lines.push("E       assert 5 == 10".to_string());
    py_lines.push("tests/test_calc.py:24: AssertionError".to_string());
    py_lines.push("2 failed in 0.11s".to_string());

    let py_out = compact_long_failure_lines(&py_lines, 650);
    assert!(py_out.chars().count() <= 650, "{py_out}");
    for needle in [
        "E       assert 4 == 10",
        "E        +  where 4 = compute(2)",
        "E       AssertionError: wrong value",
        "E       assert 5 == 10",
    ] {
        assert!(py_out.contains(needle), "missing {needle}:\n{py_out}");
    }

    // 4. Tight budget strictly honors both char and byte ceilings.
    let tight = compact_failure_lines(&rust_lines, 320, 320);
    assert!(tight.len() <= 320, "bytes={}\n{tight}", tight.len());
    assert!(
        tight.chars().count() <= 320,
        "chars={}\n{tight}",
        tight.chars().count()
    );
}

#[test]
fn compacts_rust_173_non_assertion_panic_keeping_payload_line() {
    let mut lines = vec![
        "running 3 tests".to_string(),
        "---- parser::unwrap_none stdout ----".to_string(),
        "thread 'parser::unwrap_none' panicked at src/parser.rs:42:9:".to_string(),
        "called `Option::unwrap()` on a `None` value".to_string(),
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace".to_string(),
        "stack backtrace:".to_string(),
    ];
    for i in 0..25 {
        lines.push(format!(
            "  {i:>2}: std::panicking::frame_{i}_{}",
            "a".repeat(48)
        ));
    }
    lines.extend([
        "---- slice::oob stdout ----".to_string(),
        "thread 'slice::oob' panicked at src/slice.rs:19:5:".to_string(),
        "index out of bounds: the len is 2 but the index is 7".to_string(),
        "stack backtrace:".to_string(),
    ]);
    for i in 0..25 {
        lines.push(format!(
            "  {i:>2}: std::panicking::oob_{i}_{}",
            "b".repeat(48)
        ));
    }
    lines.extend([
        "---- fsm::custom_panic stdout ----".to_string(),
        "thread 'fsm::custom_panic' panicked at src/fsm.rs:88:13:".to_string(),
        "unexpected state transition: Closed -> Active".to_string(),
        "  detail: connection dropped before handshake".to_string(),
        "note: run with `RUST_BACKTRACE=1`".to_string(),
        "test result: FAILED. 0 passed; 3 failed; 0 ignored".to_string(),
    ]);

    let out = compact_long_failure_lines(&lines, 750);
    assert!(
        out.chars().count() <= 750,
        "chars={}\n{out}",
        out.chars().count()
    );
    for needle in [
        "thread 'parser::unwrap_none' panicked at src/parser.rs:42:9:",
        "called `Option::unwrap()` on a `None` value",
        "thread 'slice::oob' panicked at src/slice.rs:19:5:",
        "index out of bounds: the len is 2 but the index is 7",
        "thread 'fsm::custom_panic' panicked at src/fsm.rs:88:13:",
        "unexpected state transition: Closed -> Active",
        "detail: connection dropped before handshake",
        "test result: FAILED. 0 passed; 3 failed; 0 ignored",
    ] {
        assert!(out.contains(needle), "missing {needle}:\n{out}");
    }
}

#[test]
fn warning_locations_do_not_hijack_error_anchor_or_drop_real_errors() {
    // 1. Rust: 60 leading warnings + real error[E0308] + 30 trailing warnings over budget.
    let mut rust_log = String::new();
    for i in 0..60 {
        let _ = writeln!(rust_log, "warning: unused variable: `w_{i}`");
        let _ = writeln!(rust_log, " --> src/w_{i}.rs:12:5");
        let _ = writeln!(rust_log, "  |");
        let _ = writeln!(rust_log, "12 | let w_{i} = {i};");
        let _ = writeln!(rust_log, "  |     ^^^ help: prefix with `_`");
        let _ = writeln!(
            rust_log,
            "  = note: `#[warn(unused_variables)]` on by default"
        );
    }
    rust_log.push_str("error[E0308]: mismatched types\n");
    rust_log.push_str(" --> src/real.rs:42:9\n");
    rust_log.push_str("  |\n42 |     let x: usize = \"bad\";\n  |                    ^^^^^ expected `usize`, found `&str`\n");
    for i in 60..90 {
        let _ = writeln!(rust_log, "warning: unused variable: `w_{i}`");
        let _ = writeln!(rust_log, " --> src/w_{i}.rs:12:5");
        let _ = writeln!(rust_log, "  |");
        let _ = writeln!(rust_log, "12 | let w_{i} = {i};");
    }
    rust_log.push_str("error: could not compile `demo` due to 1 previous error\n");

    let rust_prep = prepare_compact_command_output(&rust_log, "", Some(101), false, None);
    let rust_rendered = render_prepared_to_bytes(&rust_prep, 900, 1_800);
    assert!(rust_rendered.chars().count() <= 900, "{rust_rendered}");
    assert!(
        rust_rendered.contains("error[E0308]"),
        "warning location hijacked error[E0308] anchor:\n{rust_rendered}"
    );
    assert!(
        rust_rendered.contains("src/real.rs:42:9"),
        "real error location src/real.rs:42:9 dropped:\n{rust_rendered}"
    );

    let rust_lines: Vec<String> = rust_log.lines().map(ToString::to_string).collect();
    let rust_compact = compact_long_failure_lines(&rust_lines, 700);
    assert!(rust_compact.contains("error[E0308]"), "{rust_compact}");
    assert!(rust_compact.contains("src/real.rs:42:9"), "{rust_compact}");

    // 2. C#/TS: 60 single-line warnings + real error CS0103 + 30 trailing warnings.
    let mut cs_log = String::new();
    for i in 0..60 {
        let _ = writeln!(cs_log, "src/W{i}.cs(10,5): warning CS0168: unused");
    }
    cs_log.push_str("src/Real.cs(22,3): error CS0103: does not exist\n");
    for i in 60..90 {
        let _ = writeln!(cs_log, "src/W{i}.cs(10,5): warning CS0168: unused");
    }

    let cs_prep = prepare_compact_command_output(&cs_log, "", Some(1), false, None);
    let cs_rendered = render_prepared_to_bytes(&cs_prep, 700, 1_400);
    assert!(cs_rendered.chars().count() <= 700, "{cs_rendered}");
    assert!(
        cs_rendered.contains("error CS0103"),
        "C# warnings hijacked error CS0103 anchor:\n{cs_rendered}"
    );
    assert!(
        cs_rendered.contains("src/Real.cs(22,3)"),
        "C# real error location dropped:\n{cs_rendered}"
    );
}

#[test]
fn nextest_passing_summary_ignores_captured_test_output_and_flags_zero_tests() {
    let mut nextest_log = String::new();
    for i in 0..22 {
        let _ = writeln!(nextest_log, "   Compiling dep_{i} v0.1.0");
    }
    nextest_log.push_str(concat!(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.25s\n",
        "────────────\n",
        " Nextest run ID 12345678-1234-1234-1234-1234567890ab with nextest profile: default\n",
        "    Starting 2 tests across 1 binary\n",
        "────────────\n",
        "     Summary [  38.471s] 1424 tests run: 1424 passed, 0 skipped\n",
        "        PASS [   0.010s] (1/2) foo::bin unit_alpha\n",
        "  stdout ───\n\n",
        "    running 1 test\n",
        "    test unit_alpha ... ok\n\n",
        "    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 435 filtered out; finished in 0.01s\n",
        "    Warning: test panicked; retrying in 1s.\n",
    ));
    let _ = writeln!(
        nextest_log,
        "    {{\"tools\":[{{\"name\":\"ok\",\"description\":\"{}\"}}]}}",
        "error warning test ".repeat(800)
    );
    let _ = writeln!(
        nextest_log,
        "{{\"tools\":[{{\"name\":\"top_level\",\"description\":\"{}\"}}]}}",
        "error warning test ".repeat(800)
    );

    let prepared = prepare_compact_command_output(&nextest_log, "", Some(0), false, None);
    assert_eq!(prepared.kind, PreparedKind::PassSummary);
    let rendered = render_prepared_to_bytes(&prepared, 4_000, 9_600);
    assert!(
        rendered.contains("Summary [  38.471s] 1424 tests run: 1424 passed, 0 skipped"),
        "missing nextest Summary:\n{rendered}"
    );
    assert!(
        !rendered.contains("targets:") && !rendered.contains("filtered out"),
        "indented unit test result leaked into cargo targets:\n{rendered}"
    );
    assert!(
        !rendered.contains("Warnings (") && !rendered.contains("Warning (1):"),
        "indented unit test warning leaked into passing banner:\n{rendered}"
    );
    assert!(
        !rendered.contains("\"tools\""),
        "long JSON payload leaked into summary:\n{rendered}"
    );

    let mut zero_log = String::new();
    for i in 0..22 {
        let _ = writeln!(zero_log, "   Compiling crate_{i} v0.1.0");
    }
    zero_log.push_str(concat!(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.45s\n",
        "────────────\n",
        " Nextest run ID 12345678-1234-1234-1234-1234567890ab with nextest profile: default\n",
        "    Starting 0 tests across 1 binary (42 tests skipped)\n",
        "────────────\n",
        "     Summary [   0.001s] 0 tests run: 0 passed, 0 skipped\n",
    ));
    let zero_prep = prepare_compact_command_output(&zero_log, "", Some(0), false, None);
    assert!(
        zero_prep
            .body_text
            .starts_with("Warning: test summaries report zero tests run.\n"),
        "nextest 0 tests run must emit zero-tests warning:\n{}",
        zero_prep.body_text
    );

    let mut singular_log = String::new();
    for i in 0..22 {
        let _ = writeln!(singular_log, "   Compiling crate_{i} v0.1.0");
    }
    singular_log.push_str(concat!(
        "────────────\n",
        "     Summary [   0.018s] 1 test run: 1 passed, 62 skipped\n",
        "        PASS [   0.017s] (1/1) agyrs-verify single_case\n",
        "  stdout ───\n\n",
        "    running 1 test\n",
        "    test single_case ... ok\n\n",
        "    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 62 filtered out; finished in 0.01s\n",
    ));
    let singular_prep = prepare_compact_command_output(&singular_log, "", Some(0), false, None);
    assert!(
        !singular_prep
            .body_text
            .contains("Warning: test summaries report zero tests run."),
        "1 test run must not emit zero-tests warning:\n{}",
        singular_prep.body_text
    );
    assert!(
        singular_prep
            .body_text
            .contains("Summary [   0.018s] 1 test run: 1 passed, 62 skipped"),
        "{}",
        singular_prep.body_text
    );

    let mut split_log = String::new();
    for i in 0..22 {
        let _ = writeln!(split_log, "   Compiling crate_{i} v0.1.0");
    }
    split_log.push_str(concat!(
        "────────────\n",
        "     Summary [   0.020s] 2 tests run: 2 passed, 0 skipped\n",
        "        PASS [   0.010s] (1/2) agyrs-verify starting_case\n",
        "  stdout ───\n\n",
        "    Starting mock server on 127.0.0.1:0\n",
        "    test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
    ));
    let stderr_summary = "      Tests  12 passed (12)\n";
    let split_prep =
        prepare_compact_command_output(&split_log, stderr_summary, Some(0), false, None);
    assert!(
        !split_prep
            .body_text
            .contains("Warning: test summaries report zero tests run.")
            && !split_prep.body_text.contains("targets:"),
        "captured Starting line must not break nextest block masking:\n{}",
        split_prep.body_text
    );
    assert!(
        split_prep.body_text.contains("Tests  12 passed (12)"),
        "stderr summary after stdout nextest block must not be masked:\n{}",
        split_prep.body_text
    );
}

#[test]
fn compacts_nextest_multi_failure_log_fairly_with_diffs_dedup_and_summary() {
    let mut log = String::new();
    for i in 0..12 {
        let _ = writeln!(
            log,
            "   Compiling dep_{i:02} v0.1.0 (padding padding padding)"
        );
    }
    for i in 0..8 {
        let _ = writeln!(log, "        PASS [   0.004s] my-crate health::ok_{i}");
    }
    let verbs = ["boot", "dial", "auth", "read", "parse", "write", "flush"];
    let append_noise = |buf: &mut String, tag: &str| {
        for i in 0..24 {
            let _ = writeln!(
                buf,
                "    [debug] {tag} {} step_{i:02} payload={}",
                verbs[i % verbs.len()],
                "x".repeat(42)
            );
        }
    };
    log.push_str("        FAIL [   0.042s] (1/5) my-crate auth::rejects_expired\n  stdout ───\n");
    append_noise(&mut log, "auth_a");
    log.push_str(concat!(
        "    thread 'auth::rejects_expired' panicked at src/fixture.rs:18:5:\n",
        "    missing DATABASE_URL env var\n",
        "    test auth::rejects_expired ... FAILED\n",
        "        FAIL [   0.015s] (2/5) my-crate auth::rejects_revoked\n",
        "  stdout ───\n",
    ));
    append_noise(&mut log, "auth_b");
    log.push_str(concat!(
        "    thread 'auth::rejects_revoked' panicked at src/fixture.rs:18:5:\n",
        "    missing DATABASE_URL env var\n",
        "        FAIL [   0.019s] (3/5) my-crate auth::rejects_tampered\n",
        "─── STDOUT:              my-crate auth::rejects_tampered ───\n",
        "thread 'auth::rejects_tampered' panicked at src/fixture.rs:18:5:\n",
        "missing DATABASE_URL env var\n",
        "        FAIL [   0.021s] (4/5) my-crate math::sum_exact\n",
        "  stdout ───\n",
    ));
    append_noise(&mut log, "math");
    log.push_str(concat!(
        "    thread 'math::sum_exact' panicked at src/math.rs:14:9:\n",
        "    assertion `left == right` failed: sum mismatch\n",
        "      left: 4\n",
        "     right: 5\n",
        "        FAIL [   0.017s] (5/5) my-crate cfg::missing_port\n",
        "  stderr ───\n",
    ));
    append_noise(&mut log, "cfg");
    log.push_str(concat!(
        "    Error: PORT env var not set\n",
        "────────────\n",
        "     Summary [   0.420s] 13 tests run: 8 passed, 5 failed, 0 skipped\n",
        "error: test run failed\n",
    ));

    let prepared = prepare_compact_command_output(&log, "", Some(100), false, None);
    assert_eq!(prepared.kind, PreparedKind::FailLines);
    let rendered = render_prepared_to_bytes(&prepared, 1_100, 2_200);
    assert!(rendered.chars().count() <= 1_100, "{rendered}");
    for needle in [
        "auth::rejects_expired",
        "(+2 more: auth::rejects_revoked, auth::rejects_tampered)",
        "missing DATABASE_URL env var",
        "math::sum_exact",
        "left: 4",
        "right: 5",
        "cfg::missing_port",
        "Error: PORT env var not set",
        "Summary [   0.420s] 13 tests run: 8 passed, 5 failed, 0 skipped",
    ] {
        assert!(rendered.contains(needle), "missing {needle}:\n{rendered}");
    }

    // Even under an ultra-tight budget, all 3 independent failing test names and Summary survive.
    let tight = render_prepared_to_bytes(&prepared, 620, 1_200);
    assert!(tight.chars().count() <= 620, "{tight}");
    for needle in [
        "auth::rejects_expired",
        "math::sum_exact",
        "cfg::missing_port",
        "Summary [   0.420s]",
    ] {
        assert!(
            tight.contains(needle),
            "tight budget lost {needle}:\n{tight}"
        );
    }
}

#[test]
fn compacts_go_test_subtests_and_testify_diffs_under_tight_budget() {
    let mut log = String::new();
    for i in 0..8 {
        let _ = writeln!(log, "ok  \tgithub.com/org/app/pkg/p{i}\t0.012s");
    }
    let verbs = ["boot", "dial", "auth", "read", "parse", "write", "flush"];
    log.push_str("=== RUN   TestAuth\n=== RUN   TestAuth/expired\n--- FAIL: TestAuth (0.01s)\n    --- FAIL: TestAuth/expired (0.00s)\n");
    for i in 0..18 {
        let _ = writeln!(
            log,
            "        {} trace #{i:02} {}",
            verbs[i % verbs.len()],
            "a".repeat(45)
        );
    }
    log.push_str("        auth_test.go:42: got status 200, want 401\n");
    log.push_str("--- FAIL: TestCalc (0.00s)\n");
    for i in 0..18 {
        let _ = writeln!(
            log,
            "    {} calc #{i:02} {}",
            verbs[i % verbs.len()],
            "b".repeat(45)
        );
    }
    log.push_str(concat!(
        "    calc_test.go:18:\n",
        "        \tError Trace:\t/repo/pkg/calc/calc_test.go:18\n",
        "        \tError:      \tNot equal:\n",
        "        \t            \texpected: 4\n",
        "        \t            \tactual  : 5\n",
        "        \tTest:       \tTestCalc\n",
        "        \tMessages:   \tsum mismatch\n",
        "--- FAIL: TestCrash (0.00s)\n",
        "panic: runtime error: nil pointer dereference [recovered]\n",
        "goroutine 19 [running]:\n",
        "testing.tRunner.func1.2({0x1, 0x2})\n",
        "\t/usr/local/go/src/testing/testing.go:1631 +0x24a\n",
        "github.com/org/app/pkg/auth.Verify()\n",
        "\t/repo/pkg/auth/verify.go:28 +0x1c\n",
        "FAIL\n",
        "FAIL\tgithub.com/org/app/pkg/calc\t0.015s\n",
    ));

    let prepared = prepare_compact_command_output(&log, "", Some(1), false, None);
    let rendered = render_prepared_to_bytes(&prepared, 950, 1_900);
    assert!(rendered.chars().count() <= 950, "{rendered}");
    for needle in [
        "--- FAIL: TestAuth/expired (0.00s)",
        "auth_test.go:42: got status 200, want 401",
        "--- FAIL: TestCalc (0.00s)",
        "Error Trace:",
        "expected: 4",
        "actual  : 5",
        "--- FAIL: TestCrash (0.00s)",
        "/repo/pkg/auth/verify.go:28",
        "FAIL\tgithub.com/org/app/pkg/calc\t0.015s",
    ] {
        assert!(rendered.contains(needle), "missing {needle}:\n{rendered}");
    }
    assert!(
        !rendered.contains("/usr/local/go/src/testing/testing.go:1631"),
        "go stdlib frame should be demoted below workspace frame:\n{rendered}"
    );
}

#[test]
fn compacts_node_test_spec_and_tap_failures_preserving_diffs_and_workspace_frames() {
    let mut log = String::new();
    for i in 0..10 {
        let _ = writeln!(log, "✔ passing case {i} (1.1ms)");
    }
    let verbs = ["boot", "dial", "auth", "read", "parse", "write", "flush"];
    log.push_str(concat!(
        "✖ rejects expired token (3.18ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
    ));
    for i in 0..16 {
        let _ = writeln!(
            log,
            "    {} console #{i:02} {}",
            verbs[i % verbs.len()],
            "n".repeat(44)
        );
    }
    log.push_str(concat!(
        "      at Test.run (node:internal/test_runner/test:811:25)\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/auth.test.mjs:18:10) {\n",
        "    actual: 200,\n",
        "    expected: 401,\n",
        "    operator: 'strictEqual'\n",
        "  }\n",
        "✖ parses malformed header (1.92ms)\n",
        "  TypeError: Cannot read properties of undefined (reading 'split')\n",
    ));
    for i in 0..16 {
        let _ = writeln!(
            log,
            "    {} parser #{i:02} {}",
            verbs[i % verbs.len()],
            "m".repeat(44)
        );
    }
    log.push_str(concat!(
        "      at parse (file:///D:/repo/src/header.mjs:27:12)\n",
        "ℹ tests 12\n",
        "ℹ pass 10\n",
        "ℹ fail 2\n",
    ));

    let prepared = prepare_compact_command_output(&log, "", Some(1), false, None);
    let rendered = render_prepared_to_bytes(&prepared, 850, 1_700);
    assert!(rendered.chars().count() <= 850, "{rendered}");
    for needle in [
        "✖ rejects expired token (3.18ms)",
        "AssertionError [ERR_ASSERTION]",
        "file:///D:/repo/test/auth.test.mjs:18:10",
        "actual: 200,",
        "expected: 401,",
        "operator: 'strictEqual'",
        "✖ parses malformed header (1.92ms)",
        "TypeError: Cannot read properties of undefined",
        "file:///D:/repo/src/header.mjs:27:12",
        "ℹ fail 2",
    ] {
        assert!(rendered.contains(needle), "missing {needle}:\n{rendered}");
    }
    assert!(
        !rendered.contains("node:internal/test_runner/test:811:25"),
        "node internal frame should be demoted below workspace frame:\n{rendered}"
    );
}

#[test]
fn compacts_cascading_e0308_and_ts2345_preserving_distinct_root_causes() {
    let mut rust_log = String::new();
    for i in 1..=10 {
        let _ = writeln!(
            rust_log,
            "error[E0308]: mismatched types\n  --> src/call_{i}.rs:10:12\n   |\n10 |     accept(v_{i});\n   |            ^^^^ expected `String`, found `i32`\n"
        );
    }
    rust_log.push_str(concat!(
        "error[E0308]: mismatched types\n",
        "  --> src/flag.rs:22:20\n",
        "   |\n",
        "22 |     let ok: bool = count;\n",
        "   |                    ^^^^^ expected `bool`, found `usize`\n",
        "error[E0599]: no method named `verify_sig` found for struct `Token` in the current scope\n",
        "  --> src/auth.rs:44:11\n",
        "   |\n",
        "44 |     token.verify_sig();\n",
        "   |           ^^^^^^^^^^ method not found in `Token`\n",
        "error: could not compile `demo` due to 12 previous errors\n",
    ));

    let rust_prep = prepare_compact_command_output(&rust_log, "", Some(101), false, None);
    let rust_out = render_prepared_to_bytes(&rust_prep, 900, 1_800);
    assert!(rust_out.chars().count() <= 900, "{rust_out}");
    for needle in [
        "(+9 cascaded/similar errors omitted)",
        "src/call_1.rs:10:12",
        "expected `String`, found `i32`",
        "src/flag.rs:22:20",
        "expected `bool`, found `usize`",
        "error[E0599]",
        "src/auth.rs:44:11",
    ] {
        assert!(rust_out.contains(needle), "missing {needle}:\n{rust_out}");
    }

    let mut ts_log = String::new();
    for i in 1..=10 {
        let _ = writeln!(
            ts_log,
            "src/m{i}.ts(12,5): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'."
        );
    }
    ts_log.push_str(
        "src/user.ts(40,9): error TS2345: Argument of type 'boolean' is not assignable to parameter of type 'UserId'.\n",
    );
    let ts_prep = prepare_compact_command_output(&ts_log, "", Some(2), false, None);
    let ts_out = render_prepared_to_bytes(&ts_prep, 700, 1_400);
    assert!(ts_out.chars().count() <= 700, "{ts_out}");
    assert!(
        ts_out.contains("(+9 cascaded/similar errors omitted)"),
        "{ts_out}"
    );
    assert!(ts_out.contains("src/m1.ts(12,5)"), "{ts_out}");
    assert!(!ts_out.contains("src/m10.ts(12,5)"), "{ts_out}");
    assert!(
        ts_out.contains("src/user.ts(40,9)") && ts_out.contains("UserId"),
        "{ts_out}"
    );
}

#[test]
fn long_build_previews_preserve_skips_and_empty_targets() {
    let progress = "test parser::case ... ok\n".repeat(120);
    let cargo = format!(
        "{progress}test result: ok. 120 passed; 0 failed; 0 ignored\ntest result: ok. 0 passed; 0 failed; 4 ignored\n"
    );
    let go = format!(
        "--- SKIP: TestPreview (0.01s)\n{}ok  \tmod/app\t0.001s\n",
        "--- PASS: TestRun (0.01s)\n".repeat(120)
    );
    let pytest = format!(
        "{}==== 23 skipped in 0.03s ====\n",
        "warnings summary\n".repeat(140)
    );
    for (log, expected) in [
        (cargo, "4 ignored, zero tests in 1/2 targets"),
        (go, "Go tests/subtests skipped in captured output: 1"),
        (pytest, "23 skipped in 0.03s"),
    ] {
        let result = prepare_compact_command_output(&log, "", Some(0), false, None);
        let preview = render_prepared_to_bytes(&result, 600, 600);
        assert!(preview.contains(expected), "{preview}");
    }
}

#[test]
fn failed_workspace_keeps_earlier_zero_ignored_and_filtered_results() {
    let mut log = String::from(concat!(
        "running 0 tests\n\n",
        "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.0s\n\n\n",
        "running 1001 tests\n"
    ));
    for i in 0..1000 {
        let _ = writeln!(log, "test ordinary_{i} ... ok");
    }
    log.push_str(concat!(
        "test unexpected ... FAILED\n\nfailures:\n\n---- unexpected stdout ----\n\n",
        "thread 'unexpected' panicked at src/lib.rs:42:19:\nassertion failed: missing_key\n\n",
        "failures:\n    unexpected\n\n",
        "test result: FAILED. 1000 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
    ));
    for (prefix, expected) in [
        ("", "running 0 tests"),
        (
            "test result: ok. 8 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n",
            "2 ignored",
        ),
        (
            "test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out\n",
            "7 filtered out",
        ),
    ] {
        let result =
            prepare_compact_command_output(&format!("{prefix}{log}"), "", Some(101), false, None);
        let preview = render_prepared_to_bytes(&result, 600, 600);
        for required in [
            expected,
            "12 filtered out",
            "src/lib.rs:42:19",
            "missing_key",
            "1 failed",
        ] {
            assert!(preview.contains(required), "missing {required}:\n{preview}");
        }
        assert!(!preview.contains("report zero tests run"), "{preview}");
    }
}

#[test]
fn tight_cargo_excerpt_counts_only_retained_targets_and_keeps_the_actual_panic() {
    for n in [8, 18, 64] {
        let mut log = String::from(concat!(
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.00s\n\n",
            "running 5 tests\ntest result: ok. 3 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n"
        ));
        if n == 64 {
            // This all-green target is folded away before the excerpt is made.
            log.push_str("running 80 tests\n");
            for i in 0..80 {
                let _ = writeln!(log, "test successful_{i} ... ok");
            }
            log.push_str("test result: ok. 80 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        }
        for i in 1..=n {
            let _ = writeln!(
                log,
                "running {i} tests\ntest result: ok. {i} passed; 0 failed; {i} ignored; 0 measured; {} filtered out; finished in 0.01s\n",
                i + 4
            );
        }
        log.push_str("running 91 tests\ntest probe_case_broken_parser ... FAILED\n");
        for i in 0..90 {
            let _ = writeln!(log, "test case_{i} ... ok");
        }
        log.push_str(concat!(
            "\nfailures:\n\n---- probe_case_broken_parser stdout ----\n\n",
            "thread 'probe_case_broken_parser' (25776) panicked at late.rs:239:39:\n",
            "assertion `left == right` failed\n  left: 13\n right: 42\n",
            "\nfailures:\n    probe_case_broken_parser\n\n",
            "test result: FAILED. 90 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n\n",
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
        ));
        let result = prepare_compact_command_output(
            &log,
            "error: 1 target failed:\nmbx[savings]: wrapper status\n",
            Some(101),
            false,
            None,
        );
        let sum = n * (n + 1) / 2;
        for budget in [320, 400] {
            let view = render_prepared_to_bytes(&result, budget, budget);
            assert!(view.len() <= budget);
            let scope = format!("Cargo excerpt ({} targets, 2 with 0 tests)", n + 4);
            let counts = format!(
                "1 failed, {} ignored, {} filtered out",
                sum + 2,
                sum + 4 * n + 12
            );
            for evidence in [
                &scope[..],
                &counts,
                "late.rs:239:39",
                "left: 13",
                "right: 42",
            ] {
                assert!(
                    view.contains(evidence),
                    "missing {evidence} at {budget} B:\n{view}"
                );
            }
            assert!(!view.contains(" passed"), "{view}");
        }
    }
}

#[test]
fn failed_go_run_keeps_earlier_empty_packages_and_skips() {
    let mut log = String::from(concat!(
        "?   \texample/empty\t[no test files]\n",
        "ok  \texample/filtered\t0.15s [no tests to run]\n",
        "--- SKIP: TestNothing (0.002s)\n"
    ));
    for n in 0..145 {
        let _ = writeln!(log, "ok  \texample/p{n}\t0.12s");
    }
    log.push_str(concat!(
        "--- FAIL: TestBroken (0.00s)\n    fail_test.go:32: expected 42, got 7\n",
        "FAIL\nFAIL\texample/error\t0.125s\nFAIL\n"
    ));
    let result = prepare_compact_command_output(&log, "", Some(1), false, None);
    let preview = render_prepared_to_bytes(&result, 360, 360);
    for required in [
        "[no test files]",
        "[no tests to run]",
        "SKIP: TestNothing",
        "TestBroken",
        "expected 42, got 7",
    ] {
        assert!(preview.contains(required), "missing {required}:\n{preview}");
    }
}

#[test]
fn long_go_previews_distinguish_empty_packages_from_an_empty_run() {
    let progress = (0..145)
        .map(|n| format!("ok  \texample/p{n}\t0.1s\n"))
        .collect::<String>();
    for (empty, count) in [
        ("?   \texample/no_test\t[no test files]\n", 1),
        (
            "testing: warning: no tests to run\nok  \texample/empty\t0.15s [no tests to run]\n",
            1,
        ),
        (
            "?   \texample/no_test\t[no test files]\nok  \texample/empty\t0.15s [no tests to run]\n",
            2,
        ),
    ] {
        let log = format!("{empty}{progress}");
        let result = prepare_compact_command_output(&log, "", Some(0), false, None);
        let preview = render_prepared_to_bytes(&result, 240, 240);
        assert!(
            preview.contains(&format!(
                "Go packages with zero tests in captured output: {count}"
            )),
            "{preview}"
        );
        assert!(!preview.contains("report zero tests run"), "{preview}");
        assert_eq!(result.tests.ran, Some(true));
        assert_eq!(result.tests.count, None);
    }
}

#[test]
fn go_test_passing_summary_and_zero_tests_warning_behave_accurately() {
    const NOTICE: &str = "Warning: test summaries report zero tests run.";
    let pass_log = (0..25)
        .map(|i| format!("ok  \tgithub.com/org/app/pkg/p{i}\t0.012s"))
        .collect::<Vec<_>>()
        .join("\n");
    let pass_prep = prepare_compact_command_output(&pass_log, "", Some(0), false, None);
    assert_eq!(pass_prep.kind, PreparedKind::PassSummary);
    assert!(
        !pass_prep.body_text.contains(NOTICE),
        "passing go test packages must not emit zero-tests warning:\n{}",
        pass_prep.body_text
    );

    let zero_log = "testing: warning: no tests to run\nPASS\nok  \tgithub.com/org/app/pkg/a\t0.002s [no tests to run]\n";
    let zero_prep = prepare_compact_command_output(zero_log, "", Some(0), false, None);
    assert!(
        zero_prep.body_text.starts_with(NOTICE),
        "go test [no tests to run] must emit zero-tests warning:\n{}",
        zero_prep.body_text
    );

    let mixed_log = "?   \tgithub.com/org/app/cmd/types\t[no test files]\nok  \tgithub.com/org/app/pkg/a\t0.012s\n";
    let mixed_prep = prepare_compact_command_output(mixed_log, "", Some(0), false, None);
    assert!(
        !mixed_prep.body_text.contains(NOTICE),
        "mixed go test with real passing package must not emit zero-tests warning:\n{}",
        mixed_prep.body_text
    );
}

#[test]
fn compacts_real_nextest_run_with_trailing_recap_list_under_750_chars() {
    let verbs = ["boot", "dial", "auth", "read", "parse", "write", "flush"];
    let mut log = String::from(concat!(
        "   Compiling verify_probe v0.1.0 (D:\\tmp\\verify_probe)\n",
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s\n",
        "────────────\n",
        " Nextest run ID 11111111-2222-3333-4444-555555555555 with nextest profile: default\n",
        "    Starting 5 tests across 1 binary\n",
        "        PASS [   0.005s] (2/5) verify_probe tests::pass_ok\n",
    ));
    let append_case = |buf: &mut String, hdr: &str, name: &str, stderr_body: &str| {
        let _ = writeln!(buf, "{hdr}");
        buf.push_str("  stdout ───\n\n    running 1 test\n");
        for i in 0..25 {
            let _ = writeln!(
                buf,
                "    [probe] {name} {} step_{i:02} {}",
                verbs[i % verbs.len()],
                "z".repeat(36)
            );
        }
        let _ = writeln!(buf, "    test {name} ... FAILED\n");
        let _ = writeln!(buf, "    failures:\n\n    failures:\n        {name}\n");
        buf.push_str(
            "    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s\n\n",
        );
        buf.push_str("  stderr ───\n\n");
        buf.push_str(stderr_body);
        buf.push_str(
            "    note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n",
        );
    };
    append_case(
        &mut log,
        "        FAIL [   0.007s] (1/5) verify_probe tests::fail_shared_b",
        "tests::fail_shared_b",
        "    thread 'tests::fail_shared_b' panicked at src/lib.rs:14:9:\n    missing DATABASE_URL\n",
    );
    append_case(
        &mut log,
        "        FAIL [   0.010s] (3/5) verify_probe tests::fail_diff_status",
        "tests::fail_diff_status",
        "    thread 'tests::fail_diff_status' panicked at src/lib.rs:28:9:\n    assertion `left == right` failed\n      left: \"ok\"\n     right: \"timeout\"\n",
    );
    append_case(
        &mut log,
        "        FAIL [   0.011s] (4/5) verify_probe tests::fail_diff_price",
        "tests::fail_diff_price",
        "    thread 'tests::fail_diff_price' panicked at src/lib.rs:34:9:\n    assertion `left == right` failed\n      left: 100\n     right: 250\n",
    );
    append_case(
        &mut log,
        "        FAIL [   0.012s] (5/5) verify_probe tests::fail_shared_a",
        "tests::fail_shared_a",
        "    thread 'tests::fail_shared_a' panicked at src/lib.rs:14:9:\n    missing DATABASE_URL\n",
    );
    log.push_str(concat!(
        "────────────\n",
        "     Summary [   0.013s] 5 tests run: 1 passed, 4 failed, 0 skipped\n",
        "        FAIL [   0.007s] (1/5) verify_probe tests::fail_shared_b\n",
        "        FAIL [   0.010s] (3/5) verify_probe tests::fail_diff_status\n",
        "        FAIL [   0.011s] (4/5) verify_probe tests::fail_diff_price\n",
        "        FAIL [   0.012s] (5/5) verify_probe tests::fail_shared_a\n",
        "error: test run failed\n",
    ));

    let prepared = prepare_compact_command_output(&log, "", Some(100), false, None);
    assert_eq!(prepared.kind, PreparedKind::FailLines);
    let rendered = render_prepared_to_bytes(&prepared, 750, 3_000);
    assert!(
        rendered.chars().count() <= 750,
        "chars={}\n{rendered}",
        rendered.chars().count()
    );
    for needle in [
        "tests::fail_shared_b",
        "(+1 more: tests::fail_shared_a)",
        "missing DATABASE_URL",
        "tests::fail_diff_status",
        "left: \"ok\"",
        "right: \"timeout\"",
        "tests::fail_diff_price",
        "left: 100",
        "right: 250",
        "Summary [   0.013s] 5 tests run: 1 passed, 4 failed, 0 skipped",
    ] {
        assert!(rendered.contains(needle), "missing {needle}:\n{rendered}");
    }
    assert_eq!(
        rendered.matches("FAIL [").count(),
        3,
        "trailing recap list must not inflate failure headers:\n{rendered}"
    );
}

#[test]
fn pack_diagnostic_headers_trims_many_blocks_head_tail_under_tight_budget() {
    let mut lines = Vec::new();
    for i in 1..=20 {
        lines.push(format!(
            "error[E0425]: cannot find value `missing_ident_{i:02}` in this scope"
        ));
        lines.push(format!("  --> src/mod_{i:02}.rs:{}:9", i * 10));
        lines.push("   |".to_string());
        lines.push(format!("{:>3} |     let v = missing_ident_{i:02};", i * 10));
        lines.push("   |             ^^^^^^^^^^^^^^^^ not found in this scope".to_string());
    }
    lines.push("error: could not compile `demo` due to 20 previous errors".to_string());

    let out = compact_failure_lines(&lines, 900, 900);
    assert!(out.len() <= 900, "bytes={}\n{out}", out.len());
    assert!(
        out.chars().count() <= 900,
        "chars={}\n{out}",
        out.chars().count()
    );
    assert!(
        !out.contains("... [truncated:"),
        "must not fall back to 2-zone truncation:\n{out}"
    );
    assert!(
        out.contains("more diagnostics omitted"),
        "missing tight-budget omission marker:\n{out}"
    );
    for needle in [
        "missing_ident_01",
        "missing_ident_02",
        "missing_ident_03",
        "missing_ident_18",
        "missing_ident_19",
        "missing_ident_20",
        "error: could not compile `demo` due to 20 previous errors",
    ] {
        assert!(out.contains(needle), "missing {needle}:\n{out}");
    }

    // Extreme tiny budget where not even 2 headers fit still strictly obeys budget.
    let tiny = compact_failure_lines(&lines, 120, 120);
    assert!(tiny.len() <= 120, "bytes={}\n{tiny}", tiny.len());
    assert!(
        tiny.chars().count() <= 120,
        "chars={}\n{tiny}",
        tiny.chars().count()
    );
}

#[test]
fn pack_diagnostic_headers_handles_many_single_line_tsc_errors_under_tight_budget() {
    let mut ts_log = String::new();
    for i in 1..=20 {
        let _ = writeln!(
            ts_log,
            "src/module_{i:02}.ts({i},5): error TS2322: Type 'string' is not assignable to type 'Target{i:02}'."
        );
    }
    let prepared = prepare_compact_command_output("", &ts_log, Some(2), false, None);
    assert_eq!(prepared.kind, PreparedKind::FailLines);

    let rendered = render_prepared_to_bytes(&prepared, 900, 900);
    assert!(
        rendered.len() <= 900,
        "bytes={}\n{rendered}",
        rendered.len()
    );
    assert!(
        rendered.chars().count() <= 900,
        "chars={}\n{rendered}",
        rendered.chars().count()
    );
    assert!(
        !rendered.contains("... [truncated:"),
        "single-line tsc errors should use header packing instead of 2-zone truncation:\n{rendered}"
    );
    assert!(
        rendered.contains("more diagnostics omitted"),
        "missing diagnostic omission marker:\n{rendered}"
    );
    for needle in [
        "src/module_01.ts(1,5)",
        "src/module_02.ts(2,5)",
        "src/module_03.ts(3,5)",
        "src/module_04.ts(4,5)",
        "src/module_18.ts(18,5)",
        "src/module_19.ts(19,5)",
        "src/module_20.ts(20,5)",
    ] {
        assert!(rendered.contains(needle), "missing {needle}:\n{rendered}");
    }
    assert_eq!(
        rendered.matches("src/module_20.ts(20,5)").count(),
        1,
        "final single-line error must not be duplicated:\n{rendered}"
    );
}

#[test]
fn nextest_passing_summary_skips_labeled_stdout_and_stderr_warnings() {
    let mut log = String::new();
    for i in 0..22 {
        let _ = writeln!(log, "   Compiling dep_{i} v0.1.0");
    }
    log.push_str(concat!(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.85s\n",
        "────────────\n",
        " Nextest run ID 12345678-1234-1234-1234-1234567890ab with nextest profile: default\n",
        "    Starting 3 tests across 1 binary\n",
        "        PASS [   0.010s] (1/3) pkg::test_ok\n",
        "─── STDOUT: pkg::test_ok ───\n",
        "warning: mock log\n",
        "    warning: indented mock stdout\n",
        "test result: ok. 1 passed; 0 failed; 0 ignored\n",
        "─── STDERR: pkg::test_ok ───\n",
        "warning: mock stderr log\n",
        "        PASS [   0.008s] (2/3) pkg::test_ascii\n",
        "--- STDOUT: pkg::test_ascii ---\n",
        "warning: ascii labeled mock log\n",
        "        PASS [   0.006s] (3/3) pkg::test_combined\n",
        "─── COMBINED OUTPUT: pkg::test_combined ───\n",
        "warning: combined mock log\n",
        "────────────\n",
        "     Summary [   0.042s] 3 tests run: 3 passed, 0 skipped\n",
    ));

    let prepared = prepare_compact_command_output(&log, "", Some(0), false, None);
    assert_eq!(prepared.kind, PreparedKind::PassSummary);
    let rendered = render_prepared_to_bytes(&prepared, 4_000, 9_600);
    assert!(
        rendered.contains("Summary [   0.042s] 3 tests run: 3 passed, 0 skipped"),
        "missing nextest summary:\n{rendered}"
    );
    assert!(
        !rendered.contains("mock log") && !rendered.contains("mock stderr"),
        "captured labeled nextest output leaked into passing summary:\n{rendered}"
    );
    assert!(
        !rendered.contains("Warning (1):") && !rendered.contains("Warnings ("),
        "captured warning under labeled nextest header polluted warning banner:\n{rendered}"
    );
    assert!(
        !rendered.contains("targets:"),
        "captured test result under labeled nextest header leaked into cargo targets:\n{rendered}"
    );
}

#[test]
fn go_test_multi_package_fail_lines_survive_stage2_tight_budget() {
    let mut log = String::new();
    let verbs = ["boot", "dial", "auth", "read", "parse", "write", "flush"];
    for (pkg, test_name, line_no, code) in [
        ("alpha", "TestAlpha", 18, 500),
        ("beta", "TestBeta", 29, 403),
        ("gamma", "TestGamma", 44, 404),
    ] {
        let _ = writeln!(log, "=== RUN   {test_name}");
        let _ = writeln!(log, "--- FAIL: {test_name} (0.01s)");
        for i in 0..16 {
            let _ = writeln!(
                log,
                "    {} {pkg} trace #{i:02} {}",
                verbs[i % verbs.len()],
                "p".repeat(42)
            );
        }
        let _ = writeln!(
            log,
            "    {pkg}_test.go:{line_no}: unexpected {pkg} status {code} want 200"
        );
        let _ = writeln!(
            log,
            "    Error Trace: /repo/pkg/{pkg}/{pkg}_test.go:{line_no}"
        );
        let _ = writeln!(log, "FAIL");
        let _ = writeln!(log, "FAIL\tgithub.com/org/repo/pkg/{pkg}\t0.012s");
    }

    let prepared = prepare_compact_command_output(&log, "", Some(1), false, None);
    assert_eq!(prepared.kind, PreparedKind::FailLines);
    // Tight budget forces Stage 2 (`(2, true)`) packing while keeping all package FAIL lines.
    let rendered = render_prepared_to_bytes(&prepared, 470, 470);
    assert!(
        rendered.len() <= 470,
        "bytes={}\n{rendered}",
        rendered.len()
    );
    assert!(
        rendered.chars().count() <= 470,
        "chars={}\n{rendered}",
        rendered.chars().count()
    );
    assert!(
        !rendered.contains("Error Trace:") && !rendered.contains("more diagnostics omitted"),
        "expected Stage 2 packing rather than Stage 1 or Stage 5:\n{rendered}"
    );
    for needle in [
        "--- FAIL: TestAlpha (0.01s)",
        "alpha_test.go:18",
        "--- FAIL: TestBeta (0.01s)",
        "beta_test.go:29",
        "--- FAIL: TestGamma (0.01s)",
        "gamma_test.go:44",
        "FAIL\tgithub.com/org/repo/pkg/alpha\t0.012s",
        "FAIL\tgithub.com/org/repo/pkg/beta\t0.012s",
        "FAIL\tgithub.com/org/repo/pkg/gamma\t0.012s",
    ] {
        assert!(
            rendered.contains(needle),
            "Stage 2 tight budget dropped {needle}:\n{rendered}"
        );
    }
}

#[test]
fn passing_compactor_handles_spec_helper_checkmarks_stdout_injection_and_go_multilist() {
    const NOTICE: &str = "Warning: test summaries report zero tests run.";

    let skipped_spec = concat!(
        "✔ helper ready\n",
        "▶ suite\n",
        "  ﹣ broken (0.2ms) # SKIP\n",
        "✔ suite (1ms)\n",
        "ℹ tests 1\n",
        "ℹ suites 1\n",
        "ℹ pass 0\n",
        "ℹ fail 0\n",
        "ℹ cancelled 0\n",
        "ℹ skipped 1\n",
        "ℹ todo 0\n",
    );
    let skipped_prep = prepare_compact_command_output(skipped_spec, "", Some(0), false, None);
    assert!(
        skipped_prep.body_text.starts_with(NOTICE),
        "{}",
        skipped_prep.body_text
    );
    assert_eq!(skipped_prep.tests.ran, Some(false));
    assert_eq!(skipped_prep.tests.count, Some(0));

    let injected_spec = concat!(
        "# tests 99\n",
        "# pass 99\n",
        "ok 1 - prev # SKIP\n",
        "✔ real_case (0.4ms)\n",
        "ℹ tests 1\n",
        "ℹ suites 0\n",
        "ℹ pass 1\n",
        "ℹ fail 0\n",
        "ℹ skipped 0\n",
        "ℹ todo 0\n",
    );
    let injected_prep = prepare_compact_command_output(injected_spec, "", Some(0), false, None);
    assert_eq!(injected_prep.tests.ran, Some(true));
    assert_eq!(injected_prep.tests.count, Some(1));
    assert_eq!(injected_prep.tests.node.skipped, 0);

    for go_list in [
        "ok  \texample.org/pkg1\t0.002s\nTestFoo\nok  \texample.org/pkg2\t0.003s\n",
        "TestFoo\nok  \texample.org/pkg1\t0.002s\nok  \texample.org/pkg2\t0.003s\n",
    ] {
        let go_prep = prepare_compact_command_output(go_list, "", Some(0), false, None);
        assert_eq!(go_prep.tests.ran, None, "{go_list}");
        assert_eq!(go_prep.tests.count, None, "{go_list}");
        assert!(go_prep.tests.ambiguous, "{go_list}");
    }
    let all_listed =
        "TestA\nok  \texample.org/pkg1\t0.002s\nTestB\nok  \texample.org/pkg2\t0.003s\n";
    let all_listed_prep = prepare_compact_command_output(all_listed, "", Some(0), false, None);
    assert!(
        all_listed_prep.body_text.starts_with(NOTICE),
        "{}",
        all_listed_prep.body_text
    );
    assert_eq!(all_listed_prep.tests.ran, Some(false));
    assert_eq!(all_listed_prep.tests.count, Some(0));
}
