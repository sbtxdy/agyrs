//! Shared error-line detector used by compact summaries and navigation.
//!
//! This detector is independent from readiness waiting. Text and regular
//! expression readiness was retired, while build/test error highlighting remains
//! useful for ordinary command receipts.

use regex::Regex;
use std::sync::OnceLock;

const ERROR_PATTERN: &str = concat!(
    r"(?:",
    r"^\s*(?:error(?:\[E\d{4}\])?|Error|ERROR):\s+\S|",
    r"^thread '[^']+' panicked at\b|",
    r"^panicked at\b|",
    r"^test\s+\S+\s+\.\.\.\s+FAILED$|",
    r"^test result:\s*FAILED\.|",
    r"^\s*FAIL\s+\[|",
    r"^---\s+FAIL:\s+\S|",
    r"^\s*FAIL\s+\S+\s+\[|",
    r"^panic:\s+\S|",
    r"^FAIL\s+\S|",
    r"^\s*FAILED\s+\S|",
    r"^Traceback \(most recent call last\):|",
    r"^(?:[A-Za-z_][A-Za-z0-9_.]*)?(?:Error|Exception):\s+\S|",
    r":\s+(?:fatal\s+)?error(?:\s+[A-Z]+\d+)?:\s+\S|",
    r"\s+-\s+error\s+TS\d+:\s+\S|",
    r"^(?:FATAL|CRITICAL|PANIC)(?:\s|:)|",
    r"^fatal:\s+\S|",
    r"^npm (?:ERR!|error)\s|",
    r"^ERR_PNPM_|",
    r"^UnhandledPromiseRejection\b|",
    r"^Unhandled rejection\b",
    r")",
);

/// Compiled singleton regex for common build/test/runtime failure lines.
pub(crate) fn error_abort_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(ERROR_PATTERN).expect("error regex must compile"))
}

#[cfg(test)]
mod tests {
    use super::error_abort_regex;

    #[test]
    fn catches_common_failures_and_skips_green_summaries() {
        let re = error_abort_regex();
        for positive in [
            "error[E0308]: mismatched types",
            "ERROR: uppercase root cause",
            "Error: mixed-case root cause",
            "error: could not compile `demo`",
            "thread 'main' panicked at src/main.rs:12:5:",
            "test jobs::tests::boom ... FAILED",
            "test result: FAILED. 10 passed; 1 failed;",
            "        FAIL [   0.015s] agyrs-shell::bin test_x",
            "--- FAIL: TestServer (0.02s)",
            "panic: runtime error: index out of range",
            "FAIL src/app.test.ts",
            "FAILED tests/test_api.py::test_login",
            "Traceback (most recent call last):",
            "TypeError: Cannot read properties of undefined",
            "Error: listen EADDRINUSE: address already in use",
            "src/index.ts(12,5): error TS2322: Type 'number' is not assignable",
            "src/index.ts:12:5 - error TS2322: Type 'number' is not assignable",
            "main.c:42:9: error: expected ';'",
            "main.cpp(42): fatal error C1083: Cannot open include file",
            "FATAL: database connection refused",
            "npm ERR! code ELIFECYCLE",
            "ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL",
        ] {
            assert!(re.is_match(positive), "expected match for: {positive}");
        }
        for negative in [
            "Found 0 errors. Watching for file changes.",
            "src/main.rs:13:ERROR: example match",
            "// ERROR: example comment",
            "ERROR: ",
            "0 errors: no failures were reported",
            "test result: ok. 734 passed; 0 failed; 0 ignored",
            "PASS src/app.test.ts",
            "0 failed, 2 passed",
        ] {
            assert!(!re.is_match(negative), "unexpected match for: {negative}");
        }
    }
}
