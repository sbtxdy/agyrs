use super::*;

fn fold_lines_via_stream_folder(lines: &[String]) -> Vec<String> {
    let mut folder = StreamGreenFolder::new();
    for line in lines {
        folder.push_line(line);
    }
    folder.finish()
}

fn reference_fail_lines(stdout: &str, stderr: &str) -> Vec<String> {
    let out = normalize_terminal_output(stdout);
    let err = normalize_terminal_output(stderr);
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, _) => err,
        (_, true) => out,
        (false, false) => format!("{out}\n{err}"),
    };
    if combined.is_empty() {
        return Vec::new();
    }
    let split_lines: Vec<String> = combined.split('\n').map(ToString::to_string).collect();
    let filtered: Vec<String> = split_lines
        .iter()
        .filter(|l| !is_failure_noise_line(l))
        .cloned()
        .collect();
    fold_lines_via_stream_folder(if filtered.is_empty() {
        &split_lines
    } else {
        &filtered
    })
}

#[test]
fn normalize_terminal_output_handles_erase_and_cr_frames() {
    let raw = "\x1b[32mStep 1\x1b[0m\r\nprogress 10%\rprogress 100%\nold\x1b[2K\x1b[31mfinal\x1b[0m\n\x1b[2K\nkept";
    assert_eq!(
        normalize_terminal_output(raw),
        "Step 1\nprogress 100%\nfinal\nkept"
    );
}

#[test]
fn rustc_arrows_preserve_spaces_in_ascii_and_unicode_paths() {
    for path in [r"C:\My Repo\source file.inc", r"C:\我的 项目\源 文件.inc"] {
        assert!(is_error_path_line(&format!("  --> {path}:2:4")));
    }
}

#[test]
fn streaming_failure_normalizer_matches_reference_across_edge_cases() {
    let cases: [(&str, &str); 7] = [
        ("", ""),
        ("   \n\t\n", "\r\n"),
        (
            "\n\n   Compiling a v0.1.0\n   Compiling b v0.1.0\n\n   Compiling c v0.1.0\n   Compiling d v0.1.0\n   \nerror: boom\n",
            "tail 1  \n  \n",
        ),
        (
            "[ERROR] To see the full stack trace of the errors\n{\"level\":\"info\",\"msg\":\"boot\"}\n",
            "",
        ),
        (
            &(0..25)
                .map(|i| format!("\x1b[1;32m   Compiling\x1b[0m crate-{i:04} v0.1.0 (padding padding padding)\r\n"))
                .collect::<String>(),
            "\x1b[1;31merror[E0308]\x1b[0m: mismatched types\r\n  --> src/lib.rs:12:5\r\n",
        ),
        (
            "ok\ta\nok\tb\nok\tc\nok\td\nerr\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n",
            "",
        ),
        (
            "   Compiling a v1 (pad pad pad pad pad pad pad)\n   Compiling b v1 (pad pad pad pad pad pad pad)\n   Compiling c v1 (pad pad pad pad pad pad pad)\n   Compiling d v1 (pad pad pad pad pad pad pad)\n   \n\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n",
            "",
        ),
    ];

    for (idx, (stdout, stderr)) in cases.iter().enumerate() {
        let got = normalize_and_fold_failure_lines(stdout, stderr);
        let expected = reference_fail_lines(stdout, stderr);
        assert_eq!(got, expected, "mismatch on case {idx}");
        match idx {
            4 => {
                assert!(
                    got.iter()
                        .any(|l| l.contains("collapsed 12 build/pass lines")),
                    "expected 12 leading ANSI compiling lines collapsed: {got:?}"
                );
                assert!(got.iter().any(|l| l == "error[E0308]: mismatched types"));
            }
            5 => {
                assert!(
                    got.iter().any(|l| l == "ok\ta")
                        && !got.iter().any(|l| l.contains("collapsed")),
                    "short green run must stay unfolded by anti-bloat guard: {got:?}"
                );
            }
            6 => {
                assert!(
                    got.iter()
                        .any(|l| l.contains("collapsed 4 build/pass lines")),
                    "expected 4 long compiling lines collapsed: {got:?}"
                );
                assert_eq!(
                    got.iter().filter(|l| l.trim().is_empty()).count(),
                    2,
                    "trailing blank lines after collapsed green run must remain: {got:?}"
                );
            }
            _ => {}
        }
    }
}

#[test]
fn strip_benign_zero_counts_avoids_false_positives_and_preserves_entities() {
    assert_eq!(
        classify_failure_line("Build succeeded: 0 errors, 0 warnings, failed: 0"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line("worker 0 failed to connect"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("errors: 0.5 threshold exceeded"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("1 error generated"),
        FailureLineSignal::Error
    );
}

#[test]
fn classify_failure_line_detects_root_cause_windows_paths_and_ignores_passes() {
    assert_eq!(
        classify_failure_line("thread 'main' panicked at src/lib.rs:42:9"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("=== FAILURES ==="),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("Caused by: connection refused"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line(r"    at D:\repo\src\app.ts:42:5"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line(r"    at run (D:\repo\src\bare_only.ts:42)"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line(r"    at [D:\repo\src\bracketed.ts:42]"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line(r"    at run (C:\Users\示例用户\My Project\src\app.ts:42:5)"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("    at run (file:///D:/repo/src/app.mjs:42:5)"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("    at handler (node_modules/@org/pkg/index.js:12:3)"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line(r#"  File "D:\repo\src\app.py", line 42, in handle"#),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("tests/test_auth.py::test_login[invalid_error_token] PASSED [ 12%]"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line(r"C:\workspace\src\index.ts(10,3): something wrong"),
        FailureLineSignal::Error
    );
    assert_eq!(
        classify_failure_line("@pkg/web:build: Caused by: missing env"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("✓ handles error recovery cleanly"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line("test suite::error_case ... ok"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line("--- FAIL: TestAuth (0.01s)"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("    --- FAIL: TestAuth/expired (0.00s)"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("FAIL\tgithub.com/org/app/pkg/auth\t0.015s"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("        FAIL [   0.042s] my-crate auth::rejects_expired"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("     TIMEOUT [  60.001s] my-crate slow_case"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("       ABORT [   0.120s] my-crate segfault_case"),
        FailureLineSignal::RootCause
    );
    assert_eq!(
        classify_failure_line("--- PASS: TestErrorRecovery (0.00s)"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line("        PASS [   0.010s] my-crate auth::error_case"),
        FailureLineSignal::None
    );
    assert_eq!(
        classify_failure_line("ok  \tgithub.com/org/error_pkg\t0.012s"),
        FailureLineSignal::None
    );
    assert_eq!(
        other_runner_test_count("ok  \tgithub.com/org/pkg\t0.012s"),
        Some(1)
    );
    assert_eq!(
        other_runner_test_count("ok  \tgithub.com/org/pkg\t(cached)"),
        Some(1)
    );
    assert_eq!(
        other_runner_test_count("ok  \tgithub.com/org/pkg\t0.002s [no tests to run]"),
        Some(0)
    );
    assert_eq!(
        other_runner_test_count("?   \tgithub.com/org/cmd\t[no test files]"),
        Some(0)
    );
}

#[test]
fn is_failure_noise_line_filters_info_json_but_keeps_5xx_or_errors() {
    assert!(is_failure_noise_line(
        "[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch."
    ));
    assert!(is_failure_noise_line(
        r#"{"level":"info","msg":"listening on 3000","errors":0}"#
    ));
    assert!(!is_failure_noise_line(
        r#"{"level":"info","statusCode":500,"msg":"internal boom"}"#
    ));
    assert!(!is_failure_noise_line(
        r#"{"level":30,"msg":"unhandled error in route"}"#
    ));
}

#[test]
fn stream_green_folder_folds_long_green_runs_and_protects_tail() {
    let mut lines: Vec<String> = (0..10)
        .map(|i| format!("   Compiling crate-{i} v0.1.0 (very long padding padding)"))
        .collect();
    lines.push("error[E0308]: mismatched types".to_string());
    for i in 0..PROTECTED_TAIL_LINES {
        lines.push(format!("   Compiling tail-{i} v0.1.0"));
    }

    let folded = fold_lines_via_stream_folder(&lines);
    assert!(
        folded
            .iter()
            .any(|l| l.contains("collapsed 10 build/pass lines")),
        "expected leading 10 green lines collapsed: {folded:#?}"
    );
    assert!(folded.iter().any(|l| l.contains("mismatched types")));
    assert!(folded.iter().any(|l| l.contains("tail-14")));
}

#[test]
fn is_test_runner_summary_line_matches_go_package_fail_lines() {
    assert!(is_test_runner_summary_line(
        "FAIL\tgithub.com/org/repo/pkg\t0.123s"
    ));
    assert!(is_test_runner_summary_line(
        "FAIL\tgithub.com/org/repo/pkg [build failed]"
    ));
    assert!(is_test_runner_summary_line("FAIL\t./pkg\t(cached)"));
    assert!(!is_test_runner_summary_line("FAIL"));
    assert!(!is_test_runner_summary_line("FAIL\t"));
    assert!(!is_test_runner_summary_line("FAIL src/app.test.ts"));
    assert!(!is_test_runner_summary_line(
        "        FAIL [   0.012s] my-crate suite::case"
    ));
}

#[test]
fn parse_cargo_test_result_line_handles_full_and_abbreviated_formats() {
    assert_eq!(
        parse_cargo_test_result_line(
            "test result: ok. 17 passed; 0 failed; 2 ignored; 1 measured; 3 filtered out; finished in 0.02s"
        ),
        Some(CargoTestResult {
            passed: 17,
            failed: 0,
            ignored: 2,
            measured: 1,
            filtered: 3,
        })
    );
    assert_eq!(
        parse_cargo_test_result_line("  test result: ok. 12 passed; 0 failed  "),
        Some(CargoTestResult {
            passed: 12,
            failed: 0,
            ignored: 0,
            measured: 0,
            filtered: 0,
        })
    );
    assert_eq!(
        parse_cargo_test_result_line("test result: FAILED. 10 passed; 1 failed; 0 ignored"),
        None
    );
    assert_eq!(parse_cargo_test_result_line("Doc-tests agyrs_verify"), None);
}

#[test]
fn is_summary_line_rejects_doc_tests_headers_and_per_test_lines() {
    assert!(!is_summary_line("   Doc-tests agyrs_snapshot"));
    assert!(!is_summary_line("   Doc-tests agyrs_verify"));
    assert!(!is_summary_line(
        "     Running tests/cli_integration.rs (target/debug/deps/cli_integration-abc)"
    ));
    assert!(!is_summary_line("running 17 tests"));
    assert!(!is_summary_line("test compactor::tests::foo ... ok"));
    assert!(!is_summary_line("   Compiling my-tests v0.1.0"));
    assert!(!is_summary_line("PASS src/app.test.ts"));
    assert!(!is_summary_line("✓ src/app.test.ts (5 tests) 12ms"));
    assert!(!is_summary_line("--- PASS: TestAlpha (0.00s)"));
    assert!(!is_summary_line("tests/test_a.py::test_ok PASSED [ 50%]"));
    assert!(!is_summary_line(
        "tests/test_a.py::test_param[case_1] PASSED [ 50%]"
    ));

    assert!(is_summary_line("ℹ pass 25"));
    assert!(is_summary_line("ℹ fail 0"));
    assert!(is_summary_line("ℹ duration_ms 123.4"));
    assert!(is_summary_line(
        "test result: ok. 17 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s"
    ));
    assert!(is_summary_line(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.45s"
    ));
    assert!(is_summary_line("Test Files  5 passed (5)"));
    assert!(is_summary_line("Duration  1.45s (transform 120ms)"));
    assert!(is_summary_line("✓ built in 1.23s"));
    assert!(is_summary_line("ok  \tgithub.com/org/pkg\t0.012s"));
    assert!(is_summary_line("[INFO] BUILD SUCCESS"));
    assert!(is_summary_line(
        "     Summary [  38.471s] 1424 tests run: 1424 passed, 0 skipped"
    ));
    assert!(!is_summary_line(
        r#"{"tools":[{"name":"ok","description":"error warning test"}]}"#
    ));
    assert!(!is_summary_line(r#"[{"name":"ok","error":false}]"#));
    assert!(!is_summary_line(&format!(
        "tests passed {}",
        "x".repeat(650)
    )));
    assert_eq!(
        other_runner_test_count("     Summary [   0.001s] 0 tests run: 0 passed, 0 skipped"),
        Some(0)
    );
    assert_eq!(
        other_runner_test_count("     Summary [   0.018s] 1 test run: 1 passed, 62 skipped"),
        Some(1)
    );
    assert_eq!(
        other_runner_test_count("     Summary [  38.471s] 1424 tests run: 1424 passed, 0 skipped"),
        Some(1424)
    );
}

#[test]
fn folds_pytest_dot_and_nested_verbose_passes_while_preserving_failures() {
    assert!(is_unambiguous_test_pass_line(
        "tests/test_a.py ..... [ 20%]"
    ));
    assert!(is_unambiguous_test_pass_line(
        "tests/test_error_paths.py .... [ 50%]"
    ));
    assert!(is_unambiguous_test_pass_line(
        "tests/test_matrix.py::test_fn[[1, 2]] PASSED [ 50%]"
    ));
    assert!(!is_summary_line("tests/test_a.py ..... [ 20%]"));
    assert!(!is_summary_line(
        "tests/test_matrix.py::test_fn[[1, 2]] PASSED [ 50%]"
    ));
    assert_eq!(
        classify_failure_line("tests/test_error_paths.py .... [ 50%]"),
        FailureLineSignal::None
    );

    for non_pure in [
        "tests/test_bad.py ..F. [ 60%]",
        "tests/test_bad.py .E. [ 60%]",
        "tests/test_bad.py .x. [ 60%]",
        "tests/test_bad.py .s. [ 60%]",
    ] {
        assert!(
            !is_unambiguous_test_pass_line(non_pure),
            "must not treat non-pure dot line as pass: {non_pure}"
        );
    }

    let mut lines: Vec<String> = (1..=10)
        .map(|n| format!("tests/test_{n}.py ..... [ {:>2}%]", n * 5))
        .collect();
    lines.push("tests/test_matrix.py::test_fn[[1, 2]] PASSED [ 55%]".to_string());
    lines.push("tests/test_matrix.py::test_fn[[3, 4]] PASSED [ 60%]".to_string());
    lines.push("tests/test_bad.py ..F. [ 65%]".to_string());
    lines.push(
        "=================================== FAILURES ==================================="
            .to_string(),
    );
    lines.push(
        "__________________________________ test_bad ____________________________________"
            .to_string(),
    );
    for frame in 1..=8 {
        lines.push(format!("    frame_{frame}()"));
    }
    lines.push(">       assert 1 == 2".to_string());
    lines.push("E       AssertionError: expected 1 == 2".to_string());
    lines.push("tests/test_bad.py:42: AssertionError".to_string());
    lines.push(
        "=========================== short test summary info ============================"
            .to_string(),
    );
    lines.push("FAILED tests/test_bad.py::test_bad - AssertionError: expected 1 == 2".to_string());
    lines.push("1 failed, 52 passed in 0.84s".to_string());

    let folded = fold_lines_via_stream_folder(&lines);
    assert!(
        folded
            .iter()
            .any(|l| l.contains("collapsed 12 build/pass lines")),
        "expected 12 pytest passing lines to fold: {folded:?}"
    );
    assert!(
        folded.iter().any(|l| l == "tests/test_bad.py ..F. [ 65%]"),
        "must preserve failing pytest dot line: {folded:?}"
    );
    assert!(
        folded
            .iter()
            .any(|l| l.contains("AssertionError: expected 1 == 2")),
        "must preserve assertion error: {folded:?}"
    );
}

#[test]
fn compacts_3_5_mib_ansi_fail_log_accurately() {
    use crate::compactor::{
        PreparedKind, prepare_compact_command_output, render_prepared_to_bytes,
    };
    use std::fmt::Write as _;
    use std::time::Instant;

    let mut raw = String::with_capacity(3_800_000);
    for i in 0..40_000usize {
        let _ = writeln!(
            raw,
            "\x1b[1;32m   Compiling\x1b[0m workspace-crate-{i:05} v0.1.0 (C:\\repo\\crates\\workspace-crate-{i:05})"
        );
    }
    raw.push_str("\x1b[1;31merror[E0308]\x1b[0m: mismatched types\n");
    raw.push_str("  --> src/lib.rs:42:5\n");
    raw.push_str("   |\n42 |     let x: usize = \"oops\";\n   |                    ^^^^^^ expected `usize`, found `&str`\n");
    raw.push_str("error: could not compile `demo` (lib) due to 1 previous error\n");
    assert!(raw.len() > 3_500_000, "raw size = {}", raw.len());

    let t_cold = Instant::now();
    let _ = prepare_compact_command_output(&raw, "", Some(101), false, None);
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let t0 = Instant::now();
    let prepared = prepare_compact_command_output(&raw, "", Some(101), false, None);
    let rendered = render_prepared_to_bytes(&prepared, 4_000, 12_000);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[bench] 3.5MiB ANSI fail log ({} bytes) -> cold={:.2} ms, warm={:.2} ms",
        raw.len(),
        cold_ms,
        elapsed_ms
    );

    assert_eq!(prepared.kind, PreparedKind::FailLines);
    assert!(rendered.contains("collapsed"));
    assert!(rendered.contains("error[E0308]"));
    assert!(rendered.contains("src/lib.rs:42:5"));
}

#[test]
fn compiler_warning_headers_and_sections_are_excluded_from_error_signals() {
    for warn_line in [
        "warning: unused variable: `x`",
        "warning[dead_code]: function `helper` is never used",
        "src/foo.c:12:5: warning: implicit declaration of function 'bar'",
        "src/W0.cs(10,5): warning CS0168: unused",
        "src/W0.ts(10,2): warning unused declaration",
        "@pkg/web:build: warning: unused export",
    ] {
        assert!(
            is_compiler_warning_header(warn_line),
            "expected warning header: {warn_line}"
        );
        assert_eq!(
            classify_failure_line(warn_line),
            FailureLineSignal::None,
            "single-line warning must not classify as Error: {warn_line}"
        );
    }

    for non_warn in [
        "error[E0308]: mismatched types",
        "src/foo.c:12:5: error: warning is treated as error",
        "src/Real.cs(22,3): error CS0103: does not exist",
        "error: warning: bad",
    ] {
        assert!(
            !is_compiler_warning_header(non_warn),
            "error line must not match warning header: {non_warn}"
        );
    }

    let lines: Vec<String> = [
        "warning: unused variable: `w`",
        " --> src/w.rs:12:5",
        "  |",
        "12 | let w = 1;",
        "  |     ^",
        "  = note: `#[warn(unused_variables)]` on by default",
        "error[E0308]: mismatched types",
        " --> src/real.rs:42:9",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();
    let marks = mark_warning_section_lines(&lines);
    assert_eq!(
        marks,
        vec![false, true, true, true, true, true, false, false]
    );

    // Indented compiler/test error headers immediately following a warning without a blank line
    // must terminate the warning section rather than being swallowed.
    for immediate_err in [
        "  src/app.ts:12:5 - error TS2322: bad assignment",
        "  ./main.go:12:5: undefined: foo",
        "  @pkg/api:build: error[E0308]: mismatched types",
        "  [ERROR] compilation failed",
        "  TypeError: boom",
        "  thread 'worker' panicked at src/lib.rs:9:5:",
    ] {
        let block = vec![
            "warning: unused variable: `w`".to_string(),
            "  = note: warning detail".to_string(),
            immediate_err.to_string(),
            "  --> src/real.rs:10:2".to_string(),
        ];
        assert_eq!(
            mark_warning_section_lines(&block),
            vec![false, true, false, false],
            "warning section swallowed indented error: {immediate_err}"
        );
    }
}

use proptest::prelude::*;

fn verify_prop_cfg() -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn verify_line_fragment_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "error",
            "ERROR",
            "FAIL",
            "FAILED",
            "warn",
            "warning",
            "panic",
            "panicked",
            "exception",
            "traceback",
            "assert",
            "syntax",
            "type",
            "refused",
            "zod",
            "valid",
            "cannot",
            "not found",
            "unexpected",
            "killed",
            "sigsegv",
            "oom",
            "out of memory",
            "timeout",
            "timed out",
            "denied",
            "permission",
            "mismatch",
            "actual",
            "expected",
            "thread",
            "TS2304",
            "E0308",
            "E   ",
            "Compilation",
            ":0 ",
            "(1)",
            "\"",
            "<<<",
            "===",
            "exit status 1",
            "0 errors",
            "no warnings",
            "   Compiling",
            "foo",
            "bar_123",
            " ",
            ": ",
            "/",
        ][..],
    )
    .prop_map(str::to_string)
}

fn verify_stream_token_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "\n",
            "\r\n",
            "\r",
            "\x1b[31m",
            "\x1b[32m",
            "\x1b[0m",
            "\x1b[2K",
            "\x1b[K",
            "\x1b]0;title\x07",
            "   Compiling crate-0001 v0.1.0 (padding padding)\n",
            "ok\tpkg\t0.1s\n",
            "error: boom\n",
            "  --> src/lib.rs:1:1\n",
            "   \t  ",
            "hello 中文 😀",
            "line_part",
        ][..],
    )
    .prop_map(str::to_string)
}

proptest! {
    #![proptest_config(verify_prop_cfg())]

    #[test]
    fn ascii_might_have_fold_blocker_never_false_negatives(
        parts in prop::collection::vec(verify_line_fragment_strategy(), 1..8),
    ) {
        let line = parts.concat();
        let trimmed = line.trim();
        if trimmed.is_ascii()
            && (is_root_cause_header_line(trimmed) || has_fold_danger_token(trimmed))
        {
            prop_assert!(
                ascii_might_have_fold_blocker(trimmed.as_bytes()),
                "ascii prefilter false negative on line={:?}",
                trimmed
            );
        }
    }

    #[test]
    fn normalize_and_fold_failure_lines_matches_reference_across_random_streams(
        out_parts in prop::collection::vec(verify_stream_token_strategy(), 0..24),
        err_parts in prop::collection::vec(verify_stream_token_strategy(), 0..24),
    ) {
        let stdout = out_parts.concat();
        let stderr = err_parts.concat();
        let got = normalize_and_fold_failure_lines(&stdout, &stderr);
        let expected = reference_fail_lines(&stdout, &stderr);
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn normalize_and_fold_failure_lines_preserves_errors_panics_tail_without_bloat(
        pre_parts in prop::collection::vec(verify_stream_token_strategy(), 0..24),
        mid_parts in prop::collection::vec(verify_stream_token_strategy(), 0..16),
    ) {
        let mut stdout = pre_parts.concat();
        if !stdout.is_empty() && !stdout.ends_with('\n') {
            stdout.push('\n');
        }
        stdout.push_str("error[E0001]: sample failure\n");
        let mut stderr = mid_parts.concat();
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("thread 'worker' panicked at src/main.rs:9:5:\n");

        let mut tail_lines = Vec::with_capacity(PROTECTED_TAIL_LINES);
        for i in 0..PROTECTED_TAIL_LINES {
            let line = format!("   Compiling tail_crate_{i:02} v0.1.0 (padding padding padding)");
            stderr.push_str(&line);
            stderr.push('\n');
            tail_lines.push(line);
        }

        let got = normalize_and_fold_failure_lines(&stdout, &stderr);
        let joined = got.join("\n");
        let raw_bound = stdout.chars().count()
            + stderr.chars().count()
            + usize::from(!stdout.is_empty() && !stderr.is_empty() && !stdout.ends_with('\n'));
        prop_assert!(
            joined.chars().count() <= raw_bound,
            "output expanded: {} > {}",
            joined.chars().count(),
            raw_bound
        );
        prop_assert!(
            got.iter().any(|l| l == "error[E0001]: sample failure"),
            "lost error[E0001]: {got:?}"
        );
        prop_assert!(
            got.iter().any(|l| l == "thread 'worker' panicked at src/main.rs:9:5:"),
            "lost panic line: {got:?}"
        );
        prop_assert!(got.len() >= PROTECTED_TAIL_LINES);
        prop_assert_eq!(
            &got[got.len() - PROTECTED_TAIL_LINES..],
            tail_lines.as_slice(),
            "protected tail altered or folded"
        );
    }
}
