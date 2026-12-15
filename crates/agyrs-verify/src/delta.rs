use crate::ExecutedVerify;
use agyrs_core::rev::sha256_hex;
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

mod labels;
pub use labels::safe_error_labels;
use labels::stable_text;

/// Bump when diagnostic extraction or normalization changes stored identities.
/// Version zero is reserved for records written before versioning.
pub const FINGERPRINT_VERSION: u32 = 1;

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[mK]").expect("ANSI"));
static POSITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.[a-z0-9_+-]+)(?::\d+(?::\d+)?|\(\d+(?:,\d+)?\))|, line \d+")
        .expect("position")
});
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|:\s+|\)\s*)(?:fatal )?error(?:\[\w+\]| [a-z]+\d+)?:\s*\S|^(?:[\w.]+(?:Error|Exception):|E\s{2,}(?:assert |\w*Error:)|not ok \d+ - )").expect("diagnostic")
});
static TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:test (.+?) \.\.\. FAILED|(?:FAILED|FAIL|--- FAIL:)\s+(\S+)|(.+?::\S+) FAILED)\s*",
    )
    .expect("test failure")
});

fn runner_diagnostic(line: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^\s*\d+:\d+\s+error\s+.+\s+[a-z0-9-]+$|^.+:\d+:\d+:\s*(?:F|E|W|I|UP|B|RUF|PLC|PLE|PLW|PLR|PYI|ANN|ARG|S)\d{2,5}\b|^.+:\d+:\d+\s*-\s*(?:error|warning):|^Failed\s+.+\.(?:cs|fs|vb|dll)\b|^\[-\]\s+.+)")
            .expect("runner diagnostic")
    });
    RE.is_match(line)
}

#[derive(Debug)]
pub struct Observation {
    pub fingerprints: BTreeSet<String>,
    pub status: &'static str,
    pub tests: &'static str,
    pub test_count: Option<u64>,
    pub error_labels: Vec<String>,
}

fn fingerprint(raw: &str) -> String {
    let stable = stable_text(raw);
    let normalized = POSITION.replace_all(&stable, "$1");
    sha256_hex(normalized.as_bytes())
}

/// Use the primary span, not Cargo's (often multiline) rendered ANSI diagnostic.
fn cargo_error(line: &str) -> Option<String> {
    if !line.starts_with('{') || !line.contains("compiler-message") {
        return None;
    }
    let event: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = &event["message"];
    if event["reason"] != "compiler-message" || message["level"] != "error" {
        return None;
    }
    let code = message["code"]["code"]
        .as_str()
        .map(|c| format!("[{c}]"))
        .unwrap_or_default();
    let mut text = format!("error{code}: {}", message["message"].as_str()?);
    if let Some(span) = message["spans"]
        .as_array()?
        .iter()
        .find(|span| span["is_primary"] == true)
    {
        text.push_str(&format!(
            " --> {}:{}:{}",
            span["file_name"].as_str()?,
            span["line_start"].as_u64()?,
            span["column_start"].as_u64()?
        ));
    }
    Some(text)
}

pub fn observe(executed: &ExecutedVerify, truncated: bool) -> Observation {
    collect(executed, truncated, None)
}

/// Samples are produced from this live capture only. Persisted fingerprints carry no text.
pub fn observe_with_samples(
    executed: &ExecutedVerify,
    truncated: bool,
) -> (Observation, Vec<String>) {
    let mut samples = Vec::new();
    let observation = collect(executed, truncated, Some(&mut samples));
    (observation, samples)
}

fn collect(
    executed: &ExecutedVerify,
    truncated: bool,
    mut samples: Option<&mut Vec<String>>,
) -> Observation {
    let output = &executed.output;
    let streams = [&output.stdout, &output.stderr];
    let truncated = truncated || streams.iter().any(|text| text.contains("...[truncated "));
    let mut result = Observation {
        fingerprints: BTreeSet::new(),
        tests: executed.tests_status(truncated),
        test_count: None,
        error_labels: Vec::new(),
        status: if output.timed_out {
            "timeout"
        } else if output.error.is_some() || matches!(output.exit_code, None | Some(126 | 127)) {
            "run_failed"
        } else if truncated {
            "truncated"
        } else if executed.passed {
            "passed"
        } else {
            "failed"
        },
    };
    if result.status == "run_failed" {
        result.tests = "not_run";
    }
    if result.status == "passed" {
        let tests = executed.prepared.tests;
        if tests.ambiguous {
            result.status = "incomplete";
        } else {
            result.test_count = tests.count;
        }
    }
    if result.status != "failed" && !(samples.is_some() && result.status == "truncated") {
        return result;
    }
    let mut remaining = 100_000usize;
    let mut labels = Vec::new();
    for stream in streams {
        let mut lines = stream.lines().peekable();
        while let Some(raw) = lines.next() {
            if remaining == 0 || raw.len() > 262_144 || result.fingerprints.len() >= 256 {
                if result.status == "failed" {
                    result.status = "incomplete";
                }
                return result;
            }
            remaining -= 1;
            let clean = ANSI.replace_all(raw.trim(), "");
            let line = clean.trim();
            if line.starts_with("error: could not compile")
                || line.starts_with("error: test failed")
                || line.starts_with("error: aborting due to")
            {
                continue;
            }
            let diagnostic = if let Some(rest) = line
                .strip_prefix("× ")
                .or_else(|| line.strip_prefix("✗ "))
                .map(str::trim)
            {
                if rest.contains(" > ") {
                    format!("test {rest}")
                } else {
                    format!("biome {rest}")
                }
            } else if let Some(error) = cargo_error(line) {
                error
            } else if let Some(target) = crate::root_cause::extract_nextest_normalized_target(line)
            {
                format!("nextest {target}")
            } else if let Some(name) = TEST
                .captures(line)
                .and_then(|hits| hits.iter().skip(1).flatten().next().map(|hit| hit.as_str()))
            {
                format!("test {name}")
            } else if runner_diagnostic(line) || DIAGNOSTIC.is_match(line) {
                let location = lines
                    .peek()
                    .filter(|next| next.len() <= 4096)
                    .map(|next| ANSI.replace_all(next, ""))
                    .filter(|next| next.trim_start().starts_with("-->"));
                let location = location.as_deref().unwrap_or("").trim();
                format!("{line} {location}")
            } else {
                continue;
            };
            let identity = fingerprint(&diagnostic);
            if result.fingerprints.insert(identity.clone()) {
                if labels.len() < 5 {
                    labels.push(labels::label(&diagnostic, &identity));
                }
                if let Some(out) = samples.as_deref_mut()
                    && out.len() < 8
                {
                    out.push(diagnostic.trim().chars().take(320).collect());
                }
            }
        }
    }
    if result.status == "failed" && result.fingerprints.is_empty() {
        result.status = "incomplete";
    }
    result.error_labels = labels;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::process::ExecOutput;

    fn failed(text: &str) -> ExecutedVerify {
        crate::prepare_executed_verify(
            "test",
            ExecOutput {
                stdout: text.to_owned(),
                stderr: String::new(),
                exit_code: Some(1),
                timed_out: false,
                error: None,
            },
            20,
            1000,
        )
    }

    #[test]
    fn nextest_tracks_targets_across_retries_and_recap_lines() {
        let before = observe(
            &failed(
                "FAIL [ 0.01s] (1/3) app math::old\nFAIL [ 0.02s] (2/3) lib math::old\nFAIL [ 0.02s] app math::old",
            ),
            false,
        );
        let after = observe(
            &failed("TRY 2 FAIL [ 0.03s] (1/2) lib math::old\nFAIL [ 0.01s] (2/2) app math::new"),
            false,
        );
        assert_eq!(before.fingerprints.len(), 2);
        assert_eq!(after.fingerprints.len(), 2);
        assert_eq!(
            before
                .fingerprints
                .intersection(&after.fingerprints)
                .count(),
            1
        );
    }

    #[test]
    fn deduplicates_without_erasing_file_or_error_identity() {
        let first = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/lib.rs:11:3\nerror[E01]: mismatch 42\n --> src/lib.rs:21:6\na.ts(1,2): error TS42: x\ntest suite::x ... FAILED",
            ),
            false,
        );
        let moved = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/lib.rs:31:4\na.ts(3,1): error TS42: x\ntest suite::x ... FAILED",
            ),
            false,
        );
        assert_eq!(first.fingerprints.len(), 3);
        assert_eq!(first.fingerprints, moved.fingerprints);
        let changed = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/main.rs:11:3\nerror[E01]: mismatch 41\n --> src/lib.rs:21:6",
            ),
            false,
        );
        assert!(first.fingerprints.is_disjoint(&changed.fingerprints));
    }

    #[test]
    fn cargo_json_deduplicates_primary_errors_and_counts_executed_tests() {
        let message = r#"{"reason":"compiler-message","message":{"level":"error","message":"missing type","code":{"code":"E0412"},"spans":[{"file_name":"src/lib.rs","line_start":7,"column_start":5,"is_primary":true}]}}"#;
        let text = format!("{message}\n{message}\nerror: could not compile `app`");
        let result = observe(&failed(&text), false);
        assert_eq!(result.status, "failed");
        assert_eq!(result.fingerprints.len(), 1);
        assert_eq!(
            result.fingerprints,
            observe(
                &failed("error[E0412]: missing type\n --> src/lib.rs:7:5"),
                false
            )
            .fingerprints
        );
        let mut run = failed(
            "test result: ok. 2 passed; 0 failed; 1 ignored\ntest result: ok. 3 passed; 0 failed",
        );
        run.output.exit_code = Some(0);
        run.passed = true;
        assert_eq!(observe(&run, false).test_count, Some(5));
        assert_eq!(observe(&run, true).test_count, None);
    }

    #[test]
    fn decimal_assertions_remain_distinct_while_hex_tokens_are_normalized() {
        let first = observe(&failed("error: expected 12345678"), false);
        let second = observe(&failed("error: expected 87654321"), false);
        assert_eq!(first.fingerprints.len(), 1);
        assert_ne!(first.fingerprints, second.fingerprints);
        assert_eq!(
            fingerprint("error: 0x12345678 deadbeef"),
            fingerprint("error: 0x87654321 1234567a")
        );
    }

    #[test]
    fn biome_symbols_and_dynamic_values_have_distinct_stable_fingerprints_and_safe_labels() {
        let times = [
            "× src/rules.ts:1:1 lint/suspicious/noDebugger value 123ms",
            "✗ src/rules.ts:8:3 lint/suspicious/noDebugger value 915ms",
        ];
        let first = observe(&failed(times[0]), false);
        let same_runner = observe(&failed(times[1]), false);
        assert_eq!(first.fingerprints, same_runner.fingerprints);
        assert_eq!(
            first.error_labels[0].split(" #").next(),
            Some("biome:lint/suspicious/noDebugger")
        );
        assert!(first.error_labels.len() <= 5);
        assert!(first.error_labels[0].starts_with("biome:"));

        let plain = observe(&failed("test thing ... FAILED"), false);
        let biome = observe(&failed("× test thing"), false);
        assert_ne!(plain.fingerprints, biome.fingerprints);

        let vitest = observe(&failed("✗ src/math.test.ts > adds numbers"), false);
        assert_eq!(vitest.fingerprints.len(), 1);
        assert_eq!(
            vitest.error_labels[0].split(" #").next(),
            Some("test:error")
        );
    }

    #[test]
    fn error_labels_preserve_biome_case_and_exclude_paths_and_messages() {
        let result = observe(
            &failed(concat!(
                "× /work/private/a.ts:1:2 lint/suspicious/noDebugger secret_token\n",
                "✗ /work/lint/private/Account.ts:1:2 secret_token\n",
                "/work/private/a.py:1:2: F401 secret_token\n",
                "error: /work/private/a.rs secret_token\n",
                "8:5 error secret_token no-undef\n",
                "error[E0412]: secret_token\n",
            )),
            false,
        );
        assert_eq!(result.fingerprints.len(), 6);
        let expected = [
            "biome:lint/suspicious/noDebugger",
            "biome:error",
            "lint:f401",
            "compiler:error",
            "eslint:no-undef",
        ];
        assert_eq!(result.error_labels.len(), expected.len());
        for (label, expected) in result.error_labels.iter().zip(expected) {
            let (rule, digest) = label.split_once(" #").expect("redacted label");
            assert_eq!(rule, expected);
            assert_eq!(digest.len(), 12);
            assert!(result.fingerprints.iter().any(|id| id.starts_with(digest)));
        }
    }

    #[test]
    fn incomplete_execution_never_means_clean() {
        let mut run = failed("opaque failure");
        assert_eq!(observe(&run, false).status, "incomplete");
        assert_eq!(observe(&run, true).status, "truncated");
        run.output.exit_code = Some(127);
        assert_eq!(observe(&run, false).status, "run_failed");
        run.output.exit_code = None;
        assert_eq!(observe(&run, false).status, "run_failed");
        run.output.timed_out = true;
        assert_eq!(observe(&run, false).status, "timeout");
    }
}
