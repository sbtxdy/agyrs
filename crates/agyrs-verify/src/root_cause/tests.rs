use super::*;

#[test]
fn keys_require_same_missing_entity_and_same_language_code() {
    let log = [
        "one.ts(2,3): error TS2304: Cannot find name 'Box'.",
        "two.ts(5,8): error TS2304: Cannot find name 'Box'. Did you mean 'Boxes'?",
        "three.ts(8,2): error TS2304: Cannot find name 'Square'.",
        "foo.cpp(1): error C2065: 'foo': undeclared identifier",
        "foo.cpp(2): error C2065: 'foo': undeclared identifier",
        "foo.cpp:8:3: error: 'foo' was not declared in this scope",
        "foo.cpp:9:3: error: 'foo' was not declared in this scope",
        "fail.go:1:2: undefined: Foo",
        "fail.go:2:3: undefined: Foo",
        "error[E0308]: mismatched types",
        "error[E0308]: mismatched types",
        "test suite::alpha ... FAILED",
        "test suite::beta ... FAILED",
        "test result: FAILED. 0 passed; 2 failed",
    ];
    let out = group_failure_lines(log.iter().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        out.matches("(+1 cascaded/similar errors omitted)").count(),
        4
    );
    for needle in [
        "Square",
        "Did you mean 'Boxes'?",
        "C2065",
        "foo.cpp:8:3",
        "fail.go:1:2",
        "suite::alpha",
        "suite::beta",
        "2 failed",
    ] {
        assert!(out.contains(needle), "{out}");
    }
    assert_eq!(out.matches("mismatched types").count(), 2);
}

#[test]
fn duplicate_tracebacks_keep_unrelated_log_and_skip_only_their_frames() {
    let log = concat!(
        "prefix\nTraceback (most recent call last):\n  File \"a.py\", line 2\nNameError: name 'bad' is not defined\n",
        "progress\nTraceback (most recent call last):\n  File \"b.py\", line 2\nNameError: name 'bad' is not defined\n",
        "unexpected service failure\n"
    );
    let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(out.contains("a.py") && !out.contains("b.py"));
    assert!(out.contains("progress\nunexpected service failure"));
}

#[test]
fn vitest_and_jest_failures_deduplicate_same_cause_and_preserve_distinct_errors() {
    let vitest_log = concat!(
        "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 3 ⎯⎯⎯⎯⎯⎯⎯\n",
        "\n",
        " FAIL  src/auth.test.ts > auth > rejects expired\n",
        "TypeError: Cannot read properties of undefined (reading 'verify')\n",
        " ❯ verify src/auth.ts:12:5\n",
        " ❯ src/auth.test.ts:20:10\n",
        "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/3]⎯\n",
        "\n",
        " FAIL  src/auth.test.ts > auth > rejects revoked\n",
        "TypeError: Cannot read properties of undefined (reading 'verify')\n",
        " ❯ verify src/auth.ts:12:5\n",
        " ❯ src/auth.test.ts:35:10\n",
        "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[2/3]⎯\n",
        "\n",
        " FAIL  src/math.test.ts > math > adds\n",
        "AssertionError: expected 5 to be 4 // Object.is equality\n",
        " ❯ src/math.test.ts:8:17\n",
        "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[3/3]⎯\n",
        "\n",
        " Test Files  2 failed (2)\n",
    );
    let vitest_out =
        group_failure_lines(vitest_log.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        vitest_out
            .matches("(+1 cascaded/similar errors omitted)")
            .count(),
        1,
        "{vitest_out}"
    );
    assert!(vitest_out.contains("rejects expired"), "{vitest_out}");
    assert!(!vitest_out.contains("rejects revoked"), "{vitest_out}");
    assert!(
        vitest_out.contains("AssertionError: expected 5 to be 4"),
        "{vitest_out}"
    );
    assert!(
        vitest_out.contains("Test Files  2 failed (2)"),
        "{vitest_out}"
    );

    let jest_log = concat!(
        "FAIL src/auth.test.ts\n",
        "  ● AuthService › rejects expired\n",
        "\n",
        "    TypeError: Cannot read properties of undefined (reading 'verify')\n",
        "\n",
        "      at AuthService.check (src/auth.ts:24:15)\n",
        "\n",
        "  ● AuthService › rejects malformed\n",
        "\n",
        "    TypeError: Cannot read properties of undefined (reading 'verify')\n",
        "\n",
        "      at AuthService.check (src/auth.ts:24:15)\n",
        "\n",
        "  ● math › case a\n",
        "\n",
        "    expect(received).toBe(expected) // Object.is equality\n",
        "\n",
        "    Expected: 2\n",
        "    Received: 3\n",
        "\n",
        "      at Object.<anonymous> (src/math.test.ts:4:21)\n",
        "\n",
        "  ● math › case b\n",
        "\n",
        "    expect(received).toBe(expected) // Object.is equality\n",
        "\n",
        "    Expected: 4\n",
        "    Received: 5\n",
        "\n",
        "      at Object.<anonymous> (src/math.test.ts:9:21)\n",
        "\n",
        "  ● Console\n",
        "    console.log debug\n",
        "Test Suites: 1 failed, 1 total\n",
    );
    let jest_out =
        group_failure_lines(jest_log.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        jest_out
            .matches("(+1 cascaded/similar errors omitted)")
            .count(),
        1,
        "{jest_out}"
    );
    assert!(jest_out.contains("FAIL src/auth.test.ts"), "{jest_out}");
    assert!(jest_out.contains("rejects expired"), "{jest_out}");
    assert!(!jest_out.contains("rejects malformed"), "{jest_out}");
    assert!(
        jest_out.contains("math › case a") && jest_out.contains("math › case b"),
        "distinct expect() Expected/Received values must stay separate:\n{jest_out}"
    );
    assert!(
        jest_out.contains("Test Suites: 1 failed, 1 total"),
        "{jest_out}"
    );
}

#[test]
fn pytest_sections_and_failed_summary_lines_deduplicate_and_preserve_trailing_logs() {
    let log = concat!(
        "=================================== FAILURES ===================================\n",
        "_____________________________ test_login_expired _______________________________\n",
        "\n",
        "    def test_login_expired():\n",
        ">       assert verify('expired')\n",
        "\n",
        "tests/test_auth.py:12:\n",
        "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
        "\n",
        "self = <AuthClient object at 0x7f8a12345678>\n",
        "\n",
        "    def verify(self, token):\n",
        ">       return decode_jwt(token)\n",
        "E       NameError: name 'decode_jwt' is not defined\n",
        "\n",
        "src/auth.py:28: NameError\n",
        "____________________________ test_login_malformed ______________________________\n",
        "\n",
        "    def test_login_malformed():\n",
        ">       assert verify('bad')\n",
        "\n",
        "tests/test_auth.py:18:\n",
        "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
        "\n",
        "    def verify(self, token):\n",
        ">       return decode_jwt(token)\n",
        "E       NameError: name 'decode_jwt' is not defined\n",
        "\n",
        "src/auth.py:28: NameError\n",
        "_______________________________ test_value_err _________________________________\n",
        "tests/test_auth.py:30: in test_value_err\n",
        "    parse_token('')\n",
        "E   ValueError: empty token\n",
        "=========================== short test summary info ============================\n",
        "FAILED tests/test_auth.py::test_login_expired - NameError: name 'decode_jwt' is not defined\n",
        "FAILED tests/test_auth.py::test_login_malformed - NameError: name 'decode_jwt' is not defined\n",
        "FAILED tests/test_auth.py::test_value_err - ValueError: empty token\n",
        "============================== 3 failed in 0.14s ===============================\n",
        "unexpected service failure\n",
    );
    let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        out.matches("(+1 cascaded/similar errors omitted)").count(),
        2,
        "{out}"
    );
    assert!(out.contains("test_login_expired"), "{out}");
    assert!(!out.contains("test_login_malformed"), "{out}");
    assert!(out.contains("test_value_err"), "{out}");
    assert!(out.contains("3 failed in 0.14s"), "{out}");
    assert!(out.contains("unexpected service failure"), "{out}");
}

#[test]
fn rust_panic_diagnostic_includes_assertion_left_and_right_lines() {
    let lines = [
        "---- auth::status stdout ----",
        "thread 'auth::status' panicked at src/auth.rs:42:9:",
        "assertion `left == right` failed: status mismatch",
        "  left: 200",
        " right: 401",
        "note: run with `RUST_BACKTRACE=1`",
        "stack backtrace:",
        "   0: std::panicking::begin_panic",
        "---- plain::boom stdout ----",
        "thread 'plain::boom' panicked at src/plain.rs:10:5:",
        "plain custom message",
    ];
    let blocks = diagnostics(&lines);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(blocks[0].kind, DiagnosticKind::Compiler);
    assert_eq!(blocks[0].start, 1);
    assert_eq!(blocks[0].end, 6);
    assert_eq!(blocks[1].kind, DiagnosticKind::Compiler);
    assert_eq!(blocks[1].start, 9);
    assert_eq!(blocks[1].end, 11);
}

#[test]
fn rust_173_non_assertion_panic_captures_payload_and_stops_at_boundaries() {
    let lines = [
        "---- unwrap::boom stdout ----",
        "thread 'unwrap::boom' panicked at src/unwrap.rs:14:9:",
        "called `Option::unwrap()` on a `None` value",
        "note: run with `RUST_BACKTRACE=1`",
        "stack backtrace:",
        "   0: std::panicking::begin_panic",
        "---- multi::boom stdout ----",
        "thread 'multi::boom' panicked at src/multi.rs:22:5:",
        "custom state error:",
        "  expected Connected",
        "",
        "unrelated stdout line after blank line",
        "---- capped::boom stdout ----",
        "thread 'capped::boom' panicked at src/capped.rs:30:5:",
        "payload line 1",
        "payload line 2",
        "payload line 3",
        "payload line 4",
        "payload line 5 should be excluded",
    ];
    let blocks = diagnostics(&lines);
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert_eq!((blocks[0].start, blocks[0].end), (1, 4));
    assert_eq!((blocks[1].start, blocks[1].end), (7, 10));
    assert_eq!((blocks[2].start, blocks[2].end), (13, 18));
}

#[test]
fn nextest_failures_deduplicate_same_cause_with_test_names_and_keep_distinct_causes() {
    let log = concat!(
        "        PASS [   0.004s] my-crate health::ok\n",
        "        FAIL [   0.012s] (1/4) my-crate auth::rejects_expired\n",
        "  stdout ───\n",
        "    running 1 test\n",
        "    thread 'auth::rejects_expired' panicked at src/fixture.rs:18:5:\n",
        "    missing DATABASE_URL env var\n",
        "        FAIL [   0.015s] (2/4) my-crate auth::rejects_revoked\n",
        "  stdout ───\n",
        "    running 1 test\n",
        "    thread 'auth::rejects_revoked' panicked at src/fixture.rs:18:5:\n",
        "    missing DATABASE_URL env var\n",
        "        FAIL [   0.011s] (3/4) my-crate auth::rejects_tampered\n",
        "─── STDOUT:              my-crate auth::rejects_tampered ───\n",
        "running 1 test\n",
        "thread 'auth::rejects_tampered' panicked at src/fixture.rs:18:5:\n",
        "missing DATABASE_URL env var\n",
        "        FAIL [   0.020s] (4/4) my-crate math::sum_exact\n",
        "  stdout ───\n",
        "    thread 'math::sum_exact' panicked at src/math.rs:9:5:\n",
        "    assertion `left == right` failed\n",
        "      left: 4\n",
        "     right: 5\n",
        "────────────\n",
        "     Summary [   0.120s] 5 tests run: 1 passed, 4 failed, 0 skipped\n",
    );
    let lines: Vec<String> = log.lines().map(ToString::to_string).collect();
    let blocks = diagnostics(&lines);
    assert_eq!(blocks.len(), 4, "{blocks:?}");
    assert!(blocks.iter().all(|b| b.kind == DiagnosticKind::Nextest));

    let out = group_failure_lines(lines).join("\n");
    assert!(
        out.contains("(+2 more: auth::rejects_revoked, auth::rejects_tampered)"),
        "expected nextest dedup note with omitted test names:\n{out}"
    );
    assert!(out.contains("auth::rejects_expired"), "{out}");
    assert!(out.contains("math::sum_exact"), "{out}");
    assert!(out.contains("left: 4") && out.contains("right: 5"), "{out}");
    assert!(out.contains("Summary [   0.120s]"), "{out}");
}

#[test]
fn nextest_distinct_assertion_left_right_values_are_never_merged() {
    let log = concat!(
        "        FAIL [   0.010s] my-crate math::case_a\n",
        "  stdout ───\n",
        "    thread 'math::case_a' panicked at src/math.rs:10:5:\n",
        "    assertion `left == right` failed\n",
        "      left: 2\n",
        "     right: 3\n",
        "        FAIL [   0.010s] my-crate math::case_b\n",
        "  stdout ───\n",
        "    thread 'math::case_b' panicked at src/math.rs:20:5:\n",
        "    assertion `left == right` failed\n",
        "      left: 4\n",
        "     right: 5\n",
    );
    let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        out.contains("math::case_a") && out.contains("math::case_b"),
        "{out}"
    );
    assert!(!out.contains("(+1 more:"), "{out}");
}

#[test]
fn go_test_blocks_handle_subtests_testify_and_panics_without_merging_distinct_diffs() {
    let log = concat!(
        "--- FAIL: TestCalc (0.01s)\n",
        "    --- FAIL: TestCalc/add (0.00s)\n",
        "        calc_test.go:18:\n",
        "            Error Trace:    /repo/pkg/calc/calc_test.go:18\n",
        "            Error:          Not equal:\n",
        "                            expected: 4\n",
        "                            actual  : 5\n",
        "            Test:           TestCalc/add\n",
        "    --- FAIL: TestCalc/sub (0.00s)\n",
        "        calc_test.go:29:\n",
        "            Error Trace:    /repo/pkg/calc/calc_test.go:29\n",
        "            Error:          Not equal:\n",
        "                            expected: 1\n",
        "                            actual  : 2\n",
        "            Test:           TestCalc/sub\n",
        "--- FAIL: TestCrash (0.00s)\n",
        "panic: runtime error: nil pointer dereference [recovered]\n",
        "goroutine 19 [running]:\n",
        "testing.tRunner.func1.2({0x1, 0x2})\n",
        "\t/usr/local/go/src/testing/testing.go:1631 +0x24a\n",
        "github.com/org/app/pkg/auth.Verify()\n",
        "\t/repo/pkg/auth/verify.go:28 +0x1c\n",
        "FAIL\tgithub.com/org/app/pkg/calc\t0.015s\n",
    );
    let lines: Vec<String> = log.lines().map(ToString::to_string).collect();
    let blocks = diagnostics(&lines);
    assert_eq!(blocks.len(), 4, "{blocks:?}");
    assert!(blocks.iter().all(|b| b.kind == DiagnosticKind::GoTest));

    let out = group_failure_lines(lines).join("\n");
    assert!(
        out.contains("TestCalc/add") && out.contains("TestCalc/sub"),
        "{out}"
    );
    assert!(
        out.contains("TestCrash") && out.contains("verify.go:28"),
        "{out}"
    );
    assert!(!out.contains("cascaded/similar"), "{out}");
}

#[test]
fn node_test_spec_and_tap_blocks_parse_and_keep_distinct_assertions_separate() {
    let log = concat!(
        "✔ adds numbers (1.2ms)\n",
        "✖ rejects expired (2.4ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/auth.test.mjs:18:10) {\n",
        "    actual: 200,\n",
        "    expected: 401,\n",
        "    operator: 'strictEqual'\n",
        "  }\n",
        "not ok 2 - rejects malformed\n",
        "  ---\n",
        "  location: 'D:\\repo\\test\\auth.test.mjs:30:1'\n",
        "  error: |-\n",
        "    Expected values to be strictly equal:\n",
        "  actual: 500\n",
        "  expected: 400\n",
        "  operator: 'strictEqual'\n",
        "  stack: |-\n",
        "    TestContext.<anonymous> (file:///D:/repo/test/auth.test.mjs:33:10)\n",
        "  ...\n",
        "ℹ tests 3\n",
        "ℹ fail 2\n",
    );
    let lines: Vec<String> = log.lines().map(ToString::to_string).collect();
    let blocks = diagnostics(&lines);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks.iter().all(|b| b.kind == DiagnosticKind::NodeTest));

    let out = group_failure_lines(lines).join("\n");
    assert!(
        out.contains("rejects expired") && out.contains("rejects malformed"),
        "{out}"
    );
    assert!(!out.contains("cascaded/similar"), "{out}");
}

#[test]
fn node_test_pure_plus_minus_diffs_preserve_distinct_failures_and_dedup_identical() {
    // 1. Spec reporter: two distinct pure +/- diff assertions (no actual:/expected:/operator:).
    let distinct_spec = concat!(
        "✖ formats currency (1.2ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "  + actual - expected\n",
        "\n",
        "  + '$10.00'\n",
        "  - '$10.0'\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/fmt.test.mjs:12:10)\n",
        "✖ formats percent (1.4ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "  + actual - expected\n",
        "\n",
        "  + '50%'\n",
        "  - '50.0%'\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/fmt.test.mjs:24:10)\n",
    );
    let spec_out =
        group_failure_lines(distinct_spec.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        spec_out.contains("formats currency") && spec_out.contains("formats percent"),
        "distinct +/- diff node tests must not collapse:\n{spec_out}"
    );
    assert!(
        !spec_out.contains("cascaded/similar"),
        "distinct +/- diffs must not emit dedup note:\n{spec_out}"
    );

    // 2. TAP reporter: distinct pure +/- deep-equal diffs without YAML actual:/expected:.
    let distinct_tap = concat!(
        "not ok 1 - rejects expired role\n",
        "  ---\n",
        "  error: |-\n",
        "    Expected values to be strictly deep-equal:\n",
        "    + actual - expected\n",
        "\n",
        "      {\n",
        "    +   role: 'guest'\n",
        "    -   role: 'admin'\n",
        "      }\n",
        "  ...\n",
        "not ok 2 - rejects revoked scope\n",
        "  ---\n",
        "  error: |-\n",
        "    Expected values to be strictly deep-equal:\n",
        "    + actual - expected\n",
        "\n",
        "      {\n",
        "    +   scope: 'read'\n",
        "    -   scope: 'write'\n",
        "      }\n",
        "  ...\n",
    );
    let tap_out =
        group_failure_lines(distinct_tap.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        tap_out.contains("rejects expired role") && tap_out.contains("rejects revoked scope"),
        "distinct TAP +/- diffs must keep both test names:\n{tap_out}"
    );
    assert!(!tap_out.contains("cascaded/similar"), "{tap_out}");

    // 3. Generic assertion header with neither YAML attributes nor +/- diff must not blindly collapse.
    let detail_less = concat!(
        "✖ first bare assertion (1.0ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/a.test.mjs:10:5)\n",
        "✖ second bare assertion (1.1ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/b.test.mjs:20:5)\n",
    );
    let detail_less_out =
        group_failure_lines(detail_less.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        detail_less_out.contains("first bare assertion")
            && detail_less_out.contains("second bare assertion"),
        "detail-less generic node assertions must stay separate:\n{detail_less_out}"
    );
    assert!(
        !detail_less_out.contains("cascaded/similar"),
        "{detail_less_out}"
    );

    // 4. Truly identical pure +/- diff assertions still deduplicate cleanly.
    let identical = concat!(
        "✖ route a returns ok (1.1ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "  + actual - expected\n",
        "\n",
        "  + 503\n",
        "  - 200\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/api.test.mjs:10:10)\n",
        "✖ route b returns ok (1.3ms)\n",
        "  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
        "  + actual - expected\n",
        "\n",
        "  + 503\n",
        "  - 200\n",
        "      at TestContext.<anonymous> (file:///D:/repo/test/api.test.mjs:25:10)\n",
    );
    let identical_out =
        group_failure_lines(identical.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        identical_out
            .matches("(+1 cascaded/similar errors omitted)")
            .count(),
        1,
        "identical +/- diff assertions should still deduplicate:\n{identical_out}"
    );
    assert!(
        identical_out.contains("route a returns ok"),
        "{identical_out}"
    );
    assert!(
        !identical_out.contains("route b returns ok"),
        "{identical_out}"
    );
}

#[test]
fn cascading_e0308_e0061_and_clippy_deduplicate_same_cause_and_preserve_distinct_types() {
    let mut log = String::new();
    for i in 1..=10 {
        log.push_str(&format!(
            "error[E0308]: mismatched types\n  --> src/site_{i}.rs:10:12\n   |\n10 |     take_str(val_{i});\n   |              ^^^^^ expected `String`, found `i32`\n"
        ));
    }
    log.push_str(concat!(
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
    ));
    let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        out.contains("(+9 cascaded/similar errors omitted)"),
        "10 identical E0308 should collapse to 1 + 9 omitted:\n{out}"
    );
    assert!(out.contains("src/site_1.rs:10:12"), "{out}");
    assert!(!out.contains("src/site_10.rs:10:12"), "{out}");
    assert!(
        out.contains("expected `bool`, found `usize`") && out.contains("src/flag.rs:22:20"),
        "distinct E0308 must not merge:\n{out}"
    );
    assert!(
        out.contains("error[E0599]") && out.contains("src/auth.rs:44:11"),
        "independent E0599 must survive:\n{out}"
    );

    let e0061_log = concat!(
        "error[E0061]: this function takes 2 arguments but 1 argument was supplied\n",
        "  --> src/a.rs:12:5\n",
        "   |\n",
        "12 |     parse_token(raw);\n",
        "   |     ^^^^^^^^^^^----- argument #2 of type `usize` is missing\n",
        "note: function defined here\n",
        "  --> src/parser.rs:4:8\n",
        "error[E0061]: this function takes 2 arguments but 1 argument was supplied\n",
        "  --> src/b.rs:20:5\n",
        "   |\n",
        "20 |     parse_token(other);\n",
        "   |     ^^^^^^^^^^^------- argument #2 of type `usize` is missing\n",
        "note: function defined here\n",
        "  --> src/parser.rs:4:8\n",
        "error[E0061]: this function takes 2 arguments but 1 argument was supplied\n",
        "  --> src/c.rs:30:5\n",
        "   |\n",
        "30 |     verify_user(id);\n",
        "   |     ^^^^^^^^^^^---- argument #2 of type `Role` is missing\n",
        "note: function defined here\n",
        "  --> src/auth.rs:9:8\n",
    );
    let e0061_out =
        group_failure_lines(e0061_log.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        e0061_out
            .matches("(+1 cascaded/similar errors omitted)")
            .count(),
        1,
        "{e0061_out}"
    );
    assert!(e0061_out.contains("src/a.rs:12:5") && !e0061_out.contains("src/b.rs:20:5"));
    assert!(
        e0061_out.contains("verify_user") && e0061_out.contains("src/c.rs:30:5"),
        "E0061 for a different callee must not merge:\n{e0061_out}"
    );

    let clippy_log = concat!(
        "error: redundant clone\n",
        "  --> src/a.rs:10:15\n",
        "   |\n",
        "   = note: `-D clippy::redundant-clone` implied by `-D warnings`\n",
        "error: redundant clone\n",
        "  --> src/b.rs:20:15\n",
        "   |\n",
        "   = note: `-D clippy::redundant-clone` implied by `-D warnings`\n",
        "error: unneeded `return` statement\n",
        "  --> src/c.rs:30:5\n",
        "   |\n",
        "   = note: `-D clippy::needless-return` implied by `-D warnings`\n",
    );
    let clippy_out =
        group_failure_lines(clippy_log.lines().map(ToString::to_string).collect()).join("\n");
    assert_eq!(
        clippy_out
            .matches("(+1 cascaded/similar errors omitted)")
            .count(),
        1,
        "{clippy_out}"
    );
    assert!(clippy_out.contains("src/a.rs:10:15") && !clippy_out.contains("src/b.rs:20:15"));
    assert!(
        clippy_out.contains("unneeded `return` statement"),
        "{clippy_out}"
    );
}

#[test]
fn cascading_typescript_ts2345_and_ts2554_deduplicate_same_cause_and_preserve_distinct() {
    let ts_log = concat!(
        "src/a.ts(10,5): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.\n",
        "src/b.ts(20,5): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.\n",
        "src/c.ts(30,5): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.\n",
        "src/d.ts(40,5): error TS2345: Argument of type 'boolean' is not assignable to parameter of type 'UserId'.\n",
        "src/e.ts(50,5): error TS2554: Expected 2 arguments, but got 1.\n",
        "  src/parser.ts(4,28): An argument for 'limit' was not provided.\n",
        "src/f.ts(60,5): error TS2554: Expected 2 arguments, but got 1.\n",
        "  src/parser.ts(4,28): An argument for 'limit' was not provided.\n",
        "src/g.ts(70,5): error TS2554: Expected 2 arguments, but got 1.\n",
        "  src/auth.ts(8,14): An argument for 'role' was not provided.\n",
    );
    let out = group_failure_lines(ts_log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        out.contains("(+2 cascaded/similar errors omitted)"),
        "{out}"
    );
    assert!(
        out.contains("(+1 cascaded/similar errors omitted)"),
        "{out}"
    );
    assert!(
        out.contains("src/a.ts(10,5)") && !out.contains("src/c.ts(30,5)"),
        "{out}"
    );
    assert!(
        out.contains("src/d.ts(40,5)") && out.contains("UserId"),
        "distinct TS2345 must stay alive:\n{out}"
    );
    assert!(
        out.contains("src/e.ts(50,5)") && !out.contains("src/f.ts(60,5)"),
        "{out}"
    );
    assert!(
        out.contains("src/g.ts(70,5)") && out.contains("An argument for 'role'"),
        "distinct TS2554 missing arg must stay separate:\n{out}"
    );
}

#[test]
fn ts2554_ts2769_and_e0061_without_detail_or_callee_never_merge() {
    let ts_log = concat!(
        "src/a.ts(10,5): error TS2554: Expected 1 arguments, but got 2.\n",
        "src/b.ts(20,5): error TS2554: Expected 1 arguments, but got 2.\n",
        "src/c.ts(30,5): error TS2769: No overload matches this call.\n",
        "src/d.ts(40,5): error TS2769: No overload matches this call.\n",
    );
    let ts_out = group_failure_lines(ts_log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        !ts_out.contains("cascaded/similar"),
        "detail-less TS2554/TS2769 must never merge:\n{ts_out}"
    );
    for loc in [
        "src/a.ts(10,5)",
        "src/b.ts(20,5)",
        "src/c.ts(30,5)",
        "src/d.ts(40,5)",
    ] {
        assert!(ts_out.contains(loc), "missing {loc}:\n{ts_out}");
    }

    let e0061_log = concat!(
        "error[E0061]: this function takes 2 arguments but 1 argument was supplied\n",
        "  --> src/a.rs:12:5\n",
        "   |\n",
        "12 |     (get_alpha())(raw);\n",
        "   |     ^^^^^^^^^^^^^----- argument #2 of type `i32` is missing\n",
        "error[E0061]: this function takes 2 arguments but 1 argument was supplied\n",
        "  --> src/b.rs:24:5\n",
        "   |\n",
        "24 |     (get_beta())(raw);\n",
        "   |     ^^^^^^^^^^^^----- argument #2 of type `i32` is missing\n",
    );
    let e0061_out =
        group_failure_lines(e0061_log.lines().map(ToString::to_string).collect()).join("\n");
    assert!(
        !e0061_out.contains("cascaded/similar"),
        "callee-less E0061 must never merge:\n{e0061_out}"
    );
    assert!(
        e0061_out.contains("src/a.rs:12:5") && e0061_out.contains("src/b.rs:24:5"),
        "{e0061_out}"
    );
}

#[test]
fn nextest_recap_lines_after_summary_are_filtered_only_when_covered_above() {
    let with_full = concat!(
        "        FAIL [   0.007s] (1/5) verify_probe tests::fail_shared_b\n",
        "  stdout ───\n",
        "    running 1 test\n",
        "  stderr ───\n",
        "    thread 'tests::fail_shared_b' panicked at src/lib.rs:14:9:\n",
        "    missing DATABASE_URL\n",
        "        FAIL [   0.010s] (3/5) verify_probe tests::fail_diff_status\n",
        "  stderr ───\n",
        "    thread 'tests::fail_diff_status' panicked at src/lib.rs:28:9:\n",
        "    assertion `left == right` failed\n",
        "      left: \"ok\"\n",
        "     right: \"timeout\"\n",
        "        FAIL [   0.012s] (5/5) verify_probe tests::fail_shared_a\n",
        "  stderr ───\n",
        "    thread 'tests::fail_shared_a' panicked at src/lib.rs:14:9:\n",
        "    missing DATABASE_URL\n",
        "────────────\n",
        "     Summary [   0.013s] 5 tests run: 1 passed, 3 failed, 0 skipped\n",
        "        FAIL [   0.007s] (1/5) verify_probe tests::fail_shared_b\n",
        "        FAIL [   0.010s] (3/5) verify_probe tests::fail_diff_status\n",
        "        FAIL [   0.012s] (5/5) verify_probe tests::fail_shared_a\n",
        "error: test run failed\n",
    );
    let lines: Vec<String> = with_full.lines().map(ToString::to_string).collect();
    assert_eq!(diagnostics(&lines).len(), 3);
    let grouped = group_failure_lines(lines).join("\n");
    assert_eq!(
        grouped.matches("tests::fail_shared_b").count(),
        2,
        "{grouped}"
    );
    assert_eq!(grouped.matches("FAIL [").count(), 2, "{grouped}");
    assert!(
        grouped.contains("(+1 more: tests::fail_shared_a)"),
        "{grouped}"
    );
    assert!(grouped.contains("Summary [   0.013s]"), "{grouped}");

    // Even with zero duplicate errors, redundant recap lines below Summary are still removed.
    let distinct = concat!(
        "        FAIL [   0.007s] (1/2) verify_probe tests::fail_a\n",
        "  stderr ───\n",
        "    thread 'tests::fail_a' panicked at src/lib.rs:10:5:\n",
        "    alpha broke\n",
        "        FAIL [   0.008s] (2/2) verify_probe tests::fail_b\n",
        "  stderr ───\n",
        "    thread 'tests::fail_b' panicked at src/lib.rs:20:5:\n",
        "    beta broke\n",
        "────────────\n",
        "     Summary [   0.009s] 2 tests run: 0 passed, 2 failed, 0 skipped\n",
        "        FAIL [   0.007s] (1/2) verify_probe tests::fail_a\n",
        "        FAIL [   0.008s] (2/2) verify_probe tests::fail_b\n",
        "error: test run failed\n",
    );
    let distinct_lines: Vec<String> = distinct.lines().map(ToString::to_string).collect();
    assert_eq!(diagnostics(&distinct_lines).len(), 2);
    let distinct_out = group_failure_lines(distinct_lines).join("\n");
    assert_eq!(distinct_out.matches("FAIL [").count(), 2, "{distinct_out}");

    // When there are NO failure blocks above Summary, bare recap lines remain intact.
    let recap_only = concat!(
        "────────────\n",
        "     Summary [   0.013s] 5 tests run: 3 passed, 2 failed, 0 skipped\n",
        "        FAIL [   0.007s] (1/5) verify_probe tests::only_recap_a\n",
        "        FAIL [   0.010s] (2/5) verify_probe tests::only_recap_b\n",
        "error: test run failed\n",
    );
    let recap_lines: Vec<String> = recap_only.lines().map(ToString::to_string).collect();
    assert_eq!(diagnostics(&recap_lines).len(), 2);
    let recap_out = group_failure_lines(recap_lines).join("\n");
    assert!(
        recap_out.contains("only_recap_a") && recap_out.contains("only_recap_b"),
        "{recap_out}"
    );
}
